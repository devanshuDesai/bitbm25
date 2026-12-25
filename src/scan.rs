//! Runs a planned query over one segment.
//!
//! Blocks are handled a window at a time (`WINDOW` blocks), so per-query state stays in L1 however
//! large the segment is. For ranked ORs and trees:
//!   1. every scoring term adds its bound for each block of the window into a `u16` accumulator.
//!      Terms in a quarter of the blocks or more keep a bound byte per block and add eight blocks
//!      per step; for the
//!      others the bound comes from the largest tf the term has in the block and the block's
//!      shortest row, found while its postings for the window are decoded (once: step 3 reuses them);
//!   2. blocks whose summed bound can't reach the current k-th score are skipped;
//!   3. in a block that can, each row's own bound (the sum over the terms that row holds) is formed
//!      for all 64 rows at once, and only rows that can still qualify are scored exactly.
//!
//! ANDs walk the rarest term's blocks and look the others up there, skipping a block before any
//! lookup when a term with bound bytes is missing from it or the bounds can't reach the threshold.
//! Unranked, they AND whole windows of row masks instead when the rarest term is common. Counts and
//! unscored visits never look at frequencies. Phrases are ANDs whose rows are then checked against
//! positions; ranked, a row is scored first and its positions read only if it would enter the top k.
//!
//! Bounds are rounded up and thresholds down wherever they are quantized, and ties on the k-th
//! score are kept, so results equal exhaustive scoring exactly. Scores and sums of bounds are added
//! up in f64, so their rounding stays far inside those margins however many terms a query has.

use crate::seg::{FieldData, Index, PosCursor, Postings, EDGES, SHIFT, UNKNOWN};
use crate::column::Placed;
use crate::pred::{PNode, PredPlan};
use crate::value::{pg_cmp, pg_eq, range_op};
use crate::{CmpOp, Filter, Node, PosNode, RangeOp, Shape, Stats, TopK, Value};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

const WINDOW: u32 = 4096; // blocks per window: 8 KB of accumulators
const SEED: usize = 32; // blocks scored first, best bound first, while the heap is filling

/// Where ranked scans spend their time, summed over calls (with the `prof` feature): nanoseconds
/// setting up, summing bounds, and scoring blocks; then blocks scored and rows scored.
#[cfg(feature = "prof")]
pub static WORK: [std::sync::atomic::AtomicU64; 5] = [const { std::sync::atomic::AtomicU64::new(0) }; 5];

#[cfg(feature = "prof")]
fn work(i: usize, n: u64) {
    WORK[i].fetch_add(n, std::sync::atomic::Ordering::Relaxed);
}

/// A plan's term as one segment holds it.
pub(crate) struct QTerm<'a> {
    pub(crate) p: Postings<'a>,
    pub(crate) idf: f32,
}

/// What to do with matches.
pub(crate) enum Sink<'s> {
    /// Keep the best; `prune` off scores every match (same answer, slowly, for checking).
    Top { top: &'s mut TopK, prune: bool },
    Count(&'s mut u64),
    Each(&'s mut dyn FnMut(u64)),
    /// Each block with matches: the segment, the block, and its matching rows as a mask.
    Blocks(&'s mut dyn FnMut(&Index, u32, u64)),
}

/// A search's counters (`Search::with_counters`): one cell per `ScanCounters` field, shared by the
/// search and its cursor, added to per block and per segment, never per row.
#[derive(Default)]
pub(crate) struct Cells {
    pub(crate) segments: AtomicU64,
    pub(crate) segments_pruned: AtomicU64,
    pub(crate) blocks_scored: AtomicU64,
    pub(crate) blocks_skipped_by_bound: AtomicU64,
    pub(crate) blocks_skipped_by_filter: AtomicU64,
    pub(crate) rows_scored: AtomicU64,
    pub(crate) searches: AtomicU64,
}

impl Cells {
    pub(crate) fn read(&self) -> crate::ScanCounters {
        let r = |c: &AtomicU64| c.load(Relaxed);
        crate::ScanCounters {
            segments: r(&self.segments),
            segments_pruned: r(&self.segments_pruned),
            blocks_scored: r(&self.blocks_scored),
            blocks_skipped_by_bound: r(&self.blocks_skipped_by_bound),
            blocks_skipped_by_filter: r(&self.blocks_skipped_by_filter),
            rows_scored: r(&self.rows_scored),
            searches: r(&self.searches),
        }
    }

    /// A block whose rows (`rows`, a mask) went to the sink: scored, counted or visited.
    #[inline]
    pub(crate) fn scored(&self, rows: u64) {
        self.scored_rows(rows.count_ones() as u64)
    }

    /// A block of which `n` rows were scored (none: nothing counted).
    #[inline]
    pub(crate) fn scored_rows(&self, n: u64) {
        if n != 0 {
            self.blocks_scored.fetch_add(1, Relaxed);
            self.rows_scored.fetch_add(n, Relaxed);
        }
    }

    #[inline]
    pub(crate) fn bound(&self, blocks: u64) {
        self.blocks_skipped_by_bound.fetch_add(blocks, Relaxed);
    }

    /// A row counted as scored that a column-first limit then ruled out; `left`, the block's rows
    /// still counted: none, and the block was skipped by bound instead.
    pub(crate) fn ruled_out(&self, left: u64) {
        self.rows_scored.fetch_sub(1, Relaxed);
        if left == 0 {
            self.blocks_scored.fetch_sub(1, Relaxed);
            self.bound(1);
        }
    }
}

/// `c`, if the search counts.
#[inline(always)]
pub(crate) fn tally(c: Option<&Cells>, f: impl FnOnce(&Cells)) {
    if let Some(c) = c {
        f(c)
    }
}

/// One segment's share of a query: `terms` are the plan's, the first `n_pos` of them score.
pub(crate) struct Seg<'a> {
    pub(crate) idx: &'a Index,
    pub(crate) del: &'a [u64], // rows to leave out, one bit each, or empty
    pub(crate) st: &'a Stats,  // statistics over every segment
    pub(crate) terms: &'a [Option<QTerm<'a>>],
    pub(crate) n_pos: usize,
    pub(crate) field: u16, // the text field the terms are of
    /// Terms of several fields (an OR of term leaves across fields, ranked as one OR): each plan
    /// term's field, and each field's scoring constants (None where the segment lacks the field).
    /// `st` and `field` are then unused.
    pub(crate) multi: Option<(&'a [u16], &'a [Option<FieldScan<'a>>])>,
    /// Column filters ANDed with the query (a fused `Leaf AND filters`): the rows of block b they
    /// hold TRUE. Rows outside are left out like excluded ones, after a block's bound passes.
    pub(crate) keep: Option<&'a dyn Fn(u32, u64) -> u64>, // block, candidate rows: those the column filters pass
    /// Asked before each window of blocks: true ends the scan early (an interrupt, or a host that
    /// has seen enough). The caller tells the two apart.
    pub(crate) stop: &'a dyn Fn() -> bool,
    /// The search's counters, if it counts (`Search::with_counters`).
    pub(crate) counters: Option<&'a Cells>,
    /// With `Search::with_rows`: this segment's part, and where each row that enters a top k is
    /// recorded.
    pub(crate) locs: Option<(u32, &'a Locs)>,
}

/// Where each row that entered a ranking stands, by id (`Search::with_rows`).
pub(crate) type Locs = std::cell::RefCell<std::collections::HashMap<u64, crate::RowAt>>;

impl Seg<'_> {
    /// `f` on the counters, in a scan compiled to count (`C`): one that doesn't has no branch.
    #[inline(always)]
    fn tally<const C: bool>(&self, f: impl FnOnce(&Cells)) {
        if C {
            tally(self.counters, f)
        }
    }

    /// Records where row `row` (id `id`), which entered a ranking, stands: with rows.
    #[inline(always)]
    fn locate(&self, id: u64, row: u32) {
        if let Some((part, l)) = self.locs {
            l.borrow_mut().insert(id, crate::RowAt { part, row });
        }
    }
}

/// A saturating u8 sum per row of a block: sixty-four lanes. Terms are added one at a time (the rows
/// holding the term, its weight), and `reaching` gives the rows whose sum is at least a value.
#[cfg(target_arch = "aarch64")]
struct Lanes([std::arch::aarch64::uint8x16_t; 4]);

#[cfg(target_arch = "aarch64")]
impl Lanes {
    const BIT: [u8; 16] = [1, 2, 4, 8, 16, 32, 64, 128, 1, 2, 4, 8, 16, 32, 64, 128];
    // which byte of the mask each lane's row is in
    const SPREAD: [[u8; 16]; 4] = [
        [0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 1, 1, 1, 1],
        [2, 2, 2, 2, 2, 2, 2, 2, 3, 3, 3, 3, 3, 3, 3, 3],
        [4, 4, 4, 4, 4, 4, 4, 4, 5, 5, 5, 5, 5, 5, 5, 5],
        [6, 6, 6, 6, 6, 6, 6, 6, 7, 7, 7, 7, 7, 7, 7, 7],
    ];

    #[inline]
    fn new() -> Self {
        // SAFETY: NEON is part of aarch64's baseline, here and below.
        Lanes([unsafe { std::arch::aarch64::vdupq_n_u8(0) }; 4])
    }

    #[inline]
    fn add(&mut self, rows: u64, weight: u8) {
        use std::arch::aarch64::*;
        // SAFETY: the loads read the 16-byte constants above.
        unsafe {
            let (bit, mv, qv) = (vld1q_u8(Self::BIT.as_ptr()), vreinterpretq_u8_u64(vdupq_n_u64(rows)), vdupq_n_u8(weight));
            for (c, acc) in self.0.iter_mut().enumerate() {
                // each lane gets its row's byte of the mask, then its own bit of that byte
                let has = vtstq_u8(vqtbl1q_u8(mv, vld1q_u8(Self::SPREAD[c].as_ptr())), bit);
                *acc = vqaddq_u8(*acc, vandq_u8(has, qv));
            }
        }
    }

    /// Whether any row's sum is at least `need`.
    #[inline]
    fn any_reaching(&self, need: u8) -> bool {
        use std::arch::aarch64::*;
        // SAFETY: as above.
        unsafe { vmaxvq_u8(vmaxq_u8(vmaxq_u8(self.0[0], self.0[1]), vmaxq_u8(self.0[2], self.0[3]))) >= need }
    }

    #[inline]
    fn reaching(&self, need: u8) -> u64 {
        use std::arch::aarch64::*;
        // SAFETY: as above.
        unsafe {
            let (bit, needv, mut out) = (vld1q_u8(Self::BIT.as_ptr()), vdupq_n_u8(need), 0u64);
            for (c, a) in self.0.iter().enumerate() {
                let ge = vandq_u8(vcgeq_u8(*a, needv), bit);
                let bits = vaddv_u8(vget_low_u8(ge)) as u64 | (vaddv_u8(vget_high_u8(ge)) as u64) << 8;
                out |= bits << (16 * c);
            }
            out
        }
    }
}

/// x86-64 with SSSE3 (in the configured x86-64-v2 baseline): the NEON layout, four 16-byte vectors
/// with one byte per row, row `16 * c + i` in byte `i` of vector `c`.
#[cfg(all(target_arch = "x86_64", target_feature = "ssse3"))]
struct Lanes([std::arch::x86_64::__m128i; 4]);

#[cfg(all(target_arch = "x86_64", target_feature = "ssse3"))]
impl Lanes {
    const BIT: [u8; 16] = [1, 2, 4, 8, 16, 32, 64, 128, 1, 2, 4, 8, 16, 32, 64, 128];
    // which byte of the mask each lane's row is in
    const SPREAD: [[u8; 16]; 4] = [
        [0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 1, 1, 1, 1],
        [2, 2, 2, 2, 2, 2, 2, 2, 3, 3, 3, 3, 3, 3, 3, 3],
        [4, 4, 4, 4, 4, 4, 4, 4, 5, 5, 5, 5, 5, 5, 5, 5],
        [6, 6, 6, 6, 6, 6, 6, 6, 7, 7, 7, 7, 7, 7, 7, 7],
    ];

    #[inline]
    fn new() -> Self {
        // SAFETY: SSE2 is part of x86-64's baseline and the build enables SSSE3 (the cfg), here
        // and below.
        Lanes([unsafe { std::arch::x86_64::_mm_setzero_si128() }; 4])
    }

    #[inline]
    fn add(&mut self, rows: u64, weight: u8) {
        use std::arch::x86_64::*;
        // SAFETY: the loads read the 16-byte constants above (unaligned loads).
        unsafe {
            let bit = _mm_loadu_si128(Self::BIT.as_ptr().cast());
            let (mv, qv) = (_mm_cvtsi64_si128(rows as i64), _mm_set1_epi8(weight as i8));
            for (c, acc) in self.0.iter_mut().enumerate() {
                // each lane gets its row's byte of the mask, then its own bit of that byte
                let byte = _mm_shuffle_epi8(mv, _mm_loadu_si128(Self::SPREAD[c].as_ptr().cast()));
                let has = _mm_cmpeq_epi8(_mm_and_si128(byte, bit), bit);
                *acc = _mm_adds_epu8(*acc, _mm_and_si128(has, qv));
            }
        }
    }

    /// Whether any row's sum is at least `need`.
    #[inline]
    fn any_reaching(&self, need: u8) -> bool {
        use std::arch::x86_64::*;
        let [a, b, c, d] = self.0;
        // SAFETY: as above. A lane is at least `need` where max(lane, need) is the lane.
        unsafe {
            let max = _mm_max_epu8(_mm_max_epu8(a, b), _mm_max_epu8(c, d));
            _mm_movemask_epi8(_mm_cmpeq_epi8(_mm_max_epu8(max, _mm_set1_epi8(need as i8)), max)) != 0
        }
    }

    #[inline]
    fn reaching(&self, need: u8) -> u64 {
        use std::arch::x86_64::*;
        // SAFETY: as above.
        unsafe {
            let (needv, mut out) = (_mm_set1_epi8(need as i8), 0u64);
            for (c, a) in self.0.iter().enumerate() {
                let ge = _mm_cmpeq_epi8(_mm_max_epu8(*a, needv), *a);
                out |= (_mm_movemask_epi8(ge) as u64) << (16 * c); // a bit per byte: 16 rows
            }
            out
        }
    }
}

#[cfg(not(any(target_arch = "aarch64", all(target_arch = "x86_64", target_feature = "ssse3"))))]
struct Lanes([u8; 64]);

#[cfg(not(any(target_arch = "aarch64", all(target_arch = "x86_64", target_feature = "ssse3"))))]
impl Lanes {
    #[inline]
    fn new() -> Self {
        Lanes([0; 64])
    }

    #[inline]
    fn add(&mut self, mut rows: u64, weight: u8) {
        while rows != 0 {
            let r = rows.trailing_zeros() as usize;
            self.0[r] = self.0[r].saturating_add(weight);
            rows &= rows - 1;
        }
    }

    #[inline]
    fn any_reaching(&self, need: u8) -> bool {
        self.0.iter().any(|&a| a >= need)
    }

    #[inline]
    fn reaching(&self, need: u8) -> u64 {
        (0..64).filter(|&r| self.0[r] >= need).fold(0, |o, r| o | 1 << r)
    }
}

/// `Lanes` as the target compiles it (NEON, SSE or the scalar fallback) against sixty-four plain
/// saturating u8 counters, checked after every add.
#[cfg(test)]
mod lanes_tests {
    use super::Lanes;

    struct Model([u8; 64]);

    impl Model {
        fn add(&mut self, rows: u64, weight: u8) {
            for (r, sum) in self.0.iter_mut().enumerate() {
                if rows >> r & 1 == 1 {
                    *sum = sum.saturating_add(weight);
                }
            }
        }

        fn reaching(&self, need: u8) -> u64 {
            (0..64).filter(|&r| self.0[r] >= need).fold(0, |o, r| o | 1 << r)
        }
    }

    fn rng(seed: u64) -> impl FnMut() -> u64 {
        let mut s = seed;
        move || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s
        }
    }

    /// Every `need` that can tell two answers apart: the ends, both sides of 128 and of 200 (what
    /// the scan asks for), a random one, and each side of a random row's sum.
    fn check(lanes: &Lanes, model: &Model, next: &mut impl FnMut() -> u64, at: &str) {
        let r = (next() % 64) as usize;
        let mut needs = vec![0, 1, 2, 127, 128, 129, 199, 200, 201, 254, 255, next() as u8, model.0[r]];
        needs.extend(model.0[r].checked_add(1));
        for need in needs {
            let want = model.reaching(need);
            assert_eq!(lanes.reaching(need), want, "{at}: reaching({need}), sums {:?}", model.0);
            assert_eq!(lanes.any_reaching(need), want != 0, "{at}: any_reaching({need}), sums {:?}", model.0);
        }
    }

    #[test]
    fn lanes_match_a_scalar_model() {
        let mut next = rng(0x2545_F491_4F6C_DD1D);
        for seq in 0..3000 {
            let (mut lanes, mut model) = (Lanes::new(), Model([0; 64]));
            check(&lanes, &model, &mut next, &format!("sequence {seq}, empty"));
            for step in 0..1 + next() % 48 {
                let rows = match next() % 10 {
                    0 => 0,
                    1 => !0,
                    2 => 1 << (next() % 64),
                    3 => 0xff << (8 * (next() % 8)),
                    4 => next() & next() & next(),
                    5 => next() | next(),
                    6 => [0x5555_5555_5555_5555, 0xaaaa_aaaa_aaaa_aaaa, 1 << 63, 1][(next() % 4) as usize],
                    _ => next(),
                };
                let weight = match next() % 8 {
                    0 => [0, 1, 2, 127, 128, 129, 254, 255][(next() % 8) as usize],
                    1..=3 => 1 + (next() % 8) as u8, // small: many distinct sums before they saturate
                    _ => next() as u8,
                };
                lanes.add(rows, weight);
                model.add(rows, weight);
                check(&lanes, &model, &mut next, &format!("sequence {seq}, step {step}: add({rows:#018x}, {weight})"));
            }
        }
    }

    #[test]
    fn each_row_has_its_own_lane() {
        // row r sums to r + 1 (and row 63 then saturates), so a lane read for the wrong row shows
        let mut lanes = Lanes::new();
        for r in 0..64 {
            lanes.add(1 << r, r as u8 + 1);
        }
        lanes.add(1 << 63, 250);
        for need in 0..=255u8 {
            let want = if need <= 1 { !0 } else { !0u64 << (need as u32 - 1).min(63) };
            assert_eq!(lanes.reaching(need), want, "reaching({need})");
            assert!(lanes.any_reaching(need), "any_reaching({need}): row 63 holds 255");
        }
    }
}

/// Adds `ceil(min(byte, cap) * mul / 256)` to `acc[b - from]` for blocks `from..to`, whose bound
/// bytes are in `bounds`; `mul` is at most 256.
#[cfg_attr(feature = "prof", inline(never))]
#[cfg_attr(not(feature = "prof"), inline(always))]
fn add_bounds(acc: &mut [u16], bounds: &[u64], from: u32, to: u32, mul: u16, cap: u8) {
    let byte = |b: u32| ((bounds[b as usize >> 3] >> (8 * (b & 7))) as u8).min(cap) as u32;
    let scalar = |acc: &mut [u16], lo: u32, hi: u32| {
        for b in lo..hi {
            let a = &mut acc[(b - from) as usize];
            *a = a.saturating_add(((byte(b) * mul as u32 + 255) >> 8) as u16);
        }
    };
    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::*;
        let (first, last) = (from.next_multiple_of(8).min(to), to & !7);
        if first >= last {
            return scalar(acc, from, to);
        }
        scalar(acc, from, first);
        // SAFETY: NEON is baseline on aarch64. Each step reads one whole word of `bounds` (bounds
        // checked) and 8 accumulators, whose range the slice below checks.
        unsafe {
            let (round, cap) = (vdupq_n_u16(255), vdup_n_u8(cap));
            for b in (first..last).step_by(8) {
                let w = vmulq_n_u16(vmovl_u8(vmin_u8(vcreate_u8(bounds[(b / 8) as usize]), cap)), mul); // at most 255 * 256
                let a = acc[(b - from) as usize..(b - from) as usize + 8].as_mut_ptr();
                vst1q_u16(a, vqaddq_u16(vld1q_u16(a), vshrq_n_u16(vaddq_u16(w, round), 8)));
            }
        }
        scalar(acc, last, to);
    }
    #[cfg(not(target_arch = "aarch64"))]
    scalar(acc, from, to);
}

/// The first index at or after `from` whose accumulator is at least `min` (which is at least 1).
#[inline]
fn next_reaching(acc: &[u16], from: usize, min: u16) -> Option<usize> {
    let mut i = from;
    #[cfg(target_arch = "aarch64")]
    // SAFETY: NEON is baseline on aarch64; each step reads 8 accumulators inside the slice.
    unsafe {
        use std::arch::aarch64::*;
        let minv = vdupq_n_u16(min);
        while i + 8 <= acc.len() {
            // one byte per accumulator: 255 where it reaches
            let hit = vget_lane_u64(vreinterpret_u64_u8(vmovn_u16(vcgeq_u16(vld1q_u16(acc[i..i + 8].as_ptr()), minv))), 0);
            if hit != 0 {
                return Some(i + hit.trailing_zeros() as usize / 8);
            }
            i += 8;
        }
    }
    acc[i.min(acc.len())..].iter().position(|&a| a >= min).map(|p| i + p)
}

/// Runs the query over one segment into `sink`. The segment must be able to match: a scoring term
/// present, and for `Shape::All` every term present.
pub(crate) fn run(seg: &Seg, shape: &Shape, sink: &mut Sink) {
    match seg.counters {
        Some(_) => run_in::<true>(seg, shape, sink),
        None => run_in::<false>(seg, shape, sink),
    }
}

/// `run`, compiled with its counters' tallies (`C`) or without, so a search that doesn't count
/// pays nothing for them.
fn run_in<const C: bool>(seg: &Seg, shape: &Shape, sink: &mut Sink) {
    let mut s = Scan::<C>::new(seg, shape);
    let present: Vec<usize> = s.scoring().map(|(j, _)| j).collect();
    match (shape, sink) {
        (Shape::All(phrases), sink) => s.all(&present, phrases, sink),
        (_, Sink::Top { top, prune }) => s.ranked(top, *prune),
        (_, sink) => s.matches(sink),
    }
}

/// Scratch for checking a phrase in a row.
#[derive(Default)]
struct Adjacency {
    pos: Vec<TermPos>, // per plan term
    slots: Vec<Vec<u32>>,           // a span's slots' positions in the row at hand
    span: crate::span::Scratch,     // the span evaluator's buffers
    order: Vec<(u32, usize, usize)>, // the phrase's words as (tf in the row, place in the phrase, posting)
    firsts: Vec<usize>,              // the index of each phrase word's first posting in the block
    starts: Vec<u32>,                // positions where the phrase can still start
}

/// A term's positions in the row last read, where they were read from, that row, and where its
/// tfs were last read (see `Postings::tf_near`).
#[derive(Clone, Default)]
struct TermPos {
    list: Vec<u32>,
    cursor: PosCursor,
    read: u64,
    near: (usize, usize),
}

/// A term's (block, rows there, first posting there, largest tf there).
type Listed = (u32, u64, usize, u32);

/// What a field's terms are scored and bounded with, in a scan.
struct Fp<'a> {
    st: &'a Stats,
    fd: Option<&'a FieldData>, // the field the terms are of (none: a segment without it)
    blen: &'a [u8],            // its block length classes
    norm: [f32; 256],          // by length class: k1 (1 - b + b len / avgdl) at the class's lower edge
    unit: f32,                 // score per bound-byte unit (before idf), nudged up, scaled by how much the average length grew
    cap: u8,                   // bytes above this bound more than k1 + 1, the most any tf scores
}

impl<'a> Fp<'a> {
    fn new(st: &'a Stats, fd: Option<&'a FieldData>) -> Fp<'a> {
        let norm = std::array::from_fn(|c| st.c0 + st.c1 * EDGES[c] as f32);
        // Bound bytes were computed under the segment's own average length. A larger one now raises
        // every tf_part by at most the ratio, so the bytes are scaled by it.
        let unit = (st.params.k1 + 1.0) / 255.0 * (st.avgdl / fd.map_or(st.avgdl, |f| f.stats.avgdl)).max(1.0) * (1.0 + 1e-6);
        // No term scores more than k1 + 1 times its idf, however far the scaling took its bytes.
        let cap = ((st.params.k1 + 1.0) * (1.0 + 1e-6) / unit).ceil().min(255.0) as u8;
        Fp { st, fd, blen: fd.map_or(&[][..], |f| &f.blen), norm, unit: unit as f32, cap }
    }
}

struct Scan<'a, 's, const C: bool> {
    seg: &'a Seg<'a>,
    one: Fp<'a>,     // the field's constants (with `Seg::multi`, unused)
    fp: Vec<Fp<'a>>, // with `Seg::multi`: each field's constants, else empty
    fof: Vec<u16>,   // with `Seg::multi`: each plan term's place in `fp`
    shape: &'s Shape,
    cur: Vec<Option<(u64, usize)>>,   // each plan term's rows in the block at hand, and its first posting there
    masks: Vec<u64>,                  // the same rows, for evaluating a tree
    later: Vec<(usize, u8)>,          // scratch: the terms of the block at hand and their weights
    // Ranked scans decode a term that keeps no bounds once per window, while summing bounds: its
    // (block, rows, first posting, largest tf) there, read back in block order when blocks are scored.
    lists: Vec<Option<Vec<Listed>>>,
    read: Vec<usize>, // how far into each list
    tf: Vec<u32>,     // each term's largest tf in the block at hand, when its list gave it
    positions: std::cell::RefCell<Adjacency>, // scratch for `adjacent`
    leaf_tri: std::cell::RefCell<Vec<Tri>>,   // the general path's leaves, in the block at hand
    filters: SegFilters<'s>,                  // the general path's (none elsewhere)
    counted: std::cell::Cell<u64>,             // rank_tree's rows counted as scored in the block at hand
}

impl<'a, 's, const C: bool> Scan<'a, 's, C> {
    #[cfg_attr(feature = "prof", inline(never))]
    fn new(seg: &'a Seg<'a>, shape: &'s Shape) -> Self {
        let n = seg.terms.len();
        let one = Fp::new(seg.st, seg.idx.fields.get(seg.field as usize));
        let (fp, fof) = match seg.multi {
            None => (Vec::new(), Vec::new()),
            Some((of, fields)) => {
                // a field the segment lacks has no terms here: its entry is never read
                let fp = fields.iter().map(|f| f.as_ref().map_or_else(|| Fp::new(seg.st, None), |f| Fp::new(f.st, Some(f.fd)))).collect();
                (fp, of.to_vec())
            }
        };
        let lists = (0..n).map(|_| None).collect();
        Scan { seg, one, fp, fof, shape, cur: vec![None; n], masks: vec![0; n], later: Vec::with_capacity(n), lists, read: vec![0; n], tf: vec![0; n], positions: Adjacency { pos: vec![Default::default(); n], ..Default::default() }.into(), leaf_tri: Default::default(), filters: Default::default(), counted: Default::default() }
    }

    /// Plan term `j`'s field's constants.
    #[inline]
    fn f(&self, j: usize) -> &Fp<'a> {
        match self.fp.is_empty() {
            true => &self.one,
            false => &self.fp[self.fof[j] as usize],
        }
    }

    /// What plan term `j` (`t`) can score where its bound byte (or stretch byte) is `byte`.
    #[inline]
    fn byte_bound(&self, j: usize, t: &QTerm, byte: u8) -> f32 {
        byte_bound_in(self.f(j), t, byte)
    }

    /// The scoring terms this segment has, with their place in the plan.
    fn scoring(&self) -> impl Iterator<Item = (usize, &'a QTerm<'a>)> + '_ {
        self.seg.terms[..self.seg.n_pos].iter().enumerate().filter_map(|(j, t)| t.as_ref().map(|t| (j, t)))
    }

    /// Of `rows` in block `b`, those neither deleted nor failing the column filters.
    #[inline]
    fn kept(&self, b: u32, rows: u64) -> u64 {
        let rows = rows & !self.seg.del.get(b as usize).copied().unwrap_or(0);
        match self.seg.keep {
            Some(keep) if rows != 0 => {
                let kept = keep(b, rows);
                self.seg.tally::<C>(|c| if kept == 0 { c.blocks_skipped_by_filter.fetch_add(1, Relaxed); });
                kept
            }
            _ => rows,
        }
    }

    /// Looks every plan term up in block `b`; returns the rows matching the query there, less the
    /// deleted ones (not yet the column filters).
    #[cfg_attr(feature = "prof", inline(never))]
    #[cfg_attr(not(feature = "prof"), inline)]
    fn locate(&mut self, b: u32) -> u64 {
        let mut any = 0;
        for (j, t) in self.seg.terms.iter().enumerate() {
            self.cur[j] = match (&self.lists[j], t) {
                (Some(list), _) => {
                    let at = &mut self.read[j];
                    while list.get(*at).is_some_and(|e| e.0 < b) {
                        *at += 1;
                    }
                    list.get(*at).filter(|e| e.0 == b).map(|e| {
                        self.tf[j] = e.3;
                        (e.1, e.2)
                    })
                }
                (None, Some(t)) if t.p.bound(b) == Some(0) => None,
                (None, Some(t)) => t.p.block(b),
                (None, None) => None,
            };
            self.masks[j] = self.cur[j].map_or(0, |c| c.0);
            if j < self.seg.n_pos {
                any |= self.masks[j];
            }
        }
        let matched = match self.shape {
            Shape::Tree(node) => node.eval(&self.masks, &|p, rows| self.positional(b, rows, self.seg.field, p)),
            _ => any,
        };
        matched & !self.seg.del.get(b as usize).copied().unwrap_or(0) // the column filters come after the bounds
    }

    /// The rows among `rows` of block `b` (whose terms `cur` holds) where positional node `p`, of
    /// text field `field`, holds: a phrase, a span, or `*`.
    pub(crate) fn positional(&self, b: u32, rows: u64, field: u16, p: &PosNode) -> u64 {
        let rows = rows & valid_rows(self.seg.idx, b);
        match p {
            PosNode::Phrase(terms) => self.adjacent(b, rows, terms),
            PosNode::AnyTerm => each_row(rows).filter(|&r| self.field_len(field, b, r) > 0).fold(0, |m, r| m | 1 << r),
            PosNode::Span { prog, slots, .. } => self.spans(b, rows, field, prog, slots),
        }
    }

    /// The rows among `rows` of block `b` where span `prog` (whose slot `k` stands for the plan
    /// terms `slots[k]`) has an interval in text field `field`. Each row's slot positions are the
    /// union of its terms' positions there, read as `adjacent` reads them.
    fn spans(&self, b: u32, rows: u64, field: u16, prog: &crate::span::Prog, slots: &[Vec<usize>]) -> u64 {
        let (mut out, mut scratch) = (0, self.positions.borrow_mut());
        let mut lists = std::mem::take(&mut scratch.slots);
        lists.resize_with(slots.len(), Vec::new);
        let mut span = std::mem::take(&mut scratch.span);
        // each term's first posting in the block, for the terms present in it
        let first = |j: usize| -> Option<(u64, usize)> {
            let (m, first) = self.cur[j]?;
            let t = self.seg.terms[j].as_ref()?;
            Some((m, if first == UNKNOWN { t.p.first(b) } else { first }))
        };
        let firsts: Vec<Vec<(usize, u64, usize)>> = slots.iter().map(|ts| ts.iter().filter_map(|&j| first(j).map(|(m, f)| (j, m, f))).collect()).collect();
        for r in each_row(rows) {
            let stamp = (b << SHIFT | r) as u64 + 1;
            for (k, ts) in firsts.iter().enumerate() {
                let list = &mut lists[k];
                list.clear();
                for &(j, m, f) in ts.iter().filter(|(_, m, _)| m >> r & 1 == 1) {
                    let t = self.seg.terms[j].as_ref().expect("present in the block");
                    let i = f + (m & ((1u64 << r) - 1)).count_ones() as usize;
                    let TermPos { list: at, cursor, read, near } = &mut scratch.pos[j];
                    if *read != stamp {
                        let tf = t.p.tf_near(i, near);
                        t.p.positions(i, tf, cursor, at);
                        *read = stamp;
                    }
                    list.extend_from_slice(at);
                }
                if ts.len() > 1 {
                    list.sort_unstable();
                }
                list.dedup(); // a term twice at one position (stacked tokens) is one interval
            }
            let (len, extent) = (self.field_len(field, b, r), self.field_extent(field, b, r));
            if prog.eval(&mut span, &|k| lists[k].as_slice(), len, extent) {
                out |= 1 << r;
            }
        }
        (scratch.slots, scratch.span) = (lists, span);
        out
    }

    /// Row `r` of block `b`'s length in text field `field` (its terms emitted; 0 where NULL or
    /// where the segment lacks the field).
    pub(crate) fn field_len(&self, field: u16, b: u32, r: u32) -> u32 {
        self.seg.idx.fields.get(field as usize).map_or(0, |f| f.dl((b << SHIFT | r) as usize))
    }

    /// Row `r` of block `b`'s position extent in text field `field`: past its last position, which
    /// with preserved gaps can pass its length (else its length).
    pub(crate) fn field_extent(&self, field: u16, b: u32, r: u32) -> u32 {
        let row = (b << SHIFT | r) as usize;
        self.seg.idx.fields.get(field as usize).map_or(0, |f| f.extent(row).unwrap_or(f.dl(row)))
    }

    /// The rows among `rows` of block `b` (whose terms `cur` holds) where the terms of `phrase`
    /// follow one another. In each row the words are taken rarest first: the first gives the places
    /// the phrase could start, each further one strikes out those where it is missing, and a row is
    /// dropped as soon as none is left, usually before its frequent words' positions are read.
    fn adjacent(&self, b: u32, mut rows: u64, phrase: &[usize]) -> u64 {
        let (mut out, mut scratch) = (0, self.positions.borrow_mut());
        let Adjacency { pos, order, firsts, starts, .. } = &mut *scratch;
        let term = |j: usize| self.seg.terms[j].as_ref().expect("a phrase's terms are all in a matching row");
        firsts.clear();
        firsts.extend(phrase.iter().map(|&j| match self.cur[j].expect("and in its block") {
            (_, UNKNOWN) => term(j).p.first(b),
            (_, first) => first,
        }));
        while rows != 0 {
            let r = rows.trailing_zeros();
            rows &= rows - 1;
            // each word's place in the phrase, with its posting and tf in this row
            order.clear();
            for (k, &j) in phrase.iter().enumerate() {
                let i = firsts[k] + (self.cur[j].expect("checked above").0 & ((1u64 << r) - 1)).count_ones() as usize;
                order.push((term(j).p.tf_near(i, &mut pos[j].near), k, i));
            }
            match order.len() {
                2 if order[0] > order[1] => order.swap(0, 1),
                2 => {}
                _ => order.sort_unstable(),
            }
            let stamp = (b << SHIFT | r) as u64 + 1; // marks positions read for this row
            for (n, &(tf, k, i)) in order.iter().enumerate() {
                let TermPos { list, cursor, read, .. } = &mut pos[phrase[k]];
                if *read != stamp {
                    let t = self.seg.terms[phrase[k]].as_ref().expect("checked above");
                    t.p.positions(i, tf, cursor, list);
                    *read = stamp;
                }
                match n {
                    0 => {
                        starts.clear();
                        starts.extend(list.iter().filter(|&&p| p >= k as u32).map(|&p| p - k as u32));
                    }
                    _ => starts.retain(|&s| list.binary_search(&(s + k as u32)).is_ok()),
                }
                if starts.is_empty() {
                    break;
                }
            }
            if !starts.is_empty() {
                out |= 1 << r;
            }
        }
        out
    }

    /// Exact score of `row` (in block `b`, whose terms `cur` holds): its scoring terms in plan order,
    /// each in f32, summed in f64 and rounded once.
    #[cfg_attr(feature = "prof", inline(never))]
    #[cfg_attr(not(feature = "prof"), inline)]
    fn score(&self, b: u32, r: u32) -> f32 {
        let row = (b << SHIFT | r) as usize;
        let norm_of = |f: &Fp| f.st.c0 + f.st.c1 * f.fd.map_or(0, |f| f.dl(row)) as f32;
        let tf_of = |j: usize, t: &QTerm| {
            let (m, first) = self.cur[j]?;
            (m >> r & 1 == 1).then(|| {
                let first = if first == UNKNOWN { t.p.first(b) } else { first };
                t.p.tf(first + (m & ((1u64 << r) - 1)).count_ones() as usize) as f32
            })
        };
        let mut score = 0f64;
        if self.fp.is_empty() {
            let (st, norm) = (self.one.st, norm_of(&self.one));
            for (j, t) in self.scoring() {
                if let Some(tf) = tf_of(j, t) {
                    score += (t.idf * tf * st.k1p1 / (tf + norm)) as f64;
                }
            }
        } else {
            for (j, t) in self.scoring() {
                if let Some(tf) = tf_of(j, t) {
                    let f = self.f(j);
                    score += (t.idf * tf * f.st.k1p1 / (tf + norm_of(f))) as f64;
                }
            }
        }
        score as f32
    }

    /// Scores `rows` of block `b` into `top`. (Always inlined: its row loop is the hot path of a
    /// ranked scan, and the counters' and locations' branches made the compiler call it.)
    #[cfg_attr(feature = "prof", inline(never))]
    #[cfg_attr(not(feature = "prof"), inline(always))]
    fn push_rows(&self, b: u32, mut rows: u64, top: &mut TopK) {
        self.seg.tally::<C>(|c| c.scored(rows));
        if self.seg.locs.is_some() {
            return self.push_located(b, rows, top);
        }
        while rows != 0 {
            let r = rows.trailing_zeros();
            rows &= rows - 1;
            top.push(self.seg.idx.id((b << SHIFT | r) as usize), self.score(b, r));
        }
    }

    /// `push_rows`, recording where each row that enters the top k stands.
    #[inline(never)]
    fn push_located(&self, b: u32, mut rows: u64, top: &mut TopK) {
        while rows != 0 {
            let row = b << SHIFT | rows.trailing_zeros();
            rows &= rows - 1;
            let (id, score) = (self.seg.idx.id(row as usize), self.score(b, row & 63));
            if top.takes(id, score) {
                self.seg.locate(id, row);
                top.push(id, score);
            }
        }
    }

    /// The most plan term `j` can score in block `b`, where `cur` holds it: from its bound byte if
    /// it keeps them, else from its largest tf there and the block's shortest row.
    #[inline]
    fn bound(&self, j: usize, t: &QTerm, b: u32) -> f32 {
        self.bound_in(self.f(j), j, t, b)
    }

    /// `bound` with term `j`'s field's constants `f` at hand (the AND shapes' one field).
    #[inline]
    fn bound_in(&self, f: &Fp, j: usize, t: &QTerm, b: u32) -> f32 {
        if let Some(byte) = t.p.bound(b) {
            return byte_bound_in(f, t, byte);
        }
        let (m, first) = self.cur[j].expect("only asked for terms in the block");
        let tf = if self.lists[j].is_some() { self.tf[j] } else { t.p.block_tf(b, m, first) } as f32;
        t.idf * f.st.k1p1 * tf / (tf + f.norm[f.blen[b as usize] as usize])
    }

    /// Ranked OR or tree.
    fn ranked(&mut self, top: &mut TopK, prune: bool) {
        #[cfg(feature = "prof")]
        let mut clock = std::time::Instant::now();
        #[cfg(feature = "prof")]
        let mut lap = |i: usize| {
            work(i, clock.elapsed().as_nanos() as u64);
            clock = std::time::Instant::now();
        };
        let idx = self.seg.idx;
        // what a term scores per bound-byte unit, at least: its idf times its field's unit (or a
        // 255th of k1 + 1)
        let per = |j: usize, t: &QTerm| t.idf * self.f(j).unit.max(self.f(j).st.k1p1 / 255.0);
        let mut ts: Vec<(usize, &QTerm)> = self.scoring().collect();
        ts.sort_by(|a, b| per(b.0, b.1).total_cmp(&per(a.0, a.1))); // heaviest first: see `ranked_or_block`
        // Accumulators count units of a 255th of the largest bound any term can have here.
        let unit = ts.iter().map(|&(j, t)| per(j, t)).fold(f32::MIN_POSITIVE, f32::max);
        // A bound byte times per / unit is its units; as a multiplier of 256ths, rounded up.
        let muls: Vec<u16> = ts.iter().map(|&(j, t)| ((per(j, t) / unit * 256.0 * (1.0 + 1e-6)).ceil() as u16).min(256)).collect();
        // The fewest units a block needs: the threshold rounded down, or 1 while the heap is filling.
        let need = |top: &TopK| match prune && top.heap.len() == top.k {
            true => (top.threshold() / (1.0 + 1e-5) / unit).floor().clamp(1.0, 65535.0) as u16,
            false => 1,
        };
        let mut acc = [0u16; WINDOW as usize];
        let blocks = idx.blocks();
        #[cfg(feature = "prof")]
        lap(0);
        for b0 in (0..blocks).step_by(WINDOW as usize) {
            if (self.seg.stop)() {
                return;
            }
            let b1 = (b0 + WINDOW).min(blocks);
            let acc = &mut acc[..(b1 - b0) as usize];
            acc.fill(0);
            for ((j, t), &mul) in ts.iter().zip(&muls) {
                let f = if self.fp.is_empty() { &self.one } else { &self.fp[self.fof[*j] as usize] }; // `f`, field by field (lists is borrowed below)
                match t.p.bounds {
                    Some(bounds) => add_bounds(acc, bounds, b0, b1, mul, f.cap),
                    None => {
                        let list = self.lists[*j].get_or_insert_default();
                        list.clear();
                        let (scale, norm, blen) = (t.idf * f.st.k1p1 / unit * (1.0 + 1e-6), &f.norm, f.blen);
                        // units for tf = 1, which most postings have, by length class
                        let ones: [u16; 256] = std::array::from_fn(|c| (scale / (1.0 + norm[c])).ceil() as u16);
                        t.p.for_each_bounded(b0..b1, |b, m, first, tf| {
                            list.push((b, m, first, tf));
                            let c = blen[b as usize] as usize;
                            let units = if tf == 1 { ones[c] } else { (scale * tf as f32 / (tf as f32 + norm[c])).ceil() as u16 };
                            let a = &mut acc[(b - b0) as usize];
                            *a = a.saturating_add(units);
                        });
                    }
                }
            }
            self.read.fill(0);
            #[cfg(feature = "prof")]
            lap(1);
            // counted: the window's blocks holding a scoring term that no visit reached were skipped
            // by their summed bound
            let (held, mut visited) = (if C { acc.iter().filter(|&&a| a != 0).count() } else { 0 }, 0usize);
            // While the heap is filling, score the window's best blocks first: the threshold they set
            // spares most of the rest.
            if prune && top.heap.len() < top.k {
                let min = need(top);
                let mut best: Vec<u32> = (b0..b1).filter(|&b| acc[(b - b0) as usize] >= min).collect();
                if best.len() > SEED {
                    best.select_nth_unstable_by_key(SEED, |&b| std::cmp::Reverse(acc[(b - b0) as usize]));
                    best.truncate(SEED);
                }
                best.sort_unstable();
                visited += best.len();
                for b in best {
                    self.ranked_block(b, top, prune, &ts);
                    acc[(b - b0) as usize] = 0;
                }
                self.read.fill(0);
            }
            let (mut theta, mut min, mut at) = (top.threshold(), need(top), 0);
            while let Some(i) = next_reaching(acc, at, min) {
                self.ranked_block(b0 + i as u32, top, prune, &ts);
                visited += 1;
                if top.threshold() != theta {
                    (theta, min) = (top.threshold(), need(top));
                }
                at = i + 1;
            }
            self.seg.tally::<C>(|c| c.bound((held - visited) as u64));
            #[cfg(feature = "prof")]
            lap(2);
        }
    }

    /// Scores block `b`: only the rows whose own bound (the bounds of the terms they hold, summed)
    /// reaches the threshold, once the heap is full.
    #[cfg_attr(feature = "prof", inline(never))]
    #[cfg_attr(not(feature = "prof"), inline)]
    fn ranked_block(&mut self, b: u32, top: &mut TopK, prune: bool, ts: &[(usize, &QTerm)]) {
        #[cfg(feature = "prof")]
        work(3, 1);
        let filter = prune && top.heap.len() == top.k;
        if filter && matches!(self.shape, Shape::Any) {
            return self.ranked_or_block(b, top, ts);
        }
        let mut rows = self.locate(b);
        if rows == 0 {
            return;
        }
        if filter {
            // Bounds in 200ths of the threshold, rounded up, so a row needs 200 of them.
            let per_unit = 200.0 * (1.0 + 2e-5) / top.threshold().max(f32::MIN_POSITIVE);
            let mut lanes = Lanes::new();
            for &(j, t) in ts {
                if let Some((m, _)) = self.cur[j] {
                    lanes.add(m, (self.bound(j, t, b) * per_unit).ceil().clamp(1.0, 255.0) as u8);
                }
            }
            rows &= lanes.reaching(200);
            self.seg.tally::<C>(|c| if rows == 0 { c.bound(1) });
        }
        let rows = self.kept(b, rows);
        #[cfg(feature = "prof")]
        work(4, rows.count_ones() as u64);
        self.push_rows(b, rows, top);
    }

    /// `ranked_block` for a plain OR with the heap full. `ts` is in descending order of idf. Each
    /// term's bound in the block is known before its rows are (a bound byte, or its window list), so
    /// terms are added heaviest first and the block is dropped as soon as no row can qualify even if
    /// it held every term not yet added: usually after two or three of them.
    #[inline]
    fn ranked_or_block(&mut self, b: u32, top: &mut TopK, ts: &[(usize, &QTerm)]) {
        // Bounds in 200ths of the threshold, rounded up, so a row needs 200 of them.
        let per_unit = 200.0 * (1.0 + 2e-5) / top.threshold().max(f32::MIN_POSITIVE);
        let units = |bound: f32| (bound * per_unit).ceil().clamp(1.0, 255.0) as u8;
        self.later.clear();
        let mut rest = 0u32; // units of the terms not yet added
        for &(j, t) in ts {
            self.cur[j] = None;
            let u = if let Some(list) = &self.lists[j] {
                let at = &mut self.read[j];
                while list.get(*at).is_some_and(|e| e.0 < b) {
                    *at += 1;
                }
                let Some(e) = list.get(*at).filter(|e| e.0 == b) else { continue };
                (self.cur[j], self.tf[j]) = (Some((e.1, e.2)), e.3);
                units(self.bound(j, t, b))
            } else {
                match t.p.bound(b) {
                    Some(byte) if byte != 0 => units(self.byte_bound(j, t, byte)),
                    _ => continue,
                }
            };
            rest += u as u32;
            self.later.push((j, u));
        }
        let mut lanes = Lanes::new();
        for i in 0..self.later.len() {
            let (j, u) = self.later[i];
            if self.cur[j].is_none() {
                let t = self.seg.terms[j].as_ref().expect("a scoring term of this segment");
                self.cur[j] = t.p.block(b);
            }
            lanes.add(self.cur[j].expect("its bound byte says the term is here").0, u);
            rest -= u as u32;
            if rest < 200 && !lanes.any_reaching((200 - rest) as u8) {
                self.seg.tally::<C>(|c| c.bound(1));
                return;
            }
        }
        let (reach, del) = (lanes.reaching(200), self.seg.del.get(b as usize).copied().unwrap_or(0));
        let mut rows = reach & !del;
        if rows.count_ones() > 4 {
            rows = self.enough_tf(b, rows, top.threshold());
        }
        // (a block whose rows are all excluded is no match, not a skip)
        self.seg.tally::<C>(|c| if rows == 0 && (reach == 0 || reach & !del != 0) { c.bound(1) });
        let rows = self.kept(b, rows); // the column filters last: they read a value per row
        #[cfg(feature = "prof")]
        work(4, rows.count_ones() as u64);
        self.push_rows(b, rows, top);
    }

    /// Narrows `rows` of block `b` (whose terms are in `later` and `cur`) by term frequency, for
    /// blocks where frequent terms leave the row filter many rows. If the other terms' bounds here
    /// fall short of `theta` by x, a row needs this term to score x, so it needs a tf of at least
    /// some value (found from the block's shortest row, with no division per row): rows with less
    /// are dropped with a compare.
    fn enough_tf(&self, b: u32, mut rows: u64, theta: f32) -> u64 {
        let term = |j: usize| self.seg.terms[j].as_ref().expect("a scoring term of this segment");
        let total: f64 = self.later.iter().map(|&(j, _)| self.bound(j, term(j), b) as f64).sum();
        for &(j, _) in &self.later {
            let t = term(j);
            let f = self.f(j);
            let (st, norm) = (f.st, f.norm[f.blen[b as usize] as usize]);
            // what the term must score, as a share of the most any tf could: tf / (tf + norm) >= share
            let others = total - self.bound(j, t, b) as f64;
            let share = ((theta as f64 / (1.0 + 1e-5) - others * (1.0 + 1e-5)) / (t.idf * st.k1p1) as f64) as f32;
            let least = (share * norm / (1.0 - share) * (1.0 - 1e-4)).ceil();
            if share <= 0.0 || share >= 1.0 || least < 2.0 {
                continue; // no row is ruled out (a share of 1 or more is left to exact scoring)
            }
            let (m, first) = self.cur[j].expect("a term of this block");
            let first = if first == UNKNOWN { t.p.first(b) } else { first };
            let mut left = rows & m;
            rows &= m; // a row without the term can't make up for it
            while left != 0 {
                let r = left.trailing_zeros();
                left &= left - 1;
                if (t.p.tf(first + (m & ((1u64 << r) - 1)).count_ones() as usize) as f32) < least {
                    rows &= !(1 << r);
                }
            }
        }
        rows
    }

    /// Count or visit every match of an OR or tree.
    fn matches(&mut self, sink: &mut Sink) {
        let idx = self.seg.idx;
        let ts: Vec<&QTerm> = self.scoring().map(|(_, t)| t).collect();
        let mut any = [0u64; WINDOW as usize];
        let blocks = idx.blocks();
        let tree = matches!(self.shape, Shape::Tree(_)); // asked once, not per block
        for b0 in (0..blocks).step_by(WINDOW as usize) {
            if (self.seg.stop)() {
                return;
            }
            let b1 = (b0 + WINDOW).min(blocks);
            let any = &mut any[..(b1 - b0) as usize];
            any.fill(0);
            for t in &ts {
                t.p.or_into(b0, any);
            }
            // A plain OR's count is a popcount of the window, less the rows left out.
            // with column filters: each block's rows, filtered, then counted
            if let (Sink::Count(n), Shape::Any, Some(keep)) = (&mut *sink, self.shape, self.seg.keep) {
                for (b, &rows) in (b0..).zip(any.iter()).filter(|(_, r)| **r != 0) {
                    let rows = rows & !self.seg.del.get(b as usize).copied().unwrap_or(0);
                    if rows != 0 {
                        let kept = keep(b, rows);
                        self.seg.tally::<C>(|c| if kept == 0 { c.blocks_skipped_by_filter.fetch_add(1, Relaxed); } else { c.scored(kept) });
                        **n += kept.count_ones() as u64;
                    }
                }
                continue;
            }
            if let (Sink::Count(n), Shape::Any, None) = (&mut *sink, self.shape, self.seg.keep) {
                let del = self.seg.del.get(b0 as usize..b1 as usize);
                self.seg.tally::<C>(|c| any.iter().enumerate().for_each(|(i, a)| c.scored(a & !del.map_or(0, |d| d[i]))));
                **n += match del {
                    Some(del) => any.iter().zip(del).map(|(a, d)| (a & !d).count_ones() as u64).sum::<u64>(),
                    None => any.iter().map(|a| a.count_ones() as u64).sum::<u64>(),
                };
                continue;
            }
            for b in b0..b1 {
                let mut rows = any[(b - b0) as usize];
                if rows == 0 {
                    continue;
                }
                rows = match tree {
                    true => {
                        let m = self.locate(b);
                        self.kept(b, m)
                    } // every match holds a scoring term, so it is in such a block
                    false => self.kept(b, rows),
                };
                emit::<C>(self.seg, b, rows, sink);
            }
        }
    }

    /// Rows holding every term of `need` (the plan's scoring terms), those of each of `phrases`
    /// adjacent.
    ///
    /// The rarest term's blocks are walked and the others looked up there, after their bound bytes
    /// (where they keep them) say they are present and, ranked, that the block can reach the
    /// threshold. Unranked, if the rarest term is in many blocks, each window's row masks are ANDed
    /// whole instead, which costs about a nanosecond a block per term where a lookup costs ten.
    fn all(&mut self, need: &[usize], phrases: &[Vec<usize>], sink: &mut Sink) {
        debug_assert!(self.fp.is_empty(), "AND shapes are one field's: their bounds read `one`");
        let (idx, seg) = (self.seg.idx, self.seg);
        let term = |j: usize| seg.terms[j].as_ref().expect("a term of this segment");
        self.lists.iter_mut().for_each(|l| *l = None); // bounds come from the postings here, not from window lists
        let mut need = need.to_vec();
        need.sort_by_key(|&j| term(j).p.df); // rarest first
        let driver = need[0];
        let blocks = idx.blocks();

        // Ranked, the bounds spare most lookups whatever the driver; unranked, a common driver's
        // blocks are cheaper to AND a window at a time.
        if matches!(sink, Sink::Top { prune: true, .. }) || (term(driver).p.df as u64) * 8 < blocks as u64 {
            let lead = term(driver).p;
            for stretch in lead.stretches(blocks) {
                if (self.seg.stop)() {
                    return;
                }
                // Ranked: can a row of the stretch qualify, every term scoring its most there?
                let most = |theta: f32| need.iter().map(|&j| byte_bound_in(&self.one, term(j), term(j).p.bound_over(stretch.clone())) as f64).sum::<f64>() * (1.0 + 1e-5) < theta as f64;
                if theta(sink).is_some_and(most) {
                    self.seg.tally::<C>(|c| {
                        let mut n = 0;
                        lead.for_each_block(stretch.clone(), |_, _, _| n += 1);
                        c.bound(n)
                    });
                    continue;
                }
                lead.for_each_block(stretch, |b, m, first| self.lead_block(b, m, first, &need, phrases, sink));
            }
            return;
        }

        let (mut rows, mut other) = ([0u64; WINDOW as usize], [0u64; WINDOW as usize]);
        for b0 in (0..blocks).step_by(WINDOW as usize) {
            if (self.seg.stop)() {
                return;
            }
            let n = ((b0 + WINDOW).min(blocks) - b0) as usize;
            let (rows, other) = (&mut rows[..n], &mut other[..n]);
            rows.fill(0);
            term(driver).p.or_into(b0, rows);
            for &j in &need[1..] {
                if rows.iter().all(|&r| r == 0) {
                    break;
                }
                other.fill(0);
                term(j).p.or_into(b0, other);
                rows.iter_mut().zip(other.iter()).for_each(|(r, o)| *r &= o);
            }
            if let Some(del) = seg.del.get(b0 as usize..b0 as usize + n) {
                rows.iter_mut().zip(del).for_each(|(r, d)| *r &= !d);
            }
            if let Some(keep) = seg.keep {
                (b0..).zip(rows.iter_mut()).filter(|(_, r)| **r != 0).for_each(|(b, r)| {
                    *r = keep(b, *r);
                    seg.tally::<C>(|c| if *r == 0 { c.blocks_skipped_by_filter.fetch_add(1, Relaxed); });
                });
            }
            if let (Sink::Count(count), true) = (&mut *sink, phrases.is_empty()) {
                seg.tally::<C>(|c| rows.iter().for_each(|&r| c.scored(r)));
                **count += rows.iter().map(|r| r.count_ones() as u64).sum::<u64>();
                continue;
            }
            for (b, &rows) in (b0..).zip(rows.iter()).filter(|(_, &rows)| rows != 0) {
                need.iter().for_each(|&j| self.cur[j] = term(j).p.block(b));
                self.all_block(b, rows, &need, phrases, sink);
            }
        }
    }

    /// `all` for block `b` of the driver (`need[0]`), which has rows `m` there from posting `first`.
    /// Before any lookup: is every term with bound bytes here, and can a row qualify if each other
    /// term scored its most (in this block where its bytes say, else in its stretch)?
    #[inline]
    fn lead_block(&mut self, b: u32, m: u64, first: usize, need: &[usize], phrases: &[Vec<usize>], sink: &mut Sink) {
        let seg = self.seg;
        let term = |j: usize| seg.terms[j].as_ref().expect("a term of this segment");
        let (driver, mut rows) = (need[0], self.kept(b, m));
        self.cur[driver] = Some((m, first));
        let mut others = 0f64;
        for &j in &need[1..] {
            let t = term(j);
            let byte = match t.p.bound(b) {
                Some(0) => return,
                Some(byte) => byte,
                None => t.p.bound_over(b..b + 1),
            };
            others += byte_bound_in(&self.one, t, byte) as f64;
        }
        if theta(sink).is_some_and(|theta| (self.bound_in(&self.one, driver, term(driver), b) as f64 + others) * (1.0 + 1e-5) < theta as f64) {
            self.seg.tally::<C>(|c| if rows != 0 { c.bound(1) });
            return;
        }
        for &j in &need[1..] {
            if rows == 0 {
                return;
            }
            self.cur[j] = term(j).p.block(b);
            rows &= self.cur[j].map_or(0, |c| c.0);
        }
        if rows != 0 {
            self.all_block(b, rows, need, phrases, sink);
        }
    }

    /// `all` for one block: `rows` hold every needed term, and `cur` has those terms there.
    #[inline]
    fn all_block(&mut self, b: u32, mut rows: u64, need: &[usize], phrases: &[Vec<usize>], sink: &mut Sink) {
        let (idx, seg) = (self.seg.idx, self.seg);
        let term = |j: usize| seg.terms[j].as_ref().expect("a term of this segment");
        let theta = theta(sink);
        let Sink::Top { top, .. } = &mut *sink else {
            // a host's visit (its count through a visibility): straight to it, a block at a time
            // (`emit`, called here, cost that count 1.3%, A10; inlined, the ranked arm, A3)
            if let (Sink::Blocks(f), true) = (&mut *sink, phrases.is_empty()) {
                seg.tally::<C>(|c| c.scored(rows));
                return f(idx, b, rows);
            }
            let rows = phrases.iter().fold(rows, |rows, p| self.adjacent(b, rows, p));
            return emit::<C>(seg, b, rows, sink);
        };
        // Every match holds every term, so the block's bound is each term's, summed.
        if theta.is_some_and(|theta| need.iter().map(|&j| self.bound_in(&self.one, j, term(j), b) as f64).sum::<f64>() * (1.0 + 1e-5) < theta as f64) {
            seg.tally::<C>(|c| c.bound(1));
            return;
        }
        // Common words saturate their bounds in every block, so drop the rows whose tfs can't make
        // up what the others leave short of the threshold before scoring any.
        if let (Some(theta), true) = (theta, rows.count_ones() > 4) {
            self.later.clear();
            self.later.extend(need.iter().map(|&j| (j, 0)));
            rows = self.enough_tf(b, rows, theta);
            seg.tally::<C>(|c| if rows == 0 { c.bound(1) });
        }
        if phrases.is_empty() {
            return self.push_rows(b, rows, top);
        }
        // Score first: positions are read only for rows that would enter the top k.
        seg.tally::<C>(|c| c.scored(rows));
        while rows != 0 {
            let r = rows.trailing_zeros();
            rows &= rows - 1;
            let (id, score) = (idx.id((b << SHIFT | r) as usize), self.score(b, r));
            if top.takes(id, score) && phrases.iter().all(|p| self.adjacent(b, 1 << r, p) != 0) {
                seg.locate(id, b << SHIFT | r);
                top.push(id, score);
            }
        }
    }
}

/// The score a row must reach to matter to `sink`, if it prunes and has one yet.
#[inline]
fn theta(sink: &Sink) -> Option<f32> {
    match sink {
        Sink::Top { top, prune: true } if top.heap.len() == top.k => Some(top.threshold()),
        _ => None,
    }
}

/// Counts or visits `rows` of block `b`.
#[cfg_attr(feature = "prof", inline(never))]
#[cfg_attr(not(feature = "prof"), inline)]
fn emit<const C: bool>(seg: &Seg, b: u32, mut rows: u64, sink: &mut Sink) {
    let idx = seg.idx;
    seg.tally::<C>(|c| c.scored(rows));
    match sink {
        Sink::Count(n) => **n += rows.count_ones() as u64,
        Sink::Each(f) => {
            while rows != 0 {
                f(idx.id((b << SHIFT | rows.trailing_zeros()) as usize));
                rows &= rows - 1;
            }
        }
        Sink::Blocks(f) => f(idx, b, rows),
        Sink::Top { .. } => unreachable!("ranked sinks score rows instead"),
    }
}

impl Node {
    /// Rows of one block matching this node, from each term's row mask in that block; `adjacent`
    /// narrows the rows holding all of a phrase's terms to those where they follow one another.
    pub(crate) fn eval(&self, masks: &[u64], positional: &dyn Fn(&PosNode, u64) -> u64) -> u64 {
        let adjacent = positional;
        match self {
            Node::Term(i) => masks[*i],
            Node::Pos(p) => match p.presence(masks) {
                0 => 0, // no row holds what it needs
                rows => positional(p, rows),
            },
            Node::And(kids) if kids.is_empty() => 0,
            Node::And(kids) => kids.iter().fold(u64::MAX, |m, k| match k {
                Node::Not(k) => m & !k.eval(masks, adjacent),
                k => m & k.eval(masks, adjacent),
            }),
            Node::Or(kids) => kids.iter().fold(0, |m, k| m | k.eval(masks, adjacent)),
            Node::Not(_) => 0, // only valid under And, handled there (Query::check)
            Node::All => !0,
            Node::AtLeast { min, kids } => at_least_rows(kids, *min, masks, adjacent),
        }
    }

    /// Whether a block can hold a matching row, from which plan terms occur in it: a term its
    /// presence; a phrase all its terms; a span its presence formula's; `*`, `All` and a NOT
    /// always may; AND all; OR any; AT LEAST `msm::block_may_match` over its kids (a kid needing
    /// no term may match anywhere).
    pub(crate) fn may_match(&self, present: &dyn Fn(usize) -> bool) -> bool {
        match self {
            Node::Term(j) => present(*j),
            Node::Pos(PosNode::Phrase(ts)) => ts.iter().all(|&j| present(j)),
            Node::Pos(PosNode::Span { presence, .. }) => presence.may_match(present),
            Node::Pos(PosNode::AnyTerm) | Node::Not(_) | Node::All => true,
            Node::And(ks) => ks.iter().all(|k| k.may_match(present)),
            Node::Or(ks) => ks.iter().any(|k| k.may_match(present)),
            Node::AtLeast { min, kids } => {
                let (mut need, mut free) = (Vec::with_capacity(kids.len()), 0u32);
                for k in kids {
                    match k.needs_term() {
                        true => need.push(k.may_match(present)),
                        false => free += 1,
                    }
                }
                crate::msm::block_may_match(&need, free, *min)
            }
        }
    }

    /// Whether an `AtLeast` sits anywhere in this node.
    pub(crate) fn has_at_least(&self) -> bool {
        match self {
            Node::AtLeast { .. } => true,
            Node::And(ks) | Node::Or(ks) => ks.iter().any(Node::has_at_least),
            Node::Not(k) => k.has_at_least(),
            Node::Term(_) | Node::Pos(_) | Node::All => false,
        }
    }
}

/// An `AtLeast`'s rows of one block (`min = 0`: the rows holding any term). Out of line: its `Vec`
/// in `Node::eval`, which recurses once per node per block, cost span queries 2-4% (Task 22's gate).
#[inline(never)]
fn at_least_rows(kids: &[Node], min: u32, masks: &[u64], positional: &dyn Fn(&PosNode, u64) -> u64) -> u64 {
    if min == 0 {
        return positional(&PosNode::AnyTerm, !0);
    }
    // (on the stack for the usual few kids: this runs once per block)
    let mut buf = [0u64; 16];
    if kids.len() <= buf.len() {
        buf.iter_mut().zip(kids).for_each(|(m, k)| *m = k.eval(masks, positional));
        return crate::msm::rows(&buf[..kids.len()], min);
    }
    crate::msm::rows(&kids.iter().map(|k| k.eval(masks, positional)).collect::<Vec<u64>>(), min)
}

/// The whole plan's may-match test for a block (query-shape spec, "`msm` inside the plan"): a
/// leaf's node's; AND all; OR and dis-max any; NOT, filters and `True` always may.
fn plan_may_match(n: &PNode, plan: &PredPlan, present: &dyn Fn(usize) -> bool) -> bool {
    match n {
        PNode::Leaf(i) => plan.leaves[*i].node.may_match(present),
        PNode::And(ks) => ks.iter().all(|k| plan_may_match(k, plan, present)),
        PNode::Or(ks) | PNode::DisMax(ks) => ks.iter().any(|k| plan_may_match(k, plan, present)),
        PNode::Not(_) | PNode::Filter(_) | PNode::True => true,
    }
}

/// `plan_may_match`'s presence test for block `i` of `rank_tree`'s window: a term is present when
/// it has rows there. Made outside `rank_tree_in`, so both its copies pass one closure type (one
/// vtable), which LTO can see through as it did when there was one copy.
fn present_in(rows_of: &[Vec<u64>], i: usize) -> impl Fn(usize) -> bool + '_ {
    move |j| rows_of[j].get(i).is_some_and(|&m| m != 0)
}

/// A block's rows under SQL's three truth values: `t` TRUE, `u` UNKNOWN, the rest FALSE.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Tri {
    pub(crate) t: u64,
    pub(crate) u: u64,
}

impl Tri {
    fn and(self, o: Tri) -> Tri {
        let t = self.t & o.t;
        Tri { t, u: (self.t | self.u) & (o.t | o.u) & !t }
    }

    fn or(self, o: Tri) -> Tri {
        let t = self.t | o.t;
        Tri { t, u: (self.u | o.u) & !t }
    }
}

/// Runs a `Pred` tree over one segment into an unscored `sink` (count, ids, blocks): every row it
/// holds TRUE, excluded rows left out. `seg.terms` are the plan's terms as this segment has them.
pub(crate) fn run_tree(seg: &Seg, plan: &PredPlan, sink: &mut Sink) {
    match seg.counters {
        Some(_) => run_tree_in::<true>(seg, plan, sink),
        None => run_tree_in::<false>(seg, plan, sink),
    }
}

fn run_tree_in<const C: bool>(seg: &Seg, plan: &PredPlan, sink: &mut Sink) {
    // (an AT LEAST reads its kids' rows in most blocks it visits: a window of them at once)
    if seg.terms.len() > MANY_TERMS || plan.leaves.iter().any(|l| l.node.has_at_least()) {
        return run_tree_windowed::<C>(seg, plan, sink);
    }
    let shape = Shape::Any;
    let mut s = Scan::<C>::new(seg, &shape);
    s.filters = SegFilters::new(seg.idx, &plan.filters);
    let blocks = seg.idx.blocks();
    let mut any = [0u64; WINDOW as usize];
    for b0 in (0..blocks).step_by(WINDOW as usize) {
        if (seg.stop)() {
            return;
        }
        let b1 = (b0 + WINDOW).min(blocks);
        let any = &mut any[..(b1 - b0) as usize];
        if plan.needs_term {
            any.fill(0);
            seg.terms.iter().flatten().for_each(|t| t.p.or_into(b0, any));
        }
        for b in b0..b1 {
            if plan.needs_term && any[(b - b0) as usize] == 0 {
                continue;
            }
            s.locate_terms(b);
            let rows = s.kept(b, s.tri(b, &plan.root, plan).t);
            if rows != 0 {
                emit::<C>(seg, b, rows, sink);
            }
        }
    }
}

/// Plan terms past which `run_tree` reads each term's rows a window at a time: a pattern's
/// expansion holds thousands of terms, and looking each up in every block costs more than
/// reading its rows for the window once.
const MANY_TERMS: usize = 64;

/// `run_tree` for plans of many terms: each term's rows for a window of blocks are read once into
/// masks (as `rank_tree` reads them), and each block takes its terms' rows from those.
fn run_tree_windowed<const C: bool>(seg: &Seg, plan: &PredPlan, sink: &mut Sink) {
    let shape = Shape::Any;
    let mut s = Scan::<C>::new(seg, &shape);
    s.filters = SegFilters::new(seg.idx, &plan.filters);
    let blocks = seg.idx.blocks();
    // (the window shrinks so the masks stay within 4 MB however many terms the plan has)
    let present = seg.terms.iter().flatten().count().max(1);
    let window = (WINDOW as usize).min((4 << 20) / (8 * present)).max(1) as u32;
    let mut rows_of: Vec<Vec<u64>> = seg.terms.iter().map(|t| if t.is_some() { vec![0u64; window as usize] } else { Vec::new() }).collect();
    let mut any = vec![0u64; window as usize];
    for b0 in (0..blocks).step_by(window as usize) {
        if (seg.stop)() {
            return;
        }
        let b1 = (b0 + window).min(blocks);
        let n = (b1 - b0) as usize;
        any[..n].fill(0);
        for (t, w) in seg.terms.iter().zip(rows_of.iter_mut()) {
            if let Some(t) = t {
                w[..n].fill(0);
                t.p.or_into(b0, &mut w[..n]);
                any[..n].iter_mut().zip(&w[..n]).for_each(|(a, r)| *a |= r);
            }
        }
        for b in b0..b1 {
            let i = (b - b0) as usize;
            if plan.needs_term && any[i] == 0 {
                continue;
            }
            for (j, w) in rows_of.iter().enumerate() {
                let m = w.get(i).copied().unwrap_or(0);
                s.cur[j] = (m != 0).then_some((m, UNKNOWN));
                s.masks[j] = m;
            }
            let rows = s.kept(b, s.tri(b, &plan.root, plan).t);
            if rows != 0 {
                emit::<C>(seg, b, rows, sink);
            }
        }
    }
}

impl<const C: bool> Scan<'_, '_, C> {
    /// The block's rows that exist (the last block may be short).
    fn valid(&self, b: u32) -> u64 {
        let rows = self.seg.idx.rows() - ((b as usize) << SHIFT);
        if rows >= 64 { !0 } else { (1u64 << rows) - 1 }
    }

    /// Every plan term's rows in block `b`, into `cur` and `masks`.
    fn locate_terms(&mut self, b: u32) {
        for (j, t) in self.seg.terms.iter().enumerate() {
            self.cur[j] = t.as_ref().and_then(|t| t.p.block(b));
            self.masks[j] = self.cur[j].map_or(0, |c| c.0);
        }
    }

    /// One three-valued evaluation of the whole tree over block `b`, whose terms `cur` holds.
    fn tri(&self, b: u32, n: &PNode, plan: &PredPlan) -> Tri {
        let valid = self.valid(b);
        match n {
            PNode::Leaf(i) => {
                let leaf = &plan.leaves[*i];
                // a field this segment lacks (built before it existed) is NULL in every row
                let u = self.seg.idx.fields.get(leaf.field as usize).map_or(valid, |f| f.nulls_in(b) & valid);
                let x = Tri { t: leaf.node.eval(&self.masks, &|p, rows| self.positional(b, rows, leaf.field, p)) & valid & !u, u };
                if let Some(slot) = self.leaf_tri.borrow_mut().get_mut(*i) {
                    *slot = x;
                }
                x
            }
            PNode::Filter(i) => self.filter_block(b, *i),
            PNode::True => Tri { t: valid, u: 0 },
            PNode::And(ks) => ks.iter().fold(Tri { t: valid, u: 0 }, |a, k| a.and(self.tri(b, k, plan))),
            PNode::Or(ks) | PNode::DisMax(ks) => ks.iter().fold(Tri::default(), |a, k| a.or(self.tri(b, k, plan))),
            PNode::Not(k) => {
                let x = self.tri(b, k, plan);
                Tri { t: valid & !(x.t | x.u), u: x.u }
            }
        }
    }

    /// The plan's filter `i` over block `b`'s rows, three-valued.
    fn filter_block(&self, b: u32, i: usize) -> Tri {
        self.filters.tri(self.seg.idx, b, i, !0)
    }
}

/// The rows set in `rows`, ascending.
fn each_row(mut rows: u64) -> impl Iterator<Item = u32> {
    std::iter::from_fn(move || {
        (rows != 0).then(|| {
            let r = rows.trailing_zeros();
            rows &= rows - 1;
            r
        })
    })
}

/// The rows of block `b` that exist (the last block may be short).
fn valid_rows(idx: &Index, b: u32) -> u64 {
    let rows = idx.rows() - ((b as usize) << SHIFT);
    if rows >= 64 { !0 } else { (1u64 << rows) - 1 }
}

/// The most rows of a block that are read faster one by one than through the block's summary.
const SUMMARY_PAYS: u32 = 8;

/// A search's column filters over one segment.
#[derive(Default)]
pub(crate) struct SegFilters<'a>(Vec<SegFilter<'a>>);

/// A filter, with what is the same for every block and so found once: how it reads an integer column
/// (`ColumnData::ints`), and where its constants lie among a column's codes, when the first block asks
/// (`ColumnData::place`).
struct SegFilter<'a> {
    filter: &'a Filter,
    ints: Option<crate::column::Ints<'a>>,
    placed: std::cell::OnceCell<Option<Placed>>,
}

impl<'a> SegFilters<'a> {
    pub(crate) fn new(idx: &'a Index, filters: &'a [Filter]) -> SegFilters<'a> {
        let ints = |f| idx.columns.get(filter_col(f) as usize).and_then(|c| c.ints(f));
        SegFilters(filters.iter().map(|filter| SegFilter { filter, ints: ints(filter), placed: Default::default() }).collect())
    }

    /// Filter `i` over block `b`'s rows of `idx` among `mask`, three-valued: summaries first, then
    /// row by row.
    fn tri(&self, idx: &Index, b: u32, i: usize, mask: u64) -> Tri {
        let t = filter_tri_all(idx, b, &self.0[i], mask);
        Tri { t: t.t & mask, u: t.u & mask }
    }

    /// The rows of block `b` every one of the filters holds TRUE.
    pub(crate) fn all_true(&self, idx: &Index, b: u32, rows: u64) -> u64 {
        self.0.iter().fold(rows, |m, f| {
            // most calls ask about a row or two, which are read faster than the block's summary
            let few = f.ints.as_ref().filter(|_| m.count_ones() <= SUMMARY_PAYS).and_then(|ints| ints.passing(b, m));
            few.unwrap_or_else(|| if m == 0 { 0 } else { m & filter_tri_all(idx, b, f, m).t })
        })
    }
}

/// How column filters apply to segment `idx`, judged once from each column's bounds
/// (`segment_truth`): `None` if no row passes them, `Some(None)` if every row does, else
/// `Some(Some(keep))`, block by block.
pub(crate) fn segment_keep<'a>(idx: &Index, filters: &[Filter], keep: &'a dyn Fn(u32, u64) -> u64) -> Option<Option<&'a dyn Fn(u32, u64) -> u64>> {
    let mut all = true;
    for f in filters {
        match segment_truth(idx, f) {
            Some(true) => {}
            Some(false) => return None,
            None => all = false, // block by block
        }
    }
    Some((!all).then_some(keep))
}

/// Whether the top-level filters of a `Pred` tree (the root's children, if it is an AND, or the
/// root) leave no row of segment `idx` TRUE: then the general path skips it.
pub(crate) fn tree_skips(idx: &Index, plan: &PredPlan) -> bool {
    let top = match &plan.root {
        PNode::And(kids) => kids.as_slice(),
        root => std::slice::from_ref(root),
    };
    top.iter().any(|n| matches!(n, PNode::Filter(i) if segment_truth(idx, &plan.filters[*i]) == Some(false)))
}

/// Filter `f` over every row of segment `idx`, judged from its column's bounds (every comparison
/// in Postgres's order, `pg_cmp`: NaN greatest, keywords by their bytes): `Some(true)` if TRUE in
/// every row, `Some(false)` if in none (each FALSE or UNKNOWN), `None` if only its blocks can tell.
pub(crate) fn segment_truth(idx: &Index, f: &Filter) -> Option<bool> {
    use crate::column::{HAS_EMPTY, HAS_NULL_ELEMENT};
    // a column this segment lacks (built before it existed), or NULL in every row: `IS NULL` TRUE,
    // every comparison UNKNOWN
    let every_null = || Some(filter_row(f, &Value::Null) == Some(true));
    let Some(col) = idx.columns.get(filter_col(f) as usize) else { return every_null() };
    let b = col.column_bounds();
    if b.nulls == col.rows() {
        return every_null();
    }
    match f {
        Filter::IsNull(_) => (b.nulls == 0).then_some(false),
        Filter::In { values, .. } if values.is_empty() => Some(false), // FALSE in every row
        _ => {
            // FALSE in every non-NULL row below settles the segment: its NULL rows are UNKNOWN
            let (lo, hi) = b.min_max.as_ref()?;
            match f {
                Filter::Cmp { op, value, .. } => match range_truth(*op, value, lo, hi)? {
                    (true, _) => Some(false),
                    (_, true) if b.nulls == 0 && b.flags & (HAS_EMPTY | HAS_NULL_ELEMENT) == 0 => Some(true),
                    _ => None,
                },
                // no value (element) equals one listed outside [min, max]; a NULL lies outside
                Filter::In { values, .. } => values.iter().all(|v| !matches!((pg_cmp(v, lo), pg_cmp(v, hi)), (Some(l), Some(h)) if l.is_ge() && h.is_le())).then_some(false),
                // the keys with a prefix are those from it up to the next prefix: none lies in
                // [min, max] when max sorts before the prefix, or min after every such key
                Filter::Prefix { prefix, .. } => match (lo, hi) {
                    (Value::Keyword(lo), Value::Keyword(hi)) => (**hi < prefix[..] || (**lo > prefix[..] && !lo.starts_with(prefix))).then_some(false),
                    _ => None,
                },
                _ => None,
            }
        }
    }
}

/// Whether a comparison `op c` is FALSE in every value from `lo` to `hi`, and whether TRUE in
/// every one; `None` if they do not compare.
fn range_truth(op: CmpOp, c: &Value, lo: &Value, hi: &Value) -> Option<(bool, bool)> {
    let (lo, hi) = (pg_cmp(lo, c)?, pg_cmp(hi, c)?); // min vs c, max vs c
    Some(match op {
        CmpOp::Eq => (lo.is_gt() || hi.is_lt(), lo.is_eq() && hi.is_eq()),
        CmpOp::Ne => (lo.is_eq() && hi.is_eq(), lo.is_gt() || hi.is_lt()),
        CmpOp::Lt => (lo.is_ge(), hi.is_lt()),
        CmpOp::Le => (lo.is_gt(), hi.is_le()),
        CmpOp::Gt => (hi.is_le(), lo.is_gt()),
        CmpOp::Ge => (hi.is_lt(), lo.is_ge()),
    })
}

/// `SegFilters::tri` for one filter; rows outside `mask` may be in it.
fn filter_tri_all(idx: &Index, b: u32, filter: &SegFilter, mask: u64) -> Tri {
    {
        let f = filter.filter;
        let valid = valid_rows(idx, b);
        let Some(col) = idx.columns.get(filter_col(f) as usize) else {
            // a column this segment lacks (built before it existed) is NULL in every row
            return match filter_row(f, &Value::Null) {
                Some(true) => Tri { t: valid, u: 0 },
                Some(false) => Tri::default(),
                None => Tri { t: 0, u: valid },
            };
        };
        if mask.count_ones() > SUMMARY_PAYS {
            if let Some(t) = summarized(b, col, f, valid) {
                return t;
            }
        }
        if let Some(t) = filter.ints.as_ref().and_then(|ints| ints.passing(b, valid & mask)) {
            return Tri { t, u: 0 }; // (none is NULL)
        }
        // an encoded column: its codes, out of line (a PLAIN one pays one test here)
        if col.coded() {
            // few rows of a packed comparison: their codes where they are, inline
            if let Filter::Cmp { op, value, .. } = f {
                if (valid & mask).count_ones() <= 32 {
                    if let Some((t, u)) = col.cmp_few(b, *op, value, valid & mask) {
                        return Tri { t, u };
                    }
                }
            }
            return coded_tri(col, b, filter, valid, mask);
        }
        // a comparison of a fixed-width number column with a constant: read the numbers in place
        if let (Filter::Cmp { op, value, .. }, false) = (f, col.spec.multi) {
            let c = match value {
                Value::Int(x) | Value::Time(x) => Some(crate::column::Number::Int(*x)),
                Value::Date(x) => Some(crate::column::Number::Int(*x as i64)),
                Value::Float(x) => Some(crate::column::Number::Float(*x)),
                _ => None,
            };
            if let Some(c) = c {
                let (mut out, mut rows) = (Tri::default(), valid & mask);
                let orders = op.orders(); // settled before the rows, not by a jump for each
                while rows != 0 {
                    let r = rows.trailing_zeros();
                    rows &= rows - 1;
                    let o = match (col.number((b << SHIFT | r) as usize), &c) {
                        (crate::column::Number::Null, _) => {
                            out.u |= 1 << r;
                            continue;
                        }
                        (crate::column::Number::Int(x), crate::column::Number::Int(y)) => x.cmp(y),
                        (crate::column::Number::Float(x), crate::column::Number::Float(y)) => pg_cmp(&Value::Float(x), &Value::Float(*y)).unwrap_or(std::cmp::Ordering::Equal),
                        _ => match filter_row(f, &col.value((b << SHIFT | r) as usize)) {
                            Some(true) => {
                                out.t |= 1 << r;
                                continue;
                            }
                            None => {
                                out.u |= 1 << r;
                                continue;
                            }
                            Some(false) => continue,
                        },
                    };
                    out.t |= (orders >> (o as i8 + 1) & 1) << r;
                }
                return out;
            }
        }
        let (mut out, mut rows) = (Tri::default(), valid & mask);
        while rows != 0 {
            let r = rows.trailing_zeros();
            rows &= rows - 1;
            match filter_row(f, &col.plain_ref((b << SHIFT | r) as usize)) {
                Some(true) => out.t |= 1 << r,
                None => out.u |= 1 << r,
                Some(false) => {}
            }
        }
        out
    }
}

/// Filter `f` over block `b` of an encoded column: from its codes when it can, else row by row.
#[inline(never)]
fn coded_tri(col: &crate::column::ColumnData, b: u32, filter: &SegFilter, valid: u64, mask: u64) -> Tri {
    let f = filter.filter;
    let placed = filter.placed.get_or_init(|| col.place(f)).as_ref();
    if let Some((t, u)) = placed.and_then(|p| col.code_filter(b, p, valid & mask)) {
        return Tri { t, u };
    }
    let (mut out, mut rows) = (Tri::default(), valid & mask);
    while rows != 0 {
        let r = rows.trailing_zeros();
        rows &= rows - 1;
        match filter_row(f, &col.value((b << SHIFT | r) as usize)) {
            Some(true) => out.t |= 1 << r,
            None => out.u |= 1 << r,
            Some(false) => {}
        }
    }
    out
}

/// Filter `f`'s answer for all of block `b` from its summary, when the summary proves it: no
/// non-NULL value can pass (the NULL rows are then UNKNOWN, or TRUE for `IS NULL`), or every row
/// passes. None when only a look at the rows can tell.
fn summarized(b: u32, col: &crate::column::ColumnData, f: &Filter, valid: u64) -> Option<Tri> {
    {
        use crate::column::{HAS_EMPTY, HAS_NULL_ELEMENT};
        let s = col.summary_in_place(b);
        let rows = valid.count_ones();
        let null_rows = || {
            let (mut m, mut left) = (0u64, valid);
            while left != 0 {
                let r = left.trailing_zeros();
                left &= left - 1;
                m |= (col.is_null((b << SHIFT | r) as usize) as u64) << r;
            }
            m
        };
        let all_null = s.nulls as u32 == rows;
        if let Filter::IsNull(_) = f {
            return match (s.nulls, all_null) {
                (0, _) => Some(Tri::default()),
                (_, true) => Some(Tri { t: valid, u: 0 }),
                _ => None,
            };
        }
        if all_null {
            return match filter_row(f, &Value::Null) {
                Some(false) => Some(Tri::default()),
                Some(true) => Some(Tri { t: valid, u: 0 }),
                None => Some(Tri { t: 0, u: valid }),
            };
        }
        // a comparison with a non-NULL constant, of a column with an order (min and max are set)
        let (op, c) = match f {
            Filter::Cmp { op, value, .. } if *value != Value::Null && s.min != Value::Null => (*op, value),
            _ => return None,
        };
        let (none, all) = range_truth(op, c, &s.min, &s.max)?;
        let arrays = col.spec.multi;
        if none && (!arrays || s.flags & HAS_NULL_ELEMENT == 0) {
            // every non-NULL row FALSE (an empty array is FALSE too); NULL rows UNKNOWN
            return Some(Tri { t: 0, u: if s.nulls == 0 { 0 } else { null_rows() } });
        }
        if all && s.nulls == 0 && (!arrays || s.flags & (HAS_EMPTY | HAS_NULL_ELEMENT) == 0) {
            return Some(Tri { t: valid, u: 0 });
        }
        None
    }
}

/// The column a filter reads.
pub(crate) fn filter_col(f: &Filter) -> u16 {
    match f {
        Filter::Cmp { col, .. } | Filter::In { col, .. } | Filter::Prefix { col, .. } | Filter::RangeOp { col, .. } | Filter::IsNull(col) => *col,
        Filter::ArrayAll { col, .. } | Filter::ArrayOp { col, .. } | Filter::RangeBound { col, .. } | Filter::RangeTest { col, .. } => *col,
    }
}

/// Filter `f` over one row's value, per the spec's frozen table: `None` is UNKNOWN.
fn filter_row(f: &Filter, v: &Value) -> Option<bool> {
    fn or3(a: Option<bool>, b: Option<bool>) -> Option<bool> {
        match (a, b) {
            (Some(true), _) | (_, Some(true)) => Some(true),
            (Some(false), Some(false)) => Some(false),
            _ => None,
        }
    }
    fn cmp(e: &Value, op: CmpOp, c: &Value) -> Option<bool> {
        let o = pg_cmp(e, c)?; // a NULL constant is UNKNOWN
        Some(match op {
            CmpOp::Eq => o.is_eq(),
            CmpOp::Ne => o.is_ne(),
            CmpOp::Lt => o.is_lt(),
            CmpOp::Le => o.is_le(),
            CmpOp::Gt => o.is_gt(),
            CmpOp::Ge => o.is_ge(),
        })
    }
    // `test` of the value: an array's as `= ANY` (an empty one FALSE, a NULL element UNKNOWN)
    let each = |test: &dyn Fn(&Value) -> Option<bool>| match v {
        Value::Null => None,
        Value::Multi(els) => els.iter().fold(Some(false), |a, e| or3(a, if *e == Value::Null { None } else { test(e) })),
        v => test(v),
    };
    match f {
        Filter::IsNull(_) => Some(*v == Value::Null),
        Filter::Cmp { op, value, .. } => each(&|e| cmp(e, *op, value)),
        Filter::In { values, .. } if values.is_empty() => Some(false),
        Filter::In { values, .. } => each(&|e| values.iter().fold(Some(false), |a, c| or3(a, cmp(e, CmpOp::Eq, c)))),
        Filter::Prefix { prefix, .. } => each(&|e| match e {
            Value::Keyword(k) => Some(k.starts_with(prefix)),
            _ => None,
        }),
        Filter::RangeOp { value: Value::Null, .. } => None, // the range operators are strict
        Filter::RangeOp { op: RangeOp::Overlaps, value: Value::Multi(arg), .. } => match v {
            Value::Multi(els) => Some(els.iter().any(|e| *e != Value::Null && arg.iter().any(|a| pg_eq(e, a)))),
            _ => None,
        },
        Filter::RangeOp { op, value, .. } => match v {
            Value::Range(r) => Some(range_op(*op, r, value)),
            _ => None,
        },
        // `value op ALL(col)`: NOT (some element is FALSE), three-valued
        Filter::ArrayAll { op, value, .. } => match v {
            Value::Multi(els) => {
                let (mut unknown, mut each) = (false, els.iter());
                loop {
                    match each.next() {
                        None => break Some(!unknown).filter(|t| *t),
                        Some(Value::Null) => unknown = true,
                        Some(e) => match cmp(e, *op, value) {
                            Some(false) => break Some(false),
                            Some(true) => {}
                            None => unknown = true,
                        },
                    }
                }
            }
            _ => None,
        },
        Filter::ArrayOp { values: None, .. } => None,
        Filter::ArrayOp { op, values: Some(c), .. } => match v {
            Value::Multi(els) => {
                // Postgres's array_contain_compare: a NULL element is in nothing
                let within = |small: &[Value], big: &[Value]| small.iter().all(|x| *x != Value::Null && big.iter().any(|y| *y != Value::Null && pg_eq(x, y)));
                Some(match op {
                    crate::ArrayOp::Contains => within(c, els),
                    crate::ArrayOp::ContainedBy => within(els, c),
                    // array_eq: NULL equals NULL
                    crate::ArrayOp::Equals => els.len() == c.len() && els.iter().zip(c).all(|(a, b)| match (a, b) {
                        (Value::Null, Value::Null) => true,
                        (Value::Null, _) | (_, Value::Null) => false,
                        (a, b) => pg_eq(a, b),
                    }),
                })
            }
            _ => None,
        },
        Filter::RangeBound { upper, op, value, .. } => match v {
            Value::Range(r) => cmp(crate::value::bound_value(r, *upper), *op, value),
            _ => None,
        },
        Filter::RangeTest { test, .. } => match v {
            Value::Range(r) => Some(match test {
                crate::RangeTest::IsEmpty => r.flags.empty,
                crate::RangeTest::LowerInf => !r.flags.empty && r.flags.lower_inf,
                crate::RangeTest::UpperInf => !r.flags.empty && r.flags.upper_inf,
            }),
            _ => None,
        },
    }
}

/// What a term (of a field with constants `f`) can score where its bound byte (or stretch byte) is
/// `byte`.
#[inline]
fn byte_bound_in(f: &Fp, t: &QTerm, byte: u8) -> f32 {
    t.idf * byte.min(f.cap) as f32 * f.unit
}

/// What one text field's terms are scored and bounded with in one segment, for the general path.
pub(crate) struct FieldScan<'a> {
    pub(crate) st: &'a Stats, // the field's statistics over every part
    fd: &'a FieldData,
    norm: [f32; 256], // by length class: k1 (1 - b + b len / avgdl) at the class's lower edge
    unit: f32,        // score per bound-byte unit (before idf)
    cap: u8,
}

impl<'a> FieldScan<'a> {
    pub(crate) fn new(st: &'a Stats, fd: &'a FieldData) -> FieldScan<'a> {
        let norm = std::array::from_fn(|c| st.c0 + st.c1 * EDGES[c] as f32);
        let unit = (st.params.k1 + 1.0) / 255.0 * (st.avgdl / fd.stats.avgdl).max(1.0) * (1.0 + 1e-6);
        let cap = ((st.params.k1 + 1.0) * (1.0 + 1e-6) / unit).ceil().min(255.0) as u8;
        FieldScan { st, fd, norm, unit: unit as f32, cap }
    }
}

/// Ranks a `Pred` tree's TRUE rows of one segment into `top`: each row's score is its leaves'
/// contributions (`score_node`), and with `prune` a block is skipped when its composed bound can't
/// reach a positive threshold. `fields[f]` scores field f (None where the segment lacks it);
/// `truths`, if given, gets each pushed row's leaf results.
/// Where `rank_tree` puts rows: a top-k by score, or by full sort tuples (strictly after `after`,
/// and none strictly after `floor`: what a cursor has yielded, and a bounded cursor's threshold).
pub(crate) enum Ranker<'r> {
    Score(&'r mut TopK),
    Tuples { top: &'r mut crate::TupleTop, after: Option<&'r crate::SortTuple>, floor: Option<&'r crate::SortTuple> },
}

/// `contribs`: each kept row's per-leaf contributions (`Scan::contributions_of`), for a search
/// with `with_contributions`. (Where each kept row stands, with `with_rows`: `Seg::locate`.)
///
/// Two copies, chosen once per segment as `run` chooses: one counting (`C`), one with no tally
/// branch at all. A tally checked per block cost a column-ordered top 10 about 1% (its row loop
/// rules most rows out, so the block's own work is small). Its `Scan` methods are the non-counting
/// ones `run_tree` calls: none of them tallies here (`kept`'s filter count needs `Seg.keep`, which
/// `search_tree` never sets).
#[allow(clippy::type_complexity)]
pub(crate) fn rank_tree(seg: &Seg, plan: &PredPlan, fields: &[Option<FieldScan>], ranker: Ranker, prune: bool, truths: Option<&mut std::collections::HashMap<u64, Vec<crate::Truth>>>, contribs: Option<&mut std::collections::HashMap<u64, Vec<Vec<f64>>>>) {
    if seg.counters.is_some() {
        rank_tree_in::<true>(seg, plan, fields, ranker, prune, truths, contribs)
    } else {
        rank_tree_in::<false>(seg, plan, fields, ranker, prune, truths, contribs)
    }
}

#[allow(clippy::type_complexity)]
fn rank_tree_in<const C: bool>(seg: &Seg, plan: &PredPlan, fields: &[Option<FieldScan>], mut ranker: Ranker, prune: bool, mut truths: Option<&mut std::collections::HashMap<u64, Vec<crate::Truth>>>, mut contribs: Option<&mut std::collections::HashMap<u64, Vec<Vec<f64>>>>) {
    // An OR of BM25 leaves that each match where they hold a term: a row's score is the sum over
    // the terms it holds (each weighted by its leaves), whatever their fields, so it ranks as one
    // OR, each term with its own field's constants.
    if let (Ranker::Score(top), None, Some(w)) = (&mut ranker, &truths, union_weights(plan)) {
        let terms: Vec<Option<QTerm>> = seg.terms.iter().zip(&w).map(|(t, &w)| t.as_ref().map(|t| QTerm { p: t.p, idf: t.idf * w as f32 })).collect();
        let field_of: Vec<u16> = plan.terms.iter().map(|t| t.0).collect();
        let one = Seg { idx: seg.idx, del: seg.del, st: seg.st, terms: &terms, n_pos: terms.len(), field: 0, keep: None, stop: seg.stop, multi: Some((&field_of, fields)), counters: seg.counters, locs: seg.locs };
        return run(&one, &Shape::Any, &mut Sink::Top { top, prune });
    }
    let shape = Shape::Any;
    let mut s = Scan::<false>::new(seg, &shape);
    s.filters = SegFilters::new(seg.idx, &plan.filters);
    *s.leaf_tri.get_mut() = vec![Tri::default(); plan.leaves.len()];
    let (idx, blocks) = (seg.idx, seg.idx.blocks());
    let field_of: Vec<u16> = plan.terms.iter().map(|t| t.0).collect();
    // (the window shrinks so these stay within 4 MB however many terms the query has)
    let present = seg.terms.iter().flatten().count().max(1) + plan.leaves.len();
    let window = (WINDOW as usize).min((4 << 20) / (8 * present)).max(64) as u32;
    let mut any = vec![0u64; window as usize];
    // per leaf, each block's bound in the window, then the tree's: skips blocks before any lookup
    let mut leaf_bounds = vec![vec![0f64; window as usize]; plan.leaves.len()];
    let windowed = prune && matches!(ranker, Ranker::Score(_)) && plan.upper > 0.0;
    // MaxScore: per term the most it adds to a row here, and the constants a row may get with no
    // term; once the heap is full, rows holding only the terms whose sums can't reach the
    // threshold are skipped, so only the other (essential) terms' blocks are read
    let (mut most, mut floor) = (vec![0f64; seg.terms.len()], 0f64);
    for leaf in plan.leaves.iter().filter(|_| windowed) {
        match leaf.weight {
            crate::Weighting::Constant(c) => floor += c.max(0.0) as f64,
            _ => {
                let Some(fs) = fields.get(leaf.field as usize).and_then(Option::as_ref) else { continue };
                for &(j, w) in leaf.positive.iter().filter(|(_, w)| *w > 0.0) {
                    if let Some(t) = seg.terms[j].as_ref() {
                        most[j] += w * (t.idf * t.p.bound_over(0..blocks).min(fs.cap) as f32 * fs.unit) as f64 * (1.0 + 1e-6);
                    }
                }
            }
        }
    }
    // each term's rows in the window's blocks: read once, so a block's terms aren't looked up
    let mut rows_of: Vec<Vec<u64>> = seg.terms.iter().map(|t| if t.is_some() { vec![0u64; window.min(blocks) as usize] } else { Vec::new() }).collect();
    let mut by_most: Vec<usize> = (0..seg.terms.len()).filter(|&j| seg.terms[j].is_some()).collect();
    // an AT LEAST skips blocks where too few of its kids can match (exact); plans without one
    // keep the block selection as it was
    let msm = plan.leaves.iter().any(|l| l.node.has_at_least());
    // ordered by a column first: that column here (none: every row's value there is NULL) and its
    // order, for the row loop's limit check
    let first_col = match &ranker {
        Ranker::Tuples { top, .. } => match top.keys.first() {
            Some(&crate::SortKey::Column { col, desc, nulls_first }) => Some((idx.columns.get(col as usize), desc, nulls_first)),
            _ => None,
        },
        Ranker::Score(_) => None,
    };
    by_most.sort_by(|&a, &b| most[a].total_cmp(&most[b]));
    for b0 in (0..blocks).step_by(window as usize) {
        if (seg.stop)() {
            return;
        }
        let b1 = (b0 + window).min(blocks);
        let n = (b1 - b0) as usize;
        let any = &mut any[..n];
        // the whole window first, from the terms' stretch bytes: often nothing in it can qualify
        if let (true, Ranker::Score(top)) = (windowed, &ranker) {
            if top.heap.len() == top.k && top.threshold() > 0.0 {
                let over = |l: usize| -> f64 {
                    let leaf = &plan.leaves[l];
                    match leaf.weight {
                        crate::Weighting::Constant(c) => c.max(0.0) as f64,
                        _ => {
                            let Some(fs) = fields.get(leaf.field as usize).and_then(Option::as_ref) else { return 0.0 };
                            let term = |j: usize, w: f64| seg.terms[j].as_ref().map_or(0.0, |t| w * (t.idf * t.p.bound_over(b0..b1).min(fs.cap) as f32 * fs.unit) as f64);
                            leaf.positive.iter().filter(|(_, w)| *w > 0.0).map(|&(j, w)| term(j, w)).sum::<f64>() * (1.0 + 1e-6)
                        }
                    }
                };
                if compose(&plan.root, &over) * (1.0 + 1e-5) < top.threshold() as f64 {
                    // counted: every block of the window that could hold a match
                    seg.tally::<C>(|c| {
                        any.fill(if plan.needs_term { 0 } else { !0 });
                        seg.terms.iter().flatten().for_each(|t| t.p.or_into(b0, any));
                        c.bound(any.iter().filter(|&&a| a != 0).count() as u64)
                    });
                    continue;
                }
            }
        }
        let theta = match &ranker {
            Ranker::Score(top) if windowed && top.heap.len() == top.k && top.threshold() > 0.0 => Some(top.threshold() as f64),
            _ => None,
        };
        let essential = match theta {
            Some(theta) => {
                let mut sum = floor;
                let k = by_most.iter().take_while(|&&j| {
                    sum += most[j];
                    sum * (1.0 + 1e-5) < theta
                });
                &by_most[k.count()..]
            }
            None => &by_most[..],
        };
        for (t, w) in seg.terms.iter().zip(rows_of.iter_mut()) {
            if let Some(t) = t {
                w[..n].fill(0);
                t.p.or_into(b0, &mut w[..n]);
            }
        }
        // rows holding no essential term are skipped only if what they can score without one
        // (the constants and the other terms) misses the threshold: `essential` checks the sum
        let lazy = plan.needs_term || theta.is_some_and(|t| floor * (1.0 + 1e-5) < t);
        if lazy {
            any.fill(0);
            for &j in essential {
                any.iter_mut().zip(&rows_of[j]).for_each(|(a, r)| *a |= r);
            }
        }
        if windowed {
            for (leaf, lb) in plan.leaves.iter().zip(&mut leaf_bounds) {
                let lb = &mut lb[..n];
                lb.fill(0.0);
                match leaf.weight {
                    crate::Weighting::Constant(c) => lb.fill(c.max(0.0) as f64),
                    _ => {
                        let Some(fs) = fields.get(leaf.field as usize).and_then(Option::as_ref) else { continue };
                        for &(j, w) in leaf.positive.iter().filter(|(_, w)| *w > 0.0) {
                            let Some(t) = seg.terms[j].as_ref() else { continue };
                            if t.p.bounds.is_some() {
                                for (b, x) in (b0..b1).zip(lb.iter_mut()) {
                                    let byte = t.p.bound(b).unwrap_or(0);
                                    *x += w * (t.idf * byte.min(fs.cap) as f32 * fs.unit) as f64;
                                }
                            } else {
                                t.p.for_each_bounded(b0..b1, |b, _, _, tf| {
                                    let tf = tf as f32;
                                    lb[(b - b0) as usize] += w * (t.idf * fs.st.k1p1 * tf / (tf + fs.norm[fs.fd.blen[b as usize] as usize])) as f64;
                                });
                            }
                        }
                        lb.iter_mut().for_each(|x| *x *= 1.0 + 1e-6);
                    }
                }
            }
        }
        for b in b0..b1 {
            if lazy && any[(b - b0) as usize] == 0 {
                // counted: a block holding only terms that can't reach the threshold (MaxScore)
                seg.tally::<C>(|c| {
                    let i = (b - b0) as usize;
                    if theta.is_some() && (!plan.needs_term || rows_of.iter().any(|w| w.get(i).is_some_and(|&m| m != 0))) {
                        c.bound(1)
                    }
                });
                continue;
            }
            let i = (b - b0) as usize;
            if msm && !plan_may_match(&plan.root, plan, &present_in(&rows_of, i)) {
                continue;
            }
            if let (true, Ranker::Score(top)) = (windowed, &ranker) {
                let i = (b - b0) as usize;
                if top.heap.len() == top.k && top.threshold() > 0.0 && compose(&plan.root, &|l| leaf_bounds[l][i]) * (1.0 + 1e-5) < top.threshold() as f64 {
                    seg.tally::<C>(|c| c.bound(1));
                    continue;
                }
            }
            for ((w, cur), mask) in rows_of.iter().zip(s.cur.iter_mut()).zip(s.masks.iter_mut()) {
                let m = w.get(i).copied().unwrap_or(0);
                *cur = (m != 0).then_some((m, UNKNOWN));
                *mask = m;
            }
            if prune {
                let bound = || s.node_bound(b, &plan.root, plan, fields, &field_of);
                let skip = match &ranker {
                    Ranker::Score(top) => top.heap.len() == top.k && top.threshold() > 0.0 && bound() * (1.0 + 1e-5) < top.threshold() as f64,
                    Ranker::Tuples { top, floor, .. } => {
                        let limit = top.kth().or(*floor);
                        limit.is_some_and(|l| s.block_after(b, &top.keys, l, plan.upper > 0.0, &bound))
                    }
                };
                if skip {
                    seg.tally::<C>(|c| c.bound(1));
                    continue;
                }
            }
            let mut rows = s.kept(b, s.tri(b, &plan.root, plan).t);
            // each row's own bound, from the terms it holds (any leaf's, summed: at least the
            // composed bound): rows that can't reach the threshold are not scored
            if let (true, Ranker::Score(top)) = (prune, &ranker) {
                if rows.count_ones() > 1 && top.heap.len() == top.k && top.threshold() > 0.0 {
                    let per_unit = 200.0 * (1.0 + 2e-5) / top.threshold() as f64; // 200ths of it, rounded up
                    let mut lanes = Lanes::new();
                    let mut add = |m: u64, x: f64| lanes.add(m, (x * (1.0 + 1e-6) * per_unit).ceil().clamp(1.0, 255.0) as u8);
                    for leaf in &plan.leaves {
                        match leaf.weight {
                            crate::Weighting::Constant(c) if c > 0.0 => add(!0, c as f64),
                            crate::Weighting::Constant(_) => {}
                            _ => {
                                let Some(fs) = fields.get(leaf.field as usize).and_then(Option::as_ref) else { continue };
                                for &(j, w) in leaf.positive.iter().filter(|(_, w)| *w > 0.0) {
                                    if let Some((m, _)) = s.cur[j] {
                                        add(m, w * s.term_bound(j, b, fs) as f64);
                                    }
                                }
                            }
                        }
                    }
                    rows &= lanes.reaching(200);
                    seg.tally::<C>(|c| if rows == 0 { c.bound(1) });
                }
            }
            // counted: the rows scored, before the row loop so that it carries nothing (those a
            // column-first limit rules out are taken back as it does)
            seg.tally::<C>(|c| {
                c.scored(rows);
                s.counted.set(rows);
            });
            while rows != 0 {
                let r = rows.trailing_zeros();
                rows &= rows - 1;
                // ordered by a column first: a row whose value there sorts after the limit's can't
                // enter (nor be the row past a cursor batch's group), so it isn't scored
                if let (Some((column, desc, nulls_first)), Ranker::Tuples { top, floor, .. }) = (first_col, &ranker) {
                    if let Some(crate::SortValue::Value(l)) = top.kth().or(*floor).and_then(|t| t.keys.first()) {
                        let v = column.map_or(Value::Null, |c| c.value((b << SHIFT | r) as usize));
                        if crate::cmp_values(&v, l, desc, nulls_first).is_gt() {
                            seg.tally::<C>(|c| {
                                s.counted.set(s.counted.get() & !(1 << r));
                                c.ruled_out(s.counted.get());
                            });
                            continue;
                        }
                    }
                }
                let mut acc = 0f64;
                s.score_node(b, r, &plan.root, plan, fields, &field_of, &mut acc);
                let id = idx.id((b << SHIFT | r) as usize);
                let kept = match &mut ranker {
                    Ranker::Score(top) => {
                        let take = top.takes(id, acc as f32);
                        if take {
                            top.push(id, acc as f32);
                        }
                        take
                    }
                    Ranker::Tuples { top, after, floor } => {
                        let row = (b << SHIFT | r) as usize;
                        let keys = top.keys.iter().map(|k| match k {
                            crate::SortKey::Score => crate::SortValue::Score(acc as f32),
                            crate::SortKey::Column { col, .. } => crate::SortValue::Value(idx.columns.get(*col as usize).map_or(Value::Null, |c| c.value(row))),
                        });
                        let t = crate::SortTuple { keys: keys.collect(), id };
                        let later = |x: &crate::SortTuple| crate::cmp_tuples(&top.keys, &t, x).is_gt();
                        let keep = after.is_none_or(later) && !floor.is_some_and(later);
                        if keep {
                            top.push(t, acc as f32);
                        }
                        keep
                    }
                };
                if kept && (seg.locs.is_some() || truths.is_some() || contribs.is_some()) {
                    kept_row(seg, &s, id, b, r, plan, fields, truths.as_deref_mut(), contribs.as_deref_mut());
                }
            }
        }
    }
}

/// Scores every row `plan` holds TRUE in one segment, excluded rows left out, as `rank_tree` scores
/// it, with nothing pruned and nothing kept: `sink` gets each block in turn, its rows as a mask, and
/// their scores by their place in the block.
pub(crate) fn score_tree(seg: &Seg, plan: &PredPlan, fields: &[Option<FieldScan>], sink: &mut dyn FnMut(&Index, u32, u64, &[f32; 64])) {
    let shape = Shape::Any;
    let mut s = Scan::<false>::new(seg, &shape);
    s.filters = SegFilters::new(seg.idx, &plan.filters);
    *s.leaf_tri.get_mut() = vec![Tri::default(); plan.leaves.len()];
    let field_of: Vec<u16> = plan.terms.iter().map(|t| t.0).collect();
    let (blocks, mut any, mut scores) = (seg.idx.blocks(), [0u64; WINDOW as usize], [0f32; 64]);
    for b0 in (0..blocks).step_by(WINDOW as usize) {
        if (seg.stop)() {
            return;
        }
        let b1 = (b0 + WINDOW).min(blocks);
        let any = &mut any[..(b1 - b0) as usize];
        any.fill(!plan.needs_term as u64);
        if plan.needs_term {
            seg.terms.iter().flatten().for_each(|t| t.p.or_into(b0, any));
        }
        for b in (b0..b1).filter(|b| any[(b - b0) as usize] != 0) {
            s.locate_terms(b);
            let rows = s.kept(b, s.tri(b, &plan.root, plan).t);
            if rows == 0 {
                continue;
            }
            if let Some(c) = seg.counters {
                c.scored(rows);
            }
            for r in each_row(rows) {
                let mut acc = 0f64;
                s.score_node(b, r, &plan.root, plan, fields, &field_of, &mut acc);
                scores[r as usize] = acc as f32;
            }
            sink(seg.idx, b, rows, &scores);
        }
    }
}

/// What a search keeps of a row `rank_tree` kept, when it keeps any (`with_rows`, the general
/// path's truths, `with_contributions`): out of its row loop, which none of them is on by default.
#[inline(never)]
#[allow(clippy::too_many_arguments, clippy::type_complexity)]
fn kept_row(seg: &Seg, s: &Scan<false>, id: u64, b: u32, r: u32, plan: &PredPlan, fields: &[Option<FieldScan>], truths: Option<&mut std::collections::HashMap<u64, Vec<crate::Truth>>>, contribs: Option<&mut std::collections::HashMap<u64, Vec<Vec<f64>>>>) {
    seg.locate(id, b << SHIFT | r);
    if let Some(t) = truths {
        let lt = s.leaf_tri.borrow();
        t.insert(id, lt.iter().map(|x| if x.t >> r & 1 == 1 { crate::Truth::True } else if x.u >> r & 1 == 1 { crate::Truth::Unknown } else { crate::Truth::False }).collect());
    }
    if let Some(c) = contribs {
        s.record_contributions(c, id, b, r, plan, fields);
    }
}

/// Whether weight `w` folds into an f32 idf: in [2^-20, 2^20], as the one-leaf path folds boosts.
pub(crate) fn folds(w: f64) -> bool {
    (2f64.powi(-20)..=2f64.powi(20)).contains(&w)
}

/// For a plan whose root is an OR of BM25 leaves (or one), each an OR of terms, no term in two of
/// them: each term's weight, when every one folds (`folds`): ranked as one OR with them folded
/// into idf, the terms in plan order, the scores are the general path's bit for bit. None for any
/// other plan.
fn union_weights(plan: &PredPlan) -> Option<Vec<f64>> {
    fn any_term(n: &crate::Node, out: &mut Vec<usize>) -> bool {
        match n {
            crate::Node::Term(j) => {
                out.push(*j);
                true
            }
            crate::Node::Or(ks) => ks.iter().all(|k| any_term(k, out)),
            _ => false,
        }
    }
    fn leaves(n: &PNode, out: &mut Vec<usize>) -> bool {
        match n {
            PNode::Leaf(i) => {
                out.push(*i);
                true
            }
            PNode::Or(ks) => ks.iter().all(|k| leaves(k, out)),
            _ => false,
        }
    }
    let mut ls = Vec::new();
    if !leaves(&plan.root, &mut ls) {
        return None;
    }
    let mut w = vec![0f64; plan.terms.len()];
    for &i in &ls {
        let leaf = &plan.leaves[i];
        let mut held = Vec::new();
        if leaf.weight != crate::Weighting::Bm25 || !any_term(&leaf.node, &mut held) {
            return None;
        }
        // every term the leaf matches by scores for it, positively
        if !held.iter().all(|j| leaf.positive.iter().any(|&(p, x)| p == *j && x > 0.0)) {
            return None;
        }
        for &(j, x) in &leaf.positive {
            if w[j] != 0.0 {
                return None; // in two leaves: the general path adds it twice
            }
            w[j] = x;
        }
    }
    w.iter().all(|&x| folds(x)).then_some(w)
}

/// The tree's bound in block `i` of a window from its leaves' (`node_bound`'s composition).
fn compose(n: &PNode, leaf: &dyn Fn(usize) -> f64) -> f64 {
    match n {
        PNode::Leaf(l) => leaf(*l),
        PNode::And(ks) | PNode::Or(ks) => ks.iter().map(|k| compose(k, leaf)).sum(),
        PNode::Not(k) => compose(k, leaf),
        PNode::DisMax(ks) => ks.iter().map(|k| compose(k, leaf)).fold(0.0, f64::max),
        PNode::Filter(_) | PNode::True => 0.0,
    }
}

impl<const C: bool> Scan<'_, '_, C> {
    /// Whether every row of block `b` sorts strictly after `limit` under `keys`, as far as the
    /// first key tells: the block's best possible first value (its score bound, or its column's
    /// best non-NULL value or NULL where NULLs come first) against `limit`'s.
    fn block_after(&self, b: u32, keys: &[crate::SortKey], limit: &crate::SortTuple, scored: bool, bound: &dyn Fn() -> f64) -> bool {
        match (keys.first(), limit.keys.first()) {
            (Some(crate::SortKey::Score), Some(crate::SortValue::Score(l))) => scored && *l > 0.0 && bound() * (1.0 + 1e-5) < *l as f64,
            (Some(&crate::SortKey::Column { col, desc, nulls_first }), Some(crate::SortValue::Value(l))) => {
                let Some(c) = self.seg.idx.columns.get(col as usize) else { return false };
                if matches!(c.spec.kind, crate::ColumnKind::Range(_)) {
                    return false; // ranges have no block summary: a range sort key prunes nothing
                }
                let s = c.summary(b);
                let best = if (s.nulls > 0 && nulls_first) || s.min == Value::Null { Value::Null } else if desc { s.max } else { s.min };
                crate::cmp_values(&best, l, desc, nulls_first).is_gt()
            }
            _ => false,
        }
    }

    /// Term `j`'s contribution, weight `w`, in row `r` of block `b` (whose terms `cur` holds),
    /// with its field's statistics, computed as the one-leaf path computes it: the weight folded
    /// into the f32 idf (when it is in [2^-20, 2^20], as that path folds boosts), the term in f32.
    /// So every path gives a query the same scores, bit for bit. Other weights multiply in f64.
    fn term_score(&self, j: usize, b: u32, r: u32, fs: &FieldScan, w: f64) -> Option<f64> {
        let t = self.seg.terms[j].as_ref()?;
        let (m, first) = self.cur[j]?;
        if m >> r & 1 == 0 {
            return None;
        }
        let first = if first == UNKNOWN { t.p.first(b) } else { first };
        let tf = t.p.tf(first + (m & ((1u64 << r) - 1)).count_ones() as usize) as f32;
        let norm = fs.st.c0 + fs.st.c1 * fs.fd.dl((b << SHIFT | r) as usize) as f32;
        Some(match folds(w) {
            true => (t.idf * w as f32 * tf * fs.st.k1p1 / (tf + norm)) as f64,
            false => w * (t.idf * tf * fs.st.k1p1 / (tf + norm)) as f64,
        })
    }

    /// The most term `j` can score in block `b`, where `cur` says it is: from its bound byte, or its
    /// largest tf there and the field's shortest row in the block.
    fn term_bound(&self, j: usize, b: u32, fs: &FieldScan) -> f32 {
        let Some(t) = self.seg.terms[j].as_ref() else { return 0.0 };
        let Some((m, first)) = self.cur[j] else { return 0.0 };
        if let Some(byte) = t.p.bound(b) {
            return t.idf * byte.min(fs.cap) as f32 * fs.unit;
        }
        let tf = t.p.block_tf(b, m, first) as f32;
        t.idf * fs.st.k1p1 * tf / (tf + fs.norm[fs.fd.blen[b as usize] as usize])
    }

    /// The spec's composed bound of `n` over block `b`: a leaf's positive-weighted term bounds
    /// (or its constant, if positive), summed under AND, OR and NOT, the max under dis-max.
    fn node_bound(&self, b: u32, n: &PNode, plan: &PredPlan, fields: &[Option<FieldScan>], field_of: &[u16]) -> f64 {
        match n {
            PNode::Leaf(i) => {
                let leaf = &plan.leaves[*i];
                match leaf.weight {
                    crate::Weighting::Constant(c) => c.max(0.0) as f64,
                    _ => {
                        let Some(fs) = fields.get(leaf.field as usize).and_then(Option::as_ref) else { return 0.0 };
                        leaf.positive.iter().filter(|(_, w)| *w > 0.0).map(|&(j, w)| w * self.term_bound(j, b, fs) as f64).sum::<f64>() * (1.0 + 1e-6)
                    }
                }
            }
            PNode::And(ks) | PNode::Or(ks) => ks.iter().map(|k| self.node_bound(b, k, plan, fields, field_of)).sum(),
            PNode::Not(k) => self.node_bound(b, k, plan, fields, field_of),
            PNode::DisMax(ks) => ks.iter().map(|k| self.node_bound(b, k, plan, fields, field_of)).fold(0.0, f64::max),
            PNode::Filter(_) | PNode::True => 0.0,
        }
    }

    /// Whether some leaf under `n` is TRUE for row `r` (after `tri` filled `leaf_tri`).
    fn holds_leaf(&self, r: u32, n: &PNode) -> bool {
        match n {
            PNode::Leaf(i) => self.leaf_tri.borrow()[*i].t >> r & 1 == 1,
            PNode::And(ks) | PNode::Or(ks) | PNode::DisMax(ks) => ks.iter().any(|k| self.holds_leaf(r, k)),
            PNode::Not(k) => self.holds_leaf(r, k),
            PNode::Filter(_) | PNode::True => false,
        }
    }

    /// Keeps row `r`'s contributions (`contributions_of`) under `id`. Cold and out of line, so the
    /// searches that don't ask (all but several-index plans) keep `rank_tree`'s row loop small.
    #[cold]
    #[inline(never)]
    #[allow(clippy::type_complexity)]
    fn record_contributions(&self, c: &mut std::collections::HashMap<u64, Vec<Vec<f64>>>, id: u64, b: u32, r: u32, plan: &PredPlan, fields: &[Option<FieldScan>]) {
        let mut out = Vec::with_capacity(plan.leaves.len());
        self.contributions_of(b, r, plan, fields, &mut out);
        c.insert(id, out);
    }

    /// Row `r`'s contributions, leaf by leaf (`plan.leaves`' order, depth-first): exactly what
    /// `score_node` adds for each TRUE leaf (each term's `w · s`, or the constant), in its order;
    /// empty for a leaf not TRUE.
    fn contributions_of(&self, b: u32, r: u32, plan: &PredPlan, fields: &[Option<FieldScan>], out: &mut Vec<Vec<f64>>) {
        let lt = self.leaf_tri.borrow();
        for (i, leaf) in plan.leaves.iter().enumerate() {
            let mut c = Vec::new();
            if lt[i].t >> r & 1 == 1 {
                match leaf.weight {
                    crate::Weighting::Constant(k) => c.push(k as f64),
                    _ => {
                        if let Some(fs) = fields.get(leaf.field as usize).and_then(Option::as_ref) {
                            c.extend(leaf.positive.iter().filter_map(|&(j, w)| self.term_score(j, b, r, fs, w)));
                        }
                    }
                }
            }
            out.push(c);
        }
    }

    /// Adds row `r`'s contributions under `n` to `acc`, depth-first: every TRUE leaf wherever it
    /// sits (each term `w · s` in f64, or the constant); a dis-max adds the best of its children
    /// that hold a TRUE leaf, each scored into its own accumulator.
    #[allow(clippy::too_many_arguments)]
    fn score_node(&self, b: u32, r: u32, n: &PNode, plan: &PredPlan, fields: &[Option<FieldScan>], field_of: &[u16], acc: &mut f64) {
        match n {
            PNode::Leaf(i) => {
                if self.leaf_tri.borrow()[*i].t >> r & 1 == 0 {
                    return;
                }
                let leaf = &plan.leaves[*i];
                match leaf.weight {
                    crate::Weighting::Constant(c) => *acc += c as f64,
                    _ => {
                        let Some(fs) = fields.get(leaf.field as usize).and_then(Option::as_ref) else { return };
                        for &(j, w) in &leaf.positive {
                            if let Some(s) = self.term_score(j, b, r, fs, w) {
                                *acc += s;
                            }
                        }
                    }
                }
            }
            PNode::And(ks) | PNode::Or(ks) => ks.iter().for_each(|k| self.score_node(b, r, k, plan, fields, field_of, acc)),
            PNode::Not(k) => self.score_node(b, r, k, plan, fields, field_of, acc),
            PNode::DisMax(ks) => {
                let best = ks
                    .iter()
                    .filter(|k| self.holds_leaf(r, k))
                    .map(|k| {
                        let mut a = 0.0;
                        self.score_node(b, r, k, plan, fields, field_of, &mut a);
                        a
                    })
                    .reduce(f64::max);
                if let Some(best) = best {
                    *acc += best;
                }
            }
            PNode::Filter(_) | PNode::True => {}
        }
    }
}
