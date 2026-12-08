import contextlib
import functools
from collections.abc import Callable, Iterator
from pathlib import Path

import pytest
import servers
import sqlalchemy

# A scenario is no test module, so pytest would not otherwise say what a failed assertion of one compared.
pytest.register_assert_rewrite(*(f"suite.{path.stem}" for path in Path(__file__).parent.glob("scenario_*.py")))


@pytest.fixture(scope="session")
def server() -> Iterator[Callable[[str], sqlalchemy.URL]]:
    """The URL of a server by its name, started the first time a test asks for it."""
    with contextlib.ExitStack() as stack:

        @functools.cache
        def started(name: str) -> sqlalchemy.URL:
            try:
                (url,) = stack.enter_context(servers.started(name))
            except SystemExit as error:  # We end the session once instead of failing every test
                pytest.exit(str(error), returncode=1)
            return url

        yield started


def pytest_sessionfinish(session: pytest.Session) -> None:
    # A proof that skipped a test, or expected one to fail, did not prove it, so we fail the run.
    reporter = session.config.pluginmanager.get_plugin("terminalreporter")
    assert reporter is not None, "the verdict needs the terminal reporter"
    unproven = [outcome for outcome in ("skipped", "xfailed", "xpassed") if reporter.stats.get(outcome)]
    if len(unproven) > 0 and session.exitstatus == pytest.ExitCode.OK:
        reporter.write("\n")  # Ends the progress line
        reporter.write_line(f"FAILED: a test was {unproven[0]}", red=True)
        session.exitstatus = pytest.ExitCode.TESTS_FAILED
