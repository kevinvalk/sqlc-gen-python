//! We read the SQL only for result metadata that sqlc omits or misreports.

mod select;

#[cfg(test)]
mod spec;

use anyhow::{Result, bail};

use super::tokens::is;
use super::{Column, QueryResult};
use crate::engine::{Engine, Token};
use crate::plugin;
use crate::problem::Problem;

pub(super) fn refine(
    result: &mut QueryResult,
    engine: Engine,
    query: &plugin::Query,
    catalog: &plugin::Catalog,
) -> Result<()> {
    let tokens = engine.tokens(&query.text);
    result.read_only = reads(&tokens);
    result.single_row = matches!(query.cmd.as_str(), ":one" | ":batchone") && select::single_row(engine, &tokens);
    // sqlc reports an embed as one column, where the statement lists each column of its table
    let embed_widths = query.columns.iter().map(|column| {
        let table = column.embed_table.as_ref().filter(|t| !t.name.is_empty())?;
        Some(catalog.table(&table.schema, &table.name).map_or(0, |t| t.columns.len()))
    });
    let columns = embed_widths.clone().map(|width| width.unwrap_or(1)).sum();
    // sqlc embeds the table its argument names, but lists the columns of what that name is in the statement: a CTE or
    // an alias of another table (`FROM overview AS invoice`). Every column after it then holds another's value. An
    // embed of a table the catalog lacks is its own error, later.
    let embeds: Vec<_> = query
        .columns
        .iter()
        .filter_map(|column| column.embed_table.as_ref())
        .collect();
    if !embeds.is_empty()
        && embeds
            .iter()
            .all(|table| catalog.table(&table.schema, &table.name).is_some())
        && select::listed(&tokens, engine).is_some_and(|listed| listed != columns)
    {
        bail!(Problem::new(
            "embeds a table whose name the statement gives to another table or a CTE, so sqlc lists the columns of \
             the one and reads them as the other's",
            "give the other an alias of its own, as \"FROM overview AS o\""
        ));
    }

    let Some(items) = select::result_items(&tokens, engine, columns, catalog) else {
        // IMPORTANT: Nothing tells which column sqlc typed by one operand then, and sqlc reports a cast one no
        // differently, so we cannot take its type for any of them.
        if holds_operand_typed(&tokens, &query.text) {
            bail!(Problem::new(
                "has a result list we could not read, so its coalesce, nullif or CASE, which sqlc types by one \
                 operand whatever the others are, may be any of its columns",
                "if a column is named as a keyword, as \"offset\", quote it"
            ));
        }

        if select::is_set_operation(&tokens) {
            bail!(Problem::new(
                "has a set-operation result list we could not read",
                "select and cast each column explicitly in every branch"
            ));
        }

        for column in &mut result.columns {
            column.may_be_null = true;
        }
        return Ok(());
    };

    let present = if query.columns.iter().any(|column| column.embed_table.is_some()) {
        select::present_tables(&tokens, engine)
    } else {
        Vec::new()
    };
    let mut at = 0;
    for ((facts, column), embed) in result.columns.iter_mut().zip(&query.columns).zip(embed_widths) {
        if let Some(width) = embed {
            at += width;
            facts.table_present = column
                .embed_table
                .as_ref()
                .is_some_and(|table| present.iter().any(|name| name.eq_ignore_ascii_case(&table.name)));
            continue;
        }
        let item = &items[at];
        at += 1;
        let count = item.count && column.is_func_call;
        // sqlc calls both a literal and decimal arithmetic `int`. We can verify a literal in every branch.
        let type_name = if count {
            Some(count_type(engine))
        } else if item.integer && column.data_type() == "int" {
            Some(match engine {
                Engine::PostgreSql => "pg_catalog.int4",
                Engine::MySql | Engine::Sqlite => "integer",
            })
        } else {
            None
        };
        *facts = Column {
            type_name,
            verified_call: count,
            function: item.function.clone(),
            problem: item.problem,
            required_elements: item.required_elements,
            may_be_null: item.nullable,
            operand_typed: item.operand_typed,
            ..Column::default()
        };
    }
    Ok(())
}

/// Whether `text` only reads: a `SELECT`, `VALUES` or `TABLE`, or a `WITH` of no statement that writes. A
/// `FOR UPDATE` or `FOR NO KEY UPDATE` only locks what it reads.
fn reads(tokens: &[Token]) -> bool {
    let Some(first) = tokens.iter().position(|token| token.text != "(") else {
        return false;
    };
    let words: Vec<&str> = tokens[first..].iter().map(|token| token.text.as_str()).collect();
    if is(words[0], &["select", "values", "table"]) {
        return true;
    }
    is(words[0], &["with"])
        && !words.windows(2).any(|pair| {
            (is(pair[1], &["insert", "update", "delete", "merge"]) && !is(pair[0], &["for", "key"]))
                || (is(pair[0], &["replace"]) && is(pair[1], &["into"]))
        })
}

/// The type of `count(...)`, spelled as sqlc spells a type it read instead of guessed.
fn count_type(engine: Engine) -> &'static str {
    match engine {
        Engine::PostgreSql => "pg_catalog.int8",
        Engine::Sqlite => "integer",
        Engine::MySql => "bigint",
    }
}

fn holds_operand_typed(tokens: &[Token], text: &str) -> bool {
    let is_typed = |word: &str| is(word, &["coalesce", "nullif", "case"]);
    match tokens.is_empty() {
        // MySQL's executable comments leave us without tokens, and what they hold runs, so we look in the text
        true => (text.split(|c: char| !c.is_alphanumeric() && c != '_')).any(is_typed),
        false => tokens.iter().any(|token| is_typed(&token.text)),
    }
}
