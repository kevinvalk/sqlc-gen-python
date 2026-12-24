use anyhow::{Error, Result};

use crate::engine::{Engine, Kind, Statement, Token};
use crate::problem::Problem;

pub(crate) fn check_macros(statement: &Statement) -> Result<()> {
    let is_call = |call: &&[Token]| {
        call[0].kind == Kind::Word
            && call[0].text == "sqlc"
            && call[1].text == "."
            && matches!(call[2].text.as_str(), "arg" | "narg" | "slice" | "embed")
            && call[3].text == "("
    };
    if let Some(call) = statement.code.windows(4).find(is_call) {
        let name = format!("{}.{}", statement.original(&call[0]), statement.original(&call[2]));
        return Err(unrewritten(&name));
    }
    Ok(())
}

/// A hint for the error when a statement's placeholders are not the parameters sqlc reported.
pub(crate) fn misnumbered(engine: Engine) -> &'static str {
    match engine {
        Engine::PostgreSql => {
            "on PostgreSQL, sqlc reads no parameter in a MERGE, which INSERT ... ON CONFLICT or UPDATE ... FROM can \
             replace, nor in JSON_TABLE, IS JSON, JSON_EXISTS, JSON_ARRAY or JSON_OBJECT, for which jsonb_build_array \
             and jsonb_build_object can stand in"
        }
        // We get two bare placeholders but only one parameter for a repeated slice.
        Engine::Sqlite => {
            "on SQLite, use a sqlc.slice once per statement, with a plain column on its left, and compare the columns \
             of a row BETWEEN one by one"
        }
        // An executable comment is no code to our lexer
        Engine::MySql => {
            "on MySQL, sqlc reads no parameter in NOT (...), ? IS TRUE, a REGEXP, a row, as (a, b) < (?, ?), or some \
             subqueries, such as > ANY (SELECT ...), nor in an IN or a BETWEEN without a plain column on its left, and \
             we read no placeholder inside /*! ... */"
        }
    }
}

pub(crate) fn unrewritten(name: &str) -> Error {
    Problem::new(
        format!("sqlc did not rewrite {name} into a placeholder or column list"),
        "check the macro or parameter name in the query",
    )
    .into()
}
