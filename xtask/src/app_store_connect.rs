//! Hands the package for the Mac App Store to App Store Connect and App Review, with an API key instead of a browser
//! and Transporter.

use std::cell::RefCell;
use std::io::Write;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::*;

/// The app's record in App Store Connect, "Splat – Markdown Editor".
const STORE_APP_ID: &str = "6832539827";

const API: &str = "https://api.appstoreconnect.apple.com/v1";

/// "What's New" in every language of the store and the version it belongs to, written by hand before `make release`.
const STORE_NOTES: &str = "assets/app-store/whats-new.json";

/// The states in which App Store Connect takes changes to a version.
const EDITABLE: [&str; 4] = [
    "PREPARE_FOR_SUBMISSION",
    "DEVELOPER_REJECTED",
    "REJECTED",
    "METADATA_REJECTED",
];

/// How often and how far apart to ask whether Apple has processed an uploaded build, half an hour in all.
const BUILD_CHECKS: u32 = 60;
const BUILD_PAUSE: Duration = Duration::from_secs(30);

/// Uploads the package `make release` left in `target/`, writes "What's New" in every language and submits the version
/// to App Review. A run that failed on the way can be repeated: it goes on with the version and the build that are there.
/// Once approved, the version waits for `store_publish`.
pub(crate) fn store_submit() -> Result<(), String> {
    let version = version()?;
    require_store_notes(&version)?;
    let connection = Connection::open()?;
    let id = connection.editable_version(&version)?;
    connection.write_notes(&id)?;
    if connection.build_state(&version)?.is_none() {
        connection.upload(&version)?;
    }
    let build = connection.processed_build(&version)?;
    connection.request(
        "PATCH",
        &format!("appStoreVersions/{id}/relationships/build"),
        Some(&reference("builds", &build)),
    )?;
    connection.require_pictures(&id)?;
    connection.submit(&id)?;
    println!("{version} is submitted to App Review; once approved, cargo xtask appstore publish releases it");
    Ok(())
}

/// Releases the approved version in the store, which App Store Connect cannot take back.
pub(crate) fn store_publish() -> Result<(), String> {
    let version = version()?;
    let connection = Connection::open()?;
    let (id, state) = connection
        .store_version(&version)?
        .ok_or_else(|| format!("App Store Connect has no version {version}"))?;
    if state != "PENDING_DEVELOPER_RELEASE" {
        return Err(format!(
            "version {version} is {state}, not approved and waiting for its release"
        ));
    }
    let body = related(
        "appStoreVersionReleaseRequests",
        "",
        &[("appStoreVersion", "appStoreVersions", &id)],
    );
    connection.request("POST", "appStoreVersionReleaseRequests", Some(&body))?;
    println!("{version} is released in the Mac App Store");
    Ok(())
}

/// Stops when `STORE_NOTES` does not belong to `version`, so that no release forgets the store's texts.
pub(crate) fn require_store_notes(version: &str) -> Result<(), String> {
    let written = files::read_to_string(root().join(STORE_NOTES))?;
    match json_string(&written, "version") {
        Some(named) if named == version => Ok(()),
        named => Err(format!(
            "{STORE_NOTES} is for version {}, not {version}; write \"What's New\" for the store in every language",
            named.unwrap_or("unknown")
        )),
    }
}

/// Apple takes a token for at most 20 minutes, less than a build may need, so a long run asks for new ones.
const TOKEN_LASTS: Duration = Duration::from_mins(5);

/// An authorised connection with the token it used last and when that was made.
struct Connection {
    key: String,
    issuer: String,
    token: RefCell<Option<(Instant, String)>>,
}

impl Connection {
    fn open() -> Result<Connection, String> {
        let variable = |name: &str| std::env::var(name).map_err(|_| format!("{name} is not set"));
        Ok(Connection {
            key: variable("APP_STORE_CONNECT_KEY_ID")?,
            issuer: variable("APP_STORE_CONNECT_ISSUER_ID")?,
            token: RefCell::new(None),
        })
    }

    fn altool(&self) -> Command {
        let mut altool = Command::new("xcrun");
        altool.args(["altool", "--api-key", &self.key, "--api-issuer", &self.issuer]);
        altool
    }

    fn token(&self) -> Result<String, String> {
        if let Some((made, token)) = &*self.token.borrow()
            && made.elapsed() < TOKEN_LASTS
        {
            return Ok(token.clone());
        }
        let out = self
            .altool()
            .arg("--generate-jwt")
            .output()
            .map_err(|e| format!("altool: {e}"))?;
        let printed = [out.stdout, out.stderr].concat();
        let token = token_in(&String::from_utf8_lossy(&printed))
            .map(str::to_string)
            .ok_or("altool made no token; is the key in ~/.appstoreconnect/private_keys?")?;
        *self.token.borrow_mut() = Some((Instant::now(), token.clone()));
        Ok(token)
    }

    /// Sends a request and returns the answer. The token goes to curl on its standard input, as every program on the Mac
    /// can read its arguments.
    fn request(&self, method: &str, path: &str, body: Option<&str>) -> Result<String, String> {
        let sent = target_dir().join("app-store-request.json");
        let mut curl = Command::new("curl");
        curl.args(["--silent", "--show-error", "--globoff", "--max-time", "120"])
            .args(["--request", method, "--config", "-"])
            .args(["--write-out", "\n%{http_code}"]);
        if let Some(body) = body {
            files::write(&sent, format!("{{\"data\":{body}}}"))?;
            curl.args(["--header", "Content-Type: application/json", "--data-binary"])
                .arg(format!("@{}", sent.display()));
        }
        curl.arg(format!("{API}/{path}"));
        let header = format!("header = \"Authorization: Bearer {}\"\n", self.token()?);
        let answer = fed(&mut curl, &header)?;
        let (answer, status) = answer.rsplit_once('\n').ok_or("curl printed no status")?;
        if status.starts_with('2') {
            Ok(answer.to_string())
        } else {
            Err(format!("{method} {path}: status {status}\n{answer}"))
        }
    }

    /// What `filter` finds in the answer to a GET of `path`, a line each.
    fn read(&self, path: &str, filter: &str) -> Result<Vec<String>, String> {
        jq(&self.request("GET", path, None)?, filter)
    }

    /// ID and state of `version` in the store.
    fn store_version(&self, version: &str) -> Result<Option<(String, String)>, String> {
        let path =
            format!("apps/{STORE_APP_ID}/appStoreVersions?filter[platform]=MAC_OS&filter[versionString]={version}");
        let found = self.read(&path, r#".data[] | "\(.id) \(.attributes.appVersionState)""#)?;
        Ok(found.first().and_then(|line| line.split_once(' ')).map(owned))
    }

    /// The ID of `version`, created if need be: it takes over all texts and screenshots of the one before.
    fn editable_version(&self, version: &str) -> Result<String, String> {
        if let Some((id, state)) = self.store_version(version)? {
            return if EDITABLE.contains(&state.as_str()) {
                Ok(id)
            } else {
                Err(format!("version {version} is already {state} in App Store Connect"))
            };
        }
        let attributes = format!(r#""platform":"MAC_OS","versionString":"{version}","releaseType":"MANUAL""#);
        let body = related("appStoreVersions", &attributes, &[("app", "apps", STORE_APP_ID)]);
        let made = self.request("POST", "appStoreVersions", Some(&body))?;
        only(jq(&made, ".data.id")?)
    }

    /// ID and language of the texts of the version `id`.
    fn localizations(&self, id: &str) -> Result<Vec<(String, String)>, String> {
        let path = format!("appStoreVersions/{id}/appStoreVersionLocalizations?limit=200");
        let lines = self.read(&path, r#".data[] | "\(.id) \(.attributes.locale)""#)?;
        Ok(lines
            .iter()
            .filter_map(|line| line.split_once(' '))
            .map(owned)
            .collect())
    }

    fn write_notes(&self, id: &str) -> Result<(), String> {
        let notes = files::read_to_string(root().join(STORE_NOTES))?;
        let localizations = self.localizations(id)?;
        let mut in_store: Vec<_> = localizations.iter().map(|(_, locale)| locale.clone()).collect();
        let mut written = jq(&notes, ".texts | keys[]")?;
        in_store.sort();
        written.sort();
        if in_store != written {
            return Err(format!("the store has {in_store:?}, but {STORE_NOTES} {written:?}"));
        }
        for (localization, locale) in &localizations {
            let body = only(jq(
                &notes,
                &format!(
                    r#"{{type: "appStoreVersionLocalizations", id: "{localization}", attributes: {{whatsNew: .texts["{locale}"]}}}}"#
                ),
            )?)?;
            self.request(
                "PATCH",
                &format!("appStoreVersionLocalizations/{localization}"),
                Some(&body),
            )?;
        }
        println!("wrote What's New in {} languages", localizations.len());
        Ok(())
    }

    fn upload(&self, version: &str) -> Result<(), String> {
        let package = target_dir().join(format!("{APP}-{version}.pkg"));
        if !package.is_file() {
            return Err(format!(
                "{} is missing; cargo xtask appstore builds it",
                package.display()
            ));
        }
        for step in ["--validate-app", "--upload-package"] {
            run(self.altool().arg(step).arg(&package))?;
        }
        Ok(())
    }

    /// ID and processing state of the uploaded build of `version`.
    fn build_state(&self, version: &str) -> Result<Option<(String, String)>, String> {
        let path = format!("builds?filter[app]={STORE_APP_ID}&filter[version]={version}");
        let found = self.read(&path, r#".data[] | "\(.id) \(.attributes.processingState)""#)?;
        Ok(found.first().and_then(|line| line.split_once(' ')).map(owned))
    }

    /// The ID of the build once Apple has processed it.
    fn processed_build(&self, version: &str) -> Result<String, String> {
        println!("waiting for Apple to process the build, usually a few minutes");
        for _ in 0..BUILD_CHECKS {
            match self.build_state(version)? {
                Some((id, state)) if state == "VALID" => return Ok(id),
                Some((_, state)) if state != "PROCESSING" => {
                    return Err(format!("Apple calls the build of {version} {state}"));
                }
                _ => std::thread::sleep(BUILD_PAUSE),
            }
        }
        Err(format!(
            "Apple is still processing the build of {version}; run this again later"
        ))
    }

    /// A screenshot that never finished uploading keeps App Review from taking the version.
    fn require_pictures(&self, id: &str) -> Result<(), String> {
        for (localization, locale) in self.localizations(id)? {
            let path = format!("appStoreVersionLocalizations/{localization}/appScreenshotSets?include=appScreenshots");
            let states = self.read(&path, ".included[]?.attributes.assetDeliveryState.state")?;
            if states.is_empty() || states.iter().any(|state| state != "COMPLETE") {
                return Err(format!("screenshots for {locale}: {states:?}"));
            }
        }
        Ok(())
    }

    fn submit(&self, id: &str) -> Result<(), String> {
        let path = format!("apps/{STORE_APP_ID}/reviewSubmissions?filter[state]=READY_FOR_REVIEW");
        let open = self.read(&path, ".data[].id")?;
        let submission = if let Some(open) = open.into_iter().next() {
            open
        } else {
            let body = related(
                "reviewSubmissions",
                r#""platform":"MAC_OS""#,
                &[("app", "apps", STORE_APP_ID)],
            );
            only(jq(
                &self.request("POST", "reviewSubmissions", Some(&body))?,
                ".data.id",
            )?)?
        };
        if self
            .read(&format!("reviewSubmissions/{submission}/items"), ".data[].id")?
            .is_empty()
        {
            let body = related(
                "reviewSubmissionItems",
                "",
                &[
                    ("reviewSubmission", "reviewSubmissions", &submission),
                    ("appStoreVersion", "appStoreVersions", id),
                ],
            );
            self.request("POST", "reviewSubmissionItems", Some(&body))?;
        }
        let body = format!(r#"{{"type":"reviewSubmissions","id":"{submission}","attributes":{{"submitted":true}}}}"#);
        self.request("PATCH", &format!("reviewSubmissions/{submission}"), Some(&body))?;
        Ok(())
    }
}

fn owned((a, b): (&str, &str)) -> (String, String) {
    (a.to_string(), b.to_string())
}

fn reference(kind: &str, id: &str) -> String {
    format!(r#"{{"type":"{kind}","id":"{id}"}}"#)
}

/// A new resource with its attributes and the resources it belongs to, each as name, type and ID.
fn related(kind: &str, attributes: &str, to: &[(&str, &str, &str)]) -> String {
    let relationships: Vec<String> = to
        .iter()
        .map(|(name, kind, id)| format!(r#""{name}":{{"data":{}}}"#, reference(kind, id)))
        .collect();
    format!(
        r#"{{"type":"{kind}","attributes":{{{attributes}}},"relationships":{{{}}}}}"#,
        relationships.join(",")
    )
}

/// The token among the lines altool prints around it.
fn token_in(printed: &str) -> Option<&str> {
    printed
        .split_whitespace()
        .find(|word| word.starts_with("eyJ") && word.split('.').count() == 3)
}

fn only(lines: Vec<String>) -> Result<String, String> {
    match <[String; 1]>::try_from(lines) {
        Ok([line]) => Ok(line),
        Err(lines) => Err(format!("one answer expected, not {lines:?}")),
    }
}

fn jq(json: &str, filter: &str) -> Result<Vec<String>, String> {
    let printed = fed(
        Command::new("jq").args(["--raw-output", "--compact-output", filter]),
        json,
    )?;
    Ok(printed.lines().map(str::to_string).collect())
}

/// What `cmd` prints with `input` on its standard input.
fn fed(cmd: &mut Command, input: &str) -> Result<String, String> {
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| format!("{cmd:?}: {e}"))?;
    let mut stdin = child.stdin.take().ok_or("a program without standard input")?;
    let input = input.to_string();
    let writer = std::thread::spawn(move || stdin.write_all(input.as_bytes()));
    let out = child.wait_with_output().map_err(|e| format!("{cmd:?}: {e}"))?;
    interrupted()?;
    writer
        .join()
        .map_err(|_| "writing the input panicked")?
        .map_err(|e| format!("{cmd:?}: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(format!("{cmd:?} failed with {}", out.status))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whats_new_is_there_in_every_language_and_names_no_trademark_of_apple() {
        let notes = files::read_to_string(root().join(STORE_NOTES)).unwrap();
        let screenshots = files::read_dir(root().join("assets/app-store"))
            .unwrap()
            .flatten()
            .filter(|entry| entry.path().extension().is_some_and(|e| e == "jpg"))
            .count();
        let texts = jq(&notes, ".texts[] | @json").unwrap();
        assert_eq!(texts.len(), screenshots);
        for text in texts {
            // App Review refused 1.0.13 for "Mac" in its texts (guideline 5.2.5); 4000 characters is the store's limit.
            for word in ["Mac", "Apple", "Xcode", "AppKit", "VoiceOver"] {
                assert!(!text.contains(word), "{word} in {text}");
            }
            assert!((10..=4000).contains(&text.chars().count()), "{text}");
        }
    }

    #[test]
    fn a_request_names_what_a_resource_belongs_to() {
        let body = related("a", r#""x":1"#, &[("b", "bs", "1"), ("c", "cs", "2")]);
        let ids = jq(
            &body,
            "[.type, .attributes.x, .relationships.b.data.type, .relationships.c.data.id] | @csv",
        );
        assert_eq!(ids.unwrap(), [r#""a",1,"bs","2""#]);
        assert_eq!(jq(&related("a", "", &[]), ".attributes | length").unwrap(), ["0"]);
    }

    #[test]
    fn the_token_is_found_among_what_altool_prints() {
        assert_eq!(token_in("Generated JWT:\neyJh.eyJp.c2ln\n"), Some("eyJh.eyJp.c2ln"));
        assert_eq!(token_in("error: no key"), None);
    }

    #[test]
    fn one_answer_is_one_line() {
        assert_eq!(only(vec!["a".into()]).unwrap(), "a");
        assert!(only(vec![]).is_err());
    }
}
