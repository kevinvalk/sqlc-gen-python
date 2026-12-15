use ruff_python_ast as ast;

use crate::api::models::Field;
use crate::python::vocabulary::{
    ACTUAL, ANY, CACHED, CHECK_COLUMNS, CHECKED_COMPOSITE, COMPOSITE_INFO, EXPECTED, INFO, ISINSTANCE, JSON, JSONB,
    LOOKUP_ERROR, MESSAGE, NAME, NAMES, RANGE, REGISTER_COMPOSITE, REGISTER_COMPOSITES, REGISTER_TYPES, ROW_COLUMNS,
    SEQUENCE, STR, Symbol, TUPLE, TYPE_ERROR, TYPE_INFO, TYPING, VALUE, VALUE_ERROR, VALUES,
};
use crate::python::{
    Expression, Function, Json, Type, assign, assign_to, each, ellipsis, expression, f_string, for_, forward, if_,
    lambda, none, parameter, raise, return_,
};

/// We name the server cursor after its stream, so one is open at a time per connection. With psycopg's stream()
/// instead, leaving a row unread could keep the connection locked until garbage collection.
///
/// PostgreSQL cuts a name at 63 bytes with a notice, where the names of two streams may become one. So a longer name
/// is cut here, and ends with a hash of the whole of it.
pub(super) fn cursor_name(stream: &str) -> String {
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
pub(super) fn bind(parameter: &Field, value: ast::Expr) -> ast::Expr {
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

/// We compare the SQL names in order, as even two fields of the same type can trade places after a missed migration.
pub fn check_columns() -> ast::Stmt {
    let message = f_string(
        [
            ("PostgreSQL row ", NAME.into()),
            (" has columns ", ACTUAL.into()),
            (", expected ", EXPECTED.into()),
        ],
        ". Check your migrations.",
    );
    Function {
        parameters: vec![
            parameter(NAME, STR),
            parameter(ACTUAL, TUPLE.index_each(vec![STR.into(), ellipsis()])),
        ],
        body: vec![
            assign(EXPECTED, ROW_COLUMNS.index(NAME)),
            if_(
                ACTUAL.compare(ast::CmpOp::NotEq, EXPECTED),
                vec![assign(MESSAGE, message), raise(VALUE_ERROR.call([MESSAGE.into()]))],
            ),
        ],
        ..Function::new(CHECK_COLUMNS, none())
    }
    .into()
}

/// asyncpg returns a Record with its own keys. psycopg returns a tuple we checked at registration.
pub fn checked_composite() -> ast::Stmt {
    let row = SEQUENCE.index(ANY);
    Function {
        parameters: vec![parameter(VALUE, ANY), parameter(NAME, STR)],
        body: vec![
            if_(
                ISINSTANCE.call([VALUE.into(), TUPLE.into()]).not_(),
                vec![expression(
                    CHECK_COLUMNS.call([NAME.into(), TUPLE.call([VALUE.attr("keys").call([])])]),
                )],
            ),
            return_(TYPING.attr("cast").call([forward(row.clone()), VALUE.into()])),
        ],
        ..Function::new(CHECKED_COMPOSITE, row)
    }
    .into()
}

/// psycopg keys a registered type by its bare name, which a type of the same name in another schema may hold, and by
/// its `regtype`, the name PostgreSQL shows it by. So we look a type up by its quoted, schema-qualified `name`, which
/// only we register it under, by setting `regtype` to it.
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
    let install = vec![assign_to(INFO.attr("regtype"), NAME), expression(register)];
    let missing = raise(LOOKUP_ERROR.call([NAME.into()]));
    match registration {
        Registration::Array => {
            let mut body = vec![assign(INFO, fetched), if_(INFO.absent(), vec![missing])];
            body.extend(install);
            for_(each(NAME, NAMES), vec![if_(registered.absent(), body)])
        }
        // Another module on the same connection may have registered a different version of the row type.
        Registration::Row => for_(
            each(NAME, NAMES),
            vec![
                assign(CACHED, registered),
                assign(INFO, CACHED),
                if_(
                    INFO.absent(),
                    vec![assign(INFO, fetched), if_(INFO.absent(), vec![missing])],
                ),
                if_(
                    ISINSTANCE.call([INFO.into(), COMPOSITE_INFO.into()]).not_(),
                    vec![raise(TYPE_ERROR.call([NAME.into()]))],
                ),
                expression(CHECK_COLUMNS.call([NAME.into(), INFO.attr("field_names")])),
                if_(CACHED.absent(), install),
            ],
        ),
    }
}
