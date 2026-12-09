//! Table commands and moving between cells.

use objc2::sel;
use objc2_foundation::NSRange;

use super::super::{Step, applied, check, select_in_source, source, type_in_preview};
use super::{TABLE_COMMANDS, before, command, remember, undo};
use crate::editor::controller::EditorController;
use crate::util::{layout_manager, storage, text_container};

pub(super) fn table_steps() -> Vec<Step> {
    let mut steps = Vec::new();
    for case in &TABLE_COMMANDS {
        steps.extend(command(case));
    }
    for (name, backwards) in [("tab", false), ("backtab", true)] {
        steps.push(applied(move |c| {
            select_in_source(&c.e, "1 | 2");
            c.e.source()
                .setSelectedRange(NSRange::new(c.e.source().selectedRange().location, 0));
            remember(c);
            let command = if backwards {
                sel!(insertBacktab:)
            } else {
                sel!(insertTab:)
            };
            let from = c.e.source().selectedRange();
            let handled = c.e.editing().source_command(command);
            let to = c.e.source().selectedRange();
            check(
                &format!("{name} in a table moves between its cells"),
                handled && to.location != from.location,
                &format!("{from:?} -> {to:?}"),
            );
        }));
        steps.push(applied(|c| {
            if source(&c.e) != before(c) {
                undo(c);
            }
        }));
    }
    steps.extend(adjacent_table_steps());
    steps
}

const ADJACENT: &str = "| a | b |\n|---|---|\n| 1 | 2 |\n\n| c | dd |\n|---|---|\n| 3 | 4 |\n";

/// Two tables with only a blank line between them, shown apart and edited in the preview.
fn adjacent_table_steps() -> Vec<Step> {
    vec![
        applied(|c| c.e.replace_all_text(ADJACENT)),
        applied(|c| {
            let at = |text: &str| top_of(&c.e, text);
            let (a, one, two, c_, dd) = (at("a"), at("1"), at("2"), at("c"), at("dd"));
            let row = one - a;
            check(
                "a table right below another is shown apart from it",
                dd - two > row + 5.0,
                &format!("rows {row:.1} apart, the tables {:.1}", dd - two),
            );
            check(
                "the head of a table right below another stays in line",
                (c_ - dd).abs() < 1.0,
                &format!("c at {c_:.1}, dd at {dd:.1}"),
            );
            let e = &c.e;
            e.window().unwrap().makeFirstResponder(Some(e.preview()));
            let p = storage(e.preview()).string().to_string();
            let after_c = p[..p.find("\nc\n").unwrap() + 2].encode_utf16().count();
            e.preview().setSelectedRange(NSRange::new(after_c, 0));
            type_in_preview(e, "Z");
        }),
        applied(|c| {
            let s = source(&c.e);
            check(
                "text typed into the head of a table right below another lands in it",
                s.contains("| cZ | dd |"),
                &s,
            );
        }),
    ]
}

/// Where the first character of the preview paragraph `text` stands from the top.
fn top_of(e: &EditorController, text: &str) -> f64 {
    let preview = e.preview();
    let p = storage(preview).string().to_string();
    let Some(byte) = format!("\n{p}").find(&format!("\n{text}\n")) else {
        return f64::NAN;
    };
    let at = p[..byte].encode_utf16().count();
    let (Some(lm), Some(container)) = (layout_manager(preview), text_container(preview)) else {
        return f64::NAN;
    };
    let glyphs =
        unsafe { lm.glyphRangeForCharacterRange_actualCharacterRange(NSRange::new(at, 1), std::ptr::null_mut()) };
    lm.boundingRectForGlyphRange_inTextContainer(glyphs, &container)
        .origin
        .y
}
