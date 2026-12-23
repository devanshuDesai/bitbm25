//! Which merges a host tries when only a sizing pass can show that one fits its memory: a run of n
//! segments has about n²/2 parts, and a larger part can need less than one it holds, so trying them
//! all is not an option. `MergeSearch` picks the parts to try within a fixed allowance. It reads
//! nothing: the host gives it what its manifest says of each segment, and does the merges.
//!
//! What it keeps, over one maintenance pass of the host (a VACUUM), which makes a plan, searches
//! its runs, and plans again after a merge:
//! - **Work.** The refused sizing passes read at most twice the bytes of the first plan's runs, and
//!   one smallest part a run (the fewest bytes the rule allows). Rewrites of single segments count.
//!   Of equal segments that is about twice their bytes; of a run whose smallest part is nearly all
//!   of it, just under three times.
//! - **Progress.** A run it searches ends unmerged only when its smallest part was refused, by a
//!   bound or by its own sizing pass. A run of a later plan that the allowance no longer covers is
//!   left to the next maintenance pass, which has a new one. A later plan needs a merge, so a pass
//!   that leaves a run that way has merged something.
//! - **Whole first.** It tries a run whole before any part of it, unless a bound refuses that; and
//!   what one run's passes found decides nothing in another.
//! - **The rule.** A part short of the run keeps `merge_plan`'s rule: its oldest segment holds no
//!   more live rows than the rest of it, so none is rewritten to take in a few small new ones.
//! - **The end.** A new plan needs a merge, and pays for what it reads from what the first left.
//!
//! It can leave a merge that fits: in a run where another did not, or to the next pass.

use std::collections::{BTreeMap, HashSet};
use std::ops::Range;

/// A segment of a run, as the host's manifest gives it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RunMember {
    /// Names the segment: the output of a merge or a rewrite has another.
    pub id: u64,
    pub bytes: u64,
    /// Its rows, less those excluded.
    pub live: u64,
    /// Whether to rewrite it alone if it merges with no neighbour: its excluded share is past the
    /// host's threshold.
    pub rewrite: bool,
}

/// What came of a part the search handed out. `fits`: the bytes of a part like it that would fit,
/// going by its sizing pass. A guess, which only picks the next part.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tried {
    /// Merged and published.
    Merged { fits: u64 },
    /// Refused: `read` by its sizing pass, else by a bound before one began.
    Refused { read: bool, fits: u64 },
}

/// The search over one maintenance pass. `G` names a merge group: segments of two groups never
/// merge, and no group spends another's allowance.
#[derive(Debug)]
pub struct MergeSearch<G> {
    /// A plan after the first.
    again: bool,
    /// What each group's sizing passes may still read.
    left: BTreeMap<G, u64>,
    /// The runs that ended with nothing merged, by their members' ids.
    ended: HashSet<Vec<u64>>,
}

impl<G> Default for MergeSearch<G> {
    fn default() -> Self {
        MergeSearch { again: false, left: BTreeMap::new(), ended: HashSet::new() }
    }
}

impl<G: Ord> MergeSearch<G> {
    /// The runs searched from here on are a later plan's, made after a merge was published.
    pub fn plan_again(&mut self) {
        self.again = true;
    }

    /// Merges what it can of one run of a plan, `members` oldest first; a run of one is a rewrite.
    /// `may_fit` is false for a part a bound refuses from the manifest alone, and then for every
    /// part that holds it. `merge` merges a part's members into one segment and publishes it, or
    /// refuses it. Returns how many segments that removed; None if nothing was published.
    ///
    /// The run whole; then, after a refusal, the largest part from the newest end of at most the
    /// bytes predicted to fit and half those of the last one refused; after a merge, on with the
    /// members around it. When no part that small is left, the smallest part of the members left,
    /// and so on until one is refused. Last, each member left that is worth a rewrite, the smallest
    /// first. The allowance holds each run's smallest part back until something of it merges, so
    /// that part is always tried or refused by a bound before the run is left as it was.
    ///
    /// A run of a later plan is searched only if what is left of its group's allowance covers all
    /// its refused passes might read, and it didn't end with nothing merged before. Otherwise it is
    /// left to the next maintenance pass: to try it whole first, to end it only on its smallest
    /// part's refusal and to stay within the allowance can't all hold. Its rows' merge was mostly
    /// refused already in this pass, as the whole of an earlier run.
    pub fn run(&mut self, group: G, members: &[RunMember], may_fit: impl Fn(Range<usize>) -> bool, merge: impl FnMut(Range<usize>) -> Tried) -> Option<usize> {
        let n = members.len();
        let run = Run::new(members, may_fit);
        let whole = run.bytes(&(0..n));
        let least = run.smallest_parts().map(|p| run.bytes(&p)).min().unwrap_or(0);
        let allowed = if n > 1 { whole.saturating_mul(2).saturating_add(least) } else { whole };
        let ids: Vec<u64> = members.iter().map(|m| m.id).collect();
        let left = self.left.entry(group).or_insert(0);
        if !self.again {
            *left = left.saturating_add(allowed);
        } else if allowed > *left || self.ended.contains(&ids) {
            return None;
        }

        let mut tries = Tries { run: &run, merge, unread: allowed, fits: u64::MAX, refused: u64::MAX, taken: vec![false; n], merged: 0, removed: 0 };
        let rewrites = |i: usize| members[i].rewrite && (run.may_fit)(i..i + 1);
        // kept back for the smallest rewrite and, while nothing has merged, the smallest part
        let rewrite = (0..n).filter(|&i| rewrites(i)).map(|i| run.bytes(&(i..i + 1))).min().unwrap_or(0);
        // the stretches of members that may still hold a part to try, the newest last
        let mut open = Vec::new();
        if n > 0 && !((run.may_fit)(0..n) && tries.merge(0..n)) && n > 1 {
            open.push(0..n);
        }
        // each member's smallest part that may fit, the smallest of all first
        let mut smallest: Vec<Range<usize>> = run.smallest_parts().filter(|p| (run.may_fit)(p.clone())).collect();
        smallest.sort_by_key(|p| run.bytes(p));
        let mut smallest = smallest.into_iter();
        loop {
            while let Some(within) = open.pop() {
                let kept = rewrite + if tries.merged == 0 { least } else { 0 };
                let Some(part) = run.newest_part(&within, tries.next().min(tries.unread - kept)) else { continue };
                if tries.merge(part.clone()) {
                    open.extend([within.start..part.start, part.end..within.end]);
                } else {
                    open.push(within.start..part.end);
                }
            }
            // of the members left, the smallest part, unless one no larger was refused already
            let Some(part) = smallest.find(|p| !tries.taken[p.clone()].contains(&true)) else { break };
            if run.bytes(&part) >= tries.refused || run.bytes(&part) > tries.unread - rewrite || !tries.merge(part.clone()) {
                break;
            }
            let start = tries.taken[..part.start].iter().rposition(|&t| t).map_or(0, |i| i + 1);
            let end = tries.taken[part.end..].iter().position(|&t| t).map_or(n, |i| part.end + i);
            open.extend([start..part.start, part.end..end]);
        }
        if n > 1 {
            let mut alone: Vec<usize> = (0..n).filter(|&i| !tries.taken[i] && rewrites(i)).collect();
            alone.sort_by_key(|&i| run.bytes(&(i..i + 1)));
            for i in alone {
                if run.bytes(&(i..i + 1)) <= tries.unread {
                    tries.merge(i..i + 1);
                }
            }
        }

        *left -= allowed - tries.unread;
        if self.again {
            // merges pay too, so the plans end however many segments are added meanwhile
            *left = left.saturating_sub(tries.merged);
        }
        if tries.merged == 0 {
            self.ended.insert(ids);
            return None;
        }
        Some(tries.removed)
    }
}

/// One run's tries, and what they have found.
struct Tries<'a, F, M> {
    run: &'a Run<F>,
    merge: M,
    /// The bytes that refused sizing passes may still read.
    unread: u64,
    /// The bytes the last pass predicts would fit.
    fits: u64,
    /// The bytes of the last part refused.
    refused: u64,
    /// The members merged, their bytes, and the segments that removed.
    taken: Vec<bool>,
    merged: u64,
    removed: usize,
}

impl<F: Fn(Range<usize>) -> bool, M: FnMut(Range<usize>) -> Tried> Tries<'_, F, M> {
    /// Tries `part`; whether it merged.
    fn merge(&mut self, part: Range<usize>) -> bool {
        let bytes = self.run.bytes(&part);
        match (self.merge)(part.clone()) {
            Tried::Merged { fits } => {
                self.fits = fits;
                self.merged += bytes;
                self.removed += part.len() - 1;
                self.taken[part].fill(true);
                true
            }
            Tried::Refused { read, fits } => {
                self.fits = fits;
                self.refused = bytes;
                self.unread -= if read { bytes } else { 0 };
                false
            }
        }
    }

    /// The most bytes of the next part, but for the allowance.
    fn next(&self) -> u64 {
        if self.refused == u64::MAX {
            return self.fits;
        }
        self.fits.min(self.refused / 2)
    }
}

/// A run's members, for any part of it its bytes, and whether the rule allows it.
struct Run<F> {
    /// The bytes and live rows of the first i members.
    sums: Vec<(u64, u64)>,
    may_fit: F,
}

impl<F: Fn(Range<usize>) -> bool> Run<F> {
    fn new(members: &[RunMember], may_fit: F) -> Self {
        let mut sums = vec![(0u64, 0u64)];
        for m in members {
            let (bytes, live) = sums[sums.len() - 1];
            // (a segment of no bytes would make halving them never end)
            sums.push((bytes.saturating_add(m.bytes.max(1)), live.saturating_add(m.live)));
        }
        Run { sums, may_fit }
    }

    fn bytes(&self, part: &Range<usize>) -> u64 {
        self.sums[part.end].0 - self.sums[part.start].0
    }

    fn live(&self, part: Range<usize>) -> u64 {
        self.sums[part.end].1 - self.sums[part.start].1
    }

    /// `merge_plan`'s rule, for a part of two or more.
    fn allowed(&self, part: &Range<usize>) -> bool {
        self.live(part.start..part.start + 1) <= self.live(part.start + 1..part.end)
    }

    /// Of the parts within `within` the rule allows, of at most `most` bytes, which no bound
    /// refuses: of those with the newest end, the largest.
    fn newest_part(&self, within: &Range<usize>, most: u64) -> Option<Range<usize>> {
        (within.start + 2..=within.end).rev().find_map(|end| {
            // bytes and the bound only fall as the oldest members go
            let first = first(within.start..end, |a| self.bytes(&(a..end)) <= most && (self.may_fit)(a..end));
            // (each member the rule refuses holds more live rows than all after it: at most 65)
            (first..end - 1).map(|a| a..end).find(|p| self.allowed(p))
        })
    }

    /// The parts short of the run the rule allows with the fewest bytes for their oldest member.
    fn smallest_parts(&self) -> impl Iterator<Item = Range<usize>> + '_ {
        let n = self.sums.len() - 1;
        (0..n.saturating_sub(1)).filter_map(move |a| {
            let end = first(a + 2..n + 1, |end| self.allowed(&(a..end)));
            (end <= n && (a, end) != (0, n)).then_some(a..end)
        })
    }
}

/// The first of `at` that `is` holds for, given that it holds for all after one it holds for;
/// `at.end` if none.
fn first(at: Range<usize>, is: impl Fn(usize) -> bool) -> usize {
    let (mut lo, mut hi) = (at.start, at.end);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if is(mid) {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    lo
}
