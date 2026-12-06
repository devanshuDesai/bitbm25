//! Executing a multi-source scan (spec "Sources and the two plan forms", "Execution order"): each
//! streamed bitbm25 source's search drained and sorted by id, each bitmap source's TIDs (Task 18),
//! the candidates their intersection or union in heap order, each candidate's leaf values from the sources that returned it (a union's
//! other sources' leaves not TRUE, decided per row by `Inner::not_true_value`), probed sources
//! searched in batches of candidates when scores are needed (else their leaves are evaluated by
//! the quals' `leaf()`), and the score replayed over the whole tree (`Tree::multi_score`).

use bitbm25::{Search, Truth};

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
    out: std::vec::IntoIter<Row>,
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

impl Merge {
    pub(crate) fn next(&mut self) -> Option<Row> {
        self.out.next()
    }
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
/// batch of candidates.
#[allow(clippy::too_many_arguments)]
pub(crate) unsafe fn merge(heap: pgrx::pg_sys::Relation, estate: *mut pgrx::pg_sys::EState, tree: &Tree, form: &Form, searched: Vec<Searched>, bitmaps: Vec<BitmapIds>, probes: Vec<crate::scan::matcher::BatchSource>, leaves: bool, scores: bool) -> Merge {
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
    let mut probed = 0;
    if !probes.is_empty() && !rows.is_empty() {
        for chunk in rows.chunks_mut(crate::scan::matcher::BATCH) {
            let ids: Vec<u64> = chunk.iter().map(|r| r.0.id).collect();
            probed += ids.len() as u64;
            for src in &probes {
                // SAFETY: the scan's open heap and executor state.
                let got = unsafe { crate::scan::matcher::probe_rows(heap, estate, src, &ids) };
                for ((row, contributions), hit) in chunk.iter_mut().zip(got) {
                    let Some((t, c)) = hit else { continue };
                    for (i, e) in src.engine_idx.iter().enumerate() {
                        if let Some(e) = *e {
                            row.truths[i] = t.get(e).copied();
                            contributions[i] = c.get(e).cloned().unwrap_or_default();
                        }
                    }
                }
            }
        }
    }
    let out: Vec<Row> = rows
        .into_iter()
        .map(|(mut r, c)| {
            if scores {
                r.score = tree.multi_score(&r.truths, &c);
            }
            r
        })
        .collect();
    Merge { out: out.into_iter(), read, probes: probed, pages }
}
