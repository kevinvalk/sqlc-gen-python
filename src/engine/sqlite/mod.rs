mod lexer;
mod types;

pub use lexer::{check, is_identifier, scan};
pub use types::scalar_type;
