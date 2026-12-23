//! `MergeSearch` over generated maintenance passes, driven as pg's VACUUM drives it: plan, search
//! each run, plan again after a merge. What fits is an oracle's answer, additive or as hostile as
//! the generator can make it (each part's need drawn apart, a need that falls when an input is
//! added, only one part that fits), and its predictions are anything at all. Every pass is checked
//! against brute force for what the module promises.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

use bitbm25::{merge_plan, MergeSearch, RunMember, SegmentStats, Tried};

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = mix(self.0.wrapping_add(0x9E37_79B9_7F4A_7C15));
        self.0
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

fn mix(mut z: u64) -> u64 {
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

#[derive(Clone, Copy, Debug)]
struct Seg {
    id: u64,
    group: u64,
    bytes: u64,
    rows: u64,
    live: u64,
}

fn bytes(p: &[Seg]) -> u64 {
    p.iter().map(|s| s.bytes).sum()
}

fn live(p: &[Seg]) -> u64 {
    p.iter().map(|s| s.live).sum()
}

/// `merge_plan`'s rule, for a part of two or more.
fn ruled(p: &[Seg]) -> bool {
    p[0].live <= live(&p[1..])
}

#[derive(Clone, Copy, Debug)]
enum Need {
    Nothing,
    PerByte,
    /// Each part's need drawn apart.
    Drawn,
    /// Per byte, but far less for every third count of inputs.
    Dips,
    AtMost(usize),
    /// Only parts of at most these bytes fit.
    Small(u64),
    /// No part that holds the newest segment fits.
    NotNewest(u64),
    /// Not even a rewrite fits.
    Always,
}

/// What fits, and what a try answers.
#[derive(Clone, Copy, Debug)]
struct Oracle {
    seed: u64,
    need: Need,
    budget: u64,
    /// The proven floor's bytes a row (it only grows with a part).
    floor: u64,
    guess: Guess,
}

/// How a try predicts the bytes that would fit.
#[derive(Clone, Copy, Debug)]
enum Guess {
    /// Anything: a draw, sometimes far off.
    Wild,
    /// In proportion to the budget, 1/16 kept back, as VACUUM's are: for `Need::PerByte`.
    Fair,
    None,
}

impl Oracle {
    fn draw(&self, p: &[Seg], salt: u64) -> u64 {
        p.iter().fold(mix(self.seed ^ salt), |h, s| mix(h ^ s.id))
    }

    fn floor(&self, p: &[Seg]) -> u64 {
        self.floor * p.iter().map(|s| s.rows).sum::<u64>()
    }

    fn may_fit(&self, p: &[Seg]) -> bool {
        self.floor(p) <= self.budget
    }

    fn fits(&self, p: &[Seg]) -> bool {
        let over = |is: bool| if is { self.budget + 1 } else { 0 };
        let need = match self.need {
            Need::Nothing => 0,
            Need::PerByte => bytes(p),
            Need::Drawn => self.draw(p, 1) % (3 * self.budget),
            Need::Dips => bytes(p) / if p.len() % 3 == 0 { 4 } else { 1 },
            Need::AtMost(n) => over(p.len() > n),
            Need::Small(b) => over(bytes(p) > b),
            Need::NotNewest(id) => over(p.iter().any(|s| s.id == id)),
            Need::Always => over(true),
        };
        need.max(self.floor(p)) <= self.budget
    }

    /// The answer to a try of `p`. One refusal in eight is a bound's that opening the files proved
    /// (none at seed 0).
    fn tried(&self, p: &[Seg]) -> Tried {
        let b = bytes(p);
        let fits = match self.guess {
            Guess::Wild => [0, b / 16, b / 3, self.budget, b * 2, u64::MAX][(self.draw(p, 2) % 6) as usize],
            Guess::Fair => self.budget / 16 * 15,
            Guess::None => u64::MAX,
        };
        match self.fits(p) {
            true => Tried::Merged { fits },
            false => Tried::Refused { read: self.seed == 0 || self.draw(p, 3) % 8 > 0, fits },
        }
    }

    /// `p` merged. Its id and size are drawn from its inputs alone, so a pass over one group makes
    /// the same outputs as a pass over all.
    fn output(&self, p: &[Seg]) -> Seg {
        let kept = if self.seed == 0 { 100 } else { 60 + self.draw(p, 4) % 45 }; // percent
        Seg { id: self.draw(p, 5) | 1 << 63, group: p[0].group, bytes: (bytes(p) * live(p) / p.iter().map(|s| s.rows).sum::<u64>() * kept / 100).max(1), rows: live(p), live: live(p) }
    }
}

/// What one maintenance pass did.
#[derive(Debug)]
struct Pass {
    runs: Vec<Searched>,
    /// The segments rewritten alone, or tried: at which plan, and the answer.
    rewrites: Vec<(usize, Seg, Tried)>,
}

impl Pass {
    fn published(&self) -> bool {
        self.runs.iter().any(|r| r.merged() > 0) || self.rewrites.iter().any(|w| matches!(w.2, Tried::Merged { .. }))
    }
}

/// One run a pass planned, of two segments or more.
#[derive(Clone, Debug)]
struct Searched {
    plan: usize,
    members: Vec<Seg>,
    /// Whether it was searched: a later plan's may have to wait.
    begun: bool,
    tries: Vec<(Range<usize>, Tried)>,
    /// Every part the rule allows, by brute force, the whole run last.
    legal: Vec<Range<usize>>,
}

impl Searched {
    /// The bytes its refused sizing passes read.
    fn refused(&self) -> u64 {
        self.tries.iter().filter(|t| matches!(t.1, Tried::Refused { read: true, .. })).map(|t| bytes(&self.members[t.0.clone()])).sum()
    }

    fn merged(&self) -> u64 {
        self.tries.iter().filter(|t| matches!(t.1, Tried::Merged { .. })).map(|t| bytes(&self.members[t.0.clone()])).sum()
    }

    /// The bytes of its smallest part.
    fn least(&self) -> u64 {
        self.legal.iter().map(|p| bytes(&self.members[p.clone()])).min().unwrap()
    }

    /// What its refused passes read less than.
    fn allowed(&self) -> u64 {
        2 * bytes(&self.members)
    }
}

fn legal(members: &[Seg]) -> Vec<Range<usize>> {
    let n = members.len();
    let short = (0..n).flat_map(|a| (a + 2..=n).map(move |b| a..b)).filter(|p| *p != (0..n) && ruled(&members[p.clone()]));
    short.chain([0..n]).collect()
}

/// The index's settings, and what else happens to it.
#[derive(Clone, Copy, Debug)]
struct World {
    oracle: Oracle,
    cap: Option<u64>,
    threshold: f64,
    /// Trims a run to its newest members, as `target_segment_count` does: this many.
    trim: Option<usize>,
    /// Segments flushed after every plan, and their bytes.
    flushed: Option<u64>,
}

impl World {
    /// Whether a segment is past the threshold.
    fn worth(&self, s: &Seg) -> bool {
        (s.rows - s.live) as f64 > self.threshold * s.rows as f64
    }
}

/// `inputs`, there in a row, replaced by `output`.
fn replace(segs: &mut Vec<Seg>, inputs: &[Seg], output: Seg) {
    let at = segs.iter().position(|s| s.id == inputs[0].id).expect("an input is there once");
    segs[at] = output;
    segs.retain(|s| !inputs.iter().any(|m| m.id == s.id));
}

/// One maintenance pass over `segs`, as pg's `merge_all` makes it.
fn pass(w: &World, segs: &mut Vec<Seg>) -> Pass {
    let mut search = MergeSearch::default();
    let mut out = Pass { runs: Vec::new(), rewrites: Vec::new() };
    for plan in 0.. {
        assert!(plan < 20_000, "the plans end: {w:?}");
        let mut runs: Vec<Vec<Seg>> = Vec::new();
        for g in segs.iter().map(|s| s.group).collect::<BTreeSet<_>>() {
            let of: Vec<Seg> = segs.iter().filter(|s| s.group == g).copied().collect();
            let stats: Vec<_> = of.iter().map(|s| SegmentStats::new(s.rows, s.rows - s.live, s.bytes)).collect();
            for group in merge_plan(&stats, w.threshold) {
                let mut cut: Vec<Vec<Seg>> = vec![Vec::new()];
                for s in group.iter().map(|&i| of[i]) {
                    let run = cut.last().unwrap();
                    if !run.is_empty() && w.cap.is_some_and(|c| bytes(run) + s.bytes > c) {
                        cut.push(Vec::new());
                    }
                    cut.last_mut().unwrap().push(s);
                }
                runs.extend(cut.into_iter().filter(|r| r.len() > 1));
            }
        }
        runs.reverse();
        if let Some(k) = w.trim {
            runs.iter_mut().for_each(|r| drop(r.drain(..r.len().saturating_sub(k))));
        }
        let mut published = false;
        for members in runs {
            let tries = RefCell::new(Vec::new());
            let given: Vec<RunMember> = members.iter().map(|s| RunMember { id: s.id, bytes: s.bytes, live: s.live }).collect();
            let before = segs.len();
            let removed = search.run(
                members[0].group,
                &given,
                |p| w.oracle.may_fit(&members[p]),
                |p| {
                    let t = w.oracle.tried(&members[p.clone()]);
                    tries.borrow_mut().push((p.clone(), t));
                    if let Tried::Merged { .. } = t {
                        replace(segs, &members[p.clone()], w.oracle.output(&members[p]));
                    }
                    t
                },
            );
            let tries = tries.into_inner();
            assert_eq!(removed.is_some(), tries.iter().any(|t| matches!(t.1, Tried::Merged { .. })), "it says whether it published");
            assert_eq!(removed.unwrap_or(0), before - segs.len(), "and how many segments that removed");
            published |= removed.is_some();
            let begun = !tries.is_empty() || plan == 0;
            out.runs.push(Searched { plan, legal: legal(&members), members, begun, tries });
        }
        if !published {
            // nothing merges any more: each segment worth it is rewritten alone, if that fits
            for s in segs.clone().iter().filter(|s| w.worth(s) && w.oracle.may_fit(&[**s])) {
                published |= search.rewrite(s.id, || {
                    let t = w.oracle.tried(&[*s]);
                    out.rewrites.push((plan, *s, t));
                    if let Tried::Merged { .. } = t {
                        replace(segs, &[*s], w.oracle.output(&[*s]));
                    }
                    t
                });
            }
        }
        if !published {
            break;
        }
        search.plan_again();
        if let Some(b) = w.flushed {
            for k in 0..2 {
                segs.push(Seg { id: 1 << 62 | (plan as u64) << 1 | k, group: 0, bytes: b, rows: 10, live: 10 });
            }
        }
    }
    out
}

/// The most the refused passes of one maintenance pass read, in thousandths of what they may and
/// of the first plan's runs' bytes, and what the generator reached.
#[derive(Default, Debug)]
struct Worst {
    of_allowed: u64,
    of_runs: u64,
    tries: usize,
    searched: usize,
    unmerged: usize,
    waited: usize,
    later: usize,
    rewrites: usize,
}

fn check(w: &World, pass: &Pass, left_over: &[Seg], worst: &mut Worst) {
    let ctx = || format!("{w:?}\n{pass:#?}");
    let runs = &pass.runs;
    // each rewrite once, and at the end none left untried but by a bound
    let mut seen = BTreeSet::new();
    assert!(pass.rewrites.iter().all(|r| seen.insert(r.1.id)), "a segment rewritten twice: {}", ctx());
    for s in left_over.iter().filter(|s| w.worth(s)) {
        assert!(seen.contains(&s.id) || !w.oracle.may_fit(&[*s]), "a rewrite never tried, {s:?}: {}", ctx());
    }
    // A: against the first plan's runs alone, by the statement itself
    let first = || runs.iter().filter(|r| r.plan == 0);
    let rewrites: u64 = pass.rewrites.iter().filter(|r| matches!(r.2, Tried::Refused { read: true, .. })).map(|r| r.1.bytes).sum();
    let refused = runs.iter().map(Searched::refused).sum::<u64>() + rewrites;
    let may = first().map(Searched::allowed).sum::<u64>() + pass.rewrites.iter().map(|r| r.1.bytes).sum::<u64>();
    assert!(refused <= may, "A: refused passes read {refused}, of at most {may}: {}", ctx());
    let base = first().map(|r| bytes(&r.members)).sum::<u64>();
    if base > 0 {
        worst.of_allowed = worst.of_allowed.max(refused * 1000 / may);
        worst.of_runs = worst.of_runs.max((refused - rewrites) * 1000 / base);
    }
    worst.rewrites += pass.rewrites.len();
    let mut left: BTreeMap<u64, u64> = BTreeMap::new();
    for (k, r) in runs.iter().enumerate() {
        let (n, m) = (r.members.len(), &r.members);
        let left = left.entry(m[0].group).or_default();
        if r.plan == 0 {
            *left += r.allowed();
        }
        let ids = |r: &Searched| r.members.iter().map(|s| s.id).collect::<Vec<_>>();
        let ended = runs[..k].iter().any(|e| e.begun && e.merged() == 0 && ids(e) == ids(r));
        let covered = r.plan == 0 || (r.allowed() <= *left && !ended);
        worst.searched += usize::from(r.begun);
        worst.later += usize::from(r.begun && r.plan > 0);
        worst.waited += usize::from(!covered && !ended);
        worst.tries = worst.tries.max(r.tries.len());
        if !covered {
            assert!(r.tries.is_empty(), "a run its allowance doesn't cover waits: {}", ctx());
            continue;
        }
        assert!(r.refused() < r.allowed(), "A: a run's refused passes read {}, of at most {}: {}", r.refused(), r.allowed(), ctx());
        *left -= r.refused();
        if r.plan > 0 {
            *left = left.saturating_sub(r.merged());
        }
        // B: nothing merged only if a smallest part was refused, by a bound or its own pass
        if r.merged() == 0 {
            let least = r.least();
            let refused = |p: &Range<usize>| !w.oracle.may_fit(&m[p.clone()]) || r.tries.iter().any(|t| t.0 == *p && matches!(t.1, Tried::Refused { .. }));
            assert!(r.legal.iter().any(|p| bytes(&m[p.clone()]) == least && refused(p)), "B: {r:#?} of {w:?}");
            worst.unmerged += 1;
        }
        // C: the whole run first, unless a bound refuses it
        match w.oracle.may_fit(m) {
            true => assert_eq!(r.tries[0].0, 0..n, "C: {}", ctx()),
            false => assert!(r.tries.iter().all(|t| t.0 != (0..n)), "a part a bound refuses is never tried: {}", ctx()),
        }
        for (p, _) in &r.tries {
            assert!(w.oracle.may_fit(&m[p.clone()]), "a part a bound refuses is never tried: {}", ctx());
            // D: the rule, or the whole run
            assert!(p.len() > 1 && (*p == (0..n) || ruled(&m[p.clone()])), "D: {p:?}: {}", ctx());
        }
        // no part twice, and none that overlaps a merged one
        for (i, (p, _)) in r.tries.iter().enumerate() {
            for (q, t) in &r.tries[..i] {
                assert!(p != q, "{p:?} tried twice: {}", ctx());
                assert!(matches!(t, Tried::Refused { .. }) || p.end <= q.start || q.end <= p.start, "{p:?} overlaps the merged {q:?}: {}", ctx());
            }
        }
    }
    // E: a plan after the first only where the one before it published
    let plans = runs.iter().map(|r| r.plan).chain(pass.rewrites.iter().map(|r| r.0)).max().unwrap_or(0);
    for k in 0..plans {
        let rewrote = pass.rewrites.iter().any(|r| r.0 == k && matches!(r.2, Tried::Merged { .. }));
        assert!(rewrote || runs.iter().any(|r| r.plan == k && r.merged() > 0), "E: plan {k} published nothing: {}", ctx());
    }
}

fn generated(rng: &mut Rng) -> (World, Vec<Seg>) {
    let n = match rng.below(4) {
        0 => 1 + rng.below(4),
        1 => 2 + rng.below(12),
        _ => 2 + rng.below(48),
    };
    let groups = [1, 1, 2, 4][rng.below(4) as usize];
    let (shape, sizes, dead) = (rng.below(5), rng.below(4), rng.below(3));
    let segs: Vec<Seg> = (0..n)
        .map(|i| {
            let live = match shape {
                0 => 1000,
                1 => 3u64.pow((rng.below(9)) as u32),
                2 => 1 + rng.below(3000),
                3 => 1 + (1 << 20 >> i.min(20)), // each about what all the newer hold
                _ => 500 + 10 * i,
            };
            let excluded = if dead > 0 && rng.below(3) < dead { live * rng.below(200) / 100 } else { 0 };
            let bytes = match sizes {
                0 => 1000,
                1 => (live + excluded) * 30,
                2 => (live + excluded) * (1 + rng.below(60)),
                _ => rng.next() >> (40 + rng.below(23)) | 1,
            };
            Seg { id: i, group: rng.below(groups), bytes, rows: live + excluded, live }
        })
        .collect();
    let (total, rows) = (bytes(&segs), segs.iter().map(|s| s.rows).sum::<u64>());
    let one = segs[rng.below(n) as usize].bytes;
    let budget = 1 + match rng.below(3) {
        0 => rng.below(total),
        1 => one * (1 + rng.below(4)),
        _ => rng.below(2 * total / n + 1),
    };
    let need = match rng.below(9) {
        0 => Need::Nothing,
        1 => Need::PerByte,
        2 | 3 => Need::Drawn,
        4 => Need::Dips,
        5 => Need::AtMost(1 + rng.below(6) as usize),
        6 => Need::Small(one + rng.below(3 * total / n + 1)),
        7 => Need::NotNewest(segs.last().unwrap().id),
        _ => Need::Always,
    };
    let floor = if rng.below(3) == 0 { budget * (1 + rng.below(4)) / rows.max(1) } else { 0 };
    let w = World {
        oracle: Oracle { seed: rng.next(), need, budget, floor, guess: Guess::Wild },
        cap: (rng.below(4) == 0).then(|| 1 + rng.below(total)),
        threshold: [0.05, 0.2, 0.5][rng.below(3) as usize],
        trim: (rng.below(8) == 0).then(|| 2 + rng.below(n) as usize),
        flushed: (rng.below(8) == 0).then(|| (total / 200).max(1)),
    };
    (w, segs)
}

/// The module's promises over at least 100,000 generated runs, each index vacuumed until a pass
/// publishes nothing: that end comes, and leaves no run whose smallest part fits. With several
/// groups, each group's tries are those of a pass over it alone.
#[test]
fn keeps_its_promises() {
    let mut rng = Rng(0xF8);
    let mut worst = Worst::default();
    let mut cases = 0;
    while worst.searched < 100_000 || cases < 10_000 {
        let (w, mut segs) = generated(&mut rng);
        cases += 1;
        for round in 0.. {
            assert!(round <= 200, "the passes end: {w:?}");
            let start = segs.clone();
            let all = pass(&w, &mut segs);
            check(&w, &all, &segs, &mut worst);
            if w.flushed.is_none() {
                for g in start.iter().map(|s| s.group).collect::<BTreeSet<_>>() {
                    let mut own: Vec<Seg> = start.iter().filter(|s| s.group == g).copied().collect();
                    let alone = pass(&w, &mut own);
                    let tries = |p: &Pass| p.runs.iter().filter(|r| r.members[0].group == g && r.begun && !r.tries.is_empty()).map(|r| (r.members[0].id, r.tries.clone())).collect::<Vec<_>>();
                    let rewrites = |p: &Pass| p.rewrites.iter().filter(|r| r.1.group == g).map(|r| (r.1.id, r.2)).collect::<Vec<_>>();
                    assert_eq!((tries(&all), rewrites(&all)), (tries(&alone), rewrites(&alone)), "group {g} tried as if alone: {w:?}");
                }
            }
            if w.flushed.is_some() {
                break;
            }
            if !all.published() {
                for r in &all.runs {
                    let least = r.least();
                    let smallest = |p: &&Range<usize>| bytes(&r.members[(*p).clone()]) == least;
                    assert!(r.legal.iter().filter(smallest).any(|p| !w.oracle.fits(&r.members[p.clone()])), "stuck with a smallest part that fits: {w:?} {r:#?}");
                }
                break;
            }
        }
    }
    println!("{cases} indexes: {worst:?}");
    assert!(worst.unmerged > 1000 && worst.later > 1000 && worst.waited > 1000 && worst.rewrites > 1000, "the generator reaches each ending: {worst:?}");
}

fn equal(n: u64) -> Vec<Seg> {
    (0..n).map(|id| Seg { id, group: 0, bytes: 1000, rows: 100, live: 100 }).collect()
}

fn world(need: Need) -> World {
    World { oracle: Oracle { seed: 0, need, budget: 1 << 40, floor: 0, guess: Guess::None }, cap: None, threshold: 0.2, trim: None, flushed: None }
}

/// A hundred equal segments of which no two fit: at each pass the refused passes stay within the
/// allowance, in a handful of tries, where trying every pair would take ninety-nine.
#[test]
fn hopeless_run_is_cheap_every_time() {
    let mut segs = equal(100);
    for _ in 0..2 {
        let runs = pass(&world(Need::AtMost(1)), &mut segs).runs;
        assert_eq!((runs.len(), segs.len()), (1, 100));
        assert!(runs[0].refused() < 2 * 100_000 && runs[0].tries.len() <= 8, "{runs:#?}");
    }
}

/// The newest pair doesn't fit and one far from it does: found, as the run's smallest part.
#[test]
fn smallest_part_elsewhere_merges() {
    let mut segs = equal(12);
    (segs[4].bytes, segs[5].bytes) = (400, 500);
    pass(&world(Need::Small(900)), &mut segs);
    assert_eq!(segs.len(), 11);
    assert!(segs.iter().filter(|s| s.rows == 200).count() == 1, "{segs:?}");
}

/// Why a later plan's run can wait. Of eight equal segments two fit and three don't. The first
/// plan's refused passes read 8 and 4 of the 16 allowed, then four pairs merge. A second plan would
/// have to try all 8 again first: more than is left. So the pass ends there, and the next one, with
/// an allowance of its own, goes on.
#[test]
fn later_plan_waits_for_its_allowance() {
    let mut segs = equal(8);
    let w = world(Need::AtMost(2));
    let runs = pass(&w, &mut segs).runs;
    assert_eq!(segs.len(), 4, "{runs:#?}");
    assert!(runs.iter().all(|r| r.plan == 0 || !r.begun), "{runs:#?}");
    pass(&w, &mut segs);
    assert_eq!(segs.len(), 2);
}

/// How many passes publish something before one does not.
fn passes(w: &World, segs: &mut Vec<Seg>) -> u32 {
    (0..).find(|_| !pass(w, segs).published()).unwrap()
}

/// An unchanged index is done after a few passes. Where a merge needs memory for the bytes it reads
/// and bytes roughly follow rows, that takes at most four, however many segments it starts with;
/// where only two segments fit whatever they hold, one a doubling.
#[test]
fn converges_in_a_few_passes() {
    let mut rng = Rng(0xF82);
    for n in [8u64, 32, 128, 512] {
        for case in 0..4000 / n {
            let mut segs = equal(n);
            for (i, s) in segs.iter_mut().enumerate() {
                let live = [1000, 1 + rng.below(3000), 10 * 3u64.pow(rng.below(9) as u32), 10 + (10 << 20 >> i.min(20)), 500 + 10 * i as u64][(case % 5) as usize];
                (s.rows, s.live, s.bytes) = (live, live, live * (30 + [0, 30, 200][(case % 3) as usize] * rng.below(100) / 100));
            }
            let mut w = world(Need::PerByte);
            (w.oracle.guess, w.oracle.budget) = (Guess::Fair, bytes(&segs) / (2 + rng.below(n)));
            let took = passes(&w, &mut segs);
            assert!(took <= 4, "{n} segments, case {case}: {took} passes");
        }
        assert_eq!(passes(&world(Need::AtMost(2)), &mut equal(n)), n.ilog2(), "{n} equal segments, merged two by two");
    }
}

/// The search asks little of its host's bound, however many segments a run has.
#[test]
fn long_run_is_searched_fast() {
    for need in [Need::AtMost(1), Need::AtMost(2), Need::Nothing] {
        let (n, w) = (20_000, world(need));
        let members: Vec<RunMember> = equal(n).iter().map(|s| RunMember { id: s.id, bytes: s.bytes, live: s.live }).collect();
        let (segs, asked) = (equal(n), std::cell::Cell::new(0u64));
        let may_fit = |_| {
            asked.set(asked.get() + 1);
            true
        };
        MergeSearch::default().run(0, &members, may_fit, |p| w.oracle.tried(&segs[p]));
        assert!(asked.get() < 100 * n, "{need:?}: the bound asked {} times for {n} members", asked.get());
    }
}

/// Whatever the sizes, a run ends within its allowance: no bytes, no live rows, the largest counts a
/// u64 holds, and what refuses or merges anything. A run of none or one asks nothing.
#[test]
fn any_sizes_end_within_the_allowance() {
    let values = [0, 1, u64::MAX];
    for n in 0..5usize {
        for code in 0..9usize.pow(n as u32) {
            let digits = |i: usize| code / 9usize.pow(i as u32) % 9;
            let members: Vec<RunMember> = (0..n).map(|i| RunMember { id: i as u64, bytes: values[digits(i) % 3], live: values[digits(i) / 3] }).collect();
            for (may, fits) in [(true, 0), (true, 2), (true, 5), (false, 5)] {
                for guess in [0, 1, u64::MAX] {
                    let (mut tries, mut read) = (0, 0u128);
                    let size = |p: &[RunMember]| p.iter().map(|m| u128::from(m.bytes.max(1))).sum::<u128>();
                    let removed = MergeSearch::default().run((), &members, |_| may, |p| {
                        tries += 1;
                        assert!(tries < 50, "it ends: {members:?}");
                        if p.len() <= fits {
                            return Tried::Merged { fits: guess };
                        }
                        read += size(&members[p]);
                        Tried::Refused { read: true, fits: guess }
                    });
                    assert!(read == 0 || read < 2 * size(&members), "{read} read of {members:?}");
                    if n < 2 || !may {
                        assert_eq!((removed, tries), (None, 0));
                    }
                }
            }
        }
    }
}

/// A rewrite is tried once a pass, whatever came of it.
#[test]
fn rewrites_are_tried_once() {
    let mut search = MergeSearch::<()>::default();
    assert!(!search.rewrite(7, || Tried::Refused { read: true, fits: 0 }));
    assert!(!search.rewrite(7, || panic!("tried again")));
    search.plan_again();
    assert!(!search.rewrite(7, || panic!("tried again")));
    assert!(search.rewrite(8, || Tried::Merged { fits: 0 }));
}
