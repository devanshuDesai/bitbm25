//! CREATE INDEX and REINDEX (spec "Building"). The heap scan feeds the engine's `Builder`; when it
//! holds `maintenance_work_mem`, it is written to a file in `pgsql_tmp` and a new one starts. At the
//! end those files are merged as `merge_plan` says, still in `pgsql_tmp` (mapped, so memory stays
//! bounded), and only the segments left are copied into the index's pages.

use std::fs::File;
use std::io::BufWriter;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use bitbm25::{BuildOptions, Builder, Merge, Part, Segment};
use pgrx::prelude::*;
use pgrx::{PgMemoryContexts, PgRelation};

use crate::ids::pack;
use crate::options::IndexOptions;
use crate::page::chain::{ChainWriter, WriteMode};
use crate::page::manifest::{structure_lock, swap, Delta, SegmentEntry};
use crate::page::meta::new_chain_id;
use crate::page::stamp::Kind;

/// Segments a build cut because its builder reached `maintenance_work_mem` (for tests).
pub(crate) static CUTS: AtomicU64 = AtomicU64::new(0);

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
    builder: Option<Builder>,
    options: BuildOptions,
    limit: usize,
    dir: TempDir,
    files: Vec<PathBuf>,
    rows: u64,
    tmp: PgMemoryContexts,
}

impl State {
    fn new_builder(&self) -> Builder {
        Builder::new(self.options.clone()).unwrap_or_else(|e| crate::diag::raise_engine(e, crate::diag::EngineAt::Other))
    }

    /// Writes the builder out as the next file.
    fn cut(&mut self) {
        let Some(b) = self.builder.take() else { return };
        let path = self.dir.0.join(format!("build-{}.seg", self.files.len()));
        let mut out = BufWriter::new(File::create(&path).unwrap_or_else(|e| crate::diag::raise_io(&format!("create {}", path.display()), e)));
        b.write_to(&mut out).and_then(|_| std::io::Write::flush(&mut out)).unwrap_or_else(|e| crate::diag::raise_io(&format!("write {}", path.display()), e));
        self.files.push(path);
    }
}

#[pg_guard]
unsafe extern "C-unwind" fn callback(_index: pg_sys::Relation, tid: pg_sys::ItemPointer, values: *mut pg_sys::Datum, isnull: *mut bool, _alive: bool, state: *mut std::ffi::c_void) {
    // SAFETY: the build scan's arguments; `state` is our State.
    unsafe {
        if *isnull {
            return; // NULL rows are not indexed
        }
        let s = &mut *state.cast::<State>();
        let datum = *values;
        let id = pack(*tid);
        let tmp = s.tmp.value();
        let text: String = PgMemoryContexts::For(tmp).switch_to(|_| {
            <&str as FromDatum>::from_polymorphic_datum(datum, false, pg_sys::TEXTOID).unwrap_or("").to_owned()
        });
        pg_sys::MemoryContextReset(tmp);
        if s.builder.is_none() {
            s.builder = Some(s.new_builder());
        }
        let b = s.builder.as_mut().unwrap();
        b.add(id, &text).unwrap_or_else(|e| crate::diag::raise_engine(e, crate::diag::EngineAt::Other));
        s.rows += 1;
        if b.memory_bytes() > s.limit {
            CUTS.fetch_add(1, Relaxed);
            s.cut();
        }
    }
}

pub(crate) fn options_for(o: &IndexOptions) -> BuildOptions {
    let mut b = BuildOptions::default();
    (b.params, b.analyzer, b.tuning) = (o.params, o.analyzer.clone(), o.tuning.clone());
    b
}

/// The options the index's segments were built with, from its metapage: what every later segment
/// (a flush's, the pending rows') is built with too, whatever ALTER INDEX has set since. Segments
/// that differ in k1, b or analysis can't be searched or merged together.
pub(crate) fn built_options(meta: &crate::page::meta::Meta) -> BuildOptions {
    let mut b = BuildOptions::default();
    b.params = bitbm25::Params { k1: meta.k1, b: meta.b };
    b.analyzer = meta.analyzer_text.parse().unwrap_or_else(|e: std::io::Error| crate::diag::raise_engine(e, crate::diag::EngineAt::Other));
    b.tuning = meta.tuning.clone();
    b
}

/// Builds the index's segments from `heap` and publishes them; returns (heap tuples seen, rows indexed).
pub(crate) fn build(heap: pg_sys::Relation, index: &PgRelation, info: *mut pg_sys::IndexInfo) -> (f64, u64) {
    let o = crate::options::from_relation(index);
    // SAFETY: a plain read of the GUC (kilobytes).
    let limit = unsafe { pg_sys::maintenance_work_mem } as usize * 1024;
    // SAFETY: the index's catalog row.
    let tablespace = unsafe { (*(*index.as_ptr()).rd_rel).reltablespace };
    let mut state = State {
        builder: None,
        options: options_for(&o),
        limit,
        dir: scratch_dir(tablespace),
        files: Vec::new(),
        rows: 0,
        tmp: PgMemoryContexts::new("bitbm25 build row"),
    };
    // SAFETY: table_index_build_scan's body: the heap AM's range scan over every block, calling
    // back with each row's TID (HOT chain roots) and index value.
    // (through pgrx's guard: a cancel raised inside the scan must unwind through this frame, so
    // that the scratch directory and the builder are dropped)
    let heap_tuples = unsafe {
        let am = (*heap).rd_tableam;
        let scan = (*am).index_build_range_scan.expect("heap AM has index_build_range_scan");
        let (index_ptr, state_ptr) = (index.as_ptr(), (&mut state as *mut State).cast());
        pg_sys::ffi::pg_guard_ffi_boundary(|| scan(heap, index_ptr, info, true, false, true, 0, pg_sys::InvalidBlockNumber, Some(callback), state_ptr, std::ptr::null_mut()))
    };
    if state.rows > 0 {
        state.cut();
    }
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
            match Merge::new(parts).and_then(|m| m.scratch(&state.dir.0).interrupt(crate::diag::engine_interrupt).write_to(&mut out)) {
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
    swap(index, Delta::AddSegment { seg: entry, flushed: None, claims });
}
