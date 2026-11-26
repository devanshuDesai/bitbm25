//! Test-only SQL and counters (features `pg_test` and `injection_points`).

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use pgrx::prelude::*;

/// How often, in this backend, the planner hook saw a relation with a bitbm25 index.
static PLANNED: AtomicU64 = AtomicU64::new(0);

pub(crate) fn planned() {
    PLANNED.fetch_add(1, Relaxed);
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

    /// Adds one to the index's metapage generation (Generic WAL).
    #[pg_extern]
    fn test_bump_generation(index: pg_sys::Oid) {
        let rel = unsafe { pgrx::PgRelation::with_lock(index, pg_sys::RowExclusiveLock as pg_sys::LOCKMODE) };
        crate::page::meta::update_meta(&rel, |m| m.generation += 1);
    }

    fn open(index: pg_sys::Oid) -> pgrx::PgRelation {
        unsafe { pgrx::PgRelation::with_lock(index, pg_sys::RowExclusiveLock as pg_sys::LOCKMODE) }
    }

    /// A segment chain of `bytes` bytes written and published, and the entry for it.
    fn publish(rel: &pgrx::PgRelation, bytes: usize, replace: Option<u64>) -> crate::page::manifest::SegmentEntry {
        use std::io::Write;
        let id = crate::page::meta::update_meta(rel, |m| {
            m.next_chain_id += 1;
            m.next_chain_id - 1
        });
        let mut w = crate::page::chain::ChainWriter::new(rel, crate::page::stamp::Kind::Segment, id, crate::page::chain::WriteMode::Shared);
        w.write_all(&vec![7u8; bytes]).unwrap();
        let (chain, crc, claims) = w.finish().unwrap();
        let seg = crate::page::manifest::SegmentEntry { chain, rows: 1, format_version: 6, exclusion: None, excluded: 0, exclusion_crc: 0, header_crc: crc };
        let d = match replace {
            None => crate::page::manifest::Delta::AddSegment { seg: seg.clone(), pending_head: Default::default(), claims },
            Some(old) => crate::page::manifest::Delta::ReplaceSegments { inputs: vec![old], output: seg.clone(), claims },
        };
        crate::page::manifest::swap(rel, d);
        seg
    }

    /// Publishes a segment, then replaces it, and returns the first page of the retired one.
    #[pg_extern]
    fn test_retire_chain(index: pg_sys::Oid) -> i64 {
        let rel = open(index);
        let _lock = crate::page::manifest::structure_lock(&rel, true);
        let old = publish(&rel, 20_000, None);
        publish(&rel, 100, Some(old.chain.chain_id));
        old.chain.first as i64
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
        crate::page::manifest::read_manifest(&rel, &crate::page::meta::read_meta(&rel)).free.contains(&(block as u32))
    }

    /// Runs the injection point `bitbm25-test-pause`, for the isolation smoke test.
    #[pg_extern]
    fn test_pause() {
        crate::inject::injection_point(c"bitbm25-test-pause");
    }
}
