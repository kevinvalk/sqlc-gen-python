use std::collections::HashMap;

use anyhow::{Result, bail};

use super::models::{Field, FieldType};
use super::names::{self, Binding, Repeats};
use super::resolver::Resolver;
use crate::engine::{Bind, Sql, Statement};
use crate::plugin;
use crate::problem::Problem;
use crate::sqlc_typing::{self, Parameter};

#[cfg(test)]
#[path = "params_spec.rs"]
mod spec;

/// We keep one Python argument per chosen name and record which argument binds each SQL placeholder.
pub(super) fn resolve(query: &plugin::Query, resolver: &Resolver, statement: &Statement) -> Result<(Vec<Field>, Sql)> {
    let parameters = sqlc_typing::parameters(statement, resolver.catalog, query)?;
    let mut spellings = Vec::new();
    let mut seen: HashMap<String, &plugin::Column> = HashMap::new();
    for parameter in &parameters {
        if parameter.argument < spellings.len() {
            continue;
        }
        let column = &parameter.column;
        // On PostgreSQL sqlc lowercases `sqlc.narg(userId)` but not `@userId`, which makes two parameters of the one
        let is_same_name = |other: &&Parameter| {
            let other = &other.column;
            other.is_named_param && other.name != column.name && other.name.eq_ignore_ascii_case(&column.name)
        };
        if column.is_named_param
            && let Some(other) = parameters.iter().find(is_same_name)
        {
            bail!(Problem::new(
                format!(
                    "parameters \"{}\" and \"{}\" differ only in case",
                    column.name, other.column.name
                ),
                format!(
                    "spell both one way, in quotes where sqlc.arg or sqlc.narg names it, as sqlc.arg('{}')",
                    column.name
                ),
            ));
        }
        let spelling = resolver.spelling(&column.name);
        spellings.push(spelling);
        if column.name.is_empty() {
            continue;
        }
        let name = names::snake_case(spelling);
        if let Some(first) = seen.insert(name.clone(), column)
            && (first.is_named_param || column.is_named_param)
        {
            bail!(Problem::new(
                format!(
                    "parameters \"{}\" and \"{}\" both become the Python name \"{name}\"",
                    first.name, column.name
                ),
                "rename one",
            ));
        }
    }

    let names = names::names(
        &spellings,
        Repeats::Numbered,
        Binding::Parameter {
            asynchronous: resolver.config.asynchronous,
        },
        resolver.config.records,
    )?;
    let mut fields: Vec<Field> = Vec::with_capacity(names.len());
    let mut binds = Vec::with_capacity(parameters.len());
    for parameter in &parameters {
        let column = &parameter.column;
        let argument = parameter.argument;
        let name = &names[argument];
        binds.push(Bind {
            number: parameter.number,
            argument,
            name,
            slice: column.is_sqlc_slice.then_some(column.name.as_str()),
        });
        let what = format!(
            "parameter {} (\"{name}\")",
            resolver.engine.placeholder(parameter.number)
        );
        if column.is_sqlc_slice && !resolver.engine.has_slices() {
            bail!(Problem::new(
                "sqlc.slice is MySQL/SQLite only",
                format!("on PostgreSQL use = ANY(@{name}::type[])")
            ))
        }

        let mut ty = resolver.field_type(column, Some(name), &what, &sqlc_typing::Column::default())?;
        if column.is_sqlc_slice {
            // A slice is a list and never NULL, as we bind each of its items. No engine with slices has arrays, so it
            // is never a list of lists.
            ty.array_dims = 1;
            ty.optional = false;
        }

        // Every use must take one type, and one use that admits NULL makes the parameter optional, as sqlc reports each
        // use's own column. We compare the annotations, as an override naming `str` is the `str` of the type map.
        if let Some(first) = fields.get_mut(argument) {
            let annotation = |ty: &FieldType| {
                (FieldType {
                    optional: false,
                    ..ty.clone()
                })
                .describe(crate::python::Scope::Queries)
            };
            let (before, now) = (annotation(&first.ty), annotation(&ty));
            if before != now {
                bail!(Problem::new(
                    format!("{what} is used as {before} and as {now}"),
                    "cast each use to one type"
                ));
            }
            if first.ty.element.converters() != ty.element.converters() {
                bail!(Problem::new(
                    format!("{what} has different conversions at its uses"),
                    "give each use its own parameter"
                ));
            }
            first.ty.optional |= ty.optional;
            continue;
        }
        fields.push(Field {
            name: name.clone(),
            comment: String::new(),
            ty,
        });
    }
    Ok((fields, statement.sql(&binds)?))
}
