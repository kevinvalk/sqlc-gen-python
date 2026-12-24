import contextlib
import datetime as dt
import json
from collections.abc import Awaitable, Callable
from decimal import Decimal
from typing import Any

import pytest
from suite.api import no_row, streams_lazily, two_rows

# Characters PyMySQL's `%` formatting, SQLAlchemy's `:name` binds or a careless generator could misread.
AWKWARD = 'it\'s "quoted" \\ :name %s %(x)s %% ? /*SLICE:ids*/?'
FIRST_ID = 2**63 + 5  # Beyond a signed BIGINT, so we see an unsigned id is read as itself


async def scenario(api: Any) -> None:  # noqa: PLR0915
    models, query = api.models, api.query

    # The ids start where only an unsigned BIGINT holds them. But not the invoices' on asyncmy with prepared statements
    # on MariaDB, whose bulk insert binds such an id as a signed one (AGENTS.md, Workarounds).
    is_bulk_insert_signed = (api.target.driver, api.target.server) == ("asyncmy_prepared", "mariadb")
    for table in ("customers",) if is_bulk_insert_signed else ("customers", "invoices"):
        await api.run(f"ALTER TABLE {table} AUTO_INCREMENT = {FIRST_ID}")

    metadata = '{"vip": true, "note": "50%: \'ok\'"}'
    acme = await query.create_customer(
        name=AWKWARD,
        email=None,
        vip=True,
        preferred_method=models.CustomersPreferredMethod.BANK_TRANSFER,
        metadata=metadata,
    )
    assert acme >= FIRST_ID
    customer = await query.get_customer(id=acme)
    assert (customer.id, customer.name, customer.email) == (acme, AWKWARD, None)
    assert customer.vip is True
    assert customer.preferred_method is models.CustomersPreferredMethod.BANK_TRANSFER
    # MySQL stores JSON normalised: the same document, not the same text.
    assert customer.metadata is not None
    assert json.loads(customer.metadata) == json.loads(metadata)
    assert customer.created_at.tzinfo is None
    await no_row(api, query.get_customer(id=acme + 1000))
    quoted = await query.get_quoted_text(id=acme)
    assert (quoted.triple_quotes, quoted.backslash, quoted.name) == ('"""', "\\ %s :x", AWKWARD)

    bare = await query.create_customer(
        name="x:test",
        email="x@example.com",
        vip=False,
        preferred_method=None,
        metadata=None,
    )
    assert (await query.compare_email(id=acme)).empty_email is None
    assert (await query.compare_email(id=bare)).empty_email is False
    assert bare == acme + 1
    assert (await query.get_customer(id=bare)).vip is False

    # One name for two customers: a `:one` must not pick either.
    assert (await query.find_customer_by_name(name=AWKWARD)).id == acme
    twin = await query.create_customer(
        name=AWKWARD,
        email="twin@example.com",
        vip=False,
        preferred_method=None,
        metadata=None,
    )
    await two_rows(api, query.find_customer_by_name(name=AWKWARD))
    await no_row(api, query.find_customer_by_name(name="nobody"))

    # One parameter, used twice; the literal `%:test%` excludes `x:test`.
    found = await query.search_customers(pattern="%example.com")
    assert [(r.id, r.name) for r in found] == [(twin, AWKWARD)]
    assert sorted(r.id for r in await query.search_customers(pattern="it's%")) == [
        acme,
        twin,
    ]
    assert await query.search_customers(pattern=None) == []

    # A slice: several, one, and none.
    listed = await query.list_customers_by_ids(ids=[twin, acme, acme + 999])
    assert [c.id for c in listed] == [acme, twin]
    assert [c.id for c in await query.list_customers_by_ids(ids=[bare])] == [bare]
    assert await query.list_customers_by_ids(ids=[]) == []
    # Of none, `NOT IN` keeps every row, where `NOT IN (NULL)` would keep none.
    assert [c.id for c in await query.list_customers_except(ids=[])] == [acme, bare, twin]
    assert [c.id for c in await query.list_customers_except(ids=[acme])] == [bare, twin]
    # One slice twice: each of its places gets every item, after the parameter before them.
    assert await query.list_customers_known_as(vip=False, names=["x:test", "twin@example.com"]) == [bare, twin]
    assert await query.list_customers_known_as(vip=False, names=[AWKWARD]) == [twin]
    assert await query.list_customers_known_as(vip=True, names=[AWKWARD]) == [acme]
    assert await query.list_customers_known_as(vip=False, names=[]) == []

    # A filter left out is `None`, which matches every row.
    assert await query.filter_customers() == [acme, bare, twin]
    assert await query.filter_customers(name=AWKWARD) == [acme, twin]
    assert await query.filter_customers(name=AWKWARD, vip=False) == [twin]
    assert await query.filter_customers(vip=True) == [acme]
    bank_transfer = models.CustomersPreferredMethod.BANK_TRANSFER
    assert await query.filter_customers(preferred_method=bank_transfer) == [acme]
    assert await query.filter_customers(name="x:test", preferred_method=bank_transfer) == []

    attachment = bytes(range(256))
    pay_within = -dt.timedelta(hours=1, minutes=2, seconds=3)
    invoice_id = await query.create_invoice(
        customer_id=acme,
        number="2026-001",
        issued_on=None,
        notes=AWKWARD,
        attachment=attachment,
        pay_within=pay_within,
    )
    assert invoice_id >= FIRST_ID or is_bulk_insert_signed
    invoice = await query.get_invoice(id=invoice_id)
    assert invoice.status is models.InvoicesStatus.DRAFT
    assert (invoice.notes, invoice.attachment, invoice.pay_within) == (
        AWKWARD,
        attachment,
        pay_within,
    )
    assert str(invoice.total) == "0.00"
    assert await query.get_invoice_status(id=invoice_id) is models.InvoicesStatus.DRAFT
    await no_row(api, query.get_invoice(id=invoice_id + 1000))
    joined = await query.get_invoice_with_customer(id=invoice_id)
    assert (joined.invoice, joined.customer) == (invoice, customer)

    other = await query.create_invoice(
        customer_id=acme,
        number="2026-002",
        issued_on=dt.date(2026, 11, 13),
        notes=None,
        attachment=None,
        pay_within=dt.timedelta(days=30),
    )
    assert (await query.get_invoice(id=other)).pay_within == dt.timedelta(days=30)
    assert await query.count_invoices(customer_id=acme) == 2
    assert await query.count_invoices(customer_id=bare) == 0

    assert await query.issue_invoice(issued_on=dt.date(2026, 11, 14), id=other) == 1
    assert await query.issue_invoice(issued_on=dt.date(2026, 11, 14), id=other) == 0
    statuses = models.InvoicesStatus
    by_status = await query.list_invoices_by_status(statuses=[statuses.DRAFT, statuses.ISSUED], customer_id=acme)
    assert [i.number for i in by_status] == ["2026-001", "2026-002"]
    issued = await query.list_invoices_by_status(statuses=[statuses.ISSUED], customer_id=acme)
    assert [(i.number, i.issued_on) for i in issued] == [("2026-002", dt.date(2026, 11, 14))]
    assert await query.list_invoices_by_status(statuses=[], customer_id=acme) == []
    # sqlc reports each bound of a BETWEEN once per joined table with an `id`, and the status under no number.
    both = {"first_id": invoice_id, "last_id": other}
    assert await query.list_open_invoices(**both, status=statuses.ISSUED) == [invoice_id, other]
    assert await query.list_open_invoices(**both, status=statuses.PAID) == [invoice_id]

    rows = [
        query.AddLineItemsParams(
            invoice_id=invoice_id,
            position=1,
            description=AWKWARD,
            quantity=Decimal("1.500"),
            unit_price=Decimal("12.50"),
        ),
        query.AddLineItemsParams(
            invoice_id=invoice_id,
            position=2,
            description="fee",
            quantity=Decimal(2),
            unit_price=Decimal("0.10"),
        ),
    ]
    # `INSERT IGNORE` skips the line at a taken position, and returns how many it wrote.
    assert await query.add_line_items(rows=[*rows, rows[0]]) == 2
    assert await query.add_line_items(rows=[]) == 0
    items = await query.list_line_items(invoice_id=invoice_id)
    assert [(i.description, i.quantity, i.unit_price) for i in items] == [
        (AWKWARD, Decimal("1.500"), Decimal("12.50")),
        ("fee", Decimal("2.000"), Decimal("0.10")),
    ]
    assert str(items[1].quantity) == "2.000"
    # What stands left of a RIGHT JOIN is None for a customer without lines, though sqlc says NOT NULL.
    lines = await query.list_customer_lines()
    assert [(row.id, row.number, row.description) for row in lines] == [
        (acme, "2026-001", AWKWARD),
        (acme, "2026-001", "fee"),
        (bare, None, None),
        (twin, None, None),
    ]
    assert await query.recalculate_total(id=invoice_id) is None
    total = (await query.get_invoice(id=invoice_id)).total
    assert str(total) == "18.95"

    # We pin the MySQL stream warning documented in docs/reference.md, so we notice if a driver starts to raise or
    # buffer.
    with pytest.warns(UserWarning, match="Previous unbuffered result was left incomplete"):
        read = await _read_with_lookup(
            query.stream_list_line_items(invoice_id=invoice_id),
            lambda: query.count_invoices(customer_id=acme),
        )
    assert [item.position for item in read] == [1]

    result = await query.delete_draft_invoices(customer_id=acme)
    assert result.rowcount == 1
    assert await query.count_invoices(customer_id=acme) == 1

    # MariaDB reads malformed JSON as NULL with a warning, where MySQL raises, so only MySQL fails the countdown part of
    # the way and so proves a stream reads each row as it is iterated.
    if api.target.server == "mariadb":
        assert (await query.countdown())[799] is None
    else:
        await streams_lazily(api, query)


async def _read_with_lookup(stream: Any, lookup: Callable[[], Awaitable[object]]) -> list[Any]:
    """Read a stream's rows, running ``lookup`` on its connection after the first, as a lookup per row would."""
    if isinstance(stream, contextlib.AbstractAsyncContextManager):
        async with stream as rows:
            first = await anext(rows)
            await lookup()
            return [first, *[row async for row in rows]]
    with stream as rows:
        first = next(rows)
        await lookup()
        return [first, *rows]
