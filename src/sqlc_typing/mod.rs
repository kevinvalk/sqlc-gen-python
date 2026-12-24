//! What we know about a query beyond the fields in the sqlc request.

mod inference;
mod mysql;
mod sqlc_fixes;
mod tokens;

pub use mysql::is_set;
pub(crate) use mysql::is_set_column;
pub(crate) use sqlc_fixes::bindings;
pub(crate) use sqlc_fixes::parameters::parameters;
pub(crate) use sqlc_fixes::types::{allows_type_override, expression_problem, unmapped_hint};

use std::borrow::Cow;

use crate::engine::Engine;
use crate::plugin;

fn source<'a>(catalog: &'a plugin::Catalog, column: &plugin::Column) -> Option<&'a plugin::Column> {
    let table = column.table.as_ref()?;
    catalog
        .table(&table.schema, &table.name)?
        .columns
        .iter()
        .find(|c| c.name == column.original_name)
}

#[derive(Default)]
pub struct QueryResult {
    pub columns: Vec<Column>,
    pub single_row: bool,
    pub read_only: bool,
}

/// What the SQL adds to a reported column. The default accepts sqlc's type and nullability.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Column {
    pub may_be_null: bool,
    required_elements: bool,
    pub(crate) table_present: bool,
    problem: Option<(&'static str, &'static str)>,
    operand_typed: bool,
    count: bool,
    integer: bool,
    function: Option<String>,
}

impl Column {
    fn nullable(may_be_null: bool) -> Self {
        Self {
            may_be_null,
            ..Self::default()
        }
    }

    pub(crate) fn nullable_elements(&self, engine: Engine, dimensions: usize) -> bool {
        // A proof about inputs of array_agg applies to its immediate elements. An input array can itself contain NULL.
        engine == Engine::PostgreSql && dimensions > 0 && (dimensions > 1 || !self.required_elements)
    }

    pub(crate) fn apply<'a>(&self, engine: Engine, reported: &'a plugin::Column) -> Cow<'a, plugin::Column> {
        // sqlc can guess the overload of a function and calls both literals and decimal arithmetic `int`.
        // We know the type of COUNT and of an integer literal we found in every branch.
        let name = if self.count && reported.is_func_call {
            Some(count_type(engine))
        } else if self.integer && reported.data_type() == "int" {
            Some(match engine {
                Engine::PostgreSql => "pg_catalog.int4",
                Engine::MySql | Engine::Sqlite => "integer",
            })
        } else {
            None
        };
        let mut column = Cow::Borrowed(reported);
        if let Some(name) = name {
            let column = column.to_mut();
            column.r#type = Some(plugin::Identifier {
                name: name.into(),
                ..Default::default()
            });
            column.is_func_call &= !self.count;
        }
        if self.may_be_null && reported.not_null {
            column.to_mut().not_null = false;
        }
        column
    }
}

/// We use the spelling sqlc gives a declared type, as it can also say `bigint` for a guess.
fn count_type(engine: Engine) -> &'static str {
    match engine {
        Engine::PostgreSql => "pg_catalog.int8",
        Engine::MySql => "bigint",
        Engine::Sqlite => "integer",
    }
}
