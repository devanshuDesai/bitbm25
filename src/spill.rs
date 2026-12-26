//! Aggregates past their budget (`Search::aggregate_spilling`). What is written is where the rows
//! stand: 8 bytes a row, its FILTERs' results and its score. No state is ever written, so nothing is
//! decoded or merged. The rows go to tapes by their group key's hash, and `agg::Groups`, which
//! aggregates in memory, runs over one tape at a time.
//!
//! A tape whose groups pass the budget is split again, with another seed, and the rows of its
//! largest group so far get a tape of their own: every split leaves fewer groups in each tape, so
//! splitting ends whatever the hash does. A tape known to hold one group is split by aggregate
//! instead (`Spiller::one_group`). The states of one size (counts, sums, extremes) are made in one
//! pass, and in the same pass the values of each DISTINCT and facet are gathered, where 8 bytes hold
//! one: past their memory the values themselves are written, by their hash (`Coded`). Of other values
//! a DISTINCT or a facet is a GROUP BY of its own. A percentile or a collect
//! is split by ranges of values about sampled ones: what equals a sampled value leaves the ranges,
//! so they too get smaller at every split.
//!
//! One output row is always made whole in memory, whatever the budget, with the states of one size it
//! is made from, and so is what one row of the table holds. Everything else is within the budget:
//! what a pass keeps to read by is a share of it, never of a meter without a limit.

use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::hash::BuildHasher;
use std::io;
use std::ops::Range;

use crate::agg::{self, Acc, Agg, AggOutput, AggState, Cx, Finished, Group, GroupKey, Groups, Item, KeyIn, Made};
use crate::aggregate::{id_range, place, Asked, Asking, Overflow, Rows};
use crate::flat::{hash_words, one_word, value_of, Flat, Mix};
use crate::meter::{buffer_of, held, refused, reserved, Meter};
use crate::scan::Sink;
use crate::{bad_input, seg, views, ColumnKind, Latch, Search, SegView, SortKey, SortValue, Value, Visibility};

/// One of a host's temporary files (`Tapes`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TapeId(pub u32);

/// Temporary files written once from start to end, then read from start to end. In Postgres they
/// are logtape.c's.
///
/// The tapes of one pass are written side by side: from the first one's `create` on, none is rewound for
/// the first time before the last one is written. So a host can keep each pass's in a file, which goes
/// with the last of them that is closed.
///
/// Whatever a call returns or unwinds with, the engine leaves its open tapes as they are: it calls
/// `close` only where a tape's use ends, never from a destructor. A host whose aggregate failed, or
/// stopped before its last group, drops the tapes itself.
pub trait Tapes {
    /// The most bytes one tape takes while it is written, and while it is read: its buffer, and what
    /// goes with that.
    fn buffer(&self) -> usize;
    /// The most bytes the tapes hold beside that from now until this is asked again (a list of free
    /// blocks, say). It is asked before a pass over the rows makes, writes or reads a tape.
    fn held(&self) -> usize {
        0
    }
    fn create(&mut self) -> io::Result<TapeId>;
    fn write(&mut self, t: TapeId, bytes: &[u8]) -> io::Result<()>;
    /// Ends the writing of `t`, whose buffer is freed. The next read is from its start. With `keep`
    /// it can be read more than once: `rewind` again starts it over. Without, what is read is gone.
    fn rewind(&mut self, t: TapeId, keep: bool) -> io::Result<()>;
    /// The next bytes of `t`: as many as `buf` holds, fewer only at its end.
    fn read(&mut self, t: TapeId, buf: &mut [u8]) -> io::Result<usize>;
    fn close(&mut self, t: TapeId);
}

/// What `Search::aggregate_spilling` made of its rows.
pub enum Aggregated {
    /// The groups and their output fit the budget: what `Search::aggregate_by` returns.
    Whole(AggOutput),
    /// They didn't. Every row's visibility has been settled, and no group has been made yet.
    Parts(AggParts),
}

/// Groups made one at a time, each as it is asked for (`next_group`): those of an aggregate that
/// didn't fit its budget. They aren't subtracted from (`AggOutput::subtract`).
pub struct AggParts {
    search: Search,
    budget: usize,
    format: Format,
    run: Run,
    made: Option<Made>, // the groups in memory now
    top: Vec<usize>, // per aggregate, the buckets of a facet to make
    spilled: Option<Spilled>,
}

/// What an aggregate wrote and held, for a host's report.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Spilled {
    /// Tapes read into memory so far.
    pub batches: u64,
    /// How often rows were split at most: 1 when every tape of the first split fitted.
    pub levels: u32,
    /// The bytes written.
    pub written: u64,
    /// The most memory charged at once.
    pub peak: usize,
}

impl AggParts {
    /// The next group. Without `Spilled` they come sorted, as `AggOutput`'s; else in no order.
    /// `tapes` are those `aggregate_spilling` was given. After an error there is no next group.
    pub fn next_group(&mut self, tapes: &mut dyn Tapes) -> io::Result<Option<Group>> {
        self.make(tapes).inspect_err(|_| (self.made, self.run.tapes) = (None, Vec::new()))
    }

    fn make(&mut self, tapes: &mut dyn Tapes) -> io::Result<Option<Group>> {
        loop {
            if let Some(g) = self.made.as_mut().and_then(|m| m.next()) {
                let mut g = g?;
                g.states.iter_mut().zip(&self.top).for_each(|(s, &n)| keep_top(s, n));
                return Ok(Some(g));
            }
            self.made = None; // its memory goes before the next tape is read
            let Some(spilled) = &mut self.spilled else { return Ok(None) };
            let (views, latch) = (views(&self.search.parts), self.search.latch());
            let mut s = Spiller { search: &self.search, views: &views, latch: &latch, budget: self.budget, format: &self.format, top: &self.top, tapes: RefCell::new(tapes), spilled, beside: 0 };
            self.made = s.next(&mut self.run)?;
            if self.made.is_none() {
                return Ok(None);
            }
        }
    }

    /// Makes only the first `n` buckets of aggregate `i`, a facet, and the NULLs': `AggState::others`
    /// counts the rows of the rest. Set before the first group.
    pub fn facet_top(&mut self, i: usize, n: usize) {
        self.top[i] = n;
    }

    /// What was written and held so far. None when nothing was written: the groups fitted, and only
    /// their output didn't.
    pub fn spilled(&self) -> Option<Spilled> {
        self.spilled
    }
}

impl Search {
    /// `aggregate_by`, for an aggregate that may pass its budget: then the rows go to `tapes`, and
    /// the groups are made from them, a tape at a time, within the budget. No answer changes, and
    /// one that fits writes nothing. Once something is written, a budget of less than 16 KiB, or
    /// than sixteen tapes' buffers and twice what the tapes hold beside them, is taken as that much.
    ///
    /// Every row's visibility is settled when this returns, so a host whose table changes meanwhile
    /// checks that then, before it takes the first group.
    pub fn aggregate_spilling(&self, aggs: &[Agg], keys: &[GroupKey], budget_bytes: usize, vis: &mut impl Visibility, tapes: &mut dyn Tapes) -> io::Result<Aggregated> {
        self.searched();
        let asked = self.asked(aggs, keys)?;
        let format = Format { filters: asked.preds.len(), score: aggs.iter().any(agg::orders_by_score), element: false };
        let parts = |asked, budget, made, tapes, spilled| Aggregated::Parts(AggParts { search: self.clone(), budget, format, run: Run { asked, take: Take::Rows, tapes }, made, top: vec![usize::MAX; aggs.len()], spilled });
        let mut over = None;
        match self.grouped(&asked, budget_bytes, vis, &mut over) {
            Ok(Finished::Whole(out)) => Ok(Aggregated::Whole(out)),
            Ok(Finished::Each { groups, .. }) => Ok(parts(asked, budget_bytes, Some(groups), Vec::new(), None)),
            Err(e) => match over {
                Some(over) => {
                    let budget = budget_bytes.max(16 << 10).max(16 * tapes.buffer() + 2 * tapes.held());
                    let (made, spilled) = self.partition(&asked, format, budget, vis, tapes, over)?;
                    match made.is_empty() {
                        // no row: what a run without one gives
                        true => match Groups::new(asked.aggs, &|_| 0, !keys.is_empty(), Cx::new(Meter::unlimited())).finish(&|_, _, _| Value::Null)? {
                            Finished::Whole(out) => Ok(Aggregated::Whole(out)),
                            Finished::Each { .. } => unreachable!("no budget"),
                        },
                        false => Ok(parts(asked, budget, None, made, Some(spilled))),
                    }
                }
                None => Err(e),
            },
        }
    }

    /// Writes every matching row `vis` shows to a tape by its key's hash. Holds nothing that grows
    /// with the table.
    fn partition(&self, asked: &Asked, format: Format, budget: usize, vis: &mut impl Visibility, tapes: &mut dyn Tapes, over: Overflow) -> io::Result<(Vec<Tape>, Spilled)> {
        let views = views(&self.parts);
        let seg_of = |idx: &seg::Index| place(&views, idx);
        let latch = self.latch();
        let mut spilled = Spilled { levels: 1, peak: over.peak, ..Default::default() };
        let mut m = Meter::beside(budget, tapes.held())?;
        let tapes = &RefCell::new(tapes);
        let words = 16 + 8 * asked.preds.len(); // a block's on the tape `filter_blocks` makes
        let mut filtered = match asked.preds.is_empty() {
            true => None,
            false => match self.filter_blocks(asked, &views, tapes, &latch, &mut spilled, &mut m)? {
                Some(t) => Some(Reader::new(t, words, &**tapes.borrow(), &mut m)?),
                None => return Ok((Vec::new(), spilled)),
            },
        };
        m.beside_now(tapes.borrow().held())?;
        let keyed = !asked.keys.is_empty();
        let n = if keyed { fan(over.share, &m, &**tapes.borrow()) } else { 1 };
        // without a key every row is of the one group, whose tape is the last
        let mut to = Split { outs: Outs::new(n + keyed as usize, format.size(), &**tapes.borrow(), &mut m)?, hasher: Default::default(), words: asked.words.as_ref().map(|_| Mix::new()), tapes: n, largest: over.largest };
        let mut rows = Rows::new(&views, asked, &mut m)?;
        rows.split_by(&mut to.largest, &m);
        // the rows to ask about, and their records: as many as a sixteenth of the budget holds
        let size = format.size();
        let most = (m.share(16) / (size + std::mem::size_of::<(u64, u32)>())).clamp(64, u32::MAX as usize);
        let (mut ids, mut recs): (Vec<(u64, u32)>, Vec<u8>) = (Vec::new(), Vec::new());
        let everything = vis.sees_everything();
        let mut asking = Asking::new(if everything { 1 } else { most }, &mut m)?;
        let mut put = |rows: &mut Rows, rec: &[u8], m: &mut Meter| -> io::Result<()> {
            let tapes = &mut **tapes.borrow_mut();
            match keyed {
                true => to.put(rows.key_bytes(Format::part(rec), Format::row(rec) as usize, m)?, rec, &[], tapes),
                false => to.outs.put(0, rec, &[], tapes),
            }
        };
        // the rows of `ids` that are visible, in the order the visit met them
        let mut ask = |ids: &mut Vec<(u64, u32)>, recs: &mut Vec<u8>, rows: &mut Rows, m: &mut Meter, vis: &mut _, put: &mut dyn FnMut(&mut Rows, &[u8], &mut Meter) -> io::Result<()>| -> io::Result<()> {
            ids.sort_unstable();
            let (mut seen, mut at) = (0, 0);
            while at < ids.len() {
                latch.check()?;
                let end = ids.len().min(at + asking.chunk);
                for (i, &yes) in (at..end).zip(asking.visible(ids[at..end].iter().map(|x| x.0), vis)?) {
                    if yes {
                        ids[seen].1 = ids[i].1;
                        seen += 1;
                    }
                }
                at = end;
            }
            ids.truncate(seen);
            ids.sort_unstable_by_key(|x| x.1);
            rows.by_row();
            for &(_, i) in ids.iter() {
                put(rows, &recs[i as usize * size..(i as usize + 1) * size], m)?;
            }
            ids.clear();
            recs.clear();
            Ok(())
        };
        let mut rec = vec![0u8; size];
        // one block: its matching rows, for each FILTER those it holds for, and the rows' scores
        let mut block = |part: usize, b: u32, mask: u64, holds: &[u8], scores: &[f32; 64]| -> io::Result<()> {
            latch.check()?;
            let idx = views[part].0;
            let (lo, hi) = id_range(idx, b, mask);
            let sure = everything || vis.all_visible(lo..=hi);
            if sure {
                rows.unpack(part, b, mask);
            }
            rec[..4].copy_from_slice(&(part as u32).to_ne_bytes());
            let mut left = mask;
            while left != 0 {
                let r = left.trailing_zeros();
                left &= left - 1;
                rec[4..8].copy_from_slice(&(b << seg::SHIFT | r).to_ne_bytes());
                for (word, holds) in rec[8..].chunks_exact_mut(4).zip(holds.chunks(32 * 8)) {
                    let bits = holds.chunks_exact(8).rev().fold(0u32, |w, h| w << 1 | (u64::from_ne_bytes(h.try_into().expect("8 bytes")) >> r & 1) as u32);
                    word.copy_from_slice(&bits.to_ne_bytes());
                }
                if format.score {
                    rec[size - 4..].copy_from_slice(&scores[r as usize].to_ne_bytes());
                }
                if sure {
                    put(&mut rows, &rec, &mut m)?;
                    continue;
                }
                if ids.len() == most {
                    ask(&mut ids, &mut recs, &mut rows, &mut m, vis, &mut put)?;
                }
                let at = ids.len() as u32;
                m.push(&mut ids, (idx.id((b << seg::SHIFT | r) as usize), at))?;
                m.room(&mut recs, size)?;
                recs.extend_from_slice(&rec);
            }
            Ok(())
        };
        let failed: RefCell<Option<io::Error>> = Default::default();
        let stop = || latch.stopped() || failed.borrow().is_some();
        let (mut last, none) = (None, [0f32; 64]);
        let mut next = |at: (usize, u32), f: &mut dyn FnMut() -> io::Result<()>| {
            if failed.borrow().is_none() {
                ascends(&mut last, at);
                *failed.borrow_mut() = f().err();
            }
        };
        match (&mut filtered, format.score) {
            (None, false) => self.visit(&views, &mut Sink::Blocks(&mut |idx, b, m| next((seg_of(idx), b), &mut || block(seg_of(idx), b, m, &[], &none))), &stop)?,
            (None, true) => self.scored(&views, &stop, &mut |idx, b, m, scores| next((seg_of(idx), b), &mut || block(seg_of(idx), b, m, &[], scores)))?,
            (Some(r), false) => {
                while let Some(x) = r.current(tapes, &latch)? {
                    let ((part, b), mask) = Blocks::of(x);
                    block(part, b, mask, &x[16..], &none)?;
                    r.advance();
                }
            }
            // (the visit that scores the rows meets the blocks the tape has)
            (Some(r), true) => self.scored(&views, &stop, &mut |idx, b, m, scores| {
                next((seg_of(idx), b), &mut || {
                    let x = r.current(tapes, &latch)?.unwrap_or(&[]);
                    assert!(x.len() == words && Blocks::of(x) == ((seg_of(idx), b), m), "a visit met other rows than the one before it");
                    block(seg_of(idx), b, m, &x[16..], scores)?;
                    r.advance();
                    Ok(())
                })
            })?,
        }
        if let Some(e) = failed.take() {
            return Err(e);
        }
        latch.after()?;
        if let Some(r) = &mut filtered {
            assert!(r.current(tapes, &latch)?.is_none(), "a visit met fewer rows than the one before it");
            tapes.borrow_mut().close(r.tape);
        }
        ask(&mut ids, &mut recs, &mut rows, &mut m, vis, &mut put)?;
        spilled.peak = spilled.peak.max(m.peak());
        let made = to.outs.finish(true, &mut **tapes.borrow_mut(), &mut spilled, &mut m)?;
        let mut waiting = reserved(made.len())?;
        waiting.extend((0..).zip(made).filter_map(|(i, t)| t.map(|(id, rows)| Tape { id, rows, level: 1, one: i == n || !keyed, element: false, shared: false })));
        Ok((waiting, spilled))
    }

    /// A tape of every block with matches, in order: its part, its number, its matching rows, and
    /// for each FILTER of `asked` those it holds for. Each FILTER's own visit reads the tape made so
    /// far beside it and writes it again with its rows, so two tapes are open however many FILTERs
    /// there are. None without a match.
    fn filter_blocks(&self, asked: &Asked, views: &[SegView], tapes: &RefCell<&mut dyn Tapes>, latch: &Latch, spilled: &mut Spilled, m: &mut Meter) -> io::Result<Option<(TapeId, u64)>> {
        let seg_of = |idx: &seg::Index| place(views, idx);
        let failed: RefCell<Option<io::Error>> = Default::default();
        let stop = || latch.stopped() || failed.borrow().is_some();
        let mut made: Option<(TapeId, u64)> = None;
        for (i, p) in std::iter::once(None).chain(asked.preds.iter().map(Some)).enumerate() {
            let size = 8 + 8 * i; // a block's, before this visit's rows
            m.beside_now(tapes.borrow().held())?;
            let mut outs = Outs::new(1, size + 8, &**tapes.borrow(), m)?;
            let mut before = made.map(|t| Reader::new(t, size, &**tapes.borrow(), m)).transpose()?;
            let mut last = None;
            // what stands before block `at` holds no row for this FILTER
            let mut block = |at: (usize, u32), rows: u64| -> io::Result<()> {
                latch.check()?;
                ascends(&mut last, at);
                let Some(r) = &mut before else {
                    if rows == 0 {
                        return Ok(()); // (candidates, and none of them matches: `scored` leaves it out)
                    }
                    let place = (at.0 as u64) << 32 | at.1 as u64;
                    return outs.put(0, &place.to_ne_bytes(), &rows.to_ne_bytes(), &mut **tapes.borrow_mut());
                };
                while let Some(x) = r.current(tapes, latch)? {
                    let (block, mask) = Blocks::of(x);
                    if block > at {
                        break;
                    }
                    let holds = if block == at { rows & mask } else { 0 };
                    outs.put(0, x, &holds.to_ne_bytes(), &mut **tapes.borrow_mut())?;
                    r.advance();
                }
                Ok(())
            };
            let mut sink = |idx: &seg::Index, b: u32, rows: u64| {
                if failed.borrow().is_none() {
                    *failed.borrow_mut() = block((seg_of(idx), b), rows).err();
                }
            };
            match p {
                None => self.visit(views, &mut Sink::Blocks(&mut sink), &stop)?,
                Some(p) => self.filter_search(p)?.visit(views, &mut Sink::Blocks(&mut sink), &stop)?,
            }
            if let Some(e) = failed.take() {
                return Err(e);
            }
            latch.after()?;
            if made.is_some() {
                block((usize::MAX, u32::MAX), 0)?; // the blocks after this visit's last
            }
            if let Some(r) = before {
                tapes.borrow_mut().close(r.tape);
                m.give(r.charged);
            }
            match outs.finish(false, &mut **tapes.borrow_mut(), spilled, m)?.pop().flatten() {
                Some(t) => made = Some(t),
                None => return Ok(None),
            }
        }
        Ok(made)
    }
}

/// A record of `Search::filter_blocks`.
struct Blocks;

impl Blocks {
    /// Its part and block, and the block's matching rows.
    fn of(x: &[u8]) -> ((usize, u32), u64) {
        let word = |i: usize| u64::from_ne_bytes(x[8 * i..8 * i + 8].try_into().expect("8 bytes"));
        (((word(0) >> 32) as usize, word(0) as u32), word(1))
    }
}

/// Panics unless `at` comes after `last`: visits of one search's parts are read side by side.
fn ascends(last: &mut Option<(usize, u32)>, at: (usize, u32)) {
    assert!(last.is_none_or(|l| l < at), "a visit met block {at:?} after {last:?}");
    *last = Some(at);
}

/// The most tapes a split writes, as nodeAgg.c's (`HASHAGG_MAX_PARTITIONS`).
const MAX_TAPES: usize = 1024;

/// How a row stands on a tape, in native byte order: its part and its row there, 4 bytes each; a bit
/// for each distinct FILTER, whether it holds, in 4-byte words; its score, if a collect orders by it.
/// On the tapes of an array facet's values each also has the element's place in the array.
#[derive(Clone, Copy)]
struct Format {
    filters: usize,
    score: bool,
    element: bool,
}

impl Format {
    fn size(&self) -> usize {
        8 + 4 * (self.filters.div_ceil(32) + self.score as usize + self.element as usize)
    }

    fn word(rec: &[u8], i: usize) -> u32 {
        u32::from_ne_bytes(rec[4 * i..4 * i + 4].try_into().expect("4 bytes"))
    }

    fn part(rec: &[u8]) -> usize {
        Format::word(rec, 0) as usize
    }

    fn row(rec: &[u8]) -> u32 {
        Format::word(rec, 1)
    }

    /// Whether every one of `filters` holds.
    fn holds(rec: &[u8], filters: &[usize]) -> bool {
        filters.iter().all(|&f| Format::word(rec, 2 + f / 32) >> (f % 32) & 1 == 1)
    }

    fn score(&self, rec: &[u8]) -> f32 {
        match self.score {
            true => f32::from_bits(Format::word(rec, 2 + self.filters.div_ceil(32))),
            false => 0.0,
        }
    }

    fn element(&self, rec: &[u8]) -> Option<u32> {
        self.element.then(|| Format::word(rec, self.size() / 4 - 1))
    }
}

/// A tape of rows, waiting.
#[derive(Clone, Copy)]
struct Tape {
    id: TapeId,
    rows: u64,
    level: u32,    // the splits it has been through
    one: bool,     // known to hold one group
    element: bool, // its rows name an element each
    shared: bool,  // read by others too, one of which closes it
}

/// Groups over tapes: what is asked, which rows it takes, and the tapes left.
struct Run {
    asked: Asked,
    take: Take,
    tapes: Vec<Tape>, // the last is read first
}

/// Which of a tape's rows a run takes, and by what key.
enum Take {
    /// Every row, by the keys asked for.
    Rows,
    /// The rows these FILTERs hold for, by their value in this column, or by each distinct non-NULL
    /// element of the array there (a NULL array's NULL).
    Values { filters: Vec<usize>, elements: Option<u16> },
}

/// Tapes being written, a row at a time.
struct Outs {
    outs: Vec<Out>,
    size: usize, // a row's bytes
    charged: usize,
}

struct Out {
    tape: Option<TapeId>, // made with its first row
    rows: u64,
    stage: Vec<u8>,
}

/// The bytes a tape's rows are gathered in before a call writes them: an eighth of its buffer.
fn stage(tapes: &dyn Tapes) -> usize {
    (tapes.buffer() / 8).max(64)
}

/// The bytes one open tape takes.
fn open_bytes(tapes: &dyn Tapes) -> usize {
    tapes.buffer() + stage(tapes)
}

impl Outs {
    /// `n` tapes for rows of `size` bytes.
    fn new(n: usize, size: usize, tapes: &dyn Tapes, m: &mut Meter) -> io::Result<Outs> {
        let (stage, before) = (stage(tapes).max(size), m.used());
        let mut outs = m.exact(n)?;
        m.take(n * tapes.buffer())?;
        for _ in 0..n {
            outs.push(Out { tape: None, rows: 0, stage: m.exact(stage)? });
        }
        Ok(Outs { outs, size, charged: m.used() - before })
    }

    /// The row whose record is `rec` and then `more`, onto tape `i`.
    fn put(&mut self, i: usize, rec: &[u8], more: &[u8], tapes: &mut dyn Tapes) -> io::Result<()> {
        debug_assert_eq!(rec.len() + more.len(), self.size);
        let o = &mut self.outs[i];
        if o.stage.len() + self.size > o.stage.capacity() {
            o.flush(tapes)?;
        }
        o.stage.extend_from_slice(rec);
        o.stage.extend_from_slice(more);
        o.rows += 1;
        Ok(())
    }

    /// Writes what is gathered of every tape's rows.
    fn flush(&mut self, tapes: &mut dyn Tapes) -> io::Result<()> {
        self.outs.iter_mut().filter(|o| !o.stage.is_empty()).try_for_each(|o| o.flush(tapes))
    }

    /// Ends the writing: each tape and its rows, None for one that got no row.
    fn finish(mut self, keep: bool, tapes: &mut dyn Tapes, spilled: &mut Spilled, m: &mut Meter) -> io::Result<Vec<Option<(TapeId, u64)>>> {
        let mut out = reserved(self.outs.len())?;
        self.flush(tapes)?;
        for o in &self.outs {
            if let Some(t) = o.tape {
                tapes.rewind(t, keep)?;
            }
            spilled.written += o.rows * self.size as u64;
            out.push(o.tape.map(|t| (t, o.rows)));
        }
        m.give(self.charged);
        Ok(out)
    }
}

impl Out {
    fn flush(&mut self, tapes: &mut dyn Tapes) -> io::Result<()> {
        let t = match self.tape {
            Some(t) => t,
            None => *self.tape.insert(tapes.create()?),
        };
        tapes.write(t, &self.stage)?;
        self.stage.clear();
        Ok(())
    }
}

/// A tape being read, a buffer of records at a time.
struct Reader {
    tape: TapeId,
    size: usize, // a record's bytes
    buf: Vec<u8>,
    at: usize,
    rows: u64, // read so far
    all: u64,  // and in all
    charged: usize,
}

impl Reader {
    /// `tape`, of `all` records of `size` bytes.
    fn new((tape, all): (TapeId, u64), size: usize, tapes: &dyn Tapes, m: &mut Meter) -> io::Result<Reader> {
        let before = m.used();
        m.take(tapes.buffer())?;
        // half the tape's buffer a call
        let buf = m.exact((tapes.buffer() / 2 / size).max(1) * size)?;
        Ok(Reader { tape, size, buf, at: 0, rows: 0, all, charged: m.used() - before })
    }

    /// The record at hand, None at the tape's end, where every record written has been read.
    fn current(&mut self, tapes: &RefCell<&mut dyn Tapes>, latch: &Latch) -> io::Result<Option<&[u8]>> {
        if self.at == self.buf.len() {
            latch.check()?;
            let full = self.buf.capacity() / self.size * self.size;
            self.buf.resize(full, 0);
            let n = tapes.borrow_mut().read(self.tape, &mut self.buf)?;
            if n % self.size != 0 || (n == 0 && self.rows != self.all) {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, format!("a temporary file ends after {} of its {} rows", self.rows, self.all)));
            }
            self.buf.truncate(n);
            self.at = 0;
        }
        Ok(self.buf.get(self.at..self.at + self.size))
    }

    fn advance(&mut self) {
        self.at += self.size;
        self.rows += 1;
    }

    /// The next rows of one block, ascending, as far as they are at hand: the part, the block, its
    /// rows as a mask, and where their records are in `buf`.
    fn block(&mut self, tapes: &RefCell<&mut dyn Tapes>, latch: &Latch) -> io::Result<Option<(usize, u32, u64, Range<usize>)>> {
        let Some(rec) = self.current(tapes, latch)? else { return Ok(None) };
        let (part, b, from) = (Format::part(rec), Format::row(rec) >> seg::SHIFT, self.at);
        let mut m = 0u64;
        while let Some(rec) = self.buf.get(self.at..self.at + self.size) {
            let bit = 1u64 << (Format::row(rec) & 63);
            if (Format::part(rec), Format::row(rec) >> seg::SHIFT) != (part, b) || bit <= m {
                break; // another block, or a row before the last or again (an array's elements)
            }
            m |= bit;
            self.advance();
        }
        Ok(Some((part, b, m, from..self.at)))
    }
}

/// Where a split's rows go: by their key's hash, or, for the largest group's, to a tape of its own.
struct Split {
    outs: Outs,
    hasher: std::collections::hash_map::RandomState,
    words: Option<Mix>, // the hasher of keys that are words
    tapes: usize, // the largest group's is one more
    largest: Option<Vec<u8>>,
}

impl Split {
    fn put(&mut self, key: &[u8], rec: &[u8], more: &[u8], tapes: &mut dyn Tapes) -> io::Result<()> {
        let i = match &self.largest {
            Some(k) if k[..] == *key => self.tapes,
            // the hash's top bits
            _ => (self.words.map_or_else(|| self.hasher.hash_one(key), |mix| hash_words(mix, key)) as u128 * self.tapes as u128 >> 64) as usize,
        };
        self.outs.put(i, rec, more, tapes)
    }
}

/// Reads tapes back into groups, within the budget.
struct Spiller<'a> {
    search: &'a Search,
    views: &'a [SegView<'a>],
    latch: &'a Latch<'a>,
    budget: usize,
    format: &'a Format,
    top: &'a [usize],
    tapes: RefCell<&'a mut dyn Tapes>,
    spilled: &'a mut Spilled,
    beside: usize, // held by the runs this one is part of
}

/// What came of reading a tape into memory.
enum Loaded {
    Groups(Groups),
    /// They pass the budget: after `rows` rows, and the key of the group with the most of them.
    Over { rows: u64, largest: Vec<u8> },
}

/// One of a tape's rows as its run takes it.
struct Taken<'r> {
    rec: &'r [u8],
    part: usize,
    row: usize,
    element: Option<(u32, &'r Value<'static>)>, // an array's: its place there, and it
}

/// The distinct non-NULL elements of array `v`, each with its place; a NULL array's NULL.
fn elements(v: Value<'static>) -> Vec<(u32, Value<'static>)> {
    match v {
        Value::Null => vec![(u32::MAX, Value::Null)],
        Value::Multi(els) => {
            let mut seen = std::collections::HashSet::new();
            (0..).zip(els.into_owned()).filter(|(_, v)| *v != Value::Null && seen.insert(agg::canon(v))).collect()
        }
        v => vec![(0, v)],
    }
}

impl Spiller<'_> {
    /// A meter for the next tape, whose limit is the budget: what `waiting` bytes say of the tapes
    /// waiting is charged already.
    fn meter(&self, waiting: usize) -> io::Result<Meter> {
        Meter::beside(self.budget, self.beside + waiting + self.tapes.borrow().held())
    }

    fn format_of(&self, tape: &Tape) -> Format {
        Format { element: tape.element, ..*self.format }
    }

    /// `tape` from its start.
    fn read(&self, tape: &Tape, m: &mut Meter) -> io::Result<Reader> {
        self.tapes.borrow_mut().rewind(tape.id, true)?;
        Reader::new((tape.id, tape.rows), self.format_of(tape).size(), &**self.tapes.borrow(), m)
    }

    /// `tape` was read as far as it is needed: it is closed, or for its other readers only its
    /// buffer goes.
    fn done(&self, tape: &Tape) -> io::Result<()> {
        let mut tapes = self.tapes.borrow_mut();
        match tape.shared {
            true => tapes.rewind(tape.id, true)?,
            false => tapes.close(tape.id),
        }
        Ok(())
    }

    /// How many tapes to split into, when a `share` of the rows filled the budget: 1.5 times as many
    /// as that asks for (nodeAgg.c's `HASHAGG_PARTITION_FACTOR`), a power of two from 4 to
    /// `MAX_TAPES`. A quarter of what `m` has to share holds their buffers and one more's, so there
    /// may be fewer, but at least 2. Any number gives the same groups.
    fn fan(&self, share: f64, m: &Meter) -> usize {
        fan(share, m, &**self.tapes.borrow())
    }

    /// The next groups of `run`, read from as many tapes as it takes to find a tape that fits.
    fn next(&mut self, run: &mut Run) -> io::Result<Option<Made>> {
        while let Some(tape) = run.tapes.pop() {
            // (one group is made in one pass, whether it would fit or not, where it needs no other; in words it
            // fits but for thousands of aggregates)
            let one = tape.one && run.asked.words.is_none() && run.asked.aggs.iter().all(|a| self.code(a).is_some() || agg::sized(a) == *a);
            let loaded = if one { None } else { Some(self.load(run, &tape)?) };
            let made: Made = match loaded {
                Some(Loaded::Groups(g)) => g.made(),
                Some(Loaded::Over { rows, largest }) if !tape.one => {
                    self.split(run, &tape, rows, largest)?;
                    continue;
                }
                _ => Box::new(std::iter::once(Ok(self.one_group(run, &tape)?))),
            };
            self.done(&tape)?;
            return Ok(Some(made));
        }
        Ok(None)
    }

    /// Calls `f` with each of `tape`'s rows that `run` takes, an array's once for each element.
    fn each(&self, run: &Run, tape: &Tape, r: &mut Reader, rows: &mut Rows, f: &mut dyn FnMut(&mut Rows, Taken) -> io::Result<()>) -> io::Result<()> {
        let format = self.format_of(tape);
        let (mut at, mut els) = (None, Vec::new()); // the row last read of an array column, and its elements
        while let Some((part, b, m, recs)) = r.block(&self.tapes, self.latch)? {
            rows.unpack(part, b, m);
            for rec in r.buf[recs].chunks_exact(format.size()) {
                let row = Format::row(rec) as usize;
                let (filters, col) = match &run.take {
                    Take::Rows => (&[][..], None),
                    Take::Values { filters, elements } => (&filters[..], *elements),
                };
                if !Format::holds(rec, filters) {
                    continue;
                }
                let Some(col) = col else {
                    f(rows, Taken { rec, part, row, element: None })?;
                    continue;
                };
                if at != Some((part, row)) {
                    (at, els) = (Some((part, row)), elements(rows.value(part, row, col)));
                }
                match format.element(rec) {
                    None => els.iter().try_for_each(|(i, v)| f(rows, Taken { rec, part, row, element: Some((*i, v)) }))?,
                    Some(i) => {
                        let k = els.binary_search_by_key(&i, |e| e.0).map_err(|_| bad_input("a temporary file names an element its row lacks"))?;
                        f(rows, Taken { rec, part, row, element: Some((i, &els[k].1)) })?
                    }
                }
            }
        }
        Ok(())
    }

    /// `tape`'s groups, if they fit the budget.
    fn load(&mut self, run: &Run, tape: &Tape) -> io::Result<Loaded> {
        self.spilled.batches += 1;
        let format = self.format_of(tape);
        let mut m = self.meter(std::mem::size_of_val(&run.tapes[..]))?;
        let mut r = self.read(tape, &mut m)?;
        let mut rows = Rows::new(self.views, &run.asked, &mut m)?;
        let mut groups = Groups::new(run.asked.aggs.clone(), &|c| self.search.scale_of(c), !run.asked.keys.is_empty(), Cx::new(m));
        groups.flat = run.asked.words.clone().map(|plan| Box::new(Flat::new(plan, self.search.parts.clone(), &groups.cx.meter)));
        let (mut key, mut first) = (Vec::with_capacity(1), Vec::new());
        let read = self.each(run, tape, &mut r, &mut rows, &mut |rows, t| {
            let holds = |i: usize| Format::holds(t.rec, &run.asked.per_agg[i]);
            let added = match t.element {
                None if run.asked.words.is_some() => rows.add_words(&mut groups, t.part, t.row, &holds),
                None => rows.add(&mut groups, t.part, t.row, &holds, &|_| format.score(t.rec)),
                Some((_, v)) => {
                    key.push(agg::copied(v)?);
                    let id = self.views[t.part].0.id(t.row);
                    groups.add(id, t.part as u32, KeyIn::Values(&mut key), &|_| Value::Null, &|_| true, &|_| 0.0, &|_, _| None)
                }
            };
            if added.is_err() && groups.is_empty() {
                // not one group fits: this row's is the largest
                match run.asked.words {
                    Some(_) => first = rows.whole_key(t.part, t.row),
                    None => key_of(rows, &t, &mut first, &mut groups.cx.meter)?,
                }
            }
            added
        });
        let decode = |part: u32, col: u16, k: u64| self.views[part as usize].0.columns.get(col as usize).map_or(Value::Null, |c| c.dict_value(k));
        let read = read.and_then(|_| groups.settle(&decode));
        self.spilled.peak = self.spilled.peak.max(groups.cx.meter.peak());
        match read {
            Ok(()) => Ok(Loaded::Groups(groups)),
            Err(e) if agg::is_over(&e) => Ok(Loaded::Over { rows: r.rows, largest: groups.largest().unwrap_or(first) }),
            Err(e) => Err(e),
        }
    }

    /// Splits `tape`, whose groups passed the budget after `read` rows, into `run`'s tapes.
    fn split(&mut self, run: &mut Run, tape: &Tape, read: u64, largest: Vec<u8>) -> io::Result<()> {
        let mut m = self.meter(std::mem::size_of_val(&run.tapes[..]))?;
        let n = self.fan(read as f64 / tape.rows as f64, &m);
        let element = matches!(run.take, Take::Values { elements: Some(_), .. });
        let size = Format { element, ..*self.format }.size();
        let mut to = Split { outs: Outs::new(n + 1, size, &**self.tapes.borrow(), &mut m)?, hasher: Default::default(), words: run.asked.words.as_ref().map(|_| Mix::new()), tapes: n, largest: Some(largest) };
        let mut r = self.read(tape, &mut m)?;
        let mut rows = Rows::new(self.views, &run.asked, &mut m)?;
        rows.split_by(&mut to.largest, &m);
        let mut key = Vec::new();
        self.each(run, tape, &mut r, &mut rows, &mut |rows, t| {
            key_of(rows, &t, &mut key, &mut m)?;
            let place = t.element.filter(|_| !tape.element).map(|e| e.0.to_ne_bytes());
            to.put(&key, t.rec, place.as_ref().map_or(&[], |p| &p[..]), &mut **self.tapes.borrow_mut())
        })?;
        self.done(tape)?;
        m.give(r.charged);
        let made = to.outs.finish(true, &mut **self.tapes.borrow_mut(), self.spilled, &mut m)?;
        self.spilled.peak = self.spilled.peak.max(m.peak());
        self.spilled.levels = self.spilled.levels.max(tape.level + 1);
        run.tapes.try_reserve(made.len()).map_err(|_| refused(made.len() * std::mem::size_of::<Tape>()))?;
        run.tapes.extend((0..).zip(made).filter_map(|(i, t)| t.map(|(id, rows)| Tape { id, rows, level: tape.level + 1, one: i == n, element, shared: false })));
        Ok(())
    }

    /// What aggregate `a` gathers by code, if it is a DISTINCT or a facet of a column whose equal values
    /// are one value of 8 bytes: its column, and whether the rows of each value are counted.
    fn code(&self, a: &Agg) -> Option<(u16, bool)> {
        let c = agg::input(a)?;
        let column = &self.search.columns[c as usize];
        match agg::base_agg(a) {
            // (floats are only counted: their code is one for -0.0 and 0.0)
            Agg::CountDistinct(_) if one_word(column) || !column.multi && column.kind == ColumnKind::Float => Some((c, false)),
            // (nothing else that is one word sums)
            Agg::SumDistinct(_) | Agg::AvgDistinct(_) if one_word(column) => Some((c, false)),
            Agg::Facet(_) if one_word(column) => Some((c, true)),
            _ => None,
        }
    }

    /// The states of one size of the one group on `tape` (`agg::sized`), its key and its rows. Only
    /// the states and the key, which the output has too, are held past the budget. The group is made
    /// without a key, so that no row's is computed or looked up but where its id is the lowest yet.
    ///
    /// Beside them the values of the first aggregates that `code` takes, as many as there are buffers
    /// for: each with its aggregate's place.
    fn sized(&mut self, run: &Run, tape: &Tape) -> io::Result<(Group, Vec<(usize, Option<Codes>)>)> {
        self.spilled.batches += 1;
        let format = self.format_of(tape);
        let asked = Asked { aggs: run.asked.aggs.iter().map(agg::sized).collect(), keys: Vec::new(), preds: Vec::new(), per_agg: Vec::new(), exact: true, words: None };
        let mut m = self.meter(std::mem::size_of_val(&run.tapes[..]))?;
        let mut r = self.read(tape, &mut m)?;
        let mut rows = Rows::new(self.views, &asked, &mut m)?;
        let mut group = Groups::new(asked.aggs.clone(), &|c| self.search.scale_of(c), false, Cx::new(Meter::unlimited()));
        let most = most_tapes(&m, &**self.tapes.borrow());
        let mut by_code: Vec<(usize, (u16, bool))> = run.asked.aggs.iter().enumerate().filter_map(|(i, a)| Some((i, self.code(a)?))).collect();
        by_code.truncate((most / 2).max(1));
        let mut gathered = reserved(by_code.len())?;
        for &(i, (c, counts)) in &by_code {
            gathered.push((i, c, Coded::new(counts, Mix::new(), tape.rows, by_code.len(), most, &mut m)?));
        }
        let (mut lowest, mut key) = (None, Vec::new());
        self.each(run, tape, &mut r, &mut rows, &mut |rows, t| {
            for (_, c, coded) in gathered.iter_mut().filter(|x| Format::holds(t.rec, &run.asked.per_agg[x.0])) {
                match rows.code(t.part, t.row, *c) {
                    Some(code) => coded.add(code, 1, &mut **self.tapes.borrow_mut(), &mut m)?,
                    None => coded.nulls += 1,
                }
            }
            let id = rows.id(t.part, t.row);
            if lowest.is_none_or(|l| id < l) {
                lowest = Some(id);
                key = match t.element {
                    Some((_, v)) => vec![agg::copied(v)?],
                    None => run.asked.keys.iter().map(|k| agg::key_value(k, &|c| rows.value(t.part, t.row, c))).collect::<io::Result<_>>()?,
                };
            }
            rows.add(&mut group, t.part, t.row, &|i| Format::holds(t.rec, &run.asked.per_agg[i]), &|_| format.score(t.rec))
        })?;
        self.spilled.peak = self.spilled.peak.max(m.peak() + group.cx.meter.peak());
        let g = group.made().next().ok_or_else(|| bad_input("a tape of one group without a row"))??;
        m.give(r.charged);
        // (every tape of the pass is written before one is rewound)
        gathered.iter_mut().filter_map(|x| x.2.outs.as_mut()).try_for_each(|o| o.flush(&mut **self.tapes.borrow_mut()))?;
        let mut codes = reserved(gathered.len())?;
        for (i, _, c) in gathered {
            codes.push((i, Some(c.finish(tape.level + 1, &mut **self.tapes.borrow_mut(), self.spilled, &mut m)?)));
        }
        Ok((Group { key, ..g }, codes))
    }

    /// The one group of `tape`, whose states together pass the budget: those of one size in a pass,
    /// then every other aggregate by itself.
    fn one_group(&mut self, run: &Run, tape: &Tape) -> io::Result<Group> {
        let (mut g, mut coded) = self.sized(run, tape)?;
        let tape = &Tape { shared: true, one: false, ..*tape };
        let written = |x: &(usize, Option<Codes>)| x.1.as_ref().map_or(0, |c| buffer_of(&c.tapes));
        let beside = std::mem::size_of_val(&run.tapes[..]) + coded.iter().map(written).sum::<usize>();
        self.beside += beside;
        // those gathered in memory first: they are gone before anything else is read
        coded.sort_unstable_by_key(|x| written(x) > 0);
        for (i, codes) in &mut coded {
            self.values_of(agg::base_agg(&run.asked.aggs[*i]), codes.take().expect("one each"), self.top[*i], &mut g.states[*i])?;
        }
        for (i, (a, s)) in run.asked.aggs.iter().zip(&mut g.states).enumerate().filter(|x| coded.iter().all(|c| c.0 != x.0)) {
            let filters = &run.asked.per_agg[i];
            match agg::base_agg(a) {
                base @ (Agg::CountDistinct(c) | Agg::SumDistinct(c) | Agg::AvgDistinct(c) | Agg::Facet(c)) => self.values(base, *c, filters, self.top[i], tape, s)?,
                Agg::Percentile { col, fractions, cont: true } => s.percentiles = self.percentiles(&Floats(*col), &|x| Value::Float(*x), fractions, filters, tape)?,
                Agg::Percentile { col, fractions, cont: false } => s.percentiles = self.percentiles(&Values(*col), &Value::clone, fractions, filters, tape)?,
                Agg::Collect { col, order, limit } => {
                    let limit = limit.unwrap_or(usize::MAX);
                    let o = Kept { col: *col, order, limit, format: self.format_of(tape) };
                    let kept = std::cell::Cell::new(0);
                    let places = |rows| {
                        kept.set(limit.min(rows as usize));
                        Ok(Places::First(limit as u64))
                    };
                    self.in_order(&o, filters, tape, &places, &mut |_, sorted, _| {
                        if s.values.capacity() == 0 {
                            s.values = reserved(kept.get())?;
                        }
                        let left = kept.get() - s.values.len();
                        match sorted {
                            Sorted::Items(items) => s.values.extend(items.into_iter().take(left).map(|x| x.1)),
                            Sorted::Same(x, _) => s.values.extend((left > 0).then_some(x.1)),
                        }
                        Ok(())
                    })?;
                }
                _ => {}
            }
        }
        self.beside -= beside;
        Ok(g)
    }

    /// A DISTINCT aggregate or a facet (`base`) of the values gathered in `codes`, folded into `s`.
    fn values_of(&mut self, base: &Agg, codes: Codes, top: usize, s: &mut AggState) -> io::Result<()> {
        let c = agg::input(base).expect("a column's");
        let kind = self.search.columns[c as usize].kind.clone();
        let mut into = Folded::new(base, self.search.scale_of(c), top);
        if codes.nulls > 0 {
            into.add(Value::Null, codes.nulls, s)?;
        }
        let (mut seen, mut left) = (Some(codes.seen), codes.tapes);
        loop {
            for (code, rows) in seen.take().into_iter().flatten() {
                into.add(value_of(&kind, code), rows, s)?;
            }
            let Some(tape) = left.pop() else { return into.finish(s) };
            self.spilled.batches += 1;
            let mut m = self.meter(std::mem::size_of_val(&left[..]))?;
            let mut r = Reader::new((tape.id, tape.rows), code_size(tape.counts), &**self.tapes.borrow(), &mut m)?;
            let most = most_tapes(&m, &**self.tapes.borrow());
            let mut coded = Coded::new(tape.counts, tape.mix, tape.rows, 1, most, &mut m)?;
            while let Some(rec) = r.current(&self.tapes, self.latch)? {
                let word = |i: usize| u64::from_ne_bytes(rec[i..i + 8].try_into().expect("8 bytes"));
                let (code, rows) = (word(0), if tape.counts { word(8) } else { 1 });
                r.advance();
                coded.add(code, rows, &mut **self.tapes.borrow_mut(), &mut m)?;
            }
            self.tapes.borrow_mut().close(tape.id);
            m.give(r.charged);
            let codes = coded.finish(tape.level + 1, &mut **self.tapes.borrow_mut(), self.spilled, &mut m)?;
            self.spilled.peak = self.spilled.peak.max(m.peak());
            left.try_reserve(codes.tapes.len()).map_err(|_| refused(std::mem::size_of_val(&codes.tapes[..])))?;
            left.extend(codes.tapes);
            seen = Some(codes.seen);
        }
    }

    /// A DISTINCT aggregate or a facet (`base`, over column `c`) of the group on `tape`: a GROUP BY
    /// over the values, its groups folded into `s` one by one. A group's key is its value as its
    /// lowest id has it.
    fn values(&mut self, base: &Agg, c: u16, filters: &[usize], top: usize, tape: &Tape, s: &mut AggState) -> io::Result<()> {
        let asked = self.search.asked(&[Agg::Count(None)], &[GroupKey::Column(c)])?;
        let elements = self.search.columns[c as usize].multi.then_some(c);
        let mut run = Run { asked, take: Take::Values { filters: filters.to_vec(), elements }, tapes: vec![*tape] };
        let mut into = Folded::new(base, self.search.scale_of(c), top);
        while let Some(groups) = self.next(&mut run)? {
            for g in groups {
                let g = g?;
                into.add(g.key.into_iter().next().expect("one key"), g.rows, s)?;
            }
        }
        into.finish(s)
    }

    /// A percentile's values, of the group on `tape`.
    fn percentiles<O: Ordered>(&mut self, o: &O, value: &dyn Fn(&O::Item) -> Value<'static>, fractions: &[f64], filters: &[usize], tape: &Tape) -> io::Result<Vec<Value<'static>>> {
        let (n, mut picked) = (std::cell::Cell::new(0), Vec::new());
        let places = |rows| {
            n.set(rows);
            agg::percentile_places(fractions, rows as usize, O::CONT).map(Places::At)
        };
        self.in_order(o, filters, tape, &places, &mut |from, sorted, places| {
            let Places::At(at) = places else { return Ok(()) };
            let rows = from..from + sorted.len();
            picked.extend(at.iter().filter(|p| rows.contains(p)).map(|&p| (p, value(sorted.at(p - from)))));
            Ok(())
        })?;
        agg::percentiles_at(fractions, n.get() as usize, O::CONT, &|p| picked[picked.binary_search_by_key(&(p as u64), |x| x.0).expect("picked")].1.clone())
    }

    /// Calls `each` with what `o` reads of `tape`'s rows that `filters` hold for, in order: as many
    /// at once as fit the budget, and where they stand. `places` says which are wanted, of how
    /// many: ranges without one aren't read.
    ///
    /// What doesn't fit is split into the ranges between sampled items, and the items equal to each
    /// of those: these are only counted. So a split leaves at least one item fewer in each range,
    /// and splitting ends, however many are equal.
    fn in_order<O: Ordered>(&mut self, o: &O, filters: &[usize], tape: &Tape, places: &dyn Fn(u64) -> io::Result<Places>, each: &mut dyn FnMut(u64, Sorted<O::Item>, &Places) -> io::Result<()>) -> io::Result<()> {
        let mut wanted = None;
        // the pieces left, the first one last
        let mut left: Vec<(u64, Piece)> = vec![(0, Piece::Tape(*tape))];
        while let Some((from, piece)) = left.pop() {
            let tape = match piece {
                Piece::Same(rec, n) => {
                    each(from, Sorted::Same(self.item(o, &rec)?, n), wanted.as_ref().expect("counted"))?;
                    continue;
                }
                Piece::Tape(t) => t,
            };
            let beside = std::mem::size_of_val(&left[..]) + left.iter().map(|p| if let Piece::Same(rec, _) = &p.1 { rec.capacity() } else { 0 }).sum::<usize>();
            let (n, read) = self.items(o, filters, &tape, beside)?;
            if wanted.is_none() {
                wanted = Some(places(n)?);
            }
            let wanted = wanted.as_ref().expect("set above");
            let cuts = match read {
                Read::Items(items) => {
                    self.done(&tape)?;
                    each(from, Sorted::Items(items), wanted)?;
                    continue;
                }
                Read::Cuts(cuts) => cuts,
            };
            let (ranges, same) = self.cut(o, filters, &tape, beside, &cuts)?;
            self.done(&tape)?;
            let (mut at, mut pieces) = (from, reserved(2 * cuts.len() + 1)?);
            let mut cuts = cuts.into_iter().zip(same);
            for range in ranges {
                if let Some((id, rows)) = range {
                    let t = Tape { id, rows, level: tape.level + 1, shared: false, ..tape };
                    match wanted.any(at..at + rows) {
                        true => pieces.push((at, Piece::Tape(t))),
                        false => self.done(&t)?,
                    }
                    at += rows;
                }
                if let Some(((_, rec), n)) = cuts.next() {
                    if wanted.any(at..at + n) {
                        pieces.push((at, Piece::Same(rec, n)));
                    }
                    at += n;
                }
            }
            left.try_reserve(pieces.len()).map_err(|_| refused(std::mem::size_of_val(&pieces[..])))?;
            left.extend(pieces.into_iter().rev());
        }
        Ok(())
    }

    /// The item whose record is `rec`.
    fn item<O: Ordered>(&self, o: &O, rec: &[u8]) -> io::Result<O::Item> {
        let asked = o.asked(self.search)?;
        let rows = Rows::new(self.views, &asked, &mut Meter::unlimited())?;
        Ok(o.read(&rows, Format::part(rec), Format::row(rec) as usize, rec)?.expect("it was read before"))
    }

    /// Calls `f` with every item `o` reads of `tape`'s rows that `filters` hold for, and its record.
    fn each_item<O: Ordered>(&self, o: &O, filters: &[usize], r: &mut Reader, m: &mut Meter, f: &mut dyn FnMut(&mut Meter, &[u8], O::Item) -> io::Result<()>) -> io::Result<()> {
        let asked = o.asked(self.search)?;
        let mut rows = Rows::new(self.views, &asked, m)?;
        while let Some((part, b, mask, recs)) = r.block(&self.tapes, self.latch)? {
            rows.unpack(part, b, mask);
            for rec in r.buf[recs].chunks_exact(r.size).filter(|rec| Format::holds(rec, filters)) {
                if let Some(x) = o.read(&rows, part, Format::row(rec) as usize, rec)? {
                    f(m, rec, x)?;
                }
            }
        }
        Ok(())
    }

    /// Every item `o` reads of `tape`'s rows, sorted, or, where they pass the budget, items to split
    /// them at; and how many there are.
    fn items<O: Ordered>(&mut self, o: &O, filters: &[usize], tape: &Tape, beside: usize) -> io::Result<(u64, Read<O::Item>)> {
        let mut m = self.meter(beside)?;
        let mut r = self.read(tape, &mut m)?;
        // of the rows read, `kept` at random, each as likely as any other: 8 for each range, or what
        // a sixteenth of the budget holds
        let ranges = MAX_RANGES.min(self.fan(0.0, &m));
        let size = r.size;
        let kept = (8 * ranges).min(m.share(16) / (size + std::mem::size_of::<(O::Item, &[u8])>()));
        let mut sample: Vec<u8> = m.exact(kept * size)?;
        let mut random = std::collections::hash_map::RandomState::new().hash_one(0) | 1;
        let (mut n, mut items, mut loaded, mut before) = (0u64, Vec::new(), None, 0);
        self.each_item(o, filters, &mut r, &mut m, &mut |m, rec, x| {
            if n == 0 {
                before = m.used();
            }
            n += 1;
            match n as usize <= kept {
                true => sample.extend_from_slice(rec),
                false => {
                    random ^= random << 13;
                    random ^= random >> 7;
                    random ^= random << 17;
                    let i = (random % n) as usize;
                    if i < kept {
                        sample[i * size..(i + 1) * size].copy_from_slice(rec);
                    }
                }
            }
            if loaded.is_none() {
                match m.take(O::held(&x)).and_then(|_| m.push(&mut items, x)) {
                    Ok(()) => o.trim(&mut items, m),
                    Err(_) => {
                        (items, loaded) = (Vec::new(), Some(n - 1));
                        m.give(m.used() - before);
                    }
                }
            }
            Ok(())
        })?;
        self.spilled.peak = self.spilled.peak.max(m.peak());
        let Some(loaded) = loaded else {
            items.sort_unstable_by(|a, b| o.cmp(a, b));
            return Ok((n, Read::Items(items)));
        };
        let mut cuts: Vec<(O::Item, &[u8])> = m.exact(kept)?;
        for rec in sample.chunks_exact(size) {
            let x = self.item(o, rec)?;
            // (one is enough to split at, whatever it takes)
            if !cuts.is_empty() && m.used() + O::held(&x) - before > m.share(8) {
                break;
            }
            m.take(O::held(&x)).or_else(|e| if cuts.is_empty() { Ok(()) } else { Err(e) })?;
            cuts.push((x, rec));
        }
        cuts.sort_unstable_by(|a, b| o.cmp(&a.0, &b.0));
        cuts.dedup_by(|a, b| o.cmp(&a.0, &b.0).is_eq());
        // evenly spaced ones, one fewer than the ranges they make
        let (have, want) = (cuts.len(), cuts.len().min(ranges.min(self.fan(loaded as f64 / n as f64, &m)) - 1));
        let mut k = 1;
        let mut even = reserved(want)?;
        for (i, (x, rec)) in cuts.into_iter().enumerate() {
            if i == k * have / (want + 1) {
                even.push((x, rec.to_vec()));
                k += 1;
            }
        }
        Ok((n, Read::Cuts(even)))
    }

    /// `tape`'s rows split at `cuts`: the tape of each range before, between and after them, and how
    /// many items equal each.
    #[allow(clippy::type_complexity)]
    fn cut<O: Ordered>(&mut self, o: &O, filters: &[usize], tape: &Tape, beside: usize, cuts: &[(O::Item, Vec<u8>)]) -> io::Result<(Vec<Option<(TapeId, u64)>>, Vec<u64>)> {
        let mut m = self.meter(beside)?;
        m.take((std::mem::size_of_val(cuts) + cuts.iter().map(|(x, rec)| O::held(x) + rec.capacity()).sum::<usize>()).min(self.budget / 8))?;
        let mut outs = Outs::new(cuts.len() + 1, self.format_of(tape).size(), &**self.tapes.borrow(), &mut m)?;
        let mut r = self.read(tape, &mut m)?;
        let mut same = reserved(cuts.len())?;
        same.resize(cuts.len(), 0u64);
        self.each_item(o, filters, &mut r, &mut m, &mut |_, rec, x| {
            match cuts.binary_search_by(|c| o.cmp(&c.0, &x)) {
                Ok(i) => same[i] += 1,
                Err(i) => outs.put(i, rec, &[], &mut **self.tapes.borrow_mut())?,
            }
            Ok(())
        })?;
        m.give(r.charged);
        let ranges = outs.finish(true, &mut **self.tapes.borrow_mut(), self.spilled, &mut m)?;
        self.spilled.peak = self.spilled.peak.max(m.peak());
        self.spilled.levels = self.spilled.levels.max(tape.level + 1);
        Ok((ranges, same))
    }
}

/// A DISTINCT aggregate or a facet as its distinct values come.
struct Folded<'a> {
    base: &'a Agg,
    scale: i16,
    top: usize,
    acc: Acc,
}

impl Folded<'_> {
    fn new(base: &Agg, scale: i16, top: usize) -> Folded<'_> {
        Folded { base, scale, top, acc: Acc::default() }
    }

    fn add(&mut self, v: Value<'static>, rows: u64, s: &mut AggState) -> io::Result<()> {
        match self.base {
            Agg::Facet(_) => {
                s.buckets.try_reserve(1).map_err(|_| refused(std::mem::size_of::<(Value, u64)>()))?;
                s.buckets.push((v, rows));
                if s.buckets.len() >= self.top.saturating_mul(2).max(64) {
                    keep_top(s, self.top);
                }
            }
            Agg::CountDistinct(_) => self.acc.see(&v),
            _ => self.acc.sum_in(&v, self.scale, &mut Meter::unlimited())?,
        }
        Ok(())
    }

    fn finish(self, s: &mut AggState) -> io::Result<()> {
        match self.base {
            Agg::Facet(_) => {
                s.buckets.sort_unstable_by(agg::by_rows);
                keep_top(s, self.top);
            }
            base => *s = agg::checked_state(base, self.acc, self.scale)?,
        }
        Ok(())
    }
}

/// One DISTINCT aggregate's or facet's values as `sized` meets them, by code, with their rows: in
/// memory while they fit their share of it. Then they go to tapes by their hash, each once so far,
/// and every later one as it comes. (So a few values with many rows are never written, and a value a
/// row is written once.)
struct Coded {
    counts: bool, // a record has the value's rows beside its code
    mix: Mix,
    parts: usize, // a power of two
    seen: HashMap<u64, u64, Mix>,
    share: Meter,
    outs: Option<Outs>,
    nulls: u64,
}

/// What `Coded` gathered: the values, or the tapes that have them.
struct Codes {
    seen: HashMap<u64, u64, Mix>,
    tapes: Vec<CodeTape>,
    nulls: u64,
}

struct CodeTape {
    id: TapeId,
    rows: u64,
    level: u32,
    counts: bool,
    mix: Mix,
}

impl Coded {
    /// For at most `rows` codes, beside `among - 1` others that are gathered in the same pass: half the
    /// budget is for them all in memory, and `most` for all their tapes.
    fn new(counts: bool, mix: Mix, rows: u64, among: usize, most: usize, m: &mut Meter) -> io::Result<Coded> {
        let share = m.share(2) / among;
        m.take(share)?;
        // so many that each fits, were every row's code another: a code takes 58 bytes at most, as the
        // table grows
        let want = (rows as f64 * 64.0 / share as f64).ceil() as usize;
        let parts = want.next_power_of_two().min((most / among + 1).next_power_of_two() / 2).max(2);
        Ok(Coded { counts, mix, parts, seen: HashMap::with_hasher(mix), share: Meter::new(share), outs: None, nulls: 0 })
    }

    fn add(&mut self, code: u64, rows: u64, tapes: &mut dyn Tapes, m: &mut Meter) -> io::Result<()> {
        if self.outs.is_none() {
            if let Some(n) = self.seen.get_mut(&code) {
                *n += rows;
                return Ok(());
            }
            if self.share.entry(&mut self.seen).is_ok() {
                self.seen.insert(code, rows);
                return Ok(());
            }
            self.outs = Some(Outs::new(self.parts, self.size(), tapes, m)?);
            for (code, rows) in std::mem::replace(&mut self.seen, HashMap::with_hasher(self.mix)) {
                self.write(code, rows, tapes)?;
            }
        }
        self.write(code, rows, tapes)
    }

    fn size(&self) -> usize {
        code_size(self.counts)
    }

    fn write(&mut self, code: u64, rows: u64, tapes: &mut dyn Tapes) -> io::Result<()> {
        let (i, rows) = (self.mix.part(code, self.parts), rows.to_ne_bytes());
        self.outs.as_mut().expect("made before").put(i, &code.to_ne_bytes(), if self.counts { &rows } else { &[] }, tapes)
    }

    /// The values, or their tapes, which have been through `level` splits.
    fn finish(self, level: u32, tapes: &mut dyn Tapes, spilled: &mut Spilled, m: &mut Meter) -> io::Result<Codes> {
        let (counts, mix) = (self.counts, self.mix.after(self.parts));
        let made = self.outs.map(|o| o.finish(false, tapes, spilled, m)).transpose()?.unwrap_or_default();
        let mut tapes = reserved(made.len())?;
        tapes.extend(made.into_iter().flatten().map(|(id, rows)| CodeTape { id, rows, level, counts, mix }));
        if !tapes.is_empty() {
            spilled.levels = spilled.levels.max(level);
        }
        Ok(Codes { seen: self.seen, tapes, nulls: self.nulls })
    }
}

/// A code's bytes on a tape, with its rows' number if it has that.
fn code_size(counts: bool) -> usize {
    8 + 8 * counts as usize
}

/// Keeps the first `n` buckets of a facet and the NULLs', in order, and counts the others' rows.
fn keep_top(s: &mut AggState, n: usize) {
    if s.buckets.len() <= n {
        return;
    }
    s.buckets.sort_unstable_by(agg::by_rows);
    let mut kept = 0;
    s.buckets.retain(|(v, rows)| {
        if *v == Value::Null {
            return true;
        }
        kept += 1;
        s.others += if kept > n { *rows } else { 0 };
        kept <= n
    });
}

/// The most ranges one split of ordered items makes.
const MAX_RANGES: usize = 64;

/// `Spiller::fan`.
fn fan(share: f64, m: &Meter, tapes: &dyn Tapes) -> usize {
    let want = (1.5 / share.max(1.5 / MAX_TAPES as f64)).ceil() as usize;
    want.clamp(4, MAX_TAPES).next_power_of_two().min(most_tapes(m, tapes)).max(2)
}

/// The most tapes to write at once: a quarter of what `m` has to share holds their buffers and one
/// more's.
fn most_tapes(m: &Meter, tapes: &dyn Tapes) -> usize {
    (m.share(4) / open_bytes(tapes)).saturating_sub(1)
}

/// `t`'s key as canonical bytes, into `out`.
fn key_of(rows: &mut Rows, t: &Taken, out: &mut Vec<u8>, m: &mut Meter) -> io::Result<()> {
    out.clear();
    match t.element {
        Some((_, v)) => agg::canon_into(v, out),
        None => out.extend_from_slice(rows.key_bytes(t.part, t.row, m)?),
    }
    Ok(())
}

/// What `Spiller::items` read.
enum Read<T> {
    Items(Vec<T>),
    Cuts(Vec<(T, Vec<u8>)>), // each with its record
}

/// A range of a group's items, or those equal to one: that one's record, which is small whatever the
/// item is, and how many there are.
enum Piece {
    Tape(Tape),
    Same(Vec<u8>, u64),
}

/// Items in order: some, or one and how many equal it.
enum Sorted<T> {
    Items(Vec<T>),
    Same(T, u64),
}

impl<T> Sorted<T> {
    fn len(&self) -> u64 {
        match self {
            Sorted::Items(v) => v.len() as u64,
            Sorted::Same(_, n) => *n,
        }
    }

    fn at(&self, i: u64) -> &T {
        match self {
            Sorted::Items(v) => &v[i as usize],
            Sorted::Same(x, _) => x,
        }
    }
}

/// Which places of a group's items in order an aggregate needs.
enum Places {
    First(u64),
    At(Vec<u64>), // ascending
}

impl Places {
    fn any(&self, r: Range<u64>) -> bool {
        match self {
            Places::First(n) => r.start < *n && !r.is_empty(),
            Places::At(at) => at.iter().any(|p| r.contains(p)),
        }
    }
}

/// What an ordered aggregate reads of a row, and the order the in-memory code sorts it in.
trait Ordered {
    type Item;
    /// Whether it is `percentile_cont`'s.
    const CONT: bool = false;
    /// The columns to read a block at a time.
    fn asked(&self, s: &Search) -> io::Result<Asked>;
    /// None for a row the aggregate doesn't take.
    fn read(&self, rows: &Rows, part: usize, row: usize, rec: &[u8]) -> io::Result<Option<Self::Item>>;
    fn held(x: &Self::Item) -> usize;
    fn cmp(&self, a: &Self::Item, b: &Self::Item) -> Ordering;
    /// Drops the items that can't be wanted, now and then.
    fn trim(&self, _: &mut Vec<Self::Item>, _: &mut Meter) {}
}

/// `percentile_cont`'s inputs, cast.
struct Floats(u16);

impl Ordered for Floats {
    type Item = f64;
    const CONT: bool = true;

    fn asked(&self, s: &Search) -> io::Result<Asked> {
        s.asked(&[Agg::Count(Some(self.0))], &[])
    }

    fn read(&self, rows: &Rows, part: usize, row: usize, _: &[u8]) -> io::Result<Option<f64>> {
        match rows.value(part, row, self.0) {
            Value::Null => Ok(None),
            v => agg::to_float(&v).map(Some),
        }
    }

    fn held(_: &f64) -> usize {
        0
    }

    fn cmp(&self, a: &f64, b: &f64) -> Ordering {
        agg::cmp_floats(a, b)
    }
}

/// `percentile_disc`'s inputs.
struct Values(u16);

impl Ordered for Values {
    type Item = Value<'static>;

    fn asked(&self, s: &Search) -> io::Result<Asked> {
        s.asked(&[Agg::Count(Some(self.0))], &[])
    }

    fn read(&self, rows: &Rows, part: usize, row: usize, _: &[u8]) -> io::Result<Option<Value<'static>>> {
        Ok(Some(rows.value(part, row, self.0)).filter(|v| *v != Value::Null))
    }

    fn held(x: &Value<'static>) -> usize {
        held(x)
    }

    fn cmp(&self, a: &Value<'static>, b: &Value<'static>) -> Ordering {
        agg::cmp_inputs(a, b)
    }
}

/// A collect's rows. No two are equal: the id is the last key.
struct Kept<'k> {
    col: u16,
    order: &'k [SortKey],
    limit: usize,
    format: Format,
}

impl Ordered for Kept<'_> {
    type Item = Item;

    fn asked(&self, s: &Search) -> io::Result<Asked> {
        s.asked(&[Agg::Count(Some(self.col))], &[])
    }

    fn read(&self, rows: &Rows, part: usize, row: usize, rec: &[u8]) -> io::Result<Option<Item>> {
        let sort = |k: &SortKey| match *k {
            SortKey::Score => SortValue::Score(self.format.score(rec)),
            SortKey::Column { col, .. } => SortValue::Value(rows.value(part, row, col)),
        };
        agg::item(self.order, rows.id(part, row), rows.value(part, row, self.col), &sort).map(Some)
    }

    fn held(x: &Item) -> usize {
        agg::item_held(x)
    }

    fn cmp(&self, a: &Item, b: &Item) -> Ordering {
        crate::cmp_tuples(self.order, &a.0, &b.0)
    }

    fn trim(&self, items: &mut Vec<Item>, m: &mut Meter) {
        if items.len() >= self.limit.max(1).saturating_mul(2) {
            agg::best_items(items, self.order, self.limit, m);
        }
    }
}
