#[cfg(test)]
#[path = "parameters_spec.rs"]
mod spec;

use std::borrow::Cow;
use std::collections::HashMap;

use anyhow::{Result, bail};

use super::operands::{self, between};
use super::types;
use crate::engine::{Kind, Statement};
use crate::plugin;
use crate::problem::Problem;
use crate::python::Type;
use crate::sqlc_typing::tokens::{Leveled, case_values, is, is_name_at, leveled};

fn check_parameters(statement: &Statement, catalog: &plugin::Catalog, parameters: &[Parameter]) -> Result<()> {
    let tokens = leveled(&statement.code);
    check_case_parameters(statement, &tokens, parameters)?;
    operands::check(statement, catalog, parameters)
}

/// sqlc types each parameter of a `CASE` by the column the `CASE` is given to or compared with, or else by its cast,
/// as `text` in `SET value = CASE $1 WHEN true ...` and in `CASE WHEN NOT $1 ... END::text`. That is right for what a
/// branch gives, and a comparison in a condition types its parameter by the other operand, but not for what the `CASE`
/// compares or tests: its operand, a value a `WHEN` compares with it, and a condition or what `NOT`, `AND`, `OR` or
/// `IS TRUE` make one of, a `bool`. PostgreSQL types that operand `text` whatever the `WHEN` values are
/// (`transformCaseExpr`), so this one does not prepare, MySQL finds `'true'` equal to `false`, and SQLite finds no text
/// equal to `true`. Where the `CASE` has neither, sqlc's guess is left to the error that asks for a cast.
fn check_case_parameters(statement: &Statement, leveled: &[Leveled], parameters: &[Parameter]) -> Result<()> {
    let engine = statement.engine;
    let text = |at: usize| leveled.get(at).map_or("", |&(_, _, text)| text);
    for &(at, number) in &statement.placeholders {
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
        let truth = end + 1 + usize::from(is(text(end + 1), &["not"]));
        let before = start.checked_sub(1).map_or("", text);
        let is_tested = (is(before, &["case", "when", "not", "or"])
            || (is(before, &["and"]) && between(&leveled[..start]).is_none()))
            && (is(text(end), &["when", "then", "and", "or"])
                || (is(text(end), &["is"]) && is(text(truth), &["true", "false", "unknown"])));

        // A tested parameter of a bool type, or a compared operand of a str type that each `WHEN` compares with a
        // string, is right: PostgreSQL types the operand `text`, and every engine compares two strings as strings
        let right = |column: &plugin::Column| match case.map(|case| (is(text(case + 1), &["when"]), case)) {
            Some((true, _)) => matches!(engine.scalar_type(column), Some(Type::BOOL | Type::BOOL_FROM_INT)),
            Some((false, case)) if opener == Some(case) => {
                engine.scalar_type(column) == Some(Type::STR)
                    && case_values(leveled, case, &["when"])
                        .iter()
                        .all(|value| matches!(value, [(_, Kind::String, _)]))
            }
            _ => false,
        };
        if case.is_some()
            && is_tested
            && let Some(column) = bound_column(parameters, number)
            && !types::is_guess(engine, column, true)
            && !right(column)
        {
            let reason = format!(
                "given the type of its CASE, {}, but the CASE compares or tests it",
                engine.type_name(&column.data_type())
            );
            bail!(types::uncast(statement, column, number, &reason, "<type>"));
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

/// One bind in sqlc's request. Only an explicit name can make two placeholders share a Python argument.
#[derive(Debug)]
pub(crate) struct Parameter<'a> {
    pub number: i32,
    pub argument: usize,
    pub column: Cow<'a, plugin::Column>,
}

pub(super) fn bound_column<'a>(parameters: &'a [Parameter], number: i32) -> Option<&'a plugin::Column> {
    (parameters.iter())
        .find(|parameter| parameter.number == number)
        .map(|parameter| &*parameter.column)
}

pub(crate) fn parameters<'a>(
    statement: &Statement,
    catalog: &plugin::Catalog,
    query: &'a plugin::Query,
) -> Result<Vec<Parameter<'a>>> {
    let is_guess = |column: &plugin::Column| types::is_guess(statement.engine, column, true);
    let mut named = HashMap::new();
    let mut parameters: Vec<Parameter> = Vec::with_capacity(query.params.len());
    let mut next = 0;
    let mut reported = 0;
    for parameter in &query.params {
        let column = parameter.column.as_ref();
        let is_operand = column.is_some_and(|c| !c.original_name.is_empty());
        let (number, mut argument) = match parameters.last() {
            // sqlc reports a placeholder again for each table with the column of its BETWEEN, and for each argument
            // it is in a call.
            Some(last) if parameter.number == reported && !is_operand => (last.number, last.argument),
            // sqlc numbers every item of an IN list as the first, or 0 where that is no placeholder. As our numbers
            // only go up, a placeholder sqlc dropped can never take the next one's value: we end up one short.
            last => (parameter.number.max(last.map_or(0, |last| last.number) + 1), next),
        };
        reported = parameter.number;

        if let Some(column) = column.filter(|c| c.is_named_param && !c.name.is_empty()) {
            let (index, typed) = named.entry(&column.name).or_insert((argument, column));
            if typed.is_sqlc_slice != column.is_sqlc_slice {
                bail!(Problem::new(
                    format!(
                        "parameter \"{}\" is used as both a scalar and a sqlc.slice",
                        column.name
                    ),
                    "give the scalar and slice different names"
                ));
            }
            argument = *index;
            if is_guess(typed) {
                *typed = column;
            }
        }
        next = next.max(argument + 1);
        parameters.push(Parameter {
            number,
            argument,
            column: column.map(Cow::Borrowed).unwrap_or_default(),
        });
    }
    check_parameters(statement, catalog, &parameters)?;

    // With bare `?` MySQL and SQLite report each use separately. In `sqlc.narg(x) IS NULL OR col = sqlc.narg(x)`
    // we take the type from the comparison but keep each use's nullability.
    for parameter in &mut parameters {
        let column = &parameter.column;
        if column.is_named_param
            && let Some(&(_, typed)) = named.get(&column.name)
            && is_guess(column)
            && !is_guess(typed)
        {
            parameter.column = Cow::Owned(plugin::Column {
                not_null: column.not_null,
                ..typed.clone()
            });
        }
    }
    Ok(parameters)
}
