import ipaddress
from decimal import Decimal
from typing import Any

from suite.api import no_row, two_rows


async def scenario(api: Any) -> None:
    machine = await api.query.add_device(
        address=ipaddress.IPv4Address("10.0.0.7"),
        location="lab.rack1",
        budget=Decimal("12.50"),
    )
    assert machine.address == ipaddress.IPv4Address("10.0.0.7")
    assert (machine.location, str(machine.budget)) == ("lab.rack1", "12.50")
    other = await api.query.add_device(address=ipaddress.IPv4Address("10.0.0.8"), location=None, budget=Decimal(1))
    assert other.location is None
    assert await api.query.list_devices_under(location="lab") == [machine]
    assert await api.query.list_devices_under(location="office") == []
    # NOTE: Ruff takes these names of an enum member and a query for secrets.
    assert machine.sign_in is api.models.SignIn.TOKEN
    assert await api.query.list_devices_by_token() == [machine, other]
    await two_rows(api, api.query.get_device_by_sign_in(sign_in=api.models.SignIn.TOKEN))
    await no_row(api, api.query.get_device_by_sign_in(sign_in=api.models.SignIn.PASSWORD))
    # A NOT NULL JSON column of an override's type takes the document as it is
    quiet = await api.query.add_preset(settings={"volume": 0, "muted": True})
    assert quiet.settings == {"volume": 0, "muted": True}
