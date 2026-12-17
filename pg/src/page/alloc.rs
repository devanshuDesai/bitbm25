//! Page allocation: claimed before written (spec "Allocation is claimed before it is written").
//! A claim records its pages in the metapage's in-flight list under its owner, with one WAL
//! record, before any of them is written; the swap publishing a chain moves them out.

use pgrx::prelude::*;
use pgrx::PgRelation;

use super::meta::{update_meta, Meta};

/// A set of blocks, as sorted runs of consecutive blocks `(first, count)`. Claims, the free list
/// and retired chains are kept this way in memory as on disk, so a chain of a million pages costs
/// what its few runs do.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Runs(Vec<(pg_sys::BlockNumber, u32)>);

impl Runs {
    /// These blocks, in any order.
    pub(crate) fn from_pages(pages: impl IntoIterator<Item = pg_sys::BlockNumber>) -> Runs {
        let mut pages: Vec<u32> = pages.into_iter().collect();
        pages.sort_unstable();
        pages.dedup();
        let mut runs: Vec<(u32, u32)> = Vec::new();
        for p in pages {
            match runs.last_mut() {
                Some((start, len)) if *start + *len == p => *len += 1,
                _ => runs.push((p, 1)),
            }
        }
        Runs(runs)
    }

    /// Runs as they were stored: sorted, apart, none empty.
    pub(crate) fn from_runs(runs: Vec<(pg_sys::BlockNumber, u32)>) -> Runs {
        Runs(runs)
    }

    pub(crate) fn runs(&self) -> &[(pg_sys::BlockNumber, u32)] {
        &self.0
    }

    /// The blocks, ascending.
    pub(crate) fn pages(&self) -> impl Iterator<Item = pg_sys::BlockNumber> + '_ {
        self.0.iter().flat_map(|&(start, len)| start..start + len)
    }

    /// How many blocks.
    pub(crate) fn len(&self) -> usize {
        self.0.iter().map(|r| r.1 as usize).sum()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) fn contains(&self, block: pg_sys::BlockNumber) -> bool {
        let after = self.0.partition_point(|&(start, _)| start <= block);
        after > 0 && block - self.0[after - 1].0 < self.0[after - 1].1
    }

    /// The first `n` blocks (all of them if there are fewer).
    pub(crate) fn first(&self, n: usize) -> Runs {
        // at most a run of each, and a block a run: reserved exactly (A4, A6)
        let (mut out, mut left) = (Vec::with_capacity(self.0.len().min(n)), n as u64);
        for &(start, len) in &self.0 {
            if left == 0 {
                break;
            }
            let take = (len as u64).min(left) as u32;
            out.push((start, take));
            left -= take as u64;
        }
        Runs(out)
    }

    /// The blocks of the two sets for which `keep(in self, in other)` is true.
    fn combine(&self, other: &Runs, keep: impl Fn(bool, bool) -> bool) -> Runs {
        // every run boundary of either set, as u64 (a run can end at 2^32), two a run, reserved
        // exactly (A4, A6: K_CLAIM's and K_SWAP's cuts)
        let mut cuts: Vec<u64> = Vec::with_capacity(2 * (self.0.len() + other.0.len()));
        cuts.extend(self.0.iter().chain(&other.0).flat_map(|&(start, len)| [start as u64, start as u64 + len as u64]));
        cuts.sort_unstable();
        cuts.dedup();
        // each boundary of the result is one of theirs, so it has at most as many runs as both
        // sets together: reserved exactly (their output)
        let mut out: Vec<(u32, u32)> = Vec::with_capacity(self.0.len() + other.0.len());
        for w in cuts.windows(2) {
            if keep(self.contains(w[0] as u32), other.contains(w[0] as u32)) {
                let len = (w[1] - w[0]) as u32;
                match out.last_mut() {
                    Some((start, n)) if *start as u64 + *n as u64 == w[0] => *n += len,
                    _ => out.push((w[0] as u32, len)),
                }
            }
        }
        Runs(out)
    }

    pub(crate) fn union(&self, other: &Runs) -> Runs {
        self.combine(other, |a, b| a || b)
    }

    pub(crate) fn minus(&self, other: &Runs) -> Runs {
        self.combine(other, |a, b| a && !b)
    }

    pub(crate) fn both(&self, other: &Runs) -> Runs {
        self.combine(other, |a, b| a && b)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Claim {
    pub(crate) owner: pg_sys::TransactionId,
    pub(crate) pages: Runs,
    /// Of `pages`, those its writer didn't write (not stored: the publishing swap frees them).
    pub(crate) unused: Runs,
}

impl Claim {
    /// The pages its writer wrote.
    pub(crate) fn written(&self) -> Runs {
        self.pages.minus(&self.unused)
    }
}

/// The pages a chain's writer wrote, from the claims it made.
pub(crate) fn written(claims: &[Claim]) -> Runs {
    claims.iter().fold(Runs::default(), |all, c| all.union(&c.written()))
}

/// The owner of the claim that holds pages the pending list took: in use, though the manifest may
/// still list them free. No transaction owns it; the next manifest swap takes them off the free
/// list and out of the claim (spec "Allocation is claimed before it is written", step 3).
pub(crate) const PENDING_OWNER: pg_sys::TransactionId = pg_sys::InvalidTransactionId;

/// The owner of what a parallel VACUUM's leader claims: in parallel mode no transaction id can be
/// assigned (and a table with two more indexes puts a plain VACUUM in it). One VACUUM runs on a
/// table at a time, and each ends by publishing or abandoning everything it claimed, so whatever
/// this owner still holds when a VACUUM reclaims is a dead VACUUM's.
pub(crate) const VACUUM_OWNER: pg_sys::TransactionId = pg_sys::FrozenTransactionId;

/// Bytes of the metapage kept for the claims of manifest swaps: a swap is what frees a dead
/// writer's claim, so it must never be the one refused for want of room.
const RESERVE: usize = 512;

/// Who claims for this backend: its transaction, assigned an id if it has none.
fn owner() -> pg_sys::TransactionId {
    // SAFETY: plain reads of this backend's transaction state; an id is assigned outside
    // parallel mode only.
    unsafe {
        if pg_sys::IsInParallelMode() {
            VACUUM_OWNER
        } else {
            pg_sys::GetCurrentTransactionId()
        }
    }
}

/// `n` pages, recorded as in flight under this transaction before they are returned: free pages
/// (listed free in the manifest and in no other claim) first, then new ones from extending the
/// file. The metapage stays locked from choosing them to recording them, so two claims never get
/// the same page.
pub(crate) fn claim(rel: &PgRelation, n: u32) -> Claim {
    claim_within(rel, n, RESERVE)
}

/// A claim for a manifest swap's own pages, which may use the metapage's reserve.
pub(crate) fn claim_for_swap(rel: &PgRelation, n: u32) -> Claim {
    claim_within(rel, n, 0)
}

fn claim_within(rel: &PgRelation, n: u32, reserve: usize) -> Claim {
    let owner = owner();
    update_meta(rel, |m| {
        let mut c = Claim { owner, pages: free_now(rel, m, n as usize), unused: Runs::default() };
        // A claim is recorded as runs of blocks. Free pages scattered into so many runs that
        // they would crowd the metapage are left for smaller claims: new blocks are one run.
        let mut with = m.clone();
        record(&mut with, &c);
        if !super::meta::has_room(&with) {
            c.pages = Runs::default();
        }
        // refused before the file is extended, with room to spare for the new blocks' run
        with = m.clone();
        record(&mut with, &Claim { pages: c.pages.union(&Runs::from_runs(vec![(u32::MAX - 1, 1)])), ..c.clone() });
        if super::meta::encoded_len(&with) + reserve > super::CAPACITY {
crate::diag::Diag::new("metapage-full", PgSqlErrorCode::ERRCODE_PROGRAM_LIMIT_EXCEEDED, "bitbm25 metapage is full")
                .detail(format!("{} pages are claimed by writers in flight.", m.in_flight.iter().map(|c| c.pages.len()).sum::<usize>()))
                .hint("Run VACUUM on the table: it frees the claims of writers that died.")
                .raise();
        }
        let new = extend(rel, m, n - c.pages.len() as u32);
        c.pages = c.pages.union(&Runs::from_pages(new));
        record(m, &c);
        c
    })
}

/// Up to `n` pages free right now: listed free in the manifest `m` points at and in no claim. For
/// a caller that holds the metapage's exclusive lock, with `m` its content.
pub(crate) fn free_now(rel: &PgRelation, m: &Meta, n: usize) -> Runs {
    ensure_blocks(rel, m.blocks);
    let free = super::manifest::read_manifest(rel, m).free;
    m.in_flight.iter().fold(free, |free, c| free.minus(&c.pages)).first(n)
}

/// Moves `pages` into the pending list's claim, out of `from`'s if they were claimed.
pub(crate) fn hold_for_pending(m: &mut Meta, pages: &Runs, from: Option<pg_sys::TransactionId>) {
    if let Some(owner) = from {
        for c in m.in_flight.iter_mut().filter(|c| c.owner == owner) {
            c.pages = c.pages.minus(pages);
        }
        m.in_flight.retain(|c| !c.pages.is_empty());
    }
    record(m, &Claim { owner: PENDING_OWNER, pages: pages.clone(), unused: Runs::default() });
}

/// Adds `c` to the metapage's in-flight list, in its owner's one record: a transaction claims
/// over and over as it writes, and a record per claim would fill the metapage.
fn record(m: &mut Meta, c: &Claim) {
    match m.in_flight.iter_mut().find(|r| r.owner == c.owner) {
        Some(r) => r.pages = r.pages.union(&c.pages),
        None if c.pages.is_empty() => {}
        None => m.in_flight.push(Claim { unused: Runs::default(), ..c.clone() }),
    }
}

/// Extends the file to the `blocks` the metapage has recorded, if it is shorter. Extending a file
/// isn't WAL-logged: after a crash, on a standby or in a restored backup, only the blocks some WAL
/// record touched exist, and blocks that were claimed or freed without being written since are
/// past the file's end. Handing one of those out, or extending from the shorter length, would
/// give a block two owners.
fn ensure_blocks(rel: &PgRelation, blocks: pg_sys::BlockNumber) {
    // SAFETY: the open relation's size; P_NEW extends it by a zeroed block.
    unsafe {
        if pg_sys::RelationGetNumberOfBlocksInFork(rel.as_ptr(), pg_sys::ForkNumber::MAIN_FORKNUM) >= blocks {
            return;
        }
        pg_sys::LockRelationForExtension(rel.as_ptr(), pg_sys::ExclusiveLock as pg_sys::LOCKMODE);
        while pg_sys::RelationGetNumberOfBlocksInFork(rel.as_ptr(), pg_sys::ForkNumber::MAIN_FORKNUM) < blocks {
            let buf = pg_sys::ReadBufferExtended(rel.as_ptr(), pg_sys::ForkNumber::MAIN_FORKNUM, pg_sys::InvalidBlockNumber, pg_sys::ReadBufferMode::RBM_NORMAL, std::ptr::null_mut());
            pg_sys::ReleaseBuffer(buf);
        }
        pg_sys::UnlockRelationForExtension(rel.as_ptr(), pg_sys::ExclusiveLock as pg_sys::LOCKMODE);
    }
}

/// `n` blocks the index hasn't handed out yet, for a caller that holds the metapage's exclusive
/// lock and writes `m` back with what it does with them. Blocks past the recorded size come
/// first: the file was extended for them and a crash or an error came before they were recorded.
/// Then the file is extended. Every extension happens under the metapage's lock, so such blocks
/// are only ever the file's last, and none is lost.
pub(crate) fn extend(rel: &PgRelation, m: &mut Meta, n: u32) -> Vec<pg_sys::BlockNumber> {
    // where a Postgres ERROR (a full disk) meets the locked metapage in both callers (t/058)
    crate::inject::injection_point(c"bitbm25-extend-locked");
    ensure_blocks(rel, m.blocks);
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
