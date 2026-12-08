import contextlib
import importlib
import inspect
import os
import pkgutil
import sqlite3
import sys
import typing
from collections.abc import AsyncIterator, Awaitable, Callable, Iterator
from dataclasses import dataclass
from pathlib import Path
from types import ModuleType, SimpleNamespace
from typing import Any

import aiosqlite
import asyncmy
import asyncmy.cursors
import psycopg
import pymysql
import pytest
import sqlalchemy
from examples import GoldenCase, Target, golden_cases
from psycopg.rows import dict_row, tuple_row
from servers import aw, conninfo, mysql_arguments
from sqlalchemy.ext.asyncio import create_async_engine
from suite.deep import checked, is_stream, same, streamed

# NOTE: `verify.py` points `SQLC_CASES` at a directory of `<case>/` it laid out (the golden cases as generated, or a
# copy with a planted bug). A case's options still come from its `sqlc.yaml` either way.
CASES = Path(os.environ["SQLC_CASES"]) if "SQLC_CASES" in os.environ else None

# Each case is a package named after it, in `CASES` or beside its example's SQL.
for path in [CASES] if CASES is not None else sorted({case.dir.parent for case in golden_cases()}):
    sys.path.insert(0, str(path))
sys.dont_write_bytecode = True  # We keep the golden cases free of __pycache__


@dataclass(frozen=True)
class Session:
    """A connection as a caller hands it to generated code, and a way to run SQL on it behind the API's back."""

    connection: Any
    run: Callable[[str], Awaitable[list[tuple[Any, ...]]]]


class _Dict(dict[str, Any]):
    """A SQLite row factory of the caller's. Not `sqlite3.Row`, which reads by position too and so would hide code that
    reads rows through it, and a class, as that is all aiosqlite's stubs take for one.
    """

    def __init__(self, cursor: sqlite3.Cursor, row: tuple[Any, ...]) -> None:
        names = (column[0] for column in cursor.description)
        super().__init__(zip(names, row, strict=True))


@contextlib.asynccontextmanager
async def connect(target: Target, url: sqlalchemy.URL) -> AsyncIterator[Session]:
    """Connect to the database at ``url`` as a caller of ``target`` would, with rows of the caller's own shape (dicts)
    wherever the driver lets a caller choose one, which generated code must not read rows through. We roll back after.
    """
    async with contextlib.AsyncExitStack() as stack:
        if target.case.backend == "sqlalchemy":
            url = url.set(drivername=f"{url.get_backend_name()}+{target.driver}")
            engine: Any = create_async_engine(url) if target.case.is_async else sqlalchemy.create_engine(url)
            stack.push_async_callback(lambda: aw(engine.dispose()))
            connection = await aw(engine.connect())
            stack.push_async_callback(lambda: aw(connection.close()))

            async def run(statement: str) -> list[tuple[Any, ...]]:
                result = await aw(connection.exec_driver_sql(statement))
                return [tuple(row) for row in result] if result.returns_rows else []

        elif target.driver == "psycopg":
            opening = psycopg.AsyncConnection.connect if target.case.is_async else psycopg.connect
            connection = await aw(opening(conninfo(url), row_factory=dict_row))
            stack.push_async_callback(lambda: aw(connection.close()))

            async def run(statement: str) -> list[tuple[Any, ...]]:
                cursor = await aw(connection.cursor(row_factory=tuple_row).execute(statement.encode()))
                return await aw(cursor.fetchall()) if cursor.description is not None else []

        elif target.driver == "pymysql":
            connection = pymysql.connect(**mysql_arguments(url), cursorclass=pymysql.cursors.DictCursor)
            stack.callback(connection.close)

            async def run(statement: str) -> list[tuple[Any, ...]]:
                with connection.cursor(pymysql.cursors.Cursor) as cursor:
                    cursor.execute(statement)
                    return list(cursor.fetchall())

        elif target.driver in {"asyncmy", "asyncmy_prepared"}:
            connection = await asyncmy.connect(
                **mysql_arguments(url),
                cursor_cls=asyncmy.cursors.DictCursor,
                # How many statements asyncmy keeps prepared on the server, as their values then cross as binary
                stmt_cache_size=8 if target.driver == "asyncmy_prepared" else 0,
            )
            stack.push_async_callback(connection.ensure_closed)

            async def run(statement: str) -> list[tuple[Any, ...]]:
                async with connection.cursor(asyncmy.cursors.Cursor) as cursor:
                    await cursor.execute(statement)
                    return list(await cursor.fetchall())

        else:
            assert url.database is not None, f"{target.id} needs a SQLite file"
            connection = (
                await aiosqlite.connect(url.database) if target.case.is_async else sqlite3.connect(url.database)
            )
            stack.push_async_callback(lambda: aw(connection.close()))
            connection.row_factory = _Dict

            async def run(statement: str) -> list[tuple[Any, ...]]:
                cursor = await aw(connection.cursor())
                cursor.row_factory = None
                await aw(cursor.execute(statement))
                return list(await aw(cursor.fetchall()))

        yield Session(connection, run)
        await aw(connection.rollback())


def module(case: GoldenCase, stem: str) -> ModuleType:
    return importlib.import_module(f"{case.name}.{stem}")


def query_modules(case: GoldenCase) -> list[str]:
    package = importlib.import_module(case.name)
    stems = {info.name for info in pkgutil.iter_modules(package.__path__)}
    return sorted(stems - {"models"})


def public_functions(case: GoldenCase, stem: str) -> dict[str, Any]:
    query_module = module(case, stem)
    return {
        name: function
        for name, function in inspect.getmembers(query_module, inspect.isfunction)
        if function.__module__ == query_module.__name__ and not name.startswith("_")
    }


def bind_api(target: Target, session: Session, called: set[str]) -> Any:
    """The case's API bound to the session's connection, so ``await api.<module>.<function>(...)`` runs a sync and an
    async case alike. Each function is checked by `deep.checked`, which records it in ``called``, and every module's
    other names (``api.<module>.<Row>``) and the package's ``models`` are there too.
    """
    case, connection = target.case, session.connection

    def bind(function: Any, stream: Any) -> Any:
        # A function with more parameters than `max_params` takes one record of them, so we build it from the
        # scenario's keywords.
        parameter = inspect.signature(function).parameters.get("params")
        record = None
        if parameter is not None and parameter.kind is parameter.POSITIONAL_OR_KEYWORD:
            record = typing.get_type_hints(function)["params"]
        function = checked(function, called)
        stream = None if stream is None else streamed(stream, called)

        async def call(*args: object, **kwargs: object) -> object:
            if record is not None:
                args, kwargs = (record(**kwargs),), {}
            result = await aw(function(connection, *args, **kwargs))

            # A stream reads the very rows its query's function returns, in order. asyncmy reads an unbuffered cursor's
            # rows as text even where it prepares statements, and MySQL writes a `FLOAT` as text to six digits.
            if stream is not None:
                rows = await aw(stream(connection, *args, **kwargs))
                assert same(rows, result, digits=6), f"{stream.__name__} read {rows!r}, not {result!r}"
            return result

        return call

    def opened(stream: Any) -> Any:
        # A stream to enter as it is, as the countdown proves it reads each row as it is iterated.
        def call(*args: object, **kwargs: object) -> object:
            called.add(f"{stream.__module__}.{stream.__qualname__}")
            return stream(connection, *args, **kwargs)

        return call

    modules = {}
    for stem in query_modules(case):
        public = public_functions(case, stem)
        bound = {
            name: opened(function) if is_stream(function) else bind(function, public.get(f"stream_{name}"))
            for name, function in public.items()
        }
        modules[stem] = SimpleNamespace(**{**vars(module(case, stem)), **bound})
    models = importlib.import_module(case.models)

    # What a `:one` raises: SQLAlchemy's errors, or those of the package's models.
    is_sqlalchemy = case.backend == "sqlalchemy"
    return SimpleNamespace(
        target=target,
        models=models,
        **modules,
        run=session.run,
        rollback=lambda: aw(connection.rollback()),
        pipeline=lambda: _pipeline(connection),
        raises=case.options.get("raise_on_none") is True,
        NoRow=sqlalchemy.exc.NoResultFound if is_sqlalchemy else models.NoRowError,
        MultipleRows=sqlalchemy.exc.MultipleResultsFound if is_sqlalchemy else models.MultipleRowsError,
        proven=set(),  # What `no_row` and `two_rows` proved
    )


@contextlib.asynccontextmanager
async def _pipeline(connection: object) -> AsyncIterator[None]:
    """A pipeline of the caller's on psycopg, as a count read in it must still be the statement's, though psycopg only
    counts one once the pipeline syncs.
    """
    if isinstance(connection, psycopg.AsyncConnection):
        async with connection.pipeline():
            yield
    elif isinstance(connection, psycopg.Connection):
        with connection.pipeline():
            yield
    else:
        yield


# What each database says as the countdown fails, through any driver
FAILED = "division by zero|malformed JSON|Invalid JSON text"


async def streams_lazily(api: Any, module: Any) -> None:
    """The countdown fails part of the way. Its function reads every row before it returns, so it never returns one,
    while its stream reads each row as it is iterated, and so the rows before. It runs last, as each failure rolls the
    transaction back.
    """
    with pytest.raises(Exception, match=FAILED):
        await module.countdown()
    await api.rollback()

    read: list[int] = []
    with pytest.raises(Exception, match=FAILED):
        await read_into(module.stream_countdown(), read)
    await api.rollback()
    assert len(read) > 0, "the stream read every row before it yielded one"


async def read_into(stream: object, read: list[int]) -> None:
    """Read a stream's rows into ``read`` one at a time, so those read before it fails are there."""
    if isinstance(stream, contextlib.AbstractAsyncContextManager):
        async with stream as rows:
            async for row in typing.cast("AsyncIterator[int]", rows):
                read.append(row)  # noqa: PERF401 -- a comprehension would lose the rows when the stream fails
    else:
        with typing.cast("contextlib.AbstractContextManager[Iterator[int]]", stream) as rows:
            for row in rows:
                read.append(row)  # noqa: PERF402 -- the same


async def no_row(api: Any, call: Awaitable[object]) -> None:
    """A `:one` without a row returns `None`, or raises with `raise_on_none`."""
    if api.raises:
        with pytest.raises(api.NoRow):
            await call
    else:
        assert await call is None
    api.proven.add("no row")


async def two_rows(api: Any, call: Awaitable[object]) -> None:
    """A `:one` with a second row raises, rather than return either."""
    with pytest.raises(api.MultipleRows):
        await call
    api.proven.add("two rows")


@contextlib.contextmanager
def calls_every_function(case: GoldenCase) -> Iterator[set[str]]:
    """The set each call of the case's API (``bind_api``) records its function in, which must hold every public function
    of the case once the block is done.
    """
    called: set[str] = set()
    yield called
    public = {
        f"{function.__module__}.{function.__qualname__}"
        for stem in query_modules(case)
        for function in public_functions(case, stem).values()
    }
    assert called == public, f"never called: {sorted(public - called)}"
