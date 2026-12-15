//! A DB-API driver (PEP 249) takes parameters by position. psycopg's raw cursors take sqlc's SQL as written, `$N` and
//! all, while `sqlite3` and PyMySQL take one placeholder per value in the text's order.

use ruff_python_ast as ast;

use super::psycopg;
use crate::api::models::Field;
use crate::api::queries::{Command, CopyInto, Query, Shape};
use crate::engine::Piece;
use crate::python::vocabulary::{
    AIOSQLITE, ANY, ASYNCMY, BASE_EXCEPTION, CONNECTION, CONNECTION_TYPE, CONTEXTLIB, COPY, CUR, LEN, MODELS,
    MULTIPLE_ROWS_ERROR, NO_ROW_ERROR, PSYCOPG, PYMYSQL, R, RESULT, ROW, ROWS, SQLITE3, Symbol, TUPLE, TUPLE_ROW,
    TYPED, VALUE, VALUES,
};
use crate::python::{
    Each, Expression, Scope, ann_assign, assign, assign_to, each, ellipsis, expression, for_, generator_of, int,
    keyword, list, list_of, match_, name, none, on_error, pattern, raise, return_, starred, stmts, string, true_,
    tuple, with, yield_,
};

#[cfg(test)]
#[path = "dbapi_spec.rs"]
mod spec;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Driver {
    Psycopg,
    Sqlite3,
    Pymysql,
}

enum Cursor<'a> {
    Statement,
    Result,
    Stream(&'a str),
}

impl Driver {
    pub fn connection(self, asynchronous: bool) -> ast::Expr {
        match (self, asynchronous) {
            (Self::Psycopg, false) => PSYCOPG.attr("Connection").index(ANY),
            (Self::Psycopg, true) => PSYCOPG.attr("AsyncConnection").index(ANY),
            (Self::Sqlite3, false) => SQLITE3.attr("Connection"),
            (Self::Sqlite3, true) => AIOSQLITE.attr("Connection"),
            (Self::Pymysql, false) => CONNECTION_TYPE.into(),
            (Self::Pymysql, true) => ASYNCMY.attr("Connection"),
        }
    }

    fn cursor_class(self, asynchronous: bool, streaming: bool) -> ast::Expr {
        match self {
            Self::Psycopg => PSYCOPG.attr(match (asynchronous, streaming) {
                (false, false) => "RawCursor",
                (true, false) => "AsyncRawCursor",
                (false, true) => "RawServerCursor",
                (true, true) => "AsyncRawServerCursor",
            }),
            Self::Sqlite3 => (if asynchronous { AIOSQLITE } else { SQLITE3 }).attr("Cursor"),
            Self::Pymysql => {
                let library = if asynchronous { ASYNCMY } else { PYMYSQL };
                library
                    .attr("cursors")
                    .attr(if streaming { "SSCursor" } else { "Cursor" })
            }
        }
    }

    pub fn cursor_type(self, asynchronous: bool) -> ast::Expr {
        let class = self.cursor_class(asynchronous, false);
        match self {
            Self::Psycopg => class.index(TUPLE.index_each(vec![ANY.into(), ellipsis()])),
            Self::Sqlite3 | Self::Pymysql => class,
        }
    }

    // We write one placeholder per value, even on SQLite, as ?N would not mix with a slice's items.
    // The subquery of no rows keeps IN and NOT IN correct on an empty slice.
    fn placeholders(self) -> Option<(&'static str, &'static str)> {
        match self {
            Self::Psycopg => None,
            Self::Sqlite3 => Some(("?", "SELECT NULL WHERE 0")),
            Self::Pymysql => Some(("%s", "SELECT NULL FROM DUAL WHERE FALSE")),
        }
    }

    /// The parameter of each value a statement binds, in order: one per placeholder in the text's order for a driver
    /// with its own placeholders, or else one per `$N`, by `N`.
    fn binds(self, query: &Query) -> Vec<&Field> {
        let mut binds: Vec<_> = query
            .sql
            .0
            .iter()
            .filter_map(|piece| match piece {
                Piece::Param { number, argument, .. } | Piece::Slice { number, argument, .. } => {
                    Some((*number, *argument))
                }
                Piece::Text(_) => None,
            })
            .collect();
        if self == Driver::Psycopg {
            binds.sort_by_key(|&(number, _)| number);
            binds.dedup_by_key(|bind| bind.0);
        }
        binds.into_iter().map(|(_, argument)| &query.params[argument]).collect()
    }
}

/// sqlc's statement as written, or with the driver's own placeholders and each `%` doubled if it formats with `%`.
pub fn statement(driver: Driver, query: &Query) -> ast::Expr {
    if driver == Driver::Psycopg
        && let Some(into) = &query.copy_into
    {
        return string(&copy(into));
    }
    let Some((placeholder, _)) = driver.placeholders() else {
        return string(&query.sql.text());
    };
    let formats = driver == Driver::Pymysql && !query.params.is_empty(); // Without parameters a driver formats nothing
    let text: String = (query.sql.0.iter())
        .map(|piece| match piece {
            Piece::Text(text) if formats => text.replace('%', "%%"),
            Piece::Text(text) => text.clone(),
            Piece::Param { .. } => placeholder.into(),
            // A slice keeps its marker, which the function replaces
            Piece::Slice { marker, .. } => format!("{marker}{placeholder}"),
        })
        .collect();
    string(&text)
}

/// We quote every name, as sqlc reports the name PostgreSQL stores.
fn copy(into: &CopyInto) -> String {
    let quote = |name: &str| format!("\"{}\"", name.replace('"', "\"\""));
    let table = match into.schema.as_str() {
        "" => quote(&into.table),
        schema => format!("{}.{}", quote(schema), quote(&into.table)),
    };
    let columns: Vec<String> = into.columns.iter().map(|column| quote(column)).collect();
    format!("COPY {table} ({}) FROM STDIN", columns.join(", "))
}

/// One execution of the statement on a cursor of its own, which is closed after, with the result shaped by the command.
pub fn body(driver: Driver, query: &Query, asynchronous: bool) -> Vec<ast::Stmt> {
    let body = Body {
        driver,
        query,
        asynchronous,
    };
    let returning = || [keyword("returning", true_())];
    let on_cursor = match (&query.command, query.takes.rows()) {
        (Command::CopyFrom, _) if driver == Driver::Psycopg && query.copy_into.is_some() => return body.copy(),
        // A MySQL driver counts what `executemany` wrote, but returns `None` for no rows
        (Command::CopyFrom, _) if driver == Driver::Pymysql => vec![return_(body.execute_many([]).or(int(0)))],
        (Command::CopyFrom, _) => stmts![body.counted(body.execute_many([])), return_(CUR.attr("rowcount"))],
        // The cursor is the result, so it stays open. Unless the statement fails, when nobody is left to close it: a
        // cancelled coroutine too, which is why we catch more than an `Exception`.
        (Command::ExecResult, _) => {
            return stmts![
                assign(CUR, body.cursor(Cursor::Result)),
                on_error(
                    stmts![body.plain_rows(), body.counted(body.execute())],
                    BASE_EXCEPTION,
                    expression(CUR.attr("close").call([]).awaited(asynchronous)),
                ),
                return_(CUR),
            ];
        }
        (Command::Exec, true) => vec![expression(body.execute_many([]))],
        // We send every row's statement at once (psycopg pipelines `executemany`), then read each one's result in turn
        (Command::One(shape), true) => stmts![
            expression(body.execute_many(returning())),
            ann_assign(
                VALUES,
                super::returns(query, || driver.cursor_type(asynchronous)),
                list(vec![]),
            ),
            for_(
                body.results(),
                vec![body.one(shape, RESULT, |value| {
                    expression(VALUES.attr("append").call([value]))
                })],
            ),
            return_(VALUES),
        ],
        (Command::Many(shape), true) => stmts![
            expression(body.execute_many(returning())),
            return_(list_of(body.many(shape, RESULT), body.results())),
        ],
        (Command::Exec, false) => vec![expression(body.execute())],
        (Command::ExecRows, _) if driver == Driver::Pymysql => vec![return_(body.execute())],
        (Command::ExecRows, _) => stmts![body.counted(body.execute()), return_(CUR.attr("rowcount"))],
        (Command::ExecLastId, _) => {
            stmts![expression(body.execute()), return_(CUR.attr("lastrowid")),]
        }
        (Command::One(shape), false) => {
            stmts![expression(body.execute()), body.one(shape, CUR, return_),]
        }
        (Command::Many(shape), false) => {
            stmts![expression(body.execute()), return_(body.many(shape, CUR)),]
        }
    };
    let cursor = body.cursor(Cursor::Statement).entered_as(CUR);
    vec![with(asynchronous, vec![cursor], stmts![body.plain_rows(), on_cursor])]
}

/// The rows of a `:many`, read from a cursor of its own as the caller iterates them, which is closed after:
///
/// ```python
/// with contextlib.closing(connection.cursor()) as cur:
///     cur.row_factory = None
///     cur.execute(_LIST_AUTHORS, (name,))
///     yield (models.Author.from_row(row) for row in cur)
/// ```
pub fn stream(driver: Driver, query: &Query, (name, shape): (&str, &Shape), asynchronous: bool) -> Vec<ast::Stmt> {
    let body = Body {
        driver,
        query,
        asynchronous,
    };
    let rows = generator_of(shape.read(ROW), each(ROW, body.typed(CUR)).asynchronous(asynchronous));
    let cursor = body.cursor(Cursor::Stream(name)).entered_as(CUR);
    vec![with(
        asynchronous,
        vec![cursor],
        stmts![body.plain_rows(), expression(body.execute()), yield_(rows)],
    )]
}

struct Body<'a> {
    driver: Driver,
    query: &'a Query,
    asynchronous: bool,
}

impl Body<'_> {
    fn cursor(&self, mode: Cursor) -> ast::Expr {
        let class = || {
            self.driver
                .cursor_class(self.asynchronous, matches!(mode, Cursor::Stream(_)))
        };
        match self.driver {
            Driver::Psycopg => {
                // Raw cursors take sqlc's $N placeholders. We ask for tuples whatever the connection's row factory.
                let name = match mode {
                    Cursor::Stream(name) => Some(string(&psycopg::cursor_name(name))),
                    _ => None,
                };
                class().call_with(
                    std::iter::once(CONNECTION.into()).chain(name),
                    [keyword("row_factory", TUPLE_ROW)],
                )
            }
            Driver::Sqlite3 => {
                let cursor = CONNECTION.attr("cursor").call([]);
                match mode {
                    Cursor::Result => cursor.awaited(self.asynchronous),
                    _ if self.asynchronous => cursor,
                    _ => CONTEXTLIB.attr("closing").call([cursor]),
                }
            }
            // The default cursor reads the whole result on execute. SSCursor reads as we iterate.
            Driver::Pymysql => CONNECTION.attr("cursor").call([class()]),
        }
    }

    /// Only when the driver needs it and the rows are read, by the function or from the cursor it returns.
    fn plain_rows(&self) -> Option<ast::Stmt> {
        let read = matches!(
            self.query.command,
            Command::One(_) | Command::Many(_) | Command::ExecResult
        );
        (self.driver == Driver::Sqlite3 && read).then(|| assign_to(CUR.attr("row_factory"), none()))
    }

    /// The cursor viewed as typed, where the library's stubs are not.
    fn typed(&self, cur: Symbol) -> ast::Expr {
        match self.driver == Driver::Pymysql && self.asynchronous {
            true => TYPED.call([cur.into()]),
            false => cur.into(),
        }
    }

    /// `cur.execute(statement, values)`
    fn execute(&self) -> ast::Expr {
        let binds = self.driver.binds(self.query);
        let values = (!binds.is_empty()).then(|| self.values(&binds));
        (self.typed(CUR).attr("execute"))
            .call(std::iter::once(self.statement()).chain(values))
            .awaited(self.asynchronous)
    }

    /// `cur.executemany(statement, [values for r in rows])`
    fn execute_many(&self, keywords: impl IntoIterator<Item = ast::Keyword>) -> ast::Expr {
        let binds = self.driver.binds(self.query);
        let rows = list_of(self.values(&binds), each(R, ROWS));
        (self.typed(CUR).attr("executemany"))
            .call_with([name(&self.query.constant), rows], keywords)
            .awaited(self.asynchronous)
    }

    /// `execute`, in a pipeline of its own if the driver only counts a statement of a pipeline once it syncs.
    fn counted(&self, execute: ast::Expr) -> ast::Stmt {
        let execute = expression(execute);
        match self.driver == Driver::Psycopg {
            true => {
                let pipeline = CONNECTION.attr("pipeline").call([]).entered();
                with(self.asynchronous, vec![pipeline], vec![execute])
            }
            false => execute,
        }
    }

    /// We read the count `COPY` reports while the cursor is open, as closing it forgets it.
    fn copy(&self) -> Vec<ast::Stmt> {
        let columns: Vec<&Field> = self.query.params.iter().collect();
        let write = (COPY.attr("write_row"))
            .call([self.values(&columns)])
            .awaited(self.asynchronous);
        let copy = CUR.attr("copy").call([name(&self.query.constant)]);
        let copied = with(
            self.asynchronous,
            vec![copy.entered_as(COPY)],
            vec![for_(each(R, ROWS), vec![expression(write)])],
        );
        vec![with(
            self.asynchronous,
            vec![self.cursor(Cursor::Statement).entered_as(CUR)],
            vec![copied, return_(CUR.attr("rowcount"))],
        )]
    }

    /// The statement with each slice's placeholder made one per item:
    /// `.replace(marker, ", ".join([placeholder] * len(items)) or no_rows)`
    fn statement(&self) -> ast::Expr {
        let mut statement = name(&self.query.constant);
        // Only an engine whose driver has its own placeholders has slices
        let Some((placeholder, no_rows)) = self.driver.placeholders() else {
            return statement;
        };
        let mut sliced: Vec<&str> = Vec::new();
        for piece in &self.query.sql.0 {
            if let Piece::Slice { marker, name, .. } = piece
                && !sliced.contains(&name.as_str())
            {
                sliced.push(name);
                let count = LEN.call([super::value(self.query, name)]);
                let places = (string(", ").attr("join"))
                    .call([list(vec![string(placeholder)]).times(count)])
                    .or(string(no_rows));
                let marker = string(&format!("{marker}{placeholder}"));
                statement = statement.attr("replace").call([marker, places]);
            }
        }
        statement
    }

    /// The tuple a statement binds, where a slice's items are each a value of their own.
    fn values(&self, parameters: &[&Field]) -> ast::Expr {
        let values = (parameters.iter())
            .map(|parameter| {
                let value = super::value(self.query, &parameter.name);
                let bound = match self.driver {
                    Driver::Psycopg => psycopg::bind(parameter, value),
                    Driver::Pymysql | Driver::Sqlite3 => parameter.ty.bind(value, None),
                };
                match self.query.sql.is_slice(&parameter.name) {
                    true => starred(bound),
                    false => bound,
                }
            })
            .collect();
        tuple(values)
    }

    /// `for result in cur.results()`
    fn results(&self) -> Each {
        each(RESULT, CUR.attr("results").call([])).asynchronous(self.asynchronous)
    }

    fn many(&self, shape: &Shape, cur: Symbol) -> ast::Expr {
        let fetched = (cur.attr("fetchall").call([])).awaited(self.asynchronous);
        list_of(shape.read(ROW), each(ROW, fetched))
    }

    /// The only row, handed to `emit` (`return x`, `values.append(x)`). We fetch two rows to tell one from none, which
    /// is `None` or raises, and from several, which always raise.
    fn one(&self, shape: &Shape, cur: Symbol, emit: fn(ast::Expr) -> ast::Stmt) -> ast::Stmt {
        let found = match shape {
            // A row's value is `Any`, so we annotate a local to state the type instead of leaking `Any`
            Shape::Scalar(ty) if !ty.converts() => vec![
                ann_assign(VALUE, ty.annotation(Scope::Queries), ROW.index(int(0))),
                emit(VALUE.into()),
            ],
            shape => vec![emit(shape.read(ROW))],
        };
        let missing = match self.query.raises {
            true => raise(MODELS.attr(NO_ROW_ERROR)),
            false => emit(none()),
        };
        let fetched = (self.typed(cur).attr("fetchmany"))
            .call([int(2)])
            .awaited(self.asynchronous);
        match_(
            fetched,
            vec![
                (pattern::sequence(vec![pattern::capture(ROW)]), found),
                (pattern::sequence(vec![]), vec![missing]),
                (pattern::wildcard(), vec![raise(MODELS.attr(MULTIPLE_ROWS_ERROR))]),
            ],
        )
    }
}
