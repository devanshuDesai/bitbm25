//! Executing a multi-source scan (spec "Sources and the two plan forms", "Execution order"): each
//! streamed bitbm25 source's search drained and sorted by id, each bitmap source's TIDs (Task 18),
//! the candidates their intersection or union in heap order, each candidate's leaf values from the sources that returned it (a union's
//! other sources' leaves not TRUE, decided per row by `Inner::not_true_value`), probed sources
//! searched in batches of candidates when scores are needed (else their leaves are evaluated by
//! the quals' `leaf()`), and the score replayed over the whole tree (`Tree::multi_score`).
//! With the query ordered by score, rows come best first instead (spec "Top-k": NRA over an
//! intersect's driving sources, TA over a union's, `TopK`); with column keys all in one driving
//! source, in that source's order (`Keyed`).

use std::collections::{BinaryHeap, HashMap, HashSet, VecDeque};

use bitbm25::{Cursor, Search, Truth};

use crate::diag::{raise_engine, EngineAt};
use crate::scan::multi::Form;
use crate::scan::pred::Tree;

/// A streamed bitbm25 source's search and each logical leaf's engine leaf in it.
pub(crate) struct Searched {
    pub(crate) src: u8,
    pub(crate) search: Search,
    pub(crate) engine_idx: Vec<Option<usize>>,
}

/// A candidate: its id, score, the leaves' values known now (None: evaluated when asked) and
/// which of those are known not TRUE (a union source that didn't return the row).
pub(crate) struct Row {
    pub(crate) id: u64,
    pub(crate) score: f32,
    pub(crate) truths: Vec<Option<Truth>>,
    pub(crate) not_true: Vec<bool>,
}

pub(crate) struct Merge {
    out: Out,
    /// Rows each streamed source returned, candidates probed, and each bitmap's exact and lossy
    /// pages, for EXPLAIN ANALYZE.
    pub(crate) read: Vec<(u8, u64)>,
    pub(crate) probes: u64,
    pub(crate) pages: Vec<(u8, u64, u64)>,
}

/// A bitmap source's ids in heap order (a lossy page's: every line pointer the page may hold) and
/// its exact and lossy pages.
pub(crate) struct BitmapIds {
    pub(crate) src: u8,
    pub(crate) ids: Vec<u64>,
    pub(crate) exact: u64,
    pub(crate) lossy: u64,
}

/// The ids of `tbm` (freed here), iterated per Postgres version (ruling 22).
pub(crate) unsafe fn bitmap_ids(src: u8, tbm: *mut pgrx::pg_sys::TIDBitmap) -> BitmapIds {
    use pgrx::pg_sys;
    let mut b = BitmapIds { src, ids: Vec::new(), exact: 0, lossy: 0 };
    let mut page = |block: pg_sys::BlockNumber, offsets: Option<&[pg_sys::OffsetNumber]>| {
        let base = (block as u64) << 16;
        match offsets {
            // ponytail: a lossy page's every possible line pointer; the heap fetch skips the
            // ones that hold no chain root
            None => {
                b.lossy += 1;
                b.ids.extend((1..=pg_sys::MaxHeapTuplesPerPage as u64).map(|o| base | o));
            }
            Some(o) => {
                b.exact += 1;
                b.ids.extend(o.iter().map(|&o| base | o as u64));
            }
        }
    };
    // SAFETY: a bitmap a bitmap index scan returned, iterated once and freed.
    unsafe {
        #[cfg(feature = "pg18")]
        {
            let it = pg_sys::tbm_begin_private_iterate(tbm);
            let mut res: pg_sys::TBMIterateResult = std::mem::zeroed();
            let mut offs = [0 as pg_sys::OffsetNumber; pg_sys::TBM_MAX_TUPLES_PER_PAGE as usize];
            while pg_sys::tbm_private_iterate(it, &mut res) {
                if res.lossy {
                    page(res.blockno, None);
                } else {
                    let n = pg_sys::tbm_extract_page_tuple(&mut res, offs.as_mut_ptr(), offs.len() as u32);
                    page(res.blockno, Some(&offs[..n.max(0) as usize]));
                }
            }
            pg_sys::tbm_end_private_iterate(it);
        }
        #[cfg(feature = "pg17")]
        {
            let it = pg_sys::tbm_begin_iterate(tbm);
            loop {
                let res = pg_sys::tbm_iterate(it);
                if res.is_null() {
                    break;
                }
                if (*res).ntuples < 0 {
                    page((*res).blockno, None);
                } else {
                    page((*res).blockno, Some((*res).offsets.as_slice((*res).ntuples as usize)));
                }
            }
            pg_sys::tbm_end_iterate(it);
        }
        pg_sys::tbm_free(tbm);
    }
    b
}

enum Out {
    /// Every candidate, in heap order (or by score, ruling 19).
    Rows(std::vec::IntoIter<Row>),
    TopK(Box<TopK>),
    Keyed(Box<Keyed>),
}

impl Merge {
    pub(crate) fn next(&mut self) -> Option<Row> {
        match &mut self.out {
            Out::Rows(it) => it.next(),
            Out::TopK(t) => t.next(&mut self.read, &mut self.probes),
            Out::Keyed(k) => k.next(&mut self.read, &mut self.probes),
        }
    }
}

/// Adds `n` rows read to source `src`'s count.
fn count(read: &mut [(u8, u64)], src: u8, n: u64) {
    if let Some(r) = read.iter_mut().find(|r| r.0 == src) {
        r.1 += n;
    }
}

/// A source row's values into the row's: each logical leaf's engine leaf `engine_idx[i]`.
fn fill(engine_idx: &[Option<usize>], leaves: &[Truth], contributions: &[Vec<f64>], truths: &mut [Option<Truth>], into: &mut [Vec<f64>]) {
    for (i, e) in engine_idx.iter().enumerate() {
        if let Some(e) = *e {
            truths[i] = leaves.get(e).copied();
            if let Some(c) = into.get_mut(i) {
                *c = contributions.get(e).cloned().unwrap_or_default();
            }
        }
    }
}

/// Probes each row in each of `probes` (per batch of rows): their leaves' values and
/// contributions. Returns the candidates probed.
unsafe fn probe_into(heap: pgrx::pg_sys::Relation, estate: *mut pgrx::pg_sys::EState, rows: &mut [(Row, Vec<Vec<f64>>)], probes: &[crate::scan::matcher::BatchSource]) -> u64 {
    let mut probed = 0;
    if probes.is_empty() {
        return 0;
    }
    for chunk in rows.chunks_mut(crate::scan::matcher::BATCH) {
        let ids: Vec<u64> = chunk.iter().map(|r| r.0.id).collect();
        probed += ids.len() as u64;
        for src in probes {
            // SAFETY: the scan's open heap and executor state.
            let got = unsafe { crate::scan::matcher::probe_rows(heap, estate, src, &ids) };
            for ((row, contributions), hit) in chunk.iter_mut().zip(got) {
                let Some((t, c)) = hit else { continue };
                fill(&src.engine_idx, &t, &c, &mut row.truths, contributions);
            }
        }
    }
    probed
}

/// A streamed source read in its cursor's order.
struct Stream {
    src: u8,
    cursor: Cursor,
    engine_idx: Vec<Option<usize>>,
    /// The last row's score (none before the first).
    last: Option<f32>,
    done: bool,
}

impl Stream {
    fn next(&mut self) -> Option<(u64, f32, Vec<Truth>, Vec<Vec<f64>>)> {
        match self.cursor.next() {
            None => {
                self.done = true;
                None
            }
            Some(h) => {
                let (id, score) = h.unwrap_or_else(|e| raise_engine(e, EngineAt::Other));
                self.last = Some(score);
                Some((id, score, self.cursor.leaves().to_vec(), self.cursor.contributions().to_vec()))
            }
        }
    }

    fn started(&self) -> bool {
        self.done || self.last.is_some()
    }
}

/// A row ready to output, the best first: score descending, then id ascending.
struct Ready(Row);

impl PartialEq for Ready {
    fn eq(&self, o: &Self) -> bool {
        self.cmp(o).is_eq()
    }
}
impl Eq for Ready {}
impl PartialOrd for Ready {
    fn partial_cmp(&self, o: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for Ready {
    fn cmp(&self, o: &Self) -> std::cmp::Ordering {
        self.0.score.total_cmp(&o.0.score).then(o.0.id.cmp(&self.0.id))
    }
}

/// An incomplete NRA row: each stream's score of it (none: not yet returned), and its values.
type Partial = (Vec<Option<f32>>, Vec<Option<Truth>>, Vec<Vec<f64>>);

/// Top-k by score across sources (spec "Top-k"): the streams read best first, round-robin, a
/// row output once its `(score, id)` is strictly better than every bound. Intersect (NRA): a row
/// is complete once every stream has returned it; one missing from an exhausted stream is
/// dropped. Union (TA): a row first returned by one stream is probed in every other open stream
/// (an exhausted one never returned it: its leaves aren't TRUE there), so every row seen is
/// complete; the bitmaps are read once every stream is exhausted (their other rows score 0).
pub(crate) struct TopK {
    heap: pgrx::pg_sys::Relation,
    estate: *mut pgrx::pg_sys::EState,
    tree: Tree,
    union: bool,
    streams: Vec<Stream>,
    /// Intersect: the other driving sources' ids (filter-only sources, bitmaps), sorted.
    sets: Vec<Vec<u64>>,
    partial: HashMap<u64, Partial>,
    /// Union: each stream's probe, the rows seen, and the bitmaps not yet read.
    probes: Vec<crate::scan::matcher::BatchSource>,
    seen: HashSet<u64>,
    bitmaps: Vec<Vec<u64>>,
    ready: BinaryHeap<Ready>,
    /// Rows read from each stream a round (doubling).
    step: usize,
}

impl TopK {
    fn next(&mut self, read: &mut [(u8, u64)], probes: &mut u64) -> Option<Row> {
        loop {
            if let Some(top) = self.ready.peek() {
                if self.decided(top.0.score) {
                    return self.ready.pop().map(|r| r.0);
                }
            }
            if self.streams.iter().all(|s| s.done) {
                if !self.bitmaps.is_empty() {
                    self.read_bitmaps();
                    continue;
                }
                // every row is complete or dropped: the rest in order
                return self.ready.pop().map(|r| r.0);
            }
            self.round(read, probes);
        }
    }

    /// Whether a complete row scoring `score` is better than every row not yet complete.
    fn decided(&self, score: f32) -> bool {
        if !self.streams.iter().all(Stream::started) {
            return false;
        }
        let n = self.tree.leaves.len();
        if self.union {
            // a row never seen: at most the open streams' sum; a bitmap's row no stream
            // returns scores 0 (a tie waits for it)
            let open: Vec<f32> = self.streams.iter().filter(|s| !s.done).filter_map(|s| s.last).collect();
            (open.is_empty() || score > crate::scan::multi::bound_of(&open, n)) && (self.bitmaps.is_empty() || score > 0.0)
        } else {
            // a row never seen: at most the streams' sum, or none once one is exhausted
            if self.streams.iter().all(|s| !s.done) {
                let lasts: Vec<f32> = self.streams.iter().filter_map(|s| s.last).collect();
                if !(score > crate::scan::multi::bound_of(&lasts, n)) {
                    return false;
                }
            }
            // ponytail: every incomplete row's bound at each decision, O(rows seen); a heap of
            // bounds if it shows in a profile
            self.partial.values().all(|(own, ..)| {
                let b: Vec<f32> = own.iter().zip(&self.streams).map(|(o, s)| o.or(s.last).unwrap_or(0.0)).collect();
                score > crate::scan::multi::bound_of(&b, n)
            })
        }
    }

    /// Reads up to `step` rows from each open stream.
    fn round(&mut self, read: &mut [(u8, u64)], probes: &mut u64) {
        let step = self.step;
        self.step = (self.step * 2).min(crate::scan::matcher::BATCH);
        let (n, ns) = (self.tree.leaves.len(), self.streams.len());
        if !self.union {
            for j in 0..ns {
                for _ in 0..step {
                    if self.streams[j].done {
                        break;
                    }
                    let Some((id, score, lv, co)) = self.streams[j].next() else {
                        // exhausted: a row it never returned isn't in the intersection
                        self.partial.retain(|_, e| e.0[j].is_some());
                        break;
                    };
                    count(read, self.streams[j].src, 1);
                    if !self.sets.iter().all(|l| l.binary_search(&id).is_ok()) {
                        continue;
                    }
                    let e = match self.partial.entry(id) {
                        std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
                        // first seen after a stream is exhausted: not in that stream
                        std::collections::hash_map::Entry::Vacant(_) if self.streams.iter().any(|s| s.done) => continue,
                        std::collections::hash_map::Entry::Vacant(v) => v.insert((vec![None; ns], vec![None; n], vec![Vec::new(); n])),
                    };
                    e.0[j] = Some(score);
                    fill(&self.streams[j].engine_idx, &lv, &co, &mut e.1, &mut e.2);
                    if e.0.iter().all(Option::is_some) {
                        let (_, truths, contributions) = self.partial.remove(&id).expect("just filled");
                        let score = self.tree.multi_score(&truths, &contributions);
                        self.ready.push(Ready(Row { id, score, truths, not_true: vec![false; n] }));
                    }
                }
            }
            return;
        }
        // the round's new rows: values, and which streams returned each
        let mut new: Vec<(Row, Vec<Vec<f64>>, Vec<bool>)> = Vec::new();
        let mut at: HashMap<u64, usize> = HashMap::new();
        for j in 0..ns {
            for _ in 0..step {
                if self.streams[j].done {
                    break;
                }
                let Some((id, _, lv, co)) = self.streams[j].next() else { break };
                count(read, self.streams[j].src, 1);
                let p = match at.get(&id) {
                    Some(&p) => p,
                    None if self.seen.insert(id) => {
                        at.insert(id, new.len());
                        new.push((Row { id, score: 0.0, truths: vec![None; n], not_true: vec![false; n] }, vec![Vec::new(); n], vec![false; ns]));
                        new.len() - 1
                    }
                    // returned by a stream in an earlier round: complete already
                    None => continue,
                };
                let (row, contributions, by) = &mut new[p];
                fill(&self.streams[j].engine_idx, &lv, &co, &mut row.truths, contributions);
                by[j] = true;
            }
        }
        for j in 0..ns {
            let rows: Vec<usize> = (0..new.len()).filter(|&p| !new[p].2[j]).collect();
            if self.streams[j].done {
                // an exhausted stream that didn't return the row never will: none of its leaves
                // is TRUE there (FALSE or UNKNOWN, decided per row)
                for &p in &rows {
                    for (i, e) in self.streams[j].engine_idx.iter().enumerate() {
                        new[p].0.not_true[i] |= e.is_some();
                    }
                }
                continue;
            }
            for chunk in rows.chunks(crate::scan::matcher::BATCH) {
                let ids: Vec<u64> = chunk.iter().map(|&p| new[p].0.id).collect();
                *probes += ids.len() as u64;
                // SAFETY: the scan's open heap and executor state.
                let got = unsafe { crate::scan::matcher::probe_rows(self.heap, self.estate, &self.probes[j], &ids) };
                for (&p, hit) in chunk.iter().zip(got) {
                    let (row, contributions, _) = &mut new[p];
                    match hit {
                        Some((t, c)) => fill(&self.probes[j].engine_idx, &t, &c, &mut row.truths, contributions),
                        // not in this source's rows: none of its leaves is TRUE (as an exhausted
                        // stream's, decided per row by `not_true_value`, no per-row analysis)
                        None => {
                            for (i, e) in self.probes[j].engine_idx.iter().enumerate() {
                                row.not_true[i] |= e.is_some();
                            }
                        }
                    }
                }
            }
        }
        for (mut row, contributions, _) in new {
            row.score = self.tree.multi_score(&row.truths, &contributions);
            self.ready.push(Ready(row));
        }
    }

    /// The bitmaps' rows no stream returned: no leaf TRUE (each would be in its source's
    /// stream), score 0.
    fn read_bitmaps(&mut self) {
        let n = self.tree.leaves.len();
        let held: Vec<bool> = (0..n).map(|i| self.streams.iter().any(|s| s.engine_idx.get(i).is_some_and(Option::is_some))).collect();
        let mut ids: Vec<u64> = std::mem::take(&mut self.bitmaps).concat();
        ids.sort_unstable();
        ids.dedup();
        for id in ids {
            if !self.seen.contains(&id) {
                self.ready.push(Ready(Row { id, score: 0.0, truths: vec![None; n], not_true: held.clone() }));
            }
        }
    }
}

/// Top-k by score over `form` (spec "Top-k"): each scored streamed source a stream (intersect:
/// the driving sources with leaves; union: every streamed source, `probes` each one's probe in
/// the same order); an intersect's filter-only sources and bitmaps read whole as id sets.
pub(crate) fn top_k(heap: pgrx::pg_sys::Relation, estate: *mut pgrx::pg_sys::EState, tree: &Tree, form: &Form, searched: Vec<Searched>, bitmaps: Vec<BitmapIds>, probes: Vec<crate::scan::matcher::BatchSource>) -> Merge {
    let union = matches!(form, Form::Union);
    let (mut read, mut streams, mut sets) = (Vec::new(), Vec::new(), Vec::new());
    for s in searched {
        if union || s.engine_idx.iter().any(Option::is_some) {
            read.push((s.src, 0));
            streams.push(Stream { src: s.src, cursor: s.search.cursor(), engine_idx: s.engine_idx, last: None, done: false });
        } else {
            let ids: Vec<u64> = drain(s.search, false, false).into_iter().map(|r| r.0).collect();
            read.push((s.src, ids.len() as u64));
            sets.push(ids);
        }
    }
    let pages = bitmaps.iter().map(|b| (b.src, b.exact, b.lossy)).collect();
    read.extend(bitmaps.iter().map(|b| (b.src, b.ids.len() as u64)));
    let bitmaps: Vec<Vec<u64>> = bitmaps.into_iter().map(|b| b.ids).collect();
    let bitmaps = if union {
        bitmaps
    } else {
        sets.extend(bitmaps);
        Vec::new()
    };
    let t = TopK { heap, estate, tree: tree.clone(), union, streams, sets, partial: HashMap::new(), probes, seen: HashSet::new(), bitmaps, ready: BinaryHeap::new(), step: 16 };
    Merge { out: Out::TopK(Box::new(t)), read, probes: 0, pages }
}

/// An intersect in one driving source's column-key order (spec "Top-k", column keys): that
/// source streams; the other driving sources are read whole first (their values by id, the
/// bitmaps' ids); probed sources answer per batch.
pub(crate) struct Keyed {
    heap: pgrx::pg_sys::Relation,
    estate: *mut pgrx::pg_sys::EState,
    tree: Tree,
    stream: Stream,
    others: Vec<(Vec<Option<usize>>, Hits)>,
    sets: Vec<Vec<u64>>,
    probes: Vec<crate::scan::matcher::BatchSource>,
    buf: VecDeque<Row>,
    scores: bool,
    step: usize,
}

impl Keyed {
    fn next(&mut self, read: &mut [(u8, u64)], probed: &mut u64) -> Option<Row> {
        let n = self.tree.leaves.len();
        while self.buf.is_empty() && !self.stream.done {
            let mut rows: Vec<(Row, Vec<Vec<f64>>)> = Vec::new();
            let want = self.step;
            self.step = (self.step * 2).min(crate::scan::matcher::BATCH);
            while rows.len() < want {
                let Some((id, _, lv, co)) = self.stream.next() else { break };
                count(read, self.stream.src, 1);
                if !self.sets.iter().all(|l| l.binary_search(&id).is_ok()) {
                    continue;
                }
                let (mut truths, mut contributions) = (vec![None; n], vec![Vec::new(); n]);
                fill(&self.stream.engine_idx, &lv, &co, &mut truths, &mut contributions);
                let mut all = true;
                for (idx, hits) in &self.others {
                    match hits.binary_search_by_key(&id, |h| h.0) {
                        Ok(p) => fill(idx, &hits[p].1, &hits[p].2, &mut truths, &mut contributions),
                        Err(_) => {
                            all = false;
                            break;
                        }
                    }
                }
                if all {
                    rows.push((Row { id, score: 0.0, truths, not_true: vec![false; n] }, contributions));
                }
            }
            // SAFETY: the scan's open heap and executor state.
            *probed += unsafe { probe_into(self.heap, self.estate, &mut rows, &self.probes) };
            for (mut r, c) in rows {
                if self.scores {
                    r.score = self.tree.multi_score(&r.truths, &c);
                }
                self.buf.push_back(r);
            }
        }
        self.buf.pop_front()
    }
}

/// The intersect of `searched` (driving) and `bitmaps` in source `key`'s order (its search
/// already ordered by the column keys).
#[allow(clippy::too_many_arguments)]
pub(crate) fn keyed(heap: pgrx::pg_sys::Relation, estate: *mut pgrx::pg_sys::EState, tree: &Tree, key: u8, searched: Vec<Searched>, bitmaps: Vec<BitmapIds>, probes: Vec<crate::scan::matcher::BatchSource>, leaves: bool, scores: bool) -> Merge {
    let (mut read, mut others, mut stream) = (Vec::new(), Vec::new(), None);
    for s in searched {
        if s.src == key {
            read.push((s.src, 0));
            stream = Some(Stream { src: s.src, cursor: s.search.cursor(), engine_idx: s.engine_idx, last: None, done: false });
        } else {
            let h = drain(s.search, leaves, scores);
            read.push((s.src, h.len() as u64));
            others.push((s.engine_idx, h));
        }
    }
    let pages = bitmaps.iter().map(|b| (b.src, b.exact, b.lossy)).collect();
    read.extend(bitmaps.iter().map(|b| (b.src, b.ids.len() as u64)));
    let sets = bitmaps.into_iter().map(|b| b.ids).collect();
    let k = Keyed { heap, estate, tree: tree.clone(), stream: stream.expect("the key source drives"), others, sets, probes, buf: VecDeque::new(), scores, step: 16 };
    Merge { out: Out::Keyed(Box::new(k)), read, probes: 0, pages }
}

/// A source's rows: (id, its engine leaves' values, their contributions), sorted by id.
type Hits = Vec<(u64, Vec<Truth>, Vec<Vec<f64>>)>;

fn drain(search: Search, leaves: bool, scores: bool) -> Hits {
    fn raise<T>(e: std::io::Error) -> T {
        raise_engine(e, EngineAt::Other)
    }
    let mut rows = Vec::new();
    if leaves || scores {
        let mut c = search.cursor();
        while let Some(h) = c.next() {
            let (id, _) = h.unwrap_or_else(raise);
            rows.push((id, if leaves { c.leaves().to_vec() } else { Vec::new() }, if scores { c.contributions().to_vec() } else { Vec::new() }));
        }
    } else {
        search
            .for_each(|id| {
                rows.push((id, Vec::new(), Vec::new()));
                std::ops::ControlFlow::Continue(())
            })
            .unwrap_or_else(raise);
    }
    rows.sort_unstable_by_key(|r| r.0); // heap order
    rows
}

/// The candidates of `form` over the streamed sources and the bitmaps, in heap order, with each
/// row's values and score. `probes`: the probed sources (intersect, scores needed), searched per
/// batch of candidates. `by_score`: sorted by score descending, then id (ruling 19's fallback).
#[allow(clippy::too_many_arguments)]
pub(crate) unsafe fn merge(heap: pgrx::pg_sys::Relation, estate: *mut pgrx::pg_sys::EState, tree: &Tree, form: &Form, searched: Vec<Searched>, bitmaps: Vec<BitmapIds>, probes: Vec<crate::scan::matcher::BatchSource>, leaves: bool, scores: bool, by_score: bool) -> Merge {
    let n = tree.leaves.len();
    let srcs: Vec<(u8, Vec<Option<usize>>)> = searched.iter().map(|s| (s.src, s.engine_idx.clone())).collect();
    let hits: Vec<Hits> = searched.into_iter().map(|s| drain(s.search, leaves, scores)).collect();
    let pages = bitmaps.iter().map(|b| (b.src, b.exact, b.lossy)).collect();
    // every list's ids: the searched sources' (`hits`, by the same position), then the bitmaps'
    let mut read: Vec<(u8, u64)> = srcs.iter().zip(&hits).map(|((k, _), h)| (*k, h.len() as u64)).collect();
    read.extend(bitmaps.iter().map(|b| (b.src, b.ids.len() as u64)));
    let lists: Vec<Vec<u64>> = hits.iter().map(|h| h.iter().map(|r| r.0).collect()).chain(bitmaps.into_iter().map(|b| b.ids)).collect();
    // each candidate: its id and, per list, its position there
    let mut found: Vec<(u64, Vec<Option<usize>>)> = Vec::new();
    match form {
        Form::Intersect { .. } => {
            let lead = (0..lists.len()).min_by_key(|&j| lists[j].len()).expect("a driving source");
            let mut at = vec![0usize; lists.len()];
            'rows: for (p, &id) in lists[lead].iter().enumerate() {
                let mut f = vec![None; lists.len()];
                f[lead] = Some(p);
                for (j, l) in lists.iter().enumerate() {
                    if j == lead {
                        continue;
                    }
                    at[j] += l[at[j]..].partition_point(|&x| x < id);
                    match l.get(at[j]) {
                        Some(&x) if x == id => f[j] = Some(at[j]),
                        _ => continue 'rows,
                    }
                }
                found.push((id, f));
            }
        }
        Form::Union => {
            let mut at = vec![0usize; lists.len()];
            while let Some(id) = lists.iter().zip(&at).filter_map(|(l, &a)| l.get(a).copied()).min() {
                let f = (0..lists.len())
                    .map(|j| {
                        let here = lists[j].get(at[j]) == Some(&id);
                        at[j] += here as usize;
                        here.then(|| at[j] - 1)
                    })
                    .collect();
                found.push((id, f));
            }
        }
    }
    drop(lists);
    let mut rows: Vec<(Row, Vec<Vec<f64>>)> = found
        .into_iter()
        .map(|(id, f)| {
            let (mut truths, mut not_true) = (vec![None; n], vec![false; n]);
            let mut contributions = if scores { vec![Vec::new(); n] } else { Vec::new() };
            for (j, (_, engine_idx)) in srcs.iter().enumerate() {
                for (i, e) in engine_idx.iter().enumerate() {
                    let Some(e) = *e else { continue };
                    match f[j] {
                        Some(p) => {
                            truths[i] = hits[j][p].1.get(e).copied();
                            if scores {
                                contributions[i] = hits[j][p].2.get(e).cloned().unwrap_or_default();
                            }
                        }
                        // a union source that didn't return the row: none of its leaves is TRUE
                        None => not_true[i] = true,
                    }
                }
            }
            (Row { id, score: 0.0, truths, not_true }, contributions)
        })
        .collect();
    drop(hits);
    // SAFETY: the scan's open heap and executor state.
    let probed = unsafe { probe_into(heap, estate, &mut rows, &probes) };
    let mut out: Vec<Row> = rows
        .into_iter()
        .map(|(mut r, c)| {
            if scores {
                r.score = tree.multi_score(&r.truths, &c);
            }
            r
        })
        .collect();
    if by_score {
        out.sort_by(|a, b| b.score.total_cmp(&a.score).then(a.id.cmp(&b.id)));
    }
    Merge { out: Out::Rows(out.into_iter()), read, probes: probed, pages }
}
