//! An engine knows what its catalog's types are in Python and how its SQL reads, but nothing of the library that runs
//! the SQL (that is the backend's). Where engines differ a method is an exhaustive `match`, so a new engine makes the
//! compiler list everything it has to answer.

mod mysql;
mod postgresql;
mod sqlite;

#[cfg(test)]
mod spec;

use std::ops::Range;

pub use postgresql::regtype;

use anyhow::{Result, bail};

use crate::plugin;
use crate::problem::Problem;
use crate::python::Type;
use crate::sqlc_typing::bindings;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Engine {
    PostgreSql,
    Sqlite,
    MySql,
}

/// A token outside comments. Its text matches the catalog and its range keeps the original spelling.
#[derive(Debug)]
pub struct Token {
    pub kind: Kind,
    pub text: String,
    pub(crate) range: Range<usize>,
}

/// We bind the SQL exactly as sqlc wrote it, even where we fold its names to match the catalog.
pub struct Statement {
    pub engine: Engine,
    chars: Vec<char>,
    start: usize,
    pub(crate) code: Vec<Token>,
    pub(crate) placeholders: Vec<(usize, i32)>,
    executable_comment: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// An identifier or a keyword.
    Word,
    /// An identifier in quotes.
    Quoted,
    String,
    Number,
    Placeholder,
    /// An operator or punctuation.
    Symbol,
}

/// A statement as sqlc wrote it, cut at its placeholders so that a backend can write each in its own style.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sql(pub Vec<Piece>);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Piece {
    Text(String),
    /// `placeholder` is as sqlc wrote it: `$1`, `?` or `?2`.
    Param {
        placeholder: String,
        number: i32,
        argument: usize,
        name: String,
    },
    /// The placeholder of a `sqlc.slice`, which sqlc writes after a marker (`/*SLICE:ids*/`) and which stands for one
    /// placeholder per item of the list.
    Slice {
        marker: String,
        placeholder: String,
        number: i32,
        argument: usize,
        name: String,
    },
}

/// A parameter sqlc reported, as [`Engine::sql`] binds it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bind<'a> {
    pub number: i32,
    /// Index in the generated function's public parameters.
    pub argument: usize,
    /// The Python name.
    pub name: &'a str,
    /// sqlc's own name of a `sqlc.slice`, which its marker spells.
    pub slice: Option<&'a str>,
}

#[cfg(test)]
pub fn binds<'a>(params: &[(i32, &'a str)]) -> Vec<Bind<'a>> {
    (params.iter())
        .enumerate()
        .map(|(argument, &(number, name))| Bind {
            number,
            argument,
            name,
            slice: None,
        })
        .collect()
}

impl Sql {
    /// The statement exactly as sqlc wrote it.
    pub fn text(&self) -> String {
        (self.0.iter())
            .map(|piece| match piece {
                Piece::Text(text) | Piece::Param { placeholder: text, .. } => text.clone(),
                Piece::Slice {
                    marker, placeholder, ..
                } => format!("{marker}{placeholder}"),
            })
            .collect()
    }

    pub fn is_slice(&self, name: &str) -> bool {
        (self.0.iter()).any(|piece| matches!(piece, Piece::Slice { name: slice, .. } if slice == name))
    }
}

impl Engine {
    pub fn of(request: &plugin::GenerateRequest) -> Result<Self> {
        match request.settings.as_ref().map_or("", |s| s.engine.as_str()) {
            "postgresql" => Ok(Self::PostgreSql),
            "sqlite" => Ok(Self::Sqlite),
            "mysql" => Ok(Self::MySql),
            engine => {
                bail!("engine \"{engine}\" is not supported; only postgresql, mysql and sqlite are")
            }
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::PostgreSql => "postgresql",
            Self::Sqlite => "sqlite",
            Self::MySql => "mysql",
        }
    }

    /// How an error message names placeholder `number`. MySQL's are all `?`, so we add the number.
    pub fn placeholder(self, number: i32) -> String {
        match self {
            Self::PostgreSql => format!("${number}"),
            Self::Sqlite => format!("?{number}"),
            Self::MySql => format!("? #{number}"),
        }
    }

    /// A cast of `expression` in the engine's syntax, for an error message to suggest.
    pub fn cast(self, expression: &str, ty: &str) -> String {
        match self {
            Self::PostgreSql => format!("{expression}::{ty}"),
            Self::Sqlite | Self::MySql => format!("CAST({expression} AS {ty})"),
        }
    }

    /// The type to cast to for a value of the type `name`, which is `ty` in Python.
    pub fn cast_type(self, name: &str, ty: Option<&Type>) -> String {
        match self {
            Self::PostgreSql | Self::Sqlite => name.into(),
            Self::MySql => mysql::cast_type(ty).into(),
        }
    }

    /// `None` when we have no driver evidence for the column's type.
    pub fn scalar_type(self, column: &plugin::Column) -> Option<Type> {
        match self {
            Self::PostgreSql => postgresql::scalar_type(&column.data_type()),
            Self::Sqlite => sqlite::scalar_type(&column.data_type()),
            Self::MySql => mysql::scalar_type(column),
        }
    }

    /// Whether we support `:execlastid`. PostgreSQL and SQLite have `RETURNING` instead, and SQLite's last id is the
    /// connection's, so an `INSERT` that inserted nothing would report the previous one's.
    pub fn has_last_insert_id(self) -> bool {
        match self {
            Self::PostgreSql | Self::Sqlite => false,
            Self::MySql => true,
        }
    }

    /// Whether a `sqlc.slice` is how a query takes a list. PostgreSQL takes the list itself, as an array: `= ANY(@ids)`.
    pub fn has_slices(self) -> bool {
        match self {
            Self::PostgreSql => false,
            Self::Sqlite | Self::MySql => true,
        }
    }

    /// Whether the batch commands run here, which sqlc's Go runs on pgx alone.
    pub fn has_batches(self) -> bool {
        match self {
            Self::PostgreSql => true,
            Self::Sqlite | Self::MySql => false,
        }
    }

    /// Whether a driver reads an array of `data_type` only once generated code registers the type on the connection.
    pub fn is_registered(self, data_type: &str) -> bool {
        match self {
            Self::PostgreSql => postgresql::is_registered(data_type),
            // Neither has arrays.
            Self::Sqlite | Self::MySql => false,
        }
    }

    /// What the drivers do with an array of `data_type` that is not a list, of those `asyncpg` adds when the backend may
    /// run on it.
    pub fn array_problem(self, data_type: &str, is_parameter: bool, asyncpg: bool) -> Option<&'static str> {
        match self {
            Self::PostgreSql => postgresql::array_problem(data_type, is_parameter, asyncpg),
            Self::Sqlite => Some("SQLite does not have"),
            Self::MySql => Some("MySQL does not have"),
        }
    }

    /// Why a driver cannot read a column of `data_type` inside a row, on a backend that may run on asyncpg when
    /// `asyncpg`. Only PostgreSQL has row types.
    pub fn row_problem(self, data_type: &str, asyncpg: bool) -> Option<&'static str> {
        match self {
            Self::PostgreSql => postgresql::row_problem(data_type, asyncpg),
            Self::Sqlite | Self::MySql => None,
        }
    }

    /// sqlc's `text` cut at its placeholders, which must be exactly the parameters sqlc reported in `params`.
    ///
    /// sqlc rewrites every `sqlc.arg`, `sqlc.narg`, `sqlc.slice` and `sqlc.embed` it reads, so one still in the
    /// statement is an error: the function would lack the parameter, and the database be sent the call as written!
    /// Without its `(` it is a column of a table named `sqlc`, which sqlc sends as written.
    pub fn sql(self, text: &str, params: &[Bind]) -> Result<Sql> {
        self.scan(text).sql(params)
    }

    pub fn scan(self, text: &str) -> Statement {
        let chars: Vec<char> = text.chars().collect();
        let (scanned, executable_comment) = match self {
            Self::PostgreSql => (postgresql::scan(&chars), false),
            Self::Sqlite => (sqlite::scan(&chars), false),
            Self::MySql => mysql::scan(&chars),
        };
        // sqlc folds unquoted names to lowercase, and on MySQL quoted ones too.
        let mut code: Vec<_> = (scanned.into_iter())
            .map(|(range, kind)| {
                let mut text: String = chars[range.clone()].iter().collect();
                if kind == Kind::Word || (self == Self::MySql && kind == Kind::Quoted) {
                    text.make_ascii_lowercase();
                }
                Token { kind, text, range }
            })
            .collect();
        // sqlc starts a statement where the one before it ended, so after a stray `;` its text starts with that. MySQL
        // refuses such a statement, and Python's `sqlite3` sees no `INSERT` in it to open a transaction for.
        let stray = code.iter().take_while(|token| token.text == ";").count();
        let start = code.drain(..stray).next_back().map_or(0, |token| token.range.end);

        Statement {
            engine: self,
            chars,
            start,
            placeholders: placeholders(&code),
            code,
            executable_comment,
        }
    }

    /// Whether a result `column` is an expression cast to a type that is none of SQLite's own. SQLite casts to one of
    /// five affinities, and such a type (`DATETIME`, `DECIMAL`) has the NUMERIC one: the cast makes a number of text
    /// that starts as one (`'2024-06-07'` is `2024`), which no column of that type holds.
    pub fn casts_to_number(self, column: &plugin::Column) -> bool {
        match self {
            Self::Sqlite => {
                column.table.is_none() && !column.data_type().is_empty() && self.scalar_type(column).is_none()
            }
            // Both cast to the type they name.
            Self::PostgreSql | Self::MySql => false,
        }
    }

    /// Whether `name`, bare, is a type of the engine's own that we map, so never another schema's type of that name.
    pub fn is_own_type(self, name: &str) -> bool {
        match self {
            Self::PostgreSql => postgresql::is_own(&name.to_ascii_lowercase()),
            // Neither has schemas of types
            Self::Sqlite | Self::MySql => false,
        }
    }

    /// The engine's own name for `data_type`, whichever spelling sqlc reported. Only PostgreSQL has several.
    pub fn type_name(self, data_type: &str) -> String {
        match self {
            Self::PostgreSql => postgresql::type_name(data_type),
            Self::Sqlite | Self::MySql => data_type.to_string(),
        }
    }
}

/// Whether a backslash in `literal` escapes a quote where backslashes escape.
fn escapes_quote(literal: &str) -> bool {
    let is_escape = |part: &str| (part.len() - part.trim_end_matches('\\').len()) % 2 == 1;
    literal.split('\'').any(is_escape)
}

/// How long the operator that `sql` starts with is, on MySQL and SQLite, whose operators are these and single characters.
fn operator_length(sql: &[char]) -> usize {
    const OPERATORS: &[&str] = &["<=>", "->>", "!=", "&&", "->", "<<", "<=", "<>", "==", ">=", ">>", "||"];
    let starts = |operator: &&&str| sql.iter().take(operator.len()).copied().eq(operator.chars());
    OPERATORS.iter().find(starts).map_or(1, |operator| operator.len())
}

/// Where each placeholder among `tokens` stands, and the number of the parameter it binds: `$n` and `?n` bind `n`, and
/// a bare `?` one past the largest number before it, which on MySQL, where every placeholder is bare, is the next.
/// sqlc numbers parameters from 1, so a number too large for an `i32` binds none of its, which [`Statement::sql`] reports.
fn placeholders(tokens: &[Token]) -> Vec<(usize, i32)> {
    let mut largest = 0i32;
    (tokens.iter().enumerate())
        .filter(|(_, token)| token.kind == Kind::Placeholder)
        .map(|(at, token)| {
            let number = match &token.text[1..] {
                "" => largest.saturating_add(1),
                digits => digits.parse().unwrap_or(i32::MAX),
            };
            largest = largest.max(number);
            (at, number)
        })
        .collect()
}

impl Statement {
    pub(crate) fn original(&self, token: &Token) -> String {
        self.chars[token.range.clone()].iter().collect()
    }

    /// An executable MySQL comment can change the projection or a join. We can still reject what we see
    /// outside comments, but we cannot rely on it to prove anything about a result.
    pub(crate) fn tokens(&self) -> &[Token] {
        if self.executable_comment { &[] } else { &self.code }
    }

    /// Some drivers cannot read the row count of a MERGE.
    pub fn merges(&self) -> bool {
        match self.engine {
            Engine::PostgreSql => self.after(&["merge", "into"]).is_some(),
            // Neither has `MERGE`.
            Engine::Sqlite | Engine::MySql => false,
        }
    }

    /// Whether an `INSERT` takes the sequence's value for an identity column and discards the one it is given. A
    /// `COPY` is no such statement: it "will always write the column values provided in the input data, like the
    /// INSERT option OVERRIDING SYSTEM VALUE" (https://www.postgresql.org/docs/current/sql-copy.html).
    pub fn overrides_user_value(&self) -> bool {
        match self.engine {
            Engine::PostgreSql => self.after(&["overriding", "user", "value"]).is_some(),
            // Neither has the clause.
            Engine::Sqlite | Engine::MySql => false,
        }
    }

    /// SQLite counts rows as it returns them, so we must read every row of a `RETURNING` before using the count.
    pub fn counts_as_it_returns(&self) -> bool {
        match self.engine {
            Engine::Sqlite => self.after(&["returning"]).is_some(),
            // Both count the rows before they return the first.
            Engine::PostgreSql | Engine::MySql => false,
        }
    }

    /// Whether a MySQL statement binds a parameter after its `ON DUPLICATE KEY UPDATE`.
    pub fn binds_on_duplicate(&self) -> bool {
        self.after(&["on", "duplicate"])
            .is_some_and(|tokens| tokens.iter().any(|token| token.kind == Kind::Placeholder))
    }

    /// What follows the first `phrase` in the statement, ignoring case.
    fn after(&self, phrase: &[&str]) -> Option<&[Token]> {
        let is_phrase = |found: &[Token]| {
            std::iter::zip(found, phrase).all(|(token, part)| token.kind == Kind::Word && token.text == *part)
        };
        let start = self.code.windows(phrase.len()).position(is_phrase)?;
        Some(&self.code[start + phrase.len()..])
    }

    /// We require exactly the parameters sqlc reported. A placeholder mistaken for text could silently
    /// bind the next parameter's value.
    pub fn sql(&self, params: &[Bind]) -> Result<Sql> {
        let engine = self.engine;
        let chars = &self.chars;
        bindings::check_macros(self)?;
        match engine {
            Engine::PostgreSql => postgresql::check(self)?,
            Engine::Sqlite => sqlite::check(&self.code)?,
            Engine::MySql => (),
        }
        let placeholders = &self.placeholders;
        if let Some(bind) = (params.iter()).find(|bind| !placeholders.iter().any(|(_, found)| *found == bind.number)) {
            bail!(Problem::new(
                format!(
                    "sqlc reported parameter {} (\"{}\"), but the SQL has no placeholder for it outside \
                     strings and comments",
                    engine.placeholder(bind.number),
                    bind.name
                ),
                bindings::misnumbered(engine)
            ));
        }

        let text = |range: Range<usize>| chars[range].iter().collect::<String>();
        let mut pieces = Vec::new();
        let mut from = self.start;
        for &(at, number) in placeholders {
            let range = &self.code[at].range;
            let placeholder = self.code[at].text.clone();
            let Some(bind) = params.iter().find(|bind| bind.number == number) else {
                bail!(Problem::new(
                    format!("the SQL uses {placeholder}, which sqlc reported no parameter for"),
                    bindings::misnumbered(engine)
                ));
            };
            let mut before = text(from..range.start);
            from = range.end;
            let name = bind.name.to_string();
            let piece = match bind.slice {
                None => Piece::Param {
                    placeholder,
                    number,
                    argument: bind.argument,
                    name,
                },
                Some(slice) => {
                    let marker = format!("/*SLICE:{slice}*/");
                    let Some(kept) = before.strip_suffix(&marker) else {
                        bail!("sqlc.slice({slice}) has no marker {marker} before its placeholder");
                    };
                    before = kept.to_string();
                    Piece::Slice {
                        marker,
                        placeholder,
                        number,
                        argument: bind.argument,
                        name,
                    }
                }
            };
            if !before.is_empty() {
                pieces.push(Piece::Text(before));
            }
            pieces.push(piece);
        }

        if from < chars.len() {
            pieces.push(Piece::Text(text(from..chars.len())));
        }

        // Generated code writes a slice as one placeholder per item, and as a subquery of no rows for an empty list, which
        // is no item of a list: `IN (SELECT ..., ?)` is a syntax error.
        let alone = |at: usize| {
            let opens = |piece: &Piece| matches!(piece, Piece::Text(text) if text.trim_end().ends_with('('));
            let closes = |piece: &Piece| matches!(piece, Piece::Text(text) if text.trim_start().starts_with(')'));
            at.checked_sub(1).is_some_and(|before| opens(&pieces[before])) && pieces.get(at + 1).is_some_and(closes)
        };
        if let Some(name) = pieces.iter().enumerate().find_map(|(at, piece)| match piece {
            Piece::Slice { name, .. } if !alone(at) => Some(name),
            _ => None,
        }) {
            bail!(Problem::new(
                format!("sqlc.slice({name}) shares its parentheses, where an empty list leaves a subquery of no rows"),
                "write it alone, as IN (sqlc.slice(name)), with anything else in an OR beside it"
            ));
        }

        // Generated code expands a slice by replacing its marker anywhere in the statement, so a string or a comment that
        // spells it would expand too. And so would the marker of a placeholder sqlc reported as another parameter.
        let spelt =
            |marker: &str| (pieces.iter()).any(|piece| matches!(piece, Piece::Text(text) if text.contains(marker)));
        if let Some(marker) = (pieces.iter()).find_map(|piece| match piece {
            Piece::Slice { marker, .. } if spelt(marker) => Some(marker),
            _ => None,
        }) {
            bail!(Problem::new(
                format!("the SQL spells {marker} where sqlc reported no sqlc.slice, as in a string or a comment"),
                bindings::misnumbered(engine)
            ));
        }
        Ok(Sql(pieces))
    }
}
