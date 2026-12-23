//! The one checked block access (write-path spec C11). Every chain and pending-list walk reads its
//! pages through `Walk::read`, which refuses a block the reference can't name (the metapage,
//! `InvalidBlockNumber`, which `ReadBuffer` takes as `P_NEW` and would extend the file, or a block
//! past the metapage's `blocks` captured with the reference) before it reads it, then checks the
//! page's stamp and uses the page under one shared lock. `check_tail` checks the pending list's
//! tail under the appender's exclusive lock, and `check_runs` the allocation runs whenever the
//! manifest is decoded or about to be published.

use pgrx::prelude::*;
use pgrx::PgRelation;

use super::alloc::Runs;
use super::chain::ReadError;
use super::manifest::Manifest;
use super::meta::{Meta, PendingPos, PendingRef};
use super::stamp::{self, Kind, Stamp};
use super::{Buf, Lock, BLCKSZ, CAPACITY, DATA_START};

/// A walk along one chain (or the pending list), page by page.
pub(crate) struct Walk {
    kind: Kind,
    chain_id: u64,
    /// The metapage's `blocks` captured with the reference: no block at or past it is read.
    bound: u32,
    /// The most pages the walk may take.
    pages: u32,
    /// A complete immutable chain: its last page ends it, and no earlier page does.
    terminated: bool,
    /// The ordinal the next page must have.
    ordinal: u32,
    steps: u32,
}

/// Refuses a block no reference may name, before anything reads it.
pub(crate) fn check_block(block: pg_sys::BlockNumber, bound: u32, ordinal: u32) -> Result<(), ReadError> {
    let why = if block == 0 {
        "is the metapage"
    } else if block == pg_sys::InvalidBlockNumber {
        "is InvalidBlockNumber"
    } else if block >= bound {
        "is at or past the index's recorded size"
    } else {
        return Ok(());
    };
    Err(ReadError::Link { ordinal, block, why })
}

impl Walk {
    /// A walk of a complete chain of `pages` pages from ordinal 0.
    pub(crate) fn chain(kind: Kind, chain_id: u64, pages: u32, bound: u32) -> Walk {
        Walk { kind, chain_id, bound, pages, terminated: true, ordinal: 0, steps: 0 }
    }

    /// A walk of the pending list from the page of ordinal `ordinal`, ending at a tail the caller
    /// captured (at most `bound` pages: the list can't hold more than the file).
    pub(crate) fn pending(ordinal: u32, bound: u32) -> Walk {
        Walk { kind: Kind::Pending, chain_id: 0, bound, pages: bound, terminated: false, ordinal, steps: 0 }
    }

    /// Checks `block` against the bound, locks it shared, checks the stamp (kind, chain, ordinal,
    /// `pd_special` exactly `BLCKSZ - stamp::SIZE`, and for a complete chain the terminator rule)
    /// and runs `f` on the page under that one lock: validation and use never separate.
    pub(crate) fn read<T>(&mut self, rel: &PgRelation, block: pg_sys::BlockNumber, f: impl FnOnce(&[u8; BLCKSZ], Stamp) -> T) -> Result<T, ReadError> {
        if self.steps >= self.pages {
            return Err(ReadError::Shape { why: "more pages walked than the reference declares" });
        }
        check_block(block, self.bound, self.ordinal)?;
        let b = Buf::read(rel.as_ptr(), block, Lock::Share);
        // SAFETY: a pinned, share-locked page of BLCKSZ bytes, used only while `b` holds it.
        let page = unsafe { &*b.page().cast::<[u8; BLCKSZ]>() };
        let s = self.check_locked(page, block)?;
        Ok(f(page, s))
    }

    /// The same checks on a page the caller already holds locked.
    pub(crate) fn check_locked(&mut self, page: &[u8; BLCKSZ], block: pg_sys::BlockNumber) -> Result<Stamp, ReadError> {
        let ordinal = self.ordinal;
        // SAFETY: a whole page.
        let Some(s) = (unsafe { stamp::get(page.as_ptr()) }) else { return Err(ReadError::Link { ordinal, block, why: "holds a page without a stamp" }) };
        if s.kind != self.kind as u8 || s.chain_id != self.chain_id || s.ordinal != ordinal {
            return Err(ReadError::Link { ordinal, block, why: "holds a page of another chain, kind or ordinal" });
        }
        if self.terminated {
            let last = self.steps + 1 == self.pages;
            if last && s.next != pg_sys::InvalidBlockNumber {
                return Err(ReadError::Link { ordinal, block: s.next, why: "follows the chain's last page (late terminator)" });
            }
            if !last && s.next == pg_sys::InvalidBlockNumber {
                return Err(ReadError::Link { ordinal, block: s.next, why: "ends the chain before its last page (early terminator)" });
            }
        }
        self.steps += 1;
        self.ordinal = self.ordinal.wrapping_add(1);
        Ok(s)
    }
}

/// The pending list's endpoints as the metapage gives them, before anything is read through
/// them: the tail and head are both block 0 (an empty list never written to, holding no row) or
/// neither; the list counts rows exactly when its head isn't its tail (a flush leaves the head at
/// the tail, on a page), and text bytes only when it counts rows (a row may have none); neither
/// end is a block no reference may name; the tail's offset is within a page.
pub(crate) fn check_endpoints(p: &PendingRef, blocks: pg_sys::BlockNumber) -> Result<(), ReadError> {
    let bad = |why| Err(ReadError::Shape { why });
    if (p.head.block == 0) != (p.tail.block == 0) {
        return bad("one end of the pending list is block 0 and the other isn't");
    }
    if p.tail.block == 0 {
        return if p.rows == 0 && p.bytes == 0 { Ok(()) } else { bad("a pending list with no page counts rows") };
    }
    if (p.head == p.tail) != (p.rows == 0) {
        return bad(if p.rows == 0 { "a pending list holding records counts no row" } else { "a pending list whose head is its tail counts rows" });
    }
    if p.rows == 0 && p.bytes != 0 {
        return bad("a pending list of no row counts text bytes");
    }
    check_block(p.head.block, blocks, p.head.ordinal)?;
    check_block(p.tail.block, blocks, p.tail.ordinal)?;
    if p.tail.offset as usize > CAPACITY || p.head.offset as usize > CAPACITY {
        return bad("a pending endpoint's offset is past a page");
    }
    Ok(())
}

/// `link`'s writable tail, under its exclusive lock, before the record starts: `page` is `tail`'s, a
/// pending page of its ordinal with no successor, exact special space, and `pd_lower` exactly at its
/// offset. The endpoints themselves are `check_endpoints`', asked first.
pub(crate) fn check_tail(page: &[u8; BLCKSZ], tail: PendingPos, blocks: pg_sys::BlockNumber) -> Result<(), ReadError> {
    let mut w = Walk { kind: Kind::Pending, chain_id: 0, bound: blocks, pages: 1, terminated: true, ordinal: tail.ordinal, steps: 0 };
    w.check_locked(page, tail.block)?;
    // SAFETY: a whole page; pd_lower is a u16 in its header.
    let lower = unsafe { (*page.as_ptr().cast::<pg_sys::PageHeaderData>()).pd_lower } as usize;
    if lower != DATA_START + tail.offset as usize {
        return Err(ReadError::Shape { why: "the pending tail's offset isn't where its page's records end" });
    }
    Ok(())
}

const OUTSIDE: &str = "an allocation run is outside the index";

/// Whether `r`'s runs are sorted, apart and inside an index of `blocks` blocks (decoded runs are taken
/// as stored).
fn inside(r: &Runs, blocks: pg_sys::BlockNumber) -> bool {
    r.runs().iter().all(|&(start, len)| start >= 1 && len >= 1 && start.checked_add(len).is_some_and(|end| end <= blocks)) && r.runs().windows(2).all(|w| w[0].0 + w[0].1 <= w[1].0)
}

/// The metapage's in-flight runs, each `inside` the index: `check_runs`' part that an append asks at
/// every new page, whose free list it may keep from an earlier reading (`alloc::free_page`).
pub(crate) fn check_claims(meta: &Meta) -> Result<(), ReadError> {
    match meta.in_flight.iter().all(|c| inside(&c.pages, meta.blocks)) {
        true => Ok(()),
        false => Err(ReadError::Shape { why: OUTSIDE }),
    }
}

/// The allocation runs, whenever the manifest is decoded or its allocation state changes: every
/// run inside [1, `meta.blocks`); the free runs (less what in-flight claims hold: a free page a
/// claim took stays listed until the next swap) disjoint from the retired runs, and neither
/// holding a pending endpoint, a page of the manifest's own chain or a live chain's first page;
/// in-flight runs pairwise disjoint, as retired runs are, and disjoint from the retired ones. These
/// are run-level facts only: that every page has exactly one owner (no chain page leaked, none in
/// two chains or in a run) is checked nowhere yet but by `page_accounting` (test and measurement builds only); a
/// pass in `verify` is a follow-on (it needs a lock or retry that keeps writers from moving pages
/// between its reads).
/// Ok: the pages free now, the free list less every in-flight claim's pages, built once here
/// (the claims' runs sorted once by `apart`, then one `minus`) for `free_now` to reuse (RC-I20).
pub(crate) fn check_runs(meta: &Meta, m: &Manifest, manifest_pages: &Runs) -> Result<Runs, ReadError> {
    let bad = |why| Err(ReadError::Shape { why });
    check_claims(meta)?;
    if !inside(&m.free, meta.blocks) || m.retired.iter().any(|r| !inside(&r.pages, meta.blocks)) {
        return bad(OUTSIDE);
    }
    let Some(retired) = apart(m.retired.iter().map(|r| &r.pages)) else { return bad("two retired runs overlap") };
    let Some(in_flight) = apart(meta.in_flight.iter().map(|c| &c.pages)) else { return bad("two in-flight claims hold one page") };
    let free = m.free.minus(&in_flight);
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
    crate::page::alloc::work::add(|w| w.effective_free += 1);
    if !free.both(&retired).is_empty() || !in_flight.both(&retired).is_empty() {
        return bad("a retired page is also free or claimed");
    }
    let p = &meta.pending;
    let mut used = manifest_pages.clone();
    if p.tail.block != 0 {
        used = used.union(&Runs::from_pages([p.head.block, p.tail.block]));
    }
    let firsts = m.segments.iter().flat_map(|e| [Some(e.chain), e.exclusion]).flatten().chain([meta.schema]).filter(|c| c.pages > 0).map(|c| c.first);
    used = used.union(&Runs::from_pages(firsts));
    if !free.both(&used).is_empty() || !retired.both(&used).is_empty() {
        return bad("a page in use is listed free or retired");
    }
    Ok(free)
}

/// Every block of `rel` by where it is (test and measurement builds: `test_page_accounting`,
/// `measure_page_accounting`): (reachable from the structures, free, retired, claimed by
/// a writer and not reachable, none of those). Panics if a block is in two structures, in one
/// and free (unless a claim holds it), or retired and in use or free.
#[cfg(any(test, feature = "measure"))]
pub(crate) fn page_accounting(rel: &PgRelation) -> (i64, i64, i64, i64, i64) {
    use crate::page::manifest::chain_pages;
    let meta = crate::page::meta::read_meta(rel);
    let m = crate::page::manifest::read_manifest(rel, &meta);
    // SAFETY: an open relation's main fork.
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
        chain_pages(rel, &chain, kind, meta.blocks).into_iter().for_each(|p| mark(p, REACHABLE));
    }
    crate::pending::pages(rel, &meta.pending, meta.blocks).into_iter().for_each(|p| mark(p, REACHABLE));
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
    (
        count(&|s| s & REACHABLE != 0),
        count(&|s| s & (REACHABLE | CLAIMED) == 0 && s & FREE != 0) + spare,
        count(&|s| s & RETIRED != 0),
        count(&|s| s & CLAIMED != 0 && s & REACHABLE == 0),
        count(&|s| s == 0) - spare,
    )
}

/// One block of `page_map`: where it is, as `test_page_map` prints it.
#[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MapRow {
    pub(crate) block: u32,
    /// `live:meta`, `live:manifest`, `live:schema`, `live:segment`, `live:exclusion`, `pending`
    /// (on the list, or claimed for it), `free` (the allocator's own rule: the free list less every
    /// claim), `retired`, `in_flight`, `released` (a cancelled writer's pages awaiting a swap),
    /// `spare` (at or past `meta.blocks`, in the file, referenced by nothing: the next extension's)
    /// or `unaccounted` (below `meta.blocks` and nothing's).
    pub(crate) state: &'static str,
    /// The chain id of a live chain (0 for the metapage); of a retired segment (0 for a retired
    /// manifest, exclusion or overflow chain, as `test_retired`); 0 for the rest.
    pub(crate) chain_id: u64,
    /// Whether the block is inside the file.
    pub(crate) in_file: bool,
}

/// How many times `page_map` reads again before it gives up on a metapage that keeps changing.
#[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
const MAP_ATTEMPTS: u32 = 50;

/// Every block of [0, max(`meta.blocks`, the file's length)) by where it is (test and measurement
/// builds: `test_page_map`, I12). Taken under the structure lock, which freezes the manifest and
/// the chains but not the claims, the pending appends or the file's length, so the metapage and the
/// length are read again after the classification and the whole is repeated until they are the same
/// as before it (a snapshot of one moment), failing after `MAP_ATTEMPTS` rounds of a writer that
/// never pauses. A block in two places, or referenced past `meta.blocks`, is an error of the
/// snapshot that found it. `disturb(round)` runs between the classification and the check (tests).
#[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
pub(crate) fn page_map(rel: &PgRelation, disturb: &mut dyn FnMut(u32)) -> Result<Vec<MapRow>, String> {
    let _lock = super::manifest::structure_lock(rel, false).ok_or("the structure lock is busy: a merge or flush is publishing")?;
    let length = || {
        // SAFETY: an open relation's main fork.
        unsafe { pg_sys::RelationGetNumberOfBlocksInFork(rel.as_ptr(), pg_sys::ForkNumber::MAIN_FORKNUM) }
    };
    for round in 1..=MAP_ATTEMPTS {
        let meta = crate::page::meta::read_meta(rel);
        let physical = length();
        let rows = classify(rel, &meta, physical);
        disturb(round);
        if crate::page::meta::read_meta(rel) == meta && length() == physical {
            return rows;
        }
    }
    Err(format!("the index kept changing through {MAP_ATTEMPTS} reads: pause its writers"))
}

/// What the structures say of one block.
#[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
#[derive(Clone, Default)]
struct Cell {
    live: Option<(&'static str, u64)>,
    pending: bool,
    free: bool,
    retired: Option<u64>,
    claim: Option<&'static str>,
}

/// The cells of a `page_map` classification, and the first fault found filling them.
#[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
struct Cells {
    cells: Vec<Cell>,
    fault: Option<String>,
}

#[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
impl Cells {
    /// Changes `block`'s cell; `f` returns what is wrong with it, if anything.
    fn on(&mut self, block: u32, f: impl FnOnce(&mut Cell) -> Option<&'static str>) {
        let total = self.cells.len();
        let why = match self.cells.get_mut(block as usize) {
            None => Some(format!("block {block} is past the index's {total} blocks")),
            Some(c) => f(c).map(|why| format!("block {block} {why}")),
        };
        self.fault = self.fault.take().or(why);
    }

    fn live(&mut self, kind: &'static str, chain_id: u64, pages: impl IntoIterator<Item = u32>) {
        for p in pages {
            self.on(p, |c| c.live.replace((kind, chain_id)).map(|_| "is in two chains"));
        }
    }
}

/// `page_map`'s classification of one reading of the metapage and the file's length.
#[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
fn classify(rel: &PgRelation, meta: &Meta, physical: u32) -> Result<Vec<MapRow>, String> {
    use super::alloc::{PENDING_OWNER, RELEASED_OWNER};
    use crate::page::manifest::chain_pages;
    let m = crate::page::manifest::read_manifest(rel, meta);
    let mut cells = Cells { cells: vec![Cell::default(); meta.blocks.max(physical) as usize], fault: None };
    cells.live("live:meta", 0, [0]);
    if meta.manifest.pages > 0 {
        cells.live("live:manifest", meta.manifest.chain_id, chain_pages(rel, &meta.manifest, Kind::Manifest, meta.blocks));
    }
    if meta.schema.pages > 0 {
        cells.live("live:schema", meta.schema.chain_id, chain_pages(rel, &meta.schema, Kind::Schema, meta.blocks));
    }
    for e in &m.segments {
        cells.live("live:segment", e.chain.chain_id, e.pages.pages());
        if let Some(x) = e.exclusion.filter(|x| x.pages > 0) {
            cells.live("live:exclusion", x.chain_id, chain_pages(rel, &x, Kind::Exclusion, meta.blocks));
        }
    }
    for p in crate::pending::pages(rel, &meta.pending, meta.blocks) {
        cells.on(p, |c| {
            c.pending = true;
            None
        });
    }
    for p in crate::page::alloc::free_now(rel, meta, usize::MAX).pages() {
        cells.on(p, |c| {
            c.free = true;
            None
        });
    }
    for r in &m.retired {
        let id = r.cache.map_or(0, |c| c.0);
        for p in r.pages.pages() {
            cells.on(p, |c| c.retired.replace(id).map(|_| "is retired twice"));
        }
    }
    for claim in &meta.in_flight {
        let kind = match claim.owner {
            PENDING_OWNER => "pending",
            RELEASED_OWNER => "released",
            _ => "in_flight",
        };
        for p in claim.pages.pages() {
            cells.on(p, |c| c.claim.replace(kind).map(|_| "is in two claims"));
        }
    }
    if let Some(fault) = cells.fault {
        return Err(fault);
    }
    cells
        .cells
        .into_iter()
        .enumerate()
        .map(|(b, c)| {
            let block = b as u32;
            let in_use = c.live.is_some() || c.pending;
            if block >= meta.blocks && (in_use || c.free || c.retired.is_some() || c.claim.is_some()) {
                return Err(format!("block {block} is referenced past the index's {} blocks", meta.blocks));
            }
            if (c.live.is_some() && c.pending) || (in_use && (c.retired.is_some() || c.free)) || (c.retired.is_some() && (c.free || c.claim.is_some())) {
                return Err(format!("block {block} is in two of: a chain, the pending list, retired, free, claimed"));
            }
            let (state, chain_id) = match (c.live, c.pending, c.claim, c.retired, c.free) {
                (Some((state, id)), ..) => (state, id),
                (None, true, ..) => ("pending", 0),
                (None, false, Some(claim), ..) => (claim, 0),
                (None, false, None, Some(id), _) => ("retired", id),
                (None, false, None, None, true) => ("free", 0),
                _ if block >= meta.blocks => ("spare", 0),
                _ => ("unaccounted", 0),
            };
            Ok(MapRow { block, state, chain_id, in_file: block < physical })
        })
        .collect()
}

/// The union of these sets of runs if they are pairwise apart (each already sorted and inside the
/// index), else None: every run sorted once, checked apart, then merged where they touch.
fn apart<'a>(sets: impl Iterator<Item = &'a Runs>) -> Option<Runs> {
    let mut all: Vec<(u32, u32)> = sets.flat_map(|r| r.runs().iter().copied()).collect();
    all.sort_unstable();
    if all.windows(2).any(|w| w[0].0 + w[0].1 > w[1].0) {
        return None;
    }
    let mut merged: Vec<(u32, u32)> = Vec::with_capacity(all.len());
    for (start, len) in all {
        match merged.last_mut() {
            Some(last) if last.0 + last.1 == start => last.1 += len,
            _ => merged.push((start, len)),
        }
    }
    Some(Runs::from_runs(merged))
}
