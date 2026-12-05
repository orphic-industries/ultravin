"""`lookup`, `models` and `wmis` list vPIC's tables whole from the embedded artifact.

The counts come from `vpic/manifest.json`, which records each table's rows in
the pinned dump, so a data refresh moves them together. `wmis()` reads every
WMI row and refuses the table on a bad one, so a month vPIC holds wrong fails
here instead of in a caller's decode.
"""

from __future__ import annotations

import json
from datetime import datetime, timezone
from pathlib import Path

import pytest
import ultravin as uv

MANIFEST = Path(__file__).parent.parent / "vpic" / "manifest.json"
VALUE_TABLES = (
    "bodystyle",
    "drivetype",
    "fueltype",
    "electrificationlevel",
    "grossvehicleweightrating",
)


@pytest.fixture(scope="module")
def rows_in_dump() -> dict[str, int]:
    return json.loads(MANIFEST.read_text())["tables"]


@pytest.mark.parametrize("table", ["make", "model", "vehicletype", *VALUE_TABLES])
def test_lookup_lists_every_row_of_the_table(table: str, rows_in_dump: dict[str, int]) -> None:
    rows = uv.lookup(table)
    assert len(rows) == rows_in_dump[table]
    assert [row["id"] for row in rows] == sorted({row["id"] for row in rows})
    assert all(set(row) == {"id", "name"} and row["name"] for row in rows)


def test_lookup_keeps_the_tables_spelling() -> None:
    assert {"id": 460, "name": "Ford"} in uv.lookup("make")


def test_lookup_refuses_an_unknown_table() -> None:
    with pytest.raises(ValueError, match='"wmi" is not a vPIC lookup table'):
        uv.lookup("wmi")


def test_models_list_every_model_with_its_makes_and_types(rows_in_dump: dict[str, int]) -> None:
    models = uv.models()
    assert len(models) == rows_in_dump["model"]
    assert [m["id"] for m in models] == [row["id"] for row in uv.lookup("model")]
    makes = {row["id"] for row in uv.lookup("make")}
    types = {row["id"] for row in uv.lookup("vehicletype")}
    for model in models:
        assert set(model) == {"id", "name", "make_ids", "vehicle_type_ids"}
        assert set(model["make_ids"]) <= makes
        assert model["vehicle_type_ids"] == sorted(set(model["vehicle_type_ids"]))
        assert set(model["vehicle_type_ids"]) <= types
    assert sum(bool(m["vehicle_type_ids"]) for m in models) > len(models) // 2


def test_models_type_a_model_from_its_wmis() -> None:
    f150 = [m for m in uv.models() if m["name"] == "F-150" and 460 in m["make_ids"]]
    assert f150
    assert all(3 in m["vehicle_type_ids"] for m in f150)  # 3 is Truck


def test_wmis_list_every_wmi_row_published_or_not(rows_in_dump: dict[str, int]) -> None:
    rows = uv.wmis()
    assert len(rows) == rows_in_dump["wmi"]
    assert [row["wmi"] for row in rows] == sorted({row["wmi"] for row in rows})


def test_wmis_list_a_wmi_decoding_skips_as_unpublished() -> None:
    # In 2000 most of today's WMIs had no publication date yet: decoding then
    # reports error 7, "manufacturer not registered", and wmis() lists them.
    in_2000 = datetime(2000, 1, 1, tzinfo=timezone.utc)
    first = uv.wmis()[:50]
    assert [row for row in first if 7 in uv.decode(vin_under(row["wmi"]), now=in_2000)["error_codes"]]


def vin_under(wmi: str) -> str:
    """A 17-character VIN under `wmi`; a six-character WMI fills positions 12-14 too."""
    if len(wmi) == 3:
        return wmi + "0" * 14
    return wmi[:3] + "0" * 8 + wmi[3:] + "000"


def test_wmis_read_makers_types_and_years() -> None:
    manufacturers = {row["id"]: row["name"] for row in uv.lookup("manufacturer")}
    types = {row["id"]: row["name"] for row in uv.lookup("vehicletype")}
    for row in uv.wmis():
        assert manufacturers[row["manufacturer_id"]] == row["manufacturer"]
        assert types[row["vehicle_type_id"]] == row["vehicle_type"]
        assert row["truck_type"] in {None, "light", "heavy"}
        ends = [last for _, last in row["filed_years"]]
        assert None not in ends[:-1], "only the last span can be open"
        for (first, last), (after, _) in zip(row["filed_years"], row["filed_years"][1:], strict=False):
            assert last is not None
            assert first <= last < after - 1, "merged spans leave a gap between them"
