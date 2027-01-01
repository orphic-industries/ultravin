"""Release gate: a built wheel must decode like NHTSA's unmodified procedure.

Installs the wheel into a throwaway environment, asks it for VINs from its own
data (`cover_vins()`, `seeded()` and `generate()`), adds one VIN for each VIN
descriptor the oracle's `vpic.VinDescriptor` fixes to a model year, and decodes
each one twice:
with the installed wheel, and with `vpic.spvindecode` in the parity oracle
(`make oracle-up`, then `make oracle-load DUMP=...` with
`ULTRAVIN_ORACLE_FAST_PROCS` unset, so the procedure is NHTSA's own text).

Only the vehicle elements in `GATED` are compared: make, model, series, trim,
body, drive, both fuel types, electrification, the GVWR band and model year.
Each is compared with `normalize.diff_rows`, the same comparison the sweep and
the answer key use, so a gated element's value and its provenance columns must
both match. The gate does not compare the error and correction elements.

The gate also checks the wheel's `model_bodies()` against its own decodes:
each VIN that decodes to a model and a body has to fall in a row naming that
model and that body in a span holding its model year. A row with no body never
covers a decoded body. A VIN that decodes without a model or a body isn't
checked.

It checks the wheel's `model_trims()` the same way: each VIN that decodes to a
model, a trim and a model year has to find that trim in its model's list,
spelled as `Db::model_trims` lists it. A VIN that decodes without a model or
a model year, or with a blank trim or `Not Applicable`, isn't checked.

Every difference prints its VIN, element, field and both answers, every VIN
outside `model_bodies()` prints its model, body and year, every VIN outside
`model_trims()` prints its model and trim, and the gate exits 1.
A VIN the oracle crashes on has no answer to compare: it is skipped
when `scripts/known_problems.json` registers it as an oracle crash, and fails
the gate otherwise. The gate also exits 1 when it compares no VIN, when no VIN
decodes to a model and a body, when the oracle's `vpic.VinDescriptor` is
empty, when the decodes do not come from the installed wheel, and when the
oracle holds the fast-procs rewrite. Otherwise it exits 0.

    uv run -- python -m scripts.parity.release_gate target/wheels/<the wheel>.whl
"""

from __future__ import annotations

import argparse
import json
import re
import subprocess
import sys
import time
from collections.abc import Callable, Iterable
from dataclasses import dataclass
from pathlib import Path
from typing import Any

from scripts.parity import generator, normalize, oracle
from scripts.refresh import ORACLE_CRASH_VINS

REPO = Path(__file__).resolve().parents[2]

# The vehicle elements the gate compares, by vPIC element id.
GATED: dict[int, str] = {
    5: "Body Class",
    15: "Drive Type",
    24: "Fuel Type - Primary",
    25: "Gross Vehicle Weight Rating From",
    26: "Make",
    28: "Model",
    29: "Model Year",
    34: "Series",
    38: "Trim",
    66: "Fuel Type - Secondary",
    126: "Electrification Level",
    190: "Gross Vehicle Weight Rating To",
}

# Runs inside the wheel's environment with `python -I`, so neither the working
# directory nor PYTHONPATH can put this repository's `ultravin` on the path. A
# `.pth` file still could, so `check_installed` tests where `ultravin` came from.
# The first line names the module and holds `model_bodies()`, each row as
# `[model_id, body_id, first, last]`, and `model_trims()`, each row as
# `[model_id, trims]`. Each line after it holds one VIN and the gated elements
# of its `full=True` decode.
_WHEEL_SIDE = """
import json, sys
import ultravin as uv

args = json.loads(sys.argv[1])
gated = set(args["gated"])
kinds = [
    ("pinned", args["pinned"]),
    ("cover", uv.cover_vins() if args["cover"] is None else uv.cover_vins()[: args["cover"]]),
    ("seeded", uv.seeded(limit=args["seeded"]) if args["seeded"] else []),
    ("generate", uv.generate(args["generate"], seed=args["seed"]) if args["generate"] else []),
]
bodies = [[r["model_id"], r["body_id"], *r["years"]] for r in uv.model_bodies()]
trims = [[r["model_id"], r["trims"]] for r in uv.model_trims()]
header = {"module": uv.__file__, "version": uv.__version__, "model_bodies": bodies, "model_trims": trims}
print(json.dumps(header), flush=True)
seen = set()
for kind, vins in kinds:
    for vin in vins:
        if vin in seen:
            continue
        seen.add(vin)
        elements = [e for e in uv.decode(vin, full=True)["elements"] if e["element_id"] in gated]
        print(json.dumps({"vin": vin, "kind": kind, "elements": elements}, default=str))
"""


class OracleCrashError(Exception):
    """The oracle raised on a VIN, so it has no answer to compare."""


class GateError(Exception):
    """The gate cannot run a valid comparison."""


@dataclass(frozen=True)
class Case:
    vin: str
    kind: str
    elements: list[dict[str, Any]]


@dataclass(frozen=True)
class Difference:
    vin: str
    kind: str
    element: str
    field: str
    oracle: Any
    wheel: Any

    def line(self) -> str:
        return f"{self.vin} ({self.kind}) {self.element} {self.field}: oracle={self.oracle!r} wheel={self.wheel!r}"


@dataclass(frozen=True)
class Report:
    compared: int
    differences: list[Difference]
    excused_crashes: list[str]

    @property
    def ok(self) -> bool:
        return self.compared > 0 and not self.differences


@dataclass(frozen=True)
class Uncovered:
    """A decoded model, body and model year that no `model_bodies()` row holds."""

    vin: str
    kind: str
    model_id: int
    body_id: int
    year: int | None

    def line(self) -> str:
        return (
            f"{self.vin} ({self.kind}) model {self.model_id} body {self.body_id} in {self.year}: not in model_bodies()"
        )


def _attribute(case: Case, element_id: int) -> int | None:
    """The decoded attribute id of `element_id`, when it is a number."""
    for e in case.elements:
        if e.get("element_id") == element_id:
            try:
                return int(str(e.get("attribute_id")).strip())
            except ValueError:
                return None
    return None


def check_bodies(cases: Iterable[Case], rows: Iterable[list[Any]]) -> tuple[int, list[Uncovered]]:
    """How many cases decode to a model and a body, and those `rows` don't hold.

    `rows` are `[model_id, body_id, first, last]`, `last` `None` for an open
    span. A row with no body holds no decoded body. A case with no model year
    is held by any span of its model and body.
    """
    spans: dict[tuple[int, int], list[tuple[int, int | None]]] = {}
    for model_id, body_id, first, last in rows:
        if body_id is not None:
            spans.setdefault((model_id, body_id), []).append((first, last))
    checked = 0
    out: list[Uncovered] = []
    for case in cases:
        model_id, body_id = _attribute(case, 28), _attribute(case, 5)
        if model_id is None or body_id is None:
            continue
        checked += 1
        year = _attribute(case, 29)
        held = any(
            year is None or (first <= year and (last is None or year <= last))
            for first, last in spans.get((model_id, body_id), [])
        )
        if not held:
            out.append(Uncovered(case.vin, case.kind, model_id, body_id, year))
    return checked, out


@dataclass(frozen=True)
class UnlistedTrim:
    """A decoded model and trim that `model_trims()` doesn't list."""

    vin: str
    kind: str
    model_id: int
    trim: str

    def line(self) -> str:
        return f"{self.vin} ({self.kind}) model {self.model_id} trim {self.trim!r}: not in model_trims()"


# Rust's `char::is_whitespace`, which `trim_text` in `db.rs` strips. Python's
# `str.strip()` also strips U+001C-U+001F.
_RUST_WHITESPACE = (
    "\t\n\x0b\x0c\r \x85\xa0\u1680" + "".join(map(chr, range(0x2000, 0x200B))) + "\u2028\u2029\u202f\u205f\u3000"
)


def trim_of(value: str) -> str | None:
    """`value` as `Db::model_trims` lists a trim, or `None` when it names none.

    Each tab, CR and LF becomes a space, as the decoder puts them out, and the
    spaces around it go. A blank and `Not Applicable` in any case name no trim.
    """
    trim = re.sub("[\t\r\n]", " ", value).strip(_RUST_WHITESPACE)
    return trim if trim and trim.lower() != "not applicable" else None


def _trim(case: Case) -> str | None:
    """The decoded trim as `Db::model_trims` lists it, or `None` when it names none."""
    for e in case.elements:
        if e.get("element_id") == 38:
            return trim_of(str(e.get("value") or ""))
    return None


def check_trims(cases: Iterable[Case], rows: Iterable[list[Any]]) -> tuple[int, list[UnlistedTrim]]:
    """How many cases decode to a model, a trim and a model year, and those `rows` don't list.

    `rows` are `[model_id, trims]`. `Db::model_trims` joins a model to a trim
    only through the VIN schemas in force in one span of years. A VIN with no
    model year decodes through all of its WMI's schemas at once, so it isn't
    checked.
    """
    held = {model_id: set(trims) for model_id, trims in rows}
    checked = 0
    out: list[UnlistedTrim] = []
    for case in cases:
        model_id, trim = _attribute(case, 28), _trim(case)
        if model_id is None or trim is None or _attribute(case, 29) is None:
            continue
        checked += 1
        if trim not in held.get(model_id, set()):
            out.append(UnlistedTrim(case.vin, case.kind, model_id, trim))
    return checked, out


def _element_name(element_id: Any) -> str:
    return GATED.get(element_id, f"element {element_id}")


def vin_descriptor(vin: str) -> str:
    """`fVinDescriptor`: positions 1-11 with `*` at 9, or 1-14 when position 3 is `9`."""
    padded = (vin.strip() + "*" * 17)[:17]
    masked = padded[:8] + "*" + padded[9:]
    return (masked[:14] if masked[2] == "9" else masked[:11]).upper()


def _keys(rows: Iterable[dict[str, Any]], element_key: str, element_id: int, keys: str) -> str | None:
    return next((r.get(keys) for r in rows if r.get(element_key) == element_id), None)


def _unpinned(case: Case, oracle_rows: list[dict[str, Any]]) -> list[Difference]:
    """A pinned VIN whose oracle model year doesn't come from its descriptor.

    Without this, a descriptor neither side reads would decode through the usual
    passes, both sides would agree, and the gate would count it as checked.
    """
    descriptor = vin_descriptor(case.vin)
    theirs = _keys(oracle_rows, "itemelementid", 29, "itemkeys")
    if theirs == descriptor:
        return []
    mine = _keys(case.elements, "element_id", 29, "keys")
    return [Difference(case.vin, case.kind, "Model Year", f"keys, not {descriptor!r}", theirs, mine)]


def differences(case: Case, oracle_rows: list[dict[str, Any]]) -> list[Difference]:
    """The gated elements' differences between the oracle's rows and the wheel's."""
    theirs = [normalize.from_oracle(r) for r in oracle_rows if r["itemelementid"] in GATED]
    mine = [normalize.from_ultravin(e) for e in case.elements if e.get("element_id") in GATED]
    d = normalize.diff_rows(theirs, mine)
    out = [
        Difference(case.vin, case.kind, _element_name(fd["element_id"]), fd["field"], fd["oracle"], fd["ultravin"])
        for fd in d["field_diffs"]
    ]
    out += [
        Difference(case.vin, case.kind, _element_name(r["element_id"]), "row", r["value"], None) for r in d["missing"]
    ]
    out += [
        Difference(case.vin, case.kind, _element_name(r["element_id"]), "row", None, r["value"]) for r in d["extra"]
    ]
    if case.kind == "pinned":
        out += _unpinned(case, oracle_rows)
    # A missing or extra row already changes the group sequence; the order is a
    # difference of its own only when both sides hold the same rows.
    if not d["order_ok"] and not d["missing"] and not d["extra"]:
        group_order = [r["group_name"] for r in theirs], [r["group_name"] for r in mine]
        out.append(Difference(case.vin, case.kind, "group order", "group_name", *group_order))
    return out


def compare(
    cases: Iterable[Case],
    decode: Callable[[str], list[dict[str, Any]]],
    registered_crashes: frozenset[str],
) -> Report:
    """Decode every case with `decode` (the oracle) and collect the differences.

    `decode` raises `OracleCrashError` when the oracle has no answer for a VIN.
    """
    compared = 0
    found: list[Difference] = []
    excused: list[str] = []
    for case in cases:
        try:
            rows = decode(case.vin)
        except OracleCrashError as e:
            if case.vin in registered_crashes:
                excused.append(case.vin)
            else:
                found.append(Difference(case.vin, case.kind, "oracle", "crash", str(e), None))
            continue
        compared += 1
        found += differences(case, rows)
    return Report(compared, found, excused)


def wheel_cases(
    wheel: Path,
    *,
    pinned: list[str],
    cover: int | None,
    seeded: int,
    generate: int,
    seed: int,
) -> tuple[dict[str, Any], list[Case]]:
    """Install `wheel` into a throwaway environment and read its VINs and decodes.

    `pinned` VINs are decoded first, ahead of the wheel's own.
    """
    args = {
        "pinned": pinned,
        "cover": cover,
        "seeded": seeded,
        "generate": generate,
        "seed": seed,
        "gated": sorted(GATED),
    }
    cmd = [
        "uv",
        "run",
        "--no-project",
        "--isolated",
        "--python",
        sys.executable,
        "--with",
        str(wheel.resolve()),
        "--",
        "python",
        "-I",
        "-c",
        _WHEEL_SIDE,
        json.dumps(args),
    ]
    proc = subprocess.run(cmd, capture_output=True, text=True, check=False)
    if proc.returncode != 0:
        msg = f"the wheel's decodes failed (exit {proc.returncode}):\n{proc.stderr}"
        raise GateError(msg)
    header, *lines = proc.stdout.splitlines()
    cases = [Case(**json.loads(ln)) for ln in lines if ln.strip()]
    return json.loads(header), cases


def check_installed(info: dict[str, Any], repo: Path = REPO) -> None:
    """Fail unless `ultravin` came from outside this repository, so from the wheel."""
    module = Path(info["module"]).resolve()
    if module.is_relative_to(repo):
        msg = f"the decodes came from {module}, inside this repository, not from the wheel"
        raise GateError(msg)


# `fast_procs()` in scripts/oracle.sh rewrites `on commit drop` to this text, and
# NHTSA's procedures never contain it. Aggregates have no function definition.
_FAST_PROCS_SQL = """
select count(*) as n from pg_proc p join pg_namespace ns on ns.oid = p.pronamespace
where ns.nspname = 'vpic' and p.prokind in ('f', 'p')
  and pg_get_functiondef(p.oid) like '%on commit delete rows%'
"""


def check_unmodified(conn: Any) -> None:
    """Fail when the oracle was loaded with ULTRAVIN_ORACLE_FAST_PROCS=1."""
    with conn.cursor() as cur:
        cur.execute(_FAST_PROCS_SQL)
        row = cur.fetchone()
    if row and row["n"]:
        msg = (
            f"the oracle holds {row['n']} rewritten procedure(s): reload it with "
            "ULTRAVIN_ORACLE_FAST_PROCS unset, so that it runs NHTSA's unmodified spvindecode"
        )
        raise GateError(msg)


def pinned_descriptors(conn: Any) -> list[str]:
    """The VIN descriptors the oracle's `vpic.VinDescriptor` fixes to a model year."""
    # Lazy, like _oracle_decoder: importing this module must not need psycopg.
    import psycopg  # noqa: PLC0415

    try:
        with conn.cursor() as cur:
            cur.execute("select descriptor from vpic.vindescriptor order by descriptor")
            return [row["descriptor"] for row in cur.fetchall()]
    except psycopg.errors.UndefinedTable as e:
        msg = "the oracle has no vpic.VinDescriptor, so no fixed model year is checked"
        raise GateError(msg) from e


def pinned_vin(descriptor: str) -> str:
    """A VIN with `descriptor` (`fVinDescriptor`'s 11 or 14 characters, `*` at
    position 9), a serial of 1s and a valid check digit."""
    chars = list(descriptor.ljust(17, "1"))
    chars[8] = "0"  # weight 0: any valid character leaves the digit unchanged
    chars[8] = generator.check_digit(chars)
    return "".join(chars)


def pinned_vins(conn: Any) -> list[str]:
    """A VIN for each descriptor the oracle pins; fails when it pins none."""
    descriptors = pinned_descriptors(conn)
    if not descriptors:
        msg = "the oracle's vpic.VinDescriptor holds no descriptor, so no fixed model year is checked"
        raise GateError(msg)
    return [pinned_vin(d) for d in descriptors]


def _oracle_decoder(conn: Any) -> Callable[[str], list[dict[str, Any]]]:
    # Lazy, like scripts.parity.oracle: importing this module must not need psycopg.
    import psycopg  # noqa: PLC0415

    def decode(vin: str) -> list[dict[str, Any]]:
        try:
            return oracle.decode(conn, vin)
        except (psycopg.OperationalError, psycopg.InterfaceError):
            # A lost connection says nothing about the VIN, so it never reads as a
            # crash the registry could excuse: it stops the gate.
            raise
        except psycopg.Error as e:
            raise OracleCrashError(repr(e)[:200]) from e

    return decode


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description="Compare a built wheel with NHTSA's unmodified spvindecode.")
    ap.add_argument("wheel", type=Path, help="the built wheel (.whl)")
    ap.add_argument("--cover", type=int, default=None, help="VINs from cover_vins() (default: all of them)")
    ap.add_argument("--seeded", type=int, default=1000, help="VINs from seeded() (default 1000)")
    ap.add_argument("--generate", type=int, default=1000, help="VINs from generate() (default 1000)")
    ap.add_argument("--seed", type=int, default=0, help="generate()'s seed (default 0)")
    args = ap.parse_args(argv)
    # An empty path resolves to the repository root, and `uv run --with` would
    # then build and test the source tree instead of the artifact.
    if not args.wheel.is_file() or args.wheel.suffix != ".whl":
        ap.error(f"not a wheel file: {str(args.wheel)!r}")

    started = time.monotonic()
    try:
        # batch=1 keeps the connection in autocommit, so one oracle error cannot
        # abort a transaction that later decodes run in.
        with oracle.connect(batch=1) as conn:
            check_unmodified(conn)
            info, cases = wheel_cases(
                args.wheel,
                pinned=pinned_vins(conn),
                cover=args.cover,
                seeded=args.seeded,
                generate=args.generate,
                seed=args.seed,
            )
            check_installed(info)
            kinds = {k: sum(c.kind == k for c in cases) for k in ("pinned", "cover", "seeded", "generate")}
            print(f"release-gate: ultravin {info['version']} from {info['module']}", file=sys.stderr)
            print(f"release-gate: {len(cases)} VINs {kinds}", file=sys.stderr)
            with_body, outside = check_bodies(cases, info["model_bodies"])
            for u in outside:
                print(u.line())
            print(
                f"release-gate: {len(outside)} of {with_body} decoded model, body and year(s) "
                f"outside {len(info['model_bodies'])} model_bodies() rows",
                file=sys.stderr,
            )
            with_trim, unlisted = check_trims(cases, info["model_trims"])
            for u in unlisted:
                print(u.line())
            print(
                f"release-gate: {len(unlisted)} of {with_trim} decoded model and trim(s) "
                f"outside {len(info['model_trims'])} model_trims() rows",
                file=sys.stderr,
            )
            report = compare(cases, _oracle_decoder(conn), ORACLE_CRASH_VINS)
    except GateError as e:
        print(f"release-gate: {e}", file=sys.stderr)
        return 1

    for d in report.differences:
        print(d.line())
    print(
        f"release-gate: {len(report.differences)} difference(s) over {report.compared} VINs compared; "
        f"{len(report.excused_crashes)} registered oracle crash(es) skipped; "
        f"{time.monotonic() - started:.0f}s",
        file=sys.stderr,
    )
    if report.compared == 0:
        print("release-gate: no VIN was compared", file=sys.stderr)
    if with_body == 0:
        print("release-gate: no VIN decoded to a model and a body", file=sys.stderr)
    return 0 if report.ok and with_body and not outside and not unlisted else 1


if __name__ == "__main__":
    raise SystemExit(main())
