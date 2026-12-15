//! We build generated files as ruff trees. We parse override expressions from the configuration, quoted cast types
//! to collect their imports, and the module [`render()`] unparsed so ruff can format it.

mod imports;
mod render;
mod syntax;
mod types;
pub mod vocabulary;

pub use render::{render, trips_s105};
pub use syntax::*;
pub use types::{Annotation, Composite, Converters, Json, Scope, Type};
pub use vocabulary::{hides_local, is_imported, is_local};

use ruff_python_ast as ast;

/// The minor version of the oldest Python 3 we generate for, `requires-python` in `tests/python/pyproject.toml`.
pub const OLDEST_MINOR: u8 = 11;

/// The name a definition binds: a function's, a class's, or the one both branches of an `if` assign.
pub fn defines(stmt: &ast::Stmt) -> Option<&str> {
    match stmt {
        ast::Stmt::FunctionDef(function) => Some(function.name.as_str()),
        ast::Stmt::ClassDef(class) => Some(class.name.as_str()),
        ast::Stmt::If(branch) => {
            let assign = branch.body.first()?.as_assign_stmt()?;
            Some(assign.targets.first()?.as_name_expr()?.id.as_str())
        }
        _ => None,
    }
}
