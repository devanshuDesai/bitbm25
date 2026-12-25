//! Read-only observers for measurement builds (feature `measure`; write-path R30): the SQL
//! functions `bitbm25.measure_*`, the setting `bitbm25.trace_swaps`, and a counting global
//! allocator. Test builds (`pg_test`, `injection_points`) have them too; release builds have none
//! of it. Nothing here changes an index: `measure_hold_structure_lock` only holds a lock (and only
//! a superuser may call it).

#[cfg(not(test))]
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::time::Duration;

use pgrx::prelude::*;
use pgrx::{GucContext, GucFlags, GucRegistry, GucSetting, PgRelation};

use crate::page::manifest::Delta;

/// Raw INSERTs whose preflight analyzed the row in full, no bound having proved it safe (C16).
pub(crate) static PREFLIGHT_CHECKED: AtomicU64 = AtomicU64::new(0);
/// Microseconds spent building pending rows into segments (`view::build_pending`).
pub(crate) static BUILD_US: AtomicU64 = AtomicU64::new(0);
/// An inserter's waits for the structure lock, each from its first failed try to the lock taken
/// (or the wait's end), their microseconds and polls, in all and by path (`PathWaits`); its flushes
/// and theirs (from the structure lock taken to its release). Cumulative in the process.
static WAITS: AtomicU64 = AtomicU64::new(0);
static WAIT_US: AtomicU64 = AtomicU64::new(0);
static POLLS: AtomicU64 = AtomicU64::new(0);
static FLUSHES: AtomicU64 = AtomicU64::new(0);
static FLUSH_US: AtomicU64 = AtomicU64::new(0);

/// One path's waits and their microseconds.
struct PathWaits {
    waits: AtomicU64,
    us: AtomicU64,
}

impl PathWaits {
    const fn new() -> PathWaits {
        PathWaits { waits: AtomicU64::new(0), us: AtomicU64::new(0) }
    }
}

static THRESHOLD_WAITS: PathWaits = PathWaits::new();
static EXTEND_WAITS: PathWaits = PathWaits::new();
static PUBLICATION_WAITS: PathWaits = PathWaits::new();

/// `path`'s counters. The match is exhaustive and nothing is indexed, so a new `Waiter` variant
/// doesn't compile until it has counters of its own: a wait's count, which runs as a cancel
/// unwinds through it, can't panic.
fn path_waits(path: crate::page::manifest::Waiter) -> &'static PathWaits {
    use crate::page::manifest::Waiter;
    match path {
        Waiter::Threshold => &THRESHOLD_WAITS,
        Waiter::Extend => &EXTEND_WAITS,
        Waiter::Publication => &PUBLICATION_WAITS,
    }
}

/// One wait for the structure lock ended (`manifest::structure_lock_polling`).
pub(crate) fn waited(path: crate::page::manifest::Waiter, us: u64, polls: u64) {
    WAITS.fetch_add(1, Relaxed);
    WAIT_US.fetch_add(us, Relaxed);
    POLLS.fetch_add(polls, Relaxed);
    let p = path_waits(path);
    p.waits.fetch_add(1, Relaxed);
    p.us.fetch_add(us, Relaxed);
}

pub(crate) fn flushed(d: Duration) {
    FLUSHES.fetch_add(1, Relaxed);
    FLUSH_US.fetch_add(d.as_micros() as u64, Relaxed);
}

/// The process's Rust heap: the system's allocator, counting the bytes live and the most live
/// since the scope was opened (`measure_heap_scope`). Postgres's palloc isn't counted. (The test
/// harness process has its own allocator, `alloc_probe`; the backend has this one.)
#[cfg(not(test))]
struct Counting;
static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
/// The attempt scope's own peak (C17), apart from `measure_heap_scope`'s, which it never resets.
static ATTEMPT_PEAK: AtomicUsize = AtomicUsize::new(0);
/// The most the heap held since the innermost AM site (`site`) last began or resumed.
static SITE_PEAK: AtomicUsize = AtomicUsize::new(0);

#[cfg(not(test))]
fn grew(n: usize) {
    let live = LIVE.fetch_add(n, Relaxed) + n;
    PEAK.fetch_max(live, Relaxed);
    ATTEMPT_PEAK.fetch_max(live, Relaxed);
    SITE_PEAK.fetch_max(live, Relaxed);
}

// SAFETY: forwards every call to System, counting sizes.
#[cfg(not(test))]
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(l) };
        if !p.is_null() {
            grew(l.size());
        }
        p
    }
    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        let p = unsafe { System.alloc_zeroed(l) };
        if !p.is_null() {
            grew(l.size());
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        unsafe { System.dealloc(p, l) };
        LIVE.fetch_sub(l.size(), Relaxed);
    }
    /// The new block is counted before the old one is freed (C15): a moving realloc holds both
    /// at once, and the peak says so. A growing one is so counted always; a shrinking one when it
    /// moved (Codex M1: System shrinks an over-aligned block by alloc, copy and free), else it
    /// frees only its tail.
    unsafe fn realloc(&self, p: *mut u8, l: Layout, size: usize) -> *mut u8 {
        let q = unsafe { System.realloc(p, l, size) };
        if !q.is_null() {
            if size >= l.size() || q != p {
                grew(size);
                LIVE.fetch_sub(l.size(), Relaxed);
            } else {
                LIVE.fetch_sub(l.size() - size, Relaxed);
            }
        }
        q
    }
}

#[cfg(not(test))]
#[global_allocator]
static COUNTING: Counting = Counting;

/// The process's Rust heap live now.
#[cfg_attr(not(any(test, feature = "pg_test")), allow(dead_code))]
pub(crate) fn live_heap() -> usize {
    LIVE.load(Relaxed)
}

/// An attempt's heap peak over its phases (C17, I38), with its own base and peak
/// (`ATTEMPT_PEAK`), never touching `measure_heap_scope`'s: `open` starts it at what is live;
/// `pruned(freed)` lowers its base by only the bytes pruning freed of what was live before the
/// attempt (so freed caches never credit the attempt) and starts its peak again, keeping the peak
/// the earlier phases reached above their bases. `peak` is the largest.
/// Task 10's attempt opens one; until then only the tests do.
#[cfg_attr(not(any(test, feature = "pg_test")), allow(dead_code))]
pub(crate) struct AttemptScope {
    base: usize,
    earlier: usize,
}

#[cfg_attr(not(any(test, feature = "pg_test")), allow(dead_code))]
impl AttemptScope {
    pub(crate) fn open() -> AttemptScope {
        let live = LIVE.load(Relaxed);
        ATTEMPT_PEAK.store(live, Relaxed);
        AttemptScope { base: live, earlier: 0 }
    }

    /// The next phase, after pruning freed `freed` bytes held before the attempt began.
    pub(crate) fn pruned(&mut self, freed: usize) {
        self.earlier = self.peak();
        self.base = self.base.saturating_sub(freed);
        ATTEMPT_PEAK.store(LIVE.load(Relaxed), Relaxed);
    }

    pub(crate) fn peak(&self) -> usize {
        let now = ATTEMPT_PEAK.load(Relaxed).max(LIVE.load(Relaxed)).saturating_sub(self.base);
        now.max(self.earlier)
    }
}

/// What this process's claims did since it started (`measure_claims`; R14, I45): the blocks they
/// extended outside any metapage hold, and inside holds, the most one hold extended, the blocks a
/// hold had to repair (0 once the repair runs before the hold), the most one repair step added
/// (one `ExtendBufferedRelBy` call), and the pending appends that read the file's length (only
/// those that needed a new page).
static PRE_EXTENDED: AtomicU64 = AtomicU64::new(0);
static HOLD_EXTENDED: AtomicU64 = AtomicU64::new(0);
static MAX_HOLD_EXTENDED: AtomicU64 = AtomicU64::new(0);
static HOLD_REPAIRED: AtomicU64 = AtomicU64::new(0);
static MAX_REPAIR_STEP: AtomicU64 = AtomicU64::new(0);
static APPEND_SIZE_READS: AtomicU64 = AtomicU64::new(0);

/// A claim extended the file by `n` blocks outside any hold.
pub(crate) fn pre_extended(n: u32) {
    PRE_EXTENDED.fetch_add(u64::from(n), Relaxed);
}

/// A hold of the metapage extended the file by `n` new blocks.
pub(crate) fn hold_extended(n: u32) {
    HOLD_EXTENDED.fetch_add(u64::from(n), Relaxed);
    MAX_HOLD_EXTENDED.fetch_max(u64::from(n), Relaxed);
}

/// A hold of the metapage repaired a file shorter than its `blocks` by `n` blocks.
pub(crate) fn hold_repaired(n: u32) {
    HOLD_REPAIRED.fetch_add(u64::from(n), Relaxed);
}

/// One repair step (one extension call, outside any hold) added `n` blocks.
pub(crate) fn repair_step(n: u32) {
    MAX_REPAIR_STEP.fetch_max(u64::from(n), Relaxed);
}

/// A pending append that needed a new page read the file's length.
pub(crate) fn append_size_read() {
    APPEND_SIZE_READS.fetch_add(1, Relaxed);
}

// ---- the AM's sites, A1 to A6 (R14's classes; RC-I9, I9) ----

/// An AM memory class of R14's table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Am {
    /// Planning's decoded manifest.
    A1,
    /// Planning's collections: groups, candidates and rejection keys.
    A2,
    /// The metadata the attempt's mappings hold, and their slots.
    A3,
    /// The merge claim's manifest decode in its first hold.
    A4,
    /// The claim retained and the output's page list.
    A5,
    /// The swap's working storage.
    A6,
}

#[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
impl Am {
    pub(crate) const ALL: [Am; 6] = [Am::A1, Am::A2, Am::A3, Am::A4, Am::A5, Am::A6];

    pub(crate) fn name(self) -> &'static str {
        match self {
            Am::A1 => "A1",
            Am::A2 => "A2",
            Am::A3 => "A3",
            Am::A4 => "A4",
            Am::A5 => "A5",
            Am::A6 => "A6",
        }
    }
}

/// One open site: its class, the level its heap began at (raised by what the sites inside it kept),
/// and the most above that level seen while it was the innermost.
#[derive(Clone, Copy)]
struct Frame {
    class: Am,
    base: usize,
    peak: usize,
}

/// Sites nest at most this deep.
const SITE_DEPTH: usize = 4;

thread_local! {
    /// Whether an inserter attempt is armed: sites outside one measure nothing.
    static ATTEMPT_ON: Cell<bool> = const { Cell::new(false) };
    static DEPTH: Cell<usize> = const { Cell::new(0) };
    static FRAMES: [Cell<Frame>; SITE_DEPTH] = const { [const { Cell::new(Frame { class: Am::A1, base: 0, peak: 0 }) }; SITE_DEPTH] };
    /// The most each class's sites held above their levels in the attempt, by class.
    static SITES: [Cell<usize>; 6] = const { [const { Cell::new(0) }; 6] };
}

/// An attempt begins (`on`) or ends: its sites are zeroed and measured only while it lasts.
pub(crate) fn sites_attempt(on: bool) {
    ATTEMPT_ON.set(on);
    DEPTH.set(0);
    SITES.with(|s| s.iter().for_each(|c| c.set(0)));
}

/// What each class's sites held above their levels in the attempt that last ran, by class.
#[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
pub(crate) fn site_peaks() -> [usize; 6] {
    SITES.with(|s| std::array::from_fn(|i| s[i].get()))
}

/// An open site. Closing it (dropping it) records the heap it held above its level, if an attempt
/// is armed, as its class's measured peak: the most over every site of the class.
pub(crate) struct AmSite(bool);

/// Opens a site of `class`. A site inside another is the inner class's own: what it kept
/// (retained after it closed) and what it held while open are not the outer site's. At most four
/// deep, and none outside an armed attempt.
pub(crate) fn site(class: Am) -> AmSite {
    let depth = DEPTH.get();
    if !ATTEMPT_ON.get() || depth == SITE_DEPTH {
        return AmSite(false);
    }
    let live = LIVE.load(Relaxed);
    FRAMES.with(|f| {
        if depth > 0 {
            // the outer site is paused: its peak so far is banked
            let mut o = f[depth - 1].get();
            o.peak = o.peak.max(SITE_PEAK.load(Relaxed).saturating_sub(o.base));
            f[depth - 1].set(o);
        }
        f[depth].set(Frame { class, base: live, peak: 0 });
    });
    DEPTH.set(depth + 1);
    SITE_PEAK.store(live, Relaxed);
    AmSite(true)
}

impl Drop for AmSite {
    fn drop(&mut self) {
        if !self.0 {
            return;
        }
        let depth = DEPTH.get() - 1;
        let live = LIVE.load(Relaxed);
        FRAMES.with(|f| {
            let me = f[depth].get();
            let peak = me.peak.max(SITE_PEAK.load(Relaxed).max(live).saturating_sub(me.base));
            SITES.with(|s| {
                let c = &s[me.class as usize];
                c.set(c.get().max(peak));
            });
            if depth > 0 {
                // the outer site resumes with what this one kept left out of its own level
                let mut o = f[depth - 1].get();
                o.base += live.saturating_sub(me.base);
                f[depth - 1].set(o);
                SITE_PEAK.store(live, Relaxed);
            }
        });
        DEPTH.set(depth);
    }
}

/// `bitbm25.trace_swaps`: a LOG line per swap (Task 3: flushes and exclusion swaps).
pub(crate) static TRACE_SWAPS: GucSetting<bool> = GucSetting::<bool>::new(false);

/// `bitbm25.measure_publication_gate` (I16; an `i32` advisory key, M13): 0 is off. Just before the
/// inserter merge's publication takes the structure lock it waits until it can take the advisory
/// lock of this key shared (the benchmark's driver holds it exclusive), so a merge parks after its
/// flush, assembly, claims and copy, and the competing hold starts then.
pub(crate) static PUBLICATION_GATE: GucSetting<i32> = GucSetting::<i32>::new(0);

/// The publication gate, if one is set: polls `pg_try_advisory_lock_shared(key)` every 1 ms under
/// the extension's wait event, `stop` asked after each failed try, and unlocks it once taken.
/// False: the stop said so.
pub(crate) fn publication_gate(stop: &dyn Fn() -> bool) -> bool {
    let key = PUBLICATION_GATE.get();
    if key == 0 {
        return true;
    }
    let event = crate::cache::structure_wait_event();
    // the tag `pg_try_advisory_lock_shared(bigint)` takes (SET_LOCKTAG_INT64)
    let k = i64::from(key);
    // SAFETY: a plain read of this backend's database.
    let tag = pg_sys::LOCKTAG {
        locktag_field1: unsafe { pg_sys::MyDatabaseId }.to_u32(),
        locktag_field2: (k >> 32) as u32,
        locktag_field3: k as u32,
        locktag_field4: 1,
        locktag_type: pg_sys::LockTagType::LOCKTAG_ADVISORY as u8,
        locktag_lockmethodid: pg_sys::USER_LOCKMETHOD as u8,
    };
    const MODE: pg_sys::LOCKMODE = pg_sys::ShareLock as pg_sys::LOCKMODE;
    loop {
        // SAFETY: a session-level advisory lock tried without waiting, released at once.
        unsafe {
            if pg_sys::LockAcquire(&tag, MODE, true, true) != pg_sys::LockAcquireResult::LOCKACQUIRE_NOT_AVAIL {
                pg_sys::LockRelease(&tag, MODE, true);
                return true;
            }
        }
        if stop() {
            return false;
        }
        // SAFETY: this backend's latch, waited on and reset as the structure lock's polling does.
        unsafe {
            pg_sys::WaitLatch(pg_sys::MyLatch, (pg_sys::WL_LATCH_SET | pg_sys::WL_TIMEOUT | pg_sys::WL_EXIT_ON_PM_DEATH) as i32, 1, event);
            pg_sys::ResetLatch(pg_sys::MyLatch);
        }
    }
}

pub(crate) fn register_gucs() {
    GucRegistry::define_int_guc(
        c"bitbm25.measure_publication_gate",
        c"Measurement builds: parks the inserter merge's publication on an advisory lock.",
        c"Before an inserter merge's publication takes the structure lock it waits until it can take the advisory lock of this key shared; 0 is off.",
        &PUBLICATION_GATE,
        0,
        i32::MAX,
        GucContext::Suset,
        GucFlags::default(),
    );
    GucRegistry::define_bool_guc(
        c"bitbm25.trace_swaps",
        c"Measurement builds: logs each swap of an index's manifest.",
        c"A LOG line per flush and exclusion swap: the index, the generation it published, its WAL position, who swapped and the segments it added.",
        &TRACE_SWAPS,
        GucContext::Suset,
        GucFlags::default(),
    );
}

/// Who is claiming, or swapping: the kind of the work in progress, for the trace's `who=` and each
/// extension window's `kind` (I44). An inserter's flush, an inserter's merge (its attempt, whole),
/// a swap's own claim for its manifest, VACUUM, the pending append, the repair of a short file at
/// the start of a claim, or anything else.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Claimant {
    Other,
    Append,
    Flush,
    Merge,
    Manifest,
    Vacuum,
    Repair,
}

thread_local! {
    static CLAIMANT: Cell<Claimant> = const { Cell::new(Claimant::Other) };
}

impl Claimant {
    /// The kind a window names.
    fn name(self) -> &'static str {
        match self {
            Claimant::Other => "other",
            Claimant::Append => "append",
            Claimant::Flush => "flush",
            Claimant::Merge => "merge",
            Claimant::Manifest => "manifest",
            Claimant::Vacuum => "vacuum",
            Claimant::Repair => "repair",
        }
    }

    /// What a swap line's `who=` says of it: the inserter's flush and merge, VACUUM, or other.
    fn who(self) -> &'static str {
        match self {
            Claimant::Flush | Claimant::Merge => "inserter",
            Claimant::Vacuum => "vacuum",
            _ => "other",
        }
    }

    /// Marks this process's work as `self`'s until the guard is dropped (an error's unwinding too).
    pub(crate) fn enter(self) -> ClaimantGuard {
        ClaimantGuard(CLAIMANT.replace(self))
    }
}

pub(crate) struct ClaimantGuard(Claimant);

impl Drop for ClaimantGuard {
    fn drop(&mut self) {
        CLAIMANT.set(self.0);
    }
}

// ---- extension windows (`measure_extension_windows`; I15, I44, RC-I20) ----

/// Where a window sits in a claim's or a swap's work.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Site {
    /// An `ExtendBufferedRelBy` step outside a hold (a claim's pre-extension, a repair).
    Extend,
    /// An exclusive metapage hold of a claim (its `free_now` and any in-hold extension), or the
    /// pending append's, when it extended.
    Hold,
    /// The swap's metapage update.
    Swap,
    /// The structure lock, held from its take to its release (an inserter's merge, a flush,
    /// VACUUM, a new jsonb path).
    Publish,
}

impl Site {
    fn name(self) -> &'static str {
        match self {
            Site::Extend => "extend",
            Site::Hold => "hold",
            Site::Swap => "swap",
            Site::Publish => "publish",
        }
    }
}

/// One window: what kind of work held what site over which Unix microseconds, and the blocks it
/// extended and (for a hold) the pages it recorded for its claim.
#[derive(Clone, Copy)]
struct Window {
    kind: Claimant,
    site: Site,
    blocks: u32,
    pages: u32,
    start_us: i64,
    end_us: i64,
}

impl Window {
    const NONE: Window = Window { kind: Claimant::Other, site: Site::Extend, blocks: 0, pages: 0, start_us: 0, end_us: 0 };
}

/// The most windows kept between two reads: a static array, never the heap, so no attempt's scope
/// counts it.
const WINDOW_ROWS: usize = 8192;

struct Windows {
    len: usize,
    overflowed: bool,
    rows: [Window; WINDOW_ROWS],
}

static WINDOWS: std::sync::Mutex<Windows> = std::sync::Mutex::new(Windows { len: 0, overflowed: false, rows: [Window::NONE; WINDOW_ROWS] });

/// The current time as Unix microseconds (`GetCurrentTimestamp` counts from 2000-01-01).
fn unix_us() -> i64 {
    // SAFETY: a plain read of the clock.
    let now = unsafe { pg_sys::GetCurrentTimestamp() };
    now + 946_684_800_000_000
}

/// A window being held: its kind is the current claimant's, its start now; it is recorded when
/// dropped (an error's unwinding too), with its blocks and pages as set.
pub(crate) struct Open {
    kind: Claimant,
    site: Site,
    start_us: i64,
    blocks: u32,
    pages: u32,
    /// Recorded only if it extended the file (the pending append's hold, which is most often not
    /// one that grows it).
    only_extending: bool,
}

/// Opens a window at `site` for the claimant now at work.
pub(crate) fn open(site: Site) -> Open {
    Open { kind: CLAIMANT.get(), site, start_us: unix_us(), blocks: 0, pages: 0, only_extending: false }
}

impl Open {
    /// The window extended the file by `n` more blocks.
    pub(crate) fn blocks(&mut self, n: u32) {
        self.blocks += n;
    }

    /// The window's hold recorded `n` pages for its claim.
    pub(crate) fn pages(&mut self, n: u32) {
        self.pages = n;
    }

    /// Records the window only if it extended the file.
    pub(crate) fn only_extending(mut self) -> Open {
        self.only_extending = true;
        self
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        if self.only_extending && self.blocks == 0 {
            return;
        }
        let w = Window { kind: self.kind, site: self.site, blocks: self.blocks, pages: self.pages, start_us: self.start_us, end_us: unix_us() };
        // never poisoned: nothing under the lock can panic
        let mut all = WINDOWS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if all.len == WINDOW_ROWS {
            all.overflowed = true;
        } else {
            let at = all.len;
            all.rows[at] = w;
            all.len += 1;
        }
    }
}

/// This process's windows since the last call, which empties the list; an ERROR (and the list
/// emptied) if it overflowed.
fn take_windows() -> Vec<Window> {
    let mut all = WINDOWS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let (n, overflowed) = (all.len, all.overflowed);
    let out = all.rows[..n].to_vec();
    (all.len, all.overflowed) = (0, false);
    drop(all);
    if overflowed {
        // no error page for it: a measurement build's own error, named in its message
        pgrx::ereport!(
            PgLogLevel::ERROR,
            PgSqlErrorCode::ERRCODE_PROGRAM_LIMIT_EXCEEDED,
            format!("extension-windows-overflowed: bitbm25.measure_extension_windows kept {WINDOW_ROWS} windows and dropped later ones"),
            "Call bitbm25.measure_extension_windows() after every statement."
        );
    }
    out
}

/// A swap the trace logs once it is published: its kind and its segment counts.
pub(crate) struct Traced {
    kind: &'static str,
    before: usize,
    /// The segments the swap added and removed, as the manifest it wrote has them (a refused swap
    /// changes none).
    pub(crate) added: usize,
    pub(crate) removed: usize,
}

impl Traced {
    /// `d`'s line, with `segments` in the manifest before it, if traced: one line per publishing
    /// swap of any kind (a recycle or reclaim that finds nothing to do publishes nothing).
    pub(crate) fn of(d: &Delta, segments: usize) -> Option<Traced> {
        if !TRACE_SWAPS.get() {
            return None;
        }
        let kind = match d {
            Delta::AddSegments { flushed: Some(_), .. } => "flush",
            Delta::AddSegments { .. } => "add",
            Delta::ReplaceSegments { .. } => "merge",
            Delta::ReplaceExclusions { .. } => "exclusions",
            Delta::Recycle => "recycle",
            Delta::ReclaimInFlight => "reclaim",
            Delta::ReplaceSchema { .. } => "schema",
        };
        Some(Traced { kind, before: segments, added: 0, removed: 0 })
    }

    /// Logs the line of the swap just published at `generation`: its record ended at `lsn`, its
    /// manifest's pages were claimed by the record ending at `claim_lsn`, and `refused` says it
    /// published its claims unused and changed nothing else.
    pub(crate) fn log(self, rel: &PgRelation, incarnation: u64, generation: u64, lsn: u64, claim_lsn: u64, refused: bool) {
        let who = CLAIMANT.get().who();
        let Traced { kind, before, added, removed } = self;
        let index = rel.oid().to_u32();
        pgrx::log!(
            "bitbm25 swap: index={index} incarnation={incarnation} generation={generation} lsn={} kind={kind} who={who} op={} before={before} added={added} removed={removed} manifest_claim_lsn={} refused={}",
            lsn_text(lsn),
            crate::maintenance::current_op(index),
            lsn_text(claim_lsn),
            u8::from(refused)
        );
    }
}

/// The line of a swap's own claim for its manifest's pages, right after the claim and before the
/// manifest chain is written, `generation` being the one the swap publishes.
pub(crate) fn manifest_claim(rel: &PgRelation, incarnation: u64, generation: u64, c: &crate::page::alloc::Claimed) {
    if !TRACE_SWAPS.get() {
        return;
    }
    let s = c.stats;
    pgrx::log!(
        "bitbm25 manifest claim: index={} incarnation={incarnation} generation={generation} pages={} holds={} free_scans={} pre_extended={} hold_extended={} max_hold_extended={} lsn={}",
        rel.oid().to_u32(),
        c.claim.pages.text(),
        s.holds,
        s.free_scans,
        s.pre_extended,
        s.hold_extended,
        s.max_hold_extended,
        lsn_text(c.lsn)
    );
}

/// One hold of a claim over 64 pages, logged after its record and before the extension that may
/// follow (`bitbm25-claim-pre-extending`): what t/010 judges durability by.
pub(crate) fn claim_hold(rel: &PgRelation, hold: u32, pages: &crate::page::alloc::Runs, lsn: u64) {
    if TRACE_SWAPS.get() {
        pgrx::log!("bitbm25 claim: index={} hold={hold} pages={} lsn={}", rel.oid().to_u32(), pages.text(), lsn_text(lsn));
    }
}

/// `test_claim_private`'s claim: the owner's transaction id, its pages and the record's end.
#[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
pub(crate) fn claim_private(rel: &PgRelation, owner: u32, pages: &crate::page::alloc::Runs, lsn: u64) {
    if TRACE_SWAPS.get() {
        pgrx::log!("bitbm25 claim: index={} owner={owner} pages={} lsn={}", rel.oid().to_u32(), pages.text(), lsn_text(lsn));
    }
}

// ---- the inserter merge's lines (`bitbm25 insert merge:`) ----

/// `phase=selected`, before assembly: the run the attempt admitted. The inputs, and the estimate by
/// class: the engine's E1 to E12 by name (`PreparedMerge::estimate_terms`; E13 is the apart
/// `bound=`), then the AM's A1 to A6 at planning's manifest size. `generation` and `manifest` are
/// planning's, recorded when it captured the metadata, never read again. No pages: assembly
/// hasn't fixed them yet.
pub(crate) fn selected(rel: &PgRelation, merge: &::bitbm25::PreparedMerge, a: &crate::merge::Admission, generation: u64, manifest_bytes: u64) {
    if !TRACE_SWAPS.get() {
        return;
    }
    let ids: Vec<String> = a.inputs().iter().map(|i| i.chain_id.to_string()).collect();
    let (engine, bound) = a.engine();
    let am = a.terms(manifest_bytes);
    let estimate = am.and_then(|t| t.iter().try_fold(engine, |sum, &(_, b)| sum.checked_add(b))).map_or_else(|| "none".to_string(), |n| n.to_string());
    // the engine names a class `E1 rows`: its code is the first word, which a line's value may hold
    let class = |c: &str| c.split(' ').next().unwrap_or(c).to_string();
    let terms: Vec<String> = merge.estimate_terms().into_iter().map(|(c, b)| format!("{}:{b}", class(c))).chain(am.into_iter().flatten().map(|(c, b)| format!("{c}:{b}"))).collect();
    pgrx::log!(
        "bitbm25 insert merge: index={} phase=selected inputs={} generation={generation} manifest={manifest_bytes} budget={} estimate={estimate} bound={bound} terms={}",
        rel.oid().to_u32(),
        ids.join(","),
        a.budget(),
        terms.join(",")
    );
}

/// How an attempt's claim ended, for its `phase=claim` line.
pub(crate) enum ClaimEnd<'a> {
    /// Claimed these pages.
    Pages(&'a crate::page::alloc::Runs),
    /// No room on the metapage.
    Full,
    /// The manifest was this many encoded bytes, past what the admission allows.
    Grown(u64),
    /// The stop said so.
    Stopped,
}

/// `phase=claim`, after `try_claim` returns and before `-after-claim`: the pages (or why there are
/// none), its holds and free scans, the blocks it extended outside and inside holds, and the end
/// of its last hold's record. An early end logs its work all the same.
pub(crate) fn claim_phase(rel: &PgRelation, end: ClaimEnd<'_>, s: &crate::page::alloc::ClaimStats, lsn: u64) {
    if !TRACE_SWAPS.get() {
        return;
    }
    let what = match end {
        ClaimEnd::Pages(p) => format!("pages={}", p.text()),
        ClaimEnd::Full => "full".to_string(),
        ClaimEnd::Grown(bytes) => format!("grown={bytes}"),
        ClaimEnd::Stopped => "stopped".to_string(),
    };
    pgrx::log!(
        "bitbm25 insert merge: index={} phase=claim {what} holds={} free_scans={} pre_extended={} hold_extended={} max_hold_extended={} claim_lsn={}",
        rel.oid().to_u32(),
        s.holds,
        s.free_scans,
        s.pre_extended,
        s.hold_extended,
        s.max_hold_extended,
        lsn_text(lsn)
    );
}

/// `phase=grown at=swap`: the swap's admission, under the structure lock, refused the manifest as
/// it had grown to; the attempt ends `deferred_planning`.
pub(crate) fn grown_at_swap(rel: &PgRelation, a: &crate::merge::Admission, manifest_bytes: u64) {
    if !TRACE_SWAPS.get() {
        return;
    }
    let estimate = a.am(manifest_bytes).and_then(|am| a.engine().0.checked_add(am)).map_or_else(|| "none".to_string(), |n| n.to_string());
    pgrx::log!("bitbm25 insert merge: index={} phase=grown at=swap manifest={manifest_bytes} estimate={estimate} budget={}", rel.oid().to_u32(), a.budget());
}

/// `phase=end`, the attempt's last line: how it ended and the largest interval between two of its
/// checks for a pending interrupt (`max_check_gap_us`, I29), its clock restarted whenever an
/// injection point returned, so a park never counts as a gap.
pub(crate) fn attempt_end(index: u32, outcome: &str) {
    if TRACE_SWAPS.get() {
        pgrx::log!("bitbm25 insert merge: index={index} phase=end outcome={outcome} max_check_gap_us={}", GAP_MAX.get());
    }
}

thread_local! {
    static GAP_LAST: Cell<Option<std::time::Instant>> = const { Cell::new(None) };
    static GAP_MAX: Cell<u64> = const { Cell::new(0) };
}

/// An attempt begins: the gap clock starts, its largest interval zero.
pub(crate) fn gap_start() {
    GAP_MAX.set(0);
    GAP_LAST.set(Some(std::time::Instant::now()));
}

/// The attempt checked for a pending interrupt: the interval since the last check (or since an
/// injection point returned, or the start) is a gap.
pub(crate) fn gap_check() {
    if let Some(last) = GAP_LAST.get() {
        let now = std::time::Instant::now();
        GAP_MAX.set(GAP_MAX.get().max(u64::try_from(now.duration_since(last).as_micros()).unwrap_or(u64::MAX)));
        GAP_LAST.set(Some(now));
    }
}

/// An injection point returned: whatever it waited for isn't a gap, so the clock starts again.
pub(crate) fn gap_restart() {
    if GAP_LAST.get().is_some() {
        GAP_LAST.set(Some(std::time::Instant::now()));
    }
}

/// The attempt is over: the clock stops.
pub(crate) fn gap_stop() {
    GAP_LAST.set(None);
}

/// An LSN as Postgres 18 prints one.
fn lsn_text(lsn: u64) -> String {
    format!("{:X}/{:08X}", lsn >> 32, lsn as u32)
}

fn heap() -> (i64, i64) {
    let live = LIVE.load(Relaxed);
    (live as i64, PEAK.load(Relaxed).max(live) as i64)
}

/// Parallel workers an EXPLAIN (ANALYZE, FORMAT JSON) plan says were launched.
fn launched(plan: &serde_json::Value) -> i64 {
    match plan {
        serde_json::Value::Object(o) => o.iter().map(|(k, v)| if k == "Workers Launched" { v.as_i64().unwrap_or(0) } else { launched(v) }).sum(),
        serde_json::Value::Array(a) => a.iter().map(launched).sum(),
        _ => 0,
    }
}

/// One parallel worker's heap, as it reported it to its leader (`measure_pending_peaks`).
#[derive(Clone, Copy, Default)]
#[repr(C)]
pub(crate) struct WorkerHeap {
    pub(crate) participant: i32,
    pub(crate) pid: i32,
    pub(crate) peak: i64,
    pub(crate) live: i64,
    pub(crate) len: Option<i64>,
}

thread_local! {
    /// The workers' heaps the last parallel scan's leader took at its shutdown.
    static PARTICIPANTS: std::cell::RefCell<Vec<WorkerHeap>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// This process's heap, as a parallel worker reports it: its whole life's peak and what is live.
pub(crate) fn worker_heap(participant: i32, len: Option<i64>) -> WorkerHeap {
    let (live, peak) = heap();
    // SAFETY: this process's pid.
    WorkerHeap { participant, pid: unsafe { pg_sys::MyProcPid }, peak, live, len }
}

/// A leader takes its workers' reports.
pub(crate) fn took_workers(w: impl IntoIterator<Item = WorkerHeap>) {
    PARTICIPANTS.with(|p| p.borrow_mut().extend(w));
}

#[pg_schema]
mod bitbm25 {
    use super::*;

    /// Full counts this backend's count scans made since the last call (measurement builds).
    #[pg_extern(volatile, parallel_restricted)]
    fn measure_count_passes() -> i64 {
        crate::scan::count::PASSES.swap(0, Relaxed) as i64
    }

    /// Counts and aggregates this backend corrected for rows excluded while they ran, without a
    /// new pass, since the last call (measurement builds).
    #[pg_extern(volatile, parallel_restricted)]
    fn measure_count_corrections() -> i64 {
        crate::scan::count::CORRECTIONS.swap(0, Relaxed) as i64
    }

    /// This backend's pending builds since it started: whole lists (and kind 2's logical
    /// segments); parts built from ranges under `enable_pending_reuse`, the rows read into them,
    /// compactions and the rows they rewrote (R20); caches dropped past R16's window; the
    /// microseconds building; raw INSERTs whose preflight analyzed the row (measurement builds).
    #[pg_extern(volatile, parallel_restricted)]
    #[allow(clippy::type_complexity)]
    fn measure_pending_counters() -> TableIterator<
        'static,
        (
            name!(builds, i64),
            name!(part_builds, i64),
            name!(rows_added, Option<i64>),
            name!(compactions, Option<i64>),
            name!(rows_rewritten, Option<i64>),
            name!(expired, i64),
            name!(build_us, i64),
            name!(preflight_checked, i64),
        ),
    > {
        let n = |a: &AtomicU64| a.load(Relaxed) as i64;
        TableIterator::once((
            n(&crate::view::PENDING_BUILDS),
            n(&crate::view::PENDING_PART_BUILDS),
            Some(n(&crate::view::PENDING_ROWS_ADDED)),
            Some(n(&crate::view::PENDING_COMPACTIONS)),
            Some(n(&crate::view::PENDING_ROWS_REWRITTEN)),
            n(&crate::view::PENDING_EXPIRED),
            n(&BUILD_US),
            n(&PREFLIGHT_CHECKED),
        ))
    }

    /// This backend's slots of `index` (C18, I18, I38): its SEGMENTS and EXCLUSIONS slots, the
    /// bytes the segment slots map, those whose file (by its device and inode when mapped) is no
    /// longer the one at its path and their bytes, and the Rust heap the segment slots retain for
    /// their headers (`Segment::retained_metadata_bytes`, opening's scratch apart).
    #[pg_extern(volatile, parallel_restricted)]
    #[allow(clippy::type_complexity)]
    fn measure_mappings(index: PgRelation) -> TableIterator<'static, (name!(slots, i64), name!(mapped_bytes, i64), name!(unlinked, i64), name!(unlinked_bytes, i64), name!(metadata_bytes, i64))> {
        let rel = crate::am::open_bitbm25_index(index.oid());
        let m = crate::view::mappings(&rel);
        TableIterator::once((m.slots as i64, m.mapped_bytes as i64, m.unlinked as i64, m.unlinked_bytes as i64, m.metadata_bytes as i64))
    }

    /// The `terms=` line of the prepared merge of chains `inputs` of `index` (C17, I38): each
    /// class of the engine's estimate with its bytes (`PreparedMerge::estimate_terms`).
    #[pg_extern(volatile, parallel_unsafe)]
    fn measure_estimate_terms(index: PgRelation, inputs: Vec<i64>) -> String {
        let rel = crate::am::open_bitbm25_index(index.oid());
        crate::merge::estimate_terms(&rel, &inputs.iter().map(|&i| i as u64).collect::<Vec<_>>())
    }

    /// This process's Rust heap: `open` starts a scope (its peak set to what is live) and returns
    /// both; otherwise what is live and the scope's peak, the scope staying open across
    /// statements until opened again (measurement builds).
    #[pg_extern(volatile, parallel_restricted)]
    fn measure_heap_scope(open: bool) -> TableIterator<'static, (name!(live, i64), name!(peak, i64))> {
        let live = LIVE.load(Relaxed);
        if open {
            PEAK.store(live, Relaxed);
            return TableIterator::once((live as i64, live as i64));
        }
        TableIterator::once((live as i64, PEAK.load(Relaxed).max(live) as i64))
    }

    /// Runs `query` (under EXPLAIN ANALYZE, which runs it once) inside the open heap scope: per
    /// participant (the leader 0, its parallel workers by number), its pid, the peak of its heap
    /// scope (a worker's: its whole life) and what is live after the query, and the serialized
    /// length of the pending parts it holds for `index`. Complete when every launched worker
    /// reported (R25: an incomplete sample is invalid; measurement builds).
    #[pg_extern(volatile, parallel_unsafe)]
    #[allow(clippy::type_complexity)]
    fn measure_pending_peaks(
        index: PgRelation,
        query: &str,
    ) -> TableIterator<'static, (name!(participant, i32), name!(pid, i32), name!(peak, i64), name!(live, i64), name!(len, Option<i64>), name!(complete, bool))> {
        let rel = crate::am::open_bitbm25_index(index.oid());
        PARTICIPANTS.with(|p| p.borrow_mut().clear());
        // SPI refuses EXPLAIN when read-only (a utility statement counts as a write), so it runs
        // with read_only = false, but through SPI_execute itself: pgrx's update() first assigns the
        // transaction an id (it marks the transaction mutable), which a sampled read must not get.
        // The call must leave this backend's transaction id as it found it (W0m's shape).
        // SAFETY: reads this backend's transaction state.
        let xid_before = unsafe { pg_sys::GetTopTransactionIdIfAny() };
        let explain = std::ffi::CString::new(format!("EXPLAIN (ANALYZE, FORMAT JSON) {query}")).unwrap_or_else(|e| panic!("{e}"));
        let (heap, plan) = Spi::connect(|_| {
            // SAFETY: inside Spi::connect's SPI_connect; the statement text is a valid C string.
            let rc = unsafe { pg_sys::SPI_execute(explain.as_ptr(), false, 0) };
            if rc != pg_sys::SPI_OK_UTILITY as i32 {
                error!("measure_pending_peaks: EXPLAIN returned SPI code {rc}");
            }
            let heap = heap(); // before the plan is read into this heap
            // SAFETY: SPI_execute just set SPI_tuptable and SPI_processed; SPI_getvalue palloc's
            // the text of row 0, column 1 in SPI's context, which SPI_finish frees.
            let text = unsafe {
                let t = pg_sys::SPI_tuptable;
                if t.is_null() || pg_sys::SPI_processed == 0 {
                    None
                } else {
                    let v = pg_sys::SPI_getvalue(*(*t).vals, (*t).tupdesc, 1);
                    (!v.is_null()).then(|| std::ffi::CStr::from_ptr(v).to_string_lossy().into_owned())
                }
            };
            let plan = text.map(|s| serde_json::from_str::<serde_json::Value>(&s).unwrap_or_else(|e| panic!("{e}")));
            (heap, plan)
        });
        // SAFETY: as above.
        if unsafe { pg_sys::GetTopTransactionIdIfAny() } != xid_before {
            error!("measure_pending_peaks: running the query assigned a transaction id; it must only read");
        }
        let launched = plan.as_ref().map_or(0, launched);
        drop(plan);
        let parts = crate::view::cached_parts(&rel);
        let len = (!parts.is_empty()).then(|| parts.iter().map(|p| p.len as i64).sum());
        drop(parts);
        let workers = PARTICIPANTS.with(|p| std::mem::take(&mut *p.borrow_mut()));
        let complete = workers.len() as i64 == launched;
        // the scope stays the query's: what reading the plan and the lengths took isn't kept
        PEAK.store((heap.1 as usize).max(LIVE.load(Relaxed)), Relaxed);
        // SAFETY: this backend's pid.
        let pid = unsafe { pg_sys::MyProcPid };
        let mut rows = vec![(0, pid, heap.1, heap.0, len, complete)];
        rows.extend(workers.into_iter().map(|w| (w.participant, w.pid, w.peak, w.live, w.len, complete)));
        TableIterator::new(rows)
    }

    /// The pending rows of the capture (`generation`; `head` and `tail` as `ordinal << 16 |
    /// offset`, -1 for the metapage's own) built as one segment, as a backend with no cache of
    /// the index builds them: the most heap the build held at once, and what holding its segment
    /// takes, both above what was live at the call. Incomplete (zeros) if the index is no longer
    /// at that capture. Run it in a fresh backend (measurement builds).
    #[pg_extern(volatile, parallel_unsafe)]
    fn measure_single_reference(index: PgRelation, generation: i64, head: i64, tail: i64) -> TableIterator<'static, (name!(peak, i64), name!(retained, i64), name!(complete, bool))> {
        let rel = crate::am::open_bitbm25_index(index.oid());
        let base = LIVE.load(Relaxed);
        let outer = PEAK.swap(base, Relaxed);
        let seg = crate::view::single_reference(&rel, generation, head, tail);
        let (live, peak) = (LIVE.load(Relaxed), PEAK.load(Relaxed).max(LIVE.load(Relaxed)));
        let complete = seg.is_some();
        drop(seg);
        PEAK.fetch_max(outer, Relaxed); // an open scope keeps its own peak
        let over = |n: usize| n.saturating_sub(base) as i64;
        TableIterator::once(if complete { (over(peak), over(live), true) } else { (0, 0, false) })
    }

    /// The pending list's rows in list order, from its records' heads (measurement builds).
    #[pg_extern(volatile, parallel_restricted)]
    fn measure_pending_ids(index: PgRelation) -> TableIterator<'static, (name!(ordinal, i64), name!(tid, pg_sys::ItemPointerData))> {
        let rel = crate::am::open_bitbm25_index(index.oid());
        let meta = crate::page::meta::read_meta(&rel);
        let tids = crate::pending::tids(&rel, &meta.pending, meta.blocks);
        TableIterator::new(tids.into_iter().enumerate().map(|(i, id)| (i as i64, crate::ids::unpack(id))))
    }

    /// Where every block of the index is (`test_page_accounting`'s columns; measurement builds).
    #[pg_extern(volatile, parallel_restricted)]
    fn measure_page_accounting(index: PgRelation) -> TableIterator<'static, (name!(reachable, i64), name!(free, i64), name!(retired, i64), name!(in_flight, i64), name!(unaccounted, i64))> {
        TableIterator::once(crate::page::blocks::page_accounting(&crate::am::open_bitbm25_index(index.oid())))
    }

    /// The metapage's generation and the manifest's segments, opening no segment, and the capture
    /// a matched reference is identified by (R25): the metapage's incarnation (its 64 bits as an
    /// int8) and the pending list's head and tail as `view::position_key` gives them
    /// (measurement builds).
    #[pg_extern(volatile, parallel_restricted)]
    fn measure_manifest_state(index: PgRelation) -> TableIterator<'static, (name!(generation, i64), name!(segments, i64), name!(incarnation, i64), name!(head, i64), name!(tail, i64), name!(free_runs, i64))> {
        let rel = crate::am::open_bitbm25_index(index.oid());
        let meta = crate::page::meta::read_meta(&rel);
        let m = crate::page::manifest::read_manifest(&rel, &meta);
        let key = crate::view::position_key;
        TableIterator::once((meta.generation as i64, m.segments.len() as i64, meta.incarnation as i64, key(meta.pending.head), key(meta.pending.tail), m.free.runs().len() as i64))
    }

    /// The same values as `measure_manifest_state`'s first three (the metapage's incarnation and
    /// generation, the manifest's segments), logged as one `bitbm25 anchor:` line carrying `label`
    /// (no whitespace) and returned: a quiescent reading the accounting replays the swap trace
    /// between (R18; measurement builds).
    #[pg_extern(volatile, parallel_restricted)]
    fn measure_anchor(index: PgRelation, label: &str) -> TableIterator<'static, (name!(incarnation, i64), name!(generation, i64), name!(segments, i64))> {
        if label.is_empty() || label.chars().any(|c| c.is_whitespace() || c.is_control()) {
            crate::diag::Diag::new("invalid-input", PgSqlErrorCode::ERRCODE_INVALID_PARAMETER_VALUE, format!("bitbm25.measure_anchor's label is {label:?}: it must be non-empty, with no whitespace"))
                .hint("A label is one word the log line carries as label=<word>.")
                .raise();
        }
        let rel = crate::am::open_bitbm25_index(index.oid());
        let meta = crate::page::meta::read_meta(&rel);
        let segments = crate::page::manifest::read_manifest(&rel, &meta).segments.len() as i64;
        let (incarnation, generation) = (meta.incarnation as i64, meta.generation as i64);
        pgrx::log!("bitbm25 anchor: label={label} index={} incarnation={incarnation} generation={generation} segments={segments}", rel.oid().to_u32());
        TableIterator::once((incarnation, generation, segments))
    }

    /// This process's claims since it started, cumulative (R14, I45; measurement builds): blocks
    /// extended outside any metapage hold, blocks extended inside holds, the most one hold
    /// extended, blocks a hold had to repair (0: the repair runs before the hold), the most one
    /// repair step added (one call, at most 64), and the pending appends that read the file's
    /// length (only those that needed a new page).
    #[pg_extern(volatile, parallel_restricted)]
    fn measure_claims() -> TableIterator<'static, (name!(pre_extended, i64), name!(hold_extended, i64), name!(max_hold_extended, i64), name!(hold_repaired, i64), name!(max_repair_step, i64), name!(append_size_reads, i64))> {
        let n = |a: &AtomicU64| a.load(Relaxed) as i64;
        TableIterator::once((n(&PRE_EXTENDED), n(&HOLD_EXTENDED), n(&MAX_HOLD_EXTENDED), n(&HOLD_REPAIRED), n(&MAX_REPAIR_STEP), n(&APPEND_SIZE_READS)))
    }

    /// This backend's extension windows since the last call, which empties the list (I15, I44,
    /// RC-I20; measurement builds). `kind` is the work's: append, flush, merge, manifest, vacuum,
    /// repair or other. `site` is `extend` (an extension step outside a metapage hold: a claim's
    /// pre-extension, a repair), `hold` (a claim's exclusive metapage hold, with its free scan and
    /// any extension in it; `blocks` what it extended, `pages` what it recorded for its claim), `swap`
    /// (the swap's metapage update) or `publish` (the structure lock, from its take to its
    /// release). Times are Unix microseconds. A static array of 8,192 windows: a call that finds
    /// it overflowed raises `extension-windows-overflowed`.
    #[pg_extern(volatile, parallel_restricted)]
    fn measure_extension_windows() -> TableIterator<'static, (name!(kind, String), name!(site, String), name!(blocks, i64), name!(pages, i64), name!(start_us, i64), name!(end_us, i64))> {
        TableIterator::new(take_windows().into_iter().map(|w| (w.kind.name().to_string(), w.site.name().to_string(), i64::from(w.blocks), i64::from(w.pages), w.start_us, w.end_us)).collect::<Vec<_>>())
    }

    /// The server's scratch bytes (I8; RC-I7, I10): every backend's and worker's scratch files of merges
    /// and temporary files of builds, summed in a named DSM segment. `live` is what is held now and `peak` the most since the last
    /// reset. With `reset`, a new interval begins (peak := live) and this is its first reading: it is
    /// defined against a quiescent state or a synchronized interval, and clears the bytes the meter
    /// missed only when no counted scratch is held. Raises `scratch-meter-incomplete` while any
    /// process wrote scratch it did not count (never a short count).
    #[pg_extern(volatile, parallel_restricted)]
    fn measure_scratch_server(reset: bool) -> TableIterator<'static, (name!(live, i64), name!(peak, i64))> {
        TableIterator::once(crate::scratch_server::reading(reset))
    }

    /// This process's inserter waits for the structure lock and their microseconds, its inserter
    /// flushes and theirs; then the waits' polls, and the waits and microseconds by path: past four
    /// times the threshold, to publish new jsonb paths, and to publish an inserter's merge
    /// (cumulative; measurement builds).
    #[pg_extern(volatile, parallel_restricted)]
    fn measure_waits() -> TableIterator<
        'static,
        (
            name!(waits, i64),
            name!(wait_us, i64),
            name!(flushes, i64),
            name!(flush_us, i64),
            name!(polls, i64),
            name!(threshold_waits, i64),
            name!(threshold_us, i64),
            name!(extend_waits, i64),
            name!(extend_us, i64),
            name!(publication_waits, i64),
            name!(publication_us, i64),
        ),
    > {
        let n = |a: &AtomicU64| a.load(Relaxed) as i64;
        TableIterator::once((
            n(&WAITS),
            n(&WAIT_US),
            n(&FLUSHES),
            n(&FLUSH_US),
            n(&POLLS),
            n(&THRESHOLD_WAITS.waits),
            n(&THRESHOLD_WAITS.us),
            n(&EXTEND_WAITS.waits),
            n(&EXTEND_WAITS.us),
            n(&PUBLICATION_WAITS.waits),
            n(&PUBLICATION_WAITS.us),
        ))
    }

    /// The most bytes this process's scratch files held at once since the last call: a merge's
    /// temporary files, counted as they are written (measurement builds).
    #[pg_extern(volatile, parallel_restricted)]
    fn measure_scratch_peak() -> i64 {
        ::bitbm25::take_scratch_peak() as i64
    }

    /// Takes the index's structure lock, waits for the advisory lock `signal_key` (which the
    /// caller's driver holds), releases the structure lock, then takes and releases it
    /// `reacquire` times, holding it 1 ms each. Returns when it released it first, in seconds
    /// since the Unix epoch. Changes no data; only a superuser may call it, since it can keep
    /// every writer of the index waiting (measurement builds).
    #[pg_extern(volatile, parallel_unsafe)]
    fn measure_hold_structure_lock(index: PgRelation, signal_key: i64, reacquire: i32) -> f64 {
        // SAFETY: reads the session's role.
        if !unsafe { pg_sys::superuser() } {
            crate::diag::Diag::new("permission-denied", PgSqlErrorCode::ERRCODE_INSUFFICIENT_PRIVILEGE, "bitbm25.measure_hold_structure_lock holds an index's structure lock: only a superuser may call it")
                .hint("Call it as a superuser (measurement builds only).")
                .raise();
        }
        let rel = crate::am::open_bitbm25_index(index.oid());
        let guard = crate::page::manifest::structure_lock(&rel, true).expect("waited for");
        Spi::run(&format!("SELECT pg_advisory_lock({signal_key})")).unwrap_or_else(|e| panic!("{e}"));
        drop(guard);
        // SAFETY: the current time, microseconds since 2000-01-01.
        let released = unsafe { pg_sys::GetCurrentTimestamp() } as f64 / 1e6 + 946_684_800.0;
        Spi::run(&format!("SELECT pg_advisory_unlock({signal_key})")).unwrap_or_else(|e| panic!("{e}"));
        for _ in 0..reacquire.max(0) {
            let held = crate::page::manifest::structure_lock(&rel, true).expect("waited for");
            // SAFETY: a plain sleep, interruptible as any.
            unsafe { pg_sys::pg_usleep(1000) };
            drop(held);
            pgrx::check_for_interrupts();
        }
        released
    }
}
