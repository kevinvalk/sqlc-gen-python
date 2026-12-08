"""The database servers the runtime proof runs on, and fresh databases on them.

A server is the one ``SQLC_TEST_<SERVER>_URL`` names (a SQLAlchemy URL such as ``mysql+pymysql://root:pw@host:3306/``),
which must run its image's version, else a throwaway container of that image. We never skip silently: without Docker and
without that variable, the program ends with an error. SQLite needs no server, so its databases are files in a temporary
directory.
"""

from __future__ import annotations

import contextlib
import inspect
import os
import secrets
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import time
from dataclasses import dataclass
from pathlib import Path
from typing import TYPE_CHECKING, Any

import psycopg
import pymysql
import sqlalchemy

if TYPE_CHECKING:
    from collections.abc import Iterator

READY_SECONDS = 120
# An image's init phase runs a temporary server, without networking on MySQL and MariaDB and only on a Unix socket on
# PostgreSQL, so the server is ready once connections succeed this many times in a row, a second apart.
READY_STREAK = 2


@dataclass(frozen=True)
class Container:
    image: str
    url: str  # The server's URL, with `{}` for the port Docker publishes `port` on
    port: int
    options: tuple[str, ...]  # Docker's
    arguments: tuple[str, ...]  # The server's own


MYSQL_ARGUMENTS = ("--skip-log-bin", "--innodb-flush-log-at-trx-commit=0")

CONTAINERS = {
    "postgresql": Container(
        "postgres:18",
        "postgresql+psycopg://postgres:sqlc@127.0.0.1:{}/postgres",
        5432,
        (
            "--env=POSTGRES_PASSWORD=sqlc",
            # A statement that needs more memory fails with SQLSTATE 53200 instead of the kernel killing the server, as
            # the runtime sweep draws values such as an array index of 10**8.
            f"--ulimit=data={2**30}",
        ),
        ("-c", "fsync=off", "-c", "synchronous_commit=off", "-c", "max_connections=200"),
    ),
    "mysql": Container(
        "mysql:8.4",  # The long-term support release
        "mysql+pymysql://root:sqlc@127.0.0.1:{}",
        3306,
        ("--env=MYSQL_ROOT_PASSWORD=sqlc",),
        MYSQL_ARGUMENTS,
    ),
    "mariadb": Container(
        "mariadb:11.4",  # A long-term support release, which we move by hand (.github/renovate.json5)
        "mysql+pymysql://root:sqlc@127.0.0.1:{}",
        3306,
        ("--env=MARIADB_ROOT_PASSWORD=sqlc",),
        MYSQL_ARGUMENTS,
    ),
}

# Selects the name of every table of the database a connection is on, by engine.
TABLES = {
    "postgresql": (
        "SELECT format('%I.%I', table_schema, table_name) FROM information_schema.tables"
        " WHERE table_type = 'BASE TABLE' AND table_schema NOT IN ('pg_catalog', 'information_schema')"
    ),
    "mysql": (
        "SELECT table_name FROM information_schema.tables WHERE table_type = 'BASE TABLE' AND table_schema = DATABASE()"
    ),
    "sqlite": "SELECT name FROM sqlite_schema WHERE type = 'table'",
}


def variable(server: str) -> str:
    return f"SQLC_TEST_{server.upper()}_URL"


@contextlib.contextmanager
def started(*names: str, image: str | None = None) -> Iterator[list[sqlalchemy.URL]]:
    """Yield the URL of each server of ``names`` (``sqlite`` or one of ``CONTAINERS``), valid for as long as the context
    lasts: the one its variable names when it is set, which must run the version of the image we would start, else a
    container of its image, or of ``image``.
    """
    # A server we are given is spoken to through the driver of the one we would start.
    found = {
        index: sqlalchemy.make_url(given).set(drivername=CONTAINERS[name].url.partition("://")[0])
        for index, name in enumerate(names)
        if name != "sqlite" and (given := os.environ.get(variable(name))) is not None
    }

    # One variable names capture's PostgreSQL and verify's, which differ, and a MySQL server passes for MariaDB, so a
    # proof on a server we are given could pass having proved nothing about the one it is meant for.
    for index, url in found.items():
        expected = image or CONTAINERS[names[index]].image
        running = version(url)
        is_expected_version = f"{running}.".startswith(f"{expected.partition(':')[2]}.")
        if not is_expected_version or ("mariadb" in running.lower()) != (names[index] == "mariadb"):
            sys.exit(f"{variable(names[index])} names a server of version {running}, not {expected}")

    wanted = {index: CONTAINERS[name] for index, name in enumerate(names) if name != "sqlite" and index not in found}

    with contextlib.ExitStack() as stack:
        if len(wanted) > 0:
            # We exit without Docker instead of skipping, as a proof that silently runs nothing proves nothing.
            docker = shutil.which("docker")
            if docker is None or subprocess.run([docker, "info"], capture_output=True, check=False).returncode != 0:
                needed = ", ".join(sorted({variable(names[index]) for index in wanted}))
                sys.exit(f"a database server is needed: start docker, or set {needed}")

            # We start every container before we wait for the first, as each takes seconds to start.
            container_names = {}
            for index, container in wanted.items():
                container_name = f"sqlc-gen-python-{secrets.token_hex(4)}"
                run = ["run", "--detach", "--rm", f"--publish=127.0.0.1::{container.port}", f"--name={container_name}"]
                arguments = [*container.options, image or container.image, *container.arguments]
                subprocess.run([docker, *run, *arguments], check=True, capture_output=True)
                stack.callback(
                    subprocess.run, [docker, "rm", "--force", "--volumes", container_name], capture_output=True
                )
                container_names[index] = container_name

            for index, container_name in container_names.items():
                port = f"{wanted[index].port}/tcp"
                published = subprocess.run(
                    [docker, "port", container_name, port], check=True, capture_output=True, text=True
                )
                url = sqlalchemy.make_url(wanted[index].url.format(published.stdout.splitlines()[0].rsplit(":", 1)[1]))
                wait_for(url)
                found[index] = url

        yield [found.get(index, sqlalchemy.make_url("sqlite://")) for index in range(len(names))]


def wait_for(url: sqlalchemy.URL) -> None:
    deadline = time.monotonic() + READY_SECONDS
    streak = 0
    while streak < READY_STREAK:
        if time.monotonic() > deadline:
            message = f"{url} not ready in {READY_SECONDS}s"
            raise TimeoutError(message)
        try:
            connect(url).close()
            streak += 1
        except (psycopg.OperationalError, pymysql.err.OperationalError):
            streak = 0
        time.sleep(1)


def connect(url: sqlalchemy.URL) -> Any:
    """A connection of the database's own driver that commits each statement. On a server it runs a script without
    parameters as one.
    """
    if url.get_backend_name() == "sqlite":
        return sqlite3.connect(url.database or "", isolation_level=None)
    if url.get_backend_name() == "postgresql":
        return psycopg.connect(conninfo(url), autocommit=True)
    return pymysql.connect(
        **mysql_arguments(url), autocommit=True, client_flag=pymysql.constants.CLIENT.MULTI_STATEMENTS
    )


def mysql_arguments(url: sqlalchemy.URL) -> dict[str, Any]:
    """What PyMySQL and asyncmy take for the server and database of ``url``."""
    return {
        "host": url.host,
        "port": url.port or 3306,
        "user": url.username,
        "password": url.password or "",
        "database": url.database,
    }


def conninfo(url: sqlalchemy.URL) -> str:
    return url.set(drivername="postgresql").render_as_string(hide_password=False)


class SchemaRejectedError(Exception):
    """The server does not accept a schema that sqlc did."""


@contextlib.contextmanager
def database(server: sqlalchemy.URL, schema: str) -> Iterator[sqlalchemy.URL]:
    """Yield the URL of a fresh database on ``server`` holding ``schema``, dropped afterwards."""
    name = f"sqlc_gen_python_{secrets.token_hex(6)}"
    if server.get_backend_name() == "sqlite":
        with tempfile.TemporaryDirectory() as directory:
            url = server.set(database=str(Path(directory) / f"{name}.sqlite"))
            with contextlib.closing(connect(url)) as connection:
                connection.executescript(schema)
            yield url
        return

    is_postgresql = server.get_backend_name() == "postgresql"
    with contextlib.closing(connect(server)) as administration:
        administration.cursor().execute(f"CREATE DATABASE {name}")
        # A statement or lock that hangs fails instead, so that a proof cannot stall.
        if is_postgresql:
            for setting in ("statement_timeout = '5s'", "lock_timeout = '1s'"):
                administration.cursor().execute(f"ALTER DATABASE {name} SET {setting}")

        url = server.set(database=name)
        try:
            try:
                with contextlib.closing(connect(url)) as connection:
                    cursor = connection.cursor()
                    cursor.execute(schema)
                    while cursor.nextset():  # MySQL reports a failed statement of a script only once it is reached
                        pass
            except (psycopg.Error, pymysql.err.Error) as error:
                message = f"schema: {' '.join(str(error).split())[:100]}"
                raise SchemaRejectedError(message) from error
            yield url
        finally:
            administration.cursor().execute(f"DROP DATABASE {name}" + " WITH (FORCE)" * is_postgresql)


def tables_with_rows(url: sqlalchemy.URL) -> dict[str, int]:
    """How many rows each table of the database at ``url`` holds that holds any, as a connection of its own sees it."""
    with contextlib.closing(connect(url)) as connection:
        cursor = connection.cursor()
        cursor.execute(TABLES[url.get_backend_name()])
        counts = {}
        for (table,) in cursor.fetchall():
            cursor.execute(f"SELECT count(*) FROM {table}")  # noqa: S608 -- a name the catalog gave
            counts[str(table)] = int(cursor.fetchone()[0])
        return {table: rows for table, rows in counts.items() if rows > 0}


def version(url: sqlalchemy.URL) -> str:
    """The server's version: ``18.1``, ``8.4.7`` or ``11.4.8-MariaDB-ubu2404``."""
    statement = "SHOW server_version" if url.get_backend_name() == "postgresql" else "SELECT VERSION()"
    with contextlib.closing(connect(url)) as connection:
        cursor = connection.cursor()
        cursor.execute(statement)
        return str(cursor.fetchone()[0]).split()[0]


async def aw(value: Any) -> Any:
    """Await ``value`` when an async API returned it, so that one scenario drives a sync and an async API alike."""
    return await value if inspect.isawaitable(value) else value
