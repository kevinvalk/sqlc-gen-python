//! What a parameter is compared with. sqlc types the parameter by the first column in there, whatever the operand makes
//! of it: `created_at::date = $1` by the timestamp, `quantity * price > $1` by the quantity and `(note IS NULL) = $1`
//! by the note. So we work out the type of the operand, and ask for a cast where it is another one or we cannot tell.

#[cfg(test)]
#[path = "operands_spec.rs"]
mod spec;

use std::collections::HashSet;

use anyhow::{Result, bail};

use super::parameters::{Parameter, bound_column};
use super::types::uncast;
use crate::engine::{Engine, Kind, Statement, Token};
use crate::plugin;
use crate::problem::Problem;
use crate::python::Type;
use crate::sqlc_typing::tokens::{
    Leveled, case_values, cast, column, is, is_name, is_name_at, items, leveled, lowered, operators, parenthesised,
    top, unquantified, unquoted,
};

const COMPARISONS: &[&str] = &["=", "==", "<>", "!=", "<", "<=", ">", ">=", "<=>"];

/// What takes a text pattern on its right.
const PATTERNS: &[&str] = &["glob", "ilike", "like", "~", "~*", "!~", "!~*"];

/// What ends the operand of a comparison, besides another comparison and what closes or divides its parentheses.
const BOUNDS: &[&str] = &[
    "and",
    "asymmetric",
    "between",
    "by",
    "distinct",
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
    "symmetric",
    "then",
    "union",
    "update",
    "when",
    "where",
    "window",
    "xor",
];

/// Operators whose result is true or false, besides the comparisons and the patterns.
const TESTS: &[&str] = &[
    "and", "between", "in", "is", "isnull", "not", "notnull", "or", "similar", "xor", "&&", "?", "?&", "?|", "@>",
    "<@", "@?", "@@", "^@",
];
const ARITHMETIC: &[&str] = &["+", "-", "*", "/", "%", "^", "&", "|", "#", "<<", ">>", "div", "mod"];
const LOOKUPS: &[&str] = &["->", "->>", "#>", "#>>"];

/// Functions whose result is of the type of what they are given.
const KEEP_TYPE: &[&str] = &[
    "abs", "coalesce", "greatest", "ifnull", "least", "max", "min", "mod", "nullif",
];

const GIVE_INTEGER: &[&str] = &[
    "array_length",
    "cardinality",
    "char_length",
    "character_length",
    "datediff",
    "instr",
    "jsonb_array_length",
    "length",
    "octet_length",
    "position",
    "strpos",
    "unixepoch",
];

/// Functions that keep a fraction or a float what it is, where PostgreSQL and MySQL make one of an integer.
const ROUND: &[&str] = &["avg", "ceil", "ceiling", "floor", "round", "trunc", "truncate"];

/// Functions that give the timestamp among their arguments, moved.
const MOVE_TIME: &[&str] = &["convert_tz", "date_add", "date_sub", "date_trunc"];

/// Functions whose result is text whatever they are given. SQLite has no type for a date, and writes one as text.
const GIVE_TEXT: &[&str] = &[
    "btrim",
    "concat",
    "concat_ws",
    "format",
    "group_concat",
    "hex",
    "initcap",
    "json_unquote",
    "lcase",
    "left",
    "lower",
    "lpad",
    "ltrim",
    "md5",
    "mid",
    "printf",
    "regexp_replace",
    "repeat",
    "replace",
    "reverse",
    "right",
    "rpad",
    "rtrim",
    "sha1",
    "sha2",
    "split_part",
    "string_agg",
    "substr",
    "substring",
    "substring_index",
    "translate",
    "trim",
    "ucase",
    "upper",
];
const GIVE_TEXT_ON_SQLITE: &[&str] = &["date", "datetime", "strftime", "time"];

/// PostgreSQL's functions that take a text too, though sqlc types a parameter in them by their overload for another
/// type, the first by name: `md5(bytea)`, `to_tsvector(json)`, `isfinite(date)`.
const OVERLOADED: &[&str] = &[
    "btrim",
    "date_part",
    "extract",
    "isfinite",
    "ltrim",
    "md5",
    "reverse",
    "rtrim",
    "substr",
    "to_tsvector",
    "trim",
    "ts_headline",
];

fn bounds(word: &str) -> bool {
    matches!(word, "," | ";") || COMPARISONS.contains(&word) || is(word, BOUNDS)
}

/// The operand that `tokens` end with, where a `CASE ... END` is one.
fn operand_before<'b, 't>(tokens: &'b [Leveled<'t>]) -> &'b [Leveled<'t>] {
    let level = tokens.last().map_or(0, |&(level, _, _)| level);
    let mut cases = 0usize;
    let start = (0..tokens.len()).rev().find(|&at| match tokens[at] {
        (depth, _, _) if depth != level || is_name_at(tokens, at) => depth < level,
        // Only PostgreSQL reserves `end`, so elsewhere it may be a column
        (_, _, word) if is(word, &["end"]) && tokens[..at].iter().any(|token| is(token.2, &["case"])) => {
            cases += 1;
            false
        }
        (_, _, word) if cases > 0 => {
            cases -= usize::from(is(word, &["case"]));
            false
        }
        (_, _, word) => is(word, &["case"]) || bounds(word),
    });
    &tokens[start.map_or(0, |at| at + 1)..]
}

/// The operand that `tokens` start with, where a `CASE ... END` is one.
fn operand_after<'b, 't>(tokens: &'b [Leveled<'t>]) -> &'b [Leveled<'t>] {
    let level = tokens.first().map_or(0, |&(level, _, _)| level);
    let end = tokens.iter().position(|&(depth, _, _)| depth < level);
    let tokens = &tokens[..end.unwrap_or(tokens.len())];
    &tokens[..operators(tokens)
        .find(|&at| bounds(tokens[at].2))
        .unwrap_or(tokens.len())]
}

/// What opens the parentheses or the brackets that `tokens[at]` stands directly inside.
fn opener(tokens: &[Leveled], at: usize) -> Option<usize> {
    (0..at).rev().find(|&open| tokens[open].0 < tokens[at].0)
}

/// What precedes the lower bound of a `BETWEEN`, where `before` ends with its `AND`.
pub(super) fn between<'b, 't>(before: &'b [Leveled<'t>]) -> Option<&'b [Leveled<'t>]> {
    let [bounded @ .., (_, _, and)] = before else {
        return None;
    };
    let operator = &bounded[..bounded.len() - operand_before(bounded).len()];
    let is_between = is(and, &["and"])
        && operator
            .last()
            .is_some_and(|op| is(op.2, &["asymmetric", "between", "symmetric"]));
    is_between.then_some(operator)
}

/// What an operator beside a parameter works on together with it, where `before` and `after` stand around the parameter:
/// the `b` of `a + b * $1`, and all of `a + b` in `a + b - $1`.
fn calculated<'b, 't>(before: &'b [Leveled<'t>], after: &'b [Leveled<'t>]) -> &'b [Leveled<'t>] {
    let is_sum = |sign: &str| is(sign, &["+", "-"]);
    match (before, after) {
        // Not the sign of `(-$1)`
        ([before @ .., (level, _, sign)], _)
            if is(sign, ARITHMETIC) && before.last().is_some_and(|last| last.0 == *level) =>
        {
            let operand = operand_before(before);
            let sum = operators(operand).filter(|&at| is_sum(operand[at].2)).last();
            &operand[sum.filter(|_| !is_sum(sign)).map_or(0, |at| at + 1)..]
        }
        (_, [(_, _, sign), after @ ..]) if is(sign, ARITHMETIC) => {
            let operand = operand_after(after);
            let ends = |&at: &usize| is_sum(operand[at].2) || (!is_sum(sign) && is(operand[at].2, ARITHMETIC));
            &operand[..operators(operand).find(ends).unwrap_or(operand.len())]
        }
        _ => &[],
    }
}

/// The operand that the one of a parameter, `tokens[start..end]`, is compared or calculated with, or nothing where it
/// is with neither.
fn compared<'b, 't>(tokens: &'b [Leveled<'t>], start: usize, end: usize) -> &'b [Leveled<'t>] {
    let (before, after) = (&tokens[..start], &tokens[end..]);
    let is_operator =
        |&(_, kind, text): &Leveled| kind == Kind::Symbol && !matches!(text, "(" | ")" | "[" | "]") && !bounds(text);
    if before.last().is_some_and(is_operator) || after.first().is_some_and(is_operator) {
        return calculated(before, after);
    }

    let compares = |&(_, _, op): &Leveled| {
        const WORDS: &[&str] = &[
            "asymmetric",
            "between",
            "distinct",
            "from",
            "in",
            "is",
            "not",
            "symmetric",
        ];
        COMPARISONS.contains(&op) || is(op, WORDS)
    };
    // An item of an IN list, or the upper bound of a BETWEEN, stands further from its operator
    let list = opener(tokens, start).filter(|&open| {
        let is_query = is(tokens[open + 1].2, &["select", "with"]);
        tokens[open].2 == "(" && open > 0 && is(tokens[open - 1].2, &["in"]) && !is_query
    });
    let left = match list {
        Some(open) => &before[..open],
        None => between(before).unwrap_or(before),
    };
    // `x IS NOT $1` compares it with x, and `NOT $1 = x` too
    let is_negated = match left {
        [.., (_, _, is_word), (_, _, not)] => is(not, &["not"]) && !is(is_word, &["is"]),
        _ => false,
    };
    match (left, after) {
        ([.., op], _) if compares(op) && !is_negated => {
            let end = left.len() - left.iter().rev().take_while(|op| compares(op)).count();
            let mut start = end - operand_before(&left[..end]).len();
            // `note IS NULL = ?` compares the parameter with what the comparison before it gives
            loop {
                let operators = left[..start].iter().rev().take_while(|op| compares(op)).count();
                let (before, operator) = left[..start].split_at(start - operators);
                let before = &before[..before.len() - operand_before(before).len()];
                let is_assigned = |op: &str| {
                    op == "=" && (before.last()).is_some_and(|&(_, _, word)| is(word, &["set", "update", ","]))
                };
                match operator {
                    // `SET is_paid = total > ?`
                    [(_, _, op), ..] if is_assigned(op) => break,
                    [(_, _, op), ..] if COMPARISONS.contains(op) || is(op, &["is"]) => start = before.len(),
                    _ => break,
                }
            }
            &left[start..end]
        }
        // `SELECT ? FROM f(x)` compares nothing
        (_, [op, ..]) if compares(op) && !is(op.2, &["from"]) => {
            operand_after(&after[after.iter().take_while(|op| compares(op)).count()..])
        }
        _ => &[],
    }
}

/// The items of the row that `tokens` are, under any more parentheses around it, or none where they are no row.
fn row<'b, 't>(mut tokens: &'b [Leveled<'t>]) -> Vec<&'b [Leveled<'t>]> {
    loop {
        if let [(_, _, word), rest @ ..] = tokens
            && is(word, &["row"])
        {
            tokens = rest;
        }
        let Some((inner, [])) = parenthesised(tokens) else {
            return Vec::new();
        };
        let items = items(inner);
        if items.len() > 1 {
            return items;
        }
        tokens = inner;
    }
}

/// A type by the engine's own name for it, and in Python where it has a verified one.
#[derive(Debug, Clone, PartialEq)]
struct Value {
    name: String,
    python: Option<Type>,
    is_array: bool,
}

impl Value {
    fn spelling(&self) -> String {
        match self.is_array {
            true => format!("{}[]", self.name),
            false => self.name.clone(),
        }
    }

    fn element(self) -> Option<Self> {
        self.is_array.then_some(Self {
            is_array: false,
            ..self
        })
    }

    /// Where it stands among the numbers, of which an operation gives the widest it is given.
    fn width(&self) -> Option<usize> {
        const NUMBERS: [Type; 4] = [Type::BOOL_FROM_INT, Type::INT, Type::DECIMAL, Type::FLOAT];
        (NUMBERS.iter().position(|number| self.python.as_ref() == Some(number))).filter(|_| !self.is_array)
    }
}

/// Works out the type of an operand in `statement`, of which `column` is the first column.
struct Operands<'a> {
    statement: &'a Statement,
    catalog: &'a plugin::Catalog,
    column: &'a plugin::Column,
}

impl Operands<'_> {
    fn of(&self, column: &plugin::Column) -> Value {
        Value {
            name: self.statement.engine.type_name(&column.data_type()),
            python: self.statement.engine.scalar_type(column),
            is_array: column.is_array,
        }
    }

    fn named(&self, data_type: &str) -> Value {
        self.of(&plugin::Column {
            r#type: Some(plugin::Identifier {
                name: data_type.into(),
                ..Default::default()
            }),
            ..Default::default()
        })
    }

    /// Whether both are one type in Python. PostgreSQL's timestamps with and without a time zone are, but of the same
    /// `datetime` they are not the same moment.
    fn is_same(&self, value: &Value, other: &Value) -> bool {
        let is_zoned =
            self.statement.engine == Engine::PostgreSql && matches!(value.python, Some(Type::DATETIME | Type::TIME));
        value.is_array == other.is_array
            && value.python == other.python
            && (value.name == other.name || (value.python.is_some() && !is_zoned))
    }

    /// The type of the column that `words` name in the tables the statement does, under its alias where it has one, or
    /// `None` where two of those differ.
    fn lookup(&self, words: &[&str]) -> Option<Value> {
        let code = &self.statement.code;
        let spells =
            |token: &Token, name: &str| is_name(token.kind) && unquoted(&token.text).eq_ignore_ascii_case(name);
        let [qualifiers @ .., name] = words else { return None };
        let name = unquoted(name);
        let qualifier = qualifiers.last().map(|qualifier| unquoted(qualifier));
        let goes_by = |table: &str| {
            (code.iter().enumerate()).any(|(at, token)| {
                let alias = match &code[at + 1..] {
                    [r#as, alias, ..] if is(&r#as.text, &["as"]) => Some(alias),
                    after => after.first(),
                };
                spells(token, table)
                    && (qualifier.as_ref()).is_none_or(|qualifier| {
                        table.eq_ignore_ascii_case(qualifier) || alias.is_some_and(|alias| spells(alias, qualifier))
                    })
            })
        };
        let mut values = (self.catalog.user_schemas())
            .flat_map(|schema| &schema.tables)
            .filter(|table| table.rel.as_ref().is_some_and(|rel| goes_by(&rel.name)))
            .flat_map(|table| &table.columns)
            .filter(|column| column.name.eq_ignore_ascii_case(&name))
            .map(|column| self.of(column));
        match values.next() {
            Some(first) => values.all(|value| self.is_same(&first, &value)).then_some(first),
            // sqlc found this one, in a CTE for example
            None => (self.column.original_name.eq_ignore_ascii_case(&name)).then(|| self.of(self.column)),
        }
    }

    /// The type of `operand`, or `None` where we cannot tell.
    fn value(&self, operand: &[Leveled]) -> Option<Value> {
        // We recurse into what each operator and call is given, and a statement may nest those deeper than our stack is
        if operand.len() > 500 {
            return None;
        }
        let engine = self.statement.engine;
        if let Some((inner, [])) = parenthesised(operand) {
            return match inner {
                [(_, _, select), list @ ..] if is(select, &["select"]) => self.selected(&lowered(list)),
                _ => match items(inner)[..] {
                    [item] => self.value(item),
                    // What `$1 IN (code, name)` lists
                    ref items => self.widest(self.values(items.to_vec())?),
                },
            };
        }

        let at = |words: &[&str]| -> Vec<usize> {
            (operators(operand))
                .filter(|&at| operand[at].1 != Kind::Placeholder && is(operand[at].2, words))
                .collect()
        };
        if ![COMPARISONS, PATTERNS, TESTS].iter().all(|words| at(words).is_empty()) {
            return Some(self.named("bool"));
        }
        if let joins @ [_, ..] = &at(&["||"])[..] {
            let joined = self.values(parts(operand, joins))?;
            let is_text = joined
                .iter()
                .all(|value| value.python == Some(Type::STR) && !value.is_array);
            return match engine == Engine::Sqlite || is_text {
                true => Some(self.named("text")),
                false => self.widest(joined).filter(|value| value.width().is_none()),
            };
        }
        // `born + quantity * interval '1 day'` adds an interval
        for operators in [&["+", "-"][..], ARITHMETIC] {
            if let signs @ [_, ..] = &at(operators)[..] {
                return self.computed(operand, signs);
            }
        }
        if let [collate, ..] = at(&["collate"])[..] {
            return self.value(&operand[..collate]);
        }
        if let Some((_, ty)) = cast(operand) {
            return Some(self.cast_to(&ty));
        }
        if let [.., lookup] = at(LOOKUPS)[..] {
            return match operand[lookup].2 {
                "->" | "#>" => self.value(&operand[..lookup]),
                // SQLite gives the value itself, of any type
                _ => (engine != Engine::Sqlite).then(|| self.named("text")),
            };
        }

        match operand {
            [array @ .., (_, _, "]")] => {
                let open = array
                    .iter()
                    .rposition(|&(level, _, text)| (level, text) == (operand[0].0, "["))?;
                self.value(&operand[..open])?.element()
            }
            [(_, _, case), .., (_, _, end)] if is(case, &["case"]) && is(end, &["end"]) => {
                self.widest(self.values(case_values(operand, 0, &["then", "else"]))?)
            }
            [(_, Kind::Word, name), call @ ..] if let Some((arguments, after)) = parenthesised(call) => {
                let is_whole = after.first().is_none_or(|&(_, _, word)| is(word, &["filter", "over"]));
                is_whole.then(|| self.returned(name, arguments))?
            }
            [(_, _, interval), _, ..] if is(interval, &["interval"]) => Some(self.named("interval")),
            [(_, Kind::Word, ty), (_, Kind::String, _)] => Some(self.named(ty)).filter(|value| value.python.is_some()),
            [(_, Kind::String, _)] => Some(self.named("text")),
            // `0x1e` is no fraction
            [(_, Kind::Number, number)] if number.starts_with("0x") || !number.contains(['.', 'e', 'E']) => {
                Some(self.named("integer"))
            }
            [(_, Kind::Number, _)] | [(_, Kind::Number, _), (_, _, "."), (_, Kind::Number, _)] => {
                Some(self.named(match engine {
                    Engine::PostgreSql => "numeric",
                    Engine::MySql => "decimal",
                    Engine::Sqlite => "real",
                }))
            }
            [(_, _, truth)] if is(truth, &["true", "false"]) => Some(self.named("bool")),
            _ => self.lookup(&name(operand)?),
        }
    }

    /// The types of `operands`, leaving out those that take the type of the others.
    fn values<'b, 't: 'b>(&self, operands: impl IntoIterator<Item = &'b [Leveled<'t>]>) -> Option<Vec<Value>> {
        (operands.into_iter())
            .filter(|operand| !is_untyped(operand))
            .map(|operand| self.value(operand))
            .collect()
    }

    fn widest(&self, values: Vec<Value>) -> Option<Value> {
        let mut values = values.into_iter();
        let first = values.next()?;
        values.try_fold(first, |widest, value| match (widest.width(), value.width()) {
            _ if self.is_same(&widest, &value) => Some(widest),
            (Some(width), Some(other)) => Some(if width < other { value } else { widest }),
            _ => None,
        })
    }

    fn computed(&self, operand: &[Leveled], signs: &[usize]) -> Option<Value> {
        let values = self.values(parts(operand, signs))?;
        let has = |sign: &str| signs.iter().any(|&at| operand[at].2 == sign);
        let is_interval = |value: &Value| value.name == "interval";
        match &values[..] {
            [moved, intervals @ ..]
                if (self.is_moved(moved, operand) || is_interval(moved))
                    && !intervals.is_empty()
                    && intervals.iter().all(is_interval) =>
            {
                return Some(moved.clone());
            }
            factors if has("*") && factors.iter().any(is_interval) => return Some(self.named("interval")),
            _ => {}
        }

        let widest = self.widest(values)?;
        match (widest.width()?, self.statement.engine) {
            (0 | 1, Engine::MySql) if has("/") => Some(self.named("decimal")),
            (0 | 1, Engine::PostgreSql) if has("^") => Some(self.named("double precision")),
            (0, _) => Some(self.named("integer")),
            _ => Some(widest),
        }
    }

    /// Whether an interval among `tokens` leaves `value` what it is. PostgreSQL makes a timestamp of a date, and MySQL
    /// only where it moves by less than a day.
    fn is_moved(&self, value: &Value, tokens: &[Leveled]) -> bool {
        let is_time = |word: &str| {
            let word = word.to_ascii_lowercase();
            ["hour", "minute", "second"].iter().any(|unit| word.ends_with(unit))
        };
        value.python == Some(Type::DATETIME)
            || (self.statement.engine == Engine::MySql
                && value.python == Some(Type::DATE)
                && !tokens.iter().any(|token| is_time(token.2)))
    }

    /// The type of what a subquery selects, from the list after its `SELECT` on.
    fn selected(&self, tokens: &[Leveled]) -> Option<Value> {
        if top(tokens, &["union", "intersect", "except"]).is_some() {
            return None;
        }
        let list = &tokens[..top(tokens, &["from"]).unwrap_or(tokens.len())];
        self.value(match unquantified(list) {
            [item @ .., (_, _, r#as), _] if is(r#as, &["as"]) => item,
            item => item,
        })
    }

    /// The type that function `name` returns. We do not tell a count's, as an override of the counted column would then
    /// be the parameter's.
    fn returned(&self, name: &str, arguments: &[Leveled]) -> Option<Value> {
        let arguments = unquantified(arguments);
        let items = items(arguments);
        if is(name, GIVE_TEXT) || (self.statement.engine == Engine::Sqlite && is(name, GIVE_TEXT_ON_SQLITE)) {
            Some(self.named("text"))
        } else if is(name, GIVE_INTEGER) {
            Some(self.named("integer"))
        } else if is(name, &["date"]) {
            Some(self.named("date"))
        } else if is(name, &["now"]) {
            Some(self.named(match self.statement.engine {
                Engine::PostgreSql => "timestamptz",
                Engine::MySql | Engine::Sqlite => "datetime",
            }))
        } else if is(name, KEEP_TYPE) {
            self.widest(self.values(items)?)
        } else if is(name, &["if", "iif"]) {
            self.widest(self.values(items.into_iter().skip(1))?)
        } else if is(name, &["json_extract"]) && self.statement.engine == Engine::MySql {
            self.value(items[0])
        } else if is(name, MOVE_TIME) {
            (items.iter()).find_map(|item| self.value(item).filter(|value| self.is_moved(value, arguments)))
        } else if is(name, &["sum"]) {
            let value = self.value(arguments)?;
            // How many are true
            (value.width()).map(|width| if width == 0 { self.named("integer") } else { value })
        } else if is(name, ROUND) {
            self.value(items[0]).filter(|value| value.width() > Some(1))
        } else if is(name, &["any", "all", "some"]) {
            match arguments {
                [(_, _, select), list @ ..] if is(select, &["select"]) => self.selected(&lowered(list)),
                array => self.value(array)?.element(),
            }
        } else {
            None
        }
    }

    /// The type that a cast names, without its modifiers: `timestamp ( 3 ) with time zone`.
    fn cast_to(&self, ty: &str) -> Value {
        let element = ty.split(" [").next().unwrap_or_default();
        let name = match element.split_once(" (") {
            Some((name, modifiers)) => name.to_owned() + modifiers.split_once(')').map_or("", |(_, after)| after),
            None => element.to_owned(),
        };
        // Only a cast has these names on MySQL
        let is_integer = is(name.split(' ').next().unwrap_or_default(), &["signed", "unsigned"]);
        Value {
            is_array: ty.contains('['),
            ..self.named(match is_integer {
                true => "bigint",
                false => &name,
            })
        }
    }
}

/// What the operators at `signs` stand between, or the one before what it stands before.
fn parts<'b, 't>(operand: &'b [Leveled<'t>], signs: &[usize]) -> Vec<&'b [Leveled<'t>]> {
    let starts = std::iter::once(0).chain(signs.iter().map(|at| at + 1));
    let ends = signs.iter().copied().chain([operand.len()]);
    (starts.zip(ends))
        .map(|(start, end)| &operand[start..end])
        .filter(|part| !part.is_empty())
        .collect()
}

/// The words of the dotted name that the whole of `operand` is.
fn name<'t>(operand: &[Leveled<'t>]) -> Option<Vec<&'t str>> {
    column(operand).filter(|words| 2 * words.len() == operand.len() + 1)
}

/// Whether `operand` takes the type of what it is used with: a string, a `NULL` or a parameter.
fn is_untyped(operand: &[Leveled]) -> bool {
    match operand {
        [(_, Kind::String | Kind::Placeholder, _)] => true,
        [(_, _, null)] => is(null, &["null"]),
        _ => false,
    }
}

/// Fails for a parameter that is not of the type sqlc gave it by a column beside it.
pub(super) fn check(statement: &Statement, catalog: &plugin::Catalog, parameters: &[Parameter]) -> Result<()> {
    let engine = statement.engine;
    let is_postgres = engine == Engine::PostgreSql;
    let tokens: Vec<Leveled> = (leveled(&statement.code).into_iter())
        .map(|(level, kind, text)| match (engine, text) {
            (Engine::MySql, "&&") => (level, kind, "and"),
            (Engine::MySql, "||") => (level, kind, "or"),
            _ => (level, kind, text),
        })
        .collect();
    let is_cast = |end: usize| matches!(tokens[end..], [(_, _, ":"), (_, _, ":"), ..]);
    let mut typed_before = HashSet::new();
    'parameters: for &(at, number) in &statement.placeholders {
        let Some(column) = bound_column(parameters, number) else {
            continue;
        };
        let operands = Operands {
            statement,
            catalog,
            column,
        };
        let typed = operands.of(column);

        // sqlc rewrites `tags <@allowed` to `tags <$1`, where PostgreSQL has `<@` and a column. A less-than is as
        // valid, so we refuse it only of a type that has both.
        let contains = column.is_array
            || typed.name.ends_with("range")
            || matches!(typed.name.as_str(), "box" | "circle" | "jsonb" | "ltree");
        if is_postgres
            && column.is_named_param
            && let Some(operator) = at.checked_sub(1).map(|before| &statement.code[before])
            && operator.range.end == statement.code[at].range.start
            && ((operator.text == "@" && !is_cast(at + 1)) || (operator.text == "<" && contains))
        {
            let (operator, name) = (&operator.text, &column.name);
            bail!(Problem::new(
                format!("sqlc reads {operator}@{name} as {operator} and the parameter \"{name}\""),
                format!(
                    "write a space, as {operator}@ @{name} or {operator} @{name} for the parameter, or {operator}@ \
                     {name} for a column"
                )
            ));
        }

        // The operand that the parameter is, and what that is used with
        let (mut start, mut end) = (at, at + 1);
        let mut place = None;
        let other = loop {
            if is_cast(end) {
                continue 'parameters;
            }
            let (Some(open), Some(close)) = (
                opener(&tokens, start),
                (end..tokens.len()).find(|&close| tokens[close].0 < tokens[start].0),
            ) else {
                break compared(&tokens, start, end);
            };
            let is_item = matches!(tokens[start - 1].2, "(" | ",") && matches!(tokens[end].2, ")" | ",");
            let opened_by = open.checked_sub(1).map_or("", |at| tokens[at].2);
            let is_row = is(opened_by, &["row"]);
            let function =
                (open.checked_sub(1)).filter(|&at| tokens[at].1 == Kind::Word && !bounds(opened_by) && !is_row);
            (start, end) = match function {
                None if tokens[open].2 == "(" && (open + 1, close) == (start, end) => (open, close + 1),
                // A row is compared item by item, though sqlc types each by the first column in the other row
                None if tokens[open].2 == "(" && is_item && !is(opened_by, &["in"]) => {
                    place = Some(items(&tokens[open + 1..start]).len() - 1);
                    (open - usize::from(is_row), close + 1)
                }
                Some(function) if is_item && is(tokens[function].2, KEEP_TYPE) => {
                    // sqlc typed it by another argument, or by what the call itself is used with
                    let call = &tokens[function..=close];
                    let is_column = |&(_, kind, text): &Leveled| {
                        is_name(kind) && unquoted(text).eq_ignore_ascii_case(&column.original_name)
                    };
                    if call.iter().any(is_column) {
                        break call;
                    }
                    (function, close + 1)
                }
                _ => break compared(&tokens, start, end),
            };
        };
        let other = place.map_or(other, |place| row(other).get(place).copied().unwrap_or_default());
        let previous = tokens[..start].last().map_or("", |token| token.2);
        let next = tokens.get(end).map_or("", |token| token.2);
        let (called, opens) = match opener(&tokens, start).map(|open| &tokens[..=open]) {
            Some(&[.., (_, _, called), (_, _, opens)]) => (called, opens),
            _ => ("", ""),
        };
        let is_json = is_postgres && matches!(typed.name.as_str(), "json" | "jsonb");
        let is_time = is_postgres
            && matches!(
                typed.name.as_str(),
                "date" | "timestamp" | "timestamptz" | "time" | "timetz"
            );
        let typed_by = |words: Vec<&str>| {
            let name = words.last().map_or_else(String::new, |name| unquoted(name));
            place.is_none() || name.eq_ignore_ascii_case(&column.original_name)
        };
        let is_operand =
            column.table.is_some() && !other.is_empty() && !is_untyped(other) && !name(other).is_some_and(typed_by);
        let mut ty = "<type>".to_string();
        let reason = if column.is_array && opens == "[" && is(called, &["array"]) {
            "an ARRAY[...] takes the elements of the array".into()
        } else if column.is_array && opens == "[" {
            "an array subscript takes an integer".into()
        } else if is_json && matches!(previous, "?" | "?|" | "?&" | "->" | "->>" | "#>" | "#>>") {
            "a JSON lookup takes a key, index or path".into()
        } else if is_json && matches!(previous, "-" | "#-" | "@?" | "@@") {
            "this JSON operator takes a key, a path or a jsonpath".into()
        } else if is_postgres
            && column.table.is_none()
            && matches!(typed.name.as_str(), "bytea" | "date" | "json")
            && ((opens == "(" && is(called, OVERLOADED)) || is(previous, &["escape"]) || is(next, &["escape"]))
        {
            "its function takes other types as well".into()
        } else if !typed_before.insert(number) {
            // PostgreSQL inferred its type at its first use, to which it coerces a later one
            continue;
        } else if !column.is_array && (previous, next) == ("(", ")") && is(called, &["any", "all", "some"]) {
            ty.push_str("[]");
            "ANY, ALL and SOME take an array".into()
        } else if previous == "-" && typed.name == "timetz" {
            "subtracting from a time with time zone takes an interval".into()
        } else if is_time && (previous == "+" || next == "+") {
            "date and time addition needs a different operand type".into()
        } else if (previous == "||" || next == "||") && (is_time || typed.width().is_some()) {
            ty = "text".into();
            "|| joins texts".into()
        } else if column.table.is_some() && is(previous, PATTERNS) {
            match typed.python {
                Some(Type::STR | Type::BYTES) | None => continue,
                _ => "a pattern is text".into(),
            }
        } else if is_operand {
            match operands.value(other) {
                Some(value) if operands.is_same(&value, &typed) => continue,
                // What is true or false is an integer everywhere but on PostgreSQL
                Some(value) if (value.width(), typed.width()) == (Some(0), Some(1)) => continue,
                Some(value) => {
                    ty = engine.cast_type(&value.spelling(), value.python.as_ref());
                    format!("it is used with {}", value.spelling())
                }
                None => "we cannot tell the type of what it is used with".into(),
            }
        } else {
            continue;
        };
        let by = if column.table.is_some() { "by its column " } else { "" };
        let reason = format!("typed {by}as {}, but {reason}", typed.spelling());
        bail!(uncast(statement, column, number, &reason, &ty));
    }
    Ok(())
}
