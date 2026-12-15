use std::collections::BTreeMap;

use ruff_python_ast as ast;

use super::{Attribute, documentation, record};
use crate::api::models::Field;
use crate::api::queries::{Command, Module, Query, RowField, Takes};
use crate::config::{Config, Records};
use crate::python::Type;
use crate::python::vocabulary::{
    ASYNC_GENERATOR, ASYNC_ITERATOR, CONNECTION, CONTEXTLIB, DICT, FINAL, FROM_ROW, GENERATOR, ITERABLE, ITERATOR,
    MODELS, PARAMS, PYDANTIC, ROW, ROW_COLUMNS, ROWS, STR, Symbol, TUPLE,
};
use crate::python::{
    Expression, Function, Scope, ann_assign, dict, ellipsis, int, name, none, parameter, stmts, string, tuple,
    unless_none,
};

/// For each query its statement, its class if it has one, and its function.
pub fn module(module: &Module, config: &Config) -> Vec<ast::Stmt> {
    let queries = (module.queries.iter()).flat_map(|query| {
        let parameters = (query.takes.class()).map(|class| params_class(class, &query.params, config.records));
        let row = query
            .row()
            .map(|(class, fields)| row_class(class, fields, &query.columns, config.records));
        // `Final` keeps the statement a literal, which psycopg's `execute` asks for (`LiteralString`)
        let statement = ann_assign(&query.constant, FINAL, config.backend.statement(query));
        let functions = functions(query, config);
        std::iter::once(statement).chain(parameters).chain(row).chain(functions)
    });
    // A row type can occur in several queries and in both the registration and the read.
    let rows: BTreeMap<_, _> = (module.queries.iter())
        .flat_map(|query| &query.columns)
        .filter_map(|column| match &column.ty.element {
            Type::Record { composite, .. } => Some((&composite.name, &composite.columns)),
            _ => None,
        })
        .collect();
    let columns = (!rows.is_empty()).then(|| {
        let names = TUPLE.index_each(vec![STR.into(), ellipsis()]);
        let annotation = FINAL.index(DICT.index_each(vec![STR.into(), names]));
        let items = rows
            .into_iter()
            .map(|(name, columns)| {
                (
                    string(name),
                    tuple(columns.iter().map(|column| string(column)).collect()),
                )
            })
            .collect();
        ann_assign(ROW_COLUMNS, annotation, dict(items))
    });
    columns.into_iter().chain(queries).collect()
}

/// `<Query>Row`, where an embed takes its model's columns.
fn row_class(class: &str, fields: &[RowField], flat: &[Field], records: Records) -> ast::Stmt {
    let attributes: Vec<Attribute> = (fields.iter())
        .map(|field| match field {
            RowField::Column(index) => Attribute::column(&flat[*index], *index, Scope::Queries),
            RowField::Embed {
                name,
                model,
                columns,
                missing,
            } => {
                let model = MODELS.attr(model);
                let columns = ROW.slice(int(columns.start), int(columns.end));
                let read = model.clone().attr(FROM_ROW).call([columns]);
                let (annotation, read) = match missing {
                    None => (model, read),
                    // Its first NOT NULL column is only NULL when an outer join left the table without a row
                    Some(column) => (model.or_none(), unless_none(ROW.index(int(*column)), read)),
                };
                Attribute {
                    name: name.clone(),
                    annotation,
                    comment: String::new(),
                    read: Some(read),
                    default: None,
                }
            }
        })
        .collect();
    record(class, "", &attributes, records)
}

/// `<Query>Params`: one row of a `:copyfrom` or a batch, or the one record of a query's parameters.
///
/// pydantic would turn a JSON document's `True` or `1` into the `float` of its annotation, so it hands one to the
/// encoder as it is.
fn params_class(class: &str, parameters: &[Field], records: Records) -> ast::Stmt {
    let attributes: Vec<Attribute> = (parameters.iter())
        .map(|parameter| Attribute {
            name: parameter.name.clone(),
            annotation: match (records, &parameter.ty.element) {
                (Records::Pydantic, Type::Json(_)) => PYDANTIC
                    .attr("SkipValidation")
                    .index(parameter.ty.parameter_annotation()),
                _ => parameter.ty.parameter_annotation(),
            },
            comment: String::new(),
            read: None,
            default: optional(parameter),
        })
        .collect();
    record(class, "", &attributes, records)
}

/// A nullable parameter may be left out, as `None`: it is how a query says a filter has no constraint
/// (`sqlc.narg(ids) IS NULL OR ...`) or a partial update leaves a column as it is (`coalesce(sqlc.narg(name), name)`),
/// so a caller passes only what it has, `**` a dict of it included.
fn optional(parameter: &Field) -> Option<ast::Expr> {
    parameter.ty.optional.then(none)
}

/// The query's function, and its stream if it has one. Each takes the connection, then each parameter keyword-only, or
/// all of them as one record, or the rows it runs for.
fn functions(query: &Query, config: &Config) -> Vec<ast::Stmt> {
    let (backend, asynchronous) = (config.backend, config.asynchronous);
    let (positional, keyword_only) = match &query.takes {
        Takes::Record(class) => (Some(parameter(PARAMS, name(class))), vec![]),
        Takes::Rows(class) => (Some(parameter(ROWS, ITERABLE.index(name(class)))), vec![]),
        Takes::Keywords => {
            let keywords = (query.params.iter())
                .map(|query_parameter| ast::ParameterWithDefault {
                    default: optional(query_parameter).map(Box::new),
                    ..parameter(&query_parameter.name, query_parameter.ty.parameter_annotation())
                })
                .collect();
            (None, keywords)
        }
    };
    let connection = parameter(CONNECTION, backend.connection(asynchronous));
    let function = Function {
        parameters: std::iter::once(connection).chain(positional).collect(),
        keyword_only,
        body: stmts![documentation(&query.comment), backend.body(query, asynchronous)],
        is_async: asynchronous,
        ..Function::new(&query.function, backend.returns(query, asynchronous))
    };

    // A context manager, so the cursor closes when the caller is done with the rows, read or not
    let stream = match (&query.stream, &query.command) {
        (Some(stream), Command::Many(shape)) => Some((stream, shape)),
        _ => None,
    };
    let stream = stream.map(|(stream, shape)| {
        // The generator spelt out in full, as `contextlib` asks for one and one type argument needs Python 3.13
        let rows = |iterator: Symbol| iterator.index(shape.annotation(false));
        let (decorator, returns) = match asynchronous {
            true => (
                "asynccontextmanager",
                ASYNC_GENERATOR.index_each(vec![rows(ASYNC_ITERATOR), none()]),
            ),
            false => (
                "contextmanager",
                GENERATOR.index_each(vec![rows(ITERATOR), none(), none()]),
            ),
        };
        Function {
            name: stream.clone(),
            decorators: vec![CONTEXTLIB.attr(decorator)],
            returns,
            body: stmts![
                documentation(&query.comment),
                backend.stream(query, (stream, shape), asynchronous)
            ],
            parameters: function.parameters.clone(),
            vararg: None,
            keyword_only: function.keyword_only.clone(),
            is_async: asynchronous,
        }
        .into()
    });
    std::iter::once(function.into()).chain(stream).collect()
}
