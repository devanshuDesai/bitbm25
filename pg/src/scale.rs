//! Execution and scale (wave 4): its settings and `bitbm25.prewarm`. Part A's switches of the scan's
//! heap access and planning are each off until the wave gate sets its default (plan ruling R3);
//! Part B's build and parallel scan settings.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;
use std::sync::Arc;

use bitbm25::{CollectionStats, FieldStats, Search};
use pgrx::prelude::*;
use pgrx::{pg_sys, PgList, PgRelation};

use crate::descriptor::Descriptor;
use crate::diag::Diag;

pub(crate) static ENABLE_READ_STREAM: pgrx::GucSetting<bool> = pgrx::GucSetting::<bool>::new(false);
pub(crate) static ENABLE_INDEX_ONLY: pgrx::GucSetting<bool> = pgrx::GucSetting::<bool>::new(false);
pub(crate) static ENABLE_JOIN_LIMIT_HINT: pgrx::GucSetting<bool> = pgrx::GucSetting::<bool>::new(false);
pub(crate) static ENABLE_PENDING_REUSE: pgrx::GucSetting<bool> = pgrx::GucSetting::<bool>::new(false);
/// Decision 25 (option C): a generic plan's `==> $n` takes the pushed order (`plan::set_rel_pathlist`).
pub(crate) static ENABLE_GENERIC_ORDER_PUSHDOWN: pgrx::GucSetting<bool> = pgrx::GucSetting::<bool>::new(false);

/// `bitbm25.build_summary_min_duration` (ms): a build that takes at least this long ends with a
/// NOTICE of its rows, segments, bytes, workers and seconds; -1 never.
pub(crate) static BUILD_SUMMARY_MIN_DURATION: pgrx::GucSetting<i32> = pgrx::GucSetting::<i32>::new(60_000);

/// `bitbm25.enable_parallel_build`: on, a build uses the workers Postgres plans for it
/// (`max_parallel_maintenance_workers`); off, it builds serially whatever was planned.
pub(crate) static ENABLE_PARALLEL_BUILD: pgrx::GucSetting<bool> = pgrx::GucSetting::<bool>::new(true);

/// `bitbm25.max_parallel_workers`: the most workers a bitbm25 scan plans, under Postgres's
/// `max_parallel_workers_per_gather`; -1 that setting alone. 0 (no parallel scans) until the wave
/// gate decides (R33).
pub(crate) static MAX_PARALLEL_WORKERS: pgrx::GucSetting<i32> = pgrx::GucSetting::<i32>::new(0);

/// `bitbm25.parallel_min_matches`: the fewest matches (a matcher scan: rows) a scan is expected to
/// read for a parallel plan to be offered. The default is calibrated (plan Task D4, 2026-12-11,
/// with `cost.rs`'s constants): an unordered row scan with two workers over an eight-segment index
/// ran slower than the serial scan of the same query at 43,285 matches and faster at 49,396 and at
/// every larger count; 45,000 is the crossing, interpolated in log(matches).
pub(crate) static PARALLEL_MIN_MATCHES: pgrx::GucSetting<i32> = pgrx::GucSetting::<i32>::new(45_000);

/// `bitbm25.parallel_pending_bytes`: the most bytes of pending parts a parallel scan's leader
/// passes its workers, framed (C2, kind 1); past it the leader passes the list's range they
/// cover, and each participant that needs the pending rows builds them once as one segment
/// (kind 2).
pub(crate) static PARALLEL_PENDING_BYTES: pgrx::GucSetting<i32> = pgrx::GucSetting::<i32>::new(64 << 20);

/// `bitbm25.partition_statistics` (spec §4 "Statistics"): a scored scan of a partition read
/// through its partitioned parent scores with its own index's statistics (`partition`, TIN's rule)
/// or with every leaf partition's summed (`global`), as one index over the parent would. Read when
/// a scan starts, so a cached plan follows `SET` (R29).
#[derive(Clone, Copy, Debug, PartialEq, Eq, pgrx::PostgresGucEnum)]
pub(crate) enum PartitionStatistics {
    #[name = c"partition"]
    Partition,
    #[name = c"global"]
    Global,
}

pub(crate) static PARTITION_STATISTICS: pgrx::GucSetting<PartitionStatistics> = pgrx::GucSetting::<PartitionStatistics>::new(PartitionStatistics::Partition);

/// Gatherings of every leaf partition's statistics (tests: once per execution and query text).
#[cfg(any(test, feature = "pg_test"))]
pub(crate) static GLOBAL_STATS_GATHERS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The workers a bitbm25 scan may plan: `max_parallel_workers_per_gather`, capped by
/// `bitbm25.max_parallel_workers` unless that is -1.
pub(crate) fn worker_cap() -> i32 {
    // SAFETY: a plain read of Postgres's setting.
    let gather = unsafe { pg_sys::max_parallel_workers_per_gather };
    match MAX_PARALLEL_WORKERS.get() {
        -1 => gather,
        n => n.min(gather),
    }
}

/// Tests: heap pages read all-visible (index-only output in a transaction, where VACUUM can't set a
/// bit): 1 every page, 2 the even-numbered ones; 0 the visibility map's bits.
#[cfg(any(test, feature = "pg_test"))]
pub(crate) static TEST_ALL_VISIBLE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Registers the settings, in `_PG_init`.
pub(crate) fn register_gucs() {
    pgrx::GucRegistry::define_bool_guc(
        c"bitbm25.enable_read_stream",
        c"Fetches a bitbm25 scan's heap rows through a read stream, its pages read ahead of the rows.",
        c"Off: each row is fetched on its own as it is returned.",
        &ENABLE_READ_STREAM,
        pgrx::GucContext::Userset,
        pgrx::GucFlags::default(),
    );
    pgrx::GucRegistry::define_bool_guc(
        c"bitbm25.enable_index_only",
        c"Returns covered columns from a bitbm25 index on all-visible heap pages, as an index-only scan does.",
        c"Off: every row is fetched from the heap. Postgres's enable_indexonlyscan must be on too.",
        &ENABLE_INDEX_ONLY,
        pgrx::GucContext::Userset,
        pgrx::GucFlags::default(),
    );
    pgrx::GucRegistry::define_bool_guc(
        c"bitbm25.enable_join_limit_hint",
        c"Sizes a bitbm25 ordered scan's first search by a LIMIT above inner joins on foreign keys.",
        c"Off: below a join the scan's first search takes its default size.",
        &ENABLE_JOIN_LIMIT_HINT,
        pgrx::GucContext::Userset,
        pgrx::GucFlags::default(),
    );
    pgrx::GucRegistry::define_bool_guc(
        c"bitbm25.enable_pending_reuse",
        c"Keeps a backend's segment of an index's pending rows across appends, building only the rows appended since.",
        c"Off: the pending rows' segment is built again whenever rows are appended.",
        &ENABLE_PENDING_REUSE,
        pgrx::GucContext::Userset,
        pgrx::GucFlags::default(),
    );
    pgrx::GucRegistry::define_bool_guc(
        c"bitbm25.enable_generic_order_pushdown",
        c"Plans a generic plan's ==> $n without the unordered bitbm25 scan when an ordered one gives the query's whole ORDER BY.",
        c"Off: a generic plan may sort the unordered scan, which it prices at the default selectivity.",
        &ENABLE_GENERIC_ORDER_PUSHDOWN,
        pgrx::GucContext::Userset,
        pgrx::GucFlags::EXPLAIN,
    );
    pgrx::GucRegistry::define_int_guc(
        c"bitbm25.build_summary_min_duration",
        c"Reports a bitbm25 index build that takes at least this long with a NOTICE.",
        c"The NOTICE gives the rows, segments, bytes, workers and seconds of the build; -1 never reports.",
        &BUILD_SUMMARY_MIN_DURATION,
        -1,
        i32::MAX,
        pgrx::GucContext::Userset,
        pgrx::GucFlags::UNIT_MS,
    );
    pgrx::GucRegistry::define_int_guc(
        c"bitbm25.max_parallel_workers",
        c"Sets the most parallel workers a bitbm25 scan plans, under max_parallel_workers_per_gather.",
        c"-1: max_parallel_workers_per_gather alone; 0: bitbm25 scans run serially.",
        &MAX_PARALLEL_WORKERS,
        -1,
        1024,
        pgrx::GucContext::Userset,
        pgrx::GucFlags::default(),
    );
    pgrx::GucRegistry::define_int_guc(
        c"bitbm25.parallel_min_matches",
        c"Sets the fewest matches a bitbm25 scan is expected to read for a parallel plan to be offered.",
        c"A matcher scan counts the table's rows.",
        &PARALLEL_MIN_MATCHES,
        0,
        i32::MAX,
        pgrx::GucContext::Userset,
        pgrx::GucFlags::default(),
    );
    pgrx::GucRegistry::define_int_guc(
        c"bitbm25.parallel_pending_bytes",
        c"Sets the most bytes of pending parts a parallel bitbm25 scan's leader passes to its workers.",
        c"Past it, each participant that needs the pending rows builds them from the pending list as one segment.",
        &PARALLEL_PENDING_BYTES,
        0,
        (1 << 30) - 1,
        pgrx::GucContext::Userset,
        pgrx::GucFlags::UNIT_BYTE,
    );
    pgrx::GucRegistry::define_enum_guc(
        c"bitbm25.partition_statistics",
        c"Scores a partition read through its partitioned table with its own index's statistics (partition) or with every partition's summed (global).",
        c"global: each row's score is its score in one index over the whole table; every partition's index must score the fields alike.",
        &PARTITION_STATISTICS,
        pgrx::GucContext::Userset,
        pgrx::GucFlags::default(),
    );
    pgrx::GucRegistry::define_bool_guc(
        c"bitbm25.enable_parallel_build",
        c"Lets a bitbm25 index build use the parallel workers Postgres plans for it.",
        c"Off: every build is serial, whatever max_parallel_maintenance_workers allows.",
        &ENABLE_PARALLEL_BUILD,
        pgrx::GucContext::Userset,
        pgrx::GucFlags::default(),
    );
}

/// `bitbm25.prewarm` (A9): every segment's cache file made ready (a missing one built from the
/// pages, `cache::ensure`) and read through; with `mode` `'all'` also every block of the index's
/// pages into shared buffers, as `pg_prewarm` reads them. Returns the bytes read. Needs `SELECT`
/// on the table (or on the index's columns), as reading the index does.
pub(crate) fn prewarm(index: pgrx::PgRelation, mode: &str) -> i64 {
    let all = match mode {
        "cache" => false,
        "all" => true,
        _ => crate::diag::Diag::new("invalid-input", pgrx::PgSqlErrorCode::ERRCODE_INVALID_PARAMETER_VALUE, format!("bitbm25.prewarm's mode is 'cache' or 'all', not '{mode}'"))
            .hint("Check the value the message names.")
            .raise(),
    };
    let rel = crate::am::open_bitbm25_index(index.oid());
    // SAFETY: an open index's pg_index row.
    let nkeys = unsafe { (*(*rel.as_ptr()).rd_index).indnkeyatts };
    crate::functions::require_select(&rel, &(1..=nkeys).collect::<Vec<i16>>());
    // (a second try counts from nothing, and finds the files the first one made)
    let mut bytes = crate::page::reread::current(&rel, |meta| {
        let _ = crate::descriptor::try_read_descriptor(&rel, meta)?; // refuses another analysis version
        let mut bytes = 0u64;
        for e in &crate::page::manifest::try_read_manifest(&rel, meta)?.segments {
            drop(crate::cache::ensure(&rel, meta.incarnation, meta.blocks, e, crate::cache::Build::WaitForBuilder)?);
            let path = crate::cache::segment_path(&rel, meta.incarnation, e);
            match crate::cache::read_through(&path) {
                Ok(n) => bytes += n,
                // removed since `ensure` (a VACUUM merge retired the segment, its sweep the file):
                // nothing a query will map
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => crate::diag::raise_io(&format!("read bitbm25 cache file {}", path.display()), err),
            }
        }
        Ok(bytes)
    });
    if all {
        // SAFETY: the open index; each buffer released at once.
        unsafe {
            let blocks = pg_sys::RelationGetNumberOfBlocksInFork(rel.as_ptr(), pg_sys::ForkNumber::MAIN_FORKNUM);
            for b in 0..blocks {
                pgrx::check_for_interrupts();
                let buf = pg_sys::ReadBufferExtended(rel.as_ptr(), pg_sys::ForkNumber::MAIN_FORKNUM, b, pg_sys::ReadBufferMode::RBM_NORMAL, std::ptr::null_mut());
                pg_sys::ReleaseBuffer(buf);
                bytes += pg_sys::BLCKSZ as u64;
            }
        }
    }
    bytes as i64
}

// ---- global partition statistics (C3, spec §4 "Statistics", R29) ----

/// A text field as every partition's index names it: its index column and, for a jsonb path's
/// sub-field, the path (field numbers differ between indexes that discovered paths in different
/// orders).
type FieldKey = (i16, Option<Vec<String>>);

fn field_key(d: &Descriptor, f: u16) -> FieldKey {
    match (f as usize).checked_sub(d.base.fields.len()) {
        None => (d.base.fields[f as usize].column, None),
        Some(p) => (d.paths[p].column, Some(d.paths[p].path.clone())),
    }
}

/// The settings a field of `d` named `key` is analyzed and scored with: its own, or a jsonb path's
/// (the index's); None where `d` has no such column.
fn settings_of<'a>(d: &'a Descriptor, key: &FieldKey) -> Option<&'a crate::descriptor::FieldDesc> {
    match key.1 {
        None => d.base.fields.iter().find(|f| f.column == key.0),
        Some(_) => d.base.json.as_ref().filter(|_| d.base.json_columns.contains(&key.0)),
    }
}

/// Each field of `from` (the scan's own index) as the same (index column, jsonb path) field of `to`
/// (another partition's index), None where `to` lacks it (a path that partition never held).
pub(crate) fn field_map(from: &Descriptor, to: &Descriptor) -> Vec<Option<u16>> {
    let of_to: HashMap<FieldKey, u16> = (0..to.field_count() as u16).map(|g| (field_key(to, g), g)).collect();
    (0..from.field_count() as u16).map(|f| of_to.get(&field_key(from, f)).copied()).collect()
}

/// The BM25 leaves of `p` (the ones `Search::stats` reports statistics for), as (field, query).
fn scored_leaves<'a>(p: &'a bitbm25::Pred, out: &mut Vec<(u16, &'a bitbm25::Query)>) {
    match p {
        bitbm25::Pred::Leaf { field, query, weight: bitbm25::Weighting::Bm25 } => out.push((*field, query)),
        bitbm25::Pred::And(ps) | bitbm25::Pred::Or(ps) | bitbm25::Pred::DisMax(ps) => ps.iter().for_each(|p| scored_leaves(p, out)),
        bitbm25::Pred::Not(p) => scored_leaves(p, out),
        _ => {}
    }
}

fn add_field(to: &mut FieldStats, o: &FieldStats) {
    to.rows += o.rows;
    to.total_len += o.total_len;
    for (t, &d) in &o.df {
        *to.df.entry(t.clone()).or_default() += d;
    }
}

/// Each leaf partition's index and its statistics by field.
type Shares = Vec<(pg_sys::Oid, BTreeMap<FieldKey, FieldStats>)>;

/// One gathering (R29's key: the query's memory, the top partitioned index and the scored
/// (field, query) set).
struct Gathered {
    cxt: pg_sys::MemoryContext,
    top_index: pg_sys::Oid,
    key: Vec<(FieldKey, String)>,
    shares: Rc<Shares>,
}

/// The most gatherings kept, the oldest dropped first (a LATERAL over many query texts gathers
/// once per text and reads only its latest).
const GATHERINGS_KEPT: usize = 64;

thread_local! {
    static GATHERED: RefCell<Vec<Gathered>> = const { RefCell::new(Vec::new()) };
    /// The query memories with `forget_gathered` registered.
    static WATCHED: RefCell<Vec<pg_sys::MemoryContext>> = const { RefCell::new(Vec::new()) };
}

/// A query's memory is reset or deleted (its statement ended, or failed): its gatherings go.
#[pg_guard]
unsafe extern "C-unwind" fn forget_gathered(cxt: *mut std::ffi::c_void) {
    let cxt: pg_sys::MemoryContext = cxt.cast();
    GATHERED.with(|g| g.borrow_mut().retain(|e| e.cxt != cxt));
    WATCHED.with(|w| w.borrow_mut().retain(|&c| c != cxt));
}

fn rel_name(oid: pg_sys::Oid) -> String {
    // SAFETY: a syscache lookup; NULL for a relation that's gone.
    let n = unsafe { pg_sys::get_rel_name(oid) };
    if n.is_null() {
        format!("{}", oid.to_u32())
    } else {
        // SAFETY: a palloc'd C string.
        unsafe { std::ffi::CStr::from_ptr(n) }.to_string_lossy().into_owned()
    }
}

/// query-unsupported: `table`, a leaf partition of `top`, has no valid bitbm25 index attached to
/// `top`'s partitioned index (`index`; None: the scan's own index is attached to none of `top`'s).
fn outside(top: pg_sys::Oid, table: pg_sys::Oid, index: Option<pg_sys::Oid>, why: &str) -> ! {
    let (p, t) = (rel_name(top), rel_name(table));
    let within = index.map_or_else(|| format!("a partitioned index of \"{p}\""), |i| format!("the partitioned index \"{}\"", rel_name(i)));
    Diag::new("query-unsupported", PgSqlErrorCode::ERRCODE_FEATURE_NOT_SUPPORTED, format!("bitbm25.partition_statistics = global over \"{p}\" with partition \"{t}\" outside {within} is not supported yet"))
        .detail(format!("Global statistics sum every partition's index under one partitioned index of the table, pruned partitions included, and \"{t}\" {why}: its rows would be missing from the sum."))
        .hint(format!("CREATE INDEX ON {p} USING bitbm25 (..) indexes every partition but foreign tables; ALTER INDEX <its index> ATTACH PARTITION <a partition's index> attaches one made alone. Or SET bitbm25.partition_statistics = partition."))
        .raise()
}

/// Under `bitbm25.partition_statistics = global` (spec §4 "Statistics", R29): the statistics a
/// scored search of `index` (a leaf partition's index, the partition read through `top_parent`)
/// scores with, numbered as `desc` (the search's descriptor) numbers its fields: every leaf
/// partition's index's statistics for `pred`'s BM25 leaves, summed, pruned partitions included,
/// with `own` (the search's own parts', read now) as `index`'s share. The leaves are listed from
/// the table (`find_all_inheritors` on `top_parent`); each must have a valid bitbm25 index attached
/// under `index`'s ancestor on `top_parent` (`pg_inherits` of the indexes), opened
/// `AccessShareLock`: a leaf without one (a foreign table, which Postgres's partitioned indexes
/// skip, or one left out after `CREATE INDEX ON ONLY`) raises query-unsupported naming it, pruned or
/// not, never a smaller sum. Fields are matched by (index column, jsonb path); their analyzers, k1
/// and b must agree, else partition-statistics-mismatch. Gathered once per (`es_query_cxt`, top
/// partitioned index, the scored (field, query) set); an inheritance parent raises
/// query-unsupported.
pub(crate) unsafe fn global_stats(estate: *mut pg_sys::EState, top_parent: pg_sys::Oid, index: pg_sys::Relation, desc: &Descriptor, pred: &bitbm25::Pred, own: &CollectionStats) -> CollectionStats {
    // SAFETY: an open index and the executor state of the scan reading it.
    unsafe {
        if pg_sys::get_rel_relkind(top_parent) as u8 != pg_sys::RELKIND_PARTITIONED_TABLE {
            Diag::new("query-unsupported", PgSqlErrorCode::ERRCODE_FEATURE_NOT_SUPPORTED, format!("bitbm25.partition_statistics = global over the inheritance parent \"{}\" is not supported yet", rel_name(top_parent)))
                .detail("An inheritance child's index belongs to no partitioned index whose partitions' statistics could be summed.")
                .hint("SET bitbm25.partition_statistics = partition (each child scores with its own index's statistics), or partition the table declaratively.")
                .raise();
        }
        let own_index = (*index).rd_id;
        let top_index = PgList::<pg_sys::Oid>::from_pg(pg_sys::get_partition_ancestors(own_index))
            .iter_oid()
            .find(|&i| pg_sys::IndexGetRelation(i, false) == top_parent)
            .unwrap_or_else(|| outside(top_parent, (*(*index).rd_index).indrelid, None, &format!("is searched through its own index \"{}\", attached to none", rel_name(own_index))));
        let mut scored = Vec::new();
        scored_leaves(pred, &mut scored);
        let mut key: Vec<(FieldKey, String)> = scored.iter().map(|&(f, q)| (field_key(desc, f), format!("{q:?}"))).collect();
        key.sort();
        key.dedup();
        let cxt = (*estate).es_query_cxt;
        let hit = GATHERED.with(|g| g.borrow().iter().find(|e| e.cxt == cxt && e.top_index == top_index && e.key == key).map(|e| e.shares.clone()));
        let shares = match hit {
            Some(s) => s,
            None => {
                let s = Rc::new(gather(top_parent, top_index, index, desc, &scored, own));
                remember(Gathered { cxt, top_index, key, shares: s.clone() });
                s
            }
        };
        // every other leaf's share as gathered, this index's as its search reads it now (a row
        // appended since the gathering would otherwise be a term the sum lacks)
        let mut sum: BTreeMap<FieldKey, FieldStats> = BTreeMap::new();
        for (_, share) in shares.iter().filter(|s| s.0 != own_index) {
            for (k, st) in share {
                add_field(sum.entry(k.clone()).or_default(), st);
            }
        }
        for (&f, st) in &own.fields {
            add_field(sum.entry(field_key(desc, f)).or_default(), st);
        }
        let back: HashMap<FieldKey, u16> = (0..desc.field_count() as u16).map(|f| (field_key(desc, f), f)).collect();
        CollectionStats { fields: sum.into_iter().filter_map(|(k, st)| back.get(&k).map(|&f| (f, st))).collect() }
    }
}

fn remember(g: Gathered) {
    let cxt = g.cxt;
    GATHERED.with(|all| {
        let mut all = all.borrow_mut();
        if all.len() >= GATHERINGS_KEPT {
            all.remove(0);
        }
        all.push(g);
    });
    if !WATCHED.with(|w| w.borrow().contains(&cxt)) {
        // SAFETY: the query's memory, live while its scans run; the callback is freed with it.
        unsafe {
            let cb = pg_sys::MemoryContextAlloc(cxt, std::mem::size_of::<pg_sys::MemoryContextCallback>()).cast::<pg_sys::MemoryContextCallback>();
            (*cb).func = Some(forget_gathered);
            (*cb).arg = cxt.cast();
            pg_sys::MemoryContextRegisterResetCallback(cxt, cb);
        }
        WATCHED.with(|w| w.borrow_mut().push(cxt));
    }
}

/// Every leaf partition's share (see `global_stats`): `own` for the scan's own `index`, each other
/// leaf's index read through a view of its own. Settings are checked against the first leaf's.
unsafe fn gather(top_parent: pg_sys::Oid, top_index: pg_sys::Oid, index: pg_sys::Relation, desc: &Descriptor, scored: &[(u16, &bitbm25::Query)], own: &CollectionStats) -> Shares {
    // SAFETY: catalog reads; each index opened under AccessShareLock after its table.
    unsafe {
        #[cfg(any(test, feature = "pg_test"))]
        GLOBAL_STATS_GATHERS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let lock = pg_sys::AccessShareLock as pg_sys::LOCKMODE;
        let tables: Vec<pg_sys::Oid> = PgList::<pg_sys::Oid>::from_pg(pg_sys::find_all_inheritors(top_parent, lock, std::ptr::null_mut()))
            .iter_oid()
            .filter(|&t| pg_sys::get_rel_relkind(t) as u8 != pg_sys::RELKIND_PARTITIONED_TABLE)
            .collect();
        let mut index_of: HashMap<pg_sys::Oid, pg_sys::Oid> = HashMap::new();
        for i in PgList::<pg_sys::Oid>::from_pg(pg_sys::find_all_inheritors(top_index, lock, std::ptr::null_mut())).iter_oid() {
            if pg_sys::get_rel_relkind(i) as u8 == pg_sys::RELKIND_INDEX {
                index_of.insert(pg_sys::IndexGetRelation(i, false), i);
            }
        }
        let own_index = (*index).rd_id;
        let keys: Vec<FieldKey> = {
            let mut k: Vec<FieldKey> = scored.iter().map(|&(f, _)| field_key(desc, f)).collect();
            k.sort();
            k.dedup();
            k
        };
        let mut first: Option<(pg_sys::Oid, Arc<Descriptor>)> = None;
        let mut shares = Shares::new();
        for t in tables {
            pgrx::check_for_interrupts();
            let Some(&i) = index_of.get(&t) else { outside(top_parent, t, Some(top_index), "has no index attached to it") };
            let rel = PgRelation::with_lock(i, lock);
            if !(*(*rel.as_ptr()).rd_index).indisvalid {
                outside(top_parent, t, Some(top_index), &format!("has an invalid index \"{}\" (REINDEX it)", rel_name(i)));
            }
            let (d, stats) = if i == own_index {
                (Arc::new(desc.clone()), own.clone())
            } else {
                let view = crate::view::open_view(&rel);
                let d = view.desc.clone();
                let map = field_map(desc, &d);
                let leaves: Vec<bitbm25::Pred> = scored.iter().filter_map(|&(f, q)| map[f as usize].map(|g| bitbm25::Pred::Leaf { field: g, query: q.clone(), weight: bitbm25::Weighting::Bm25 })).collect();
                let stats = if leaves.is_empty() {
                    CollectionStats::default() // none of the scored fields: a path the partition never held
                } else {
                    let schema = crate::descriptor::engine_schema_of(&d);
                    Search::in_schema(schema, view.all_parts(), bitbm25::Pred::Or(leaves)).and_then(|s| s.stats()).unwrap_or_else(|e| crate::diag::raise_engine(e, crate::diag::EngineAt::Other))
                };
                (d, stats)
            };
            match &first {
                None => first = Some((i, d.clone())),
                Some((fi, fd)) => {
                    for k in &keys {
                        let differ = |what: &str, x: String, y: String| {
                            let names = crate::functions::field_names(&PgRelation::from_pg(index), desc);
                            let field = (0..desc.field_count() as u16).find(|&f| field_key(desc, f) == *k).map_or_else(String::new, |f| names[f as usize].clone());
                            mismatch(top_parent, &field, what, (*fi, x), (i, y))
                        };
                        match (settings_of(fd, k), settings_of(&d, k)) {
                            (Some(a), Some(b)) => {
                                let analysis = |f: &crate::descriptor::FieldDesc| format!("'{}' (search '{}', version {})", f.analyzer, f.search_analyzer, f.analysis_version);
                                if analysis(a) != analysis(b) {
                                    differ("analyzer", analysis(a), analysis(b));
                                }
                                if a.k1.to_bits() != b.k1.to_bits() {
                                    differ("k1", a.k1.to_string(), b.k1.to_string());
                                }
                                if a.b.to_bits() != b.b.to_bits() {
                                    differ("b", a.b.to_string(), b.b.to_string());
                                }
                            }
                            (a, b) => {
                                let has = |x: bool| if x { "indexed".to_string() } else { "absent".to_string() };
                                differ("the field", has(a.is_some()), has(b.is_some()));
                            }
                        }
                    }
                }
            }
            shares.push((i, stats.fields.iter().map(|(&g, st)| (field_key(&d, g), st.clone())).collect()));
        }
        shares
    }
}

/// partition-statistics-mismatch: two leaf partitions' indexes score `field` with different
/// `what`.
fn mismatch(top: pg_sys::Oid, field: &str, what: &str, (a, x): (pg_sys::Oid, String), (b, y): (pg_sys::Oid, String)) -> ! {
    Diag::new("partition-statistics-mismatch", PgSqlErrorCode::ERRCODE_INVALID_PARAMETER_VALUE, format!("the partitions of \"{}\" score {field} with different settings, so they can't share statistics", rel_name(top)))
        .detail(format!("Index \"{}\" has {what} = {x} on {field}; index \"{}\" has {what} = {y}.", rel_name(a), rel_name(b)))
        .hint("SET bitbm25.partition_statistics = partition, or rebuild one partition's index with the others' settings.")
        .raise()
}
