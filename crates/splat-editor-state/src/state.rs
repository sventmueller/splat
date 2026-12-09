//! What the controller knows about the document, derived from the source text, and every way that knowledge changes.
//! Its fields are private, so nothing outside this file can leave it half done; no view is touched here, which keeps it
//! testable without a window.

use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use crate::lanes::{contained, free_in_background};
use crate::markdown::commands::Pending;
use crate::markdown::doc::Doc;
use crate::markdown::doc::Splice;
use crate::markdown::highlight::{Style, changed_region, changed_region_in};
use crate::markdown::incremental::{Parsed, parse_and_color, parse_shared_and_color, reparse_part_and_color};
use crate::markdown::text::{Byte, TextAt, U16, line_start, shifted, signed, utf16_len};
use crate::preview::bridge::Bridge;
use crate::preview::layout::ParaKind;
use crate::preview::layout::{
    ItemMarker, Layout, Resolver, TopBlock, caret_shapes_layout, layout, relayout, reusable, reusable_behind_caret,
};
use crate::preview::map::Index;
use crate::preview::map::Shown;
use crate::sync::{BlockDiff, Blocks, Snapshot};

/// Where one top-level block stands in the source and in the preview, as UTF-16 ranges, for keeping their scroll
/// positions in step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScrollSpan {
    /// The start and end of the block in the source view.
    pub source: (usize, usize),
    /// The start and end of the block in the preview view.
    pub preview: (usize, usize),
}

#[cfg(feature = "selftest")]
impl ScrollSpan {
    /// Where the block ends in the source view.
    pub fn source_end(&self) -> usize {
        self.source.1
    }
}

/// Why the editor redraws although the source text did not change.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Invalidate {
    /// The whole text was replaced, e.g. after loading or reverting.
    Text,
    /// The fonts changed.
    Zoom,
    /// Light and dark appearance switched.
    Appearance,
    /// The preview no longer matches what the controller knows, e.g. after an edit it could not follow.
    Preview,
    /// Rendered formulas or diagrams arrived.
    Arrivals,
    /// A setting changed what the preview shows for the same text.
    Layout,
}

/// What the next update rebuilds although the source text is unchanged.
#[derive(Default, Clone, Copy)]
struct Stale {
    /// The syntax colors of the whole source.
    colors: bool,
    /// The layout, which may now show rendered formulas, diagrams or images.
    layout: bool,
}

type Spans = Arc<Vec<(Range<Byte>, Style)>>;

/// Up to this many bytes, typing in the source parses around the edit right away, in about 8 ms. Above, that would eat
/// into the frame the keystroke itself needs, and everything is parsed in the background.
const PARTS_ON_MAIN_UP_TO: usize = 2 << 20;

/// What the preview view shows for the text; only blocks can be edited.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PreviewMode {
    /// The blocks of the text.
    #[default]
    Shows,
    /// Parsing or laying out this text panicked; the preview says so, and the text stays editable in the source.
    Failed,
    /// The text stays plain from its size on.
    TooLarge,
}

/// What the controller knows about the document: the parsed text, its layout and what the preview view shows of it.
#[derive(Default)]
pub struct State {
    version: u64,
    /// Shared with the background thread while it copies the tree to parse the next text from.
    doc: Arc<Doc>,
    layout: Layout,
    index: Index,
    blocks: Blocks,
    caret: Option<Byte>,
    macros: Arc<str>,
    zoom: f64,
    /// Preview range (before the change) the user edited directly, and the length delta.
    dirty_preview: Option<(Range<Shown>, isize)>,
    rendered_dark: Option<bool>,
    stale: Stale,
    /// Styles for the next typed text, valid while the source still equals the stored text.
    pending: Option<(Pending, String)>,
    /// Syntax colors currently applied to the source view.
    spans: Spans,
    /// Source and preview UTF-16 ranges of every top-level block, for scroll synchronisation; built on first use.
    scroll_spans: Option<Rc<Vec<ScrollSpan>>>,
    mode: PreviewMode,
    /// Parsing this text panicked; unlike a failed layout, only another text can end that.
    parse_failed: bool,
    /// What the last partial parse changed, with the versions of the tree before and after it.
    spliced: Option<(u64, u64, Splice)>,
}

/// What the preview needs after an update.
enum PreviewWork<'a> {
    Keep,
    /// The preview is hidden; it is laid out once it shows again.
    Postpone,
    Lay(LayoutSource<'a>),
}

enum LayoutSource<'a> {
    /// The layout the background thread computed for this text, without a caret.
    Background(Layout, Index),
    /// The previous layout, with the blocks outside the changed ones taken over.
    Partial(&'a Splice),
    /// The previous layout, with only the block of the caret that moved laid out anew.
    AroundCaret,
    Full,
}

/// What `preview_work` decides on.
struct PreviewFacts<'a> {
    text_changed: bool,
    caret_moved: bool,
    /// The caret stood or stands where it changes what the layout shows.
    caret_shapes: bool,
    /// The user edited the preview itself, so it no longer shows what its blocks say.
    preview_edited: bool,
    shows_blocks: bool,
    /// Formulas or images that arrived meanwhile change blocks the text did not touch.
    stale_layout: bool,
    visible: bool,
    has_caret: bool,
    background_layout: Option<(Layout, Index)>,
    partial_parse: Option<&'a Splice>,
}

fn preview_work(f: PreviewFacts<'_>) -> PreviewWork<'_> {
    let PreviewFacts {
        text_changed,
        caret_moved,
        caret_shapes,
        preview_edited,
        shows_blocks,
        stale_layout,
        visible,
        has_caret,
        mut background_layout,
        partial_parse,
    } = f;
    let only_the_caret = !text_changed && !preview_edited && shows_blocks && !stale_layout;
    let work = if only_the_caret && (!caret_moved || !caret_shapes) {
        PreviewWork::Keep
    } else if !visible && !preview_edited {
        PreviewWork::Postpone
    } else {
        match (background_layout.take_if(|_| !has_caret), partial_parse) {
            (Some((layout, index)), _) => PreviewWork::Lay(LayoutSource::Background(layout, index)),
            (None, Some(splice)) if !stale_layout => PreviewWork::Lay(LayoutSource::Partial(splice)),
            _ if only_the_caret => PreviewWork::Lay(LayoutSource::AroundCaret),
            _ => PreviewWork::Lay(LayoutSource::Full),
        }
    };
    if background_layout.is_some() {
        free_in_background(background_layout);
    }
    work
}

/// What the views say when an update starts.
#[derive(Clone, Copy)]
pub struct ViewFacts {
    /// Where the source caret stands, while the preview has the focus and shows it.
    pub caret_at: Option<U16>,
    /// The preview is not collapsed.
    pub visible: bool,
    /// The current length of the preview text.
    pub shown_len: usize,
    /// The views show the dark appearance.
    pub dark: bool,
}

/// What the background thread made of a text.
pub struct Background {
    /// The tree and the syntax colours.
    pub parsed: Parsed,
    /// Laid out if the preview showed, without a caret.
    pub layout: Option<(Layout, Index)>,
    /// Parsing or laying out panicked.
    pub failed: bool,
    /// The version of the tree that only a part of the text was parsed from; `None` after a full parse.
    pub base: Option<u64>,
}

/// What the background thread parses the next text from: the tree, colours and layout of the text the state holds.
pub struct ParseBase {
    doc: Arc<Doc>,
    spans: Spans,
    /// The layout of that tree, if it is up to date, with the caret it was laid out for.
    layout: Option<(Layout, Option<Byte>)>,
}

/// Parses `text` and lays it out if `resolver` is given, on the background thread: around the change from the text of
/// `base` where that gives what a full parse gives, otherwise all of it. `None` once `current` says a newer text waits.
pub fn parse_in_background(
    base: ParseBase,
    text: Arc<str>,
    resolver: Option<&dyn Resolver>,
    current: impl Fn() -> bool,
) -> Option<Background> {
    if !current() {
        return None;
    }
    let ParseBase { doc, spans, layout } = base;
    let version = doc.version();
    // The tree is copied, not taken: the main thread goes on reading it until this result arrives.
    let partial = contained(|| {
        panic_if_a_test_asks();
        match reparse_part_and_color(doc.copied(), &spans, &text) {
            Ok(parsed) => Some(parsed),
            Err(old) => {
                free_in_background(old);
                None
            }
        }
    })
    .flatten();
    drop(doc);
    let base = partial.as_ref().map(|_| version);
    let (parsed, mut failed) = match partial {
        Some(parsed) => (parsed, false),
        None => match contained(|| parse_shared_and_color(text.clone())) {
            Some(parsed) => (parsed, false),
            None => (Parsed::failed(text), true),
        },
    };
    // A newer text is waiting; the layout of this one would be thrown away.
    if !current() {
        free_in_background((parsed, layout));
        return None;
    }
    let layout = resolver.map(|resolver| {
        let laid = match (&parsed.splice, layout) {
            (Some(splice), Some((old, old_caret))) if !parsed.doc.is_too_large() && old.doc_version == version => {
                let reuse = reusable(splice, &parsed.doc, old_caret);
                contained(|| relayout(&parsed.doc, resolver, None, old, &reuse))
            }
            (_, old) => {
                free_in_background(old);
                laid_out(&parsed.doc, resolver, None)
            }
        };
        failed |= laid.is_none();
        let laid = laid.unwrap_or_else(|| Layout::nothing_of(&parsed.doc));
        let index = Index::new(&laid);
        (laid, index)
    });
    Some(Background {
        parsed,
        layout,
        failed,
        base,
    })
}

/// What the views need after the state advanced.
#[must_use]
pub struct Update {
    /// The syntax colours to change in the source, if any.
    pub recolor: Option<Recolor>,
    /// What the preview view has to change, if anything.
    pub preview: Option<PreviewChange>,
    /// The update took over a new text.
    pub text_changed: bool,
    /// The preview last showed the other appearance.
    pub appearance_switched: bool,
}

/// How the preview view gets to show the new layout.
pub struct PreviewChange {
    /// The changed blocks, of which the first stands at `diff.prefix`.
    pub blocks: Vec<Arc<TopBlock>>,
    /// Which of the shown blocks the changed ones replace.
    pub diff: BlockDiff,
    /// What the preview shows for the text.
    pub mode: PreviewMode,
    /// The zoom the blocks are laid out at.
    pub zoom: f64,
}

/// The colors of the source to change after a new parse.
pub struct Recolor {
    /// The text the source view was coloured for.
    pub old_text: Arc<str>,
    /// The colours it has.
    pub old_spans: Spans,
    /// The text it holds now.
    pub text: Arc<str>,
    /// The colours of that text.
    pub spans: Spans,
    /// Where the colours of `text` can differ from those the view has: all of it when the old ones are stale.
    pub region: Range<Byte>,
    /// The start of the line that holds the start of `region`, with its position in the source view.
    pub anchor: (Byte, U16),
}

/// Where the colours of `text` can differ from those of `old_text`: from the window of a partial parse that kept the
/// colours outside it, or by comparing them all.
fn recolored(
    old_text: &str,
    old_spans: &[(Range<Byte>, Style)],
    text: &str,
    spans: &[(Range<Byte>, Style)],
    kept: Option<(Range<Byte>, isize)>,
) -> Range<Byte> {
    if old_text.is_empty() && old_spans.is_empty() {
        return Byte::new(0)..text.end();
    }
    kept.and_then(|(window, delta)| changed_region_in(old_text, old_spans, text, spans, &window, delta))
        .unwrap_or_else(|| changed_region(old_text, old_spans, text, spans))
}

/// Whether `splice` can describe the change from `old_text` to `text`, as far as that shows without comparing them.
fn splices(splice: &Splice, old_text: &str, text: &str) -> bool {
    let window = &splice.window;
    signed(text.len()) - signed(old_text.len()) == splice.delta
        && window.start <= window.end
        && window.end <= text.end()
        && splice.behind <= text.end()
        && shifted(window.end, -splice.delta) <= old_text.end()
}

/// The layout of a text, which has none when it stays plain; `None` if it panicked.
pub fn laid_out(doc: &Doc, resolver: &dyn Resolver, caret: Option<Byte>) -> Option<Layout> {
    if doc.is_too_large() {
        return Some(Layout::nothing_of(doc));
    }
    contained(|| layout(doc, resolver, caret))
}

fn mode_of(failed: bool, doc: &Doc) -> PreviewMode {
    if failed {
        PreviewMode::Failed
    } else if doc.is_too_large() {
        PreviewMode::TooLarge
    } else {
        PreviewMode::Shows
    }
}

#[cfg(test)]
thread_local! {
    static PARSING_PANICS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// A test's way into the panics that `contained` is there for.
fn panic_if_a_test_asks() {
    #[cfg(test)]
    assert!(!PARSING_PANICS.get(), "a test asked for this panic");
}

impl State {
    /// The state of an empty document at the zoom of 1.
    pub fn new() -> State {
        State {
            zoom: 1.0,
            ..State::default()
        }
    }

    /// The text the state was computed from.
    pub fn text(&self) -> &str {
        self.doc.text()
    }

    /// The version of the source text the state was computed from.
    pub fn version(&self) -> u64 {
        self.version
    }

    /// The parsed text.
    pub fn doc(&self) -> &Doc {
        &self.doc
    }

    /// What the background thread needs to parse a newer text from this one; the layout only while it fits the tree.
    pub fn parse_base(&self) -> ParseBase {
        let fits = !self.stale.layout && !self.preview_is_behind();
        ParseBase {
            doc: self.doc.clone(),
            spans: self.spans.clone(),
            layout: fits.then(|| {
                let layout = Layout {
                    blocks: self.layout.blocks.clone(),
                    doc_version: self.layout.doc_version,
                };
                (layout, self.caret)
            }),
        }
    }

    /// The layout of the preview.
    pub fn layout(&self) -> &Layout {
        &self.layout
    }

    /// Where the paragraphs of the layout start in the preview text.
    pub fn index(&self) -> &Index {
        &self.index
    }

    /// The blocks the preview view shows.
    pub fn blocks(&self) -> &Blocks {
        &self.blocks
    }

    /// What the formulas of the document define for each other, as of the last request for them.
    pub fn macros(&self) -> Arc<str> {
        self.macros.clone()
    }

    /// Remembers what the formulas define, as a request for them found it.
    pub fn set_macros(&mut self, macros: Arc<str>) {
        self.macros = macros;
    }

    /// The caret the layout was made for, while the preview has the focus.
    pub fn caret(&self) -> Option<Byte> {
        self.caret
    }

    /// The zoom of both views.
    pub fn zoom(&self) -> f64 {
        self.zoom
    }

    /// Whether the preview last showed the dark appearance; `None` before it showed anything.
    pub fn rendered_dark(&self) -> Option<bool> {
        self.rendered_dark
    }

    /// The styles for the next typed text, with the text they were set for.
    pub fn pending(&self) -> Option<&(Pending, String)> {
        self.pending.as_ref()
    }

    /// What the preview shows for the text.
    pub fn preview_mode(&self) -> PreviewMode {
        self.mode
    }

    /// Whether the next update lays the preview out anew although the text stayed.
    pub fn stale_layout(&self) -> bool {
        self.stale.layout
    }

    /// Where the paragraph of the footnote called `name` starts in the preview, and its length.
    pub fn footnote_paragraph(&self, name: &str) -> Option<(Shown, usize)> {
        self.index
            .paras
            .iter()
            .enumerate()
            .find(|(i, _)| {
                let marker = &self.index.para(&self.layout, *i).style.marker;
                matches!(marker, Some(ItemMarker::Footnote(n, _)) if &**n == name)
            })
            .map(|(_, paragraph)| (paragraph.start, paragraph.len))
    }

    /// The state was computed from the text `snap` holds; equal versions save comparing the texts.
    pub fn is_current(&self, snap: &Snapshot) -> bool {
        self.version == snap.version || self.doc.text() == snap.text
    }

    /// The text `snap` holds, for what keeps it beyond the loan: the tree's without a copy while the state is current for
    /// it, else a copy.
    pub fn shared_text_of(&self, snap: &Snapshot) -> Arc<str> {
        if self.is_current(snap) {
            self.doc.shared_text()
        } else {
            Arc::from(snap.text.as_str())
        }
    }

    /// The layout and what the view shows are of an older text, after an edit while the preview was hidden.
    pub fn preview_is_behind(&self) -> bool {
        self.layout.doc_version != self.doc.version()
    }

    /// Marks what `why` made outdated.
    pub fn invalidate(&mut self, why: Invalidate) {
        match why {
            Invalidate::Text | Invalidate::Zoom | Invalidate::Appearance => {
                self.stale.colors = true;
                self.blocks.forget();
                self.dirty_preview = None;
            }
            Invalidate::Preview => {
                self.blocks.forget();
                self.dirty_preview = None;
            }
            Invalidate::Layout => {
                self.stale.layout = true;
                self.blocks.forget();
                self.dirty_preview = None;
            }
            Invalidate::Arrivals => self.stale.layout = true,
        }
        if why == Invalidate::Text {
            self.pending = None;
        }
    }

    /// Renders those shown blocks again that `arrived` says show a picture that just came in; whether there are any.
    pub fn mark_arrived(&mut self, arrived: impl Fn(&TopBlock) -> bool) -> bool {
        if self.blocks.placeholders.len() != self.layout.blocks.len() {
            return false;
        }
        let mut any = false;
        for (i, block) in self.layout.blocks.iter().enumerate() {
            if arrived(block) {
                self.blocks.placeholders[i] = true;
                any = true;
            }
        }
        any
    }

    /// The given blocks went into the preview view rendered; whether placeholders are left in `window`.
    pub fn rendered(&mut self, done: &[usize], window: Range<usize>) -> bool {
        let placeholders = &mut self.blocks.placeholders;
        for &i in done {
            placeholders[i] = false;
        }
        placeholders[window].iter().any(|p| *p)
    }

    /// Takes over a new zoom; `invalidate` says what it makes outdated.
    pub fn set_zoom(&mut self, zoom: f64) {
        self.zoom = zoom;
    }

    /// Forgets the styles for the next typed text.
    pub fn clear_pending(&mut self) {
        self.pending = None;
    }

    /// Sets the styles for the next typed text, with the text they are for.
    pub fn set_pending(&mut self, pending: Option<(Pending, String)>) {
        self.pending = pending;
    }

    /// The user edited the preview itself.
    pub fn note_preview_edit(&mut self, dirty: (Range<Shown>, isize)) {
        self.dirty_preview = Some(dirty);
    }

    /// The places of the blocks for the scroll sync, if they were computed for this layout.
    pub fn scroll_spans(&self) -> Option<Rc<Vec<ScrollSpan>>> {
        self.scroll_spans.clone()
    }

    /// Keeps the places of the blocks until the layout changes.
    pub fn remember_scroll_spans(&mut self, spans: Rc<Vec<ScrollSpan>>) {
        self.scroll_spans = Some(spans);
    }

    /// Brings everything known about the document in line with the text of `snap`, parsing it here unless the
    /// background thread did: doc, layout, index and blocks belong together again when this returns. `resolver` says
    /// what is rendered already, for the text it is given.
    pub fn advance<R: Resolver>(
        &mut self,
        snap: &Snapshot,
        views: ViewFacts,
        background: Option<Background>,
        resolver: impl FnOnce(&str) -> R,
    ) -> Update {
        let (parsed, layout_done) = match background {
            Some(mut background) => {
                self.parse_failed = background.failed;
                // What changed was measured against another tree than the one here, after an update in between.
                if background.base != Some(self.doc.version()) {
                    background.parsed.splice = None;
                }
                (Some(background.parsed), background.layout)
            }
            None if self.is_current(snap) => (None, None),
            None => (Some(self.parse(&snap.text)), None),
        };
        self.apply_result(snap, views, parsed, layout_done, resolver)
    }

    /// Like `advance`, if a text of moderate size can be parsed around its edit right away; else `None`, and the next
    /// update parses all of it.
    pub fn advance_in_part<R: Resolver>(
        &mut self,
        snap: &Snapshot,
        views: ViewFacts,
        resolver: impl FnOnce(&str) -> R,
    ) -> Option<Update> {
        // Something that must be rebuilt as a whole anyway would make the part wasted work.
        let whole = self.stale.colors || (views.visible && self.stale.layout);
        if whole || snap.text.len() > PARTS_ON_MAIN_UP_TO || self.is_current(snap) {
            return None;
        }
        let parsed = self.parse_part(&snap.text)?;
        self.parse_failed = false;
        Some(self.apply_result(snap, views, Some(parsed), None, resolver))
    }

    /// Parses `new_text` around the edit; `None` when its neighbours would not stay the same. A panic takes the tree
    /// apart, and commands must not find it empty, so it is read anew then.
    fn parse_part(&mut self, new_text: &str) -> Option<Parsed> {
        let in_step = !self.preview_is_behind();
        let doc = self.blocks_to_parse();
        let spans = &self.spans;
        let parsed = contained(|| {
            panic_if_a_test_asks();
            reparse_part_and_color(doc, spans, new_text)
        });
        match parsed {
            Some(Ok(parsed)) => Some(parsed),
            Some(Err(doc)) => {
                self.doc = Arc::new(*doc);
                None
            }
            None => {
                let text = self.doc.shared_text();
                self.doc = Arc::new(
                    contained(|| parse_shared_and_color(text.clone()).doc).unwrap_or_else(|| Parsed::failed(text).doc),
                );
                if in_step {
                    self.layout.doc_version = self.doc.version();
                }
                None
            }
        }
    }

    /// The blocks to parse the next text from, which leaves the text here. A copy while the background thread still
    /// holds the tree.
    fn blocks_to_parse(&mut self) -> Doc {
        match Arc::get_mut(&mut self.doc) {
            Some(doc) => doc.split_off_blocks(),
            None => self.doc.copied(),
        }
    }

    /// Parses `new_text`, around the edit where that is possible.
    fn parse(&mut self, new_text: &str) -> Parsed {
        let doc = self.blocks_to_parse();
        let spans = &self.spans;
        let parsed = contained(|| {
            panic_if_a_test_asks();
            // Freeing a large document tree takes long enough to be felt while typing.
            reparse_part_and_color(doc, spans, new_text).unwrap_or_else(|old| {
                free_in_background(old);
                parse_and_color(new_text)
            })
        });
        self.parse_failed = parsed.is_none();
        parsed.unwrap_or_else(|| Parsed::failed(new_text.into()))
    }

    fn apply_result<R: Resolver>(
        &mut self,
        snap: &Snapshot,
        views: ViewFacts,
        parsed: Option<Parsed>,
        layout_done: Option<(Layout, Index)>,
        resolver: impl FnOnce(&str) -> R,
    ) -> Update {
        let text_changed = parsed.is_some();
        let splice = parsed.as_ref().and_then(|p| p.splice.clone());
        let recolor = self.apply_parse(snap, parsed);
        let appearance_switched = self.rendered_dark != Some(views.dark);
        let caret = views.caret_at.map(|at| snap.byte_at(at));
        let preview = self.lay_out(views, caret, text_changed, layout_done, splice.as_ref(), resolver);
        Update {
            recolor,
            preview,
            text_changed,
            appearance_switched,
        }
    }

    /// Takes over a new parse result for the text of `snap`; what to recolor, unless nothing changed.
    fn apply_parse(&mut self, snap: &Snapshot, parsed: Option<Parsed>) -> Option<Recolor> {
        self.version = snap.version;
        let all = std::mem::take(&mut self.stale.colors);
        let old = parsed.map(|parsed| {
            let Parsed {
                doc,
                spans,
                splice,
                kept_colors,
            } = parsed;
            let old_doc = std::mem::replace(&mut self.doc, Arc::new(doc));
            let old_text = old_doc.shared_text();
            debug_assert!(
                splice.as_ref().is_none_or(|s| splices(s, &old_text, self.doc.text())),
                "a splice of another text"
            );
            let kept = splice
                .as_ref()
                .filter(|_| kept_colors)
                .map(|s| (s.window.clone(), s.delta));
            self.spliced = splice.map(|s| (old_doc.version(), self.doc.version(), s));
            // Freeing a large document tree takes long enough to be felt while typing.
            free_in_background(old_doc);
            (old_text, std::mem::replace(&mut self.spans, Arc::new(spans)), kept)
        });
        let (old_text, old_spans, kept) = match old {
            Some(old) if !all => old,
            None if !all => return None,
            _ => (Arc::default(), Arc::default(), None),
        };
        let text = self.doc.shared_text();
        let region = recolored(&old_text, &old_spans, &text, &self.spans, kept);
        let line = line_start(&text, region.start);
        // The copy counts from where its last edit lies, which holds for its own text only.
        let position = if snap.text.len() == text.len() {
            snap.u16_at(line)
        } else {
            U16::new(utf16_len(text.upto(line)))
        };
        Some(Recolor {
            old_text,
            old_spans,
            text,
            spans: self.spans.clone(),
            region,
            anchor: (line, position),
        })
    }

    /// The tree the current one was made from by a partial parse, by its version, and what that parse changed; `None`
    /// when the current tree came from a full parse.
    pub fn splice(&self) -> Option<(u64, &Splice)> {
        let (from, to, splice) = self.spliced.as_ref()?;
        (*to == self.doc.version()).then_some((*from, splice))
    }

    /// Lays out the text and finds the blocks that changed; `None` when the preview stays as it is.
    fn lay_out<R: Resolver>(
        &mut self,
        views: ViewFacts,
        caret: Option<Byte>,
        text_changed: bool,
        layout_done: Option<(Layout, Index)>,
        splice: Option<&Splice>,
        resolver: impl FnOnce(&str) -> R,
    ) -> Option<PreviewChange> {
        let stale_layout = std::mem::take(&mut self.stale.layout);
        let shapes = |caret: Option<Byte>| caret.is_some_and(|c| caret_shapes_layout(self.doc.text(), c));
        let caret_moved = caret != self.caret;
        let work = preview_work(PreviewFacts {
            text_changed,
            caret_moved,
            caret_shapes: caret_moved && (shapes(caret) || shapes(self.caret)),
            preview_edited: self.dirty_preview.is_some(),
            shows_blocks: !self.blocks.keys.is_empty(),
            stale_layout,
            visible: views.visible,
            has_caret: caret.is_some(),
            background_layout: layout_done,
            partial_parse: splice,
        });
        let source = match work {
            PreviewWork::Keep => {
                self.caret = caret;
                return None;
            }
            PreviewWork::Postpone => {
                // Showing the preview again lays it out anew.
                self.caret = None;
                self.stale.layout = true;
                self.scroll_spans = None;
                return None;
            }
            PreviewWork::Lay(source) => source,
        };
        let old_caret = std::mem::replace(&mut self.caret, caret);
        let images = resolver(self.doc.text());
        let (layout, index) = match source {
            LayoutSource::Background(done, index) => (Some(done), Some(index)),
            LayoutSource::Partial(splice) => {
                let old = std::mem::take(&mut self.layout);
                let reuse = reusable(splice, &self.doc, old_caret);
                (contained(|| relayout(&self.doc, &images, caret, old, &reuse)), None)
            }
            LayoutSource::AroundCaret => {
                let old = std::mem::take(&mut self.layout);
                let reuse = reusable_behind_caret(&self.doc, old_caret);
                (contained(|| relayout(&self.doc, &images, caret, old, &reuse)), None)
            }
            LayoutSource::Full => (laid_out(&self.doc, &images, caret), None),
        };
        self.mode = mode_of(self.parse_failed || layout.is_none(), &self.doc);
        let layout = layout.unwrap_or_else(|| Layout::nothing_of(&self.doc));
        let index = index.unwrap_or_else(|| Index::new(&layout));
        let keys: Vec<u64> = layout.blocks.iter().map(|b| b.key).collect();
        let lens: Vec<usize> = layout.blocks.iter().map(|b| b.len_u16).collect();
        let diff = self.blocks.diff(&keys, self.dirty_preview.take(), views.shown_len);
        let changed = diff.prefix..keys.len() - diff.suffix;
        let blocks = layout.blocks[changed.clone()].to_vec();
        self.blocks.replace(&diff, keys, lens, &changed);
        free_in_background((
            std::mem::replace(&mut self.index, index),
            std::mem::replace(&mut self.layout, layout),
        ));
        self.scroll_spans = None;
        self.rendered_dark = Some(views.dark);
        Some(PreviewChange {
            blocks,
            diff,
            mode: self.mode,
            zoom: self.zoom,
        })
    }

    /// The translation of edits in the preview into the source; `None` while the preview has not caught up with the
    /// document, or shows a notice instead of it.
    pub fn bridge(&self) -> Option<Bridge<'_>> {
        if self.mode != PreviewMode::Shows {
            return None;
        }
        Bridge::new(&self.doc, &self.layout, &self.index)
    }

    /// Whether the preview position `p` lies in a code block, where a tab is text.
    pub fn preview_in_code(&self, p: Shown) -> bool {
        self.index
            .para_at(p)
            .is_some_and(|i| matches!(self.index.para(&self.layout, i).style.kind, ParaKind::Code { .. }))
    }

    /// Whether `p` lies in a table cell of the preview.
    pub fn preview_in_table(&self, p: Shown) -> bool {
        self.index
            .para_at(p)
            .is_some_and(|i| matches!(self.index.para(&self.layout, i).style.kind, ParaKind::TableCell { .. }))
    }

    /// The preview view now shows the last change, with the blocks of `changed` outside `eager` as plain text; whether
    /// any are left to render.
    pub fn preview_shown(&mut self, changed: Range<usize>, eager: &Range<usize>) -> bool {
        self.blocks.left_plain(changed, eager);
        self.blocks.pending()
    }
}

/// The addresses of the pictures the block shows.
pub fn images_of(block: &TopBlock) -> impl Iterator<Item = &str> {
    use crate::preview::layout::{Atom, RunMap};
    block.paras.iter().flat_map(|p| &p.runs).filter_map(|r| match &r.map {
        RunMap::Atom {
            atom: Atom::Image(image),
            ..
        } => Some(&*image.url),
        _ => None,
    })
}

/// The links of `block`, once for each run they cover.
pub fn links_of(block: &TopBlock) -> impl Iterator<Item = &crate::preview::layout::Link> {
    block
        .paras
        .iter()
        .flat_map(|p| &p.runs)
        .filter_map(|r| r.style.link.as_ref())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::markdown::doc::DiagramKind;
    use crate::preview::layout::NoImages;

    fn quiet<'a>() -> PreviewFacts<'a> {
        PreviewFacts {
            text_changed: false,
            caret_moved: false,
            caret_shapes: false,
            preview_edited: false,
            shows_blocks: true,
            stale_layout: false,
            visible: true,
            has_caret: false,
            background_layout: None,
            partial_parse: None,
        }
    }

    fn splice() -> Splice {
        Splice {
            old: 0..1,
            new: 0..1,
            delta: 0,
            window: Byte::new(0)..Byte::new(1),
            behind: Byte::new(1),
        }
    }

    fn lays_out_all(work: &PreviewWork<'_>) -> bool {
        matches!(work, PreviewWork::Lay(LayoutSource::Full))
    }

    #[test]
    fn the_preview_stays_while_nothing_it_shows_changed() {
        assert!(matches!(preview_work(quiet()), PreviewWork::Keep));
        for f in [
            PreviewFacts {
                text_changed: true,
                ..quiet()
            },
            PreviewFacts {
                preview_edited: true,
                ..quiet()
            },
            PreviewFacts {
                shows_blocks: false,
                ..quiet()
            },
            PreviewFacts {
                stale_layout: true,
                ..quiet()
            },
        ] {
            assert!(lays_out_all(&preview_work(f)));
        }
    }

    #[test]
    fn a_caret_that_moves_costs_a_layout_only_where_it_changes_what_shows() {
        let moved = || PreviewFacts {
            caret_moved: true,
            has_caret: true,
            ..quiet()
        };
        assert!(matches!(preview_work(moved()), PreviewWork::Keep));
        let shaping = || PreviewFacts {
            caret_shapes: true,
            ..moved()
        };
        assert!(matches!(
            preview_work(shaping()),
            PreviewWork::Lay(LayoutSource::AroundCaret)
        ));
        let with_more = PreviewFacts {
            stale_layout: true,
            ..shaping()
        };
        assert!(lays_out_all(&preview_work(with_more)), "formulas arrived as well");
        let hidden = PreviewFacts {
            visible: false,
            ..shaping()
        };
        assert!(matches!(preview_work(hidden), PreviewWork::Postpone));
    }

    #[test]
    fn a_hidden_preview_waits_unless_it_was_edited() {
        let hidden = || PreviewFacts {
            text_changed: true,
            visible: false,
            ..quiet()
        };
        assert!(matches!(preview_work(hidden()), PreviewWork::Postpone));
        let edited = PreviewFacts {
            preview_edited: true,
            ..hidden()
        };
        assert!(lays_out_all(&preview_work(edited)));
    }

    #[test]
    fn the_cheapest_layout_that_is_still_right_wins() {
        let changed = || PreviewFacts {
            text_changed: true,
            ..quiet()
        };
        let background = || PreviewFacts {
            background_layout: Some((Layout::default(), Index::default())),
            ..changed()
        };
        assert!(matches!(
            preview_work(background()),
            PreviewWork::Lay(LayoutSource::Background(..))
        ));
        let caret = PreviewFacts {
            has_caret: true,
            ..background()
        };
        assert!(lays_out_all(&preview_work(caret)));
        let edit = splice();
        let partial = || PreviewFacts {
            partial_parse: Some(&edit),
            ..changed()
        };
        assert!(matches!(
            preview_work(partial()),
            PreviewWork::Lay(LayoutSource::Partial(_))
        ));
        let arrived = PreviewFacts {
            stale_layout: true,
            ..partial()
        };
        assert!(
            lays_out_all(&preview_work(arrived)),
            "a splice knows nothing of arrivals"
        );
    }

    fn snapshot(text: &str, version: u64) -> Snapshot {
        Snapshot::new(text.to_string(), text.encode_utf16().count(), version)
    }

    fn views(state: &State, visible: bool) -> ViewFacts {
        ViewFacts {
            caret_at: None,
            visible,
            shown_len: state.blocks.lens.iter().sum(),
            dark: false,
        }
    }

    fn update(state: &mut State, text: &str, version: u64) -> Update {
        let facts = views(state, true);
        state.advance(&snapshot(text, version), facts, None, |_| NoImages)
    }

    /// The state as an update leaves it: `text` parsed and its preview shown.
    fn shown(text: &str) -> State {
        let mut state = State::default();
        let _ = update(&mut state, text, 1);
        state
    }

    fn belongs_together(state: &State) {
        assert_eq!(state.layout.doc_version, state.doc.version());
        assert_eq!(state.index.block_starts.len(), state.layout.blocks.len());
        assert_eq!(state.blocks.keys.len(), state.layout.blocks.len());
    }

    #[test]
    fn an_update_of_nothing_keeps_the_preview() {
        let mut state = shown("# Titel\n\nText\n");
        assert_eq!(state.layout().blocks.len(), 2);
        assert!(update(&mut state, "# Titel\n\nText\n", 2).preview.is_none());
    }

    #[test]
    fn only_the_changed_block_is_replaced() {
        let mut state = shown("# Titel\n\nText\n\nEnde\n");
        let change = update(&mut state, "# Titel\n\nTexte\n\nEnde\n", 2)
            .preview
            .expect("a new preview");
        assert_eq!((change.diff.prefix, change.diff.suffix), (1, 1));
        assert_eq!(change.blocks.len(), 1);
        assert_eq!(change.blocks[0].paras[0].runs[0].text, "Texte");
        assert_eq!(state.text(), "# Titel\n\nTexte\n\nEnde\n");
        belongs_together(&state);
    }

    #[test]
    fn an_update_in_part_leaves_everything_belonging_together() {
        let old = "Eins\n\nZwei\n\nDrei\n\nVier\n\nFünf\n\nSechs\n\nSieben\n";
        let mut state = shown(old);
        let new = old.replace("Vier", "Viertel");
        let facts = views(&state, true);
        let done = state.advance_in_part(&snapshot(&new, 2), facts, |_| NoImages);
        let change = done.expect("a part").preview.expect("a new preview");
        assert!(change.blocks.iter().any(|b| b.paras[0].runs[0].text == "Viertel"));
        assert_eq!(state.text(), new);
        belongs_together(&state);
        let facts = views(&state, true);
        assert!(
            state.advance_in_part(&snapshot(&new, 3), facts, |_| NoImages).is_none(),
            "no edit to parse"
        );
    }

    #[test]
    fn eager_blocks_are_decided_after_the_update() {
        let mut state = shown("Eins\n");
        let change = update(&mut state, "Zwei\n\nDrei\n\nVier\n", 2)
            .preview
            .expect("a new preview");
        assert_eq!(state.blocks.placeholders, [false, false, false]);
        let changed = change.diff.prefix..change.diff.prefix + change.blocks.len();
        assert!(state.preview_shown(changed, &(0..1)));
        assert_eq!(state.blocks.placeholders, [false, true, true]);
        assert!(state.rendered(&[], 0..2));
        assert!(!state.rendered(&[1], 0..2));
        assert!(!state.rendered(&[2], 0..3));
        assert!(!state.blocks.pending());
    }

    #[test]
    fn invalidating_marks_what_each_reason_changes() {
        let mut state = shown("Text\n");
        state.set_pending(Some((
            Pending {
                at: Byte::new(0),
                styles: Vec::new(),
            },
            "Text\n".into(),
        )));
        state.invalidate(Invalidate::Arrivals);
        assert!(state.stale.layout && !state.stale.colors);
        assert!(!state.blocks.keys.is_empty(), "arrivals keep what is shown");
        assert!(state.pending().is_some());
        state.invalidate(Invalidate::Preview);
        assert!(state.blocks.keys.is_empty());
        assert!(state.pending().is_some(), "a repaired preview keeps waiting styles");
        state.invalidate(Invalidate::Zoom);
        assert!(state.stale.colors);
        state.invalidate(Invalidate::Text);
        assert!(state.pending().is_none(), "a new text has no waiting styles");
    }

    #[test]
    fn arrived_pictures_mark_only_their_blocks() {
        let mut state = shown("Text\n\n![b](b.png)\n");
        assert!(state.mark_arrived(|block| images_of(block).any(|url| url == "b.png")));
        assert_eq!(state.blocks.placeholders, [false, true]);
        assert!(!state.mark_arrived(|_| false));
    }

    #[test]
    fn a_hidden_preview_catches_up_when_it_shows_again() {
        let mut state = shown("Text\n");
        let facts = views(&state, false);
        let hidden = state.advance(&snapshot("Neu\n", 2), facts, None, |_| NoImages);
        assert!(hidden.preview.is_none());
        assert!(hidden.text_changed);
        assert!(state.stale_layout(), "it must not forget");
        assert!(state.preview_is_behind());
        assert_eq!(state.index.block_starts.len(), state.layout.blocks.len());
        let shown_again = update(&mut state, "Neu\n", 2).preview.expect("a preview");
        assert_eq!(shown_again.blocks[0].paras[0].runs[0].text, "Neu");
        belongs_together(&state);
    }

    #[test]
    fn a_picture_arriving_for_a_hidden_preview_marks_only_its_block() {
        let mut state = shown("Text\n\n![b](b.png)\n");
        let facts = views(&state, false);
        let _ = state.advance(&snapshot("Neu\n\n![b](b.png)\n", 2), facts, None, |_| NoImages);
        assert!(state.mark_arrived(|block| images_of(block).any(|url| url == "b.png")));
        assert_eq!(state.blocks.keys.len(), 2, "what the view shows stays known");
        assert_eq!(state.blocks.placeholders, [false, true]);
    }

    #[test]
    fn a_failed_layout_fails_the_preview_only_until_a_layout_succeeds() {
        let mut state = shown("Formel $x$\n");
        let facts = views(&state, true);
        state.invalidate(Invalidate::Layout);
        let failed = state.advance(&snapshot("Formel $x$\n", 1), facts, None, |_| PanicsAtFormulas);
        assert_eq!(failed.preview.expect("the preview says so").mode, PreviewMode::Failed);
        state.invalidate(Invalidate::Zoom);
        let facts = views(&state, true);
        let good = state.advance(&snapshot("Formel $x$\n", 1), facts, None, |_| NoImages);
        assert_eq!(good.preview.expect("a preview").mode, PreviewMode::Shows);
        assert_eq!(state.preview_mode(), PreviewMode::Shows);
    }

    #[test]
    fn the_bridge_opens_only_while_the_layout_belongs_to_the_document() {
        let opens =
            |state: &State| crate::preview::bridge::Bridge::new(state.doc(), state.layout(), state.index()).is_some();
        let mut state = shown("Text\n");
        assert!(opens(&state));
        let facts = views(&state, false);
        let _ = state.advance(&snapshot("Neu\n", 2), facts, None, |_| NoImages);
        assert!(!opens(&state), "the hidden preview has not caught up");
        let _ = update(&mut state, "Neu\n", 2);
        assert!(opens(&state));
    }

    #[test]
    fn a_failed_parse_keeps_the_text_of_the_snapshot() {
        let mut state = shown("Text\n");
        let snap = snapshot("Neu\n", 2);
        state.apply_parse(&snap, Some(Parsed::failed("Neu\n".into())));
        assert_eq!(state.text(), "Neu\n");
        assert!(state.doc().blocks().is_empty());
        assert!(state.is_current(&snapshot("Neu\n", 9)));
    }

    #[test]
    fn colors_change_where_the_text_did_unless_all_are_stale() {
        let mut state = shown("Text\n");
        let snap = snapshot("Neu\n", 2);
        let parsed = state.parse("Neu\n");
        let recolor = state.apply_parse(&snap, Some(parsed)).expect("a change");
        assert_eq!(&*recolor.old_text, "Text\n");
        assert_eq!(&*recolor.text, "Neu\n");
        assert!(state.apply_parse(&snap, None).is_none(), "nothing changed");
        state.invalidate(Invalidate::Zoom);
        let recolor = state.apply_parse(&snap, None).expect("all are stale");
        assert_eq!(&*recolor.old_text, "", "from nothing, so every color applies");
    }

    const PIECES: [&str; 20] = [
        "Wort",
        " ",
        "ä",
        "😀",
        "**",
        "*",
        "`",
        "[a](b)",
        "\n",
        "\n\n",
        "> ",
        "- ",
        "# ",
        "```\n",
        "<div>\n",
        "| a | b |\n|---|---|\n",
        "~~",
        "<!-- c -->",
        "$",
        "- [x] שלום",
    ];

    /// A document of several paragraphs, so that most edits are parsed in part.
    fn document(rng: &mut splat_testkit::Rng) -> String {
        let paragraph =
            |rng: &mut splat_testkit::Rng| -> String { (0..1 + rng.below(6)).map(|_| *rng.pick(&PIECES)).collect() };
        (0..2 + rng.below(6))
            .map(|_| paragraph(rng))
            .collect::<Vec<_>>()
            .join("\n\n")
    }

    /// An edit of `snap` at UTF-16 positions, as the source view reports one.
    fn typed(rng: &mut splat_testkit::Rng, snap: Snapshot, version: u64) -> Snapshot {
        let units: Vec<u16> = snap.text.encode_utf16().collect();
        let cuts: Vec<usize> = (0..=units.len())
            .filter(|&i| i == units.len() || !(0xDC00..0xE000).contains(&units[i]))
            .collect();
        let start = cuts[rng.below(cuts.len())];
        let end = cuts
            .get(cuts.partition_point(|&c| c < start) + rng.below(3))
            .copied()
            .unwrap_or(start);
        let inserted = if rng.below(4) == 0 { "" } else { *rng.pick(&PIECES) };
        let new_len = inserted.encode_utf16().count();
        let delta = signed(new_len) - signed(end - start);
        snap.patched(U16::new(start)..U16::new(start + new_len), delta, inserted, version)
            .expect("an edit between letters")
    }

    /// However the region to recolour and its anchor were found, they are what comparing all colours and counting from the
    /// start give.
    #[test]
    fn recolouring_after_an_edit_finds_what_comparing_everything_finds() {
        let mut rng = splat_testkit::Rng::new(0x5eed_5747_0001);
        let (mut edits, mut in_part) = (0, 0);
        for _ in 0..splat_testkit::rounds(300) {
            let text = document(&mut rng);
            let mut state = shown(&text);
            let mut snap = snapshot(&text, 1);
            for version in 2..7 {
                snap = typed(&mut rng, snap, version);
                if snap.text == state.text() {
                    continue;
                }
                let (old_text, old_spans) = (state.text().to_string(), state.spans.clone());
                let facts = views(&state, true);
                let update = match state.advance_in_part(&snap, facts, |_| NoImages) {
                    Some(update) => update,
                    None => state.advance(&snap, facts, None, |_| NoImages),
                };
                let recolor = update.recolor.expect("new colours");
                let what = format!("{old_text:?} -> {:?}", snap.text);
                let region = changed_region(&old_text, &old_spans, &snap.text, &recolor.spans);
                assert_eq!(recolor.region, region, "{what}");
                let line = line_start(&snap.text, region.start);
                let position = U16::new(utf16_len(&snap.text[..line.get()]));
                assert_eq!(recolor.anchor, (line, position), "{what}");
                edits += 1;
                in_part += usize::from(state.splice().is_some());
            }
        }
        assert!(
            in_part > edits / 4,
            "only {in_part} of {edits} edits were parsed in part"
        );
    }

    #[test]
    fn colours_of_a_text_the_copy_does_not_hold_count_from_its_start() {
        let mut state = shown("Text\n");
        let text = "Text\n\nä😀 und *mehr*\n";
        let recolor = state
            .apply_parse(&snapshot("Neu\n", 2), Some(parse_and_color(text)))
            .expect("a change");
        let line = line_start(text, recolor.region.start);
        assert_eq!(recolor.anchor, (line, U16::new(utf16_len(&text[..line.get()]))));
        assert!(recolor.region.start > Byte::new(0), "{:?}", recolor.region);
    }

    #[test]
    fn the_text_is_shared_with_the_tree_while_that_is_current() {
        let state = shown("Text\n");
        let current = state.shared_text_of(&snapshot("Text\n", 1));
        assert!(Arc::ptr_eq(&current, &state.doc().shared_text()));
        let ahead = state.shared_text_of(&snapshot("Texte\n", 2));
        assert_eq!(&*ahead, "Texte\n", "the source is ahead of the parse");
        let same = state.shared_text_of(&snapshot("Text\n", 3));
        assert!(Arc::ptr_eq(&same, &state.doc().shared_text()), "the same text again");
    }

    #[test]
    fn a_splice_fits_the_texts_it_was_made_between() {
        let old = "Eins\n\nZwei\n\nDrei\n\nVier\n\nFünf\n\nSechs\n\nSieben\n";
        let new = old.replace("Vier", "Viertel");
        let mut doc = crate::markdown::reader::parse(old);
        let splice = crate::markdown::incremental::reparse(&mut doc, &new).expect("a part");
        assert!(splices(&splice, old, &new));
        assert!(!splices(&splice, &new, old), "the other way round");
        let beyond = Splice {
            window: splice.window.start..Byte::new(new.len() + 1),
            ..splice.clone()
        };
        assert!(!splices(&beyond, old, &new));
    }

    #[test]
    fn the_splice_of_the_tree_is_known_until_a_full_parse() {
        let old = "Eins\n\nZwei\n\nDrei\n\nVier\n\nFünf\n\nSechs\n\nSieben\n";
        let mut state = shown(old);
        let before = state.doc().version();
        let _ = update(&mut state, &old.replace("Vier", "Viertel"), 2);
        let (from, splice) = state.splice().expect("a part");
        assert_eq!((from, splice.delta), (before, 3));
        let _ = update(&mut state, "---\nt: 1\n---\n\nNeu\n", 3);
        assert!(state.splice().is_none(), "front matter that comes takes a full parse");
    }

    #[test]
    fn a_text_that_stays_plain_has_no_layout() {
        let doc = Parsed::plain("|\n".repeat(8 << 20).into()).doc;
        assert!(laid_out(&doc, &NoImages, None).unwrap().blocks.is_empty());
    }

    /// Answers like `NoImages`, except that the layout panics at the first formula.
    struct PanicsAtFormulas;

    impl Resolver for PanicsAtFormulas {
        fn math_ready(&self, _: &str, _: bool) -> bool {
            panic!("a test asked for this panic")
        }
        fn diagram_ready(&self, _: &str, _: DiagramKind) -> bool {
            false
        }
    }

    fn with_panicking_parser<R>(f: impl FnOnce() -> R) -> R {
        PARSING_PANICS.with(|panics| crate::lanes::with_raised(panics, f))
    }

    #[test]
    fn a_panicking_parse_fails_the_preview_until_good_text_comes() {
        let mut state = shown("Text\n");
        let failed = with_panicking_parser(|| update(&mut state, "Neu\n", 2));
        assert_eq!(state.preview_mode(), PreviewMode::Failed);
        assert_eq!(state.text(), "Neu\n", "the text stays");
        assert!(state.doc().blocks().is_empty());
        let change = failed.preview.expect("the preview says so");
        assert_eq!(change.mode, PreviewMode::Failed);
        belongs_together(&state);
        assert!(state.bridge().is_none(), "nothing shown stands for the text");
        let good = update(&mut state, "Gut\n", 3).preview.expect("a preview");
        assert_eq!(good.mode, PreviewMode::Shows);
        assert_eq!(state.preview_mode(), PreviewMode::Shows);
        assert!(state.bridge().is_some());
        assert_eq!(good.blocks[0].paras[0].runs[0].text, "Gut");
        belongs_together(&state);
    }

    #[test]
    fn a_panicking_part_leaves_the_state_whole() {
        let old = "Eins\n\nZwei\n\nDrei\n\nVier\n\nFünf\n\nSechs\n\nSieben\n";
        let mut state = shown(old);
        let blocks = state.doc().blocks().len();
        let new = old.replace("Vier", "Viertel");
        let facts = views(&state, true);
        let part = with_panicking_parser(|| state.advance_in_part(&snapshot(&new, 2), facts, |_| NoImages));
        assert!(part.is_none());
        assert_eq!(state.text(), old);
        assert_eq!(state.doc().blocks().len(), blocks, "commands must not find it empty");
        belongs_together(&state);
    }

    #[test]
    fn a_panicking_layout_leaves_nothing_behind() {
        let mut state = shown("Eins\n\nZwei\n\nDrei\n\nVier\n\nFünf\n\nSechs\n\nSieben\n");
        let facts = views(&state, true);
        let new = "Eins\n\nZwei\n\nDrei\n\n$x$\n\nFünf\n\nSechs\n\nSieben\n";
        let update = state.advance(&snapshot(new, 2), facts, None, |_| PanicsAtFormulas);
        assert!(!update.preview.expect("the preview says so").diff.replace.is_empty());
        assert_eq!(state.preview_mode(), PreviewMode::Failed);
        assert!(state.layout.blocks.is_empty());
        assert!(state.index.paras.is_empty() && state.index.block_starts.is_empty());
        assert_eq!(state.text(), new);
        belongs_together(&state);
    }

    #[test]
    fn a_text_that_stays_plain_is_too_large_for_the_preview() {
        let mut state = shown("Text\n");
        let huge = "|\n".repeat(8 << 20);
        let change = update(&mut state, &huge, 2).preview.expect("the preview says so");
        assert_eq!(change.mode, PreviewMode::TooLarge);
        assert_eq!(state.preview_mode(), PreviewMode::TooLarge);
        assert!(change.blocks.is_empty());
        belongs_together(&state);
        let back = update(&mut state, "Text\n", 3).preview.expect("a preview");
        assert_eq!(back.mode, PreviewMode::Shows);
    }

    #[test]
    fn a_footnote_is_found_by_its_name_where_the_preview_shows_it() {
        let state = shown("Text[^a] und[^b].\n\n[^a]: Erste.\n\n[^b]: Zweite.\n");
        let (first, first_len) = state.footnote_paragraph("a").expect("a footnote");
        let (second, _) = state.footnote_paragraph("b").expect("a footnote");
        assert!(first < second);
        assert!(first_len > "Erste.".len(), "with its label");
        assert_eq!(state.footnote_paragraph("c"), None);
    }

    /// The background result for `new`, parsed from what `state` holds.
    fn in_background(state: &State, new: &str, resolver: Option<&dyn Resolver>) -> Background {
        parse_in_background(state.parse_base(), new.into(), resolver, || true).expect("a result")
    }

    #[test]
    fn the_background_parses_a_part_and_gives_what_a_full_parse_gives() {
        let old = "# Eins\n\nZwei *und*\n\n- Drei\n- Vier\n\nFünf $x$\n\nSechs\n";
        let mut state = shown(old);
        let new = old.replace("Vier", "Viertel");
        let background = in_background(&state, &new, Some(&NoImages));
        assert_eq!(background.base, Some(state.doc().version()), "parsed in part");
        assert!(!background.failed);
        let full = parse_and_color(&new);
        assert_eq!(background.parsed.doc.blocks(), full.doc.blocks());
        assert_eq!(background.parsed.spans, full.spans);
        let (laid, index) = background.layout.as_ref().expect("laid out");
        assert_eq!(laid.blocks, layout(&full.doc, &NoImages, None).blocks);
        assert_eq!(index.block_starts.len(), laid.blocks.len());
        let facts = views(&state, true);
        let change = state
            .advance(&snapshot(&new, 2), facts, Some(background), |_| NoImages)
            .preview
            .expect("a new preview");
        assert_eq!(change.blocks.len(), 1, "only the list changed");
        assert_eq!(state.text(), new);
        belongs_together(&state);
    }

    #[test]
    fn a_background_result_measured_against_an_older_tree_is_taken_as_a_whole() {
        let old = "Eins\n\nZwei\n\nDrei\n";
        let mut state = shown(old);
        let base = state.parse_base();
        let _ = update(&mut state, "Eins\n\nZwei!\n\nDrei\n", 2);
        let new = "Eins\n\nZwei!\n\nDrei?\n";
        let background = parse_in_background(base, new.into(), Some(&NoImages), || true).expect("a result");
        assert!(background.parsed.splice.is_some());
        let facts = views(&state, true);
        let done = state.advance(&snapshot(new, 3), facts, Some(background), |_| NoImages);
        let recolor = done.recolor.expect("new colours");
        assert_eq!(
            &*recolor.old_text, "Eins\n\nZwei!\n\nDrei\n",
            "against the text the source showed"
        );
        assert_eq!(state.text(), new);
        assert_eq!(state.doc().blocks(), parse_and_color(new).doc.blocks());
        belongs_together(&state);
    }

    #[test]
    fn the_background_parses_all_of_a_text_a_part_cannot_tell() {
        let state = shown("Text\n\nmehr\n");
        let background = in_background(&state, "---\ntitle: Neu\n---\n\nText\n\nmehr\n", None);
        assert_eq!(background.base, None);
        assert!(background.layout.is_none(), "the preview is hidden");
        let failed_part = with_panicking_parser(|| in_background(&state, "Text\n\nmehr!\n", None));
        assert_eq!(failed_part.base, None, "a panic in the part falls back to all of it");
        assert!(!failed_part.failed);
        assert!(parse_in_background(state.parse_base(), "Neu\n".into(), None, || false).is_none());
    }

    #[test]
    fn a_background_layout_that_panics_says_so() {
        let state = shown("Text\n");
        let background = in_background(&state, "Text $x$\n", Some(&PanicsAtFormulas));
        assert!(background.failed);
        assert!(background.layout.expect("a layout of nothing").0.blocks.is_empty());
    }

    #[test]
    fn a_stale_layout_is_not_handed_to_the_background() {
        let mut state = shown("Text $x$\n\nmehr\n");
        assert!(state.parse_base().layout.is_some());
        state.invalidate(Invalidate::Arrivals);
        assert!(state.parse_base().layout.is_none(), "formulas arrived since");
        let background = in_background(&state, "Text $x$\n\nmehr!\n", Some(&NoImages));
        assert_eq!(background.base, Some(state.doc().version()));
        let full = parse_and_color("Text $x$\n\nmehr!\n");
        assert_eq!(
            background.layout.expect("laid out").0.blocks,
            layout(&full.doc, &NoImages, None).blocks
        );
    }

    #[test]
    fn a_tree_the_background_still_copies_is_copied_for_a_parse_here() {
        let mut state = shown("Eins\n\nZwei\n");
        let base = state.parse_base();
        let _ = update(&mut state, "Eins\n\nZwei!\n", 2);
        assert_eq!(state.doc().blocks(), parse_and_color("Eins\n\nZwei!\n").doc.blocks());
        belongs_together(&state);
        drop(base);
    }

    #[test]
    fn a_background_result_takes_the_failure_with_it() {
        let mut state = shown("Text\n");
        let parsed = Parsed::failed("Neu\n".into());
        let layout = Layout::nothing_of(&parsed.doc);
        let index = Index::new(&layout);
        let facts = views(&state, true);
        let background = Background {
            parsed,
            layout: Some((layout, index)),
            failed: true,
            base: None,
        };
        let done = state.advance(&snapshot("Neu\n", 2), facts, Some(background), |_| NoImages);
        assert_eq!(done.preview.expect("the preview says so").mode, PreviewMode::Failed);
        belongs_together(&state);
    }

    #[test]
    fn what_the_state_keeps_beside_the_text_stays_until_it_changes() {
        let text = "Text\n\n```\ncode\n```\n\n| a |\n|---|\n| b |\n";
        let mut state = shown(text);
        assert_eq!(state.rendered_dark(), Some(false));
        assert!(state.macros().is_empty());
        state.set_macros("\\def\\x{1}".into());
        assert_eq!(&*state.macros(), "\\def\\x{1}");
        let pending = Pending {
            at: Byte::new(2),
            styles: Vec::new(),
        };
        state.set_pending(Some((pending.clone(), text.to_string())));
        assert_eq!(state.pending(), Some(&(pending, text.to_string())));
        state.clear_pending();
        assert_eq!(state.pending(), None);
        let spans = Rc::new(vec![ScrollSpan {
            source: (0, 5),
            preview: (0, 5),
        }]);
        state.remember_scroll_spans(spans.clone());
        assert_eq!(state.scroll_spans(), Some(spans));
        let shown_len: usize = state.blocks.lens.iter().sum();
        assert!(!state.preview_in_code(Shown::new(0)));
        assert!((0..shown_len).any(|at| state.preview_in_code(Shown::new(at))));
        assert!(!state.preview_in_table(Shown::new(0)));
        assert!((0..shown_len).any(|at| state.preview_in_table(Shown::new(at))));
        assert!(update(&mut state, text, 1).preview.is_none(), "nothing changed");
        state.note_preview_edit((Shown::new(0)..Shown::new(1), 1));
        assert!(
            update(&mut state, text, 1).preview.is_some(),
            "the preview no longer shows what its blocks say"
        );
        assert_eq!(state.scroll_spans(), None, "a new layout places the blocks anew");
    }
}
