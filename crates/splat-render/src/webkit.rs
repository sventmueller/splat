//! Calls into WebKit. objc2-web-kit marks every method unsafe because the framework has not been reviewed for it yet,
//! so most blocks here state only that a method asks for nothing. The navigation delegate, which WebKit holds weakly,
//! stays with the callers that keep it alive.

use std::cell::RefCell;

use block2::{DynBlock, RcBlock};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{MainThreadMarker, MainThreadOnly, Message};
use objc2_foundation::{NSData, NSDictionary, NSError, NSNumber, NSRect, NSString, NSURL, NSURLRequest};
use objc2_web_kit::{
    WKContentRuleList, WKContentRuleListStore, WKContentWorld, WKNavigationAction, WKNavigationActionPolicy,
    WKPDFConfiguration, WKScriptMessage, WKScriptMessageHandler, WKWebView, WKWebViewConfiguration, WKWebsiteDataStore,
};

use crate::appkit::{ns, obj};
use crate::lanes::guarded;
use crate::scheme;

/// A script argument, of a type WebKit hands to the script as a plain value.
pub enum ScriptValue<'a> {
    Text(&'a str),
    Flag(bool),
}

fn script_arguments(args: &[(&str, ScriptValue)]) -> Retained<NSDictionary<NSString, AnyObject>> {
    let keys: Vec<Retained<NSString>> = args.iter().map(|(key, _)| ns(key)).collect();
    let values: Vec<Retained<AnyObject>> = args
        .iter()
        .map(|(_, value)| match value {
            ScriptValue::Text(text) => obj(ns(text)),
            ScriptValue::Flag(flag) => obj(NSNumber::new_bool(*flag)),
        })
        .collect();
    let key_refs: Vec<&NSString> = keys.iter().map(|key| &**key).collect();
    let value_refs: Vec<&AnyObject> = values.iter().map(|value| &**value).collect();
    NSDictionary::from_slices(&key_refs, &value_refs)
}

/// A configuration whose pages keep no cookies or storage between documents and read the resources through
/// `scheme::SCHEME`.
pub fn configuration(mtm: MainThreadMarker) -> Retained<WKWebViewConfiguration> {
    // SAFETY: A plain configuration object, created on the main thread.
    let config = unsafe { WKWebViewConfiguration::new(mtm) };
    // SAFETY: A fresh non-persistent store, set before the configuration is used.
    unsafe { config.setWebsiteDataStore(&WKWebsiteDataStore::nonPersistentDataStore(mtm)) };
    scheme::serve(&config);
    config
}

pub fn add_message_handler(
    config: &WKWebViewConfiguration,
    handler: &ProtocolObject<dyn WKScriptMessageHandler>,
    name: &str,
) {
    // SAFETY: The configuration's own content controller, which retains the handler for as long as the web view lives.
    unsafe {
        config
            .userContentController()
            .addScriptMessageHandler_name(handler, &ns(name))
    };
}

pub fn new_view(mtm: MainThreadMarker, frame: NSRect, config: &WKWebViewConfiguration) -> Retained<WKWebView> {
    // SAFETY: The configuration is complete and the frame finite.
    unsafe { WKWebView::initWithFrame_configuration(WKWebView::alloc(mtm), frame, config) }
}

pub fn detach_delegate(web: &WKWebView) {
    // SAFETY: Without a delegate no lifetime is at stake.
    unsafe { web.setNavigationDelegate(None) };
}

/// Loads a page of the app's resources, which may read the other resources, once the view refuses the network.
pub fn load_bundled_page(web: &WKWebView, name: &str) {
    let (page_web, name) = (web.retain(), name.to_string());
    when_offline(web, move || {
        if let Some(page) = NSURL::URLWithString(&ns(&scheme::address(&name))) {
            // SAFETY: A request for a page of the scheme that every configuration of `configuration` serves.
            unsafe { page_web.loadRequest(&NSURLRequest::requestWithURL(&page)) };
        }
    });
}

/// Runs `then` once `web` holds the offline rules.
pub fn when_offline(web: &WKWebView, then: impl FnOnce() + 'static) {
    let web = web.retain();
    offline(move |rules| {
        if let Some(rules) = rules {
            // SAFETY: The view's own content controller, which keeps the list; adding it twice changes nothing.
            unsafe { web.configuration().userContentController().addContentRuleList(rules) };
        }
        then();
    });
}

/// What the pages may load besides their content security policy, which a script slipping through a vendored library
/// could evade: the app's resources through `scheme::SCHEME` and what a script makes in memory, never the network or
/// another file. WebKit's filters know no alternatives, hence a rule for each scheme.
const OFFLINE_RULES: &str = r#"[
    {"trigger": {"url-filter": ".*"}, "action": {"type": "block"}},
    {"trigger": {"url-filter": "^splat:"}, "action": {"type": "ignore-previous-rules"}},
    {"trigger": {"url-filter": "^data:"}, "action": {"type": "ignore-previous-rules"}},
    {"trigger": {"url-filter": "^blob:"}, "action": {"type": "ignore-previous-rules"}},
    {"trigger": {"url-filter": "^about:"}, "action": {"type": "ignore-previous-rules"}}
]"#;

type WaitingForRules = Vec<Box<dyn FnOnce(Option<&WKContentRuleList>)>>;

#[derive(Default)]
enum Rules {
    #[default]
    NotAskedFor,
    Compiling(WaitingForRules),
    /// `None` when compiling failed: the pages then still have their policy.
    Compiled(Option<Retained<WKContentRuleList>>),
}

thread_local! {
    static RULES: RefCell<Rules> = RefCell::default();
}

/// Runs `then` with the compiled offline rules; the first call compiles them, which takes a moment.
fn offline(then: impl FnOnce(Option<&WKContentRuleList>) + 'static) {
    let compiled = RULES.with_borrow(|rules| match rules {
        Rules::Compiled(list) => Some(list.clone()),
        _ => None,
    });
    if let Some(list) = compiled {
        then(list.as_deref());
        return;
    }
    let first = RULES.with_borrow_mut(|rules| {
        if let Rules::Compiling(waiting) = rules {
            waiting.push(Box::new(then));
            false
        } else {
            *rules = Rules::Compiling(vec![Box::new(then)]);
            true
        }
    });
    if first && let Some(mtm) = MainThreadMarker::new() {
        compile_offline_rules(mtm);
    }
}

fn compile_offline_rules(mtm: MainThreadMarker) {
    // The store calls back on the main thread, where the rules wait.
    let done = completion::<WKContentRuleList>(|list, error| {
        let list = list.map(Message::retain);
        if list.is_none() {
            splat_decoder::report(
                "the offline rules of the web views did not compile",
                error.map_or(0, |e| e.code()),
            );
        }
        if let Rules::Compiling(waiting) = RULES.replace(Rules::Compiled(list.clone())) {
            for then in waiting {
                then(list.as_deref());
            }
        }
    });
    // SAFETY: The default store on the main thread, with rules in WebKit's JSON format and a handler for the result.
    unsafe {
        match WKContentRuleListStore::defaultStore(mtm) {
            Some(store) => store.compileContentRuleListForIdentifier_encodedContentRuleList_completionHandler(
                Some(&ns("splat-offline")),
                Some(&ns(OFFLINE_RULES)),
                Some(&done),
            ),
            None => done.call((std::ptr::null_mut(), std::ptr::null_mut())),
        }
    }
}

/// Only the bundled page itself may load: rendered formulas and diagrams come from documents, and a link or script
/// in them must not lead the view anywhere else.
pub fn navigation_policy(action: &WKNavigationAction, page: &str) -> WKNavigationActionPolicy {
    // SAFETY: The navigation action carries its request while WebKit asks about it.
    let target = unsafe { action.request() }.URL();
    if target.is_some_and(|url| scheme::is_page(&url, page)) {
        WKNavigationActionPolicy::Allow
    } else {
        WKNavigationActionPolicy::Cancel
    }
}

pub fn message_body(message: &WKScriptMessage) -> Retained<AnyObject> {
    // SAFETY: The message is valid for the duration of this callback.
    unsafe { message.body() }
}

fn send_script(
    web: &WKWebView,
    body: &str,
    args: &[(&str, ScriptValue)],
    done: &DynBlock<dyn Fn(*mut AnyObject, *mut NSError)>,
) {
    // SAFETY: `ScriptValue` only makes values that WebKit hands to the script as plain values.
    unsafe {
        web.callAsyncJavaScript_arguments_inFrame_inContentWorld_completionHandler(
            &ns(body),
            Some(&script_arguments(args)),
            None,
            &WKContentWorld::pageWorld(web.mtm()),
            Some(done),
        )
    };
}

/// A completion handler for WebKit, which hands it a value and an error, each of them or nil. A panic in `f` ends
/// only `f`.
fn completion<T: objc2::Message + 'static>(
    f: impl Fn(Option<&T>, Option<&NSError>) + 'static,
) -> RcBlock<dyn Fn(*mut T, *mut NSError)> {
    RcBlock::new(move |value: *mut T, error: *mut NSError| {
        guarded((), || {
            // SAFETY: WebKit passes a completion handler a valid value and error or nil, alive for the length of the
            // call.
            let (value, error) = unsafe { (value.as_ref(), error.as_ref()) };
            f(value, error);
        });
    })
}

/// The message of an error WebKit reports, or of what a script threw and did not catch, which it may quote from a document;
/// only its number goes to the log.
fn failure(error: Option<&NSError>, what: &'static str) -> Option<String> {
    let error = error?;
    splat_decoder::report(what, error.code());
    Some(thrown_message(error).unwrap_or_else(|| error.localizedDescription().to_string()))
}

/// WebKit's description of an exception is the same for all of them, and only this key of its details says which it was.
fn thrown_message(error: &NSError) -> Option<String> {
    let message = error.userInfo().objectForKey(&ns("WKJavaScriptExceptionMessage"))?;
    Some(message.downcast::<NSString>().ok()?.to_string())
}

pub fn run_script(web: &WKWebView, body: &str, args: &[(&str, ScriptValue)]) {
    let block = completion::<AnyObject>(|_, error| {
        failure(error, "a script failed");
    });
    send_script(web, body, args, &block);
}

/// `done` gets what the script returned, or the message of its failure.
pub fn call_script(
    web: &WKWebView,
    body: &str,
    args: &[(&str, ScriptValue)],
    done: impl Fn(Result<Option<&AnyObject>, String>) + 'static,
) {
    let block = completion::<AnyObject>(move |result, error| match failure(error, "a script failed") {
        Some(message) => done(Err(message)),
        None => done(Ok(result)),
    });
    send_script(web, body, args, &block);
}

/// A PDF of `rect` of the page, without a background of its own.
pub fn transparent_pdf(web: &WKWebView, rect: NSRect, done: impl Fn(Option<&NSData>) + 'static) {
    // SAFETY: A plain configuration object, created on the main thread.
    let config = unsafe { WKPDFConfiguration::new(web.mtm()) };
    // SAFETY: A rect within the rendered page and a plain flag.
    unsafe {
        config.setRect(rect);
        config.setAllowTransparentBackground(true);
    }
    let block = completion::<NSData>(move |data, error| {
        failure(error, "a PDF of a diagram failed");
        done(data);
    });
    // SAFETY: The configuration is set up above; the handler runs on the main thread.
    unsafe { web.createPDFWithConfiguration_completionHandler(Some(&config), &block) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_thrown_message_comes_from_the_details_of_the_error() {
        let key = ns("WKJavaScriptExceptionMessage");
        let message = obj(ns("Error: bad formula"));
        let details = NSDictionary::from_retained_objects(&[&*key], &[message]);
        // SAFETY: A domain, a number and details of a type the method documents.
        let thrown = unsafe { NSError::errorWithDomain_code_userInfo(&ns("WKErrorDomain"), 4, Some(&details)) };
        assert_eq!(thrown_message(&thrown).as_deref(), Some("Error: bad formula"));
        let other = NSError::new(1, &ns("WKErrorDomain"));
        assert_eq!(thrown_message(&other), None);
    }

    #[test]
    fn the_pages_and_the_rules_let_in_the_scheme_and_no_network() {
        let allowed = |name: &str| {
            OFFLINE_RULES.contains(&format!(
                r#"{{"trigger": {{"url-filter": "^{name}:"}}, "action": {{"type": "ignore-previous-rules"}}}}"#
            ))
        };
        assert!(allowed(scheme::SCHEME) && allowed("data") && allowed("blob") && allowed("about"));
        let block = OFFLINE_RULES.find(r#"{"trigger": {"url-filter": ".*"}, "action": {"type": "block"}}"#);
        assert!(
            block.is_some() && block < OFFLINE_RULES.find("ignore-previous-rules"),
            "the rest is blocked first"
        );
        assert_eq!(OFFLINE_RULES.matches("ignore-previous-rules").count(), 4);
        let pages = [
            include_str!("../../../resources/render.html"),
            include_str!("../../../resources/mathfield.html"),
        ];
        for page in pages {
            let policy = page
                .split(r#"http-equiv="Content-Security-Policy" content=""#)
                .nth(1)
                .and_then(|rest| rest.split('"').next())
                .expect("a policy");
            let own = scheme::SCHEME;
            assert!(
                policy.starts_with(&format!("default-src 'none'; script-src {own}:")),
                "{policy}"
            );
            assert!(
                policy.contains(&format!("font-src data: {own}:")) && policy.contains("connect-src 'none'"),
                "{policy}"
            );
            assert!(!policy.contains("file:") && !policy.contains("http"), "{policy}");
        }
    }

    #[test]
    fn script_arguments_are_plain_values() {
        let args = script_arguments(&[("text", ScriptValue::Text("x")), ("flag", ScriptValue::Flag(true))]);
        let text = args.objectForKey(&ns("text")).expect("text");
        assert_eq!(
            text.downcast_ref::<NSString>().map(|s| s.to_string()).as_deref(),
            Some("x")
        );
        let flag = args.objectForKey(&ns("flag")).expect("flag");
        assert!(flag.downcast_ref::<NSNumber>().is_some_and(|n| n.boolValue()));
    }
}
