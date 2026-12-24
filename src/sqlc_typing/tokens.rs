use crate::engine::{Kind, Token};

/// A token with the depth of parentheses and brackets it stands at.
pub(super) type Leveled<'t> = (usize, Kind, &'t str);

/// A parenthesis or a bracket itself stands at the depth outside it.
pub(super) fn leveled(tokens: &[Token]) -> Vec<Leveled<'_>> {
    let mut depth = 0usize;
    (tokens.iter())
        .map(|token| {
            let text = token.text.as_str();
            if matches!(text, ")" | "]") {
                depth = depth.saturating_sub(1);
            }
            let level = depth;
            if matches!(text, "(" | "[") {
                depth += 1;
            }
            (level, token.kind, text)
        })
        .collect()
}

/// Tokens from inside parentheses, leveled again so that their own top is 0.
pub(super) fn lowered<'t>(tokens: &[Leveled<'t>]) -> Vec<Leveled<'t>> {
    let depth = tokens.first().map_or(0, |&(d, _, _)| d);
    (tokens.iter())
        .map(|&(d, k, t)| (d.saturating_sub(depth), k, t))
        .collect()
}

/// Whether `token` is one of `words`, ignoring case.
pub(super) fn is(token: &str, words: &[&str]) -> bool {
    words.iter().any(|word| token.eq_ignore_ascii_case(word))
}

/// Whether `kind` is a name's, quoted or not.
pub(super) fn is_name(kind: Kind) -> bool {
    matches!(kind, Kind::Word | Kind::Quoted)
}

/// Whether the token at `at` is a name whatever it spells (`k.group`, `AS order`), though not after a number's dot
/// (`1. GROUP BY`).
pub(super) fn is_name_at(tokens: &[Leveled], at: usize) -> bool {
    match &tokens[..at] {
        [.., (_, before, _), (_, _, ".")] => *before != Kind::Number,
        [.., (_, _, before)] => is(before, &[".", "as"]),
        [] => false,
    }
}

/// Where the first of `words` stands at the top level of `tokens` as a keyword: not as a name, and not as the `FROM` of
/// `IS DISTINCT FROM`, the `GROUP` of `WITHIN GROUP`, or what a MySQL index hint is `FOR` (`USE INDEX FOR GROUP BY`).
pub(super) fn top(tokens: &[Leveled], words: &[&str]) -> Option<usize> {
    let mut before = "";
    (0..tokens.len()).find(|&at| {
        let (depth, _, token) = tokens[at];
        if depth != 0 {
            return false;
        }
        let name = is_name_at(tokens, at);
        let operator = (is(before, &["distinct", "within"]) && is(token, &["from", "group"]))
            || (is(before, &["for"]) && is(token, &["join", "order", "group"]));
        before = match name {
            true => "",
            false => token,
        };
        is(token, words) && !name && !operator
    })
}

/// What the parentheses `tokens` open with hold, and what follows them.
pub(super) fn parenthesised<'b, 't>(tokens: &'b [Leveled<'t>]) -> Option<(&'b [Leveled<'t>], &'b [Leveled<'t>])> {
    let [(depth, _, "("), rest @ ..] = tokens else {
        return None;
    };
    let close = rest.iter().position(|&(d, _, t)| d == *depth && t == ")")?;
    Some((&rest[..close], &rest[close + 1..]))
}

/// The words of the dotted name that `item` is, where it is a bare column with at most an alias.
pub(super) fn column<'t>(item: &[Leveled<'t>]) -> Option<Vec<&'t str>> {
    let (mut words, mut rest) = (Vec::new(), item);
    while let [(_, kind, word), after @ ..] = rest
        && is_name(*kind)
    {
        words.push(*word);
        rest = after;
        match after {
            [(_, _, "."), more @ ..] => rest = more,
            _ => break,
        }
    }
    (!words.is_empty() && is_alias(rest)).then_some(words)
}

/// What the commas of `tokens` divide, apart from those in parentheses within.
pub(super) fn items<'b, 't>(tokens: &'b [Leveled<'t>]) -> Vec<&'b [Leveled<'t>]> {
    let level = tokens.first().map_or(0, |&(level, _, _)| level);
    tokens.split(|&(at, _, text)| (at, text) == (level, ",")).collect()
}

/// What a list, a branch or an argument holds past its `ALL` or `DISTINCT`.
pub(super) fn unquantified<'b, 't>(tokens: &'b [Leveled<'t>]) -> &'b [Leveled<'t>] {
    match tokens {
        [(_, _, quantifier), rest @ ..] if is(quantifier, &["all", "distinct"]) => rest,
        tokens => tokens,
    }
}

/// Whether `tokens` are at most an alias: nothing, `alias`, or `AS alias`, which MySQL lets a string be.
pub(super) fn is_alias(tokens: &[Leveled]) -> bool {
    match tokens {
        [] => true,
        [(_, kind, _)] => is_name(*kind),
        [(_, _, r#as), (_, kind, _)] => is(r#as, &["as"]) && (is_name(*kind) || *kind == Kind::String),
        _ => false,
    }
}

/// Where `tokens` stand at their own level, outside every `CASE` and its `END`.
pub(super) fn operators<'b>(tokens: &'b [Leveled]) -> impl Iterator<Item = usize> + 'b {
    let level = tokens.first().map_or(0, |&(d, _, _)| d);
    let mut open = 0usize;
    (0..tokens.len()).filter(move |&at| {
        if tokens[at].0 != level || is_name_at(tokens, at) {
            return false;
        }
        open += usize::from(is(tokens[at].2, &["case"]));
        let outside = open == 0;
        open -= usize::from(is(tokens[at].2, &["end"]) && open > 0);
        outside
    })
}

/// What stands after each of the keywords `openers` of the `CASE` at `case`, up to its next one, past each `CASE ... END`
/// within.
pub(super) fn case_values<'a, 't>(leveled: &'a [Leveled<'t>], case: usize, openers: &[&str]) -> Vec<&'a [Leveled<'t>]> {
    let body = &leveled[case + 1..];
    let keywords: Vec<usize> = (operators(body))
        .filter(|&at| is(body[at].2, &["when", "then", "else", "end"]))
        .collect();
    (keywords.windows(2))
        .take_while(|pair| !is(body[pair[0]].2, &["end"]))
        .filter(|pair| is(body[pair[0]].2, openers))
        .map(|pair| &body[pair[0] + 1..pair[1]])
        .collect()
}

/// What `tokens` cast, and the type they cast it to: `CAST(x AS type)` or `x::type`, with the type's modifiers.
pub(super) fn cast<'a, 't>(tokens: &'a [Leveled<'t>]) -> Option<(&'a [Leveled<'t>], String)> {
    let (operand, ty) = match tokens {
        [(_, _, word), tail @ ..] if is(word, &["cast"]) => {
            let (inside, []) = parenthesised(tail)? else {
                return None;
            };
            let at = inside
                .iter()
                .rposition(|&(d, _, t)| d == tokens[0].0 + 1 && is(t, &["as"]))?;
            (&inside[..at], &inside[at + 1..])
        }
        _ => {
            let at = tokens
                .windows(2)
                .rposition(|w| w[0].0 == tokens[0].0 && w[0].2 == ":" && w[1].2 == ":")?;
            (&tokens[..at], &tokens[at + 2..])
        }
    };
    // `x::timestamptz AT TIME ZONE zone` and `x::text SIMILAR TO pattern` go on after the type, with an operand that
    // may be NULL
    let names_type = |&(_, kind, t): &Leveled| {
        (is_name(kind) && !is(t, &["at", "similar"]))
            || kind == Kind::Number
            || matches!(t, "." | "(" | ")" | "," | "[" | "]")
    };
    if ty.is_empty() || !ty.iter().all(names_type) {
        return None;
    }
    Some((operand, ty.iter().map(|t| t.2).collect::<Vec<_>>().join(" ")))
}

pub(super) fn unquoted(name: &str) -> String {
    match name.as_bytes() {
        [b'"', .., b'"'] => name[1..name.len() - 1].replace("\"\"", "\""),
        [b'`', .., b'`'] => name[1..name.len() - 1].replace("``", "`"),
        [b'[', .., b']'] => name[1..name.len() - 1].to_owned(),
        _ => name.to_owned(),
    }
}
