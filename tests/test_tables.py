"""`lookup`, `models`, `model_bodies`, `model_trims` and `wmis` list vPIC's tables whole from the embedded artifact.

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

from scripts.parity import release_gate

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


def _model_id(make: str, name: str) -> int:
    make_id = next(row["id"] for row in uv.lookup("make") if row["name"] == make)
    return next(m["id"] for m in uv.models() if m["name"] == name and make_id in m["make_ids"])


def _bodies_in(model_id: int, year: int) -> set[str | None]:
    names = {row["id"]: row["name"] for row in uv.lookup("bodystyle")}
    return {
        None if row["body_id"] is None else names[row["body_id"]]
        for row in uv.model_bodies()
        if row["model_id"] == model_id
        and row["years"][0] <= year
        and (row["years"][1] is None or year <= row["years"][1])
    }


def test_model_bodies_list_models_bodies_and_spans() -> None:
    # A decode pattern can name a model id the model table lacks, so model
    # ids aren't checked against it.
    rows = uv.model_bodies()
    bodies = {row["id"] for row in uv.lookup("bodystyle")}
    assert rows
    assert all(set(row) == {"model_id", "body_id", "years"} for row in rows)
    assert {row["body_id"] for row in rows} - {None} <= bodies
    key = [(r["model_id"], r["body_id"] is not None, r["body_id"] or 0, r["years"][0]) for r in rows]
    assert key == sorted(key)
    for row in rows:
        first, last = row["years"]
        assert last is None or first <= last


@pytest.mark.parametrize("year", [2016, 2026])
def test_model_bodies_give_a_camry_no_pickup(year: int) -> None:
    bodies = _bodies_in(_model_id("Toyota", "Camry"), year)
    assert "Sedan/Saloon" in bodies
    assert "Pickup" not in bodies


def test_model_bodies_give_an_accord_a_coupe_in_2015_and_not_in_2022() -> None:
    accord = _model_id("Honda", "Accord")
    assert "Coupe" in _bodies_in(accord, 2015)
    assert "Coupe" not in _bodies_in(accord, 2022)
    assert "Sedan/Saloon" in _bodies_in(accord, 2022)


def test_model_bodies_give_a_2022_tacoma_a_pickup() -> None:
    assert "Pickup" in _bodies_in(_model_id("Toyota", "Tacoma"), 2022)


def _trims_of(model_id: int) -> list[str]:
    return next((row["trims"] for row in uv.model_trims() if row["model_id"] == model_id), [])


def test_model_trims_list_sorted_spellings_per_model() -> None:
    rows = uv.model_trims()
    assert rows
    assert [row["model_id"] for row in rows] == sorted({row["model_id"] for row in rows})
    for row in rows:
        assert set(row) == {"model_id", "trims"}
        assert row["trims"]
        assert row["trims"] == sorted(set(row["trims"]))
        assert all(t == t.strip() and t and t != "Not Applicable" for t in row["trims"])


@pytest.mark.parametrize(
    ("make", "model", "trims"),
    [
        ("Cadillac", "CTS", {"V", "V Series", "V-Series"}),
        ("Ford", "Mustang", {"GT"}),
        ("Toyota", "C-HR", {"XLE/XLE Premium"}),
    ],
)
def test_model_trims_keep_vpics_spellings(make: str, model: str, trims: set[str]) -> None:
    assert trims <= set(_trims_of(_model_id(make, model)))


def test_model_trims_hold_every_trim_a_cover_vin_decodes() -> None:
    held = {row["model_id"]: set(row["trims"]) for row in uv.model_trims()}
    decoded = 0
    for vin in uv.cover_vins():
        elements = {e["element_id"]: e for e in uv.decode(vin, full=True)["elements"]}
        if 28 not in elements or 38 not in elements:
            continue
        trim = release_gate.trim_of(elements[38]["value"])
        if trim is None:
            continue
        decoded += 1
        model_id = int(elements[28]["attribute_id"])
        assert trim in held.get(model_id, set()), f"{vin}: model {model_id} trim {trim!r}"
    assert decoded
