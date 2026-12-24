use anyhow::Result;

use std::ops::Range;

use crate::engine::{Kind, Statement, Token, escapes_quote};
use crate::problem::Problem;
use crate::sqlc_typing::bindings;

#[cfg(test)]
#[path = "lexer_spec.rs"]
mod spec;

/// Fails for what sqlc's rewriter left as written or misread.
pub fn check(statement: &Statement) -> Result<()> {
    // sqlc does not rewrite `@"name"`, which PostgreSQL reads as the absolute value of a column, and `=@"name"` as an
    // operator it does not have. We leave `@ name` and the operators it does have to PostgreSQL.
    const OPERATORS: &[&str] = &["<@", "^@", "@@", "@@@", "@-@"];
    for [operator, name] in statement.code.array_windows() {
        if operator.text.ends_with('@')
            && !OPERATORS.contains(&operator.text.as_str())
            && operator.range.end == name.range.start
            && name.text.starts_with(|c| c == '"' || starts_identifier(c))
        {
            return Err(bindings::unrewritten(&format!("@{}", statement.original(name))));
        }
    }

    // sqlc's rewriter takes a string that a new line continues for one of its own, without the escapes of its `E`, so
    // it ends that at a `\'` and takes the rest for code: it writes `$1` over an `@name` in the text!
    let is_misread = |token: &&Token| {
        let literal: Vec<char> = token.text.chars().collect();
        matches!(literal[..], ['E' | 'e', '\'', ..])
            && escapes_quote(&String::from_iter(&literal[string_end(&literal, 1, true, false)..]))
    };
    if let Some(token) = statement
        .code
        .iter()
        .filter(|t| t.kind == Kind::String)
        .find(is_misread)
    {
        return Err(Problem::new(
            format!(
                "sqlc misreads the rest of the file after {}, as it reads no \\' past its first line",
                token.text
            ),
            "write the quote as '', or the whole string on one line with \\n",
        )
        .into());
    }
    Ok(())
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

/// The tokens of `sql` and their kinds, as PostgreSQL's lexer (`scan.l`) scans them, without whitespace and comments.
/// We only need enough of it to tell code from strings, quoted identifiers and comments, and `tests/python/scanner.py`
/// holds it to libpg_query.
///
/// A comment is `--` to the end of the line (`\n` or `\r`), or a nested `/* ... */`. A string is one token: `'...'`
/// (with `''` and, in an `E` string, `\'`), `$tag$ ... $tag$`, and the quoted identifier `"..."`. An identifier
/// continues with `$` (`a$1`), a number is read whole (`0x1F` of `0x1F$1`), and an operator ends where a comment
/// starts.
pub fn scan(sql: &[char]) -> Vec<(Range<usize>, Kind)> {
    let run =
        |from: usize, continues: fn(char) -> bool| from + sql[from..].iter().take_while(|&&c| continues(c)).count();
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < sql.len() {
        let (end, kind) = match sql[i..] {
            ['-', '-', ..] => (line_end(sql, i), None),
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
            ['E' | 'e', '\'', ..] => (string_end(sql, i + 1, true, true), Some(Kind::String)),
            ['\'', ..] => (string_end(sql, i, false, true), Some(Kind::String)),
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

/// Just past the line `from` is in, or the end of `sql`.
fn line_end(sql: &[char], from: usize) -> usize {
    (from..sql.len())
        .find(|&j| matches!(sql[j], '\n' | '\r'))
        .map_or(sql.len(), |j| j + 1)
}

/// Just past the first `end` in `sql` from `from`, or the end of `sql`.
fn find_end(sql: &[char], from: usize, end: &[char]) -> usize {
    (from..=sql.len().saturating_sub(end.len()))
        .find(|&j| sql[j..].starts_with(end))
        .map_or(sql.len(), |j| j + end.len())
}

/// Just past the string literal whose quote is at `i`, where `\` escapes a character in an `E` string. A quote right
/// after its closing quote (`''`) continues it, and so does one after whitespace and `--` comments holding a newline
/// (`quotecontinue` in `scan.l`) where `continues`: `E'a'` `\n` `'\'b'` is one string.
fn string_end(sql: &[char], mut i: usize, escapes: bool, continues: bool) -> usize {
    loop {
        let mut j = i + 1;
        while j < sql.len() && sql[j] != '\'' {
            j += if escapes && sql[j] == '\\' { 2 } else { 1 };
        }
        let end = (j + 1).min(sql.len());
        let mut next = end;
        loop {
            match sql[next..] {
                ['-', '-', ..] => next = line_end(sql, next),
                [c, ..] if is_space(c) => next += 1,
                _ => break,
            }
        }
        let newline = sql[end..next].iter().any(|c| matches!(c, '\n' | '\r'));
        match sql.get(next) {
            Some('\'') if next == end || (continues && newline) => i = next,
            _ => return end,
        }
    }
}
