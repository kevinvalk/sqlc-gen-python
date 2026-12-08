"""The golden cases: each ``codegen`` entry of each ``examples/*/sqlc.yaml``.

Beside an example's ``sqlc.yaml`` and SQL sits one directory per codegen ``out``, named for the case, holding what the
plugin generates. What sqlc sends the plugin for each example is captured in ``tests/sqlc/examples/<example>.json``
(``cargo xtask capture``). A golden case runs at runtime as its targets: each driver of its backend on each server of
its engine.
"""

from __future__ import annotations

from dataclasses import dataclass
from functools import cache
from pathlib import Path
from typing import Any

import yaml

ROOT = Path(__file__).resolve().parents[2]
EXAMPLES = ROOT / "examples"
REQUESTS = ROOT / "tests/sqlc/examples"


@dataclass(frozen=True)
class GoldenCase:
    name: str
    example: str
    engine: str
    options: dict[str, Any]

    @property
    def dir(self) -> Path:
        return EXAMPLES / self.example / self.name

    @property
    def request(self) -> Path:
        return REQUESTS / f"{self.example}.json"

    @property
    def backend(self) -> str:
        return str(self.options["backend"])

    @property
    def is_async(self) -> bool:
        return bool(self.options["async"])

    @property
    def models(self) -> str:
        """The module of the case's models: its own, or the one ``models.module`` names."""
        return str(self.options.get("models", {}).get("module", f"{self.name}.models"))

    @property
    def is_models_only(self) -> bool:
        return self.options.get("models", {}).get("only") is True

    @property
    def schema_sql(self) -> Path:
        return EXAMPLES / self.example / "schema.sql"


@cache
def golden_cases() -> tuple[GoldenCase, ...]:
    cases: list[GoldenCase] = []
    for configuration_path in sorted(EXAMPLES.glob("*/sqlc.yaml")):
        configuration: dict[str, Any] = yaml.safe_load(configuration_path.read_text())
        cases.extend(
            GoldenCase(codegen["out"], configuration_path.parent.name, package["engine"], codegen.get("options", {}))
            for package in configuration["sql"]
            for codegen in package.get("codegen", [])
        )
    return tuple(cases)


# The drivers each backend runs on, by engine and whether it is async: the `sqlalchemy` backend's as SQLAlchemy names
# them in a URL. A caller's asyncmy connection may keep statements prepared on the server, whose values then cross as
# binary instead of text, so the `pymysql` backend's coroutines also run on `asyncmy_prepared`.
DRIVERS: dict[tuple[str, str, bool], tuple[str, ...]] = {
    ("postgresql", "sqlalchemy", False): ("psycopg",),
    ("postgresql", "sqlalchemy", True): ("asyncpg", "psycopg"),
    ("postgresql", "psycopg", False): ("psycopg",),
    ("postgresql", "psycopg", True): ("psycopg",),
    ("mysql", "sqlalchemy", False): ("pymysql",),
    # NOTE: Not aiomysql, as aiomysql 0.3.2 cannot bind `bytes` on PyMySQL 1.2, which removed the
    # `escape_bytes_prefixed` it imports.
    ("mysql", "sqlalchemy", True): ("asyncmy",),
    ("mysql", "pymysql", False): ("pymysql",),
    ("mysql", "pymysql", True): ("asyncmy", "asyncmy_prepared"),
    ("sqlite", "sqlalchemy", False): ("pysqlite",),
    ("sqlite", "sqlalchemy", True): ("aiosqlite",),
    ("sqlite", "sqlite3", False): ("sqlite3",),
    ("sqlite", "sqlite3", True): ("aiosqlite",),
}
SERVERS = {"postgresql": ("postgresql",), "mysql": ("mysql", "mariadb"), "sqlite": ("sqlite",)}


@dataclass(frozen=True)
class Target:
    """A golden case run by one of its drivers on one server of its engine."""

    case: GoldenCase
    driver: str
    server: str

    @property
    def id(self) -> str:
        return f"{self.case.name}-{self.driver}-{self.server}"


def targets(*examples: str) -> list[Target]:
    return [
        Target(case, driver, server)
        for case in golden_cases()
        if case.example in examples and not case.is_models_only
        for driver in DRIVERS[case.engine, case.backend, case.is_async]
        for server in SERVERS[case.engine]
    ]
