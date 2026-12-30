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
use crate::page::chain::{read_chain, stamp_mismatch_error_in, Mismatch, ReadError};
use crate::page::alloc::Runs;
use crate::page::manifest::{try_read_manifest, SegmentEntry};
use crate::page::meta::{read_meta, Meta, PendingPos, PendingRef};
use crate::page::reread;
use crate::page::stamp::Kind;
use crate::pending::{Capture, PendingRow};

type Key = (u32, u32, u32, u64, u64); // tablespace, database, relfilenumber, incarnation, chain id

/// A mapped segment as this backend keeps it: the mapping, whether its bytes were checksummed
/// against the entry (R31: maintenance uses only such), and the token the slot got when the
/// mapping was put in it (a counter, so a slot mapped again is told apart).
#[derive(Clone)]
struct Slot {
    seg: Segment,
    verified: bool,
    token: u64,
    /// The mapped file's (device, inode) when it was mapped, and its path (measure builds: I18's
    /// unlinked mappings).
    #[cfg(feature = "measure")]
    file: Option<(cache::FileId, std::path::PathBuf)>,
}

thread_local! {
    static SEGMENTS: RefCell<HashMap<Key, Slot>> = RefCell::new(HashMap::new());
    static TOKENS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static EXCLUSIONS: RefCell<HashMap<Key, Exclusion>> = RefCell::new(HashMap::new());
    /// Each index's segment list, by the index: one, replaced when a query reads another.
    static LISTS: RefCell<HashMap<pg_sys::Oid, SegmentList>> = RefCell::new(HashMap::new());
    /// Each index's pending rows as segments (the key's chain id is 0, the pending list's).
    static PENDING: RefCell<HashMap<Key, PendingCache>> = RefCell::new(HashMap::new());
    /// The slots the inserter's planning put (`put_verified`), by index: dropped when the
    /// backend stops keeping that index's rejections (`drop_planner_slots`, G4), or when the
    /// index's locator is no longer theirs (`prune_slots_at`, H3).
    static PLANNER: RefCell<HashMap<pg_sys::Oid, std::collections::HashSet<Key>>> = RefCell::new(HashMap::new());
    /// The indexes this backend cached something of, each with its storage then: two entries for one
    /// that has moved, until the older is let go (`forget_gone`).
    static STORAGE: RefCell<std::collections::HashSet<(pg_sys::Oid, Locator)>> = RefCell::new(std::collections::HashSet::new());
    /// How many `pg_class` invalidations this backend has had since it registered for them, and how
    /// many it had when `forget_gone` last looked every index up (None: never).
    static CLASS_CHANGES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static CLASS_CHECKED: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
    static CLASS_CALLBACK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[pg_guard]
unsafe extern "C-unwind" fn class_invalidated(_arg: pg_sys::Datum, _cacheid: std::ffi::c_int, _hash: u32) {
    CLASS_CHANGES.with(|c| c.set(c.get().wrapping_add(1)));
}

/// The segments an index's manifest lists, as this backend last read them for a query, and where:
/// the index's locator, and its metapage's incarnation and generation. Every swap raises the
/// generation in the metapage update that publishes its manifest (`manifest::swap_then`, the one
/// place that does), so while the metapage says the same the manifest is the one read, and a query
/// takes its segments from here: nothing walked, decoded or checked (C11), nothing to prune. Only
/// queries do: VACUUM, every writer, an inserter's planning, `verify` and the inspection functions
/// read the pages, and check what they read, each time. So a manifest page damaged after a backend
/// read it is seen at that backend's next read of it, as damage to a mapped cache file's segment is.
struct SegmentList {
    at: (Locator, u64, u64),
    /// Without their pages (`SegmentEntry::pages`), which no query reads.
    entries: Arc<Vec<SegmentEntry>>,
}

/// A relation's storage: its tablespace, database and relfilenumber.
pub(crate) type Locator = (u32, u32, u32);

pub(crate) fn locator(rel: &PgRelation) -> Locator {
    // SAFETY: an open relation's locator.
    let l = unsafe { (*rel.as_ptr()).rd_locator };
    (l.spcOid.to_u32(), l.dbOid.to_u32(), l.relNumber.to_u32())
}

/// Notes that this backend caches something of the index `rel` under its storage, and lets go of what
/// its caches hold under storage that no index it noted has any more: a dropped index's, or what one
/// had before a REINDEX. Those caches are keyed by storage, so nothing else would find it. Called where
/// a backend reads an index's descriptor, which it does before it caches anything else of the index,
/// whether it plans, searches, inserts or vacuums, so what gone indexes leave never adds up; and where
/// a query reads a manifest, for a backend that keeps to the indexes it knows. (The inserter's
/// planning keeps its own lists for the last few indexes it planned: `drop_planner_slots`.)
///
/// Every index noted is looked up only if `pg_class` changed since the last time, as a DROP or new
/// storage changes it: so the first use of each of many partitions doesn't look up all the others.
pub(crate) fn forget_gone(rel: &PgRelation) {
    if !CLASS_CALLBACK.with(|c| c.replace(true)) {
        // SAFETY: registered once per backend; the callback only counts.
        unsafe { pg_sys::CacheRegisterSyscacheCallback(pg_sys::SysCacheIdentifier::RELOID as i32, Some(class_invalidated), pg_sys::Datum::from(0)) };
    }
    let this = (rel.oid(), locator(rel));
    // read before the lookups: a change that arrives during them is looked at next time
    let changes = CLASS_CHANGES.with(|c| c.get());
    if CLASS_CHECKED.with(|c| c.get()) != Some(changes) {
        forget_all_gone(this);
        CLASS_CHECKED.with(|c| c.set(Some(changes)));
    }
    STORAGE.with(|s| s.borrow_mut().insert(this));
}

/// `forget_gone`'s pass over the noted indexes but `this`, which is open and so has its storage.
fn forget_all_gone(this: (pg_sys::Oid, Locator)) {
    let held: Vec<(pg_sys::Oid, Locator)> = STORAGE.with(|s| s.borrow().iter().filter(|h| **h != this).copied().collect());
    // looked up with nothing borrowed: a lookup can raise
    let gone: Vec<(pg_sys::Oid, Locator)> = held.into_iter().filter(|&(oid, at)| relfilenumber(oid) != Some(at.2)).collect();
    if !gone.is_empty() {
        let at: std::collections::HashSet<Locator> = gone.iter().map(|g| g.1).collect();
        let kept = |k: &Key| !at.contains(&(k.0, k.1, k.2));
        SEGMENTS.with(|c| c.borrow_mut().retain(|k, _| kept(k)));
        EXCLUSIONS.with(|c| c.borrow_mut().retain(|k, _| kept(k)));
        PENDING.with(|c| c.borrow_mut().retain(|k, _| kept(k)));
        LISTS.with(|c| c.borrow_mut().retain(|_, l| !at.contains(&l.at.0)));
        crate::scan::cost::forget_indexes(&at);
        crate::descriptor::forget_indexes(&at);
        for g in &gone {
            crate::page::alloc::drop_free_list(g.0);
            STORAGE.with(|s| s.borrow_mut().remove(g));
        }
    }
}

/// The relfilenumber `pg_class` gives relation `oid`, None once it is dropped.
fn relfilenumber(oid: pg_sys::Oid) -> Option<u32> {
    // SAFETY: a syscache lookup inside a transaction; the tuple is read before it is released.
    unsafe {
        let t = pg_sys::SearchSysCache1(pg_sys::SysCacheIdentifier::RELOID as i32, pg_sys::Datum::from(oid));
        if t.is_null() {
            return None;
        }
        let h = (*t).t_data;
        let n = (*h.cast::<u8>().add((*h).t_hoff as usize).cast::<pg_sys::FormData_pg_class>()).relfilenode.to_u32();
        pg_sys::ReleaseSysCache(t);
        Some(n)
    }
}

/// Tests: the storage this backend's caches hold anything under.
#[cfg(any(test, feature = "pg_test"))]
pub(crate) fn storage_held() -> std::collections::HashSet<Locator> {
    let at = |k: &Key| (k.0, k.1, k.2);
    let mut out: std::collections::HashSet<Locator> = SEGMENTS.with(|c| c.borrow().keys().map(at).collect());
    EXCLUSIONS.with(|c| out.extend(c.borrow().keys().map(at)));
    PENDING.with(|c| out.extend(c.borrow().keys().map(at)));
    LISTS.with(|c| out.extend(c.borrow().values().map(|l| l.at.0)));
    out.extend(crate::scan::cost::storage_held());
    out.extend(crate::descriptor::storage_held());
    out
}

/// `rel`'s segments as an earlier query of this backend read them, if `meta` names that manifest.
fn listed(rel: &PgRelation, meta: &Meta) -> Option<Arc<Vec<SegmentEntry>>> {
    let at = (locator(rel), meta.incarnation, meta.generation);
    LISTS.with(|l| l.borrow().get(&rel.oid()).filter(|k| k.at == at).map(|k| k.entries.clone()))
}

/// Drops the lists this backend keeps of `rel`, a query's segments and an append's free pages, as its
/// slots are dropped or pruned: what the backend's caches hold of an index is what its slots say (a
/// VACUUM's merge charges nothing it leaves: A3).
pub(crate) fn drop_list(rel: &PgRelation) {
    LISTS.with(|l| l.borrow_mut().remove(&rel.oid()));
    crate::page::alloc::drop_free_list(rel.oid());
}

/// An index's pending rows as in-memory parts, oldest first and contiguous: one built over the
/// whole list, or with `bitbm25.enable_pending_reuse` several, each over the rows appended
/// between two of this backend's reads (R20). `at` is the (incarnation, generation) it was last
/// validated at: R16's revisit window counts from there.
struct PendingCache {
    at: (u64, u64),
    parts: Vec<PendingPart>,
}

/// A stretch of the pending list built into a segment: the rows from `from` to `to`, how many,
/// and the segment's serialized length (`Segment::serialized_len`, taken when it is built).
#[derive(Clone)]
pub(crate) struct PendingPart {
    pub(crate) from: PendingPos,
    pub(crate) to: PendingPos,
    pub(crate) rows: u64,
    pub(crate) len: u64,
    pub(crate) segment: Segment,
}

impl PendingPart {
    fn of(from: PendingPos, to: PendingPos, rows: u64, segment: Segment) -> PendingPart {
        PendingPart { from, to, rows, len: segment.serialized_len(), segment }
    }
}

/// What a backend's parts become at a read (R20): the parts kept and dropped (by index), and the
/// ranges of the list to read, each built into a new part.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct RangePlan {
    pub(crate) keep: Vec<usize>,
    pub(crate) drop: Vec<usize>,
    pub(crate) read: Vec<(PendingPos, PendingPos)>,
}

/// R20's planner, pure: given cached parts' ranges (oldest first, contiguous) and the list's
/// head and tail now, under `v`. `Expired` drops every part and reads [head, tail). Otherwise the
/// positions compare by `serial_cmp` (`Same` and `Moved` keep every compared position inside the
/// revisit window): a part kept lies wholly inside [head, tail), every other is dropped (before
/// the head, or straddling it: a flush moved the head into it), and what the kept parts leave of
/// [head, tail) is read: [head, first kept) (a straddled part's remainder) and [last kept, tail)
/// (rows appended since); with none kept, exactly [head, tail).
pub(crate) fn plan_ranges(parts: &[(PendingPos, PendingPos)], head: PendingPos, tail: PendingPos, v: Validity) -> RangePlan {
    let all = || (0..parts.len()).collect::<Vec<_>>();
    let whole = || if head == tail { Vec::new() } else { vec![(head, tail)] };
    if v == Validity::Expired {
        return RangePlan { keep: Vec::new(), drop: all(), read: whole() };
    }
    let inside = |(from, to): &(PendingPos, PendingPos)| from.serial_cmp(&head).is_ge() && to.serial_cmp(&tail).is_le() && from.serial_cmp(to).is_lt();
    let (keep, drop): (Vec<usize>, Vec<usize>) = all().into_iter().partition(|&i| inside(&parts[i]));
    let (Some(&first), Some(&last)) = (keep.first(), keep.last()) else {
        return RangePlan { keep, drop, read: whole() };
    };
    let mut read = Vec::new();
    if parts[first].0 != head {
        read.push((head, parts[first].0));
    }
    if parts[last].1 != tail {
        read.push((parts[last].1, tail));
    }
    RangePlan { keep, drop, read }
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
/// that began in recovery re-reads the metapage, and is `Overtaken`, as good as a stamp mismatch,
/// when replay could have reused a page of the range meanwhile.
pub(crate) fn accept_range(rel: &PgRelation, capture: &Capture) -> Result<(), Mismatch> {
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
    if crate::mutations::TEST_SKIP_COMPLETION_CHECK.get() {
        crate::mutations::mark("bitbm25-mutation:test_skip_completion_check");
        return Ok(());
    }
    let now = || {
        let m = read_meta(rel);
        (m.incarnation, m.generation, validity_blocks(m.blocks))
    };
    match range_stands(capture, now) {
        true => Ok(()),
        false => Err(ReadError::Overtaken { generation: capture.generation }.into()),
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

/// The pending rows as in-memory parts. The cache is validated first (R16): expired, it is
/// dropped (counted); otherwise, while its first part starts at the list's head, it is dated now
/// (its positions lie on the list). Both stand whatever comes after: a rebuild that then fails puts
/// nothing in the cache. Then, by mode:
/// - off: the parts are reused while they cover exactly [head, tail), whether the generation is
///   the same or moved inside the window (an exclusion swap or a merge moves it, leaving the list
///   as it was); otherwise the whole list is built again as one part;
/// - `bitbm25.enable_pending_reuse`: `plan_ranges` names the parts to keep and the ranges to read,
///   each range built into a part under the view's capture, then `merge_plan` over the parts' row
///   counts compacts runs (`Merge::finish` under the captured schema) until it names none (R20).
/// Err: what a page of the list was instead of the list's.
fn pending_parts(rel: &PgRelation, meta: &crate::page::meta::Meta, desc: &Arc<Descriptor>, capture: Capture, key: Key) -> Result<Vec<PendingPart>, Mismatch> {
    use std::sync::atomic::Ordering::Relaxed;
    let p = &meta.pending;
    if p.head == p.tail {
        PENDING.with(|c| c.borrow_mut().remove(&key));
        return Ok(Vec::new());
    }
    let now = (meta.incarnation, meta.generation, validity_blocks(meta.blocks));
    let (validity, cached) = PENDING.with(|c| {
        let mut c = c.borrow_mut();
        let Some(e) = c.get_mut(&key) else { return (Validity::Expired, Vec::new()) };
        let v = cache_validity(e.at, now);
        if v == Validity::Expired {
            c.remove(&key);
            PENDING_EXPIRED.fetch_add(1, Relaxed);
            return (v, Vec::new());
        }
        if e.parts.first().is_some_and(|f| f.from == p.head) {
            e.at = (meta.incarnation, meta.generation);
        }
        (v, e.parts.clone())
    });
    let covers = |parts: &[PendingPart]| parts.first().is_some_and(|f| f.from == p.head) && parts.last().is_some_and(|l| l.to == p.tail);
    if covers(&cached) {
        return Ok(cached);
    }
    let parts = if crate::scale::ENABLE_PENDING_REUSE.get() {
        let spans: Vec<_> = cached.iter().map(|c| (c.from, c.to)).collect();
        let plan = plan_ranges(&spans, p.head, p.tail, validity);
        let mut kept = plan.keep.iter().map(|&i| cached[i].clone()).peekable();
        let mut reads = plan.read.iter().copied().peekable();
        let mut parts = Vec::with_capacity(plan.keep.len() + plan.read.len());
        let mut at = p.head;
        // the parts laid end to end from the head: each a kept part or a range read there
        while at != p.tail {
            if let Some(k) = kept.next_if(|k| k.from == at) {
                at = k.to;
                parts.push(k);
            } else if let Some((from, to)) = reads.next_if(|r| r.0 == at) {
                let rows = crate::pending::read_pending_under(rel, &PendingRef { head: from, tail: to, rows: 0, bytes: 0 }, desc, capture)?;
                let (seg, n) = build_pending(rel, desc, rows);
                PENDING_PART_BUILDS.fetch_add(1, Relaxed);
                PENDING_ROWS_ADDED.fetch_add(n, Relaxed);
                PREPARED.fetch_add(1, Relaxed);
                parts.push(PendingPart::of(from, to, n, seg));
                at = to;
            } else {
                crate::diag::Diag::new("internal", PgSqlErrorCode::ERRCODE_INTERNAL_ERROR, format!("bitbm25: the pending parts planned don't run from the head to the tail (at {at:?}, head {:?}, tail {:?})", p.head, p.tail)).raise();
            }
        }
        compact(desc, &mut parts);
        parts
    } else {
        let rows = crate::pending::read_pending_under(rel, p, desc, capture)?;
        PENDING_BUILDS.fetch_add(1, Relaxed);
        PREPARED.fetch_add(1, Relaxed);
        let (seg, n) = build_pending(rel, desc, rows);
        vec![PendingPart::of(p.head, p.tail, n, seg)]
    };
    PENDING.with(|c| c.borrow_mut().insert(key, PendingCache { at: (meta.incarnation, meta.generation), parts: parts.clone() }));
    Ok(parts)
}

/// R20's compaction: while `merge_plan` over the parts' row counts names a run, the run is merged
/// into one part under `desc`'s schema, counted (`PENDING_COMPACTIONS`, the rows rewritten, and
/// the peak: every part's bytes held at once with the merged one's).
fn compact(desc: &Arc<Descriptor>, parts: &mut Vec<PendingPart>) {
    use std::sync::atomic::Ordering::Relaxed;
    loop {
        let stats: Vec<_> = parts.iter().map(|p| bitbm25::SegmentStats::new(p.rows, 0, p.len)).collect();
        let Some(run) = bitbm25::merge_plan(&stats, 0.0).into_iter().find(|g| g.len() > 1) else { return };
        let (lo, hi) = (run[0], run[run.len() - 1]);
        let held: u64 = parts.iter().map(|p| p.len).sum();
        let inputs = parts[lo..=hi].iter().map(|p| Part::new(p.segment.clone(), None)).collect();
        let seg = bitbm25::Merge::in_schema(crate::descriptor::engine_schema_of(desc), inputs).and_then(|m| m.interrupt(crate::diag::engine_interrupt).finish()).unwrap_or_else(raise);
        let rows = parts[lo..=hi].iter().map(|p| p.rows).sum();
        let merged = PendingPart::of(parts[lo].from, parts[hi].to, rows, seg);
        PEAK.fetch_max(held + merged.len, Relaxed);
        PENDING_COMPACTIONS.fetch_add(1, Relaxed);
        PENDING_ROWS_REWRITTEN.fetch_add(rows, Relaxed);
        parts.splice(lo..=hi, [merged]);
    }
}

/// What opening views built and rewrote in this backend so far (`prepared_mark`): pending parts
/// built from the list, and rows rewritten by compaction.
#[derive(Clone, Copy)]
pub(crate) struct PreparedMark {
    built: u64,
    rewritten: u64,
}

/// The counts now, the compaction peak starting over (`prepared_since` reads it).
pub(crate) fn prepared_mark() -> PreparedMark {
    use std::sync::atomic::Ordering::Relaxed;
    PEAK.store(0, Relaxed);
    PreparedMark { built: PREPARED.load(Relaxed), rewritten: PENDING_ROWS_REWRITTEN.load(Relaxed) }
}

/// Since `m`: pending parts built, rows rewritten, and the largest compaction peak (bytes).
pub(crate) fn prepared_since(m: PreparedMark) -> (u64, u64, u64) {
    use std::sync::atomic::Ordering::Relaxed;
    (PREPARED.load(Relaxed) - m.built, PENDING_ROWS_REWRITTEN.load(Relaxed) - m.rewritten, PEAK.load(Relaxed))
}

/// Measurement builds: a pending position as the observers name it, `ordinal << 16 | offset`
/// (`measure_manifest_state`'s head and tail, `measure_single_reference`'s arguments).
#[cfg(feature = "measure")]
pub(crate) fn position_key(p: PendingPos) -> i64 {
    i64::from(p.ordinal) << 16 | i64::from(p.offset)
}

/// Measurement builds: the pending rows from `head` to `tail` as one segment, built as a backend
/// with no cache of the index builds them, if the metapage's generation and list are still those
/// (positions as `position_key` gives them, -1 the list's own); the segment is the caller's to
/// drop (`measure_single_reference`).
#[cfg(feature = "measure")]
pub(crate) fn single_reference(rel: &PgRelation, generation: i64, head: i64, tail: i64) -> Option<Segment> {
    let (meta, capture) = Capture::read(rel);
    let at = |p: PendingPos, want: i64| want == -1 || want == position_key(p);
    if (generation != -1 && generation as u64 != meta.generation) || !at(meta.pending.head, head) || !at(meta.pending.tail, tail) {
        return None;
    }
    let desc = crate::descriptor::read_descriptor(rel, &meta);
    let rows = crate::pending::read_pending_under(rel, &meta.pending, &desc, capture).unwrap_or_else(|e| stamp_mismatch_error_in(*e, capture.began_in_recovery));
    Some(build_pending(rel, &desc, rows).0)
}

/// This backend's cached pending parts of `index` (none when it holds none), for the test and
/// measurement functions.
#[cfg(any(test, feature = "pg_test", feature = "injection_points", feature = "measure"))]
pub(crate) fn cached_parts(index: &PgRelation) -> Vec<PendingPart> {
    let meta = read_meta(index);
    // SAFETY: an open relation's locator.
    let l = unsafe { (*index.as_ptr()).rd_locator };
    let key = (l.spcOid.to_u32(), l.dbOid.to_u32(), l.relNumber.to_u32(), meta.incarnation, 0);
    PENDING.with(|c| c.borrow().get(&key).map(|e| e.parts.clone()).unwrap_or_default())
}

pub(crate) struct View {
    pub(crate) generation: u64,
    pub(crate) incarnation: u64,
    pub(crate) options: IndexOptions,
    /// The manifest's segments (a query's without their pages: `SegmentList`).
    pub(crate) entries: Arc<Vec<SegmentEntry>>,
    pub(crate) parts: Vec<Part>,
    /// The pending rows' parts, oldest first and contiguous over `pending_at`: none, one, or with
    /// `bitbm25.enable_pending_reuse` several (R20).
    pub(crate) pending: Vec<PendingPart>,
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
        self.parts.iter().map(|p| &p.segment).chain(self.pending.iter().map(|p| &p.segment)).flat_map(|s| s.info().impure).collect()
    }

    /// The segments, then the pending rows' parts, as one search reads them.
    pub(crate) fn all_parts(&self) -> Vec<Part> {
        let mut parts = self.parts.clone();
        parts.extend(self.pending.iter().map(|p| Part::new(p.segment.clone(), None)));
        parts
    }

    /// The pending rows' count (as their parts recorded it).
    pub(crate) fn pending_rows(&self) -> u64 {
        self.pending.iter().map(|p| p.rows).sum()
    }

    /// The pending parts' serialized bytes, held in memory.
    pub(crate) fn pending_bytes(&self) -> u64 {
        self.pending.iter().map(|p| p.len).sum()
    }
}

pub(crate) fn reindex_needed() -> ! {
    crate::diag::Diag::new("reindex-required", PgSqlErrorCode::ERRCODE_OBJECT_NOT_IN_PREREQUISITE_STATE, "the index was built by another version of pg_bitbm25; run REINDEX")
        .hint("Run REINDEX INDEX on the index (rebuilds every row; blocks writes while it runs).")
        .raise()
}

/// Refuses entries of a segment format this build doesn't read (an index left from another version,
/// not REINDEXed): old, not damaged. The view and the cache file's build both call it, so every
/// way to a segment says the same.
pub(crate) fn require_current_format<'a>(entries: impl IntoIterator<Item = &'a SegmentEntry>) {
    if entries.into_iter().any(|e| !bitbm25::SEGMENT_FORMATS.contains(&e.format_version)) {
        reindex_needed();
    }
}

/// R31: entry `e`'s segment as a mapping proved to hold its bytes, those `scope` reads. The slot's
/// mapping if it was verified; else the slot's mapping (or the file, mapped) checksummed against
/// the entry, the host's interrupt every 1 MiB through `stop`, the slot then marked verified if
/// `scope` read every byte (`Scope::File`). A mismatch removes the slot and the file and logs
/// `cache-file-mismatch`; then `Build::Alone` (a VACUUM) builds the file from the pages and
/// verifies that mapping, and `Build::WaitForBuilder` returns `Damaged`. A missing file is built
/// by either (`cache::ensure`).
pub(crate) fn open_verified(rel: &PgRelation, incarnation: u64, e: &SegmentEntry, how: Build, scope: cache::Scope, stop: &dyn Fn() -> bool) -> cache::Opened {
    let k = slot_key(rel, incarnation, e.chain.chain_id);
    let meta = read_meta(rel);
    for round in 0..2 {
        let slot = SEGMENTS.with(|c| c.borrow().get(&k).cloned());
        let (seg, token) = match slot {
            Some(s) if s.verified => return cache::Opened::Verified(cache::Verified::of(s.seg, e, s.token)),
            Some(s) => (s.seg, s.token),
            None => {
                let (s, built, file) = cache::ensure_built(rel, incarnation, meta.blocks, e, how).unwrap_or_else(|e| stamp_mismatch_error_in(*e, meta.read_in_recovery));
                let t = put_slot(k, s.clone(), built, file, cache::segment_path(rel, incarnation, e));
                if built {
                    // F6: the build's own CRC over the bytes it wrote (or its checksum of the
                    // file it kept) verified this mapping
                    return cache::Opened::Verified(cache::Verified::of(s, e, t));
                }
                (s, t)
            }
        };
        match cache::checksum_matches(&seg, e, scope, stop) {
            None => return cache::Opened::Stopped,
            Some(true) => {
                if scope == cache::Scope::File {
                    mark(k, token);
                }
                return cache::Opened::Verified(cache::Verified::of(seg, e, token));
            }
            Some(false) => {
                drop(seg);
                SEGMENTS.with(|c| c.borrow_mut().remove(&k));
                cache::remove_damaged(rel, incarnation, e);
                if how == Build::WaitForBuilder || round == 1 {
                    return cache::Opened::Damaged;
                }
            }
        }
    }
    cache::Opened::Damaged
}

/// `open_verified`, then the entry's exclusion read and attached: the part maintenance consumes
/// (bulk delete, grouping, merge inputs).
pub(crate) fn verified_part(rel: &PgRelation, incarnation: u64, e: &SegmentEntry, how: Build, scope: cache::Scope, stop: &dyn Fn() -> bool) -> Result<(cache::Verified, Part), cache::Opened> {
    match open_verified(rel, incarnation, e, how, scope, stop) {
        cache::Opened::Verified(v) => {
            let (meta, capture) = Capture::read(rel);
            let _ = meta;
            let k = |id: u64| slot_key(rel, incarnation, id);
            let part = with_exclusion(rel, &capture, e, &k, v.seg.clone()).unwrap_or_else(|e| stamp_mismatch_error_in(*e, capture.began_in_recovery));
            Ok((v, part))
        }
        other => Err(other),
    }
}

/// Entry `e`'s part for a VACUUM's bulk delete, the bytes an exclusion reads of it verified (R31:
/// `Scope::Exclude`; a merge opens its inputs itself, `vacuum::Merger::open`): built if missing or
/// damaged (`Build::Alone`), its stop the host's interrupt. A stopped checksum raises the cancel
/// (F7): nothing unchecked is ever used.
pub(crate) fn vacuum_part(rel: &PgRelation, incarnation: u64, e: &SegmentEntry) -> Part {
    match verified_part(rel, incarnation, e, Build::Alone, cache::Scope::Exclude, &crate::diag::engine_interrupt) {
        Ok((_, part)) => part,
        Err(cache::Opened::Stopped) => crate::diag::canceled(),
        Err(_) => crate::diag::raise_io(&format!("verify the cache file of segment {}", e.chain.chain_id), std::io::Error::new(std::io::ErrorKind::InvalidData, "its bytes differ from the segment's after a rebuild")),
    }
}

/// Marks the slot `k` verified if it still holds the mapping of `token`.
fn mark(k: Key, token: u64) {
    SEGMENTS.with(|c| {
        if let Some(s) = c.borrow_mut().get_mut(&k).filter(|s| s.token == token) {
            s.verified = true;
        }
    });
}

/// The slot of chain `chain_id`: its mapping, whether it is verified, and its token.
pub(crate) fn slot_segment(rel: &PgRelation, incarnation: u64, chain_id: u64) -> Option<(Segment, bool, u64)> {
    SEGMENTS.with(|c| c.borrow().get(&slot_key(rel, incarnation, chain_id)).map(|s| (s.seg.clone(), s.verified, s.token)))
}

/// Marks chain `chain_id`'s slot verified, if it still holds the mapping of `token`.
pub(crate) fn mark_verified(rel: &PgRelation, incarnation: u64, chain_id: u64, token: u64) {
    mark(slot_key(rel, incarnation, chain_id), token);
}

/// Drops chain `chain_id`'s slot (its mapping found damaged).
pub(crate) fn drop_slot(rel: &PgRelation, incarnation: u64, chain_id: u64) {
    SEGMENTS.with(|c| c.borrow_mut().remove(&slot_key(rel, incarnation, chain_id)));
}

/// Puts `seg`, verified against entry `e`, in its slot (the inserter's planning, which mapped its
/// file itself: `file` that file's id), and returns its token.
pub(crate) fn put_verified(rel: &PgRelation, incarnation: u64, e: &SegmentEntry, seg: Segment, file: Option<cache::FileId>) -> u64 {
    let k = slot_key(rel, incarnation, e.chain.chain_id);
    PLANNER.with(|p| p.borrow_mut().entry(rel.oid()).or_default().insert(k));
    put_slot(k, seg, true, file, cache::segment_path(rel, incarnation, e))
}

/// Room in the slot tables for the `add` slots an attempt's planning may put for index `oid`
/// (Codex I2): for SEGMENTS, the index's PLANNER set and PLANNER itself, the capacity each must be
/// rebuilt with when it can't take `add` more without reallocating (std's `capacity()`), None when
/// it can. Planning admits `bytes` (A3) before it `make`s them, so no put of the attempt grows a
/// table, a replacement allocation sized by every slot of every index the backend holds.
pub(crate) struct Room {
    segments: Option<usize>,
    set: Option<usize>,
    planner: Option<usize>,
}

impl Room {
    pub(crate) fn of(oid: pg_sys::Oid, add: usize) -> Room {
        let rebuild = |len: usize, capacity: usize, add: usize| (len + add > capacity).then_some(len + add);
        let segments = SEGMENTS.with(|c| {
            let c = c.borrow();
            rebuild(c.len(), c.capacity(), add)
        });
        let (set, planner) = PLANNER.with(|p| {
            let p = p.borrow();
            match p.get(&oid) {
                Some(keys) => (rebuild(keys.len(), keys.capacity(), add), None),
                None => (Some(add), rebuild(p.len(), p.capacity(), 1)),
            }
        });
        Room { segments, set, planner }
    }

    /// What the rebuilt tables allocate, at most (`table_bytes`).
    pub(crate) fn bytes(&self) -> u64 {
        use std::mem::size_of;
        let table = |n: Option<usize>, entry: usize| n.map_or(0, |n| table_bytes(n, entry));
        table(self.segments, size_of::<(Key, Slot)>()) + table(self.set, size_of::<Key>()) + table(self.planner, size_of::<(pg_sys::Oid, std::collections::HashSet<Key>)>())
    }

    /// Rebuilds each table without room at its new capacity, its entries moved over and the old
    /// table freed after (the old one is what the backend held before the attempt).
    pub(crate) fn make(self, oid: pg_sys::Oid) {
        if let Some(n) = self.segments {
            SEGMENTS.with(|c| {
                let mut c = c.borrow_mut();
                let mut t = HashMap::with_capacity(n);
                t.extend(std::mem::take(&mut *c));
                *c = t;
            });
        }
        PLANNER.with(|p| {
            let mut p = p.borrow_mut();
            if let Some(n) = self.planner {
                let mut t = HashMap::with_capacity(n);
                t.extend(std::mem::take(&mut *p));
                *p = t;
            }
            if let Some(n) = self.set {
                let keys = p.entry(oid).or_default();
                let mut t = std::collections::HashSet::with_capacity(n);
                t.extend(std::mem::take(keys));
                *keys = t;
            }
        });
    }
}

/// What a std `HashMap` or `HashSet` made `with_capacity(n)` allocates for entries of `entry`
/// bytes, at most: its buckets (16 below 15 entries, else the power of two at or above 8/7 of
/// `n`) of entries, rounded up to 16 bytes, then a control byte a bucket and 16 more (hashbrown's
/// layout; `slot_table_bytes_bound` measures it).
pub(crate) const fn table_bytes(n: usize, entry: usize) -> u64 {
    let buckets = if n < 15 { 16 } else { (n * 8 / 7).next_power_of_two() };
    ((buckets * entry).next_multiple_of(16) + buckets + 16) as u64
}

/// Tests (Codex I2): what a SEGMENTS table, a PLANNER set and PLANNER made `with_capacity(n)`
/// allocate, measured by the counting allocator, each with its `table_bytes`.
#[cfg(all(any(test, feature = "pg_test"), feature = "measure"))]
pub(crate) fn measured_tables(n: usize) -> [(u64, u64); 3] {
    use std::mem::size_of;
    fn measured<T>(make: impl FnOnce() -> T) -> u64 {
        let before = crate::measure::live_heap();
        let t = make();
        let bytes = crate::measure::live_heap().saturating_sub(before) as u64;
        drop(t);
        bytes
    }
    [
        (measured(|| HashMap::<Key, Slot>::with_capacity(n)), table_bytes(n, size_of::<(Key, Slot)>())),
        (measured(|| std::collections::HashSet::<Key>::with_capacity(n)), table_bytes(n, size_of::<Key>())),
        (measured(|| HashMap::<pg_sys::Oid, std::collections::HashSet<Key>>::with_capacity(n)), table_bytes(n, size_of::<(pg_sys::Oid, std::collections::HashSet<Key>)>())),
    ]
}

/// A pruning pass's stop (finding 2), asked before the pass visits each entry: once it says stop,
/// the pass ends there (Codex M1). Each removal stands alone, so a pass stopped halfway leaves the
/// tables consistent, and the next pass removes the rest.
pub(crate) trait Halt {
    /// Asked before a visit: true once stopped.
    fn halted(&mut self) -> bool;
    /// Whether it has said stop, asked between passes.
    fn stopped(&self) -> bool;
}

/// The doomed keys a pruning scan gathers before it removes them, so a pass's scratch is bounded
/// however many entries the table holds.
const PRUNE_BATCH: usize = 1024;

/// A pruning pass's batch at its largest, of slot keys (A7: `merge::fixed_items`).
#[cfg(any(test, feature = "pg_test"))]
pub(crate) const PRUNE_BATCH_BYTES: u64 = (PRUNE_BATCH * std::mem::size_of::<Key>()) as u64;

/// One pruning pass over `map` (Codex M1): read-only scans, each ended by `halt` at the visit it
/// stops at, gather at most PRUNE_BATCH of the keys `doomed` picks, which are then removed (each
/// value handed to `gone`); a scan that walked the whole map ends the pass. True once halted: what
/// the pass did not reach stays for the next. A scan after a full batch walks again what the last
/// kept, so the visits grow past the map's size only with more than a batch to remove.
pub(crate) fn prune_map<K: Clone + Eq + std::hash::Hash, V>(map: &mut HashMap<K, V>, halt: &mut impl Halt, mut doomed: impl FnMut(&K, &V) -> bool, mut gone: impl FnMut(&K, V)) -> bool {
    let mut batch = Vec::with_capacity(PRUNE_BATCH);
    loop {
        let walked = scan(map.iter(), halt, &mut batch, |(k, v)| doomed(k, v).then(|| k.clone()));
        for k in batch.drain(..) {
            if let Some(v) = map.remove(&k) {
                gone(&k, v);
            }
        }
        if halt.stopped() {
            return true;
        }
        if walked {
            return false;
        }
    }
}

/// `prune_map` over a set.
pub(crate) fn prune_set<K: Clone + Eq + std::hash::Hash>(set: &mut std::collections::HashSet<K>, halt: &mut impl Halt, mut doomed: impl FnMut(&K) -> bool, mut gone: impl FnMut(&K)) -> bool {
    let mut batch = Vec::with_capacity(PRUNE_BATCH);
    loop {
        let walked = scan(set.iter(), halt, &mut batch, |k| doomed(k).then(|| k.clone()));
        for k in batch.drain(..) {
            if set.remove(&k) {
                gone(&k);
            }
        }
        if halt.stopped() {
            return true;
        }
        if walked {
            return false;
        }
    }
}

/// A pruning scan of `items`: `halt` asked before each is visited, the scan ending where it says
/// stop; the keys `doomed` returns gathered into `batch`, the scan ending once it holds
/// PRUNE_BATCH. True if it visited every item.
fn scan<I, K>(items: impl Iterator<Item = I>, halt: &mut impl Halt, batch: &mut Vec<K>, mut doomed: impl FnMut(I) -> Option<K>) -> bool {
    for item in items {
        if halt.halted() {
            return false;
        }
        if let Some(k) = doomed(item) {
            batch.push(k);
            if batch.len() == PRUNE_BATCH {
                return false;
            }
        }
    }
    true
}

/// Drops the slots the inserter's planning put for every index but those `remembered` names (G4:
/// the backend no longer keeps their rejections, so their planner mappings go with them; a query
/// maps again what it reads). What a stopped pass leaves stays under its index for the next. True
/// once halted.
pub(crate) fn drop_planner_slots(remembered: &[pg_sys::Oid], halt: &mut impl Halt) -> bool {
    PLANNER.with(|p| {
        let mut p = p.borrow_mut();
        // the remembered indexes and those a stopped pass left: a handful
        let gone: Vec<pg_sys::Oid> = p.keys().filter(|oid| !remembered.contains(oid)).copied().collect();
        for oid in gone {
            let keys = p.get_mut(&oid).expect("an index just listed");
            let halted = SEGMENTS.with(|c| {
                prune_set(keys, halt, |_| true, |k| {
                    c.borrow_mut().remove(k);
                })
            });
            if keys.is_empty() {
                p.remove(&oid);
            }
            if halted {
                return true;
            }
        }
        false
    })
}

/// C18: drops `rel`'s SEGMENTS and EXCLUSIONS slots (at `incarnation`) whose chains `live` no
/// longer holds, and every slot of its other incarnations; and the slots its planning put under a
/// locator it no longer has (a REINDEX gave it a new relfilenode: H3). Its kept segment list goes
/// too (`drop_list`).
pub(crate) fn prune_slots_at(rel: &PgRelation, incarnation: u64, live: &[SegmentEntry]) {
    drop_list(rel);
    // SAFETY: an open relation's locator.
    let l = unsafe { (*rel.as_ptr()).rd_locator };
    let live: std::collections::HashSet<u64> = live.iter().flat_map(|e| [Some(e.chain.chain_id), e.exclusion.map(|c| c.chain_id)]).flatten().collect();
    let mine = |k: &Key| (k.0, k.1, k.2) == (l.spcOid.to_u32(), l.dbOid.to_u32(), l.relNumber.to_u32());
    SEGMENTS.with(|c| c.borrow_mut().retain(|k, _| !mine(k) || (k.3 == incarnation && live.contains(&k.4))));
    EXCLUSIONS.with(|c| c.borrow_mut().retain(|k, _| !mine(k) || (k.3 == incarnation && live.contains(&k.4))));
    PLANNER.with(|p| {
        if let Some(keys) = p.borrow_mut().get_mut(&rel.oid()) {
            SEGMENTS.with(|c| {
                let mut c = c.borrow_mut();
                keys.retain(|k| match mine(k) {
                    true => c.contains_key(k),
                    false => {
                        c.remove(k);
                        false
                    }
                });
            });
        }
    });
}

/// `prune_slots_at`'s pruning for the inserter's planning, in passes `halt` can end at any entry
/// (finding 2, Codex M1); true once halted, with no pass begun after. A query prunes through
/// `prune_slots_at`, which keeps no stop, so the query path is unchanged; the two prune by the
/// same rules.
pub(crate) fn prune_slots_with(rel: &PgRelation, incarnation: u64, live: &[SegmentEntry], halt: &mut impl Halt) -> bool {
    drop_list(rel);
    // SAFETY: an open relation's locator.
    let l = unsafe { (*rel.as_ptr()).rd_locator };
    // made at its count, so it allocates `table_bytes(ids, 8)` once (A2's pruning term)
    let ids = live.iter().map(|e| 1 + usize::from(e.exclusion.is_some())).sum();
    let mut set = std::collections::HashSet::with_capacity(ids);
    set.extend(live.iter().flat_map(|e| [Some(e.chain.chain_id), e.exclusion.map(|c| c.chain_id)]).flatten());
    let live = set;
    let mine = |k: &Key| (k.0, k.1, k.2) == (l.spcOid.to_u32(), l.dbOid.to_u32(), l.relNumber.to_u32());
    let doomed = |k: &Key| mine(k) && !(k.3 == incarnation && live.contains(&k.4));
    if SEGMENTS.with(|c| prune_map(&mut c.borrow_mut(), halt, |k, _| doomed(k), |_, _| {})) {
        return true;
    }
    if EXCLUSIONS.with(|c| prune_map(&mut c.borrow_mut(), halt, |k, _| doomed(k), |_, _| {})) {
        return true;
    }
    PLANNER.with(|p| {
        let mut p = p.borrow_mut();
        let Some(keys) = p.get_mut(&rel.oid()) else { return false };
        SEGMENTS.with(|c| {
            prune_set(
                keys,
                halt,
                |k| !mine(k) || !c.borrow().contains_key(k),
                |k| {
                    if !mine(k) {
                        c.borrow_mut().remove(k);
                    }
                },
            )
        })
    })
}

/// This backend's slot key for chain `id` of `rel` at `incarnation`.
fn slot_key(rel: &PgRelation, incarnation: u64, id: u64) -> Key {
    // SAFETY: an open relation's locator.
    let l = unsafe { (*rel.as_ptr()).rd_locator };
    (l.spcOid.to_u32(), l.dbOid.to_u32(), l.relNumber.to_u32(), incarnation, id)
}

/// This backend's slots of `rel` (C18): what `measure_mappings` reports.
#[cfg(feature = "measure")]
pub(crate) struct Mappings {
    /// SEGMENTS and EXCLUSIONS slots.
    pub(crate) slots: usize,
    /// Bytes the segment slots map.
    pub(crate) mapped_bytes: u64,
    /// Segment slots whose file, by its (device, inode) when mapped, is no longer the one at its
    /// path (replaced or removed: I18), and their bytes.
    pub(crate) unlinked: usize,
    pub(crate) unlinked_bytes: u64,
    /// The Rust heap the segment slots retain for their headers (opening's scratch apart).
    pub(crate) metadata_bytes: u64,
}

#[cfg(feature = "measure")]
pub(crate) fn mappings(rel: &PgRelation) -> Mappings {
    // SAFETY: an open relation's locator.
    let l = unsafe { (*rel.as_ptr()).rd_locator };
    let mine = |k: &Key| (k.0, k.1, k.2) == (l.spcOid.to_u32(), l.dbOid.to_u32(), l.relNumber.to_u32());
    let exclusions = EXCLUSIONS.with(|c| c.borrow().keys().filter(|k| mine(k)).count());
    SEGMENTS.with(|c| {
        let c = c.borrow();
        let slots: Vec<&Slot> = c.iter().filter(|(k, _)| mine(k)).map(|(_, s)| s).collect();
        let gone: Vec<&&Slot> = slots.iter().filter(|s| s.file.as_ref().is_some_and(|(id, path)| cache::path_id(path) != Some(*id))).collect();
        Mappings {
            slots: slots.len() + exclusions,
            mapped_bytes: slots.iter().map(|s| s.seg.serialized_len()).sum(),
            unlinked: gone.len(),
            unlinked_bytes: gone.iter().map(|s| s.seg.serialized_len()).sum(),
            metadata_bytes: slots.iter().map(|s| s.seg.retained_metadata_bytes().unwrap_or(0)).sum(),
        }
    })
}

/// Tests: the slot of entry `e`: whether it is mapped, verified, and its token.
#[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
pub(crate) fn slot_state(rel: &PgRelation, incarnation: u64, chain_id: u64) -> Option<(bool, u64)> {
    SEGMENTS.with(|c| c.borrow().get(&slot_key(rel, incarnation, chain_id)).map(|s| (s.verified, s.token)))
}

/// Tests: the segment slots this backend keeps, every index's, and the planner slots it keeps for
/// index `oid`.
#[cfg(any(test, feature = "pg_test"))]
pub(crate) fn slot_counts(oid: pg_sys::Oid) -> (usize, usize) {
    (SEGMENTS.with(|c| c.borrow().len()), PLANNER.with(|p| p.borrow().get(&oid).map_or(0, |k| k.len())))
}

/// Tests (Codex I2): SEGMENTS rebuilt fresh (no deleted entries) to hold at least `capacity`
/// slots, then filled with copies of one of its slots under keys of no index (relfilenumber 0,
/// which neither a query's pruning nor planning's touches) until it has room for exactly `room`
/// more: the put after those grows it. Its length and capacity after.
#[cfg(any(test, feature = "pg_test"))]
pub(crate) fn fill_slots(capacity: usize, room: usize) -> (usize, usize) {
    SEGMENTS.with(|c| {
        let mut c = c.borrow_mut();
        #[allow(unused_mut)]
        let mut copy = c.values().next().cloned().expect("a slot to copy");
        #[cfg(feature = "measure")]
        {
            copy.file = None;
        }
        let old = std::mem::take(&mut *c);
        let mut t = HashMap::with_capacity(capacity.max(old.len() + room));
        t.extend(old);
        let full = t.capacity() - room;
        let mut id = 0;
        while t.len() < full {
            id += 1;
            t.insert((0, 0, 0, 0, id), copy.clone());
        }
        assert_eq!(t.capacity() - t.len(), room, "{} slots in a table of {}", t.len(), t.capacity());
        *c = t;
        (c.len(), c.capacity())
    })
}

/// Tests: SEGMENTS's length and capacity.
#[cfg(any(test, feature = "pg_test"))]
pub(crate) fn slot_table() -> (usize, usize) {
    SEGMENTS.with(|c| {
        let c = c.borrow();
        (c.len(), c.capacity())
    })
}

/// Tests: re-keys this backend's mapped segments of `rel` under chain ids its manifest never
/// holds, as the slots of segments another backend merged away are: `prune_slots` frees them (and
/// their metadata). How many it moved.
#[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
pub(crate) fn make_obsolete(rel: &PgRelation) -> usize {
    drop_list(rel);
    // SAFETY: an open relation's locator.
    let l = unsafe { (*rel.as_ptr()).rd_locator };
    let mine = |k: &Key| (k.0, k.1, k.2) == (l.spcOid.to_u32(), l.dbOid.to_u32(), l.relNumber.to_u32());
    SEGMENTS.with(|c| {
        let mut c = c.borrow_mut();
        let keys: Vec<Key> = c.keys().filter(|k| mine(k)).copied().collect();
        for k in &keys {
            let slot = c.remove(k).expect("a key just listed");
            c.insert((k.0, k.1, k.2, k.3, k.4 | 1 << 62), slot);
        }
        keys.len()
    })
}

/// Tests: forgets this backend's segment list, mapped segments, exclusions and pending rows' segment
/// of `index`, as a backend that never read it.
#[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
pub(crate) fn forget(index: &PgRelation) {
    drop_list(index);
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

    /// A position `o` pages past ordinal `base` (wrapping), at byte `offset`.
    fn pos(base: u32, o: u32, offset: u16) -> PendingPos {
        PendingPos { block: 100 + o, ordinal: base.wrapping_add(o), offset }
    }

    /// R20's planner: keep, drop and read for each case, away from and across the ordinal wrap.
    #[test]
    fn plan_ranges_cases() {
        for base in [0u32, 7, u32::MAX - 2, u32::MAX] {
            let at = |o: u32, off: u16| pos(base, o, off);
            let (a, b, c) = (at(0, 24), at(2, 300), at(4, 100));
            let parts = [(a, b), (b, c)];
            let plan = |head, tail, v| plan_ranges(&parts, head, tail, v);
            let rp = |keep: &[usize], drop: &[usize], read: &[(PendingPos, PendingPos)]| RangePlan { keep: keep.to_vec(), drop: drop.to_vec(), read: read.to_vec() };
            // Same, with new rows: keep all, read [newest end, tail)
            let tail = at(6, 40);
            assert_eq!(plan(a, tail, Same), rp(&[0, 1], &[], &[(c, tail)]), "base {base}");
            // Same, with no new rows: nothing read
            assert_eq!(plan(a, c, Same), rp(&[0, 1], &[], &[]), "base {base}");
            // Moved, the head inside [a, b): drop it, keep [b, c), read [h, b) and [c, tail)
            let h = at(1, 64);
            assert_eq!(plan(h, tail, Moved), rp(&[1], &[0], &[(h, b), (c, tail)]), "base {base}");
            assert_eq!(plan(h, c, Moved), rp(&[1], &[0], &[(h, b)]), "base {base}: no new rows");
            // Moved, the head at a part's end: that part dropped, nothing of it read
            assert_eq!(plan(b, tail, Moved), rp(&[1], &[0], &[(c, tail)]), "base {base}");
            // Moved, every part before the head: exactly [head, tail)
            let h2 = at(5, 8);
            assert_eq!(plan(h2, tail, Moved), rp(&[], &[0, 1], &[(h2, tail)]), "base {base}");
            assert_eq!(plan(c, tail, Moved), rp(&[], &[0, 1], &[(c, tail)]), "base {base}: the head at the newest end");
            // Moved, the head inside the newest part: every part dropped
            let h3 = at(3, 10);
            assert_eq!(plan(h3, tail, Moved), rp(&[], &[0, 1], &[(h3, tail)]), "base {base}");
            // Expired: exactly [head, tail), whatever the positions
            assert_eq!(plan(a, tail, Expired), rp(&[], &[0, 1], &[(a, tail)]), "base {base}");
            assert_eq!(plan(h, tail, Expired), rp(&[], &[0, 1], &[(h, tail)]), "base {base}");
            // no parts: [head, tail), or nothing for an empty list
            assert_eq!(plan_ranges(&[], a, tail, Same), rp(&[], &[], &[(a, tail)]), "base {base}");
            assert_eq!(plan_ranges(&[], a, a, Expired), rp(&[], &[], &[]), "base {base}");
        }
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

/// Pending parts built from ranges of the list (`bitbm25.enable_pending_reuse`, R20), and the
/// rows read into them.
pub(crate) static PENDING_PART_BUILDS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub(crate) static PENDING_ROWS_ADDED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Compactions of pending parts (R20), and the rows they rewrote.
pub(crate) static PENDING_COMPACTIONS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub(crate) static PENDING_ROWS_REWRITTEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Pending parts built while opening views (both modes), and the largest compaction's bytes
/// since `prepared_mark` (EXPLAIN's "Pending Prepared" and "Pending Peak").
static PREPARED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static PEAK: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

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

/// The index as `open_view` opens it under `meta`, its pending rows built into nothing (fixes-fr6 I2):
/// the view without them; the parts of them this backend's cache holds that R20's planner keeps
/// for the view's list, under R16's rule (whatever `bitbm25.enable_pending_reuse` says: nothing is
/// built), whose segments a search reads; and the ranges of the list those leave, which a reader
/// streams (`pending::count_terms`), as part of the same `reread::current`. The cache is read, never
/// changed.
#[allow(clippy::type_complexity)]
pub(crate) fn open_held(rel: &PgRelation, meta: &Meta) -> Result<(View, Vec<PendingPart>, Vec<(PendingPos, PendingPos)>), Mismatch> {
    let view = open_captured(rel, meta, false, Some(Build::WaitForBuilder))?;
    let (head, tail) = view.pending_at;
    let now = (view.incarnation, view.generation, validity_blocks(view.capture.blocks));
    let (validity, cached) = PENDING.with(|c| match c.borrow().get(&slot_key(rel, view.incarnation, 0)) {
        Some(e) => (cache_validity(e.at, now), e.parts.clone()),
        None => (Validity::Expired, Vec::new()),
    });
    // `pending_parts`' fast path: parts that cover exactly [head, tail) are all kept
    if validity != Validity::Expired && cached.first().is_some_and(|f| f.from == head) && cached.last().is_some_and(|l| l.to == tail) {
        return Ok((view, cached, Vec::new()));
    }
    let spans: Vec<_> = cached.iter().map(|p| (p.from, p.to)).collect();
    let plan = plan_ranges(&spans, head, tail, validity);
    let held = plan.keep.iter().map(|&i| cached[i].clone()).collect();
    Ok((view, held, plan.read))
}


/// Whether `v` still reads as the index does: the metapage's incarnation, generation and pending
/// list are as they were when `v` was opened (a rescan keeps its view while they are).
pub(crate) fn current(rel: &PgRelation, v: &View) -> bool {
    let m = read_meta(rel);
    (m.incarnation, m.generation, (m.pending.head, m.pending.tail)) == (v.incarnation, v.generation, v.pending_at)
}

/// Where a parallel participant's pending parts come from (C2).
pub(crate) enum PendingSource {
    /// None in the view: the leader's had no pending rows, or the participant builds the one
    /// logical segment from the leader's range when it needs it (`pending_from_entries`).
    None,
    /// The leader's parts: its own, or a worker's copies of the frame the leader shipped.
    Parts(Vec<PendingPart>),
}

/// The pending rows from `r.head` to `r.tail`, under the leader's descriptor and capture, as one
/// part: kind 2's logical segment, built by each participant that needs it (C2), the leader too. A page
/// that replay reused ends the query: the view is shared by then, and no participant may read another.
pub(crate) fn pending_from_entries(rel: &PgRelation, r: &PendingRef, desc: &Arc<Descriptor>, capture: Capture) -> PendingPart {
    PENDING_BUILDS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let rows = crate::pending::read_pending_under(rel, r, desc, capture).unwrap_or_else(|e| stamp_mismatch_error_in(*e, capture.began_in_recovery));
    let (seg, n) = build_pending(rel, desc, rows);
    PendingPart::of(r.head, r.tail, n, seg)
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
/// snapshot that could read them is open; on a standby, one that replay reused ends the query, as in
/// `pending_from_entries`); the pending rows as `pending` gives them.
pub(crate) fn open_entries(rel: &PgRelation, capture: Capture, desc: Arc<Descriptor>, entries: Arc<Vec<SegmentEntry>>, pending: PendingSource) -> View {
    let (incarnation, generation) = (capture.incarnation, capture.generation);
    require_current_format(entries.iter());
    // SAFETY: an open relation's locator.
    let l = unsafe { (*rel.as_ptr()).rd_locator };
    let key = |id: u64| (l.spcOid.to_u32(), l.dbOid.to_u32(), l.relNumber.to_u32(), incarnation, id);
    let parts = entries.iter().map(|e| segment_part(rel, &capture, e, &key, Build::WaitForBuilder).unwrap_or_else(|e| stamp_mismatch_error_in(*e, capture.began_in_recovery))).collect();
    let pending = match pending {
        PendingSource::Parts(parts) => parts,
        PendingSource::None => Vec::new(),
    };
    let options = from_relation(rel);
    View { generation, incarnation, options, entries, parts, pending, pending_at: Default::default(), desc, capture }
}

/// Entry `e`'s segment and exclusion as a part, from the backend's caches or read (and cached, once
/// read whole). Err: a page that isn't what its chain says.
fn segment_part(rel: &PgRelation, capture: &Capture, e: &SegmentEntry, key: &impl Fn(u64) -> Key, how: Build) -> Result<Part, Mismatch> {
    let seg = match SEGMENTS.with(|c| c.borrow().get(&key(e.chain.chain_id)).map(|s| s.seg.clone())) {
        Some(seg) => seg,
        None => {
            let (s, built, file) = cache::ensure_built(rel, capture.incarnation, capture.blocks, e, how)?;
            put_slot(key(e.chain.chain_id), s.clone(), built, file, cache::segment_path(rel, capture.incarnation, e));
            s
        }
    };
    with_exclusion(rel, capture, e, key, seg)
}

#[cfg(any(test, feature = "pg_test"))]
thread_local! {
    /// Tests: run by `put_slot` with the slot's path before it records the slot (a file replaced
    /// or removed between its mapping and the slot's recording: Codex N7).
    pub(crate) static BEFORE_PUT_SLOT: std::cell::Cell<Option<fn(&std::path::Path)>> = const { std::cell::Cell::new(None) };
}

/// Puts `seg` (mapped from the file at `path` whose id is `file`, taken from the open file it was
/// mapped from: Codex N7) in its slot with a new token, and returns the token. Measure builds
/// note that id and the path (`mappings`' unlinked count).
fn put_slot(k: Key, seg: Segment, verified: bool, file: Option<cache::FileId>, path: std::path::PathBuf) -> u64 {
    #[cfg(any(test, feature = "pg_test"))]
    if let Some(f) = BEFORE_PUT_SLOT.with(|h| h.get()) {
        f(&path);
    }
    let token = TOKENS.with(|t| {
        t.set(t.get() + 1);
        t.get()
    });
    #[cfg(feature = "measure")]
    let file = file.map(|id| (id, path));
    #[cfg(not(feature = "measure"))]
    let _ = (file, path);
    SEGMENTS.with(|c| {
        c.borrow_mut().insert(
            k,
            Slot {
                seg,
                verified,
                token,
                #[cfg(feature = "measure")]
                file,
            },
        )
    });
    token
}

/// `seg` with entry `e`'s exclusion, from the backend's cache or read (and cached, once read whole).
fn with_exclusion(rel: &PgRelation, capture: &Capture, e: &SegmentEntry, key: &impl Fn(u64) -> Key, seg: Segment) -> Result<Part, Mismatch> {
    let Some(c) = e.exclusion else { return Ok(Part::new(seg, None)) };
    let ex = match EXCLUSIONS.with(|x| x.borrow().get(&key(c.chain_id)).cloned()) {
        Some(ex) => ex,
        None => {
            let bytes = read_chain(rel, &c, Kind::Exclusion, capture.blocks)?;
            let ex = seg.exclusion_from_bytes(bytes.as_ref()).unwrap_or_else(|err| crate::diag::raise_engine(err, crate::diag::EngineAt::Other));
            EXCLUSIONS.with(|x| x.borrow_mut().insert(key(c.chain_id), ex.clone()));
            ex
        }
    };
    Ok(Part::new(seg, Some(ex)))
}

/// The view a VACUUM's maintenance reads (F6, Codex I1): the manifest's entries under the
/// descriptor, with `open`'s housekeeping, but no part built and no pending rows: maintenance
/// builds each part it uses from a verified mapping (`vacuum_part`, `Merger::open`), so no
/// exclusion is ever read against bytes not yet proved the segment's, and nothing it doesn't use
/// is checksummed.
pub(crate) fn open_for_maintenance(rel: &PgRelation) -> View {
    open_parts(rel, false, None)
}

fn open(rel: &PgRelation, with_pending: bool, how: Build) -> View {
    open_parts(rel, with_pending, Some(how))
}

/// The view of `rel` as its metapage is now, each segment's part opened as `how` says (None: no
/// parts, a VACUUM's). A query (`how`) reads the manifest only when it isn't the one this backend
/// keeps (`SegmentList`); it prunes what the backend's caches hold of the index then, since only
/// another manifest or incarnation makes any of it obsolete. Where replay reuses a page of it
/// meanwhile, the view is opened again (`reread::current`).
fn open_parts(rel: &PgRelation, with_pending: bool, how: Option<Build>) -> View {
    reread::current(rel, |meta| open_captured(rel, meta, with_pending, how))
}

// what a query's opening returns takes no more room for the page it may meet instead
const _: () = {
    use std::mem::size_of;
    assert!(size_of::<Result<View, Mismatch>>() == size_of::<View>());
    assert!(size_of::<Result<Part, Mismatch>>() == size_of::<Part>());
    assert!(size_of::<Result<Vec<PendingPart>, Mismatch>>() == size_of::<Vec<PendingPart>>());
};

/// `open_parts` under a metapage already read. Err: a page of the index that isn't what a reference to
/// it says; what the backend's caches took until then was read whole.
pub(crate) fn open_captured(rel: &PgRelation, meta: &Meta, with_pending: bool, how: Option<Build>) -> Result<View, Mismatch> {
    let capture = Capture::of(meta);
    let desc = crate::descriptor::try_read_descriptor(rel, meta)?; // refuses another analysis version
    let kept = how.and_then(|_| listed(rel, meta));
    let read = kept.is_none();
    let entries = match kept {
        Some(kept) => kept,
        None => {
            let mut segments = try_read_manifest(rel, meta)?.segments;
            require_current_format(&segments);
            if how.is_some() {
                segments.iter_mut().for_each(|e| e.pages = Runs::default());
            }
            Arc::new(segments)
        }
    };
    let l = locator(rel);
    let key = |id: u64| (l.0, l.1, l.2, meta.incarnation, id);
    let mut parts = Vec::new();
    if let Some(how) = how {
        parts.reserve_exact(entries.len());
        for e in entries.iter() {
            parts.push(segment_part(rel, &capture, e, &key, how)?);
        }
    }
    if read {
        // forget what this index no longer uses, and what indexes that are gone did (not in a VACUUM,
        // which reads a manifest at every opening, once under the structure lock)
        prune_slots_at(rel, meta.incarnation, &entries);
        if how.is_some() {
            forget_gone(rel);
        }
        PENDING.with(|c| c.borrow_mut().retain(|k, _| (k.0, k.1, k.2) != l || k.3 == meta.incarnation));
        crate::scan::cost::forget_segments(l, meta.incarnation, meta.generation);
        if how.is_some() {
            LISTS.with(|c| c.borrow_mut().insert(rel.oid(), SegmentList { at: (l, meta.incarnation, meta.generation), entries: entries.clone() }));
        }
    }
    let options = from_relation(rel);
    let pending = if with_pending { pending_parts(rel, meta, &desc, capture, key(0))? } else { Vec::new() };
    cache::sweep(rel, meta.incarnation, &entries, false);
    Ok(View { generation: meta.generation, incarnation: meta.incarnation, options, entries, parts, pending, pending_at: (meta.pending.head, meta.pending.tail), desc, capture })
}
