//! VACUUM (spec "VACUUM"): `ambulkdelete` excludes the rows the heap is about to remove, through
//! the engine's `Exclusion`, under the structure lock.

use pgrx::prelude::*;
use pgrx::PgRelation;

use crate::ids::unpack;
use crate::inject::injection_point;
use crate::page::chain::write_exact;
use crate::page::manifest::{structure_lock, swap, Delta};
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
            let ex = part.segment.exclude(part.exclusion.as_ref(), dead).unwrap_or_else(|e| crate::errors::raise(e, crate::errors::Context::Other));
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
