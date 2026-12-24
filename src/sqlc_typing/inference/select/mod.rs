//! We read a statement's tokens where sqlc's report of its result is not enough. sqlc types a call by the function's
//! first overload without saying which function it called, and a `coalesce`, a `nullif` and a `CASE` by one operand.
//! It can report a scalar subquery or a cast NOT NULL, though a subquery without a row, an aggregate of no rows, a
//! `nullif` of equal arguments and a `CASE` where no branch holds are NULL. It reports every `sqlc.embed` nullable,
//! joined or not. And it reports NOT NULL the key a grouping set leaves out and the columns of a table an outer join
//! may leave without a row: left of a `RIGHT` or `FULL` join of several tables.
//!
//! IMPORTANT: Each reader answers only what it can prove, and what it cannot read gives the answer that widens a type
//! (a column that may be NULL, a statement that may return no row, a table that may be missing). A wrong `X | None` is
//! a nuisance, a wrong `X` is a value that is not what its type says.
//!
//! We read a statement at its top level, the tokens outside every parenthesis and bracket. A set operation (`UNION`,
//! `INTERSECT`, `EXCEPT`) splits a `SELECT` into branches we read on their own, and a branch in parentheses as what it
//! holds. A word is only a keyword where it can be one: after a `.` or an `AS` it is a name, whatever it spells.

use std::ops::Range;

use crate::engine::{Engine, Kind, Token};
use crate::sqlc_typing::Column;
use crate::sqlc_typing::tokens::{
    Leveled, case_values, is, is_alias, is_name, is_name_at, items, leveled, lowered, operators, parenthesised, top,
    unquantified, unquoted,
};

mod projection;

#[cfg(test)]
mod spec;

/// The aggregate functions of an engine, each of which makes the rows it reads one row when nothing groups them.
struct Aggregates {
    /// NULL of no rows: `sum`, `max`, ...
    nullable: &'static [&'static str],
    /// Never NULL: `count`.
    never_null: &'static [&'static str],
    /// No aggregate when given several arguments, but a function of each row: SQLite's `min` and `max`.
    scalar_of_several: &'static [&'static str],
    engine: Engine,
}

/// The aggregate functions as each manual lists them.
///
/// NOTE: An aggregate the schema defines is not here, so we read it as any other function.
fn aggregates(engine: Engine) -> Aggregates {
    match engine {
        Engine::PostgreSql => Aggregates {
            nullable: &[
                "any_value",
                "array_agg",
                "avg",
                "bit_and",
                "bit_or",
                "bit_xor",
                "bool_and",
                "bool_or",
                "corr",
                "covar_pop",
                "covar_samp",
                "every",
                "json_agg",
                "json_agg_strict",
                "json_arrayagg",
                "json_object_agg",
                "json_object_agg_strict",
                "json_object_agg_unique",
                "json_object_agg_unique_strict",
                "json_objectagg",
                "jsonb_agg",
                "jsonb_agg_strict",
                "jsonb_object_agg",
                "jsonb_object_agg_strict",
                "jsonb_object_agg_unique",
                "jsonb_object_agg_unique_strict",
                "max",
                "min",
                "mode",
                "percentile_cont",
                "percentile_disc",
                "range_agg",
                "range_intersect_agg",
                "regr_avgx",
                "regr_avgy",
                "regr_intercept",
                "regr_r2",
                "regr_slope",
                "regr_sxx",
                "regr_sxy",
                "regr_syy",
                "stddev",
                "stddev_pop",
                "stddev_samp",
                "string_agg",
                "sum",
                "var_pop",
                "var_samp",
                "variance",
                "xmlagg",
            ],
            never_null: &["count", "regr_count"],
            scalar_of_several: &[],
            engine,
        },
        Engine::Sqlite => Aggregates {
            nullable: &["avg", "group_concat", "max", "min", "string_agg", "sum"],
            // Of no rows `total` is `0.0`, and a JSON group is its empty array or object
            never_null: &[
                "count",
                "json_group_array",
                "json_group_object",
                "jsonb_group_array",
                "jsonb_group_object",
                "total",
            ],
            scalar_of_several: &["max", "min"],
            engine,
        },
        Engine::MySql => Aggregates {
            nullable: &[
                "avg",
                "group_concat",
                "json_arrayagg",
                "json_objectagg",
                "max",
                "min",
                "std",
                "stddev",
                "stddev_pop",
                "stddev_samp",
                "sum",
                "var_pop",
                "var_samp",
                "variance",
            ],
            // Of no rows a bitwise aggregate is its neutral value
            never_null: &["bit_and", "bit_or", "bit_xor", "count"],
            scalar_of_several: &[],
            engine,
        },
    }
}

impl Aggregates {
    fn is_aggregate(&self, name: &str) -> bool {
        is(name, self.nullable) || is(name, self.never_null)
    }
}

impl Column {
    fn union(self, other: Self) -> Self {
        Self {
            count: self.count && other.count,
            function: self.function, // sqlc reports the first branch's
            integer: self.integer && other.integer,
            operand_typed: self.operand_typed || other.operand_typed,
            may_be_null: self.may_be_null || other.may_be_null,
            table_present: self.table_present && other.table_present,
            required_elements: self.required_elements && other.required_elements,
            problem: self.problem.or(other.problem),
        }
    }
}

#[derive(Default)]
pub(super) struct Projection<'t> {
    pub items: Option<Vec<Column>>,
    pub single_row: bool,
    pub set_operation: bool,
    sources: Option<(Vec<String>, Vec<Source<'t>>)>,
    may_omit_keys: bool,
}

impl Projection<'_> {
    // An alias or CTE may hide the table sqlc embedded. Where we cannot read the sources we cannot rule that out.
    pub fn renames(&self, table: &str) -> bool {
        let Some((ctes, sources)) = &self.sources else {
            return true;
        };
        let spells = |name: &String| name.eq_ignore_ascii_case(table);
        ctes.iter().any(spells) || sources.iter().any(|source| source.alias.as_ref().is_some_and(spells))
    }

    /// The tables every result has a row of. An outer join can leave one without a row, a grouping set can omit its
    /// keys and on SQLite or MySQL an ungrouped aggregate can return a row of NULLs.
    pub fn present_tables(&self) -> impl Iterator<Item = &str> {
        let sources = match &self.sources {
            Some((_, sources)) if !self.may_omit_keys => sources.as_slice(),
            _ => &[],
        };
        let missing = move |table: &str| {
            sources.iter().any(|source| {
                source.outer
                    && source
                        .table
                        .as_ref()
                        .is_some_and(|name| name.eq_ignore_ascii_case(table))
            })
        };
        (sources.iter())
            .filter(|source| !source.outer)
            .filter_map(|source| source.table.as_deref())
            .filter(move |table| !self.renames(table) && !missing(table))
    }
}

/// How a statement groups its rows, which decides what may be NULL though sqlc reports NOT NULL.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Grouping {
    None,
    /// By its keys, so that each aggregate has a row at least.
    Keys,
    /// By several sets of its keys, where a key is NULL in the rows of each set that leaves it out.
    Sets,
}

struct Branch<'a, 't> {
    tokens: &'a [Leveled<'t>],
    select: Option<usize>,
    projection: &'a [Leveled<'t>],
    /// What a `RETURNING` calls the target's old and new row, and whether each is always there.
    returning: [(&'t str, bool); 2],
    tail: &'a [Leveled<'t>],
    sources: Option<(Vec<String>, Vec<Source<'t>>)>,
    grouping: Grouping,
    empty_aggregate: bool,
    /// What its `GROUP BY` holds.
    keys: &'a [Leveled<'t>],
}

impl<'a, 't> Branch<'a, 't> {
    fn read(tokens: &'a [Leveled<'t>], aggregates: &Aggregates) -> Option<Self> {
        let (at, verb) = verb(tokens)?;
        let range = list(tokens, (at, verb))?;
        let tail = &tokens[range.end..];
        let mut projection = &tokens[range];
        let mut returning = [("", false); 2];
        if aggregates.engine == Engine::PostgreSql && verb != "select" {
            // PostgreSQL 18 lets RETURNING name both versions of the target row, of which an INSERT may have no old one
            // and a DELETE has no new one. sqlc reports even their cast NOT NULL.
            let (mut old, mut new) = ("old", "new");
            if let [(_, _, "with"), rest @ ..] = projection {
                let (aliases, fields) = parenthesised(rest)?;
                projection = fields;
                for alias in aliases.split(|t| t.2 == ",") {
                    match alias {
                        [(_, _, "old"), (_, _, "as"), (_, _, name)] => old = name,
                        [(_, _, "new"), (_, _, "as"), (_, _, name)] => new = name,
                        _ => return None,
                    }
                }
            }
            returning = [(old, verb != "insert"), (new, verb != "delete")];
        }
        let (grouping, keys) = grouping(tokens);
        // Where SQLite and MySQL allow a column beside an ungrouped aggregate, of no rows that column is NULL, as if no
        // source had a row
        let empty_aggregate = grouping != Grouping::Keys
            && aggregates.engine != Engine::PostgreSql
            && verb == "select"
            && aggregates_rows(tokens, projection, aggregates);
        Some(Self {
            tokens,
            select: (verb == "select").then_some(at),
            projection,
            returning,
            tail,
            grouping,
            keys,
            empty_aggregate,
            sources: sources_of(tokens, (at, verb), tail, aggregates.engine),
        })
    }

    /// An ungrouped aggregate, or a list of EXISTS and ARRAY subqueries that reads no table unfiltered, can guarantee a
    /// row. An INSERT cannot, as a BEFORE trigger may skip it and SQLite may ignore a conflict by a constraint on the table.
    fn single_row(&self, statement: &[Leveled], aggregates: &Aggregates) -> bool {
        let Some(at) = self.select else {
            return false;
        };
        let subqueries = top(self.tokens, &["from", "where"]).is_none()
            && items(self.projection).iter().all(|item| match item {
                [(_, _, word), (_, _, "("), ..] => is(word, &["exists", "array"]),
                [(_, _, not), (_, _, exists), (_, _, "("), ..] => is(not, &["not"]) && is(exists, &["exists"]),
                _ => false,
            });
        // What follows a statement in parentheses limits it as its own clauses do:
        // `(SELECT count(*) FROM t) LIMIT 0`
        collapses(statement)
            && collapses(self.tokens)
            && (subqueries || aggregated(self.projection, aggregates))
            && scalar_projection(self.tokens, at, self.tokens.len() - self.tail.len(), aggregates)
    }
}

fn scalar_projection(branch: &[Leveled], select: usize, end: usize, aggregates: &Aggregates) -> bool {
    let tail = &branch[end..];
    aggregates.engine != Engine::PostgreSql
        || (scalar_calls(&branch[select..end], aggregates)
            && top(tail, &["order"]).is_none_or(|order| scalar_calls(&tail[order..], aggregates)))
}

/// PostgreSQL evaluates a set-returning call after grouping, even in an expression used only to sort the rows.
/// A scalar subquery hides its own calls, and PostgreSQL forbids a set-returning argument to an aggregate.
fn scalar_calls(tokens: &[Leveled], aggregates: &Aggregates) -> bool {
    let mut at = 0;
    while at < tokens.len() {
        if let Some((inner, _)) = parenthesised(&tokens[at..]) {
            let (kind, name) = at
                .checked_sub(1)
                .map_or((Kind::Symbol, ""), |i| (tokens[i].1, tokens[i].2));
            let schema = at.checked_sub(3).filter(|_| tokens[at - 2].2 == ".");
            let builtin = schema.is_none_or(|i| is(tokens[i].2, &["pg_catalog"]));
            let aggregate = builtin && aggregates.is_aggregate(name);
            let syntax = schema.is_none()
                && is(
                    name,
                    &[
                        "select", "as", "in", "exists", "array", "any", "all", "some", "cast", "coalesce", "nullif",
                        "filter", "over", "by", "where", "from",
                    ],
                );
            if !aggregate && is_name(kind) && !syntax {
                return false;
            }
            if aggregate || is_statement(inner) {
                at += inner.len() + 1;
            }
        }
        at += 1;
    }
    true
}

/// The names of the statement's CTEs, and the sources its result's rows are made of: those of a `SELECT`'s `FROM`, or
/// for an `INSERT`, `UPDATE` or `DELETE` that returns its rows the table it writes, plus those an `UPDATE`'s `FROM` or
/// a `DELETE`'s `USING` names. No sources where it reads none, as a `SELECT` without a `FROM`. `None` where we do not
/// read them ([`joined_sources`]).
fn sources_of<'t>(
    branch: &[Leveled<'t>],
    (at, verb): (usize, &str),
    tail: &[Leveled<'t>],
    engine: Engine,
) -> Option<(Vec<String>, Vec<Source<'t>>)> {
    const TARGET_ENDS: &[&str] = &[
        "(",
        "set",
        "using",
        "where",
        "values",
        "default",
        "select",
        "with",
        "on",
        "returning",
        ";",
    ];
    const READ_ENDS: &[&str] = &["where", "returning", ";"];

    let statement = &branch[at..];
    let clause = |starts: &[&str], ends: &[&str]| {
        let clause = top(statement, starts).map_or(&[][..], |start| &statement[start + 1..]);
        &clause[..top(clause, ends).unwrap_or(clause.len())]
    };

    // What the statement writes, then what it reads beside it
    let (target, read): (&[Leveled<'t>], &[Leveled<'t>]) = match verb {
        "select" => {
            // Without a `FROM` there is nothing to read, but one after an `INTO` is one we do not. One after what we took
            // as the end of the list still is, as MySQL and SQLite allow a column named as a clause (`offset`).
            let read = match top(tail, &["from", "into"]) {
                None => &[][..],
                Some(at) if is(tail[at].2, &["from"]) => &tail[at + 1..],
                Some(_) => return None,
            };
            let (read, after) = read.split_at(top(read, ENDS).unwrap_or(read.len()));
            // A join after what we took as the end of the clause means it was none, as MySQL and SQLite allow a column
            // named as a clause (`offset`)
            if top(after, &["join"]).is_some() {
                return None;
            }
            (&[], read)
        }
        "update" => (clause(&["update"], TARGET_ENDS), clause(&["from"], READ_ENDS)),
        "delete" => (clause(&["from"], TARGET_ENDS), clause(&["using"], READ_ENDS)),
        _ => (clause(&["into"], TARGET_ENDS), &[]),
    };

    let ctes = (branch[..at].iter())
        .filter(|&&(d, k, _)| d == 0 && is_name(k))
        .map(|&(_, _, t)| unquoted(t))
        .collect();
    let sources = [target, read]
        .into_iter()
        .filter(|clause| !clause.is_empty())
        .map(|clause| joined_sources(clause, engine, 0))
        .collect::<Option<Vec<_>>>()?;
    Some((ctes, sources.concat()))
}

/// What opens a statement in parentheses, which makes them a subquery.
const QUERY: &[&str] = &["select", "with", "values"];

/// Whether `inner`, what parentheses hold, is a statement, possibly in parentheses of its own with what orders or limits
/// it, or another statement of a set operation, after them.
fn is_statement(mut inner: &[Leveled]) -> bool {
    // We look past the parentheses for the statement's first word before we close any of them, as most parentheses hold
    // none, and closing every one again at each level we are asked about takes time cubic in how deep they nest
    let opened = inner.iter().take_while(|&&(_, _, t)| t == "(").count();
    if !inner.get(opened).is_some_and(|&(_, _, first)| is(first, QUERY)) {
        return false;
    }
    // A loop and not recursion, for the same reason as in `branches`
    loop {
        match (inner, parenthesised(inner)) {
            ([(_, _, first), ..], _) if is(first, QUERY) => return true,
            (_, Some((held, after)))
                if (after.first()).is_none_or(|&(_, _, t)| is(t, TAIL) || is(t, SET_OPERATIONS)) =>
            {
                inner = held;
            }
            _ => return false,
        }
    }
}

const SET_OPERATIONS: &[&str] = &["union", "intersect", "except"];

/// What may follow a statement in parentheses and still belong to it.
const TAIL: &[&str] = &["order", "limit", "offset", "fetch"];

/// What ends a result list and a `FROM` clause. Not `FOR`, as MySQL's index hints have one too
/// (`USE INDEX FOR JOIN (...)`), and a `FOR UPDATE` that ends the statement names no source anyway.
const ENDS: &[&str] = &[
    "from", "into", "where", "group", "having", "window", "order", "limit", "offset", "fetch", ";",
];

/// The statement itself, or each branch of a `SELECT`'s set operations (one in parentheses as what it holds). The first
/// names the columns of them all.
fn branches<'t>(tokens: &[Leveled<'t>]) -> Vec<Vec<Leveled<'t>>> {
    // An `INSERT ... SELECT ... UNION ...` is one statement, whose list is its `RETURNING`
    if verb(tokens).is_some_and(|(_, verb)| verb != "select") {
        return vec![tokens.to_vec()];
    }

    let mut branches = Vec::new();
    // We loop instead of recursing, as a statement may nest its parentheses deeper than our stack is!
    let mut held = vec![tokens.to_vec()];
    while let Some(mut tokens) = held.pop() {
        if let Some(end) = top(&tokens, SET_OPERATIONS) {
            held.push(tokens.split_off(end + 1));
            tokens.pop();
        }
        let branch = unquantified(&tokens);
        // What orders or limits it may follow the parentheses, and then belongs to the statement inside
        let inner =
            parenthesised(branch).filter(|(_, after)| (after.first()).is_none_or(|&(_, _, t)| t == ";" || is(t, TAIL)));
        match inner {
            Some((inner, after)) => held.push([&lowered(inner), after].concat()),
            None => branches.push(branch.to_vec()),
        }
    }
    branches
}

/// The statement's first top-level verb, `SELECT`, `INSERT`, `REPLACE`, `UPDATE` or `DELETE` (after any `WITH`), and
/// where it stands.
fn verb(tokens: &[Leveled]) -> Option<(usize, &'static str)> {
    const VERBS: [&str; 5] = ["select", "insert", "replace", "update", "delete"];
    let at = top(tokens, &VERBS)?;
    let verb = VERBS.into_iter().find(|verb| is(tokens[at].2, &[verb]))?;
    Some((at, verb))
}

/// Where the statement's result list is: after `SELECT` and any `DISTINCT` up to the clause that ends it, or after
/// `RETURNING`.
fn list(tokens: &[Leveled], (at, verb): (usize, &str)) -> Option<Range<usize>> {
    if verb != "select" {
        let start = top(tokens, &["returning"])? + 1;
        let end = top(&tokens[start..], &[";"]).map_or(tokens.len(), |end| start + end);
        return Some(start..end);
    }
    // What may stand between `SELECT` and its list, MySQL's modifiers among them
    const MODIFIERS: &[&str] = &[
        "all",
        "distinct",
        "distinctrow",
        "high_priority",
        "sql_big_result",
        "sql_buffer_result",
        "sql_calc_found_rows",
        "sql_no_cache",
        "sql_small_result",
        "straight_join",
    ];
    let mut start = at + 1;
    while tokens.get(start).is_some_and(|&(_, _, t)| is(t, MODIFIERS)) {
        start += 1;
    }
    // `DISTINCT ON (...)`
    if start > at + 1 && tokens.get(start).is_some_and(|&(_, _, t)| is(t, &["on"])) {
        start += top(&tokens[start..], &[")"])? + 1;
    }
    let end = top(&tokens[start..], ENDS).map_or(tokens.len(), |end| start + end);
    Some(start..end)
}

/// Whether nothing groups the statement's rows, filters the groups or limits the result, so that an aggregating list
/// returns its one row.
fn collapses(tokens: &[Leveled]) -> bool {
    top(tokens, &["group", "having", "window", "limit", "offset", "fetch"]).is_none()
}

/// An empty grouping set can return a row of no rows. A ROLLUP, CUBE or GROUPING SETS can also omit
/// a key, so we keep the keys for the expressions that might name one.
fn grouping<'b, 't>(tokens: &'b [Leveled<'t>]) -> (Grouping, &'b [Leveled<'t>]) {
    let Some(at) = top(tokens, &["group"]) else {
        return (Grouping::None, &[]);
    };
    let clause = &tokens[at..];
    let keys = clause.get(2..).unwrap_or_default();
    let grouping = if clause.iter().any(|&(_, _, word)| is(word, &["rollup", "cube", "sets"])) {
        Grouping::Sets
    } else if matches!(unquantified(keys), [(_, _, "("), (_, _, ")"), ..]) {
        Grouping::None
    } else {
        Grouping::Keys
    };
    (grouping, &keys[..top(keys, ENDS).unwrap_or(keys.len())])
}

/// Whether `tokens` call an aggregate outside every subquery, over no window. A call qualified by any schema but
/// `pg_catalog` is that schema's own function.
fn aggregated(tokens: &[Leveled], aggregates: &Aggregates) -> bool {
    let mut at = 0;
    while at < tokens.len() {
        if let Some((inner, _)) = parenthesised(&tokens[at..])
            && is_statement(inner)
        {
            at += inner.len() + 2;
            continue;
        }
        let schema = at.checked_sub(2).filter(|_| tokens[at - 1].2 == ".");
        let builtin = schema.is_none_or(|schema| is(tokens[schema].2, &["pg_catalog"]));
        if builtin
            && aggregates.is_aggregate(&unquoted(tokens[at].2))
            && let Some((arguments, after)) = parenthesised(&tokens[at + 1..])
            && !(is(tokens[at].2, aggregates.scalar_of_several) && items(arguments).len() > 1)
            && !over(within_group(after)).0
        {
            return true;
        }
        at += 1;
    }
    false
}

/// Whether `statement` aggregates its rows: its result `list` calls an aggregate, a `HAVING` filters the one group
/// they then are, or an aggregate orders them, as MariaDB and SQLite allow (`ORDER BY count(*)`).
fn aggregates_rows(statement: &[Leveled], list: &[Leveled], aggregates: &Aggregates) -> bool {
    aggregated(list, aggregates)
        || top(statement, &["having"]).is_some()
        || top(statement, &["order"]).is_some_and(|at| aggregated(&statement[at..], aggregates))
}

/// What follows an ordered-set aggregate's `WITHIN GROUP (...)`, which names its order before its filter.
fn within_group<'b, 't>(after: &'b [Leveled<'t>]) -> &'b [Leveled<'t>] {
    match after {
        [(_, _, within), (_, _, group), order @ ..] if is(within, &["within"]) && is(group, &["group"]) => {
            parenthesised(order).map_or(after, |(_, after)| after)
        }
        after => after,
    }
}

/// Whether what follows a call's arguments makes it a window function (`OVER (...)` or `OVER window`, after any
/// `FILTER (...)`), and what follows that. Either word alone is an alias, as SQLite reads it.
fn over<'b, 't>(after: &'b [Leveled<'t>]) -> (bool, &'b [Leveled<'t>]) {
    let after = match after {
        [(_, _, filter), rest @ ..] if is(filter, &["filter"]) => parenthesised(rest).map_or(after, |(_, after)| after),
        after => after,
    };
    match after {
        [(_, _, over), rest @ ..] if is(over, &["over"]) => match rest {
            [(_, _, "("), ..] => (true, parenthesised(rest).map_or(&[], |(_, after)| after)),
            [(_, kind, window), after @ ..] if is_name(*kind) && !is(window, ENDS) => (true, after),
            _ => (false, after),
        },
        after => (false, after),
    }
}

/// What an item's form tells, whatever its value: whether it is a count or an integer literal, typed by one operand,
/// or of a form sqlc types wrongly on its engine.
fn form(tokens: &[Leveled], aggregates: &Aggregates) -> Column {
    let count = match parenthesised(tokens) {
        Some((inner, after)) if is_alias(after) => selects(inner, aggregates).is_some_and(|(call, _)| call == "count"),
        _ => call(tokens).is_some_and(|(call, _)| call == "count"),
    };
    let mut alone = tokens;
    while let Some((inner, after)) = parenthesised(alone)
        && is_alias(after)
    {
        alone = inner;
    }
    let operand_typed = match after_case(alone) {
        Some(after) => is_alias(after) && !is_literal_case(alone),
        None => call(alone).is_some_and(|(call, _)| ["coalesce", "nullif"].contains(&call.as_str())),
    };
    let integer =
        matches!(alone, [(_, Kind::Number, number), after @ ..] if number.parse::<i32>().is_ok() && is_alias(after));
    // sqlc types binary literals as text and MySQL's `||` as a boolean even when sql_mode makes it concatenate.
    let problem = match aggregates.engine {
        Engine::MySql if is_binary_literal(alone) => Some((
            "is a binary literal, which sqlc types as text",
            "add a cast, as CAST(<expr> AS BINARY)",
        )),
        Engine::Sqlite if matches!(alone, [(_, Kind::Symbol, blob), alias @ ..] if blob.ends_with('\'') && is_alias(alias)) => {
            Some((
                "is a binary literal, which sqlc types as text",
                "add a cast, as CAST(<expr> AS BLOB)",
            ))
        }
        Engine::MySql if operators(alone).any(|at| alone[at].2 == "||") => Some((
            "uses ||, which MySQL reads as OR or as a concatenation by the server's sql_mode",
            "write OR, or CONCAT() in a cast",
        )),
        _ => None,
    };
    Column {
        count,
        function: call(alone).map(|(function, _)| function),
        problem,
        integer,
        operand_typed,
        ..Column::default()
    }
}

/// Whether `tokens` are one of MySQL's binary literals with at most an alias, which a driver returns as `bytes`:
/// `0x41`, `0b01`, `X'41'`, `b'01'` or `_binary 'a'`.
fn is_binary_literal(tokens: &[Leveled]) -> bool {
    let radix = |token: &str| ["0x", "0X", "0b", "0B"].iter().any(|prefix| token.starts_with(prefix));
    match tokens {
        [(_, Kind::Number, number), alias @ ..] if radix(number) => is_alias(alias),
        [(_, _, introducer), (_, Kind::String, _), alias @ ..] if is(introducer, &["x", "b", "_binary"]) => {
            is_alias(alias)
        }
        _ => false,
    }
}

/// What follows the `END` of the `CASE` that `tokens` open with.
fn after_case<'b, 't>(tokens: &'b [Leveled<'t>]) -> Option<&'b [Leveled<'t>]> {
    tokens.first().filter(|&&(_, _, word)| is(word, &["case"]))?;
    Some(&tokens[operators(tokens).next().unwrap_or(tokens.len())..])
}

/// Whether the `CASE` that `tokens` open with gives a literal of one kind in each branch, an `ELSE` among them: a
/// string in each, or `TRUE` or `FALSE` in each. sqlc's type of its `ELSE` is then the `CASE`'s, as PostgreSQL resolves
/// literals of no type to `text`, and `TRUE` and `FALSE` are `bool`.
fn is_literal_case(tokens: &[Leveled]) -> bool {
    case_literals(tokens).is_some_and(|values| {
        values.iter().all(|&(kind, _)| kind == Kind::String) || values.iter().all(|&(_, v)| is(v, &["true", "false"]))
    })
}

/// The value of each branch of the `CASE` that `tokens` are, where it has an `ELSE`: the one token it is, or nothing.
fn case_literals<'t>(tokens: &[Leveled<'t>]) -> Option<Vec<(Kind, &'t str)>> {
    after_case(tokens).filter(|after| is_alias(after))?;
    case_values(tokens, 0, &["else"]).first()?;
    let literal = |value: &[Leveled<'t>]| match value {
        [(_, kind, literal)] => (*kind, *literal),
        _ => (Kind::Symbol, ""),
    };
    Some(
        case_values(tokens, 0, &["then", "else"])
            .into_iter()
            .map(literal)
            .collect(),
    )
}

/// The function, lowercase, that `tokens` are a bare call of (a name and its arguments, with at most a `WITHIN GROUP`,
/// a `FILTER`, an `OVER` and an alias after them), and whether it is a window function ([`over`]).
fn call(tokens: &[Leveled]) -> Option<(String, bool)> {
    let [(_, Kind::Word, name), rest @ ..] = tokens else {
        return None;
    };
    let (windowed, after) = over(within_group(parenthesised(rest)?.1));
    is_alias(after).then(|| (name.to_lowercase(), windowed))
}

/// The function the subquery `inner` selects a bare call of as its only item, and whether it aggregates every row:
/// nothing groups, filters or limits them, and no window keeps them apart. Of a `count` the subquery then always has
/// its one row.
fn selects(inner: &[Leveled], aggregates: &Aggregates) -> Option<(String, bool)> {
    let inner = lowered(inner);
    let [branch] = <[_; 1]>::try_from(branches(&inner)).ok()?;
    let command = verb(&branch)?;
    let range = list(&branch, command)?;
    let (call, windowed) = call(&branch[range.clone()])?;
    let single = !windowed
        && collapses(&inner)
        && collapses(&branch)
        && scalar_projection(&branch, command.0, range.end, aggregates);
    Some((call, single))
}

/// One source of a `FROM` clause: a table, or the rows of a subquery or a function.
#[derive(Debug, Clone)]
struct Source<'t> {
    /// Unquoted and without its schema; `None` for the rows of a subquery or a function.
    table: Option<String>,
    /// The schema the table is qualified by, if it is.
    schema: Option<String>,
    /// `None` too for an alias that is the table's own name.
    alias: Option<String>,
    /// A subquery's statement, and the names its alias gives the columns.
    subquery: Option<(Vec<Leveled<'t>>, Option<Vec<String>>)>,
    /// Whether an outer join may leave it without a row.
    outer: bool,
    /// Whether a `USING` or `NATURAL` join merges a column of it with another source's of the same name, which `*`
    /// then lists once.
    merged: bool,
}

/// The sources a `FROM` clause names, each `outer` if a join may leave it without a row: what a `LEFT` join brings,
/// what stands before a `RIGHT` join since the last comma, and both sides of a `FULL` one.
///
/// We return `None` when an alias hides the tables of a parenthesized join, or a nested join starts before the
/// outer join's `ON` (`a LEFT JOIN b JOIN c ON ... ON ...`).
fn joined_sources<'t>(from: &[Leveled<'t>], engine: Engine, nesting: usize) -> Option<Vec<Source<'t>>> {
    if nesting >= 48 {
        return None;
    }
    const SIDES: &[&str] = &["natural", "inner", "cross", "left", "right", "full", "outer"];
    let mut sources: Vec<Source> = Vec::new();
    // Where the sources joined to each other start: after the last comma
    let mut joined = 0;
    // Where the next source starts, and whether an outer join brings it
    let mut next = Some((0, false));
    let mut awaits_on = false;
    for at in 0..from.len() {
        let (depth, _, token) = from[at];
        if let Some((_, outer)) = next.take_if(|(start, _)| *start == at) {
            let prefix = (from[at..].iter())
                .take_while(|&&(_, _, t)| is(t, &["only", "lateral"]))
                .count();
            let mut subquery = None;
            let (table, schema, rest) = match &from[at + prefix..] {
                source @ [(_, _, "("), ..] => {
                    let (inner, rest) = parenthesised(source)?;
                    if !is_statement(inner) {
                        // A join alias hides its member tables. Without one their names remain visible.
                        if leading_alias(rest).is_some() {
                            return None;
                        }
                        let mut group = joined_sources(&lowered(inner), engine, nesting + 1)?;
                        for source in &mut group {
                            source.outer |= outer;
                        }
                        sources.extend(group);
                        continue;
                    }
                    subquery = Some(lowered(inner));
                    (None, None, rest)
                }
                source => {
                    let (name, schema, rest) = name(source)?;
                    match parenthesised(rest) {
                        // A function called for its rows is no table
                        Some((_, [(_, _, with), (_, _, ordinality), rest @ ..]))
                            if is(with, &["with"]) && is(ordinality, &["ordinality"]) =>
                        {
                            (None, None, rest)
                        }
                        Some((_, rest)) => (None, None, rest),
                        None => (Some(name), schema, rest),
                    }
                }
            };
            // A table alias can rename its columns by position. Their new names tell us nothing about the
            // catalog column with the same name.
            let alias = leading_alias(rest);
            let names = match rest {
                [(_, _, a), _, names @ ..] if is(a, &["as"]) => names,
                [_, names @ ..] => names,
                [] => &[],
            };
            let names = (alias.as_ref())
                .and_then(|_| parenthesised(names))
                .map(|(names, _)| column_names(names));
            let table = table.filter(|_| names.is_none());
            let own = |alias: &String| (table.as_ref()).is_some_and(|table| table.eq_ignore_ascii_case(alias));
            sources.push(Source {
                alias: alias.filter(|alias| !own(alias)),
                table,
                schema,
                subquery: subquery.map(|statement| (statement, names)),
                outer,
                merged: false,
            });
            continue;
        }
        if depth != 0 || is_name_at(from, at) {
            continue;
        }
        if token == "," {
            // PostgreSQL and MySQL join before they read a comma, so a `RIGHT` join after one reaches back to it and no
            // further. To SQLite a comma is a join like any other: `a, b RIGHT JOIN c` may leave `a` without a row too.
            if engine != Engine::Sqlite {
                joined = sources.len();
            }
            next = Some((at + 1, false));
        } else if is(token, &["on", "using"]) {
            awaits_on = false;
            if let Some(source) = sources.last_mut() {
                source.merged |= is(token, &["using"]);
            }
        } else if is(token, &["join", "straight_join"]) && !(at > 0 && is(from[at - 1].2, &["for"])) {
            let sides: Vec<&str> = (from[..at].iter().rev())
                .take_while(|&&(d, _, t)| d == 0 && is(t, SIDES))
                .map(|&(_, _, t)| t)
                .collect();
            let side = |side: &str| sides.iter().any(|s| is(s, &[side]));
            if awaits_on {
                return None;
            }
            if side("right") || side("full") {
                (sources[joined..].iter_mut()).for_each(|source| source.outer = true);
            }
            if let Some(source) = sources.last_mut() {
                source.merged |= side("natural");
            }
            awaits_on = !side("cross") && !side("natural");
            next = Some((at + 1, side("left") || side("full")));
        }
    }
    Some(sources)
}

/// The names of a list of columns: `(a, b)` after a CTE or an alias, without its parentheses.
fn column_names(tokens: &[Leveled]) -> Vec<String> {
    (tokens.split(|&(_, _, t)| t == ","))
        .filter_map(|name| Some(unquoted(name.first()?.2)))
        .collect()
}

/// The name `tokens` open with, unquoted, with the schema it is qualified by (`schema.table`), and what follows it.
fn name<'b, 't>(tokens: &'b [Leveled<'t>]) -> Option<(String, Option<String>, &'b [Leveled<'t>])> {
    let (mut rest, mut schema) = (tokens, None);
    loop {
        let [(_, kind, name), after @ ..] = rest else {
            return None;
        };
        match after {
            _ if !is_name(*kind) => return None,
            [(_, _, "."), after @ ..] => (rest, schema) = (after, Some(unquoted(name))),
            after => return Some((unquoted(name), schema, after)),
        }
    }
}

/// The alias `tokens` open with, if they do: `AS alias`, or a bare word that is no keyword of a `FROM`. Those are the
/// words of a join, and what opens a hint or a sample after a table: SQLite's `INDEXED BY` and `NOT INDEXED`, MySQL's
/// `USE`, `FORCE` and `IGNORE INDEX` and its `PARTITION`, and PostgreSQL's `TABLESAMPLE`.
fn leading_alias(tokens: &[Leveled]) -> Option<String> {
    const KEYWORDS: &[&str] = &[
        "on",
        "using",
        "join",
        "straight_join",
        "natural",
        "inner",
        "cross",
        "left",
        "right",
        "full",
        "outer",
        "indexed",
        "not",
        "use",
        "force",
        "ignore",
        "partition",
        "tablesample",
    ];
    let (kind, alias) = match tokens {
        [(_, _, r#as), (_, kind, alias), ..] if is(r#as, &["as"]) => (kind, alias),
        [(_, kind, alias), ..] => (kind, alias),
        [] => return None,
    };
    (is_name(*kind) && !is(alias, KEYWORDS)).then(|| unquoted(alias))
}
