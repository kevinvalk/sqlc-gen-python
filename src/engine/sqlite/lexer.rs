use anyhow::Result;

use std::ops::Range;

use crate::engine::{Bind, Engine, Kind, Sql, Token, cut};
use crate::sqlc_typing::bindings;

#[cfg(test)]
#[path = "lexer_spec.rs"]
mod spec;

/// sqlc writes a parameter as `?`, or as `?N` where one is used again. A named parameter (`:name`, `@name`, `$name`)
/// is an error, as sqlc rewrites each one it reads and a driver binds positions.
pub fn sql(text: &str, params: &[Bind]) -> Result<Sql> {
    let chars: Vec<char> = text.chars().collect();
    let scanned = scan(&chars);
    if let Some((range, _)) =
        (scanned.iter()).find(|(range, kind)| *kind == Kind::Placeholder && chars[range.start] != '?')
    {
        let name: String = chars[range.clone()].iter().collect();
        return Err(bindings::named_placeholder(Engine::Sqlite, &name));
    }
    cut(&chars, &scanned, params, Engine::Sqlite)
}

fn starts_identifier(c: char) -> bool {
    c.is_ascii_alphabetic() || c == '_' || !c.is_ascii()
}

fn continues_identifier(c: char) -> bool {
    starts_identifier(c) || c.is_ascii_digit() || c == '$'
}

/// A name SQLite's tokenizer (`tokenize.c`) reads as one word.
pub fn is_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(starts_identifier) && chars.all(continues_identifier)
}

pub fn tokens(sql: &[char]) -> Vec<Token> {
    crate::engine::tokens(sql, &scan(sql))
}

/// The tokens of `sql` and their kinds, as SQLite's tokenizer (`tokenize.c`) scans them, without whitespace and
/// comments. We only need enough of it to tell code from strings, quoted identifiers and comments.
///
/// A comment is `--` to the end of the line, or a `/* ... */` that does not nest. A string (`'...'`) and a quoted
/// identifier (`"..."`, `` `...` ``, `[...]`) are one token, a quote doubled inside continuing one. A word or a number
/// is read whole, and so is a placeholder or a variable: `?` and its digits, or `:`, `@` or `$` and an identifier's
/// characters.
fn scan(sql: &[char]) -> Vec<(Range<usize>, Kind)> {
    let run =
        |from: usize, continues: fn(char) -> bool| from + sql[from..].iter().take_while(|&&c| continues(c)).count();
    // Just past the quote that closes the one at `i`, a doubled one continuing (but never a doubled `]`)
    let quoted = |i: usize, close: char| {
        let mut j = i + 1;
        loop {
            match sql[j.min(sql.len())..] {
                [] => return sql.len(),
                [c, d, ..] if c == close && d == close && close != ']' => j += 2,
                [c, ..] if c == close => return j + 1,
                _ => j += 1,
            }
        }
    };
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < sql.len() {
        let (end, kind) = match sql[i..] {
            ['-', '-', ..] => {
                let end = (i..sql.len()).find(|&j| sql[j] == '\n');
                (end.map_or(sql.len(), |j| j + 1), None)
            }
            ['/', '*', ..] => {
                let end = (i + 2..sql.len()).find(|&j| sql[j..].starts_with(&['*', '/']));
                (end.map_or(sql.len(), |j| j + 2), None)
            }
            [c, ..] if c.is_whitespace() => (i + 1, None),
            ['\'', ..] => (quoted(i, '\''), Some(Kind::String)),
            [quote @ ('"' | '`'), ..] => (quoted(i, quote), Some(Kind::Quoted)),
            ['[', ..] => (quoted(i, ']'), Some(Kind::Quoted)),
            ['?', ..] => (run(i + 1, |c| c.is_ascii_digit()), Some(Kind::Placeholder)),
            [':' | '@' | '$', c, ..] if continues_identifier(c) => {
                (run(i + 1, continues_identifier), Some(Kind::Placeholder))
            }
            [c, ..] if c.is_ascii_digit() => (run(i, continues_identifier), Some(Kind::Number)),
            [c, ..] if continues_identifier(c) => (run(i, continues_identifier), Some(Kind::Word)),
            _ => (i + 1, Some(Kind::Symbol)),
        };
        if let Some(kind) = kind {
            tokens.push((i..end, kind));
        }
        i = end;
    }
    tokens
}
