//! Test-only SQL and counters (features `pg_test` and `injection_points`).

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use pgrx::prelude::*;
use pgrx::PgRelation;

/// Descriptors this backend read from pages (cache misses).
static DESCRIPTOR_READS: AtomicU64 = AtomicU64::new(0);

pub(crate) fn count_descriptor_read() {
    DESCRIPTOR_READS.fetch_add(1, Relaxed);
}

pub(crate) fn descriptor_reads() -> u64 {
    DESCRIPTOR_READS.load(Relaxed)
}

/// Calls this backend made to Postgres's `RecoveryInProgress()` for a metapage read
/// (`page::meta::recovery_in_progress`; pg_test builds, where it counts).
#[cfg(any(test, feature = "pg_test"))]
static RECOVERY_READS: AtomicU64 = AtomicU64::new(0);

#[cfg(any(test, feature = "pg_test"))]
pub(crate) fn count_recovery_read() {
    RECOVERY_READS.fetch_add(1, Relaxed);
}

#[cfg(any(test, feature = "pg_test"))]
pub(crate) fn recovery_reads() -> u64 {
    RECOVERY_READS.load(Relaxed)
}

/// Metapage reads that checked the recovery state (`page::meta::recovery_in_progress`, asked or
/// cached; pg_test builds, where it counts).
#[cfg(any(test, feature = "pg_test"))]
static RECOVERY_CHECKS: AtomicU64 = AtomicU64::new(0);

#[cfg(any(test, feature = "pg_test"))]
pub(crate) fn count_recovery_check() {
    RECOVERY_CHECKS.fetch_add(1, Relaxed);
}

#[cfg(any(test, feature = "pg_test"))]
pub(crate) fn recovery_checks() -> u64 {
    RECOVERY_CHECKS.load(Relaxed)
}

/// Engine schemas this backend built from descriptors (each parses the fields' analyzers).
static ENGINE_SCHEMAS: AtomicU64 = AtomicU64::new(0);

pub(crate) fn count_engine_schema() {
    ENGINE_SCHEMAS.fetch_add(1, Relaxed);
}

pub(crate) fn engine_schemas() -> u64 {
    ENGINE_SCHEMAS.load(Relaxed)
}

/// How often, in this backend, the planner hook saw a relation with a bitbm25 index.
static PLANNED: AtomicU64 = AtomicU64::new(0);

pub(crate) fn planned() {
    PLANNED.fetch_add(1, Relaxed);
}

/// Text of about `bytes` bytes: words of 3 to 11 letters drawn from a xorshift sequence of `seed`
/// (high-entropy text: nearly every word distinct).
pub(crate) fn entropy_text(seed: u64, bytes: usize) -> String {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut out = String::with_capacity(bytes + 16);
    while out.len() < bytes {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        let len = 3 + (x % 9) as usize;
        let mut y = x >> 8;
        for _ in 0..len {
            out.push((b'a' + (y % 26) as u8) as char);
            y /= 26;
            if y == 0 {
                y = x.rotate_left(17) | 1;
            }
        }
        out.push(' ');
    }
    out.truncate(bytes);
    out
}

pub(crate) fn open_named(name: &str) -> PgRelation {
    unsafe { PgRelation::open_with_name_and_share_lock(name).unwrap_or_else(|e| panic!("{name}: {e}")) }
}

/// The index's manifest.
pub(crate) fn manifest_of(index: &str) -> crate::page::manifest::Manifest {
    let rel = open_named(index);
    crate::page::manifest::read_manifest(&rel, &crate::page::meta::read_meta(&rel))
}

/// Pages as a comma-separated list, in order.
pub(crate) fn pages_text(r: &crate::page::alloc::Runs) -> String {
    r.pages().map(|b| b.to_string()).collect::<Vec<_>>().join(",")
}

/// The index's metapage.
pub(crate) fn meta_of(index: &str) -> crate::page::meta::Meta {
    crate::page::meta::read_meta(&open_named(index))
}

/// Each segment's bytes, read straight from the index's pages, oldest first.
pub(crate) fn segment_bytes(rel: &PgRelation) -> Vec<Vec<u8>> {
    let meta = crate::page::meta::read_meta(rel);
    let read = |e: &crate::page::manifest::SegmentEntry| crate::page::chain::read_chain(rel, &e.chain, crate::page::stamp::Kind::Segment, meta.blocks).unwrap_or_else(|e| panic!("{e:?}")).as_ref().to_vec();
    crate::page::manifest::read_manifest(rel, &meta).segments.iter().map(read).collect()
}

/// The index's segments and exclusions, read straight from its pages.
pub(crate) fn parts_of(index: &str) -> Vec<::bitbm25::Part> {
    let rel = open_named(index);
    let m = crate::page::manifest::read_manifest(&rel, &crate::page::meta::read_meta(&rel));
    m.segments
        .iter()
        .map(|e| {
            let blocks = crate::page::meta::read_meta(&rel).blocks;
            let bytes = crate::page::chain::read_chain(&rel, &e.chain, crate::page::stamp::Kind::Segment, blocks).unwrap_or_else(|e| panic!("{e:?}"));
            let seg = ::bitbm25::Segment::from_bytes(std::sync::Arc::new(bytes)).unwrap();
            let ex = e.exclusion.map(|c| {
                let b = crate::page::chain::read_chain(&rel, &c, crate::page::stamp::Kind::Exclusion, blocks).unwrap_or_else(|e| panic!("{e:?}"));
                seg.exclusion_from_bytes(b.as_ref()).unwrap()
            });
            ::bitbm25::Part::new(seg, ex)
        })
        .collect()
}

#[cfg(any(test, feature = "pg_test"))]
/// A Search over the index's pages answers `q` as brute-force BM25 over the table's rows does
/// (statistics over the rows the index holds: here, every non-NULL row of the table).
pub(crate) fn assert_matches_oracle(table: &str, column: &str, index: &str, q: &::bitbm25::Query, k: usize) {
    let o = crate::options::from_relation(&open_named(index));
    let rows: Vec<(u64, String)> = Spi::connect(|c| {
        c.select(&format!("SELECT (ctid::text::point)[0]::bigint, (ctid::text::point)[1]::bigint, {column} FROM {table} WHERE {column} IS NOT NULL"), None, &[])
            .unwrap()
            .map(|r| {
                let (b, off): (i64, i64) = (r.get(1).unwrap().unwrap(), r.get(2).unwrap().unwrap());
                ((b as u64) << 16 | off as u64, r.get::<String>(3).unwrap().unwrap())
            })
            .collect()
    });
    let refs: Vec<(u64, &str, bool)> = rows.iter().map(|(id, t)| (*id, t.as_str(), false)).collect();
    let want = ::bitbm25::oracle::score(&refs, q, o.params, &crate::options::field_options(&open_named(index), 0).analyzer);
    let s = ::bitbm25::Search::new(parts_of(index), q.clone()).unwrap();
    ::bitbm25::oracle::check_ranking(&s.top_k(k).unwrap(), &want, k).unwrap_or_else(|e| panic!("{q:?}: {e}"));
    assert_eq!(s.count(&mut ::bitbm25::AllVisible).unwrap(), want.len() as u64, "count {q:?}");
}

#[pg_schema]
mod bitbm25 {
    use super::*;

    #[pg_extern]
    fn test_planned() -> i64 {
        PLANNED.load(Relaxed) as i64
    }

    /// The build registry's records, live or not (t/059).
    #[pg_extern]
    fn test_build_registry() -> TableIterator<'static, (name!(pid, i32), name!(build, String))> {
        TableIterator::new(crate::upgrade::records())
    }

    /// The upgrade check before a write to the index, as a second build of the library in this
    /// backend would run it (t/059 (g)).
    #[pg_extern]
    fn test_second_build_write(index: pg_sys::Oid) {
        // SAFETY: opens the index named, held to the end of the transaction.
        let rel = unsafe { pgrx::PgRelation::with_lock(index, pg_sys::RowExclusiveLock as pg_sys::LOCKMODE) };
        crate::upgrade::check_again(rel.as_ptr());
    }

    /// The upgrade check's cost (t/059 (f)): the check as a backend's first write runs it, then
    /// again, in microseconds; and the registry's slots.
    #[pg_extern]
    fn test_build_check_cost() -> TableIterator<'static, (name!(first_us, f64), name!(again_us, f64), name!(slots, i32))> {
        TableIterator::once(crate::upgrade::check_cost())
    }

    /// The index's metapage generation.
    #[pg_extern]
    fn test_generation(index: pg_sys::Oid) -> i64 {
        let rel = unsafe { pgrx::PgRelation::with_lock(index, pg_sys::AccessShareLock as pg_sys::LOCKMODE) };
        crate::page::meta::read_meta(&rel).generation as i64
    }

    /// Rows in the index's pending list.
    #[pg_extern]
    fn test_pending_rows(index: pg_sys::Oid) -> i64 {
        let rel = unsafe { pgrx::PgRelation::with_lock(index, pg_sys::AccessShareLock as pg_sys::LOCKMODE) };
        crate::page::meta::read_meta(&rel).pending.rows as i64
    }

    /// Rows the index's exclusions leave out.
    #[pg_extern]
    fn test_excluded(index: pg_sys::Oid) -> i64 {
        let rel = unsafe { pgrx::PgRelation::with_lock(index, pg_sys::AccessShareLock as pg_sys::LOCKMODE) };
        crate::page::manifest::read_manifest(&rel, &crate::page::meta::read_meta(&rel)).segments.iter().map(|s| s.excluded as i64).sum()
    }

    /// The index's free, retired and in-flight page counts, as text.
    #[pg_extern]
    fn test_recycle_state(index: pg_sys::Oid) -> String {
        let rel = unsafe { pgrx::PgRelation::with_lock(index, pg_sys::AccessShareLock as pg_sys::LOCKMODE) };
        let meta = crate::page::meta::read_meta(&rel);
        let m = crate::page::manifest::read_manifest(&rel, &meta);
        let retired: usize = m.retired.iter().map(|r| r.pages.len()).sum();
        let flying: usize = meta.in_flight.iter().map(|c| c.pages.len()).sum();
        let used: u32 = m.segments.iter().map(|s| s.chain.pages + s.exclusion.map_or(0, |e| e.pages)).sum();
        format!("{} free, {retired} retired, {flying} in flight, {used} in segments", m.free.len())
    }

    /// The writes and reads of temporary files by this session's last aggregate run.
    #[pg_extern]
    fn test_agg_tape_calls() -> i64 {
        crate::scan::spill::CALLS.load(std::sync::atomic::Ordering::Relaxed) as i64
    }

    /// Full counts (passes over the index) this session's count scans made since the last call.
    #[pg_extern]
    fn test_count_passes() -> i64 {
        crate::scan::count::PASSES.swap(0, std::sync::atomic::Ordering::Relaxed) as i64
    }

    /// This session's counts ask the visibility map about each row alone where at most `n` can match,
    /// whatever the heap's size (0: by its size).
    #[pg_extern]
    fn test_count_rows_alone(n: i64) {
        crate::scan::count::TEST_ROWS_ALONE.store(n as u64, std::sync::atomic::Ordering::Relaxed);
    }

    /// Where every block of the index is: in its structures (metapage, manifest, segments,
    /// exclusions, pending list), free, retired, claimed by a writer, or none of those. An error
    /// if a block is in two structures, or in one and free (`measure_page_accounting`'s count).
    #[pg_extern]
    fn test_page_accounting(index: pg_sys::Oid) -> TableIterator<'static, (name!(reachable, i64), name!(free, i64), name!(retired, i64), name!(in_flight, i64), name!(unaccounted, i64))> {
        let rel = unsafe { pgrx::PgRelation::with_lock(index, pg_sys::AccessShareLock as pg_sys::LOCKMODE) };
        TableIterator::once(crate::page::blocks::page_accounting(&rel))
    }

    /// I12: every block of [0, max(`meta.blocks`, the file's length)) with its state: `live:meta`,
    /// `live:manifest`, `live:schema`, `live:segment`, `live:exclusion`, `pending`, `free` (the
    /// allocator's rule, the free list less every claim), `retired`, `in_flight`, `released`,
    /// `spare` (past `meta.blocks`, in the file, unreferenced) or `unaccounted`; the chain id of a
    /// live chain or a retired segment (0 for a retired manifest, exclusion or overflow chain, as
    /// `test_retired`); and whether the block is in the file. One snapshot: taken under the
    /// structure lock (an ERROR where a merge parked in publication holds it) and read again until
    /// the metapage and the file's length are what they were before the walk.
    #[pg_extern]
    fn test_page_map(index: pg_sys::Oid) -> TableIterator<'static, (name!(block, i64), name!(state, String), name!(chain_id, i64), name!(in_file, bool))> {
        let rel = unsafe { pgrx::PgRelation::with_lock(index, pg_sys::AccessShareLock as pg_sys::LOCKMODE) };
        let rows = crate::page::blocks::page_map(&rel, &mut |_| {}).unwrap_or_else(|e| pgrx::error!("test_page_map: {e}"));
        TableIterator::new(rows.into_iter().map(|r| (i64::from(r.block), r.state.to_string(), r.chain_id as i64, r.in_file)).collect::<Vec<_>>())
    }

    /// The oracle's corpus (terms t0 to t299), a row a text: test data both for us and for Lead.
    #[pg_extern]
    fn test_corpus(n: i32, seed: i64, max_len: i32) -> SetOfIterator<'static, String> {
        SetOfIterator::new(::bitbm25::oracle::corpus(n as usize, seed as u64, max_len as u64))
    }

    /// How many blocks the index's metapage has handed out or recorded.
    #[pg_extern]
    fn test_blocks(index: pg_sys::Oid) -> i64 {
        let rel = unsafe { pgrx::PgRelation::with_lock(index, pg_sys::AccessShareLock as pg_sys::LOCKMODE) };
        crate::page::meta::read_meta(&rel).blocks as i64
    }

    /// Rows the index holds: its segments' (excluded ones too) and its pending list's.
    #[pg_extern]
    fn test_indexed_rows(index: pg_sys::Oid) -> i64 {
        let rel = unsafe { pgrx::PgRelation::with_lock(index, pg_sys::AccessShareLock as pg_sys::LOCKMODE) };
        let meta = crate::page::meta::read_meta(&rel);
        let segs: u64 = crate::page::manifest::read_manifest(&rel, &meta).segments.iter().map(|e| e.rows).sum();
        (segs + meta.pending.rows) as i64
    }

    /// Pending segments built in this backend (of a whole list, or of a range of it), and segment
    /// statistics read for estimates.
    #[pg_extern]
    fn test_pending_builds() -> i64 {
        use std::sync::atomic::Ordering::Relaxed;
        (crate::view::PENDING_BUILDS.load(Relaxed) + crate::view::PENDING_PART_BUILDS.load(Relaxed)) as i64
    }

    #[pg_extern]
    fn test_part_opens() -> i64 {
        crate::scan::cost::PART_OPENS.load(std::sync::atomic::Ordering::Relaxed) as i64
    }

    /// Each segment's bytes, oldest first.
    #[pg_extern]
    fn test_segment_bytes(index: pg_sys::Oid) -> SetOfIterator<'static, Vec<u8>> {
        SetOfIterator::new(super::segment_bytes(&open(index)))
    }

    /// How many segments the index has.
    #[pg_extern]
    fn test_segments(index: pg_sys::Oid) -> i64 {
        let rel = unsafe { pgrx::PgRelation::with_lock(index, pg_sys::AccessShareLock as pg_sys::LOCKMODE) };
        crate::page::manifest::read_manifest(&rel, &crate::page::meta::read_meta(&rel)).segments.len() as i64
    }

    /// How many groups the engine's merge_plan would still merge.
    #[pg_extern]
    fn test_merge_plan(index: pg_sys::Oid) -> i64 {
        let rel = unsafe { pgrx::PgRelation::with_lock(index, pg_sys::AccessShareLock as pg_sys::LOCKMODE) };
        let m = crate::page::manifest::read_manifest(&rel, &crate::page::meta::read_meta(&rel));
        let stats: Vec<_> = m.segments.iter().map(|s| s.stats()).collect();
        ::bitbm25::merge_plan(&stats, crate::options::from_relation(&rel).dead_percent_threshold).len() as i64
    }

    /// Checks the index's answers for TIN text against its table, as this snapshot sees it:
    /// the rows a scan returns and the count are the rows whose text matches (the oracle's match
    /// set over the visible rows), each once; the ordered scan's top 10 and their scores are the
    /// engine's exhaustive ranking of those rows. Returns 'ok' or what differs.
    #[pg_extern]
    fn test_check(index: pg_sys::Oid, query: &str) -> String {
        let rel = unsafe { pgrx::PgRelation::with_lock(index, pg_sys::AccessShareLock as pg_sys::LOCKMODE) };
        let (table, column): (String, String) = {
            // (read-only SPI throughout: a standby can't assign the transaction id Spi::get_one would)
            let sql = format!("SELECT indrelid::regclass::text, pg_get_indexdef(indexrelid, 1, false) FROM pg_index WHERE indexrelid = {}", index.to_u32());
            Spi::connect(|c| c.select(&sql, None, &[]).unwrap().map(|r| (r.get::<String>(1).unwrap().unwrap(), r.get::<String>(2).unwrap().unwrap())).next().unwrap())
        };
        let id = |r: &pgrx::spi::SpiHeapTupleData| crate::ids::pack(r.get::<pg_sys::ItemPointerData>(1).unwrap().unwrap());
        let rows: Vec<(u64, String)> =
            Spi::connect(|c| c.select(&format!("SELECT ctid, {column} FROM {table} WHERE {column} IS NOT NULL"), None, &[]).unwrap().map(|r| (id(&r), r.get::<String>(2).unwrap().unwrap())).collect());
        let o = crate::options::from_relation(&rel);
        let a = crate::options::field_options(&rel, 0).analyzer;
        let q = ::bitbm25::Query::parse_tin(&a, query).unwrap_or_else(|e| crate::diag::raise_engine(e, crate::diag::EngineAt::Query { text: query, cursor: 0, relation: None, column: None }));
        let refs: Vec<(u64, &str, bool)> = rows.iter().map(|(i, t)| (*i, t.as_str(), false)).collect();
        let mut want: Vec<u64> = ::bitbm25::oracle::score(&refs, &q, o.params, &a).into_iter().map(|w| w.0).collect();
        want.sort_unstable();

        let text = query.replace('\'', "''");
        let mut all: Vec<u64> = Spi::connect(|c| c.select(&format!("SELECT ctid FROM {table} WHERE {column} ==> '{text}'"), None, &[]).unwrap().map(|r| id(&r)).collect());
        all.sort_unstable();
        if all != want {
            return format!("'{query}': the scan returned {} rows, {} match", all.len(), want.len());
        }
        let count: i64 = Spi::connect(|c| c.select(&format!("SELECT count(*) FROM {table} WHERE {column} ==> '{text}'"), None, &[]).unwrap().map(|r| r.get::<i64>(1).unwrap().unwrap()).next().unwrap());
        if count != want.len() as i64 {
            return format!("'{query}': count {count}, {} match", want.len());
        }
        // the ordered scan's order (ties by id), not a Sort's: where the LIMIT covers every match a
        // Sort over the unordered scan is as cheap (ruling 23). Set for this query alone, as
        // Postgres sets a function's SET clause (no SQL: a standby runs this too)
        // SAFETY: a GUC nest level opened and closed around the query, as fmgr_security_definer does.
        let level = unsafe {
            let level = pg_sys::NewGUCNestLevel();
            pg_sys::set_config_option(c"enable_sort".as_ptr(), c"off".as_ptr(), pg_sys::GucContext::PGC_USERSET, pg_sys::GucSource::PGC_S_SESSION, pg_sys::GucAction::GUC_ACTION_SAVE, true, 0, false);
            level
        };
        let top: Vec<(u64, f32)> = Spi::connect(|c| {
            c.select(&format!("SELECT ctid, bitbm25.score(ctid) FROM {table} WHERE {column} ==> '{text}' ORDER BY bitbm25.score(ctid) DESC LIMIT 10"), None, &[])
                .unwrap()
                .map(|r| (id(&r), r.get::<f32>(2).unwrap().unwrap_or(f32::NAN)))
                .collect()
        });
        // SAFETY: the level opened above.
        unsafe { pg_sys::AtEOXact_GUC(true, level) };
        let view = crate::view::open_view(&rel);
        let search = ::bitbm25::Search::new(view.all_parts(), q).unwrap();
        let ranked: Vec<(u64, f64)> = ::bitbm25::oracle::top_k_exhaustive(&search, usize::MAX >> 1).unwrap().into_iter().filter(|h| want.binary_search(&h.0).is_ok()).map(|h| (h.0, h.1 as f64)).collect();
        match ::bitbm25::oracle::check_ranking(&top, &ranked, 10) {
            Ok(()) => "ok".into(),
            Err(e) => format!("'{query}': {e}"),
        }
    }

    /// Adds one to the index's metapage generation (Generic WAL).
    #[pg_extern]
    fn test_bump_generation(index: pg_sys::Oid) {
        let rel = unsafe { pgrx::PgRelation::with_lock(index, pg_sys::RowExclusiveLock as pg_sys::LOCKMODE) };
        crate::page::meta::update_meta(&rel, |m| m.generation += 1);
    }

    fn open(index: pg_sys::Oid) -> pgrx::PgRelation {
        unsafe { pgrx::PgRelation::with_lock(index, pg_sys::RowExclusiveLock as pg_sys::LOCKMODE) }
    }

    /// A segment chain of `bytes` written and published, recorded with their CRC and as of segment
    /// format `format`, and the entry for it.
    pub(crate) fn publish(rel: &pgrx::PgRelation, bytes: &[u8], format: u32, replace: Option<u64>) -> crate::page::manifest::SegmentEntry {
        use std::io::Write;
        let id = crate::page::meta::new_chain_id(rel);
        let mut w = crate::page::chain::ChainWriter::new(rel, crate::page::stamp::Kind::Segment, id, crate::page::chain::WriteMode::Shared);
        w.write_all(bytes).unwrap();
        let (chain, crc, claims) = w.finish().unwrap();
        let seg = crate::page::manifest::SegmentEntry { chain, rows: 1, format_version: format, exclusion: None, excluded: 0, exclusion_crc: 0, header_crc: crc, pages: crate::page::alloc::written(&claims) };
        let d = match replace {
            None => crate::page::manifest::Delta::AddSegments { segs: vec![crate::cache::Publishable::unchecked(seg.clone())], flushed: None, claims },
            Some(old) => crate::page::manifest::Delta::ReplaceSegments { inputs: vec![crate::page::manifest::MergeInput { chain_id: old, exclusion: None }], output: Some(crate::cache::Publishable::unchecked(seg.clone())), claims },
        };
        crate::page::manifest::swap(rel, d);
        seg
    }

    /// The merge lock for a test merge (none with `bitbm25.test_skip_merge_lock`).
    fn test_merge_guard(rel: &pgrx::PgRelation) -> crate::merge::MergeGuard<'_> {
        if crate::mutations::TEST_SKIP_MERGE_LOCK.get() {
            crate::mutations::mark("bitbm25-mutation:test_skip_merge_lock");
            crate::merge::MergeGuard::bypassed(rel)
        } else {
            crate::merge::merge_lock(rel, true).expect("waited for")
        }
    }

    /// The inserter's prepared merge of the segments of chains `inputs` (M12, F2), from verified
    /// mappings, admitted under `budget` with `output_limit` as its cap, then the inserter's
    /// `merge_run` (through `merge_run_taken`), under the merge lock (none with
    /// `bitbm25.test_skip_merge_lock`).
    /// With `stale_exclusions` the inputs name exclusions that aren't theirs, so the swap refuses
    /// it (R8). Returns the outcome (`merged`, `no_run` when the admission refused it,
    /// `deferred_planning`, `output_over_cap`, `refused`), the chain ids and claimed pages it took,
    /// the run's whole estimate (engine + AM) and the attempt scope's heap
    /// peak (C17).
    #[pg_extern]
    #[allow(clippy::type_complexity)]
    fn test_merge_run(
        index: pg_sys::Oid,
        inputs: Vec<i64>,
        stale_exclusions: bool,
        budget: i64,
        output_limit: i64,
    ) -> TableIterator<'static, (name!(outcome, String), name!(chain_ids_taken, i64), name!(claims, i64), name!(estimate, i64), name!(heap_peak, i64))> {
        crate::mutations::require_superuser("test_merge_run");
        crate::mutations::mark("bitbm25-mutation:test_merge_run");
        let rel = open(index);
        let guard = test_merge_guard(&rel);
        let ids: Vec<u64> = inputs.iter().map(|&i| i as u64).collect();
        let r = crate::merge::run_inputs(&rel, &ids, stale_exclusions, budget as u64, output_limit as u64, &guard);
        drop(guard);
        TableIterator::once((r.outcome.name().into(), r.taken.chain_ids as i64, r.taken.pages.len() as i64, r.estimate.min(i64::MAX as u64) as i64, r.heap_peak as i64))
    }

    /// This backend's last inserter attempt (RC-I17: read in the attempt's own backend, so a
    /// single-session check needs no server log), every column from the attempt's own capture and
    /// objects, never recomputed (Interfaces). `limit` is `name:charge` (the plan's `limit` and
    /// `limit_charge` in one column: a table function returns at most 32). Beyond the plan's
    /// columns, `locked` lists each
    /// locked admission check as `site:manifest_bytes:need:refusal` (`claim`, then `swap`; need
    /// with FIXED_BYTES, `null` on overflow; refusal '' when it passed), so the planning need
    /// (`need`) and each locked check are apart (finding 5).
    #[pg_extern]
    #[allow(clippy::type_complexity)]
    fn test_last_merge() -> TableIterator<
        'static,
        (
            name!(outcome, String),
            name!(chain_ids_taken, i64),
            name!(claimed_pages, String),
            name!(holds, i64),
            name!(extended, i64),
            name!(budget, i64),
            name!(estimate, Option<i64>),
            name!(heap_peak, i64),
            name!(inputs, String),
            name!(reached, String),
            name!(stopped_at, String),
            name!(limit, String),
            name!(walked_pages, i64),
            name!(free_scans, i64),
            name!(max_hold_extended, i64),
            name!(probes, i64),
            name!(maps, i64),
            name!(prepares, i64),
            name!(examined_bytes, i64),
            name!(probed, String),
            name!(checksummed, String),
            name!(prepared, String),
            name!(planned_generation, i64),
            name!(output_bytes, i64),
            name!(manifest_bytes, i64),
            name!(next_chain_id, i64),
            name!(engine, Option<i64>),
            name!(bound, Option<i64>),
            name!(am, Option<i64>),
            name!(need, Option<i64>),
            name!(refusal, String),
                name!(locked, String),
        ),
    > {
        let r = crate::insert_merge::last();
        TableIterator::once((
            r.outcome.into(),
            r.chain_ids_taken,
            r.claimed_pages,
            r.holds,
            r.extended,
            r.budget,
            r.estimate,
            r.heap_peak,
            r.inputs,
            r.reached.into(),
            r.stopped_at.into(),
            if r.limit.is_empty() { String::new() } else { format!("{}:{}", r.limit, r.limit_charge) },
            r.walked_pages,
            r.free_scans,
            r.max_hold_extended,
            r.probes,
            r.maps,
            r.prepares,
            r.examined_bytes,
            r.probed,
            r.checksummed,
            r.prepared,
            r.planned_generation,
            r.output_bytes,
            r.manifest_bytes,
            r.next_chain_id,
            r.engine,
            r.bound,
            r.am,
            r.need,
            r.refusal.into(),
            r.locked,
        ))
    }

    /// RC-I9: the last attempt's AM sites. For each class of R14's table, A1 to A6: its charge
    /// (`am_terms` at the attempt's manifest size; NULL if the attempt admitted no run) and the heap
    /// its sites held above the level they began at, the most over the class's sites (measure
    /// builds). The attempt's whole is `test_last_merge().heap_peak`.
    #[pg_extern]
    fn test_last_merge_sites() -> TableIterator<'static, (name!(class, String), name!(charge, Option<i64>), name!(peak, i64))> {
        let r = crate::insert_merge::last();
        TableIterator::new(crate::measure::Am::ALL.iter().enumerate().map(|(k, c)| (c.name().to_string(), r.site_charges[k], r.site_peaks[k])).collect::<Vec<_>>())
    }

    /// What this backend's slot tables would grow by for an attempt on `index` now (Codex I2:
    /// `view::Room` for the 64 slots an attempt may put), which A3 charges on top of the metadata.
    #[pg_extern]
    fn test_slot_growth(index: pg_sys::Oid) -> i64 {
        crate::view::Room::of(index, crate::merge::INSERT_MAP_LIMIT).bytes() as i64
    }

    /// `Segment::metadata_bytes` of the segment's header (I9): what an attempt that maps it holds
    /// for it (A3), from its cache file if this server has one, else read from its chain.
    #[pg_extern]
    fn test_segment_metadata(index: pg_sys::Oid, chain_id: i64) -> i64 {
        let rel = open(index);
        let meta = crate::page::meta::read_meta(&rel);
        let m = crate::page::manifest::read_manifest(&rel, &meta);
        let e = m.segments.iter().find(|s| s.chain.chain_id as i64 == chain_id).unwrap_or_else(|| pgrx::error!("test_segment_metadata: no segment has chain id {chain_id}"));
        let n = match std::fs::read(crate::cache::segment_path(&rel, meta.incarnation, e)) {
            Ok(bytes) => ::bitbm25::Segment::metadata_bytes(&bytes),
            Err(_) => {
                let bytes = crate::page::chain::read_chain(&rel, &e.chain, crate::page::stamp::Kind::Segment, meta.blocks).unwrap_or_else(|e| pgrx::error!("test_segment_metadata: {e:?}"));
                ::bitbm25::Segment::metadata_bytes(bytes.as_ref())
            }
        };
        i64::try_from(n.unwrap_or_else(|e| pgrx::error!("test_segment_metadata: {e:?}"))).unwrap_or(i64::MAX)
    }

    /// The metapage's in-flight claims, in order: each owner's transaction id (`RELEASED_OWNER` is
    /// 1, the pending list's 0) and its pages, comma-separated.
    #[pg_extern]
    fn test_in_flight(index: pg_sys::Oid) -> TableIterator<'static, (name!(owner, i64), name!(pages, String))> {
        let m = crate::page::meta::read_meta(&open(index));
        TableIterator::new(m.in_flight.into_iter().map(|c| (i64::from(c.owner.into_inner()), pages_text(&c.pages))).collect::<Vec<_>>())
    }

    /// The manifest's free pages, comma-separated (in-flight ones included: the free list as
    /// published).
    #[pg_extern]
    fn test_free_pages(index: pg_sys::Oid) -> String {
        let rel = open(index);
        pages_text(&crate::page::manifest::read_manifest(&rel, &crate::page::meta::read_meta(&rel)).free)
    }

    /// The inserter's merge attempt on the index, as `aminsertcleanup` runs it at the end of a
    /// statement that flushed (whether `merge_on_insert` is set or not), but on the index as it
    /// stands: a test that has just read its fixture measures the run it then plans. It is a
    /// function call, so an ERROR in it reaches the caller as an ERROR in a statement does (through
    /// `errfinish`, which resets the hold-off count the attempt raised), for a `DO` block with an
    /// `EXCEPTION` clause to catch.
    #[pg_extern]
    fn test_insert_merge(index: pg_sys::Oid) {
        crate::mutations::require_superuser("test_insert_merge");
        crate::mutations::mark("bitbm25-mutation:test_insert_merge");
        crate::insert_merge::attempt(&open(index));
    }

    /// I11: this backend's claim holds since the last call, one row per hold, while
    /// `bitbm25.test_claim_trace` was on: the claim's number in this backend, its kind (merge,
    /// manifest, private, or claim for any other), the hold's number, the pages it recorded
    /// (comma-separated), its free scans, the blocks it extended, the blocks extended outside any
    /// hold before it, and each of those extension calls' size. The trace is an interval of
    /// observation (the setting), not a standing record: raises if it filled up meanwhile.
    #[pg_extern]
    #[allow(clippy::type_complexity)]
    fn test_claim_holds() -> TableIterator<'static, (name!(claim, i64), name!(kind, String), name!(hold, i32), name!(recorded, String), name!(free_scans, i32), name!(hold_extended, i32), name!(pre_extended, i32), name!(extend_calls, String))> {
        crate::mutations::mark("bitbm25-mutation:test_claim_trace");
        let rows = crate::page::alloc::trace::drain().unwrap_or_else(|e| pgrx::error!("test_claim_holds: {e}"));
        TableIterator::new(
            rows.into_iter()
                .map(|h| (h.claim as i64, h.kind.to_string(), h.hold as i32, pages_text(&h.recorded), h.free_scans as i32, h.hold_extended as i32, h.pre_extended as i32, h.extend_calls.iter().map(u32::to_string).collect::<Vec<_>>().join(",")))
                .collect::<Vec<_>>(),
        )
    }

    /// A claim of `pages` pages under the current (sub)transaction, never linked to anything: its
    /// pages stay in flight under this transaction's record, as a writer's would that died before
    /// it published. The pages, comma-separated. With `bitbm25.trace_swaps` on it logs its
    /// `bitbm25 claim:` line (the owner's transaction id, the pages and the record's LSN, I15).
    #[pg_extern]
    fn test_claim_private(index: pg_sys::Oid, pages: i32) -> String {
        crate::mutations::require_superuser("test_claim_private");
        crate::mutations::mark("bitbm25-mutation:test_claim_private");
        let rel = open(index);
        let n = u32::try_from(pages).ok().filter(|&n| n > 0).unwrap_or_else(|| pgrx::error!("test_claim_private: {pages} pages"));
        let c = crate::page::alloc::trace::kind("private", || crate::page::alloc::claim_full(&rel, n));
        #[cfg(feature = "measure")]
        crate::measure::claim_private(&rel, c.claim.owner.into_inner(), &c.claim.pages, c.lsn);
        pages_text(&c.claim.pages)
    }

    /// M4: `len` deterministic bytes through `try_claim` (the generic points, no chain id taken:
    /// the writer's own, as every claim but the inserter merge's), `ChainWriter::with_pages` and a
    /// read-back, then released (its pages stay in flight under `RELEASED_OWNER` until a swap).
    /// Returns the claim's number in `test_claim_holds()`'s rows (kind `write_claimed`), its holds,
    /// its pages, the blocks it extended (outside holds and in them, I30), and whether the read-back
    /// matched. A cancel raises where the claim parks, as any other writer's does: its pages stay
    /// in flight under this transaction for `ReclaimInFlight`.
    #[pg_extern]
    fn test_write_claimed(index: pg_sys::Oid, len: i64) -> TableIterator<'static, (name!(claim, i64), name!(holds, i32), name!(total, i64), name!(extended, i64), name!(readback_ok, bool))> {
        use std::io::Write;

        use crate::page::alloc::{try_claim, Points, TakeId};
        use crate::page::chain::{read_chain, ChainWriter};
        use crate::page::stamp::Kind;
        crate::mutations::require_superuser("test_write_claimed");
        crate::mutations::mark("bitbm25-mutation:test_write_claimed");
        let rel = open(index);
        let len = u64::try_from(len).ok().filter(|&n| n > 0).unwrap_or_else(|| pgrx::error!("test_write_claimed: {len} bytes (1 or more)"));
        let n = crate::insert_merge::claim_pages(len);
        let byte = |i: u64| (i.wrapping_mul(0x9E37_79B9).rotate_left(7) >> 3) as u8;
        let id = crate::page::meta::new_chain_id(&rel);
        let interrupts = || {
            pgrx::check_for_interrupts();
            false
        };
        let c = crate::page::alloc::trace::kind("write_claimed", || try_claim(&rel, n, &interrupts, &|_| true, Points::Generic, &|_| {}, TakeId::No)).unwrap_or_else(|u| pgrx::error!("test_write_claimed: the claim ended early ({:?}, {} pages claimed)", u.why, u.claim.pages.len()));
        let number = crate::page::alloc::trace::claims() as i64;
        let mut w = ChainWriter::with_pages(&rel, Kind::Segment, id, c.claim.pages.pages().collect());
        let mut at = 0u64;
        let mut chunk = Vec::with_capacity(1 << 16);
        while at < len {
            chunk.clear();
            chunk.extend((at..len.min(at + (1 << 16))).map(byte));
            w.write_all(&chunk).expect("writing pages");
            at += chunk.len() as u64;
        }
        let (chain, _crc, _) = w.finish().expect("writing pages");
        let back = read_chain(&rel, &chain, Kind::Segment, crate::page::meta::read_meta(&rel).blocks);
        let ok = back.is_ok_and(|b| b.as_ref().len() as u64 == len && b.as_ref().iter().enumerate().all(|(i, &x)| x == byte(i as u64)));
        crate::page::alloc::release(&rel, std::slice::from_ref(&c.claim));
        TableIterator::once((number, c.stats.holds as i32, i64::from(n), i64::from(c.stats.extended()), ok))
    }

    /// RC-M1 (t/049 (j)): `HeldInterrupts::enter`, as the inserter's merge calls it, and what it
    /// found: whether the extension's wait events were registered by the time interrupts were held
    /// off, and the hold-off count at the registration's first attempt (0 where it is made before
    /// the hold, as it must be: registration is skipped under hold-off). Meant as a new
    /// connection's first statement, before any draft or flush registers them.
    #[pg_extern]
    fn test_held_interrupts_registration() -> TableIterator<'static, (name!(registered_before_hold, bool), name!(holdoff_at_registration, i32))> {
        let held = crate::insert_merge::HeldInterrupts::enter();
        let registered = crate::cache::events_registered();
        drop(held);
        TableIterator::once((registered, crate::cache::registration_holdoff()))
    }

    /// `entries` new blocks claimed under this transaction and published as retired chains of one
    /// page each, in one swap (a REPEATABLE READ snapshot opened before holds them): the manifest
    /// grows by about 33 bytes an entry, and the pages are neither free nor unaccounted. How the
    /// manifest gets past 64 pages (t/051 (s)) without the quadratic blocks of
    /// `test_fragment_free`. Returns the manifest's pages afterwards.
    #[pg_extern]
    fn test_pad_manifest(index: pg_sys::Oid, entries: i32) -> i32 {
        use crate::page::alloc::{extend, owner, record, Claim, Runs};
        use crate::page::manifest::{structure_lock, swap, Delta};
        crate::mutations::require_superuser("test_pad_manifest");
        crate::mutations::mark("bitbm25-mutation:test_pad_manifest");
        let rel = open(index);
        let n = u32::try_from(entries).ok().filter(|n| (1..=40_000).contains(n)).unwrap_or_else(|| pgrx::error!("test_pad_manifest: {entries} entries (1 to 40000)"));
        let me = owner();
        let lock = structure_lock(&rel, true).expect("waited for");
        let pages = crate::page::meta::update_meta(&rel, |m| {
            let pages = extend(&rel, m, n, n).0;
            record(m, &Claim { owner: me, pages: Runs::from_pages(pages.iter().copied()), unused: Runs::default() });
            pages
        });
        crate::page::manifest::PAD_RETIRED.set(pages.clone());
        swap(&rel, Delta::AddSegments { segs: Vec::new(), flushed: None, claims: vec![Claim { owner: me, pages: Runs::from_pages(pages.iter().copied()), unused: Runs::default() }] });
        drop(lock);
        crate::page::meta::read_meta(&rel).manifest.pages as i32
    }

    /// Leaves the free list as exactly `runs` one-page runs (C17): the pages free now (past the
    /// claims in flight) are claimed by this transaction first, then `2 × runs` new blocks are
    /// extended, every other one is freed as a dead writer's claim by a `ReclaimInFlight` swap, and
    /// the pages between stay unaccounted (as `block_access_tests::fragment` leaves them: neither
    /// free nor anyone's). The freed pages, comma-separated.
    #[pg_extern]
    fn test_fragment_free(index: pg_sys::Oid, runs: i32) -> String {
        use crate::page::manifest::{structure_lock, swap, Delta};
        crate::mutations::require_superuser("test_fragment_free");
        crate::mutations::mark("bitbm25-mutation:test_fragment_free");
        let rel = open(index);
        // one claim's runs must fit the metapage with the dead record beside them
        let n = u32::try_from(runs).ok().filter(|&n| (1..=800).contains(&n)).unwrap_or_else(|| pgrx::error!("test_fragment_free: {runs} runs (1 to 800)"));
        let free_now = {
            let meta = crate::page::meta::read_meta(&rel);
            crate::page::alloc::free_now(&rel, &meta, usize::MAX).len()
        };
        if free_now > 0 {
            crate::page::alloc::trace::kind("private", || crate::page::alloc::claim(&rel, free_now as u32));
        }
        let lock = structure_lock(&rel, true).expect("waited for");
        let dead = pg_sys::TransactionId::from(3u32);
        let freed = crate::page::meta::update_meta(&rel, |m| {
            let freed: Vec<u32> = crate::page::alloc::extend(&rel, m, 2 * n, 2 * n).0.into_iter().step_by(2).collect();
            m.in_flight.push(crate::page::alloc::Claim { owner: dead, pages: crate::page::alloc::Runs::from_pages(freed.iter().copied()), unused: Default::default() });
            freed
        });
        swap(&rel, Delta::ReclaimInFlight);
        drop(lock);
        freed.iter().map(u32::to_string).collect::<Vec<_>>().join(",")
    }

    /// Leaves the metapage `leave_bytes` bytes of room (at least 16, at most `leave_bytes + 7`; a
    /// manifest swap needs 8 bytes more than a run for its own claim, and 8 for each page run it
    /// takes, so a test that means a swap to succeed leaves it more) by
    /// recording one-page runs in flight under this transaction, as a writer that has not yet
    /// published would (`test_claim_private`'s claim, many times over): too little for any claim
    /// or for `release` (`RESERVE` is 512). The runs' pages are every other block of a fresh
    /// extension; the blocks between are freed at once as a dead writer's claim, so none is left
    /// unaccounted and VACUUM's `ReclaimInFlight` frees exactly the filler once this transaction
    /// ends. Returns the filler's pages, comma-separated (none when the metapage has less room
    /// than asked).
    #[pg_extern]
    fn test_fill_in_flight(index: pg_sys::Oid, leave_bytes: i32) -> String {
        use crate::page::alloc::{extend, owner, record, Claim, Runs};
        use crate::page::manifest::{structure_lock, swap, Delta};
        use crate::page::meta::{encoded_len, read_meta, update_meta};
        crate::mutations::require_superuser("test_fill_in_flight");
        crate::mutations::mark("bitbm25-mutation:test_fill_in_flight");
        let rel = open(index);
        // the dead record and the swap's own manifest claim (16 bytes) are in the metapage together
        let leave = usize::try_from(leave_bytes).ok().filter(|&n| n >= 16).unwrap_or_else(|| pgrx::error!("test_fill_in_flight: {leave_bytes} bytes (16 or more)"));
        let me = owner();
        let meta = read_meta(&rel);
        // 8 bytes a run, and 8 more for this transaction's first record
        let fixed = if meta.in_flight.iter().any(|c| c.owner == me) { 0 } else { 8 };
        let room = crate::page::CAPACITY - encoded_len(&meta);
        let Some(runs) = room.checked_sub(fixed + leave).map(|r| (r / 8) as u32).filter(|&k| k > 0) else { return String::new() };
        let lock = structure_lock(&rel, true).expect("waited for");
        let dead = pg_sys::TransactionId::from(3u32);
        let mine = crate::page::meta::update_meta(&rel, |m| {
            let pages = extend(&rel, m, 2 * runs, 2 * runs).0;
            let (mine, theirs): (Vec<u32>, Vec<u32>) = (pages.iter().copied().step_by(2).collect(), pages.iter().copied().skip(1).step_by(2).collect());
            m.in_flight.push(Claim { owner: dead, pages: Runs::from_pages(theirs), unused: Default::default() });
            mine
        });
        swap(&rel, Delta::ReclaimInFlight);
        update_meta(&rel, |m| record(m, &Claim { owner: me, pages: Runs::from_pages(mine.iter().copied()), unused: Default::default() }));
        drop(lock);
        mine.iter().map(u32::to_string).collect::<Vec<_>>().join(",")
    }

    /// VACUUM's `ReclaimInFlight` swap alone: frees the claims of writers that are no longer running
    /// (a VACUUM with rows to exclude claims pages for their exclusions first, which a metapage
    /// `test_fill_in_flight` has filled past `RESERVE` can't take). Returns how many pages are free
    /// afterwards, as `test_recycle` does.
    #[pg_extern]
    fn test_reclaim_in_flight(index: pg_sys::Oid) -> i64 {
        crate::mutations::require_superuser("test_reclaim_in_flight");
        crate::mutations::mark("bitbm25-mutation:test_reclaim_in_flight");
        let rel = open(index);
        let _lock = crate::page::manifest::structure_lock(&rel, true);
        crate::page::manifest::swap(&rel, crate::page::manifest::Delta::ReclaimInFlight);
        crate::page::manifest::read_manifest(&rel, &crate::page::meta::read_meta(&rel)).free.len() as i64
    }

    /// RC-I1: the metapage's next chain id, read under a share lock.
    #[pg_extern]
    fn test_next_chain_id(index: pg_sys::Oid) -> i64 {
        crate::page::meta::read_meta(&open(index)).next_chain_id as i64
    }

    /// RC-I18: drops this backend's segment and exclusion slots for the index (`view::forget`),
    /// so its next query or attempt maps every file afresh.
    #[pg_extern]
    fn test_forget_slots(index: pg_sys::Oid) {
        crate::view::forget(&open(index));
    }

    /// Removes this server's cache file for the index's segment of chain `chain_id`.
    #[pg_extern]
    fn test_remove_cache_file(index: pg_sys::Oid, chain_id: i64) {
        crate::mutations::require_superuser("test_remove_cache_file");
        let rel = open(index);
        let meta = crate::page::meta::read_meta(&rel);
        let m = crate::page::manifest::read_manifest(&rel, &meta);
        let e = m.segments.iter().find(|e| e.chain.chain_id == chain_id as u64).unwrap_or_else(|| pgrx::error!("no segment of chain {chain_id}"));
        let _ = std::fs::remove_file(crate::cache::segment_path(&rel, meta.incarnation, e));
    }

    /// The estimate of the inserter's merge of the segments of chains `inputs` (M12): the engine's
    /// `prepare` from verified mappings and the AM terms at the insert cap, nothing admitted,
    /// assembled, claimed or published.
    #[pg_extern]
    fn test_prepare_run(index: pg_sys::Oid, inputs: Vec<i64>) -> i64 {
        let rel = open(index);
        let ids: Vec<u64> = inputs.iter().map(|&i| i as u64).collect();
        crate::merge::prepare_estimate(&rel, &ids).min(i64::MAX as u64) as i64
    }

    /// Puts a file at the cache path of `index`'s segment of chain `chain_id`, as a competing
    /// builder would: its own bytes (`valid`), or the bytes of another of the index's segments
    /// (a header-valid file of the wrong segment).
    #[pg_extern]
    fn test_put_cache_file(index: pg_sys::Oid, chain_id: i64, valid: bool) {
        crate::mutations::require_superuser("test_put_cache_file");
        crate::mutations::mark("bitbm25-mutation:test_put_cache_file");
        let rel = open(index);
        let meta = crate::page::meta::read_meta(&rel);
        let m = crate::page::manifest::read_manifest(&rel, &meta);
        let e = m.segments.iter().find(|e| e.chain.chain_id == chain_id as u64).unwrap_or_else(|| panic!("no segment of chain {chain_id}"));
        let source = if valid { e } else { m.segments.iter().find(|o| o.chain.chain_id != e.chain.chain_id).expect("another segment") };
        let bytes = crate::page::chain::read_chain(&rel, &source.chain, crate::page::stamp::Kind::Segment, meta.blocks).expect("the chain reads");
        let path = crate::cache::segment_path(&rel, meta.incarnation, e);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let tmp = path.with_extension("put");
        std::fs::write(&tmp, bytes.as_ref()).unwrap();
        std::fs::rename(&tmp, &path).unwrap();
    }

    /// The index's manifest entries, oldest first: chain id, exclusion chain id, rows, excluded
    /// rows, bytes and pages (`first-last` runs).
    #[pg_extern]
    #[allow(clippy::type_complexity)]
    fn test_manifest(index: pg_sys::Oid) -> TableIterator<'static, (name!(chain_id, i64), name!(exclusion_id, Option<i64>), name!(rows, i64), name!(excluded, i64), name!(bytes, i64), name!(pages, String))> {
        let rel = open(index);
        let m = crate::page::manifest::read_manifest(&rel, &crate::page::meta::read_meta(&rel));
        TableIterator::new(m.segments.into_iter().map(|e| (e.chain.chain_id as i64, e.exclusion.map(|c| c.chain_id as i64), e.rows as i64, e.excluded as i64, e.chain.bytes as i64, runs_text(&e.pages))))
    }

    /// The index's retired chains: the segment's chain id (0 for another kind), the horizon past
    /// which they are recycled, and their pages.
    #[pg_extern]
    fn test_retired(index: pg_sys::Oid) -> TableIterator<'static, (name!(chain_id, i64), name!(horizon, i64), name!(pages, String))> {
        let rel = open(index);
        let meta = crate::page::meta::read_meta(&rel);
        let mut m = crate::page::manifest::read_manifest(&rel, &meta);
        crate::page::manifest::settle(&meta, &mut m);
        TableIterator::new(m.retired.into_iter().map(|r| (r.cache.map_or(0, |c| c.0 as i64), r.horizon as i64, runs_text(&r.pages))))
    }

    fn runs_text(r: &crate::page::alloc::Runs) -> String {
        r.text()
    }

    /// This backend's `SEGMENTS` slot for the chain: absent, unverified or verified, and its token.
    #[pg_extern]
    fn test_mapping_state(index: pg_sys::Oid, chain_id: i64) -> TableIterator<'static, (name!(state, String), name!(token, i64))> {
        let rel = open(index);
        let inc = crate::page::meta::read_meta(&rel).incarnation;
        let (state, token) = match crate::view::slot_state(&rel, inc, chain_id as u64) {
            None => ("absent", 0),
            Some((false, t)) => ("unverified", t as i64),
            Some((true, t)) => ("verified", t as i64),
        };
        TableIterator::once((state.to_string(), token))
    }

    /// Publishes `n` new number paths on the index's first jsonb column, each a field and three
    /// columns, as rows with new keys would: `p<k>`, numbered after the highest `p<k>` the column
    /// has (`p0`, `p1`, ... on a column with none), so none is one it holds (Codex N9). Refuses
    /// when the descriptor then lacks any of them (past `row::MAX_JSON_PATHS`).
    #[pg_extern]
    fn test_widen_paths(index: pg_sys::Oid, n: i32) {
        crate::mutations::require_superuser("test_widen_paths");
        crate::mutations::mark("bitbm25-mutation:test_widen_paths");
        let rel = open(index);
        let desc = crate::descriptor::read_descriptor(&rel, &crate::page::meta::read_meta(&rel));
        let column = *desc.base.json_columns.first().expect("a jsonb column");
        let numbered = |p: &crate::descriptor::PathDesc| match p.path.as_slice() {
            [k] if p.column == column => k.strip_prefix('p')?.parse::<usize>().ok(),
            _ => None,
        };
        let first = desc.paths.iter().filter_map(numbered).max().map_or(0, |k| k + 1);
        let new: Vec<crate::descriptor::PathDesc> = (first..first + n as usize).map(|i| crate::descriptor::PathDesc { column, path: vec![format!("p{i}")], kind: crate::descriptor::JsonKind::Number }).collect();
        let published = crate::descriptor::extend(&rel, &new);
        let missing = new.iter().filter(|p| !published.paths.iter().any(|q| q.column == p.column && q.path == p.path)).count();
        if missing > 0 {
            pgrx::error!("test_widen_paths: {missing} of the {n} paths asked for are not in the descriptor, which holds {} paths (at most {})", published.paths.len(), crate::row::MAX_JSON_PATHS);
        }
    }

    /// Writes a copy of the cache file of `index`'s segment of chain `chain_id` beside it with one
    /// payload byte changed at `offset` (its header intact), or with the row whose stored id is
    /// `id_of_row` storing `new_id` instead, and renames it over the original: an atomic
    /// replacement that never touches a live mapping (C13).
    #[pg_extern]
    fn test_replace_cache_file(index: pg_sys::Oid, chain_id: i64, offset: i64, id_of_row: Option<i64>, new_id: Option<i64>) {
        crate::mutations::require_superuser("test_replace_cache_file");
        crate::mutations::mark("bitbm25-mutation:test_replace_cache_file");
        let rel = open(index);
        let meta = crate::page::meta::read_meta(&rel);
        let m = crate::page::manifest::read_manifest(&rel, &meta);
        let e = m.segments.iter().find(|e| e.chain.chain_id == chain_id as u64).unwrap_or_else(|| panic!("no segment of chain {chain_id}"));
        let path = crate::cache::segment_path(&rel, meta.incarnation, e);
        let mut bytes = std::fs::read(&path).expect("the cache file reads");
        match (id_of_row, new_id) {
            (Some(row), Some(new)) => {
                let seg = ::bitbm25::Segment::open(&path).expect("the cache file opens");
                let (at, width) = ::bitbm25::oracle::stored_id_at(&seg, row as u64).unwrap_or_else(|| panic!("no row stores id {row}"));
                drop(seg);
                let new = (new as u64).to_le_bytes();
                bytes[at as usize..at as usize + width].copy_from_slice(&new[..width]);
            }
            _ => bytes[offset as usize] ^= 0x5a,
        }
        let tmp = path.with_extension("replace");
        std::fs::write(&tmp, &bytes).unwrap();
        std::fs::rename(&tmp, &path).unwrap();
    }

    /// Raises an engine error of `kind` (`out_of_memory`, `storage_full`) without a payload, as
    /// the engine's allocation and disk failures come.
    #[pg_extern]
    fn test_raise_engine(kind: &str) {
        let k = match kind {
            "out_of_memory" => std::io::ErrorKind::OutOfMemory,
            "storage_full" => std::io::ErrorKind::StorageFull,
            _ => panic!("kind {kind}"),
        };
        crate::diag::raise_engine(std::io::Error::new(k, format!("an engine {kind}")), crate::diag::EngineAt::Other)
    }

    /// Asks for the merge lock while holding the structure lock (lock order's negative case:
    /// refused before anything waits).
    #[pg_extern]
    fn test_merge_lock_order(index: pg_sys::Oid) {
        let rel = open(index);
        let _s = crate::page::manifest::structure_lock(&rel, true).expect("waited for");
        let _m = crate::merge::merge_lock(&rel, true);
    }

    /// Publishes a segment, then replaces it, and returns the first page of the retired one.
    #[pg_extern]
    fn test_retire_chain(index: pg_sys::Oid) -> i64 {
        let rel = open(index);
        let _lock = crate::page::manifest::structure_lock(&rel, true);
        let old = publish(&rel, &[7; 20_000], *::bitbm25::SEGMENT_FORMATS.end(), None);
        publish(&rel, &[7; 100], *::bitbm25::SEGMENT_FORMATS.end(), Some(old.chain.chain_id));
        old.chain.first as i64
    }

    /// Replaces the index's first segment with a chain of `bytes`, recorded with their CRC (bytes
    /// whose pages are sound, whatever they hold).
    #[pg_extern]
    fn test_replace_segment(index: pg_sys::Oid, bytes: &[u8]) {
        let rel = open(index);
        let _lock = crate::page::manifest::structure_lock(&rel, true);
        let first = crate::page::manifest::read_manifest(&rel, &crate::page::meta::read_meta(&rel)).segments[0].chain.chain_id;
        publish(&rel, bytes, *::bitbm25::SEGMENT_FORMATS.end(), Some(first));
    }

    /// Replaces the index's first segment with one recorded as of segment format `format` (an
    /// index left from another version of the extension); its bytes are not a segment.
    #[pg_extern]
    fn test_replace_segment_format(index: pg_sys::Oid, format: i32) {
        let rel = open(index);
        let _lock = crate::page::manifest::structure_lock(&rel, true);
        let first = crate::page::manifest::read_manifest(&rel, &crate::page::meta::read_meta(&rel)).segments[0].chain.chain_id;
        publish(&rel, &[7; 100], format as u32, Some(first));
    }

    /// Gives the index's first segment an exclusion (of no rows) written as of exclusion format
    /// `format` (an index left from another version of the extension), its checksums sound.
    #[pg_extern]
    fn test_replace_exclusion_format(index: pg_sys::Oid, format: i32) {
        let rel = open(index);
        let _lock = crate::page::manifest::structure_lock(&rel, true);
        let meta = crate::page::meta::read_meta(&rel);
        let e = crate::page::manifest::read_manifest(&rel, &meta).segments[0].clone();
        let ex = crate::cache::ensure(&rel, meta.incarnation, meta.blocks, &e, crate::cache::Build::WaitForBuilder).unwrap_or_else(|e| crate::page::chain::stamp_mismatch_error(*e)).exclude(None, |_| false).unwrap();
        let mut b = Vec::new();
        ex.write_to(&mut b).unwrap();
        // the engine's layout (src/exclusion.rs): b"BBEX", the format, ..., a CRC32 of the rest
        b[4..8].copy_from_slice(&(format as u32).to_le_bytes());
        let body = b.len() - 4;
        let crc = crc32fast::hash(&b[..body]);
        b[body..].copy_from_slice(&crc.to_le_bytes());
        let (chain, crc, claim) = crate::page::chain::write_exact(&rel, crate::page::stamp::Kind::Exclusion, &b, || ());
        let update = crate::page::manifest::ExclusionUpdate { segment: e.chain.chain_id, replaces: e.exclusion.map(|c| c.chain_id), chain, excluded: ex.excluded(), crc };
        let swapped = crate::page::manifest::swap(&rel, crate::page::manifest::Delta::ReplaceExclusions { exclusions: vec![update], claims: vec![claim] });
        assert!(!swapped.refused, "the exclusion read under the structure lock is current");
    }

    /// Recycles what can be, and returns how many pages are free.
    #[pg_extern]
    fn test_recycle(index: pg_sys::Oid) -> i64 {
        let rel = open(index);
        let _lock = crate::page::manifest::structure_lock(&rel, true);
        crate::page::manifest::swap(&rel, crate::page::manifest::Delta::Recycle);
        crate::page::manifest::read_manifest(&rel, &crate::page::meta::read_meta(&rel)).free.len() as i64
    }

    #[pg_extern]
    fn test_is_free(index: pg_sys::Oid, block: i64) -> bool {
        let rel = open(index);
        crate::page::manifest::read_manifest(&rel, &crate::page::meta::read_meta(&rel)).free.contains(block as u32)
    }

    /// Publishes the index's current descriptor again (a second publication, before inserts
    /// discover jsonb paths).
    #[pg_extern]
    fn test_republish(index: pg_sys::Oid) {
        let rel = open(index);
        let d = crate::descriptor::read_descriptor(&rel, &crate::page::meta::read_meta(&rel));
        let guard = crate::page::manifest::structure_lock(&rel, true).expect("waited for");
        crate::descriptor::publish(&rel, &guard, &d);
    }

    /// The descriptor's jsonb paths, then each pending row's keyword value at each path, in
    /// the descriptor's numbering: `paths: a,b; 1: a=x; 2: b=y`.
    #[pg_extern]
    fn test_pending_json(index: pg_sys::Oid) -> String {
        let rel = open(index);
        let (meta, capture) = crate::pending::Capture::read(&rel);
        let desc = crate::descriptor::read_descriptor(&rel, &meta);
        let mut out = format!("paths: {}", desc.paths.iter().map(|p| p.path.join(".")).collect::<Vec<_>>().join(","));
        for row in crate::pending::read_pending_under(&rel, &meta.pending, &desc, capture).unwrap_or_else(|e| crate::page::chain::stamp_mismatch_error(*e)) {
            let id = row.tid;
            let vals: Vec<String> = (0..desc.paths.len())
                .filter_map(|i| {
                    let c = desc.path_column(i, &::bitbm25::ColumnKind::Keyword)? as usize;
                    match &row.values()[c] {
                        ::bitbm25::Value::Keyword(k) => Some(format!("{}={}", desc.paths[i].path.join("."), String::from_utf8_lossy(k))),
                        _ => None,
                    }
                })
                .collect();
            out += &format!("; {}: {}", id & 0xFFFF, vals.join(","));
        }
        out
    }

    /// Plans `sql` (EXPLAIN) and returns the tree its bitbm25 scan was planned from.
    fn planned_tree(sql: &str) -> crate::scan::pred::Tree {
        crate::scan::plan::LAST_TREE.with(|t| *t.borrow_mut() = None);
        Spi::run(&format!("EXPLAIN (COSTS OFF) {sql}")).unwrap();
        crate::scan::plan::LAST_TREE.with(|t| t.borrow().clone()).expect("no bitbm25 tree was planned")
    }

    /// Plans `sql` and returns how many planner NOTICEs it emitted.
    #[pg_extern]
    fn test_planner_notices(sql: &str) -> i64 {
        let before = crate::scan::plan::NOTICES.load(std::sync::atomic::Ordering::Relaxed);
        Spi::run(&format!("EXPLAIN (COSTS OFF) {sql}")).unwrap();
        (crate::scan::plan::NOTICES.load(std::sync::atomic::Ordering::Relaxed) - before) as i64
    }

    #[pg_extern]
    fn test_tree(sql: &str) -> String {
        planned_tree(sql).display()
    }

    /// Plans `sql` (EXPLAIN) and returns the engine aggregates of its aggregate scan (Debug text;
    /// empty without one).
    #[pg_extern]
    fn test_aggs(sql: &str) -> String {
        crate::scan::agg::LAST_AGGS.with(|l| l.borrow_mut().clear());
        Spi::run(&format!("EXPLAIN (COSTS OFF) {sql}")).unwrap();
        crate::scan::agg::LAST_AGGS.with(|l| l.borrow().clone())
    }

    /// The candidate tree (no impure column, no unknown leaf) and whether it narrows.
    #[pg_extern]
    fn test_candidate(sql: &str) -> String {
        let t = planned_tree(sql);
        let c = t.pred.candidate(&Default::default(), &Default::default());
        let shown = crate::scan::pred::Tree { pred: c.clone(), ..t.clone() }.display();
        format!("{shown} {}", if c.narrows() { "narrows" } else { "admits every row" })
    }

    /// The candidate tree with every typed jsonb column impure.
    #[pg_extern]
    fn test_candidate_impure(sql: &str) -> String {
        let t = planned_tree(sql);
        let all: std::collections::BTreeSet<u16> = (0..u16::MAX).collect();
        let c = t.pred.candidate(&all, &Default::default());
        crate::scan::pred::Tree { pred: c, ..t }.display()
    }

    #[pg_extern]
    fn test_implied(sql: &str) -> String {
        format!("{:?}", planned_tree(sql).implied)
    }

    /// Whether the tree survives its byte form (as a bytea Const it goes through copyObject).
    #[pg_extern]
    fn test_tree_round_trip(sql: &str) -> bool {
        let t = planned_tree(sql);
        crate::scan::pred::Tree::decode(&t.encode()) == t
    }

    /// The first block of the index's schema descriptor chain.
    #[pg_extern]
    fn test_schema_first(index: pg_sys::Oid) -> i64 {
        crate::page::meta::read_meta(&open(index)).schema.first as i64
    }

    /// Rewrites the metapage's layout version as 1 (a metapage of the old layout).
    #[pg_extern]
    fn test_write_layout1_meta(index: pg_sys::Oid) {
        let rel = open(index);
        let b = crate::page::Buf::read(rel.as_ptr(), 0, crate::page::Lock::Exclusive);
        unsafe {
            crate::page::critical(|| {
                // the layout version follows the magic number
                b.page().add(crate::page::DATA_START + 4).cast::<u32>().write_unaligned(1u32.to_le());
                pg_sys::MarkBufferDirty(b.buf);
                pg_sys::log_newpage_buffer(b.buf, true);
            })
        }
    }

    /// Lets the next CREATE INDEX build any shape (tests of the descriptor on empty tables, and of
    /// what refuses an index of a shape that exists anyway).
    #[pg_extern]
    fn test_allow_any_shape(on: bool) {
        crate::am::ALLOW_ANY_SHAPE.store(on, std::sync::atomic::Ordering::Relaxed);
    }

    /// Flips a byte of block `block`'s stamp (its chain id), WAL-logged: the page now reads as
    /// another chain's.
    #[pg_extern]
    fn test_corrupt_stamp(index: pg_sys::Oid, block: i64) {
        let rel = open(index);
        let b = crate::page::Buf::read(rel.as_ptr(), block as u32, crate::page::Lock::Exclusive);
        unsafe {
            crate::page::critical(|| {
                let mut s = crate::page::stamp::get(b.page()).expect("a stamped page");
                s.chain_id ^= 0xFF;
                crate::page::stamp::put(b.page(), s);
                pg_sys::MarkBufferDirty(b.buf);
                pg_sys::log_newpage_buffer(b.buf, true);
            })
        }
    }

    /// Flips a byte of block `block`'s data, WAL-logged (to test `verify`).
    #[pg_extern]
    fn test_corrupt(index: pg_sys::Oid, block: i64) {
        let rel = open(index);
        let b = crate::page::Buf::read(rel.as_ptr(), block as u32, crate::page::Lock::Exclusive);
        unsafe {
            crate::page::critical(|| {
                *b.page().add(crate::page::DATA_START + 100) ^= 0xFF;
                pg_sys::MarkBufferDirty(b.buf);
                pg_sys::log_newpage_buffer(b.buf, true);
            })
        }
    }

    /// The ids of the top `k` rows for TIN query text, through the index's view (as a scan reads it).
    #[pg_extern]
    fn test_search(index: pg_sys::Oid, query: &str, k: i32) -> String {
        let rel = unsafe { pgrx::PgRelation::with_lock(index, pg_sys::AccessShareLock as pg_sys::LOCKMODE) };
        let v = crate::view::open_view(&rel);
        let q = ::bitbm25::Query::parse_tin(&crate::options::field_options(&rel, 0).analyzer, query).unwrap_or_else(|e| crate::diag::raise_engine(e, crate::diag::EngineAt::Query { text: query, cursor: 0, relation: None, column: None }));
        let s = ::bitbm25::Search::new(v.all_parts(), q).unwrap_or_else(|e| crate::diag::raise_engine(e, crate::diag::EngineAt::Query { text: query, cursor: 0, relation: None, column: None }));
        let hits = s.top_k(k as usize).unwrap_or_else(|e| crate::diag::raise_engine(e, crate::diag::EngineAt::Other));
        hits.iter().map(|h| h.0.to_string()).collect::<Vec<_>>().join(",")
    }

    /// This backend's cache files mapped and built so far (`cache::files`), as "mapped built".
    #[pg_extern]
    fn test_cache_files() -> String {
        let (mapped, built) = crate::cache::files();
        format!("{mapped} {built}")
    }

    /// Sweeps the index's cache now.
    #[pg_extern]
    fn test_sweep(index: pg_sys::Oid) {
        let rel = unsafe { pgrx::PgRelation::with_lock(index, pg_sys::AccessShareLock as pg_sys::LOCKMODE) };
        let meta = crate::page::meta::read_meta(&rel);
        let m = crate::page::manifest::read_manifest(&rel, &meta);
        crate::cache::sweep(&rel, meta.incarnation, &m.segments, true);
    }

    /// The index's cache directory now (its incarnation's), relative to the data directory.
    #[pg_extern]
    fn test_cache_dir(index: pg_sys::Oid) -> String {
        let rel = unsafe { pgrx::PgRelation::with_lock(index, pg_sys::AccessShareLock as pg_sys::LOCKMODE) };
        crate::cache::index_dir(&rel, crate::page::meta::read_meta(&rel).incarnation).display().to_string()
    }

    /// Registers custom wait events (`WaitEventExtensionNew`) until Postgres has no room for
    /// another; the number registered. Each attempt runs in its own subtransaction, so the last,
    /// refused one (`too many custom wait events`) aborts only itself.
    #[pg_extern]
    fn test_fill_wait_events() -> i32 {
        let mut n = 0;
        loop {
            let name = std::ffi::CString::new(format!("Bitbm25TestFill{n}")).unwrap();
            // SAFETY: a NUL-terminated name shorter than NAMEDATALEN.
            match crate::diag::catching(|| unsafe { pg_sys::WaitEventExtensionNew(name.as_ptr()) }) {
                Ok(_) => n += 1,
                Err(_) => return n,
            }
        }
    }

    /// Heap rows the counts in this session fetched since the last call.
    #[pg_extern]
    fn test_heap_fetches() -> i64 {
        crate::scan::count::HEAP_FETCHES.swap(0, std::sync::atomic::Ordering::Relaxed) as i64
    }

    /// Runs the injection point `bitbm25-test-pause`, for the isolation smoke test.
    #[pg_extern]
    fn test_pause() {
        crate::inject::injection_point(c"bitbm25-test-pause");
    }

    // ---- write path (Task 2): pending records and checked block access ----

    /// Each pending record's kind: 'raw' or 'analyzed', '+overflow' when its body is a chain.
    #[pg_extern]
    fn test_pending_kinds(index: pg_sys::Oid) -> Vec<String> {
        let kind = |h: &crate::pending::HeadInfo| {
            let k = if h.kind == crate::pending::RecordKind::Analyzed { "analyzed" } else { "raw" };
            if h.overflow { format!("{k}+overflow") } else { k.to_string() }
        };
        crate::pending::heads(&open(index)).iter().map(kind).collect()
    }

    /// Each pending record's body, CRCs and chains checked, not decoded.
    #[pg_extern]
    fn test_pending_bodies(index: pg_sys::Oid) -> Vec<Vec<u8>> {
        crate::pending::bodies(&open(index))
    }

    /// Rewrites inline pending record `n` (0-based) with `body`, its CRC recomputed.
    #[pg_extern]
    fn test_rewrite_pending_body(index: pg_sys::Oid, n: i32, body: &[u8]) {
        crate::mutations::require_superuser("test_rewrite_pending_body");
        crate::mutations::mark("bitbm25-mutation:test_rewrite_pending_body");
        crate::pending::rewrite_body(&open(index), n as usize, body);
    }

    /// Links a record with these raw head fields: an overflow chain of `chain_bytes` declaring
    /// `chain_pages` pages when `len_field` has bit 31, else `chain_bytes` inline.
    #[pg_extern]
    fn test_append_head(index: pg_sys::Oid, len_field: i64, paths_field: i64, chain_bytes: &[u8], chain_pages: i32) {
        crate::mutations::require_superuser("test_append_head");
        crate::mutations::mark("bitbm25-mutation:test_append_head");
        crate::pending::append_head(&open(index), len_field as u32, paths_field as u32, chain_bytes, chain_pages as u32);
    }

    /// Overwrites the metapage's count of pending rows, and of their text bytes if given.
    #[pg_extern]
    fn test_set_pending_rows(index: pg_sys::Oid, rows: i64, bytes: default!(Option<i64>, "NULL")) {
        crate::mutations::require_superuser("test_set_pending_rows");
        crate::mutations::mark("bitbm25-mutation:test_set_pending_rows");
        let rel = open(index);
        crate::page::meta::update_meta(&rel, |m| {
            m.pending.rows = rows as u64;
            if let Some(b) = bytes {
                m.pending.bytes = b as u64;
            }
        });
        crate::view::forget(&rel);
    }

    /// Engine field `field`'s statistics over the index's view: its rows and their summed lengths.
    #[pg_extern]
    fn test_field_stats(index: pg_sys::Oid, field: i32) -> TableIterator<'static, (name!(rows, i64), name!(sum_dl, i64))> {
        let rel = open(index);
        let view = crate::view::open_view(&rel);
        let schema = crate::descriptor::engine_schema_of(&view.desc);
        let field = field as u16;
        let leaf = ::bitbm25::Pred::Leaf { field, query: ::bitbm25::Query::Term("x".into()), weight: ::bitbm25::Weighting::Bm25 };
        let st = ::bitbm25::Search::in_schema(schema, view.all_parts(), leaf).and_then(|s| s.stats()).unwrap_or_else(|e| crate::diag::raise_engine(e, crate::diag::EngineAt::Other));
        let f = st.fields.get(&field).cloned().unwrap_or_default();
        TableIterator::once((f.rows as i64, f.total_len as i64))
    }

    /// Reads the chain this reference names through `read_chain` (its kind the first page's stamp
    /// says, when that is a block of the file; else Segment): 'ok', or the `ReadError`; the
    /// largest buffer it held; the file's blocks before and after.
    #[pg_extern]
    fn test_read_chain(
        index: pg_sys::Oid,
        first: i64,
        chain_id: i64,
        bytes: i64,
        pages: i32,
    ) -> TableIterator<'static, (name!(result, String), name!(peak_bytes, i64), name!(blocks_before, i64), name!(blocks_after, i64))> {
        use crate::page::stamp::Kind;
        let rel = open(index);
        let nblocks = || unsafe { pg_sys::RelationGetNumberOfBlocksInFork(rel.as_ptr(), pg_sys::ForkNumber::MAIN_FORKNUM) } as i64;
        let before = nblocks();
        let r = crate::page::chain::ChainRef { first: first as u32, chain_id: chain_id as u64, bytes: bytes as u64, pages: pages as u32 };
        let kinds = [Kind::Segment, Kind::Exclusion, Kind::Manifest, Kind::Schema, Kind::Overflow, Kind::Pending];
        let found = (r.first > 0 && i64::from(r.first) < before).then(|| crate::page::stamp::read_stamp(&rel, r.first)).flatten();
        let kind = found.and_then(|s| kinds.into_iter().find(|k| *k as u8 == s.kind)).unwrap_or(Kind::Segment);
        crate::page::chain::READ_PEAK.store(0, Relaxed);
        let result = match crate::page::chain::read_chain(&rel, &r, kind, crate::page::meta::read_meta(&rel).blocks) {
            Ok(b) => format!("ok {}", b.as_ref().len()),
            Err(e) => format!("{e:?}"),
        };
        let peak = crate::page::chain::READ_PEAK.load(Relaxed) as i64;
        TableIterator::once((result, peak, before, nblocks()))
    }

    /// Rewrites the `next` of chain `chain_id`'s page of ordinal `ordinal` (Generic WAL); the
    /// `next` it had.
    #[pg_extern]
    fn test_corrupt_chain_link(index: pg_sys::Oid, chain_id: i64, ordinal: i32, next: i64) -> i64 {
        crate::mutations::require_superuser("test_corrupt_chain_link");
        crate::mutations::mark("bitbm25-mutation:test_corrupt_chain_link");
        let rel = open(index);
        let nblocks = unsafe { pg_sys::RelationGetNumberOfBlocksInFork(rel.as_ptr(), pg_sys::ForkNumber::MAIN_FORKNUM) };
        let found: Vec<u32> = (1..nblocks).filter(|&b| crate::page::stamp::read_stamp(&rel, b).is_some_and(|s| s.chain_id == chain_id as u64 && s.ordinal == ordinal as u32 && s.kind != crate::page::stamp::Kind::Pending as u8)).collect();
        let [block] = found[..] else { panic!("chain {chain_id} page {ordinal}: found at {found:?}") };
        let b = crate::page::Buf::read(rel.as_ptr(), block, crate::page::Lock::Exclusive);
        // SAFETY: an exclusively locked stamped page, changed through Generic WAL's copy.
        let was = unsafe {
            let state = pg_sys::GenericXLogStart(rel.as_ptr());
            let page = pg_sys::GenericXLogRegisterBuffer(state, b.buf, 0).cast::<u8>();
            let mut s = crate::page::stamp::get(page).expect("a stamped page");
            let was = s.next;
            s.next = next as u32;
            crate::page::stamp::put(page, s);
            pg_sys::GenericXLogFinish(state);
            was
        };
        drop(b);
        crate::view::forget(&rel);
        i64::from(was)
    }

    /// Overwrites one metapage endpoint: 'pending_head', 'pending_tail' (their blocks),
    /// 'pending_tail_offset', or 'manifest_first' (Generic WAL).
    #[pg_extern]
    fn test_set_meta_endpoint(index: pg_sys::Oid, which: &str, block: i64) {
        crate::mutations::require_superuser("test_set_meta_endpoint");
        crate::mutations::mark("bitbm25-mutation:test_set_meta_endpoint");
        let rel = open(index);
        crate::page::meta::update_meta(&rel, |m| match which {
            "pending_head" => m.pending.head.block = block as u32,
            "pending_tail" => m.pending.tail.block = block as u32,
            "pending_tail_offset" => m.pending.tail.offset = block as u16,
            "manifest_first" => m.manifest.first = block as u32,
            _ => panic!("no endpoint {which}"),
        });
        crate::view::forget(&rel);
    }

    /// The bytes this backend's row analysis keeps: its scratch and its row analyzers (M4).
    #[pg_extern]
    fn test_row_analyzer_bytes() -> i64 {
        crate::descriptor::row_analyzer_bytes().1 as i64
    }

    /// SHA-256 (hex) of manifest segment `n`'s chain bytes.
    #[pg_extern]
    fn test_segment_sha(index: pg_sys::Oid, n: i32) -> String {
        let rel = open(index);
        let meta = crate::page::meta::read_meta(&rel);
        let m = crate::page::manifest::read_manifest(&rel, &meta);
        let e = &m.segments[n as usize];
        let bytes = crate::page::chain::read_chain(&rel, &e.chain, crate::page::stamp::Kind::Segment, meta.blocks).unwrap_or_else(|e| crate::page::chain::stamp_mismatch_error(e));
        let hex: String = bytes.as_ref().iter().map(|b| format!("{b:02x}")).collect();
        Spi::get_one::<String>(&format!("SELECT encode(sha256('\\x{hex}'::bytea), 'hex')")).unwrap().unwrap()
    }

    /// Text of about `bytes` bytes: words of 3 to 11 letters from a xorshift sequence of `seed`.
    #[pg_extern]
    fn test_entropy_text(seed: i32, bytes: i32) -> String {
        super::entropy_text(seed as u64, bytes as usize)
    }

    /// The top `k` hits of `query` on the index's first field, through `Search::in_schema` over
    /// its view, as "id:score bits,...".
    #[pg_extern]
    fn test_search_bits(index: pg_sys::Oid, query: &str, k: i32) -> String {
        let rel = unsafe { pgrx::PgRelation::with_lock(index, pg_sys::AccessShareLock as pg_sys::LOCKMODE) };
        let view = crate::view::open_view(&rel);
        let at = || crate::diag::EngineAt::Query { text: query, cursor: 0, relation: None, column: None };
        let q = ::bitbm25::Query::parse_tin(&crate::options::field_options(&rel, 0).analyzer, query).unwrap_or_else(|e| crate::diag::raise_engine(e, at()));
        let leaf = ::bitbm25::Pred::Leaf { field: 0, query: q, weight: ::bitbm25::Weighting::Bm25 };
        let s = ::bitbm25::Search::in_schema(crate::descriptor::engine_schema_of(&view.desc), view.all_parts(), leaf).unwrap_or_else(|e| crate::diag::raise_engine(e, at()));
        let hits = s.top_k(k as usize).unwrap_or_else(|e| crate::diag::raise_engine(e, crate::diag::EngineAt::Other));
        hits.iter().map(|h| format!("{}:{:08x}", h.0, h.1.to_bits())).collect::<Vec<_>>().join(",")
    }

    /// The exactness reference (write-path Task 3): `query`'s top 1,000 hits on the index's first
    /// field over one view, and over that view's own segments with its pending rows read again and
    /// built from scratch as one segment, under the descriptor and metapage the view captured.
    /// 'ok ' and the view's answer ("id:score bits,...", as `test_search_bits`) when they agree;
    /// else the first difference. One view, no retry. With `bitbm25.test_reference_leave_one_out`
    /// the reference leaves the list's first row out (its positive control).
    #[pg_extern]
    fn test_reference_check(index: pg_sys::Oid, query: &str) -> String {
        let rel = unsafe { pgrx::PgRelation::with_lock(index, pg_sys::AccessShareLock as pg_sys::LOCKMODE) };
        let view = crate::view::open_view(&rel);
        let answer = |parts: Vec<::bitbm25::Part>| -> Vec<(u64, u32)> {
            let at = || crate::diag::EngineAt::Query { text: query, cursor: 0, relation: None, column: None };
            let q = ::bitbm25::Query::parse_tin(&crate::options::field_options(&rel, 0).analyzer, query).unwrap_or_else(|e| crate::diag::raise_engine(e, at()));
            let leaf = ::bitbm25::Pred::Leaf { field: 0, query: q, weight: ::bitbm25::Weighting::Bm25 };
            let s = ::bitbm25::Search::in_schema(crate::descriptor::engine_schema_of(&view.desc), parts, leaf).unwrap_or_else(|e| crate::diag::raise_engine(e, at()));
            s.top_k(1000).unwrap_or_else(|e| crate::diag::raise_engine(e, crate::diag::EngineAt::Other)).iter().map(|h| (h.0, h.1.to_bits())).collect()
        };
        let got = answer(view.all_parts());
        let (head, tail) = view.pending_at;
        let mut rows = crate::pending::read_pending_under(&rel, &crate::page::meta::PendingRef { head, tail, rows: 0, bytes: 0 }, &view.desc, view.capture).unwrap_or_else(|e| crate::page::chain::stamp_mismatch_error(*e));
        if crate::mutations::TEST_REFERENCE_LEAVE_ONE_OUT.get() && !rows.is_empty() {
            crate::mutations::mark("bitbm25-mutation:test_reference_leave_one_out");
            rows.remove(0);
        }
        let mut parts = view.parts.clone();
        if !rows.is_empty() {
            let mut b = view.desc.builder();
            for r in &rows {
                crate::pending::add_pending(&rel, &view.desc, &mut b, r);
            }
            parts.push(::bitbm25::Part::new(b.finish().unwrap_or_else(|e| crate::diag::raise_engine(e, crate::diag::EngineAt::Other)), None));
        }
        let want = answer(parts);
        if got == want {
            return format!("ok {}", got.iter().map(|(id, bits)| format!("{id}:{bits:08x}")).collect::<Vec<_>>().join(","));
        }
        let i = got.iter().zip(&want).position(|(a, b)| a != b).unwrap_or(got.len().min(want.len()));
        format!("hit {i} differs: the view gives {:?}, the reference {:?} (of {} and {} hits)", got.get(i), want.get(i), got.len(), want.len())
    }

    /// Renumbers a used, empty pending list (its head its tail, on a page): both endpoints'
    /// ordinal and the tail page's stamp become `ordinal`, in one Generic WAL record, so the
    /// ordinals' wrap past 2^32 - 1 comes within a few appends.
    #[pg_extern]
    fn test_set_pending_ordinal(index: pg_sys::Oid, ordinal: i64) {
        crate::mutations::require_superuser("test_set_pending_ordinal");
        crate::mutations::mark("bitbm25-mutation:test_set_pending_ordinal");
        let rel = open(index);
        let ordinal = u32::try_from(ordinal).unwrap_or_else(|_| panic!("an ordinal is below 2^32: {ordinal}"));
        let _lock = crate::page::manifest::structure_lock(&rel, true).expect("waited for");
        let meta_buf = crate::page::Buf::read(rel.as_ptr(), 0, crate::page::Lock::Exclusive);
        // SAFETY: the metapage and the list's tail, locked exclusively in that order (an
        // appender's), changed through Generic WAL's copies.
        unsafe {
            let mut m = crate::page::meta::get(meta_buf.page());
            let p = m.pending;
            assert!(p.head == p.tail && p.tail.block != 0, "a used, empty list: {p:?}");
            let tail = crate::page::Buf::read(rel.as_ptr(), p.tail.block, crate::page::Lock::Exclusive);
            (m.pending.head.ordinal, m.pending.tail.ordinal) = (ordinal, ordinal);
            let bytes = crate::page::meta::bytes_of(&m);
            let state = pg_sys::GenericXLogStart(rel.as_ptr());
            crate::page::meta::put(pg_sys::GenericXLogRegisterBuffer(state, meta_buf.buf, 0).cast(), &bytes);
            let page = pg_sys::GenericXLogRegisterBuffer(state, tail.buf, 0).cast::<u8>();
            let mut stamp = crate::page::stamp::get(page).expect("the tail page's stamp");
            stamp.ordinal = ordinal;
            crate::page::stamp::put(page, stamp);
            pg_sys::GenericXLogFinish(state);
        }
        crate::view::forget(&rel);
    }

    /// Adds `n` to the index's metapage generation (Generic WAL): as if `n` swaps had happened
    /// while this backend was idle (R16's window).
    #[pg_extern]
    fn test_advance_generation(index: pg_sys::Oid, n: i64) {
        crate::mutations::require_superuser("test_advance_generation");
        crate::mutations::mark("bitbm25-mutation:test_advance_generation");
        let rel = open(index);
        let n = u64::try_from(n).unwrap_or_else(|_| panic!("a generation moves forward: {n}"));
        crate::page::meta::update_meta(&rel, |m| m.generation += n);
    }

    /// An exclusion swap alone (`Delta::ReplaceExclusions`), as VACUUM publishes one but with no
    /// flush before it: rows `ids` excluded from the segment of chain `chain_id`. The generation
    /// moves; the pending endpoints don't (checked). This backend's caches are kept.
    #[pg_extern]
    fn test_exclusion_swap(index: pg_sys::Oid, chain_id: i64, ids: Vec<i64>) {
        crate::mutations::require_superuser("test_exclusion_swap");
        crate::mutations::mark("bitbm25-mutation:test_exclusion_swap");
        let rel = open(index);
        let guard = crate::page::manifest::structure_lock(&rel, true).expect("waited for");
        let meta = crate::page::meta::read_meta(&rel);
        let entries = crate::page::manifest::read_manifest(&rel, &meta).segments;
        let (parts, _) = crate::view::segment_parts(&rel);
        let i = entries.iter().position(|e| e.chain.chain_id == chain_id as u64).unwrap_or_else(|| panic!("no segment of chain {chain_id}"));
        let dead: std::collections::HashSet<u64> = ids.iter().map(|&id| id as u64).collect();
        let ex = parts[i].segment.exclude(parts[i].exclusion.as_ref(), |id| dead.contains(&id)).unwrap_or_else(|e| crate::diag::raise_engine(e, crate::diag::EngineAt::Other));
        let mut bytes = Vec::new();
        ex.write_to(&mut bytes).expect("writing to memory");
        let (chain, crc, claim) = crate::page::chain::write_exact(&rel, crate::page::stamp::Kind::Exclusion, &bytes, || ());
        let replaces = entries[i].exclusion.map(|c| c.chain_id);
        let update = crate::page::manifest::ExclusionUpdate { segment: chain_id as u64, replaces, chain, excluded: ex.excluded(), crc };
        let swapped = crate::page::manifest::swap(&rel, crate::page::manifest::Delta::ReplaceExclusions { exclusions: vec![update], claims: vec![claim] });
        assert!(!swapped.refused, "the exclusion read under the structure lock is current");
        let after = crate::page::meta::read_meta(&rel);
        assert_eq!((after.pending.head, after.pending.tail), (meta.pending.head, meta.pending.tail), "an exclusion swap leaves the pending list");
        drop(guard);
    }

    /// This backend's pending parts of the index, oldest first: each part's rows, its cached
    /// serialized length, and the length `Segment::write_to` actually writes (Task 4, R20).
    #[pg_extern]
    fn test_pending_parts(index: pg_sys::Oid) -> TableIterator<'static, (name!(rows, i64), name!(cached_len, i64), name!(actual_len, i64))> {
        let rel = open(index);
        let parts = crate::view::cached_parts(&rel);
        TableIterator::new(
            parts
                .into_iter()
                .map(|p| {
                    let mut out = Vec::new();
                    p.segment.write_to(&mut out).expect("writing to memory");
                    (p.rows as i64, p.len as i64, out.len() as i64)
                })
                .collect::<Vec<_>>(),
        )
    }

    /// C2: this backend's next parallel scans' workers wait on a DSM condition variable before
    /// reporting their counters, until the leader's shutdown (which snapshots its accounting
    /// first) releases them. Anything that waits for the workers before that shutdown waits
    /// forever: a Gather's rescan, a leader that doesn't participate (a worker's tuples reach it
    /// only after the worker's report), or one that does but reads to the end of the workers'
    /// queues (no `LIMIT` it reaches itself). Safe only as `parallel_limit_incomplete` uses it:
    /// the leader participating, under a `LIMIT` its own rows meet, run once.
    #[pg_extern]
    fn test_hold_worker_report(hold: bool) {
        crate::mutations::require_superuser("test_hold_worker_report");
        crate::mutations::mark("bitbm25-mutation:test_hold_worker_report");
        crate::scan::exec::parallel::TEST_HOLD_REPORT.store(hold, Relaxed);
    }

    /// The pending list's pages in list order (C4): each page's ordinal (its stamp's), block, and
    /// its data's length in bytes (`pd_lower` less the header: a position's offset).
    #[pg_extern]
    fn test_pending_pages(index: pg_sys::Oid) -> TableIterator<'static, (name!(ordinal, i64), name!(block, i64), name!(lower, i32))> {
        let rel = open(index);
        let p = crate::page::meta::read_meta(&rel).pending;
        let mut out = Vec::new();
        let mut block = p.head.block;
        while block != 0 && block != pg_sys::InvalidBlockNumber {
            let b = crate::page::Buf::read(rel.as_ptr(), block, crate::page::Lock::Share);
            // SAFETY: a locked page of the list.
            let (stamp, len) = unsafe { (crate::page::stamp::get(b.page()).expect("a pending page's stamp"), crate::page::page_data(b.page()).len()) };
            out.push((i64::from(stamp.ordinal), i64::from(block), len as i32));
            if block == p.tail.block {
                break;
            }
            block = stamp.next;
        }
        TableIterator::new(out)
    }

    /// The TIDs this backend's last pending read decoded, before any heap check (C4): a parallel
    /// leader's are its last worker report's when one reported.
    #[pg_extern]
    fn test_last_pending_tids() -> Vec<pg_sys::ItemPointerData> {
        crate::pending::last_tids()
    }

    /// Sets parallel worker `n`'s release flag (I6): a worker paused by `bitbm25.test_pause_worker`
    /// at `bitbm25.test_pending_target_block` goes on once its point is woken and this is set.
    #[pg_extern]
    fn test_release_worker(n: i32) {
        crate::mutations::require_superuser("test_release_worker");
        let n = usize::try_from(n).ok().filter(|&n| (1..crate::mutations::RELEASE_SLOTS).contains(&n)).unwrap_or_else(|| panic!("a parallel worker's number is 1 to {}: {n}", crate::mutations::RELEASE_SLOTS - 1));
        crate::mutations::release_worker(n);
    }

    /// 'ok' when both indexes give every query the same hits and score bits (`test_search_bits`,
    /// 10,000 hits); else the first difference.
    #[pg_extern]
    fn test_twin_bits(a: pg_sys::Oid, b: pg_sys::Oid, queries: Vec<String>) -> String {
        for q in &queries {
            let (x, y) = (test_search_bits(a, q, 10_000), test_search_bits(b, q, 10_000));
            if x != y {
                let at = x.split(',').zip(y.split(',')).position(|(p, q)| p != q).unwrap_or(x.len().min(y.len()));
                return format!("{q}: hit {at} differs: {} vs {}", x.split(',').nth(at).unwrap_or("none"), y.split(',').nth(at).unwrap_or("none"));
            }
        }
        "ok".into()
    }

    /// I5, I17: 'ok' when the indexes `a` and `b` answer every query alike: the same rows, all of
    /// them, and with `scores` the same score bits, after the same statistics (rows, summed
    /// lengths and document frequencies of the query's terms); else the first difference of rows
    /// or scores. A query whose statistics differ is not compared further, and the first such is
    /// the answer ('stats-differ: ...') only if no query differs in its rows or scores (Codex M5).
    /// A query is TIN text on the index's first field (a multi-field twin is judged one field at a
    /// time by the tests that need it).
    #[pg_extern]
    fn test_twin_rows(a: pg_sys::Oid, b: pg_sys::Oid, queries: Vec<String>, scores: bool) -> String {
        let open_both = || {
            let lock = pg_sys::AccessShareLock as pg_sys::LOCKMODE;
            // SAFETY: the indexes by OID, share-locked until the relations drop.
            unsafe { (pgrx::PgRelation::with_lock(a, lock), pgrx::PgRelation::with_lock(b, lock)) }
        };
        let (ra, rb) = open_both();
        let (va, vb) = (crate::view::open_view(&ra), crate::view::open_view(&rb));
        let mut stats_differ = None;
        for text in &queries {
            let (field, query) = (0u16, text.as_str());
            let at = || crate::diag::EngineAt::Query { text: query, cursor: 0, relation: None, column: None };
            let run = |rel: &PgRelation, view: &crate::view::View| {
                let q = ::bitbm25::Query::parse_tin(&crate::options::field_options(rel, 0).analyzer, query).unwrap_or_else(|e| crate::diag::raise_engine(e, at()));
                let leaf = ::bitbm25::Pred::Leaf { field, query: q, weight: ::bitbm25::Weighting::Bm25 };
                let s = ::bitbm25::Search::in_schema(crate::descriptor::engine_schema_of(&view.desc), view.all_parts(), leaf).unwrap_or_else(|e| crate::diag::raise_engine(e, at()));
                let stats = s.stats().unwrap_or_else(|e| crate::diag::raise_engine(e, crate::diag::EngineAt::Other));
                let all = s.count(&mut ::bitbm25::AllVisible).unwrap_or_else(|e| crate::diag::raise_engine(e, crate::diag::EngineAt::Other));
                let hits = s.top_k(all as usize).unwrap_or_else(|e| crate::diag::raise_engine(e, crate::diag::EngineAt::Other));
                (stats, hits)
            };
            let ((sa, ha), (sb, hb)) = (run(&ra, &va), run(&rb, &vb));
            if scores && sa != sb {
                stats_differ.get_or_insert_with(|| format!("stats-differ: {text}: {sa:?} vs {sb:?}"));
                continue;
            }
            let key = |h: &(u64, f32)| if scores { format!("{}:{:08x}", h.0, h.1.to_bits()) } else { h.0.to_string() };
            let (mut x, mut y): (Vec<String>, Vec<String>) = (ha.iter().map(key).collect(), hb.iter().map(key).collect());
            if !scores {
                (x.sort_unstable(), y.sort_unstable());
            }
            if x != y {
                let at = x.iter().zip(&y).position(|(p, q)| p != q).unwrap_or(x.len().min(y.len()));
                return format!("{text}: {} vs {} hits, hit {at} differs: {} vs {}", x.len(), y.len(), x.get(at).map_or("none", String::as_str), y.get(at).map_or("none", String::as_str));
            }
        }
        stats_differ.unwrap_or_else(|| "ok".into())
    }

    /// Raises a report with extra fields (DETAIL for the log, the table and index names) while an
    /// older context callback raises ERROR when errfinish calls it (task 2 review, Important 1):
    /// the nested error must reach the client and the backend live on. The older node is static,
    /// since the report is made once the raise has unwound this frame.
    #[pg_extern]
    fn test_diag_nested_error(index: pg_sys::Oid) {
        static mut OLDER: pg_sys::ErrorContextCallback = pg_sys::ErrorContextCallback { previous: std::ptr::null_mut(), callback: Some(raise_in_callback), arg: std::ptr::null_mut() };
        // SAFETY: the backend thread; the frame that catches the error resets error_context_stack.
        let heap = unsafe {
            OLDER.previous = pg_sys::error_context_stack;
            pg_sys::error_context_stack = &raw mut OLDER;
            pg_sys::IndexGetRelation(index, false)
        };
        crate::diag::Diag::new("index-corrupted", PgSqlErrorCode::ERRCODE_DATA_CORRUPTED, "the report an older callback interrupts").detail_log("a detail for the log").relation(heap, index).raise()
    }

    /// The index's chains as (kind, chain id, first block, pages): manifest, schema, each segment
    /// and exclusion, and each pending record's overflow chain.
    #[pg_extern]
    fn test_chains(index: pg_sys::Oid) -> TableIterator<'static, (name!(kind, String), name!(chain_id, i64), name!(first, i64), name!(pages, i32))> {
        let rel = open(index);
        let meta = crate::page::meta::read_meta(&rel);
        let m = crate::page::manifest::read_manifest(&rel, &meta);
        let mut out = vec![("manifest", meta.manifest), ("schema", meta.schema)];
        for e in &m.segments {
            out.push(("segment", e.chain));
            out.extend(e.exclusion.map(|x| ("exclusion", x)));
        }
        out.extend(crate::pending::heads(&rel).into_iter().filter_map(|h| h.chain).map(|c| ("overflow", c)));
        TableIterator::new(out.into_iter().map(|(k, c)| (k.to_string(), c.chain_id as i64, i64::from(c.first), c.pages as i32)).collect::<Vec<_>>())
    }

    /// Backend memory only (no page changes): this backend's mapped segments of `index` become the slots
    /// of segments another backend merged away (RC-I11's fixture); how many. Planning's pruning
    /// frees them.
    #[pg_extern]
    fn test_obsolete_slots(index: pg_sys::Oid) -> i64 {
        crate::view::make_obsolete(&open(index)) as i64
    }

    /// This backend's `InterruptHoldoffCount`: 0 between statements, unless a hold-off leaked
    /// (t/058). A count wrapped below zero reads as -1.
    #[pg_extern]
    fn test_holdoff_count() -> i32 {
        // SAFETY: a plain read of this backend's counter.
        unsafe { pg_sys::InterruptHoldoffCount as i32 }
    }

    /// An ERROR caught by `catching` while the index's metapage is locked exclusively (a shared
    /// buffer, for a permanent index): a Rust raise, or with `native` Postgres's own ERROR (a read
    /// past the file's end, as an I/O error in the cache sweep's reads under `catching` would
    /// be). The caught message (t/058 (e), (f)).
    #[pg_extern]
    fn test_raise_under_buffer(index: pg_sys::Oid, native: bool) -> String {
        let rel = open(index);
        crate::diag::catching::<()>(|| {
            let _meta = crate::page::Buf::read(rel.as_ptr(), 0, crate::page::Lock::Exclusive);
            if native {
                // SAFETY: the open relation's size.
                let end = unsafe { pg_sys::RelationGetNumberOfBlocksInFork(rel.as_ptr(), pg_sys::ForkNumber::MAIN_FORKNUM) };
                drop(crate::page::Buf::read(rel.as_ptr(), end, crate::page::Lock::Share));
            }
            crate::diag::Diag::new("internal", PgSqlErrorCode::ERRCODE_INTERNAL_ERROR, "raised under the metapage").raise()
        })
        .unwrap_err()
    }
}

/// An older error context callback that fails, as one in a caller's code might.
#[pg_guard]
unsafe extern "C-unwind" fn raise_in_callback(_arg: *mut std::ffi::c_void) {
    pgrx::error!("an older context callback failed");
}
