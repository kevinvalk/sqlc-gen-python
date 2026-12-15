use anyhow::{Context, Result};

use super::models::{Field, Model};
use super::names::{self, Binding, Repeats};
use super::queries::{RowField, Shape};
use super::resolver::Resolver;
use crate::plugin;
use crate::problem::Problem;

#[cfg(test)]
#[path = "results_spec.rs"]
mod spec;

/// The fields of a result, and its columns as the database returns them, every embed expanded.
pub(super) fn shape(
    query: &plugin::Query,
    resolver: &Resolver,
    models: &[Model],
    result: &crate::sqlc_typing::QueryResult,
    class: &str,
) -> Result<(Shape, Vec<Field>)> {
    let embeds: Vec<Option<&Model>> = (query.columns.iter())
        .map(|column| {
            let Some(table) = column.embed_table.as_ref().filter(|t| !t.name.is_empty()) else {
                return Ok(None);
            };
            (models.iter().find(|model| table.is(&model.table, resolver.catalog)))
                .map(Some)
                .with_context(|| format!("sqlc.embed({}) names no table", table.name))
        })
        .collect::<Result<_>>()?;
    let spellings: Vec<&str> = (query.columns.iter().zip(&embeds))
        .map(|(column, embed)| embed.map_or(resolver.spelling(&column.name), |model| model.name.as_str()))
        .collect();

    let mut fields = Vec::new();
    let mut flat = Vec::new();
    let names = names::names(&spellings, Repeats::Numbered, Binding::Field, resolver.config.records)?;
    for ((name, embed), (reported, facts)) in names
        .into_iter()
        .zip(embeds)
        .zip(query.columns.iter().zip(&result.columns))
    {
        let start = flat.len();
        match embed {
            Some(model) => {
                // sqlc reports every embed nullable, as its table may be missing unless the statement proves each row
                // has a row of it.
                let table = reported.embed_table.as_ref().map_or("", |t| t.name.as_str());
                let is_outer = !facts.table_present;
                let missing = match is_outer {
                    false => None,
                    true => Some(
                        (model.fields.iter().position(|field| !field.ty.optional)).ok_or_else(|| {
                            Problem::new(
                                format!(
                                    "sqlc.embed({table}) of a table that may be missing, as \
                                     after an outer join, of whose columns none is NOT NULL to \
                                     tell a missing row by"
                                ),
                                "select its columns instead",
                            )
                        })?,
                    ),
                };
                flat.extend(model.fields.iter().cloned().map(|mut field| {
                    field.ty.optional |= is_outer;
                    field
                }));
                fields.push(RowField::Embed {
                    missing: missing.map(|index| start + index),
                    name,
                    model: model.name.clone(),
                    columns: start..flat.len(),
                });
            }
            None => {
                flat.push(resolver.field(name, reported, facts)?);
                fields.push(RowField::Column(start));
            }
        }
    }

    // sqlc-gen-go reuses a model for a list of exactly its columns, in order, of the same names, types and
    // nullability. A model omits the columns with problems, so we count the columns of the table itself.
    let catalog = resolver.catalog;
    let is_model = |model: &&Model| {
        let table = &model.table;
        model.fields.len() == fields.len()
            && query
                .columns
                .iter()
                .all(|c| c.table.as_ref().is_some_and(|t| t.is(table, catalog)))
            && catalog
                .table(&table.schema, &table.name)
                .is_some_and(|t| t.columns.len() == fields.len())
            && (model.fields.iter().zip(&fields)).all(|(field, column)| match column {
                RowField::Column(index) => field.name == flat[*index].name && field.ty == flat[*index].ty,
                RowField::Embed { .. } => false,
            })
    };
    let shape = match fields.as_slice() {
        [RowField::Column(index)] => Shape::Scalar(flat[*index].ty.clone()),
        _ if let Some(model) = models.iter().find(is_model) => Shape::Model(model.name.clone()),
        _ => Shape::Row(format!("{class}Row"), fields),
    };
    Ok((shape, flat))
}
