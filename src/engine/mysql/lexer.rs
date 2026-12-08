use anyhow::Result;

use std::ops::Range;

use crate::engine::{Bind, Engine, Kind, Sql, Token, cut};

#[cfg(test)]
#[path = "lexer_spec.rs"]
mod spec;

/// sqlc writes every parameter as `?`, numbered by its position, so a parameter used twice is two.
pub fn sql(text: &str, params: &[Bind]) -> Result<Sql> {
    let chars: Vec<char> = text.chars().collect();
    cut(&chars, &scan(&chars).tokens, params, Engine::MySql)
}

/// Unlike PostgreSQL, MySQL lets an identifier start with a `$`.
pub fn is_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    let first = chars.next();
    first.is_some_and(|c| continues_identifier(c) && !c.is_ascii_digit()) && chars.all(continues_identifier)
}

fn continues_identifier(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '$' || !c.is_ascii()
}

pub fn tokens(sql: &[char], allow_executable_comments: bool) -> Vec<Token> {
    let scanned = scan(sql);
    if scanned.executable_comment && !allow_executable_comments {
        return Vec::new();
    }
    crate::engine::tokens(sql, &scanned.tokens)
}

struct Scanned {
    tokens: Vec<(Range<usize>, Kind)>,
    executable_comment: bool,
}

/// The tokens of `sql` and their kinds, as MySQL's lexer (`sql_lex.cc`) scans them under its default SQL mode, without
/// whitespace and comments. We only need enough of it to tell code from strings, quoted identifiers and comments.
///
/// A comment is `#` or `-- ` (two dashes, then whitespace) to the end of the line, or a `/* ... */` that does not
/// nest. A string (`'...'` or `"..."`) and a quoted identifier (`` `...` ``) are one token: a quote doubled inside
/// continues one, and so does a quote after a backslash in a string. A word or a number is read whole, and a word may
/// start with a digit (`2nd`) where it is no number (`12`, `1e3`, `0x1F`).
fn scan(sql: &[char]) -> Scanned {
    // Just past the quote that closes the one at `i`.
    let quoted = |i: usize, close: char, escapes: bool| {
        let mut j = i + 1;
        loop {
            match sql[j.min(sql.len())..] {
                [] => return sql.len(),
                ['\\', _, ..] if escapes => j += 2,
                [c, d, ..] if c == close && d == close => j += 2,
                [c, ..] if c == close => return j + 1,
                _ => j += 1,
            }
        }
    };
    let line_end = |i: usize| (i..sql.len()).find(|&j| sql[j] == '\n').map_or(sql.len(), |j| j + 1);
    let mut tokens = Vec::new();
    let mut executable_comment = false;
    let mut i = 0;
    while i < sql.len() {
        let (end, kind) = match sql[i..] {
            ['#', ..] => (line_end(i), None),
            ['-', '-', c, ..] if c.is_whitespace() || c.is_control() => (line_end(i), None),
            ['-', '-'] => (sql.len(), None),
            ['/', '*', ref rest @ ..] => {
                executable_comment |= matches!(rest, ['!', ..] | ['M', '!', ..]);
                let end = (i + 2..sql.len()).find(|&j| sql[j..].starts_with(&['*', '/']));
                (end.map_or(sql.len(), |j| j + 2), None)
            }
            [c, ..] if c.is_whitespace() => (i + 1, None),
            [quote @ ('\'' | '"'), ..] => (quoted(i, quote, true), Some(Kind::String)),
            ['`', ..] => (quoted(i, '`', false), Some(Kind::Quoted)),
            ['?', ..] => (i + 1, Some(Kind::Placeholder)),
            [c, ..] if continues_identifier(c) => {
                let end = i + sql[i..].iter().take_while(|&&c| continues_identifier(c)).count();
                let word: String = sql[i..end].iter().collect();
                let radix = ["0x", "0X", "0b", "0B"].iter().any(|prefix| word.starts_with(prefix));
                let number = c.is_ascii_digit() && (radix || word.parse::<f64>().is_ok());
                (end, Some(if number { Kind::Number } else { Kind::Word }))
            }
            _ => (i + 1, Some(Kind::Symbol)),
        };
        if let Some(kind) = kind {
            tokens.push((i..end, kind));
        }
        i = end;
    }
    Scanned {
        tokens,
        executable_comment,
    }
}
