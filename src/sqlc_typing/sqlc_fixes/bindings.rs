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
        Engine::PostgreSql => "",
        // We get two bare placeholders but only one parameter for a repeated slice.
        Engine::Sqlite => "on SQLite, use a sqlc.slice once per statement",
        // sqlc reports no parameter for the first three, and an executable comment is no code to our lexer
        Engine::MySql => {
            "on MySQL, sqlc reads no parameter in some subqueries, such as > ANY (SELECT ...), nor in \
             NOT ? or ? IS TRUE, nor a sqlc.slice without a plain column on its left, and we read no placeholder \
             inside /*! ... */"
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
