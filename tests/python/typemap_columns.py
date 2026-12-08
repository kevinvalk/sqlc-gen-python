"""The type-truth probe of an engine whose types are a column's: MySQL, SQLite, and psycopg's own PostgreSQL types.

None of them casts a value to every type it stores, so each mapped type has a nullable column in the engine's example
(a Rust spec holds this), and that schema cannot have a column of a type outside the map or it would not generate. So
its columns are the map. Each edge of a column's type is stored by the database itself, alone in its row, and read
through every checked function of the case (``deep.checked``), so what sqlc types otherwise than a column (a comparison,
a cast) is held to its annotation as well. It is then bound back through the generated insert, and when the database
does not hold what it held before, the edge is **lossy** (MySQL prints a ``FLOAT`` to six digits): a property of the
database or the driver worth knowing, not a wrong annotation.
"""

from __future__ import annotations

import asyncio
import inspect
import typing
from dataclasses import dataclass
from typing import TYPE_CHECKING, Any

from examples import Target, golden_cases
from servers import aw, database
from suite.api import Session, bind_api, calls_every_function, connect, public_functions
from suite.deep import is_stream, strip_none
from typemap_probe import Probe, describe, raised, short

if TYPE_CHECKING:
    from collections.abc import Awaitable, Mapping
    from typing import TypeVar

    import sqlalchemy

    Value = TypeVar("Value")

# Every example has the same table of every type, with a generated query that reads its rows up to a limit and one that
# inserts a row.
CLEAR = "DELETE FROM scalars"
STORE = "INSERT INTO scalars ({}) VALUES ({})"
READ = "list_scalars"
WRITE = "add_scalars"


@dataclass(frozen=True)
class Driver:
    name: str  # As the document names it
    case: str  # The golden case whose generated code runs on this driver
    driver: str  # As `examples.DRIVERS` names it


@dataclass(frozen=True)
class Engine:
    example: str
    drivers: tuple[Driver, ...]
    edges: Mapping[str, tuple[str, ...]]  # SQL expressions at the edges of each declared type, as `columns` spells it
    setup: tuple[str, ...]  # The statements each session starts with
    columns: str  # Selects each column of the table in order, as its name and declared type
    # Selects what the row's column `{}` holds, as the database's own text that tells any two values apart. We show the
    # first value it selects.
    held: str


def probe(engine: Engine, server: str, url: sqlalchemy.URL) -> list[Probe]:
    """Probe every driver of ``engine`` on a database of the server ``server`` at ``url``."""
    probes: dict[str, Probe] = {}
    cases = {case.name: case for case in golden_cases() if case.example == engine.example}
    schema = next(iter(cases.values())).schema_sql.read_text()
    with database(url, schema) as database_url:
        for driver in engine.drivers:
            target = Target(cases[driver.case], driver.driver, server)
            asyncio.run(_drive(engine, target, driver.name, database_url, probes))
    return list(probes.values())


async def _drive(engine: Engine, target: Target, name: str, url: sqlalchemy.URL, probes: dict[str, Probe]) -> None:
    case = target.case
    with calls_every_function(case) as called:
        async with connect(target, url) as session:
            # We commit what the session starts with, so that rolling back an edge that raised keeps it.
            for statement in engine.setup:
                await session.run(statement)
            await aw(session.connection.commit())

            api = bind_api(target, session, called)
            hints = typing.get_type_hints(api.models.Scalar)
            columns = [(str(name), str(declared)) for name, declared in await session.run(engine.columns)]
            if [name for name, _ in columns] != list(hints):
                message = f"{case.name}: its model does not read the table of every type"
                raise LookupError(message)

            # We read each edge through every other query that reads the table too, and its stream with it.
            readers = [
                name
                for name, function in public_functions(case, "query").items()
                if len(inspect.signature(function).parameters) == 1 and not is_stream(function)
            ]
            stored = _Stored(engine, api.query, session, [name for name, _ in columns], readers)
            for column, declared in columns:
                annotation = strip_none(hints[column])[0]
                probe = probes.setdefault(declared, Probe(declared, annotation))
                probe.seen[name] = set()
                if probe.annotation != annotation:
                    wrong = f"MISMATCH: annotated {annotation} here, {probe.annotation} elsewhere"
                    probe.notes["annotation"][name] = wrong
                if declared not in engine.edges:
                    probe.notes["-"][name] = "MISMATCH: no edge values to probe"
                for edge in ("NULL", *engine.edges.get(declared, ())):
                    if (note := await stored.edge(probe.seen[name], column, edge)) != "":
                        probe.notes[edge][name] = note


@dataclass(frozen=True)
class _Stored:
    """The table on one connection: the case's checked queries of it, and the database's own word on what it holds."""

    engine: Engine
    query: Any
    session: Session
    columns: list[str]
    readers: list[str]

    async def edge(self, seen: set[str], column: str, edge: str) -> str:
        """Store one edge, read it and bind it back, and return what was notable (empty when nothing was)."""
        run = self.session.run
        await run(CLEAR)
        await run(STORE.format(column, edge))
        stored = await run(self.engine.held.format(column))
        rows, note = await self._observed(self._read(), "raises")
        if rows is None:
            return note
        (row,) = rows
        value = getattr(row, column)
        if value is None or edge == "NULL":
            null = (value is None) == (edge == "NULL")
            return "" if null else f"MISMATCH: {edge} read as {value!r}"
        seen.add(describe(value))

        await run(CLEAR)
        row = dict.fromkeys(self.columns) | {column: value}
        _, note = await self._observed(getattr(self.query, WRITE)(**row), "binding back raises")
        back = await run(self.engine.held.format(column))
        if note != "" or back == stored:
            return note
        return f"lossy: {short(stored[0][0])} comes back as {short(back[0][0])}"

    async def _read(self) -> list[Any]:
        for name in self.readers:
            await getattr(self.query, name)()

        # We ask for more than the one row there is, through the `integer` sqlc types a `LIMIT` with.
        rows: list[Any] = await getattr(self.query, READ)(limit=2)
        return rows

    async def _observed(self, call: Awaitable[Value], raising: str) -> tuple[Value | None, str]:
        """Await a checked call of generated code, and say how it failed: a mismatch on a value outside its annotation,
        or whatever its driver raised. A failed statement ends PostgreSQL's transaction, so we roll back after one.
        """
        try:
            return await call, ""
        except AssertionError as wrong:
            return None, f"MISMATCH: {wrong}"
        except Exception as error:  # noqa: BLE001 -- what a driver raises is the observation
            await aw(self.session.connection.rollback())
            return None, f"{raising} {raised(error)}"
