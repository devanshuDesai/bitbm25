//! A backend's view of an index (spec "Per-backend cache"): its segments (mapped cache files) and
//! exclusions as engine parts, cached across scans by relation, incarnation and chain id, and
//! re-read from the metapage at every scan.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

use bitbm25::{Exclusion, Part, Segment};
use pgrx::prelude::*;
use pgrx::PgRelation;

use crate::cache::{self, Build};
use crate::descriptor::Descriptor;
use crate::options::{from_relation, IndexOptions};
use crate::page::chain::{read_chain, stamp_mismatch_error_in};
use crate::page::manifest::{read_manifest, SegmentEntry};
use crate::page::meta::{read_meta, PendingPos, PendingRef};
use crate::page::stamp::Kind;
use crate::pending::{Capture, PendingRow};

type Key = (u32, u32, u32, u64, u64); // tablespace, database, relfilenumber, incarnation, chain id

thread_local! {
    static SEGMENTS: RefCell<HashMap<Key, Segment>> = RefCell::new(HashMap::new());
    static EXCLUSIONS: RefCell<HashMap<Key, Exclusion>> = RefCell::new(HashMap::new());
    /// Each index's pending rows as segments (the key's chain id is 0, the pending list's).
    static PENDING: RefCell<HashMap<Key, PendingCache>> = RefCell::new(HashMap::new());
}

/// An index's pending rows as in-memory segments (A8, ruling R12): `base` built from the list's
/// `head` to `base_tail`, and with `bitbm25.enable_pending_reuse` a `delta` from `base_tail` to a
/// later tail (its rows), so rows appended since are built alone. `at` is the (incarnation,
/// generation) it was last validated at: R16's revisit window counts from there.
struct PendingCache {
    at: (u64, u64),
    head: PendingPos,
    base_tail: PendingPos,
    base: Segment,
    base_rows: u64,
    delta: Option<(PendingPos, Segment)>,
}

/// Whether cached pending positions can still be compared with the list's (R16).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Validity {
    /// The incarnation and generation are the cache's: the head hasn't moved, the list only grew.
    Same,
    /// The generation moved, inside the revisit window: every compared position lies within 2^31
    /// pages of the cached head, so `PendingPos::serial_cmp` orders them.
    Moved,
    /// Past the window, an older generation, or another incarnation: the cache is dropped.
    Expired,
}

/// Fewer pages than this apart, two positions' ordinals compare by serial-number arithmetic.
const WINDOW: u128 = 1 << 31;

/// R16's rule for a cache validated at `cached` (incarnation, generation), the metapage now at
/// `now` (incarnation, generation, blocks B′). Unchanged: `Same`, at any size (the fast path).
/// Moved from g to g′ > g: every compared position lies within (g′ − g + 1) × B′ pages of the
/// cached head (each flush moves the head at most B′, and the list spans fewer than B′), so
/// `Moved` while that is below 2^31, computed in u128.
pub(crate) fn cache_validity(cached: (u64, u64), now: (u64, u64, u32)) -> Validity {
    let ((incarnation, generation), (incarnation_now, generation_now, blocks)) = (cached, now);
    if incarnation != incarnation_now || generation_now < generation {
        return Validity::Expired;
    }
    if generation_now == generation {
        return Validity::Same;
    }
    if (u128::from(generation_now - generation) + 1) * u128::from(blocks) < WINDOW {
        Validity::Moved
    } else {
        Validity::Expired
    }
}

/// R16's in-progress rule for a range read under `capture`: true when it stands. `now` (the
/// metapage's incarnation, generation and blocks after the read) is asked only for a capture that
/// began in recovery: on a primary the read's snapshot holds back every reuse of its pages. With
/// the incarnation and generation unchanged no page of the range can have been reused (only a
/// swap retires or recycles one), at any size. Advanced by d: a reused page can carry the expected
/// ordinal again only after 2^32 appends, and fewer than (d + 1) × B were appended since the
/// capture, so the range stands while that is below 2^31, computed in u128.
fn range_stands(capture: &Capture, now: impl FnOnce() -> (u64, u64, u32)) -> bool {
    if !capture.began_in_recovery {
        return true;
    }
    let (incarnation, generation, blocks) = now();
    if incarnation != capture.incarnation || generation < capture.generation {
        return false;
    }
    generation == capture.generation || (u128::from(generation - capture.generation) + 1) * u128::from(blocks) < WINDOW
}

/// The block count R16's rules take: the metapage's, or in test builds
/// `bitbm25.test_validity_blocks` when set.
fn validity_blocks(blocks: u32) -> u32 {
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
    if let Some(b) = crate::mutations::TEST_VALIDITY_BLOCKS.get() {
        crate::mutations::mark("bitbm25-mutation:test_validity_blocks");
        let text = b.to_string_lossy();
        if !text.is_empty() {
            return text.parse::<u64>().ok().and_then(|b| u32::try_from(b).ok()).unwrap_or_else(|| {
                crate::diag::Diag::new("invalid-input", PgSqlErrorCode::ERRCODE_INVALID_PARAMETER_VALUE, format!("bitbm25.test_validity_blocks is {text:?}, not a block count below 2^32")).hint("Set a decimal below 2^32, or '' for the metapage's.").raise()
            });
        }
    }
    blocks
}

/// R16's in-progress check, after a range of the pending list was read under `capture`: a read
/// that began in recovery re-reads the metapage, and raises `replica-page-reused` (40001, as a
/// stamp mismatch does) when replay could have reused a page of the range meanwhile.
pub(crate) fn accept_range(rel: &PgRelation, capture: &Capture) {
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
    if crate::mutations::TEST_SKIP_COMPLETION_CHECK.get() {
        crate::mutations::mark("bitbm25-mutation:test_skip_completion_check");
        return;
    }
    let now = || {
        let m = read_meta(rel);
        (m.incarnation, m.generation, validity_blocks(m.blocks))
    };
    if !range_stands(capture, now) {
        crate::diag::Diag::new("replica-page-reused", PgSqlErrorCode::ERRCODE_T_R_SERIALIZATION_FAILURE, "replay may have reused pages this query was reading; retry")
            .detail(format!("The query read the index's pending rows at generation {}; replay has moved it too far since.", capture.generation))
            .hint("Run the statement again.")
            .raise();
    }
}

/// The pending rows from `r.head` to `r.tail` as a segment, built with the analyzer and params
/// the index was built with like any other; and how many.
fn build_pending(rel: &PgRelation, desc: &Arc<Descriptor>, rows: Vec<PendingRow>) -> (Segment, u64) {
    #[cfg(feature = "measure")]
    let started = std::time::Instant::now();
    let n = rows.len() as u64;
    let seg = pending_builder(rel, desc, rows).finish().unwrap_or_else(raise);
    #[cfg(feature = "measure")]
    crate::measure::BUILD_US.fetch_add(started.elapsed().as_micros() as u64, std::sync::atomic::Ordering::Relaxed);
    (seg, n)
}

fn raise<T>(e: std::io::Error) -> T {
    crate::diag::raise_engine(e, crate::diag::EngineAt::Other)
}

/// A builder holding `rows`, under `desc`.
fn pending_builder(rel: &PgRelation, desc: &Arc<Descriptor>, rows: Vec<PendingRow>) -> bitbm25::Builder {
    let mut b = desc.builder();
    for r in &rows {
        crate::pending::add_pending(rel, desc, &mut b, r);
        pgrx::check_for_interrupts();
    }
    b
}

/// The pending rows as in-memory segments. The cache is validated first (R16): expired, it is
/// dropped; otherwise, while its head is the list's, it is dated now. The one built for the list's
/// head and tail is reused while neither moves (entries are only ever appended between), in both
/// modes, whether the generation is the same or moved inside the window (an exclusion swap or a
/// merge moves it, leaving the list as it was). With `bitbm25.enable_pending_reuse`, after
/// appends, that one and the rows appended since as a second (R12: while the list's head is the
/// cache's and its base's tail lies on the list, the delta read from that tail; a delta larger
/// than its base has the base rebuilt over every row instead).
fn pending_segments(rel: &PgRelation, meta: &crate::page::meta::Meta, desc: &Arc<Descriptor>, capture: Capture, key: Key) -> Vec<Segment> {
    let p = &meta.pending;
    let read = |r: &PendingRef| crate::pending::read_pending_under(rel, r, desc, capture);
    if p.head == p.tail {
        PENDING.with(|c| c.borrow_mut().remove(&key));
        return Vec::new();
    }
    let now = (meta.incarnation, meta.generation, validity_blocks(meta.blocks));
    let cached = PENDING.with(|c| {
        let mut c = c.borrow_mut();
        let e = c.get_mut(&key)?;
        if cache_validity(e.at, now) == Validity::Expired {
            c.remove(&key);
            PENDING_EXPIRED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return None;
        }
        // dated only while its head is the list's, when its positions lie on the list now: a
        // rebuild that then fails leaves it as it was, its window counting from its last good date
        if e.head == p.head {
            e.at = (meta.incarnation, meta.generation);
        }
        Some((e.head, e.base_tail, e.base.clone(), e.base_rows, e.delta.clone()))
    });
    let mut rows = None;
    if let Some((head, base_tail, base, base_rows, delta)) = cached {
        if (head, base_tail) == (p.head, p.tail) {
            return vec![base];
        }
        if crate::scale::ENABLE_PENDING_REUSE.get() && head == p.head && base_tail.serial_cmp(&p.tail).is_le() {
            if let Some((_, seg)) = delta.filter(|d| d.0 == p.tail) {
                return vec![base, seg];
            }
            let appended = read(&PendingRef { head: base_tail, tail: p.tail, rows: 0, bytes: 0 });
            if appended.len() as u64 <= base_rows {
                PENDING_DELTA_BUILDS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let (seg, _) = build_pending(rel, desc, appended);
                PENDING.with(|c| {
                    if let Some(e) = c.borrow_mut().get_mut(&key) {
                        e.delta = Some((p.tail, seg.clone()));
                    }
                });
                return vec![base, seg];
            }
            // the base rebuilt over every row: the base's rows read again, the appended ones not
            let mut all = read(&PendingRef { head: p.head, tail: base_tail, rows: 0, bytes: 0 });
            all.extend(appended);
            rows = Some(all);
        }
    }
    PENDING_BUILDS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let (base, base_rows) = build_pending(rel, desc, rows.unwrap_or_else(|| read(p)));
    PENDING.with(|c| c.borrow_mut().insert(key, PendingCache { at: (meta.incarnation, meta.generation), head: p.head, base_tail: p.tail, base: base.clone(), base_rows, delta: None }));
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
    pub(crate) desc: Arc<Descriptor>,
    /// The metapage as the view read it: what its pending rows are decoded under.
    pub(crate) capture: Capture,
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
#[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
pub(crate) fn forget(index: &PgRelation) {
    // SAFETY: an open relation's locator.
    let l = unsafe { (*index.as_ptr()).rd_locator };
    let mine = |k: &Key| (k.0, k.1, k.2) == (l.spcOid.to_u32(), l.dbOid.to_u32(), l.relNumber.to_u32());
    SEGMENTS.with(|c| c.borrow_mut().retain(|k, _| !mine(k)));
    EXCLUSIONS.with(|c| c.borrow_mut().retain(|k, _| !mine(k)));
    PENDING.with(|c| c.borrow_mut().retain(|k, _| !mine(k)));
}

#[cfg(test)]
mod rule_tests {
    use super::*;
    use Validity::{Expired, Moved, Same};

    const I: u64 = 3;

    /// R16's cache rule: the fast path at any size, the window's edges, and the expiries.
    #[test]
    fn cache_validity_rule() {
        for b in [100u32, 1 << 21, 1 << 31] {
            assert_eq!(cache_validity((I, 50), (I, 50, b)), Same, "B = {b}");
        }
        assert_eq!(cache_validity((I, 50), (I, 50 + 1_022, 1 << 21)), Moved);
        assert_eq!(cache_validity((I, 50), (I, 50 + 1_023, 1 << 21)), Expired);
        assert_eq!(cache_validity((I, 50), (I, 50 + 21_474_835, 100)), Moved);
        assert_eq!(cache_validity((I, 50), (I, 50 + 21_474_836, 100)), Expired);
        assert_eq!(cache_validity((I, 50), (I, 51, 1 << 31)), Expired);
        assert_eq!(cache_validity((I, 50), (I, 49, 100)), Expired, "an older generation");
        assert_eq!(cache_validity((I, 50), (I + 1, 50, 100)), Expired, "another incarnation");
        assert_eq!(cache_validity((I, 0), (I, u64::MAX, u32::MAX)), Expired, "no overflow");
    }

    fn cap(generation: u64, began_in_recovery: bool) -> Capture {
        Capture { incarnation: I, generation, blocks: 10, began_in_recovery }
    }

    /// R16's in-progress rule, checked in u128.
    #[test]
    fn accept_range_rule() {
        let c = cap(50, true);
        assert!(range_stands(&c, || (I, 50, 1 << 31)));
        assert!(range_stands(&c, || (I, 50, u32::MAX)));
        assert!(range_stands(&c, || (I, 51, (1 << 30) - 1)));
        assert!(!range_stands(&c, || (I, 51, 1 << 30)));
        assert!(!range_stands(&cap(0, true), || (I, 1 << 63, u32::MAX)), "d = 2^63, no overflow");
        assert!(!range_stands(&cap(0, true), || (I, u64::MAX, u32::MAX)), "d = 2^64 - 1, no overflow");
        assert!(!range_stands(&c, || (I, 49, 10)), "a generation below the capture's");
        assert!(!range_stands(&c, || (I + 1, 50, 10)), "another incarnation");
        assert!(range_stands(&cap(50, false), || panic!("a capture made on a primary reads no metapage")));
    }
}

/// Reads of the impure columns (for tests).
pub(crate) static IMPURE_READS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Pending segments built from the pending list (for tests).
pub(crate) static PENDING_BUILDS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Pending caches dropped past R16's revisit window (every build: Task 3, P23).
pub(crate) static PENDING_EXPIRED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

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
pub(crate) fn pending_bytes(rel: &PgRelation, r: &PendingRef, desc: &Arc<Descriptor>, capture: Capture) -> Vec<u8> {
    let rows = crate::pending::read_pending_under(rel, r, desc, capture);
    let mut out = Vec::new();
    if !rows.is_empty() {
        pending_builder(rel, desc, rows).write_to(&mut out).unwrap_or_else(raise);
    }
    out
}

/// The pending part a parallel scan's claimant builds from the list (R13).
pub(crate) fn pending_from_entries(rel: &PgRelation, r: &PendingRef, desc: &Arc<Descriptor>, capture: Capture) -> Segment {
    PENDING_BUILDS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    pending_builder(rel, desc, crate::pending::read_pending_under(rel, r, desc, capture)).finish().unwrap_or_else(raise)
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
pub(crate) fn open_entries(rel: &PgRelation, capture: Capture, desc: Arc<Descriptor>, entries: Vec<SegmentEntry>, pending: PendingSource<'_>) -> View {
    let (incarnation, generation) = (capture.incarnation, capture.generation);
    if entries.iter().any(|e| !bitbm25::SEGMENT_FORMATS.contains(&e.format_version)) {
        reindex_needed();
    }
    // SAFETY: an open relation's locator.
    let l = unsafe { (*rel.as_ptr()).rd_locator };
    let key = |id: u64| (l.spcOid.to_u32(), l.dbOid.to_u32(), l.relNumber.to_u32(), incarnation, id);
    let parts = entries.iter().map(|e| segment_part(rel, &capture, e, &key, Build::WaitForBuilder)).collect();
    let pending = match pending {
        PendingSource::Bytes(b) => vec![segment_from_bytes(b)],
        PendingSource::None | PendingSource::Entries(_) => Vec::new(),
    };
    let options = from_relation(rel);
    View { generation, incarnation, options, entries, parts, pending, pending_at: Default::default(), desc, capture }
}

/// Entry `e`'s segment and exclusion as a part, from the backend's caches or read (and cached).
/// A page that isn't what its chain says is replay's reuse (40001) when the capture began in
/// recovery, as on the pending list (R16, C4).
fn segment_part(rel: &PgRelation, capture: &Capture, e: &SegmentEntry, key: &impl Fn(u64) -> Key, how: Build) -> Part {
    let blocks = capture.blocks;
    let seg = SEGMENTS.with(|c| c.borrow().get(&key(e.chain.chain_id)).cloned()).unwrap_or_else(|| {
        let s = cache::ensure(rel, capture.incarnation, blocks, capture.began_in_recovery, e, how);
        SEGMENTS.with(|c| c.borrow_mut().insert(key(e.chain.chain_id), s.clone()));
        s
    });
    let ex = e.exclusion.map(|c| {
        EXCLUSIONS.with(|x| x.borrow().get(&key(c.chain_id)).cloned()).unwrap_or_else(|| {
            let bytes = read_chain(rel, &c, Kind::Exclusion, blocks).unwrap_or_else(|err| stamp_mismatch_error_in(err, capture.began_in_recovery));
            let ex = seg.exclusion_from_bytes(bytes.as_ref()).unwrap_or_else(|err| crate::diag::raise_engine(err, crate::diag::EngineAt::Other));
            EXCLUSIONS.with(|x| x.borrow_mut().insert(key(c.chain_id), ex.clone()));
            ex
        })
    });
    Part::new(seg, ex)
}

fn open(rel: &PgRelation, with_pending: bool, how: Build) -> View {
    let (meta, capture) = Capture::read(rel);
    let desc = crate::descriptor::read_descriptor(rel, &meta); // refuses another analysis version
    let m = read_manifest(rel, &meta);
    if m.segments.iter().any(|e| !bitbm25::SEGMENT_FORMATS.contains(&e.format_version)) {
        reindex_needed();
    }
    // SAFETY: an open relation's locator.
    let l = unsafe { (*rel.as_ptr()).rd_locator };
    let key = |id: u64| (l.spcOid.to_u32(), l.dbOid.to_u32(), l.relNumber.to_u32(), meta.incarnation, id);
    let parts: Vec<Part> = m.segments.iter().map(|e| segment_part(rel, &capture, e, &key, how)).collect();
    // forget what this index no longer uses
    let live: std::collections::HashSet<u64> = m.segments.iter().flat_map(|e| [Some(e.chain.chain_id), e.exclusion.map(|c| c.chain_id)]).flatten().collect();
    let mine = |k: &Key| (k.0, k.1, k.2) == (l.spcOid.to_u32(), l.dbOid.to_u32(), l.relNumber.to_u32());
    SEGMENTS.with(|c| c.borrow_mut().retain(|k, _| !mine(k) || (k.3 == meta.incarnation && live.contains(&k.4))));
    EXCLUSIONS.with(|c| c.borrow_mut().retain(|k, _| !mine(k) || (k.3 == meta.incarnation && live.contains(&k.4))));
    PENDING.with(|c| c.borrow_mut().retain(|k, _| !mine(k) || k.3 == meta.incarnation));
    crate::scan::cost::forget_segments((l.spcOid.to_u32(), l.dbOid.to_u32(), l.relNumber.to_u32()), meta.incarnation, meta.generation);
    let options = from_relation(rel);
    let pending = if with_pending { pending_segments(rel, &meta, &desc, capture, key(0)) } else { Vec::new() };
    let keep: Vec<_> = m.segments.iter().map(|e| cache::segment_path(rel, meta.incarnation, e)).collect();
    cache::sweep(rel, meta.incarnation, &keep, false);
    View { generation: meta.generation, incarnation: meta.incarnation, options, entries: m.segments, parts, pending, pending_at: (meta.pending.head, meta.pending.tail), desc, capture }
}
