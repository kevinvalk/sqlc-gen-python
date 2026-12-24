mod lexer;
mod types;

pub use lexer::{check, scan};
pub use types::{array_problem, is_own, is_registered, regtype, row_problem, scalar_type, type_name};
