//! CREATE INDEX and REINDEX (spec "Building"). The heap scan feeds the engine's `Builder`; when it
//! holds `maintenance_work_mem`, it is written to a file in `pgsql_tmp` and a new one starts. At the
//! end those files are merged as `merge_plan` says, still in `pgsql_tmp` (mapped, so memory stays
//! bounded), and only the segments left are copied into the index's pages.
//!
//! With workers Postgres plans for the build (`ii_ParallelWorkers`, execution-scale spec §2), the
//! leader and each worker run the build callback over a shared parallel heap scan, each writing its
//! files `p<participant>-<n>.seg` into the leader's scratch directory (ruling R15); the leader then
//! merges every participant's files and publishes once, as a serial build does.
//!
//! With `partition_by` (execution-scale spec §5) the pre-pass chooses key ranges, and every
//! participant routes each row to its range's builder (files `[p<participant>-]r<range>-<n>.seg`);
//! each range's files are merged apart, so no segment spans two ranges.

use std::ffi::c_char;
use std::fs::File;
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::*};
use std::sync::Arc;
use std::time::Instant;

use bitbm25::{BuildOptions, Builder, Merge, Part, Segment};
use pgrx::prelude::*;
use pgrx::{PgMemoryContexts, PgRelation};

use crate::descriptor::{Descriptor, PathDesc, Ranges};
use crate::ids::pack;
use crate::inject::injection_point;
use crate::row::OwnedRow;
use crate::page::chain::{ChainWriter, WriteMode};
use crate::page::manifest::{structure_lock, swap, Delta, SegmentEntry, StructureGuard};
use crate::page::meta::new_chain_id;
use crate::page::stamp::Kind;

/// Segments a build cut because its builder reached `maintenance_work_mem`, files it wrote, and
/// sizing passes it ran (for tests).
pub(crate) static CUTS: AtomicU64 = AtomicU64::new(0);
pub(crate) static FILES: AtomicU64 = AtomicU64::new(0);
pub(crate) static SIZING_PASSES: AtomicU64 = AtomicU64::new(0);

/// Where the last build's `partition_by` cuts came from: "statistics" or "sample".
#[cfg(any(test, feature = "pg_test"))]
pub(crate) static BOUNDARY_SOURCE: std::sync::Mutex<&'static str> = std::sync::Mutex::new("");

/// The workers the last parallel build launched, the parallel builds restarted serially, and the
/// last build's summary NOTICE (tests).
#[cfg(any(test, feature = "pg_test"))]
pub(crate) static WORKERS_LAUNCHED: AtomicU64 = AtomicU64::new(0);
#[cfg(any(test, feature = "pg_test"))]
pub(crate) static RESTARTS: AtomicU64 = AtomicU64::new(0);
#[cfg(any(test, feature = "pg_test"))]
pub(crate) static LAST_SUMMARY: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// A directory for one operation's temporary files, in the tablespace's `pgsql_tmp`, named
/// `pgsql_tmp<pid>.bitbm25.<n>` so Postgres removes it at startup after a crash. Removed when dropped.
pub(crate) struct TempDir(pub(crate) PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub(crate) fn scratch_dir(tablespace: pg_sys::Oid) -> TempDir {
    static N: AtomicU64 = AtomicU64::new(0);
    let mut path = [0 as std::ffi::c_char; pg_sys::MAXPGPATH as usize];
    // SAFETY: a MAXPGPATH buffer, as TempTablespacePath asks; MakePGDirectory makes the
    // tablespace's pgsql_tmp if it doesn't exist yet (EEXIST is fine).
    let base = unsafe {
        pg_sys::TempTablespacePath(path.as_mut_ptr(), tablespace);
        pg_sys::MakePGDirectory(path.as_ptr());
        std::ffi::CStr::from_ptr(path.as_ptr()).to_string_lossy().into_owned()
    };
    let dir = PathBuf::from(base).join(format!("pgsql_tmp{}.bitbm25.{}", std::process::id(), N.fetch_add(1, Relaxed)));
    std::fs::create_dir_all(&dir).unwrap_or_else(|e| crate::diag::raise_io(&format!("create {}", dir.display()), e));
    TempDir(dir)
}

/// The build's progress subphases (`PROGRESS_CREATEIDX_SUBPHASE`), named by `ambuildphasename`.
const PHASE_SCAN: i64 = 2;
const PHASE_MERGE: i64 = 3;
const PHASE_PUBLISH: i64 = 4;

fn progress(phase: i64) {
    // SAFETY: the backend's own progress slot, as index_build and btbuild update it.
    unsafe { pg_sys::pgstat_progress_update_param(pg_sys::PROGRESS_CREATEIDX_SUBPHASE as i32, phase) }
}

/// `ambuildphasename`: the names `pg_stat_progress_create_index` shows for the subphases.
#[pg_guard]
pub(crate) unsafe extern "C-unwind" fn ambuildphasename(phase: i64) -> *mut c_char {
    let name: &'static std::ffi::CStr = match phase {
        p if p == i64::from(pg_sys::PROGRESS_CREATEIDX_SUBPHASE_INITIALIZE) => c"initializing",
        PHASE_SCAN => c"scanning table",
        PHASE_MERGE => c"merging segments",
        PHASE_PUBLISH => c"publishing segments",
        _ => return std::ptr::null_mut(),
    };
    name.as_ptr().cast_mut() // a static string, as btbuildphasename returns
}

struct State {
    index: pg_sys::Relation,
    /// One builder per key range (`partition_by`: the descriptor's ranges, then the NULL range),
    /// else one.
    builders: Vec<Option<Builder>>,
    desc: Arc<Descriptor>,
    types: Vec<pg_sys::Oid>,
    /// Each builder's memory: the build's budget over the builders.
    limit: usize,
    /// Ruling R26's row cut: with `target_segment_count`, a file every this many rows as well, so
    /// a build writes at least about that many files. None under `partition_by`, whose ranges are
    /// the segments.
    cut_rows: Option<u64>,
    /// Rows in each builder.
    builder_rows: Vec<u64>,
    /// `partition_by`'s key columns, by engine column number; empty without it.
    key_cols: Vec<usize>,
    /// Where files go (the leader's scratch directory, which a worker never owns) and their names'
    /// prefix: `build-` serially, `p<participant>-` in a parallel build.
    dir: PathBuf,
    prefix: String,
    files: Vec<PathBuf>,
    /// Each file's key range (0 without `partition_by`).
    file_ranges: Vec<u16>,
    rows: u64,
    tmp: PgMemoryContexts,
    /// A parallel build's shared state: a row with a jsonb path the descriptor lacks restarts the
    /// build serially (R16) rather than extending the descriptor, which only the leader may.
    parallel: Option<Shared>,
}

impl State {
    /// A build's state over `desc`: `budget` bytes of builders, R26's `cut_rows`, files named
    /// `prefix`.. in `dir`.
    fn new(index: &PgRelation, desc: Arc<Descriptor>, budget: usize, cut_rows: Option<u64>, dir: PathBuf, prefix: String, parallel: Option<Shared>) -> State {
        let key_cols = desc.key_columns();
        let builders = desc.ranges.as_ref().map_or(1, |r| usize::from(r.count) + 1);
        State {
            index: index.as_ptr(),
            builders: (0..builders).map(|_| None).collect(),
            desc,
            types: crate::row::key_types(index),
            limit: budget / builders,
            cut_rows: if key_cols.is_empty() { cut_rows } else { None },
            builder_rows: vec![0; builders],
            key_cols,
            dir,
            prefix,
            files: Vec::new(),
            file_ranges: Vec::new(),
            rows: 0,
            tmp: PgMemoryContexts::new("bitbm25 build row"),
            parallel,
        }
    }

    /// Writes range `range`'s builder out as the next file.
    fn cut(&mut self, range: usize) {
        let Some(b) = self.builders[range].take() else { return };
        self.builder_rows[range] = 0;
        let name = if self.key_cols.is_empty() { format!("{}{}.seg", self.prefix, self.files.len()) } else { format!("{}r{range}-{}.seg", self.prefix, self.files.len()) };
        let path = self.dir.join(name);
        let mut out = BufWriter::new(File::create(&path).unwrap_or_else(|e| crate::diag::raise_io(&format!("create {}", path.display()), e)));
        b.write_to(&mut out).and_then(|_| std::io::Write::flush(&mut out)).unwrap_or_else(|e| crate::diag::raise_io(&format!("write {}", path.display()), e));
        FILES.fetch_add(1, Relaxed);
        self.files.push(path);
        self.file_ranges.push(u16::try_from(range).expect("ranges fit u16"));
    }

    /// Writes every builder out.
    fn cut_all(&mut self) {
        for r in 0..self.builders.len() {
            self.cut(r);
        }
    }
}

#[pg_guard]
unsafe extern "C-unwind" fn callback(_index: pg_sys::Relation, tid: pg_sys::ItemPointer, values: *mut pg_sys::Datum, isnull: *mut bool, _alive: bool, state: *mut std::ffi::c_void) {
    // SAFETY: the build scan's arguments; `state` is our State.
    unsafe {
        let s = &mut *state.cast::<State>();
        if s.parallel.as_ref().is_some_and(Shared::restarting) {
            return; // the build restarts serially: the rest of this participant's rows are skipped
        }
        let id = pack(*tid);
        let tmp = s.tmp.value();
        let mut row = PgMemoryContexts::For(tmp).switch_to(|_| OwnedRow::from_datums(&s.desc, values, isnull, &s.types));
        if !row.new_paths.is_empty() {
            if let Some(shared) = &s.parallel {
                shared.restart(&s.desc, &row.new_paths);
                pg_sys::MemoryContextReset(tmp);
                return;
            }
            // a row the pre-pass's snapshot didn't see (CREATE INDEX CONCURRENTLY) brings paths:
            // the segments so far are cut, the extended descriptor is published before any
            // segment that references it, and the row is converted again under it
            s.cut_all();
            s.desc = crate::descriptor::extend(&PgRelation::from_pg(s.index), &row.new_paths);
            row = PgMemoryContexts::For(tmp).switch_to(|_| OwnedRow::from_datums(&s.desc, values, isnull, &s.types));
        }
        pg_sys::MemoryContextReset(tmp);
        if !row.is_indexed(&s.desc) {
            return;
        }
        // the row's key range (spec §5): its builder
        let range = usize::from(s.desc.range_of_row(&s.key_cols, &row.values));
        let b = s.builders[range].get_or_insert_with(|| s.desc.build_builder());
        // a row past the position limits names itself (C16: stored before the limit was in force)
        row.add_to(b, id).unwrap_or_else(|e| crate::pending::raise_raw_refusal(&PgRelation::from_pg(s.index), &s.desc, id, &row, e));
        s.rows += 1;
        s.builder_rows[range] += 1;
        if b.memory_bytes() > s.limit {
            CUTS.fetch_add(1, Relaxed);
            s.cut(range);
        } else if s.cut_rows.is_some_and(|n| s.builder_rows[range] >= n) {
            s.cut(range);
        }
    }
}

/// The options the index's segments were built with, from its metapage: what every later segment
/// (a flush's, the pending rows') is built with too, whatever ALTER INDEX has set since. Segments
/// that differ in k1, b or analysis can't be searched or merged together.
pub(crate) fn built_options(rel: &PgRelation, meta: &crate::page::meta::Meta) -> BuildOptions {
    crate::descriptor::read_descriptor(rel, meta).build_options()
}

/// What the pre-pass gathers: each declared text field's (raw bytes, non-NULL values), and the
/// descriptor with every jsonb path found.
struct Sizing {
    desc: Descriptor,
    bytes: Vec<(u64, u64)>,
    sizing: bool,
    seen: i64,
    limit: i64,
    /// `partition_by`'s key sample, when no statistics give the distribution.
    sample: Option<Sample>,
    /// The last row's heap block. Under `synchronize_seqscans` the scan may begin where another scan
    /// is and come round to the table's start, where paths are numbered from: it then looks for them
    /// anew, and those it had found (`found`, after the `given` ones) follow.
    block: u64,
    given: usize,
    found: Vec<PathDesc>,
}

/// Keys the pre-pass samples for `partition_by`'s cuts: Postgres's ANALYZE sample size for the
/// default statistics target.
const SAMPLE_KEYS: usize = 30_000;

/// The pre-pass's reservoir of `partition_by` keys (Algorithm R). Its seed is fixed, so a build
/// over the same rows cuts the same ranges every time.
struct Sample {
    keys: Vec<Vec<bitbm25::Value<'static>>>,
    /// Keys offered (NULL ones are not: they form the NULL range).
    seen: u64,
    rng: u64,
    /// Each key column: its index column (0-based), type and kind.
    cols: Vec<(usize, pg_sys::Oid, bitbm25::ColumnKind)>,
    tmp: PgMemoryContexts,
}

impl Sample {
    fn new(desc: &Descriptor, types: &[pg_sys::Oid]) -> Sample {
        let cols = desc
            .base
            .partition_by
            .iter()
            .map(|&c| {
                let d = desc.base.columns.iter().find(|d| d.column == c).expect("partition_by names covered columns");
                let at = c as usize - 1;
                (at, types[at], d.kind.clone())
            })
            .collect();
        Sample { keys: Vec::new(), seen: 0, rng: 0x9e37_79b9_7f4a_7c15, cols, tmp: PgMemoryContexts::new("bitbm25 key sample") }
    }

    /// SplitMix64.
    fn next(&mut self) -> u64 {
        self.rng = self.rng.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.rng;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// Offers one row's index values.
    unsafe fn offer(&mut self, values: *const pg_sys::Datum, isnull: *const bool) {
        // SAFETY: the build scan's arrays, one entry per index column.
        unsafe {
            if self.cols.iter().any(|&(c, ..)| *isnull.add(c)) {
                return;
            }
            self.seen += 1;
            let at = if self.keys.len() < SAMPLE_KEYS {
                self.keys.len()
            } else {
                match usize::try_from(self.next() % self.seen) {
                    Ok(j) if j < SAMPLE_KEYS => j,
                    _ => return,
                }
            };
            let tmp = self.tmp.value();
            let key = PgMemoryContexts::For(tmp).switch_to(|_| self.cols.iter().map(|(c, t, k)| crate::row::scalar(*values.add(*c), *t, k)).collect());
            pg_sys::MemoryContextReset(tmp);
            if at == self.keys.len() {
                self.keys.push(key);
            } else {
                self.keys[at] = key;
            }
        }
    }
}

/// `partition_by`'s key distribution from ANALYZE, for a one-column key that is a plain heap
/// column with statistics: each most common value at its frequency, and each histogram bin's
/// share of the rest of the non-NULL rows at its lower bound (a bin's rows lie at or above it).
/// None without usable statistics.
unsafe fn statistics_points(heap: pg_sys::Relation, info: *mut pg_sys::IndexInfo, desc: &Descriptor, types: &[pg_sys::Oid]) -> Option<Vec<(Vec<bitbm25::Value<'static>>, f64)>> {
    let [col] = desc.base.partition_by[..] else { return None };
    let kind = &desc.base.columns.iter().find(|c| c.column == col)?.kind;
    let t = types[col as usize - 1];
    // SAFETY: the build's IndexInfo; a syscache lookup released below; the slots freed after use.
    unsafe {
        let attnum = (*info).ii_IndexAttrNumbers[col as usize - 1];
        if attnum <= 0 {
            return None; // an expression: no column statistics
        }
        let tuple = pg_sys::SearchSysCache3(pg_sys::SysCacheIdentifier::STATRELATTINH as i32, pg_sys::Datum::from((*heap).rd_id), pg_sys::Datum::from(attnum), pg_sys::Datum::from(false));
        if tuple.is_null() {
            return None;
        }
        let h = (*tuple).t_data;
        let nullfrac = f64::from((*h.cast::<u8>().add((*h).t_hoff as usize).cast::<pg_sys::FormData_pg_statistic>()).stanullfrac);
        let (mut points, mut common, mut usable) = (Vec::new(), 0.0, false);
        let mut slot = pg_sys::AttStatsSlot::default();
        if pg_sys::get_attstatsslot(&mut slot, tuple, pg_sys::STATISTIC_KIND_MCV as i32, pg_sys::InvalidOid, (pg_sys::ATTSTATSSLOT_VALUES | pg_sys::ATTSTATSSLOT_NUMBERS) as i32) {
            usable = true;
            for i in 0..usize::try_from(slot.nvalues.min(slot.nnumbers)).unwrap_or(0) {
                let f = f64::from(*slot.numbers.add(i));
                common += f;
                points.push((vec![crate::row::scalar(*slot.values.add(i), t, kind)], f));
            }
            pg_sys::free_attstatsslot(&mut slot);
        }
        if pg_sys::get_attstatsslot(&mut slot, tuple, pg_sys::STATISTIC_KIND_HISTOGRAM as i32, pg_sys::InvalidOid, pg_sys::ATTSTATSSLOT_VALUES as i32) {
            usable = true;
            let n = usize::try_from(slot.nvalues).unwrap_or(0);
            if n >= 2 {
                let bin = (1.0 - nullfrac - common).max(0.0) / (n - 1) as f64;
                for i in 0..n - 1 {
                    points.push((vec![crate::row::scalar(*slot.values.add(i), t, kind)], bin));
                }
            }
            pg_sys::free_attstatsslot(&mut slot);
        }
        pg_sys::ReleaseSysCache(tuple);
        usable.then_some(points)
    }
}

/// The cut rule (spec §5) over a key distribution, `points` of (key, mass) in any order, for `r`
/// ranges: cut i (i = 1..r) is the smallest key whose mass strictly below it is at least i/r of
/// all the mass; a cut equal to the one before is dropped. So a key holding more than 1/r of the
/// mass stays whole in one range, and a key equal to a cut belongs to the range above it.
pub(crate) fn cuts_of(mut points: Vec<(Vec<bitbm25::Value<'static>>, f64)>, r: usize) -> Vec<Vec<bitbm25::Value<'static>>> {
    points.sort_by(|a, b| crate::descriptor::key_cmp(&a.0, &b.0));
    let mut keys: Vec<(Vec<bitbm25::Value<'static>>, f64)> = Vec::with_capacity(points.len());
    for (k, m) in points {
        match keys.last_mut() {
            Some(last) if crate::descriptor::key_cmp(&last.0, &k) == std::cmp::Ordering::Equal => last.1 += m,
            _ => keys.push((k, m)),
        }
    }
    let total: f64 = keys.iter().map(|k| k.1).sum();
    let (mut cuts, mut below, mut j) = (Vec::<Vec<bitbm25::Value<'static>>>::new(), 0.0, 0);
    for i in 1..r {
        let goal = total * i as f64 / r as f64;
        // below: the mass of keys[..j]
        while j < keys.len() && below < goal {
            below += keys[j].1;
            j += 1;
        }
        if j == keys.len() {
            break; // the rest of the mass is the last key's
        }
        if cuts.last() != Some(&keys[j].0) {
            cuts.push(keys[j].0.clone());
        }
    }
    cuts
}

/// `partition_by`'s ranges (spec §5): `target_segment_count` of them, else max(8, 2 ×
/// `max_parallel_workers_per_gather`), cut over `points` from `source` ("statistics" or
/// "sample"); merged duplicate cuts record fewer.
fn boundaries(index: &PgRelation, points: Vec<(Vec<bitbm25::Value<'static>>, f64)>, source: &'static str) -> Ranges {
    // SAFETY: a plain read of the GUC.
    let gather = unsafe { pg_sys::max_parallel_workers_per_gather };
    let r = crate::options::from_relation(index).target_segment_count.map_or_else(|| (2 * u32::try_from(gather).unwrap_or(0)).max(8), |t| t);
    let cuts = cuts_of(points, r as usize);
    #[cfg(any(test, feature = "pg_test"))]
    {
        *BOUNDARY_SOURCE.lock().unwrap() = source;
    }
    #[cfg(not(any(test, feature = "pg_test")))]
    let _ = source;
    Ranges { count: u16::try_from(cuts.len() + 1).expect("at most 4,096 ranges"), cuts }
}

#[pg_guard]
unsafe extern "C-unwind" fn sizing_callback(_index: pg_sys::Relation, tid: pg_sys::ItemPointer, values: *mut pg_sys::Datum, isnull: *mut bool, _alive: bool, state: *mut std::ffi::c_void) {
    // SAFETY: the build scan's arguments; `state` is our Sizing.
    unsafe {
        let s = &mut *state.cast::<Sizing>();
        if s.sizing {
            for (i, f) in s.desc.base.fields.iter().enumerate() {
                let c = f.column as usize - 1;
                if !*isnull.add(c) {
                    // the value's uncompressed size, from its toast pointer: never detoasted
                    // (a text[] counts its array's raw size, header included)
                    s.bytes[i].0 += pg_sys::toast_raw_datum_size(*values.add(c)) as u64;
                    s.bytes[i].1 += 1;
                }
            }
        }
        if let Some(sample) = &mut s.sample {
            sample.offer(values, isnull);
        }
        if !s.desc.base.json_columns.is_empty() && (s.limit < 0 || s.seen < s.limit) {
            let block = pack(*tid) >> 16;
            if block < s.block {
                s.found = s.desc.paths.clone();
                s.desc = s.desc.with_only_paths(s.found[..s.given].to_vec());
            }
            s.block = block;
            let new = crate::row::new_paths(&s.desc, values, isnull);
            if !new.is_empty() {
                s.desc = s.desc.with_paths(&new);
            }
        }
        s.seen += 1;
    }
}

/// One scan of `heap` through the index's build scan, calling `cb` with `state` for every row;
/// over the blocks `scan` hands out when given (a participant of a parallel build), else all.
unsafe fn build_scan(heap: pg_sys::Relation, index: &PgRelation, info: *mut pg_sys::IndexInfo, progress: bool, cb: pg_sys::IndexBuildCallback, state: *mut std::ffi::c_void, scan: pg_sys::TableScanDesc) -> f64 {
    // SAFETY: table_index_build_scan's body: the heap AM's range scan over every block, calling
    // back with each row's TID (HOT chain roots) and index values (through pgrx's guard: a cancel
    // raised inside the scan must unwind through this frame, so that what the caller holds is dropped)
    unsafe {
        let am = (*heap).rd_tableam;
        let range_scan = (*am).index_build_range_scan.expect("heap AM has index_build_range_scan");
        let index_ptr = index.as_ptr();
        pg_sys::ffi::pg_guard_ffi_boundary(|| range_scan(heap, index_ptr, info, true, false, progress, 0, pg_sys::InvalidBlockNumber, cb, state, scan))
    }
}

/// Ruling R2's order field, the jsonb paths the build will see and `partition_by`'s key sample,
/// from one pre-pass over the heap; skipped (today's build cost) for an index with one text field
/// or the `order_field` option, no jsonb column, and no `partition_by` key without statistics.
/// With `partition_by`, its ranges (`boundaries`).
fn prepass(heap: pg_sys::Relation, index: &PgRelation, info: *mut pg_sys::IndexInfo, mut desc: Descriptor) -> Descriptor {
    let sizing = desc.base.fields.len() >= 2 && desc.base.order_option.is_none();
    let keyed = !desc.base.partition_by.is_empty();
    let types = crate::row::key_types(index);
    // SAFETY: the build's heap and IndexInfo.
    let statistics = if keyed { unsafe { statistics_points(heap, info, &desc, &types) } } else { None };
    let sample = (keyed && statistics.is_none()).then(|| Sample::new(&desc, &types));
    if !sizing && desc.base.json_columns.is_empty() && sample.is_none() {
        if let Some(points) = statistics {
            desc.ranges = Some(boundaries(index, points, "statistics"));
        }
        return desc;
    }
    if sizing {
        SIZING_PASSES.fetch_add(1, Relaxed);
    }
    progress(PHASE_SCAN);
    let bytes = vec![(0, 0); desc.base.fields.len()];
    let given = desc.paths.len();
    let mut s = Sizing { desc, bytes, sizing, seen: 0, limit: prepass_limit(), sample, block: 0, given, found: Vec::new() };
    // SAFETY: a build scan with our callback and its state.
    unsafe { build_scan(heap, index, info, false, Some(sizing_callback), (&mut s as *mut Sizing).cast(), std::ptr::null_mut()) };
    s.desc = s.desc.with_paths(&s.found);
    if sizing {
        // the largest average non-NULL size; ties to the first field
        let avg = |&(b, n): &(u64, u64)| if n == 0 { 0.0 } else { b as f64 / n as f64 };
        let best = s.bytes.iter().enumerate().fold(0, |best, (i, x)| if avg(x) > avg(&s.bytes[best]) { i } else { best });
        s.desc.order_field = Some(best as u16);
    }
    if keyed {
        s.desc.ranges = Some(match (statistics, s.sample.take()) {
            (Some(points), _) => boundaries(index, points, "statistics"),
            (None, Some(sample)) => boundaries(index, sample.keys.into_iter().map(|k| (k, 1.0)).collect(), "sample"),
            (None, None) => unreachable!("a keyed pre-pass samples without statistics"),
        });
    }
    s.desc
}

/// Rows the pre-pass discovers paths from (tests: rows past it bring paths during the build).
#[cfg(any(test, feature = "pg_test"))]
pub(crate) static TEST_PREPASS_ROWS: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(-1);

fn prepass_limit() -> i64 {
    #[cfg(any(test, feature = "pg_test"))]
    return TEST_PREPASS_ROWS.load(Relaxed);
    #[cfg(not(any(test, feature = "pg_test")))]
    -1
}

/// Builds the index's segments from `heap` and publishes them, `desc` (the catalog's) first, as
/// the pre-pass completes it; returns (heap tuples seen, rows indexed). With workers planned for
/// it (and `bitbm25.enable_parallel_build`), the scan is a parallel one; with none launched, or no
/// DSM segment to give them, it is serial, as Postgres's own builds fall back.
pub(crate) fn build(heap: pg_sys::Relation, index: &PgRelation, info: *mut pg_sys::IndexInfo, desc: Descriptor) -> (f64, u64) {
    #[cfg(feature = "measure")]
    crate::scratch_server::scratch_server_attach();
    // SAFETY: the build's IndexInfo.
    let planned = unsafe { (*info).ii_ParallelWorkers };
    let workers = if planned > 0 && crate::scale::ENABLE_PARALLEL_BUILD.get() { planned } else { 0 };
    build_with(heap, index, info, desc, workers)
}

fn build_with(heap: pg_sys::Relation, index: &PgRelation, info: *mut pg_sys::IndexInfo, desc: Descriptor, workers: i32) -> (f64, u64) {
    let started = Instant::now();
    let desc = prepass(heap, index, info, desc);
    {
        let guard = structure_lock(index, true).expect("waited for");
        crate::descriptor::publish(index, &guard, &desc);
    }
    if workers > 0 {
        injection_point(c"bitbm25-parallel-build-after-prepass");
    }
    // SAFETY: a plain read of the GUC (kilobytes).
    let mem = unsafe { pg_sys::maintenance_work_mem } as usize * 1024;
    // SAFETY: the index's catalog row.
    let tablespace = unsafe { (*(*index.as_ptr()).rd_rel).reltablespace };
    let o = crate::options::from_relation(index);
    let cap = o.max_merged_segment_kb.map(|kb| kb.saturating_mul(1024));
    let desc = crate::descriptor::read_descriptor(index, &crate::page::meta::read_meta(index));
    let scratch = scratch_dir(tablespace);
    if workers > 0 {
        match parallel_scan(heap, index, info, &desc, workers, &scratch.0, mem, o.target_segment_count) {
            Some(Scanned::Files { state, heap_tuples, launched }) => {
                finish(index, &state, mem, o.target_segment_count, cap, launched, started);
                return (heap_tuples, state.rows);
            }
            Some(Scanned::Restart { paths }) => {
                drop(scratch); // the participants' files: nothing of them was published
                return restart(heap, index, info, &desc, &paths);
            }
            None => {} // no DSM segment or no worker launched: serially, below
        }
    }
    let mut state = State::new(index, desc, mem, o.target_segment_count.and_then(|t| row_cut(heap, t, 1)), scratch.0.clone(), "build-".into(), None);
    progress(PHASE_SCAN);
    // SAFETY: a build scan with our callback and its state.
    let heap_tuples = unsafe { build_scan(heap, index, info, true, Some(callback), (&mut state as *mut State).cast(), std::ptr::null_mut()) };
    state.cut_all();
    finish(index, &state, mem, o.target_segment_count, cap, 0, started);
    (heap_tuples, state.rows)
}

/// Merges the build's files, publishes the segments left (checking they hold every row the scan
/// added), and reports the build when it took at least `bitbm25.build_summary_min_duration`.
/// `workers`: those launched; `started`: when the build began.
fn finish(index: &PgRelation, state: &State, mem: usize, target: Option<u32>, cap: Option<u64>, workers: i32, started: Instant) {
    progress(PHASE_MERGE);
    let segs = merge_files(state, mem, target, cap);
    let held: u64 = segs.iter().map(|(_, s)| s.info().rows).sum();
    if held != state.rows {
        crate::diag::Diag::new("internal", PgSqlErrorCode::ERRCODE_INTERNAL_ERROR, format!("a bitbm25 build's segments hold {held} rows, its scan added {}", state.rows))
            .hint("This is a bug in pg_bitbm25; please report it.")
            .raise();
    }
    if workers > 0 {
        injection_point(c"bitbm25-parallel-build-before-publish");
    }
    progress(PHASE_PUBLISH);
    if !segs.is_empty() {
        publish_all(index, &segs);
    }
    summary(started, state.rows, &segs, workers);
}

/// Publishes a build's segments, one swap each, their cache files copied, CRC'd and synced before the
/// structure lock.
fn publish_all(index: &PgRelation, segs: &[(PathBuf, Segment)]) {
    let drafts: Vec<crate::cache::Draft> = segs.iter().map(|(path, _)| crate::cache::Draft::copy(index, path)).collect();
    {
        let guard = structure_lock(index, true).expect("waited for");
        for ((path, seg), draft) in segs.iter().zip(drafts) {
            publish(index, &guard, path, seg, draft);
        }
    }
    crate::cache::sync_index_dir(index);
}

/// The build summary NOTICE (spec §2), for a build of at least `build_summary_min_duration`.
fn summary(started: Instant, rows: u64, segs: &[(PathBuf, Segment)], workers: i32) {
    let min = crate::scale::BUILD_SUMMARY_MIN_DURATION.get();
    let took = started.elapsed();
    if min < 0 || took.as_millis() < u128::from(min.unsigned_abs()) {
        return;
    }
    let bytes: u64 = segs.iter().map(|(_, s)| s.info().bytes).sum();
    let text = format!("bitbm25 build: {rows} rows, {} segments, {bytes} bytes, {workers} workers, {:.3} s", segs.len(), took.as_secs_f64());
    #[cfg(any(test, feature = "pg_test"))]
    {
        *LAST_SUMMARY.lock().unwrap() = Some(text.clone());
    }
    pgrx::notice!("{text}");
}

/// Ruling R16's restart: a participant met a jsonb path the pre-pass's descriptor lacks, which a
/// worker can't publish. The leader logs the paths it reported (R32) and builds serially, which finds
/// them again. They aren't published from here: which one a participant met first is chance, and the
/// serial build numbers paths in the table's order.
fn restart(heap: pg_sys::Relation, index: &PgRelation, info: *mut pg_sys::IndexInfo, desc: &Descriptor, paths: &[PathDesc]) -> (f64, u64) {
    #[cfg(any(test, feature = "pg_test"))]
    RESTARTS.fetch_add(1, Relaxed);
    let shown = if paths.is_empty() {
        "paths not recorded (the serial build finds them)".to_string()
    } else {
        crate::synonyms::field_names(index, &desc.with_paths(paths))[desc.field_count()..].join(", ")
    };
    crate::diag::Diag::new("parallel-build-restarted", PgSqlErrorCode::ERRCODE_SUCCESSFUL_COMPLETION, format!("bitbm25 parallel-build-restarted: {shown}"))
        .detail("A participant of a parallel build met jsonb paths the pre-pass hadn't seen; the build ran again serially.")
        .hint("Nothing to do: the index is whole.")
        .log();
    injection_point(c"bitbm25-parallel-build-restart");
    build_with(heap, index, info, desc.clone(), 0)
}

/// Ruling R26's row cut for a build into `target` segments by `participants` scanners: a file
/// every `ceil(estimated tuples / target / participants)` rows, the estimate the planner's
/// (`estimate_rel_size`, which scales `reltuples` to the table's current size). None for a table
/// the estimate calls empty.
fn row_cut(heap: pg_sys::Relation, target: u32, participants: u32) -> Option<u64> {
    let (mut pages, mut tuples, mut allvisfrac) = (0, 0.0f64, 0.0f64);
    // SAFETY: the open heap; attr_widths may be null (get_rel_data_width checks).
    unsafe { pg_sys::estimate_rel_size(heap, std::ptr::null_mut(), &mut pages, &mut tuples, &mut allvisfrac) };
    let per = (tuples / f64::from(target) / f64::from(participants.max(1))).ceil();
    // (a NaN or non-positive estimate is no estimate; a huge one saturates)
    (per >= 1.0).then(|| if per >= u64::MAX as f64 { u64::MAX } else { per as u64 })
}

/// Ruling R26: files (their rows, in order) dealt into `target` groups of consecutive files whose
/// row totals are as equal as whole files allow (group g ends at the file boundary nearest g/target
/// of all rows); with no more files than that, one group each.
pub(crate) fn deal(rows: &[u64], target: usize) -> Vec<std::ops::Range<usize>> {
    let n = rows.len();
    if n <= target {
        return (0..n).map(|i| i..i + 1).collect();
    }
    let t = target as u128;
    let total: u128 = rows.iter().map(|&r| u128::from(r)).sum();
    let mut groups = Vec::with_capacity(target);
    let (mut start, mut before) = (0usize, 0u128); // rows before `start`
    for g in 1..target {
        let goal = g as u128 * total; // the boundary, scaled by t
        let (mut end, mut at) = (start + 1, before + u128::from(rows[start]));
        // each later group keeps one file at least
        while end < n - (target - g) && ((at + u128::from(rows[end])) * t).abs_diff(goal) <= (at * t).abs_diff(goal) {
            at += u128::from(rows[end]);
            end += 1;
        }
        groups.push(start..end);
        (start, before) = (end, at);
    }
    groups.push(start..n);
    groups
}

/// Ruling R27: the members of a merge group (their bytes, in order) cut into consecutive runs
/// whose bytes fit `cap`; a member larger than the cap is a run of its own. No cap: one run.
pub(crate) fn split_by_cap(bytes: &[u64], cap: Option<u64>) -> Vec<std::ops::Range<usize>> {
    let Some(cap) = cap else { return vec![0..bytes.len()] };
    let mut runs = Vec::new();
    let (mut start, mut sum) = (0usize, 0u64);
    for (i, &b) in bytes.iter().enumerate() {
        if i > start && sum.saturating_add(b) > cap {
            runs.push(start..i);
            (start, sum) = (i, 0);
        }
        sum = sum.saturating_add(b);
    }
    if start < bytes.len() {
        runs.push(start..bytes.len());
    }
    runs
}

/// Merges the build's files: under `partition_by`, each key range's apart (one segment per range,
/// or runs under the cap); else into `target` segments when the index sets `target_segment_count`
/// (ruling R26: `deal`'s groups, each merged into one), else as `merge_plan` says until it says
/// nothing more (one segment, as a rule). Under `max_merged_segment_size` (`cap`, bytes) a group
/// is merged in runs whose inputs fit it (R27); a run of one file is that file.
fn merge_files(state: &State, budget: usize, target: Option<u32>, cap: Option<u64>) -> Vec<(PathBuf, Segment)> {
    let open = |p: &PathBuf| Segment::open(p).unwrap_or_else(|e| crate::diag::raise_io(&format!("open {}", p.display()), e));
    let mut segs: Vec<(PathBuf, Segment)> = state.files.iter().map(|p| (p.clone(), open(p))).collect();
    let mut n = segs.len();
    let mut merge = |group: &[(PathBuf, Segment)]| -> (PathBuf, Segment) {
        let parts: Vec<Part> = group.iter().map(|(_, s)| Part::new(s.clone(), None)).collect();
        let path = state.dir.join(format!("merge-{n}.seg"));
        n += 1;
        let mut out = BufWriter::new(File::create(&path).unwrap_or_else(|e| crate::diag::raise_io(&format!("create {}", path.display()), e)));
        // A build merges whatever its budget: the engine's need grows with rows and the largest
        // term only, and a build that left segments unmerged would leave the work to VACUUM.
        let _ = budget;
        match Merge::in_schema(Arc::new(state.desc.engine_schema()), parts).and_then(|m| m.scratch(&state.dir).interrupt(crate::diag::engine_interrupt).write_to(&mut out)) {
            Ok(_) => {}
            Err(e) => crate::diag::raise_engine(e, crate::diag::EngineAt::Other),
        }
        std::io::Write::flush(&mut out).unwrap_or_else(|e| crate::diag::raise_io(&format!("write {}", path.display()), e));
        let seg = open(&path);
        (path, seg)
    };
    let bytes = |segs: &[(PathBuf, Segment)]| -> Vec<u64> { segs.iter().map(|(_, s)| s.info().bytes).collect() };
    if !state.key_cols.is_empty() {
        // partition_by (spec §5): each range's files merged apart, into one segment, or in runs
        // under the cap, never across ranges (target_segment_count is the range count)
        let mut out = Vec::new();
        let mut at = 0;
        let mut order: Vec<usize> = (0..segs.len()).collect();
        order.sort_by_key(|&i| (state.file_ranges[i], i));
        while at < order.len() {
            let range = state.file_ranges[order[at]];
            let end = at + order[at..].iter().take_while(|&&i| state.file_ranges[i] == range).count();
            let group: Vec<(PathBuf, Segment)> = order[at..end].iter().map(|&i| segs[i].clone()).collect();
            for run in split_by_cap(&bytes(&group), cap) {
                out.push(if run.len() == 1 { group[run.start].clone() } else { merge(&group[run]) });
            }
            at = end;
        }
        return out;
    }
    if let Some(t) = target {
        let rows: Vec<u64> = segs.iter().map(|(_, s)| s.info().rows).collect();
        let mut out = Vec::new();
        for g in deal(&rows, usize::try_from(t).expect("a u32 fits usize")) {
            let group = &segs[g];
            for run in split_by_cap(&bytes(group), cap) {
                out.push(if run.len() == 1 { group[run.start].clone() } else { merge(&group[run]) });
            }
        }
        return out;
    }
    loop {
        let stats: Vec<_> = segs.iter().map(|(_, s)| bitbm25::SegmentStats::new(s.info().rows, 0, s.info().bytes)).collect();
        let sizes = bytes(&segs);
        // the plan's groups, cut under the cap: runs of one are left as they are
        let runs: Vec<std::ops::Range<usize>> = bitbm25::merge_plan(&stats, 0.2)
            .iter()
            .flat_map(|g| split_by_cap(&sizes[g[0]..=g[g.len() - 1]], cap).into_iter().map(move |r| g[0] + r.start..g[0] + r.end))
            .filter(|r| r.len() >= 2)
            .collect();
        if runs.is_empty() {
            break;
        }
        for r in runs.iter().rev() {
            let merged = merge(&segs[r.clone()]);
            segs.splice(r.clone(), [merged]);
        }
    }
    segs
}

/// Copies a segment file into a new page chain and adds it to the manifest, its cache file (`draft`,
/// copied from the same file before the structure lock) installed just before, so the first query
/// maps it and builds nothing. Writing every segment's chain before publishing any would
/// hold all of a build's pages in flight in the metapage at once. (A build's structure lock is
/// uncontended: no other backend writes an index being built.)
fn publish(index: &PgRelation, guard: &StructureGuard, path: &PathBuf, seg: &Segment, draft: crate::cache::Draft) {
    assert_eq!(guard.rel().oid(), index.oid(), "the structure lock of the index built");
    let mut w = ChainWriter::new(index, Kind::Segment, new_chain_id(index), WriteMode::Shared);
    let mut f = File::open(path).unwrap_or_else(|e| crate::diag::raise_io(&format!("open {}", path.display()), e));
    std::io::copy(&mut f, &mut w).unwrap_or_else(|e| crate::diag::raise_io(&format!("copy {}", path.display()), e));
    let (chain, crc, claims) = w.finish().unwrap_or_else(|e| crate::diag::raise_io("write a bitbm25 segment chain", e));
    let info = seg.info();
    let entry = SegmentEntry { chain, rows: info.rows, format_version: info.format_version, exclusion: None, excluded: 0, exclusion_crc: 0, header_crc: crc, pages: crate::page::alloc::written(&claims) };
    let (segs, installed) = crate::cache::install(guard, [(entry, Some(draft))]);
    swap(index, Delta::AddSegments { segs, flushed: None, claims });
    installed.published();
}

// ---- the parallel build (spec §2; rulings R15, R16) ----

/// The shm_toc keys of a parallel build.
const KEY_SHARED: u64 = 0xB17B_2500_0000_0001;
const KEY_SCAN: u64 = 0xB17B_2500_0000_0002;
const KEY_QUERY: u64 = 0xB17B_2500_0000_0003;
const KEY_BUFFER_USAGE: u64 = 0xB17B_2500_0000_0004;
const KEY_WAL_USAGE: u64 = 0xB17B_2500_0000_0005;

/// Room for the jsonb paths a restart reports (R16); paths that don't fit are found again by the
/// serial build, whose own scan extends the descriptor.
const PATHS_BYTES: usize = 64 * 1024;

/// What a parallel build's participants share, at the head of its DSM chunk. One `Slot` per
/// participant follows, then the descriptor's bytes, the scratch directory's path, and the room
/// for the paths a restart reports.
#[repr(C)]
struct BuildShared {
    /// The leader's build of the library, first in every build (`upgrade::check_leader`).
    build: [u8; 16],
    heap: pg_sys::Oid,
    index: pg_sys::Oid,
    concurrent: bool,
    /// A participant's builder memory: maintenance_work_mem / participants.
    budget: u64,
    /// R26's row cut; 0 for none.
    cut_rows: u64,
    /// The leader's query id, its bits.
    queryid: u64,
    /// Set by the first participant to meet a jsonb path the descriptor lacks (R16).
    restart: AtomicU32,
    participants: u32,
    /// Any worker's `ii_BrokenHotChain` (nbtsort's `brokenhotchain`).
    broken_hot_chain: AtomicBool,
    desc_len: u32,
    scratch_len: u32,
    paths_len: AtomicU32,
}

const _: () = assert!(std::mem::offset_of!(BuildShared, build) == 0);

/// A participant's counts, stored once its scan ends.
#[repr(C)]
struct Slot {
    rows: AtomicU64,
    heap_tuples: AtomicU64, // an f64's bits
}

fn shared_len(participants: usize, desc: usize, scratch: usize) -> usize {
    size_of::<BuildShared>() + participants * size_of::<Slot>() + desc + scratch + PATHS_BYTES
}

/// The shared state of a parallel build, in its DSM segment (valid until the leader destroys the
/// parallel context, after every participant is done with it).
#[derive(Clone, Copy)]
struct Shared(*mut BuildShared);

impl Shared {
    fn head(&self) -> &BuildShared {
        // SAFETY: a BuildShared the leader initialized before launching any worker.
        unsafe { &*self.0 }
    }

    fn slot(&self, participant: usize) -> &Slot {
        assert!(participant < self.head().participants as usize, "participant {participant} of {}", self.head().participants);
        // SAFETY: the slots follow the head, one per participant, all initialized by the leader.
        unsafe { &*self.0.add(1).cast::<Slot>().add(participant) }
    }

    /// The variable part: the descriptor, the scratch path, the reported paths.
    fn bytes(&self) -> *mut u8 {
        // SAFETY: within the chunk `shared_len` sized.
        unsafe { self.0.add(1).cast::<Slot>().add(self.head().participants as usize).cast::<u8>() }
    }

    fn descriptor(&self, key_types: &[pg_sys::Oid]) -> Descriptor {
        // SAFETY: desc_len bytes the leader copied in.
        Descriptor::decode(unsafe { std::slice::from_raw_parts(self.bytes(), self.head().desc_len as usize) }, key_types)
    }

    fn scratch(&self) -> PathBuf {
        use std::os::unix::ffi::OsStrExt;
        let h = self.head();
        // SAFETY: scratch_len bytes the leader copied in after the descriptor.
        let bytes = unsafe { std::slice::from_raw_parts(self.bytes().add(h.desc_len as usize), h.scratch_len as usize) };
        PathBuf::from(std::ffi::OsStr::from_bytes(bytes))
    }

    fn paths_area(&self) -> *mut u8 {
        let h = self.head();
        // SAFETY: PATHS_BYTES after the scratch path, within the chunk.
        unsafe { self.bytes().add(h.desc_len as usize + h.scratch_len as usize) }
    }

    fn restarting(&self) -> bool {
        self.head().restart.load(Acquire) != 0
    }

    /// R16: the build restarts serially. The first participant to get here records `new` (as a
    /// descriptor holding only them) for the leader to publish; the others' paths the serial build
    /// finds itself.
    fn restart(&self, desc: &Descriptor, new: &[PathDesc]) {
        if self.head().restart.compare_exchange(0, 1, AcqRel, Acquire).is_err() {
            return;
        }
        let bytes = desc.with_only_paths(new.to_vec()).encode();
        if bytes.len() <= PATHS_BYTES {
            // SAFETY: PATHS_BYTES of room that only the participant that set the flag writes.
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), self.paths_area(), bytes.len()) };
            self.head().paths_len.store(u32::try_from(bytes.len()).expect("PATHS_BYTES fits u32"), Release);
        }
    }

    /// The paths the restart recorded (none if they didn't fit).
    fn reported(&self, key_types: &[pg_sys::Oid]) -> Vec<PathDesc> {
        let n = self.head().paths_len.load(Acquire) as usize;
        if n == 0 {
            return Vec::new();
        }
        // SAFETY: n bytes the restarting participant wrote before storing n.
        Descriptor::decode(unsafe { std::slice::from_raw_parts(self.paths_area(), n) }, key_types).paths
    }
}

/// What a parallel scan leaves.
enum Scanned {
    /// The participants' files, listed (R15), in a State the leader merges; with the heap tuples
    /// all participants saw and the workers launched.
    Files { state: State, heap_tuples: f64, launched: i32 },
    /// A participant met jsonb paths the descriptor lacks (R16): these, or none if they didn't fit.
    Restart { paths: Vec<PathDesc> },
}

/// `shm_toc_estimate_chunk`.
fn estimate_chunk(e: &mut pg_sys::shm_toc_estimator, bytes: usize) {
    let align = pg_sys::ALIGNOF_BUFFER as usize;
    e.space_for_chunks = e.space_for_chunks.checked_add(bytes.div_ceil(align) * align).expect("a DSM estimate fits usize");
}

/// The build's heap scan, run by the leader and `workers` planned workers over a parallel scan
/// (spec §2, as `_bt_begin_parallel`): `Files` or `Restart` once every participant is done and the
/// parallel context is gone, or None when no DSM segment or no worker could be had (the caller
/// builds serially). `desc` is the published descriptor, `scratch` the leader's directory.
#[allow(clippy::unnecessary_cast)] // the query id is int64 on 18, uint64 on 17
fn parallel_scan(heap: pg_sys::Relation, index: &PgRelation, info: *mut pg_sys::IndexInfo, desc: &Descriptor, workers: i32, scratch: &Path, mem: usize, target: Option<u32>) -> Option<Scanned> {
    use std::os::unix::ffi::OsStrExt;
    let participants = u32::try_from(workers).expect("workers > 0") + 1;
    let desc_bytes = desc.encode();
    let scratch_bytes = scratch.as_os_str().as_bytes();
    let len = shared_len(participants as usize, desc_bytes.len(), scratch_bytes.len());
    // SAFETY: the sequence `_bt_begin_parallel` and `_bt_end_parallel` run, on the leader's open
    // heap and index; every pointer below is into the DSM segment InitializeParallelDSM made.
    unsafe {
        let concurrent = (*info).ii_Concurrent;
        pg_sys::EnterParallelMode();
        let pcxt = pg_sys::CreateParallelContext(c"pg_bitbm25".as_ptr(), c"bitbm25_parallel_build_main".as_ptr(), workers);
        // the build's snapshot: SnapshotAny, or under CREATE INDEX CONCURRENTLY a registered MVCC one
        let snapshot = if concurrent { pg_sys::RegisterSnapshot(pg_sys::GetTransactionSnapshot()) } else { &raw mut pg_sys::SnapshotAnyData };
        let close = |pcxt: *mut pg_sys::ParallelContext| {
            if concurrent {
                pg_sys::UnregisterSnapshot(snapshot);
            }
            pg_sys::DestroyParallelContext(pcxt);
            pg_sys::ExitParallelMode();
        };
        let scan_len = pg_sys::table_parallelscan_estimate(heap, snapshot);
        let query = (!pg_sys::debug_query_string.is_null()).then(|| std::ffi::CStr::from_ptr(pg_sys::debug_query_string).to_bytes_with_nul());
        let n = usize::try_from(workers).expect("workers > 0");
        let e = &mut (*pcxt).estimator;
        for bytes in [len, scan_len, n * size_of::<pg_sys::BufferUsage>(), n * size_of::<pg_sys::WalUsage>()] {
            estimate_chunk(e, bytes);
        }
        e.number_of_keys += 4;
        if let Some(q) = query {
            estimate_chunk(e, q.len());
            e.number_of_keys += 1;
        }
        pg_sys::InitializeParallelDSM(pcxt);
        if (*pcxt).seg.is_null() {
            close(pcxt);
            return None;
        }
        let toc = (*pcxt).toc;
        let head = pg_sys::shm_toc_allocate(toc, len).cast::<BuildShared>();
        head.write(BuildShared {
            build: crate::upgrade::this_build(),
            heap: (*heap).rd_id,
            index: index.oid(),
            concurrent,
            budget: (mem / participants as usize) as u64,
            cut_rows: target.and_then(|t| row_cut(heap, t, participants)).unwrap_or(0),
            queryid: pg_sys::pgstat_get_my_query_id() as u64,
            restart: AtomicU32::new(0),
            participants,
            broken_hot_chain: AtomicBool::new(false),
            desc_len: u32::try_from(desc_bytes.len()).expect("a descriptor under 4 GB"),
            scratch_len: u32::try_from(scratch_bytes.len()).expect("a path under 4 GB"),
            paths_len: AtomicU32::new(0),
        });
        for i in 0..participants as usize {
            head.add(1).cast::<Slot>().add(i).write(Slot { rows: AtomicU64::new(0), heap_tuples: AtomicU64::new(0) });
        }
        let shared = Shared(head);
        std::ptr::copy_nonoverlapping(desc_bytes.as_ptr(), shared.bytes(), desc_bytes.len());
        std::ptr::copy_nonoverlapping(scratch_bytes.as_ptr(), shared.bytes().add(desc_bytes.len()), scratch_bytes.len());
        pg_sys::shm_toc_insert(toc, KEY_SHARED, head.cast());
        let pscan = pg_sys::shm_toc_allocate(toc, scan_len).cast::<pg_sys::ParallelTableScanDescData>();
        pg_sys::table_parallelscan_initialize(heap, pscan, snapshot);
        pg_sys::shm_toc_insert(toc, KEY_SCAN, pscan.cast());
        if let Some(q) = query {
            let p = pg_sys::shm_toc_allocate(toc, q.len());
            std::ptr::copy_nonoverlapping(q.as_ptr(), p.cast::<u8>(), q.len());
            pg_sys::shm_toc_insert(toc, KEY_QUERY, p);
        }
        let buffer = pg_sys::shm_toc_allocate(toc, n * size_of::<pg_sys::BufferUsage>()).cast::<pg_sys::BufferUsage>();
        pg_sys::shm_toc_insert(toc, KEY_BUFFER_USAGE, buffer.cast());
        let wal = pg_sys::shm_toc_allocate(toc, n * size_of::<pg_sys::WalUsage>()).cast::<pg_sys::WalUsage>();
        pg_sys::shm_toc_insert(toc, KEY_WAL_USAGE, wal.cast());
        pg_sys::LaunchParallelWorkers(pcxt);
        let launched = (*pcxt).nworkers_launched;
        #[cfg(any(test, feature = "pg_test"))]
        WORKERS_LAUNCHED.store(u64::try_from(launched).unwrap_or(0), Relaxed);
        if launched == 0 {
            pg_sys::WaitForParallelWorkersToFinish(pcxt);
            close(pcxt);
            return None;
        }
        // the leader scans too (it sets and obeys the restart flag as a worker does)
        progress(PHASE_SCAN);
        let mut state = participate(heap, index, info, shared, pscan, 0, true);
        pg_sys::WaitForParallelWorkersToFinish(pcxt);
        for i in 0..usize::try_from(launched).expect("launched >= 0") {
            pg_sys::InstrAccumParallelQuery(buffer.add(i), wal.add(i));
        }
        if shared.head().broken_hot_chain.load(Acquire) {
            (*info).ii_BrokenHotChain = true;
        }
        let restart = shared.restarting().then(|| shared.reported(&crate::row::key_types(index)));
        let (mut rows, mut heap_tuples) = (0u64, 0f64);
        for i in 0..participants as usize {
            rows += shared.slot(i).rows.load(Acquire);
            heap_tuples += f64::from_bits(shared.slot(i).heap_tuples.load(Acquire));
        }
        close(pcxt);
        if let Some(paths) = restart {
            return Some(Scanned::Restart { paths });
        }
        (state.files, state.file_ranges) = participant_files(scratch).into_iter().unzip();
        state.rows = rows;
        Some(Scanned::Files { state, heap_tuples, launched })
    }
}

/// One participant's share of a parallel build: the build callback over the blocks the shared
/// scan hands it, cutting `p<participant>-<n>.seg` files at its budget into the leader's scratch
/// directory (R15), its counts into its slot. The State it returns no longer points at `shared`.
unsafe fn participate(heap: pg_sys::Relation, index: &PgRelation, info: *mut pg_sys::IndexInfo, shared: Shared, pscan: pg_sys::ParallelTableScanDesc, participant: usize, report: bool) -> State {
    let h = shared.head();
    let budget = usize::try_from(h.budget).expect("a budget under maintenance_work_mem");
    let mut state = State::new(index, Arc::new(shared.descriptor(&crate::row::key_types(index))), budget, (h.cut_rows > 0).then_some(h.cut_rows), shared.scratch(), format!("p{participant}-"), Some(shared));
    // SAFETY: the shared parallel scan (which the build scan ends), our callback and its state.
    let heap_tuples = unsafe {
        let scan = pg_sys::table_beginscan_parallel(heap, pscan);
        build_scan(heap, index, info, report, Some(callback), (&mut state as *mut State).cast(), scan)
    };
    if !shared.restarting() {
        state.cut_all();
    }
    let slot = shared.slot(participant);
    slot.rows.store(state.rows, Release);
    slot.heap_tuples.store(heap_tuples.to_bits(), Release);
    state.parallel = None;
    state
}

/// The participants' files in the scratch directory (R15), with their key ranges, by range, then
/// participant, then number: `p<participant>-<n>.seg`, or `p<participant>-r<range>-<n>.seg` under
/// `partition_by`. Any other name is no participant's (the row check after the merge catches a
/// file missing).
fn participant_files(dir: &Path) -> Vec<(PathBuf, u16)> {
    let key = |name: &str| -> Option<(u16, u32, u64)> {
        let (p, rest) = name.strip_prefix('p')?.strip_suffix(".seg")?.split_once('-')?;
        let (range, n) = match rest.strip_prefix('r') {
            Some(r) => {
                let (r, n) = r.split_once('-')?;
                (r.parse().ok()?, n)
            }
            None => (0, rest),
        };
        Some((range, p.parse().ok()?, n.parse().ok()?))
    };
    let mut files = Vec::new();
    for e in std::fs::read_dir(dir).unwrap_or_else(|e| crate::diag::raise_io(&format!("list {}", dir.display()), e)) {
        let e = e.unwrap_or_else(|e| crate::diag::raise_io(&format!("list {}", dir.display()), e));
        if let Some(k) = e.file_name().to_str().and_then(key) {
            files.push((k, e.path()));
        }
    }
    files.sort();
    files.into_iter().map(|(k, p)| (p, k.0)).collect()
}

/// A parallel build's worker (`CreateParallelContext`'s entry point), as `_bt_parallel_build_main`:
/// it opens the heap and index with the locks the leader holds, scans its share of the heap into
/// files in the leader's scratch directory, and reports its counts. It publishes nothing.
#[pg_guard]
#[no_mangle]
#[allow(clippy::unnecessary_cast)] // the query id is int64 on 18, uint64 on 17
pub unsafe extern "C-unwind" fn bitbm25_parallel_build_main(_seg: *mut pg_sys::dsm_segment, toc: *mut pg_sys::shm_toc) {
    #[cfg(feature = "measure")]
    crate::scratch_server::scratch_server_attach();
    // SAFETY: the toc the leader filled; the relations it holds open and locked.
    unsafe {
        let shared = Shared(pg_sys::shm_toc_lookup(toc, KEY_SHARED, false).cast());
        // before any other read of the leader's memory. The registry needs no check here: the leader
        // is recorded in it, of this build, for as long as this worker runs
        crate::upgrade::check_leader(shared.0, "index build");
        let query = pg_sys::shm_toc_lookup(toc, KEY_QUERY, true);
        pg_sys::debug_query_string = query.cast();
        pg_sys::pgstat_report_activity(pg_sys::BackendState::STATE_RUNNING, query.cast());
        let h = shared.head();
        let (heap_lock, index_lock) = if h.concurrent {
            (pg_sys::ShareUpdateExclusiveLock, pg_sys::RowExclusiveLock)
        } else {
            (pg_sys::ShareLock, pg_sys::AccessExclusiveLock)
        };
        pg_sys::pgstat_report_query_id(h.queryid as _, false);
        let heap = pg_sys::table_open(h.heap, heap_lock as pg_sys::LOCKMODE);
        let index_rel = pg_sys::index_open(h.index, index_lock as pg_sys::LOCKMODE);
        pg_sys::InstrStartParallelQuery();
        let info = pg_sys::BuildIndexInfo(index_rel);
        (*info).ii_Concurrent = h.concurrent;
        let worker = usize::try_from(pg_sys::ParallelWorkerNumber).expect("a parallel worker");
        let pscan = pg_sys::shm_toc_lookup(toc, KEY_SCAN, false).cast();
        let index = PgRelation::from_pg(index_rel);
        drop(participate(heap, &index, info, shared, pscan, worker + 1, false));
        if (*info).ii_BrokenHotChain {
            h.broken_hot_chain.store(true, Release);
        }
        let buffer = pg_sys::shm_toc_lookup(toc, KEY_BUFFER_USAGE, false).cast::<pg_sys::BufferUsage>();
        let wal = pg_sys::shm_toc_lookup(toc, KEY_WAL_USAGE, false).cast::<pg_sys::WalUsage>();
        pg_sys::InstrEndParallelQuery(buffer.add(worker), wal.add(worker));
        pg_sys::index_close(index_rel, index_lock as pg_sys::LOCKMODE);
        pg_sys::table_close(heap, heap_lock as pg_sys::LOCKMODE);
    }
}
