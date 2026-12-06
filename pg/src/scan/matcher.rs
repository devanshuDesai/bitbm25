//! The matcher scan (spec "Calls made"): for a tree the index can't narrow, a heap sequential
//! scan under the query's snapshot, in batches of 1,024 rows. Each batch is built into an
//! in-memory segment under the index's schema (ids are the ctids) and searched with the scan's
//! candidate tree and the index's statistics, so every row comes back with its exact score over
//! the satisfied leaves and every leaf's value; Postgres's quals decide.
//!
//! ponytail: each batch analyzes its rows again. The ceiling is that the scan is O(table) by
//! design (the spec's "exact and slow").

use std::collections::HashMap;
use std::sync::Arc;

use bitbm25::{Part, Pred, Schema, Search, Truth};
use pgrx::prelude::*;

use crate::descriptor::Descriptor;
use crate::scan::pred::Tree;
use crate::diag::{raise_engine, EngineAt};
use crate::ids::pack;

const BATCH: usize = 1024;

fn raise<T>(e: std::io::Error) -> T {
    raise_engine(e, EngineAt::Other)
}

/// One index a matcher scan searches each batch under (leaves on several indexes: one per index).
#[derive(Clone)]
pub(crate) struct BatchSource {
    pub(crate) index: pg_sys::Relation,
    pub(crate) desc: Arc<Descriptor>,
    pub(crate) schema: Arc<Schema>,
    pub(crate) pred: Pred,
    pub(crate) stats: bitbm25::CollectionStats,
    /// Several sources: each logical leaf's engine leaf in `pred` (this source's leaves only).
    pub(crate) engine_idx: Vec<Option<usize>>,
}

struct Open {
    src: BatchSource,
    info: *mut pg_sys::IndexInfo,
    /// A partial index's predicate: rows outside it are skipped before their index values are
    /// computed (as a build skips them; the quals imply it, so none of them is an answer)
    predicate: *mut pg_sys::ExprState,
    types: Vec<pg_sys::Oid>,
}

pub(crate) struct Batches {
    scan: pg_sys::TableScanDesc,
    slot: *mut pg_sys::TupleTableSlot,
    estate: *mut pg_sys::EState,
    sources: Vec<Open>,
    /// Several sources: the plan's tree, whose replay (`Tree::multi_score`) is each row's score.
    tree: Option<Tree>,
    out: std::vec::IntoIter<(u64, f32, Vec<Truth>)>,
    done: bool,
}

impl Batches {
    /// A heap scan of `heap` under the query's snapshot, each batch searched under every source.
    /// One source (`tree` None): its search's score and engine leaves. Several: every logical
    /// leaf's value from its source and the score replayed over `tree`.
    pub(crate) unsafe fn new(heap: pg_sys::Relation, estate: *mut pg_sys::EState, sources: Vec<BatchSource>, tree: Option<Tree>) -> Batches {
        // SAFETY: the scan's open relations and executor state.
        unsafe {
            let scan = pg_sys::table_beginscan(heap, (*estate).es_snapshot, 0, std::ptr::null_mut());
            let slot = pg_sys::table_slot_create(heap, std::ptr::null_mut());
            let sources = sources
                .into_iter()
                .map(|src| {
                    let info = pg_sys::BuildIndexInfo(src.index);
                    let types = crate::row::key_types(&pgrx::PgRelation::from_pg(src.index));
                    let predicate = if (*info).ii_Predicate.is_null() { std::ptr::null_mut() } else { pg_sys::ExecPrepareQual((*info).ii_Predicate, estate) };
                    Open { src, info, predicate, types }
                })
                .collect();
            Batches { scan, slot, estate, sources, tree, out: Vec::new().into_iter(), done: false }
        }
    }

    /// The next row of the heap: (id, score, the leaves' values; empty if the search left it out).
    pub(crate) unsafe fn next(&mut self) -> Option<(u64, f32, Vec<Truth>)> {
        loop {
            if let Some(r) = self.out.next() {
                return Some(r);
            }
            if self.done {
                return None;
            }
            // SAFETY: as in `new`.
            unsafe { self.fill() };
        }
    }

    /// Reads the next batch of heap rows and searches them.
    unsafe fn fill(&mut self) {
        // SAFETY: the open scan, its slot, and the executor's per-tuple context.
        unsafe {
            let econtext = if (*self.estate).es_per_tuple_exprcontext.is_null() { pg_sys::MakePerTupleExprContext(self.estate) } else { (*self.estate).es_per_tuple_exprcontext };
            let mut builders: Vec<_> = self.sources.iter().map(|s| s.src.desc.builder()).collect();
            let mut ids = Vec::with_capacity(BATCH);
            let (mut values, mut isnull) = ([pg_sys::Datum::from(0); pg_sys::INDEX_MAX_KEYS as usize], [false; pg_sys::INDEX_MAX_KEYS as usize]);
            'rows: while ids.len() < BATCH {
                pgrx::check_for_interrupts();
                if !pg_sys::heap_getnextslot(self.scan, pg_sys::ScanDirection::ForwardScanDirection, self.slot) {
                    self.done = true;
                    break;
                }
                (*econtext).ecxt_scantuple = self.slot;
                for s in &self.sources {
                    if !s.predicate.is_null() {
                        let old = pg_sys::MemoryContextSwitchTo((*econtext).ecxt_per_tuple_memory);
                        let (d, isnull) = crate::scan::exec::eval(s.predicate, econtext);
                        pg_sys::MemoryContextSwitchTo(old);
                        if isnull || d.value() == 0 {
                            pg_sys::MemoryContextReset((*econtext).ecxt_per_tuple_memory);
                            continue 'rows;
                        }
                    }
                }
                let id = pack((*self.slot).tts_tid);
                for (s, b) in self.sources.iter().zip(&mut builders) {
                    pg_sys::FormIndexDatum(s.info, self.slot, self.estate, values.as_mut_ptr(), isnull.as_mut_ptr());
                    let row = crate::row::OwnedRow::from_datums(&s.src.desc, values.as_ptr(), isnull.as_ptr(), &s.types);
                    pg_sys::MemoryContextReset((*econtext).ecxt_per_tuple_memory);
                    // every row, one the index wouldn't hold too: its NULL fields make its leaves UNKNOWN
                    row.add_to(b, id).unwrap_or_else(raise);
                }
                ids.push(id);
            }
            if ids.is_empty() {
                self.out = Vec::new().into_iter();
                return;
            }
            // a leaf's build error was raised at its text by `start`'s statistics search, over the
            // same predicate and schema, before any batch runs
            let search = |s: &Open, b: bitbm25::Builder| {
                let seg = b.finish().unwrap_or_else(raise);
                Search::in_schema(s.src.schema.clone(), vec![Part::new(seg, None)], s.src.pred.clone()).unwrap_or_else(raise).with_stats(s.src.stats.clone())
            };
            let Some(tree) = &self.tree else {
                let mut found: HashMap<u64, (f32, Vec<Truth>)> = HashMap::new();
                if let (Some(s), Some(b)) = (self.sources.first(), builders.pop()) {
                    let mut c = search(s, b).cursor();
                    while let Some(h) = c.next() {
                        let (id, score) = h.unwrap_or_else(raise);
                        found.insert(id, (score, c.leaves().to_vec()));
                    }
                }
                self.out = ids.into_iter().map(|id| found.remove(&id).map_or((id, 0.0, Vec::new()), |(s, l)| (id, s, l))).collect::<Vec<_>>().into_iter();
                return;
            };
            let n = tree.leaves.len();
            let mut rows: HashMap<u64, (Vec<Option<Truth>>, Vec<Vec<f64>>)> = ids.iter().map(|&id| (id, (vec![None; n], vec![Vec::new(); n]))).collect();
            for (s, b) in self.sources.iter().zip(builders) {
                let mut c = search(s, b).with_contributions().cursor();
                while let Some(h) = c.next() {
                    let (id, _) = h.unwrap_or_else(raise);
                    let Some(r) = rows.get_mut(&id) else { continue };
                    for (i, j) in s.src.engine_idx.iter().enumerate() {
                        if let Some(j) = *j {
                            r.0[i] = c.leaves().get(j).copied();
                            r.1[i] = c.contributions().get(j).cloned().unwrap_or_default();
                        }
                    }
                }
            }
            self.out = ids
                .into_iter()
                .map(|id| {
                    let (truths, contributions) = rows.remove(&id).unwrap();
                    let score = tree.multi_score(&truths, &contributions);
                    // the leaves no source holds read as UNKNOWN here; `store` leaves them unset
                    (id, score, truths.into_iter().map(|t| t.unwrap_or(Truth::Unknown)).collect())
                })
                .collect::<Vec<_>>()
                .into_iter();
        }
    }

    /// Ends the heap scan (End or a rescan; never from an aborted query's memory callback).
    pub(crate) unsafe fn close(&mut self) {
        // SAFETY: the scan and slot `new` made, ended once.
        unsafe {
            if !self.scan.is_null() {
                pg_sys::heap_endscan(self.scan);
                pg_sys::ExecDropSingleTupleTableSlot(self.slot);
                self.scan = std::ptr::null_mut();
            }
        }
    }
}
