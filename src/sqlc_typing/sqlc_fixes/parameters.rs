#[cfg(test)]
#[path = "parameters_spec.rs"]
mod spec;

use std::collections::HashMap;

use anyhow::{Result, bail};

use super::types;
use crate::engine::{Engine, Kind, Statement, Token};
use crate::plugin;
use crate::problem::Problem;
use crate::python::Type;
use crate::sqlc_typing::tokens::{Leveled, column, is, is_name, is_name_at, leveled, parenthesised};

fn check_parameters(statement: &Statement, query: &plugin::Query) -> Result<()> {
    if query.params.is_empty() {
        return Ok(());
    }
    let engine = statement.engine;
    let tokens = leveled(&statement.code);
    check_case_parameters(statement, &tokens, &query.params)?;
    if engine != Engine::PostgreSql {
        return Ok(());
    }

    check_operands(statement, &query.params)?;
    // sqlc's PostgreSQL analyser takes a parameter's type from the first column it finds in a comparison, even in a
    // row of several columns (`internal/compiler/resolve.go`, `ast.A_Expr`)
    for (number, field) in row_parameters(&tokens, &statement.placeholders) {
        if let Some(column) = query
            .params
            .iter()
            .find(|p| p.number == number)
            .and_then(|p| p.column.as_ref())
            && column.table.is_some()
            && !column.original_name.is_empty()
            && column.original_name != field
        {
            bail!(Problem::new(
                format!(
                    "parameter ${number} is compared with \"{field}\" in a row, but sqlc typed it by \"{}\"",
                    column.original_name
                ),
                format!("cast the parameter to the type of \"{field}\"")
            ));
        }
    }
    Ok(())
}

/// sqlc types each parameter of a `CASE` by the column the `CASE` is given to or compared with, or else by its cast,
/// as `text` in `SET value = CASE $1 WHEN true ...` and in `CASE WHEN NOT $1 ... END::text`. That is right for what a
/// branch gives, and a comparison in a condition types its parameter by the other operand, but not for what the `CASE`
/// compares or tests: its operand, a value a `WHEN` compares with it, and a condition or what `NOT`, `AND`, `OR` or
/// `IS TRUE` make one of, a `bool`. PostgreSQL types that operand `text` whatever the `WHEN` values are
/// (`transformCaseExpr`), so this one does not prepare, MySQL finds `'true'` equal to `false`, and SQLite finds no text
/// equal to `true`. Where the `CASE` has neither, sqlc's guess is left to the error that asks for a cast.
fn check_case_parameters(statement: &Statement, leveled: &[Leveled], parameters: &[plugin::Parameter]) -> Result<()> {
    let engine = statement.engine;
    let placeholders = &statement.placeholders;
    // sqlc's MySQL reads no parameter in `NOT ?` or `? IS TRUE`, so that we would take the next one's column for it.
    // `Statement::sql` reports the placeholder sqlc reported no parameter for.
    if engine == Engine::MySql && placeholders.len() != parameters.len() {
        return Ok(());
    }
    let text = |at: usize| leveled.get(at).map_or("", |&(_, _, text)| text);
    for &(at, number) in placeholders {
        // What the parameter is an operand as: itself in parentheses, or a coalesce it is an argument of, which sqlc
        // types by the column just the same where no other argument is one
        let (mut start, mut end) = (at, at + 1);
        while let Some(open) = (0..start).rev().find(|&i| leveled[i].0 < leveled[start].0)
            && let Some(close) = (end..leveled.len()).find(|&i| leveled[i].0 < leveled[start].0)
        {
            let argument = matches!(text(start - 1), "(" | ",") && matches!(text(end), ")" | ",");
            (start, end) = match open.checked_sub(1) {
                Some(call) if argument && is(text(call), &["coalesce"]) => (call, close + 1),
                _ if open + 1 == start && close == end => (open, close + 1),
                _ => break,
            };
        }

        // The `CASE` keyword before the operand opens what the `CASE` compares or tests, or a branch
        let opener = keyword_before(leveled, start, &["case", "when", "then", "else"]);
        let case = opener.and_then(|at| match text(at) {
            "case" => Some(at),
            "when" => keyword_before(leveled, at, &["case"]),
            _ => None,
        });

        // `BETWEEN`'s own `AND` compares, and `IS NULL` takes a value of any type
        let between = |and: usize| {
            let operand = operand_before(&statement.code[..and]);
            and > operand.len() && is(text(and - operand.len() - 1), &["between"])
        };
        let truth = end + 1 + usize::from(is(text(end + 1), &["not"]));
        let before = start.checked_sub(1).map_or("", text);
        let is_tested = (is(before, &["case", "when", "not", "or"]) || (is(before, &["and"]) && !between(start - 1)))
            && (is(text(end), &["when", "then", "and", "or"])
                || (is(text(end), &["is"]) && is(text(truth), &["true", "false", "unknown"])));

        let column = (parameters.iter().enumerate())
            .find(|&(position, parameter)| bind_number(engine, position, parameter) == number)
            .and_then(|(_, parameter)| parameter.column.as_ref());
        // A tested parameter of a bool type, or a compared operand of a str type that each `WHEN` compares with a
        // string, is right: PostgreSQL types the operand `text`, and every engine compares two strings as strings
        let right = |column: &plugin::Column| match case.map(|case| (is(text(case + 1), &["when"]), case)) {
            Some((true, _)) => matches!(engine.scalar_type(column), Some(Type::BOOL | Type::BOOL_FROM_INT)),
            Some((false, case)) if opener == Some(case) => {
                engine.scalar_type(column) == Some(Type::STR)
                    && compared_values(leveled, case)
                        .iter()
                        .all(|value| matches!(value, [(_, Kind::String, _)]))
            }
            _ => false,
        };
        if case.is_some()
            && is_tested
            && let Some(column) = column
            && !types::is_guess(engine, column, true)
            && !right(column)
        {
            bail!(Problem::new(
                format!(
                    "parameter {} was given the type of its CASE, {}, but the CASE compares or tests it",
                    engine.placeholder(number),
                    engine.type_name(&column.data_type())
                ),
                format!("cast the parameter at its use, as {}", engine.cast(text(at)))
            ));
        }
    }
    Ok(())
}

/// The nearest of `words` before `at`, at `at`'s depth or outside it, past each `CASE ... END` within.
fn keyword_before(leveled: &[Leveled], at: usize, words: &[&str]) -> Option<usize> {
    let (mut level, mut ends) = (leveled[at].0, 0usize);
    (0..at).rev().find(|&i| {
        let (depth, _, word) = leveled[i];
        level = level.min(depth);
        if depth > level || is_name_at(leveled, i) {
            return false;
        }
        if is(word, &["end"]) {
            ends += 1;
        } else if is(word, &["case"]) && ends > 0 {
            ends -= 1;
            return false;
        }
        ends == 0 && is(word, words)
    })
}

/// What each `WHEN` of the `CASE` at `case` compares its operand with, past each `CASE ... END` within.
fn compared_values<'a, 't>(leveled: &'a [Leveled<'t>], case: usize) -> Vec<&'a [Leveled<'t>]> {
    let depth = leveled[case].0;
    let (mut values, mut when, mut cases) = (Vec::new(), None, 0usize);
    for (i, &(level, _, word)) in leveled.iter().enumerate().skip(case + 1) {
        if level != depth || is_name_at(leveled, i) {
            continue;
        }
        if is(word, &["case"]) {
            cases += 1;
        } else if is(word, &["end"]) {
            let Some(inner) = cases.checked_sub(1) else { break };
            cases = inner;
        } else if cases > 0 {
            continue;
        } else if is(word, &["when"]) {
            when = Some(i + 1);
        } else if is(word, &["then"]) {
            values.extend(when.take().map(|from| &leveled[from..i]));
        }
    }
    values
}

/// Plain placeholders compared positionally to columns in a PostgreSQL row comparison. A cast on the
/// placeholder gives sqlc its own type, so we leave those out.
///
/// TODO: We do not read a row compared with `IN`, `IS DISTINCT FROM` or `BETWEEN`, nor one in parentheses of its
/// own, where sqlc types each parameter by the first column just the same.
fn row_parameters(tokens: &[Leveled], placeholders: &[(usize, i32)]) -> Vec<(i32, String)> {
    let numbers: HashMap<usize, i32> = placeholders.iter().copied().collect();
    let mut parameters = Vec::new();
    for (at, &(depth, _, op)) in tokens.iter().enumerate() {
        if !matches!(op, "=" | "<" | "<=" | ">" | ">=" | "<>" | "!=") || at == 0 || tokens[at - 1].2 != ")" {
            continue;
        }
        let right = match &tokens[at + 1..] {
            [(_, _, row), rest @ ..] if is(row, &["row"]) => rest,
            rest => rest,
        };
        let Some((right, _)) = parenthesised(right) else {
            continue;
        };
        let Some(open) = tokens[..at].iter().rposition(|&(d, _, t)| (d, t) == (depth, "(")) else {
            continue;
        };
        if let Some(&(_, kind, before)) = open.checked_sub(1).map(|i| &tokens[i])
            && is_name(kind)
            && !is(
                before,
                &["row", "where", "and", "or", "on", "when", "select", "not", "having"],
            )
        {
            continue;
        }
        let comma = |&(d, _, t): &Leveled| (d, t) == (depth + 1, ",");
        let left = &tokens[open + 1..at - 1];
        if !left.iter().any(comma) || !right.iter().any(comma) {
            continue;
        }
        for (left, right) in left.split(comma).zip(right.split(comma)) {
            for (slot, field) in [(left, right), (right, left)] {
                if let [placeholder @ (_, Kind::Placeholder, _)] = slot
                    && let Some(&number) = tokens.element_offset(placeholder).and_then(|at| numbers.get(&at))
                    && let Some(parts) = column(field)
                    && let Some(name) = parts.last()
                {
                    let name = match name.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
                        Some(quoted) => quoted.replace("\"\"", "\""),
                        None => (*name).to_owned(),
                    };
                    parameters.push((number, name));
                }
            }
        }
    }
    parameters
}

const COMPARISONS: &[&str] = &["=", "<>", "!=", "<", "<=", ">", ">="];

/// What ends the operand of a comparison, besides another comparison and what closes or divides its parentheses.
const BOUNDS: &[&str] = &[
    "and",
    "between",
    "by",
    "else",
    "end",
    "except",
    "fetch",
    "for",
    "from",
    "group",
    "having",
    "ilike",
    "in",
    "intersect",
    "is",
    "like",
    "limit",
    "not",
    "offset",
    "on",
    "or",
    "order",
    "returning",
    "select",
    "set",
    "then",
    "union",
    "when",
    "where",
    "window",
];

fn bounds(word: &str) -> bool {
    COMPARISONS.contains(&word) || is(word, BOUNDS)
}

/// The operand that `tokens` end with.
fn operand_before(tokens: &[Token]) -> &[Token] {
    let mut depth = 0usize;
    let start = (0..tokens.len()).rev().find(|&at| match tokens[at].text.as_str() {
        ")" | "]" => {
            depth += 1;
            false
        }
        "(" | "[" if depth > 0 => {
            depth -= 1;
            false
        }
        "(" | "[" | "," | ";" => true,
        word => depth == 0 && bounds(word),
    });
    &tokens[start.map_or(0, |at| at + 1)..]
}

/// The operand that `tokens` start with.
fn operand_after(tokens: &[Token]) -> &[Token] {
    let mut depth = 0usize;
    let end = (0..tokens.len()).find(|&at| match tokens[at].text.as_str() {
        "(" | "[" => {
            depth += 1;
            false
        }
        ")" | "]" if depth > 0 => {
            depth -= 1;
            false
        }
        ")" | "]" | "," | ";" => true,
        word => depth == 0 && bounds(word),
    });
    &tokens[..end.unwrap_or(tokens.len())]
}

/// The bracket that `tokens[at]` stands directly inside, if it does.
fn bracket(tokens: &[Token], at: usize) -> Option<usize> {
    let mut depth = 0usize;
    (0..at).rev().find_map(|open| match tokens[open].text.as_str() {
        ")" | "]" => {
            depth += 1;
            None
        }
        "(" | "[" if depth > 0 => {
            depth -= 1;
            None
        }
        "[" => Some(Some(open)),
        "(" => Some(None),
        _ => None,
    })?
}

/// Whether `operand` ends with a subscript: the element of an array, where `ARRAY[...]` makes one.
fn subscripts(operand: &[Token]) -> bool {
    operand.last().is_some_and(|close| close.text == "]")
        && bracket(operand, operand.len() - 1)
            .is_some_and(|open| !(open > 0 && is(&operand[open - 1].text, &["array"])))
}

/// Whether each parenthesis and bracket that `tokens` close is one they opened, and none is left open.
fn balanced(tokens: &[Token]) -> bool {
    let mut depth = 0i32;
    tokens.iter().all(|token| {
        depth += match token.text.as_str() {
            "(" | "[" => 1,
            ")" | "]" => -1,
            _ => 0,
        };
        depth >= 0
    }) && depth == 0
}

/// `operand` without the parentheses around the whole of it.
fn bare(mut operand: &[Token]) -> &[Token] {
    while let [open, inner @ .., close] = operand
        && open.text == "("
        && close.text == ")"
        && balanced(inner)
    {
        operand = inner;
    }
    operand
}

/// The type the whole of `operand` is cast to, if it is: `x::type` or `CAST(x AS type)`, without the type's modifiers.
fn cast_type(operand: &[Token]) -> Option<String> {
    let ty = match bare(operand) {
        [cast, open, inner @ .., close] if is(&cast.text, &["cast"]) && open.text == "(" && close.text == ")" => {
            &inner[inner.iter().rposition(|token| is(&token.text, &["as"]))? + 1..]
        }
        operand => {
            &operand[operand
                .windows(2)
                .rposition(|pair| pair[0].text == ":" && pair[1].text == ":")?
                + 2..]
        }
    };
    let name: Vec<&str> = (ty.iter())
        .take_while(|token| !matches!(token.text.as_str(), "(" | "["))
        .map(|token| (token.text == "." || token.kind == Kind::Word).then_some(token.text.as_str()))
        .collect::<Option<_>>()?;
    (!name.is_empty()).then(|| name.join(" ").replace(" . ", ".").to_ascii_lowercase())
}

/// Where the whole of `operand` is the call of a function, whether its result has the type of what it is given, as
/// only then sqlc's type by a column in there is the result's: `max(temp_lo)`, or `lower(name)` of text (of a range it
/// is the range's bound).
fn call_keeps_type(operand: &[Token], ty: &str) -> Option<bool> {
    const KEEPS_TYPE: &[&str] = &["abs", "coalesce", "greatest", "least", "max", "min", "nullif"];
    const KEEPS_TEXT: &[&str] = &["btrim", "initcap", "lower", "ltrim", "rtrim", "trim", "upper"];
    let [name, open, arguments @ .., close] = bare(operand) else {
        return None;
    };
    if open.text != "(" || close.text != ")" || !balanced(arguments) || is(&name.text, &["cast"]) {
        return None;
    }
    let is_text = matches!(ty, "text" | "varchar" | "bpchar" | "char" | "citext" | "name");
    let keeps = is(&name.text, KEEPS_TYPE) || (is_text && is(&name.text, KEEPS_TEXT));
    // What a call among its arguments returns is of another type again
    let plain = !arguments.iter().any(|token| token.text == "(");
    (name.kind == Kind::Word).then_some(keeps && plain)
}

/// sqlc can give a placeholder the type of a column on the other side of an operator. We keep its binding
/// number and ask for a cast where that column's type cannot establish the operand's type.
fn check_operands(statement: &Statement, parameters: &[plugin::Parameter]) -> Result<()> {
    let tokens = &statement.code;
    for &(at, number) in &statement.placeholders {
        let Some(column) = parameters
            .iter()
            .find(|p| p.number == number)
            .and_then(|p| p.column.as_ref())
        else {
            continue;
        };
        let placeholder = &tokens[at];
        let (mut before, mut after) = (&tokens[..at], &tokens[at + 1..]);
        while let ([left @ .., open], [close, right @ ..]) = (before, after)
            && open.text == "("
            && close.text == ")"
            && left.last().is_none_or(|name| name.kind != Kind::Word)
        {
            (before, after) = (left, right);
        }
        if matches!(after, [a, b, ..] if a.text == ":" && b.text == ":") {
            continue;
        }
        let previous = before.last().map_or("", |token| token.text.as_str());
        let next = after.first().map_or("", |token| token.text.as_str());
        let ty = Engine::PostgreSql.type_name(&column.data_type());
        let comparison = |op: &Token| COMPARISONS.contains(&op.text.as_str());
        let is_json = matches!(ty.as_str(), "json" | "jsonb");
        // What the parameter is held against: sqlc types it by the first column in there
        let other = match (before, after) {
            ([compared @ .., op], _) if comparison(op) || is(&op.text, &["like", "ilike"]) => operand_before(compared),
            ([compared @ .., r#in, open], _) if open.text == "(" && is(&r#in.text, &["in"]) => operand_before(compared),
            (_, [op, compared @ ..]) if comparison(op) => operand_after(compared),
            _ => &[],
        };
        let quantifies = |tokens: &[Token]| {
            matches!(tokens, [quantifier, open, ..]
                if open.text == "(" && is(&quantifier.text, &["any", "all", "some"]))
        };
        let inside = bracket(tokens, at);
        let is_time = matches!(ty.as_str(), "date" | "timestamp" | "timestamptz" | "time" | "timetz");
        let adds = |operand: &[Token]| operand.iter().any(|token| matches!(token.text.as_str(), "+" | "-"));
        // PostgreSQL can subtract two dates or timestamps. A later comparison can also coerce a parameter
        // whose type PostgreSQL already inferred at its first use.
        let reason = if column.is_array && inside.is_some_and(|open| open > 0 && is(&tokens[open - 1].text, &["array"]))
        {
            "an ARRAY[...] takes the elements of the array"
        } else if column.is_array && inside.is_some() {
            "an array subscript takes an integer"
        } else if is_json && matches!(previous, "?" | "?|" | "?&" | "->" | "->>" | "#>" | "#>>") {
            "a JSON lookup takes a key, index or path"
        } else if is_json && matches!(previous, "-" | "#-" | "@?" | "@@") {
            "this JSON operator takes a key, a path or a jsonpath"
        } else if tokens[..at]
            .iter()
            .any(|token| token.kind == Kind::Placeholder && token.text == placeholder.text)
        {
            continue;
        } else if !column.is_array && before.len() >= 2 && quantifies(&before[before.len() - 2..]) {
            "ANY, ALL and SOME take an array"
        } else if column.is_array && matches!(after, [op, quantified @ ..] if comparison(op) && quantifies(quantified))
        {
            "ANY, ALL and SOME compare it with each element of the array"
        } else if column.is_array && subscripts(other) {
            "the other operand is one element of the array"
        } else if is_json && other.iter().any(|token| matches!(token.text.as_str(), "->>" | "#>>")) {
            "the ->> and #>> operators give text"
        } else if previous == "-" && ty == "timetz" {
            "subtracting from a time with time zone takes an interval"
        } else if is_time && (previous == "+" || next == "+") {
            "date and time addition needs a different operand type"
        } else if is_time && adds(other) {
            "date and time arithmetic gives another type"
        } else if cast_type(other).is_some_and(|cast| Engine::PostgreSql.type_name(&cast) != ty) {
            "the comparison casts the column to another type"
        } else if column.table.is_some() && call_keeps_type(other, &ty) == Some(false) {
            "the other operand is a function's result"
        } else {
            continue;
        };
        let typed = match column.is_array {
            true => format!("{ty}[]"),
            false => ty,
        };
        bail!(Problem::new(
            format!(
                "parameter {} was typed by its column as {typed}, but {reason}",
                placeholder.text
            ),
            "explicitly cast the parameter at its use"
        ));
    }
    Ok(())
}

/// sqlc's MySQL and SQLite requests bind positional placeholders in request order, even when their numbers differ.
pub(crate) fn bind_number(engine: Engine, position: usize, parameter: &plugin::Parameter) -> i32 {
    match engine {
        Engine::PostgreSql => parameter.number,
        Engine::MySql | Engine::Sqlite => position as i32 + 1,
    }
}

pub(crate) fn parameter_columns(statement: &Statement, query: &plugin::Query) -> Result<Vec<plugin::Column>> {
    let engine = statement.engine;
    check_parameters(statement, query)?;
    let is_guess = |column: &plugin::Column| types::is_guess(Engine::MySql, column, true);
    let mut named: HashMap<&str, &plugin::Column> = HashMap::new();
    for column in query
        .params
        .iter()
        .filter_map(|p| p.column.as_ref())
        .filter(|c| c.is_named_param)
    {
        // PostgreSQL can parse `@day::date AT TIME ZONE 'UTC'` as `@(pg_catalog.timezone(...))`. sqlc can
        // replace the whole expression with a placeholder and give it the flattened function call as a name.
        if !engine.is_identifier(&column.name)
            || (engine == Engine::PostgreSql && column.name.starts_with("pg_catalog"))
        {
            bail!(Problem::new(
                format!(
                    "sqlc named a parameter \"{}\", which is no name: sqlc.arg was given one that is no identifier, \
                     or an operator that binds tighter than @, such as AT TIME ZONE or +, made @ take an expression, \
                     all of which sqlc may have replaced",
                    column.name
                ),
                "write sqlc.arg(name), or parenthesise (@name::type)"
            ));
        }
        // sqlc shares a placeholder across uses on PostgreSQL and SQLite. Only MySQL reports one per use.
        if engine != Engine::MySql {
            continue;
        }
        if let Some(other) = named.get(column.name.as_str()) {
            if other.is_sqlc_slice != column.is_sqlc_slice {
                bail!(Problem::new(
                    format!(
                        "parameter \"{}\" is used as both a scalar and a sqlc.slice",
                        column.name
                    ),
                    "give the scalar and slice different names"
                ));
            }
            if !is_guess(other) {
                continue;
            }
        }
        named.insert(&column.name, column);
    }

    // MySQL reports each use of a name separately. In `sqlc.narg(x) IS NULL OR col = sqlc.narg(x)` the
    // comparison supplies the missing type and its source column. Each occurrence keeps its own nullability.
    Ok(query
        .params
        .iter()
        .map(|parameter| {
            let Some(column) = &parameter.column else {
                return plugin::Column::default();
            };
            if column.is_named_param
                && let Some(typed) = named.get(column.name.as_str())
                && is_guess(column)
                && !is_guess(typed)
            {
                return plugin::Column {
                    r#type: typed.r#type.clone(),
                    table: typed.table.clone(),
                    original_name: typed.original_name.clone(),
                    is_func_call: typed.is_func_call,
                    is_array: typed.is_array,
                    array_dims: typed.array_dims,
                    length: typed.length,
                    unsigned: typed.unsigned,
                    ..column.clone()
                };
            }
            column.clone()
        })
        .collect())
}
