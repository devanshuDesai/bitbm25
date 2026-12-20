//! A backend's view of an index (spec "Per-backend cache"): its segments (mapped cache files) and
//! exclusions as engine parts, cached across scans by relation, incarnation and chain id, and
//! re-read from the metapage at every scan.

use std::cell::RefCell;
use std::collections::HashMap;

use bitbm25::{Exclusion, Part, Segment};
use pgrx::prelude::*;
use pgrx::PgRelation;

use crate::cache::{self, Build};
use crate::options::{from_relation, IndexOptions};
use crate::page::chain::{read_chain, stamp_mismatch_error};
use crate::page::manifest::{read_manifest, SegmentEntry};
use crate::page::meta::{read_meta, PendingPos, PendingRef};
use crate::page::stamp::Kind;

type Key = (u32, u32, u32, u64, u64); // tablespace, database, relfilenumber, incarnation, chain id

thread_local! {
    static SEGMENTS: RefCell<HashMap<Key, Segment>> = RefCell::new(HashMap::new());
    static EXCLUSIONS: RefCell<HashMap<Key, Exclusion>> = RefCell::new(HashMap::new());
    /// Each index's pending rows as segments (the key's chain id is 0, the pending list's).
    static PENDING: RefCell<HashMap<Key, PendingCache>> = RefCell::new(HashMap::new());
}

/// An index's pending rows as in-memory segments (A8, ruling R12): `base` built from the list's
/// `head` to `base_tail` at `generation`, and with `bitbm25.enable_pending_reuse` a `delta` from
/// `base_tail` to a later tail (its rows), so rows appended since are built alone.
struct PendingCache {
    generation: u64,
    head: PendingPos,
    base_tail: PendingPos,
    base: Segment,
    base_rows: u64,
    delta: Option<(PendingPos, Segment)>,
}

/// Whether `at` lies on the pending list from `head` to `tail` (pages by their ordinal in the
/// list, then bytes into the page).
fn between(head: PendingPos, at: PendingPos, tail: PendingPos) -> bool {
    let k = |p: PendingPos| (p.ordinal, p.offset);
    k(head) <= k(at) && k(at) <= k(tail)
}

/// The pending rows from `r.head` to `r.tail` as a segment, built with the analyzer and params
/// the index was built with like any other; and how many.
fn build_pending(rel: &PgRelation, meta: &crate::page::meta::Meta, rows: Vec<(u64, bitbm25::SchemaId, crate::row::OwnedRow)>) -> (Segment, u64) {
    // the descriptor is read before the timed build, as head passes it in (build_us times the build only)
    let desc = crate::descriptor::read_descriptor(rel, meta);
    #[cfg(feature = "measure")]
    let started = std::time::Instant::now();
    let n = rows.len() as u64;
    let seg = pending_builder(&desc, rows).finish().unwrap_or_else(raise);
    #[cfg(feature = "measure")]
    crate::measure::built(started.elapsed());
    (seg, n)
}

fn raise<T>(e: std::io::Error) -> T {
    crate::diag::raise_engine(e, crate::diag::EngineAt::Other)
}

/// A builder holding `rows`, under `desc`.
fn pending_builder(desc: &crate::descriptor::Descriptor, rows: Vec<(u64, bitbm25::SchemaId, crate::row::OwnedRow)>) -> bitbm25::Builder {
    let mut b = desc.builder();
    for (id, _, row) in rows {
        row.add_to(&mut b, id).unwrap_or_else(raise);
        pgrx::check_for_interrupts();
    }
    b
}

/// The pending rows as in-memory segments: the one built for the list's head and tail while
/// neither moves (entries are only ever appended between); with `bitbm25.enable_pending_reuse`,
/// after appends, that one and the rows appended since as a second (R12: while the list's head and
/// the index's generation are the cache's, the delta read from the base's tail; a delta larger
/// than its base has the base rebuilt over every row instead).
fn pending_segments(rel: &PgRelation, meta: &crate::page::meta::Meta, key: Key) -> Vec<Segment> {
    let p = &meta.pending;
    if p.head == p.tail {
        PENDING.with(|c| c.borrow_mut().remove(&key));
        return Vec::new();
    }
    let reuse = crate::scale::ENABLE_PENDING_REUSE.get();
    let cached = PENDING.with(|c| c.borrow().get(&key).map(|e| (e.generation, e.head, e.base_tail, e.base.clone(), e.base_rows, e.delta.clone())));
    let mut rows = None;
    if let Some((generation, head, base_tail, base, base_rows, delta)) = cached {
        if (head, base_tail) == (p.head, p.tail) {
            return vec![base];
        }
        if reuse && generation == meta.generation && head == p.head && between(head, base_tail, p.tail) {
            if let Some((_, seg)) = delta.filter(|d| d.0 == p.tail) {
                return vec![base, seg];
            }
            let appended = crate::pending::read_pending(rel, &PendingRef { head: base_tail, tail: p.tail, rows: 0, bytes: 0 });
            if appended.len() as u64 <= base_rows {
                PENDING_DELTA_BUILDS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let (seg, _) = build_pending(rel, meta, appended);
                PENDING.with(|c| {
                    if let Some(e) = c.borrow_mut().get_mut(&key) {
                        e.delta = Some((p.tail, seg.clone()));
                    }
                });
                return vec![base, seg];
            }
            // the base rebuilt over every row: the base's rows read again, the appended ones not
            let mut all = crate::pending::read_pending(rel, &PendingRef { head: p.head, tail: base_tail, rows: 0, bytes: 0 });
            all.extend(appended);
            rows = Some(all);
        }
    }
    PENDING_BUILDS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let (base, base_rows) = build_pending(rel, meta, rows.unwrap_or_else(|| crate::pending::read_pending(rel, p)));
    PENDING.with(|c| c.borrow_mut().insert(key, PendingCache { generation: meta.generation, head: p.head, base_tail: p.tail, base: base.clone(), base_rows, delta: None }));
    vec![base]
}

pub(crate) struct View {
    pub(crate) generation: u64,
    pub(crate) incarnation: u64,
    pub(crate) options: IndexOptions,
    pub(crate) entries: Vec<SegmentEntry>,
    pub(crate) parts: Vec<Part>,
    /// The pending rows' segments: none, one, or with `bitbm25.enable_pending_reuse` a base and
    /// the rows appended since (A8).
    pub(crate) pending: Vec<Segment>,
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
        parts.extend(self.pending.iter().map(|s| Part::new(s.clone(), None)));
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

/// Pending delta segments built (`bitbm25.enable_pending_reuse`, A8; for tests).
pub(crate) static PENDING_DELTA_BUILDS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The index's segments alone, and how many (the planner's statistics: the pending rows' segment
/// is never built for them).
pub(crate) fn segment_parts(rel: &PgRelation) -> (Vec<Part>, u64) {
    let v = open(rel, false, Build::WaitForBuilder);
    let n = v.parts.len() as u64;
    (v.parts, n)
}

/// The index's segments alone, each with its live rows (the planner's pruning estimate,
/// execution-scale spec §5).
pub(crate) fn segment_rows(rel: &PgRelation) -> Vec<(u64, Segment)> {
    let v = open(rel, false, Build::WaitForBuilder);
    v.entries.iter().zip(v.parts).map(|(e, p)| (e.rows - e.excluded, p.segment)).collect()
}

pub(crate) fn open_view(rel: &PgRelation) -> View {
    open(rel, true, Build::WaitForBuilder)
}

/// The view a VACUUM opens: a cache file missing it builds itself, never waiting for another
/// backend's build nor making one wait for its own (`Build::Alone`).
pub(crate) fn open_view_for_vacuum(rel: &PgRelation) -> View {
    open(rel, true, Build::Alone)
}

/// Whether `v` still reads as the index does: the metapage's incarnation, generation and pending
/// list are as they were when `v` was opened (a rescan keeps its view while they are).
pub(crate) fn current(rel: &PgRelation, v: &View) -> bool {
    let m = read_meta(rel);
    (m.incarnation, m.generation, (m.pending.head, m.pending.tail)) == (v.incarnation, v.generation, v.pending_at)
}

/// Where a parallel scan's pending part comes from (R13).
pub(crate) enum PendingSource<'a> {
    /// The leader's view had no pending rows.
    None,
    /// The part's bytes, built by the leader (`pending_bytes`), where it put them.
    Bytes(&'a [u8]),
    /// The list's entries between the leader's head and tail, built by the part's claimant
    /// (`pending_from_entries`).
    Entries(PendingRef),
}

/// The pending rows from `r.head` to `r.tail`, under `desc`, as segment bytes (a parallel scan's
/// leader's, `Builder::write_to`); empty when there are none.
pub(crate) fn pending_bytes(rel: &PgRelation, r: &PendingRef, desc: &crate::descriptor::Descriptor) -> Vec<u8> {
    let rows = crate::pending::read_pending_under(rel, r, desc);
    let mut out = Vec::new();
    if !rows.is_empty() {
        pending_builder(desc, rows).write_to(&mut out).unwrap_or_else(raise);
    }
    out
}

/// The pending part a parallel scan's claimant builds from the list (R13).
pub(crate) fn pending_from_entries(rel: &PgRelation, r: &PendingRef, desc: &crate::descriptor::Descriptor) -> Segment {
    PENDING_BUILDS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    pending_builder(desc, crate::pending::read_pending_under(rel, r, desc)).finish().unwrap_or_else(raise)
}

/// Bytes in memory aligned to 8 (as `Segment::from_bytes` takes them).
struct Aligned(Vec<u64>, usize);

impl AsRef<[u8]> for Aligned {
    fn as_ref(&self) -> &[u8] {
        // SAFETY: the Vec's first `len` bytes, initialized by `segment_from_bytes`.
        unsafe { std::slice::from_raw_parts(self.0.as_ptr().cast(), self.1) }
    }
}

/// A segment from bytes another process wrote (a copy: it outlives the bytes).
pub(crate) fn segment_from_bytes(b: &[u8]) -> Segment {
    let mut words = vec![0u64; b.len().div_ceil(8)];
    // SAFETY: `words` holds at least `b.len()` bytes.
    unsafe { std::ptr::copy_nonoverlapping(b.as_ptr(), words.as_mut_ptr().cast::<u8>(), b.len()) };
    Segment::from_bytes(std::sync::Arc::new(Aligned(words, b.len()))).unwrap_or_else(raise)
}

/// The leader's view as a parallel scan's participant opens it (R13): exactly `entries`' segments
/// and exclusions (cached ones reused) under the leader's descriptor, never the metapage, so a
/// merge or flush committed since changes none of its parts (their chains stay readable until no
/// snapshot that could read them is open); the pending rows from bytes. With
/// `PendingSource::Entries` the claimant of the pending part builds it (`pending` stays empty).
pub(crate) fn open_entries(rel: &PgRelation, incarnation: u64, generation: u64, desc: std::sync::Arc<crate::descriptor::Descriptor>, entries: Vec<SegmentEntry>, pending: PendingSource<'_>) -> View {
    if entries.iter().any(|e| !bitbm25::SEGMENT_FORMATS.contains(&e.format_version)) {
        reindex_needed();
    }
    // SAFETY: an open relation's locator.
    let l = unsafe { (*rel.as_ptr()).rd_locator };
    let key = |id: u64| (l.spcOid.to_u32(), l.dbOid.to_u32(), l.relNumber.to_u32(), incarnation, id);
    let parts = entries.iter().map(|e| segment_part(rel, incarnation, e, &key, Build::WaitForBuilder)).collect();
    let pending = match pending {
        PendingSource::Bytes(b) => vec![segment_from_bytes(b)],
        PendingSource::None | PendingSource::Entries(_) => Vec::new(),
    };
    let options = from_relation(rel);
    View { generation, incarnation, options, entries, parts, pending, pending_at: Default::default(), desc }
}

/// Entry `e`'s segment and exclusion as a part, from the backend's caches or read (and cached).
fn segment_part(rel: &PgRelation, incarnation: u64, e: &SegmentEntry, key: &impl Fn(u64) -> Key, how: Build) -> Part {
    let seg = SEGMENTS.with(|c| c.borrow().get(&key(e.chain.chain_id)).cloned()).unwrap_or_else(|| {
        let s = cache::ensure(rel, incarnation, e, how);
        SEGMENTS.with(|c| c.borrow_mut().insert(key(e.chain.chain_id), s.clone()));
        #[cfg(feature = "measure")]
        measured::mapped(key(e.chain.chain_id), cache::segment_path(rel, incarnation, e));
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
}

fn open(rel: &PgRelation, with_pending: bool, how: Build) -> View {
    let meta = read_meta(rel);
    let desc = crate::descriptor::read_descriptor(rel, &meta); // refuses another analysis version
    let m = read_manifest(rel, &meta);
    if m.segments.iter().any(|e| !bitbm25::SEGMENT_FORMATS.contains(&e.format_version)) {
        reindex_needed();
    }
    // SAFETY: an open relation's locator.
    let l = unsafe { (*rel.as_ptr()).rd_locator };
    let key = |id: u64| (l.spcOid.to_u32(), l.dbOid.to_u32(), l.relNumber.to_u32(), meta.incarnation, id);
    let parts: Vec<Part> = m.segments.iter().map(|e| segment_part(rel, meta.incarnation, e, &key, how)).collect();
    // forget what this index no longer uses
    let live: std::collections::HashSet<u64> = m.segments.iter().flat_map(|e| [Some(e.chain.chain_id), e.exclusion.map(|c| c.chain_id)]).flatten().collect();
    let mine = |k: &Key| (k.0, k.1, k.2) == (l.spcOid.to_u32(), l.dbOid.to_u32(), l.relNumber.to_u32());
    SEGMENTS.with(|c| c.borrow_mut().retain(|k, _| !mine(k) || (k.3 == meta.incarnation && live.contains(&k.4))));
    EXCLUSIONS.with(|c| c.borrow_mut().retain(|k, _| !mine(k) || (k.3 == meta.incarnation && live.contains(&k.4))));
    PENDING.with(|c| c.borrow_mut().retain(|k, _| !mine(k) || k.3 == meta.incarnation));
    crate::scan::cost::forget_segments((l.spcOid.to_u32(), l.dbOid.to_u32(), l.relNumber.to_u32()), meta.incarnation, meta.generation);
    let options = from_relation(rel);
    let pending = if with_pending { pending_segments(rel, &meta, key(0)) } else { Vec::new() };
    let keep: Vec<_> = m.segments.iter().map(|e| cache::segment_path(rel, meta.incarnation, e)).collect();
    cache::sweep(rel, meta.incarnation, &keep, false);
    View { generation: meta.generation, incarnation: meta.incarnation, options, entries: m.segments, parts, pending, pending_at: (meta.pending.head, meta.pending.tail), desc }
}

/// What measurement builds read of this backend's caches (`measure_mappings`,
/// `measure_pending_peaks`, `measure_single_reference`); nothing here changes them.
#[cfg(feature = "measure")]
pub(crate) mod measured {
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::path::PathBuf;

    use bitbm25::Segment;
    use pgrx::PgRelation;

    use super::{build_pending, Key, EXCLUSIONS, PENDING, SEGMENTS};
    use crate::page::meta::{read_meta, PendingPos};

    thread_local! {
        /// Each mapped segment's cache file and its length when it was mapped.
        static PATHS: RefCell<HashMap<Key, (PathBuf, u64)>> = RefCell::new(HashMap::new());
    }

    pub(crate) fn mapped(key: Key, path: PathBuf) {
        let len = std::fs::metadata(&path).map_or(0, |m| m.len());
        PATHS.with(|p| p.borrow_mut().insert(key, (path, len)));
    }

    fn mine(rel: &PgRelation) -> impl Fn(&Key) -> bool {
        // SAFETY: an open relation's locator.
        let l = unsafe { (*rel.as_ptr()).rd_locator };
        move |k: &Key| (k.0, k.1, k.2) == (l.spcOid.to_u32(), l.dbOid.to_u32(), l.relNumber.to_u32())
    }

    /// This backend's segment and exclusion slots for `rel`, the bytes of the segments' files as
    /// they were mapped, and how many of those files are no longer at their path.
    pub(crate) fn mappings(rel: &PgRelation) -> (i64, i64, i64) {
        let mine = mine(rel);
        let keys: Vec<Key> = SEGMENTS.with(|c| c.borrow().keys().filter(|k| mine(k)).copied().collect());
        let exclusions = EXCLUSIONS.with(|c| c.borrow().keys().filter(|k| mine(k)).count());
        PATHS.with(|p| {
            let mut p = p.borrow_mut();
            p.retain(|k, _| !mine(k) || keys.contains(k));
            let (mut bytes, mut unlinked) = (0, 0);
            for k in &keys {
                if let Some((path, len)) = p.get(k) {
                    bytes += *len as i64;
                    unlinked += i64::from(!path.exists());
                }
            }
            ((keys.len() + exclusions) as i64, bytes, unlinked)
        })
    }

    /// The bytes `write_to` would write for this backend's pending segments of `rel` (its base
    /// and delta), if it holds any.
    pub(crate) fn pending_len(rel: &PgRelation) -> Option<i64> {
        let mine = mine(rel);
        PENDING.with(|c| {
            let c = c.borrow();
            let e = c.iter().find(|(k, _)| mine(k)).map(|(_, e)| e)?;
            Some((e.base.info().bytes + e.delta.as_ref().map_or(0, |d| d.1.info().bytes)) as i64)
        })
    }

    /// A pending position as one int8, `ordinal << 16 | offset`, as head's `view::position_key`
    /// gives it (`measure_manifest_state`'s head and tail, `measure_single_reference`'s arguments).
    pub(crate) fn position_key(p: PendingPos) -> i64 {
        i64::from(p.ordinal) << 16 | i64::from(p.offset)
    }

    /// The pending rows from `head` to `tail` as one segment, built as a backend with no cache of
    /// the index builds them, if the metapage's generation and list are still those (positions
    /// as `position_key` gives them, -1 the list's own); the segment is the caller's to drop.
    pub(crate) fn single(rel: &PgRelation, generation: i64, head: i64, tail: i64) -> Option<Segment> {
        let meta = read_meta(rel);
        let at = |p: PendingPos, want: i64| want == -1 || want == position_key(p);
        if (generation != -1 && generation as u64 != meta.generation) || !at(meta.pending.head, head) || !at(meta.pending.tail, tail) {
            return None;
        }
        let rows = crate::pending::read_pending(rel, &meta.pending);
        Some(build_pending(rel, &meta, rows).0)
    }
}
