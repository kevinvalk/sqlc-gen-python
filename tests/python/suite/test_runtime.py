"""Every generated function of each example with a scenario (``scenario_<example>.py``), run on each of its targets:
every driver of the case's backend, on every server of its engine.

Every call is wrapped by `deep.checked`, so each argument and result must match its annotation exactly, and the run
fails if any public function was never called. Whatever its scenario, each target also proves what every caller relies
on:

- rows come back through the caller's connection, whose rows are dicts wherever its driver lets a caller choose
  (`connect`), so generated code reads them its own way;
- a stream reads exactly the rows its query's function returns, in order (`bind_api`);
- a `:one` without a row returns `None`, or raises with `raise_on_none`, and one with a second row raises: the scenario
  calls one of each through `no_row` and `two_rows`;
- the caller owns the transaction: no generated function commits, so once the caller rolled back, a connection of its
  own finds none of the rows the scenario wrote.
"""

import asyncio
import contextlib
import importlib
import sqlite3
import typing
from collections.abc import Callable
from decimal import Decimal
from pathlib import Path
from typing import Any
from uuid import uuid4

import pytest
import sqlalchemy
from examples import Target, targets
from psycopg.types.composite import CompositeInfo, register_composite
from servers import aw, database, tables_with_rows
from suite.api import bind_api, calls_every_function, connect

EXAMPLES = sorted(path.stem.removeprefix("scenario_") for path in Path(__file__).parent.glob("scenario_*.py"))


@pytest.mark.parametrize("target", targets(*EXAMPLES), ids=lambda target: target.id)
def test_scenario(target: Target, server: Callable[[str], sqlalchemy.URL]) -> None:
    scenario = importlib.import_module(f"suite.scenario_{target.case.example}")

    async def run(url: sqlalchemy.URL, called: set[str]) -> set[str]:
        async with connect(target, url) as session:
            api = bind_api(target, session, called)
            await scenario.scenario(api)
            return typing.cast("set[str]", api.proven)

    schema = target.case.schema_sql.read_text()
    with database(server(target.server), schema) as url, calls_every_function(target.case) as called:
        proven = asyncio.run(run(url, called))
        assert proven == {"no row", "two rows"}, f"the scenario proved only {sorted(proven)} of a `:one`"
        kept = tables_with_rows(url)
        assert kept == {}, f"a generated function committed: {kept} kept rows after the caller rolled back"


@pytest.mark.parametrize("target", targets("invoicing"), ids=lambda target: target.id)
def test_a_row_type_with_two_text_columns_swapped_fails_before_building_the_model(
    target: Target,
    server: Callable[[str], sqlalchemy.URL],
) -> None:
    # Both fields hold text, so even a model that validates every field would accept the wrong values.
    schema = target.case.schema_sql.read_text()
    schema += """
        ALTER TABLE customers RENAME name TO old_name;
        ALTER TABLE customers RENAME email TO name;
        ALTER TABLE customers RENAME old_name TO email;
    """

    async def run(url: sqlalchemy.URL) -> None:
        async with connect(target, url) as session:
            api = bind_api(target, session, set())
            await session.run("INSERT INTO customers (name, email) VALUES ('Ada', 'ada@example.org')")
            [(invoice_id,)] = await session.run(
                "INSERT INTO invoices (customer_id, number) SELECT id, 'one' FROM customers RETURNING id"
            )
            mismatch = "customers.*email.*name.*expected.*name.*email.*migrations"
            with pytest.raises(ValueError, match=mismatch):
                await api.invoices.get_invoice_document(id=invoice_id)

            if target.case.backend == "psycopg":
                # Another module generated against the old schema may already have registered its type.
                name = '"customers"'
                info = await aw(CompositeInfo.fetch(session.connection, name))
                info.regtype = name
                register_composite(info, session.connection, tuple)
                with pytest.raises(ValueError, match=mismatch):
                    await api.invoices.get_invoice_document(id=invoice_id)

    with database(server(target.server), schema) as url:
        asyncio.run(run(url))


def test_asyncpg_copyfrom_respects_insert_rules_and_the_callers_savepoint(
    server: Callable[[str], sqlalchemy.URL],
) -> None:
    (target,) = (
        target for target in targets("invoicing") if target.id == "invoicing_sqlalchemy_async-asyncpg-postgresql"
    )

    async def run(url: sqlalchemy.URL) -> None:
        async with connect(target, url) as session:
            line_items = bind_api(target, session, set()).line_items
            # An INSERT rule can write its rows while providing no RETURNING list.
            for statement in (
                "CREATE TEMP TABLE inserted (position integer CHECK (position > 0))",
                (
                    "CREATE TEMP VIEW line_items AS SELECT CAST(NULL AS uuid) AS invoice_id, position, "
                    "CAST(NULL AS text) AS description, CAST(0 AS numeric) AS quantity, "
                    "CAST(0 AS numeric) AS unit_price, CAST(0 AS numeric) AS vat_rate FROM inserted"
                ),
                (
                    "CREATE RULE import_line AS ON INSERT TO line_items "
                    "DO INSTEAD INSERT INTO inserted VALUES (NEW.position)"
                ),
            ):
                await session.run(statement)

            def line(position: int) -> Any:
                return line_items.CreateLineItemsParams(
                    invoice_id=uuid4(),
                    position=position,
                    description="rule",
                    quantity=Decimal(1),
                    unit_price=Decimal(1),
                    vat_rate=Decimal(0),
                )

            assert await line_items.create_line_items([]) == 0
            assert await line_items.create_line_items([line(1), line(2)]) == 2
            with pytest.raises(sqlalchemy.exc.IntegrityError):
                async with session.connection.begin_nested():
                    await line_items.create_line_items([line(3), line(-1)])
            assert await session.run("SELECT position FROM inserted ORDER BY position") == [(1,), (2,)]

    with database(server("postgresql"), target.case.schema_sql.read_text()) as url:
        asyncio.run(run(url))


def test_failed_execresult_closes_its_cursor() -> None:
    class ObservedConnection(sqlite3.Connection):
        opened: sqlite3.Cursor

        def cursor(self, *args: Any, **kwargs: Any) -> Any:
            self.opened = super().cursor(*args, **kwargs)
            return self.opened

    query = importlib.import_module("ledger_sqlite3.query")
    with contextlib.closing(sqlite3.connect(":memory:", factory=ObservedConnection)) as connection:
        with pytest.raises(sqlite3.OperationalError, match="no such table"):
            query.delete_entries(connection, account_id=1)
        with pytest.raises(sqlite3.ProgrammingError, match="closed cursor"):
            connection.opened.execute("SELECT 1")


def test_asyncmy_binds_a_large_unsigned_integer_as_signed_in_a_mariadb_bulk_insert(
    server: Callable[[str], sqlalchemy.URL],
) -> None:
    """The bug `scenario_billing` works around. Once this fails, asyncmy has fixed it (AGENTS.md, Workarounds)."""
    (target,) = (
        target for target in targets("billing") if target.id == "billing_pymysql_async-asyncmy_prepared-mariadb"
    )

    async def run(url: sqlalchemy.URL) -> None:
        async with connect(target, url) as session:
            query = bind_api(target, session, set()).query
            line = query.AddLineItemsParams(
                invoice_id=2**63 + 5, position=1, description="", quantity=Decimal(1), unit_price=Decimal(1)
            )
            assert await query.add_line_items(rows=[line]) == 1
            # MariaDB reads the id as a negative one, which `INSERT IGNORE` stores as the 0 it clamps that to.
            assert [item.invoice_id for item in await query.list_line_items(invoice_id=0)] == [0]

    with database(server("mariadb"), target.case.schema_sql.read_text()) as url:
        asyncio.run(run(url))
