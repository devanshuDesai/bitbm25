//! VACUUM (spec "VACUUM"): `ambulkdelete` excludes the rows the heap is about to remove, through
//! the engine's `Exclusion`, under the structure lock; `amvacuumcleanup` flushes, merges what the
//! engine's `merge_plan` says, and recycles pages. Both open the index's view as a VACUUM
//! (`open_view_for_vacuum`): a cache file missing they build themselves, so no query ever waits for
//! an autovacuum worker's build, which would cancel the worker (review round 2, I1).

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
        #[cfg(feature = "measure")]
        crate::scratch_server::scratch_server_attach();
        let index = PgRelation::from_pg((*info).index);
        let callback = callback.expect("ambulkdelete has a callback");
        let guard = structure_lock(&index, true).expect("waited for");
        let dirs = crate::pending::flush_all(&index, &guard);
        injection_point(c"bitbm25-bulkdelete-after-flush");

        let view = crate::view::open_view_for_vacuum(&index);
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
        dirs.sync();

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
        #[cfg(feature = "measure")]
        crate::scratch_server::scratch_server_attach();
        let index = PgRelation::from_pg((*info).index);
        let dirs = {
            let guard = structure_lock(&index, true).expect("waited for");
            crate::pending::flush_all(&index, &guard)
        };
        dirs.sync();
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
///
/// With `partition_by` (execution-scale spec §5) the plan is made for each merge group apart
/// (`merge_groups`), so no merge spans two of them, and `target_segment_count` (the range count)
/// stops no merge: a group's segments merge as they would alone.
fn merge_all(index: &PgRelation) {
    let o = crate::options::from_relation(index);
    let (budget, threshold) = (budget(), o.dead_percent_threshold);
    let cap = o.max_merged_segment_kb.map(|kb| kb.saturating_mul(1024));
    let mut skipped = std::collections::HashSet::new();
    loop {
        let view = crate::view::open_view_for_vacuum(index);
        let target = match (&view.desc.ranges, o.target_segment_count) {
            (None, Some(t)) => usize::try_from(t).expect("a u32 fits usize"),
            _ => 0,
        };
        let mut count = view.entries.len();
        let mut merged = false;
        // the engine's plan for each set of segments that may merge, in view positions
        let mut plan: Vec<Vec<usize>> = Vec::new();
        for members in merge_groups(&view) {
            let stats: Vec<_> = members.iter().map(|&i| view.entries[i].stats()).collect();
            plan.extend(bitbm25::merge_plan(&stats, threshold).into_iter().map(|g| g.into_iter().map(|j| members[j]).collect::<Vec<usize>>()));
        }
        for group in plan.iter().rev() {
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
                let Some((output, claims, tee)) = (if live == 0 { Some((None, Vec::new(), None)) } else { merge(index, &view.desc, parts, budget).map(|(e, c, t)| (Some(e), c, Some(t))) }) else {
                    skipped.insert(inputs);
                    continue;
                };
                count -= run.len() - usize::from(output.is_some());
                // the merge's file finished and synced, and the WAL of its chain id flushed, before
                // the structure lock; renamed into place under it, just before the swap
                let draft = tee.map(|d| d.finish(index));
                let wal = crate::cache::flush_wal(index);
                injection_point(c"bitbm25-merge-before-swap");
                let dirs = {
                    let guard = structure_lock(index, true).expect("waited for");
                    injection_point(c"bitbm25-merge-locked");
                    let installed = crate::cache::install(&guard, &wal, output.iter().zip(draft)); // so no query builds it
                    injection_point(c"bitbm25-merge-installed");
                    swap(index, Delta::ReplaceSegments { inputs, output, claims });
                    installed.published()
                };
                dirs.sync();
                injection_point(c"bitbm25-merge-after-swap");
                merged = true;
            }
        }
        if !merged {
            return;
        }
    }
}

/// The segments of `view` that may merge together, each set in manifest order: every segment,
/// or with `partition_by` those of one merge group (`Ranges::group`, R31: by their key columns'
/// bounds, so a merge's output stays in its inputs' ranges), a segment whose bounds tell no group
/// alone.
fn merge_groups(view: &crate::view::View) -> Vec<Vec<usize>> {
    let Some(r) = &view.desc.ranges else { return vec![(0..view.entries.len()).collect()] };
    let cols = view.desc.key_columns();
    let mut groups: std::collections::BTreeMap<crate::descriptor::Group, Vec<usize>> = std::collections::BTreeMap::new();
    let mut alone = Vec::new();
    for (i, p) in view.parts.iter().enumerate() {
        let bounds: Vec<bitbm25::ColumnBounds> = cols.iter().map(|&c| p.segment.column_bounds(c as u16)).collect();
        match r.group(&bounds) {
            Some(g) => groups.entry(g).or_default().push(i),
            None => alone.push(vec![i]),
        }
    }
    groups.into_values().chain(alone).collect()
}

/// One group merged into a new chain, written straight into claimed pages and into a draft of its
/// cache file (`cache::Draft`); None if the merge needs more memory than `budget` (the group waits,
/// and its deleted rows with it).
/// The merge runs under the index's current descriptor, so it ORs its inputs' impurity and
/// records the current schema identity.
fn merge(index: &PgRelation, desc: &crate::descriptor::Descriptor, parts: Vec<bitbm25::Part>, budget: usize) -> Option<(SegmentEntry, Vec<crate::page::alloc::Claim>, crate::cache::Draft)> {
    fn raise<T>(e: std::io::Error) -> T {
        crate::diag::raise_engine(e, crate::diag::EngineAt::Other)
    }
    let merge = bitbm25::Merge::in_schema(std::sync::Arc::new(desc.engine_schema()), parts).unwrap_or_else(raise);
    if merge.memory_needed() > budget {
        return None;
    }
    // SAFETY: the index's catalog row.
    let scratch = crate::build::scratch_dir(unsafe { (*(*index.as_ptr()).rd_rel).reltablespace });
    let id = new_chain_id(index);
    let mut tee = crate::cache::Draft::stream(index);
    let mut w = ChainWriter::new(index, Kind::Segment, id, WriteMode::Shared);
    let info = match merge.memory(budget).scratch(&scratch.0).interrupt(crate::diag::engine_interrupt).write_to(&mut crate::cache::Teed(&mut w, &mut tee)) {
        Ok(info) => info,
        Err(e) if e.kind() == std::io::ErrorKind::OutOfMemory => return None, // (it wrote nothing)
        Err(e) => raise(e),
    };
    let (chain, crc, claims) = w.finish().unwrap_or_else(raise);
    injection_point(c"bitbm25-merge-after-write");
    Some((SegmentEntry { chain, rows: info.rows, format_version: info.format_version, exclusion: None, excluded: 0, exclusion_crc: 0, header_crc: crc, pages: crate::page::alloc::written(&claims) }, claims, tee))
}
