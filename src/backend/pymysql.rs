//! NOTE: We use asyncmy for coroutines as it is PyMySQL's protocol and conversions in Cython, so it returns and binds
//! every type as PyMySQL does (`tests/python/typemap_mysql.py`). The others do not: aiomysql cannot bind `bytes` with
//! PyMySQL 1.2, and mysql-connector reads a `BIT` as an `int`, leaves a doubled `%` doubled, and its prepared cursors
//! read a negative `TIME` as positive.

use ruff_python_ast as ast;

use super::dbapi::{Driver, Flavor, Placeholders};
use crate::python::vocabulary::{
    ANY, ASYNC_ITERATOR, ASYNCMY, CONNECTION, CONNECTION_TYPE, CURSOR, INT, PROTOCOL, PYMYSQL, SELF, SEQUENCE, STR,
    Symbol, TYPE_CHECKING, TYPED, TYPED_CURSOR,
};
use crate::python::{
    Expression, Function, assign, class, ellipsis, expression, if_else, none, parameter, receiver, return_,
};

/// Both drivers format the statement with `%`, so each placeholder is `%s` and every other `%` is doubled.
pub const DRIVER: Driver = Driver {
    sync: Flavor {
        // The module's own name for it ([`prelude`])
        connection: || CONNECTION_TYPE.into(),
        closing: || cursor(PYMYSQL),
        cursor: || cursor(PYMYSQL),
        streaming: |_| unbuffered(PYMYSQL),
        cursor_type: || cursor_type(PYMYSQL),
        untyped: false,
    },
    asynchronous: Flavor {
        connection: || ASYNCMY.attr("Connection"),
        closing: || cursor(ASYNCMY),
        cursor: || cursor(ASYNCMY),
        streaming: |_| unbuffered(ASYNCMY),
        cursor_type: || cursor_type(ASYNCMY),
        untyped: true,
    },
    placeholders: Some(Placeholders {
        text: "%s",
        formats: true,
        no_rows: "SELECT NULL FROM DUAL WHERE FALSE",
    }),
    execute_counts: true,
    pipelines: false,
    bind: |field, value| field.ty.bind(value, None),
    copies: false,
    plain_rows: None,
};

/// `connection.cursor(<library>.cursors.Cursor)`, so we get tuples whatever the connection's cursor class.
fn cursor(library: Symbol) -> ast::Expr {
    CONNECTION.attr("cursor").call([cursor_type(library)])
}

/// `connection.cursor(<library>.cursors.SSCursor)`, which reads each row from the connection as it is iterated. Closing
/// it reads what is left, as the connection runs nothing else before.
fn unbuffered(library: Symbol) -> ast::Expr {
    CONNECTION
        .attr("cursor")
        .call([library.attr("cursors").attr("SSCursor")])
}

fn cursor_type(library: Symbol) -> ast::Expr {
    library.attr("cursors").attr("Cursor")
}

/// What a module defines for itself where it reads it, for what the libraries' stubs get wrong. PyMySQL's connection is
/// only generic in its stubs, over the class of its cursors: bare, a type checker takes it for a connection of the
/// default cursor only, and subscripted it raises at runtime once imported or once its annotation is read. So we name it
/// for both:
///
/// ```python
/// if typing.TYPE_CHECKING:
///     _Connection = pymysql.Connection[Any]
/// else:
///     _Connection = pymysql.Connection
/// ```
///
/// asyncmy's stubs leave `execute`, `executemany` and `fetchmany` untyped, so strict pyright rejects a call of them and
/// we call them through a protocol of our own (see "Workarounds" in AGENTS.md):
///
/// ```python
/// class _Cursor(typing.Protocol):
///     async def execute(self, query: str, args: Sequence[Any] | None = None) -> int: ...
///     async def executemany(self, query: str, args: Sequence[Sequence[Any]]) -> int | None: ...
///     async def fetchmany(self, size: int) -> Sequence[Sequence[Any]]: ...
///     def __aiter__(self) -> AsyncIterator[Sequence[Any]]: ...
///
/// def _typed(cursor: asyncmy.cursors.Cursor) -> _Cursor:
///     return cursor
/// ```
pub fn prelude(asynchronous: bool) -> Vec<ast::Stmt> {
    if !asynchronous {
        let connection = PYMYSQL.attr("Connection");
        let checked = vec![assign(CONNECTION_TYPE, connection.clone().index(ANY))];
        return vec![if_else(
            TYPE_CHECKING,
            checked,
            vec![assign(CONNECTION_TYPE, connection)],
        )];
    }

    let method = |name: &str, parameters: Vec<ast::ParameterWithDefault>, returns: ast::Expr| {
        Function {
            parameters: std::iter::once(receiver(SELF)).chain(parameters).collect(),
            body: vec![expression(ellipsis())],
            is_async: true,
            ..Function::new(name, returns)
        }
        .into()
    };
    let values = || SEQUENCE.index(ANY);
    // Without parameters a statement runs as written, so `args` is optional
    let mut args = parameter("args", values().or_none());
    args.default = Some(Box::new(none()));
    let iterate = Function {
        parameters: vec![receiver(SELF)],
        body: vec![expression(ellipsis())],
        ..Function::new("__aiter__", ASYNC_ITERATOR.index(values()))
    };
    let methods: [ast::Stmt; 4] = [
        method("execute", vec![parameter("query", STR), args], INT.into()),
        method(
            "executemany",
            vec![parameter("query", STR), parameter("args", SEQUENCE.index(values()))],
            INT.or_none(),
        ),
        method("fetchmany", vec![parameter("size", INT)], SEQUENCE.index(values())),
        iterate.into(),
    ];
    let typed = Function {
        parameters: vec![parameter(CURSOR, cursor_type(ASYNCMY))],
        body: vec![return_(CURSOR)],
        ..Function::new(TYPED, TYPED_CURSOR)
    };
    vec![class(TYPED_CURSOR, [], [PROTOCOL.into()], methods), typed.into()]
}
