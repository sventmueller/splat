//! Word's flat paragraphs on their way to blocks: lists nest, code lines and quotes join, and the notes Splat itself
//! writes at the end of a document become notes again.

use crate::rich::{Block, FlatItem, Piece, Span, levels_by_indent, nest_list};

/// What a paragraph turned out to be.
pub(super) enum Para {
    Heading {
        level: u8,
        spans: Vec<Span>,
        anchor: Option<String>,
    },
    Item(FlatItem),
    /// A list item whose bullet or number is typed as text, with its left margin in points, which gives its level.
    Typed {
        item: FlatItem,
        indent: f32,
    },
    /// A further paragraph of the list item before it, if there is one.
    Continued(Vec<Span>),
    /// One line of code.
    Code(String),
    Rule,
    Math(String),
    Plain(Vec<Span>),
}

fn is_blank(spans: &[Span]) -> bool {
    spans
        .iter()
        .all(|span| matches!(&span.piece, Piece::Text(text) if text.trim().is_empty()) || span.piece == Piece::Break)
}

/// A note that Splat wrote into the text, as it is being read.
struct OpenNote {
    name: String,
    sink: Box<BlockBuilder>,
}

/// The block that the next paragraph may still belong to.
#[derive(Default)]
enum Open {
    #[default]
    Nothing,
    Items {
        items: Vec<FlatItem>,
        /// The left margin of each of `items` that is typed as text.
        indents: Vec<Option<f32>>,
    },
    Code(String),
    Quote(Box<BlockBuilder>),
}

/// How far the notes Splat itself writes at the end are.
#[derive(Default)]
enum WrittenNotes {
    #[default]
    NotBegun,
    /// The last paragraph was the empty one with a line above that Splat writes in front of its notes.
    RuleSeen,
    Reading(OpenNote),
}

/// Blocks being built from paragraphs.
#[derive(Default)]
pub(super) struct BlockBuilder {
    blocks: Vec<Block>,
    open: Open,
    written: WrittenNotes,
    notes: Vec<Block>,
}

impl BlockBuilder {
    /// Takes in a paragraph, into the quote that is open or starts with it if `quoted`.
    pub(super) fn push(&mut self, para: Para, quoted: bool) {
        if let Some(note) = self.note_for_next() {
            note.push(para, quoted);
            return;
        }
        if matches!(&para, Para::Plain(spans) | Para::Continued(spans) if is_blank(spans)) {
            return;
        }
        if quoted {
            if !matches!(self.open, Open::Quote(_)) {
                self.close();
                self.open = Open::Quote(Box::default());
            }
            if let Open::Quote(quote) = &mut self.open {
                quote.push(para, false);
            }
            return;
        }
        match para {
            Para::Item(item) => self.item(item, None),
            Para::Typed { item, indent } => self.item(item, Some(indent)),
            Para::Continued(spans) => {
                let paragraph = Block::Paragraph(spans);
                match &mut self.open {
                    Open::Items { items, .. } => {
                        if let Some(last) = items.last_mut() {
                            last.item.blocks.push(paragraph);
                        }
                    }
                    _ => self.block(paragraph),
                }
            }
            Para::Code(line) => {
                if let Open::Code(code) = &mut self.open {
                    code.push('\n');
                    code.push_str(&line);
                } else {
                    self.close();
                    self.open = Open::Code(line);
                }
            }
            Para::Heading { level, spans, anchor } => self.block(Block::Heading { level, spans, anchor }),
            Para::Rule => self.block(Block::Rule),
            Para::Math(tex) => self.block(Block::Math(tex)),
            Para::Plain(spans) => self.block(Block::Paragraph(spans)),
        }
    }

    /// Takes in a block that is no paragraph.
    pub(super) fn push_block(&mut self, block: Block) {
        match self.note_for_next() {
            Some(note) => note.push_block(block),
            None => self.block(block),
        }
    }

    /// The written note that takes in what comes next, which ends the wait for the first one otherwise.
    fn note_for_next(&mut self) -> Option<&mut BlockBuilder> {
        if let WrittenNotes::RuleSeen = self.written {
            self.written = WrittenNotes::NotBegun;
        }
        match &mut self.written {
            WrittenNotes::Reading(note) => Some(&mut note.sink),
            _ => None,
        }
    }

    fn item(&mut self, item: FlatItem, indent: Option<f32>) {
        if let Open::Items { items, indents } = &mut self.open {
            items.push(item);
            indents.push(indent);
        } else {
            self.close();
            self.open = Open::Items {
                items: vec![item],
                indents: vec![indent],
            };
        }
    }

    fn block(&mut self, block: Block) {
        self.close();
        self.blocks.push(block);
    }

    /// The empty paragraph with a line above it has passed.
    pub(super) fn saw_rule_above_notes(&mut self) {
        if let WrittenNotes::NotBegun = self.written {
            self.written = WrittenNotes::RuleSeen;
        }
    }

    /// Whether a paragraph in the look of a note, with a number in front, is one of Splat's own notes.
    pub(super) fn expects_written_note(&self) -> bool {
        !matches!(self.written, WrittenNotes::NotBegun)
    }

    /// Starts one of Splat's own notes: everything behind it belongs to it, until the next.
    pub(super) fn start_written_note(&mut self, name: String) {
        self.close_note();
        self.close();
        self.written = WrittenNotes::Reading(OpenNote {
            name,
            sink: Box::default(),
        });
    }

    fn close_note(&mut self) {
        if let WrittenNotes::Reading(note) = std::mem::take(&mut self.written) {
            self.notes.push(Block::Note {
                name: note.name,
                blocks: note.sink.finish(),
            });
        }
    }

    /// Ends the block that is open.
    fn close(&mut self) {
        match std::mem::take(&mut self.open) {
            Open::Nothing => {}
            Open::Items { mut items, indents } => {
                levels_by_indent(&mut items, &indents);
                self.blocks.extend(nest_list(items));
            }
            Open::Code(text) => self.blocks.push(Block::Code {
                language: String::new(),
                text,
            }),
            Open::Quote(quote) => self.blocks.push(Block::Quote(quote.finish())),
        }
    }

    /// All the blocks, with Splat's own notes at the end.
    pub(super) fn finish(mut self) -> Vec<Block> {
        self.close_note();
        self.close();
        self.blocks.append(&mut self.notes);
        self.blocks
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_paragraph_that_continues_no_item_stays_behind_the_code_before_it() {
        let mut builder = BlockBuilder::default();
        builder.push(Para::Code("let a;".into()), false);
        builder.push(Para::Continued(vec![Span::text("Text")]), false);
        let blocks = builder.finish();
        assert!(
            matches!(blocks.as_slice(), [Block::Code { .. }, Block::Paragraph(_)]),
            "{blocks:?}"
        );
    }
}
