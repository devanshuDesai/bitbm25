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
use super::meta::Meta;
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
pub(crate) fn check_endpoints(meta: &Meta) -> Result<(), ReadError> {
    let p = &meta.pending;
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
    check_block(p.head.block, meta.blocks, p.head.ordinal)?;
    check_block(p.tail.block, meta.blocks, p.tail.ordinal)?;
    if p.tail.offset as usize > CAPACITY || p.head.offset as usize > CAPACITY {
        return bad("a pending endpoint's offset is past a page");
    }
    Ok(())
}

/// `link`'s writable tail, under its exclusive lock, before the record starts: the endpoints
/// (`check_endpoints`), then the page: a pending page of ordinal `tail.ordinal` with no successor,
/// exact special space, and `pd_lower` exactly at `tail.offset`.
pub(crate) fn check_tail(page: &[u8; BLCKSZ], meta: &Meta) -> Result<(), ReadError> {
    check_endpoints(meta)?;
    let p = &meta.pending;
    if p.tail.block == 0 {
        return Ok(());
    }
    let mut w = Walk { kind: Kind::Pending, chain_id: 0, bound: meta.blocks, pages: 1, terminated: true, ordinal: p.tail.ordinal, steps: 0 };
    w.check_locked(page, p.tail.block)?;
    // SAFETY: a whole page; pd_lower is a u16 in its header.
    let lower = unsafe { (*page.as_ptr().cast::<pg_sys::PageHeaderData>()).pd_lower } as usize;
    if lower != DATA_START + p.tail.offset as usize {
        return Err(ReadError::Shape { why: "the pending tail's offset isn't where its page's records end" });
    }
    Ok(())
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
    // sorted, apart and inside the index (decoded runs are taken as stored)
    let inside = |r: &Runs| {
        r.runs().iter().all(|&(start, len)| start >= 1 && len >= 1 && start.checked_add(len).is_some_and(|end| end <= meta.blocks))
            && r.runs().windows(2).all(|w| w[0].0 + w[0].1 <= w[1].0)
    };
    if !inside(&m.free) || meta.in_flight.iter().any(|c| !inside(&c.pages)) || m.retired.iter().any(|r| !inside(&r.pages)) {
        return bad("an allocation run is outside the index");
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
