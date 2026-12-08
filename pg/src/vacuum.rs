//! VACUUM (spec "VACUUM"): `ambulkdelete` excludes the rows the heap is about to remove, through
//! the engine's `Exclusion`, under the structure lock; `amvacuumcleanup` flushes, merges what the
//! engine's `merge_plan` says, and recycles pages.

use pgrx::prelude::*;
use pgrx::PgRelation;

use crate::ids::unpack;
use crate::inject::injection_point;
use crate::page::chain::{write_exact, ChainWriter, WriteMode};
use crate::page::manifest::{read_manifest, structure_lock, swap, Delta, SegmentEntry};
use crate::page::meta::{new_chain_id, read_meta};
use crate::page::stamp::Kind;

/// `ambulkdelete`: asks `callback` about every row the index holds that isn't excluded yet, and
/// excludes those it says are dead. It holds the structure lock throughout:
/// 1. flushes the pending list, so every row is in a segment;
/// 2. has the engine extend each segment's exclusion (rows already excluded stay so, which makes
///    the several rounds of one VACUUM idempotent);
/// 3. writes the exclusions that grew as new chains and publishes them in one swap.
///
/// A callback that never says dead (the validation pass of CREATE INDEX CONCURRENTLY, which
/// collects every TID) publishes nothing.
pub(crate) unsafe fn bulk_delete(
    info: *mut pg_sys::IndexVacuumInfo,
    stats: *mut pg_sys::IndexBulkDeleteResult,
    callback: pg_sys::IndexBulkDeleteCallback,
    state: *mut std::ffi::c_void,
) -> *mut pg_sys::IndexBulkDeleteResult {
    // SAFETY: Postgres's arguments: the index open and locked for VACUUM, and its callback.
    unsafe {
        let index = PgRelation::from_pg((*info).index);
        let callback = callback.expect("ambulkdelete has a callback");
        let guard = structure_lock(&index, true).expect("waited for");
        crate::pending::flush_all(&index, &guard);
        injection_point(c"bitbm25-bulkdelete-after-flush");

        let view = crate::view::open_view(&index);
        let (mut grown, mut claims, mut live, mut removed) = (Vec::new(), Vec::new(), 0u64, 0u64);
        for (entry, part) in view.entries.iter().zip(&view.parts) {
            let mut asked = 0u32;
            let dead = |id: u64| {
                asked += 1;
                if asked % 4096 == 0 {
                    pgrx::check_for_interrupts();
                }
                let mut tid = unpack(id);
                // the callback may raise an error (validation's sort can): let pgrx carry it
                pg_sys::ffi::pg_guard_ffi_boundary(|| callback(&mut tid, state))
            };
            let ex = part.segment.exclude(part.exclusion.as_ref(), dead).unwrap_or_else(|e| crate::diag::raise_engine(e, crate::diag::EngineAt::Other));
            if ex.excluded() > entry.excluded {
                let mut bytes = Vec::new();
                ex.write_to(&mut bytes).expect("writing to memory");
                let (chain, crc, claim) = write_exact(&index, Kind::Exclusion, &bytes, || ());
                grown.push((entry.chain.chain_id, chain, ex.excluded(), crc));
                claims.push(claim);
                removed += ex.excluded() - entry.excluded;
            }
            live += entry.rows - ex.excluded();
        }
        injection_point(c"bitbm25-bulkdelete-before-swap");
        if !grown.is_empty() {
            swap(&index, Delta::ReplaceExclusions { exclusions: grown, claims });
        }
        drop(guard);

        let stats = if stats.is_null() { pg_sys::palloc0(std::mem::size_of::<pg_sys::IndexBulkDeleteResult>()).cast() } else { stats };
        (*stats).num_pages = pg_sys::RelationGetNumberOfBlocksInFork(index.as_ptr(), pg_sys::ForkNumber::MAIN_FORKNUM);
        (*stats).estimated_count = false;
        (*stats).num_index_tuples = live as f64;
        (*stats).tuples_removed += removed as f64;
        stats
    }
}

/// `amvacuumcleanup`: every VACUUM that doesn't skip index cleanup ends here (nothing for ANALYZE
/// alone). It flushes the pending list, merges, then moves retired chains past their horizon to
/// the free list (deleting their segments' cache files) and frees what dead writers had claimed.
pub(crate) unsafe fn cleanup(info: *mut pg_sys::IndexVacuumInfo, stats: *mut pg_sys::IndexBulkDeleteResult) -> *mut pg_sys::IndexBulkDeleteResult {
    // SAFETY: Postgres's arguments: the index open and locked for VACUUM.
    unsafe {
        if (*info).analyze_only {
            return stats;
        }
        let index = PgRelation::from_pg((*info).index);
        {
            let guard = structure_lock(&index, true).expect("waited for");
            crate::pending::flush_all(&index, &guard);
        }
        merge_all(&index);
        let meta = {
            let _guard = structure_lock(&index, true).expect("waited for");
            let incarnation = read_meta(&index).incarnation;
            for r in swap(&index, Delta::Recycle).recycled {
                if let Some((chain_id, crc)) = r.cache {
                    crate::cache::remove(&index, incarnation, chain_id, crc);
                }
            }
            swap(&index, Delta::ReclaimInFlight);
            read_meta(&index)
        };
        let m = read_manifest(&index, &meta);
        let stats = if stats.is_null() { pg_sys::palloc0(std::mem::size_of::<pg_sys::IndexBulkDeleteResult>()).cast() } else { stats };
        (*stats).num_pages = pg_sys::RelationGetNumberOfBlocksInFork(index.as_ptr(), pg_sys::ForkNumber::MAIN_FORKNUM);
        (*stats).estimated_count = false;
        (*stats).num_index_tuples = (m.segments.iter().map(|s| s.rows - s.excluded).sum::<u64>() + meta.pending.rows) as f64;
        (*stats).pages_free = m.free.len() as u32;
        stats
    }
}

/// The memory a VACUUM's merge may use: `maintenance_work_mem`, or `autovacuum_work_mem` in an
/// autovacuum worker when it is set.
fn budget() -> usize {
    // SAFETY: plain reads of GUCs and of this process's kind.
    let kb = unsafe {
        if pg_sys::MyBackendType == pg_sys::BackendType::B_AUTOVAC_WORKER && pg_sys::autovacuum_work_mem != -1 {
            pg_sys::autovacuum_work_mem
        } else {
            pg_sys::maintenance_work_mem
        }
    };
    kb as usize * 1024
}

/// Merges the groups `merge_plan` names until it names none this VACUUM can afford. Each merge
/// runs without the structure lock (only this VACUUM changes exclusions, and flushes only add
/// segments, so its inputs can't change under it) and is published with a swap that replaces
/// exactly its inputs.
///
/// The maintenance options (spec §9): under `max_merged_segment_size` a group of several segments
/// is merged in runs of consecutive members whose bytes fit it, a run of one left as it is (ruling
/// R27; a rewrite of one segment, which only drops rows, runs whatever its size); with
/// `target_segment_count` a run whose merge would leave fewer segments than that merges only its
/// newest members, as many as leave exactly that many (R26: merging stops at the target rather
/// than at nothing, so flushed segments can't pile up). A run with no row left is dropped.
fn merge_all(index: &PgRelation) {
    let o = crate::options::from_relation(index);
    let (budget, threshold) = (budget(), o.dead_percent_threshold);
    let target = o.target_segment_count.map_or(0, |t| usize::try_from(t).expect("a u32 fits usize"));
    let cap = o.max_merged_segment_kb.map(|kb| kb.saturating_mul(1024));
    let mut skipped = std::collections::HashSet::new();
    loop {
        let view = crate::view::open_view(index);
        let stats: Vec<_> = view.entries.iter().map(|e| e.stats()).collect();
        let mut count = view.entries.len();
        let mut merged = false;
        for group in bitbm25::merge_plan(&stats, threshold).iter().rev() {
            let runs: Vec<&[usize]> = if group.len() == 1 {
                vec![&group[..]]
            } else {
                let bytes: Vec<u64> = group.iter().map(|&i| view.entries[i].chain.bytes).collect();
                crate::build::split_by_cap(&bytes, cap).into_iter().filter(|r| r.len() >= 2).map(|r| &group[r]).collect()
            };
            for run in runs.into_iter().rev() {
                let live = |run: &[usize]| -> u64 { run.iter().map(|&i| view.entries[i].rows - view.entries[i].excluded).sum() };
                let run = if run.len() >= 2 && live(run) > 0 && count + 1 - run.len() < target {
                    // keep `target` segments: merge the newest `count + 1 - target` of the run
                    let keep = (count + 1).saturating_sub(target);
                    if keep < 2 {
                        continue;
                    }
                    &run[run.len() - keep..]
                } else {
                    run
                };
                let inputs: Vec<u64> = run.iter().map(|&i| view.entries[i].chain.chain_id).collect();
                if skipped.contains(&inputs) {
                    continue;
                }
                let live = live(run);
                let parts = run.iter().map(|&i| view.parts[i].clone()).collect();
                // (a run with no row left is dropped, not merged)
                let Some((output, claims)) = (if live == 0 { Some((None, Vec::new())) } else { merge(index, &view.desc, parts, budget).map(|(e, c)| (Some(e), c)) }) else {
                    skipped.insert(inputs);
                    continue;
                };
                count -= run.len() - usize::from(output.is_some());
                injection_point(c"bitbm25-merge-before-swap");
                let _guard = structure_lock(index, true).expect("waited for");
                swap(index, Delta::ReplaceSegments { inputs, output, claims });
                merged = true;
            }
        }
        if !merged {
            return;
        }
    }
}

/// One group merged into a new chain, written straight into claimed pages; None if the merge
/// needs more memory than `budget` (the group waits, and its deleted rows with it).
/// The merge runs under the index's current descriptor, so it ORs its inputs' impurity and
/// records the current schema identity.
fn merge(index: &PgRelation, desc: &crate::descriptor::Descriptor, parts: Vec<bitbm25::Part>, budget: usize) -> Option<(SegmentEntry, Vec<crate::page::alloc::Claim>)> {
    fn raise<T>(e: std::io::Error) -> T {
        crate::diag::raise_engine(e, crate::diag::EngineAt::Other)
    }
    let merge = bitbm25::Merge::in_schema(std::sync::Arc::new(desc.engine_schema()), parts).unwrap_or_else(raise);
    if merge.memory_needed() > budget {
        return None;
    }
    // SAFETY: the index's catalog row.
    let scratch = crate::build::scratch_dir(unsafe { (*(*index.as_ptr()).rd_rel).reltablespace });
    let mut w = ChainWriter::new(index, Kind::Segment, new_chain_id(index), WriteMode::Shared);
    let info = match merge.memory(budget).scratch(&scratch.0).interrupt(crate::diag::engine_interrupt).write_to(&mut w) {
        Ok(info) => info,
        Err(e) if e.kind() == std::io::ErrorKind::OutOfMemory => return None, // (it wrote nothing)
        Err(e) => raise(e),
    };
    let (chain, crc, claims) = w.finish().unwrap_or_else(raise);
    injection_point(c"bitbm25-merge-after-write");
    Some((SegmentEntry { chain, rows: info.rows, format_version: info.format_version, exclusion: None, excluded: 0, exclusion_crc: 0, header_crc: crc, pages: crate::page::alloc::written(&claims) }, claims))
}
