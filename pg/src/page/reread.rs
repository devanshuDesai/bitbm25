//! A read of the index that starts at its metapage, made again when replay reuses a page under it.
//! A primary keeps a retired page until no snapshot that could read it is open; replay on a standby
//! asks no snapshot, so a query there can find another chain's page where its own was.

use pgrx::prelude::*;
use pgrx::PgRelation;

use super::chain::{stamp_mismatch_error_in, Mismatch};
use super::meta::{read_meta, Meta};

/// How often a read is tried: as often as a count the index changes under (`scan::count`).
const TRIES: u32 = 3;

/// What `read` returns under the metapage as it is now (`from`).
#[inline]
pub(crate) fn current<T>(rel: &PgRelation, read: impl FnMut(&Meta) -> Result<T, Mismatch>) -> T {
    from(rel, &read_meta(rel), read)
}

/// What `read` returns under `meta`, the metapage as it was just read. If replay reused a page `read`
/// was on its way to, it is called again under the metapage as replay has made it by then, TRIES
/// times in all; then its error is raised (`stamp_mismatch_error_in`), as it is at once where nothing
/// is replayed.
///
/// A newer state answers for a snapshot taken before it. Rows leave the index only as VACUUM's
/// callback says they are dead (`vacuum::bulk_delete`), and the heap's record that pruned them comes
/// first in the WAL: replay waits there for every snapshot that sees one of them, or cancels it
/// (`ResolveRecoveryConflictWithSnapshot`). Rows added since are the heap's to tell apart; its
/// visibility map must be read after the index it is used with, so `read` reads none of it. The
/// incarnation must stay the same: a build leaves out what is dead to it, whatever a snapshot here sees.
///
/// `read` keeps nothing of a try that fails but what it read whole.
#[inline]
pub(crate) fn from<T>(rel: &PgRelation, meta: &Meta, mut read: impl FnMut(&Meta) -> Result<T, Mismatch>) -> T {
    match read(meta) {
        Ok(out) => out,
        Err(e) => again(rel, meta, e, read),
    }
}

/// `from`'s tries after the first, which met `e` under `meta`.
#[cold]
#[inline(never)]
fn again<T>(rel: &PgRelation, meta: &Meta, mut e: Mismatch, mut read: impl FnMut(&Meta) -> Result<T, Mismatch>) -> T {
    let (incarnation, mut in_recovery) = (meta.incarnation, meta.read_in_recovery);
    for left in (1..TRIES).rev() {
        // SAFETY: a plain read of the recovery state.
        if !in_recovery && !unsafe { pg_sys::RecoveryInProgress() } {
            break;
        }
        pgrx::check_for_interrupts();
        let meta = read_meta(rel);
        if meta.incarnation != incarnation {
            break;
        }
        crate::view::drop_list(rel); // from the pages, the manifest's too
        pgrx::debug1!("bitbm25: reading index {} again, {left} tries left: replay reused a page of it. {}", rel.name(), e.summary());
        in_recovery = meta.read_in_recovery;
        match read(&meta) {
            Ok(out) => return out,
            Err(next) => e = next,
        }
    }
    stamp_mismatch_error_in(*e, in_recovery)
}
