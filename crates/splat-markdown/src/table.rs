//! Editing GitHub tables in the source: rows and columns added and removed, columns aligned, the caret moved from cell
//! to cell, and the pipes lined up.

use crate::text::{Byte, TextAt, line_end, line_start};
use std::ops::Range;

use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::doc::{Align, Block, BlockKind, Doc, block_path};
use super::edit::Edit;
use super::text::{Direction, continuation_of};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Table {
    pub rows: Vec<Vec<String>>,
    pub aligns: Vec<Align>,
    /// Whole lines covered by the table, without the trailing newline.
    pub range: Range<Byte>,
    /// Container prefix of the first line, e.g. `> ` inside a block quote or `- ` in a list item.
    pub prefix: String,
    /// Where the text of each cell stands in the source, row by row; a row may hold fewer than the header.
    pub cells: Vec<Vec<Range<Byte>>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Cell {
    pub row: usize,
    pub col: usize,
}

/// A change to the table at the caret.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TableOp {
    /// An empty row above the caret's, but never above the header row.
    InsertRowAbove,
    /// An empty row below the caret's.
    InsertRowBelow,
    /// An empty column left of the caret's.
    InsertColumnLeft,
    /// An empty column right of the caret's.
    InsertColumnRight,
    /// The caret's row removed; the header row, or the only other row, is emptied instead.
    DeleteRow,
    /// The caret's column removed, unless it is the only one.
    DeleteColumn,
    /// The caret's column aligned.
    Align(Align),
    /// Nothing but the pipes lined up, which every other change does as well.
    Format,
}

pub(crate) fn table_block(doc: &Doc, offset: Byte) -> Option<&Block> {
    block_path(&doc.blocks, offset)
        .into_iter()
        .rev()
        .find(|b| matches!(b.kind, BlockKind::Table { .. }))
}

pub(crate) fn table_at(doc: &Doc, offset: Byte) -> Option<(Table, Cell)> {
    let text = doc.text();
    let block = table_block(doc, offset)?;
    let BlockKind::Table { alignments } = &block.kind else {
        return None;
    };
    let line_begin = line_start(text, block.range.start);
    let prefix = text.at(line_begin..block.range.start).to_string();
    let end = line_end(text, block.range.end);
    let end = if text.at(block.range.clone()).ends_with('\n') {
        block.range.end - 1
    } else {
        end
    };
    let cols = alignments.len();
    let mut rows = Vec::new();
    let mut cells = Vec::new();
    let mut cell = Cell { row: 0, col: 0 };
    for (r, row) in block.children().iter().enumerate() {
        // comrak drops cells beyond the header's number, and rewriting the table would lose what they say.
        let behind = row.children().last().map_or(row.range.start, |c| c.range.end);
        if !text
            .at(behind.min(row.range.end)..row.range.end)
            .trim_matches([' ', '\t', '|', '\r', '\n'])
            .is_empty()
        {
            return None;
        }
        cells.push(
            row.children()
                .iter()
                .map(|c| {
                    let written = text.at(c.range.clone());
                    let start = c.range.start + (written.len() - written.trim_start().len());
                    start..start.max(c.range.end - (written.len() - written.trim_end().len()))
                })
                .collect::<Vec<_>>(),
        );
        let mut shown: Vec<String> = row
            .children()
            .iter()
            .map(|c| text.at(c.range.clone()).trim().to_string())
            .collect();
        shown.resize(cols, String::new());
        rows.push(shown);
        if row.range.start <= offset && offset <= row.range.end {
            cell.row = r;
            cell.col = row
                .children()
                .iter()
                .position(|c| offset <= c.range.end)
                .unwrap_or(row.children().len().min(cols - 1));
        }
    }
    if rows.is_empty() {
        return None;
    }
    Some((
        Table {
            rows,
            aligns: alignments.to_vec(),
            range: line_begin..end,
            prefix,
            cells,
        },
        cell,
    ))
}

/// Whether the line of `row` alone stands out in `source`, the text of a table: the pipes of every other line stand in
/// the same columns, as after the table was lined up, and that row's do not, as after typing into one of its cells.
fn only_row_out_of_line(source: &str, row: usize) -> bool {
    let line = if row == 0 { 0 } else { row + 1 };
    let pipes = |l: &str| {
        let mut columns = Vec::new();
        let (mut column, mut escaped) = (0, false);
        for c in l.chars() {
            if c == '|' && !escaped {
                columns.push(column);
            }
            column += c.width().unwrap_or(0);
            escaped = c == '\\' && !escaped;
        }
        columns
    };
    let lines: Vec<Vec<usize>> = source.split('\n').map(|l| pipes(l.trim_end_matches('\r'))).collect();
    let Some(edited) = lines.get(line) else {
        return false;
    };
    let mut others = lines.iter().enumerate().filter(|&(i, _)| i != line).map(|(_, p)| p);
    others
        .next()
        .is_some_and(|first| first != edited && others.all(|p| p == first))
}

impl Table {
    fn widths(&self) -> Vec<usize> {
        (0..self.aligns.len())
            .map(|c| self.rows.iter().map(|r| r[c].width()).max().unwrap_or(0).max(3))
            .collect()
    }

    /// Renders the table with aligned pipes; returns the text and the content offset of every cell.
    pub(crate) fn render(&self) -> (String, Vec<Vec<usize>>) {
        let widths = self.widths();
        let following = continuation_of(&self.prefix);
        let mut out = String::new();
        let mut offsets = Vec::new();
        for (r, row) in self.rows.iter().enumerate() {
            if r > 0 {
                out.push('\n');
            }
            out.push_str(if r == 0 { &self.prefix } else { &following });
            out.push('|');
            let mut row_offsets = Vec::new();
            for (c, cell) in row.iter().enumerate() {
                let pad = widths[c] - cell.width();
                let (left, right) = match self.aligns[c] {
                    Align::Right => (pad, 0),
                    Align::Center => (pad / 2, pad - pad / 2),
                    _ => (0, pad),
                };
                out.push(' ');
                out.push_str(&" ".repeat(left));
                row_offsets.push(out.len());
                out.push_str(cell);
                out.push_str(&" ".repeat(right));
                out.push_str(" |");
            }
            offsets.push(row_offsets);
            if r == 0 {
                out.push('\n');
                out.push_str(&following);
                out.push('|');
                for (c, w) in widths.iter().enumerate() {
                    let dashes = |n: usize| "-".repeat(n);
                    let spec = match self.aligns[c] {
                        Align::None => dashes(w + 2),
                        Align::Left => format!(":{}", dashes(w + 1)),
                        Align::Right => format!("{}:", dashes(w + 1)),
                        Align::Center => format!(":{}:", dashes(*w)),
                    };
                    out.push_str(&spec);
                    out.push('|');
                }
            }
        }
        (out, offsets)
    }

    pub(crate) fn apply(&mut self, op: TableOp, at: Cell) -> Cell {
        let cols = self.aligns.len();
        match op {
            TableOp::InsertRowAbove => {
                let row = at.row.max(1);
                self.rows.insert(row, vec![String::new(); cols]);
                Cell { row, col: at.col }
            }
            TableOp::InsertRowBelow => {
                self.rows.insert(at.row + 1, vec![String::new(); cols]);
                Cell {
                    row: at.row + 1,
                    col: at.col,
                }
            }
            TableOp::InsertColumnLeft | TableOp::InsertColumnRight => {
                let col = if op == TableOp::InsertColumnLeft {
                    at.col
                } else {
                    at.col + 1
                };
                for row in &mut self.rows {
                    row.insert(col, String::new());
                }
                self.aligns.insert(col, Align::None);
                Cell { row: at.row, col }
            }
            TableOp::DeleteRow => {
                if at.row == 0 || self.rows.len() <= 2 {
                    for c in &mut self.rows[at.row] {
                        c.clear();
                    }
                    return at;
                }
                self.rows.remove(at.row);
                Cell {
                    row: at.row.min(self.rows.len() - 1),
                    col: at.col,
                }
            }
            TableOp::DeleteColumn => {
                if cols <= 1 {
                    return at;
                }
                for row in &mut self.rows {
                    row.remove(at.col);
                }
                self.aligns.remove(at.col);
                Cell {
                    row: at.row,
                    col: at.col.min(cols - 2),
                }
            }
            TableOp::Align(a) => {
                self.aligns[at.col] = a;
                at
            }
            TableOp::Format => at,
        }
    }
}

/// Applies a structural table operation and returns the edit with the cursor in the target cell.
pub fn table_edit(doc: &Doc, offset: Byte, op: TableOp) -> Option<Edit> {
    let (mut table, cell) = table_at(doc, doc.fit_at(offset))?;
    let target = table.apply(op, cell);
    Some(replace_table(&table, target, false))
}

/// The caret moved from `from` at `at` to `target` with the table left as it is, its text `select`ed. A cell the source
/// lacks is written at the end of its line, and a row behind the last one is added as a line of its own; where the header
/// has no pipe in front, the row left loses the one it needed while its first cell was empty.
fn move_to(table: &Table, text: &str, at: Byte, from: Cell, target: Cell, select: bool) -> Option<Edit> {
    let mut lines = Vec::new();
    let mut start = table.range.start;
    for l in text.at(table.range.clone()).split('\n') {
        lines.push(start..start + l.len());
        start = start + l.len() + 1;
    }
    let line_of = |row: usize| if row == 0 { 0 } else { row + 1 };
    let following = continuation_of(&table.prefix);
    // A row may stand lazily behind a quote's mark or with less indent than the first line of the table.
    let body_start = |l: &Range<Byte>| {
        let line = text.at(l.clone());
        l.start + common_len(line, &table.prefix).max(common_len(line, &following))
    };
    let body = |i: usize| text.at(body_start(&lines[i])..lines[i].end);
    let piped = body(0).starts_with('|');
    let mut bodies = std::collections::BTreeMap::new();
    if !piped && from.row > 0 && !table.rows[from.row][0].is_empty() {
        let i = line_of(from.row);
        lines.get(i)?;
        if let Some(rest) = without_outer_pipes(body(i), body(0)) {
            bodies.insert(i, rest);
        }
    }
    let len = |c: &Range<Byte>| if select { c.end - c.start } else { 0 };
    let (target_line, mut caret) = if target.row < table.cells.len() {
        let i = line_of(target.row);
        lines.get(i)?;
        let removed = bodies.get(&i).map_or(0, |_: &String| {
            let b = body(i);
            b.strip_prefix('|').map_or(0, |rest| b.len() - rest.trim_start().len())
        });
        let have = written_cells(bodies.get(&i).map_or(body(i), |b| b.as_str()));
        match table.cells[target.row].get(target.col).filter(|_| target.col < have) {
            Some(cell) if bodies.is_empty() => {
                return Some(Edit {
                    range: at..at,
                    replacement: String::new(),
                    selection: cell.start..cell.start + len(cell),
                });
            }
            Some(cell) => (Some(i), (cell.start - body_start(&lines[i]) - removed, len(cell))),
            None => {
                let (b, pos) = with_cell(bodies.get(&i).map_or(body(i), |b| b.as_str()), have, target.col);
                bodies.insert(i, b);
                (Some(i), (pos, 0))
            }
        }
    } else {
        (None, (0, 0))
    };
    let appended = target_line.is_none().then(|| {
        if !piped {
            caret.0 = 2;
            return "| |".to_string();
        }
        let (row, pos) = shaped_like(body(0));
        caret.0 = pos;
        row
    });
    let span: Vec<usize> = bodies.keys().copied().chain(target_line).collect();
    let (first, mut last) = match (span.iter().min(), span.iter().max()) {
        (Some(&f), Some(&l)) => (f, l),
        _ => (lines.len(), lines.len() - 1),
    };
    if appended.is_some() {
        last = lines.len() - 1;
    }
    let range_start = lines.get(first).map_or(table.range.end, |l| l.start);
    let mut replacement = String::new();
    let mut selection = range_start..range_start;
    for (i, line) in lines.iter().enumerate().take(last + 1).skip(first) {
        if i > first {
            replacement.push('\n');
        }
        replacement.push_str(text.at(line.start..body_start(line)));
        if target_line == Some(i) {
            selection.start = range_start + replacement.len() + caret.0;
        }
        replacement.push_str(bodies.get(&i).map_or(body(i), |b| b.as_str()));
    }
    if let Some(row) = appended {
        replacement.push('\n');
        replacement.push_str(&continuation_of(&table.prefix));
        selection.start = range_start + replacement.len() + caret.0;
        replacement.push_str(&row);
    }
    let range_end = lines.get(last).map_or(table.range.end, |l| l.end);
    selection.end = selection.start + caret.1;
    Some(Edit {
        range: range_start..range_end.max(range_start),
        replacement,
        selection,
    })
}

/// A row written `| text` under a `header` without a pipe in front, written as the header is.
fn without_outer_pipes(body: &str, header: &str) -> Option<String> {
    let mut rest = body.strip_prefix('|')?.trim().to_string();
    if !ends_in_pipe(header.trim_end()) && ends_in_pipe(&rest) {
        rest.pop();
        rest.truncate(rest.trim_end().len());
    }
    Some(rest)
}

/// The line of a row whose source writes `have` cells, extended up to cell `col`, and where in it that cell's text goes.
fn with_cell(body: &str, have: usize, col: usize) -> (String, usize) {
    let mut b = body.trim_end().to_string();
    if ends_in_pipe(&b) {
        for _ in have..col {
            b.push_str("  |");
        }
        b.push(' ');
        let pos = b.len();
        b.push_str(" |");
        (b, pos)
    } else {
        for _ in have..col {
            b.push_str(" |");
        }
        b.push_str(" | ");
        let pos = b.len();
        (b, pos)
    }
}

/// An empty row with its pipes where `header` has them, and where its first cell's text goes.
fn shaped_like(header: &str) -> (String, usize) {
    let row: String = header
        .trim_end()
        .chars()
        .map(|c| {
            if c == '|' {
                "|".to_string()
            } else {
                " ".repeat(c.width().unwrap_or(1))
            }
        })
        .collect();
    let pos = row.find(|c| c != '|').map_or(row.len(), |k| (k + 1).min(row.len()));
    (row, pos)
}

/// How many bytes `a` and `b` share at their start, in whole characters.
fn common_len(a: &str, b: &str) -> usize {
    a.char_indices()
        .zip(b.chars())
        .find(|((_, x), y)| x != y)
        .map_or(a.len().min(b.len()), |((i, _), _)| i)
}

/// Whether `s` ends in a pipe that is not escaped.
fn ends_in_pipe(s: &str) -> bool {
    s.ends_with('|') && s[..s.len() - 1].chars().rev().take_while(|&c| c == '\\').count() % 2 == 0
}

/// How many cells the source of a row writes; comrak adds empty ones up to the header's number, which have no place.
fn written_cells(body: &str) -> usize {
    let b = body.trim();
    let b = b.strip_prefix('|').unwrap_or(b);
    let b = if ends_in_pipe(b) { &b[..b.len() - 1] } else { b };
    let mut escaped = false;
    1 + b
        .chars()
        .filter(|&c| {
            let pipe = c == '|' && !escaped;
            escaped = c == '\\' && !escaped;
            pipe
        })
        .count()
}

fn replace_table(table: &Table, target: Cell, select: bool) -> Edit {
    let (rendered, offsets) = table.render();
    let start = table.range.start + offsets[target.row][target.col];
    let len = if select {
        table.rows[target.row][target.col].len()
    } else {
        0
    };
    Edit {
        range: table.range.clone(),
        replacement: rendered,
        selection: start..start + len,
    }
}

/// Moves to the next (or previous) cell, appending a row after the last cell. The table is lined up again only where the
/// row the caret leaves alone stands out of line; otherwise its source stays as it is.
pub fn navigate(doc: &Doc, offset: Byte, way: Direction) -> Option<Edit> {
    let at = doc.fit_at(offset);
    let (table, cell) = table_at(doc, at)?;
    let cols = table.aligns.len();
    let index = cell.row * cols + cell.col;
    let target = match way {
        Direction::Backward => index.saturating_sub(1),
        Direction::Forward => index + 1,
    };
    let target = Cell {
        row: target / cols,
        col: target % cols,
    };
    Some(moved(doc, at, table, cell, target, true))
}

/// Moves to the same column in the next row, appending a row at the end of the table; lined up as `navigate` does.
pub fn move_down(doc: &Doc, offset: Byte) -> Option<Edit> {
    let at = doc.fit_at(offset);
    let (table, cell) = table_at(doc, at)?;
    let target = Cell {
        row: cell.row + 1,
        col: cell.col,
    };
    Some(moved(doc, at, table, cell, target, false))
}

/// The caret moved from `cell` at `at` to `target`, with the table lined up again only if typing put its row out of line.
fn moved(doc: &Doc, at: Byte, mut table: Table, cell: Cell, target: Cell, select: bool) -> Edit {
    let text = doc.text();
    if !only_row_out_of_line(text.at(table.range.clone()), cell.row)
        && let Some(edit) = move_to(&table, text, at, cell, target, select)
    {
        return edit;
    }
    if target.row >= table.rows.len() {
        table.rows.push(vec![String::new(); table.aligns.len()]);
    }
    replace_table(&table, target, select)
}

pub(crate) fn new_table(rows: usize, cols: usize) -> String {
    let rows = rows.max(2);
    let cols = cols.max(1);
    let mut table = Table {
        rows: vec![vec![String::new(); cols]; rows],
        aligns: vec![Align::None; cols],
        range: Byte::default()..Byte::default(),
        prefix: String::new(),
        cells: Vec::new(),
    };
    for (c, cell) in table.rows[0].iter_mut().enumerate() {
        *cell = splat_i18n::tf("Spalte {}", &[&(c + 1).to_string()]);
    }
    table.render().0
}

#[cfg(test)]
mod hidden_cells_tests {
    use super::*;
    use crate::reader::parse;

    #[test]
    fn a_table_with_more_cells_than_its_header_is_not_rewritten() {
        let t = "| a |\n|---|\n| 1 | 2 | 3 |\n";
        assert_eq!(
            navigate(&parse(t), Byte::new(t.find('1').unwrap()), Direction::Forward),
            None
        );
    }

    #[test]
    fn a_cell_the_source_does_not_have_stays_empty() {
        let t = "| a | b |\n|---|---|\n| 1 |\n";
        let edit = table_edit(&parse(t), Byte::new(t.find('a').unwrap()), TableOp::Format).unwrap();
        assert_eq!(edit.replacement, "| a   | b   |\n|-----|-----|\n| 1   |     |");
        let edit = navigate(&parse(t), Byte::new(t.find('1').unwrap()), Direction::Forward).unwrap();
        assert_eq!(
            edit.replacement, "| a   | b   |\n|-----|-----|\n| 1   |     |",
            "lined up to give it a place"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reader::parse;

    fn apply(text: &str, e: &Edit) -> String {
        let mut s = text.to_string();
        e.apply_to(&mut s);
        s
    }

    #[test]
    fn format_aligns_pipes_with_umlauts() {
        let t = "x\n\n|a|bbbb|\n|-|:-:|\n|ä|1|\n\ny\n";
        let d = parse(t);
        let e = table_edit(&d, Byte::new(t.find("|a").unwrap() + 1), TableOp::Format).unwrap();
        let out = apply(t, &e);
        assert_eq!(out, "x\n\n| a   | bbbb |\n|-----|:----:|\n| ä   |  1   |\n\ny\n");
    }

    #[test]
    fn insert_and_delete_columns_and_rows() {
        let t = "| a | b |\n|---|---|\n| 1 | 2 |\n";
        let d = parse(t);
        let at = t.find('1').unwrap();
        let e = table_edit(&d, Byte::new(at), TableOp::InsertColumnRight).unwrap();
        let out = apply(t, &e);
        assert_eq!(out, "| a   |     | b   |\n|-----|-----|-----|\n| 1   |     | 2   |\n");
        assert_eq!(out.at(e.selection.start..e.selection.start + 1), " ");
        let d2 = parse(&out);
        let e2 = table_edit(&d2, Byte::new(out.find('1').unwrap()), TableOp::DeleteRow).unwrap();
        let out2 = apply(&out, &e2);
        assert!(out2.contains("|     |     |     |"));
    }

    #[test]
    fn tab_after_last_cell_appends_row() {
        let t = "| a | b |\n|---|---|\n| 1 | 2 |";
        let d = parse(t);
        let e = navigate(&d, Byte::new(t.find('2').unwrap()), Direction::Forward).unwrap();
        let out = apply(t, &e);
        assert_eq!(out.lines().count(), 4);
        assert!(e.selection.is_empty());
    }

    #[test]
    fn table_in_a_list_item_stays_one_item() {
        let t = "- | a | b |\n  |---|---|\n  | 1 | 2 |\n";
        let d = parse(t);
        let e = table_edit(&d, Byte::new(t.find('1').unwrap()), TableOp::Format).unwrap();
        assert_eq!(apply(t, &e), "- | a   | b   |\n  |-----|-----|\n  | 1   | 2   |\n");
        assert_eq!(continuation_of("> 12. "), ">     ");
        assert_eq!(continuation_of("> > "), "> > ");
    }

    #[test]
    fn table_inside_quote_keeps_prefix() {
        let t = "> | a | b |\n> |---|---|\n> | 1 | 2 |\n";
        let d = parse(t);
        let e = table_edit(&d, Byte::new(t.find('1').unwrap()), TableOp::Format).unwrap();
        let out = apply(t, &e);
        assert_eq!(out, "> | a   | b   |\n> |-----|-----|\n> | 1   | 2   |\n");
    }

    #[test]
    fn behind_the_last_cell_of_a_row_is_still_that_cell() {
        let t = "| a | b |\n|---|---|\n| 1 | 2 |  \n";
        let d = parse(t);
        let (_, cell) = table_at(&d, Byte::new(t.find("2 |").unwrap() + 3)).unwrap();
        assert_eq!((cell.row, cell.col), (1, 1));
    }

    #[test]
    fn shift_tab_goes_back_one_cell() {
        let t = "| a | b |\n|---|---|\n| 1 | 2 |\n";
        let d = parse(t);
        let e = navigate(&d, Byte::new(t.find('2').unwrap()), Direction::Backward).unwrap();
        let out = apply(t, &e);
        assert_eq!(out.at(e.selection.clone()), "1");
    }

    #[test]
    fn spaces_behind_the_table_belong_to_it() {
        let t = "| a |\n|---|\n| 1 |  \n\nx\n";
        let d = parse(t);
        let e = table_edit(&d, Byte::new(t.find('1').unwrap()), TableOp::Format).unwrap();
        assert_eq!(apply(t, &e), "| a   |\n|-----|\n| 1   |\n\nx\n");
    }

    #[test]
    fn right_and_centered_columns_pad_on_their_side() {
        let format = |t: &str| {
            let d = parse(t);
            apply(t, &table_edit(&d, Byte::new(2), TableOp::Format).unwrap())
        };
        assert_eq!(
            format("| aaaaa |\n|----:|\n| b |\n"),
            "| aaaaa |\n|------:|\n|     b |\n"
        );
        assert_eq!(
            format("| aaaaa |\n|:---:|\n| b |\n"),
            "| aaaaa |\n|:-----:|\n|   b   |\n"
        );
    }

    #[test]
    fn tab_and_shift_tab_go_cell_by_cell_through_three_rows() {
        let t = "| a | b |\n|---|---|\n| 1 | 2 |\n| 3 | 4 |\n";
        let d = parse(t);
        let go = |from: char, way: Direction| {
            let e = navigate(&d, Byte::new(t.find(from).unwrap()), way).unwrap();
            let out = apply(t, &e);
            assert_eq!(out.lines().count(), 4, "no new row from {from}");
            out.at(e.selection.clone()).to_string()
        };
        assert_eq!(go('1', Direction::Forward), "2");
        assert_eq!(go('3', Direction::Forward), "4");
        assert_eq!(go('b', Direction::Forward), "1");
        assert_eq!(go('2', Direction::Backward), "1");
        assert_eq!(go('1', Direction::Backward), "b");
        assert_eq!(
            go('a', Direction::Backward),
            "a",
            "the first cell has nothing before it"
        );
    }

    #[test]
    fn moving_through_a_table_leaves_its_source_as_it_is() {
        let t = "> | a | bb |\n> |:-|--:|\n> | 1 |\n> | ä | 4 |\n";
        let d = parse(t);
        for (from, way, selected) in [
            ('a', Direction::Forward, "bb"),
            ('1', Direction::Backward, "bb"),
            ('ä', Direction::Forward, "4"),
            ('4', Direction::Backward, "ä"),
        ] {
            let e = navigate(&d, Byte::new(t.find(from).unwrap()), way).unwrap();
            assert_eq!((e.range.is_empty(), e.replacement.as_str()), (true, ""), "from {from}");
            assert_eq!(t.at(e.selection.clone()), selected, "from {from}");
        }
        let e = move_down(&d, Byte::new(t.find('a').unwrap())).unwrap();
        assert_eq!(
            (e.replacement.as_str(), t.from(e.selection.start).chars().next()),
            ("", Some('1'))
        );
        let e = navigate(&d, Byte::new(t.find('4').unwrap()), Direction::Forward).unwrap();
        let out = apply(t, &e);
        assert_eq!(
            out, "> | a | bb |\n> |:-|--:|\n> | 1 |\n> | ä | 4 |\n> |   |    |\n",
            "a row shaped like the header"
        );
        assert_eq!(e.selection, Byte::new(t.len() + 4)..Byte::new(t.len() + 4));
        let t = "Name | B\n--- | ---\nx | y\nzz | w\n";
        let e = navigate(&parse(t), Byte::new(t.find('w').unwrap()), Direction::Forward).unwrap();
        assert_eq!(
            apply(t, &e),
            "Name | B\n--- | ---\nx | y\nzz | w\n| |\n",
            "a pipe while the first cell is empty"
        );
        let t = "| aaa | b |\n|-----|---|\n| 1 | 2 |\n| 3 | 4 |\n";
        let e = navigate(&parse(t), Byte::new(t.find('4').unwrap()), Direction::Forward).unwrap();
        assert_eq!(
            apply(t, &e),
            "| aaa | b |\n|-----|---|\n| 1 | 2 |\n| 3 | 4 |\n|     |   |\n"
        );
    }

    #[test]
    fn a_row_added_to_a_table_without_outer_pipes_ends_up_written_like_the_others() {
        let step = |t: &str, at: usize, way: Option<Direction>| {
            let d = parse(t);
            let e = match way {
                Some(way) => navigate(&d, Byte::new(at), way),
                None => move_down(&d, Byte::new(at)),
            }
            .unwrap();
            (apply(t, &e), e.selection.start.get())
        };
        let t = "Name | B\n--- | ---\nzz | w\n";
        let (t, at) = step(t, t.find('w').unwrap(), Some(Direction::Forward));
        let typed = format!("{}drei{}", &t[..at], &t[at..]);
        let (t, at) = step(&typed, at + 4, Some(Direction::Forward));
        assert_eq!(t, "Name | B\n--- | ---\nzz | w\ndrei | \n");
        assert_eq!(at, t.len() - 1);
        let typed = format!("{}x{}", &t[..at], &t[at..]);
        let (t, _) = step(&typed, at + 1, None);
        assert_eq!(t, "Name | B\n--- | ---\nzz | w\ndrei | x\n| |\n");
        let t = "Name | B\n--- | ---\n| vier\nzz | w\n";
        let (out, at) = step(t, t.find("vier").unwrap(), None);
        assert_eq!(out, "Name | B\n--- | ---\nvier\nzz | w\n");
        assert_eq!(out.from(Byte::new(at)).chars().next(), Some('z'));
    }

    #[test]
    fn moving_into_a_cell_the_source_lacks_writes_only_that_cell() {
        let t = "| a | bb |\n|---|---|\n| 1 |\n| 3 | 4 |\n";
        let e = navigate(&parse(t), Byte::new(t.find('1').unwrap()), Direction::Forward).unwrap();
        let out = apply(t, &e);
        assert_eq!(out, "| a | bb |\n|---|---|\n| 1 |  |\n| 3 | 4 |\n");
        assert_eq!(out.from(e.selection.start), " |\n| 3 | 4 |\n");
        let t = "a | b | c\n-|-|-\nx\n";
        let e = navigate(&parse(t), Byte::new(t.find('x').unwrap()), Direction::Forward).unwrap();
        let out = apply(t, &e);
        assert_eq!(out, "a | b | c\n-|-|-\nx | \n");
        let d = parse(&out);
        assert_eq!(d.blocks.len(), 1, "still one table");
    }

    #[test]
    fn rows_written_without_the_indent_of_the_first_are_read_from_their_own_start() {
        for t in [
            " a| |\n-|-\n\"`\n😀",
            "  a | b\n  --|--\n| x | y |\nää\n",
            "> | a | b |\n> |---|---|\n| 1 | 2 |\nü\n",
        ] {
            let d = parse(t);
            for at in (0..=t.len()).filter(|&i| t.is_char_boundary(i)) {
                for e in [
                    navigate(&d, Byte::new(at), Direction::Forward),
                    navigate(&d, Byte::new(at), Direction::Backward),
                    move_down(&d, Byte::new(at)),
                ]
                .into_iter()
                .flatten()
                {
                    let out = apply(t, &e);
                    assert!(out.is_char_boundary(e.selection.end.get()), "{t:?} at {at}");
                    assert!(e.selection.start <= e.selection.end, "{t:?} at {at}");
                }
            }
        }
        let t = "  a | b\n  -|-\n| x | y |\n";
        let e = navigate(&parse(t), Byte::new(t.find('x').unwrap()), Direction::Forward).unwrap();
        let out = apply(t, &e);
        assert_eq!(
            out, "  a | b\n  -|-\nx | y\n",
            "the row left is written like the header"
        );
        assert_eq!(out.at(e.selection.clone()), "y");
    }

    #[test]
    fn the_caret_lands_on_its_cell_in_a_row_written_anew() {
        let t = "a | b\n-|-\n| x | y |\n";
        let e = navigate(&parse(t), Byte::new(t.find('x').unwrap()), Direction::Forward).unwrap();
        let out = apply(t, &e);
        assert_eq!(out, "a | b\n-|-\nx | y\n");
        assert_eq!(out.at(e.selection.clone()), "y");
        let e = navigate(&parse(t), Byte::new(t.find('y').unwrap()), Direction::Backward).unwrap();
        let out = apply(t, &e);
        assert_eq!(out, "a | b\n-|-\nx | y\n");
        assert_eq!(out.at(e.selection.clone()), "x");
    }

    #[test]
    fn leaving_a_row_that_typing_put_out_of_line_lines_up_the_table() {
        let t = "| a   | b   |\n|-----|-----|\n| 1x  | 2   |\n| 3   | 4   |\n";
        let typed = "| a   | b   |\n|-----|-----|\n| 1xyz  | 2   |\n| 3   | 4   |\n";
        let e = navigate(&parse(typed), Byte::new(typed.find('y').unwrap()), Direction::Forward).unwrap();
        assert_eq!(
            apply(typed, &e),
            "| a    | b   |\n|------|-----|\n| 1xyz | 2   |\n| 3    | 4   |\n"
        );
        let e = navigate(&parse(t), Byte::new(t.find('x').unwrap()), Direction::Forward).unwrap();
        assert_eq!(e.replacement, "", "a table in line stays as it is");
    }

    #[test]
    fn return_goes_down_one_row_in_the_same_column() {
        let t = "| a | b |\n|---|---|\n| 1 | 2 |\n| 3 | 4 |\n";
        let d = parse(t);
        let down = |from: char| {
            let e = move_down(&d, Byte::new(t.find(from).unwrap())).unwrap();
            let mut s = t.to_string();
            e.apply_to(&mut s);
            s.from(e.selection.start).chars().next().unwrap()
        };
        assert_eq!(down('b'), '2');
        assert_eq!(down('2'), '4');
    }

    #[test]
    fn only_quote_marks_repeat_and_list_marks_become_indentation() {
        assert_eq!(continuation_of("> "), "> ");
        assert_eq!(continuation_of("- "), "  ");
        assert_eq!(continuation_of("1. "), "   ");
        assert_eq!(continuation_of(". "), "  ", "no number, still in line with the text");
        assert_eq!(continuation_of("[^1]: "), "      ", "a footnote's label stands once");
        assert_eq!(continuation_of("- [ ] "), "      ", "a checkbox stands once");
        assert_eq!(continuation_of("1 "), "  ", "no mark");
    }
}
