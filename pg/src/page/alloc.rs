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

    /// The runs as `first-last` ranges, comma-separated ("" for none): how the trace lines and the
    /// test functions that name runs print them (measure builds, which the test builds are too).
    #[cfg(feature = "measure")]
    pub(crate) fn text(&self) -> String {
        self.0.iter().map(|&(b, n)| format!("{b}-{}", u64::from(b) + u64::from(n) - 1)).collect::<Vec<_>>().join(",")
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

    /// The block after the run that holds `block`, if one does.
    fn run_end(&self, block: pg_sys::BlockNumber) -> Option<pg_sys::BlockNumber> {
        let after = self.0.partition_point(|&(start, _)| start <= block);
        let (start, len) = *self.0.get(after.checked_sub(1)?)?;
        (block - start < len).then(|| start + len)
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
        #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
        work::add(|w| w.minus += 1);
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
/// assigned (and a table with two more indexes puts a plain VACUUM in it), so one without an id yet
/// claims under this. One VACUUM runs on a
/// table at a time, and each ends by publishing or abandoning everything it claimed, so whatever
/// this owner still holds when a VACUUM reclaims is a dead VACUUM's.
pub(crate) const VACUUM_OWNER: pg_sys::TransactionId = pg_sys::FrozenTransactionId;

/// Bytes of the metapage kept for the claims of manifest swaps: a swap is what frees a dead
/// writer's claim, so it must never be the one refused for want of room.
const RESERVE: usize = 512;

/// Who claims for this backend: its transaction, assigned an id if it has none. (A parallel build has
/// one before it enters parallel mode, in which it publishes: it claims for its descriptor first.)
pub(crate) fn owner() -> pg_sys::TransactionId {
    // SAFETY: plain reads of this backend's transaction state; an id is assigned outside
    // parallel mode only.
    unsafe {
        let own = pg_sys::GetCurrentTransactionIdIfAny();
        if own != pg_sys::InvalidTransactionId {
            own
        } else if pg_sys::IsInParallelMode() {
            VACUUM_OWNER
        } else {
            pg_sys::GetCurrentTransactionId()
        }
    }
}

/// The owner of pages a cancelled writer gave back (`release`): no transaction holds them, and the
/// next swap that publishes frees them. Never a running transaction's id (1 is the bootstrap's).
pub(crate) const RELEASED_OWNER: pg_sys::TransactionId = pg_sys::BootstrapTransactionId;

/// Whose a claim in flight is, as `Delta::ReclaimInFlight` tells owners apart: the pending
/// list's, given back by a cancelled writer, a writer still running (`me` too), or one that ended
/// without publishing, whose claim the reclaim frees (a dead VACUUM's under `VACUUM_OWNER`
/// included). `index_info` counts the metapage's claims by it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OwnerKind {
    Pending,
    Released,
    Live,
    Ended,
}

/// `owner`'s kind, asked by the transaction `me` (its top-level id, or none).
pub(crate) fn owner_kind(owner: pg_sys::TransactionId, me: pg_sys::TransactionId) -> OwnerKind {
    // SAFETY: a plain read of transaction state.
    let running = || unsafe { pg_sys::TransactionIdIsInProgress(owner) };
    if owner == PENDING_OWNER {
        OwnerKind::Pending
    } else if owner == RELEASED_OWNER {
        OwnerKind::Released
    } else if owner == me || running() {
        OwnerKind::Live
    } else {
        OwnerKind::Ended
    }
}

/// The most blocks one extension call adds: Postgres's own bound for `ExtendBufferedRelBy`
/// (bufmgr.c's MAX_BUFFERS_TO_EXTEND_BY), and the most a claim extends while it holds the
/// metapage, so no hold waits on more than one call's worth of I/O.
pub(crate) const EXTEND_STEP: u32 = 64;

/// Which injection points a claim runs: the inserter merge's own, so a flushing statement's
/// claims never stop at the merge's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Points {
    Merge,
    Generic,
}

impl Points {
    fn repaired(self) -> &'static std::ffi::CStr {
        match self {
            Points::Merge => c"bitbm25-merge-claim-repaired",
            Points::Generic => c"bitbm25-claim-repaired",
        }
    }

    fn pre_extending(self) -> &'static std::ffi::CStr {
        match self {
            Points::Merge => c"bitbm25-merge-claim-pre-extending",
            Points::Generic => c"bitbm25-claim-pre-extending",
        }
    }
}

/// Whether the claim takes the chain id of the chain it is for (the inserter merge's: in its first
/// admitted hold, so a merge refused at admission takes none), or its writer takes one itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TakeId {
    No,
    InFirstAdmittedHold,
}

/// What a claim has done, reported as it happens, before any injection point or stop that follows
/// it, so an ERROR there leaves its caller knowing: each hold that completed (one that recorded no
/// pages included) with the chain id it took and the pages it recorded and extended, and each
/// extension outside a hold. The recorder must not raise.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Progress {
    Hold { chain_id: Option<u64>, pages: u32, extended: u32 },
    Extended(u32),
}

/// A claim's work, on every exit: its holds, its scans of the free list, the blocks it extended
/// outside any hold and inside its holds, and the most one hold extended.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ClaimStats {
    pub(crate) holds: u32,
    pub(crate) free_scans: u32,
    pub(crate) pre_extended: u32,
    pub(crate) hold_extended: u32,
    pub(crate) max_hold_extended: u32,
}

impl ClaimStats {
    /// The blocks the claim added to the file.
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
    pub(crate) fn extended(&self) -> u32 {
        self.pre_extended + self.hold_extended
    }
}

#[derive(Debug)]
pub(crate) struct Claimed {
    pub(crate) claim: Claim,
    /// The chain id a hold took (`TakeId::InFirstAdmittedHold`).
    pub(crate) chain_id: Option<u64>,
    /// The end of the last hold's WAL record (the trace's `claim_lsn`: measure builds).
    #[cfg(feature = "measure")]
    pub(crate) lsn: pg_sys::XLogRecPtr,
    pub(crate) stats: ClaimStats,
}

/// Why a claim ended early. Each records nothing in the hold that saw it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NoClaim {
    /// No room on the metapage for the hold's runs.
    Full,
    /// `admit` refused the manifest's encoded size.
    Grown { manifest_bytes: u64 },
    /// The stop said so: during the repair, before the first hold, or between extension calls.
    Stopped,
}

/// A claim that ended early: what earlier holds recorded (for the caller to release), why, its
/// work, and the chain id an earlier hold took, which stays taken even when that hold recorded no
/// pages.
#[derive(Debug)]
pub(crate) struct Unclaimed {
    pub(crate) claim: Claim,
    pub(crate) why: NoClaim,
    pub(crate) stats: ClaimStats,
    pub(crate) chain_id: Option<u64>,
    /// The end of the last hold that completed (0 if none did), for the trace.
    #[cfg(feature = "measure")]
    pub(crate) lsn: pg_sys::XLogRecPtr,
}

/// `n` pages, recorded as in flight under this transaction before they are returned (W0's claim,
/// on `claim_within`'s path): no stop but CHECK_FOR_INTERRUPTS, every manifest admitted, its
/// writer taking its own chain id; a full metapage raises `metapage-full`.
pub(crate) fn claim(rel: &PgRelation, n: u32) -> Claim {
    claim_or_raise(rel, n, RESERVE, &|_| true).expect("every manifest is admitted").claim
}

/// `claim`, if `admit` takes the manifest's encoded size, asked before the claim decodes it; else
/// None, and nothing is claimed.
pub(crate) fn claim_admitted(rel: &PgRelation, n: u32, admit: &dyn Fn(u64) -> bool) -> Option<Claim> {
    claim_or_raise(rel, n, RESERVE, admit).map(|c| c.claim)
}

/// `claim`, with its holds' work and the end of its last record (the trace's `test_claim_private`).
#[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
pub(crate) fn claim_full(rel: &PgRelation, n: u32) -> Claimed {
    claim_or_raise(rel, n, RESERVE, &|_| true).expect("every manifest is admitted")
}

/// A claim for a manifest swap's own pages, which may use the metapage's reserve; its work and
/// record are the swap's `manifest claim` trace line's.
pub(crate) fn claim_for_swap(rel: &PgRelation, n: u32) -> Claimed {
    #[cfg(feature = "measure")]
    let _manifest = crate::measure::Claimant::Manifest.enter();
    claim_or_raise(rel, n, 0, &|_| true).expect("every manifest is admitted")
}

fn claim_or_raise(rel: &PgRelation, n: u32, reserve: usize, admit: &dyn Fn(u64) -> bool) -> Option<Claimed> {
    let interrupts = || {
        pgrx::check_for_interrupts();
        false
    };
    match claim_within(rel, n, reserve, &interrupts, admit, Points::Generic, &|_| {}, TakeId::No) {
        Ok(c) => Some(c),
        Err(Unclaimed { why: NoClaim::Grown { .. }, .. }) => None,
        Err(Unclaimed { why: NoClaim::Full, .. }) => metapage_full(&super::meta::read_meta(rel)),
        Err(u) => unreachable!("a claim that never stops ended early: {:?}", u.why),
    }
}

fn metapage_full(m: &Meta) -> ! {
    crate::diag::Diag::new("metapage-full", PgSqlErrorCode::ERRCODE_PROGRAM_LIMIT_EXCEEDED, "bitbm25 metapage is full")
        .detail(format!("{} pages are claimed by writers in flight.", m.in_flight.iter().map(|c| c.pages.len()).sum::<usize>()))
        .hint("Run VACUUM on the table: it frees the claims of writers that died.")
        .raise()
}

/// The inserter merge's claim and `test_write_claimed`'s: `claim_within` with the caller's stop,
/// admission, points, progress recorder and chain-id rule, keeping the metapage's reserve.
#[allow(clippy::too_many_arguments)]
pub(crate) fn try_claim(rel: &PgRelation, n: u32, stop: &dyn Fn() -> bool, admit: &dyn Fn(u64) -> bool, points: Points, progress: &dyn Fn(Progress), take_id: TakeId) -> Result<Claimed, Unclaimed> {
    claim_within(rel, n, RESERVE, stop, admit, points, progress, take_id)
}

/// Every claim's path (write-path R14). No hold repairs the file and none extends it by more than
/// one call's worth:
/// 1. A file shorter than the metapage's `blocks` is repaired first, with no lock of the claim's
///    own, `EXTEND_STEP` blocks a call, the stop asked between calls; then the point
///    `points.repaired()`, then the stop once more.
/// 2. The first hold: `admit` asks about the manifest's encoded size (false: `Grown`); free pages
///    (`free_now`, one scan), left for smaller claims if their runs would crowd the metapage; the
///    room check (`Full`); the chain id, with `TakeId::InFirstAdmittedHold`; and for a claim of at
///    most `EXTEND_STEP` pages the rest extended in the hold. It records them and reports it.
/// 3. A larger claim extends the rest outside any hold, one call at a time with no lock of its own
///    (the call takes the extension lock itself), each for what blocks already past the last
///    hold's `blocks` don't cover, every pin released before the point `points.pre_extending()`
///    and the stop; then a hold records them (`extend`: blocks past `blocks` first, at most
///    `EXTEND_STEP` more), and the rounds repeat while others took some of those blocks first.
///
/// `progress` hears of every hold and every extension as it completes, before any point or stop.
#[allow(clippy::too_many_arguments)]
fn claim_within(rel: &PgRelation, n: u32, reserve: usize, stop: &dyn Fn() -> bool, admit: &dyn Fn(u64) -> bool, points: Points, progress: &dyn Fn(Progress), take_id: TakeId) -> Result<Claimed, Unclaimed> {
    let owner = owner();
    let mut stats = ClaimStats::default();
    let chain_id;
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
    let tr = trace::begin(if points == Points::Merge { "merge" } else if reserve == 0 { "manifest" } else { "claim" });
    // the end of the last hold's record, for the trace
    #[cfg(feature = "measure")]
    let last_lsn = std::cell::Cell::new(0);
    let early = |claim: Claim, why: NoClaim, stats: ClaimStats, chain_id: Option<u64>| {
        Err(Unclaimed {
            claim,
            why,
            stats,
            chain_id,
            #[cfg(feature = "measure")]
            lsn: last_lsn.get(),
        })
    };
    let none = Claim { owner, pages: Runs::default(), unused: Runs::default() };
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
    crate::mutations::at("claim-before-hold");
    let repaired = {
        #[cfg(feature = "measure")]
        let _repair = crate::measure::Claimant::Repair.enter();
        repair(rel, stop)
    };
    if !repaired {
        return early(none, NoClaim::Stopped, stats, None);
    }
    crate::inject::injection_point(points.repaired());
    if stop() {
        return early(none, NoClaim::Stopped, stats, None);
    }
    let reset = match take_id {
        TakeId::InFirstAdmittedHold => super::meta::reset_unlogged(rel),
        TakeId::No => None,
    };
    // the first hold
    enum First {
        Grown(u64),
        Full,
        Held { pages: Runs, extended: u32, id: Option<u64>, watermark: pg_sys::BlockNumber },
    }
    #[cfg(feature = "measure")]
    let mut hold_window = crate::measure::open(crate::measure::Site::Hold);
    let (first, _first_lsn) = super::meta::update_meta_lsn(rel, |m| {
        if !admit(m.manifest.bytes) {
            return First::Grown(m.manifest.bytes);
        }
        let mut pages = {
            let _site = (points == Points::Merge).then(|| am_site!(A4));
            free_now(rel, m, n as usize)
        };
        // A claim is recorded as runs of blocks. Free pages scattered into so many runs that
        // they would crowd the metapage are left for smaller claims: new blocks are one run.
        let mut with = m.clone();
        record(&mut with, &Claim { owner, pages: pages.clone(), unused: Runs::default() });
        if !super::meta::has_room(&with) {
            pages = Runs::default();
        }
        // refused before the file is extended, with room to spare for the new blocks' run
        with = m.clone();
        record(&mut with, &Claim { owner, pages: pages.union(&Runs::from_runs(vec![(u32::MAX - 1, 1)])), unused: Runs::default() });
        if super::meta::encoded_len(&with) + reserve > super::CAPACITY {
            return First::Full;
        }
        let id = (take_id == TakeId::InFirstAdmittedHold).then(|| super::meta::take_chain_id(m, reset));
        let rest = n - pages.len() as u32;
        let (new, extended) = if n <= EXTEND_STEP { extend(rel, m, rest, rest) } else { (Vec::new(), 0) };
        pages = pages.union(&Runs::from_pages(new));
        record(m, &Claim { owner, pages: pages.clone(), unused: Runs::default() });
        First::Held { pages, extended, id, watermark: m.blocks }
    });
    #[cfg(feature = "measure")]
    {
        if let First::Held { pages, extended, .. } = &first {
            hold_window.blocks(*extended);
            hold_window.pages(pages.len() as u32);
        }
        drop(hold_window);
    }
    let (mut claim, mut watermark) = match first {
        First::Grown(manifest_bytes) => return early(none, NoClaim::Grown { manifest_bytes }, stats, None),
        First::Full => return early(none, NoClaim::Full, stats, None),
        First::Held { pages, extended, id, watermark } => {
            chain_id = id;
            stats.holds = 1;
            stats.free_scans = 1;
            stats.hold_extended = extended;
            stats.max_hold_extended = extended;
            progress(Progress::Hold { chain_id: id, pages: pages.len() as u32, extended });
            #[cfg(feature = "measure")]
            {
                last_lsn.set(_first_lsn);
                if n > EXTEND_STEP {
                    crate::measure::claim_hold(rel, 1, &pages, _first_lsn);
                }
            }
            #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
            tr.hold(1, &pages, 1, extended, 0, &[]);
            (Claim { owner, pages, unused: Runs::default() }, watermark)
        }
    };
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
    if n > EXTEND_STEP {
        crate::mutations::error_at("between-holds");
    }
    // test builds: the sizes of the extension calls since the last hold, for the trace
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
    let mut calls: Vec<u32> = Vec::new();
    while (claim.pages.len() as u32) < n {
        let rest = n - claim.pages.len() as u32;
        // extend outside any hold, counting blocks already past the last hold's `blocks` first
        loop {
            let have = nblocks(rel).saturating_sub(watermark);
            let want = rest.saturating_sub(have).min(EXTEND_STEP);
            if want == 0 {
                break;
            }
            #[cfg(feature = "measure")]
            let mut window = crate::measure::open(crate::measure::Site::Extend);
            let (_, got) = extend_by(rel, want, false);
            #[cfg(feature = "measure")]
            {
                window.blocks(got);
                drop(window);
                crate::measure::pre_extended(got);
            }
            stats.pre_extended += got;
            progress(Progress::Extended(got));
            #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
            calls.push(got);
            crate::inject::injection_point(points.pre_extending());
            #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
            crate::mutations::at("claim-extend");
            if stop() {
                return early(claim, NoClaim::Stopped, stats, chain_id);
            }
        }
        // a hold records them: blocks past `blocks` first, at most EXTEND_STEP more
        #[cfg(feature = "measure")]
        let mut hold_window = crate::measure::open(crate::measure::Site::Hold);
        let (held, _lsn) = super::meta::update_meta_lsn(rel, |m| {
            let mut with = m.clone();
            record(&mut with, &Claim { owner, pages: Runs::from_runs(vec![(u32::MAX - 1, 1)]), unused: Runs::default() });
            if super::meta::encoded_len(&with) + reserve > super::CAPACITY {
                return None;
            }
            let (new, extended) = extend(rel, m, rest, EXTEND_STEP);
            let pages = Runs::from_pages(new);
            record(m, &Claim { owner, pages: pages.clone(), unused: Runs::default() });
            Some((pages, extended, m.blocks))
        });
        #[cfg(feature = "measure")]
        {
            if let Some((pages, extended, _)) = &held {
                hold_window.blocks(*extended);
                hold_window.pages(pages.len() as u32);
            }
            drop(hold_window);
        }
        let Some((pages, extended, blocks)) = held else { return early(claim, NoClaim::Full, stats, chain_id) };
        watermark = blocks;
        stats.holds += 1;
        stats.hold_extended += extended;
        stats.max_hold_extended = stats.max_hold_extended.max(extended);
        progress(Progress::Hold { chain_id: None, pages: pages.len() as u32, extended });
        #[cfg(feature = "measure")]
        {
            last_lsn.set(_lsn);
            crate::measure::claim_hold(rel, stats.holds, &pages, _lsn);
        }
        #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
        {
            tr.hold(stats.holds, &pages, 0, extended, calls.iter().sum(), &calls);
            calls.clear();
        }
        claim.pages = claim.pages.union(&pages);
    }
    Ok(Claimed {
        claim,
        chain_id,
        #[cfg(feature = "measure")]
        lsn: last_lsn.get(),
        stats,
    })
}

/// The index file's length in blocks now (no lock: a lower bound, as it only grows).
fn nblocks(rel: &PgRelation) -> pg_sys::BlockNumber {
    // SAFETY: the open relation's size.
    unsafe { pg_sys::RelationGetNumberOfBlocksInFork(rel.as_ptr(), pg_sys::ForkNumber::MAIN_FORKNUM) }
}

/// One `ExtendBufferedRelBy` call's worth of new blocks (at most `EXTEND_STEP`; Postgres may add
/// fewer when its pin limit says so), every pin it returned released: the first new block and how
/// many. `locked`: the caller holds the extension lock; else the call takes it itself. The blocks
/// are zeroed and written by no WAL record: a crash or a standby may lack them, which `repair` and
/// `extend` allow for.
pub(crate) fn extend_by(rel: &PgRelation, n: u32, locked: bool) -> (pg_sys::BlockNumber, u32) {
    let n = n.min(EXTEND_STEP);
    let mut buffers = [0 as pg_sys::Buffer; EXTEND_STEP as usize];
    let mut got = 0u32;
    // SAFETY: the open relation's main fork, extended through the buffer manager; each returned
    // buffer is pinned and unlocked, and released here.
    unsafe {
        let bmr = pg_sys::BufferManagerRelation { rel: rel.as_ptr(), smgr: std::ptr::null_mut(), relpersistence: 0 };
        let flags = if locked { pg_sys::ExtendBufferedFlags::EB_SKIP_EXTENSION_LOCK } else { 0 };
        let first = pg_sys::ExtendBufferedRelBy(bmr, pg_sys::ForkNumber::MAIN_FORKNUM, std::ptr::null_mut(), flags, n, buffers.as_mut_ptr(), &mut got);
        for &b in &buffers[..got as usize] {
            pg_sys::ReleaseBuffer(b);
        }
        (first, got)
    }
}

/// Extends a file shorter than the metapage's `blocks` (read under a share lock) to it, with no
/// lock of the caller's own held, `EXTEND_STEP` blocks a call, `stop` asked after each. Extending
/// a file isn't WAL-logged: after a crash, on a standby or in a restored backup, only the blocks
/// some WAL record touched exist, and blocks that were claimed or freed without being written
/// since are past the file's end. Handing one of those out, or extending from the shorter length,
/// would give a block two owners. False: stopped.
pub(crate) fn repair(rel: &PgRelation, stop: &dyn Fn() -> bool) -> bool {
    let blocks = super::meta::read_meta(rel).blocks;
    loop {
        let size = nblocks(rel);
        if size >= blocks {
            return true;
        }
        #[cfg(feature = "measure")]
        let mut window = crate::measure::open(crate::measure::Site::Extend);
        let (_, got) = extend_by(rel, blocks - size, false);
        #[cfg(feature = "measure")]
        {
            window.blocks(got);
            drop(window);
            crate::measure::repair_step(got);
        }
        #[cfg(not(feature = "measure"))]
        let _ = got;
        if stop() {
            return false;
        }
    }
}

/// Up to `n` pages free right now: listed free in the manifest `m` points at and in no claim (the
/// set the manifest read's `check_runs` builds, once). For a caller that holds the metapage's
/// exclusive lock, with `m` its content.
pub(crate) fn free_now(rel: &PgRelation, m: &Meta, n: usize) -> Runs {
    super::manifest::read_manifest_free(rel, m).1.first(n)
}

/// The pages an index's manifest lists free, as this backend last read them for an append, and where:
/// the index's locator, and its metapage's incarnation and generation (as `view` keeps a query's
/// segments). The list alone says nothing: a page that an append or a claim takes stays on it for as
/// long as the generation stands, and only the metapage's in-flight records tell that it is taken.
/// They always do. A page is recorded in the same metapage update that hands it out, and its record
/// leaves the metapage only in a swap (`take_done`; `hold_for_pending` and `release` move it to
/// another owner), which raises the generation and writes the list anew. So under the metapage's
/// exclusive lock, while its generation is the one read here, this list less the metapage's records is
/// what reading the manifest again would give (`free_now`), whoever took pages since. No backend, and
/// so no list, outlives a crash.
struct FreeList {
    at: (crate::view::Locator, u64, u64),
    free: Runs,
}

thread_local! {
    /// By index, one each: replaced when an append meets another manifest, dropped with the index's
    /// segment list (`view::drop_list`).
    static FREE_LISTS: std::cell::RefCell<std::collections::HashMap<pg_sys::Oid, FreeList>> = std::cell::RefCell::new(std::collections::HashMap::new());
}

/// Drops the free list this backend keeps of index `oid`.
pub(crate) fn drop_free_list(oid: pg_sys::Oid) {
    FREE_LISTS.with(|l| l.borrow_mut().remove(&oid));
}

/// The lowest page free right now, for an append: what `free_now(rel, m, 1)` finds, with the manifest
/// read, and its runs checked (C11), only when it isn't the one this backend keeps the list of. The
/// metapage's own runs, the in-flight ones, are checked every time (`check_claims`). For a caller that
/// holds the metapage's exclusive lock, with `m` its content.
pub(crate) fn free_page(rel: &PgRelation, m: &Meta) -> Option<pg_sys::BlockNumber> {
    super::blocks::check_claims(m).unwrap_or_else(|e| super::chain::stamp_mismatch_error(e));
    let at = (crate::view::locator(rel), m.incarnation, m.generation);
    if !FREE_LISTS.with(|l| l.borrow().get(&rel.oid()).is_some_and(|f| f.at == at)) {
        let free = super::manifest::read_manifest_free(rel, m).0.free;
        FREE_LISTS.with(|l| l.borrow_mut().insert(rel.oid(), FreeList { at, free }));
    }
    let page = FREE_LISTS.with(|l| first_unclaimed(&l.borrow()[&rel.oid()].free, &m.in_flight))?;
    // (what `check_runs` asks of the whole list, asked of the page as the metapage is now)
    if page >= m.blocks || page == m.pending.head.block || page == m.pending.tail.block {
        super::chain::stamp_mismatch_error(super::chain::ReadError::Shape { why: "a page in use is listed free or retired" });
    }
    Some(page)
}

/// The lowest page of `free` that no claim holds: a claimed run is passed in one step.
fn first_unclaimed(free: &Runs, claims: &[Claim]) -> Option<pg_sys::BlockNumber> {
    for &(start, len) in free.runs() {
        let mut page = start;
        while page < start + len {
            match claims.iter().find_map(|c| c.pages.run_end(page)) {
                Some(end) => page = end,
                None => return Some(page),
            }
        }
    }
    None
}

/// Removes `done` from every in-flight record, dropping a record left with none: every record's
/// runs gathered with their record's place and sorted once, then one sweep beside `done`'s sorted
/// runs, at most R + D steps for R in-flight runs and D done ones (RC-I20). In-flight records hold
/// no page twice (`check_runs`), so the gathered runs are apart.
pub(crate) fn take_done(in_flight: &mut Vec<Claim>, done: &Runs) {
    let mut all: Vec<(u32, u32, usize)> = Vec::with_capacity(in_flight.iter().map(|c| c.pages.runs().len()).sum());
    all.extend(in_flight.iter().enumerate().flat_map(|(k, c)| c.pages.runs().iter().map(move |&(s, l)| (s, l, k))));
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
    work::add(|w| w.sorts += 1);
    all.sort_unstable_by(|a, b| {
        #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
        work::add(|w| w.sort_cmps += 1);
        a.0.cmp(&b.0)
    });
    let d = done.runs();
    let mut kept: Vec<Vec<(u32, u32)>> = in_flight.iter().map(|c| Vec::with_capacity(c.pages.runs().len() + d.len().min(c.pages.runs().len() + 1))).collect();
    let mut j = 0;
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
    work::add(|w| w.sweep_bound += (all.len() + d.len()) as u64);
    // a step for each in-flight run and for each done run passed: done runs are apart and sorted,
    // so one that ends inside this run serves no later run, and one that ends past it stays
    for (start, len, k) in all {
        #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
        work::add(|w| w.sweep_steps += 1);
        let (mut s, e) = (u64::from(start), u64::from(start) + u64::from(len));
        while s < e {
            match d.get(j).map(|&(ds, dl)| (u64::from(ds), u64::from(ds) + u64::from(dl))) {
                Some((_, de)) if de <= s => {
                    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
                    work::add(|w| w.sweep_steps += 1);
                    j += 1;
                }
                Some((ds, de)) if ds < e => {
                    if ds > s {
                        kept[k].push((s as u32, (ds - s) as u32));
                    }
                    if de <= e {
                        #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
                        work::add(|w| w.sweep_steps += 1);
                        j += 1;
                    }
                    s = de.min(e).max(s);
                }
                _ => {
                    kept[k].push((s as u32, (e - s) as u32));
                    s = e;
                }
            }
        }
    }
    for (c, runs) in in_flight.iter_mut().zip(kept) {
        c.pages = Runs::from_runs(runs);
    }
    in_flight.retain(|c| !c.pages.is_empty());
}


/// Test builds: the claim trace (I11, finding 9): each hold of every claim, recorded after the hold
/// (never under the metapage lock) while `bitbm25.test_claim_trace` is on, for `test_claim_holds()`
/// to drain. The setting is an interval of observation: a large fixture makes more claims than the
/// rows hold, and a trace that fills up raises when read, never drops a row silently.
#[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
pub(crate) mod trace {
    use std::cell::{Cell, RefCell};

    use super::Runs;

    /// The rows the trace keeps between two drains.
    pub(crate) const ROWS: usize = 1024;

    /// One hold of one claim.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub(crate) struct Hold {
        /// The claim's number in this backend.
        pub(crate) claim: u64,
        /// Its kind: merge, manifest, private or claim (any other claim, `claim_or_raise`'s).
        pub(crate) kind: &'static str,
        /// The hold's number in its claim, from 1.
        pub(crate) hold: u32,
        /// The pages the hold recorded.
        pub(crate) recorded: Runs,
        pub(crate) free_scans: u32,
        /// The blocks the hold itself extended.
        pub(crate) hold_extended: u32,
        /// The blocks extended outside any hold since the claim's last one, by its calls' sizes.
        pub(crate) pre_extended: u32,
        pub(crate) extend_calls: Vec<u32>,
    }

    thread_local! {
        static CLAIMS: Cell<u64> = const { Cell::new(0) };
        static KIND: Cell<Option<&'static str>> = const { Cell::new(None) };
        static HOLDS: RefCell<Vec<Hold>> = const { RefCell::new(Vec::new()) };
        static OVERFLOWED: Cell<bool> = const { Cell::new(false) };
    }

    /// A claim began: its number and kind (`default` unless `private` names one).
    pub(crate) fn begin(default: &'static str) -> Claim {
        let claim = CLAIMS.get() + 1;
        CLAIMS.set(claim);
        Claim { claim, kind: KIND.get().unwrap_or(default) }
    }

    /// The claims begun in this backend so far: the number of the last one.
    pub(crate) fn claims() -> u64 {
        CLAIMS.get()
    }

    /// `f`, its claims of kind `kind`.
    pub(crate) fn kind<T>(kind: &'static str, f: impl FnOnce() -> T) -> T {
        let before = KIND.replace(Some(kind));
        let r = f();
        KIND.set(before);
        r
    }

    pub(crate) struct Claim {
        claim: u64,
        kind: &'static str,
    }

    impl Claim {
        /// A hold completed (a no-op unless the trace is on).
        pub(crate) fn hold(&self, hold: u32, recorded: &Runs, free_scans: u32, hold_extended: u32, pre_extended: u32, extend_calls: &[u32]) {
            if !crate::mutations::TEST_CLAIM_TRACE.get() {
                return;
            }
            crate::mutations::mark("bitbm25-mutation:test_claim_trace");
            HOLDS.with(|rows| {
                let mut rows = rows.borrow_mut();
                if rows.len() >= ROWS {
                    OVERFLOWED.set(true);
                    return;
                }
                if rows.capacity() == 0 {
                    rows.reserve_exact(ROWS);
                }
                rows.push(Hold { claim: self.claim, kind: self.kind, hold, recorded: recorded.clone(), free_scans, hold_extended, pre_extended, extend_calls: extend_calls.to_vec() });
            });
        }
    }

    /// The rows since the last call, or an error if the trace filled up meanwhile.
    pub(crate) fn drain() -> Result<Vec<Hold>, String> {
        let rows = HOLDS.with(|r| std::mem::take(&mut *r.borrow_mut()));
        if OVERFLOWED.replace(false) {
            return Err(format!("the claim trace filled up: more than {ROWS} holds since the last read (bitbm25.test_claim_trace is for an interval of observation)"));
        }
        Ok(rows)
    }
}

/// Test builds: the work the metapage lock covers, counted in this backend (RC-I20, finding 11).
#[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
pub(crate) mod work {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub(crate) struct Work {
        pub(crate) minus: u64,
        pub(crate) effective_free: u64,
        pub(crate) decodes: u64,
        pub(crate) sorts: u64,
        pub(crate) sort_cmps: u64,
        pub(crate) sweep_steps: u64,
        /// Each swap invocation's R + D: its in-flight runs and done runs.
        pub(crate) sweep_bound: u64,
        /// The merge arm: its inputs' sort, the stale test's and the replacement's comparisons.
        pub(crate) input_sort_cmps: u64,
        pub(crate) stale_cmps: u64,
        pub(crate) replace_cmps: u64,
    }

    thread_local! {
        static WORK: std::cell::Cell<Work> = const { std::cell::Cell::new(Work { minus: 0, effective_free: 0, decodes: 0, sorts: 0, sort_cmps: 0, sweep_steps: 0, sweep_bound: 0, input_sort_cmps: 0, stale_cmps: 0, replace_cmps: 0 }) };
    }

    pub(crate) fn add(f: impl FnOnce(&mut Work)) {
        let mut w = WORK.get();
        f(&mut w);
        WORK.set(w);
    }

    /// The work counted since the last call, and the count restarted (the pg tests read it).
    #[cfg(any(test, feature = "pg_test"))]
    pub(crate) fn take() -> Work {
        WORK.replace(Work::default())
    }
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

/// Whether `release` moved the claims' pages, or left them in their owner's record for lack of
/// room (a transaction's record then keeps them until `ReclaimInFlight` frees them after it ends).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Released {
    Released,
    Deferred,
}

/// Gives back what a cancelled writer claimed, in one metapage update: exactly these claims' pages
/// move from their owner's record to `RELEASED_OWNER`'s, which the next publishing swap frees,
/// if the encoded metapage plus the reserve still fits (`claim_within`'s rule); otherwise nothing
/// changes.
pub(crate) fn release(rel: &PgRelation, claims: &[Claim]) -> Released {
    if claims.iter().all(|c| c.pages.is_empty()) {
        return Released::Released;
    }
    update_meta(rel, |m| {
        let mut with = m.clone();
        for c in claims {
            for r in with.in_flight.iter_mut().filter(|r| r.owner == c.owner) {
                r.pages = r.pages.minus(&c.pages);
            }
            with.in_flight.retain(|r| !r.pages.is_empty());
            record(&mut with, &Claim { owner: RELEASED_OWNER, pages: c.pages.clone(), unused: Runs::default() });
        }
        if super::meta::encoded_len(&with) + RESERVE > super::CAPACITY {
            return Released::Deferred;
        }
        *m = with;
        Released::Released
    })
}

/// Adds `c` to the metapage's in-flight list, in its owner's one record: a transaction claims
/// over and over as it writes, and a record per claim would fill the metapage.
pub(crate) fn record(m: &mut Meta, c: &Claim) {
    match m.in_flight.iter_mut().find(|r| r.owner == c.owner) {
        Some(r) => r.pages = r.pages.union(&c.pages),
        None if c.pages.is_empty() => {}
        None => m.in_flight.push(Claim { unused: Runs::default(), ..c.clone() }),
    }
}

/// Up to `n` blocks the index hasn't handed out yet, at most `max_new` of them new (their count
/// returned beside them), for a caller that holds the metapage's exclusive lock and writes `m`
/// back with what it does with them.
/// Blocks past the recorded size come first: the file was extended for them (a claim's extension
/// outside its hold, or a crash or an error before they were recorded). The file's length is read
/// under the extension lock, so no other extension lands between the read and the new blocks.
/// Every recorded extension happens under the metapage's lock, so `blocks` only grows, and a block
/// past it is no one's.
pub(crate) fn extend(rel: &PgRelation, m: &mut Meta, n: u32, max_new: u32) -> (Vec<pg_sys::BlockNumber>, u32) {
    // where a Postgres ERROR (a full disk) meets the locked metapage in both callers (t/058)
    crate::inject::injection_point(c"bitbm25-extend-locked");
    // SAFETY: the relation's extension lock, held across the size read and the extension.
    unsafe { pg_sys::LockRelationForExtension(rel.as_ptr(), pg_sys::ExclusiveLock as pg_sys::LOCKMODE) };
    let mut size = nblocks(rel);
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
    crate::inject::injection_point(c"bitbm25-extend-sized");
    // a caller that didn't repair (none should): never hand out a block past the file's end
    while size < m.blocks {
        let got = extend_by(rel, m.blocks - size, true).1;
        #[cfg(feature = "measure")]
        crate::measure::hold_repaired(got);
        size += got;
    }
    let mut pages: Vec<pg_sys::BlockNumber> = (m.blocks..size).take(n as usize).collect();
    let new = (n - pages.len() as u32).min(max_new);
    let mut want = new;
    while want > 0 {
        let (first, got) = extend_by(rel, want, true);
        assert!(got > 0, "the buffer manager extends by at least one block");
        pages.extend(first..first + got);
        want -= got;
    }
    // SAFETY: taken above.
    unsafe { pg_sys::UnlockRelationForExtension(rel.as_ptr(), pg_sys::ExclusiveLock as pg_sys::LOCKMODE) };
    m.blocks = pages.last().map_or(m.blocks, |&last| m.blocks.max(last + 1));
    #[cfg(feature = "measure")]
    crate::measure::hold_extended(new);
    (pages, new)
}

#[cfg(test)]
mod free_page_tests {
    use super::*;

    /// `first_unclaimed` is `free_now`'s first page: the list less every claim's pages, whatever runs
    /// they make.
    #[test]
    fn first_unclaimed_is_the_first_free_now() {
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let mut rnd = |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        let claim = |pages: Vec<u32>| Claim { owner: pg_sys::TransactionId::from(3u32), pages: Runs::from_pages(pages), unused: Runs::default() };
        let (mut some, mut none) = (0, 0);
        for _ in 0..2_000 {
            let blocks = 2 + rnd(40) as u32;
            let mut free = Vec::new();
            let mut held: [Vec<u32>; 3] = Default::default();
            for p in 1..blocks {
                let listed = rnd(3) > 0;
                if listed {
                    free.push(p);
                }
                // a claim holds pages of the list and others
                if rnd(3) > 0 {
                    held[rnd(3) as usize].push(p);
                }
            }
            let (free, claims) = (Runs::from_pages(free), held.map(claim));
            let want = claims.iter().fold(free.clone(), |f, c| f.minus(&c.pages)).pages().next();
            assert_eq!(first_unclaimed(&free, &claims), want, "{free:?} {claims:?}");
            *if want.is_some() { &mut some } else { &mut none } += 1;
        }
        assert!(some > 100 && none > 100, "both answers: {some}, {none}");
    }
}
