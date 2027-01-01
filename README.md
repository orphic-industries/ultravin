# ultravin

<p align="center">
  <a href="https://github.com/blackthorn-interstellar/ultravin/actions/workflows/ci.yaml"><img src="https://img.shields.io/github/actions/workflow/status/blackthorn-interstellar/ultravin/ci.yaml?branch=master&label=CI&logo=github" alt="CI Status"></a>
  <a href="https://pypi.org/project/ultravin/"><img src="https://img.shields.io/pypi/v/ultravin?logo=pypi&logoColor=white" alt="PyPI Version"></a>
  <a href="https://github.com/blackthorn-interstellar/ultravin/blob/master/LICENSE"><img src="https://img.shields.io/github/license/blackthorn-interstellar/ultravin" alt="License"></a>
</p>

**An extremely fast, fully offline NHTSA vPIC VIN decoder, written in Rust.**

<p align="center">
  <img src="assets/benchmark.svg" alt="VINs decoded per second, disk to disk, on 1, 4 and 8 cores: ultravin on sorted New York registrations 2,228,699 / 5,964,441 / 8,352,664, on random synthetic VINs 231,148 / 820,746 / 1,245,910, vs corgi v3 83, corgi v2 33, NHTSA MSSQL 22.5, NHTSA Postgres 19.5" width="640">
</p>

- ⚡️ ~371,000× faster than NHTSA's own `spVinDecode` — 8.4 million VIN/s on 8 cores, file in to file out, on New York's real registrations
- 🦀 Pure Rust core, shipped as a Python library and a Rust crate
- 📦 The entire vPIC vehicle database baked into the wheel
- 🔌 Fully offline — no network, no database, no data files at runtime
- 🎯 Full-field vPIC parity, tested across decoding rules and their interactions — with documented upstream defects corrected ([accuracy policy](docs/ACCEPTANCE.md), [evidence](docs/KNOWN_DEVIATIONS.md))
- 🐍 Installable via `pip`, with a CLI and a library API
- 🗃️ Parquet in, parquet out — decodes a dataset of any size in the memory of one chunk

ultravin brings the complete `spVinDecode` algorithm into your process: vehicle
attributes, model-year resolution, VIN correction, errors, and provenance.
It checks every output field against NHTSA's unmodified Postgres procedure and
corrects documented defects in the upstream data and procedures. You get vPIC
fidelity with better answers on those defective cases, at **over 370,000× the
NHTSA SQL Server baseline** on 8 cores.
[Benchmarks and reproduction](docs/BENCHMARKS.md).

The complete vehicle database ships inside the binary. No network, no database
server, no runtime data files. Install it and decode.

## This fork

This repository is a fork of ultravin that publishes one thing: a GitHub
release of wheels for each NHTSA vPIC month. It publishes nothing to PyPI or
crates.io, and nothing in it merges a pull request.

It runs three workflows:

- `ci.yaml` checks code on every pull request and on `master`.
- `security.yaml` runs the security scanners.
- `vpic-release.yaml` builds a month's wheels, compares them with NHTSA's
  procedure, and publishes the release.

### How a month becomes a release

1. Every day at 20:23 UTC, `vpic-release.yaml` runs `scripts/refresh.py detect`
   to find a month newer than the one `vpic/manifest.json` pins.
2. For a new month, the workflow downloads the dump, records its SHA-256, runs
   the importer (`make data`), and builds three wheels: linux x86_64
   (`manylinux_2_17`), linux aarch64 (`manylinux_2_28`) and macOS arm64.
3. The workflow loads the dump into the Postgres oracle and runs
   `scripts/parity/release_gate.py` on the linux x86_64 wheel. The gate decodes
   VINs the wheel generates from its own data, and a VIN for each prefix that
   NHTSA's `VinDescriptor` table fixes to a model year, with the wheel and with
   NHTSA's unmodified `spvindecode`, and fails on any difference. It also fails when a
   VIN decodes to a model and a body that the wheel's `model_bodies()` doesn't
   list for the VIN's model year, and when a VIN decodes to a model and a trim
   that the wheel's `model_trims()` doesn't list for the model.
4. If the comparison passes, the workflow pushes `data/vpic-<YYYY_MM>` and opens
   a pull request into `master`. A person reviews and merges it. If the
   organization doesn't allow GitHub Actions to create pull requests, the run
   fails once with a link to the branch, and a person opens the pull request.
5. The next run on `master` builds the month that the manifest now pins, runs
   the same comparison, and publishes the release. While the pinned month has
   no release, it goes before any newer month NHTSA has posted. A run publishes only from
   `master`, only after the comparison passes, and only when no release of that
   month's tag exists.

The release tag and the wheel version both carry the month: tag
`v4.0.1-vpic2026_12` holds wheels of version `4.0.1+vpic.2026.12`. To release
a month again after a code change, set `MONTH_BUILD` in `vpic-release.yaml` to
the month and a build number from 2: `2026_12.2` publishes tag
`v4.0.1-vpic2026_12.2` with wheels of version `4.0.1+vpic.2026.12.2`, and the
month's earlier release stays. The release
lists each wheel's SHA-256 in its notes and in `SHA256SUMS`.
`ultravin.provenance()` reports the month inside the wheel.

To run it by hand, dispatch `vpic-release.yaml` from the **Actions** tab, with
a `month` to build that month instead of probing NHTSA. A pull request that
changes the workflow, `vpic/` or the comparison runs every step except the
data pull request and the release.

## Getting Started

### Installation

```bash
uv add ultravin
```

Prebuilt wheels require **Python 3.10+** and nothing else: no dependencies, and
the data ships inside the wheel.

### Usage

From Python:

```python
import ultravin

r = ultravin.decode("1HGCM82633A004352")

r["model_year"]  # 2003
r["wmi"]  # '1HG'
r["check_digit_valid"]  # True
r["error_codes"]  # [0]

# `attributes` is the decoded vehicle, one entry per vPIC variable:
r["attributes"]["Make"]  # 'HONDA'
r["attributes"]["Model"]  # 'Accord'
```

`decode(vin)` returns a `dict` with keys `vin`, `wmi`, `descriptor`,
`model_year`, `error_codes`, `check_digit_valid`, `corrected_vin`, and
`attributes` — a single `variable -> value` mapping. Values are `str`, except the
free-text note fields listed in `ultravin.MULTI_VALUED`, which are **always**
`list[str]`: those are the only vPIC elements allowed to repeat within one
decode, and each row is a separate note rather than a competing value.

Decode many at once with `decode_batch`:

```python
results = ultravin.decode_batch(["1HGCM82633A004352", "5YJ3E1EA7JF000000"])
```

If you already know a vehicle's model year, pass it — the same optional hint the
vPIC API calls `modelyear`. It matters for pre-2010 vehicles, where the VIN's
year character is ambiguous (`A` means 1980 *or* 2010): the hinted year gets its
own decode pass that competes against the VIN-derived one, and a hint that
contradicts the decoded year adds error code 12.

```python
ultravin.decode("1HGCM82633A004352", year=1995)  # decodes as a 1995
ultravin.decode_batch(vins, years=[2011, None, 1987])  # one entry per VIN
```

### Provenance: `full=True`

The default keeps the value and drops the provenance. If you need to know *where*
a value came from — `source`, over half of all rows being vehicle-type defaults
rather than something the VIN encodes — or the raw vPIC `attribute_id`, pass
`full=True`:

```python
r = ultravin.decode("1HGCM82633A004352", full=True)

next(e for e in r["elements"] if e["variable"] == "Make")
# {'group_name': 'General', 'variable': 'Make', 'value': 'HONDA', 'source': 'pattern - model', …}
```

`full=True` replaces `attributes` with `elements`, a list of per-attribute dicts
(`group_name`, `variable`, `value`, `element_id`, `attribute_id`, `source`,
`pattern_id`, …), and works the same on `decode_batch`, `decode_json` and
`decode_batch_json`. It is **~2× slower end to end**: decoding is not the
expensive part, and `elements` costs ~615 dict entries per VIN against the
default's ~41.

`ultravin.ELEMENTS` maps each variable name to its static metadata
(`element_id`, `group_name`, `data_type`, …). Pin to `element_id` if you need a
key that survives NHTSA renaming a variable between data releases.

Five functions list vPIC's tables whole from the embedded data, with vPIC's ids:

```python
ultravin.lookup("make")[0]
# {'id': 440, 'name': 'Aston Martin'}
ultravin.models()[0]
# {'id': 1684, 'name': 'V8 Vantage', 'make_ids': [440], 'vehicle_type_ids': [2]}
next(r for r in ultravin.model_bodies() if r["model_id"] == 1861)  # Accord
# {'model_id': 1861, 'body_id': 3, 'years': (1981, 1986)}
next(r for r in ultravin.model_trims() if r["model_id"] == 1825)["trims"][:3]  # CTS
# ['Base', 'Eco Luxury Package', 'Luxury']
next(w for w in ultravin.wmis() if w["wmi"] == "1FT")
# {'wmi': '1FT', 'manufacturer_id': 976, 'manufacturer': 'FORD MOTOR COMPANY', 'vehicle_type_id': 3,
#  'vehicle_type': 'Truck', 'truck_type': None, 'filed_years': [(1981, None)]}
```

- `lookup(table)` takes any lookup table a decode reads, such as `make`,
  `vehicletype`, `bodystyle`, `drivetype`, `fueltype`,
  `grossvehicleweightrating` or `electrificationlevel`. A name keeps the
  table's spelling (`Ford`), not the decode's label (`FORD`).
- `models()` gives each model the makes `make_model` links it to, and the
  vehicle types of the WMIs whose VIN schemas decode it. Its first call scans
  the decode patterns once.
- `model_bodies()` lists the bodies vPIC allows each model, one row per model,
  body (a `bodystyle` id) and span of model years, where a `None` end is open.
  A body is possible in a year when one VIN could decode to both the model and
  the body then, through any VIN schema the WMI has in force, an engine model
  or a vehicle spec. A `body_id` of `None` means vPIC gives some of those
  vehicles no body: a model pattern meets no Body Class pattern, or a key or a
  body id can't be read. Its first call scans the decode patterns once.
- `model_trims()` lists the trims vPIC can decode for each model, one row per
  model with a sorted `trims` list. A trim is possible when one VIN could
  decode to both the model and the trim, through any VIN schema the WMI has
  in force in a span of years, an engine model or a vehicle spec. A trim
  keeps the decoder's spelling (`V`, `V Series` and `V-Series` are three
  trims), without the spaces around it. A blank trim and `Not Applicable` are
  left out. Its first call scans the decode patterns once.
- `wmis()` lists every WMI row, including rows whose publication date hasn't
  arrived, which decoding skips. `filed_years` merges the model years of the
  WMI's VIN schemas, and a `None` end is open. It raises `ValueError`, naming
  the WMI, on a row vPIC holds wrong.

From the command line:

```bash
ultravin decode 1HGCM82633A004352             # JSON object
ultravin decode 1HGCM82633A004352 --year 1995 # with a caller model-year hint
ultravin decode 1HGCM82633A004352 --full      # with per-element provenance
ultravin decode-batch vins.txt                # one VIN per line -> JSON array
ultravin decode-batch - --jsonl < vins.txt    # stdin -> streaming JSON Lines
ultravin decode-batch vins.txt --jsonl --batch-size 1000
ultravin info                                # decoder version + data identity as JSON
ultravin version
```

`decode-batch` accepts `VIN,year` on each input line. JSONL mode processes
bounded chunks and emits complete JSON objects in input order, ready for shell
pipelines. By default it decodes on the native stream, result cache included,
and writes each worker batch as it finishes, under an 8 MiB working-buffer
target; pass `--batch-size N` to pin a measured size or `--batch-memory-mb N`
to change the automatic target. If a later input line is malformed, the command
exits with an error; already-emitted lines remain valid results.

### Reproducible results

Every batch automatically captures one clock for the whole job. That includes
Python and Rust batches, CLI input loading, every JSONL chunk, and every file in
a Parquet stream. A job that spans a date or year boundary keeps using its
starting instant.

Pin the package version and freeze the decode clock when a job needs to produce
the same answers on a later date:

```python
from datetime import datetime, timezone

as_of = datetime(2026, 9, 1, tzinfo=timezone.utc)
r = ultravin.decode("1HGCM82633A004352", now=as_of)
results = ultravin.decode_batch(vins, now=as_of)
identity = ultravin.provenance()
# data_month, artifact_blake3, decoder_version
```

`now=` also works on the JSON APIs and `decode_stream`. It controls publication
dates and year resolution; `year=` remains the vehicle's model-year hint.
Naive datetimes mean UTC. Each stream captures one clock reading for the whole
job, and its Arrow/Parquet metadata records the data identity and decode clock:
`ultravin.data_month`, `ultravin.artifact_blake3`, `ultravin.decoder_version`,
and `ultravin.now_micros` (Unix epoch microseconds).

## Rust

The engine is its own crate, [`ultravin`](https://crates.io/crates/ultravin):
`cargo add ultravin`, then

```rust
let r = ultravin::decode("1HGCM82633A004352", None);
assert_eq!(r.model_year, Some(2003));
```

The 83 MB vPIC database is too big for crates.io, so the first build fetches it
from the matching GitHub release, verifies it, caches it per machine and bakes it
into your binary — runtime stays fully offline. Offline builds and runtime
loading: [crates/ultravin/README.md](crates/ultravin/README.md).

## Datasets

For bulk work there is `decode_stream` — a stream of decoded Arrow batches,
without a single row ever becoming a Python object:

```python
import ultravin

rows = ultravin.decode_stream("registrations.parquet").to_parquet("decoded.parquet")

rows  # 4812004 — the rows written, not the rows themselves
```

Parquet output replaces its destination only after every batch and the footer
have been written successfully. A failed decode leaves an existing output intact.

The source is a parquet file, a directory of `*.parquet` read in sorted order, or
anything speaking the Arrow C data interface — so the same call takes a pandas
`DataFrame` (pandas ≥ 2.2, with pyarrow installed), a pyarrow `Table`, a polars
`DataFrame`, a duckdb result, or a `RecordBatchReader`. A `DecodeStream` is
itself an Arrow source, which is what lets it hand the decode straight to
whatever you already use:

```python
import pandas as pd, polars as pl, pyarrow as pa, duckdb

df = pd.DataFrame({"vin": ["1HGCM82633A004352", "5YJ3E1EA7KF328931"]})

pl.DataFrame(ultravin.decode_stream(df))  # -> polars
pa.table(ultravin.decode_stream(df))  # -> pyarrow
ultravin.decode_stream(df).to_pandas()  # -> pandas (needs pandas + pyarrow)

stream = ultravin.decode_stream(df)  # duckdb resolves the name from scope
duckdb.sql("select Make, count(*) from stream group by 1")
```

Each stream is single-use — note the fresh `decode_stream(...)` on every line
above. It pulls from a source that has already moved on, so a second consumer
would get a silently truncated result; consuming one twice raises `RuntimeError`
rather than handing back a short answer. Call `decode_stream` again to re-read.

### Picking columns

`columns=` takes vPIC variable names, `element_id`s, or both together; omit it for
every publicly decodable element:

```python
ultravin.decode_stream("registrations.parquet", columns=["Make", "Model", 13])
```

**Pin to `element_id` for anything long-lived.** The id is the one key NHTSA does
not rename between monthly data releases.

### Column naming and schema drift

Naming output columns after vPIC variables means a data refresh can silently
change your table's shape — NHTSA renames variables, and `Displacement (L)`
becoming something else takes every downstream query with it. `column_names="id"`
labels each projected column `attr_<element_id>` instead, which never moves:

```python
ultravin.decode_stream(src, columns=[26, 13], column_names="id")
# -> vin, decoded_model_year, attr_26, attr_13
```

Passthrough columns (the source VIN column, the source year column, and
`decoded_model_year`) keep their own names in both modes; only the projection is
renamed. The default is `"variable"` — reach for `"id"` when the output feeds a
persisted schema rather than a human.

You never lose the other name. Every projected column carries **both** keys as
Arrow field metadata, in both modes, and they survive the parquet round-trip:

```python
table = pa.table(ultravin.decode_stream(src, columns=[26, 13], column_names="id"))
{f.name: dict(f.metadata) for f in table.schema if f.metadata}
# {'attr_26': {b'element_id': b'26', b'variable': b'Make'},
#  'attr_13': {b'element_id': b'13', b'variable': b'Displacement (L)'}}
```

### Columns and layout

The VIN column is found by name (`vin`, case-insensitively) and then, for a
parquet source, by sniffing the leading rows — as is the optional caller-year
column (`year`, `model_year`, …); pass `vin_column=`/`year_column=` to name them
outright. Any text encoding works: `Utf8`, `LargeUtf8`, `Utf8View`, or the
dictionary a pandas categorical arrives as.

The output holds the VIN and caller year passed through, then
`decoded_model_year` (named so it cannot collide with an input column called
`model_year`), then one column per projected element — string, `int64` or
`float64` following vPIC's own `data_type`, with an empty value written as null.
Row order and row count always equal the input's: an undecodable VIN is a row of
nulls, never a raise and never a dropped row.

By default, `batch_size="auto"` adapts Parquet and Arrow work chunks to measured
throughput under a 64 MiB working-buffer budget. A shipped predictor uses the
worker count and a short single-core measurement on real input rows to choose
the starting size; runtime feedback then refines it. See the
[predictor and heatmaps](docs/BATCH_PREDICTOR.md), or call
`ultravin.predict_batch_size(workers=12, single_core_rows_per_second=100_000)`
to inspect an estimate. Change the working-buffer target with
`batch_memory_mb=`. It is a budget for buffers ultravin builds for the current
batch, not a process-RSS limit, and it does not include buffers retained by an
upstream Arrow producer. Adaptation respects `RAYON_NUM_THREADS`; it never
changes the process-global worker pool.

Pass an integer for fixed-size Parquet chunks. With an Arrow source an explicit
integer preserves the producer's batches and only sets the parquet row-group
size of `to_parquet`. In either mode the GIL is released while Rust decodes, and
memory stays bounded independently of total source rows. Reading and writing
parquet is the same Rust as the decoding, so this path needs no pyarrow and no
other install; only the pyarrow/polars/pandas hand-offs need those libraries.

From the command line:

```bash
ultravin decode-parquet registrations.parquet decoded.parquet --columns Make,Model
ultravin decode-parquet parts/ decoded.parquet --columns 26,28 --vin-column chassis_no
ultravin decode-parquet registrations.parquet decoded.parquet --column-names id
```

### Compact output

Real fleets repeat: in New York's registrations 97% of VINs decode to a vehicle
an earlier VIN already did. `decode-compact` writes each such vehicle once, which
on that file (sorted) runs more than three times as fast as `decode-parquet`: 8.4M
VIN/s on 8 cores, disk to disk.

```bash
ultravin decode-compact registrations.parquet decoded/  # or a text file, one VIN per line
```

`decoded/vins.parquet` has one row per input VIN, in input order: the VIN as given
and a `vehicle_id`. `decoded/vehicles.parquet` has every other `decode-parquet`
column, one row per `vehicle_id`. Join them for the wide table:

```sql
SELECT * EXCLUDE (vehicle_id)
FROM 'decoded/vins.parquet' JOIN 'decoded/vehicles.parquet' USING (vehicle_id);
```

`--columns`, `--column-names` and the VIN/year column options work as above;
from Python it is `ultravin.decode_compact(src, dst_dir)`.

## Benchmarks

How many VINs each engine decodes **per second**, measured against the NHTSA
MSSQL `spVinDecode` baseline of 22.5 VIN/s.

| engine | 1 core | 4 cores | 8 cores | 8 cores vs NHTSA MSSQL |
|---|---:|---:|---:|---:|
| **ultravin** — sorted (New York registrations) | **2,228,699** | **5,964,441** | **8,352,664** | ~371,229× faster |
| **ultravin** — random (synthetic, no repeats) | **231,148** | **820,746** | **1,245,910** | ~55,374× faster |

| engine | VIN/s | vs NHTSA MSSQL |
|---|---:|---:|
| corgi v3 — `@cardog/corgi` (binary index) | ~83 | ~3.7× faster |
| corgi v2 — `@cardog/corgi` 2.0.1 (SQLite) | ~33 | ~1.5× faster |
| NHTSA MSSQL — `spVinDecode` (SQL Server) | 22.5 | 1× (baseline) |
| NHTSA Postgres — `spvindecode` | 19.5 | ~1.2× slower |
| NHTSA vPIC web API — public rate limit | ~10 | ~2.25× slower |

The ultravin rows are whole jobs a customer can run: `ultravin decode-compact`
reads a Parquet file of VINs and writes the decoded [compact output](#compact-output)
to disk, timed from process start to exit. November 29, 2026,
Apple M2 Max (eight performance and four efficiency cores), one full-corpus run per figure.

- **Sorted** is every 17-character VIN in New York's public
  [registration file](https://data.ny.gov/d/w4pv-hbkt), 11,926,226 unique VINs,
  sorted. 97% of them decode to a vehicle an earlier VIN already did, and
  ultravin decodes and writes each such vehicle once.
- **Random** is 20,000,000 unique synthetic VINs in random order, about 95% valid
  and 5% with one realistic defect. Nothing repeats, so this is the floor: every
  VIN is decoded and written in full.

On one core that is ~99,053× and ~10,273× the NHTSA rate. The four efficiency
cores add little: twelve workers reach 8,648,807 VIN/s sorted and 1,228,556
random ([details](docs/BENCHMARKS.md#headline-disk-to-disk-november-29-2026)).

### By output

The same decoder behind every way of getting results out, run for up to
60 seconds per cell over the full 11,926,226 sorted New York VINs, with the
output actually consumed: files written, strings built, every field of every
result read. Fast paths finish the entire 11.9M-VIN corpus in a few seconds;
slower paths stop between chunks once 60 seconds have elapsed (e.g.,
`decode_batch(full=True)` decodes 6.21M VINs in 60.1s).

<p align="center">
  <img src="assets/api-benchmark.svg" alt="VINs per second by output path on 1, 4 and 8 cores; the figures are in the table below" width="720">
</p>

| output | 1 core | 4 cores | 8 cores | peak memory |
|---|---:|---:|---:|---:|
| `ultravin decode-compact` — `vins.parquet` + `vehicles.parquet` on disk | 2,173,951 | 6,016,138 | 8,521,109 | 0.7 GB |
| Rust `ArrowDecoder::decode_batch` — all columns in memory | 1,669,849 | 5,830,411 | 7,265,024 | 1.7 GB |
| Rust `decode_batch_json_at`, flat — one JSON string | 1,509,940 | 4,514,547 | 5,613,951 | 2.4 GB |
| Python `decode_stream` — Arrow batches into pyarrow | 1,938,919 | 4,370,424 | 5,535,313 | 0.5 GB |
| `ultravin decode-parquet` — one wide Parquet file on disk | 659,947 | 1,775,326 | 2,530,365 | 0.5 GB |
| Python `decode_batch_json` — one JSON string | 1,025,940 | 1,568,364 | 1,739,952 | 11.9 GB |
| Rust `decode_batch_json_at`, full — one JSON string | 423,557 | 1,060,646 | 1,497,738 | 7.3 GB |
| `ultravin decode-batch --jsonl` — JSON lines on disk | 871,646 | 889,275 | 1,189,391 | 0.4 GB |
| Python `decode_batch` — a dict per VIN | 772,245 | 933,604 | 968,096 | 1.5 GB |
| Rust `decode_batch_flat_at` — flat results, every field read | 409,174 | 809,330 | 919,864 | 2.0 GB |
| Rust `decode_batch_stream_at` — full results, every field read on the calling thread | 659,720 | 744,245 | 741,039 | 1.2 GB |
| Rust `decode_batch_at` — full results, every field read | 554,571 | 651,985 | 665,690 | 2.0 GB |
| Python `decode_batch(full=True)` — a dict per VIN with every element | 100,794 | 103,052 | 103,293 | 2.1 GB |

What the result is made of decides the speed, not the decode. A full result
carries every vPIC element with 15 fields each; building a Python dict or a JSON
object for each costs far more than decoding it, and Python builds dicts on one
thread.
Where vehicles repeat, every path but the plain Rust results builds each
distinct vehicle's output once and reuses it. Peak memory for the in-memory
cells includes holding all 11.9M input VIN strings in the driver process
(~0.5 GB in Rust, ~1.1 GB as a Python `list[str]`); the streaming file/Parquet
paths stay at 0.4–0.7 GB.
Reproduce with `uv run --frozen python -m scripts.bench.api_compare --corpus ny-sorted=target/bench/ny/ny-corpus-sorted.txt --workers 1 --workers 4 --workers 8 --seconds 60`;
per-cell row counts, timed durations, and the synthetic corpus are in [the benchmark notes](docs/BENCHMARKS.md#by-output-november-29-2026).

ultravin runs in-process with the database embedded — no server, no round-trip.
The corgi rows are derived from that project's published per-VIN latency, and
the vPIC web API row is its published request rate limit rather than a decode
time; neither was re-measured here.
[Methodology, inputs, caveats, reproduction, and prior sessions](docs/BENCHMARKS.md).

## Documentation

- [Vision](docs/VISION.md) — what this is, and what it deliberately is not
- [Benchmarks](docs/BENCHMARKS.md) — the numbers, the methodology, how to reproduce them
- [End-to-end performance](docs/PERFORMANCE_2026_09_13.md) — throughput, startup, and memory across all output paths
- [Performance improvements](PERFORMANCE_IMPROVEMENTS.md) — the optimization history, measured gains, tradeoffs, and rejected experiments
- [Acceptance](docs/ACCEPTANCE.md) — the parity policy: what counts as passing, how a divergence is adjudicated
- [Known deviations](docs/KNOWN_DEVIATIONS.md) — the vPIC defects ultravin does not reproduce, with evidence
- [Corpora](docs/CORPUS.md) — `generate`, `cover_vins`, `sweep`: hitting every decode behaviour with the fewest VINs
- [Data refresh](docs/DATA_REFRESH.md) — how to integrate a monthly NHTSA dump behind parity gates
- [Builds and releases](docs/RELEASE.md) — tags, wheels, the embedded artifact, and the monthly GitHub release

## License

MIT. The embedded NHTSA vPIC data has its own provenance — see [NOTICE](NOTICE).
