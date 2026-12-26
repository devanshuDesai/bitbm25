//! CREATE INDEX and REINDEX (spec "Building"). The heap scan feeds the engine's `Builder`; before a row
//! that would take it, or writing it, past `maintenance_work_mem`, it is written to a temporary file as a
//! run and a new one starts. At the end the runs are merged within the same memory (`BuildMerge`), into a
//! temporary file again, and the one segment they become is copied into the index's pages. (Options make
//! it several: `groups`.)
//!
//! With workers Postgres plans for the build (`ii_ParallelWorkers`, execution-scale spec §2), the
//! leader and each worker run the build callback over a shared parallel heap scan, each writing its
//! runs `p<participant>-<n>` into the files they share (ruling R15); the leader then merges every
//! participant's runs, with all of the memory, and publishes once, as a serial build does. The files
//! go with the shared memory, so the parallel context is left only after that (`Parallel`).
//!
//! With `partition_by` (execution-scale spec §5) the pre-pass chooses key ranges, and every
//! participant routes each row to its range's builder; each range's runs are merged apart, so no
//! segment spans two ranges. The builders share the participant's memory: where it is spent, the one that
//! holds the most is written.

use std::ffi::{c_char, CStr, CString};
use std::io::{ErrorKind, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::*};
use std::sync::Arc;
use std::time::Instant;

use bitbm25::{BuildMerge, BuildOptions, Builder, Segment};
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
use crate::scratch::{Bytes, RunFiles, SharedFiles, TempFile, TempFiles};

/// Segments a build cut because its builder reached `maintenance_work_mem`, files it wrote, and
/// sizing passes it ran (for tests).
pub(crate) static CUTS: AtomicU64 = AtomicU64::new(0);
pub(crate) static FILES: AtomicU64 = AtomicU64::new(0);
pub(crate) static SIZING_PASSES: AtomicU64 = AtomicU64::new(0);

/// The most heap the last build's merges held at once.
#[cfg(any(test, feature = "pg_test"))]
pub(crate) static MERGE_HEAP: AtomicU64 = AtomicU64::new(0);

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

/// The least memory that a scanner with `builders` over `desc` works in: 256 KiB beside what their settings
/// take. A lower `maintenance_work_mem`, or a lower share of it, is taken as that.
fn least(desc: &Descriptor, builders: usize) -> usize {
    let empty = desc.build_builder();
    (256 << 10) + builders * empty.memory_bytes() + empty.run_bytes()
}

/// Where a scanner's runs go.
enum Place {
    /// A serial build's: files of its own.
    Own,
    /// A parallel build's participant's: the files they share, and its number.
    Shared(SharedFiles, usize),
}

/// What a run holds.
#[derive(Clone, Copy)]
struct RunInfo {
    /// Its key range (0 without `partition_by`).
    range: u64,
    rows: u64,
    bytes: u64,
}

struct State {
    index: pg_sys::Relation,
    /// One builder per key range (`partition_by`: the descriptor's ranges, then the NULL range),
    /// else one.
    builders: Vec<Option<Builder>>,
    desc: Arc<Descriptor>,
    types: Vec<pg_sys::Oid>,
    /// What each builder holds and what writing it takes beside that, a little rounded up, where there are
    /// several; all that they hold, and the most that writing one takes.
    sizes: Vec<(usize, usize)>,
    held: usize,
    run: usize,
    /// What all of them, and writing any one of them, may take.
    budget: usize,
    /// Ruling R26's row cut: with `target_segment_count`, a file every this many rows as well, so
    /// a build writes at least about that many files. None under `partition_by`, whose ranges are
    /// the segments.
    cut_rows: Option<u64>,
    /// Rows in each builder.
    builder_rows: Vec<u64>,
    /// `partition_by`'s key columns, by engine column number; empty without it.
    key_cols: Vec<usize>,
    place: Place,
    /// What a run's sections go to while it is written, and a serial build's runs.
    files: TempFiles,
    /// Its runs so far. Their files stay open, so that `temp_file_limit` counts them.
    runs: Vec<(RunInfo, TempFile)>,
    rows: u64,
    tmp: PgMemoryContexts,
    /// A parallel build's shared state: a row with a jsonb path the descriptor lacks restarts the
    /// build serially (R16) rather than extending the descriptor, which only the leader may.
    parallel: Option<Shared>,
}

impl State {
    /// A build's state over `desc`: `budget` bytes for its builders and their runs, or the least that it
    /// works in, R26's `cut_rows`, runs in `place`.
    fn new(index: &PgRelation, desc: Arc<Descriptor>, budget: usize, cut_rows: Option<u64>, place: Place, files: TempFiles, parallel: Option<Shared>) -> State {
        let key_cols = desc.key_columns();
        let builders = desc.ranges.as_ref().map_or(1, |r| usize::from(r.count) + 1);
        let budget = budget.max(least(&desc, builders));
        State {
            index: index.as_ptr(),
            builders: (0..builders).map(|_| None).collect(),
            desc,
            types: crate::row::key_types(index),
            sizes: vec![(0, 0); builders],
            held: 0,
            run: 0,
            budget,
            cut_rows: if key_cols.is_empty() { cut_rows } else { None },
            builder_rows: vec![0; builders],
            key_cols,
            place,
            files,
            runs: Vec::new(),
            rows: 0,
            tmp: PgMemoryContexts::new("bitbm25 build row"),
            parallel,
        }
    }

    /// Writes range `range`'s builder out as the next run. `refused`: it has the words of a row that it had
    /// no room for, which go to the next builder.
    fn cut(&mut self, range: usize, refused: bool) {
        let Some(mut b) = self.builders[range].take() else { return };
        self.builder_rows[range] = 0;
        let mut file = match &self.place {
            Place::Own => self.files.file(),
            Place::Shared(files, participant) => files.file(&run_name(*participant, self.runs.len() as u64)),
        };
        let mut size = (0, 0);
        if refused {
            let next = self.builders[range].insert(self.desc.build_builder());
            next.take_refused(&mut b);
            size = (next.memory_bytes(), next.run_bytes());
        }
        self.resize(range, size);
        self.run = self.sizes.iter().map(|s| s.1).max().unwrap_or(0);
        let info = b.write_run(self.budget.saturating_sub(self.held), &RunFiles(self.files), &mut file).unwrap_or_else(|e| failed(&format!("write {}", file.path().display()), e));
        FILES.fetch_add(1, Relaxed);
        self.runs.push((RunInfo { range: range as u64, rows: info.rows, bytes: info.bytes }, file));
        injection_point(c"bitbm25-build-run");
    }

    /// Records what range `range`'s builder holds and what writing it takes.
    fn resize(&mut self, range: usize, size: (usize, usize)) {
        let old = std::mem::replace(&mut self.sizes[range], size);
        self.held = self.held - old.0 + size.0;
        self.run = self.run.max(size.1);
    }

    /// Adds a row to range `range`'s builder. Where the memory has no room for it, the builder that holds
    /// the most is written out first, and the next, until it has. A row that takes more than all of the
    /// memory by itself is added once there is nothing else.
    fn add(&mut self, range: usize, row: &OwnedRow, id: u64) -> std::io::Result<()> {
        let mut refused = false;
        loop {
            let b = self.builders[range].get_or_insert_with(|| self.desc.build_builder());
            // beside the other builders, and leaving enough to write any of them
            let room = self.budget.saturating_sub(self.held - self.sizes[range].0);
            let alone = self.builder_rows.iter().all(|&n| n == 0);
            if !row.add_within(b, (!alone).then_some((room, self.run)), id, refused)? {
                refused = true;
                CUTS.fetch_add(1, Relaxed);
                let most = (0..self.sizes.len()).filter(|&r| self.builder_rows[r] > 0).max_by_key(|&r| self.sizes[r].0);
                let most = most.expect("a builder has rows");
                self.cut(most, most == range);
                continue;
            }
            if self.sizes.len() > 1 {
                // (in steps, so that the others' room changes seldom)
                let up = |n: usize| n.min(self.budget).next_multiple_of(self.budget / 256);
                let size = (up(b.memory_bytes()), up(b.run_bytes()));
                self.resize(range, size);
            }
            self.rows += 1;
            self.builder_rows[range] += 1;
            return Ok(());
        }
    }

    /// Writes every builder out.
    fn cut_all(&mut self) {
        for r in 0..self.builders.len() {
            self.cut(r, false);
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
            s.budget = s.budget.max(least(&s.desc, s.builders.len()));
            row = PgMemoryContexts::For(tmp).switch_to(|_| OwnedRow::from_datums(&s.desc, values, isnull, &s.types));
        }
        pg_sys::MemoryContextReset(tmp);
        if !row.is_indexed(&s.desc) {
            return;
        }
        // the row's key range (spec §5): its builder
        let range = usize::from(s.desc.range_of_row(&s.key_cols, &row.values));
        // a row past the position limits names itself (C16: stored before the limit was in force)
        s.add(range, &row, id).unwrap_or_else(|e| crate::pending::raise_raw_refusal(&PgRelation::from_pg(s.index), &s.desc, id, &row, e));
        if s.cut_rows.is_some_and(|n| s.builder_rows[range] >= n) {
            s.cut(range, false);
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
    let mem = memory();
    let target = crate::options::from_relation(index).target_segment_count;
    let desc = crate::descriptor::read_descriptor(index, &crate::page::meta::read_meta(index));
    let files = TempFiles::of(index);
    if workers > 0 {
        match parallel_scan(heap, index, info, &desc, workers, files, mem, target) {
            Some(Scanned::Runs { parallel, runs, rows, heap_tuples, launched }) => {
                finish(index, &desc, files, runs, rows, launched, started);
                parallel.end();
                return (heap_tuples, rows);
            }
            Some(Scanned::Restart { paths }) => return restart(heap, index, info, &desc, &paths),
            None => {} // no DSM segment or no worker launched: serially, below
        }
    }
    let mut state = State::new(index, desc, mem, target.and_then(|t| row_cut(heap, t, 1)), Place::Own, files, None);
    progress(PHASE_SCAN);
    // SAFETY: a build scan with our callback and its state.
    let heap_tuples = unsafe { build_scan(heap, index, info, true, Some(callback), (&mut state as *mut State).cast(), std::ptr::null_mut()) };
    state.cut_all();
    let State { desc, runs, rows, .. } = state;
    let runs = runs.into_iter().map(|(info, file)| Run::new(info, file)).collect();
    finish(index, &desc, files, runs, rows, 0, started);
    (heap_tuples, rows)
}

/// Raises what the engine failed with while it wrote a build's temporary files (`what`, a verb and its
/// object). Its refusals (a limit, a cancel) and an allocation it was refused are errors of their own. Any
/// other is a file's, and so are bytes that no segment has: they aren't the index's here.
fn failed(what: &str, e: std::io::Error) -> ! {
    let refused = e.kind() != ErrorKind::InvalidData && bitbm25::diagnostic(&e).is_some();
    if refused || e.kind() == ErrorKind::OutOfMemory {
        crate::diag::raise_engine(e, crate::diag::EngineAt::Other)
    }
    crate::diag::raise_io(what, e)
}

/// `maintenance_work_mem`, in bytes.
fn memory() -> usize {
    // SAFETY: a plain read of the GUC (kilobytes).
    unsafe { pg_sys::maintenance_work_mem as usize * 1024 }
}

/// A finished file in the segment format: a run, or what several were merged into. The file goes with
/// the last user of its bytes.
struct Run {
    info: RunInfo,
    bytes: Bytes,
    path: PathBuf,
}

impl Run {
    fn new(info: RunInfo, file: TempFile) -> Run {
        let path = file.path();
        let bytes = file.mapped().unwrap_or_else(|e| crate::diag::raise_io(&format!("map {}", path.display()), e));
        Run { info, bytes, path }
    }
}

/// Merges the build's runs, publishes the segments left (checking they hold every row the scan
/// added), and reports the build when it took at least `bitbm25.build_summary_min_duration`.
/// `workers`: those launched; `started`: when the build began.
fn finish(index: &PgRelation, desc: &Descriptor, files: TempFiles, runs: Vec<Run>, rows: u64, workers: i32, started: Instant) {
    progress(PHASE_MERGE);
    #[cfg(any(test, feature = "pg_test"))]
    let heap = crate::measure::AttemptScope::open();
    let segs = merge_runs(index, desc, files, runs);
    #[cfg(any(test, feature = "pg_test"))]
    MERGE_HEAP.store(heap.peak() as u64, Relaxed);
    let held: u64 = segs.iter().map(|s| s.info.rows).sum();
    if held != rows {
        crate::diag::Diag::new("internal", PgSqlErrorCode::ERRCODE_INTERNAL_ERROR, format!("a bitbm25 build's segments hold {held} rows, its scan added {rows}"))
            .hint("This is a bug in pg_bitbm25; please report it.")
            .raise();
    }
    if workers > 0 {
        injection_point(c"bitbm25-parallel-build-before-publish");
    }
    progress(PHASE_PUBLISH);
    let (segments, bytes) = (segs.len(), segs.iter().map(|s| s.info.bytes).sum());
    if !segs.is_empty() {
        publish_all(index, segs);
    }
    summary(started, rows, segments, bytes, workers);
}

/// Publishes a build's segments, one swap each, their cache files copied, CRC'd and synced before the
/// structure lock. Each one's file goes as soon as it is in the index.
fn publish_all(index: &PgRelation, segs: Vec<Run>) {
    let drafts: Vec<crate::cache::Draft> = segs.iter().map(|s| crate::cache::Draft::copy(index, &s.path)).collect();
    injection_point(c"bitbm25-build-publish");
    {
        let guard = structure_lock(index, true).expect("waited for");
        for (seg, draft) in segs.into_iter().zip(drafts) {
            publish(index, &guard, seg, draft);
        }
    }
    crate::cache::sync_index_dir(index);
}

/// The build summary NOTICE (spec §2), for a build of at least `build_summary_min_duration`.
fn summary(started: Instant, rows: u64, segments: usize, bytes: u64, workers: i32) {
    let min = crate::scale::BUILD_SUMMARY_MIN_DURATION.get();
    let took = started.elapsed();
    if min < 0 || took.as_millis() < u128::from(min.unsigned_abs()) {
        return;
    }
    let text = format!("bitbm25 build: {rows} rows, {segments} segments, {bytes} bytes, {workers} workers, {:.3} s", took.as_secs_f64());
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

/// The runs that become one segment each, all of them, neighbours in order: under `partition_by`
/// (`keyed`) each key range's (never across ranges: `target` is their count); else `target` groups
/// (`target_segment_count`, ruling R26: `deal`); else all of them, whatever `merge_plan` would keep
/// apart. Each is cut into parts whose bytes fit `cap` (`max_merged_segment_size`, R27).
fn groups(runs: &[Run], keyed: bool, target: Option<u32>, cap: Option<u64>) -> Vec<std::ops::Range<usize>> {
    let bytes: Vec<u64> = runs.iter().map(|r| r.info.bytes).collect();
    let whole: Vec<std::ops::Range<usize>> = if keyed {
        let mut at = 0;
        runs.chunk_by(|a, b| a.info.range == b.info.range)
            .map(|range| {
                at += range.len();
                at - range.len()..at
            })
            .collect()
    } else if let Some(t) = target {
        deal(&runs.iter().map(|r| r.info.rows).collect::<Vec<_>>(), usize::try_from(t).expect("a u32 fits usize"))
    } else {
        std::iter::once(0..runs.len()).collect()
    };
    whole.into_iter().flat_map(|g| split_by_cap(&bytes[g.clone()], cap).into_iter().map(move |r| g.start + r.start..g.start + r.end)).collect()
}

/// The merge's interrupt check, a place for tests to stop it.
fn merge_interrupt() -> bool {
    injection_point(c"bitbm25-build-merge");
    crate::diag::engine_interrupt()
}

/// Merges the build's runs, in order, as `groups` says: each group into one segment, within
/// `maintenance_work_mem` whatever its size. A group of one is that run.
fn merge_runs(index: &PgRelation, desc: &Descriptor, files: TempFiles, mut runs: Vec<Run>) -> Vec<Run> {
    let o = crate::options::from_relation(index);
    let cap = o.max_merged_segment_kb.map(|kb| kb.saturating_mul(1024));
    let keyed = !desc.key_columns().is_empty();
    if keyed {
        runs.sort_by_key(|r| r.info.range); // (stable: a range's runs keep their order)
    }
    if runs.is_empty() {
        return runs;
    }
    let schema = Arc::new(desc.engine_schema());
    let tuning = desc.build_options().tuning;
    let merge = |group: Vec<Run>| -> Run {
        let range = group[0].info.range;
        let mut out = files.file();
        // the only handles to the runs: their files go once they are merged
        let (names, runs): (Vec<_>, _) = group.into_iter().map(|r| (r.path.display().to_string(), r.bytes)).unzip();
        let merge = BuildMerge::new(Some(schema.clone()), runs).tuning(&tuning);
        let merged = merge.and_then(|m| m.names(names).memory(memory()).interrupt(merge_interrupt).write_to(&files, &mut out));
        let info = merged.unwrap_or_else(|e| failed("merge the temporary files of a bitbm25 build", e));
        Run::new(RunInfo { range, rows: info.rows, bytes: info.bytes }, out)
    };
    loop {
        let groups = groups(&runs, keyed, o.target_segment_count, cap);
        let merges = groups.iter().any(|g| g.len() > 1);
        let mut rest = runs.into_iter();
        runs = groups
            .iter()
            .map(|g| match g.len() {
                1 => rest.next().expect("a group's runs"),
                n => merge(rest.by_ref().take(n).collect()),
            })
            .collect();
        // under a cap alone, two merged segments may fit it together where their runs didn't
        if !merges || cap.is_none() || keyed || o.target_segment_count.is_some() {
            return runs;
        }
    }
}

/// Copies a segment file into a new page chain and adds it to the manifest, its cache file (`draft`,
/// copied from the same file before the structure lock) installed just before, so the first query
/// maps it and builds nothing. The chain's CRC, of the bytes that went into it, must be the one that the
/// file had when it was written, so nothing that the storage changed since is published, whenever it did.
/// Writing every segment's chain before publishing any would hold all of a build's pages in flight in the
/// metapage at once. (A build's structure lock is uncontended: no other backend writes an index being built.)
fn publish(index: &PgRelation, guard: &StructureGuard, run: Run, draft: crate::cache::Draft) {
    assert_eq!(guard.rel().oid(), index.oid(), "the structure lock of the index built");
    let fail = |e| -> ! { crate::diag::raise_io(&format!("copy {} into the index", run.path.display()), e) };
    let written = Segment::from_bytes(run.bytes.clone()).and_then(|s| s.written_checksum()).unwrap_or_else(|e| fail(e));
    let mut w = ChainWriter::new(index, Kind::Segment, new_chain_id(index), WriteMode::Shared);
    crate::cache::read_whole(&run.path, |b| w.write_all(b)).unwrap_or_else(|e| fail(e));
    let (chain, crc, claims) = w.finish().unwrap_or_else(|e| fail(e));
    if (chain.bytes, crc) != written {
        fail(crate::scratch::changed());
    }
    let entry = SegmentEntry { chain, rows: run.info.rows, format_version: *bitbm25::SEGMENT_FORMATS.end(), exclusion: None, excluded: 0, exclusion_crc: 0, header_crc: crc, pages: crate::page::alloc::written(&claims) };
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
const KEY_FILES: u64 = 0xB17B_2500_0000_0006;

/// Room for the jsonb paths a restart reports (R16); paths that don't fit are found again by the
/// serial build, whose own scan extends the descriptor.
const PATHS_BYTES: usize = 64 * 1024;

/// What a parallel build's participants share, at the head of its DSM chunk. One `Slot` per
/// participant follows, then the descriptor's bytes, and the room for the paths a restart reports.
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
    paths_len: AtomicU32,
}

const _: () = assert!(std::mem::offset_of!(BuildShared, build) == 0);

/// A participant's counts, stored once its scan ends.
#[repr(C)]
struct Slot {
    rows: AtomicU64,
    heap_tuples: AtomicU64, // an f64's bits
    runs: AtomicU64,        // which `list_name`'s file lists
    list_crc: AtomicU32,    // that file's bytes'
}

fn shared_len(participants: usize, desc: usize) -> usize {
    size_of::<BuildShared>() + participants * size_of::<Slot>() + desc + PATHS_BYTES
}

/// The names of a participant's `n`-th run, and of the list of its runs, among the shared files.
fn run_name(participant: usize, n: u64) -> CString {
    CString::new(format!("p{participant}-{n}")).expect("no NUL")
}

fn list_name(participant: usize) -> CString {
    CString::new(format!("p{participant}")).expect("no NUL")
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

    /// The variable part: the descriptor, the reported paths.
    fn bytes(&self) -> *mut u8 {
        // SAFETY: within the chunk `shared_len` sized.
        unsafe { self.0.add(1).cast::<Slot>().add(self.head().participants as usize).cast::<u8>() }
    }

    fn descriptor(&self, key_types: &[pg_sys::Oid]) -> Descriptor {
        // SAFETY: desc_len bytes the leader copied in.
        Descriptor::decode(unsafe { std::slice::from_raw_parts(self.bytes(), self.head().desc_len as usize) }, key_types)
    }

    fn paths_area(&self) -> *mut u8 {
        let h = self.head();
        // SAFETY: PATHS_BYTES after the descriptor, within the chunk.
        unsafe { self.bytes().add(h.desc_len as usize) }
    }

    fn restarting(&self) -> bool {
        self.head().restart.load(Acquire) != 0
    }

    /// R16: the build restarts serially. The first participant to get here records `new` (as a
    /// descriptor holding only them) for the leader's log. The serial build finds every path itself.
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
    /// The participants' runs, by range, participant and number (R15), in files of the parallel
    /// context, which is still open; the rows they hold, the heap tuples all participants saw, and the
    /// workers launched.
    Runs { parallel: Parallel, runs: Vec<Run>, rows: u64, heap_tuples: f64, launched: i32 },
    /// A participant met jsonb paths the descriptor lacks (R16): these, or none if they didn't fit.
    Restart { paths: Vec<PathDesc> },
}

/// An open parallel context, whose shared memory the participants' files go with. The build merges
/// and publishes in it, as btree writes its pages before `_bt_end_parallel`. There is no `Drop`: after
/// an error, the end of the transaction or the savepoint leaves it, once every `Run` has gone.
struct Parallel {
    pcxt: *mut pg_sys::ParallelContext,
    /// CREATE INDEX CONCURRENTLY's.
    registered: Option<pg_sys::Snapshot>,
}

impl Parallel {
    /// Leaves it, which deletes what is left of the files.
    fn end(self) {
        // SAFETY: the context that `parallel_scan` made, as `_bt_end_parallel` ends one.
        unsafe {
            if let Some(snapshot) = self.registered {
                pg_sys::UnregisterSnapshot(snapshot);
            }
            pg_sys::DestroyParallelContext(self.pcxt);
            pg_sys::ExitParallelMode();
        }
    }
}

/// `shm_toc_estimate_chunk`.
fn estimate_chunk(e: &mut pg_sys::shm_toc_estimator, bytes: usize) {
    let align = pg_sys::ALIGNOF_BUFFER as usize;
    e.space_for_chunks = e.space_for_chunks.checked_add(bytes.div_ceil(align) * align).expect("a DSM estimate fits usize");
}

/// The build's heap scan, run by the leader and `workers` planned workers over a parallel scan
/// (spec §2, as `_bt_begin_parallel`): `Runs` or `Restart` once every participant is done, or None
/// when no DSM segment or no worker could be had (the caller builds serially). `desc` is the published
/// descriptor; the runs go where `files` would.
#[allow(clippy::unnecessary_cast)] // the query id is int64 on 18, uint64 on 17
#[allow(clippy::too_many_arguments)]
fn parallel_scan(heap: pg_sys::Relation, index: &PgRelation, info: *mut pg_sys::IndexInfo, desc: &Descriptor, workers: i32, files: TempFiles, mem: usize, target: Option<u32>) -> Option<Scanned> {
    let participants = u32::try_from(workers).expect("workers > 0") + 1;
    let desc_bytes = desc.encode();
    let len = shared_len(participants as usize, desc_bytes.len());
    // SAFETY: the sequence `_bt_begin_parallel` and `_bt_end_parallel` run, on the leader's open
    // heap and index; every pointer below is into the DSM segment InitializeParallelDSM made.
    unsafe {
        let concurrent = (*info).ii_Concurrent;
        pg_sys::EnterParallelMode();
        let pcxt = pg_sys::CreateParallelContext(c"pg_bitbm25".as_ptr(), c"bitbm25_parallel_build_main".as_ptr(), workers);
        // the build's snapshot: SnapshotAny, or under CREATE INDEX CONCURRENTLY a registered MVCC one
        let snapshot = if concurrent { pg_sys::RegisterSnapshot(pg_sys::GetTransactionSnapshot()) } else { &raw mut pg_sys::SnapshotAnyData };
        let parallel = Parallel { pcxt, registered: concurrent.then_some(snapshot) };
        let scan_len = pg_sys::table_parallelscan_estimate(heap, snapshot);
        let query = (!pg_sys::debug_query_string.is_null()).then(|| std::ffi::CStr::from_ptr(pg_sys::debug_query_string).to_bytes_with_nul());
        let n = usize::try_from(workers).expect("workers > 0");
        let e = &mut (*pcxt).estimator;
        for bytes in [len, scan_len, n * size_of::<pg_sys::BufferUsage>(), n * size_of::<pg_sys::WalUsage>(), size_of::<pg_sys::SharedFileSet>()] {
            estimate_chunk(e, bytes);
        }
        e.number_of_keys += 5;
        if let Some(q) = query {
            estimate_chunk(e, q.len());
            e.number_of_keys += 1;
        }
        pg_sys::InitializeParallelDSM(pcxt);
        if (*pcxt).seg.is_null() {
            parallel.end();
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
            paths_len: AtomicU32::new(0),
        });
        for i in 0..participants as usize {
            head.add(1).cast::<Slot>().add(i).write(Slot { rows: AtomicU64::new(0), heap_tuples: AtomicU64::new(0), runs: AtomicU64::new(0), list_crc: AtomicU32::new(0) });
        }
        let shared = Shared(head);
        std::ptr::copy_nonoverlapping(desc_bytes.as_ptr(), shared.bytes(), desc_bytes.len());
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
        let set = pg_sys::shm_toc_allocate(toc, size_of::<pg_sys::SharedFileSet>()).cast::<pg_sys::SharedFileSet>();
        files.share(set, (*pcxt).seg);
        pg_sys::shm_toc_insert(toc, KEY_FILES, set.cast());
        let shared_files = SharedFiles::new(set);
        pg_sys::LaunchParallelWorkers(pcxt);
        let launched = (*pcxt).nworkers_launched;
        #[cfg(any(test, feature = "pg_test"))]
        WORKERS_LAUNCHED.store(u64::try_from(launched).unwrap_or(0), Relaxed);
        if launched == 0 {
            pg_sys::WaitForParallelWorkersToFinish(pcxt);
            parallel.end();
            return None;
        }
        // the leader scans too (it sets and obeys the restart flag as a worker does)
        progress(PHASE_SCAN);
        participate(heap, index, info, shared, shared_files, pscan, 0, true);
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
        if let Some(paths) = restart {
            parallel.end(); // with the participants' files: nothing of them was published
            return Some(Scanned::Restart { paths });
        }
        let runs = participants_runs(shared, shared_files);
        Some(Scanned::Runs { parallel, runs, rows, heap_tuples, launched })
    }
}

/// One participant's share of a parallel build: the build callback over the blocks the shared
/// scan hands it, its runs cut at its budget into the shared files (R15), with a list of them, and
/// its counts into its slot. Its files are closed when this returns.
#[allow(clippy::too_many_arguments)]
unsafe fn participate(heap: pg_sys::Relation, index: &PgRelation, info: *mut pg_sys::IndexInfo, shared: Shared, files: SharedFiles, pscan: pg_sys::ParallelTableScanDesc, participant: usize, report: bool) {
    let h = shared.head();
    let budget = usize::try_from(h.budget).expect("a budget under maintenance_work_mem");
    let desc = Arc::new(shared.descriptor(&crate::row::key_types(index)));
    let mut state = State::new(index, desc, budget, (h.cut_rows > 0).then_some(h.cut_rows), Place::Shared(files, participant), TempFiles::of(index), Some(shared));
    // SAFETY: the shared parallel scan (which the build scan ends), our callback and its state.
    let heap_tuples = unsafe {
        let scan = pg_sys::table_beginscan_parallel(heap, pscan);
        build_scan(heap, index, info, report, Some(callback), (&mut state as *mut State).cast(), scan)
    };
    let slot = shared.slot(participant);
    if !shared.restarting() {
        state.cut_all();
        if !state.runs.is_empty() {
            let list: Vec<u8> = state.runs.iter().flat_map(|(r, _)| [r.range, r.rows, r.bytes]).flat_map(u64::to_le_bytes).collect();
            files.file(&list_name(participant)).write_all(&list).unwrap_or_else(|e| crate::diag::raise_io("write the list of a parallel build's runs", e));
            slot.list_crc.store(crc32fast::hash(&list), Relaxed);
        }
        slot.runs.store(state.runs.len() as u64, Release);
    }
    slot.rows.store(state.rows, Release);
    slot.heap_tuples.store(heap_tuples.to_bits(), Release);
}

/// The participants' runs, by range, then participant, then number (R15).
fn participants_runs(shared: Shared, files: SharedFiles) -> Vec<Run> {
    injection_point(c"bitbm25-parallel-build-scanned");
    let take = |name: &CStr| files.take(name).unwrap_or_else(|e| crate::diag::raise_io(&format!("open a parallel build's file {}", name.to_string_lossy()), e));
    let mut listed = Vec::new();
    for participant in 0..shared.head().participants as usize {
        let slot = shared.slot(participant);
        let n = slot.runs.load(Acquire);
        if n == 0 {
            continue;
        }
        let (list, path) = take(&list_name(participant));
        if crc32fast::hash((*list).as_ref()) != slot.list_crc.load(Relaxed) {
            crate::diag::raise_io(&format!("read {}, the list of a parallel build's runs", path.display()), crate::scratch::changed());
        }
        let numbers: Vec<u64> = (*list).as_ref().as_chunks::<8>().0.iter().map(|b| u64::from_le_bytes(*b)).collect();
        assert_eq!(numbers.len() as u64, 3 * n, "participant {participant}'s list of runs");
        listed.extend(numbers.chunks(3).zip(0..).map(|(r, i)| (r[0], participant, i, RunInfo { range: r[0], rows: r[1], bytes: r[2] })));
    }
    listed.sort_unstable_by_key(|&(range, participant, i, _)| (range, participant, i));
    listed
        .into_iter()
        .map(|(_, participant, i, info)| {
            let (bytes, path) = take(&run_name(participant, i));
            Run { info, bytes, path }
        })
        .collect()
}

/// A parallel build's worker (`CreateParallelContext`'s entry point), as `_bt_parallel_build_main`:
/// it opens the heap and index with the locks the leader holds, scans its share of the heap into
/// runs in the files they share, and reports its counts. It publishes nothing.
#[pg_guard]
#[no_mangle]
#[allow(clippy::unnecessary_cast)] // the query id is int64 on 18, uint64 on 17
pub unsafe extern "C-unwind" fn bitbm25_parallel_build_main(seg: *mut pg_sys::dsm_segment, toc: *mut pg_sys::shm_toc) {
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
        let set = pg_sys::shm_toc_lookup(toc, KEY_FILES, false).cast();
        pg_sys::SharedFileSetAttach(set, seg);
        participate(heap, &index, info, shared, SharedFiles::new(set), pscan, worker + 1, false);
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
