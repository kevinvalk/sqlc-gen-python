//! We read the SQL only for result metadata that sqlc omits or misreports.

mod select;

#[cfg(test)]
mod spec;

use anyhow::{Result, bail};

use super::tokens::is;
use super::{Column, QueryResult};
use crate::engine::{Statement, Token};
use crate::plugin;
use crate::problem::Problem;

impl QueryResult {
    pub fn read(statement: &Statement, query: &plugin::Query, catalog: &plugin::Catalog) -> Result<Self> {
        if !matches!(query.cmd.as_str(), ":one" | ":many" | ":batchone" | ":batchmany") {
            return Ok(Self::default());
        }
        let tokens = statement.tokens();
        // sqlc reports an embed as one column but expands it in the SQL.
        let mut width = query.columns.len();
        let mut embeds = Vec::new();
        for (index, column) in query.columns.iter().enumerate() {
            if let Some(table) = column.embed_table.as_ref().filter(|t| !t.name.is_empty()) {
                let fields = catalog.table(&table.schema, &table.name).map_or(0, |t| t.columns.len());
                width = width - 1 + fields;
                embeds.push((index, table, fields));
            }
        }
        let mut projection = select::Projection::read(tokens, statement.engine, catalog, width);
        let mut result = Self {
            read_only: reads(tokens),
            single_row: matches!(query.cmd.as_str(), ":one" | ":batchone") && projection.single_row,
            ..Self::default()
        };
        // sqlc embeds the table its argument names, but lists the columns of what that name is in the statement: a CTE or
        // an alias of another table (`FROM overview AS invoice`). Each field then reads another column's value. An embed of
        // a table the catalog lacks is its own error, later.
        let renamed = embeds.iter().any(|(_, table, _)| {
            catalog.table(&table.schema, &table.name).is_some() && projection.renames(&table.name)
        });
        if renamed {
            bail!(Problem::new(
                "embeds a table whose name the statement gives to another table, a subquery or a CTE, or in a statement \
                 whose sources we could not read, so sqlc may list the columns of the one and read them as the other's",
                "give the other an alias of its own, as \"FROM overview AS o\""
            ));
        }

        let Some(mut items) = projection.items.take() else {
            // IMPORTANT: Nothing tells which column sqlc typed by one operand then, and sqlc reports a cast one no
            // differently, so we cannot take its type for any of them.
            if holds_operand_typed(tokens, &query.text) {
                bail!(Problem::new(
                    "has a result list we could not read, so its coalesce, nullif or CASE, which sqlc types by one \
                     operand whatever the others are, may be any of its columns",
                    "if a column is named as a keyword, as \"offset\", quote it"
                ));
            }

            if projection.set_operation {
                bail!(Problem::new(
                    "has a set-operation result list we could not read",
                    "select and cast each column explicitly in every branch"
                ));
            }

            result.columns = vec![Column::nullable(true); query.columns.len()];
            return Ok(result);
        };

        // As we fold each embed back into one column, the next index is already in sqlc's order.
        for (at, table, fields) in embeds {
            let table_present = projection
                .present_tables()
                .any(|name| name.eq_ignore_ascii_case(&table.name));
            items.splice(
                at..at + fields,
                [Column {
                    table_present,
                    ..Column::default()
                }],
            );
        }
        result.columns = items;
        Ok(result)
    }
}

/// Whether `text` only reads: a `SELECT`, `VALUES` or `TABLE`, or a `WITH` of no statement that writes. A
/// `FOR UPDATE` or `FOR NO KEY UPDATE` only locks what it reads.
fn reads(tokens: &[Token]) -> bool {
    let Some(first) = tokens.iter().position(|token| token.text != "(") else {
        return false;
    };
    match tokens[first].text.as_str() {
        "select" | "values" | "table" => true,
        "with" => !tokens[first..].array_windows().any(|[left, right]| {
            (is(&right.text, &["insert", "update", "delete", "merge"]) && !is(&left.text, &["for", "key"]))
                || (left.text == "replace" && right.text == "into")
        }),
        _ => false,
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
