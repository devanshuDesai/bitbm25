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

pub(crate) fn open_named(name: &str) -> PgRelation {
    unsafe { PgRelation::open_with_name_and_share_lock(name).unwrap_or_else(|e| panic!("{name}: {e}")) }
}

/// The index's manifest.
pub(crate) fn manifest_of(index: &str) -> crate::page::manifest::Manifest {
    let rel = open_named(index);
    crate::page::manifest::read_manifest(&rel, &crate::page::meta::read_meta(&rel))
}

/// The index's metapage.
pub(crate) fn meta_of(index: &str) -> crate::page::meta::Meta {
    crate::page::meta::read_meta(&open_named(index))
}

/// The index's segments and exclusions, read straight from its pages.
pub(crate) fn parts_of(index: &str) -> Vec<::bitbm25::Part> {
    let rel = open_named(index);
    let m = crate::page::manifest::read_manifest(&rel, &crate::page::meta::read_meta(&rel));
    m.segments
        .iter()
        .map(|e| {
            let bytes = crate::page::chain::read_chain(&rel, &e.chain, crate::page::stamp::Kind::Segment).unwrap_or_else(|e| panic!("{e:?}"));
            let seg = ::bitbm25::Segment::from_bytes(std::sync::Arc::new(bytes)).unwrap();
            let ex = e.exclusion.map(|c| {
                let b = crate::page::chain::read_chain(&rel, &c, crate::page::stamp::Kind::Exclusion).unwrap_or_else(|e| panic!("{e:?}"));
                seg.exclusion_from_bytes(b.as_ref()).unwrap()
            });
            ::bitbm25::Part::new(seg, ex)
        })
        .collect()
}

/// A ctid as `(block,offset)` text.
pub(crate) fn ctid_text(id: u64) -> String {
    format!("({},{})", id >> 16, id & 0xFFFF)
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

    /// Full counts (passes over the index) this session's count scans made since the last call.
    #[pg_extern]
    fn test_count_passes() -> i64 {
        crate::scan::count::PASSES.swap(0, std::sync::atomic::Ordering::Relaxed) as i64
    }

    /// Where every block of the index is: in its structures (metapage, manifest, segments,
    /// exclusions, pending list), free, retired, claimed by a writer, or none of those. An error
    /// if a block is in two structures, or in one and free.
    #[pg_extern]
    fn test_page_accounting(index: pg_sys::Oid) -> TableIterator<'static, (name!(reachable, i64), name!(free, i64), name!(retired, i64), name!(in_flight, i64), name!(unaccounted, i64))> {
        use crate::page::manifest::chain_pages;
        use crate::page::stamp::Kind;
        let rel = unsafe { pgrx::PgRelation::with_lock(index, pg_sys::AccessShareLock as pg_sys::LOCKMODE) };
        let meta = crate::page::meta::read_meta(&rel);
        let m = crate::page::manifest::read_manifest(&rel, &meta);
        let blocks = unsafe { pg_sys::RelationGetNumberOfBlocksInFork(rel.as_ptr(), pg_sys::ForkNumber::MAIN_FORKNUM) } as usize;
        const REACHABLE: u8 = 1;
        const FREE: u8 = 2;
        const RETIRED: u8 = 4;
        const CLAIMED: u8 = 8;
        let mut state = vec![0u8; blocks];
        let mut mark = |p: u32, what: u8| {
            let s = state.get_mut(p as usize).unwrap_or_else(|| panic!("block {p} is past the file's {blocks} blocks"));
            assert!(what != REACHABLE || *s & REACHABLE == 0, "block {p} is in two structures");
            *s |= what;
        };
        mark(0, REACHABLE);
        let mut chains = vec![(meta.manifest, Kind::Manifest), (meta.schema, Kind::Schema)];
        chains.extend(m.segments.iter().flat_map(|s| [Some((s.chain, Kind::Segment)), s.exclusion.map(|e| (e, Kind::Exclusion))]).flatten());
        for (chain, kind) in chains.into_iter().filter(|c| c.0.pages > 0) {
            chain_pages(&rel, &chain, kind).into_iter().for_each(|p| mark(p, REACHABLE));
        }
        crate::pending::pages(&rel, &meta.pending).into_iter().for_each(|p| mark(p, REACHABLE));
        m.free.pages().for_each(|p| mark(p, FREE));
        m.retired.iter().flat_map(|r| r.pages.pages()).for_each(|p| mark(p, RETIRED));
        meta.in_flight.iter().flat_map(|c| c.pages.pages()).for_each(|p| mark(p, CLAIMED));
        let count = |f: &dyn Fn(u8) -> bool| state.iter().filter(|&&s| f(s)).count() as i64;
        for (p, &s) in state.iter().enumerate() {
            // (a free page a claim holds is the claim's; one the pending list took is in use)
            assert!(s & REACHABLE == 0 || s & RETIRED == 0, "block {p} is in use and retired");
            assert!(s & REACHABLE == 0 || s & FREE == 0 || s & CLAIMED != 0, "block {p} is in use and free");
            assert!(s & RETIRED == 0 || s & FREE == 0, "block {p} is retired and free");
        }
        // blocks past the recorded size were extended and never handed out: the next extension's
        let spare = (meta.blocks as usize..blocks).filter(|&p| state[p] == 0).count() as i64;
        TableIterator::once((
            count(&|s| s & REACHABLE != 0),
            count(&|s| s & (REACHABLE | CLAIMED) == 0 && s & FREE != 0) + spare,
            count(&|s| s & RETIRED != 0),
            count(&|s| s & CLAIMED != 0 && s & REACHABLE == 0),
            count(&|s| s == 0) - spare,
        ))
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

    /// Pending segments built in this backend, and segment statistics read for estimates.
    #[pg_extern]
    fn test_pending_builds() -> i64 {
        crate::view::PENDING_BUILDS.load(std::sync::atomic::Ordering::Relaxed) as i64
    }

    #[pg_extern]
    fn test_part_opens() -> i64 {
        crate::scan::cost::PART_OPENS.load(std::sync::atomic::Ordering::Relaxed) as i64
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
    fn publish(rel: &pgrx::PgRelation, bytes: &[u8], format: u32, replace: Option<u64>) -> crate::page::manifest::SegmentEntry {
        use std::io::Write;
        let id = crate::page::meta::new_chain_id(rel);
        let mut w = crate::page::chain::ChainWriter::new(rel, crate::page::stamp::Kind::Segment, id, crate::page::chain::WriteMode::Shared);
        w.write_all(bytes).unwrap();
        let (chain, crc, claims) = w.finish().unwrap();
        let seg = crate::page::manifest::SegmentEntry { chain, rows: 1, format_version: format, exclusion: None, excluded: 0, exclusion_crc: 0, header_crc: crc, pages: crate::page::alloc::written(&claims) };
        let d = match replace {
            None => crate::page::manifest::Delta::AddSegments { segs: vec![seg.clone()], flushed: None, claims },
            Some(old) => crate::page::manifest::Delta::ReplaceSegments { inputs: vec![old], output: Some(seg.clone()), claims },
        };
        crate::page::manifest::swap(rel, d);
        seg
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
        let ex = crate::cache::ensure(&rel, meta.incarnation, &e).exclude(None, |_| false).unwrap();
        let mut b = Vec::new();
        ex.write_to(&mut b).unwrap();
        // the engine's layout (src/exclusion.rs): b"BBEX", the format, ..., a CRC32 of the rest
        b[4..8].copy_from_slice(&(format as u32).to_le_bytes());
        let body = b.len() - 4;
        let crc = crc32fast::hash(&b[..body]);
        b[body..].copy_from_slice(&crc.to_le_bytes());
        let (chain, crc, claim) = crate::page::chain::write_exact(&rel, crate::page::stamp::Kind::Exclusion, &b, || ());
        crate::page::manifest::swap(&rel, crate::page::manifest::Delta::ReplaceExclusions { exclusions: vec![(e.chain.chain_id, chain, ex.excluded(), crc)], claims: vec![claim] });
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
        let meta = crate::page::meta::read_meta(&rel);
        let desc = crate::descriptor::read_descriptor(&rel, &meta);
        let mut out = format!("paths: {}", desc.paths.iter().map(|p| p.path.join(".")).collect::<Vec<_>>().join(","));
        for (id, _, row) in crate::pending::read_pending(&rel, &meta.pending) {
            let vals: Vec<String> = (0..desc.paths.len())
                .filter_map(|i| {
                    let c = desc.path_column(i, &::bitbm25::ColumnKind::Keyword)? as usize;
                    match &row.values[c] {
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
        let b = crate::page::Buf::read(rel.as_ptr(), 0, pg_sys::BUFFER_LOCK_EXCLUSIVE);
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
        let b = crate::page::Buf::read(rel.as_ptr(), block as u32, pg_sys::BUFFER_LOCK_EXCLUSIVE);
        unsafe {
            crate::page::critical(|| {
                let mut s = crate::page::stamp::get(b.page());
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
        let b = crate::page::Buf::read(rel.as_ptr(), block as u32, pg_sys::BUFFER_LOCK_EXCLUSIVE);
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

    /// Sweeps the index's cache now.
    #[pg_extern]
    fn test_sweep(index: pg_sys::Oid) {
        let rel = unsafe { pgrx::PgRelation::with_lock(index, pg_sys::AccessShareLock as pg_sys::LOCKMODE) };
        let meta = crate::page::meta::read_meta(&rel);
        let m = crate::page::manifest::read_manifest(&rel, &meta);
        let keep: Vec<_> = m.segments.iter().map(|e| crate::cache::segment_path(&rel, meta.incarnation, e)).collect();
        crate::cache::sweep(&rel, meta.incarnation, &keep, true);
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
}
