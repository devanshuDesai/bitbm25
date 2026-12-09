//! A backend's view of an index (spec "Per-backend cache"): its segments (mapped cache files) and
//! exclusions as engine parts, cached across scans by relation, incarnation and chain id, and
//! re-read from the metapage at every scan.

use std::cell::RefCell;
use std::collections::HashMap;

use bitbm25::{Exclusion, Part, Segment};
use pgrx::prelude::*;
use pgrx::PgRelation;

use crate::cache;
use crate::options::{from_relation, IndexOptions};
use crate::page::chain::{read_chain, stamp_mismatch_error};
use crate::page::manifest::{read_manifest, SegmentEntry};
use crate::page::meta::{read_meta, PendingPos};
use crate::page::stamp::Kind;

type Key = (u32, u32, u32, u64, u64); // tablespace, database, relfilenumber, incarnation, chain id

thread_local! {
    static SEGMENTS: RefCell<HashMap<Key, Segment>> = RefCell::new(HashMap::new());
    static EXCLUSIONS: RefCell<HashMap<Key, Exclusion>> = RefCell::new(HashMap::new());
    /// Each index's pending rows as a segment, with the head and tail it was built from (the
    /// key's chain id is 0, the pending list's).
    static PENDING: RefCell<HashMap<Key, (PendingPos, PendingPos, Segment)>> = RefCell::new(HashMap::new());
}

/// The pending rows as an in-memory segment, built with the analyzer and params the index was
/// built with like any other, and kept until the list's head or tail moves (entries are only ever appended between).
fn pending_segment(rel: &PgRelation, meta: &crate::page::meta::Meta, key: Key) -> Option<Segment> {
    let p = &meta.pending;
    if p.head == p.tail {
        PENDING.with(|c| c.borrow_mut().remove(&key));
        return None;
    }
    if let Some(seg) = PENDING.with(|c| c.borrow().get(&key).filter(|(h, t, _)| (*h, *t) == (p.head, p.tail)).map(|e| e.2.clone())) {
        return Some(seg);
    }
    fn raise<T>(e: std::io::Error) -> T {
        crate::diag::raise_engine(e, crate::diag::EngineAt::Other)
    }
    let desc = crate::descriptor::read_descriptor(rel, meta);
    let mut b = desc.builder();
    PENDING_BUILDS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    for (id, _, row) in crate::pending::read_pending(rel, p) {
        row.add_to(&mut b, id).unwrap_or_else(raise);
        pgrx::check_for_interrupts();
    }
    let seg = b.finish().unwrap_or_else(raise);
    PENDING.with(|c| c.borrow_mut().insert(key, (p.head, p.tail, seg.clone())));
    Some(seg)
}

pub(crate) struct View {
    pub(crate) generation: u64,
    pub(crate) incarnation: u64,
    pub(crate) options: IndexOptions,
    pub(crate) entries: Vec<SegmentEntry>,
    pub(crate) parts: Vec<Part>,
    pub(crate) pending: Option<Segment>,
    /// The pending list's head and tail when the view was opened.
    pub(crate) pending_at: (PendingPos, PendingPos),
    /// The descriptor the parts are read under.
    pub(crate) desc: std::sync::Arc<crate::descriptor::Descriptor>,
}

impl View {
    /// Columns some part saw a value not of their kind in (the pending rows' included): read only
    /// for a tree with a typed jsonb filter, the one thing it changes.
    /// (Each segment's `info()`, which checksums the segment: a cost per read.)
    pub(crate) fn impure(&self) -> std::collections::BTreeSet<u16> {
        IMPURE_READS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.parts.iter().map(|p| &p.segment).chain(&self.pending).flat_map(|s| s.info().impure).collect()
    }

    /// The segments, then the pending rows' segment, as one search reads them.
    pub(crate) fn all_parts(&self) -> Vec<Part> {
        let mut parts = self.parts.clone();
        parts.extend(self.pending.clone().map(|s| Part::new(s, None)));
        parts
    }
}

pub(crate) fn reindex_needed() -> ! {
    crate::diag::Diag::new("reindex-required", PgSqlErrorCode::ERRCODE_OBJECT_NOT_IN_PREREQUISITE_STATE, "the index was built by another version of pg_bitbm25; run REINDEX")
        .hint("Run REINDEX INDEX on the index (rebuilds every row; blocks writes while it runs).")
        .raise()
}

/// Tests: forgets this backend's mapped segments, exclusions and pending rows' segment of `index`,
/// as a backend that never read it.
#[cfg(any(test, feature = "pg_test"))]
pub(crate) fn forget(index: &PgRelation) {
    // SAFETY: an open relation's locator.
    let l = unsafe { (*index.as_ptr()).rd_locator };
    let mine = |k: &Key| (k.0, k.1, k.2) == (l.spcOid.to_u32(), l.dbOid.to_u32(), l.relNumber.to_u32());
    SEGMENTS.with(|c| c.borrow_mut().retain(|k, _| !mine(k)));
    EXCLUSIONS.with(|c| c.borrow_mut().retain(|k, _| !mine(k)));
    PENDING.with(|c| c.borrow_mut().retain(|k, _| !mine(k)));
}

/// Reads of the impure columns (for tests).
pub(crate) static IMPURE_READS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Pending segments built from the pending list (for tests).
pub(crate) static PENDING_BUILDS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The index's segments alone, and how many (the planner's statistics: the pending rows' segment
/// is never built for them).
pub(crate) fn segment_parts(rel: &PgRelation) -> (Vec<Part>, u64) {
    let v = open(rel, false);
    let n = v.parts.len() as u64;
    (v.parts, n)
}

pub(crate) fn open_view(rel: &PgRelation) -> View {
    open(rel, true)
}

/// Whether `v` still reads as the index does: the metapage's incarnation, generation and pending
/// list are as they were when `v` was opened (a rescan keeps its view while they are).
pub(crate) fn current(rel: &PgRelation, v: &View) -> bool {
    let m = read_meta(rel);
    (m.incarnation, m.generation, (m.pending.head, m.pending.tail)) == (v.incarnation, v.generation, v.pending_at)
}

fn open(rel: &PgRelation, with_pending: bool) -> View {
    let meta = read_meta(rel);
    let desc = crate::descriptor::read_descriptor(rel, &meta); // refuses another analysis version
    let m = read_manifest(rel, &meta);
    if m.segments.iter().any(|e| !bitbm25::SEGMENT_FORMATS.contains(&e.format_version)) {
        reindex_needed();
    }
    // SAFETY: an open relation's locator.
    let l = unsafe { (*rel.as_ptr()).rd_locator };
    let key = |id: u64| (l.spcOid.to_u32(), l.dbOid.to_u32(), l.relNumber.to_u32(), meta.incarnation, id);
    let parts: Vec<Part> = m
        .segments
        .iter()
        .map(|e| {
            let seg = SEGMENTS.with(|c| c.borrow().get(&key(e.chain.chain_id)).cloned()).unwrap_or_else(|| {
                let s = cache::ensure(rel, meta.incarnation, e);
                SEGMENTS.with(|c| c.borrow_mut().insert(key(e.chain.chain_id), s.clone()));
                s
            });
            let ex = e.exclusion.map(|c| {
                EXCLUSIONS.with(|x| x.borrow().get(&key(c.chain_id)).cloned()).unwrap_or_else(|| {
                    let bytes = read_chain(rel, &c, Kind::Exclusion).unwrap_or_else(|err| stamp_mismatch_error(err));
                    let ex = seg.exclusion_from_bytes(bytes.as_ref()).unwrap_or_else(|err| crate::diag::raise_engine(err, crate::diag::EngineAt::Other));
                    EXCLUSIONS.with(|x| x.borrow_mut().insert(key(c.chain_id), ex.clone()));
                    ex
                })
            });
            Part::new(seg, ex)
        })
        .collect();
    // forget what this index no longer uses
    let live: std::collections::HashSet<u64> = m.segments.iter().flat_map(|e| [Some(e.chain.chain_id), e.exclusion.map(|c| c.chain_id)]).flatten().collect();
    let mine = |k: &Key| (k.0, k.1, k.2) == (l.spcOid.to_u32(), l.dbOid.to_u32(), l.relNumber.to_u32());
    SEGMENTS.with(|c| c.borrow_mut().retain(|k, _| !mine(k) || (k.3 == meta.incarnation && live.contains(&k.4))));
    EXCLUSIONS.with(|c| c.borrow_mut().retain(|k, _| !mine(k) || (k.3 == meta.incarnation && live.contains(&k.4))));
    PENDING.with(|c| c.borrow_mut().retain(|k, _| !mine(k) || k.3 == meta.incarnation));
    let options = from_relation(rel);
    let pending = if with_pending { pending_segment(rel, &meta, key(0)) } else { None };
    let keep: Vec<_> = m.segments.iter().map(|e| cache::segment_path(rel, meta.incarnation, e)).collect();
    cache::sweep(rel, meta.incarnation, &keep, false);
    View { generation: meta.generation, incarnation: meta.incarnation, options, entries: m.segments, parts, pending, pending_at: (meta.pending.head, meta.pending.tail), desc }
}
