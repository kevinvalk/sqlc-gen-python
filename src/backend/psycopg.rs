use ruff_python_ast as ast;

use super::dbapi::{Driver, Flavor};
use crate::api::models::Field;
use crate::python::vocabulary::{
    ANY, COMPOSITE_INFO, CONNECTION, INFO, JSON, JSONB, LOOKUP_ERROR, NAME, NAMES, PSYCOPG, RANGE, REGISTER_COMPOSITE,
    REGISTER_COMPOSITES, REGISTER_TYPES, REGISTERED, Symbol, TUPLE, TUPLE_ROW, TYPE_INFO, VALUES,
};
use crate::python::{
    Expression, Json, Type, assign, assign_to, each, ellipsis, expression, for_, if_, keyword, lambda, raise, string,
};

/// We run each statement on a raw cursor, as it takes PostgreSQL's own `$N` placeholders as sqlc writes them, and ask
/// for tuples whatever the connection's row factory.
pub const DRIVER: Driver = Driver {
    sync: Flavor {
        connection: || PSYCOPG.attr("Connection").index(ANY),
        closing: || cursor("RawCursor"),
        cursor: || cursor("RawCursor"),
        streaming: |name| server_cursor("RawServerCursor", name),
        cursor_type: || cursor_type("RawCursor"),
        untyped: false,
    },
    asynchronous: Flavor {
        connection: || PSYCOPG.attr("AsyncConnection").index(ANY),
        closing: || cursor("AsyncRawCursor"),
        cursor: || cursor("AsyncRawCursor"),
        streaming: |name| server_cursor("AsyncRawServerCursor", name),
        cursor_type: || cursor_type("AsyncRawCursor"),
        untyped: false,
    },
    placeholders: None,
    execute_counts: false,
    pipelines: true,
    bind,
    copies: true,
    plain_rows: None,
};

/// `psycopg.<class>(connection, row_factory=tuple_row)`
fn cursor(class: &str) -> ast::Expr {
    (PSYCOPG.attr(class)).call_with([CONNECTION.into()], [keyword("row_factory", TUPLE_ROW)])
}

/// `psycopg.<class>(connection, "<name>", row_factory=tuple_row)`, a cursor PostgreSQL holds, which psycopg fetches
/// from a page at a time. We name it after its stream, so one is open at a time per connection. Its `stream()` would
/// need no transaction, but holds the connection's lock between rows, so one left before its end blocks the connection
/// until it is garbage, and its stubs type it as an iterator that cannot be closed sooner.
fn server_cursor(class: &str, name: &str) -> ast::Expr {
    let name = cursor_name(name);
    (PSYCOPG.attr(class)).call_with([CONNECTION.into(), string(&name)], [keyword("row_factory", TUPLE_ROW)])
}

/// PostgreSQL cuts a name at 63 bytes with a notice, where the names of two streams may become one. So a longer name
/// is cut here, and ends with a hash of the whole of it.
fn cursor_name(stream: &str) -> String {
    const LIMIT: usize = 63; // NAMEDATALEN - 1
    if stream.len() <= LIMIT {
        return stream.into();
    }
    let hash = (stream.bytes()).fold(0x811c_9dc5_u32, |hash, byte| {
        (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193)
    });
    let end = (0..=LIMIT - 9)
        .rev()
        .find(|&end| stream.is_char_boundary(end))
        .unwrap_or(0);
    format!("{}_{hash:08x}", &stream[..end])
}

/// `psycopg.<class>[tuple[Any, ...]]`
fn cursor_type(class: &str) -> ast::Expr {
    let row = TUPLE.index_each(vec![ANY.into(), ellipsis()]);
    PSYCOPG.attr(class).index(row)
}

/// psycopg returns these as their text where asyncpg returns an object of its own (`tests/python/typemap_psycopg.py`).
pub(super) const TEXT: &[&str] = &[
    "hstore", "bit", "varbit", "point", "line", "lseg", "box", "path", "polygon", "circle", "cid", "xid", "xid8",
    "tid", "pg_lsn",
];

pub fn scalar_type(pg_type: &str) -> Option<Type> {
    if let Some((bound, _)) = super::range(pg_type) {
        return Some(Type::Library {
            annotation: RANGE.index(bound),
            sql_type: None,
        });
    }
    TEXT.contains(&pg_type).then_some(Type::STR)
}

/// We wrap a JSON parameter in psycopg's JSON type, as psycopg cannot tell it from any other `dict` or `list`. The
/// `None` of a nullable parameter stays SQL `NULL`. For a required scalar we wrap the whole document, including JSON
/// `null`.
fn bind(parameter: &Field, value: ast::Expr) -> ast::Expr {
    let wrapper = parameter.ty.element.json().map(|json| match json {
        Json::Json => JSON,
        Json::Jsonb => JSONB,
    });
    parameter.ty.bind(value, wrapper)
}

/// What psycopg registers a type as, and the function of generated code that does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Registration {
    /// The element of an array, which it then loads as a list
    /// (https://www.psycopg.org/psycopg3/docs/api/types.html#psycopg.types.TypeInfo.register).
    Array,
    /// A table's or view's row type, which it then loads as a tuple of its columns, each by its own type, where
    /// registered as only a type it loads as text (https://www.psycopg.org/psycopg3/docs/basic/pgtypes.html#composite-types-casting).
    Row,
}

impl Registration {
    pub fn function(self) -> Symbol {
        match self {
            Self::Array => REGISTER_TYPES,
            Self::Row => REGISTER_COMPOSITES,
        }
    }
}

/// `for name in names: ...`, registering each type of `names` that the psycopg connection `driver` has no loader for
/// yet, as `registration` says. We fetch it from the catalog first.
///
/// psycopg keys a registered type by its bare name, which a type of the same name in another schema may hold, and by
/// its `regtype`, the name PostgreSQL shows it by, which leaves out a schema on the search path. So we set `regtype` to
/// the quoted `name` PostgreSQL just resolved, and take a registered type as ours only where its `regtype` is that name.
///
/// NOTE: A connection keeps a type as it was registered, so after `ALTER TABLE` changes a table read as a row type,
/// a connection that read one before reads it with the old columns until it reconnects (`docs/reference.md`).
pub fn register_types(driver: ast::Expr, registration: Registration, asynchronous: bool) -> ast::Stmt {
    let registered = driver
        .clone()
        .attr("adapters")
        .attr("types")
        .attr("get")
        .call([NAME.into()]);
    let (info, register) = match registration {
        Registration::Array => (TYPE_INFO, INFO.attr("register").call([driver.clone()])),
        // We read a row by position, as psycopg's default factory is a namedtuple of the column names, which raises
        // for a column named as a keyword (`from`). A class there would also become how psycopg dumps all of its
        // instances on the connection.
        Registration::Row => (
            COMPOSITE_INFO,
            REGISTER_COMPOSITE.call([INFO.into(), driver.clone(), lambda(VALUES, VALUES)]),
        ),
    };
    let fetched = info.attr("fetch").call([driver, NAME.into()]).awaited(asynchronous);
    let unregistered = (REGISTERED.absent()).or(REGISTERED.attr("regtype").compare(ast::CmpOp::NotEq, NAME));
    for_(
        each(NAME, NAMES),
        vec![
            assign(REGISTERED, registered),
            if_(
                unregistered,
                vec![
                    assign(INFO, fetched),
                    if_(INFO.absent(), vec![raise(LOOKUP_ERROR.call([NAME.into()]))]),
                    assign_to(INFO.attr("regtype"), NAME),
                    expression(register),
                ],
            ),
        ],
    )
}
