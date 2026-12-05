//! CREATE INDEX and REINDEX (spec "Building"). The heap scan feeds the engine's `Builder`; when it
//! holds `maintenance_work_mem`, it is written to a file in `pgsql_tmp` and a new one starts. At the
//! end those files are merged as `merge_plan` says, still in `pgsql_tmp` (mapped, so memory stays
//! bounded), and only the segments left are copied into the index's pages.

use std::fs::File;
use std::io::BufWriter;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use bitbm25::{BuildOptions, Builder, Merge, Part, Segment};
use pgrx::prelude::*;
use pgrx::{PgMemoryContexts, PgRelation};

use crate::descriptor::Descriptor;
use crate::ids::pack;
use crate::row::OwnedRow;
use crate::page::chain::{ChainWriter, WriteMode};
use crate::page::manifest::{structure_lock, swap, Delta, SegmentEntry};
use crate::page::meta::new_chain_id;
use crate::page::stamp::Kind;

/// Segments a build cut because its builder reached `maintenance_work_mem`, files it wrote, and
/// sizing passes it ran (for tests).
pub(crate) static CUTS: AtomicU64 = AtomicU64::new(0);
pub(crate) static FILES: AtomicU64 = AtomicU64::new(0);
pub(crate) static SIZING_PASSES: AtomicU64 = AtomicU64::new(0);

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

struct State {
    index: pg_sys::Relation,
    builder: Option<Builder>,
    desc: Arc<Descriptor>,
    types: Vec<pg_sys::Oid>,
    limit: usize,
    dir: TempDir,
    files: Vec<PathBuf>,
    rows: u64,
    tmp: PgMemoryContexts,
}

impl State {
    /// Writes the builder out as the next file.
    fn cut(&mut self) {
        let Some(b) = self.builder.take() else { return };
        let path = self.dir.0.join(format!("build-{}.seg", self.files.len()));
        let mut out = BufWriter::new(File::create(&path).unwrap_or_else(|e| crate::diag::raise_io(&format!("create {}", path.display()), e)));
        b.write_to(&mut out).and_then(|_| std::io::Write::flush(&mut out)).unwrap_or_else(|e| crate::diag::raise_io(&format!("write {}", path.display()), e));
        FILES.fetch_add(1, Relaxed);
        self.files.push(path);
    }
}

#[pg_guard]
unsafe extern "C-unwind" fn callback(_index: pg_sys::Relation, tid: pg_sys::ItemPointer, values: *mut pg_sys::Datum, isnull: *mut bool, _alive: bool, state: *mut std::ffi::c_void) {
    // SAFETY: the build scan's arguments; `state` is our State.
    unsafe {
        let s = &mut *state.cast::<State>();
        let id = pack(*tid);
        let tmp = s.tmp.value();
        let mut row = PgMemoryContexts::For(tmp).switch_to(|_| OwnedRow::from_datums(&s.desc, values, isnull, &s.types));
        if !row.new_paths.is_empty() {
            // a row the pre-pass's snapshot didn't see (CREATE INDEX CONCURRENTLY) brings paths:
            // the segments so far are cut, the extended descriptor is published before any
            // segment that references it, and the row is converted again under it
            s.cut();
            s.desc = crate::descriptor::extend(&PgRelation::from_pg(s.index), &row.new_paths);
            row = PgMemoryContexts::For(tmp).switch_to(|_| OwnedRow::from_datums(&s.desc, values, isnull, &s.types));
        }
        pg_sys::MemoryContextReset(tmp);
        if !row.is_indexed(&s.desc) {
            return;
        }
        if s.builder.is_none() {
            // None: nothing to index yet (a jsonb-only index with no path)
            let Some(b) = s.desc.builder() else { return };
            s.builder = Some(b);
        }
        let b = s.builder.as_mut().unwrap();
        row.add_to(b, id).unwrap_or_else(|e| crate::diag::raise_engine(e, crate::diag::EngineAt::Other));
        s.rows += 1;
        if b.memory_bytes() > s.limit {
            CUTS.fetch_add(1, Relaxed);
            s.cut();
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
}

#[pg_guard]
unsafe extern "C-unwind" fn sizing_callback(_index: pg_sys::Relation, _tid: pg_sys::ItemPointer, values: *mut pg_sys::Datum, isnull: *mut bool, _alive: bool, state: *mut std::ffi::c_void) {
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
        if !s.desc.base.json_columns.is_empty() && (s.limit < 0 || s.seen < s.limit) {
            let new = crate::row::new_paths(&s.desc, values, isnull);
            if !new.is_empty() {
                s.desc = s.desc.with_paths(&new);
            }
        }
        s.seen += 1;
    }
}

/// One scan of `heap` through the index's build scan, calling `cb` with `state` for every row.
unsafe fn build_scan(heap: pg_sys::Relation, index: &PgRelation, info: *mut pg_sys::IndexInfo, progress: bool, cb: pg_sys::IndexBuildCallback, state: *mut std::ffi::c_void) -> f64 {
    // SAFETY: table_index_build_scan's body: the heap AM's range scan over every block, calling
    // back with each row's TID (HOT chain roots) and index values (through pgrx's guard: a cancel
    // raised inside the scan must unwind through this frame, so that what the caller holds is dropped)
    unsafe {
        let am = (*heap).rd_tableam;
        let scan = (*am).index_build_range_scan.expect("heap AM has index_build_range_scan");
        let index_ptr = index.as_ptr();
        pg_sys::ffi::pg_guard_ffi_boundary(|| scan(heap, index_ptr, info, true, false, progress, 0, pg_sys::InvalidBlockNumber, cb, state, std::ptr::null_mut()))
    }
}

/// Ruling R2's order field and the jsonb paths the build will see, from one pre-pass over the
/// heap; skipped (today's build cost) for an index with one text field or the `order_field`
/// option and no jsonb column.
fn prepass(heap: pg_sys::Relation, index: &PgRelation, info: *mut pg_sys::IndexInfo, desc: Descriptor) -> Descriptor {
    let sizing = desc.base.fields.len() >= 2 && desc.base.order_option.is_none();
    if !sizing && desc.base.json_columns.is_empty() {
        return desc;
    }
    if sizing {
        SIZING_PASSES.fetch_add(1, Relaxed);
    }
    let bytes = vec![(0, 0); desc.base.fields.len()];
    let mut s = Sizing { desc, bytes, sizing, seen: 0, limit: prepass_limit() };
    // SAFETY: a build scan with our callback and its state.
    unsafe { build_scan(heap, index, info, false, Some(sizing_callback), (&mut s as *mut Sizing).cast()) };
    if sizing {
        // the largest average non-NULL size; ties to the first field
        let avg = |&(b, n): &(u64, u64)| if n == 0 { 0.0 } else { b as f64 / n as f64 };
        let best = s.bytes.iter().enumerate().fold(0, |best, (i, x)| if avg(x) > avg(&s.bytes[best]) { i } else { best });
        s.desc.order_field = Some(best as u16);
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
/// the pre-pass completes it; returns (heap tuples seen, rows indexed).
pub(crate) fn build(heap: pg_sys::Relation, index: &PgRelation, info: *mut pg_sys::IndexInfo, desc: Descriptor) -> (f64, u64) {
    let desc = prepass(heap, index, info, desc);
    {
        let guard = structure_lock(index, true).expect("waited for");
        crate::descriptor::publish(index, &guard, &desc);
    }
    // SAFETY: a plain read of the GUC (kilobytes).
    let limit = unsafe { pg_sys::maintenance_work_mem } as usize * 1024;
    // SAFETY: the index's catalog row.
    let tablespace = unsafe { (*(*index.as_ptr()).rd_rel).reltablespace };
    let mut state = State {
        index: index.as_ptr(),
        builder: None,
        desc: crate::descriptor::read_descriptor(index, &crate::page::meta::read_meta(index)),
        types: crate::row::key_types(index),
        limit,
        dir: scratch_dir(tablespace),
        files: Vec::new(),
        rows: 0,
        tmp: PgMemoryContexts::new("bitbm25 build row"),
    };
    // SAFETY: a build scan with our callback and its state.
    let heap_tuples = unsafe { build_scan(heap, index, info, true, Some(callback), (&mut state as *mut State).cast()) };
    state.cut();
    let segs = merge_files(&state, limit);
    let _lock = structure_lock(index, true);
    for (path, seg) in segs {
        publish(index, &path, &seg);
    }
    (heap_tuples, state.rows)
}

/// Merges the build's files as `merge_plan` says, until it says nothing more.
fn merge_files(state: &State, budget: usize) -> Vec<(PathBuf, Segment)> {
    let open = |p: &PathBuf| Segment::open(p).unwrap_or_else(|e| crate::diag::raise_io(&format!("open {}", p.display()), e));
    let mut segs: Vec<(PathBuf, Segment)> = state.files.iter().map(|p| (p.clone(), open(p))).collect();
    let mut n = segs.len();
    loop {
        let stats: Vec<_> = segs.iter().map(|(_, s)| bitbm25::SegmentStats::new(s.info().rows, 0, s.info().bytes)).collect();
        let groups = bitbm25::merge_plan(&stats, 0.2);
        if groups.is_empty() {
            break;
        }
        for g in groups.iter().rev() {
            let parts: Vec<Part> = segs[g[0]..=g[g.len() - 1]].iter().map(|(_, s)| Part::new(s.clone(), None)).collect();
            let path = state.dir.0.join(format!("merge-{n}.seg"));
            n += 1;
            let mut out = BufWriter::new(File::create(&path).unwrap_or_else(|e| crate::diag::raise_io(&format!("create {}", path.display()), e)));
            // A build merges whatever its budget: the engine's need grows with rows and the largest
            // term only, and a build that left segments unmerged would leave the work to VACUUM.
            let _ = budget;
            match Merge::in_schema(Arc::new(state.desc.engine_schema()), parts).and_then(|m| m.scratch(&state.dir.0).interrupt(crate::diag::engine_interrupt).write_to(&mut out)) {
                Ok(_) => {}
                Err(e) => crate::diag::raise_engine(e, crate::diag::EngineAt::Other),
            }
            std::io::Write::flush(&mut out).unwrap_or_else(|e| crate::diag::raise_io(&format!("write {}", path.display()), e));
            segs.splice(g[0]..=g[g.len() - 1], [(path.clone(), open(&path))]);
        }
    }
    segs
}

/// Copies a segment file into a new page chain and adds it to the manifest.
pub(crate) fn publish(index: &PgRelation, path: &PathBuf, seg: &Segment) {
    let id = new_chain_id(index);
    let mut w = ChainWriter::new(index, Kind::Segment, id, WriteMode::Shared);
    let mut f = File::open(path).unwrap_or_else(|e| crate::diag::raise_io(&format!("open {}", path.display()), e));
    std::io::copy(&mut f, &mut w).unwrap_or_else(|e| crate::diag::raise_io(&format!("copy {}", path.display()), e));
    let (chain, crc, claims) = w.finish().unwrap_or_else(|e| crate::diag::raise_io("write a bitbm25 segment chain", e));
    let info = seg.info();
    let entry = SegmentEntry { chain, rows: info.rows, format_version: info.format_version, exclusion: None, excluded: 0, exclusion_crc: 0, header_crc: crc, pages: crate::page::alloc::written(&claims) };
    swap(index, Delta::AddSegment { seg: entry.clone(), flushed: None, claims });
    crate::cache::seed(index, &entry, Some(path)); // the first query maps it, builds nothing
}
