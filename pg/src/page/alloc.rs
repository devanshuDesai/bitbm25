//! Page allocation: claimed before written (spec "Allocation is claimed before it is written").
//! A claim records its pages in the metapage's in-flight list under the claimer's transaction id,
//! with one WAL record, before any of them is written; publishing a chain moves them out.

use pgrx::prelude::*;
use pgrx::PgRelation;

use super::meta::update_meta;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Claim {
    pub(crate) owner: pg_sys::TransactionId,
    pub(crate) pages: Vec<pg_sys::BlockNumber>,
}

/// `n` new pages, recorded as in flight under this transaction before they are returned. They
/// come from extending the file (Task 14 takes them from the free list first).
pub(crate) fn claim(rel: &PgRelation, n: u32) -> Claim {
    let mut pages = Vec::with_capacity(n as usize);
    // SAFETY: P_NEW extends the relation by a zeroed block, which we release unwritten: it is ours
    // through the claim recorded below, and a crash before that leaves it unreferenced and zero.
    unsafe {
        pg_sys::LockRelationForExtension(rel.as_ptr(), pg_sys::ExclusiveLock as pg_sys::LOCKMODE);
        for _ in 0..n {
            let buf = pg_sys::ReadBufferExtended(rel.as_ptr(), pg_sys::ForkNumber::MAIN_FORKNUM, pg_sys::InvalidBlockNumber, pg_sys::ReadBufferMode::RBM_NORMAL, std::ptr::null_mut());
            pages.push(pg_sys::BufferGetBlockNumber(buf));
            pg_sys::ReleaseBuffer(buf);
        }
        pg_sys::UnlockRelationForExtension(rel.as_ptr(), pg_sys::ExclusiveLock as pg_sys::LOCKMODE);
    }
    // SAFETY: assigns this transaction an id if it has none, which a writer of the index needs.
    let owner = unsafe { pg_sys::GetCurrentTransactionId() };
    let c = Claim { owner, pages };
    update_meta(rel, |m| m.in_flight.push(c.clone()));
    c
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
