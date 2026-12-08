use anyhow::{Result, bail};

use std::ops::Range;

use crate::engine::{Bind, Engine, Kind, Sql, Token, cut};
use crate::problem::Problem;
use crate::sqlc_typing::bindings;

#[cfg(test)]
#[path = "lexer_spec.rs"]
mod spec;

/// A named parameter sqlc left as written, as it does in a statement it does not analyse, is an error.
pub fn sql(text: &str, params: &[Bind]) -> Result<Sql> {
    let chars: Vec<char> = text.chars().collect();
    let scanned = scan(&chars);
    if let Some(param) = adjacent_at_name(&chars, &scanned) {
        return Err(bindings::named_placeholder(Engine::PostgreSql, &param));
    }
    if let Some((operator, name)) = operator_at_name(&chars, &scanned) {
        bail!(Problem::new(
            format!("PostgreSQL reads {operator}{name} as the operator {operator}, so sqlc saw no parameter there"),
            format!("write a space before @{name}")
        ));
    }
    cut(&chars, &scanned, params, Engine::PostgreSql)
}

/// `dolq_cont` in `scan.l`, which continues a dollar-quote tag.
fn is_tag(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || !c.is_ascii()
}

/// `ident_cont` in `scan.l`.
fn continues_identifier(c: char) -> bool {
    is_tag(c) || c == '$'
}

/// `space` in `scan.l`.
fn is_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0b' | '\x0c')
}

/// `identifier` in `scan.l`.
pub fn is_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(starts_identifier) && chars.all(continues_identifier)
}

/// The first `@name` sqlc left as written: a lone `@` right before what starts an identifier, as `@ amount` with a
/// space is PostgreSQL's operator. A leftover would run as that operator too: `@amount` is the absolute value of a
/// column `amount`!
fn adjacent_at_name(sql: &[char], scanned: &[(Range<usize>, Kind)]) -> Option<String> {
    let text = |range: &Range<usize>| sql[range.clone()].iter().collect::<String>();
    scanned.windows(2).find_map(|pair| {
        let ((at, kind), (next, _)) = (&pair[0], &pair[1]);
        let is_name = *kind == Kind::Symbol
            && text(at) == "@"
            && (sql.get(at.end)).is_some_and(|&c| c == '"' || starts_identifier(c));
        is_name.then(|| format!("@{}", text(next)))
    })
}

/// The first `@name` that PostgreSQL reads into the operator before it, with that operator: `id=@id` is the operator
/// `=@`, which does not exist. An operator of PostgreSQL's own that ends in `@` is that operator (`tags <@allowed`).
fn operator_at_name(sql: &[char], scanned: &[(Range<usize>, Kind)]) -> Option<(String, String)> {
    const OPERATORS: &[&str] = &["<@", "@@", "@@@", "@-@"];
    let text = |range: &Range<usize>| sql[range.clone()].iter().collect::<String>();
    scanned.windows(2).find_map(|pair| {
        let ((at, kind), (next, _)) = (&pair[0], &pair[1]);
        let operator = text(at);
        let is_name = *kind == Kind::Symbol
            && operator.len() > 1
            && operator.ends_with('@')
            && !OPERATORS.contains(&operator.as_str())
            && (sql.get(at.end)).is_some_and(|&c| c == '"' || starts_identifier(c));
        is_name.then(|| (operator, text(next)))
    })
}

pub fn tokens(sql: &[char]) -> Vec<Token> {
    crate::engine::tokens(sql, &scan(sql))
}

/// The tokens of `sql` and their kinds, as PostgreSQL's lexer (`scan.l`) scans them, without whitespace and comments.
/// We only need enough of it to tell code from strings, quoted identifiers and comments, and `tests/python/scanner.py`
/// holds it to libpg_query, which sqlc parses with.
///
/// A comment is `--` to the end of the line (`\n` or `\r`), or a nested `/* ... */`. A string is one token: `'...'`
/// (with `''` and, in an `E` string, `\'`), `$tag$ ... $tag$`, and the quoted identifier `"..."`. An identifier
/// continues with `$` (`a$1`), a number is read whole (`0x1F` of `0x1F$1`), and an operator ends where a comment
/// starts.
fn scan(sql: &[char]) -> Vec<(Range<usize>, Kind)> {
    let run =
        |from: usize, continues: fn(char) -> bool| from + sql[from..].iter().take_while(|&&c| continues(c)).count();
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < sql.len() {
        let (end, kind) = match sql[i..] {
            ['-', '-', ..] => {
                let end = (i..sql.len()).find(|&j| matches!(sql[j], '\n' | '\r'));
                (end.map_or(sql.len(), |j| j + 1), None)
            }
            ['/', '*', ..] => {
                let (mut depth, mut j) = (1, i + 2);
                while depth > 0 && j < sql.len() {
                    match sql[j..] {
                        ['/', '*', ..] => (depth, j) = (depth + 1, j + 2),
                        ['*', '/', ..] => (depth, j) = (depth - 1, j + 2),
                        _ => j += 1,
                    }
                }
                (j, None)
            }
            [c, ..] if is_space(c) => (i + 1, None),
            ['E' | 'e', '\'', ..] => (string_end(sql, i + 1, true), Some(Kind::String)),
            ['\'', ..] => (string_end(sql, i, false), Some(Kind::String)),
            ['"', ..] => (find_end(sql, i + 1, &['"']), Some(Kind::Quoted)),
            ['$', c, ..] if c.is_ascii_digit() => (run(i + 1, |c| c.is_ascii_digit()), Some(Kind::Placeholder)),
            ['$', ..] => match run(i + 1, is_tag) {
                tag if sql.get(tag) == Some(&'$') => (find_end(sql, tag + 1, &sql[i..=tag]), Some(Kind::String)),
                _ => (i + 1, Some(Kind::Symbol)),
            },
            [c, ..] if starts_identifier(c) => (run(i, continues_identifier), Some(Kind::Word)),
            [c, ..] if is_tag(c) => (run(i, is_tag), Some(Kind::Number)),
            [c, ..] if is_operator(c) => {
                let mut end = i + 1;
                while end < sql.len() && is_operator(sql[end]) && !matches!(sql[end..], ['-', '-', ..] | ['/', '*', ..])
                {
                    end += 1;
                }
                (end, Some(Kind::Symbol))
            }
            _ => (i + 1, Some(Kind::Symbol)),
        };
        if let Some(kind) = kind {
            tokens.push((i..end, kind));
        }
        i = end;
    }
    tokens
}

/// `ident_start` in `scan.l`.
fn starts_identifier(c: char) -> bool {
    is_tag(c) && !c.is_ascii_digit()
}

/// `op_chars` in `scan.l`.
fn is_operator(c: char) -> bool {
    "~!@#^&|`?+-*/%<>=".contains(c)
}

/// Just past the first `end` in `sql` from `from`, or the end of `sql`.
fn find_end(sql: &[char], from: usize, end: &[char]) -> usize {
    (from..=sql.len().saturating_sub(end.len()))
        .find(|&j| sql[j..].starts_with(end))
        .map_or(sql.len(), |j| j + end.len())
}

/// Just past the string literal whose quote is at `i`, where `\` escapes a character in an `E` string. A quote right
/// after its closing quote (`''`) continues it, and so does one after whitespace holding a newline (`quotecontinue` in
/// `scan.l`): `E'a'` `\n` `'\'b'` is one string.
///
/// NOTE: PostgreSQL also takes a `--` comment for that whitespace, but libpg_query, which sqlc parses and numbers
/// placeholders with, does not, so neither do we.
fn string_end(sql: &[char], mut i: usize, escapes: bool) -> usize {
    loop {
        let mut j = i + 1;
        while j < sql.len() && sql[j] != '\'' {
            j += if escapes && sql[j] == '\\' { 2 } else { 1 };
        }
        let end = (j + 1).min(sql.len());
        let space = sql[end..].iter().take_while(|&&c| is_space(c)).count();
        let newline = sql[end..end + space].iter().any(|c| matches!(c, '\n' | '\r'));
        match sql.get(end + space) {
            Some('\'') if space == 0 || newline => i = end + space,
            _ => return end,
        }
    }
}
