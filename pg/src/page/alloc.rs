//! Page allocation: claimed before written (spec "Allocation is claimed before it is written").
//! A claim records its pages in the metapage's in-flight list under the claimer's transaction id,
//! with one WAL record, before any of them is written; the swap publishing a chain moves them out.

use pgrx::prelude::*;
use pgrx::PgRelation;

use super::meta::update_meta;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Claim {
    pub(crate) owner: pg_sys::TransactionId,
    pub(crate) pages: Vec<pg_sys::BlockNumber>,
    /// Of `pages`, those its writer didn't write (not stored: the publishing swap frees them).
    pub(crate) unused: Vec<pg_sys::BlockNumber>,
}

/// `n` pages, recorded as in flight under this transaction before they are returned: free pages
/// (listed free in the manifest and in no other claim) first, then new ones from extending the
/// file. The metapage stays locked from choosing them to recording them, so two claims never get
/// the same page.
pub(crate) fn claim(rel: &PgRelation, n: u32) -> Claim {
    // SAFETY: assigns this transaction an id if it has none, which a writer of the index needs.
    let owner = unsafe { pg_sys::GetCurrentTransactionId() };
    update_meta(rel, |m| {
        let mut c = Claim { owner, pages: free_now(rel, m, n as usize), unused: Vec::new() };
        // A claim is recorded as runs of blocks. Free pages scattered into so many runs that
        // they would crowd the metapage are left for smaller claims: new blocks are one run.
        let mut with = m.clone();
        record(&mut with, &c);
        if !super::meta::has_room(&with) {
            c.pages.clear();
        }
        c.pages.extend(extend(rel, m, n - c.pages.len() as u32));
        record(m, &c);
        c
    })
}

/// Up to `n` pages free right now: listed free in the manifest `m` points at and in no claim. For
/// a caller that holds the metapage's exclusive lock, with `m` its content.
pub(crate) fn free_now(rel: &PgRelation, m: &super::meta::Meta, n: usize) -> Vec<pg_sys::BlockNumber> {
    let manifest = super::manifest::read_manifest(rel, m);
    let held: std::collections::HashSet<u32> = m.in_flight.iter().flat_map(|c| c.pages.iter().copied()).collect();
    manifest.free.iter().copied().filter(|p| !held.contains(p)).take(n).collect()
}

/// The owner of the claim that holds pages the pending list took: in use, though the manifest may
/// still list them free. No transaction owns it; the next manifest swap takes them off the free
/// list and out of the claim (spec "Allocation is claimed before it is written", step 3).
pub(crate) const PENDING_OWNER: pg_sys::TransactionId = pg_sys::InvalidTransactionId;

/// Moves `pages` into the pending list's claim, out of `from`'s if they were claimed.
pub(crate) fn hold_for_pending(m: &mut super::meta::Meta, pages: &[pg_sys::BlockNumber], from: Option<pg_sys::TransactionId>) {
    if let Some(owner) = from {
        for c in m.in_flight.iter_mut().filter(|c| c.owner == owner) {
            c.pages.retain(|p| !pages.contains(p));
        }
        m.in_flight.retain(|c| !c.pages.is_empty());
    }
    record(m, &Claim { owner: PENDING_OWNER, pages: pages.to_vec(), unused: Vec::new() });
}

/// Adds `c` to the metapage's in-flight list, in its owner's one record: a transaction claims
/// over and over as it writes, and a record per claim would fill the metapage within 250 MB of
/// writes. Its pages, kept sorted, are mostly one run (the file is extended in order).
fn record(m: &mut super::meta::Meta, c: &Claim) {
    match m.in_flight.iter_mut().find(|r| r.owner == c.owner) {
        Some(r) => {
            r.pages.extend(&c.pages);
            r.pages.sort_unstable();
        }
        None => m.in_flight.push(Claim { unused: Vec::new(), ..c.clone() }),
    }
}

/// `n` blocks the index hasn't handed out yet, for a caller that holds the metapage's exclusive
/// lock and writes `m` back with what it does with them. Blocks past the recorded size come
/// first: the file was extended for them and a crash or an error came before they were recorded.
/// Then the file is extended. Every extension happens under the metapage's lock, so such blocks
/// are only ever the file's last, and none is lost.
pub(crate) fn extend(rel: &PgRelation, m: &mut super::meta::Meta, n: u32) -> Vec<pg_sys::BlockNumber> {
    // SAFETY: the open relation's size.
    let size = unsafe { pg_sys::RelationGetNumberOfBlocksInFork(rel.as_ptr(), pg_sys::ForkNumber::MAIN_FORKNUM) };
    let mut pages: Vec<pg_sys::BlockNumber> = (m.blocks..size).take(n as usize).collect();
    // SAFETY: P_NEW extends the relation by a zeroed block.
    unsafe {
        pg_sys::LockRelationForExtension(rel.as_ptr(), pg_sys::ExclusiveLock as pg_sys::LOCKMODE);
        for _ in pages.len() as u32..n {
            let buf = pg_sys::ReadBufferExtended(rel.as_ptr(), pg_sys::ForkNumber::MAIN_FORKNUM, pg_sys::InvalidBlockNumber, pg_sys::ReadBufferMode::RBM_NORMAL, std::ptr::null_mut());
            pages.push(pg_sys::BufferGetBlockNumber(buf));
            pg_sys::ReleaseBuffer(buf);
        }
        pg_sys::UnlockRelationForExtension(rel.as_ptr(), pg_sys::ExclusiveLock as pg_sys::LOCKMODE);
    }
    m.blocks = pages.last().map_or(m.blocks, |&last| m.blocks.max(last + 1));
    pages
}

/// `pages` as (first, count) runs of consecutive blocks, in order.
pub(crate) fn runs(pages: &[pg_sys::BlockNumber]) -> Vec<(u32, u32)> {
    let mut out: Vec<(u32, u32)> = Vec::new();
    for &p in pages {
        match out.last_mut() {
            Some((start, len)) if *start + *len == p => *len += 1,
            _ => out.push((p, 1)),
        }
    }
    out
}
