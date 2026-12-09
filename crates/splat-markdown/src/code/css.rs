//! A style sheet's at-rules, selectors and properties besides its strings, comments and numbers. Each statement is told
//! from its own line, as an editor that lexes line by line sees no more: a selector where `{` ends it, a declaration
//! where a `:` stands in it before `;`, `}` or the line's end.

use std::ops::Range;

use super::{CodeToken, is_word, string_end};

type Tokens = Vec<(Range<usize>, CodeToken)>;

/// Where a statement ends on its line and what decides its kind.
struct Statement {
    end: usize,
    opens_block: bool,
    has_colon: bool,
}

pub(super) fn tokens(code: &str, line_comments: bool) -> Tokens {
    let mut out = Vec::new();
    let mut at = 0;
    while let Some(c) = code[at..].chars().next() {
        if let Some((end, kind)) = construct(code, at, line_comments) {
            out.push((at..end, kind));
            at = end;
        } else if c.is_whitespace() || matches!(c, '{' | '}' | ';') {
            at += c.len_utf8();
        } else {
            let statement = statement(code, at, line_comments);
            let end = statement.end.max(at + c.len_utf8());
            if c == '@' {
                at_rule(code, at..end, line_comments, &mut out);
            } else if statement.opens_block {
                selector(code, at..end, line_comments, &mut out);
            } else if statement.has_colon {
                declaration(code, at..end, line_comments, &mut out);
            } else {
                values(code, at..end, line_comments, &mut out);
            }
            at = end;
        }
    }
    out
}

/// The end and kind of the comment or string that starts at `at`; `line_comments` for SCSS and Less, where `//` comments
/// out the rest of its line.
fn construct(code: &str, at: usize, line_comments: bool) -> Option<(usize, CodeToken)> {
    let rest = &code[at..];
    if let Some(body) = rest.strip_prefix("/*") {
        let end = body.find("*/").map_or(code.len(), |k| at + 2 + k + 2);
        return Some((end, CodeToken::Comment));
    }
    // Behind `:` or `(` it is an address, as in `url(http://a.b)` and `url(//a.b)`, which Sass reads as one.
    if line_comments && rest.starts_with("//") && !code[..at].ends_with([':', '(']) {
        let end = rest.find('\n').map_or(code.len(), |k| at + k);
        return Some((end, CodeToken::Comment));
    }
    let quote = rest.chars().next().filter(|&c| matches!(c, '"' | '\''))?;
    Some((string_end(code, at, quote, true), CodeToken::String))
}

/// The statement that starts at `start`, which ends before `{`, `;` or `}` outside brackets, at the end of its line, or
/// where a comment or string begins that runs on to the next line.
fn statement(code: &str, start: usize, line_comments: bool) -> Statement {
    let mut depth = 0usize;
    let mut has_colon = false;
    let mut at = start;
    while let Some(c) = code[at..].chars().next() {
        if let Some((end, _)) = construct(code, at, line_comments) {
            if code[at..end].contains('\n') {
                break;
            }
            at = end;
            continue;
        }
        match c {
            '\n' => break,
            '{' | ';' | '}' if depth == 0 => {
                return Statement {
                    end: at,
                    opens_block: c == '{',
                    has_colon,
                };
            }
            '(' | '[' => depth += 1,
            ')' | ']' => depth = depth.saturating_sub(1),
            ':' if depth == 0 => has_colon = true,
            _ => {}
        }
        at += c.len_utf8();
    }
    Statement {
        end: at,
        opens_block: false,
        has_colon,
    }
}

/// How long the identifier is that `s` starts with: letters, digits, `_` and `-`, holding one that is no `-`, and
/// starting with neither a digit nor a `-` in front of one, which begin a number.
fn ident_len(s: &str) -> usize {
    let mut chars = s.chars();
    let starts_number = match chars.next() {
        Some('-') => chars.next().is_some_and(|c| c.is_ascii_digit()),
        Some(c) => c.is_ascii_digit(),
        None => true,
    };
    if starts_number {
        return 0;
    }
    let len = s.find(|c: char| !(is_word(c) || c == '-')).unwrap_or(s.len());
    if s[..len].chars().any(is_word) { len } else { 0 }
}

/// How long the number is that `s` starts with, its unit or `%` included.
fn number_len(s: &str) -> usize {
    s.find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '%' | '_')))
        .unwrap_or(s.len())
}

fn at_rule(code: &str, range: Range<usize>, line_comments: bool, out: &mut Tokens) {
    let name = 1 + ident_len(&code[range.start + 1..range.end]);
    if name > 1 {
        out.push((range.start..range.start + name, CodeToken::Keyword));
    }
    values(code, range.start + name..range.end, line_comments, out);
}

fn declaration(code: &str, range: Range<usize>, line_comments: bool, out: &mut Tokens) {
    let rest = &code[range.clone()];
    let sigil = usize::from(rest.starts_with('$'));
    let ident = ident_len(&rest[sigil..]);
    let name = if ident > 0 { sigil + ident } else { 0 };
    if name > 0 {
        out.push((range.start..range.start + name, CodeToken::Keyword));
    }
    values(code, range.start + name..range.end, line_comments, out);
}

fn selector(code: &str, range: Range<usize>, line_comments: bool, out: &mut Tokens) {
    let mut at = range.start;
    while let Some(c) = code[at..range.end].chars().next() {
        let rest = &code[at..range.end];
        if let Some((end, kind)) = construct(code, at, line_comments) {
            out.push((at..end, kind));
            at = end;
            continue;
        }
        let prefix = ["::", ":", ".", "#", "&"]
            .iter()
            .find(|p| rest.starts_with(**p))
            .map_or(0, |p| p.len());
        let ident = ident_len(&rest[prefix..]);
        let (len, kind) = if ident > 0 {
            (prefix + ident, Some(CodeToken::Selector))
        } else if matches!(c, '&' | '*') {
            (1, Some(CodeToken::Selector))
        } else if c.is_ascii_digit() {
            (number_len(rest), Some(CodeToken::Number))
        } else {
            (c.len_utf8(), None)
        };
        if let Some(kind) = kind {
            out.push((at..at + len, kind));
        }
        at += len;
    }
}

/// The strings, comments, numbers, colors and `!important` of a value; its words keep the color of plain text.
fn values(code: &str, range: Range<usize>, line_comments: bool, out: &mut Tokens) {
    let mut at = range.start;
    while let Some(c) = code[at..range.end].chars().next() {
        let rest = &code[at..range.end];
        if let Some((end, kind)) = construct(code, at, line_comments) {
            out.push((at..end, kind));
            at = end;
            continue;
        }
        let ident = ident_len(rest);
        let hash = if c == '#' {
            rest[1..]
                .find(|c: char| !(is_word(c) || c == '-'))
                .unwrap_or(rest.len() - 1)
        } else {
            0
        };
        let color = (3..=8).contains(&hash) && rest[1..=hash].chars().all(|c| c.is_ascii_hexdigit());
        let important = c == '!' && rest.get(1..10).is_some_and(|w| w.eq_ignore_ascii_case("important"));
        let (len, kind) = if color {
            (1 + hash, Some(CodeToken::Number))
        } else if c == '#' {
            (1 + hash, None)
        } else if important && ident_len(&rest[10..]) == 0 {
            (10, Some(CodeToken::Keyword))
        } else if c.is_ascii_digit() {
            (number_len(rest), Some(CodeToken::Number))
        } else if ident > 0 {
            (ident, None)
        } else {
            (c.len_utf8(), None)
        };
        if let Some(kind) = kind {
            out.push((at..at + len, kind));
        }
        at += len;
    }
}

#[cfg(test)]
mod tests {
    use super::super::tokens;
    use super::*;

    fn tokens_of<'a>(info: &str, code: &'a str) -> Vec<(&'a str, CodeToken)> {
        tokens(info, code).into_iter().map(|(r, t)| (&code[r], t)).collect()
    }

    #[test]
    fn selectors_properties_and_values_of_a_rule() {
        let t = tokens_of(
            "css",
            ".nav > a:hover, #main [type=\"text\"]::before, * {\n  color: #fff !IMPORTANT;\n  margin: -2px 0 auto; \
             /* x */\n}\n",
        );
        assert_eq!(
            t,
            vec![
                (".nav", CodeToken::Selector),
                ("a", CodeToken::Selector),
                (":hover", CodeToken::Selector),
                ("#main", CodeToken::Selector),
                ("type", CodeToken::Selector),
                ("\"text\"", CodeToken::String),
                ("::before", CodeToken::Selector),
                ("*", CodeToken::Selector),
                ("color", CodeToken::Keyword),
                ("#fff", CodeToken::Number),
                ("!IMPORTANT", CodeToken::Keyword),
                ("margin", CodeToken::Keyword),
                ("2px", CodeToken::Number),
                ("0", CodeToken::Number),
                ("/* x */", CodeToken::Comment),
            ]
        );
    }

    #[test]
    fn at_rules_keyframes_and_the_variables_of_scss() {
        let t = tokens_of(
            "scss",
            "@media (max-width: 600px) {\n  @font-face { src: url('a.woff') }\n  @keyframes spin { 50% { opacity: .5 } \
             }\n}\n$gap: 2px;\n&:hover { --size: 1.5em; }\n",
        );
        assert_eq!(
            t,
            vec![
                ("@media", CodeToken::Keyword),
                ("600px", CodeToken::Number),
                ("@font-face", CodeToken::Keyword),
                ("src", CodeToken::Keyword),
                ("'a.woff'", CodeToken::String),
                ("@keyframes", CodeToken::Keyword),
                ("50%", CodeToken::Number),
                ("opacity", CodeToken::Keyword),
                ("5", CodeToken::Number),
                ("$gap", CodeToken::Keyword),
                ("2px", CodeToken::Number),
                ("&", CodeToken::Selector),
                (":hover", CodeToken::Selector),
                ("--size", CodeToken::Keyword),
                ("1.5em", CodeToken::Number),
            ]
        );
    }

    #[test]
    fn a_statement_is_told_from_its_own_line() {
        let t = tokens_of(
            "css",
            "a,\nb\n{\n/* x\ny */ c: d; background: url(a;b:c) red; content: \"z\\\nw\" #12345g !importantly\n",
        );
        assert_eq!(
            t,
            vec![
                ("/* x\ny */", CodeToken::Comment),
                ("c", CodeToken::Keyword),
                ("background", CodeToken::Keyword),
                ("content", CodeToken::Keyword),
                ("\"z\\\nw\"", CodeToken::String),
            ]
        );
    }

    #[test]
    fn scss_and_less_comment_out_the_rest_of_a_line_but_not_an_address() {
        let code = "// Don't: .a { b }\n.a { color: red; // it's: .b {\n  background: url(http://x.y/a.png) url(//x.y/b.png); }\n";
        for info in ["scss", "less"] {
            assert_eq!(
                tokens_of(info, code),
                vec![
                    ("// Don't: .a { b }", CodeToken::Comment),
                    (".a", CodeToken::Selector),
                    ("color", CodeToken::Keyword),
                    ("// it's: .b {", CodeToken::Comment),
                    ("background", CodeToken::Keyword),
                ],
                "{info}"
            );
        }
        assert_eq!(tokens_of("css", "// x\n"), vec![]);
    }

    #[test]
    fn what_starts_no_name_stays_plain() {
        assert_eq!(tokens_of("css", "@ { : x }"), vec![]);
        assert_eq!(ident_len(""), 0);
        assert_eq!(ident_len("--"), 0);
        assert_eq!(ident_len("-1px"), 0);
        assert_eq!(ident_len("-webkit-box rest"), "-webkit-box".len());
    }
}
