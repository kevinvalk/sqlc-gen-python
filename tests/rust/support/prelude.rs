use ruff_python_ast::Stmt;
use ruff_python_parser::parse_module;
use sqlc_gen_python::backend::Backend;

/// What a query module of `backend` may define before its own statements, in their order: the reader of an array, and
/// the backend's own. We pin it here rather than ask the generator, so that a change to any of it fails a check and is
/// read, and only then copied here.
pub(super) fn definitions(backend: Backend, asynchronous: bool) -> Vec<Stmt> {
    let own = match (backend, asynchronous) {
        (Backend::SqlAlchemy, false) => SQLALCHEMY,
        (Backend::SqlAlchemy, true) => SQLALCHEMY_ASYNC,
        (Backend::Psycopg, false) => PSYCOPG,
        (Backend::Psycopg, true) => PSYCOPG_ASYNC,
        (Backend::Sqlite3, _) => "",
        (Backend::Pymysql, false) => PYMYSQL,
        (Backend::Pymysql, true) => ASYNCMY,
    };
    let columns = match backend {
        Backend::SqlAlchemy | Backend::Psycopg => CHECK_COLUMNS,
        Backend::Pymysql | Backend::Sqlite3 => "",
    };
    let parsed = parse_module(&format!("{CHECKED_ARRAY}\n{columns}\n{own}")).expect("pinned Python");
    parsed.into_syntax().body.into_iter().collect()
}

/// PostgreSQL holds no array to the dimensions its column declares, so we check them as we read it.
const CHECKED_ARRAY: &str = r#"
def _checked_array(value: object, dimensions: int, *, list_leaves: bool = False) -> list[Any]:
    if isinstance(value, list):
        items = typing.cast("list[object]", value)
        if dimensions != 1:
            for child in items:
                _checked_array(child, dimensions - 1, list_leaves=list_leaves)
            return items
        if list_leaves or len(items) <= 0 or not isinstance(items[0], list):
            return items
    message = "PostgreSQL returned an array with a different number of dimensions than declared"
    raise TypeError(message)
"#;

const CHECK_COLUMNS: &str = r#"
def _check_columns(name: str, actual: tuple[str, ...]) -> None:
    expected = _ROW_COLUMNS[name]
    if actual != expected:
        message = f"PostgreSQL row {name} has columns {actual}, expected {expected}. Check your migrations."
        raise ValueError(message)
"#;

const SQLALCHEMY: &str = r#"
def _register_types(connection: sqlalchemy.Connection, *names: str) -> None:
    if connection.dialect.driver == "psycopg":
        driver = typing.cast("psycopg.Connection[Any]", connection.connection.driver_connection)
        for name in names:
            if driver.adapters.types.get(name) is None:
                info = TypeInfo.fetch(driver, name)
                if info is None:
                    raise LookupError(name)
                info.regtype = name
                info.register(driver)

def _register_composites(connection: sqlalchemy.Connection, *names: str) -> None:
    if connection.dialect.driver == "psycopg":
        driver = typing.cast("psycopg.Connection[Any]", connection.connection.driver_connection)
        for name in names:
            cached = driver.adapters.types.get(name)
            info = cached
            if info is None:
                info = CompositeInfo.fetch(driver, name)
                if info is None:
                    raise LookupError(name)
            if not isinstance(info, CompositeInfo):
                raise TypeError(name)
            _check_columns(name, info.field_names)
            if cached is None:
                info.regtype = name
                register_composite(info, driver, lambda *values: values)
"#;

const SQLALCHEMY_ASYNC: &str = r#"
def _checked_composite(value: Any, name: str) -> Sequence[Any]:
    if not isinstance(value, tuple):
        _check_columns(name, tuple(value.keys()))
    return typing.cast("Sequence[Any]", value)

async def _register_types(connection: AsyncConnection, *names: str) -> None:
    if connection.dialect.driver == "psycopg":
        driver = typing.cast("psycopg.AsyncConnection[Any]", (await connection.get_raw_connection()).driver_connection)
        for name in names:
            if driver.adapters.types.get(name) is None:
                info = await TypeInfo.fetch(driver, name)
                if info is None:
                    raise LookupError(name)
                info.regtype = name
                info.register(driver)

async def _register_composites(connection: AsyncConnection, *names: str) -> None:
    if connection.dialect.driver == "psycopg":
        driver = typing.cast("psycopg.AsyncConnection[Any]", (await connection.get_raw_connection()).driver_connection)
        for name in names:
            cached = driver.adapters.types.get(name)
            info = cached
            if info is None:
                info = await CompositeInfo.fetch(driver, name)
                if info is None:
                    raise LookupError(name)
            if not isinstance(info, CompositeInfo):
                raise TypeError(name)
            _check_columns(name, info.field_names)
            if cached is None:
                info.regtype = name
                register_composite(info, driver, lambda *values: values)
"#;

const PSYCOPG: &str = r#"
def _register_types(connection: psycopg.Connection[Any], *names: str) -> None:
    for name in names:
        if connection.adapters.types.get(name) is None:
            info = TypeInfo.fetch(connection, name)
            if info is None:
                raise LookupError(name)
            info.regtype = name
            info.register(connection)

def _register_composites(connection: psycopg.Connection[Any], *names: str) -> None:
    for name in names:
        cached = connection.adapters.types.get(name)
        info = cached
        if info is None:
            info = CompositeInfo.fetch(connection, name)
            if info is None:
                raise LookupError(name)
        if not isinstance(info, CompositeInfo):
            raise TypeError(name)
        _check_columns(name, info.field_names)
        if cached is None:
            info.regtype = name
            register_composite(info, connection, lambda *values: values)
"#;

const PSYCOPG_ASYNC: &str = r#"
async def _register_types(connection: psycopg.AsyncConnection[Any], *names: str) -> None:
    for name in names:
        if connection.adapters.types.get(name) is None:
            info = await TypeInfo.fetch(connection, name)
            if info is None:
                raise LookupError(name)
            info.regtype = name
            info.register(connection)

async def _register_composites(connection: psycopg.AsyncConnection[Any], *names: str) -> None:
    for name in names:
        cached = connection.adapters.types.get(name)
        info = cached
        if info is None:
            info = await CompositeInfo.fetch(connection, name)
            if info is None:
                raise LookupError(name)
        if not isinstance(info, CompositeInfo):
            raise TypeError(name)
        _check_columns(name, info.field_names)
        if cached is None:
            info.regtype = name
            register_composite(info, connection, lambda *values: values)
"#;

/// PyMySQL's connection is generic in its stubs only, so we name it once for a type checker and once for Python.
const PYMYSQL: &str = r#"
if typing.TYPE_CHECKING:
    _Connection = pymysql.Connection[Any]
else:
    _Connection = pymysql.Connection
"#;

/// NOTE: This is a workaround for asyncmy's stubs, and the "Workarounds" of AGENTS.md say when and how it goes.
const ASYNCMY: &str = r#"
class _Cursor(typing.Protocol):
    async def execute(self, query: str, args: Sequence[Any] | None = None) -> int: ...
    async def executemany(self, query: str, args: Sequence[Sequence[Any]]) -> int | None: ...
    async def fetchmany(self, size: int) -> Sequence[Sequence[Any]]: ...
    def __aiter__(self) -> AsyncIterator[Sequence[Any]]: ...

def _typed(cursor: asyncmy.cursors.Cursor) -> _Cursor:
    return cursor
"#;
