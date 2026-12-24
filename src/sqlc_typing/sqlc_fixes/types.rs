#[cfg(test)]
#[path = "types_spec.rs"]
mod spec;

use crate::engine::{Engine, Statement};
use crate::plugin;
use crate::problem::Problem;
use crate::sqlc_typing::Column;

/// Whether `column` is a parameter without a column behind it (of a `LIMIT`, an `OFFSET` or a function), which sqlc
/// types as `integer` itself on every engine.
fn is_typed_by_sqlc(column: &plugin::Column, parameter: bool) -> bool {
    parameter && column.table.is_none() && column.data_type() == "integer"
}

/// We cannot tell a bare `integer` from the first overload of a function like `age(xid)` in a CTE, except for a
/// parameter sqlc types itself.
pub(super) fn is_guess(engine: Engine, column: &plugin::Column, parameter: bool) -> bool {
    let data_type = column.data_type();
    match engine {
        Engine::PostgreSql => {
            postgres_guess(&data_type) || (data_type == "integer" && !is_typed_by_sqlc(column, parameter))
        }
        Engine::Sqlite | Engine::MySql => ["", "any"].contains(&data_type.as_str()),
    }
}

pub(crate) fn expression_problem(
    engine: Engine,
    column: &plugin::Column,
    facts: &Column,
    field_name: &str,
) -> Option<Problem> {
    if let Some((reason, remedy)) = facts.problem {
        return Some(Problem::new(format!("column \"{field_name}\" {reason}"), remedy));
    }
    let name = if column.name.is_empty() {
        field_name
    } else {
        &column.name
    };
    if facts.operand_typed {
        let cast = cast_hint(engine, None, "<type>");
        Some(Problem::new(
            format!(
                "column \"{name}\" is a coalesce, a nullif or a CASE, which sqlc types by one operand whatever the \
                 others are"
            ),
            format!("add a cast, as {cast}{}", analysis(engine)),
        ))
    } else if is_untyped_expression(engine, column) {
        Some(Problem::new(
            format!("column \"{name}\" is an expression sqlc typed by its form, not its operands"),
            format!("add a cast, as {}", engine.cast("<expr>", "<type>")),
        ))
    } else {
        None
    }
}

/// A type override can name a declared type. sqlc also writes type names for guesses and for a synthetic LIMIT
/// parameter.
pub(crate) fn allows_type_override(
    engine: Engine,
    catalog: &plugin::Catalog,
    column: &plugin::Column,
    facts: &Column,
    parameter: Option<&str>,
    what: &str,
) -> Result<bool, Problem> {
    if column.is_func_call {
        let result = match &facts.function {
            Some(function) => format!("the result of {function}()"),
            None => "a function's result".into(),
        };
        Err(Problem::new(
            format!(
                "{what} is {result}, which sqlc types by the function's first overload whatever its arguments \
                 (sum() of a numeric column as bigint)"
            ),
            format!("add a cast, as {}", cast_hint(engine, parameter, "<type>")),
        ))
    } else if is_guess(engine, column, parameter.is_some()) {
        // Where the catalog's own column is a guess too, it is a view's, as a table's has its declared type, and the
        // database analyzer types a table's column by a name (`integer`) that only looks like a guess. pg_dump writes a
        // view without each cast to the type its expression already has (`sum(amount)::numeric`), which is exactly the
        // cast sqlc needs, so a schema dumped from the database loses it.
        let name = match column.original_name.as_str() {
            "" => &column.name,
            original => original,
        };
        let is_view_guess = (column.table.as_ref())
            .and_then(|table| catalog.table(&table.schema, &table.name))
            .and_then(|table| table.columns.iter().find(|own| own.name == *name))
            .is_some_and(|own| is_guess(engine, own, false));
        let dumped = match (engine, parameter, is_view_guess) {
            (Engine::PostgreSql, None, true) => {
                "; if your schema is a pg_dump, which drops a cast to the type an expression already has, \
                 point schema at the SQL that creates the view"
            }
            _ => "",
        };
        Err(Problem::new(
            format!("{what} has a type sqlc could not infer"),
            format!(
                "add a cast{}, as {}{dumped}{}",
                // In `sqlc.narg(x) IS NULL OR name = sqlc.narg(x)::text`, sqlc takes the type of the first
                if parameter.is_some() { " at its first use" } else { "" },
                cast_hint(engine, parameter, "<type>"),
                analysis(engine)
            ),
        ))
    } else {
        Ok(!is_typed_by_sqlc(column, parameter.is_some()))
    }
}

fn cast_hint(engine: Engine, parameter: Option<&str>, ty: &str) -> String {
    match parameter {
        Some(name) => {
            let bind = match engine {
                Engine::PostgreSql => format!("@{name}"),
                Engine::MySql | Engine::Sqlite => format!("sqlc.arg({name})"),
            };
            format!(
                "{}, or {} if it can be NULL",
                engine.cast(&bind, ty),
                engine.cast(&format!("sqlc.narg('{name}')"), ty)
            )
        }
        None => format!(
            "{}, or {} if it can be NULL, as sqlc can report a nullable cast as NOT NULL",
            engine.cast("<expr>", ty),
            engine.cast("coalesce(<expr>, <default>)", ty)
        ),
    }
}

/// An error for a parameter that sqlc gave another type than its use has, which is `ty`.
pub(super) fn uncast(statement: &Statement, column: &plugin::Column, number: i32, reason: &str, ty: &str) -> Problem {
    let engine = statement.engine;
    let (name, cast) = match column.is_named_param {
        true => (
            format!(" (\"{}\")", column.name),
            cast_hint(engine, Some(&column.name), ty),
        ),
        false => {
            let placeholder = (statement.placeholders.iter())
                .find(|placeholder| placeholder.1 == number)
                .map_or("", |&(at, _)| &statement.code[at].text);
            (String::new(), engine.cast(placeholder, ty))
        }
    };
    Problem::new(
        format!("parameter {}{name} was {reason}", engine.placeholder(number)),
        format!("cast the parameter at its use, as {cast}"),
    )
}

/// We cannot trust the `int` sqlc gives arithmetic like `price * 1.1`, or MySQL's `float` for a DECIMAL literal.
///
/// NOTE: A view's expression column gets past this. sqlc reports it as a column of the view, with a table and its
/// guess as the type (`price * qty` as `int`), and the request does not say which relation is a view.
fn is_untyped_expression(engine: Engine, column: &plugin::Column) -> bool {
    engine != Engine::PostgreSql && column.table.is_none() && matches!(column.data_type().as_str(), "int" | "float")
}

/// Whether `data_type` is sqlc's guess instead of a type it read.
///
/// sqlc's static analyser writes a declared or cast type by PostgreSQL's own name, `pg_catalog`-qualified where the
/// grammar spells it as a keyword (`bigint` is `pg_catalog.int8`, `timestamptz` stays bare). It only writes SQL's
/// standard name for a type it took off a function's signature: the first overload with that many arguments, whatever
/// the call resolves to. That guess survives a view, a CTE and a subquery, where `is_func_call` does not. A bare `int`
/// (its type for any arithmetic), `any` and nothing are guesses too. `integer` alone is not, as sqlc types some
/// parameters with it itself ([`is_guess`]).
fn postgres_guess(data_type: &str) -> bool {
    [
        "",
        "any",
        "anyelement",
        "anyarray",
        "int",
        "smallint",
        "bigint",
        "real",
        "double precision",
        "numeric",
        "boolean",
        "character",
        "character varying",
        "interval",
        "time with time zone",
        "time without time zone",
        "timestamp with time zone",
        "timestamp without time zone",
    ]
    .contains(&data_type)
}

/// A hint for the error about a guessed type. On PostgreSQL, sqlc's database analyzer names every type the way its
/// static analysis names only its guesses, so we cannot tell them apart.
fn analysis(engine: Engine) -> &'static str {
    match engine {
        Engine::PostgreSql => {
            "; with a database block in sqlc.yaml, also set analyzer: {database: false}, \
             as only sqlc's static analysis can be told from a guess"
        }
        Engine::Sqlite | Engine::MySql => "",
    }
}

/// A hint for the error about a column of `data_type` that has no Python type, or nothing.
pub(crate) fn unmapped_hint(engine: Engine, data_type: &str) -> &'static str {
    match engine {
        // sqlc sends a domain's name, never its base type.
        Engine::PostgreSql if !data_type.starts_with("pg_catalog.") => {
            ", or, for a domain, declare the column with its base type and a CHECK constraint"
        }
        Engine::Sqlite => {
            "; but SQLite stores a value of its NUMERIC affinity as whichever of an integer, \
                 a real and text it looks like, so better declare it INTEGER, REAL, TEXT or BLOB"
        }
        Engine::PostgreSql | Engine::MySql => "",
    }
}
