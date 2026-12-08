//! We read a statement's tokens where sqlc's report of its result is not enough. sqlc types a call by the function's
//! first overload without saying which function it called, and a `coalesce`, a `nullif` and a `CASE` by one operand.
//! It reports a scalar subquery and every cast NOT NULL, though a subquery without a row, an aggregate of no rows, a
//! `nullif` of equal arguments and a `CASE` where no branch holds are NULL. It reports every `sqlc.embed` nullable,
//! joined or not. And it reports NOT NULL the key a grouping set leaves out and the columns of a table an outer join
//! may leave without a row: left of a `RIGHT` or `FULL` join of several tables, and on SQLite and MySQL what a `LEFT`
//! join brings once a `JOIN` follows it.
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
use crate::sqlc_typing::tokens::{Leveled, is, is_alias, is_name, is_name_at, leveled, lowered, parenthesised, top};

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

/// What we know of one item of a result list: a column of the result, or one of an embed's.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Item {
    /// Whether it is a bare `count(...)` (filtered or over a window as it may be), or a scalar subquery of one alone.
    pub(super) count: bool,
    /// The function it is a bare call of, lowercase, as sqlc says only that it is one.
    pub(super) function: Option<String>,
    pub(super) problem: Option<(&'static str, &'static str)>,
    /// A decimal integer literal in the range every engine returns as an integer.
    pub(super) integer: bool,
    /// PostgreSQL's array_agg preserves a NULL input as an element of the array.
    pub(super) required_elements: bool,
    /// Whether it may be NULL where sqlc reports NOT NULL ([`projection`]).
    pub(super) nullable: bool,
    /// Whether it is a `coalesce`, a `nullif` or a `CASE` alone, in parentheses as it may be. sqlc types those by one
    /// operand whatever the others are: `coalesce(quantity, 0.5)` as `quantity`, `nullif(label, '')` as `bool`, and
    /// `CASE WHEN paid THEN paid_on ELSE '2020-01-01' END` as its `ELSE`, a `text`.
    pub(super) operand_typed: bool,
}

impl Item {
    fn nullable(nullable: bool) -> Self {
        Self {
            nullable,
            ..Self::default()
        }
    }

    fn union(self, other: Self) -> Self {
        Self {
            count: self.count && other.count,
            function: self.function, // sqlc reports the first branch's
            integer: self.integer && other.integer,
            operand_typed: self.operand_typed || other.operand_typed,
            nullable: self.nullable || other.nullable,
            required_elements: self.required_elements && other.required_elements,
            problem: self.problem.or(other.problem),
        }
    }
}

/// What each item of the statement's result list is, by position, where `columns` is how many sqlc reports. The list is
/// the top-level `SELECT`'s (after any `WITH`) or the `RETURNING` one. `None` when the list does not read as one item
/// per column, as we then know nothing of any of them.
pub(super) fn result_items(
    tokens: &[Token],
    engine: Engine,
    columns: usize,
    catalog: &crate::plugin::Catalog,
) -> Option<Vec<Item>> {
    projection::read(&leveled(tokens), engine, catalog, columns)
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
    projection: &'a [Leveled<'t>],
    tail: &'a [Leveled<'t>],
    sources: Option<(Vec<String>, Vec<Source>)>,
    grouping: Grouping,
    /// What its `GROUP BY` holds.
    keys: &'a [Leveled<'t>],
}

impl<'a, 't> Branch<'a, 't> {
    fn read(tokens: &'a [Leveled<'t>], aggregates: &Aggregates) -> Option<Self> {
        let range = list(tokens)?;
        let tail = &tokens[range.end..];
        let projection = &tokens[range];
        let grouped = grouped(tokens);
        let grouping = match (rolled(tokens), grouped) {
            (true, _) => Grouping::Sets,
            (_, true) => Grouping::Keys,
            _ => Grouping::None,
        };
        // Where SQLite and MySQL allow a column beside an ungrouped aggregate, of no rows that column is NULL, as if no
        // source had a row
        let empty_aggregate =
            !grouped && aggregates.engine != Engine::PostgreSql && aggregates_rows(tokens, projection, aggregates);
        Some(Self {
            projection,
            tail,
            grouping,
            keys: keys(tokens),
            sources: sources_of(tokens, tail, empty_aggregate, aggregates.engine),
        })
    }

    fn expressions(&self) -> impl Iterator<Item = &'a [Leveled<'t>]> {
        self.projection.split(|&(depth, _, token)| depth == 0 && token == ",")
    }
}

/// An ungrouped aggregate, or a list of EXISTS and ARRAY subqueries that reads no table unfiltered, can guarantee a
/// row. An INSERT cannot, as a BEFORE trigger may skip it and SQLite may ignore a conflict by a constraint on the table.
pub(super) fn single_row(engine: Engine, tokens: &[Token]) -> bool {
    let aggregates = aggregates(engine);
    let tokens = leveled(tokens);
    let branches = branches(&tokens);
    let [branch] = branches.as_slice() else {
        return false;
    };
    match (verb(branch), list(branch)) {
        (Some((at, "select")), Some(range)) => {
            let list = &branch[range.clone()];
            let subqueries = top(branch, &["from", "where"]).is_none()
                && (list.split(|&(d, _, t)| d == 0 && t == ",")).all(|item| match item {
                    [(_, _, word), (_, _, "("), ..] => is(word, &["exists", "array"]),
                    [(_, _, not), (_, _, exists), (_, _, "("), ..] => is(not, &["not"]) && is(exists, &["exists"]),
                    _ => false,
                });
            // What follows a statement in parentheses limits it as its own clauses do:
            // `(SELECT count(*) FROM t) LIMIT 0`
            collapses(&tokens)
                && collapses(branch)
                && (subqueries || aggregated(list, &aggregates))
                && scalar_projection(branch, at, range.end, &aggregates)
        }
        _ => false,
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

/// Whether the statement may give `table`'s name to another relation: a CTE, or a source that is another table, a
/// subquery or a function (case-insensitively, as PostgreSQL folds an unquoted alias). Any statement whose sources we
/// do not read may.
pub(super) fn renames(tokens: &[Token], engine: Engine, table: &str) -> bool {
    let branches = branches(&leveled(tokens));
    let [branch] = branches.as_slice() else {
        return true;
    };
    // Which sources an outer join or an aggregate of no rows leaves without a row does not matter to their names
    let read = list(branch).and_then(|range| sources_of(branch, &branch[range.end..], false, engine));
    let Some((ctes, sources)) = read else {
        return true;
    };
    let spells = |name: &String| name.eq_ignore_ascii_case(table);
    ctes.iter().any(spells) || sources.iter().any(|source| source.alias.as_ref().is_some_and(spells))
}

pub(super) fn present_tables(tokens: &[Token], engine: Engine) -> Vec<String> {
    present(tokens, &aggregates(engine))
}

/// The tables, by name as written, that every row of the result has a row of. In a `SELECT` those are the tables its
/// `FROM` names outright or inner joins; in an `INSERT`, `UPDATE` or `DELETE` that returns its rows, the table it
/// writes plus those an `UPDATE`'s `FROM` names that way.
///
/// A name proves nothing where it may be another's: a table an outer join may leave without a row, an alias, a CTE.
/// Neither does a statement whose `FROM` we do not read ([`sources`]), a set operation, nor (where a column may stand
/// beside an ungrouped aggregate) one that aggregates no rows into a row of NULLs.
fn present(tokens: &[Token], aggregates: &Aggregates) -> Vec<String> {
    let branches = branches(&leveled(tokens));
    let [branch] = branches.as_slice() else {
        return Vec::new();
    };
    // In the rows of a grouping set that leaves a table's keys out, each of its columns is NULL
    let read = Branch::read(branch, aggregates).filter(|branch| branch.grouping != Grouping::Sets);
    let Some((ctes, sources)) = read.and_then(|branch| branch.sources) else {
        return Vec::new();
    };
    // A name proves nothing when a CTE or an alias spells it (`WITH a AS (...)`, `LEFT JOIN c AS b`), or when an outer
    // join brings a table of that name too
    let missing = |name: &String| {
        let spells = |other: &Option<String>| (other.as_ref()).is_some_and(|other| other.eq_ignore_ascii_case(name));
        ctes.iter().any(|cte| cte.eq_ignore_ascii_case(name))
            || (sources.iter()).any(|source| spells(&source.alias) || (source.outer && spells(&source.table)))
    };
    (sources.iter())
        .filter(|source| !source.outer)
        .filter_map(|source| source.table.clone())
        .filter(|table| !missing(table))
        .collect()
}

/// The names of the statement's CTEs, and the sources its result's rows are made of: those of a `SELECT`'s `FROM`, or
/// for an `INSERT`, `UPDATE` or `DELETE` that returns its rows the table it writes, plus those an `UPDATE`'s `FROM` or
/// a `DELETE`'s `USING` names. No sources where it reads none, as a `SELECT` without a `FROM`. `None` where we do not
/// read them ([`sources`]), or where a column may stand beside an ungrouped aggregate and the statement aggregates no
/// rows into a row of NULLs.
fn sources_of(
    branch: &[Leveled],
    tail: &[Leveled],
    empty_aggregate: bool,
    engine: Engine,
) -> Option<(Vec<String>, Vec<Source>)> {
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

    let (at, verb) = verb(branch)?;
    let statement = &branch[at..];
    let clause = |starts: &[&str], ends: &[&str]| {
        let clause = top(statement, starts).map_or(&[][..], |start| &statement[start + 1..]);
        &clause[..top(clause, ends).unwrap_or(clause.len())]
    };

    // What the statement writes, then what it reads beside it
    let (target, read): (&[Leveled], &[Leveled]) = match verb {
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
            if empty_aggregate || top(after, &["join"]).is_some() {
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
        .map(|clause| sources(clause, engine))
        .collect::<Option<Vec<_>>>()?;
    Some((ctes, sources.concat()))
}

/// What opens a statement in parentheses, which makes them a subquery.
const QUERY: &[&str] = &["select", "with", "values"];

/// Whether `inner`, what parentheses hold, is a statement, possibly in parentheses of its own with at most what orders
/// or limits it after them.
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
            (_, Some((held, after))) if after.first().is_none_or(|&(_, _, t)| is(t, TAIL)) => {
                inner = held;
            }
            _ => return false,
        }
    }
}

const SET_OPERATIONS: &[&str] = &["union", "intersect", "except"];

pub(super) fn is_set_operation(tokens: &[Token]) -> bool {
    branches(&leveled(tokens)).len() > 1
}

/// What may follow a statement in parentheses and still belong to it.
const TAIL: &[&str] = &["order", "limit", "offset", "fetch"];

/// What ends a result list and a `FROM` clause. Not `FOR`, as MySQL's index hints have one too
/// (`USE INDEX FOR JOIN (...)`), and a `FOR UPDATE` that ends the statement names no source anyway.
const ENDS: &[&str] = &[
    "from", "into", "where", "group", "having", "window", "order", "limit", "offset", "fetch", ";",
];

/// The statement itself, or each branch of a `SELECT`'s set operations (one in parentheses as what it holds), in no
/// particular order.
fn branches<'t>(tokens: &[Leveled<'t>]) -> Vec<Vec<Leveled<'t>>> {
    // An `INSERT ... SELECT ... UNION ...` is one statement, whose list is its `RETURNING`
    if verb(tokens).is_some_and(|(_, verb)| verb != "select") {
        return vec![tokens.to_vec()];
    }

    let mut branches = Vec::new();
    // We loop instead of recursing, as a statement may nest its parentheses deeper than our stack is!
    let mut held = vec![tokens.to_vec()];
    while let Some(tokens) = held.pop() {
        let mut rest = &tokens[..];
        while !rest.is_empty() {
            let end = top(rest, SET_OPERATIONS);
            let branch = match &rest[..end.unwrap_or(rest.len())] {
                [(_, _, quantifier), rest @ ..] if is(quantifier, &["all", "distinct"]) => rest,
                branch => branch,
            };
            // What orders or limits it may follow the parentheses, and then belongs to the statement inside
            let inner = parenthesised(branch)
                .filter(|(_, after)| (after.first()).is_none_or(|&(_, _, t)| t == ";" || is(t, TAIL)));
            match inner {
                Some((inner, after)) => held.push([&lowered(inner), after].concat()),
                None => branches.push(branch.to_vec()),
            }
            rest = end.map_or(&[], |end| &rest[end + 1..]);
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
fn list(tokens: &[Leveled]) -> Option<Range<usize>> {
    let (at, verb) = verb(tokens)?;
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

/// Whether the statement groups its rows, so that each aggregate has a row at least. The empty grouping set does not
/// count, as it makes a row of no rows: `GROUP BY ()`, and what a `ROLLUP`, a `CUBE` or `GROUPING SETS` may hold.
fn grouped(tokens: &[Leveled]) -> bool {
    top(tokens, &["group"]).is_some_and(|at| {
        let grouping = &tokens[at..];
        let sets = match grouping {
            [_, _, (_, _, quantifier), sets @ ..] if is(quantifier, &["all", "distinct"]) => sets,
            [_, _, sets @ ..] => sets,
            _ => grouping,
        };
        !matches!(sets, [(_, _, "("), (_, _, ")"), ..]) && !rolled(tokens)
    })
}

/// What follows the statement's `GROUP BY`, up to the clause after it.
fn keys<'b, 't>(tokens: &'b [Leveled<'t>]) -> &'b [Leveled<'t>] {
    let keys = top(tokens, &["group"]).map_or(&[][..], |at| tokens.get(at + 2..).unwrap_or_default());
    &keys[..top(keys, ENDS).unwrap_or(keys.len())]
}

/// Whether the statement groups its rows by several sets of its keys (`ROLLUP`, `CUBE`, `GROUPING SETS`, MySQL's
/// `WITH ROLLUP`), where a key is NULL in the rows of each set that leaves it out.
fn rolled(tokens: &[Leveled]) -> bool {
    top(tokens, &["group"]).is_some_and(|at| (tokens[at..].iter()).any(|&(_, _, t)| is(t, &["rollup", "cube", "sets"])))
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
            && !(is(tokens[at].2, aggregates.scalar_of_several) && several(arguments))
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

fn several(arguments: &[Leveled]) -> bool {
    let depth = arguments.first().map_or(0, |&(d, _, _)| d);
    arguments.iter().any(|&(d, _, t)| d == depth && t == ",")
}

/// What an item's form tells, whatever its value: whether it is a count or an integer literal, typed by one operand,
/// or of a form sqlc types wrongly on its engine.
fn form(tokens: &[Leveled], aggregates: &Aggregates) -> Item {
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
    let operand_typed = match alone {
        [(_, _, case), ..] if is(case, &["case"]) => after_case(alone).is_some_and(is_alias) && !is_literal_case(alone),
        alone => call(alone).is_some_and(|(call, _)| ["coalesce", "nullif"].contains(&call.as_str())),
    };
    let integer =
        matches!(alone, [(_, Kind::Number, number), after @ ..] if number.parse::<i32>().is_ok() && is_alias(after));
    // sqlc types these by their form: on SQLite `x & 6` as the `bool` a comparison is, where 4 would read `True`, and
    // on MySQL a binary literal as text and `||` as a `bool`, though the server's `sql_mode` may make it concatenate
    let problem = match aggregates.engine {
        Engine::Sqlite if is_bitwise(alone) => Some((
            "is an integer of bits, which sqlc types as a bool",
            "add a cast, as CAST(<expr> AS INTEGER)",
        )),
        Engine::MySql if is_binary_literal(alone) => Some((
            "is a binary literal, which sqlc types as text",
            "add a cast, as CAST(<expr> AS BINARY)",
        )),
        Engine::MySql if concatenates(alone) => Some((
            "uses ||, which MySQL reads as OR or as a concatenation by the server's sql_mode",
            "write OR, or CONCAT() in a cast",
        )),
        _ => None,
    };
    Item {
        count,
        function: call(alone).map(|(function, _)| function),
        problem,
        integer,
        operand_typed,
        ..Item::default()
    }
}

/// Whether `tokens` are an integer of bits: a `&`, `|`, `<<` or `>>` at their top level, and nothing there that binds
/// weaker and so makes it an operand (a comparison, `AND`, `IN`, a `CASE`'s own words). SQLite's and MySQL's tokens
/// are single characters, so `||` is two of them and concatenates, and `<=` compares.
fn is_bitwise(tokens: &[Leveled]) -> bool {
    const WEAKER: &[&str] = &[
        "and", "between", "case", "else", "end", "glob", "in", "is", "isnull", "like", "match", "not", "notnull", "or",
        "regexp", "then", "when",
    ];
    let depth = tokens.first().map_or(0, |&(d, _, _)| d);
    let top: Vec<&str> = (tokens.iter())
        .filter(|&&(d, _, _)| d == depth)
        .map(|&(_, _, t)| t)
        .collect();
    let mut bitwise = false;
    let mut at = 0;
    while at < top.len() {
        match (top[at], top.get(at + 1).copied().unwrap_or_default()) {
            ("<<" | ">>", _) | ("<", "<") | (">", ">") => (bitwise, at) = (true, at + 1),
            ("||", _) | ("|", "|") => at += 1,
            ("&" | "|", _) => bitwise = true,
            ("<" | ">" | "=" | "!" | "<=" | ">=" | "<>" | "!=" | "==", _) => return false,
            (word, _) if is(word, WEAKER) => return false,
            _ => {}
        }
        at += 1;
    }
    bitwise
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

/// Whether `tokens` hold a `||` at their top level, as two `|` of MySQL's lexer.
fn concatenates(tokens: &[Leveled]) -> bool {
    let depth = tokens.first().map_or(0, |&(d, _, _)| d);
    (tokens.windows(2)).any(|pair| (pair[0].0, pair[0].2) == (depth, "|") && (pair[1].0, pair[1].2) == (depth, "|"))
}

/// What follows the `END` of the `CASE` that `tokens` open with.
fn after_case<'b, 't>(tokens: &'b [Leveled<'t>]) -> Option<&'b [Leveled<'t>]> {
    let depth = tokens.first().map_or(0, |&(d, _, _)| d);
    let mut open = 0usize;
    (0..tokens.len())
        .filter(|&at| tokens[at].0 == depth && !is_name_at(tokens, at))
        .find(|&at| {
            open += usize::from(is(tokens[at].2, &["case"]));
            open -= usize::from(is(tokens[at].2, &["end"]) && open > 0);
            open == 0
        })
        .map(|end| &tokens[end + 1..])
}

/// Whether the `CASE` that `tokens` open with gives a literal of one kind in each branch, an `ELSE` among them: a
/// string in each, or `TRUE` or `FALSE` in each. sqlc's type of its `ELSE` is then the `CASE`'s, as PostgreSQL resolves
/// literals of no type to `text`, and `TRUE` and `FALSE` are `bool` (on SQLite and MySQL sqlc's type of those is a
/// guess we refuse anyway).
fn is_literal_case(tokens: &[Leveled]) -> bool {
    case_literals(tokens).is_some_and(|values| {
        values.iter().all(|&(kind, _)| kind == Kind::String) || values.iter().all(|&(_, v)| is(v, &["true", "false"]))
    })
}

/// The value of each branch of the `CASE` that `tokens` are, where it has an `ELSE`: the one token it is, or nothing.
fn case_literals<'t>(tokens: &[Leveled<'t>]) -> Option<Vec<(Kind, &'t str)>> {
    if !tokens.first().is_some_and(|&(_, _, word)| is(word, &["case"])) {
        return None;
    }
    let depth = tokens.first().map_or(0, |&(d, _, _)| d);
    let keywords: Vec<usize> = (1..tokens.len())
        .filter(|&at| tokens[at].0 == depth && !is_name_at(tokens, at))
        .filter(|&at| is(tokens[at].2, &["case", "when", "then", "else", "end"]))
        .collect();
    let end = keywords.iter().position(|&at| is(tokens[at].2, &["end"]))?;
    if !is_alias(&tokens[keywords[end] + 1..]) {
        return None;
    }
    let keywords = &keywords[..=end];

    // A `CASE` within, in a condition or a branch, is no literal of ours to read
    if keywords.iter().any(|&at| is(tokens[at].2, &["case"])) {
        return None;
    }
    let results = (keywords.windows(2))
        .filter(|pair| is(tokens[pair[0]].2, &["then", "else"]))
        .map(|pair| match &tokens[pair[0] + 1..pair[1]] {
            [(_, kind, literal)] => (*kind, *literal),
            _ => (Kind::Symbol, ""),
        })
        .collect();
    let otherwise = keywords.iter().any(|&at| is(tokens[at].2, &["else"]));
    otherwise.then_some(results)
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
    let range = list(&branch)?;
    let (call, windowed) = call(&branch[range.clone()])?;
    let single = !windowed
        && collapses(&inner)
        && collapses(&branch)
        && scalar_projection(&branch, verb(&branch)?.0, range.end, aggregates);
    Some((call, single))
}

/// One source of a `FROM` clause: a table, or the rows of a subquery or a function.
#[derive(Debug, Clone)]
struct Source {
    /// Unquoted and without its schema; `None` for the rows of a subquery or a function.
    table: Option<String>,
    /// The schema the table is qualified by, if it is.
    schema: Option<String>,
    /// `None` too for an alias that is the table's own name.
    alias: Option<String>,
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
fn sources(from: &[Leveled], engine: Engine) -> Option<Vec<Source>> {
    joined_sources(from, engine, 0)
}

fn joined_sources(from: &[Leveled], engine: Engine, nesting: usize) -> Option<Vec<Source>> {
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
            let renamed = alias.is_some()
                && (matches!(rest, [(_, _, a), _, (_, _, "("), ..] if is(a, &["as"]))
                    || matches!(rest, [_, (_, _, "("), ..]));
            let table = table.filter(|_| !renamed);
            let own = |alias: &String| (table.as_ref()).is_some_and(|table| table.eq_ignore_ascii_case(alias));
            sources.push(Source {
                alias: alias.filter(|alias| !own(alias)),
                table,
                schema,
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

fn unquoted(name: &str) -> String {
    name.trim_matches(['"', '`', '[', ']']).to_string()
}
