//! `Search`'s aggregates: the rows a search matches and its host sees, folded into groups
//! (`agg::Groups`) within a budget.

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::HashMap;
use std::io;
use std::sync::Arc;

use crate::agg::{self, Agg, AggOutput, Cx, Finished, GroupKey, Groups, KeyIn};
use crate::flat::{code_of, Flat, Plan};
use crate::keywords::Marks;
use crate::meter::{buffer_of, reserved, Meter};
use crate::scan::{self, Sink};
use crate::{bad_input, check_ext, column, not_yet, pred, refuse, search_tree, seg, views, AllVisible, ColumnKind, Latch, Pred, Search, SegView, Value, Visibility};

/// The aggregates and keys of one call, checked against the search's columns.
pub(crate) struct Asked {
    pub(crate) aggs: Arc<[Agg]>,
    pub(crate) keys: Vec<GroupKey>,
    /// The distinct FILTER predicates, and per aggregate those it sits under.
    pub(crate) preds: Vec<Pred>,
    pub(crate) per_agg: Vec<Vec<usize>>,
    /// Every key is of a kind whose equal values are one value (no -0.0, 1.0 vs 1.00, ...): their
    /// canonical bytes stand for them, a dictionary-coded keyword's taken from its code.
    pub(crate) exact: bool,
    /// How the groups are held in words, where they can be: then the keys' bytes are these.
    pub(crate) words: Option<Arc<Plan>>,
}

impl Search {
    /// Aggregates over the matching, unexcluded rows that `vis` says are visible, grouped by the
    /// values of the `group_by` columns: `aggregate_by` with column keys and no budget.
    pub fn aggregate(&self, aggs: &[Agg], group_by: &[u16], vis: &mut impl Visibility) -> io::Result<AggOutput> {
        let keys: Vec<GroupKey> = group_by.iter().map(|&c| GroupKey::Column(c)).collect();
        self.aggregate_by(aggs, &keys, usize::MAX, vis)
    }

    /// Aggregates over the matching, unexcluded rows that `vis` says are visible, grouped by
    /// `keys` (any number; NULLs group together), every group and state, and the output, charged
    /// against `budget_bytes`: past it, `agg-memory-exceeded` (`OutOfMemory`) and no output. Rows in
    /// ranges `vis.all_visible` approves use the segment's values; every other candidate goes
    /// through `vis.visible`. Keys are computed only for visible rows, so an expression's error
    /// (`pushed-expression-error`) comes only from a row Postgres would see.
    pub fn aggregate_by(&self, aggs: &[Agg], keys: &[GroupKey], budget_bytes: usize, vis: &mut impl Visibility) -> io::Result<AggOutput> {
        self.searched();
        match self.grouped(&self.asked(aggs, keys)?, budget_bytes, vis, &mut None)? {
            Finished::Whole(out) => Ok(out),
            Finished::Each { need, .. } => Err(Meter::new(budget_bytes).refusal(need)),
        }
    }

    /// `aggs` and `keys`, checked before anything walks them: wrappers and FILTER predicates past
    /// their limits, and columns whose kinds they don't take, are refused.
    pub(crate) fn asked(&self, aggs: &[Agg], keys: &[GroupKey]) -> io::Result<Asked> {
        const MAX_WRAP: usize = 64;
        if aggs.iter().any(|a| agg::agg_depth(a) > MAX_WRAP) || keys.iter().any(|k| agg::key_depth(k) > MAX_WRAP) {
            return Err(refuse("query-too-deep", format!("FILTERs or coalesce nested deeper than {MAX_WRAP}")));
        }
        for a in aggs {
            let mut at = a;
            while let Agg::Filtered(inner, p) = at {
                if pred::too_deep(p, pred::MAX_PRED_DEPTH) {
                    return Err(refuse("query-too-deep", format!("a FILTER predicate nested deeper than {}", pred::MAX_PRED_DEPTH)));
                }
                at = inner;
            }
        }
        let spec = |c: u16| self.columns.get(c as usize).ok_or_else(|| bad_input(format!("column {c} of a schema of {} columns", self.columns.len())));
        for a in aggs {
            for c in agg::order_columns(a) {
                if spec(c)?.multi {
                    return Err(not_yet(format!("{a:?} orders by an array column, which runs in the host")));
                }
            }
            if let Some(c) = agg::input(a) {
                let sp = spec(c)?;
                if !agg::agg_fits(a, sp) {
                    return Err(not_yet(format!("{a:?} over column {c} ({:?}{}) runs in the host", sp.kind, if sp.multi { "[]" } else { "" })));
                }
            }
        }
        for k in keys {
            let sp = spec(k.col())?;
            if !agg::key_fits(k, sp) {
                return Err(refuse("group-key-unsupported", format!("group key {k:?} doesn't fit column {}, which is {:?}{}", k.col(), sp.kind, if sp.multi { "[]" } else { "" })));
            }
        }
        let mut preds: Vec<Pred> = Vec::new();
        let per_agg = aggs.iter().map(|a| agg::filters(a).into_iter().map(|p| preds.iter().position(|q| q == p).unwrap_or_else(|| { preds.push(p.clone()); preds.len() - 1 })).collect()).collect();
        let exact = keys.iter().all(|k| matches!(k, GroupKey::Column(c) if !self.columns[*c as usize].multi && matches!(self.columns[*c as usize].kind, ColumnKind::Int | ColumnKind::Bool | ColumnKind::Uuid | ColumnKind::Date | ColumnKind::Timestamp | ColumnKind::TimestampTz | ColumnKind::Keyword)));
        let words = Plan::of(aggs, keys, &self.columns).map(Arc::new);
        Ok(Asked { aggs: aggs.into(), keys: keys.to_vec(), preds, per_agg, exact, words })
    }

    /// FILTER predicate `p` as a search of its own, over the same parts.
    pub(crate) fn filter_search(&self, p: &Pred) -> io::Result<Search> {
        let mut f = Search::build(self.parts.to_vec(), p.clone(), u16::MAX as usize + 1, &self.columns)?;
        f.stop = self.stop.clone();
        Ok(f)
    }

    /// Calls `f` with every matching, unexcluded row's score, a block at a time, parts and blocks in
    /// order: the scores `top_k` ranks by, with nothing ranked.
    pub(crate) fn scored(&self, views: &[SegView], stop: &dyn Fn() -> bool, f: &mut dyn FnMut(&seg::Index, u32, u64, &[f32; 64])) -> io::Result<()> {
        if let Some(ext) = &self.ext {
            check_ext(ext, self.alt(), views)?;
        }
        search_tree(views, self.alt(), false, self.ext.as_deref(), None, stop, self.counters.as_deref(), None, &mut |seg, plan, fields, _, _| scan::score_tree(seg, plan, fields, f))
    }

    /// The numeric scale column `c`'s sums are at.
    pub(crate) fn scale_of(&self, c: u16) -> i16 {
        agg::sum_scale(&self.columns[c as usize].kind)
    }

    /// The groups of every matching row `vis` shows, in memory. Where they pass the budget, `over`
    /// says how far they got.
    pub(crate) fn grouped(&self, asked: &Asked, budget: usize, vis: &mut impl Visibility, over: &mut Option<Overflow>) -> io::Result<Finished> {
        let views = views(&self.parts);
        let latch = self.latch();
        latch.check()?;
        let mut meter = Meter::new(budget);
        // where no group was made yet, how many tapes the rows need is a guess
        let mut passed = |e: io::Error, share: f64, largest: Option<Vec<u8>>, peak: usize| {
            if agg::is_over(&e) {
                *over = Some(Overflow { share, largest, peak });
            }
            e
        };
        let beside = match self.beside(asked, &views, &latch, &mut meter) {
            Ok(b) => b,
            Err(e) => return Err(passed(e, 0.25, None, meter.peak())),
        };
        let mut rows = Rows::new(&views, asked, &mut meter).map_err(|e| passed(e, 0.25, None, budget))?;
        let before = meter.used();
        let mut groups = Groups::new(asked.aggs.clone(), &|c| self.scale_of(c), !asked.keys.is_empty(), Cx::new(meter));
        groups.flat = asked.words.clone().map(|plan| Box::new(Flat::new(plan, self.parts.clone(), &groups.cx.meter)));
        let mut met = Met { visited: 0.0, direct: None, waiting: 0 };
        if let Err(e) = self.fill(asked, &views, &beside, &mut rows, &mut groups, vis, &latch, &mut met) {
            return Err(passed(e, met.share(groups.rows()), groups.largest(), groups.cx.meter.peak()));
        }
        // only the groups are left
        groups.cx.meter.give(before + rows.memo.held);
        drop((rows, beside));
        let decode = |part: u32, col: u16, k: u64| views.get(part as usize).and_then(|v| v.0.columns.get(col as usize)).map_or(Value::Null, |c| c.dict_value(k));
        groups.finish(&decode).map_err(|e| passed(e, 1.0, None, budget))
    }

    /// What `asked` needs before any row is grouped.
    fn beside(&self, asked: &Asked, views: &[SegView], latch: &Latch, meter: &mut Meter) -> io::Result<Beside> {
        let mut masks = Vec::with_capacity(asked.preds.len());
        for p in &asked.preds {
            let mut m: Vec<Vec<u64>> = Vec::with_capacity(views.len());
            for (s, _) in views {
                let words = s.rows().div_ceil(64);
                let mut v = meter.exact(words)?;
                v.resize(words, 0);
                m.push(v);
            }
            self.filter_search(p)?.visit(views, &mut Sink::Blocks(&mut |idx, b, rows| m[place(views, idx)][b as usize] |= rows), &|| latch.stopped())?;
            latch.after()?;
            masks.push(m);
        }
        let mut scores: HashMap<u64, f32> = HashMap::new();
        if asked.aggs.iter().any(agg::orders_by_score) {
            let n = self.count_rows(&mut AllVisible)? as usize;
            meter.entries(&mut scores, n)?;
            self.scored(views, &|| latch.stopped(), &mut |idx, b, m, of| each(m, |r| _ = scores.insert(idx.id((b << seg::SHIFT) as usize | r), of[r])))?;
            latch.after()?;
        }
        Ok(Beside { masks, scores })
    }

    /// Every matching row `vis` shows into `groups`.
    #[allow(clippy::too_many_arguments)]
    fn fill(&self, asked: &Asked, views: &[SegView], beside: &Beside, rows: &mut Rows, groups: &mut Groups, vis: &mut impl Visibility, latch: &Latch, met: &mut Met) -> io::Result<()> {
        let score = |id: u64| beside.scores.get(&id).copied().unwrap_or(0.0);
        let add = |rows: &mut Rows, groups: &mut Groups, part: usize, row: usize| rows.add(groups, part, row, &|i: usize| asked.per_agg[i].iter().all(|&f| beside.masks[f][part][row >> 6] >> (row & 63) & 1 == 1), &score);
        let words = groups.flat.is_some();
        let add_block = |rows: &mut Rows, groups: &mut Groups, part: usize, b: u32, mut m: u64| -> io::Result<()> {
            rows.unpack(part, b, m);
            if words {
                return rows.add_block_words(groups, beside, part, b, m);
            }
            while m != 0 {
                add(rows, groups, part, (b << seg::SHIFT | m.trailing_zeros()) as usize)?;
                m &= m - 1;
            }
            Ok(())
        };
        // the first error of the visit, which ends it, and the share of the index before its block
        let failed: RefCell<Option<io::Error>> = Default::default();
        let stop = || latch.stopped() || failed.borrow().is_some();
        let share = |part: usize, b: u32| {
            let rows = |views: &[SegView]| views.iter().map(|v| v.0.rows()).sum::<usize>() as f64;
            (rows(&views[..part]) + b as f64 * 64.0) / rows(views)
        };
        let everything = vis.sees_everything();
        // As `count`: each block with matches is asked about once, over its matching rows' ids;
        // the rows of blocks said true to are used from the segment. Then every other row not in a
        // range said true to goes to `visible`, a bounded chunk at a time, ids ascending.
        let (mut ranges, mut pending): (Vec<(u64, u64)>, Vec<(u32, u32, u64)>) = (Vec::new(), Vec::new());
        let visited = match everything {
            true => self.visit(
                views,
                &mut Sink::Blocks(&mut |idx, b, m| {
                    if failed.borrow().is_none() {
                        let part = place(views, idx);
                        if let Err(e) = add_block(rows, groups, part, b, m) {
                            met.visited = share(part, b);
                            *failed.borrow_mut() = Some(e);
                        }
                    }
                }),
                &stop,
            ),
            false => self.visit(
                views,
                &mut Sink::Blocks(&mut |idx, b, m| {
                    if m == 0 || failed.borrow().is_some() {
                        return; // no row left there (as `count`), or an error
                    }
                    let (lo, hi) = id_range(idx, b, m);
                    let part = place(views, idx);
                    let done = match vis.all_visible(lo..=hi) {
                        true => groups.cx.meter.push(&mut ranges, (lo, hi)).and_then(|_| add_block(rows, groups, part, b, m)),
                        false => {
                            met.waiting += m.count_ones() as u64;
                            groups.cx.meter.push(&mut pending, (part as u32, b, m))
                        }
                    };
                    if let Err(e) = done {
                        met.visited = share(part, b);
                        *failed.borrow_mut() = Some(e);
                    }
                }),
                &stop,
            ),
        };
        visited?;
        latch.after()?; // (first: the host says stop once, and past the budget the rows are visited again)
        if let Some(e) = failed.take() {
            return Err(e);
        }
        if everything {
            return Ok(());
        }
        (met.visited, met.direct) = (1.0, Some(groups.rows()));
        ranges.sort_unstable();
        ranges.dedup_by(|next, last| {
            let joins = next.0 <= last.1.saturating_add(1);
            if joins {
                last.1 = last.1.max(next.1);
            }
            joins
        });
        let covered = |id: u64| ranges.get(ranges.partition_point(|r| r.1 < id)).is_some_and(|r| r.0 <= id);
        // the rows left to ask about, (id, part, row), given their room at once
        let mut rest: Vec<(u64, u32, u32)> = groups.cx.meter.exact(met.waiting as usize)?;
        rows.by_row();
        for &(s, b, mut m) in &pending {
            while m != 0 {
                let r = b << seg::SHIFT | m.trailing_zeros();
                m &= m - 1;
                let id = views[s as usize].0.id(r as usize);
                if covered(id) {
                    if words { rows.add_block_words(groups, beside, s as usize, b, 1 << (r & 63))? } else { add(rows, groups, s as usize, r as usize)? }
                } else {
                    rest.push((id, s, r));
                }
            }
        }
        rest.sort_unstable();
        let mut asking = Asking::new(rest.len(), &mut groups.cx.meter)?;
        for chunk in rest.chunks(asking.chunk) {
            latch.check()?;
            for (&(_, s, r), &yes) in chunk.iter().zip(asking.visible(chunk.iter().map(|x| x.0), vis)?) {
                if yes {
                    if words { rows.add_block_words(groups, beside, s as usize, r >> seg::SHIFT, 1 << (r & 63))? } else { add(rows, groups, s as usize, r as usize)? }
                }
            }
        }
        groups.cx.meter.give(buffer_of(&ranges) + buffer_of(&pending) + buffer_of(&rest) + asking.held());
        Ok(())
    }
}

/// Which of `views` a visit is at.
pub(crate) fn place(views: &[SegView], idx: &seg::Index) -> usize {
    views.iter().position(|(s, _)| std::ptr::eq(*s, idx)).expect("one of the parts")
}

/// What an aggregate looks its rows up in: for each FILTER its TRUE rows, a bit per row per part;
/// and every match's score by id, if a collect orders by it.
struct Beside {
    masks: Vec<Vec<Vec<u64>>>,
    scores: HashMap<u64, f32>,
}

/// How far `Search::grouped` got when its groups passed the budget.
pub(crate) struct Overflow {
    /// The share of the rows that filled it.
    pub(crate) share: f64,
    /// The key of the group with the most rows, as `Groups::largest` gives it.
    pub(crate) largest: Option<Vec<u8>>,
    pub(crate) peak: usize,
}

/// The rows `Search::fill` has met.
struct Met {
    visited: f64,        // the share of the index the visit is through
    direct: Option<u64>, // the rows added during the visit, once it is over
    waiting: u64,        // those left for after it
}

impl Met {
    /// The share of all the rows that the `added` ones are, as far as is known.
    fn share(&self, added: u64) -> f64 {
        self.visited * added as f64 / (self.direct.unwrap_or(added) + self.waiting).max(1) as f64
    }
}

/// Calls `f` with each row of mask `m`, in the block.
pub(crate) fn each(mut m: u64, mut f: impl FnMut(usize)) {
    while m != 0 {
        f(m.trailing_zeros() as usize);
        m &= m - 1;
    }
}

/// The least and the greatest id among rows `m` of block `b`.
pub(crate) fn id_range(idx: &seg::Index, b: u32, m: u64) -> (u64, u64) {
    let (mut lo, mut hi) = (u64::MAX, 0);
    each(m, |r| {
        let id = idx.id((b << seg::SHIFT) as usize | r);
        (lo, hi) = (lo.min(id), hi.max(id));
    });
    (lo, hi)
}

/// The rows a host is asked about at once, and its answers: 9 bytes a row, charged.
pub(crate) struct Asking {
    pub(crate) chunk: usize,
    ids: Vec<u64>,
    answers: Vec<bool>,
}

impl Asking {
    /// For `rows` rows in all: 65,536 at a time, or what a sixteenth of the budget holds.
    pub(crate) fn new(rows: usize, m: &mut Meter) -> io::Result<Asking> {
        let chunk = rows.min(1 << 16).min((m.share(16) / 9).max(64)).max(1);
        Ok(Asking { chunk, ids: m.exact(chunk)?, answers: m.exact(chunk)? })
    }

    fn held(&self) -> usize {
        buffer_of(&self.ids) + buffer_of(&self.answers)
    }

    /// Whether each of `ids` (at most `chunk`, ascending) is visible.
    pub(crate) fn visible(&mut self, ids: impl Iterator<Item = u64>, vis: &mut impl Visibility) -> io::Result<&[bool]> {
        self.ids.clear();
        self.ids.extend(ids);
        vis.visible(&self.ids, &mut self.answers)?;
        if self.answers.len() != self.ids.len() {
            return Err(bad_input("Visibility::visible answered for another number of rows than it was asked"));
        }
        Ok(&self.answers)
    }
}

/// What reads the rows' keys and values, a block's codes at a time where a column has them. What it
/// keeps for that is a share of the budget of the meter it is made with, whatever meter the rows'
/// groups are charged to.
pub(crate) struct Rows<'a> {
    views: &'a [SegView<'a>],
    asked: &'a Asked,
    dict_keys: Vec<bool>, // per part: whether a key's column is a dictionary's there (and the keys exact)
    coded: Vec<u16>,      // the columns the aggregates and keys read
    blk: Vec<(u16, u64, [u64; 64])>, // the encoded scalar ones, in the block at hand: which rows aren't NULL, and their codes
    buf: [u64; 64],
    key: Vec<Value<'static>>,        // the row's key
    bytes: Vec<u8>,                  // ... as canonical bytes
    memo: Memo,
    places: bool, // groups in words read keywords
    marks: Option<Box<Marks>>, // what splits read keywords as, for groups in words (`split_by`)
}

impl<'a> Rows<'a> {
    pub(crate) fn new(views: &'a [SegView<'a>], asked: &'a Asked, m: &mut Meter) -> io::Result<Rows<'a>> {
        let Asked { aggs, keys, exact, .. } = asked;
        let dict_keys = views.iter().map(|(idx, _)| *exact && keys.iter().any(|k| idx.columns.get(k.col() as usize).is_some_and(column::ColumnData::is_dict))).collect();
        let mut coded: Vec<u16> = aggs.iter().filter_map(agg::input).chain(keys.iter().map(GroupKey::col)).collect();
        coded.sort_unstable();
        coded.dedup();
        // (as many columns as a sixteenth of the budget holds a block's codes of: others are read by row)
        coded.truncate(m.share(16) / std::mem::size_of::<(u16, u64, [u64; 64])>());
        let blk = m.exact(coded.len())?;
        Ok(Rows { views, asked, dict_keys, coded, blk, buf: [0; 64], key: Vec::with_capacity(keys.len()), bytes: Vec::new(), memo: Memo::new(if asked.words.is_some() { 0 } else { views.len() * keys.len() }, m)?, places: asked.words.as_ref().is_some_and(|plan| plan.reads_keywords()), marks: None })
    }

    /// Block `b`'s codes for rows `m` unpacked at once (its header read once, not per row): the
    /// rows read next are among them.
    #[inline]
    pub(crate) fn unpack(&mut self, part: usize, b: u32, m: u64) {
        self.blk.clear();
        for &c in &self.coded {
            if let Some(ok) = self.views[part].0.columns.get(c as usize).and_then(|col| col.block_codes(b, m, &mut self.buf)) {
                self.blk.push((c, ok, self.buf));
            }
        }
        if self.places {
            self.unpack_places(part, b, m);
        }
    }

    /// `unpack` for the keywords that groups in words read by their places. (Apart from the others, whose
    /// loop is an instruction a value longer with this one beside it.)
    #[inline(never)]
    fn unpack_places(&mut self, part: usize, b: u32, m: u64) {
        for &c in &self.coded {
            if let Some(ok) = self.views[part].0.columns.get(c as usize).and_then(|col| col.block_places(b, m, &mut self.buf)) {
                self.blk.push((c, ok, self.buf));
            }
        }
    }

    /// The rows read next are of any block: each is read by itself.
    pub(crate) fn by_row(&mut self) {
        self.blk.clear();
    }

    /// The id of a row.
    pub(crate) fn id(&self, part: usize, row: usize) -> u64 {
        self.views[part].0.id(row)
    }

    /// A row's value in column `c`.
    pub(crate) fn value(&self, part: usize, row: usize, c: u16) -> Value<'static> {
        value(self.views[part].0, &self.blk, row, c)
    }

    /// The keys that `key_bytes` gives next are for a split: `largest`, the largest group's as `Groups`
    /// has it, becomes what they have for it.
    pub(crate) fn split_by(&mut self, largest: &mut Option<Vec<u8>>, m: &Meter) {
        self.marks = self.asked.words.as_ref().filter(|plan| plan.named()).map(|plan| Box::new(Marks::new(plan, largest, m)));
    }

    /// A row's key as `Groups::largest` has one, for groups in words.
    pub(crate) fn whole_key(&self, part: usize, row: usize) -> Vec<u8> {
        let plan = self.asked.words.as_ref().expect("held in words");
        let keyword = |_, c: u16| self.place(part, row, c).and_then(|at| self.views[part].0.columns[c as usize].keyword_at(at)).map(Cow::into_owned);
        plan.whole_key(&|_, c| self.code(part, row, c), &keyword)
    }

    /// A row's key as canonical bytes, as `Groups` compares keys; for groups in words as words, a keyword's
    /// as `split_by` has them.
    pub(crate) fn key_bytes(&mut self, part: usize, row: usize, m: &mut Meter) -> io::Result<&Vec<u8>> {
        if let Some(plan) = &self.asked.words {
            let (mut bytes, mut marks, mut refused) = (std::mem::take(&mut self.bytes), self.marks.take(), None);
            bytes.clear();
            let word = |i: usize, c: u16, kind: &ColumnKind| match kind {
                ColumnKind::Keyword => {
                    let at = self.place(part, row, c)?; // (first: a part can lack the column)
                    let marks = marks.as_mut().expect("rows with keywords are split by `split_by`");
                    let mark = marks.mark(i, &self.views[part].0.columns[c as usize], part, at, m);
                    mark.unwrap_or_else(|e| { refused = Some(e); None }).map(|x| x as u64)
                }
                _ => self.code(part, row, c),
            };
            plan.key_into(word, &mut bytes);
            (self.bytes, self.marks) = (bytes, marks);
            return refused.map_or(Ok(&self.bytes), Err);
        }
        let Rows { views, asked, dict_keys, blk, key, bytes, memo, .. } = self;
        let idx = views[part].0;
        let value = |c: u16| value(idx, blk, row, c);
        if dict_keys[part] {
            memo.key(idx, &asked.keys, part, row, &value, bytes, m)?;
        } else {
            key.clear(); // (`add` leaves a key that no group took)
            asked.keys.iter().try_for_each(|k| agg::key_value(k, &value).map(|v| key.push(v)))?;
            bytes.clear();
            agg::key_into(key, bytes);
            key.clear();
        }
        Ok(bytes)
    }

    /// Adds a row to `groups`, which are held in words: `pass` as `add`'s.
    #[inline]
    pub(crate) fn add_words(&self, groups: &mut Groups, part: usize, row: usize, pass: &dyn Fn(usize) -> bool) -> io::Result<()> {
        groups.flat.as_mut().expect("held in words").add(self, part, row, pass, &mut groups.cx.meter)
    }

    /// Adds rows `m` of block `b` to `groups`, which are held in words. (A function of its own: with this
    /// loop in it, the block of the others is a call from each visit.)
    #[inline(never)]
    fn add_block_words(&self, groups: &mut Groups, beside: &Beside, part: usize, b: u32, mut m: u64) -> io::Result<()> {
        groups.flat.as_mut().expect("held in words").block(self, part, m, &mut groups.cx.meter)?;
        while m != 0 {
            let r = m.trailing_zeros();
            let holds = |i: usize| self.asked.per_agg[i].iter().all(|&f| beside.masks[f][part][b as usize] >> r & 1 == 1);
            self.add_words(groups, part, (b << seg::SHIFT | r) as usize, &holds)?;
            m &= m - 1;
        }
        Ok(())
    }

    /// A row's value in column `c`, of a kind that `flat::code_of` takes, as its code; None for NULL
    /// alone. Groups in words read int, date, timestamps and bool by it, and `Spiller::code` a float too.
    #[inline]
    pub(crate) fn code(&self, part: usize, row: usize, c: u16) -> Option<u64> {
        match self.views[part].0.columns.get(c as usize).filter(|col| !col.coded()) {
            Some(col) => col.plain_code(row),
            None => code_of(&self.value(part, row, c)),
        }
    }

    /// Where a row's keyword is in column `c` (`ColumnData::keyword_place`), for groups in words. None for
    /// NULL.
    #[inline]
    pub(crate) fn place(&self, part: usize, row: usize, c: u16) -> Option<u32> {
        match self.blk.iter().find(|x| x.0 == c) {
            Some((_, ok, codes)) => (ok >> (row & 63) & 1 == 1).then(|| u32::try_from(codes[row & 63]).unwrap_or(u32::MAX)),
            None => self.views[part].0.columns.get(c as usize).and_then(|col| col.keyword_place(row)),
        }
    }

    /// `place` for all rows of the block at hand, where it was unpacked: which have one, and theirs.
    pub(crate) fn places(&self, c: u16) -> Option<(u64, &[u64; 64])> {
        self.blk.iter().find(|x| x.0 == c).map(|x| (x.1, &x.2))
    }

    /// Whether a row's value in column `c` is NULL.
    pub(crate) fn is_null(&self, part: usize, row: usize, c: u16) -> bool {
        match self.blk.iter().find(|x| x.0 == c) {
            Some((_, ok, _)) => ok >> (row & 63) & 1 == 0,
            None => self.views[part].0.columns.get(c as usize).is_none_or(|col| col.is_null(row)),
        }
    }

    /// Adds a row to `groups`, which aren't held in words: `pass` says which aggregates' FILTERs hold, `score` its score.
    #[inline]
    pub(crate) fn add(&mut self, groups: &mut Groups, part: usize, row: usize, pass: &dyn Fn(usize) -> bool, score: &dyn Fn(u64) -> f32) -> io::Result<()> {
        let Rows { views, asked, dict_keys, blk, key, bytes, memo, .. } = self;
        let idx = views[part].0;
        let value = |c: u16| value(idx, blk, row, c);
        let codes = |c: u16, f: &mut dyn FnMut(Option<u64>)| idx.columns.get(c as usize).and_then(|col| col.dict_codes(row, f));
        if dict_keys[part] {
            memo.key(idx, &asked.keys, part, row, &value, bytes, &mut groups.cx.meter)?;
            let make = || {
                let mut made = reserved(asked.keys.len())?;
                made.extend(asked.keys.iter().map(|k| value(k.col())));
                Ok(made)
            };
            groups.add(idx.id(row), part as u32, KeyIn::Bytes(bytes, &make), &value, pass, score, &codes)
        } else {
            asked.keys.iter().try_for_each(|k| agg::key_value(k, &value).map(|v| key.push(v)))?;
            groups.add(idx.id(row), part as u32, KeyIn::Values(key), &value, pass, score, &codes)
        }
    }
}

/// Row `row`'s value in column `c`: from its block's codes in `blk`, where `Rows::unpack` read them.
#[inline(always)]
fn value(idx: &seg::Index, blk: &[(u16, u64, [u64; 64])], row: usize, c: u16) -> Value<'static> {
    match blk.iter().find(|x| x.0 == c) {
        // its code, or NULL
        Some((_, ok, codes)) => match ok >> (row & 63) & 1 {
            1 => idx.columns[c as usize].code_value(codes[row & 63]),
            _ => Value::Null,
        },
        None => idx.columns.get(c as usize).map_or(Value::Null, |col| col.value(row)),
    }
}

/// The canonical bytes of dictionary codes met as keys, per part and key. Only a cache: it takes at
/// most an eighth of the budget it is made under, and a code it has no room for is read from the
/// dictionary again.
struct Memo {
    slots: Vec<Vec<Option<Box<[u8]>>>>,
    held: usize,
    most: usize,
}

impl Memo {
    fn new(n: usize, m: &mut Meter) -> io::Result<Memo> {
        let mut slots = m.exact(n)?;
        slots.resize_with(n, Vec::new);
        Ok(Memo { slots, held: 0, most: m.share(8) })
    }

    /// The key of `row` as canonical bytes, into `bytes` (cleared first): one key's as they are,
    /// several each after its length.
    fn key(&mut self, idx: &seg::Index, keys: &[GroupKey], part: usize, row: usize, value: &dyn Fn(u16) -> Value<'static>, bytes: &mut Vec<u8>, m: &mut Meter) -> io::Result<()> {
        bytes.clear();
        for (i, k) in keys.iter().enumerate() {
            let at = bytes.len();
            if keys.len() > 1 {
                bytes.extend([0; 4]);
            }
            let col = idx.columns.get(k.col() as usize);
            let mut code = None;
            let dict = col.filter(|c| c.is_dict() && c.dict_codes(row, &mut |x| code = x).is_some());
            match (dict, code) {
                (Some(col), Some(x)) => {
                    let slot = &mut self.slots[part * keys.len() + i];
                    match slot.get(x as usize) {
                        Some(Some(b)) => bytes.extend_from_slice(b),
                        _ => {
                            let from = bytes.len();
                            if !col.dict_canon(x, bytes) {
                                Value::Null.encode(bytes);
                            }
                            keep(slot, &mut self.held, self.most, x as usize, &bytes[from..], m)?;
                        }
                    }
                }
                _ => agg::canon_into(&value(k.col()), bytes),
            }
            if keys.len() > 1 {
                let n = (bytes.len() - at - 4) as u32;
                bytes[at..at + 4].copy_from_slice(&n.to_le_bytes());
            }
        }
        Ok(())
    }
}

/// Keeps `bytes` in `slot` for code `x`, if what the memo holds stays within `most`.
#[inline(never)]
fn keep(slot: &mut Vec<Option<Box<[u8]>>>, held: &mut usize, most: usize, x: usize, bytes: &[u8], m: &mut Meter) -> io::Result<()> {
    const SIZE: usize = std::mem::size_of::<Option<Box<[u8]>>>();
    let old = slot.capacity();
    // (a slot that grows is held twice while it moves)
    let grown = if x < old { 0 } else { (2 * old).max(x + 1).max(4) * SIZE };
    if held.saturating_add(grown).saturating_add(bytes.len()) > most || m.passes(grown + bytes.len()) {
        return Ok(());
    }
    if slot.len() <= x {
        m.room(slot, x + 1 - slot.len())?;
        slot.resize_with(x + 1, || None);
    }
    slot[x] = Some(m.boxed(bytes)?);
    *held = *held + bytes.len() + (slot.capacity() - old) * SIZE;
    Ok(())
}
