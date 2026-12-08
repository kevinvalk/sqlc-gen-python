"""PostgreSQL's part of the type-truth probe.

Every type in the generator's map (``TYPES`` in ``src/engine/postgresql/types.rs``) has a column in
``examples/pgtypes``, and an array column unless arrays of it are an error (a Rust spec holds this), and that schema
cannot have a column of a type outside the map or it would not generate. So its columns are the map. We select each of
``EDGES`` through psycopg and asyncpg, alone and inside arrays as deep as a column has, and the value must inhabit the
annotation exactly (``deep.check``) or the driver must raise. JSON is annotated ``object``, which every value inhabits,
so it must also be the decoded document. A table's row type reads its columns inside a row, so we read each edge there
too, where it must be what it is alone, unless asyncpg cannot decode the type inside a row (``ASYNCPG_TEXT_ONLY``), or
SQLAlchemy converts it (a range), as the generator refuses a row of either. We then bind the value back through the same driver, and when PostgreSQL does not read it
as the value it sent, the edge is **lossy** (``'1 mon'`` comes back as 30 days): a property of the driver worth knowing,
not a wrong annotation.
"""

from __future__ import annotations

import asyncio
import importlib
import json
import typing
from typing import Any

import sqlalchemy
from psycopg.types import TypeInfo
from psycopg.types.composite import CompositeInfo, register_composite
from sqlalchemy.ext.asyncio import create_async_engine

import servers
from examples import EXAMPLES
from pgvalues import EXTENSIONS, Pg, json_type, sqlalchemy_type, tables
from servers import aw, database
from suite.deep import failure, strip_none
from typemap_probe import Probe, Section, describe, raised, short, versions

SCHEMA = EXAMPLES / "pgtypes/schema.sql"
PGTYPES = "pgtypes_sqlalchemy"  # The generated models of that schema, whose annotations we hold every type to
# Each driver as the document names it, and as SQLAlchemy does.
DRIVERS = {"psycopg": "psycopg", "asyncpg": "asyncpg"}
TIMEZONE = "Europe/Amsterdam"  # Not UTC, as that would hide what a driver does with the session's TimeZone
# Keep in sync with `ASYNCPG_TEXT_ONLY` in src/engine/postgresql/types.rs, which refuses a row with a column of one.
ASYNCPG_TEXT_ONLY = {
    "citext", "hstore", "lquery", "ltree", "ltxtquery", "macaddr", "macaddr8", "money", "regclass", "tsvector",
}  # fmt: skip

# NULL, the extremes, NaN and infinities, empty and unicode values of each type, as SQL expressions.
EDGES: dict[str, tuple[str, ...]] = {
    "bool": ("true", "false"),
    "int2": ("-32768", "32767"),
    "int4": ("-2147483648", "2147483647"),
    "int8": ("-9223372036854775808", "9223372036854775807"),
    "oid": ("0", "4294967295"),
    "float4": ("'NaN'", "'Infinity'", "'-Infinity'", "'-0'", "'3.4028235e38'", "'1e-45'"),
    "float8": ("'NaN'", "'Infinity'", "'-Infinity'", "'-0'", "'1.7976931348623157e308'",
               "'5e-324'"),
    "numeric": ("'NaN'", "'Infinity'", "'-Infinity'", "'2.500'", "'-0.000000000000000000001'",
                "'123456789012345678901234567890.123456789'"),
    "money": ("'-92233720368547758.08'", "'92233720368547758.07'", "'0'"),
    "text": ("''", "'zażółć gęślą jaźń 🧾'", "E'tab\\t, newline\\n, quote '''",
             "repeat('x', 100000)"),
    "varchar": ("''", "'ünïcødé'"),
    "bpchar": ("''", "'ab  '"),
    "name": ("''", "repeat('é', 40)"),
    "citext": ("''", "'ÄÖü'"),
    "macaddr": ("'08:00:2b:01:02:03'", "'ff:ff:ff:ff:ff:ff'"),
    "macaddr8": ("'08:00:2b:01:02:03:04:05'",),
    "xml": ("''", "'<a>ü</a>'", "'text only'"),
    "tsvector": ("''", "'a fat cat'", "$$'quoted words':1A$$"),
    "bytea": ("''", r"'\x00ff'", ("(SELECT string_agg(set_byte('\\x00'::bytea, 0, i), "
              "''::bytea ORDER BY i) FROM generate_series(0, 255) i)")),
    "date": ("'0001-01-01'", "'9999-12-31'", "'2000-02-29'", "'infinity'", "'-infinity'",
             "'4713-01-01 BC'"),
    "time": ("'00:00'", "'23:59:59.999999'", "'24:00:00'"),
    "timetz": ("'00:00+15:59'", "'23:59:59.999999-15:59'", "'12:00:00+05:30:15'",
               "'24:00:00+00'"),
    "timestamp": ("'0001-01-01 00:00'", "'9999-12-31 23:59:59.999999'", "'infinity'",
                  "'-infinity'"),
    "timestamptz": ("'0001-01-01 00:00+00'", "'9999-12-31 23:59:59.999999+00'",
                    "'2026-03-29 02:30 Europe/Amsterdam'", "'infinity'", "'-infinity'"),
    "interval": ("'0'", "'1 microsecond'", "'1 mon'", "'1 year 2 mons 3 days 04:05:06.789'",
                 "'-178000000 years'"),
    "uuid": ("'00000000-0000-0000-0000-000000000000'",
             "'ffffffff-ffff-ffff-ffff-ffffffffffff'"),
    "json": ("'null'", "'[]'", "'\"ü\"'", "'{\"a\": [1, 2.5, true, null]}'",
             "'123456789012345678901234567890'", "'1e400'"),
    "jsonb": ("'null'", "'[]'", "'\"ü\"'", "'{\"a\": [1, 2.5, true, null]}'",
              "'123456789012345678901234567890'", "'1e400'"),
    "inet": ("'0.0.0.0'", "'255.255.255.255'", "'::'", "'::ffff:1.2.3.4'", "'10.0.0.1/8'",
             "'2001:db8::1/64'", "'192.168.0.0/24'"),
    "cidr": ("'0.0.0.0/0'", "'::/0'", "'10.0.0.0/8'", "'192.168.1.1/32'", "'2001:db8::/32'"),
    "hstore": ("''", "'a=>1, b=>NULL'", "'\"k y\"=>\"ü\"'"),
    "ltree": ("''", "'a.b.c'", "'Top.Science_1'"),
    "lquery": ("'*'", "'*.Science.*'", "'Top.*{0,2}.Astronomy|Astro*@'", "'!a.b'"),
    "ltxtquery": ("'a'", "'Europe & Russia*@ & !Transportation'"),
    "regclass": ("'pg_class'", "'pg_catalog.pg_type'"),
    "int4range": ("'empty'", "'[1,5)'", "'[1,5]'", "'(,5)'", "'[1,)'", "'(,)'",
                  "'[-2147483648,2147483647)'"),
    "int8range": ("'empty'", "'[1,5)'", "'(,)'", "'[-9223372036854775808,9223372036854775807)'"),
    "numrange": ("'empty'", "'[1.50,2.500)'", "'(,0]'", "'[-1e30,1e30]'"),
    "daterange": ("'empty'", "'[2024-01-01,2024-02-01)'", "'[0001-01-01,9999-12-31]'",
                  "'(,infinity)'"),
    "tsrange": ("'empty'", "'[2024-01-01 00:00,2024-01-02 00:00)'", "'(,)'"),
    "tstzrange": ("'empty'", "'[2024-01-01 00:00+00,2024-01-02 00:00+05:30)'", "'[2024-01-01,)'"),
}  # fmt: skip


# A type as PostgreSQL knows it, and what the probe records of it.
Typed = tuple[Pg, Probe]


def spelt(pg: Pg) -> str:
    """Spell the type as SQL names it: ``int4[]``."""
    return pg.name + "[]" * pg.dims


def row_type(pg: Pg) -> str:
    """The row type we read the type inside: of a column of it, and one more, as psycopg reads a row of one NULL column
    as a row of none (the generator refuses such a row).
    """
    return f'"row of {spelt(pg)}"'


def probe(server: sqlalchemy.URL) -> Section:
    """Probe every type of a column of the generated pgtypes models, at every array depth a column has.

    We leave enums out, as the runtime suite proves those.
    """
    models = importlib.import_module(f"{PGTYPES}.models")
    with database(server, SCHEMA.read_text()) as url:
        engine = sqlalchemy.create_engine(url.set(drivername="postgresql+psycopg"))
        with engine.connect() as connection:
            # On the database, so that every connection after this one has it too.
            connection.exec_driver_sql(f"ALTER DATABASE {url.database} SET timezone = '{TIMEZONE}'")
            connection.commit()

            annotations: dict[tuple[str, int], object] = {}
            for table in tables(connection, models):
                # Its types would otherwise go unprobed, and the verdict would stay ok!
                if table.model is None:
                    message = f"{PGTYPES}: no one model reads the table {table.sql}"
                    raise LookupError(message)

                hints = typing.get_type_hints(table.model).values()
                for column, hint in zip(table.columns, hints, strict=True):
                    if len(column.pg.labels) > 0:
                        continue
                    key = (column.pg.name, column.pg.dims)
                    annotation = strip_none(hint)[0]
                    if annotations.setdefault(key, annotation) != annotation:
                        message = f"{PGTYPES}: {column.pg.name} is annotated two ways"
                        raise LookupError(message)

            probes = [
                (pg, Probe(spelt(pg), annotation))
                for pg, annotation in (
                    (Pg(name, dims), annotation) for (name, dims), annotation in sorted(annotations.items())
                )
            ]
            for pg, _ in probes:
                connection.exec_driver_sql(f"CREATE TYPE {row_type(pg)} AS (v {spelt(pg)}, k int)")
            connection.commit()
        engine.dispose()
        for driver in DRIVERS:
            asyncio.run(_drive(url, driver, probes))

        # Only the server's major version, so that a patch release of the image does not change the document.
        major = servers.version(server).split(".", maxsplit=1)[0]
        return Section(
            "PostgreSQL",
            f"PostgreSQL {major}, session TimeZone {TIMEZONE}, with {versions('psycopg', 'asyncpg')}",
            tuple(DRIVERS),
            [probe for _, probe in probes],
        )


async def _drive(url: sqlalchemy.URL, driver: str, probes: list[Typed]) -> None:
    url = url.set(drivername=f"postgresql+{DRIVERS[driver]}")
    is_async = url.drivername != "postgresql+psycopg"
    engine: Any = create_async_engine(url) if is_async else sqlalchemy.create_engine(url)
    try:
        connection = await aw(engine.connect())
        if driver != "asyncpg":
            # As generated code registers them before it reads an array of one
            raw = (connection.sync_connection if is_async else connection).connection.driver_connection
            for name in EXTENSIONS:
                if (info := await aw(TypeInfo.fetch(raw, name))) is not None:
                    info.register(raw)
            # As generated code registers a row type, by position
            for pg, _ in probes:
                row = await aw(CompositeInfo.fetch(raw, row_type(pg)))
                register_composite(row, raw, lambda *values: values)
        for pg, probe in probes:
            probe.seen[driver] = set()
            if pg.name not in EDGES:
                probe.notes["-"][driver] = "MISMATCH: no edge values to probe"
            for edge, sql in expressions(pg):
                # asyncpg counts an empty item of such an array, but reading it never returns, so we note it unread.
                # Generated code on a backend that may run on asyncpg refuses these arrays.
                if driver == "asyncpg" and pg.dims > 0 and pg.name in EXTENSIONS and edge == "''":
                    probe.notes[edge][driver] = "corrupt: the empty item never returns"
                    continue
                if (note := await _edge(connection, (pg, probe), driver, edge, sql)) != "":
                    probe.notes[edge][driver] = note
        await aw(connection.close())
    finally:
        await aw(engine.dispose())


def expressions(pg: Pg) -> list[tuple[str, str]]:
    """Each edge of a type and the SQL that selects it, alone or in an array as deep as the type's.

    We probe NULL and empty arrays here. PostgreSQL also allows NULL elements.
    """

    def nested(sql: str) -> str:
        for _ in range(pg.dims):
            sql = f"ARRAY[{sql}]"
        return sql

    # A `\:` keeps SQLAlchemy from reading a colon in a literal as a bind.
    edges = [(edge, nested(f"({edge.replace(':', chr(92) + ':')})::{pg.name}")) for edge in EDGES.get(pg.name, ())]
    empty = [("{}", f"'{{}}'::{spelt(pg)}")] if pg.dims > 0 else []
    return [("NULL", f"NULL::{spelt(pg)}"), *empty, *edges]


async def _edge(connection: Any, probed: Typed, driver: str, edge: str, sql: str) -> str:
    """Select one edge, check it and bind it back, and return what was notable (empty when nothing was)."""
    pg, probe = probed

    # We also select JSON as the text of the document it holds.
    is_json = pg.name in {"json", "jsonb"}
    columns = f"{sql}, to_json({sql})::text" if is_json else sql
    transaction = await aw(connection.begin())
    try:
        # We read a range through SQLAlchemy's type, as the generated code does.
        text = sqlalchemy.text(f"SELECT {columns}")
        ranged = sqlalchemy_type(pg)
        typed = text if ranged is None else text.columns(sqlalchemy.column("v", ranged))
        try:
            result = await aw(connection.execute(typed))
            value, *document = result.one()
        except Exception as error:  # noqa: BLE001 -- what a driver raises is the observation
            return f"raises {raised(error)}"
        if (inside := await _inside_row(connection, pg, sql, value, driver)) != "":
            return inside
        if edge == "NULL":
            return "" if value is None else f"MISMATCH: NULL read as {value!r}"
        if value is not None:
            probe.seen[driver].add(describe(value))
        if wrong := failure(value, probe.annotation) or _undecoded(value, document):
            return f"MISMATCH: {wrong}"
        return await _round_trip(connection, pg, sql, value)
    finally:
        await aw(transaction.rollback())


async def _inside_row(connection: Any, pg: Pg, sql: str, alone: object, driver: str) -> str:
    """Read the edge inside a row, and return empty when it is what it is alone, or raises where we say it does."""
    savepoint = await aw(connection.begin_nested())
    try:
        row = (await aw(connection.execute(sqlalchemy.text(f"SELECT ROW({sql}, 0)::{row_type(pg)}")))).scalar_one()
        inside, raising = row[0], None
    except Exception as error:  # noqa: BLE001 -- what a driver raises is the observation
        await aw(savepoint.rollback())
        inside, raising = None, error
    else:
        await aw(savepoint.commit())

    text_only = driver == "asyncpg" and pg.name in ASYNCPG_TEXT_ONLY
    if text_only or sqlalchemy_type(pg) is not None:
        if text_only and raising is None:
            return f"MISMATCH: asyncpg reads it inside a row, so drop {pg.name} from ASYNCPG_TEXT_ONLY"
        return ""
    if raising is not None:
        return f"MISMATCH: inside a row raises {raised(raising)}"
    same = type(inside) is type(alone) and (repr(inside) == repr(alone) or inside == alone)
    return "" if same else f"MISMATCH: inside a row reads {inside!r}, alone {alone!r}"


def _undecoded(value: object, document: list[str]) -> str | None:
    """Say how a JSON value is not the ``document`` it holds, as ``object`` admits undecoded text as readily as the
    decoded document.
    """
    if len(document) <= 0:
        return None

    decoded = json.loads(document[0])
    # `1e400` decodes as infinity, which is only equal by `repr`!
    return None if repr(value) == repr(decoded) else f"{value!r} is not {decoded!r}"


async def _round_trip(connection: Any, pg: Pg, sql: str, value: object) -> str:
    """Bind ``value`` back, and return empty when PostgreSQL reads what it sent."""
    # We compare JSON as `jsonb`, as `json` keeps the text it was given verbatim.
    own = spelt(pg)
    text = own.replace("json", "jsonb") if pg.name == "json" else own
    cast = sqlalchemy.text(f"SELECT ({sql})::{text}::text, CAST(:v AS {own})::{text}::text")
    if pg.name in {"json", "jsonb"}:
        cast = cast.bindparams(sqlalchemy.bindparam("v", type_=json_type(pg)))
    elif (ranged := sqlalchemy_type(pg)) is not None:
        cast = cast.bindparams(sqlalchemy.bindparam("v", type_=ranged))
    try:
        sent, back = (await aw(connection.execute(cast, {"v": value}))).one()
    except Exception as error:  # noqa: BLE001 -- what a driver raises is the observation
        return f"binding back raises {raised(error)}"
    return "" if sent == back else f"lossy: {short(sent)} comes back as {short(back)}"
