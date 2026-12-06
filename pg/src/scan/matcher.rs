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
use crate::diag::{raise_engine, EngineAt};
use crate::ids::pack;

const BATCH: usize = 1024;

fn raise<T>(e: std::io::Error) -> T {
    raise_engine(e, EngineAt::Other)
}

pub(crate) struct Batches {
    scan: pg_sys::TableScanDesc,
    slot: *mut pg_sys::TupleTableSlot,
    info: *mut pg_sys::IndexInfo,
    /// A partial index's predicate: rows outside it are skipped before their index values are
    /// computed (as a build skips them; the quals imply it, so none of them is an answer)
    predicate: *mut pg_sys::ExprState,
    estate: *mut pg_sys::EState,
    desc: Arc<Descriptor>,
    types: Vec<pg_sys::Oid>,
    schema: Arc<Schema>,
    pred: Pred,
    stats: bitbm25::CollectionStats,
    out: std::vec::IntoIter<(u64, f32, Vec<Truth>)>,
    done: bool,
}

impl Batches {
    /// A heap scan of `heap` under the query's snapshot, searched as `pred` with `stats`.
    pub(crate) unsafe fn new(heap: pg_sys::Relation, index: pg_sys::Relation, estate: *mut pg_sys::EState, desc: Arc<Descriptor>, schema: Arc<Schema>, pred: Pred, stats: bitbm25::CollectionStats) -> Batches {
        // SAFETY: the scan's open relations and executor state.
        unsafe {
            let scan = pg_sys::table_beginscan(heap, (*estate).es_snapshot, 0, std::ptr::null_mut());
            let slot = pg_sys::table_slot_create(heap, std::ptr::null_mut());
            let info = pg_sys::BuildIndexInfo(index);
            let types = crate::row::key_types(&pgrx::PgRelation::from_pg(index));
            let predicate = if (*info).ii_Predicate.is_null() { std::ptr::null_mut() } else { pg_sys::ExecPrepareQual((*info).ii_Predicate, estate) };
            Batches { scan, slot, info, predicate, estate, desc, types, schema, pred, stats, out: Vec::new().into_iter(), done: false }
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
            let mut builder = self.desc.builder();
            let mut ids = Vec::with_capacity(BATCH);
            let (mut values, mut isnull) = ([pg_sys::Datum::from(0); pg_sys::INDEX_MAX_KEYS as usize], [false; pg_sys::INDEX_MAX_KEYS as usize]);
            while ids.len() < BATCH {
                pgrx::check_for_interrupts();
                if !pg_sys::heap_getnextslot(self.scan, pg_sys::ScanDirection::ForwardScanDirection, self.slot) {
                    self.done = true;
                    break;
                }
                (*econtext).ecxt_scantuple = self.slot;
                if !self.predicate.is_null() {
                    let old = pg_sys::MemoryContextSwitchTo((*econtext).ecxt_per_tuple_memory);
                    let (d, isnull) = crate::scan::exec::eval(self.predicate, econtext);
                    pg_sys::MemoryContextSwitchTo(old);
                    if isnull || d.value() == 0 {
                        pg_sys::MemoryContextReset((*econtext).ecxt_per_tuple_memory);
                        continue;
                    }
                }
                pg_sys::FormIndexDatum(self.info, self.slot, self.estate, values.as_mut_ptr(), isnull.as_mut_ptr());
                let row = crate::row::OwnedRow::from_datums(&self.desc, values.as_ptr(), isnull.as_ptr(), &self.types);
                pg_sys::MemoryContextReset((*econtext).ecxt_per_tuple_memory);
                let id = pack((*self.slot).tts_tid);
                // every row, one the index wouldn't hold too: its NULL fields make its leaves UNKNOWN
                if let Some(b) = builder.as_mut() {
                    row.add_to(b, id).unwrap_or_else(raise);
                }
                ids.push(id);
            }
            let mut found: HashMap<u64, (f32, Vec<Truth>)> = HashMap::new();
            if let (Some(b), false) = (builder, ids.is_empty()) {
                let seg = b.finish().unwrap_or_else(raise);
                // a leaf's build error was raised at its text by `start`'s statistics search, over
                // the same predicate and schema, before any batch runs
                let search = Search::in_schema(self.schema.clone(), vec![Part::new(seg, None)], self.pred.clone()).unwrap_or_else(raise).with_stats(self.stats.clone());
                let mut c = search.cursor();
                while let Some(h) = c.next() {
                    let (id, score) = h.unwrap_or_else(raise);
                    found.insert(id, (score, c.leaves().to_vec()));
                }
            }
            self.out = ids.into_iter().map(|id| found.remove(&id).map_or((id, 0.0, Vec::new()), |(s, l)| (id, s, l))).collect::<Vec<_>>().into_iter();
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
