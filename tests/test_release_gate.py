"""The release gate's comparison, on canned answers: no wheel and no oracle."""

from __future__ import annotations

import contextlib
from pathlib import Path
from typing import Any

import pytest

from scripts.parity import generator, release_gate

VIN = "1HGCM82633A004352"

# The vPIC element ids of the canned decode, and their values.
_VALUES = {26: "HONDA", 28: "Accord", 29: "2003", 5: "Sedan/Saloon"}
_OUTSIDE = 143  # an error element, which the gate does not compare


def _wheel_element(element_id: int, value: str) -> dict[str, Any]:
    return {
        "group_name": "General",
        "variable": release_gate.GATED.get(element_id, "Error Code"),
        "value": value,
        "pattern_id": 7,
        "vin_schema_id": 3,
        "keys": "CM826",
        "element_id": element_id,
        "attribute_id": value,
        "created_on": 0,
        "wmi_id": 1,
        "code": "",
        "data_type": "lookup",
        "decode": "",
        "source": "Pattern",
        "to_be_qced": False,
    }


def _oracle_row(element_id: int, value: str) -> dict[str, Any]:
    e = _wheel_element(element_id, value)
    return {
        "groupname": e["group_name"],
        "variable": e["variable"],
        "value": value,
        "itempatternid": e["pattern_id"],
        "itemvinschemaid": e["vin_schema_id"],
        "itemkeys": e["keys"],
        "itemelementid": element_id,
        "itemattributeid": value,
        "itemcreatedon": e["created_on"],
        "itemwmiid": e["wmi_id"],
        "code": "",
        "datatype": e["data_type"],
        "decode": "",
        "itemsource": e["source"],
        "itemtobeqced": False,
    }


def _case(values: dict[int, str]) -> release_gate.Case:
    return release_gate.Case(VIN, "cover", [_wheel_element(k, v) for k, v in values.items()])


def _oracle(values: dict[int, str]) -> Any:
    rows = [_oracle_row(k, v) for k, v in values.items()]
    return lambda vin: rows


def test_matching_answers_pass() -> None:
    report = release_gate.compare([_case(_VALUES)], _oracle(_VALUES), frozenset())

    assert report.ok
    assert report.compared == 1


def test_one_altered_answer_fails_and_names_the_vin_and_field() -> None:
    altered = {**_VALUES, 28: "Civic"}

    report = release_gate.compare([_case(altered)], _oracle(_VALUES), frozenset())

    assert not report.ok
    assert {(d.vin, d.element, d.field) for d in report.differences} >= {(VIN, "Model", "value")}
    line = next(d.line() for d in report.differences if d.field == "value")
    assert VIN in line
    assert "Model" in line
    assert "'Accord'" in line
    assert "'Civic'" in line


def test_a_row_only_one_side_has_is_a_difference() -> None:
    with_trim = {**_VALUES, 38: "EX"}

    report = release_gate.compare([_case(_VALUES)], _oracle(with_trim), frozenset())

    assert [(d.element, d.field, d.oracle, d.wheel) for d in report.differences] == [("Trim", "row", "EX", None)]


def test_elements_outside_the_gate_are_not_compared() -> None:
    oracle_values = {**_VALUES, _OUTSIDE: "0"}
    wheel_values = {**_VALUES, _OUTSIDE: "1"}

    report = release_gate.compare([_case(wheel_values)], _oracle(oracle_values), frozenset())

    assert report.ok


def _crash(vin: str) -> list[dict[str, Any]]:
    msg = "invalid regular expression"
    raise release_gate.OracleCrashError(msg)


def _crash_on(crash_vin: str) -> Any:
    def decode(vin: str) -> list[dict[str, Any]]:
        return _crash(vin) if vin == crash_vin else []

    return decode


def test_an_unregistered_oracle_crash_fails() -> None:
    report = release_gate.compare([_case(_VALUES)], _crash, frozenset())

    assert [(d.vin, d.element, d.field) for d in report.differences] == [(VIN, "oracle", "crash")]
    assert report.compared == 0


def test_a_registered_oracle_crash_is_skipped() -> None:
    report = release_gate.compare(
        [_case(_VALUES), release_gate.Case("1G1", "seeded", [])], _crash_on(VIN), frozenset({VIN})
    )

    assert report.differences == []
    assert report.excused_crashes == [VIN]
    assert report.compared == 1


def _stub_wheel(
    monkeypatch: pytest.MonkeyPatch,
    cases: list[release_gate.Case],
    oracle_values: dict[int, str],
    bodies: list[list[Any]] | None = None,
    descriptors: list[str] | None = None,
    trims: list[list[Any]] | None = None,
) -> dict[str, Any]:
    """Stub the wheel and the oracle; the returned dict collects `wheel_cases`' arguments."""
    bodies = bodies or []
    called: dict[str, Any] = {}

    def wheel_cases(wheel: Path, **kwargs: Any) -> tuple[dict[str, Any], list[release_gate.Case]]:
        called.update(kwargs)
        info = {
            "module": "/env/site-packages/ultravin/__init__.py",
            "version": "0.0.0",
            "model_bodies": bodies,
            "model_trims": trims or [],
        }
        return info, cases

    monkeypatch.setattr(release_gate, "wheel_cases", wheel_cases)
    monkeypatch.setattr(release_gate.oracle, "connect", lambda batch: contextlib.nullcontext(object()))
    monkeypatch.setattr(release_gate, "check_unmodified", lambda conn: None)
    pinned = ["KNDJH741*85"] if descriptors is None else descriptors
    monkeypatch.setattr(release_gate, "pinned_descriptors", lambda conn: pinned)
    monkeypatch.setattr(release_gate, "_oracle_decoder", lambda conn: _oracle(oracle_values))
    return called


# The decoded attribute ids of an Accord (model 1861) Coupe (body 3) in 2003.
_ACCORD_COUPE_2003 = {28: "1861", 5: "3", 29: "2003"}


def _id_case(values: dict[int, str], vin: str = VIN) -> release_gate.Case:
    elements = [{**_wheel_element(k, v), "attribute_id": v} for k, v in values.items()]
    return release_gate.Case(vin, "seeded", elements)


@pytest.mark.parametrize(
    "rows",
    [
        [[1861, 3, 1998, 2002], [1861, 3, 2003, 2007]],
        [[1861, 3, 2003, None]],
        [[1861, 3, 1990, 2010], [1861, None, 2003, 2003]],
    ],
)
def test_a_decoded_body_in_a_row_of_its_model_and_year_passes(rows: list[list[Any]]) -> None:
    assert release_gate.check_bodies([_id_case(_ACCORD_COUPE_2003)], rows) == (1, [])


@pytest.mark.parametrize(
    "rows",
    [
        [],
        [[1861, 3, 2004, None]],
        [[1861, 13, 2003, 2003]],
        [[1862, 3, 2003, 2003]],
        # A row with no body never holds a decoded body.
        [[1861, None, 2003, 2003]],
    ],
)
def test_a_decoded_body_outside_model_bodies_fails(rows: list[list[Any]]) -> None:
    checked, outside = release_gate.check_bodies([_id_case(_ACCORD_COUPE_2003)], rows)

    assert checked == 1
    assert outside == [release_gate.Uncovered(VIN, "seeded", 1861, 3, 2003)]
    assert outside[0].line() == f"{VIN} (seeded) model 1861 body 3 in 2003: not in model_bodies()"


def test_a_vin_without_a_model_or_a_body_is_not_checked() -> None:
    cases = [_id_case({28: "1861", 29: "2003"}), _id_case({5: "3", 29: "2003"}), _case(_VALUES)]

    assert release_gate.check_bodies(cases, []) == (0, [])


def test_a_decode_with_no_model_year_takes_any_span() -> None:
    assert release_gate.check_bodies([_id_case({28: "1861", 5: "3"})], [[1861, 3, 1990, 1991]]) == (1, [])


def test_main_exits_1_and_prints_a_body_outside_model_bodies(
    monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str], wheel: str
) -> None:
    _stub_wheel(monkeypatch, [_id_case(_ACCORD_COUPE_2003)], _ACCORD_COUPE_2003, bodies=[[1861, 13, 2003, 2003]])

    assert release_gate.main([wheel]) == 1
    out = capsys.readouterr()
    assert out.out == f"{VIN} (seeded) model 1861 body 3 in 2003: not in model_bodies()\n"
    assert "1 of 1 decoded model, body and year(s) outside 1 model_bodies() rows" in out.err


def test_main_exits_0_with_the_decoded_body_in_model_bodies(
    monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str], wheel: str
) -> None:
    _stub_wheel(monkeypatch, [_id_case(_ACCORD_COUPE_2003)], _ACCORD_COUPE_2003, bodies=[[1861, 3, 2003, 2003]])

    assert release_gate.main([wheel]) == 0
    assert "0 of 1 decoded model, body and year(s)" in capsys.readouterr().err


def test_main_exits_1_when_no_vin_decodes_to_a_model_and_a_body(
    monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str], wheel: str
) -> None:
    _stub_wheel(monkeypatch, [_case(_VALUES)], _VALUES, bodies=[[1861, 3, 2003, 2003]])

    assert release_gate.main([wheel]) == 1
    assert "no VIN decoded to a model and a body" in capsys.readouterr().err


# An Accord Coupe in 2003 that decodes to trim EX, and its model_trims() row.
_ACCORD_EX = {**_ACCORD_COUPE_2003, 38: "EX"}
_ACCORD_TRIMS = [[1861, ["DX", "EX", "LX"]]]


@pytest.mark.parametrize("trim", ["EX", " EX ", "EX\r\n"])
def test_a_decoded_trim_in_its_models_list_passes(trim: str) -> None:
    assert release_gate.check_trims([_id_case({**_ACCORD_EX, 38: trim})], _ACCORD_TRIMS) == (1, [])


@pytest.mark.parametrize(
    "rows",
    [
        [],
        [[1861, ["DX", "LX"]]],
        [[1861, ["ex", "EX Premium"]]],
        [[1862, ["EX"]]],
    ],
)
def test_a_decoded_trim_outside_model_trims_fails(rows: list[list[Any]]) -> None:
    checked, outside = release_gate.check_trims([_id_case(_ACCORD_EX)], rows)

    assert checked == 1
    assert outside == [release_gate.UnlistedTrim(VIN, "seeded", 1861, "EX")]
    assert outside[0].line() == f"{VIN} (seeded) model 1861 trim 'EX': not in model_trims()"


@pytest.mark.parametrize(
    "values",
    [
        _ACCORD_COUPE_2003,
        {**_ACCORD_COUPE_2003, 38: "  "},
        {**_ACCORD_COUPE_2003, 38: "Not Applicable"},
        {**_ACCORD_COUPE_2003, 38: "NOT APPLICABLE"},
        {5: "3", 38: "EX"},
        # With no model year the decode reads every schema of the WMI at once.
        {28: "1861", 5: "3", 38: "EX"},
    ],
)
def test_a_vin_without_a_model_a_trim_or_a_year_is_not_trim_checked(values: dict[int, str]) -> None:
    assert release_gate.check_trims([_id_case(values)], []) == (0, [])


@pytest.mark.parametrize(
    ("value", "trim"),
    [("LX\r\nSport\t", "LX  Sport"), ("\u3000EX\xa0", "EX"), ("\x1cEX", "\x1cEX"), ("not applicable", None)],
)
def test_trim_of_reads_a_trim_as_model_trims_lists_it(value: str, trim: str | None) -> None:
    assert release_gate.trim_of(value) == trim


def test_main_exits_1_and_prints_a_trim_outside_model_trims(
    monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str], wheel: str
) -> None:
    _stub_wheel(
        monkeypatch,
        [_id_case(_ACCORD_EX)],
        _ACCORD_EX,
        bodies=[[1861, 3, 2003, 2003]],
        trims=[[1861, ["DX", "LX"]]],
    )

    assert release_gate.main([wheel]) == 1
    out = capsys.readouterr()
    assert out.out == f"{VIN} (seeded) model 1861 trim 'EX': not in model_trims()\n"
    assert "1 of 1 decoded model and trim(s) outside 1 model_trims() rows" in out.err


def test_main_exits_0_with_the_decoded_trim_in_model_trims(
    monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str], wheel: str
) -> None:
    _stub_wheel(
        monkeypatch,
        [_id_case(_ACCORD_EX)],
        _ACCORD_EX,
        bodies=[[1861, 3, 2003, 2003]],
        trims=_ACCORD_TRIMS,
    )

    assert release_gate.main([wheel]) == 0
    assert "0 of 1 decoded model and trim(s)" in capsys.readouterr().err


@pytest.fixture
def wheel(tmp_path: Path) -> str:
    path = tmp_path / "ultravin-0.0.0-cp310-abi3-any.whl"
    path.write_bytes(b"")
    return str(path)


def test_main_exits_0_with_no_difference(
    monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str], wheel: str
) -> None:
    _stub_wheel(
        monkeypatch,
        [_id_case(_ACCORD_COUPE_2003)],
        _ACCORD_COUPE_2003,
        bodies=[[1861, 3, 2003, 2003]],
    )

    assert release_gate.main([wheel]) == 0
    assert capsys.readouterr().out == ""


def test_main_exits_1_and_prints_the_difference(
    monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str], wheel: str
) -> None:
    _stub_wheel(monkeypatch, [_case(_VALUES)], {**_VALUES, 26: "ACURA"})

    assert release_gate.main([wheel]) == 1
    out = capsys.readouterr().out
    assert VIN in out
    assert "Make value: oracle='ACURA' wheel='HONDA'" in out


def test_main_exits_1_when_no_vin_is_compared(
    monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str], wheel: str
) -> None:
    _stub_wheel(monkeypatch, [], _VALUES)

    assert release_gate.main([wheel]) == 1
    assert "no VIN was compared" in capsys.readouterr().err


@pytest.mark.parametrize(
    ("descriptor", "vin"),
    [("KNDJH741*85", "KNDJH741485111111"), ("1P9CMG4A*PE843", "1P9CMG4A3PE843111")],
)
def test_a_pinned_vin_keeps_its_descriptor_and_a_valid_check_digit(descriptor: str, vin: str) -> None:
    assert release_gate.pinned_vin(descriptor) == vin
    assert generator.check_digit(list(vin)) == vin[8]


@pytest.mark.parametrize(
    ("vin", "descriptor"),
    [("KNDJH741485111111", "KNDJH741*85"), ("1P9CMG4A3PE843111", "1P9CMG4A*PE843"), ("knd", "KND********")],
)
def test_vin_descriptor_follows_fvindescriptor(vin: str, descriptor: str) -> None:
    assert release_gate.vin_descriptor(vin) == descriptor


def _pinned_case(keys: str) -> tuple[release_gate.Case, list[dict[str, Any]]]:
    element = {**_wheel_element(29, "2009"), "keys": keys}
    row = {**_oracle_row(29, "2009"), "itemkeys": keys}
    return release_gate.Case("KNDJH741485111111", "pinned", [element]), [row]


def test_a_pinned_vin_with_its_year_from_the_descriptor_passes() -> None:
    case, rows = _pinned_case("KNDJH741*85")

    assert release_gate.differences(case, rows) == []


def test_a_pinned_vin_both_sides_decode_by_the_usual_passes_fails() -> None:
    case, rows = _pinned_case("***X*|Y")

    (d,) = release_gate.differences(case, rows)
    assert d.line() == (
        "KNDJH741485111111 (pinned) Model Year keys, not 'KNDJH741*85': oracle='***X*|Y' wheel='***X*|Y'"
    )


def test_an_oracle_with_no_vindescriptor_table_stops_the_gate() -> None:
    psycopg = pytest.importorskip("psycopg")

    class _Missing:
        def __enter__(self) -> Any:
            return self

        def __exit__(self, *exc: object) -> None:
            return None

        def execute(self, sql: str) -> None:
            raise psycopg.errors.UndefinedTable('relation "vpic.vindescriptor" does not exist')

    class _Conn:
        def cursor(self) -> _Missing:
            return _Missing()

    with pytest.raises(release_gate.GateError, match=r"no vpic\.VinDescriptor"):
        release_gate.pinned_descriptors(_Conn())


def test_main_hands_the_wheel_a_vin_for_each_pinned_descriptor(
    monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str], wheel: str
) -> None:
    called = _stub_wheel(
        monkeypatch,
        [_id_case(_ACCORD_COUPE_2003)],
        _ACCORD_COUPE_2003,
        bodies=[[1861, 3, 2003, 2003]],
        descriptors=["KNDJH741*85", "1P9CMG4A*PE843"],
    )

    assert release_gate.main([wheel]) == 0
    assert called["pinned"] == ["KNDJH741485111111", "1P9CMG4A3PE843111"]
    capsys.readouterr()


def test_main_exits_1_when_the_oracle_pins_no_descriptor(
    monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str], wheel: str
) -> None:
    _stub_wheel(monkeypatch, [_id_case(_ACCORD_COUPE_2003)], _ACCORD_COUPE_2003, descriptors=[])

    assert release_gate.main([wheel]) == 1
    assert "vpic.VinDescriptor holds no descriptor" in capsys.readouterr().err


@pytest.mark.parametrize("path", ["", "target/wheels", "ultravin.tar.gz"])
def test_main_refuses_a_path_that_is_not_a_wheel(path: str) -> None:
    with pytest.raises(SystemExit, match="2"):
        release_gate.main([path])


def test_decodes_from_inside_the_repository_fail(tmp_path: Path) -> None:
    info = {"module": str(tmp_path / "python" / "ultravin" / "__init__.py")}

    with pytest.raises(release_gate.GateError, match="inside this repository"):
        release_gate.check_installed(info, repo=tmp_path)


def test_decodes_from_the_wheel_environment_pass(tmp_path: Path) -> None:
    release_gate.check_installed({"module": "/env/site-packages/ultravin/__init__.py"}, repo=tmp_path)


class _Cursor:
    def __init__(self, n: int) -> None:
        self.n = n

    def __enter__(self) -> Any:
        return self

    def __exit__(self, *exc: object) -> None:
        return None

    def execute(self, sql: str) -> None:
        return None

    def fetchone(self) -> dict[str, int]:
        return {"n": self.n}


class _FakeConn:
    def __init__(self, n: int) -> None:
        self.n = n

    def cursor(self) -> _Cursor:
        return _Cursor(self.n)


def test_an_oracle_with_rewritten_procs_fails() -> None:
    with pytest.raises(release_gate.GateError, match="ULTRAVIN_ORACLE_FAST_PROCS unset"):
        release_gate.check_unmodified(_FakeConn(3))


def test_an_oracle_with_nhtsas_procs_passes() -> None:
    release_gate.check_unmodified(_FakeConn(0))


def test_a_failed_wheel_install_stops_the_gate(monkeypatch: pytest.MonkeyPatch, tmp_path: Path) -> None:
    class _Failed:
        returncode = 2
        stdout = ""
        stderr = "no such wheel"

    monkeypatch.setattr(release_gate.subprocess, "run", lambda *a, **k: _Failed())

    with pytest.raises(release_gate.GateError, match="no such wheel"):
        release_gate.wheel_cases(tmp_path / "x.whl", pinned=[], cover=None, seeded=0, generate=0, seed=0)
