//! Write path, Task 9 (R14, C1–C22, I11, I20, I29, I34, I40, I41): the prepared merge's memory,
//! its stops and its limits, and an analyzed row's fallible, interruptible expansion.
//!
//! Its own binary, for a counting `#[global_allocator]` that charges each allocation to the site
//! the engine names (`oracle::Site`, C22) and can refuse past a ceiling (C4, I11). Run as
//! `cargo test --test merge_memory --features oracle,fail_reservation,negative_control -- --test-threads=1`
//! (`required-features` in Cargo.toml); every test also takes one lock, so a parallel run is
//! still serial.
//!
//! The inputs of the W0 cases are built exactly as `freeze_w0.rs` built them (its `cases()` and
//! helpers, copied below), so `unprepared_merge_is_w0` compares against `tests/data/w0_merge.json`.

use std::alloc::{GlobalAlloc, Layout, System};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex, MutexGuard};

use bitbm25::oracle;
use bitbm25::{Analyzer, BuildOptions, Builder, ColumnKind, ColumnSpec, FieldSpec, Merge, Part, RangeFlags, RangeValue, Schema, SchemaId, Segment, SegmentInfo, Sized, TextValue, Value, MERGE_FIXED};
use serde_json::{json, Value as Json};

#[path = "merge_memory/build.rs"]
mod build;
#[path = "merge_memory/run.rs"]
mod run;

// ---- the allocator ----

/// Each block carries a header before it: its size and the site it is charged to.
const HDR: usize = 16;
const SITES: usize = 256;

static NOW: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
/// The live bytes, and their peak, with what an allocator adds to each block (`oracle::taken`).
static REAL: AtomicI64 = AtomicI64::new(0);
static REAL_PEAK: AtomicI64 = AtomicI64::new(0);
static SITE_LIVE: [AtomicI64; SITES] = [const { AtomicI64::new(0) }; SITES];
static SITE_PEAK: [AtomicI64; SITES] = [const { AtomicI64::new(0) }; SITES];
/// Refuse an allocation that would take the live bytes past this (0: never).
static CEILING: AtomicUsize = AtomicUsize::new(0);
/// While set, a realloc that grows a block past 64 KiB is counted (`no_large_growth`).
static WATCH: AtomicBool = AtomicBool::new(false);
static GROWS: AtomicUsize = AtomicUsize::new(0);
static LARGEST_GROW: AtomicUsize = AtomicUsize::new(0);

struct Tagged;

/// F12: refuse the `REFUSE_NTH`th allocation of at least `REFUSE_MIN` bytes at site
/// `REFUSE_SITE` (0: none); `REFUSED` records that one was refused.
static REFUSE_SITE: AtomicUsize = AtomicUsize::new(0);
static REFUSE_MIN: AtomicUsize = AtomicUsize::new(0);
static REFUSE_NTH: AtomicUsize = AtomicUsize::new(0);
static REFUSE_SEEN: AtomicUsize = AtomicUsize::new(0);
static REFUSED: AtomicBool = AtomicBool::new(false);

fn refuse_here(site: u8, size: usize) -> bool {
    let want = REFUSE_SITE.load(Relaxed);
    if want == 0 || site as usize != want || size < REFUSE_MIN.load(Relaxed) {
        return false;
    }
    let n = REFUSE_SEEN.fetch_add(1, Relaxed) + 1;
    if n == REFUSE_NTH.load(Relaxed) {
        REFUSED.store(true, Relaxed);
        return true;
    }
    false
}

fn charge(site: u8, n: i64) {
    if site == oracle::IGNORED {
        return;
    }
    let now = if n >= 0 { NOW.fetch_add(n as usize, Relaxed) + n as usize } else { NOW.fetch_sub((-n) as usize, Relaxed) - (-n) as usize };
    PEAK.fetch_max(now, Relaxed);
    let real = oracle::taken(n.unsigned_abs() as usize) as i64 * n.signum();
    REAL_PEAK.fetch_max(REAL.fetch_add(real, Relaxed) + real, Relaxed);
    let s = SITE_LIVE[site as usize].fetch_add(n, Relaxed) + n;
    SITE_PEAK[site as usize].fetch_max(s, Relaxed);
}

unsafe impl GlobalAlloc for Tagged {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let a = l.align().max(HDR);
        let site = oracle::current_site();
        let ceiling = CEILING.load(Relaxed);
        if ceiling != 0 && site != oracle::IGNORED && NOW.load(Relaxed) + l.size() > ceiling {
            return std::ptr::null_mut();
        }
        if refuse_here(site, l.size()) {
            return std::ptr::null_mut();
        }
        let p = unsafe { System.alloc(Layout::from_size_align_unchecked(l.size() + a, a)) };
        if p.is_null() {
            return p;
        }
        let user = unsafe { p.add(a) };
        unsafe { (user.sub(HDR) as *mut [u64; 2]).write([l.size() as u64, site as u64]) };
        charge(site, l.size() as i64);
        user
    }

    unsafe fn dealloc(&self, user: *mut u8, l: Layout) {
        let a = l.align().max(HDR);
        let [size, site] = unsafe { (user.sub(HDR) as *const [u64; 2]).read() };
        charge(site as u8, -(size as i64));
        unsafe { System.dealloc(user.sub(a), Layout::from_size_align_unchecked(l.size() + a, a)) };
    }

    unsafe fn realloc(&self, user: *mut u8, l: Layout, new: usize) -> *mut u8 {
        if WATCH.load(Relaxed) && new > l.size() && new > 64 << 10 && oracle::current_site() != oracle::IGNORED {
            GROWS.fetch_add(1, Relaxed);
            LARGEST_GROW.fetch_max(new, Relaxed);
        }
        // the new block before the old is freed, as the system allocator may need
        let n = unsafe { self.alloc(Layout::from_size_align_unchecked(new, l.align())) };
        if !n.is_null() {
            unsafe { std::ptr::copy_nonoverlapping(user, n, l.size().min(new)) };
            unsafe { self.dealloc(user, l) };
        }
        n
    }
}

#[global_allocator]
static A: Tagged = Tagged;

/// Every test runs alone: the allocator's figures and the oracle's switches are global.
fn serial() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    let g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    bitbm25::negative::clear();
    oracle::fail_spawn(None);
    oracle::panic_in_append(None);
    oracle::panic_in_placement(None);
    oracle::set_quota_mutant(false);
    oracle::set_overrun_batch(None);
    oracle::clear_holds();
    oracle::fail_reservation(None).unwrap();
    CEILING.store(0, Relaxed);
    g
}

/// What `f` allocated at its peak above the live bytes when it started, in all and by site.
struct Peaks {
    total: usize,
    sites: [i64; SITES],
}

/// The allocator's figures from now: the base the peaks of `peaks` are measured from.
struct Base {
    now: usize,
    real: i64,
    sites: [i64; SITES],
}

fn base() -> Base {
    let now = NOW.load(Relaxed);
    PEAK.store(now, Relaxed);
    let real = REAL.load(Relaxed);
    REAL_PEAK.store(real, Relaxed);
    let sites = std::array::from_fn(|s| {
        let v = SITE_LIVE[s].load(Relaxed);
        SITE_PEAK[s].store(v, Relaxed);
        v
    });
    Base { now, real, sites }
}

/// The peak since `base`, above `b`, with what an allocator adds.
fn real_peak(b: &Base) -> usize {
    (REAL_PEAK.load(Relaxed) - b.real) as usize
}

/// The peaks since `restart` (or `base`), above `b`.
fn peaks(b: &Base) -> Peaks {
    Peaks { total: PEAK.load(Relaxed).saturating_sub(b.now), sites: std::array::from_fn(|s| SITE_PEAK[s].load(Relaxed) - b.sites[s]) }
}

/// Starts the peaks again from the live figures now, keeping `b`'s base.
fn restart() {
    PEAK.store(NOW.load(Relaxed), Relaxed);
    for s in 0..SITES {
        SITE_PEAK[s].store(SITE_LIVE[s].load(Relaxed), Relaxed);
    }
}

fn scratch(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("bitbm25-mm-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn empty(d: &Path) -> bool {
    std::fs::read_dir(d).unwrap().next().is_none()
}

fn refusal(e: &io::Error) -> Option<&'static str> {
    match bitbm25::diagnostic(e) {
        Some(bitbm25::Diagnostic::Refused { id, .. }) => Some(*id),
        _ => None,
    }
}

// ---- freeze_w0.rs's inputs (copied; see its header) ----

// ---- inputs ----

/// splitmix64: the inputs' only randomness.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
}

/// A row's text: 4 to 40 words `<prefix><n>`, n the smaller of two uniform draws below `vocab`.
fn text(rng: &mut Rng, vocab: u64, prefix: &str) -> String {
    let n = 4 + rng.next() % 37;
    (0..n)
        .map(|_| {
            let (a, b) = (rng.next() % vocab, rng.next() % vocab);
            format!("{prefix}{}", a.min(b))
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// A whitespace field with positions, default k1 and b, `Collapse`.
fn field() -> FieldSpec {
    let mut f = FieldSpec::new(Analyzer::whitespace());
    f.positions = true;
    f
}

/// `fields` such fields and `columns`, identity (base, paths), ordered by field 0 if there is one.
fn schema(base: u64, paths: u32, fields: usize, columns: Vec<ColumnSpec>) -> Schema {
    let mut s = Schema::new(SchemaId { base, paths }, (0..fields).map(|_| field()).collect(), columns);
    s.order_field = (fields > 0).then_some(0);
    s
}

/// The columns `kinds` names: Int (`i`) or Keyword (`k`), none an array.
fn columns(kinds: impl Iterator<Item = char>) -> Vec<ColumnSpec> {
    kinds.map(|k| ColumnSpec::new(if k == 'i' { ColumnKind::Int } else { ColumnKind::Keyword }, false)).collect()
}

/// One input: what it was built from, for the JSON.
#[allow(dead_code)]
struct Input {
    part: Part,
    about: Json,
}

/// A segment of rows `ids`, built under `s` (None: today's one field, `BuildOptions` alone);
/// `row(id, rng)` gives each row's texts and values.
fn input(s: Option<&Schema>, ids: std::ops::Range<u64>, seed: u64, mut row: impl FnMut(u64, &mut Rng) -> (Vec<Option<String>>, Vec<Value<'static>>)) -> Input {
    let mut o = BuildOptions::default();
    o.analyzer = Analyzer::whitespace();
    o.positions = true;
    o.schema = s.cloned();
    let mut b = Builder::new(o).unwrap();
    let mut rng = Rng(seed);
    for id in ids.clone() {
        let (texts, values) = row(id, &mut rng);
        let texts: Vec<Option<TextValue>> = texts.iter().map(|t| t.as_deref().map(TextValue::One)).collect();
        b.add_row(id, &texts, &values).unwrap();
    }
    // (as a host maps it: a debug build has read all of what `finish` returns, and so has filled the
    // caches that a merge would otherwise fill)
    let mut bytes = Vec::new();
    b.write_to(&mut bytes).unwrap();
    let seg = Segment::from_bytes(Arc::new(bytes)).unwrap();
    let about = json!({
        "ids": [ids.start, ids.end],
        "seed": seed,
        "schema": s.map(|s| json!({"base": s.id.base, "paths": s.id.paths, "fields": s.fields.len(), "columns": s.columns.len()})),
        "info": info_json(&seg.info()),
    });
    Input { part: Part::new(seg, None), about }
}

/// One frozen case: its inputs and the schema the merge runs under (None: `Merge::new`).
#[allow(dead_code)]
struct Case {
    name: &'static str,
    what: &'static str,
    inputs: Vec<Input>,
    schema: Option<Arc<Schema>>,
}

fn cases() -> Vec<Case> {
    let mut all = Vec::new();

    // two one-field inputs, no schema (Merge::new), overlapping vocabularies
    all.push(Case {
        name: "two_one_field",
        what: "two one-field inputs (BuildOptions, no schema) of 6,000 rows each, merged with Merge::new",
        inputs: vec![
            input(None, 0..6_000, 1, |_, r| (vec![Some(text(r, 20_000, "w"))], vec![])),
            input(None, 6_000..12_000, 2, |_, r| (vec![Some(text(r, 20_000, "w"))], vec![])),
        ],
        schema: None,
    });

    // a one-field input and a three-field input under a four-field schema: the one-field input's
    // lexicon keys get field 0's prefix (promoted); field 3 is NULL everywhere
    let (s1, s3, s4) = (schema(2002, 0, 1, vec![]), schema(2002, 2, 3, vec![]), schema(2002, 3, 4, vec![]));
    all.push(Case {
        name: "promoted_keys",
        what: "a one-field input (schema 2002/0) and a three-field input (schema 2002/2) of 3,000 rows each, merged under a four-field schema (2002/3): keys promoted",
        inputs: vec![
            input(Some(&s1), 0..3_000, 3, |_, r| (vec![Some(text(r, 8_000, "w"))], vec![])),
            input(Some(&s3), 3_000..6_000, 4, |id, r| {
                let f2 = (id % 3 != 0).then(|| text(r, 2_000, "b"));
                (vec![Some(text(r, 8_000, "w")), Some(text(r, 4_000, "a")), f2], vec![])
            }),
        ],
        schema: Some(Arc::new(s4)),
    });

    // two one-field inputs merged under a schema of 1,000 more fields (all NULL)
    let (narrow, wide) = (schema(2003, 0, 1, vec![]), schema(2003, 1_000, 1_001, vec![]));
    all.push(Case {
        name: "extra_fields_1000",
        what: "two one-field inputs (schema 2003/0) of 2,000 rows each, merged under a schema of 1,001 fields (2003/1000): 1,000 extra fields",
        inputs: vec![
            input(Some(&narrow), 0..2_000, 5, |_, r| (vec![Some(text(r, 6_000, "w"))], vec![])),
            input(Some(&narrow), 2_000..4_000, 6, |_, r| (vec![Some(text(r, 6_000, "w"))], vec![])),
        ],
        schema: Some(Arc::new(wide)),
    });

    // two inputs of one field and two columns merged under a schema of 2,000 columns (1,998 NULL)
    let (narrow, wide) = (schema(2004, 0, 1, columns("ik".chars())), schema(2004, 1, 1, columns("ik".chars().chain(std::iter::repeat_n('k', 1_998)))));
    let row = |id: u64, r: &mut Rng| (vec![Some(text(r, 6_000, "w"))], vec![Value::Int(id as i64 * 7 - 5_000), Value::Keyword(format!("k{}", id % 97).into_bytes().into())]);
    all.push(Case {
        name: "columns_2000_extra",
        what: "two inputs of one field and columns (int, keyword) (schema 2004/0), 2,000 rows each, merged under a schema of one field and 2,000 columns (2004/1): 1,998 extra keyword columns",
        inputs: vec![input(Some(&narrow), 0..2_000, 7, row), input(Some(&narrow), 2_000..4_000, 8, row)],
        schema: Some(Arc::new(wide)),
    });

    // two inputs that hold 2,000 columns (int and keyword alternating), each row 50 of them
    let s = schema(2005, 0, 1, columns("ik".chars().cycle().take(2_000)));
    let row = |id: u64, r: &mut Rng| {
        let values = (0..2_000u64)
            .map(|c| match ((id + c) % 40 == 0, c % 2) {
                (false, _) => Value::Null,
                (true, 0) => Value::Int((id * 31 + c) as i64),
                (true, _) => Value::Keyword(format!("v{}", (id + c) % 13).into_bytes().into()),
            })
            .collect();
        (vec![Some(text(r, 4_000, "w"))], values)
    };
    all.push(Case {
        name: "columns_2000_inputs",
        what: "two inputs of one field and 2,000 columns (int and keyword alternating; row i holds column c iff (i + c) % 40 = 0) (schema 2005/0), 500 rows each, merged under that schema",
        inputs: vec![input(Some(&s), 0..500, 9, row), input(Some(&s), 500..1_000, 10, row)],
        schema: Some(Arc::new(s)),
    });
    all
}

// ---- measuring ----

fn info_json(i: &SegmentInfo) -> Json {
    json!({"rows": i.rows, "format_version": i.format_version, "positions": i.positions, "bytes": i.bytes, "fields": i.fields, "columns": i.columns, "schema": {"base": i.schema.base, "paths": i.schema.paths}, "order_field": i.order_field})
}

fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3, 0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut h: [u32; 8] = [0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19];
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&((data.len() as u64) * 8).to_be_bytes());
    for block in msg.chunks_exact(64) {
        let mut w = [0u32; 64];
        for (i, word) in block.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes(word.try_into().unwrap());
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let t1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            (hh, g, f, e, d, c, b, a) = (g, f, e, d.wrapping_add(t1), c, b, a, t1.wrapping_add(t2));
        }
        for (x, y) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *x = x.wrapping_add(y);
        }
    }
    let mut out = [0u8; 32];
    for (i, x) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&x.to_be_bytes());
    }
    out
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}


// ---- the merge cases ----

/// One merge: its inputs and the schema it runs under (None: `Merge::new`).
struct MCase {
    name: String,
    parts: Vec<Part>,
    schema: Option<Arc<Schema>>,
}

fn mcase(name: &str, inputs: Vec<Part>, schema: Option<Schema>) -> MCase {
    MCase { name: name.into(), parts: inputs, schema: schema.map(Arc::new) }
}

fn merge_of(c: &MCase, threads: usize) -> Merge {
    let parts = c.parts.clone();
    let m = match &c.schema {
        Some(s) => Merge::in_schema(s.clone(), parts),
        None => Merge::new(parts),
    };
    m.unwrap().threads(threads)
}

fn w0_output(c: &MCase, threads: usize) -> Vec<u8> {
    let mut v = Vec::new();
    merge_of(c, threads).write_to(&mut v).unwrap();
    v
}

/// `p` with the rows `drop(id)` says excluded.
fn excluding(p: Part, drop: impl Fn(u64) -> bool) -> Part {
    let ex = p.segment.exclude(None, drop).unwrap();
    Part::new(p.segment, Some(ex))
}

/// A whitespace field without positions.
fn plain_field() -> FieldSpec {
    FieldSpec::new(Analyzer::whitespace())
}

fn words(n: usize, f: impl Fn(usize) -> String) -> String {
    (0..n).map(f).collect::<Vec<_>>().join(" ")
}

fn w0_cases() -> Vec<MCase> {
    cases().into_iter().map(|c| MCase { name: c.name.into(), parts: c.inputs.into_iter().map(|i| i.part).collect(), schema: c.schema }).collect()
}

/// One field and two columns (int, keyword array); three fields, positions in field 2 only, two
/// columns; exclusions and extents: every site of R14's table allocates (C22's mutants).
fn all_sites() -> MCase {
    let mut s = Schema::new(SchemaId { base: 3001, paths: 0 }, vec![plain_field(), plain_field(), field()], vec![ColumnSpec::new(ColumnKind::Int, false), ColumnSpec::new(ColumnKind::Keyword, true)]);
    s.order_field = Some(0);
    let row = |id: u64, r: &mut Rng| {
        let kw: Vec<Value<'static>> = (0..(id % 5)).map(|e| Value::Keyword(format!("kw{}-{e}", id % 31).into_bytes().into())).collect();
        (vec![Some(text(r, 3_000, "a")), (id % 4 != 0).then(|| text(r, 1_000, "b")), Some(text(r, 2_000, "c"))], vec![Value::Int(id as i64), Value::Multi(kw.into())])
    };
    let a = excluding(input(Some(&s), 0..3_000, 31, row).part, |id| id % 7 == 0);
    let b = input(Some(&s), 3_000..6_000, 32, row).part;
    mcase("all_sites", vec![a, b], Some(s))
}

/// R14's engine cases and the earlier list (C10, C15), with C19–C21's witnesses.
fn r14_cases() -> Vec<MCase> {
    let mut all = Vec::new();
    let short = |_: u64, r: &mut Rng| (vec![Some(format!("r{} r{}", r.next() % 40, r.next() % 40))], vec![]);
    all.push(mcase("rows_max", vec![input(None, 0..60_000, 11, short).part, input(None, 60_000..120_000, 12, short).part], None));
    all.push(mcase("rowmap_max", vec![excluding(input(None, 0..100_000, 13, short).part, |id| id % 10 != 0), input(None, 100_000..101_000, 14, short).part], None));
    // 1,000 extra fields and 3,000 extra columns
    let (narrow, wide) = (schema(3002, 0, 1, vec![]), schema(3002, 1, 1_001, columns(std::iter::repeat_n('k', 3_000))));
    let row = |_: u64, r: &mut Rng| (vec![Some(text(r, 2_000, "w"))], vec![]);
    all.push(mcase("fields_columns_max", vec![input(Some(&narrow), 0..400, 15, row).part, input(Some(&narrow), 400..800, 16, row).part], Some(wide)));
    // dl 70,000: one row of 70,000 terms, extents past u16
    let long = |id: u64, r: &mut Rng| (vec![Some(if id == 3 { words(70_000, |k| format!("d{}", k % 3_000)) } else { text(r, 3_000, "d") })], vec![]);
    all.push(mcase("dl_70000", vec![input(None, 0..2_000, 17, long).part, input(None, 2_000..4_000, 18, long).part], None));
    all.push(mcase("tids_above_2_32", vec![input(None, (1 << 32)..(1 << 32) + 5_000, 19, row).part, input(None, (1 << 33)..(1 << 33) + 5_000, 20, row).part], None));
    // 2^20 short terms
    let many = |id: u64, _: &mut Rng| (vec![Some(words(16, |k| format!("t{}", id as usize * 16 + k)))], vec![]);
    all.push(mcase("terms_2_20", vec![input(None, 0..65_536, 21, many).part, input(None, 65_536..66_000, 22, row).part], None));
    // disjoint skewed vocabularies: the cuts come from input 0's lexicon, every term of the
    // others lands past its last cut
    let pre = ["a", "h", "p", "w"];
    let parts = (0..4u64).map(|k| input(None, k * 10_000..k * 10_000 + if k == 0 { 8_000 } else { 600 }, 23 + k, move |_, r| (vec![Some(text(r, 5_000, pre[k as usize]))], vec![])).part).collect();
    all.push(mcase("disjoint_skewed", parts, None));
    all.push(long_key_case());
    // positions in field 2 only
    let mut s = Schema::new(SchemaId { base: 3003, paths: 0 }, vec![plain_field(), plain_field(), field()], vec![]);
    s.order_field = Some(0);
    let three = |_: u64, r: &mut Rng| (vec![Some(text(r, 2_000, "x")), Some(text(r, 2_000, "y")), Some(text(r, 2_000, "z"))], vec![]);
    all.push(mcase("positions_field2", vec![input(Some(&s), 0..3_000, 27, three).part, input(Some(&s), 3_000..6_000, 28, three).part], Some(s)));
    // the queue: large batches
    let big = |_: u64, r: &mut Rng| (vec![Some(text(r, 2_000, "q"))], vec![]);
    all.push(mcase("queue_max", vec![input(None, 0..40_000, 29, big).part, input(None, 40_000..80_000, 30, big).part], None));
    all.push(wide_keyword_row());
    all.push(alternating());
    all
}

/// C19: a 64 KiB key that is no group's head (the lexicon groups 16 terms), among enough terms
/// for many batches.
fn long_key_case() -> MCase {
    let key = format!("k0050{}", "x".repeat(64 << 10));
    let row = move |id: u64, r: &mut Rng| {
        let mut t = format!("k{:04} {}", id % 100, text(r, 4_000, "m"));
        if id == 5 {
            t.push(' ');
            t.push_str(&key);
        }
        (vec![Some(t)], vec![])
    };
    mcase("long_key_max", vec![input(None, 0..3_000, 33, row.clone()).part, input(None, 3_000..6_000, 34, row).part], None)
}

/// C20: a keyword array column whose one wide row holds 2,000 entries of 200 bytes, sharing
/// long prefixes.
fn wide_keyword_row() -> MCase {
    let mut s = Schema::new(SchemaId { base: 3004, paths: 0 }, vec![plain_field()], vec![ColumnSpec::new(ColumnKind::Keyword, true)]);
    s.order_field = Some(0);
    let row = |id: u64, r: &mut Rng| {
        let n = if id == 11 { 2_000 } else { 1 + (id % 3) as usize };
        let vals: Vec<Value<'static>> = (0..n).map(|e| Value::Keyword(format!("{}{e:010}", "p".repeat(190)).into_bytes().into())).collect();
        (vec![Some(text(r, 500, "v"))], vec![Value::Multi(vals.into())])
    };
    mcase("wide_keyword_row", vec![input(Some(&s), 0..1_000, 35, row).part, input(Some(&s), 1_000..2_000, 36, row).part], Some(s))
}

/// C21: batches alternating between terms in every row and terms in one, so that workers'
/// storage and the queue see large and small batches in turn.
fn alternating() -> MCase {
    let row = |id: u64, _: &mut Rng| (vec![Some(words(48, |k| if k % 2 == 0 { format!("a{:03}h", k / 2) } else { format!("a{:03}l{id}", k / 2) }))], vec![]);
    mcase("alternating", vec![input(None, 0..4_000, 37, row).part, input(None, 4_000..8_000, 38, row).part], None)
}

/// F8 (a): a NumericAny array column whose one row holds 4,096 values of about 2 KiB each, which
/// the column keeps `PLAIN`.
fn wide_plain_numeric() -> MCase {
    let mut s = Schema::new(SchemaId { base: 3010, paths: 0 }, vec![plain_field()], vec![ColumnSpec::new(ColumnKind::NumericAny, true)]);
    s.order_field = Some(0);
    let row = |id: u64, r: &mut Rng| {
        let n = if id == 7 { 4_096 } else { 1 };
        let vals: Vec<Value<'static>> = (0..n).map(|e| Value::numeric_from_text(&format!("{}{e:06}", "7".repeat(4_000)), None).expect("a numeric")).collect();
        (vec![Some(text(r, 500, "n"))], vec![Value::Multi(vals.into())])
    };
    mcase("wide_plain_numeric", vec![input(Some(&s), 0..200, 53, row).part, input(Some(&s), 200..400, 54, row).part], Some(s))
}

/// F8 (b): a keyword column the writer keeps `DICT`: 2,000 distinct 200-byte keywords sharing
/// long prefixes, each in three rows of 6,000.
fn dict_keyword_row() -> MCase {
    let mut s = Schema::new(SchemaId { base: 3012, paths: 0 }, vec![plain_field()], vec![ColumnSpec::new(ColumnKind::Keyword, false)]);
    s.order_field = Some(0);
    let row = |id: u64, r: &mut Rng| (vec![Some(text(r, 500, "d"))], vec![Value::Keyword(format!("{}{:010}", "p".repeat(190), id % 2_000).into_bytes().into())]);
    mcase("dict_keyword_row", vec![input(Some(&s), 0..3_000, 55, row).part, input(Some(&s), 3_000..6_000, 56, row).part], Some(s))
}

/// C20's payload (F8 b): a `DICT` keyword column of 64 distinct keywords of 60,000 bytes (under
/// `BIG_ENTRY`), each in many rows: rebuilt entries near their bound.
fn dict_big_entries() -> MCase {
    let mut s = Schema::new(SchemaId { base: 3015, paths: 0 }, vec![plain_field()], vec![ColumnSpec::new(ColumnKind::Keyword, false)]);
    s.order_field = Some(0);
    let row = |id: u64, r: &mut Rng| (vec![Some(text(r, 500, "e"))], vec![Value::Keyword(format!("{:02}{}", id % 64, "q".repeat(59_998)).into_bytes().into())]);
    mcase("dict_big_entries", vec![input(Some(&s), 0..2_000, 61, row).part, input(Some(&s), 2_000..4_000, 62, row).part], Some(s))
}

/// F8 (c): a keyword column of 300,000 distinct keywords: the dictionary's index past 64 KiB.
fn dict_index() -> MCase {
    let mut s = Schema::new(SchemaId { base: 3013, paths: 0 }, vec![plain_field()], vec![ColumnSpec::new(ColumnKind::Keyword, false)]);
    s.order_field = Some(0);
    let row = |id: u64, _: &mut Rng| (vec![Some("i".into())], vec![Value::Keyword(format!("key{id:09}").into_bytes().into())]);
    mcase("dict_index", vec![input(Some(&s), 0..150_000, 57, row).part, input(Some(&s), 150_000..300_000, 58, row).part], Some(s))
}

/// F8 (d, e): 1,000 position fields whose analyzer texts are 4 KiB each (E13's shape, the
/// retained schema tables, the position-stream table and its reservations), inputs built under
/// one such field.
fn wide_analyzer_texts() -> MCase {
    let stop: Vec<String> = (0..512).map(|k| format!("w{k:04}")).collect();
    let analyzer: Analyzer = format!("whitespace stoplist={}", stop.join("%20")).parse().expect("an analyzer");
    let mk = |fields: usize, paths: u32| {
        let f = || {
            let mut f = FieldSpec::new(analyzer.clone());
            f.positions = true;
            f
        };
        let mut s = Schema::new(SchemaId { base: 3014, paths }, (0..fields).map(|_| f()).collect(), vec![]);
        s.order_field = Some(0);
        s
    };
    let (narrow, wide) = (mk(1, 0), mk(1_000, 1));
    let row = |_: u64, r: &mut Rng| (vec![Some(text(r, 2_000, "t"))], vec![]);
    mcase("wide_analyzer_texts", vec![input(Some(&narrow), 0..400, 59, row).part, input(Some(&narrow), 400..800, 60, row).part], Some(wide))
}

/// G5 (Codex I3): an integer range array column whose one row holds 100,000 ranges, which the
/// column keeps `PLAIN`: decoding that row boxes each range.
fn range_array_row() -> MCase {
    let mut s = Schema::new(SchemaId { base: 3017, paths: 0 }, vec![plain_field()], vec![ColumnSpec::new(ColumnKind::Range(Box::new(ColumnKind::Int)), true)]);
    s.order_field = Some(0);
    let row = |id: u64, r: &mut Rng| {
        let n = if id == 7 { 100_000 } else { 1 };
        let range = |e: i64| Value::Range(Box::new(RangeValue { lower: Value::Int(2 * e), upper: Value::Int(2 * e + 1), flags: RangeFlags { lower_inc: true, ..Default::default() } }));
        let vals: Vec<Value<'static>> = (0..n).map(range).collect();
        (vec![Some(text(r, 500, "g"))], vec![Value::Multi(vals.into())])
    };
    mcase("range_array_row", vec![input(Some(&s), 0..200, 65, row).part, input(Some(&s), 200..400, 66, row).part], Some(s))
}

/// G5 (Codex I4): 4,001 fields, two with positions, over a small lexicon: E12's position-stream
/// table (a slot a field) and the position reservations at their widest beside little else.
fn wide_plain_fields() -> MCase {
    let mk = |fields: usize, paths: u32| {
        let mut s = Schema::new(SchemaId { base: 3019, paths }, (0..fields).map(|f| if f < 2 { field() } else { plain_field() }).collect(), vec![]);
        s.order_field = Some(0);
        s
    };
    let (narrow, wide) = (mk(2, 0), mk(4_001, 1));
    let row = |_: u64, r: &mut Rng| (vec![Some(text(r, 50, "e")), Some(text(r, 50, "f"))], vec![]);
    mcase("wide_plain_fields", vec![input(Some(&narrow), 0..100, 69, row).part, input(Some(&narrow), 100..200, 70, row).part], Some(wide))
}

/// F8: each omission the reviews named, as its own fixture (C19–C22): a site past its charge, or
/// the uncharged peak past `MERGE_FIXED`, is a violation; the encodings the fixtures claim are
/// asserted.
#[test]
fn omissions_are_charged() {
    let _g = serial();
    let mut bad = Vec::new();
    let numeric = wide_plain_numeric();
    let dict = dict_keyword_row();
    let index = dict_index();
    let ranges = range_array_row();
    for (c, dict) in [(&numeric, false), (&dict, true), (&index, true), (&ranges, false)] {
        for p in &c.parts {
            let (tags, is_dict) = oracle::column_encoding(&p.segment, 0).unwrap();
            assert_eq!(is_dict, dict, "{}: the input's encoding {tags:?}", c.name);
            assert!(dict || tags.contains(&oracle::PLAIN_TAG), "{}: PLAIN values {tags:?}", c.name);
        }
    }
    for c in [ranges, numeric, dict, index, wide_analyzer_texts(), wide_plain_fields()] {
        for threads in [1, 4] {
            let r = run(&c, threads, |l| 2 * l, None);
            bad.extend(r.violations.into_iter().map(|v| format!("{} threads {threads}: {v}", c.name)));
        }
    }
    assert!(bad.is_empty(), "{bad:#?}");
}

/// C20's negative control (F8 b): without only the payload term, a DICT column of large entries
/// passes its charge.
#[test]
fn dict_payload_is_load_bearing() {
    let _g = serial();
    let c = dict_big_entries();
    for p in &c.parts {
        assert!(oracle::column_encoding(&p.segment, 0).unwrap().1, "the inputs keep a dictionary");
    }
    let clean = run(&c, 1, |l| 2 * l, None);
    assert!(clean.violations.is_empty(), "{:#?}", clean.violations);
    bitbm25::negative::drop("E7 payload");
    let r = run(&c, 1, |l| 2 * l, None);
    bitbm25::negative::clear();
    assert!(r.estimate < clean.estimate, "the payload term charges something here");
    assert!(r.violations.iter().any(|v| v.contains("E7 columns")), "without the payload term: {:#?}", r.violations);
}

/// F8: the sizing arithmetic is checked: a thread count near `usize::MAX` (`batch_count`'s
/// `8 * threads`, the per-thread terms) gives no estimate or a refusal, never a panic or a wrap.
#[test]
fn sizing_arithmetic_checked() {
    let _g = serial();
    let c = uniform(400, 2_000);
    let mut bad = Vec::new();
    for threads in [usize::MAX, usize::MAX / 8 + 1, 1 << 61] {
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let m = merge_of(&c, threads);
            let bound = m.prepare_bound();
            let p = m.prepare().ok().map(|p| p.estimate());
            (bound, p)
        }));
        match r {
            Ok((bound, est)) => {
                // whatever comes back must not be a wrapped small number
                if bound.is_some_and(|b| b < 1 << 40) || est.flatten().is_some_and(|e| e < 1 << 40) {
                    bad.push(format!("threads {threads}: bound {bound:?}, estimate {est:?}"));
                }
            }
            Err(p) => bad.push(format!("threads {threads}: panicked: {:?}", p.downcast_ref::<String>().cloned().or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string())))),
        }
    }
    assert!(bad.is_empty(), "{bad:#?}");
}

/// C19 (F8): each term of a batch's bound carries weight: left out alone (a negative control),
/// some batch of `all_sites` passes its bound and the merge is refused `merge-batch-bound`.
#[test]
fn batch_bound_terms_load_bearing() {
    let _g = serial();
    let c = all_sites();
    let mut bad = Vec::new();
    for term in ["C19 names", "C19 terms", "C19 postings", "C19 inline", "C19 positions", "C19 field vectors"] {
        bitbm25::negative::drop(term);
        let d = scratch("c19");
        let r = merge_of(&c, 1).scratch(&d).prepare().and_then(|p| p.assemble().map(drop));
        bitbm25::negative::clear();
        match r {
            Err(e) if refusal(&e) == Some("merge-batch-bound") => {}
            other => bad.push(format!("without {term}: {:?}", other.map_err(|e| e.to_string()))),
        }
        let _ = std::fs::remove_dir_all(&d);
    }
    assert!(bad.is_empty(), "{bad:#?}");
}

/// C21 (F8): two position fields whose batch maxima fall in different batches (field 0's long
/// positions early in its keys, field 1's late), so per-field reservations sized from one
/// batch's total would fall short of another's.
fn alternating_fields() -> MCase {
    let mut s = Schema::new(SchemaId { base: 3016, paths: 0 }, vec![field(), field()], vec![]);
    s.order_field = Some(0);
    let row = |id: u64, _: &mut Rng| {
        let a = words(40, |k| if k < 20 { format!("a{:02}", k % 4) } else { format!("b{k:02}x{id}") });
        let b = words(40, |k| if k < 20 { format!("a{k:02}x{id}") } else { format!("z{:02}", k % 4) });
        (vec![Some(a), Some(b)], vec![])
    };
    mcase("alternating_fields", vec![input(Some(&s), 0..3_000, 63, row).part, input(Some(&s), 3_000..6_000, 64, row).part], Some(s))
}

#[test]
fn alternating_field_maxima_charged() {
    let _g = serial();
    let c = alternating_fields();
    let mut bad = Vec::new();
    for threads in [1, 4] {
        let r = run(&c, threads, |l| 2 * l, None);
        bad.extend(r.violations.into_iter().map(|v| format!("threads {threads}: {v}")));
    }
    assert!(bad.is_empty(), "{bad:#?}");
}

// ---- running one ----

/// One prepared merge, measured: what it broke of R14's rules (empty: none), by site.
struct Run {
    violations: Vec<String>,
    estimate: u64,
    bound: u64,
    charges: Vec<(u8, &'static str, u64)>,
    /// Each site's peak during assembly (from before `prepare`).
    sites: [i64; SITES],
    grows: usize,
    largest_grow: usize,
}

/// Prepares and assembles `c` on `threads` threads with a queue of `queue(largest bound)`, and
/// checks R14 per site (C22): each charge's site peaks within its charge, what no charge names
/// within `MERGE_FIXED`, the whole peak within `estimate() + MERGE_FIXED`, the prepare peak
/// within `prepare_bound() + MERGE_FIXED`; the queue within its quota and the largest bound;
/// every batch within its bound; the bytes W0's when `w0` is given.
fn run(c: &MCase, threads: usize, queue: impl Fn(u64) -> u64, w0: Option<&[u8]>) -> Run {
    let d = scratch("run");
    let what = format!("{} threads {threads}", c.name);
    let mut v = Vec::new();
    oracle::take_batches();
    oracle::QUEUED_PEAK.store(0, Relaxed);
    let b = base();
    let m = merge_of(c, threads).scratch(&d);
    let bound = m.prepare_bound().unwrap();
    let p = m.prepare().unwrap();
    let prep = peaks(&b);
    let sizing = prep.sites[13] + prep.sites[8];
    if prep.total as u64 > bound + MERGE_FIXED || sizing > bound as i64 {
        let by: Vec<(usize, i64)> = (0..SITES).filter(|&k| prep.sites[k] != 0).map(|k| (k, prep.sites[k])).collect();
        v.push(format!("{what}: prepare peak {} (sizing sites {sizing}; by site {by:?}) past prepare_bound {bound} + MERGE_FIXED", prep.total));
    }
    if prep.sites[0] > MERGE_FIXED as i64 {
        v.push(format!("{what}: prepare's uncharged peak {} past MERGE_FIXED", prep.sites[0]));
    }
    let largest = p.batch_bounds().iter().copied().max().unwrap_or(0);
    let quota = queue(largest);
    // the quota first: E11 holds it, so the estimate is read of the merge that runs (G5)
    let p = p.queue_bytes(quota);
    let charges = oracle::estimate_charges(&p);
    let estimate = p.estimate().unwrap();
    restart();
    GROWS.store(0, Relaxed);
    LARGEST_GROW.store(0, Relaxed);
    WATCH.store(true, Relaxed);
    let a = p.assemble();
    WATCH.store(false, Relaxed);
    let asm = peaks(&b);
    let a = a.unwrap_or_else(|e| panic!("{what}: assemble: {e}"));
    if asm.total as u64 > estimate + MERGE_FIXED {
        v.push(format!("{what}: assembly peak {} past estimate {estimate} + MERGE_FIXED", asm.total));
    }
    for &(site, name, charge) in &charges {
        if asm.sites[site as usize] > charge as i64 {
            v.push(format!("{what}: site {name} peaked at {} past its charge {charge}", asm.sites[site as usize]));
        }
    }
    let uncharged = asm.sites[0] + asm.sites[13].max(0);
    if uncharged > MERGE_FIXED as i64 {
        v.push(format!("{what}: assembly's uncharged peak {uncharged} past MERGE_FIXED"));
    }
    let queued = oracle::QUEUED_PEAK.load(Relaxed);
    if threads > 1 && queued > quota + largest {
        v.push(format!("{what}: queue peaked at {queued} past its quota {quota} + the largest bound {largest}"));
    }
    for (first, bytes, bound) in oracle::take_batches() {
        if bytes > bound {
            v.push(format!("{what}: the batch from {:?} encoded {bytes} bytes past its bound {bound}", String::from_utf8_lossy(&first[..first.len().min(16)])));
        }
    }
    let mut out = Vec::new();
    a.copy_to(&mut out, &|| false).unwrap();
    assert_eq!(out.len() as u64, a.len(), "{what}");
    if let Some(w0) = w0 {
        if out != w0 {
            v.push(format!("{what}: assembled bytes ({}) differ from W0's write_to ({})", out.len(), w0.len()));
        }
    }
    drop(a);
    assert!(empty(&d), "{what}: assembly's files removed with it");
    let _ = std::fs::remove_dir_all(&d);
    Run { violations: v, estimate, bound, charges, sites: asm.sites, grows: GROWS.load(Relaxed), largest_grow: LARGEST_GROW.load(Relaxed) }
}

/// G5 (Codex I4): `run` checks a merge against the estimate of the merge it runs, its quota set
/// before the estimate and its charges are read (E11 holds the quota).
#[test]
fn run_checks_its_own_estimate() {
    let _g = serial();
    let c = uniform(400, 2_000);
    let r = run(&c, 4, |l| 2 * l, None);
    let d = scratch("own");
    let p = merge_of(&c, 4).scratch(&d).prepare().unwrap();
    let largest = p.batch_bounds().iter().copied().max().unwrap_or(0);
    let p = p.queue_bytes(2 * largest);
    assert!(2 * largest < 16 << 20, "a quota other than the default: {}", 2 * largest);
    assert_eq!(r.estimate, p.estimate().unwrap(), "run's estimate is that of the merge it runs");
    assert_eq!(r.charges, oracle::estimate_charges(&p), "run's charges are those of the merge it runs");
    drop(p);
    let _ = std::fs::remove_dir_all(&d);
}

/// Every case at threads 1 and 4, once for the binary (`estimate_covers_each_class` and
/// `no_large_growth` read it).
fn sweep() -> &'static Vec<(String, Run)> {
    static SWEEP: std::sync::OnceLock<Vec<(String, Run)>> = std::sync::OnceLock::new();
    SWEEP.get_or_init(|| {
        let mut out = Vec::new();
        for c in w0_cases().into_iter().chain(r14_cases()).chain([all_sites()]) {
            for threads in [1, 4] {
                let w0 = w0_output(&c, threads);
                out.push((format!("{} threads {threads}", c.name), run(&c, threads, |l| (16u64 << 20).max(l), Some(&w0))));
            }
        }
        out
    })
}

#[test]
fn estimate_covers_each_class() {
    let _g = serial();
    let all = sweep();
    let bad: Vec<&String> = all.iter().flat_map(|(_, r)| &r.violations).collect();
    assert!(bad.is_empty(), "{bad:#?}");
    // every charge is exercised: some case allocates at its site
    for (site, name) in oracle::charge_sites().into_iter().filter(|&(s, _)| s != 13) {
        assert!(all.iter().any(|(_, r)| r.sites[site as usize] > 0), "no case allocates at {name}");
    }
}

/// The estimate counts the block headers of every array column once, and only where a live row needs
/// them: what eight more columns add to E7 grows with the rows by those headers alone.
#[test]
fn array_headers_are_counted_once() {
    let _g = serial();
    let e7 = |columns: usize, rows: u64, null: bool| {
        let mut s = Schema::new(SchemaId { base: 3040, paths: 0 }, vec![plain_field()], vec![ColumnSpec::new(ColumnKind::Int, true); columns]);
        s.order_field = Some(0);
        let value = |id: u64| if null { Value::Null } else { Value::Multi(vec![Value::Int(id as i64 % 50)].into()) };
        let part = input(Some(&s), 0..rows, 44, |id, _| (vec![Some("a".into())], vec![value(id); columns])).part;
        let d = scratch("heads");
        let p = merge_of(&mcase("heads", vec![part], Some(s)), 1).scratch(&d).prepare().unwrap();
        let e7 = oracle::estimate_charges(&p).into_iter().find(|c| c.1 == "E7 columns").unwrap().2;
        drop(p);
        let _ = std::fs::remove_dir_all(&d);
        e7
    };
    let grown = |null: bool| (e7(9, 6_400, null) - e7(1, 6_400, null)) - (e7(9, 640, null) - e7(1, 640, null));
    // a header of 32 bytes for 64 entries: 100 blocks of elements and 101 of row starts, against 10 and 11
    assert_eq!(grown(false), 8 * 32 * (201 - 21));
    assert_eq!(grown(true), 0, "no live row reads a header");
}

#[test]
fn no_large_growth() {
    let _g = serial();
    let grown: Vec<String> = sweep().iter().filter(|(_, r)| r.grows > 0).map(|(n, r)| format!("{n}: {} reallocs, the largest to {} bytes", r.grows, r.largest_grow)).collect();
    assert!(grown.is_empty(), "{grown:#?}");
}

/// C22 (F9): each charge carries its own weight. Left out of the production estimate
/// (`bitbm25::negative`, the feature `negative_control`), `estimate()` itself is that much lower
/// (`prepare_bound()` is 0 for E13), and the per-site check names it.
#[test]
fn charges_are_load_bearing() {
    let _g = serial();
    let c = all_sites();
    let clean = run(&c, 4, |l| 2 * l, None);
    assert!(clean.violations.is_empty(), "{:#?}", clean.violations);
    for (site, name) in oracle::charge_sites() {
        bitbm25::negative::drop(name);
        let r = run(&c, 4, |l| 2 * l, None);
        bitbm25::negative::clear();
        if site == 13 {
            assert_eq!(r.bound, 0, "prepare_bound without {name}");
        } else {
            let charge = clean.charges.iter().find(|x| x.0 == site).unwrap().2;
            assert!(charge > 0, "{name} charges something here");
            assert_eq!(r.estimate, clean.estimate - charge, "the production estimate without {name}");
        }
        assert!(r.violations.iter().any(|v| v.contains(name) || (site == 13 && v.contains("prepare_bound"))), "the mutant without {name} is not caught: {:#?}", r.violations);
    }
}

#[test]
fn prepare_bound_covers_sizing() {
    let _g = serial();
    let c = long_key_case();
    for threads in [1, 4] {
        let d = scratch("bound");
        let b = base();
        let m = merge_of(&c, threads).scratch(&d);
        let bound = m.prepare_bound().unwrap();
        let p = m.prepare().unwrap();
        let prep = peaks(&b);
        assert!(p.batch_bounds().len() > 4, "many batches: {}", p.batch_bounds().len());
        assert!(bound >= 64 << 10, "the long key is in the bound: {bound}");
        assert!(prep.total as u64 <= bound + MERGE_FIXED, "threads {threads}: prepare peak {} past {bound} + MERGE_FIXED", prep.total);
        assert!(prep.sites[13] + prep.sites[8] <= bound as i64, "threads {threads}: sizing sites {} past {bound}", prep.sites[13] + prep.sites[8]);
        drop(p);
        let _ = std::fs::remove_dir_all(&d);
    }
}

/// A generated merge for `estimate_floor_bounds_estimate`: a schema widened step by step from one
/// field (each step a field, with or without positions, or an int or keyword column), one to five
/// inputs each built at some step, merged under the schema at a step no earlier than theirs; rows
/// with NULL fields and values, and rows excluded at random, an input wholly so now and then.
fn generated(rng: &mut Rng, base: u64) -> MCase {
    enum Step {
        Field(bool),
        Column(char),
    }
    let first = rng.next() % 2 == 0;
    let steps: Vec<Step> = (0..rng.next() % 6).map(|_| if rng.next() % 2 == 0 { Step::Field(rng.next() % 2 == 0) } else { Step::Column(if rng.next() % 2 == 0 { 'i' } else { 'k' }) }).collect();
    let at = |p: usize| {
        let pos = std::iter::once(first).chain(steps[..p].iter().filter_map(|s| if let Step::Field(pos) = s { Some(*pos) } else { None }));
        let fields = pos.map(|p| if p { field() } else { plain_field() }).collect();
        let kinds = steps[..p].iter().filter_map(|s| if let Step::Column(k) = s { Some(*k) } else { None });
        let mut s = Schema::new(SchemaId { base, paths: p as u32 }, fields, columns(kinds));
        s.order_field = Some(0);
        s
    };
    let (n, vocab) = (1 + rng.next() % 5, 50 + rng.next() % 5_000);
    let mut built = Vec::new();
    let mut start = 0;
    for k in 0..n {
        let s = at((rng.next() % (steps.len() as u64 + 1)) as usize);
        let rows = 1 + rng.next() % 3_000;
        let (nf, kinds): (usize, Vec<bool>) = (s.fields.len(), s.columns.iter().map(|c| c.kind == ColumnKind::Int).collect());
        let row = move |id: u64, r: &mut Rng| {
            let texts = (0..nf).map(|f| (f == 0 || (id + f as u64) % 3 != 0).then(|| text(r, vocab, "g"))).collect();
            let values = kinds.iter().map(|&int| match (id % 4, int) {
                (0, _) => Value::Null,
                (_, true) => Value::Int(id as i64 * 3 - 70),
                (_, false) => Value::Keyword(format!("k{}", id % 23).into_bytes().into()),
            });
            (texts, values.collect())
        };
        let part = input(Some(&s), start..start + rows, base * 8 + k, row).part;
        let part = match rng.next() % 5 {
            0 => part,
            1 if n > 1 && k > 0 => excluding(part, |_| true),
            m => excluding(part, move |id| id % (m + 1) == 0),
        };
        built.push((part, s.id.paths));
        start += rows;
    }
    let latest = built.iter().map(|b| b.1 as usize).max().unwrap_or(0);
    let schema = at(latest + (rng.next() % (steps.len() - latest + 1) as u64) as usize);
    mcase(&format!("generated {base}"), built.into_iter().map(|b| b.0).collect(), Some(schema))
}

/// Task 10 fix 6, F1: `estimate_floor` is at most the estimate of the merge that runs, class by
/// class, over generated merges (deletions, widened schemas, columns, several inputs) on 1 and 4
/// threads at any queue quota, and with any one charge left out of both (C22's controls).
/// `rows_floor` is at most the floor.
#[test]
fn estimate_floor_bounds_estimate() {
    let _g = serial();
    let mut rng = Rng(0xF1F1);
    let names = oracle::charge_sites();
    let mut over = Vec::new();
    for case in 0..80u64 {
        let c = generated(&mut rng, 7_000 + case);
        let dropped = (case % 5 == 4).then(|| names[(rng.next() % 12) as usize].1);
        for threads in [1, 4] {
            let d = scratch("floor");
            if let Some(name) = dropped {
                bitbm25::negative::drop(name);
            }
            let m = merge_of(&c, threads).scratch(&d);
            let (floor, total) = (oracle::floor_charges(&m), m.estimate_floor().unwrap());
            let p = m.prepare().unwrap();
            let largest = p.batch_bounds().iter().copied().max().unwrap_or(0);
            let p = p.queue_bytes([0, largest, 16 << 20][(rng.next() % 3) as usize]);
            let (est, estimate) = (oracle::estimate_charges(&p), p.estimate().unwrap());
            bitbm25::negative::clear();
            assert_eq!(floor.len(), est.len(), "{}: the floor has every class", c.name);
            for (f, e) in floor.iter().zip(&est) {
                if f.2 > e.2 {
                    over.push(format!("{} threads {threads} (dropped {dropped:?}): {} floor {} past its charge {}", c.name, f.1, f.2, e.2));
                }
            }
            if total > estimate {
                over.push(format!("{} threads {threads}: floor {total} past the estimate {estimate}", c.name));
            }
            let rows = c.parts.iter().map(|p| p.segment.info().rows).sum::<u64>();
            let live = rows - c.parts.iter().filter_map(|p| p.exclusion.as_ref()).map(|x| x.excluded()).sum::<u64>();
            let by_rows = Merge::rows_floor(c.schema.as_ref().map_or(1, |s| s.fields.len()), rows, live);
            if dropped.is_none() && by_rows > total {
                over.push(format!("{} threads {threads}: the floor by rows {by_rows} past the floor {total}", c.name));
            }
            drop(p);
            let _ = std::fs::remove_dir_all(&d);
        }
    }
    assert!(over.is_empty(), "{over:#?}");
}

/// Task 10 fix 6: `prepare_within` stops only a merge whose estimate passes its limit. At the
/// estimate itself it stops nothing over generated merges and prepares what `prepare` does; at a
/// limit between the floor and the estimate, near the floor more often than not (what a pass finds
/// before its last term is a small part of the rest), a stop's bound passes the limit and is at
/// most the estimate, and at least one merge in eight does stop after some of its terms. A merge
/// of many terms at a third of its estimate stops after reading under half its terms, and predicts
/// that estimate to within a third of it.
#[test]
fn prepare_within_stops_only_past_the_estimate() {
    let _g = serial();
    let mut rng = Rng(0xF1F2);
    let (mut runs, mut stopped) = (0, 0);
    for case in 0..40u64 {
        let c = generated(&mut rng, 8_000 + case);
        for threads in [1, 4] {
            let d = scratch("within");
            let walks = || oracle::TERM_WALKS.load(Relaxed);
            let t0 = walks();
            let estimate = merge_of(&c, threads).scratch(&d).prepare().unwrap().estimate().unwrap();
            let full = walks() - t0;
            match merge_of(&c, threads).scratch(&d).prepare_within(estimate).unwrap() {
                Sized::Prepared(p) => assert_eq!(p.estimate().unwrap(), estimate, "{} threads {threads}", c.name),
                Sized::Over { bound, .. } => panic!("{} threads {threads}: stopped at {bound}, its estimate {estimate} within the limit", c.name),
            }
            let floor = merge_of(&c, threads).scratch(&d).estimate_floor().unwrap();
            let limit = floor + (estimate - floor) / (1 + rng.next() % 64);
            let t1 = walks();
            if let Sized::Over { bound, .. } = merge_of(&c, threads).scratch(&d).prepare_within(limit).unwrap() {
                assert!(bound > limit && bound <= estimate, "{} threads {threads}: stopped at {bound} for limit {limit}, estimate {estimate}", c.name);
                stopped += usize::from((1..full).contains(&(walks() - t1)));
            }
            runs += 1;
            let _ = std::fs::remove_dir_all(&d);
        }
    }
    assert!(stopped >= runs / 8, "{stopped} of {runs} generated merges stopped within their pass");
    let many = |id: u64, _: &mut Rng| (vec![Some(words(16, |k| format!("t{}", id as usize * 16 + k)))], vec![]);
    let c = mcase("many_terms", vec![input(None, 0..8_192, 41, many).part, input(None, 8_192..16_384, 42, many).part], None);
    let d = scratch("within");
    let t0 = oracle::TERM_WALKS.load(Relaxed);
    let estimate = merge_of(&c, 1).scratch(&d).prepare().unwrap().estimate().unwrap();
    let t1 = oracle::TERM_WALKS.load(Relaxed);
    let stopped = merge_of(&c, 1).scratch(&d).prepare_within(estimate / 3).unwrap();
    let (full, part) = (t1 - t0, oracle::TERM_WALKS.load(Relaxed) - t1);
    let Sized::Over { bound, predicted, read: true } = stopped else { panic!("not stopped at a third of its estimate {estimate}") };
    assert!(part < full / 2 && bound <= estimate, "stopped at {bound} after {part} of {full} terms walked, estimate {estimate}");
    assert!(predicted.abs_diff(estimate) < estimate / 3, "predicted {predicted}, estimated at {estimate}");
    let _ = std::fs::remove_dir_all(&d);
}

/// A case whose batches' bounds are about equal: `vocab` terms (16 a lexicon group, one batch a
/// group when there are at most 32 groups), each in as many rows.
fn uniform(rows: u64, vocab: usize) -> MCase {
    let row = move |id: u64, _: &mut Rng| (vec![Some(words(8, |k| format!("u{:05}", (id as usize * 8 + k) % vocab)))], vec![]);
    mcase("uniform", vec![input(None, 0..rows, 39, row).part, input(None, rows..2 * rows, 40, row).part], None)
}

static LATCH: oracle::Latch = oracle::Latch::new();

/// Four workers held before their quotas, released at once, `n` times: the most queued.
fn quota_race(c: &MCase, n: usize) -> Vec<String> {
    let mut bad = Vec::new();
    for i in 0..n {
        LATCH.reset();
        oracle::clear_holds();
        for b in 1..5 {
            oracle::hold_batch(b, &LATCH);
        }
        let opener = std::thread::spawn(|| {
            let all = LATCH.wait_arrived(4, std::time::Duration::from_secs(10));
            LATCH.open();
            all
        });
        let d = scratch("quota");
        oracle::QUEUED_PEAK.store(0, Relaxed);
        let p = merge_of(c, 4).scratch(&d).prepare().unwrap();
        let bounds = p.batch_bounds();
        assert_eq!(bounds.len(), 5, "five batches");
        let largest = bounds.iter().copied().max().unwrap();
        // room for any one held batch beside none: two at once only past the quota's test
        let quota = bounds[1..5].iter().copied().max().unwrap();
        let a = p.queue_bytes(quota).assemble().unwrap();
        assert!(opener.join().unwrap(), "four workers held");
        drop(a);
        let q = oracle::QUEUED_PEAK.load(Relaxed);
        if q > quota + largest {
            bad.push(format!("iteration {i}: queued {q} past {quota} + {largest}"));
        }
        let _ = std::fs::remove_dir_all(&d);
    }
    oracle::clear_holds();
    bad
}

#[test]
fn queue_quota_atomic() {
    let _g = serial();
    let c = uniform(2_000, 80);
    let bad = quota_race(&c, 1_000);
    assert!(bad.is_empty(), "{bad:#?}");
    // the RED mutant: tested and reserved under two holds of the mutex
    oracle::set_quota_mutant(true);
    let caught = quota_race(&c, 1_000);
    oracle::set_quota_mutant(false);
    assert!(!caught.is_empty(), "the two-hold mutant is never caught");
}

/// `metadata_max`: many fields with long analyzer texts and many columns, a range among them.
fn metadata_max() -> Vec<u8> {
    let cols: Vec<ColumnSpec> = (0..3_000).map(|c| ColumnSpec::new(if c == 7 { ColumnKind::Range(Box::new(ColumnKind::Int)) } else { ColumnKind::Keyword }, false)).collect();
    let mut s = Schema::new(SchemaId { base: 3005, paths: 0 }, (0..1_000).map(|_| plain_field()).collect(), cols);
    s.order_field = Some(0);
    let mut o = BuildOptions::default();
    o.schema = Some(s);
    let mut b = Builder::new(o).unwrap();
    b.add_row(1, &[Some(TextValue::One("a b"))], &[]).unwrap();
    let mut out = Vec::new();
    b.write_to(&mut out).unwrap();
    out
}

#[test]
fn metadata_bytes_exact() {
    let _g = serial();
    let bytes = metadata_max();
    let said = Segment::metadata_bytes(&bytes).unwrap();
    let arc: Arc<dyn AsRef<[u8]> + Send + Sync> = Arc::new(bytes.clone());
    let b = base();
    let seg = Segment::from_bytes(arc.clone()).unwrap();
    let got = peaks(&b).total as u64;
    drop(seg);
    assert_eq!(said, got, "metadata_bytes against Segment::from_bytes's peak");
    // a header that fails its checksum: refused before anything is built
    let mut bad = bytes.clone();
    bad[60] ^= 1;
    assert!(Segment::metadata_bytes(&bad).is_err());
    // a file cut short after its section table: refused, having allocated no more than said
    let cut: Arc<dyn AsRef<[u8]> + Send + Sync> = Arc::new(bytes[..bytes.len() - 64].to_vec());
    let said = Segment::metadata_bytes(&bytes[..bytes.len() - 64]);
    let b = base();
    let r = Segment::from_bytes(cut);
    let got = peaks(&b).total as u64;
    assert!(r.is_err());
    if let Ok(said) = said {
        assert!(got <= said, "allocated {got} before refusing, past {said}");
    }
}

#[test]
fn batch_bound_refused() {
    let _g = serial();
    let c = all_sites();
    for threads in [1, 4] {
        let d = scratch("overrun");
        oracle::set_overrun_batch(Some(1));
        let p = merge_of(&c, threads).scratch(&d).prepare().unwrap();
        oracle::set_overrun_batch(None);
        let e = p.assemble().err().expect("refused");
        assert_eq!(refusal(&e), Some("merge-batch-bound"), "threads {threads}: {e}");
        assert!(empty(&d), "threads {threads}: scratch removed");
        let _ = std::fs::remove_dir_all(&d);
    }
}

/// F3: the encoder checks a term's room by its field's widest row, the live one the sizing pass
/// reserved by, so a merge whose fields hold one term each, reserved exactly its bound, is never
/// refused: fields of different widths, one's widest a row's length, the other's an extent past it,
/// and rows wider than either excluded.
#[test]
fn widest_row_is_the_one_reserved_by() {
    let _g = serial();
    let mut gaps = FieldSpec::new("standard stop=english".parse().unwrap());
    (gaps.positions, gaps.gaps) = (true, bitbm25::PositionGaps::Preserve);
    let mut s = Schema::new(SchemaId { base: 3010, paths: 0 }, vec![field(), gaps], vec![]);
    s.order_field = Some(0);
    let part = |ids: std::ops::Range<u64>, seed: u64| {
        input(Some(&s), ids, seed, |id, _| {
            let (len, gap) = match id % 100 {
                5 => (40, 0),
                6 => (3, 3_000),
                7 => (70_000, 200_000),
                _ => (1 + id as usize % 5, 0),
            };
            (vec![Some(words(len, |_| "p".into())), Some(format!("q {} q q", words(gap, |_| "the".into())))], vec![])
        })
        .part
    };
    let c = mcase("widest", vec![excluding(part(0..100, 61), |id| id == 7), excluding(part(100..200, 62), |id| id == 107)], Some(s.clone()));
    for threads in [1, 4] {
        let r = run(&c, threads, |l| (16u64 << 20).max(l), Some(&w0_output(&c, threads)));
        assert!(r.violations.is_empty(), "{:#?}", r.violations);
    }
}

#[test]
fn batch_bound_counts_names() {
    let _g = serial();
    let huge = format!("h{}", "n".repeat((1 << 20) - 1));
    let names: Vec<String> = (0..4_096).map(|k| format!("{k:04}{}", "s".repeat(251))).collect();
    let one = {
        let h = huge.clone();
        input(None, 0..1, 41, move |_, _| (vec![Some(h.clone())], vec![])).part
    };
    let many = {
        let n = names.clone();
        input(None, 1..2, 42, move |_, _| (vec![Some(n.join(" "))], vec![])).part
    };
    for (name, part, held) in [("one 1 MiB term", one, 1 << 20), ("4,096 terms of 255 bytes", many, 4_096 * 255)] {
        let c = mcase(name, vec![part.clone(), part], None);
        let c = MCase { parts: vec![c.parts[0].clone()], ..c };
        let r = run(&c, 1, |l| l, None);
        assert!(r.violations.is_empty(), "{:#?}", r.violations);
        let d = scratch("names");
        let p = merge_of(&c, 1).scratch(&d).prepare().unwrap();
        let total: u64 = p.batch_bounds().iter().sum();
        assert!(total >= held, "{name}: bounds {total} below the names' {held} bytes");
        let _ = std::fs::remove_dir_all(&d);
    }
}

#[test]
fn mixed_schema_cuts() {
    let _g = serial();
    let c = w0_cases().into_iter().find(|c| c.name == "promoted_keys").unwrap();
    for threads in [1, 4] {
        let d = scratch("cuts");
        oracle::take_batches();
        let p = merge_of(&c, threads).scratch(&d).prepare().unwrap();
        let cuts = oracle::prepared_cuts(&p);
        assert!(cuts.len() >= 3, "several batches: {}", cuts.len());
        let a = p.assemble().unwrap();
        let batches = oracle::take_batches();
        drop(a);
        // one record per batch of the cut table, in order (F18: a missing record shows); a batch
        // with no live term records an empty first key; every other starts within its own cuts
        assert_eq!(batches.len(), cuts.len() + 1, "threads {threads}: one record per batch");
        for (b, (first, _, _)) in batches.iter().enumerate() {
            if first.is_empty() {
                continue;
            }
            assert!(b == 0 || first >= &cuts[b - 1], "threads {threads}: batch {b} starts before its cut");
            assert!(b == cuts.len() || first < &cuts[b], "threads {threads}: batch {b} starts past the next cut");
        }
        assert!(batches.iter().skip(1).filter(|b| !b.0.is_empty()).count() >= 2, "threads {threads}: several batches past the first hold terms");
        let _ = std::fs::remove_dir_all(&d);
    }
}

#[test]
fn checksum_matches_manifest_crc() {
    let _g = serial();
    let c = all_sites();
    let seg = &c.parts[1].segment;
    let mut out = Vec::new();
    seg.write_to(&mut out).unwrap();
    assert_eq!(seg.checksum(&|| false).unwrap(), (out.len() as u64, crc32(&out)));
}

/// A small segment (a few KiB): one positions field and an int column, its file and a copy
/// opened from those bytes.
fn tiny() -> (Segment, Vec<u8>) {
    let mut s = Schema::new(SchemaId { base: 3007, paths: 0 }, vec![field()], vec![ColumnSpec::new(ColumnKind::Int, false)]);
    s.order_field = Some(0);
    let row = |id: u64, _: &mut Rng| (vec![Some(format!("t{} odd{}", id % 3, id))], vec![Value::Int(id as i64)]);
    let seg = input(Some(&s), 0..5, 49, row).part.segment;
    let mut out = Vec::new();
    seg.write_to(&mut out).unwrap();
    (seg, out)
}

fn opened(b: Vec<u8>) -> io::Result<Segment> {
    Segment::from_bytes(Arc::new(b) as Arc<dyn AsRef<[u8]> + Send + Sync>)
}

/// F7 (R31): the checksum is of the bytes the mapping holds, not of the bytes `write_to` would
/// write again: a changed alignment padding byte and appended bytes each change it.
#[test]
fn checksum_reads_held_bytes() {
    let _g = serial();
    let (_, out) = tiny();
    let want = (out.len() as u64, crc32(&out));
    assert_eq!(opened(out.clone()).unwrap().checksum(&|| false).unwrap(), want);
    // a padding byte: one whose change still opens and writes back the original bytes
    let pads: Vec<usize> = (0..out.len())
        .filter(|&i| {
            let mut b = out.clone();
            b[i] ^= 0x5a;
            opened(b).is_ok_and(|s| {
                let mut w = Vec::new();
                s.write_to(&mut w).unwrap();
                w == out
            })
        })
        .collect();
    assert!(!pads.is_empty(), "a padding byte");
    for &i in &pads {
        let mut b = out.clone();
        b[i] ^= 0x5a;
        let got = opened(b.clone()).unwrap().checksum(&|| false).unwrap();
        assert_eq!(got, (b.len() as u64, crc32(&b)), "padding byte {i} changed: the held bytes' checksum");
        assert_ne!(got, want, "padding byte {i} changed");
    }
    // appended bytes, where opening accepts them
    let mut longer = out.clone();
    longer.extend_from_slice(&[0u8; 8]);
    if let Ok(s) = opened(longer.clone()) {
        assert_eq!(s.checksum(&|| false).unwrap(), (longer.len() as u64, crc32(&longer)), "appended bytes");
    }
}

/// F7 (I29): a stop that stays true ends the checksum (it never feeds `Interrupted` to a
/// `write_all` that retries it), and a stop that is true once is not lost; the mapped and the
/// in-memory paths alike, under a watchdog.
#[test]
fn checksum_stop_ends_it() {
    let _g = serial();
    let (built, out) = tiny();
    let from_bytes = opened(out).unwrap();
    for (what, seg) in [("built in memory", built), ("from bytes", from_bytes)] {
        for once in [false, true] {
            let (tx, rx) = std::sync::mpsc::channel();
            let s = seg.clone();
            std::thread::spawn(move || {
                let calls = AtomicUsize::new(0);
                let r = s.checksum(&|| !once || calls.fetch_add(1, Relaxed) == 0);
                let _ = tx.send(r.map_err(|e| e.kind()));
            });
            let r = rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap_or_else(|_| panic!("{what}, once {once}: no answer in 10 s"));
            assert_eq!(r, Err(io::ErrorKind::Interrupted), "{what}, once {once}");
        }
    }
}

/// CRC-32 (IEEE), as `crc32fast` and the manifest compute it.
fn crc32(b: &[u8]) -> u32 {
    let mut c = !0u32;
    for &x in b {
        c ^= x as u32;
        for _ in 0..8 {
            c = if c & 1 != 0 { (c >> 1) ^ 0xEDB8_8320 } else { c >> 1 };
        }
    }
    !c
}

#[test]
fn prepared_walks() {
    let _g = serial();
    let c = all_sites();
    let t0 = oracle::TERM_WALKS.load(Relaxed);
    merge_of(&c, 1).memory_needed();
    let terms = oracle::TERM_WALKS.load(Relaxed) - t0;
    for threads in [1, 4] {
        let d = scratch("walks");
        let t0 = oracle::TERM_WALKS.load(Relaxed);
        let p = merge_of(&c, threads).scratch(&d).prepare().unwrap();
        let t1 = oracle::TERM_WALKS.load(Relaxed);
        drop(p.assemble().unwrap());
        let t2 = oracle::TERM_WALKS.load(Relaxed);
        assert_eq!((t1 - t0, t2 - t1), (terms, terms), "threads {threads}: one walk each");
        let _ = std::fs::remove_dir_all(&d);
    }
}

/// 64 inputs: 12 share 300 short terms, 52 hold one and the same term of 64 KiB, after them all.
fn unmoved_long_keys() -> MCase {
    let long = format!("z{}", "y".repeat((64 << 10) - 1));
    let row = move |id: u64, _: &mut Rng| (vec![Some(if id < 12 { words(300, |k| format!("a{k:04}")) } else { long.clone() })], vec![]);
    mcase("unmoved_long_keys", (0..64).map(|s| input(None, s..s + 1, 700 + s, row.clone()).part).collect(), None)
}

/// F3: while some inputs move from term to term, the walks don't compare those that stay where
/// they are again. 52 of 64 inputs wait at one 64 KiB term: they are compared with each other when a
/// walk starts (the sizing pass's, and one a batch), not at each of the others' 300 terms.
#[test]
fn unmoved_keys_are_compared_once() {
    let _g = serial();
    let c = unmoved_long_keys();
    for threads in [1, 4] {
        let d = scratch("unmoved");
        let b0 = oracle::KEY_BYTES.load(Relaxed);
        let p = merge_of(&c, threads).scratch(&d).prepare().unwrap();
        let b1 = oracle::KEY_BYTES.load(Relaxed);
        let batches = p.batch_bounds().len() as u64;
        drop(p.assemble().unwrap());
        let b2 = oracle::KEY_BYTES.load(Relaxed);
        let once = 52 * (64 << 10);
        assert!(b1 - b0 <= once && b2 - b1 <= batches * once, "threads {threads}: sizing compared {} bytes of keys, assembly {} in {batches} batches, {once} a walk's start", b1 - b0, b2 - b1);
        let _ = std::fs::remove_dir_all(&d);
    }
}

/// F3 (R7): the bytes of long keys compared are part of what runs between two calls of the host's
/// stop: at most TICK, however few terms they are compared for.
#[test]
fn long_key_comparisons_poll() {
    let _g = serial();
    let gap = ops_gap(&unmoved_long_keys());
    assert!(gap <= 1 << 20, "{gap} operations between stop calls");
}

/// F3 (R7): the rows assembly looks at for an input's next live one count, not only those it takes:
/// one live row before 2,500,000 excluded ones, and an input of 1,500,000 with none live, run at
/// most TICK operations between two calls of the host's stop.
#[test]
fn excluded_rows_poll() {
    let _g = serial();
    let one = |_: u64, _: &mut Rng| (vec![Some("o".into())], vec![]);
    let parts = vec![
        excluding(input(None, 0..2_500_000, 91, one).part, |id| id > 0),
        excluding(input(None, 2_500_000..4_000_000, 92, one).part, |_| true),
        input(None, 4_000_000..4_000_100, 93, one).part,
    ];
    let gap = ops_gap(&mcase("excluded_runs", parts, None));
    assert!(gap <= 1 << 20, "{gap} operations between stop calls");
}

/// F3: the output's rows are ordered by (length, input, row), as W0's are, whatever the inputs'
/// lengths do: interleave, tie, lie apart in the inputs' order or against it, with rows excluded in
/// any place and one input wholly; and whether the inputs' ids follow each other's or lie among them.
/// A build's merge of the same inputs orders them by (length, id), as a builder does. A segment written
/// before equal lengths went by id is merged within the same charges.
#[test]
fn rows_take_the_output_order() {
    let _g = serial();
    let row = |len: u64, id: u64| words(len as usize, |k| format!("r{}", (id as usize * 31 + k) % 53));
    let rows = |ids: std::ops::Range<u64>, len: &dyn Fn(u64) -> u64| input(None, ids, 600, |id, _| (vec![Some(row(len(id), id))], vec![])).part;
    let part = |s: u64, len: &dyn Fn(u64) -> u64| rows(s * 1_000..s * 1_000 + 300, len);
    let among = |s: u64, len: &dyn Fn(u64) -> u64| excluding(rows(0..1_500, len), move |id| id % 5 != s); // each input's ids lie among the others'
    let mixed = |id: u64| 1 + id * 7919 % 37;
    let cases: [(&str, Vec<Part>, &dyn Fn(u64) -> u64); 7] = [
        ("interleaved", (0..5).map(|s| part(s, &mixed)).collect(), &mixed),
        ("tied", (0..5).map(|s| part(s, &|id| 4 + 3 * (id % 2))).collect(), &|id| 4 + 3 * (id % 2)),
        ("apart", (0..5).map(|s| part(s, &|id| 1 + 10 * s + id % 5)).collect(), &|id| 1 + 10 * (id / 1_000) + id % 5),
        ("apart_reversed", (0..5).map(|s| part(s, &|id| 1 + 10 * (4 - s) + id % 5)).collect(), &|id| 1 + 10 * (4 - id / 1_000) + id % 5),
        ("excluded", (0..5).map(|s| excluding(part(s, &mixed), move |id| s == 2 || mixed(id) == 1 || mixed(id) > 30 || id % 3 == 0)).collect(), &mixed),
        ("ids_among", (0..5).map(|s| among(s, &mixed)).collect(), &mixed),
        ("ids_among_tied", (0..5).map(|s| among(s, &|_| 6)).collect(), &|_| 6),
    ];
    let ids = |segment: Vec<u8>| opened(segment).unwrap().live_ids(None).collect::<Vec<_>>();
    let build = |c: &MCase| {
        let mut v = Vec::new();
        merge_of(c, 1).as_one_build().write_to(&mut v).unwrap();
        ids(v)
    };
    for (name, parts, len) in cases {
        let mut want: Vec<u64> = Vec::new();
        parts.iter().for_each(|p| want.extend(p.segment.live_ids(p.exclusion.as_ref())));
        want.sort_by_key(|&id| len(id)); // (stable: input after input)
        let c = mcase(name, parts, None);
        let w0 = w0_output(&c, 1);
        assert_eq!(ids(w0.clone()), want, "{name}");
        assert_eq!(want.is_sorted_by_key(|&id| (len(id), id)), !name.starts_with("ids_among"), "{name}: input after input is not by id");
        want.sort_by_key(|&id| (len(id), id));
        assert_eq!(build(&c), want, "{name}, as a build's");
        for threads in [1, 4] {
            let r = run(&c, threads, |l| (16u64 << 20).max(l), Some(&w0));
            assert!(r.violations.is_empty(), "{:#?}", r.violations);
        }
    }
    // an input built before any row had the field: its rows come first, by id
    let (s0, s1) = (schema(3021, 0, 0, columns("i".chars())), schema(3021, 1, 1, columns("i".chars())));
    let without = input(Some(&s0), 500..900, 601, |id, _| (vec![], vec![Value::Int(id as i64)])).part;
    let with = input(Some(&s1), 0..500, 602, |id, _| (vec![Some(row(mixed(id), id))], vec![Value::Int(id as i64)])).part;
    let c = mcase("without_the_field", vec![excluding(without, |id| id % 9 == 0), with], Some(s1));
    let mut want: Vec<u64> = (0..900).filter(|id| *id < 500 || id % 9 != 0).collect();
    want.sort_unstable_by_key(|&id| (if id < 500 { mixed(id) } else { 0 }, id));
    assert_eq!(ids(w0_output(&c, 1)), want, "without the field");
    assert_eq!(build(&c), want, "without the field, as a build's");
    for threads in [1, 4] {
        let r = run(&c, threads, |l| (16u64 << 20).max(l), Some(&w0_output(&c, threads)));
        assert!(r.violations.is_empty(), "{:#?}", r.violations);
    }
    let earlier = || Part::new(Segment::open(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/ties_by_arrival.seg")).unwrap(), None);
    let c = mcase("earlier", vec![excluding(earlier(), |id| id % 3 == 0), excluding(earlier(), |id| id % 3 != 0)], None);
    for threads in [1, 4] {
        let r = run(&c, threads, |l| (16u64 << 20).max(l), Some(&w0_output(&c, threads)));
        assert!(r.violations.is_empty(), "{:#?}", r.violations);
    }
}

/// F3: assembly's bytes are W0's and each site is within its charge however the inputs' postings
/// fall in the output's row order: rows of one length (each input's after the last's), of many
/// lengths (interleaved), an input numbered as added among inputs ordered by length (its own
/// postings out of order), and a merge numbered as added.
#[test]
fn postings_take_the_output_order() {
    let _g = serial();
    let many = |id: u64| words(1 + (id * 7919 % 41) as usize, |k| format!("o{}", (id as usize * 13 + k * k) % 97));
    let one = |id: u64| words(24, |k| format!("o{}", (id as usize * 13 + k * k) % 97));
    let by_length = |s: u64, row: &dyn Fn(u64) -> String| input(None, s * 1_000..s * 1_000 + 700, 500 + s, |id, _| (vec![Some(row(id))], vec![])).part;
    let as_added = |s: u64| added(s * 1_000..s * 1_000 + 700, many);
    let cases = [
        mcase("one_length", (0..5).map(|s| by_length(s, &one)).collect(), None),
        mcase("many_lengths", (0..5).map(|s| by_length(s, &many)).collect(), None),
        mcase("added_among_lengths", vec![by_length(0, &many), as_added(1), by_length(2, &many), as_added(3)], None),
        mcase("as_added", vec![as_added(0), by_length(1, &many), as_added(2)], None),
    ];
    for c in &cases {
        for threads in [1, 4] {
            let r = run(c, threads, |l| (16u64 << 20).max(l), Some(&w0_output(c, threads)));
            assert!(r.violations.is_empty(), "{:#?}", r.violations);
            assert_eq!(r.grows, 0, "{} threads {threads}: a buffer grew", c.name);
        }
    }
}

/// F3: the check that a term's postings ascend sees one pair out of order where two of its pieces
/// of 65,536 meet: the first input's 65,536 postings but the last come before the second's, and the
/// last after them. Each row's positions of the term tell the rows apart.
#[test]
fn postings_out_of_order_where_pieces_meet() {
    let _g = serial();
    let n = 1u64 << 16;
    let row = move |id: u64, _: &mut Rng| (vec![Some(if id == n - 1 { "y y x y x".into() } else { ["x y", "y x", "x x"][id as usize % 3].into() })], vec![]);
    let c = mcase("piece_boundary", vec![input(None, 0..n, 71, row).part, input(None, n..n + 7, 72, row).part], None);
    for threads in [1, 4] {
        let r = run(&c, threads, |l| (16u64 << 20).max(l), Some(&w0_output(&c, threads)));
        assert!(r.violations.is_empty(), "{:#?}", r.violations);
    }
}

/// F3: keys that agree in all the walk keeps of them, from inputs of one field (promoted) and of
/// several, with rows excluded; and terms whose postings ascend alternating with terms whose don't,
/// so that one worker's position buffers change places from term to term. The first input's short
/// rows come before the others', its long rows after: even terms are in its short rows, odd ones in
/// its long.
#[test]
fn colliding_promoted_keys_in_and_out_of_order() {
    let _g = serial();
    let (s1, s3, s4) = (schema(3011, 0, 1, vec![]), schema(3011, 2, 3, vec![]), schema(3011, 3, 4, vec![]));
    let term = |k: usize| format!("collides{:03}{}", k % 80, "x".repeat(k % 4));
    let first = move |id: u64, _: &mut Rng| {
        let (len, odd) = if id % 2 == 0 { (6, 0) } else { (24, 1) };
        (vec![Some(words(len, |j| term(2 * ((id as usize * 7 + j * j) % 40) + odd)))], vec![])
    };
    let later = move |id: u64, _: &mut Rng| vec![Some(words(12, |j| term(id as usize * 5 + j * 3))), Some(words(3, |j| term(id as usize + j))), (id % 3 == 0).then(|| term(id as usize))];
    let parts = vec![
        excluding(input(Some(&s1), 0..400, 81, first).part, |id| id % 5 == 0),
        excluding(input(Some(&s3), 400..700, 82, move |id, r| (later(id, r), vec![])).part, |id| id % 7 == 0),
        input(Some(&s1), 700..900, 83, move |id, r| (later(id, r).into_iter().take(1).collect(), vec![])).part,
        input(Some(&s3), 900..1_000, 84, move |id, r| (later(id, r), vec![])).part,
    ];
    let c = mcase("colliding_promoted", parts, Some(s4));
    for threads in [1, 4] {
        let r = run(&c, threads, |l| (16u64 << 20).max(l), Some(&w0_output(&c, threads)));
        assert!(r.violations.is_empty(), "{:#?}", r.violations);
    }
}

/// The keys a prepared merge of `c` compares to find its terms' inputs, in its sizing pass and in
/// its assembly.
fn key_compares(c: &MCase, threads: usize) -> [u64; 2] {
    let d = scratch("compares");
    let k0 = oracle::KEY_COMPARES.load(Relaxed);
    let p = merge_of(c, threads).scratch(&d).prepare().unwrap();
    let k1 = oracle::KEY_COMPARES.load(Relaxed);
    drop(p.assemble().unwrap());
    let k2 = oracle::KEY_COMPARES.load(Relaxed);
    let _ = std::fs::remove_dir_all(&d);
    [k1 - k0, k2 - k1]
}

/// Task 10 fix 6: terms each in one of 64 inputs cost a prepared merge's walks O(log n) key
/// comparisons each, the sizing pass and assembly alike, not a scan of every input's next term (2n
/// a term, which made a 153-input VACUUM's sizing pass take 32 s in pg's dev build).
#[test]
fn prepared_walk_compares_log_inputs() {
    let _g = serial();
    let n = 64usize;
    let own = |id: u64, _: &mut Rng| (vec![Some(words(64, |k| format!("t{}", id as usize * 64 + k)))], vec![]);
    let c = mcase("interleaved", (0..n as u64).map(|s| input(None, s..s + 1, 300 + s, own).part).collect(), None);
    let terms = (64 * n) as u64;
    let most = terms * 4 * n.ilog2() as u64;
    for threads in [1, 4] {
        let [sizing, assembly] = key_compares(&c, threads);
        assert!(sizing <= most && assembly <= most, "threads {threads}: {terms} terms of {n} inputs: sizing compared {sizing} keys, assembly {assembly}, at most {most}");
    }
}

/// F3: terms every one of 64 inputs holds cost those walks at most 2 key comparisons an input, not
/// a sift from a heap's root for each, about 2 log2 n an input: 25 million in one pass over 61
/// segments of a VACUUM's merge.
#[test]
fn prepared_walk_compares_shared_terms_once() {
    let _g = serial();
    let n = 64usize;
    let same = |_: u64, _: &mut Rng| (vec![Some(words(256, |k| format!("t{k}")))], vec![]);
    let c = mcase("shared", (0..n as u64).map(|s| input(None, s..s + 1, 400 + s, same).part).collect(), None);
    let most = 2 * (256 * n) as u64;
    for threads in [1, 4] {
        let [sizing, assembly] = key_compares(&c, threads);
        assert!(sizing <= most && assembly <= most, "threads {threads}: 256 terms, each in {n} inputs: sizing compared {sizing} keys, assembly {assembly}, at most {most}");
    }
}

#[test]
fn output_limit_stops() {
    let _g = serial();
    let c = all_sites();
    let w0 = w0_output(&c, 1).len() as u64;
    for threads in [1, 4] {
        let d = scratch("outlimit");
        let e = merge_of(&c, threads).scratch(&d).prepare().unwrap().output_limit(w0 - 1).assemble().err().expect("refused");
        assert_eq!(refusal(&e), Some("merge-scratch-limit"), "{e}");
        assert!(empty(&d));
        let a = merge_of(&c, threads).scratch(&d).prepare().unwrap().output_limit(w0).assemble().unwrap();
        assert_eq!(a.len(), w0);
        drop(a);
        let _ = std::fs::remove_dir_all(&d);
    }
}

/// F12: wherever the scratch limit stops a prepared merge (its columns, its spilled positions,
/// its output; 1 and 4 threads), the error carries the refusal ID pg matches,
/// "merge-scratch-limit"; the operating system's own disk-full carries none.
#[test]
fn scratch_limit_refusal_has_its_id() {
    let _g = serial();
    let c = all_sites();
    let w0 = w0_output(&c, 1).len() as u64;
    let mut bad = Vec::new();
    for threads in [1, 4] {
        for k in 1..32u64 {
            let d = scratch("limitid");
            let r = merge_of(&c, threads).scratch(&d).prepare().unwrap().scratch_limit(w0 * k / 16).assemble();
            match r {
                Err(e) if refusal(&e) != Some("merge-scratch-limit") => bad.push(format!("threads {threads}, limit {}: {e} ({:?})", w0 * k / 16, e.kind())),
                Err(_) => {}
                Ok(a) => drop(a),
            }
            if !empty(&d) {
                bad.push(format!("threads {threads}, limit {}: scratch left", w0 * k / 16));
            }
            let _ = std::fs::remove_dir_all(&d);
        }
    }
    assert!(bad.is_empty(), "{bad:#?}");
    let full = io::Error::from(io::ErrorKind::StorageFull);
    assert_eq!(refusal(&full), None, "a real disk-full is not a refusal");
}

#[test]
fn scratch_limit_stops() {
    let _g = serial();
    let c = w0_cases().into_iter().find(|c| c.name == "two_one_field").unwrap();
    let w0 = w0_output(&c, 1).len() as u64;
    for threads in [1, 4] {
        for limit in [w0 / 3, w0 / 2] {
            let d = scratch("scratchlimit");
            let e = merge_of(&c, threads).scratch(&d).prepare().unwrap().scratch_limit(limit).assemble().err().expect("refused");
            assert_eq!(refusal(&e), Some("merge-scratch-limit"), "{e}");
            assert!(empty(&d), "files removed");
            let _ = std::fs::remove_dir_all(&d);
        }
    }
}

#[test]
fn prepare_cancels() {
    let _g = serial();
    let c = r14_cases().into_iter().find(|c| c.name == "terms_2_20").unwrap();
    let d = scratch("cancel");
    let calls = Arc::new(AtomicUsize::new(0));
    let k = calls.clone();
    let t0 = oracle::TERM_WALKS.load(Relaxed);
    let e = merge_of(&c, 1).scratch(&d).interrupt(move || k.fetch_add(1, Relaxed) >= 1).prepare().err().expect("stopped");
    assert_eq!(e.kind(), io::ErrorKind::Interrupted, "{e}");
    assert!(oracle::TERM_WALKS.load(Relaxed) - t0 <= 4_096, "within 4,096 terms");
    let _ = std::fs::remove_dir_all(&d);
}

/// The largest `oracle::WORK` between two calls of a stop that never stops, over `f`.
fn largest_gap(f: impl FnOnce(Box<dyn Fn() -> bool + Send>)) -> u64 {
    largest_gap_of(&oracle::WORK, f)
}

/// The most of `counter` that passed between two stop calls (and before the first, after the last).
fn largest_gap_of(counter: &'static AtomicU64, f: impl FnOnce(Box<dyn Fn() -> bool + Send>)) -> u64 {
    static LAST: AtomicU64 = AtomicU64::new(0);
    static GAP: AtomicU64 = AtomicU64::new(0);
    static COUNTER: std::sync::atomic::AtomicPtr<AtomicU64> = std::sync::atomic::AtomicPtr::new(std::ptr::null_mut());
    COUNTER.store(counter as *const AtomicU64 as *mut AtomicU64, Relaxed);
    let read = || unsafe { &*COUNTER.load(Relaxed) }.load(Relaxed);
    LAST.store(read(), Relaxed);
    GAP.store(0, Relaxed);
    f(Box::new(move || {
        let now = read();
        let g = now - LAST.swap(now, Relaxed);
        GAP.fetch_max(g, Relaxed);
        false
    }));
    let now = read();
    GAP.fetch_max(now - LAST.swap(now, Relaxed), Relaxed);
    GAP.load(Relaxed)
}

/// F11 (R7, I10): the operations a prepared merge runs between two calls of the host's stop,
/// counted where they run (`oracle::OPS`), not by the ticker under test: rows counted, gathered,
/// mapped and copied (5,000,000 rows), positions copied for a term in at most 2 rows (2^22 of
/// them), a term's rows scanned (many mid-size terms), and the final sections checksummed and
/// copied. At most TICK on 1 thread, in prepare and in assembly.
#[test]
fn stop_gap_counts_operations() {
    let _g = serial();
    const TICK: u64 = 1 << 20;
    let one = |_: u64, _: &mut Rng| (vec![Some("o".into())], vec![]);
    let postings = mcase("postings_5m", vec![input(None, 0..2_500_000, 45, one).part, input(None, 2_500_000..5_000_000, 46, one).part], None);
    let lone = |id: u64, _: &mut Rng| (vec![Some(if id == 0 { words(1 << 22, |_| "z".into()) } else { "q r".into() })], vec![]);
    let inline = mcase("inline_2_22", vec![input(None, 0..3, 49, lone).part, input(None, 3..6, 50, lone).part], None);
    // 3,000 terms in 1,500 rows each: each term's scans under TICK, together past it
    let mid = |id: u64, _: &mut Rng| (vec![Some(words(1_500, |k| format!("m{}", (id as usize * 1_500 + k) % 3_000)))], vec![]);
    let terms = mcase("mid_terms", vec![input(None, 0..1_500, 51, mid).part, input(None, 1_500..3_000, 52, mid).part], None);
    let mut bad = Vec::new();
    for c in [&postings, &inline, &terms] {
        let d = scratch("opsgap");
        let mut prepared = None;
        let gap = largest_gap_of(&oracle::OPS, |stop| prepared = Some(merge_of(c, 1).scratch(&d).interrupt(stop).prepare().unwrap()));
        if gap > TICK {
            bad.push(format!("{} prepare: {gap} operations between stop calls", c.name));
        }
        let mut got = None;
        let gap = largest_gap_of(&oracle::OPS, |stop| got = Some(merge_of(c, 1).scratch(&d).interrupt(stop).prepare().unwrap().assemble().unwrap()));
        if gap > TICK {
            bad.push(format!("{} assemble: {gap} operations between stop calls", c.name));
        }
        drop((prepared, got));
        let _ = std::fs::remove_dir_all(&d);
    }
    assert!(bad.is_empty(), "{bad:#?}");
}

/// The most operations (`oracle::OPS`) a prepared merge of `c` on one thread runs between two
/// calls of the host's stop, preparing and assembling.
fn ops_gap(c: &MCase) -> u64 {
    let d = scratch("opsgap");
    let mut got = None;
    let gap = largest_gap_of(&oracle::OPS, |stop| got = Some(merge_of(c, 1).scratch(&d).interrupt(stop).prepare().unwrap().assemble().unwrap()));
    drop(got);
    let _ = std::fs::remove_dir_all(&d);
    gap
}

/// G7 (Codex I10): a length-ordered merge copies a posting's positions a tick's worth at a time,
/// polling between: one posting of 2^22 positions (in 6 rows, so packed, not inline) runs at most
/// TICK operations between two calls of the host's stop.
#[test]
fn length_order_copy_polls() {
    let _g = serial();
    let wide = |id: u64, _: &mut Rng| (vec![Some(if id == 0 { words(1 << 22, |_| "p".into()) } else { "p q".into() })], vec![]);
    let c = mcase("length_copy_2_22", vec![input(None, 0..3, 43, wide).part, input(None, 3..6, 44, wide).part], None);
    assert!(c.parts.iter().all(|p| p.segment.info().tuning.contains("order=length")), "length-ordered inputs");
    let gap = ops_gap(&c);
    assert!(gap <= 1 << 20, "{gap} operations between stop calls");
}

#[test]
fn stop_gap_bounded() {
    let _g = serial();
    const TICK: u64 = 1 << 20;
    // one posting with 2^22 positions
    let wide = |id: u64, _: &mut Rng| (vec![Some(if id == 0 { words(1 << 22, |_| "p".into()) } else { "p q".into() })], vec![]);
    let positions = mcase("positions_2_22", vec![input(None, 0..3, 43, wide).part, input(None, 3..6, 44, wide).part], None);
    // one term with 5,000,000 postings, from two inputs (sort runs merged)
    let one = |_: u64, _: &mut Rng| (vec![Some("o".into())], vec![]);
    let postings = mcase("postings_5m", vec![input(None, 0..2_500_000, 45, one).part, input(None, 2_500_000..5_000_000, 46, one).part], None);
    // the backend's own work (threads 1): on more threads the workers read the stop's atomic
    // every TICK units each and the host's stop runs every timed receive (R7), whose latency
    // `cancel_while_workers_busy` bounds
    for c in [&positions, &postings] {
        for threads in [1] {
            let d = scratch("gap");
            let mut got = None;
            let gap = largest_gap(|stop| {
                let mut m = merge_of(c, threads).scratch(&d);
                m = m.interrupt(stop);
                got = Some(m.prepare().unwrap().assemble().unwrap());
            });
            assert!(gap <= TICK, "{} threads {threads}: {gap} units between stop calls", c.name);
            let a = got.unwrap();
            let mut sink = io::sink();
            let gap = largest_gap(|stop| a.copy_to(&mut sink, &*stop).unwrap());
            assert!(gap <= TICK, "copy_to: {gap}");
            drop(a);
            let _ = std::fs::remove_dir_all(&d);
        }
    }
    // checksum of a 64 MiB segment
    let fat = |id: u64, _: &mut Rng| (vec![Some(words(64, |k| format!("f{}", id as usize * 64 + k)))], vec![]);
    let seg = input(None, 0..120_000, 47, fat).part.segment;
    assert!(seg.info().bytes >= 32 << 20, "{}", seg.info().bytes);
    let gap = largest_gap(|stop| {
        seg.checksum(&*stop).unwrap();
    });
    assert!(gap <= TICK, "checksum: {gap}");
}

/// A segment of rows `ids` numbered as added (`order=added`), today's one field with positions.
fn added(ids: std::ops::Range<u64>, row: impl Fn(u64) -> String) -> Part {
    let mut o = BuildOptions::default();
    o.analyzer = Analyzer::whitespace();
    o.positions = true;
    o.tuning = "order=added".into();
    let mut b = Builder::new(o).unwrap();
    for id in ids {
        b.add_row(id, &[Some(TextValue::One(&row(id)))], &[]).unwrap();
    }
    Part::new(b.finish().unwrap(), None)
}

/// G7 (Codex I10): an inline term's positions are re-encoded into the lexicon a tick's worth at a
/// time, polling between: one row of 2^22 positions of a term in no other row, the inputs
/// numbered as added (so their rows' positions are copied as they come, already polled), runs at
/// most TICK operations between two calls of the host's stop.
#[test]
fn inline_reencode_polls() {
    let _g = serial();
    let row = |id: u64| if id == 0 { words(1 << 22, |_| "z".into()) } else { "q r".into() };
    let c = mcase("inline_added_2_22", vec![added(0..3, row), added(3..6, row)], None);
    let gap = ops_gap(&c);
    assert!(gap <= 1 << 20, "{gap} operations between stop calls");
}

#[test]
fn column_bounds_polls() {
    let _g = serial();
    let mut s = Schema::new(SchemaId { base: 3006, paths: 0 }, vec![plain_field()], vec![ColumnSpec::new(ColumnKind::Int, false)]);
    s.order_field = Some(0);
    let row = |id: u64, _: &mut Rng| (vec![Some("c".into())], vec![Value::Int(id as i64)]);
    let seg = input(Some(&s), 0..(1 << 20), 48, row).part.segment;
    let calls = AtomicUsize::new(0);
    let w0 = oracle::WORK.load(Relaxed);
    let mut keep = 2048;
    let e = seg.column_bounds_with(0, &mut keep, &|| calls.fetch_add(1, Relaxed) >= 1).err().expect("stopped");
    assert_eq!(e.kind(), io::ErrorKind::Interrupted);
    assert!(oracle::WORK.load(Relaxed) - w0 <= 4_096, "walked {} summaries", oracle::WORK.load(Relaxed) - w0);
    let b = seg.column_bounds_with(0, &mut keep, &|| false).unwrap();
    let min_max = b.min_max.map(|(lo, hi)| (lo.into_owned(), hi.into_owned()));
    assert_eq!(bitbm25::ColumnBounds { min_max, nulls: b.nulls }, seg.column_bounds(0));
    assert_eq!(keep, 2048, "an int's bounds take no heap");
}

/// `Segment::column_bounds_with` keeps short values, so a second call reads no block summary, and
/// reads long ones, and those past the host's `keep`, in place at each call.
#[test]
fn column_bounds_kept_if_short() {
    let _g = serial();
    // the summaries read by each of two calls, and what is left of `keep`
    let reads = |key: usize, mut keep: usize| {
        let s = Schema::new(SchemaId { base: 3007, paths: 0 }, vec![plain_field()], vec![ColumnSpec::new(ColumnKind::Keyword, false)]);
        let row = |id: u64, _: &mut Rng| (vec![Some("c".into())], vec![Value::Keyword(format!("{id:0key$}").into_bytes().into())]);
        let seg = input(Some(&s), 0..1000, 48, row).part.segment;
        let mut read = || {
            let w0 = oracle::WORK.load(Relaxed);
            let b = seg.column_bounds_with(0, &mut keep, &|| false).unwrap();
            let (lo, hi) = (format!("{:0key$}", 0), format!("{:0key$}", 999));
            assert_eq!(b.min_max, Some((Value::Keyword(lo.into_bytes().into()), Value::Keyword(hi.into_bytes().into()))));
            oracle::WORK.load(Relaxed) - w0
        };
        let (first, second) = (read(), read());
        assert!(first > 1, "{first} summaries");
        (second == first, second, keep)
    };
    // (as an allocator takes them: a value of one byte 48, in a freed block that glibc cannot split)
    assert_eq!(reads(100, 4096), (false, 0, 4096 - 2 * oracle::taken(100)), "kept");
    assert_eq!(reads(1, 4096), (false, 0, 4096 - 96), "the least that a value takes");
    let (again, _, left) = reads(100, 200);
    assert!(again && left == 200, "past what the host allows");
    assert!(reads(1000, 4096).0, "past 1 KiB in all");
}

/// G7 (Codex I10): column sizing calls the host's stop every `COLUMN_TICK` (65,536) rows, as the
/// column merge does, rather than gathering its ticks into the larger interval: of an int column
/// of 2^21 rows, at most 65,536 are walked between two calls.
#[test]
fn column_sizing_polls() {
    let _g = serial();
    let mut s = Schema::new(SchemaId { base: 3018, paths: 0 }, vec![plain_field()], vec![ColumnSpec::new(ColumnKind::Int, false)]);
    s.order_field = Some(0);
    let row = |id: u64, _: &mut Rng| (vec![Some("c".into())], vec![Value::Int(id as i64)]);
    let c = mcase("column_rows", vec![input(Some(&s), 0..(1 << 20), 67, row).part, input(Some(&s), (1 << 20)..(2 << 20), 68, row).part], Some(s));
    let gap = largest_gap_of(&oracle::COLUMN_ROWS, |stop| drop(merge_of(&c, 1).interrupt(stop).prepare().unwrap()));
    assert!(gap <= 1 << 16, "{gap} column rows walked between stop calls");
}

#[test]
fn cancel_while_workers_busy() {
    let _g = serial();
    let c = uniform(4_000, 20_000);
    let mut best = std::time::Duration::MAX;
    for _ in 0..3 {
        LATCH.reset();
        oracle::clear_holds();
        for b in 0..4 {
            oracle::hold_batch(b, &LATCH);
        }
        let d = scratch("busy");
        static STOP: AtomicBool = AtomicBool::new(false);
        static AT: Mutex<Option<std::time::Instant>> = Mutex::new(None);
        STOP.store(false, Relaxed);
        let p = merge_of(&c, 4).scratch(&d).interrupt(|| STOP.load(Relaxed)).prepare().unwrap();
        let stopper = std::thread::spawn(|| {
            let held = LATCH.wait_arrived(4, std::time::Duration::from_secs(10));
            *AT.lock().unwrap() = Some(std::time::Instant::now());
            STOP.store(true, Relaxed);
            held
        });
        let r = p.assemble();
        let end = std::time::Instant::now();
        assert!(stopper.join().unwrap(), "all four workers held in their first batches");
        // termination, whatever the time it took
        let e = r.err().expect("cancelled");
        assert_eq!(e.kind(), io::ErrorKind::Interrupted, "{e}");
        assert_eq!(oracle::WORKERS.load(Relaxed), 0, "every worker joined");
        assert!(empty(&d), "scratch removed");
        best = best.min(end - AT.lock().unwrap().unwrap());
        let _ = std::fs::remove_dir_all(&d);
    }
    oracle::clear_holds();
    // then the time: two timed receives (10 ms each) plus slack, the best of three
    assert!(best <= std::time::Duration::from_millis(20), "cancelled {best:?} after the stop turned true");
}

/// `p.assemble()` on another thread, under a 10 s watchdog: its error's text, a panic's message
/// as `panic: ..`, or None if it never ended.
fn assemble_watched(p: bitbm25::PreparedMerge) -> Option<Result<(), String>> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| p.assemble().map(drop)));
        let r = match r {
            Ok(r) => r.map_err(|e| e.to_string()),
            Err(p) => Err(format!("panic: {}", p.downcast_ref::<String>().cloned().or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string())).unwrap_or_default())),
        };
        let _ = tx.send(r);
    });
    rx.recv_timeout(std::time::Duration::from_secs(10)).ok()
}

/// F10 (I9): the host unwinds, or fails to start a worker, while another worker waits on the
/// byte quota (a quota of 0: every batch past the next to append waits): the stop is set and
/// the waiters woken on the way out, so every worker joins and the merge ends.
#[test]
fn host_unwind_joins_workers() {
    let _g = serial();
    let c = uniform(4_000, 20_000);
    let mut bad = Vec::new();
    for case in ["a panic in append", "a worker that fails to start"] {
        let d = scratch(&format!("unwind-{}", bad.len()));
        oracle::QUOTA_WAITING.store(0, Relaxed);
        let p = merge_of(&c, 4).scratch(&d).prepare().unwrap().queue_bytes(0);
        assert!(p.batch_bounds().len() >= 5, "several batches");
        if case == "a panic in append" {
            oracle::panic_in_append(Some(0));
        } else {
            oracle::fail_spawn(Some(1));
        }
        let r = assemble_watched(p);
        oracle::panic_in_append(None);
        oracle::fail_spawn(None);
        let Some(r) = r else {
            bad.push(format!("{case}: the merge never ended (a worker left waiting on the quota)"));
            continue;
        };
        match r {
            Err(e) if e.contains("injected") => {}
            other => bad.push(format!("{case}: {other:?}")),
        }
        if oracle::WORKERS.load(Relaxed) != 0 || !empty(&d) {
            bad.push(format!("{case}: {} workers left, scratch empty {}", oracle::WORKERS.load(Relaxed), empty(&d)));
        }
        let _ = std::fs::remove_dir_all(&d);
    }
    assert!(bad.is_empty(), "{bad:#?}");
}

/// F10 (I9): a cancel while three workers wait on the quota itself (the fourth held before its
/// own) wakes them: `Interrupted`, every worker joined.
#[test]
fn cancel_during_quota_wait() {
    let _g = serial();
    let c = uniform(4_000, 20_000);
    LATCH.reset();
    oracle::clear_holds();
    oracle::hold_batch(0, &LATCH);
    oracle::QUOTA_WAITING.store(0, Relaxed);
    static STOP: AtomicBool = AtomicBool::new(false);
    STOP.store(false, Relaxed);
    let d = scratch("quotawait");
    let p = merge_of(&c, 4).scratch(&d).interrupt(|| STOP.load(Relaxed)).prepare().unwrap().queue_bytes(0);
    let stopper = std::thread::spawn(|| {
        let t = std::time::Instant::now();
        while oracle::QUOTA_WAITING.load(Relaxed) < 3 && t.elapsed() < std::time::Duration::from_secs(10) {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let waiting = oracle::QUOTA_WAITING.load(Relaxed);
        STOP.store(true, Relaxed);
        waiting
    });
    let r = assemble_watched(p);
    assert_eq!(stopper.join().unwrap(), 3, "three workers waited on the quota");
    oracle::clear_holds();
    let e = r.expect("the merge ended").err().expect("cancelled");
    assert!(e.contains("interrupted"), "{e}");
    assert_eq!(oracle::WORKERS.load(Relaxed), 0, "every worker joined");
    assert!(empty(&d));
    let _ = std::fs::remove_dir_all(&d);
}

/// F10 (I9): an error after a batch took its quota (an encoder past its bound) ends the merge
/// with every reservation released through its owner: the queue holds none at its end.
#[test]
fn error_after_acquisition_releases() {
    let _g = serial();
    let c = uniform(4_000, 20_000);
    let d = scratch("afteracq");
    oracle::set_overrun_batch(Some(2));
    let p = merge_of(&c, 4).scratch(&d).prepare().unwrap();
    oracle::set_overrun_batch(None);
    oracle::QUEUE_LEFT.store(u64::MAX, Relaxed);
    let e = p.assemble().err().expect("refused");
    assert_eq!(refusal(&e), Some("merge-batch-bound"), "{e}");
    assert_eq!(oracle::WORKERS.load(Relaxed), 0);
    assert_eq!(oracle::QUEUE_LEFT.load(Relaxed), 0, "reservations left in the queue at its end");
    assert!(empty(&d));
    let _ = std::fs::remove_dir_all(&d);
}

/// F12 (I11): every growing allocation of a prepared assembly's rows, row maps, ids, fields and
/// finalization (sites E1–E4, E6) is fallible: refused, it is `OutOfMemory`, the scratch
/// removed, the process whole. Each refusal runs in a child of this binary, so an infallible
/// allocation shows as the child's abort. E5's field copies are allocated infallibly, as W0's
/// encoder arrays are and E7's columns (F20, fix round 2): they are charged, not refusable.
#[test]
fn prepared_allocations_fallible() {
    if let Ok(at) = std::env::var("MM_OOM") {
        return oom_child(&at);
    }
    let mut bad = Vec::new();
    let mut seen = Vec::new();
    for (site, name) in oracle::charge_sites().into_iter().filter(|s| (1..=6).contains(&s.0) && !s.1.starts_with("E5 ")) {
        for n in 1..=200usize {
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["prepared_allocations_fallible", "--exact", "--nocapture", "--test-threads=1"])
                .env("MM_OOM", format!("{site}:{n}"))
                .output()
                .unwrap();
            let text = String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
            let line = text.lines().find_map(|l| l.split_once("OOM-RESULT: ")).map(|(_, r)| r.trim().to_string());
            match line.as_deref() {
                Some("done") => {
                    seen.push(format!("{name}: {} refusals", n - 1));
                    break;
                }
                Some("outofmemory") => {}
                Some(other) => {
                    bad.push(format!("{name} #{n}: {other}"));
                    break;
                }
                None => {
                    bad.push(format!("{name} #{n}: the process aborted ({:?}): {}", out.status, text.lines().filter(|l| l.contains("memory allocation") || l.contains("panicked")).collect::<Vec<_>>().join(" | ")));
                    break;
                }
            }
        }
    }
    assert!(bad.is_empty(), "{bad:#?}\n(refusals reached: {seen:?})");
}

fn oom_child(at: &str) {
    let (site, n) = at.split_once(':').unwrap();
    let _g = serial();
    let c = all_sites();
    let d = scratch("oom");
    let p = merge_of(&c, 1).scratch(&d).prepare().unwrap();
    REFUSE_SEEN.store(0, Relaxed);
    REFUSED.store(false, Relaxed);
    REFUSE_MIN.store(1024, Relaxed);
    REFUSE_NTH.store(n.parse().unwrap(), Relaxed);
    REFUSE_SITE.store(site.parse().unwrap(), Relaxed);
    let r = p.assemble();
    REFUSE_SITE.store(0, Relaxed);
    let refused = REFUSED.load(Relaxed);
    let result = match (refused, r) {
        (false, Ok(_)) => "done".to_string(),
        (true, Err(e)) if e.kind() == io::ErrorKind::OutOfMemory => "outofmemory".to_string(),
        (true, other) => format!("refused, but {:?}", other.map(|a| a.len())),
        (false, Err(e)) => format!("an error with nothing refused: {e}"),
    };
    assert!(empty(&d), "scratch removed");
    let _ = std::fs::remove_dir_all(&d);
    println!("OOM-RESULT: {result}");
}

#[test]
fn unprepared_merge_is_w0() {
    let _g = serial();
    let frozen: Json = serde_json::from_str(&std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/w0_merge.json")).unwrap()).unwrap();
    let d = scratch("w0");
    for (c, f) in cases().iter().zip(frozen["cases"].as_array().unwrap()) {
        assert_eq!(f["name"], c.name);
        for r in f["runs"].as_array().unwrap() {
            let threads = r["threads"].as_u64().unwrap() as usize;
            assert_eq!(run_w0(c, threads, &d), without_yielded(r), "{} threads {threads}", c.name);
            // `finish`, W0's no-scratch path, gives the bytes `write_to` froze
            let merge = || {
                let parts: Vec<Part> = c.inputs.iter().map(|i| i.part.clone()).collect();
                match &c.schema {
                    Some(s) => Merge::in_schema(s.clone(), parts),
                    None => Merge::new(parts),
                }
                .unwrap()
                .threads(threads)
            };
            let w = &r["write_to_no_scratch"];
            match merge().finish() {
                Ok(seg) => {
                    let mut bytes = Vec::new();
                    seg.write_to(&mut bytes).unwrap();
                    assert_eq!(json!(hex(&sha256(&bytes))), w["sha256"], "finish: {} threads {threads}", c.name);
                }
                Err(e) => assert_eq!(json!(format!("{:?}", e.kind())), w["kind"], "finish refused as write_to: {} threads {threads}", c.name),
            }
            // positive control: the prepared path's admission differs from W0's, so a W0 path
            // routed through `prepare` would show in `memory_needed` above
            if let Ok(p) = merge().prepare() {
                assert_ne!(p.estimate(), Some(merge().memory_needed() as u64), "{}: the estimate is not W0's", c.name);
            }
        }
    }
    let _ = std::fs::remove_dir_all(&d);
}

/// `j` without its walks' `yielded` counts, which only W0's patch counted.
fn without_yielded(j: &Json) -> Json {
    match j {
        Json::Object(m) => Json::Object(m.iter().filter(|(k, _)| *k != "yielded").map(|(k, v)| (k.clone(), without_yielded(v))).collect()),
        other => other.clone(),
    }
}

/// The W0 merge of `c` as `freeze_w0.rs` ran it, its walks from `TERM_WALKS` (consumed).
fn run_w0(c: &Case, threads: usize, scratch: &Path) -> Json {
    let merge = |threads: usize| {
        let parts: Vec<Part> = c.inputs.iter().map(|i| i.part.clone()).collect();
        match &c.schema {
            Some(s) => Merge::in_schema(s.clone(), parts),
            None => Merge::new(parts),
        }
        .unwrap()
        .threads(threads)
    };
    let walked = |f: &mut dyn FnMut()| {
        let t0 = oracle::TERM_WALKS.load(Relaxed);
        f();
        oracle::TERM_WALKS.load(Relaxed) - t0
    };
    let mut need = 0;
    let need_walks = walked(&mut || need = merge(threads).memory_needed());
    let outcome = |m: Merge| {
        let mut out = Vec::new();
        let t0 = oracle::TERM_WALKS.load(Relaxed);
        let r = m.write_to(&mut out);
        let w = oracle::TERM_WALKS.load(Relaxed) - t0;
        match r {
            Ok(info) => json!({"ok": true, "sha256": hex(&sha256(&out)), "len": out.len(), "info": info_json(&info), "term_walks": {"consumed": w}}),
            Err(e) => json!({"ok": false, "kind": format!("{:?}", e.kind()), "id": refusal(&e), "message": e.to_string(), "bytes_written": out.len(), "term_walks": {"consumed": w}}),
        }
    };
    let j = json!({
        "threads": threads,
        "memory_needed": need,
        "memory_needed_term_walks": {"consumed": need_walks},
        "write_to_no_scratch": outcome(merge(threads)),
        "write_to_scratch": outcome(merge(threads).scratch(scratch)),
        "write_to_memory_needed": outcome(merge(threads).memory(need).scratch(scratch)),
        "memory_without_scratch": outcome(merge(threads).memory(need)),
        "budget_one_under": outcome(merge(threads).memory(need - 1).scratch(scratch)),
    });
    assert!(empty(scratch), "every merge removed its scratch files");
    j
}

// ---- an analyzed row's expansion (C4, I11, I20, I34) ----

fn varint(out: &mut Vec<u8>, mut v: u64) {
    loop {
        let b = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(b);
            return;
        }
        out.push(b | 0x80);
    }
}

/// An analyzed section: per field present (ascending), its terms (ascending) with each one's
/// positions where the field keeps them (else its tf).
fn section(fields: &[(usize, bool, Vec<(Vec<u8>, u32)>)]) -> Vec<u8> {
    let mut out = Vec::new();
    varint(&mut out, fields.len() as u64);
    for (f, keeps, terms) in fields {
        let dl: u64 = terms.iter().map(|t| t.1 as u64).sum();
        varint(&mut out, *f as u64);
        varint(&mut out, dl);
        varint(&mut out, 0);
        varint(&mut out, terms.len() as u64);
        let mut prev: &[u8] = &[];
        for (t, tf) in terms {
            let shared = prev.iter().zip(t.iter()).take_while(|(a, b)| a == b).count();
            varint(&mut out, shared as u64);
            varint(&mut out, (t.len() - shared) as u64);
            out.extend_from_slice(&t[shared..]);
            varint(&mut out, *tf as u64);
            if *keeps {
                // positions 0, 1, ... (deltas 0 then 1); a field of one term only, so they stay
                // below its extent (dl)
                for k in 0..*tf {
                    varint(&mut out, (k > 0) as u64);
                }
            }
            prev = t;
        }
    }
    out
}

/// `n` terms, each the one before it plus one byte: about n²/2 expanded bytes from O(n).
fn chain(n: usize) -> Vec<u8> {
    let terms = (1..=n).map(|k| (vec![b'a'; k], 1)).collect();
    section(&[(0, false, terms)])
}

fn one_field(positions: bool) -> Schema {
    let mut s = Schema::new(SchemaId { base: 4001, paths: 0 }, vec![if positions { field() } else { plain_field() }], vec![]);
    s.order_field = Some(0);
    s
}

fn three_fields() -> Schema {
    let mut s = Schema::new(SchemaId { base: 4002, paths: 0 }, vec![plain_field(), plain_field(), plain_field()], vec![]);
    s.order_field = Some(0);
    s
}

fn builder(s: &Schema, stop: Option<fn() -> bool>) -> Builder {
    let mut o = BuildOptions::default();
    o.schema = Some(s.clone());
    let b = Builder::new(o).unwrap();
    match stop {
        Some(f) => b.interrupt(f),
        None => b,
    }
}

/// Runs the calling test's body in a child process of this binary (true: this is the child),
/// so that an aborting allocation shows as the child's abnormal exit (RED) rather than ending
/// the run.
fn in_child(name: &str) -> bool {
    if std::env::var("MERGE_MEMORY_CHILD").as_deref() == Ok(name) {
        return true;
    }
    let out = std::process::Command::new(std::env::current_exe().unwrap()).args([name, "--exact", "--nocapture", "--test-threads=1"]).env("MERGE_MEMORY_CHILD", name).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success() && text.contains("1 passed"), "child {name}: {:?}\n{text}", out.status);
    false
}

fn oom<T: std::fmt::Debug>(r: io::Result<T>, what: &str) {
    let e = r.err().unwrap_or_else(|| panic!("{what}: no error"));
    assert_eq!(e.kind(), io::ErrorKind::OutOfMemory, "{what}: {e}");
}

#[test]
fn analyzed_expansion_fallible() {
    if !in_child("analyzed_expansion_fallible") {
        return;
    }
    let _g = serial();
    oracle::set_term_bytes_limit(64 << 20);
    let n = 11_580usize;
    let sec = chain(n);
    assert!(sec.len() < 64 << 10, "{}", sec.len());
    let s = one_field(false);
    let mut b = builder(&s, None);
    b.add_analyzed(1, 1, &sec, &[]).unwrap();
    assert_eq!(oracle::new_key_bytes(), (n * (n + 1) / 2) as u64, "pass 1's sum is the keys pass 2 holds");
    drop(b);
    let mut b = builder(&s, None);
    CEILING.store(NOW.load(Relaxed) + (32 << 20), Relaxed);
    let r = b.add_analyzed(1, 1, &sec, &[]);
    CEILING.store(0, Relaxed);
    oom(r, "past the ceiling");
    oom(b.add_analyzed(2, 1, &section(&[(0, false, vec![(b"z".to_vec(), 1)])]), &[]), "a poisoned builder");
    oom(b.finish().map(|_| ()), "a poisoned builder's finish");
    oracle::set_term_bytes_limit(0);
}

/// Per pass (0: none, 1: check, 2: pass 1, 3: pass 2): stop calls, and the largest terms, bytes
/// and positions read between two of them.
static CALLS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
static GAP: [[AtomicU64; 3]; 4] = [const { [const { AtomicU64::new(0) }; 3] }; 4];
static LAST: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
/// The pass, and its call (1-based), at which `counting` returns true (pass 0: never).
static STOP_AT: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

fn pass_index() -> usize {
    match oracle::expansion_pass() {
        Some("check") => 1,
        Some("pass1") => 2,
        Some("pass2") => 3,
        _ => 0,
    }
}

fn reset_gaps(stop_pass: u64, stop_call: u64) {
    for p in 0..4 {
        CALLS[p].store(0, Relaxed);
        for k in 0..3 {
            GAP[p][k].store(0, Relaxed);
        }
    }
    let now = [&oracle::EXPANDED_TERMS, &oracle::EXPANDED_BYTES, &oracle::EXPANDED_POSITIONS].map(|c| c.load(Relaxed));
    for k in 0..3 {
        LAST[k].store(now[k], Relaxed);
    }
    STOP_AT[0].store(stop_pass, Relaxed);
    STOP_AT[1].store(stop_call, Relaxed);
}

fn counting() -> bool {
    let p = pass_index();
    let now = [&oracle::EXPANDED_TERMS, &oracle::EXPANDED_BYTES, &oracle::EXPANDED_POSITIONS].map(|c| c.load(Relaxed));
    for k in 0..3 {
        GAP[p][k].fetch_max(now[k] - LAST[k].swap(now[k], Relaxed), Relaxed);
    }
    let n = CALLS[p].fetch_add(1, Relaxed) + 1;
    STOP_AT[0].load(Relaxed) == p as u64 && STOP_AT[1].load(Relaxed) == n
}

fn gaps(p: usize) -> [u64; 3] {
    std::array::from_fn(|k| GAP[p][k].load(Relaxed))
}

#[test]
fn analyzed_expansion_interruptible() {
    let _g = serial();
    oracle::set_term_bytes_limit(64 << 20);
    let sec = chain(11_580);
    let s = one_field(false);
    reset_gaps(0, 0);
    bitbm25::decode_analyzed(&s, 1, &sec, &mut bitbm25::CheckOnly, &counting).unwrap();
    let mut b = builder(&s, Some(counting));
    b.add_analyzed(1, 1, &sec, &[]).unwrap();
    for (p, name) in [(1, "check"), (2, "pass 1"), (3, "pass 2")] {
        let [terms, bytes, _] = gaps(p);
        assert!(CALLS[p].load(Relaxed) > 1, "{name} polls");
        assert!(terms <= 4_096 && bytes <= 1 << 20, "{name}: {terms} terms, {bytes} bytes between calls");
    }
    // a stop in the check, then in pass 1: Interrupted before the next pass starts
    reset_gaps(1, 2);
    let e = bitbm25::decode_analyzed(&s, 1, &sec, &mut bitbm25::CheckOnly, &counting).err().unwrap();
    assert_eq!(e.kind(), io::ErrorKind::Interrupted);
    reset_gaps(2, 2);
    let mut b = builder(&s, Some(counting));
    let e = b.add_analyzed(1, 1, &sec, &[]).err().unwrap();
    assert_eq!(e.kind(), io::ErrorKind::Interrupted);
    assert_eq!(CALLS[3].load(Relaxed), 0, "pass 2 never started");
    reset_gaps(0, 0);
    b.add_analyzed(2, 1, &section(&[(0, false, vec![(b"z".to_vec(), 1)])]), &[]).unwrap();
    assert_eq!(b.finish().unwrap().info().rows, 1, "an interrupted pass 1 leaves the builder whole");
    oracle::set_term_bytes_limit(0);
}

/// F11 (ruling 476 overturned): one term of 3 MiB does not suspend byte polling: the decoder
/// copies it a mebibyte at a time, polling between, in the check and both builder passes.
#[test]
fn large_term_polls() {
    let _g = serial();
    oracle::set_term_bytes_limit(64 << 20);
    let s = one_field(false);
    let sec = section(&[(0, false, vec![(vec![b'x'; 3 << 20], 1)])]);
    reset_gaps(0, 0);
    bitbm25::decode_analyzed(&s, 1, &sec, &mut bitbm25::CheckOnly, &counting).unwrap();
    let mut b = builder(&s, Some(counting));
    b.add_analyzed(1, 1, &sec, &[]).unwrap();
    let mut bad = Vec::new();
    for (p, name) in [(1, "check"), (2, "pass 1"), (3, "pass 2")] {
        let bytes = gaps(p)[1];
        if bytes > 1 << 20 {
            bad.push(format!("{name}: {bytes} bytes between calls"));
        }
    }
    oracle::set_term_bytes_limit(0);
    assert!(bad.is_empty(), "{bad:#?}");
}

#[test]
fn positions_loop_polls() {
    let _g = serial();
    let s = one_field(true);
    let sec = section(&[(0, true, vec![(b"p".to_vec(), 1 << 22)])]);
    reset_gaps(0, 0);
    bitbm25::decode_analyzed(&s, 1, &sec, &mut bitbm25::CheckOnly, &counting).unwrap();
    let mut b = builder(&s, Some(counting));
    b.add_analyzed(1, 1, &sec, &[]).unwrap();
    for (p, name) in [(1, "check"), (2, "pass 1"), (3, "pass 2")] {
        let positions = gaps(p)[2];
        assert!(CALLS[p].load(Relaxed) >= 15, "{name}: {} calls", CALLS[p].load(Relaxed));
        assert!(positions <= 1 << 18, "{name}: {positions} positions between calls");
    }
}

/// G7 (Codex I10): positions are counted across terms: 16 terms of 200,000 positions each (no
/// one of them reaching the interval alone, all of them far under the term and byte intervals)
/// read at most 2^18 positions between two calls, or after the last, in the check and in the
/// builder's two passes.
#[test]
fn positions_poll_across_terms() {
    let _g = serial();
    let s = one_field(true);
    let sec = section(&[(0, true, (0..16u8).map(|k| (vec![b'a' + k], 200_000)).collect())]);
    // the most positions read between two calls of `counting`, or after its last, over `f`
    let most = |f: &mut dyn FnMut()| {
        reset_gaps(0, 0);
        f();
        let tail = oracle::EXPANDED_POSITIONS.load(Relaxed) - LAST[2].load(Relaxed);
        (0..4).map(|p| gaps(p)[2]).fold(tail, u64::max)
    };
    let check = most(&mut || bitbm25::decode_analyzed(&s, 1, &sec, &mut bitbm25::CheckOnly, &counting).unwrap());
    let passes = most(&mut || builder(&s, Some(counting)).add_analyzed(1, 1, &sec, &[]).unwrap());
    assert!(check <= 1 << 18 && passes <= 1 << 18, "check: {check}, builder passes: {passes} positions between calls");
}

/// Runs `pass`'s caller over `sec` (`check`: `decode_analyzed` into `CheckOnly`; else a fresh
/// builder's `add_analyzed`).
fn expand(s: &Schema, fields: usize, sec: &[u8], pass: &str) -> io::Result<()> {
    match pass {
        "check" => bitbm25::decode_analyzed(s, fields, sec, &mut bitbm25::CheckOnly, &|| false),
        _ => builder(s, None).add_analyzed(1, fields, sec, &[]),
    }
}

#[test]
fn analyzed_decoder_fallible() {
    if !in_child("analyzed_decoder_fallible") {
        return;
    }
    let _g = serial();
    let mib = vec![b'm'; 1 << 20];
    // the decoder's term buffer
    let (one, s1) = (section(&[(0, false, vec![(mib.clone(), 1)])]), one_field(false));
    CEILING.store(NOW.load(Relaxed) + (512 << 10), Relaxed);
    let r = bitbm25::decode_analyzed(&s1, 1, &one, &mut bitbm25::CheckOnly, &|| false);
    CEILING.store(0, Relaxed);
    oom(r, "a 1 MiB term");
    // its position list
    let (wide, sp) = (section(&[(0, true, vec![(b"p".to_vec(), 1 << 22)])]), one_field(true));
    CEILING.store(NOW.load(Relaxed) + (8 << 20), Relaxed);
    let r = bitbm25::decode_analyzed(&sp, 1, &wide, &mut bitbm25::CheckOnly, &|| false);
    CEILING.store(0, Relaxed);
    oom(r, "2^22 positions");
    // the lexicon key of that 1 MiB term, under three fields
    let s3 = three_fields();
    let three = section(&[(1, false, vec![(mib.clone(), 1)])]);
    let mut b = builder(&s3, None);
    CEILING.store(NOW.load(Relaxed) + (3 << 19), Relaxed);
    let r = b.add_analyzed(1, 3, &three, &[]);
    CEILING.store(0, Relaxed);
    oom(r, "the lexicon key of a 1 MiB term");
    // the hook: every (pass, site) pair each pass reaches, at its first and its last ordinal
    let small = section(&[(0, true, vec![(b"alpha".to_vec(), 2), (b"beta".to_vec(), 3)])]);
    let multi = section(&[(0, false, vec![(b"a".to_vec(), 1)]), (2, false, vec![(b"b".to_vec(), 2)])]);
    for (s, fields, sec, reach) in [
        (&sp, 1, &small, vec![("check", "term"), ("check", "positions"), ("pass1", "term"), ("pass1", "positions"), ("pass1", "map"), ("pass2", "term"), ("pass2", "positions"), ("pass2", "key"), ("pass2", "posting")]),
        (&s3, 3, &multi, vec![("pass1", "lexicon_key"), ("pass2", "lexicon_key"), ("pass2", "key"), ("pass2", "posting")]),
    ] {
        expand(s, fields, sec, "check").unwrap();
        expand(s, fields, sec, "pass1").unwrap();
        let counts = oracle::reservation_counts();
        for (pass, site) in reach {
            let n = counts.iter().find(|c| c.0 == pass && c.1 == site).unwrap_or_else(|| panic!("{pass} reaches {site}: {counts:?}")).2;
            for ordinal in [1, n] {
                oracle::fail_reservation(Some((pass, site, ordinal))).unwrap();
                let r = expand(s, fields, sec, pass);
                oracle::fail_reservation(None).unwrap();
                oom(r, &format!("{pass}:{site}:{ordinal}"));
            }
        }
    }
}

#[test]
fn input_size_is_w0s() {
    let _g = serial();
    for c in w0_cases().iter().chain(&[all_sites(), long_key_case()]) {
        for p in &c.parts {
            assert!(oracle::section_bytes_match(&p.segment), "{}", c.name);
        }
    }
}


/// F6: a highlight's reservations fail cleanly. Each one that a highlight, TIN's merge, its tags,
/// the marks' scores, their fragments, the top ones and their HTML reach fails, at its first
/// ordinal and at its last, as OutOfMemory (never a panic or an abort); every highlight site is
/// reached; and each call succeeds with the hook off.
#[test]
fn highlight_reservations_fail_cleanly() {
    use bitbm25::{fragment_html, fragments, mark_scores, merge_touching, render_tags, top_fragments, Highlighter, Highlights, PositionGaps, Query, TextValue, TinqlOptions};
    let _g = serial();
    let a: Analyzer = "standard".parse().unwrap();
    let text = "the apple grower and the apple pie: an apple a day, the house of apples & <pie>";
    let mut positions = TinqlOptions::default();
    positions.positions = true;
    let q = Query::parse_tin_leaf(&a, PositionGaps::Collapse, "apple OR \"the house\" OR pi*", &positions).unwrap().0;
    let hl = Highlighter::new(&[q]).unwrap();
    let h: Highlights = hl.highlights(&a, PositionGaps::Collapse, TextValue::One(text)).unwrap();
    let merged = merge_touching(&h.marks, &|| false).unwrap();
    let scores = mark_scores(&h, None).unwrap();
    let toks = || h.tokens.iter().map(|(_, r)| r.clone());
    let f = fragments(toks(), &scores, 24).unwrap();
    assert!(!h.marks.is_empty() && f.len() > 1, "a weak input: {h:?} {f:?}");
    let steps: [(&str, &dyn Fn() -> io::Result<()>); 7] = [
        ("highlights", &|| hl.highlights(&a, PositionGaps::Collapse, TextValue::One(text)).map(drop)),
        ("merge_touching", &|| merge_touching(&h.marks, &|| false).map(drop)),
        ("render_tags", &|| render_tags(text, &merged, &h.parts, "<b class=\"$QUERY_PART\">", "</b>").map(drop)),
        ("mark_scores", &|| mark_scores(&h, None).map(drop)),
        ("fragments", &|| fragments(toks(), &scores, 24).map(drop)),
        ("top_fragments", &|| top_fragments(&f, 0, 0, true).map(drop)),
        ("fragment_html", &|| fragment_html(text, &f[0], "<b>", "</b>").map(drop)),
    ];
    let mut reached = std::collections::BTreeSet::new();
    for (name, step) in steps {
        step().unwrap_or_else(|e| panic!("{name}: {e}"));
        let counts: Vec<_> = oracle::reservation_counts().into_iter().filter(|c| c.0 == "highlight").collect();
        assert!(!counts.is_empty(), "{name} reaches no highlight reservation");
        for (pass, site, n) in counts {
            reached.insert(site);
            for ordinal in [1, n] {
                oracle::fail_reservation(Some((pass, site, ordinal))).unwrap();
                let r = step();
                oracle::fail_reservation(None).unwrap();
                oom(r, &format!("{name}: {site}:{ordinal}"));
            }
        }
        step().unwrap_or_else(|e| panic!("{name}, after: {e}"));
    }
    assert_eq!(reached.into_iter().collect::<Vec<_>>(), ["marks", "placed", "render", "rows", "slots", "terms", "tokens"]);
}

/// Finding 2 (fixes-fr2): a highlight refused inside its analysis reports that refusal, the first
/// error. Placement refused at its first new term, while a position limit of 32 is passed later
/// in the value (before finding 2: the analysis ran on, and its overflow was returned): the
/// refusal is returned, not the overflow, with a proved bound (no budget) and held to a budget
/// under its bound alike. (Whether the analysis stops at the refusal is
/// `highlight_refusal_stops_the_analysis`'s.)
#[test]
fn highlight_refusal_keeps_the_first_error() {
    use bitbm25::{Budget, Downstream, Highlighter, PositionGaps, Query, TinqlOptions};
    let _g = serial();
    let a = Analyzer::whitespace();
    let text: String = (0..64).map(|i| format!("w{i} ")).collect();
    let q = Query::parse_tin_leaf(&a, PositionGaps::Collapse, "w1", &TinqlOptions::default()).unwrap().0;
    let hl = Highlighter::new(&[q]).unwrap();
    let value = TextValue::One(&text);
    let bound = hl.bound(&a, &value, false, &Downstream::default());
    for (regime, budget) in [("proved", Budget::NONE), ("held to a budget", Budget { bytes: bound - 1, then: Downstream::default() })] {
        oracle::set_position_limit(32);
        let overflow = hl.highlights_within(&a, PositionGaps::Collapse, value, false, &budget).expect_err("64 positions pass 32");
        oracle::fail_reservation(Some(("highlight", "terms", 1))).unwrap();
        let r = hl.highlights_within(&a, PositionGaps::Collapse, value, false, &budget);
        oracle::fail_reservation(None).unwrap();
        oracle::set_position_limit(0);
        assert_ne!(overflow.kind(), io::ErrorKind::OutOfMemory, "{regime}: {overflow}");
        let e = r.expect_err("refused");
        assert_eq!(e.kind(), io::ErrorKind::OutOfMemory, "{regime}: the refusal, not the overflow after it: {e}");
    }
}

/// Fix round 4 (I1): a value held to its budget stops at a refusal by unwinding from it to its
/// placement's start; any other panic inside that placement reaches the caller as it came, not as
/// a refusal. Held a byte under its bound, the highlight panics at its tenth token; unhooked, the
/// same call is admitted.
#[test]
fn highlight_held_placement_passes_a_panic_on() {
    use bitbm25::{Budget, Downstream, Highlighter, PositionGaps, Query, TinqlOptions};
    use std::panic::{catch_unwind, AssertUnwindSafe};
    let _g = serial();
    let a = Analyzer::whitespace();
    let text: String = (0..64).map(|i| format!("w{i} ")).collect();
    let q = Query::parse_tin_leaf(&a, PositionGaps::Collapse, "w1", &TinqlOptions::default()).unwrap().0;
    let hl = Highlighter::new(&[q]).unwrap();
    let value = TextValue::One(&text);
    let budget = Budget { bytes: hl.bound(&a, &value, false, &Downstream::default()) - 1, then: Downstream::default() };
    oracle::panic_in_placement(Some(10));
    let r = catch_unwind(AssertUnwindSafe(|| hl.highlights_within(&a, PositionGaps::Collapse, value, false, &budget)));
    oracle::panic_in_placement(None);
    match r {
        Err(p) => assert_eq!(p.downcast_ref::<&str>().copied(), Some("injected panic in a highlight's placement")),
        Ok(r) => panic!("the panic came back as {:?}", r.map(|h| h.marks.len()).map_err(|e| e.kind())),
    }
    assert!(hl.highlights_within(&a, PositionGaps::Collapse, value, false, &budget).is_ok(), "admitted unhooked");
}

/// Finding 2 (fixes-fr2): the engine's out-of-memory error allocates nothing to report itself (a
/// formatted message needs the heap that just ran out): it carries no payload, at every highlight
/// site placement and marking reach.
#[test]
fn highlight_out_of_memory_carries_no_payload() {
    use bitbm25::{Highlighter, PositionGaps, Query, TinqlOptions};
    let _g = serial();
    let a: Analyzer = "standard".parse().unwrap();
    let text = "the apple grower and the apple pie: an apple a day, the house of apples";
    let mut positions = TinqlOptions::default();
    positions.positions = true;
    let q = Query::parse_tin_leaf(&a, PositionGaps::Collapse, "apple OR \"the house\" OR pi*", &positions).unwrap().0;
    let hl = Highlighter::new(&[q]).unwrap();
    let mut wrong = Vec::new();
    for site in ["placed", "terms", "rows", "marks", "slots", "tokens"] {
        oracle::fail_reservation(Some(("highlight", site, 1))).unwrap();
        let r = hl.highlights(&a, PositionGaps::Collapse, TextValue::One(text));
        oracle::fail_reservation(None).unwrap();
        match r {
            Err(e) if e.kind() == io::ErrorKind::OutOfMemory && e.get_ref().is_none() => {}
            Err(e) => wrong.push(format!("{site}: {:?} with payload {:?}", e.kind(), e.get_ref().map(|p| p.to_string()))),
            Ok(_) => wrong.push(format!("{site}: not refused")),
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Finding 2 (fixes-fr2): a refusal inside the analysis of a value held to its budget stops it
/// (fix round 3, I2: only there can the budget refuse it; with a proved bound a refusal is an
/// allocation failure or a bug, and the analysis runs on storing nothing). Held to a budget under
/// its bound and refused at its first new term, a highlight of 2 MiB returns in a fraction of the
/// time the whole highlight within that budget takes (before: the analysis ran to the value's end,
/// storing nothing).
#[test]
fn highlight_refusal_stops_the_analysis() {
    use bitbm25::{Budget, Downstream, Highlighter, PositionGaps, Query, TinqlOptions};
    let _g = serial();
    let a: Analyzer = "standard stem=english".parse().unwrap();
    let words = ["running", "apples", "grower", "houses", "quickly", "seasons", "the", "of"];
    let mut text = String::new();
    for i in 0.. {
        if text.len() >= 2 << 20 {
            break;
        }
        text.push_str(words[i % words.len()]);
        text.push(' ');
    }
    let q = Query::parse_tin_leaf(&a, PositionGaps::Collapse, "apple", &TinqlOptions::default()).unwrap().0;
    let hl = Highlighter::new(&[q]).unwrap();
    let budget = Budget { bytes: hl.bound(&a, &TextValue::One(&text), false, &Downstream::default()) - 1, then: Downstream::default() };
    let time = |refuse: bool| {
        (0..2)
            .map(|_| {
                if refuse {
                    oracle::fail_reservation(Some(("highlight", "terms", 1))).unwrap();
                }
                let t = std::time::Instant::now();
                let r = hl.highlights_within(&a, PositionGaps::Collapse, TextValue::One(&text), false, &budget);
                let took = t.elapsed();
                oracle::fail_reservation(None).unwrap();
                assert_eq!(r.is_err(), refuse, "refused: {refuse}");
                took
            })
            .min()
            .unwrap()
    };
    let (whole, refused) = (time(false), time(true));
    assert!(refused * 4 < whole, "refused at the first term in {refused:?}; the whole highlight took {whole:?}");
}
