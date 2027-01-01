//! Loader and query surface over the embedded artifact.
//!
//! The artifact bytes are validated **once** (`rkyv::access`) and then held as-is;
//! every accessor returns a reference *into the archived buffer* (true zero-copy)
//! — no owned [`crate::tables::VpicData`] is ever materialized. Loading is just a
//! validate + pointer compute, so cold-start does not pay a ~75 MB deserialize.
//!
//! Archived integers are little-endian wrappers (`rkyv::rend`); accessors call
//! `.to_native()` at the comparison/return boundary. Both backends (embedded
//! `include_bytes!` and external `mmap`) feed the same validated archived bytes,
//! so they decode identically by construction.

use std::borrow::Cow;
use std::sync::OnceLock;

use crate::cover::KeyBox;
use crate::hash::IntMap;
use crate::matcher::PatternIndex;
use crate::tables::{check_header, validate_body};
use crate::tables::{
    ArchivedConversion, ArchivedDefaultValue, ArchivedElement, ArchivedEngineModel,
    ArchivedEngineModelPattern, ArchivedLookupRow, ArchivedMakeModel, ArchivedPattern,
    ArchivedVSpecPattern, ArchivedVSpecSchema, ArchivedVSpecSchemaModel,
    ArchivedVSpecSchemaPattern, ArchivedVSpecSchemaYear, ArchivedVinSchema, ArchivedVpicData,
    ArchivedWmi, ArchivedWmiMake, ArchivedWmiVinSchema, HEADER_LEN,
};

/// 16-byte-aligned wrapper so `include_bytes!` (align 1) can be `rkyv::access`ed
/// in place. `HEADER_LEN` (64) is a multiple of 16, so the body at that offset
/// inherits the alignment of the whole blob.
#[repr(C, align(16))]
struct Aligned16<T: ?Sized>(T);

/// The artifact baked into the binary (a build product; see `build.rs`), forced
/// to 16-byte alignment so it can be accessed in place with zero copies.
static EMBEDDED: &Aligned16<[u8]> = &Aligned16(*include_bytes!(env!("ULTRAVIN_ARTIFACT")));

/// Owner of the validated archived bytes (keeps the backing memory alive).
enum Backing {
    /// The process-static embedded blob; nothing to own.
    Static,
    /// An owned, 16-aligned copy of the rkyv body (header stripped).
    Owned(rkyv::util::AlignedVec<16>, String),
    /// A memory-mapped artifact file (header included; body at `HEADER_LEN`).
    #[cfg(feature = "external-data")]
    Mmap(memmap2::Mmap),
}

impl Backing {
    /// The 16-aligned rkyv body bytes (no header).
    fn body(&self) -> &[u8] {
        match self {
            Backing::Static => &EMBEDDED.0[HEADER_LEN..],
            Backing::Owned(v, _) => &v[..],
            #[cfg(feature = "external-data")]
            Backing::Mmap(m) => &m[HEADER_LEN..],
        }
    }

    fn artifact_blake3(&self) -> String {
        match self {
            Backing::Static => env!("ULTRAVIN_ACTUAL_ARTIFACT_BLAKE3").to_owned(),
            Backing::Owned(_, digest) => digest.clone(),
            #[cfg(feature = "external-data")]
            Backing::Mmap(m) => crate::tables::compute_artifact_blake3_hex(m),
        }
    }
}

/// Sorted by key. A binary search, not a hash map: WMI bytes come from the
/// artifact, and crafted keys collide under the deterministic Fx hash.
type WmiRangeIndex = Box<[(u64, (usize, usize))]>;

pub(crate) struct WmiStrings {
    pub wmi: String,
    pub vehicle: Option<(String, String)>,
    pub manufacturer: Option<(String, String)>,
    /// Distinct make ids linked to this row, ascending.
    pub makes: Box<[i32]>,
    /// [`Db::makeids_for_wmi_str`] of this row's WMI string.
    pub spec_makes: Box<[i32]>,
}

pub(crate) struct ProjectionMeta {
    pub group_name: Box<str>,
    pub variable: Box<str>,
    pub code: Box<str>,
    pub data_type: Box<str>,
    pub decode: Box<str>,
}

/// The decode database: validated archived bytes plus a pointer to the root.
///
/// The pointer references the heap/static buffer owned by `_backing`; that buffer
/// never moves once allocated (moving `Db` only moves the small owner handle), so
/// the pointer stays valid for the lifetime of the `Db`.
pub struct Db {
    _backing: Backing,
    artifact_blake3: String,
    archive: *const ArchivedVpicData,
    /// Dense `element_id -> slice index` table (`-1` = absent), built once on first
    /// use. Resolution and projection repeatedly consult element metadata, so
    /// an O(1) index avoids searching the element table for every output row.
    element_index: OnceLock<Box<[i32]>>,
    wmi_strings: OnceLock<Box<[OnceLock<Box<WmiStrings>>]>>,
    output_order: OnceLock<Box<[u32]>>,
    /// `element_id -> dense position in public output order` (`u16::MAX` = not
    /// projected), so projection can place items instead of sorting them.
    output_rank: OnceLock<Box<[u16]>>,
    projection_meta: OnceLock<Box<[Option<ProjectionMeta>]>>,
    json_elements: OnceLock<Box<[OnceLock<crate::json::ElementJson>]>>,
    correction_text: OnceLock<Box<[OnceLock<CorrectionPage>]>>,
    /// Initialize lookup tables separately: a first error-code lookup should not
    /// allocate an index for every make/model/engine name in the archive.
    lookup_index: OnceLock<Box<[OnceLock<LookupIndex>]>>,
    /// Dense `element_id -> can this element contribute a pattern match` table
    /// (built once). Index construction uses these immutable element flags to
    /// exclude ineligible rows before they can reach the matching hot path.
    pattern_element_ok: OnceLock<Box<[bool]>>,
    /// One lazily compiled key index per schema, shared by all decoding threads.
    pattern_indexes: OnceLock<Box<[OnceLock<PatternIndex>]>>,
    /// A conversion producing Model can enable vehicle-spec pattern rows even
    /// when no regular/formula schema covers the candidate year.
    model_from_conversion: OnceLock<bool>,
    /// When public variable names are unique, sorted flat rows can be grouped
    /// by adjacent element ids without constructing a per-VIN string hash map.
    unique_public_variables: OnceLock<bool>,
    /// Fixed archive joins: bounded by database rows, including sparse ids.
    schema_positions: OnceLock<Option<RowIndex>>,
    wmi_schema_ranges: OnceLock<Option<RowIndex>>,
    model_make_ranges: OnceLock<Option<RowIndex>>,
    /// Packed WMI bytes -> archive row range. Year selection, core passes and
    /// error correction all consult the same WMI; avoid repeating string searches.
    wmi_index: OnceLock<Box<[OnceLock<WmiRangeIndex>]>>,
    /// The spec join first selects by make and model; keep those candidates in
    /// archive order so decoding need not scan every model of a manufacturer's
    /// every schema. Vehicle type, year and QC checks still run on each pass.
    spec_model_index: OnceLock<IntMap<(i32, i32), Vec<u32>>>,
    /// Randomly seeded: names come from the artifact, and a crafted artifact
    /// could collide them under the deterministic Fx hash.
    engine_name_index: OnceLock<std::collections::HashMap<String, usize>>,
    valid_charset_cache: OnceLock<crate::errors::ValidCharsetCache>,
    /// Vehicle type -> its present default rows, in archive order, with the
    /// datatype test already applied: the default pass runs on every decode.
    default_templates: OnceLock<DefaultTemplates>,
    /// A one-bit-per-slot filter over exception VIN hashes: nearly all decodes
    /// miss, and a miss should not binary-search archive strings. A bitset, not
    /// a hash set, so crafted VINs can at worst saturate it (every lookup then
    /// takes the exact search), never build probe chains.
    vinexception_filter: OnceLock<Box<[u64]>>,
    /// `vpic.VinDescriptor`: descriptor -> model year. Randomly seeded, like
    /// `engine_name_index`.
    descriptor_years: OnceLock<std::collections::HashMap<String, i32>>,
    /// Make id -> its decimal text and uppercase name, filled on first use,
    /// over the Make table's id span: every Make item needs both.
    make_texts: OnceLock<Option<MakeTexts>>,
    /// Elements some conversion reads: most items have none to look up.
    conversion_sources: OnceLock<crate::hash::ElementSet>,
    /// Per WMI string (slot = its first row), the deepest VIN position any of
    /// its pattern keys constrains, filled on first use via `OnceLock` so
    /// concurrent workers share one computation instead of racing on the same
    /// cold WMI.
    wmi_key_depths: OnceLock<Box<[OnceLock<u8>]>>,
    /// Per vinschema row, the deepest VIN position any of its pattern keys
    /// constrains (`>= 11`), filled via `OnceLock` so concurrent workers never
    /// duplicate scans of large shared schemas.
    schema_key_depths: OnceLock<Box<[OnceLock<u8>]>>,
    /// Fallback cache for orphan `vinschemaid`s not present in `vinschema`.
    orphan_schema_key_depths: OnceLock<std::sync::Mutex<IntMap<i32, u8>>>,
    /// Number of `patterns_for` lookups before building the O(1) `pattern_ranges`
    /// index; keeps cold single-VIN decodes off the 67 MiB pattern table scan.
    pattern_lookups: std::sync::atomic::AtomicU32,
    /// `vinschemaid -> pattern` slice bounds, built lazily on batch workloads.
    pattern_ranges: OnceLock<Option<RowIndex>>,
    /// Model id -> vehicle type ids, from one pattern-table scan on the first
    /// [`Db::models`] call.
    model_vehicle_types: OnceLock<IntMap<i32, Box<[i32]>>>,
    /// Every model's possible bodies, from one pass over the pattern table on
    /// the first [`Db::model_bodies`] call.
    model_bodies: OnceLock<Box<[ModelBody]>>,
    /// Every model's possible trims, from one pass over the pattern table on
    /// the first [`Db::model_trims`] call.
    model_trims: OnceLock<Box<[ModelTrims]>>,
}

/// One row of [`Db::models`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelRecord<'a> {
    pub id: i32,
    /// The name as the `model` table spells it.
    pub name: &'a str,
    /// Every make `make_model` links the model to, by id.
    pub make_ids: Vec<i32>,
    /// The vehicle types the decode patterns give the model, sorted; empty
    /// when no pattern names it.
    pub vehicle_type_ids: &'a [i32],
}

/// One row of [`Db::model_bodies`]: a body vPIC allows a model in a span of
/// model years.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct ModelBody {
    pub model_id: i32,
    /// The `bodystyle` id. `None`: vPIC gives some of these vehicles no
    /// body, or names one this reader can't tell.
    pub body_id: Option<i32>,
    /// `(first, last)`, merged by [`merge_year_spans`]; `None` ends an open
    /// span.
    pub years: YearSpan,
}

/// One row of [`Db::model_trims`]: the trims vPIC can decode for a model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelTrims {
    pub model_id: i32,
    /// Each trim as vPIC spells it, with the spaces around it removed,
    /// sorted by byte and without repeats.
    pub trims: Box<[Box<str>]>,
}

/// A VIN schema's Model patterns and Trim rows, for [`Db::model_trims`].
#[derive(Default)]
struct SchemaTrimKeys {
    /// `(model, keys)`; `None` keys can't be read.
    models: Vec<(i32, Option<KeyBox>)>,
    /// `(trim, keys)`, the trim an arena string id; `None` keys can't be read.
    trims: Vec<(u32, Option<KeyBox>)>,
}

/// `text` as a trim, past the spaces around it, or `None` for a blank and
/// for `Not Applicable`, which name no trim.
fn trim_text(text: &str) -> Option<&str> {
    let t = text.trim();
    (!t.is_empty() && !t.eq_ignore_ascii_case("Not Applicable")).then_some(t)
}

/// What `wmi.trucktypeid` says about a WMI's trucks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TruckType {
    /// Truck type 1.
    Light,
    /// Truck type 2.
    Heavy,
}

impl TruckType {
    pub fn as_str(self) -> &'static str {
        match self {
            TruckType::Light => "light",
            TruckType::Heavy => "heavy",
        }
    }
}

/// One row of [`Db::wmi_records`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WmiRecord<'a> {
    pub wmi: &'a str,
    pub manufacturer_id: i32,
    /// The name as the `manufacturer` table spells it.
    pub manufacturer: &'a str,
    pub vehicle_type_id: i32,
    /// The name as the `vehicletype` table spells it.
    pub vehicle_type: &'a str,
    pub truck_type: Option<TruckType>,
    /// The model years of the WMI's VIN schemas, merged by
    /// [`merge_year_spans`]; `None` ends an open span.
    pub filed_years: Vec<YearSpan>,
}

/// `(first, last)` model years; a `None` last is open-ended.
pub type YearSpan = (i32, Option<i32>);

/// Merge model-year spans.
///
/// Spans are taken in order of `first`. A span joins the one before it when
/// that one is open or ends no earlier than the year before `first`; the
/// joined span is open when either part is. A span whose `last` comes before
/// its `first` is refused, returned as the error.
pub fn merge_year_spans(
    spans: impl IntoIterator<Item = YearSpan>,
) -> Result<Vec<YearSpan>, (i32, i32)> {
    let mut spans: Vec<_> = spans.into_iter().collect();
    spans.sort_by_key(|&(first, _)| first);
    let mut merged: Vec<YearSpan> = Vec::with_capacity(spans.len());
    for (first, last) in spans {
        if let Some(last) = last.filter(|&last| last < first) {
            return Err((first, last));
        }
        match merged.last_mut() {
            Some((_, prev_end)) if prev_end.is_none_or(|end| first <= end.saturating_add(1)) => {
                *prev_end = match (*prev_end, last) {
                    (Some(a), Some(b)) => Some(a.max(b)),
                    _ => None,
                };
            }
            _ => merged.push((first, last)),
        }
    }
    Ok(merged)
}

/// One body row of a VIN schema, for [`Db::model_bodies`].
struct BodyKeys {
    body: Option<i32>,
    /// A Body Class pattern with a body id and keys this reader can read: one
    /// that overlaps a model pattern shows that vPIC gives those VINs a body.
    names_body: bool,
    /// `None`: the keys can't be read, so the row might match any VIN.
    keys: Option<KeyBox>,
}

/// A VIN schema's Model patterns and body rows, for [`Db::model_bodies`].
#[derive(Default)]
struct SchemaBodyKeys {
    /// `(model, keys)`; `None` keys can't be read.
    models: Vec<(i32, Option<KeyBox>)>,
    bodies: Vec<BodyKeys>,
}

/// Whether a link from `from` to `to` (`None`: no end) covers every year of
/// `first..=last`.
fn in_force(from: i32, to: Option<i32>, first: i32, last: Option<i32>) -> bool {
    from <= first
        && match (to, last) {
            (None, _) => true,
            (Some(to), Some(last)) => last <= to,
            (Some(_), None) => false,
        }
}

/// The spans of years cut at every `(schema, from, to)` link's edges, each
/// with at least one link in force through all of it.
fn year_segments(links: &[(i32, i32, Option<i32>)]) -> Vec<YearSpan> {
    let mut edges: Vec<i32> = links
        .iter()
        .flat_map(|&(_, from, to)| [Some(from), to.map(|to| to.saturating_add(1))])
        .flatten()
        .collect();
    edges.sort_unstable();
    edges.dedup();
    edges
        .iter()
        .enumerate()
        .map(|(i, &first)| (first, edges.get(i + 1).map(|&next| next - 1)))
        .filter(|&(first, last)| {
            links
                .iter()
                .any(|&(_, from, to)| in_force(from, to, first, last))
        })
        .collect()
}

/// The Make table's first id and one lazily filled slot per id in its span.
type MakeTexts = (i32, Box<[OnceLock<MakeText>]>);

struct MakeText {
    id: Box<str>,
    name: Box<str>,
}

/// A `DefaultValue` row reduced to what the default pass emits.
pub(crate) struct DefaultTemplate {
    pub element_id: i32,
    pub attribute_id: u32,
    pub not_applicable: bool,
    pub created_on: i64,
    /// The element's pass-scoring weight; 0 when it has none.
    pub weight: i32,
}

struct DefaultTemplates {
    by_type: IntMap<i32, Box<[DefaultTemplate]>>,
    /// Per vehicle type: every row's bit, and `element_id ->` the bits of the
    /// rows that element displaces, so a mask is one OR per item.
    masks: IntMap<i32, (u64, Box<[u64]>)>,
    /// Whether decode passes can leave default rows out and add them to the
    /// winner only (see [`Db::defaults_independent`]).
    independent: bool,
}

/// Elements that error checks and scoring read by id, plus the correction
/// elements appended after defaults. A default for one of them must stay a
/// real item in every pass.
const DEFAULT_SENSITIVE_ELEMENTS: [i32; 10] = [5, 28, 29, 39, 142, 143, 144, 156, 191, 196];

// SAFETY: the archive is immutable, validated bytes; sharing `&Db` across threads
// only ever reads. The backing owns its buffer for the lifetime of the `Db`.
unsafe impl Send for Db {}
unsafe impl Sync for Db {}

impl Db {
    /// Fully validate the archived body (untrusted input), then hold it.
    fn build(backing: Backing) -> Result<Db, String> {
        // Checked rkyv access (layout + alignment), then the arena UTF-8 proof the
        // hot-path `from_utf8_unchecked` in `s()` relies on, then the element-id
        // cap that bounds the dense `element_index` — see `tables::validate_body`.
        validate_body(backing.body())?;
        // SAFETY: just validated above, and every `Backing` holds its body at
        // 16-byte alignment.
        Ok(unsafe { Db::build_trusted(backing) })
    }

    /// Hold the archived body of a *trusted* artifact without the O(n) full
    /// validation pass. Called directly only for the embedded blob, whose integrity
    /// is identical to the binary's own (built deterministically by our importer
    /// and gated by the frozen-corpus + parity tests); skipping the ~75 MB
    /// validation walk is what brings cold-start under target.
    ///
    /// # Safety
    /// `backing.body()` must be a valid rkyv archive of `ArchivedVpicData` at
    /// 16-byte alignment — guaranteed for the embedded artifact.
    unsafe fn build_trusted(backing: Backing) -> Db {
        let archive =
            rkyv::access_unchecked::<ArchivedVpicData>(backing.body()) as *const ArchivedVpicData;
        let artifact_blake3 = backing.artifact_blake3();
        Db {
            _backing: backing,
            artifact_blake3,
            archive,
            element_index: OnceLock::new(),
            wmi_strings: OnceLock::new(),
            output_order: OnceLock::new(),
            output_rank: OnceLock::new(),
            projection_meta: OnceLock::new(),
            json_elements: OnceLock::new(),
            correction_text: OnceLock::new(),
            lookup_index: OnceLock::new(),
            pattern_element_ok: OnceLock::new(),
            pattern_indexes: OnceLock::new(),
            schema_positions: OnceLock::new(),
            wmi_schema_ranges: OnceLock::new(),
            model_make_ranges: OnceLock::new(),
            model_from_conversion: OnceLock::new(),
            unique_public_variables: OnceLock::new(),
            wmi_index: OnceLock::new(),
            spec_model_index: OnceLock::new(),
            engine_name_index: OnceLock::new(),
            valid_charset_cache: OnceLock::new(),
            default_templates: OnceLock::new(),
            vinexception_filter: OnceLock::new(),
            descriptor_years: OnceLock::new(),
            make_texts: OnceLock::new(),
            conversion_sources: OnceLock::new(),
            wmi_key_depths: OnceLock::new(),
            schema_key_depths: OnceLock::new(),
            orphan_schema_key_depths: OnceLock::new(),
            pattern_lookups: std::sync::atomic::AtomicU32::new(0),
            pattern_ranges: OnceLock::new(),
            model_vehicle_types: OnceLock::new(),
            model_bodies: OnceLock::new(),
            model_trims: OnceLock::new(),
        }
    }

    /// Validate and load an artifact byte buffer (header + rkyv body).
    pub fn from_bytes(bytes: &[u8]) -> Result<Db, String> {
        check_header(bytes)?;
        // 16-byte-align the rkyv body (input alignment is unknown).
        let mut aligned = rkyv::util::AlignedVec::<16>::new();
        aligned.extend_from_slice(&bytes[HEADER_LEN..]);
        Db::build(Backing::Owned(
            aligned,
            crate::tables::compute_artifact_blake3_hex(bytes),
        ))
    }

    /// The process-wide embedded database (loaded once).
    ///
    /// # Panics
    /// If this binary was built with the empty placeholder artifact (`build.rs`
    /// stubs one so a fresh checkout compiles before the importer has run). A
    /// placeholder decodes every VIN to "manufacturer not registered" — refusing
    /// loudly here beats silently serving wrong answers to a crate consumer who
    /// was never told the importer exists. Use [`Db::try_embedded`] to probe.
    pub fn embedded() -> &'static Db {
        let db = Db::embedded_raw();
        assert!(
            db.is_loaded(),
            "ultravin: this binary embeds the EMPTY placeholder artifact (no vpic.rkyv at \
             build time), so every decode would be wrong. Get real data: download \
             vpic.rkyv from the GitHub release matching this crate version and rebuild \
             with ULTRAVIN_DATA=/abs/path/vpic.rkyv (or Db::open it with the \
             external-data feature); in the repo, `make download && make data`."
        );
        db
    }

    /// The embedded database, or `None` when this binary carries only the empty
    /// placeholder artifact. The non-panicking form of [`Db::embedded`], for
    /// tests and callers that degrade gracefully.
    pub fn try_embedded() -> Option<&'static Db> {
        let db = Db::embedded_raw();
        db.is_loaded().then_some(db)
    }

    /// The embedded blob as-is, placeholder or not (loaded once). Crate-visible
    /// so in-crate tests can probe `is_loaded` and skip without tripping the
    /// [`Db::embedded`] refusal.
    pub(crate) fn embedded_raw() -> &'static Db {
        static DB: OnceLock<Db> = OnceLock::new();
        DB.get_or_init(|| {
            check_header(&EMBEDDED.0).expect("embedded artifact header is valid");
            // SAFETY: the embedded artifact is a trusted, deterministically built
            // blob baked into this binary; its body is a valid 16-aligned archive.
            unsafe { Db::build_trusted(Backing::Static) }
        })
    }

    /// `true` once a real (non-empty) artifact has been baked in.
    pub fn is_loaded(&self) -> bool {
        !self.a().wmi.is_empty()
    }

    /// The digest computed from this database artifact's content.
    pub fn artifact_blake3(&self) -> &str {
        &self.artifact_blake3
    }

    pub(crate) fn valid_charset_cache(&self) -> &crate::errors::ValidCharsetCache {
        self.valid_charset_cache
            .get_or_init(|| crate::errors::ValidCharsetCache::new(self))
    }

    /// Load an artifact from a file via memory map (external-data backend).
    ///
    /// # Safety contract
    /// The returned [`Db`] holds a read-only [`memmap2::Mmap`] over `path` for its
    /// entire lifetime and treats those bytes as immutable, already-validated rkyv.
    /// The backing file must not be mutated or truncated while the `Db` lives —
    /// another writer changing bytes out from under the zero-copy views would cause
    /// torn reads or out-of-bounds slicing. A caller that cannot guarantee a stable
    /// file should load an owned copy with [`Db::from_bytes`] instead.
    ///
    /// Accepted TOCTOU (do not flag as a runtime vuln): mapping-after-validate lets
    /// a local writer mutate/truncate the file after `Db::build` checks it, faulting
    /// (SIGBUS) or tearing reads. This is an accepted opt-in risk, not a bug to fix —
    /// `open` is behind the non-default `external-data` cargo feature, is NOT compiled
    /// into the shipped Python wheel, and has no in-repo caller; only an embedder who
    /// enables the feature and owns the data file reaches it, and the contract above
    /// puts the immutability obligation on them.
    #[cfg(feature = "external-data")]
    pub fn open(path: &std::path::Path) -> Result<Db, String> {
        let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
        let map = unsafe { memmap2::Mmap::map(&file).map_err(|e| e.to_string())? };
        check_header(&map)?;
        Db::build(Backing::Mmap(map))
    }

    /// The archived root (zero-copy view into the validated buffer).
    #[inline]
    fn a(&self) -> &ArchivedVpicData {
        // SAFETY: pointer is valid for as long as `self` (see struct docs).
        unsafe { &*self.archive }
    }

    /// Resolve an arena string id.
    #[inline]
    pub fn s(&self, id: u32) -> &str {
        let a = self.a();
        let i = id as usize;
        let start = a.arena_offsets[i].to_native() as usize;
        let end = a.arena_offsets[i + 1].to_native() as usize;
        // SAFETY: the arena is valid UTF-8 at every declared offset — guaranteed by
        // the importer for the embedded blob and proven once by `validate_arena`
        // for untrusted artifacts. `s()` is the single hottest call in a decode;
        // re-validating UTF-8 here (per call) was ~13% of decode self-time.
        unsafe { std::str::from_utf8_unchecked(&a.arena_bytes[start..end]) }
    }

    /// Find the first WMI row published as of the supplied clock.
    pub fn wmi_by_str(&self, wmi: &str, now_micros: i64) -> Option<&ArchivedWmi> {
        self.wmi_rows(wmi).iter().find(|w| w.is_public(now_micros))
    }

    /// Any WMI row by string (ignoring availability) — for vehicle/truck type.
    pub fn wmi_any(&self, wmi: &str) -> Option<&ArchivedWmi> {
        self.wmi_rows(wmi).first()
    }

    /// Resolve unrestricted and time-gated views with one index lookup.
    pub(crate) fn wmi_context(
        &self,
        wmi: &str,
        now_micros: i64,
    ) -> (Option<&ArchivedWmi>, Option<&ArchivedWmi>) {
        let rows = self.wmi_rows(wmi);
        (
            rows.first(),
            rows.iter().find(|row| row.is_public(now_micros)),
        )
    }

    /// All rows for one WMI, in archive order. Availability remains a per-call
    /// decision: a cached range must not freeze a future publication date.
    fn wmi_rows(&self, wmi: &str) -> &[ArchivedWmi] {
        let v = self.a().wmi.as_slice();
        if let (Some(key), Some(bucket)) = (packed_wmi(wmi), wmi_prefix_bucket(wmi)) {
            let buckets = self
                .wmi_index
                .get_or_init(|| (0..36 * 36).map(|_| OnceLock::new()).collect());
            let index = buckets[bucket].get_or_init(|| {
                // Only index this two-character prefix. A first decode needs a
                // handful of nearby WMIs, not every manufacturer in the archive.
                let prefix = &wmi.as_bytes()[..2];
                let row_prefix = |row: &ArchivedWmi| {
                    let bytes = self.s(row.wmi.to_native()).as_bytes();
                    &bytes[..bytes.len().min(2)]
                };
                let start = v.partition_point(|row| row_prefix(row) < prefix);
                let len = v[start..].partition_point(|row| row_prefix(row) == prefix);
                // Validated order keeps equal strings adjacent.
                let mut index: Vec<(u64, (usize, usize))> = Vec::new();
                for (offset, row) in v[start..start + len].iter().enumerate() {
                    let i = start + offset;
                    if let Some(key) = packed_wmi(self.s(row.wmi.to_native())) {
                        match index.last_mut() {
                            Some((last, range)) if *last == key => range.1 = i + 1,
                            _ => index.push((key, (i, i + 1))),
                        }
                    }
                }
                index.sort_unstable_by_key(|&(key, _)| key);
                index.into_boxed_slice()
            });
            return index
                .binary_search_by_key(&key, |&(key, _)| key)
                .map_or(&[], |i| {
                    let (start, end) = index[i].1;
                    &v[start..end]
                });
        }
        // Retain the ordinary lookup for short, nonstandard or long strings
        // supplied through the explicit-database API.
        let lo = v.partition_point(|w| self.s(w.wmi.to_native()) < wmi);
        let len = v[lo..].partition_point(|w| self.s(w.wmi.to_native()) <= wmi);
        &v[lo..lo + len]
    }

    /// Contiguous `wmi_vinschema` rows for a wmi id.
    pub fn wmi_vinschema_for(&self, wmiid: i32) -> &[ArchivedWmiVinSchema] {
        let rows = self.a().wmi_vinschema.as_slice();
        match self
            .wmi_schema_ranges
            .get_or_init(|| RowIndex::build(rows, |r| r.wmiid.to_native()))
        {
            Some(index) => index.slice(rows, wmiid),
            None => slice_eq(rows, wmiid, |r| r.wmiid.to_native()),
        }
    }

    /// Conservative preflight for a pass that needs a PatternId-bearing row to
    /// compete. Any year-eligible link is enough, including orphan/QC schemas:
    /// formula matching intentionally permits those. With no links, only a
    /// conversion to Model could enable the vehicle-spec source later in core.
    #[cfg(test)]
    pub(crate) fn may_have_pattern_rows(&self, wmi: &str, year: Option<i32>, now: i64) -> bool {
        self.may_have_pattern_rows_for(self.wmi_by_str(wmi, now), year)
    }

    pub(crate) fn may_have_pattern_rows_for(
        &self,
        wmi: Option<&ArchivedWmi>,
        year: Option<i32>,
    ) -> bool {
        let Some(wmi) = wmi else {
            return false;
        };
        self.wmi_vinschema_for(wmi.id.to_native()).iter().any(|r| {
            year.is_none_or(|year| year >= r.yearfrom.to_native() && year <= r.yearto_or(2999))
        }) || *self.model_from_conversion.get_or_init(|| {
            self.a()
                .conversion
                .iter()
                .any(|c| c.toelementid.to_native() == 28)
        })
    }

    /// Contiguous `pattern` rows for a vin schema id.
    pub fn patterns_for(&self, vinschemaid: i32) -> &[ArchivedPattern] {
        use std::sync::atomic::Ordering;
        let rows = self.a().pattern.as_slice();
        if let Some(index) = self.pattern_ranges.get() {
            return match index {
                Some(index) => index.slice(rows, vinschemaid),
                None => slice_eq(rows, vinschemaid, |p| p.vinschemaid.to_native()),
            };
        }
        // Build the O(1) index once a workload has touched enough schemas to
        // amortize one sequential scan, avoiding thousands of random 21-step
        // binary searches across the 67 MiB pattern table.
        if self.pattern_lookups.fetch_add(1, Ordering::Relaxed) >= 64 {
            if let Some(index) = self
                .pattern_ranges
                .get_or_init(|| RowIndex::build(rows, |p| p.vinschemaid.to_native()))
            {
                return index.slice(rows, vinschemaid);
            }
        }
        slice_eq(rows, vinschemaid, |p| p.vinschemaid.to_native())
    }

    fn schema_position(&self, id: i32) -> Option<usize> {
        let rows = self.a().vinschema.as_slice();
        if let Some(index) = self
            .schema_positions
            .get_or_init(|| RowIndex::build(rows, |r| r.id.to_native()))
        {
            let (start, end) = index.range(id)?;
            if end == start + 1 {
                return Some(start);
            }
        }
        // Preserve binary_search's row choice for duplicate or sparse ids.
        rows.binary_search_by_key(&id, |r| r.id.to_native()).ok()
    }

    pub fn vinschema_by_id(&self, id: i32) -> Option<&ArchivedVinSchema> {
        self.schema_position(id)
            .map(|i| &self.a().vinschema.as_slice()[i])
    }

    pub(crate) fn pattern_index(&self, id: i32) -> Option<&PatternIndex> {
        let schemas = self.a().vinschema.as_slice();
        let i = self.schema_position(id)?;
        let indexes = self
            .pattern_indexes
            .get_or_init(|| (0..schemas.len()).map(|_| OnceLock::new()).collect());
        Some(indexes[i].get_or_init(|| {
            let patterns = self.patterns();
            let start = patterns.partition_point(|p| p.vinschemaid.to_native() < id);
            let end =
                start + patterns[start..].partition_point(|p| p.vinschemaid.to_native() <= id);
            PatternIndex::build(self, start as u32, &patterns[start..end])
        }))
    }

    /// `wmi` is the row returned by this database's WMI lookup. Row positions
    /// distinguish even duplicate ids; addresses are only used to compute an
    /// array index, never to reconstruct a pointer.
    pub(crate) fn wmi_strings(&self, wmi: &ArchivedWmi) -> &WmiStrings {
        let position = (std::ptr::from_ref(wmi) as usize - self.wmis().as_ptr() as usize)
            / std::mem::size_of::<ArchivedWmi>();
        let slots = self
            .wmi_strings
            .get_or_init(|| (0..self.wmis().len()).map(|_| OnceLock::new()).collect());
        slots[position].get_or_init(|| {
            let vehicle_id = wmi.vehicletypeid.to_native();
            let vehicle = (vehicle_id != crate::tables::NULL_I32)
                .then(|| {
                    crate::tables::element_lookup_tag(39)
                        .and_then(|tag| self.lookup(tag, vehicle_id))
                })
                .flatten()
                .map(|name| (vehicle_id.to_string(), name.to_uppercase()));
            let manufacturer_id = wmi.manufacturerid.to_native();
            let manufacturer = (manufacturer_id != crate::tables::NULL_I32).then(|| {
                let name = crate::tables::element_lookup_tag(27)
                    .and_then(|tag| self.lookup(tag, manufacturer_id))
                    .unwrap_or_default();
                (manufacturer_id.to_string(), name.to_uppercase())
            });
            let mut makes: Vec<i32> = self
                .wmi_makes_for(wmi.id.to_native())
                .iter()
                .map(|m| m.makeid.to_native())
                .collect();
            makes.sort_unstable();
            makes.dedup();
            Box::new(WmiStrings {
                makes: makes.into_boxed_slice(),
                spec_makes: self
                    .makeids_for_wmi_str(self.s(wmi.wmi.to_native()))
                    .into_boxed_slice(),
                wmi: self.s(wmi.wmi.to_native()).to_ascii_uppercase(),
                vehicle,
                manufacturer,
            })
        })
    }

    pub fn element_by_id(&self, id: i32) -> Option<&ArchivedElement> {
        if id < 0 {
            return None;
        }
        let idx = self.element_index();
        let slot = *idx.get(id as usize)?;
        if slot < 0 {
            None
        } else {
            Some(&self.a().element.as_slice()[slot as usize])
        }
    }

    /// `element_id -> projection metadata`, with its tables fetched once for
    /// per-item loops.
    pub(crate) fn projection_meta_lookup<'a>(
        &'a self,
    ) -> impl Fn(i32) -> Option<&'a ProjectionMeta> + 'a {
        let index = self.element_index();
        let metadata = self.projection_meta.get_or_init(|| {
            self.elements()
                .iter()
                .map(|element| {
                    let decode = crate::public_decode(self, element)?;
                    Some(ProjectionMeta {
                        group_name: self.s(element.groupname.to_native()).into(),
                        variable: self.s(element.name.to_native()).into(),
                        code: self.s(element.code.to_native()).into(),
                        data_type: self.s(element.datatype.to_native()).into(),
                        decode: decode.into(),
                    })
                })
                .collect()
        });
        move |id| {
            let slot = *index.get(usize::try_from(id).ok()?)?;
            metadata.get(usize::try_from(slot).ok()?)?.as_ref()
        }
    }

    /// Called only for elements admitted by the public projection order.
    pub(crate) fn element_json(&self, id: i32) -> &crate::json::ElementJson {
        let slot = self.element_index()[id as usize] as usize;
        let templates = self.json_elements.get_or_init(|| {
            (0..self.elements().len())
                .map(|_| OnceLock::new())
                .collect()
        });
        templates[slot].get_or_init(|| crate::json::ElementJson::new(self, &self.elements()[slot]))
    }

    /// Public output ordering is a property of the database, not the VIN.
    /// The validated element-id cap keeps (group rank, id) in one u32 key.
    pub(crate) fn output_sort_key(&self, id: i32) -> Option<u32> {
        let slot = *self.element_index().get(id as usize)?;
        let order = self.output_order.get_or_init(|| {
            self.elements()
                .iter()
                .map(|e| {
                    if e.id.to_native() < 0 || crate::public_decode(self, e).is_none() {
                        u32::MAX
                    } else {
                        crate::tables::group_rank(self.s(e.groupname.to_native())) as u32
                            * (crate::tables::MAX_ELEMENT_ID as u32 + 1)
                            + e.id.to_native() as u32
                    }
                })
                .collect()
        });
        order
            .get(slot as usize)
            .copied()
            .filter(|&key| key != u32::MAX)
    }

    /// `element_id ->` position among all projected elements, ordered by
    /// [`Db::output_sort_key`]; `u16::MAX` where the element is not projected.
    /// Keys are unique per element id, so so are ranks.
    pub(crate) fn output_ranks(&self) -> &[u16] {
        self.output_rank.get_or_init(|| {
            let ids = self.element_index().len();
            let mut keyed: Vec<(u32, usize)> = (0..ids)
                .filter_map(|id| Some((self.output_sort_key(id as i32)?, id)))
                .collect();
            keyed.sort_unstable();
            let mut ranks = vec![u16::MAX; ids];
            for (rank, &(_, id)) in keyed.iter().enumerate() {
                ranks[id] = u16::try_from(rank).unwrap_or(u16::MAX);
            }
            ranks.into_boxed_slice()
        })
    }

    /// `element_id -> eligible for the pattern pass`: the element exists, has a
    /// public decode, and is not one of the four the pass skips (26/27/29/39 are
    /// added by their own later passes). Indexed by element id; ids past the end
    /// are absent, hence ineligible.
    pub fn pattern_element_ok(&self) -> &[bool] {
        self.pattern_element_ok.get_or_init(|| {
            let idx = self.element_index();
            let mut ok = vec![false; idx.len()].into_boxed_slice();
            for (id, slot) in idx.iter().enumerate() {
                if *slot < 0 || matches!(id, 26 | 27 | 29 | 39) {
                    continue;
                }
                let e = &self.a().element.as_slice()[*slot as usize];
                ok[id] = e.decode_present && !e.isprivate;
            }
            ok
        })
    }

    /// Lazily-built dense `element_id -> slice index` table (see field docs).
    fn element_index(&self) -> &[i32] {
        self.element_index.get_or_init(|| {
            let v = self.a().element.as_slice();
            let max = v.iter().map(|e| e.id.to_native()).max().unwrap_or(-1);
            let mut idx = vec![-1i32; (max + 1).max(0) as usize];
            for (i, e) in v.iter().enumerate() {
                let id = e.id.to_native();
                if id >= 0 {
                    idx[id as usize] = i as i32;
                }
            }
            idx.into_boxed_slice()
        })
    }

    pub(crate) fn unique_public_variables(&self) -> bool {
        *self.unique_public_variables.get_or_init(|| {
            let mut names = std::collections::HashSet::new();
            self.elements()
                .iter()
                .filter(|e| crate::public_decode(self, e).is_some())
                .all(|e| names.insert(self.s(e.name.to_native())))
        })
    }

    /// The whole element table. The public output set — elements with a non-empty
    /// Decode and not private — is the subset `public_decode` keeps in the caller.
    pub fn elements(&self) -> &[ArchivedElement] {
        self.a().element.as_slice()
    }

    // --- Whole-table access. Decoding only ever needs keyed lookups; generating
    // test VINs needs to walk the tables, so these exist for `generate`. ---

    /// The baked behavioural cover: the smallest VIN set that exercises every
    /// decode behaviour this data month can reach.
    pub fn cover(&self) -> Vec<String> {
        self.a().cover.iter().map(|v| v.to_string()).collect()
    }

    /// Every WMI, sorted by (wmi string ASC, id ASC).
    pub fn wmis(&self) -> &[ArchivedWmi] {
        self.a().wmi.as_slice()
    }

    /// Every pattern, sorted by (vinschemaid ASC, id ASC).
    pub fn patterns(&self) -> &[crate::tables::ArchivedPattern] {
        self.a().pattern.as_slice()
    }

    /// Every VinException VIN, sorted by the VIN string.
    pub fn vinexceptions(&self) -> &[crate::tables::ArchivedVinException] {
        self.a().vinexception.as_slice()
    }

    /// Every engine model, sorted by id.
    pub fn enginemodels(&self) -> &[crate::tables::ArchivedEngineModel] {
        self.a().enginemodel.as_slice()
    }

    /// Every vehicle-spec schema, sorted by (makeid ASC, id ASC).
    pub fn vspecschemas(&self) -> &[crate::tables::ArchivedVSpecSchema] {
        self.a().vspecschema.as_slice()
    }

    /// Every DefaultValue row, sorted by (vehicletypeid ASC, id ASC).
    pub fn defaultvalues(&self) -> &[crate::tables::ArchivedDefaultValue] {
        self.a().defaultvalue.as_slice()
    }

    /// Lookup ids whose value matches `name` case-insensitively, for one table
    /// tag — the reverse of [`Db::lookup`], used to turn a make name into ids.
    pub fn lookup_ids_by_name(&self, tag: u16, name: &str) -> Vec<i32> {
        self.a()
            .lookups
            .iter()
            .filter(|r| {
                r.tag.to_native() == tag && self.s(r.name.to_native()).eq_ignore_ascii_case(name)
            })
            .map(|r| r.id.to_native())
            .collect()
    }

    pub fn makes_for_model(&self, modelid: i32) -> &[ArchivedMakeModel] {
        let rows = self.a().make_model.as_slice();
        match self
            .model_make_ranges
            .get_or_init(|| RowIndex::build(rows, |r| r.modelid.to_native()))
        {
            Some(index) => index.slice(rows, modelid),
            None => slice_eq(rows, modelid, |r| r.modelid.to_native()),
        }
    }

    pub fn wmi_makes_for(&self, wmiid: i32) -> &[ArchivedWmiMake] {
        slice_eq(self.a().wmi_make.as_slice(), wmiid, |r| r.wmiid.to_native())
    }

    /// Every row of one vPIC lookup table, by id, with the name as the table
    /// spells it; `None` when `table` is not in [`crate::tables::LOOKUP_TABLES`].
    /// The importer leaves out rows with no name.
    pub fn lookup_table(&self, table: &str) -> Option<&[ArchivedLookupRow]> {
        let tag = crate::tables::tag_of_table(table)?;
        let rows = self.a().lookups.as_slice();
        let start = rows.partition_point(|r| r.tag.to_native() < tag);
        let len = rows[start..].partition_point(|r| r.tag.to_native() == tag);
        Some(&rows[start..start + len])
    }

    /// Every row of the `model` table, with the makes `make_model` links it to
    /// and the vehicle types of the WMIs whose VIN schemas decode it.
    ///
    /// vPIC's `make_model` is many to many, so a model can carry several makes.
    /// The first call scans the pattern table once (see
    /// [`Db::model_vehicle_types`]); later calls reuse that scan.
    pub fn models(&self) -> Vec<ModelRecord<'_>> {
        let types = self.model_vehicle_types();
        self.lookup_table("model")
            .unwrap_or_default()
            .iter()
            .map(|row| {
                let id = row.id.to_native();
                ModelRecord {
                    id,
                    name: self.s(row.name.to_native()),
                    make_ids: self
                        .makes_for_model(id)
                        .iter()
                        .map(|m| m.makeid.to_native())
                        .collect(),
                    vehicle_type_ids: types.get(&id).map_or(&[], |t| t),
                }
            })
            .collect()
    }

    /// Model id -> the sorted vehicle type ids of the WMIs whose VIN schemas
    /// hold a Model (element 28) pattern naming it: `pattern` to
    /// `wmi_vinschema` to `wmi.vehicletypeid`. Built on first use from one pass
    /// over the pattern table.
    fn model_vehicle_types(&self) -> &IntMap<i32, Box<[i32]>> {
        self.model_vehicle_types.get_or_init(|| {
            let a = self.a();
            let wmi_types: IntMap<i32, i32> = a
                .wmi
                .iter()
                .map(|w| (w.id.to_native(), w.vehicletypeid.to_native()))
                .filter(|&(_, vt)| vt != crate::tables::NULL_I32)
                .collect();
            let mut schema_types: IntMap<i32, Vec<i32>> = IntMap::default();
            for link in a.wmi_vinschema.iter() {
                if let Some(&vt) = wmi_types.get(&link.wmiid.to_native()) {
                    schema_types
                        .entry(link.vinschemaid.to_native())
                        .or_default()
                        .push(vt);
                }
            }
            let mut types: IntMap<i32, Vec<i32>> = IntMap::default();
            for p in a.pattern.iter() {
                if p.elementid.to_native() != 28 {
                    continue;
                }
                let Some(vts) = schema_types.get(&p.vinschemaid.to_native()) else {
                    continue;
                };
                if let Some(model) = self.int_attr(p.attributeid.to_native()) {
                    types.entry(model).or_default().extend_from_slice(vts);
                }
            }
            types
                .into_iter()
                .map(|(model, mut vts)| {
                    vts.sort_unstable();
                    vts.dedup();
                    (model, vts.into_boxed_slice())
                })
                .collect()
        })
    }

    /// Every body vPIC allows each model in each span of model years, sorted
    /// by model, body and first year.
    ///
    /// A body is possible in a year when one VIN could decode to both the
    /// model and the body in it. For each WMI and span of years, this takes
    /// every VIN schema in force (leaving out the ones decoding skips), and
    /// joins each Model (element 28) pattern to each Body Class (element 5)
    /// pattern that one VIN can match, whichever schema each sits in and
    /// whichever row would win. An engine model's body joins through the
    /// Engine Model (element 18) pattern that names it, and a vehicle spec
    /// gives its body to its models in its years.
    ///
    /// `body_id` is `None` where a model pattern overlaps no Body Class
    /// pattern, where its keys or the keys of a body row beside it can't be
    /// read, and where it meets a body id that can't be read: a doubt lists a
    /// body or reads as unknown, never as impossible. A model pattern whose
    /// bodies come from engine models or vehicle specs alone also gets a
    /// `None` row. A model pattern that overlaps some Body Class pattern gets
    /// none, even where some of its VINs match no body pattern: a manufacturer
    /// leaves unused characters of a position unmapped, and those VINs aren't
    /// vehicles. Built on the first call.
    pub fn model_bodies(&self) -> &[ModelBody] {
        self.model_bodies
            .get_or_init(|| self.find_model_bodies().into_boxed_slice())
    }

    fn find_model_bodies(&self) -> Vec<ModelBody> {
        use crate::cover::{intersect, meets, vin_box};

        let schema_keys = self.schema_body_keys();
        let mut found: std::collections::HashMap<(i32, Option<i32>), Vec<YearSpan>> =
            std::collections::HashMap::new();
        let mut pairs: Vec<(i32, Option<i32>)> = Vec::new();
        self.for_each_live_set(|wmi, (first, last), live| {
            let frame = vin_box(wmi);
            // Each body row in force, cut to this WMI's VINs in these years;
            // a row no such VIN matches drops out.
            let bodies: Vec<&BodyKeys> = live
                .iter()
                .filter_map(|sid| schema_keys.get(sid))
                .flat_map(|k| &k.bodies)
                .collect();
            let bodies: Vec<(Option<i32>, Option<KeyBox>, bool)> = bodies
                .into_iter()
                .filter_map(|b| match &b.keys {
                    Some(k) => {
                        let k = intersect(k, &frame);
                        (!k.contains(&0)).then_some((b.body, Some(k), b.names_body))
                    }
                    None => Some((b.body, None, false)),
                })
                .collect();
            pairs.clear();
            for (model, model_keys) in live
                .iter()
                .filter_map(|sid| schema_keys.get(sid))
                .flat_map(|k| &k.models)
            {
                let target = match model_keys {
                    Some(k) => {
                        let t = intersect(k, &frame);
                        if t.contains(&0) {
                            continue;
                        }
                        Some(t)
                    }
                    None => None,
                };
                // A body row whose keys can't be read might meet the
                // model, so it lists its body and reads as unknown.
                let mut named = false;
                let mut unknown = target.is_none();
                for (body, body_keys, names_body) in &bodies {
                    let hit = match (&target, body_keys) {
                        (Some(t), Some(k)) => meets(t, k),
                        _ => true,
                    };
                    if hit {
                        pairs.push((*model, *body));
                        named |= *names_body;
                        unknown |= body_keys.is_none();
                    }
                }
                if unknown || !named {
                    pairs.push((*model, None));
                }
            }
            pairs.sort_unstable();
            pairs.dedup();
            for &pair in &pairs {
                found.entry(pair).or_default().push((first, last));
            }
        });

        // A model's own years, which a vehicle spec's body can't widen.
        let mut model_years: IntMap<i32, Vec<YearSpan>> = IntMap::default();
        for (&(model, _), spans) in &found {
            model_years
                .entry(model)
                .or_default()
                .extend_from_slice(spans);
        }
        for spans in model_years.values_mut() {
            *spans = merge_year_spans(spans.drain(..)).expect("segments run forwards");
        }
        for (model, body, years) in self.spec_bodies() {
            let Some(spans) = model_years.get(&model) else {
                continue;
            };
            let entry = found.entry((model, body)).or_default();
            match years {
                None => entry.extend_from_slice(spans),
                Some(years) => entry.extend(
                    years
                        .into_iter()
                        .filter(|&y| {
                            spans
                                .iter()
                                .any(|&(a, b)| a <= y && b.is_none_or(|b| y <= b))
                        })
                        .map(|y| (y, Some(y))),
                ),
            }
        }

        let mut out: Vec<ModelBody> = Vec::new();
        for ((model_id, body_id), spans) in found {
            let merged = merge_year_spans(spans).expect("segments and spec years run forwards");
            out.extend(merged.into_iter().map(|years| ModelBody {
                model_id,
                body_id,
                years,
            }));
        }
        out.sort_unstable();
        out
    }

    /// The trims vPIC can decode for each model, one row per model that has
    /// any, sorted by model.
    ///
    /// A trim is possible for a model when one VIN could decode to both. For
    /// each WMI and span of years, this takes every VIN schema in force
    /// (leaving out the ones decoding skips), and joins each Model (element
    /// 28) pattern to each Trim (element 38) pattern that one VIN can match,
    /// whichever schema each sits in and whichever row would win. An engine
    /// model's trim joins through the Engine Model (element 18) pattern that
    /// names it, and a vehicle spec gives its trim to its models in the years
    /// they decode. Keys this reader can't read might match any VIN, so they
    /// meet every pattern beside them.
    ///
    /// A trim is listed as vPIC spells it, case, spaces, hyphens and slashes
    /// kept, past the spaces around it. A blank trim and `Not Applicable` are
    /// left out. Built on the first call.
    pub fn model_trims(&self) -> &[ModelTrims] {
        self.model_trims
            .get_or_init(|| self.find_model_trims().into_boxed_slice())
    }

    fn find_model_trims(&self) -> Vec<ModelTrims> {
        use crate::cover::{intersect, meets, vin_box};

        let schema_keys = self.schema_trim_keys();
        let mut found: std::collections::HashSet<(i32, u32)> = std::collections::HashSet::new();
        let mut model_years: IntMap<i32, Vec<YearSpan>> = IntMap::default();
        self.for_each_live_set(|wmi, years, live| {
            let frame = vin_box(wmi);
            let cut = |keys: &Option<KeyBox>| match keys {
                Some(k) => {
                    let k = intersect(k, &frame);
                    (!k.contains(&0)).then_some(Some(k))
                }
                None => Some(None),
            };
            let trims: Vec<(u32, Option<KeyBox>)> = live
                .iter()
                .filter_map(|sid| schema_keys.get(sid))
                .flat_map(|k| &k.trims)
                .filter_map(|(trim, keys)| cut(keys).map(|k| (*trim, k)))
                .collect();
            for (model, model_keys) in live
                .iter()
                .filter_map(|sid| schema_keys.get(sid))
                .flat_map(|k| &k.models)
            {
                let Some(target) = cut(model_keys) else {
                    continue;
                };
                model_years.entry(*model).or_default().push(years);
                for (trim, trim_keys) in &trims {
                    let hit = match (&target, trim_keys) {
                        (Some(t), Some(k)) => meets(t, k),
                        _ => true,
                    };
                    if hit {
                        found.insert((*model, *trim));
                    }
                }
            }
        });

        let mut out: IntMap<i32, Vec<&str>> = IntMap::default();
        for (model, trim) in found {
            out.entry(model)
                .or_default()
                .extend(trim_text(self.s(trim)));
        }
        for (model, trim, years) in self.spec_trims() {
            let Some(spans) = model_years.get(&model) else {
                continue;
            };
            let decodes = years.is_none_or(|years| {
                years.iter().any(|&y| {
                    spans
                        .iter()
                        .any(|&(a, b)| a <= y && b.is_none_or(|b| y <= b))
                })
            });
            if decodes {
                out.entry(model).or_default().push(trim);
            }
        }
        let mut out: Vec<ModelTrims> = out
            .into_iter()
            .filter_map(|(model_id, mut trims)| {
                trims.sort_unstable();
                trims.dedup();
                (!trims.is_empty()).then(|| ModelTrims {
                    model_id,
                    trims: trims.into_iter().map(Box::from).collect(),
                })
            })
            .collect();
        out.sort_unstable_by_key(|r| r.model_id);
        out
    }

    /// Each VIN schema's Model rows and Trim rows, keyed by schema id. A trim
    /// that names no trim ([`trim_text`]) is left out here.
    fn schema_trim_keys(&self) -> IntMap<i32, SchemaTrimKeys> {
        use crate::cover::key_box;

        let mut out: IntMap<i32, SchemaTrimKeys> = IntMap::default();
        for p in self.patterns() {
            let element = p.elementid.to_native();
            if !matches!(element, 18 | 28 | 38) {
                continue;
            }
            let keys = key_box(self.s(p.keys.to_native()));
            let attr = p.attributeid.to_native();
            let schema = out.entry(p.vinschemaid.to_native()).or_default();
            match element {
                28 => {
                    if let Some(model) = self.int_attr(attr) {
                        schema.models.push((model, keys));
                    }
                }
                38 => {
                    if trim_text(self.s(attr)).is_some() {
                        schema.trims.push((attr, keys));
                    }
                }
                _ => {
                    let name = self.s(attr).trim().to_ascii_lowercase();
                    let Some(engine) = self.enginemodel_by_norm(&name) else {
                        continue;
                    };
                    for child in self.enginemodelpatterns_for(engine.id.to_native()) {
                        let trim = child.attributeid.to_native();
                        if child.elementid.to_native() == 38 && trim_text(self.s(trim)).is_some() {
                            schema.trims.push((trim, keys));
                        }
                    }
                }
            }
        }
        out
    }

    /// `(model, trim, years)` for each trim a vehicle spec states, past the
    /// schemas decoding skips; `None` years when the spec names none, so it
    /// holds in every year.
    fn spec_trims(&self) -> Vec<(i32, &str, Option<Vec<i32>>)> {
        let mut out = Vec::new();
        for schema in self.vspecschemas() {
            if schema.tobeqced {
                continue;
            }
            let id = schema.id.to_native();
            let years: Vec<i32> = self
                .vspecschema_years_for(id)
                .iter()
                .map(|y| y.year.to_native())
                .collect();
            let years = (!years.is_empty()).then_some(years);
            for sp in self.vspecschemapatterns_for(id) {
                for p in self.vspecpatterns_for(sp.id.to_native()) {
                    if p.iskey || p.elementid.to_native() != 38 {
                        continue;
                    }
                    let Some(trim) = trim_text(self.s(p.attributeid.to_native())) else {
                        continue;
                    };
                    for m in self.vspecschema_models_for(id) {
                        out.push((m.modelid.to_native(), trim, years.clone()));
                    }
                }
            }
        }
        out
    }

    /// Call `f` with each WMI, each span of years [`year_segments`] cuts its
    /// VIN schemas' links at, and the sorted ids of the schemas in force through
    /// all of that span, leaving out the ones decoding skips.
    fn for_each_live_set(&self, mut f: impl FnMut(&str, YearSpan, &[i32])) {
        let mut live: Vec<i32> = Vec::new();
        for w in self.wmis() {
            let wmi = self.s(w.wmi.to_native());
            let links: Vec<(i32, i32, Option<i32>)> = self
                .wmi_vinschema_for(w.id.to_native())
                .iter()
                .map(|l| {
                    (
                        l.vinschemaid.to_native(),
                        l.yearfrom.to_native(),
                        crate::opt_i32(l.yearto.to_native()),
                    )
                })
                .filter(|&(sid, _, _)| self.vinschema_by_id(sid).is_some_and(|s| !s.tobeqced))
                .collect();
            for (first, last) in year_segments(&links) {
                live.clear();
                live.extend(
                    links
                        .iter()
                        .filter(|&&(_, from, to)| in_force(from, to, first, last))
                        .map(|&(sid, _, _)| sid),
                );
                live.sort_unstable();
                live.dedup();
                f(wmi, (first, last), &live);
            }
        }
    }

    /// The arena string `attr` as an id, when it holds a number.
    fn int_attr(&self, attr: u32) -> Option<i32> {
        self.s(attr).trim().parse::<i32>().ok()
    }

    /// Each VIN schema's Model rows and body rows, keyed by schema id.
    fn schema_body_keys(&self) -> IntMap<i32, SchemaBodyKeys> {
        use crate::cover::key_box;

        let mut out: IntMap<i32, SchemaBodyKeys> = IntMap::default();
        for p in self.patterns() {
            let element = p.elementid.to_native();
            if !matches!(element, 5 | 18 | 28) {
                continue;
            }
            let keys = key_box(self.s(p.keys.to_native()));
            let attr = p.attributeid.to_native();
            let schema = out.entry(p.vinschemaid.to_native()).or_default();
            match element {
                28 => {
                    if let Some(model) = self.int_attr(attr) {
                        schema.models.push((model, keys));
                    }
                }
                5 => {
                    let body = self.int_attr(attr);
                    schema.bodies.push(BodyKeys {
                        body,
                        names_body: body.is_some() && keys.is_some(),
                        keys,
                    });
                }
                _ => {
                    let name = self.s(attr).trim().to_ascii_lowercase();
                    let Some(engine) = self.enginemodel_by_norm(&name) else {
                        continue;
                    };
                    for child in self.enginemodelpatterns_for(engine.id.to_native()) {
                        if child.elementid.to_native() == 5 {
                            schema.bodies.push(BodyKeys {
                                body: self.int_attr(child.attributeid.to_native()),
                                names_body: false,
                                keys,
                            });
                        }
                    }
                }
            }
        }
        out
    }

    /// `(model, body, years)` for each body a vehicle spec states, past the
    /// schemas decoding skips; `None` years when the spec names none, so it
    /// holds in every year.
    fn spec_bodies(&self) -> Vec<(i32, Option<i32>, Option<Vec<i32>>)> {
        let mut out = Vec::new();
        for schema in self.vspecschemas() {
            if schema.tobeqced {
                continue;
            }
            let id = schema.id.to_native();
            for sp in self.vspecschemapatterns_for(id) {
                for p in self.vspecpatterns_for(sp.id.to_native()) {
                    if p.iskey || p.elementid.to_native() != 5 {
                        continue;
                    }
                    let body = self.int_attr(p.attributeid.to_native());
                    let years: Vec<i32> = self
                        .vspecschema_years_for(id)
                        .iter()
                        .map(|y| y.year.to_native())
                        .collect();
                    let years = (!years.is_empty()).then_some(years);
                    for m in self.vspecschema_models_for(id) {
                        out.push((m.modelid.to_native(), body, years.clone()));
                    }
                }
            }
        }
        out
    }

    /// Every WMI row, sorted by WMI, with its maker, vehicle type, truck type
    /// and filed model years.
    ///
    /// Holds rows whose public availability date has not arrived, which
    /// decoding skips. Refuses the table, naming the first bad row, when a WMI
    /// appears twice, has no manufacturer or vehicle type, names one with no
    /// name, has a truck type other than 1 or 2, or has a VIN schema whose
    /// years run backwards.
    pub fn wmi_records(&self) -> Result<Vec<WmiRecord<'_>>, String> {
        let a = self.a();
        let name_of = |wmi: &str, table: &str, id: i32| -> Result<&str, String> {
            if id == crate::tables::NULL_I32 {
                return Err(format!("WMI {wmi} has no {table}"));
            }
            let tag = crate::tables::tag_of_table(table)
                .expect("manufacturer and vehicletype are lookup tables");
            match self.lookup(tag, id) {
                Some(name) if !name.trim().is_empty() => Ok(name),
                _ => Err(format!("WMI {wmi} names {table} {id}, which has no name")),
            }
        };
        let mut out: Vec<WmiRecord<'_>> = Vec::with_capacity(a.wmi.len());
        for row in a.wmi.iter() {
            let wmi = self.s(row.wmi.to_native());
            if out.last().is_some_and(|prev| prev.wmi == wmi) {
                return Err(format!("WMI {wmi} appears twice"));
            }
            let manufacturer_id = row.manufacturerid.to_native();
            let vehicle_type_id = row.vehicletypeid.to_native();
            let truck_type = match row.trucktypeid.to_native() {
                crate::tables::NULL_I32 => None,
                1 => Some(TruckType::Light),
                2 => Some(TruckType::Heavy),
                other => {
                    return Err(format!(
                        "WMI {wmi} has truck type {other}, which has no reading"
                    ))
                }
            };
            let spans = self
                .wmi_vinschema_for(row.id.to_native())
                .iter()
                .map(|link| {
                    (
                        link.yearfrom.to_native(),
                        crate::opt_i32(link.yearto.to_native()),
                    )
                });
            let filed_years = merge_year_spans(spans).map_err(|(first, last)| {
                format!("WMI {wmi} has a VIN schema that runs from {first} back to {last}")
            })?;
            out.push(WmiRecord {
                wmi,
                manufacturer_id,
                manufacturer: name_of(wmi, "manufacturer", manufacturer_id)?,
                vehicle_type_id,
                vehicle_type: name_of(wmi, "vehicletype", vehicle_type_id)?,
                truck_type,
                filed_years,
            });
        }
        Ok(out)
    }

    /// First engine model whose trimmed name equals `norm`, ignoring ASCII case.
    /// Normalization is indexed once; the decode path supplies a lowercase key.
    pub fn enginemodel_by_norm(&self, norm: &str) -> Option<&ArchivedEngineModel> {
        let index = self.engine_name_index.get_or_init(|| {
            let mut index = std::collections::HashMap::new();
            // Normalize each interned name once, however many rows share it.
            let mut seen = crate::hash::IntSet::default();
            for (i, model) in self.enginemodels().iter().enumerate() {
                let name = model.name.to_native();
                if seen.insert(name) {
                    index
                        .entry(self.s(name).trim().to_ascii_lowercase())
                        .or_insert(i);
                }
            }
            index
        });
        let key = if norm.bytes().any(|b| b.is_ascii_uppercase()) {
            std::borrow::Cow::Owned(norm.to_ascii_lowercase())
        } else {
            std::borrow::Cow::Borrowed(norm)
        };
        index.get(key.as_ref()).map(|&i| &self.enginemodels()[i])
    }

    pub fn enginemodelpatterns_for(&self, emid: i32) -> &[ArchivedEngineModelPattern] {
        slice_eq(self.a().enginemodelpattern.as_slice(), emid, |r| {
            r.enginemodelid.to_native()
        })
    }

    pub fn defaultvalues_for(&self, vehicletypeid: i32) -> &[ArchivedDefaultValue] {
        slice_eq(self.a().defaultvalue.as_slice(), vehicletypeid, |r| {
            r.vehicletypeid.to_native()
        })
    }

    /// [`Db::defaultvalues_for`] rows with a value, as emit-ready templates.
    pub(crate) fn default_templates_for(&self, vehicletypeid: i32) -> &[DefaultTemplate] {
        self.default_templates()
            .by_type
            .get(&vehicletypeid)
            .map_or(&[], |rows| rows)
    }

    /// Which of the vehicle type's first 64 default rows have an element absent
    /// from `elements`: bit `i` stands for row `i`.
    pub(crate) fn default_mask(
        &self,
        vehicletypeid: i32,
        elements: impl Iterator<Item = i32>,
    ) -> u64 {
        let Some((all, by_element)) = self.default_templates().masks.get(&vehicletypeid) else {
            return 0;
        };
        let present = elements.fold(0, |present, element| {
            present
                | usize::try_from(element)
                    .ok()
                    .and_then(|element| by_element.get(element))
                    .copied()
                    .unwrap_or(0)
        });
        all & !present
    }

    /// Whether any conversion reads `element_id`.
    pub(crate) fn is_conversion_source(&self, element_id: i32) -> bool {
        self.conversion_sources
            .get_or_init(|| {
                self.a()
                    .conversion
                    .iter()
                    .map(|c| c.fromelementid.to_native())
                    .collect()
            })
            .contains(&element_id)
    }

    /// Vehicle types that have default rows.
    pub(crate) fn default_vehicle_types(&self) -> impl Iterator<Item = i32> + '_ {
        self.default_templates().by_type.keys().copied()
    }

    /// Defaults affect a pass only through its element weights when no default
    /// row targets an element that errors, scoring or corrections read, and no
    /// vehicle type repeats an element or lists more than 64 rows (a `u64`
    /// mask). Passes then carry the vehicle type instead of ~40 default items.
    pub(crate) fn defaults_independent(&self) -> bool {
        self.default_templates().independent
    }

    fn default_templates(&self) -> &DefaultTemplates {
        self.default_templates.get_or_init(|| {
            let mut by_type: IntMap<i32, Vec<DefaultTemplate>> = IntMap::default();
            for dv in self.a().defaultvalue.iter() {
                if !dv.defaultvalue_present {
                    continue;
                }
                let element_id = dv.elementid.to_native();
                let attribute_id = dv.defaultvalue.to_native();
                let element = self.element_by_id(element_id);
                let is_lookup = element
                    .map(|e| {
                        self.s(e.datatype.to_native())
                            .eq_ignore_ascii_case("lookup")
                    })
                    .unwrap_or(false);
                by_type
                    .entry(dv.vehicletypeid.to_native())
                    .or_default()
                    .push(DefaultTemplate {
                        element_id,
                        attribute_id,
                        not_applicable: is_lookup && self.s(attribute_id) == "0",
                        created_on: dv.createdon_key.to_native(),
                        weight: element
                            .map(|e| e.weight.to_native())
                            .filter(|&w| w != crate::tables::NULL_I32)
                            .unwrap_or(0),
                    });
            }
            let independent = by_type.values().all(|rows| {
                let mut seen = crate::hash::IntSet::default();
                rows.len() <= 64
                    && rows.iter().all(|row| {
                        row.element_id <= crate::tables::MAX_ELEMENT_ID
                            && !DEFAULT_SENSITIVE_ELEMENTS.contains(&row.element_id)
                            && seen.insert(row.element_id)
                    })
            });
            let masks = by_type
                .iter()
                .map(|(&id, rows)| {
                    let mut all = 0u64;
                    let mut by_element = Vec::new();
                    for (i, row) in rows.iter().enumerate().take(64) {
                        all |= 1 << i;
                        if row.element_id <= crate::tables::MAX_ELEMENT_ID {
                            if let Ok(element) = usize::try_from(row.element_id) {
                                if by_element.len() <= element {
                                    by_element.resize(element + 1, 0);
                                }
                                by_element[element] |= 1 << i;
                            }
                        }
                    }
                    (id, (all, by_element.into_boxed_slice()))
                })
                .collect();
            DefaultTemplates {
                masks,
                by_type: by_type
                    .into_iter()
                    .map(|(id, rows)| (id, rows.into_boxed_slice()))
                    .collect(),
                independent,
            }
        })
    }

    /// A Make item's attribute id and value: the make id as text and the
    /// make's name, uppercased, or empty when the id has no name.
    pub(crate) fn make_text(&self, makeid: i32) -> (Cow<'_, str>, Cow<'_, str>) {
        let tag = crate::tables::element_lookup_tag(26);
        let name = || {
            tag.and_then(|t| self.lookup(t, makeid))
                .map(crate::decode::uppercase_name)
                .unwrap_or_default()
        };
        let texts = self.make_texts.get_or_init(|| {
            let rows = self.a().lookups.as_slice();
            let tag = tag?;
            let start = rows.partition_point(|r| r.tag.to_native() < tag);
            let end = start + rows[start..].partition_point(|r| r.tag.to_native() == tag);
            let first = rows[start..end].first()?.id.to_native();
            let last = rows[start..end].last()?.id.to_native();
            let span = usize::try_from(i64::from(last) - i64::from(first) + 1)
                .ok()
                .filter(|&span| span <= 1 << 20 && span <= (end - start).saturating_mul(2))?;
            Some((first, (0..span).map(|_| OnceLock::new()).collect()))
        });
        let slot = texts.as_ref().and_then(|(first, slots)| {
            slots.get(usize::try_from(i64::from(makeid) - i64::from(*first)).ok()?)
        });
        match slot {
            Some(slot) => {
                let text = slot.get_or_init(|| MakeText {
                    id: makeid.to_string().into(),
                    name: name().into(),
                });
                (Cow::Borrowed(&text.id), Cow::Borrowed(&text.name))
            }
            None => (Cow::Owned(makeid.to_string()), name()),
        }
    }

    /// Every VIN descriptor `vpic.VinDescriptor` pins, with its model year.
    pub(crate) fn descriptor_years(&self) -> &std::collections::HashMap<String, i32> {
        self.descriptor_years.get_or_init(|| {
            let tag = crate::tables::tag_of_table(crate::tables::VIN_DESCRIPTOR);
            let rows = self.a().lookups.iter();
            rows.filter(|r| Some(r.tag.to_native()) == tag)
                .map(|r| (self.s(r.name.to_native()).to_string(), r.id.to_native()))
                .collect()
        })
    }

    /// `true` if `vin` has a check-digit exception.
    pub fn vinexception_checkdigit(&self, vin: &str) -> bool {
        let v = self.a().vinexception.as_slice();
        let hash = |s: &str| {
            use std::hash::BuildHasher;
            crate::hash::FxBuildHasher::default().hash_one(s)
        };
        // ~16 bits per VIN: a false positive only costs the exact search below.
        let bits = (v.len() * 16).next_power_of_two().max(64);
        let slot = |s: &str| (hash(s) >> (64 - bits.trailing_zeros())) as usize;
        let filter = self.vinexception_filter.get_or_init(|| {
            let mut filter = vec![0u64; bits / 64];
            // Equal VINs are adjacent and interned once: hash each string once.
            let mut ids: Vec<u32> = v.iter().map(|r| r.vin.to_native()).collect();
            ids.dedup();
            for id in ids {
                let i = slot(self.s(id));
                filter[i / 64] |= 1 << (i % 64);
            }
            filter.into_boxed_slice()
        });
        let i = slot(vin);
        if filter[i / 64] & (1 << (i % 64)) == 0 {
            return false;
        }
        let lo = v.partition_point(|r| self.s(r.vin.to_native()) < vin);
        v.get(lo)
            .map(|r| self.s(r.vin.to_native()) == vin && r.checkdigit)
            .unwrap_or(false)
    }

    /// Conversions whose `FromElementId` equals `from_element_id` (`vpic.conversion`).
    pub fn conversions_from(
        &self,
        from_element_id: i32,
    ) -> impl Iterator<Item = &ArchivedConversion> {
        self.a()
            .conversion
            .iter()
            .filter(move |c| c.fromelementid.to_native() == from_element_id)
    }

    /// All make ids linked (via `Wmi_Make`) to any `Wmi` row whose string equals
    /// `wmi` (no public-availability filter, matching the spec candidate join).
    pub fn makeids_for_wmi_str(&self, wmi: &str) -> Vec<i32> {
        let mut out: Vec<i32> = Vec::new();
        for row in self.wmi_rows(wmi) {
            for m in self.wmi_makes_for(row.id.to_native()) {
                out.push(m.makeid.to_native());
            }
        }
        out.sort_unstable();
        out.dedup();
        out
    }

    /// All `Wmi.id`s whose string equals `wmi` (no availability filter), for the
    /// `fExtractValidCharsPerWmiYear` join (correction charset).
    /// The deepest 1-based VIN position (at least 11) that any pattern key of
    /// any schema linked to any row of `wmi` constrains, or `None` for a WMI the
    /// archive lacks. This covers every key the decode reads for `wmi`: the
    /// pattern scan, formula values and the correction charset (which unions QC
    /// and orphan schemas too). Key index `k` (1-based, a `[...]` class counts
    /// once) is VIN position `k + 3`; only `*` leaves a position unread.
    fn schema_key_depth(&self, schema_id: i32) -> u8 {
        let compute = || {
            let mut depth = 11u8;
            let mut seen = [u32::MAX; 64];
            for p in self.patterns_for(schema_id) {
                let key_id = p.keys.to_native();
                let slot = &mut seen[key_id as usize & 63];
                if *slot == key_id {
                    continue;
                }
                *slot = key_id;
                let key = self.s(key_id);
                let bytes = key.as_bytes();
                // Pure-ASCII keys without `%` or `[` have depth <= bytes.len() + 3,
                // so any key this short cannot raise `depth`.
                if bytes.len() <= usize::from(depth - 3)
                    && bytes
                        .iter()
                        .all(|&b| b.is_ascii() && b != b'%' && b != b'[')
                {
                    continue;
                }
                depth = depth.max(key_vin_depth(key));
                if depth == 17 {
                    break;
                }
            }
            depth
        };
        if let Some(pos) = self.schema_position(schema_id) {
            let slots = self.schema_key_depths.get_or_init(|| {
                (0..self.a().vinschema.len())
                    .map(|_| OnceLock::new())
                    .collect()
            });
            return *slots[pos].get_or_init(compute);
        }
        let cache = self
            .orphan_schema_key_depths
            .get_or_init(|| std::sync::Mutex::new(IntMap::default()));
        if let Some(&known) = cache
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&schema_id)
        {
            return known;
        }
        let depth = compute();
        cache
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(schema_id, depth);
        depth
    }

    pub(crate) fn wmi_key_depth(&self, wmi: &str) -> Option<u8> {
        let rows = self.wmi_rows(wmi);
        let first = rows.first()?;
        let position = (std::ptr::from_ref(first) as usize - self.wmis().as_ptr() as usize)
            / std::mem::size_of::<ArchivedWmi>();
        let slots = self
            .wmi_key_depths
            .get_or_init(|| (0..self.wmis().len()).map(|_| OnceLock::new()).collect());
        let depth = *slots[position].get_or_init(|| {
            let mut depth = 11u8;
            'rows: for row in rows {
                for link in self.wmi_vinschema_for(row.id.to_native()) {
                    depth = depth.max(self.schema_key_depth(link.vinschemaid.to_native()));
                    if depth == 17 {
                        break 'rows;
                    }
                }
            }
            depth
        });
        Some(depth)
    }

    pub fn wmi_ids_for_str(&self, wmi: &str) -> Vec<i32> {
        self.wmi_rows(wmi)
            .iter()
            .map(|w| w.id.to_native())
            .collect()
    }

    pub(crate) fn vspecschemas_for_make_model(
        &self,
        makeid: i32,
        modelid: i32,
    ) -> impl Iterator<Item = &ArchivedVSpecSchema> {
        let index = self.spec_model_index.get_or_init(|| {
            let mut index: IntMap<(i32, i32), Vec<u32>> = IntMap::default();
            for (i, schema) in self.vspecschemas().iter().enumerate() {
                let mut previous_model = None;
                for model in self.vspecschema_models_for(schema.id.to_native()) {
                    let id = model.modelid.to_native();
                    // The old join used `any`: duplicate model rows must not
                    // duplicate the schema. Model rows are sorted by model id.
                    if previous_model != Some(id) {
                        index
                            .entry((schema.makeid.to_native(), id))
                            .or_default()
                            .push(i as u32);
                        previous_model = Some(id);
                    }
                }
            }
            index
        });
        index
            .get(&(makeid, modelid))
            .into_iter()
            .flatten()
            .map(|&i| &self.vspecschemas()[i as usize])
    }

    /// `VSpecSchemaPattern` rows for a schema id.
    pub fn vspecschemapatterns_for(&self, schemaid: i32) -> &[ArchivedVSpecSchemaPattern] {
        slice_eq(self.a().vspecschemapattern.as_slice(), schemaid, |r| {
            r.schemaid.to_native()
        })
    }

    /// `VehicleSpecPattern` rows for a `VSpecSchemaPattern` id.
    pub fn vspecpatterns_for(&self, vspid: i32) -> &[ArchivedVSpecPattern] {
        slice_eq(self.a().vspecpattern.as_slice(), vspid, |r| {
            r.vspecschemapatternid.to_native()
        })
    }

    /// `VehicleSpecSchema_Model` rows for a schema id.
    pub fn vspecschema_models_for(&self, schemaid: i32) -> &[ArchivedVSpecSchemaModel] {
        slice_eq(self.a().vspecschemamodel.as_slice(), schemaid, |r| {
            r.schemaid.to_native()
        })
    }

    /// `VehicleSpecSchema_Year` rows for a schema id.
    pub fn vspecschema_years_for(&self, schemaid: i32) -> &[ArchivedVSpecSchemaYear] {
        slice_eq(self.a().vspecschemayear.as_slice(), schemaid, |r| {
            r.schemaid.to_native()
        })
    }

    /// Resolve a lookup (`tag`, numeric id) to its name.
    pub fn lookup(&self, tag: u16, id: i32) -> Option<&str> {
        self.lookup_entry(tag, id).map(|(name, _)| self.s(name))
    }

    /// [`Db::lookup`] with tabs and line breaks replaced by spaces, as every
    /// output shape shows a value. Dense tables record which names need it.
    pub(crate) fn lookup_scrubbed(&self, tag: u16, id: i32) -> Option<Cow<'_, str>> {
        let (name, clean) = self.lookup_entry(tag, id)?;
        let name = Cow::Borrowed(self.s(name));
        Some(if clean {
            name
        } else {
            crate::scrub_value(name)
        })
    }

    /// A lookup's name id, and whether the name is known to have no tab or
    /// line break (`false` when unknown).
    fn lookup_entry(&self, tag: u16, id: i32) -> Option<(u32, bool)> {
        let rows = self.a().lookups.as_slice();
        let indexes = self.lookup_index.get_or_init(|| {
            (0..crate::tables::LOOKUP_TABLES.len())
                .map(|_| OnceLock::new())
                .collect()
        });
        if let Some(slot) = indexes.get(usize::from(tag)) {
            slot.get_or_init(|| {
                LookupIndex::build(rows, tag, |name| {
                    crate::has_line_control(self.s(name).as_bytes())
                })
            })
            .name(rows, id)
        } else {
            // Custom tags retain the original lower-bound lookup.
            lookup_name(rows, tag, id).map(|name| (name, false))
        }
    }

    /// Cache immutable correction strings by a validated 18-bit code/flag key.
    /// The top-level table and each 256-entry page allocate lazily, bounding the
    /// address space while paying only for key regions this database observes.
    /// Its size is independent of input rows: VIN text and decode clocks are not
    /// part of correction text and are never retained here.
    pub(crate) fn correction_text(
        &self,
        key: usize,
        build: impl FnOnce() -> CorrectionText,
    ) -> &CorrectionText {
        const PAGE_BITS: usize = 8;
        const PAGE_SIZE: usize = 1 << PAGE_BITS;
        const PAGE_COUNT: usize = 1 << (18 - PAGE_BITS);
        debug_assert!(key < 1 << 18);

        let pages = self.correction_text.get_or_init(|| {
            std::iter::repeat_with(OnceLock::new)
                .take(PAGE_COUNT)
                .collect()
        });
        let page = pages[key >> PAGE_BITS].get_or_init(|| {
            std::iter::repeat_with(OnceLock::new)
                .take(PAGE_SIZE)
                .collect()
        });
        page[key & (PAGE_SIZE - 1)]
            .get_or_init(|| Box::new(build()))
            .as_ref()
    }
}

type CorrectionPage = Box<[OnceLock<Box<CorrectionText>>]>;

pub(crate) struct CorrectionText {
    pub codes: Box<str>,
    pub messages: Box<str>,
}

/// Dense id ranges need one array load. Sparse external ids keep a binary
/// search over their table; index memory is capped and proportional to rows.
enum LookupIndex {
    Dense { first: i32, names: Box<[u64]> },
    Sparse { start: usize, end: usize },
}

impl LookupIndex {
    /// Set on a dense name that contains a tab or line break.
    const DIRTY: u64 = 1 << 63;

    fn build(
        rows: &[crate::tables::ArchivedLookupRow],
        tag: u16,
        dirty: impl Fn(u32) -> bool,
    ) -> Self {
        let start = rows.partition_point(|r| r.tag.to_native() < tag);
        let end = start + rows[start..].partition_point(|r| r.tag.to_native() == tag);
        let table = &rows[start..end];
        if let (Some(first), Some(last)) = (table.first(), table.last()) {
            let first = first.id.to_native();
            let span = usize::try_from(i64::from(last.id.to_native()) - i64::from(first) + 1).ok();
            if let Some(span) =
                span.filter(|&n| n <= table.len().saturating_mul(2) && n <= 1_048_576)
            {
                // Zero means missing; widening before +1 preserves every u32 name
                // id, including the arena's valid empty-string id zero.
                let mut names = vec![0u64; span];
                for row in table {
                    let offset = (i64::from(row.id.to_native()) - i64::from(first)) as usize;
                    if names[offset] == 0 {
                        let name = row.name.to_native();
                        names[offset] =
                            (u64::from(name) + 1) | if dirty(name) { Self::DIRTY } else { 0 };
                    }
                }
                return Self::Dense {
                    first,
                    names: names.into_boxed_slice(),
                };
            }
        }
        Self::Sparse { start, end }
    }

    fn name(&self, rows: &[crate::tables::ArchivedLookupRow], id: i32) -> Option<(u32, bool)> {
        match self {
            Self::Dense { first, names } => {
                let offset = usize::try_from(i64::from(id) - i64::from(*first)).ok()?;
                names
                    .get(offset)
                    .copied()
                    .filter(|&n| n != 0)
                    .map(|n| (((n & !Self::DIRTY) - 1) as u32, n & Self::DIRTY == 0))
            }
            Self::Sparse { start, end } => {
                let rows = &rows[*start..*end];
                let i = rows.partition_point(|r| r.id.to_native() < id);
                rows.get(i)
                    .filter(|r| r.id.to_native() == id)
                    .map(|r| (r.name.to_native(), false))
            }
        }
    }
}

fn lookup_name(rows: &[crate::tables::ArchivedLookupRow], tag: u16, id: i32) -> Option<u32> {
    let key = (tag, id);
    let i = rows.partition_point(|r| (r.tag.to_native(), r.id.to_native()) < key);
    rows.get(i)
        .filter(|r| (r.tag.to_native(), r.id.to_native()) == key)
        .map(|r| r.name.to_native())
}

/// Bounded buckets for the archive's ordinary uppercase alphanumeric prefixes.
/// Other text uses the original string search, without allocating a cache entry.
fn wmi_prefix_bucket(wmi: &str) -> Option<usize> {
    let digit = |byte: u8| match byte {
        b'0'..=b'9' => Some(usize::from(byte - b'0')),
        b'A'..=b'Z' => Some(usize::from(byte - b'A') + 10),
        _ => None,
    };
    let bytes = wmi.as_bytes();
    Some(digit(*bytes.first()?)? * 36 + digit(*bytes.get(1)?)?)
}

/// Keep length in the last byte so embedded NULs and short strings cannot alias.
/// The deepest VIN position a pattern key constrains (see
/// [`Db::wmi_key_depth`]): all 17 for any shape whose positions are not one
/// byte or one closed `[...]` class each, or that contains a LIKE `%`.
fn key_vin_depth(key: &str) -> u8 {
    // Formula patterns slice `var_keys` by raw byte offsets of `#` (see
    // `decode::formula_value`), so a `[...]` class before `#` shifts the slice
    // deeper into the VIN than position counting reports.
    if !key.is_ascii() || key.contains('%') || (key.contains('#') && key.contains('[')) {
        return 17;
    }
    let mut rest = key.as_bytes();
    let (mut index, mut deepest) = (0, 0);
    while let [first, tail @ ..] = rest {
        index += 1;
        rest = tail;
        if *first == b'[' {
            let Some(end) = tail.iter().position(|&b| b == b']') else {
                return 17;
            };
            rest = &tail[end + 1..];
        } else if *first == b'*' {
            continue;
        }
        deepest = index;
    }
    u8::try_from(deepest + 3).unwrap_or(17).min(17)
}

fn packed_wmi(wmi: &str) -> Option<u64> {
    let bytes = wmi.as_bytes();
    if bytes.len() > 7 {
        return None;
    }
    let mut key = [0u8; 8];
    key[..bytes.len()].copy_from_slice(bytes);
    key[7] = bytes.len() as u8;
    Some(u64::from_le_bytes(key))
}

/// Compact ranges for dense, sorted archive ids. Sparse tables retain their
/// original searches; initialization and memory are bounded by the row count.
struct RowIndex {
    first: i32,
    ranges: Box<[(u32, u32)]>,
}

impl RowIndex {
    fn build<T>(rows: &[T], key: impl Fn(&T) -> i32) -> Option<Self> {
        let first = key(rows.first()?);
        let last = key(rows.last()?);
        let span = usize::try_from(i64::from(last) - i64::from(first) + 1).ok()?;
        if span > rows.len().saturating_mul(2) || span > 1_048_576 || rows.len() > u32::MAX as usize
        {
            return None;
        }
        let mut ranges = vec![(0, 0); span];
        for (i, row) in rows.iter().enumerate() {
            let offset = usize::try_from(i64::from(key(row)) - i64::from(first)).ok()?;
            let range = ranges.get_mut(offset)?;
            if range.0 == range.1 {
                range.0 = i as u32;
            }
            range.1 = i as u32 + 1;
        }
        Some(Self {
            first,
            ranges: ranges.into_boxed_slice(),
        })
    }

    fn range(&self, id: i32) -> Option<(usize, usize)> {
        let offset = usize::try_from(i64::from(id) - i64::from(self.first)).ok()?;
        let &(start, end) = self.ranges.get(offset)?;
        (start != end).then_some((start as usize, end as usize))
    }

    fn slice<'a, T>(&self, rows: &'a [T], id: i32) -> &'a [T] {
        self.range(id).map_or(&[], |(start, end)| &rows[start..end])
    }
}

/// Contiguous sub-slice of `v` (sorted by `key`) whose key equals `target`.
fn slice_eq<T, F: Fn(&T) -> i32>(v: &[T], target: i32, key: F) -> &[T] {
    let lo = v.partition_point(|r| key(r) < target);
    let tail = &v[lo..];
    if tail.first().is_none_or(|r| key(r) != target) {
        return &[];
    }
    // Exponential search finds the upper bound on nearby cache lines/pages
    // instead of binary-searching the entire remaining suffix.
    let mut step = 1usize;
    while step < tail.len() && key(&tail[step]) <= target {
        step <<= 1;
    }
    let start = step >> 1;
    let end = step.min(tail.len());
    let hi = lo + start + tail[start..end].partition_point(|r| key(r) <= target);
    &v[lo..hi]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indexed_joins_match_archive_searches() {
        let Some(db) = Db::try_embedded() else { return };
        let schemas = db.a().vinschema.as_slice();
        for id in schemas
            .iter()
            .map(|s| s.id.to_native())
            .chain([i32::MIN, -1, 0, i32::MAX])
        {
            let expected = schemas.binary_search_by_key(&id, |s| s.id.to_native()).ok();
            assert_eq!(db.schema_position(id), expected, "schema {id}");
        }
        let links = db.a().wmi_vinschema.as_slice();
        for id in links
            .iter()
            .map(|r| r.wmiid.to_native())
            .chain([i32::MIN, -1, 0, i32::MAX])
        {
            let expected = slice_eq(links, id, |r| r.wmiid.to_native());
            let actual = db.wmi_vinschema_for(id);
            assert_eq!(actual.len(), expected.len(), "WMI {id}");
            if !actual.is_empty() {
                assert!(std::ptr::eq(actual, expected));
            }
        }
        let models = db.a().make_model.as_slice();
        for id in models
            .iter()
            .map(|r| r.modelid.to_native())
            .chain([i32::MIN, -1, 0, i32::MAX])
        {
            let expected = slice_eq(models, id, |r| r.modelid.to_native());
            let actual = db.makes_for_model(id);
            assert_eq!(actual.len(), expected.len(), "model {id}");
            if !actual.is_empty() {
                assert!(std::ptr::eq(actual, expected));
            }
        }
    }

    #[test]
    fn engine_name_index_preserves_first_match_and_ascii_case() {
        let Some(db) = Db::try_embedded() else { return };
        for model in db.enginemodels() {
            let name = db.s(model.name.to_native()).trim();
            for text in [
                name.to_string(),
                name.to_ascii_lowercase(),
                name.to_ascii_uppercase(),
                format!(" {name} "),
            ] {
                let expected = db
                    .enginemodels()
                    .iter()
                    .find(|em| db.s(em.name.to_native()).trim().eq_ignore_ascii_case(&text));
                assert_eq!(
                    db.enginemodel_by_norm(&text).map(|em| em.id.to_native()),
                    expected.map(|em| em.id.to_native()),
                    "{text:?}"
                );
            }
        }
        assert!(db
            .enginemodel_by_norm("not an archived engine model")
            .is_none());
    }

    #[test]
    fn cached_output_order_matches_public_group_and_element_order() {
        let Some(db) = Db::try_embedded() else { return };
        let mut old = Vec::new();
        let mut indexed = Vec::new();
        for e in db.elements() {
            let id = e.id.to_native();
            assert_eq!(
                db.output_sort_key(id).is_some(),
                crate::public_decode(db, e).is_some()
            );
            if let Some(key) = db.output_sort_key(id) {
                old.push((crate::tables::group_rank(db.s(e.groupname.to_native())), id));
                indexed.push((key, id));
            }
        }
        old.sort_unstable();
        indexed.sort_unstable();
        assert_eq!(
            old.iter().map(|&(_, id)| id).collect::<Vec<_>>(),
            indexed.iter().map(|&(_, id)| id).collect::<Vec<_>>()
        );
        for id in [i32::MIN, -1, i32::MAX] {
            assert_eq!(db.output_sort_key(id), None);
        }
    }

    #[test]
    fn row_range_index_keeps_duplicates_gaps_and_extreme_keys() {
        for rows in [
            &[][..],
            &[i32::MIN, i32::MIN, i32::MIN + 2][..],
            &[-2, -1, -1, 1][..],
            &[0, 0, 2][..],
            &[i32::MAX - 2, i32::MAX][..],
            &[i32::MIN, -1, 0, i32::MAX][..],
        ] {
            let index = RowIndex::build(rows, |&id| id);
            for id in rows
                .iter()
                .copied()
                .chain([i32::MIN, -3, -2, -1, 0, 1, 2, i32::MAX])
            {
                let expected = slice_eq(rows, id, |&id| id);
                let actual = index.as_ref().map_or_else(
                    || slice_eq(rows, id, |&id| id),
                    |index| index.slice(rows, id),
                );
                assert_eq!(actual, expected, "rows {rows:?}, id {id}");
            }
        }
        assert!(RowIndex::build(&[i32::MIN, i32::MAX], |&id| id).is_none());
        assert!(RowIndex::build(&[-2, 0], |&id| id).is_some());
    }

    #[test]
    fn lookup_ranges_keep_negative_sparse_duplicate_and_empty_names() {
        use crate::tables::LookupRow;
        let data: Vec<_> = [
            (0, -3, 0),
            (0, -1, 1),
            (0, -1, 2),
            (0, 0, u32::MAX),
            (1, i32::MIN, 3),
            (1, 0, 4),
            (1, i32::MAX, 5),
            (u16::MAX, 7, 6),
        ]
        .into_iter()
        .map(|(tag, id, name)| LookupRow { tag, id, name })
        .collect();
        let bytes = rkyv::to_bytes::<rkyv::rancor::Error>(&data).unwrap();
        let rows = rkyv::access::<rkyv::Archived<Vec<LookupRow>>, rkyv::rancor::Error>(&bytes)
            .unwrap()
            .as_slice();
        for tag in [0, 1, 2, u16::MAX] {
            let index = LookupIndex::build(rows, tag, |_| false);
            for id in [i32::MIN, -4, -3, -2, -1, 0, 1, 7, i32::MAX] {
                let expected = data
                    .iter()
                    .find(|r| r.tag == tag && r.id == id)
                    .map(|r| r.name);
                assert_eq!(
                    index.name(rows, id).map(|(name, _)| name),
                    expected,
                    "tag {tag}, id {id}"
                );
                assert_eq!(lookup_name(rows, tag, id), expected);
            }
        }
        assert!(matches!(
            LookupIndex::build(rows, 0, |_| false),
            LookupIndex::Dense { .. }
        ));
        assert!(matches!(
            LookupIndex::build(rows, 1, |_| false),
            LookupIndex::Sparse { .. }
        ));
    }

    #[test]
    fn lookup_index_matches_lower_bound_searches() {
        let Some(db) = Db::try_embedded() else { return };
        let rows = db.a().lookups.as_slice();
        let key = |r: &crate::tables::ArchivedLookupRow| (r.tag.to_native(), r.id.to_native());
        for row in rows {
            let (tag, id) = key(row);
            let first = rows.partition_point(|r| key(r) < (tag, id));
            assert_eq!(db.lookup(tag, id), Some(db.s(rows[first].name.to_native())));
            assert_eq!(
                db.lookup_scrubbed(tag, id),
                db.lookup(tag, id)
                    .map(|name| crate::scrub_value(Cow::Borrowed(name)))
            );
        }
        for tag in [0, 1, 26, 27, 39, u16::MAX] {
            for id in [i32::MIN, -1, 0, 1, 100_000, i32::MAX] {
                let first = rows.partition_point(|r| key(r) < (tag, id));
                let expected = rows
                    .get(first)
                    .filter(|r| key(r) == (tag, id))
                    .map(|r| db.s(r.name.to_native()));
                assert_eq!(db.lookup(tag, id), expected, "tag {tag}, id {id}");
            }
        }
    }

    #[test]
    fn pass_preflight_keeps_orphan_schemas_and_conversion_models() {
        use crate::tables::{serialize_artifact, Conversion, VpicData, Wmi, WmiVinSchema};
        let mut data = VpicData {
            arena_bytes: b"ABC#x#".to_vec(),
            arena_offsets: vec![0, 0, 3, 6],
            wmi: vec![
                Wmi {
                    id: 1,
                    wmi: 1,
                    manufacturerid: 1,
                    makeid: 1,
                    vehicletypeid: 2,
                    trucktypeid: 0,
                    publicavailabilitydate: 100,
                    createdon_key: 0,
                },
                Wmi {
                    id: 2,
                    wmi: 1,
                    manufacturerid: 1,
                    makeid: 1,
                    vehicletypeid: 2,
                    trucktypeid: 0,
                    publicavailabilitydate: 0,
                    createdon_key: 0,
                },
            ],
            wmi_vinschema: vec![
                WmiVinSchema {
                    id: 1,
                    wmiid: 1,
                    vinschemaid: 900,
                    yearfrom: 2000,
                    yearto: 2000,
                },
                WmiVinSchema {
                    id: 2,
                    wmiid: 2,
                    vinschemaid: 901,
                    yearfrom: 2010,
                    yearto: 2010,
                },
            ],
            // Formula rows may join an orphan schema: do not require this table.
            vinschema: vec![],
            pattern: vec![],
            element: vec![],
            make_model: vec![],
            wmi_make: vec![],
            enginemodel: vec![],
            enginemodelpattern: vec![],
            defaultvalue: vec![],
            vinexception: vec![],
            conversion: vec![],
            lookups: vec![],
            cover: vec![],
            vspecschema: vec![],
            vspecschemapattern: vec![],
            vspecpattern: vec![],
            vspecschemamodel: vec![],
            vspecschemayear: vec![],
        };
        let load = |data: &VpicData| Db::from_bytes(&serialize_artifact(data, 1)).unwrap();
        let db = load(&data);
        assert!(!db.may_have_pattern_rows("ABC", Some(2010), -1));
        assert!(!db.may_have_pattern_rows("ABC", Some(2000), 50));
        assert!(db.may_have_pattern_rows("ABC", Some(2010), 50));
        assert!(db.may_have_pattern_rows("ABC", Some(2000), 100));
        assert!(!db.may_have_pattern_rows("ABC", Some(2010), 100));
        assert!(db.may_have_pattern_rows("ABC", None, 100));
        assert!(!db.may_have_pattern_rows("ABC", Some(1900), 100));
        assert!(!db.may_have_pattern_rows("unknown", None, 100));
        data.conversion.push(Conversion {
            id: 1,
            fromelementid: 39,
            toelementid: 28,
            formula: 2,
        });
        assert!(
            load(&data).may_have_pattern_rows("ABC", Some(1900), 100),
            "a conversion-produced Model can enable vehicle-spec pattern rows"
        );
        data.conversion[0].toelementid = 26;
        assert!(!load(&data).may_have_pattern_rows("ABC", Some(1900), 100));
        data.wmi_vinschema[0].yearto = crate::tables::NULL_I32;
        let db = load(&data);
        assert!(db.may_have_pattern_rows("ABC", Some(2999), 100));
        assert!(!db.may_have_pattern_rows("ABC", Some(3000), 100));
    }

    #[test]
    fn prepared_wmi_strings_match_the_archive() {
        let db = Db::embedded_raw();
        for wmi in db.wmis() {
            let strings = db.wmi_strings(wmi);
            assert_eq!(strings.wmi, db.s(wmi.wmi.to_native()).to_ascii_uppercase());
            let vehicle = wmi.vehicletypeid.to_native();
            let expected_vehicle = (vehicle != crate::tables::NULL_I32)
                .then(|| {
                    crate::tables::element_lookup_tag(39).and_then(|tag| db.lookup(tag, vehicle))
                })
                .flatten()
                .map(|name| (vehicle.to_string(), name.to_uppercase()));
            assert_eq!(strings.vehicle, expected_vehicle);
            let manufacturer = wmi.manufacturerid.to_native();
            let expected_manufacturer = (manufacturer != crate::tables::NULL_I32).then(|| {
                let name = crate::tables::element_lookup_tag(27)
                    .and_then(|tag| db.lookup(tag, manufacturer))
                    .unwrap_or_default();
                (manufacturer.to_string(), name.to_uppercase())
            });
            assert_eq!(strings.manufacturer, expected_manufacturer);
            assert!(std::ptr::eq(strings, db.wmi_strings(wmi)));
        }
    }

    #[test]
    fn wmi_prefix_buckets_are_unique_and_bounded() {
        let chars = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ";
        let mut seen = std::collections::HashSet::new();
        for &a in chars {
            for &b in chars {
                let prefix = String::from_utf8(vec![a, b]).unwrap();
                let bucket = wmi_prefix_bucket(&prefix).unwrap();
                assert!(bucket < 36 * 36);
                assert!(seen.insert(bucket));
                assert_eq!(wmi_prefix_bucket(&(prefix + "9ABC")), Some(bucket));
            }
        }
        for text in ["", "A", "aB", "Aé", "éA", "A\0"] {
            assert_eq!(wmi_prefix_bucket(text), None);
        }
    }

    #[test]
    fn key_depth_counts_classes_once_and_skips_wildcards() {
        assert_eq!(key_vin_depth(""), 3);
        assert_eq!(key_vin_depth("CM8*"), 6);
        assert_eq!(key_vin_depth("CM8**|***"), 9);
        assert_eq!(key_vin_depth("[A-C]M8**|*A"), 11);
        assert_eq!(key_vin_depth("*****|**[0-9]"), 12);
        assert_eq!(key_vin_depth("*****|***##"), 14);
        assert_eq!(key_vin_depth("*****|**_"), 12);
        assert_eq!(key_vin_depth("*****|*********9"), 17);
        assert_eq!(key_vin_depth("[AB"), 17);
        assert_eq!(key_vin_depth("A%"), 17);
        assert_eq!(key_vin_depth("Ł"), 17);
    }

    #[test]
    fn wmi_key_depth_reaches_the_deepest_key_of_every_linked_schema() {
        let Some(db) = Db::try_embedded() else { return };
        assert_eq!(db.wmi_key_depth("1B9UT0"), None);
        let low_volume = db.wmis().iter().map(|row| db.s(row.wmi.to_native()));
        let low_volume = low_volume.filter(|wmi| wmi.len() == 6).take(3);
        for wmi in ["1HG", "JAL", "1UJ"].into_iter().chain(low_volume) {
            let deepest = db
                .wmi_ids_for_str(wmi)
                .into_iter()
                .flat_map(|id| db.wmi_vinschema_for(id))
                .flat_map(|link| db.patterns_for(link.vinschemaid.to_native()))
                .flat_map(|p| crate::errors::valid_chars_in_key(db.s(p.keys.to_native())))
                .map(|(position, _)| position + 3)
                .max()
                .unwrap_or(0)
                .max(11);
            assert_eq!(db.wmi_key_depth(wmi), Some(deepest as u8), "{wmi}");
            assert_eq!(db.wmi_key_depth(wmi), Some(deepest as u8), "{wmi} memo");
        }
    }

    #[test]
    fn packed_wmis_preserve_length_and_embedded_nuls() {
        let strings = ["", "\0", "A", "A\0", "\0A", "ABC", "AB9DEF", "ABCDEFG", "é"];
        let keys: std::collections::HashSet<_> =
            strings.iter().map(|s| packed_wmi(s).unwrap()).collect();
        assert_eq!(keys.len(), strings.len());
        assert_eq!(packed_wmi("ABCDEFGH"), None);
        assert_eq!(packed_wmi("éééé"), None);
    }

    #[test]
    fn wmi_index_preserves_row_order_and_publication_boundaries() {
        let Some(db) = Db::try_embedded() else { return };
        let all = db.wmis();
        for row in all {
            let wmi = db.s(row.wmi.to_native());
            let start = all.partition_point(|w| db.s(w.wmi.to_native()) < wmi);
            let len = all[start..].partition_point(|w| db.s(w.wmi.to_native()) <= wmi);
            let expected = &all[start..start + len];
            let ids: Vec<_> = expected.iter().map(|w| w.id.to_native()).collect();
            assert_eq!(db.wmi_ids_for_str(wmi), ids, "{wmi}");
            assert!(std::ptr::eq(db.wmi_any(wmi).unwrap(), &expected[0]));
            let date = row.publicavailabilitydate.to_native();
            for now in [i64::MIN, 0, date.saturating_sub(1), date, i64::MAX] {
                let want = expected.iter().find(|w| w.is_public(now));
                assert_eq!(
                    db.wmi_by_str(wmi, now).map(|w| w as *const _),
                    want.map(|w| w as *const _),
                    "{wmi}, clock {now}"
                );
            }
        }
        for wmi in ["", "?", "ABC\0", "not a WMI", "a longer string", "éééé"] {
            let expected: Vec<_> = all
                .iter()
                .filter(|w| db.s(w.wmi.to_native()) == wmi)
                .map(|w| w.id.to_native())
                .collect();
            assert_eq!(db.wmi_ids_for_str(wmi), expected, "{wmi:?}");
        }
    }

    #[test]
    fn spec_model_index_preserves_the_original_join_and_order() {
        let Some(db) = Db::try_embedded() else { return };
        let mut pairs = std::collections::BTreeSet::new();
        for schema in db.vspecschemas() {
            for model in db.vspecschema_models_for(schema.id.to_native()) {
                pairs.insert((schema.makeid.to_native(), model.modelid.to_native()));
            }
        }
        pairs.insert((-1, -1));
        for (make, model) in pairs {
            let expected: Vec<i32> = db
                .vspecschemas()
                .iter()
                .filter(|s| s.makeid.to_native() == make)
                .filter(|s| {
                    db.vspecschema_models_for(s.id.to_native())
                        .iter()
                        .any(|m| m.modelid.to_native() == model)
                })
                .map(|s| s.id.to_native())
                .collect();
            let actual: Vec<i32> = db
                .vspecschemas_for_make_model(make, model)
                .map(|s| s.id.to_native())
                .collect();
            assert_eq!(actual, expected, "make {make}, model {model}");
        }
    }

    #[test]
    fn key_vin_depth_is_full_for_formula_with_bracket_class() {
        assert_eq!(key_vin_depth("[ABCDE]***|##"), 17);
        assert_eq!(key_vin_depth("*****|##"), 11);
    }

    #[test]
    fn untrusted_artifact_rejects_oversized_defaultvalue_element_id() {
        let mut data = crate::tables::VpicData {
            cover: Vec::new(),
            arena_bytes: vec![0],
            arena_offsets: vec![0, 0],
            wmi: Vec::new(),
            wmi_vinschema: Vec::new(),
            vinschema: Vec::new(),
            pattern: Vec::new(),
            element: Vec::new(),
            make_model: Vec::new(),
            wmi_make: Vec::new(),
            enginemodel: Vec::new(),
            enginemodelpattern: Vec::new(),
            defaultvalue: vec![crate::tables::DefaultValue {
                id: 1,
                vehicletypeid: 2,
                elementid: i32::MAX,
                defaultvalue: 0,
                defaultvalue_present: true,
                createdon_key: 0,
            }],
            vinexception: Vec::new(),
            conversion: Vec::new(),
            lookups: Vec::new(),
            vspecschema: Vec::new(),
            vspecschemapattern: Vec::new(),
            vspecpattern: Vec::new(),
            vspecschemamodel: Vec::new(),
            vspecschemayear: Vec::new(),
        };
        let bytes = crate::tables::serialize_artifact(&data, 0);
        let err = match Db::from_bytes(&bytes) {
            Ok(_) => panic!("expected oversized defaultvalue element id to be rejected"),
            Err(err) => err,
        };
        assert!(err.contains("defaultvalue element id"), "{err}");
        // Within cap still loads cleanly.
        data.defaultvalue[0].elementid = crate::tables::MAX_ELEMENT_ID;
        let ok_bytes = crate::tables::serialize_artifact(&data, 0);
        assert!(Db::from_bytes(&ok_bytes).is_ok());
    }
}

#[cfg(test)]
mod listing_tests {
    use super::*;
    use crate::tables::{
        serialize_artifact, tag_of_table, LookupRow, MakeModel, Pattern, VpicData, Wmi,
        WmiVinSchema, NULL_I32, NULL_I64,
    };

    /// Arena string ids: 0 "ABC", 1 "ABD", 2 "Maker Inc", 3 "Truck", 4 "Car",
    /// 5 "Ford", 6 "F-150", 7 "100", 8 "".
    const STRINGS: [&str; 9] = [
        "ABC",
        "ABD",
        "Maker Inc",
        "Truck",
        "Car",
        "Ford",
        "F-150",
        "100",
        "",
    ];

    fn lookup(table: &str, id: i32, name: u32) -> LookupRow {
        LookupRow {
            tag: tag_of_table(table).expect("lookup table"),
            id,
            name,
        }
    }

    fn wmi(id: i32, wmi: u32, vehicletypeid: i32, trucktypeid: i32) -> Wmi {
        Wmi {
            id,
            wmi,
            manufacturerid: 1,
            makeid: NULL_I32,
            vehicletypeid,
            trucktypeid,
            publicavailabilitydate: NULL_I64,
            createdon_key: 0,
        }
    }

    fn link(id: i32, wmiid: i32, vinschemaid: i32, yearfrom: i32, yearto: i32) -> WmiVinSchema {
        WmiVinSchema {
            id,
            wmiid,
            vinschemaid,
            yearfrom,
            yearto,
        }
    }

    /// Two WMIs: ABC a heavy truck filed 1981-1995 and 2001 on, never
    /// published; ABD a car filed 1990-1999.
    fn fleet() -> VpicData {
        let mut arena_bytes = Vec::new();
        let mut arena_offsets = vec![0];
        for s in STRINGS {
            arena_bytes.extend_from_slice(s.as_bytes());
            arena_offsets.push(arena_bytes.len() as u32);
        }
        VpicData {
            arena_bytes,
            arena_offsets,
            wmi: vec![wmi(10, 0, 3, 2), wmi(11, 1, 2, NULL_I32)],
            wmi_vinschema: vec![
                link(1, 10, 900, 2001, NULL_I32),
                link(2, 10, 901, 1981, 1992),
                link(3, 10, 902, 1993, 1995),
                link(4, 11, 903, 1990, 1999),
            ],
            vinschema: vec![],
            pattern: vec![],
            element: vec![],
            make_model: vec![],
            wmi_make: vec![],
            enginemodel: vec![],
            enginemodelpattern: vec![],
            defaultvalue: vec![],
            vinexception: vec![],
            conversion: vec![],
            lookups: vec![
                lookup("manufacturer", 1, 2),
                lookup("vehicletype", 3, 3),
                lookup("vehicletype", 2, 4),
                lookup("make", 460, 5),
                lookup("model", 100, 6),
            ],
            cover: vec![],
            vspecschema: vec![],
            vspecschemapattern: vec![],
            vspecpattern: vec![],
            vspecschemamodel: vec![],
            vspecschemayear: vec![],
        }
    }

    fn load(mut data: VpicData) -> Db {
        data.lookups.sort_by_key(|r| (r.tag, r.id));
        Db::from_bytes(&serialize_artifact(&data, 0)).expect("valid artifact")
    }

    #[test]
    fn year_spans_merge_touching_and_open_spans() {
        assert_eq!(
            merge_year_spans([(2001, None), (1981, Some(1992)), (1993, Some(1995))]),
            Ok(vec![(1981, Some(1995)), (2001, None)])
        );
        // An open part leaves the merged span open, whichever comes first.
        assert_eq!(
            merge_year_spans([(1990, None), (1995, Some(2000))]),
            Ok(vec![(1990, None)])
        );
        assert_eq!(
            merge_year_spans([(1990, Some(1996)), (1995, None)]),
            Ok(vec![(1990, None)])
        );
        assert_eq!(
            merge_year_spans([(1990, Some(1990)), (1992, Some(1992))]),
            Ok(vec![(1990, Some(1990)), (1992, Some(1992))])
        );
        assert_eq!(merge_year_spans([]), Ok(vec![]));
        assert_eq!(
            merge_year_spans([(1990, Some(1995)), (2000, Some(1999))]),
            Err((2000, 1999))
        );
    }

    #[test]
    fn wmi_records_read_makers_types_and_years() {
        let db = load(fleet());
        assert_eq!(
            db.wmi_records(),
            Ok(vec![
                WmiRecord {
                    wmi: "ABC",
                    manufacturer_id: 1,
                    manufacturer: "Maker Inc",
                    vehicle_type_id: 3,
                    vehicle_type: "Truck",
                    truck_type: Some(TruckType::Heavy),
                    filed_years: vec![(1981, Some(1995)), (2001, None)],
                },
                WmiRecord {
                    wmi: "ABD",
                    manufacturer_id: 1,
                    manufacturer: "Maker Inc",
                    vehicle_type_id: 2,
                    vehicle_type: "Car",
                    truck_type: None,
                    filed_years: vec![(1990, Some(1999))],
                },
            ])
        );
    }

    #[test]
    fn wmi_records_refuse_bad_rows_naming_them() {
        let refused = |change: fn(&mut VpicData)| {
            let mut data = fleet();
            change(&mut data);
            load(data).wmi_records().expect_err("a bad row")
        };
        assert_eq!(refused(|d| d.wmi[1].wmi = 0), "WMI ABC appears twice");
        assert_eq!(
            refused(|d| d.wmi[0].manufacturerid = NULL_I32),
            "WMI ABC has no manufacturer"
        );
        assert_eq!(
            refused(|d| d.wmi[1].vehicletypeid = NULL_I32),
            "WMI ABD has no vehicletype"
        );
        assert_eq!(
            refused(|d| d.wmi[1].vehicletypeid = 7),
            "WMI ABD names vehicletype 7, which has no name"
        );
        assert_eq!(
            refused(|d| d.lookups[0].name = 8),
            "WMI ABC names manufacturer 1, which has no name"
        );
        assert_eq!(
            refused(|d| d.wmi[0].trucktypeid = 3),
            "WMI ABC has truck type 3, which has no reading"
        );
        assert_eq!(
            refused(|d| d.wmi_vinschema[3].yearto = 1980),
            "WMI ABD has a VIN schema that runs from 1990 back to 1980"
        );
    }

    #[test]
    fn lookup_table_lists_one_table_by_id() {
        let db = load(fleet());
        let rows: Vec<(i32, &str)> = db
            .lookup_table("vehicletype")
            .expect("a lookup table")
            .iter()
            .map(|r| (r.id.to_native(), db.s(r.name.to_native())))
            .collect();
        assert_eq!(rows, vec![(2, "Car"), (3, "Truck")]);
        assert!(db.lookup_table("bodystyle").is_some_and(|r| r.is_empty()));
        assert!(db.lookup_table("wmi").is_none());
    }

    #[test]
    fn models_carry_makes_and_pattern_vehicle_types() {
        let mut data = fleet();
        data.make_model = vec![MakeModel {
            makeid: 460,
            modelid: 100,
        }];
        let pattern = |id, vinschemaid, elementid| Pattern {
            id,
            vinschemaid,
            keys: 8,
            keys_regex: 8,
            elementid,
            attributeid: 7,
            createdon_key: 0,
            specificity: 0,
            has_bracket: false,
        };
        // Model 100 under the truck WMI's schema 900 and the car WMI's 903;
        // the element-27 row on schema 901 names a manufacturer, not a model.
        data.pattern = vec![
            pattern(1, 900, 28),
            pattern(2, 901, 27),
            pattern(3, 903, 28),
        ];
        let db = load(data);
        assert_eq!(
            db.models(),
            vec![ModelRecord {
                id: 100,
                name: "F-150",
                make_ids: vec![460],
                vehicle_type_ids: &[2, 3],
            }]
        );
    }

    /// Add `text` to the arena and return its string id.
    fn intern(data: &mut VpicData, text: &str) -> u32 {
        data.arena_bytes.extend_from_slice(text.as_bytes());
        data.arena_offsets.push(data.arena_bytes.len() as u32);
        (data.arena_offsets.len() - 2) as u32
    }

    /// The fleet with patterns for [`Db::model_bodies`]. ABC files schema 900
    /// from 2001, 901 for 1981-1992, 902 for 1993-1995 and 905, which decoding
    /// skips, for 1981-1992; ABD files 903 for 1990-1999 and 904 for 1995-1999.
    fn bodies_fleet() -> VpicData {
        use crate::tables::{
            EngineModel, EngineModelPattern, VSpecPattern, VSpecSchema, VSpecSchemaModel,
            VSpecSchemaPattern, VSpecSchemaYear, VinSchema,
        };
        let mut data = fleet();
        data.wmi_vinschema = vec![
            link(1, 10, 900, 2001, NULL_I32),
            link(2, 10, 901, 1981, 1992),
            link(3, 10, 902, 1993, 1995),
            link(5, 10, 905, 1981, 1992),
            link(4, 11, 903, 1990, 1999),
            link(6, 11, 904, 1995, 1999),
        ];
        data.vinschema = [900, 901, 902, 903, 904, 905]
            .into_iter()
            .map(|id| VinSchema {
                id,
                tobeqced: id == 905,
            })
            .collect();
        // (schema, element, keys, attribute)
        let rows: [(i32, i32, &str, &str); 11] = [
            // A model and an engine model that states body 9.
            (900, 28, "Z", "102"),
            (900, 18, "Z", "V8X"),
            // Model 100 and body 2 overlap at "A"; body 3 needs "C" there.
            // Body 13's class never closes, so it might match any VIN.
            (901, 28, "A****", "100"),
            (901, 5, "[AB]", "2"),
            (901, 5, "C", "3"),
            (901, 5, "[AB", "13"),
            // A reversed range: model 103's keys can't be read.
            (902, 28, "[C-A]", "103"),
            (902, 5, "*", "5"),
            // Model 101 has no body in 903, but body 7 in 904 from 1995.
            (903, 28, "*B", "101"),
            (904, 5, "*", "7"),
            (905, 28, "A", "104"),
        ];
        data.pattern = rows
            .iter()
            .enumerate()
            .map(|(i, &(vinschemaid, elementid, keys, attr))| {
                let keys = intern(&mut data, keys);
                let attributeid = intern(&mut data, attr);
                Pattern {
                    id: i as i32 + 1,
                    vinschemaid,
                    keys,
                    keys_regex: keys,
                    elementid,
                    attributeid,
                    createdon_key: 0,
                    specificity: 0,
                    has_bracket: rows[i].2.contains('['),
                }
            })
            .collect();
        data.pattern.sort_by_key(|p| (p.vinschemaid, p.id));
        let name = intern(&mut data, "V8X");
        data.enginemodel = vec![EngineModel { id: 50, name }];
        let nine = intern(&mut data, "9");
        data.enginemodelpattern = vec![EngineModelPattern {
            id: 1,
            enginemodelid: 50,
            elementid: 5,
            attributeid: nine,
            createdon_key: 0,
        }];
        // Spec 70 gives model 101 body 11 in 1996 and 2005, spec 71 gives
        // model 100 body 12 in every year, and spec 72 is one decoding skips.
        data.vspecschema = [70, 71, 72]
            .into_iter()
            .map(|id| VSpecSchema {
                id,
                makeid: 460,
                vehicletypeid: 3,
                tobeqced: id == 72,
            })
            .collect();
        data.vspecschemapattern = [70, 71, 72]
            .into_iter()
            .map(|id| VSpecSchemaPattern {
                id: id + 100,
                schemaid: id,
            })
            .collect();
        let mut spec_body = |id: i32, body: &str| VSpecPattern {
            id,
            vspecschemapatternid: id + 100,
            iskey: false,
            elementid: 5,
            attributeid: intern(&mut data, body),
            changedon_key: 0,
        };
        let spec_patterns = vec![
            spec_body(70, "11"),
            spec_body(71, "12"),
            spec_body(72, "14"),
        ];
        data.vspecpattern = spec_patterns;
        data.vspecschemamodel = vec![
            VSpecSchemaModel {
                schemaid: 70,
                modelid: 101,
            },
            VSpecSchemaModel {
                schemaid: 71,
                modelid: 100,
            },
            VSpecSchemaModel {
                schemaid: 72,
                modelid: 100,
            },
        ];
        data.vspecschemayear = vec![
            VSpecSchemaYear {
                schemaid: 70,
                year: 1996,
            },
            VSpecSchemaYear {
                schemaid: 70,
                year: 2005,
            },
        ];
        data
    }

    #[test]
    fn model_bodies_join_each_model_to_the_bodies_one_vin_can_meet() {
        let db = load(bodies_fleet());
        let row = |model_id, body_id, years| ModelBody {
            model_id,
            body_id,
            years,
        };
        assert_eq!(
            db.model_bodies(),
            [
                // Body 3 can't share a VIN with model 100. Body 13's keys
                // can't be read, so model 100 is unknown too. Body 12 is spec
                // 71's, in model 100's years; spec 72 is skipped.
                row(100, None, (1981, Some(1992))),
                row(100, Some(2), (1981, Some(1992))),
                row(100, Some(12), (1981, Some(1992))),
                row(100, Some(13), (1981, Some(1992))),
                // Before 1995 no body pattern is in force beside model 101.
                // Spec 70's 2005 is outside the model's years.
                row(101, None, (1990, Some(1994))),
                row(101, Some(7), (1995, Some(1999))),
                row(101, Some(11), (1996, Some(1996))),
                // An engine model's body gives no body pattern, so `None` too.
                row(102, None, (2001, None)),
                row(102, Some(9), (2001, None)),
                // Keys this reader can't read meet every body and read as unknown.
                row(103, None, (1993, Some(1995))),
                row(103, Some(5), (1993, Some(1995))),
            ]
        );
    }

    #[test]
    fn model_bodies_merge_the_spans_of_several_wmis() {
        let mut data = bodies_fleet();
        // ABD files schema 901 too, from 1993 to 1999: model 100 and body 2 then
        // run on from ABC's 1981-1992, and body 7 from ABD's schema 904 joins
        // model 100 from 1995.
        data.wmi_vinschema.push(link(7, 11, 901, 1993, 1999));
        data.wmi_vinschema.sort_by_key(|l| (l.wmiid, l.id));
        let db = load(data);
        let model_100: Vec<(Option<i32>, YearSpan)> = db
            .model_bodies()
            .iter()
            .filter(|r| r.model_id == 100)
            .map(|r| (r.body_id, r.years))
            .collect();
        assert_eq!(
            model_100,
            [
                (None, (1981, Some(1999))),
                (Some(2), (1981, Some(1999))),
                (Some(7), (1995, Some(1999))),
                (Some(12), (1981, Some(1999))),
                (Some(13), (1981, Some(1999))),
            ]
        );
    }

    /// The fleet with patterns for [`Db::model_trims`], on the links of
    /// [`bodies_fleet`]: ABC files 900 from 2001, 901 and 905 (which decoding
    /// skips) for 1981-1992 and 902 for 1993-1995; ABD files 903 for
    /// 1990-1999 and 904 for 1995-1999.
    fn trims_fleet() -> VpicData {
        use crate::tables::{
            EngineModel, EngineModelPattern, VSpecPattern, VSpecSchema, VSpecSchemaModel,
            VSpecSchemaPattern, VSpecSchemaYear,
        };
        let mut data = bodies_fleet();
        // (schema, element, keys, attribute)
        let rows: [(i32, i32, &str, &str); 16] = [
            // Model 102's trim comes from the engine model its VINs name.
            (900, 28, "Z", "102"),
            (900, 18, "Z", "V8X"),
            // Model 100 meets every trim but `Sport`, which needs "C" where
            // it has "A". `[AB` never closes, so it might match any VIN.
            (901, 28, "A****", "100"),
            (901, 38, "[AB]", " V "),
            (901, 38, "A", "V"),
            (901, 38, "*", "V-Series"),
            (901, 38, "C", "Sport"),
            (901, 38, "[AB", "Unclosed"),
            (901, 38, "*", "Not Applicable"),
            (901, 38, "*", "  "),
            // A reversed range: model 103's keys can't be read.
            (902, 28, "[C-A]", "103"),
            (902, 38, "*", "Base"),
            // Model 101 and model 106 share schema 903, and `Only106` needs
            // "C" where model 101 has "B". `GT`, in schema 904 from 1995,
            // meets both.
            (903, 28, "*B", "101"),
            (903, 28, "CC", "106"),
            (903, 38, "CC", "Only106"),
            (904, 38, "*", "GT"),
        ];
        let mut pattern: Vec<Pattern> = rows
            .iter()
            .enumerate()
            .map(|(i, &(vinschemaid, elementid, keys, attr))| {
                let keys = intern(&mut data, keys);
                let attributeid = intern(&mut data, attr);
                Pattern {
                    id: i as i32 + 1,
                    vinschemaid,
                    keys,
                    keys_regex: keys,
                    elementid,
                    attributeid,
                    createdon_key: 0,
                    specificity: 0,
                    has_bracket: rows[i].2.contains('['),
                }
            })
            .collect();
        // Schema 905 is skipped, so neither its model nor its trim is listed.
        for (id, element, attr) in [(101, 28, "104"), (102, 38, "Skipped")] {
            let keys = intern(&mut data, "A");
            let attributeid = intern(&mut data, attr);
            pattern.push(Pattern {
                id,
                vinschemaid: 905,
                keys,
                keys_regex: keys,
                elementid: element,
                attributeid,
                createdon_key: 0,
                specificity: 0,
                has_bracket: false,
            });
        }
        pattern.sort_by_key(|p| (p.vinschemaid, p.id));
        data.pattern = pattern;
        let name = intern(&mut data, "V8X");
        data.enginemodel = vec![EngineModel { id: 50, name }];
        let engine_trim = intern(&mut data, "XLE/XLE Premium");
        data.enginemodelpattern = vec![EngineModelPattern {
            id: 1,
            enginemodelid: 50,
            elementid: 38,
            attributeid: engine_trim,
            createdon_key: 0,
        }];
        // Spec 70 gives model 101 `Touring` in 1996, spec 71 `Limited` in
        // 2005, outside the model's years, and spec 72, which decoding skips,
        // gives model 100 `Skipped Spec`.
        data.vspecschema = [70, 71, 72]
            .into_iter()
            .map(|id| VSpecSchema {
                id,
                makeid: 460,
                vehicletypeid: 3,
                tobeqced: id == 72,
            })
            .collect();
        data.vspecschemapattern = [70, 71, 72]
            .into_iter()
            .map(|id| VSpecSchemaPattern {
                id: id + 100,
                schemaid: id,
            })
            .collect();
        let mut spec_trim = |id: i32, trim: &str| VSpecPattern {
            id,
            vspecschemapatternid: id + 100,
            iskey: false,
            elementid: 38,
            attributeid: intern(&mut data, trim),
            changedon_key: 0,
        };
        let spec_patterns = vec![
            spec_trim(70, "Touring"),
            spec_trim(71, "Limited"),
            spec_trim(72, "Skipped Spec"),
        ];
        data.vspecpattern = spec_patterns;
        data.vspecschemamodel = [(70, 101), (71, 101), (72, 100)]
            .into_iter()
            .map(|(schemaid, modelid)| VSpecSchemaModel { schemaid, modelid })
            .collect();
        data.vspecschemayear = vec![
            VSpecSchemaYear {
                schemaid: 70,
                year: 1996,
            },
            VSpecSchemaYear {
                schemaid: 71,
                year: 2005,
            },
        ];
        data
    }

    #[test]
    fn model_trims_join_each_model_to_the_trims_one_vin_can_meet() {
        let db = load(trims_fleet());
        let listed: Vec<(i32, Vec<&str>)> = db
            .model_trims()
            .iter()
            .map(|r| (r.model_id, r.trims.iter().map(|t| &**t).collect()))
            .collect();
        assert_eq!(
            listed,
            [
                // ` V ` and `V` are one trim; `Sport` can't share a VIN with
                // the model, and the blank and `Not Applicable` name no trim.
                (100, vec!["Unclosed", "V", "V-Series"]),
                // `GT` from the schema beside 903; `Touring` from spec 70.
                (101, vec!["GT", "Touring"]),
                (102, vec!["XLE/XLE Premium"]),
                // Keys this reader can't read meet every trim.
                (103, vec!["Base"]),
                // `Only106` is the one trim of 903 that model 101 can't meet.
                (106, vec!["GT", "Only106"]),
            ]
        );
    }

    #[test]
    fn model_trims_read_a_trim_past_its_spaces() {
        assert_eq!(trim_text("  XLE/XLE Premium "), Some("XLE/XLE Premium"));
        assert_eq!(trim_text("V Series"), Some("V Series"));
        assert_eq!(trim_text(" \t"), None);
        assert_eq!(trim_text("not applicable"), None);
    }

    #[test]
    fn year_segments_cut_at_every_edge_and_keep_open_ends() {
        let links = [
            (1, 1981, Some(1992)),
            (2, 1990, None),
            (3, 2001, Some(2000)),
        ];
        assert_eq!(
            year_segments(&links),
            [
                (1981, Some(1989)),
                (1990, Some(1992)),
                (1993, Some(2000)),
                (2001, None)
            ]
        );
        assert_eq!(year_segments(&[]), []);
    }
}
