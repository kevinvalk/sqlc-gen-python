"""Run other projects' sqlc queries through the WASM plugin and check the generated Python on a real database.

From ``tests/python``, after ``cargo wasm``::

    uv run --locked python -m suite.downstream.replay --server sqlite

``projects.tsv`` beside this file pins each project: its repository and revision, the sqlc entry, and the scenario of
``scenarios.py`` that calls its functions. An entry without a scenario did not generate, and its ``detail`` says why.
We fetch each revision from GitHub into ``target/downstream``, so a run needs the network, and for all but SQLite
Docker or the servers ``servers.py`` takes from the environment.
"""

from __future__ import annotations

import argparse
import asyncio
import csv
import fnmatch
import hashlib
import importlib
import inspect
import json
import os
import posixpath
import re
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import tomllib
import types
from contextlib import asynccontextmanager
from pathlib import Path
from typing import TYPE_CHECKING, Any

import servers
import sqlalchemy
import yaml
from examples import DRIVERS, GoldenCase, Target
from servers import aw
from suite.api import connect
from suite.deep import checked, is_stream, same, streamed
from suite.downstream import scenarios

ROOT = Path(__file__).resolve().parents[4]

if TYPE_CHECKING:
    from collections.abc import AsyncIterator, Callable

    from sqlalchemy.engine import URL, Engine

WORK = ROOT / "target/downstream"
LEDGER = Path(__file__).with_name("projects.tsv")
DRIVER = {"sqlite": "sqlite3", "postgresql": "psycopg", "mysql": "pymysql"}
# The casts the plugin asks for, by scenario
CASTS = {
    # The leaderboard reads `ROW_NUMBER() ... AS rn` from a subquery, a type sqlc cannot establish
    "rankings": (b"    tasks_created,\n    rn\nFROM (", b"    tasks_created,\n    CAST(rn AS UNSIGNED) AS rn\nFROM ("),
    # sqlc types the parameter as the datetime that the column is
    "bookings": (b"DATE(datetime) = ?", b"DATE(datetime) = CAST(sqlc.arg(date) AS DATE)"),
}


def git(repository: Path, *args: str) -> bytes:
    return subprocess.check_output(["git", "-C", repository, *args])


def checkout(row: dict[str, str], sources: Path | None) -> Path:
    name, pin = row["repository"], row["revision"]
    if sources is not None:
        repository = sources / name
        git(repository, "cat-file", "-e", pin + "^{commit}")
        return repository
    repository = WORK / "sources" / name / pin
    if not repository.exists():
        repository.parent.mkdir(parents=True, exist_ok=True)
        # Publish only a complete pin so MySQL and MariaDB can start their first runs together.
        with tempfile.TemporaryDirectory(dir=repository.parent) as temp:
            stage = Path(temp) / "source"
            stage.mkdir()
            git(stage, "init", "--quiet", "--bare")
            git(stage, "remote", "add", "origin", f"https://github.com/{name}.git")
            git(stage, "config", "remote.origin.promisor", "true")
            git(stage, "config", "remote.origin.partialclonefilter", "blob:none")
            git(stage, "fetch", "--quiet", "--depth=1", "--filter=blob:none", "origin", pin)
            try:
                stage.rename(repository)
            except OSError:
                if not repository.is_dir():
                    raise
    return repository


def generate(row: dict[str, str], repository: Path, work: Path, sqlc: Path, wasm: Path) -> tuple[Path, str]:
    pin = row["revision"]
    configuration = Path(row["configuration"])
    config = yaml.safe_load(git(repository, "show", f"{pin}:{configuration.as_posix()}"))
    original = (config.get("sql") or config["packages"])[int(row["entry"]) - 1]
    engine = row["engine"]
    assert original["engine"] == engine
    listed = git(repository, "ls-tree", "-rz", "--name-only", pin).split(b"\0")
    paths = [path.decode() for path in listed if path.endswith(b".sql")]
    entry: dict[str, object] = {"engine": engine}
    schema = []
    for field in ("schema", "queries"):
        inputs = original[field]
        files = []
        for reference in [inputs] if isinstance(inputs, str) else inputs:
            pattern = posixpath.normpath(posixpath.join(configuration.parent.as_posix(), reference))
            matches = sorted(
                path for path in paths if fnmatch.fnmatchcase(path, pattern) or path.startswith(pattern + "/")
            )
            if len(matches) <= 0:
                message = f"No pinned SQL matches {pattern}"
                raise ValueError(message)
            files.extend(matches)
        files = list(dict.fromkeys(files))
        entry[field] = files
        for filename in files:
            destination = work / filename
            destination.parent.mkdir(parents=True, exist_ok=True)
            data = git(repository, "show", f"{pin}:{filename}")
            if field == "queries" and row["scenario"] in CASTS:
                before, after = CASTS[row["scenario"]]
                assert data.count(before) <= 1
                data = data.replace(before, after)
            destination.write_bytes(data)
            if field != "schema" or filename.endswith(".down.sql"):
                continue
            ddl = data.decode()
            if re.search(r"(?m)^-- name:", ddl):
                continue
            ddl = re.split(r"(?im)^\s*--\s*(?:\+goose\s+Down|migrate:down|\+migrate\s+Down)\b", ddl)[0]
            # Each profile already owns a database. Deployment-level USE must never redirect it.
            ddl = re.sub(r"(?im)^\s*(?:CREATE DATABASE|USE)\s+[^;]+;", "", ddl)
            if row["scenario"] == "blog":
                # The published dump restores session variables whose values it never saves.
                ddl = re.sub(r"(?im)^/\*!\d+ SET \w+=@OLD_\w+ \*/;\s*$", "", ddl)
            schema.append(ddl)
    profiles = work / "output"
    entry["codegen"] = [
        {
            "plugin": "python",
            "out": f"output/{backend}_{mode}",
            "options": {"backend": backend, "async": mode == "async"},
        }
        for backend in [DRIVER[engine], "sqlalchemy"]
        for mode in ["sync", "async"]
    ]
    plugin = {
        "name": "python",
        "wasm": {
            "url": wasm.as_uri(),
            "sha256": hashlib.sha256(wasm.read_bytes()).hexdigest(),
        },
    }
    (work / "sqlc.json").write_text(json.dumps({"version": "2", "plugins": [plugin], "sql": [entry]}))
    subprocess.run(
        [sqlc, "generate", "-f", "sqlc.json"],
        cwd=work,
        check=True,
        env={**os.environ, "SQLCCACHE": str(WORK / "sqlc-cache")},
    )
    return profiles, "\n".join(schema)


def functions(package: Path) -> dict[str, Callable[..., Any]]:
    # Two projects may both generate query.py and models.py in the same process.
    name = "downstream_" + hashlib.sha256(str(package).encode()).hexdigest()[:16]
    namespace = types.ModuleType(name)
    namespace.__path__ = [str(package)]
    sys.modules[name] = namespace
    found: dict[str, Callable[..., Any]] = {}
    for path in package.glob("*.py"):
        if path.name == "models.py":
            continue
        module = importlib.import_module(f"{name}.{path.stem}")
        for function in vars(module).values():
            if not inspect.isfunction(function) or function.__module__ != module.__name__:
                continue
            if function.__name__.startswith("_"):
                continue
            if function.__name__ in found:
                message = f"Ambiguous function {function.__name__}"
                raise ValueError(message)
            found[function.__name__] = function
    return found


class Queries:
    def __init__(self, connection: Any, reference: Engine, package: Path) -> None:
        self.connection = connection
        self.reference = reference
        self.calls: list[str] = []
        self.in_transaction = False
        found = functions(package)
        self.functions = {name: checked(function, set()) for name, function in found.items() if not is_stream(function)}
        self.streams = {
            name: streamed(found[f"stream_{name}"], set()) for name in self.functions if f"stream_{name}" in found
        }

    def sql(self, statement: str, params: tuple[object, ...] = ()) -> list[tuple[Any, ...]]:
        with self.reference.begin() as connection:
            result = connection.exec_driver_sql(statement, params)
            return [tuple(row) for row in result] if result.returns_rows else []

    @asynccontextmanager
    async def rollback(self) -> AsyncIterator[None]:
        self.in_transaction = True
        try:
            yield
        finally:
            await aw(self.connection.rollback())
            self.in_transaction = False

    async def call(self, name: str, /, **arguments: Any) -> Any:
        value = await self.functions[name](self.connection, **arguments)
        if hasattr(value, "rowcount") and hasattr(value, "close"):
            assert value.rowcount >= 0
            await aw(value.close())
        if (stream := self.streams.get(name)) is not None:
            assert same(await aw(stream(self.connection, **arguments)), value), name
            self.calls.append("stream_" + name)
        if not self.in_transaction:
            await aw(self.connection.commit())
        self.calls.append(name)
        return value


async def exercise(row: dict[str, str], server: str, url: URL, profile: Path) -> list[str]:
    backend, mode = profile.name.split("_")
    engine, is_async = row["engine"], mode == "async"
    # We call a profile as we call the golden case of its options, on its backend's first driver.
    case = GoldenCase(profile.name, row["repository"], engine, {"backend": backend, "async": is_async})
    target = Target(case, DRIVERS[engine, backend, is_async][0], server)
    reference = sqlalchemy.create_engine(url)
    try:
        async with connect(target, url) as session:
            queries = Queries(session.connection, reference, profile)
            await getattr(scenarios, row["scenario"])(queries)
            return queries.calls
    finally:
        reference.dispose()


def main() -> None:
    pinned = tomllib.loads((ROOT / ".prototools").read_text())["sqlc"]
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--server", choices=("mysql", "mariadb", "sqlite", "postgresql"), required=True)
    parser.add_argument("--project", help="limit the run to one owner/repository")
    parser.add_argument(
        "--sources",
        type=Path,
        help="local Git checkouts in OWNER/REPOSITORY directories",
    )
    captured = ROOT / f"target/capture/v{pinned}/bin/sqlc"
    parser.add_argument(
        "--sqlc",
        type=Path,
        default=captured if captured.is_file() else Path(shutil.which("sqlc") or captured),
        help="the sqlc to run: by default the one `cargo xtask capture` keeps, else `sqlc` on PATH",
    )
    parser.add_argument(
        "--wasm",
        type=Path,
        default=ROOT / "target/wasm32-wasip1/release/sqlc-gen-python.wasm",
        help="the plugin: by default what `cargo wasm` builds",
    )
    args = parser.parse_args()
    if not __debug__:
        parser.error("run Python with assertions enabled")
    if not args.wasm.is_file() or not args.sqlc.is_file():
        parser.error("build the WASM with cargo wasm and supply a sqlc executable with --sqlc")
    engine = "mysql" if args.server == "mariadb" else args.server
    with LEDGER.open() as ledger:
        rows = [
            row
            for row in csv.DictReader(ledger, delimiter="\t")
            if row["engine"] == engine
            and row["scenario"] != ""
            and (args.project is None or row["repository"] == args.project)
        ]
    if len(rows) <= 0:
        parser.error("no recorded workload matches that project and server")
    WORK.mkdir(parents=True, exist_ok=True)
    with servers.started(args.server) as (server,):
        version = sqlite3.sqlite_version if engine == "sqlite" else servers.version(server)
        print(f"{args.server} {version}", flush=True)
        for row in rows:
            repository = checkout(row, args.sources)
            with tempfile.TemporaryDirectory(dir=WORK) as temp:
                profiles, ddl = generate(row, repository, Path(temp), args.sqlc.resolve(), args.wasm.resolve())
                for profile in sorted(profiles.iterdir()):
                    with servers.database(server, ddl) as url:
                        calls = asyncio.run(exercise(row, args.server, url, profile))
                    print(
                        row["repository"],
                        row["scenario"],
                        profile.name,
                        len(calls),
                        "calls passed",
                        flush=True,
                    )


if __name__ == "__main__":
    main()
