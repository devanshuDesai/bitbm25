//! The inventory of mutations (write-path R30): every test setting, every test SQL function that
//! changes an index, and every branch that reads one, each named by the marker string
//! `bitbm25-mutation:<name>` compiled into it. All of it compiles only in test builds; t/054 checks
//! that no marker, setting or function reaches a release package.

use pgrx::prelude::*;
use std::ffi::CString;

use pgrx::{GucContext, GucFlags, GucRegistry, GucSetting};

/// Every mutation, by marker.
pub(crate) const INVENTORY: &[&str] = &[
    // settings, and the branches that read them
    "bitbm25-mutation:test_body_limit",
    "bitbm25-mutation:test_strict_pending_walk",
    "bitbm25-mutation:test_position_limit",
    "bitbm25-mutation:test_validity_blocks",
    "bitbm25-mutation:test_skip_completion_check",
    "bitbm25-mutation:test_reference_leave_one_out",
    "bitbm25-mutation:test_pending_alloc_blocks",
    "bitbm25-mutation:test_pending_target_block",
    "bitbm25-mutation:test_pause_worker",
    "bitbm25-mutation:test_pause_chain",
    "bitbm25-mutation:test_hold_worker_report",
    "bitbm25-mutation:test_fail_reservation",
    "bitbm25-mutation:test_cancel_in_expansion",
    "bitbm25-mutation:test_skip_merge_lock",
    "bitbm25-mutation:test_unlock_before_exclusion_swap",
    "bitbm25-mutation:test_metapage_in_recovery",
    "bitbm25-mutation:test_error_at",
    "bitbm25-mutation:test_publish_polls",
    "bitbm25-mutation:test_cancel_after_bytes",
    "bitbm25-mutation:test_stop_after",
    "bitbm25-mutation:test_walk_stride",
    "bitbm25-mutation:test_stamp_mismatch",
    "bitbm25-mutation:test_manifest_cap",
    "bitbm25-mutation:test_error_in_cleanup",
    "bitbm25-mutation:test_claim_trace",
    "bitbm25-mutation:test_skip_scratch_attach",
    "bitbm25-mutation:test_skip_pruned_credit",
    "bitbm25-mutation:test_merge_relabel_tid",
    "bitbm25-mutation:test_build_id",
    "bitbm25-mutation:test_skip_build_unregister",
    "bitbm25-mutation:test_worker_build_id",
    "bitbm25-mutation:test_agg_budget",
    "bitbm25-mutation:test_cancel_in_spill",
    // SQL functions that change an index's pages
    "bitbm25-mutation:test_rewrite_pending_body",
    "bitbm25-mutation:test_append_head",
    "bitbm25-mutation:test_set_pending_rows",
    "bitbm25-mutation:test_corrupt_chain_link",
    "bitbm25-mutation:test_set_meta_endpoint",
    "bitbm25-mutation:test_set_pending_ordinal",
    "bitbm25-mutation:test_advance_generation",
    "bitbm25-mutation:test_exclusion_swap",
    "bitbm25-mutation:test_merge_run",
    "bitbm25-mutation:test_put_cache_file",
    "bitbm25-mutation:test_widen_paths",
    "bitbm25-mutation:test_replace_cache_file",
    "bitbm25-mutation:test_claim_private",
    "bitbm25-mutation:test_insert_merge",
    "bitbm25-mutation:test_fragment_free",
    "bitbm25-mutation:test_fill_in_flight",
    "bitbm25-mutation:test_reclaim_in_flight",
    "bitbm25-mutation:test_write_claimed",
    "bitbm25-mutation:test_pad_manifest",
    // R30's diagnostic build (`diag_skip_input_crc`): R31's input check compiled out
    "bitbm25-mutation:diag_skip_input_crc",
];

/// Keeps `marker` in the code of the branch that calls this (R30: the optimizer may not drop the
/// string while it keeps the branch).
#[inline(always)]
pub(crate) fn mark(marker: &'static str) {
    debug_assert!(INVENTORY.contains(&marker), "{marker} is not in the inventory");
    std::hint::black_box(marker);
}

/// `bitbm25.test_body_limit`: the longest record body, in bytes (0: the format's own, 2^31 - 1).
pub(crate) static TEST_BODY_LIMIT: GucSetting<i32> = GucSetting::<i32>::new(0);
/// `bitbm25.test_strict_pending_walk`: a pending walk also applies the terminator rule (its last
/// page has no successor), as a complete chain's does: t/055's positive control.
pub(crate) static TEST_STRICT_PENDING_WALK: GucSetting<bool> = GucSetting::<bool>::new(false);
/// `bitbm25.test_position_limit`: the builder's position and span limits for this backend (0: the
/// engine's own, 2^32 - 1).
pub(crate) static TEST_POSITION_LIMIT: GucSetting<i32> = GucSetting::<i32>::new(0);
/// `bitbm25.test_validity_blocks`: the block count R16's cache rule and in-progress check take in
/// place of the metapage's, a decimal below 2^32 ('': the metapage's).
pub(crate) static TEST_VALIDITY_BLOCKS: GucSetting<Option<CString>> = GucSetting::<Option<CString>>::new(None);
/// `bitbm25.test_skip_completion_check`: R16's in-progress check accepts every range (a negative
/// control only).
pub(crate) static TEST_SKIP_COMPLETION_CHECK: GucSetting<bool> = GucSetting::<bool>::new(false);
/// `bitbm25.test_reference_leave_one_out`: `test_reference_check`'s reference leaves the pending
/// list's first row out (its positive control).
pub(crate) static TEST_REFERENCE_LEAVE_ONE_OUT: GucSetting<bool> = GucSetting::<bool>::new(false);
/// `bitbm25.test_metapage_in_recovery`: a metapage read takes recovery as in progress, as a
/// standby's read before its promotion does (fixes-fr2 finding 3).
pub(crate) static TEST_METAPAGE_IN_RECOVERY: GucSetting<bool> = GucSetting::<bool>::new(false);

/// `bitbm25.test_pending_alloc_blocks`: blocks `link` takes, in order, for new pending pages,
/// comma-separated; each must be free ('': the allocator's choice).
pub(crate) static TEST_PENDING_ALLOC_BLOCKS: GucSetting<Option<CString>> = GucSetting::<Option<CString>>::new(None);
/// `bitbm25.test_pending_target_block`: the pending page before whose read the process
/// `bitbm25.test_pause_worker` names runs `bitbm25-pending-before-page` (0: none).
pub(crate) static TEST_PENDING_TARGET_BLOCK: GucSetting<i32> = GucSetting::<i32>::new(0);
/// `bitbm25.test_pause_worker`: which process pauses at the target block: 0 any, n parallel
/// worker n (which then also waits for `test_release_worker(n)`). Set before the query starts,
/// so the leader serializes it to its workers.
pub(crate) static TEST_PAUSE_WORKER: GucSetting<i32> = GucSetting::<i32>::new(0);

/// `bitbm25.test_fail_reservation`: `<check|pass1|pass2|highlight>:<site>:<ordinal>` fails that
/// reservation of an analyzed row's expansion, or of a highlight, with OutOfMemory (the engine's
/// `fail_reservation`; I34, F6). '': none.
pub(crate) static TEST_FAIL_RESERVATION: GucSetting<Option<CString>> = GucSetting::<Option<CString>>::new(None);
/// `bitbm25.test_cancel_in_expansion`: `<check|pass1|pass2>:<poll>`: at that pass's poll the
/// expansion's stop sets a cancel pending, as a user's cancel would, and reports it (I11, I20).
pub(crate) static TEST_CANCEL_IN_EXPANSION: GucSetting<Option<CString>> = GucSetting::<Option<CString>>::new(None);
/// `bitbm25.test_skip_merge_lock`: `bulk_delete` and `merge_all` take no merge lock (M15, I15).
pub(crate) static TEST_SKIP_MERGE_LOCK: GucSetting<bool> = GucSetting::<bool>::new(false);
/// `bitbm25.test_skip_scratch_attach` (I10's control, measure builds): while on, every entry point
/// that may write scratch counts nothing into the server-wide meter, and what it writes is
/// `missed` in the segment at once (`scratch_server_attach`).
pub(crate) static TEST_SKIP_SCRATCH_ATTACH: GucSetting<bool> = GucSetting::<bool>::new(false);
/// `bitbm25.test_skip_pruned_credit` (I9's control): the attempt's `pruned` callback does nothing, so
/// its scope's base keeps the bytes pruning freed.
pub(crate) static TEST_SKIP_PRUNED_CREDIT: GucSetting<bool> = GucSetting::<bool>::new(false);
/// `bitbm25.test_build_id`: this backend's build ID in place of the library's, 32 hex digits, read
/// at each index write until one is allowed: a second build in one library (t/059).
pub(crate) static TEST_BUILD_ID: GucSetting<Option<CString>> = GucSetting::<Option<CString>>::new(None);
/// `bitbm25.test_worker_build_id`: a parallel worker's build ID in place of its library's (the leader
/// serializes the setting to its workers and ignores it): a worker that loaded a newer build than
/// its leader (t/059 (h)).
pub(crate) static TEST_WORKER_BUILD_ID: GucSetting<Option<CString>> = GucSetting::<Option<CString>>::new(None);
/// `bitbm25.test_skip_build_unregister`: at exit this backend leaves its record in the build
/// registry, as a backend that died without its exit callbacks would (t/059's liveness case).
pub(crate) static TEST_SKIP_BUILD_UNREGISTER: GucSetting<bool> = GucSetting::<bool>::new(false);

/// `bitbm25.test_agg_budget`: an aggregate run's memory budget in bytes (0: 4 x `work_mem`), so that
/// a statement planned with a large `work_mem` spills.
pub(crate) static TEST_AGG_BUDGET: GucSetting<i32> = GucSetting::<i32>::new(0);

/// The budget `test_agg_budget` sets, if any.
pub(crate) fn agg_budget() -> Option<usize> {
    let n = TEST_AGG_BUDGET.get();
    (n > 0).then(|| {
        mark("bitbm25-mutation:test_agg_budget");
        n as usize
    })
}

/// `bitbm25.test_cancel_in_spill`: at this call on an aggregate run's tapes (a write or a read) a cancel
/// is set pending, as a user's would be (0: none).
pub(crate) static TEST_CANCEL_IN_SPILL: GucSetting<i32> = GucSetting::<i32>::new(0);

/// The run's `n`-th call on its tapes.
pub(crate) fn spill_cancel(n: u64) {
    if n == TEST_CANCEL_IN_SPILL.get() as u64 {
        mark("bitbm25-mutation:test_cancel_in_spill");
        cancel_pending();
    }
}

/// What a user's cancel sets (StatementCancelHandler), serviced by the next check.
fn cancel_pending() {
    // SAFETY: the flags the signal handler sets.
    unsafe {
        pg_sys::QueryCancelPending = 1;
        pg_sys::InterruptPending = 1;
    }
}

/// Whether `test_skip_pruned_credit` is on.
pub(crate) fn skip_pruned_credit() -> bool {
    let on = TEST_SKIP_PRUNED_CREDIT.get();
    if on {
        mark("bitbm25-mutation:test_skip_pruned_credit");
    }
    on
}

/// `bitbm25.test_merge_relabel_tid`: `<from>=<to>`, two packed ids in decimal (`ids::pack`): the next
/// inserter merge writes the live row `<from>` under `<to>`, an id no row holds, between
/// `<from>`'s neighbours so the ids stay sorted and unique, the statistics unchanged (the twin
/// oracles' negative control, I5, I26). Applied only through the engine's
/// `oracle::set_merge_relabel`, set just before assembly and cleared just after it; '': off.
pub(crate) static TEST_MERGE_RELABEL_TID: GucSetting<Option<CString>> = GucSetting::<Option<CString>>::new(None);

/// The relabel `test_merge_relabel_tid` names, if any (a value that isn't `<from>=<to>` in decimal
/// raises).
fn merge_relabel() -> Option<(u64, u64)> {
    let v = text(&TEST_MERGE_RELABEL_TID)?;
    mark("bitbm25-mutation:test_merge_relabel_tid");
    let parsed = v.split_once('=').and_then(|(from, to)| Some((from.parse().ok()?, to.parse().ok()?)));
    Some(parsed.unwrap_or_else(|| pgrx::error!("bitbm25.test_merge_relabel_tid = '{v}': expected '<from>=<to>', two packed ids in decimal")))
}

/// The engine's relabel hook, set from `test_merge_relabel_tid` for as long as this lives: the
/// inserter merge holds it across `assemble` alone, so no other assembly sees it.
pub(crate) struct Relabel(bool);

pub(crate) fn relabel() -> Relabel {
    match merge_relabel() {
        Some(r) => {
            bitbm25::oracle::set_merge_relabel(Some(r));
            Relabel(true)
        }
        None => Relabel(false),
    }
}

impl Drop for Relabel {
    fn drop(&mut self) {
        if self.0 {
            bitbm25::oracle::set_merge_relabel(None);
        }
    }
}

/// `bitbm25.test_unlock_before_exclusion_swap`: `bulk_delete` releases the structure lock at
/// `bitbm25-bulkdelete-unlocked` and takes it again before its swap (I15).
pub(crate) static TEST_UNLOCK_BEFORE_EXCLUSION_SWAP: GucSetting<bool> = GucSetting::<bool>::new(false);

/// `bitbm25.test_error_at`: the name of one point of the inserter merge's path where an ERROR is
/// raised (`error_at`), to test how each ending cleans up (write-path I2). '': none.
pub(crate) static TEST_ERROR_AT: GucSetting<Option<CString>> = GucSetting::<Option<CString>>::new(None);

/// Raises an ERROR here if `bitbm25.test_error_at` names `point`, or `native:<point>`: one of
/// Postgres's own (an allocation request it refuses), raised by C below the Rust frames, so that
/// `errfinish` has reset the hold-off count before they unwind, as it has for any ERROR Postgres
/// raises inside a held region. The Rust raise leaves the count to be reset after the unwind.
pub(crate) fn error_at(point: &str) {
    let Some(set) = text(&TEST_ERROR_AT) else { return };
    if set == point {
        mark("bitbm25-mutation:test_error_at");
        pgrx::error!("bitbm25.test_error_at: an error at {point}");
    }
    if set.strip_prefix("native:") == Some(point) {
        mark("bitbm25-mutation:test_error_at");
        // SAFETY: a request past MaxAllocSize (1 GB): palloc raises an ERROR and allocates nothing.
        unsafe { pg_sys::palloc(0x4000_0001) };
        unreachable!("palloc refused a request past MaxAllocSize");
    }
}

thread_local! {
    /// The swap in progress is the inserter merge's publication: `swap_then`'s points
    /// ('before-meta', 'after-meta') apply to it alone, not to a flush's swap in the same statement.
    static MERGE_SWAP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Marks the inserter merge's publication until dropped (an error's unwinding too).
pub(crate) struct MergeSwap(());

impl MergeSwap {
    pub(crate) fn enter() -> MergeSwap {
        MERGE_SWAP.set(true);
        MergeSwap(())
    }
}

impl Drop for MergeSwap {
    fn drop(&mut self) {
        MERGE_SWAP.set(false);
    }
}

/// `error_at` for a point inside `swap_then`, only during the inserter merge's publication.
pub(crate) fn swap_error_at(point: &str) {
    if MERGE_SWAP.get() {
        error_at(point);
    }
}

/// The injection point `name` inside `swap_then`, only during the inserter merge's publication:
/// `bitbm25-insert-merge-in-publish` (the manifest's chain written, the metapage not) and
/// `-after-swap` (the metapage written and the attempt counted), so a flush's swap in the same
/// statement never stops at them.
pub(crate) fn swap_point(name: &std::ffi::CStr) {
    if MERGE_SWAP.get() {
        crate::inject::injection_point(name);
    }
}

/// `bitbm25.test_publish_polls`: replaces INSERT_PUBLISH_POLLS (0: the constant).
pub(crate) static TEST_PUBLISH_POLLS: GucSetting<i32> = GucSetting::<i32>::new(0);

/// The publication's poll bound the setting asks for, if any.
pub(crate) fn publish_polls() -> Option<u32> {
    let n = TEST_PUBLISH_POLLS.get();
    (n > 0).then(|| {
        mark("bitbm25-mutation:test_publish_polls");
        n as u32
    })
}

/// `bitbm25.test_cancel_after_bytes`: the inserter merge's copy reports a stop once it has written
/// that many bytes; -1: the stop is reported at publication's last check, -2: at the check after
/// `Writing::finish` (RC-I16); 0: off.
pub(crate) static TEST_CANCEL_AFTER_BYTES: GucSetting<i32> = GucSetting::<i32>::new(0);

pub(crate) fn cancel_after_bytes() -> i32 {
    TEST_CANCEL_AFTER_BYTES.get()
}

/// `bitbm25.test_walk_stride`: the pages the planner's manifest walk reads between stops
/// (0: `WALK_STRIDE`, 128), so a test's small manifest shows the walk's own interval (finding 2).
pub(crate) static TEST_WALK_STRIDE: GucSetting<i32> = GucSetting::<i32>::new(0);

/// `test_walk_stride`, when set.
pub(crate) fn walk_stride() -> Option<u32> {
    let n = TEST_WALK_STRIDE.get();
    (n > 0).then(|| {
        mark("bitbm25-mutation:test_walk_stride");
        n as u32
    })
}

/// `bitbm25.test_pause_chain`: the chain id whose walk runs `bitbm25-chain-after-first-page-of`
/// between its first page and its second, in the process `test_pause_worker` names (0: none). A
/// chain id above 2^31 - 1 can't be named.
pub(crate) static TEST_PAUSE_CHAIN: GucSetting<i32> = GucSetting::<i32>::new(0);

/// Between a chain's first page and its second, with no page locked: when `chain_id` is
/// `test_pause_chain` and this process is the one `test_pause_worker` names (0: any; n: parallel
/// worker n alone, so a leader that serialized the setting never pauses itself), logs
/// `bitbm25 chain pause: pid=<p> chain=<id> next=<block>` (the block the walk reads next: where a
/// recycled page would be read) and runs `bitbm25-chain-after-first-page-of`.
pub(crate) fn pause_chain(chain_id: u64, next: pg_sys::BlockNumber) {
    let want = TEST_PAUSE_CHAIN.get();
    if want <= 0 || chain_id != want as u64 {
        return;
    }
    mark("bitbm25-mutation:test_pause_chain");
    let who = TEST_PAUSE_WORKER.get();
    // SAFETY: plain reads of this process's id and parallel worker number (-1: not a worker).
    let (pid, worker) = unsafe { (pg_sys::MyProcPid, pg_sys::ParallelWorkerNumber + 1) };
    if who != 0 && who != worker {
        return;
    }
    pgrx::log!("bitbm25 chain pause: pid={pid} chain={chain_id} next={next}");
    crate::inject::injection_point(c"bitbm25-chain-after-first-page-of");
}

/// `bitbm25.test_stamp_mismatch`: '' | 'plan' | 'draft': `cache::stamp_matches` fails at that
/// check alone, the cache's STAMP untouched (I3).
pub(crate) static TEST_STAMP_MISMATCH: GucSetting<Option<CString>> = GucSetting::<Option<CString>>::new(None);

/// Whether `test_stamp_mismatch` names `at`.
pub(crate) fn stamp_mismatch(at: &str) -> bool {
    let named = text(&TEST_STAMP_MISMATCH).as_deref() == Some(at);
    if named {
        mark("bitbm25-mutation:test_stamp_mismatch");
    }
    named
}

/// `bitbm25.test_manifest_cap`: decimal bytes replacing `INSERT_MANIFEST_BYTES` at planning and
/// at both locked checks (I20); '': the constant.
pub(crate) static TEST_MANIFEST_CAP: GucSetting<Option<CString>> = GucSetting::<Option<CString>>::new(None);

/// The manifest bound `test_manifest_cap` sets, if any (a value that isn't a decimal raises).
pub(crate) fn manifest_cap() -> Option<u64> {
    let v = text(&TEST_MANIFEST_CAP)?;
    mark("bitbm25-mutation:test_manifest_cap");
    Some(v.parse().unwrap_or_else(|e| pgrx::error!("bitbm25.test_manifest_cap = '{v}': {e}")))
}

/// `bitbm25.test_error_in_cleanup`: an index's name (as `RelnameGetRelid` resolves an unqualified
/// one on the search path): `attempt` for that index raises an ERROR right after `Attempt::arm`,
/// whatever an earlier index's cleanup did in the statement (RC-I8); '': none.
pub(crate) static TEST_ERROR_IN_CLEANUP: GucSetting<Option<CString>> = GucSetting::<Option<CString>>::new(None);

/// Raises an ERROR here if `bitbm25.test_error_in_cleanup` names `index`. A qualified name is
/// refused rather than ignored: a setting that never matches would pass its test for nothing.
pub(crate) fn error_in_cleanup(index: &pgrx::PgRelation) {
    let Some(name) = text(&TEST_ERROR_IN_CLEANUP) else { return };
    mark("bitbm25-mutation:test_error_in_cleanup");
    if name.contains('.') || name.contains(':') {
        pgrx::error!("bitbm25.test_error_in_cleanup = '{name}': expected an unqualified index name");
    }
    let c = CString::new(name.as_str()).unwrap_or_else(|e| pgrx::error!("bitbm25.test_error_in_cleanup = '{name}': {e}"));
    // SAFETY: a catalog lookup by name on the search path; InvalidOid when there is none.
    let oid = unsafe { pg_sys::RelnameGetRelid(c.as_ptr()) };
    if oid == index.oid() {
        pgrx::error!("bitbm25.test_error_in_cleanup: an error in {name}'s cleanup");
    }
}

/// `bitbm25.test_claim_trace`: record each hold of every claim (`alloc::trace`) while on, for
/// `test_claim_holds()` to drain. Off by default: a large fixture makes thousands of claims, which
/// the 1,024-row trace would overflow before any test read it (finding 9).
pub(crate) static TEST_CLAIM_TRACE: GucSetting<bool> = GucSetting::<bool>::new(false);

/// `bitbm25.test_stop_after`: '<probe|checksum|prepare|page|prune>:<n>': the inserter merge's pending check
/// (`HeldInterrupts::pending`) says stop once the attempt's n-th operation of that kind has
/// completed, so an interrupted attempt carries known counts (I6); '': off.
pub(crate) static TEST_STOP_AFTER: GucSetting<Option<CString>> = GucSetting::<Option<CString>>::new(None);

/// A planning operation `test_stop_after` counts.
#[derive(Clone, Copy)]
pub(crate) enum Op {
    Probe,
    Checksum,
    Prepare,
    /// A chain page walked (any chain: the attempt's first is its manifest's).
    Page,
    /// An entry pruning visited (a slot, a planner key, a miss or a refusal).
    Prune,
}

thread_local! {
    static OPS: std::cell::Cell<[u64; 5]> = const { std::cell::Cell::new([0; 5]) };
    /// The inserter merge's check in progress (R7's names: descriptor, walk, decode, pruning,
    /// pruned, tick, probe, checksum, prepare, assemble, claim-before-hold, claim-extend, copy,
    /// finished, publish-poll, publish-last), and the first that saw a stop.
    static AT: std::cell::Cell<&'static str> = const { std::cell::Cell::new("") };
    static STOPPED_AT: std::cell::Cell<&'static str> = const { std::cell::Cell::new("") };
    /// The last state the inserter merge entered (planning, assembled, claimed, copied, finished,
    /// installed, swapped).
    static REACHED: std::cell::Cell<&'static str> = const { std::cell::Cell::new("") };
}

/// The attempt counts its operations afresh.
pub(crate) fn reset_ops() {
    OPS.set([0; 5]);
    AT.set("");
    STOPPED_AT.set("");
    REACHED.set("");
}

/// The inserter merge entered `state`.
pub(crate) fn reach(state: &'static str) {
    REACHED.set(state);
}

/// The last state the inserter merge entered, '' if none.
pub(crate) fn reached() -> &'static str {
    REACHED.get()
}

/// The inserter merge's next stop is asked at `check`.
pub(crate) fn at(check: &'static str) {
    AT.set(check);
}

/// The stop said stop: the first check that heard it is kept.
pub(crate) fn saw_stop() {
    if STOPPED_AT.get().is_empty() {
        STOPPED_AT.set(AT.get());
    }
}

/// The check that first saw a stop in this attempt, '' if none.
pub(crate) fn stopped_at() -> &'static str {
    STOPPED_AT.get()
}

/// The `op`s done since the attempt began.
pub(crate) fn ops_done(op: Op) -> u64 {
    OPS.get()[op as usize]
}

/// One more `op` completed.
pub(crate) fn op_done(op: Op) {
    let mut o = OPS.get();
    o[op as usize] += 1;
    OPS.set(o);
}

/// Whether `test_stop_after`'s count has been reached.
pub(crate) fn stop_after_reached() -> bool {
    let Some(t) = text(&TEST_STOP_AFTER) else { return false };
    let Some((kind, n)) = t.split_once(':') else { return false };
    let op = match kind {
        "probe" => Op::Probe,
        "checksum" => Op::Checksum,
        "prepare" => Op::Prepare,
        "page" => Op::Page,
        "prune" => Op::Prune,
        _ => return false,
    };
    let reached = n.parse::<u64>().is_ok_and(|n| OPS.get()[op as usize] >= n);
    if reached {
        mark("bitbm25-mutation:test_stop_after");
    }
    reached
}

/// The setting's text, None when unset or empty.
fn text(g: &GucSetting<Option<CString>>) -> Option<String> {
    g.get().and_then(|c| c.into_string().ok()).filter(|s| !s.is_empty())
}

/// Before an analyzed row's expansion or a highlight: arms the engine's reservation hook from
/// `bitbm25.test_fail_reservation` (disarms it when unset).
pub(crate) fn arm_expansion() {
    let Some(v) = text(&TEST_FAIL_RESERVATION) else {
        let _ = bitbm25::oracle::fail_reservation(None);
        return;
    };
    mark("bitbm25-mutation:test_fail_reservation");
    let parts: Vec<&str> = v.split(':').collect();
    let at = match parts[..] {
        [pass, site, n] => n.parse::<u64>().map(|n| (pass, site, n)).map_err(|e| e.to_string()),
        _ => Err("expected <pass>:<site>:<ordinal>".into()),
    };
    if let Err(e) = at.and_then(|a| bitbm25::oracle::fail_reservation(Some(a))) {
        pgrx::error!("bitbm25.test_fail_reservation = '{v}': {e}");
    }
}

/// The expansion's stop under `bitbm25.test_cancel_in_expansion`: true (a cancel set pending) at
/// the named pass's named poll.
pub(crate) fn expansion_cancel() -> bool {
    let Some(v) = text(&TEST_CANCEL_IN_EXPANSION) else { return false };
    let Some((pass, poll)) = v.split_once(':') else { pgrx::error!("bitbm25.test_cancel_in_expansion = '{v}': expected <pass>:<poll>") };
    let poll: u64 = poll.parse().unwrap_or_else(|e| pgrx::error!("bitbm25.test_cancel_in_expansion = '{v}': {e}"));
    if bitbm25::oracle::expansion_pass() != Some(pass) || bitbm25::oracle::expansion_polls() != poll {
        return false;
    }
    mark("bitbm25-mutation:test_cancel_in_expansion");
    cancel_pending();
    true
}

pub(crate) fn register_gucs() {
    GucRegistry::define_int_guc(
        c"bitbm25.test_agg_budget",
        c"Test builds: the memory budget of an aggregate computed in the index, in bytes.",
        c"0: four times work_mem.",
        &TEST_AGG_BUDGET,
        0,
        i32::MAX,
        GucContext::Suset,
        GucFlags::default(),
    );
    GucRegistry::define_int_guc(
        c"bitbm25.test_cancel_in_spill",
        c"Test builds: a cancel at one write or read of an aggregate's temporary files.",
        c"The call's number in its run; 0: none.",
        &TEST_CANCEL_IN_SPILL,
        0,
        i32::MAX,
        GucContext::Suset,
        GucFlags::default(),
    );
    GucRegistry::define_int_guc(
        c"bitbm25.test_publish_polls",
        c"Test builds: the inserter merge's publication polls this many times for the structure lock.",
        c"0: INSERT_PUBLISH_POLLS (16).",
        &TEST_PUBLISH_POLLS,
        0,
        i32::MAX,
        GucContext::Suset,
        GucFlags::default(),
    );
    GucRegistry::define_int_guc(
        c"bitbm25.test_cancel_after_bytes",
        c"Test builds: the inserter merge's copy reports a stop after this many bytes.",
        c"0: off; -1: at publication's last check; -2: at the check after the copy is finished.",
        &TEST_CANCEL_AFTER_BYTES,
        -2,
        i32::MAX,
        GucContext::Suset,
        GucFlags::default(),
    );
    GucRegistry::define_int_guc(
        c"bitbm25.test_walk_stride",
        c"Test builds: the pages the planner's manifest walk reads between stops.",
        c"0: 128.",
        &TEST_WALK_STRIDE,
        0,
        i32::MAX,
        GucContext::Suset,
        GucFlags::default(),
    );
    GucRegistry::define_string_guc(
        c"bitbm25.test_manifest_cap",
        c"Test builds: the inserter merge's manifest bound, in bytes, at planning and at both locked checks.",
        c"Decimal bytes; empty: INSERT_MANIFEST_BYTES (4 MiB).",
        &TEST_MANIFEST_CAP,
        GucContext::Suset,
        GucFlags::default(),
    );
    GucRegistry::define_string_guc(
        c"bitbm25.test_error_in_cleanup",
        c"Test builds: the named index's inserter merge raises an ERROR right after its attempt is armed.",
        c"An unqualified index name; empty: none.",
        &TEST_ERROR_IN_CLEANUP,
        GucContext::Suset,
        GucFlags::default(),
    );
    GucRegistry::define_bool_guc(
        c"bitbm25.test_claim_trace",
        c"Test builds: record each hold of every claim for test_claim_holds().",
        c"Off: nothing is recorded (an interval of observation, not a standing setting).",
        &TEST_CLAIM_TRACE,
        GucContext::Suset,
        GucFlags::default(),
    );
    GucRegistry::define_string_guc(
        c"bitbm25.test_stamp_mismatch",
        c"Test builds: the inserter merge's stamp check fails at planning or at its draft, the stamp untouched.",
        c"'plan' or 'draft'; empty: off.",
        &TEST_STAMP_MISMATCH,
        GucContext::Suset,
        GucFlags::default(),
    );
    GucRegistry::define_string_guc(
        c"bitbm25.test_stop_after",
        c"Test builds: the inserter merge stops once its n-th probe, checksum, prepare, page walked or entry pruned has completed.",
        c"'<probe|checksum|prepare|page|prune>:<n>'; empty: off.",
        &TEST_STOP_AFTER,
        GucContext::Suset,
        GucFlags::default(),
    );
    GucRegistry::define_string_guc(
        c"bitbm25.test_error_at",
        c"Test builds: an ERROR at one named point of the inserter merge's path.",
        c"A point's name (between-holds, ...); empty: none.",
        &TEST_ERROR_AT,
        GucContext::Suset,
        GucFlags::default(),
    );
    GucRegistry::define_string_guc(
        c"bitbm25.test_fail_reservation",
        c"Test builds: fails one reservation of an analyzed row's expansion or of a highlight.",
        c"<check|pass1|pass2|highlight>:<site>:<ordinal>; empty: none.",
        &TEST_FAIL_RESERVATION,
        GucContext::Suset,
        GucFlags::default(),
    );
    GucRegistry::define_string_guc(
        c"bitbm25.test_cancel_in_expansion",
        c"Test builds: a cancel at one poll of an analyzed row's expansion.",
        c"<check|pass1|pass2>:<poll>; empty: none.",
        &TEST_CANCEL_IN_EXPANSION,
        GucContext::Suset,
        GucFlags::default(),
    );
    GucRegistry::define_bool_guc(
        c"bitbm25.test_skip_merge_lock",
        c"Test builds: VACUUM takes no merge lock.",
        c"Bypasses the merge lock (a negative control).",
        &TEST_SKIP_MERGE_LOCK,
        GucContext::Suset,
        GucFlags::default(),
    );
    GucRegistry::define_bool_guc(
        c"bitbm25.test_skip_scratch_attach",
        c"Test builds: the entry points that may write scratch count nothing into the server-wide scratch meter.",
        c"The meter raises scratch-meter-incomplete until a reset with nothing held (the control of measure_scratch_server).",
        &TEST_SKIP_SCRATCH_ATTACH,
        GucContext::Suset,
        GucFlags::default(),
    );
    GucRegistry::define_bool_guc(
        c"bitbm25.test_skip_pruned_credit",
        c"Test builds: the inserter merge's planning credits nothing to its heap scope for what pruning freed.",
        c"The control that shows a missing credit is seen (the attempt's peak reads low by what pruning freed).",
        &TEST_SKIP_PRUNED_CREDIT,
        GucContext::Suset,
        GucFlags::default(),
    );
    GucRegistry::define_string_guc(
        c"bitbm25.test_build_id",
        c"Test builds: this backend's pg_bitbm25 build ID in place of the library's.",
        c"32 hex digits, read at each index write until one is allowed; empty: the library's.",
        &TEST_BUILD_ID,
        GucContext::Suset,
        GucFlags::default(),
    );
    GucRegistry::define_string_guc(
        c"bitbm25.test_worker_build_id",
        c"Test builds: a parallel worker's pg_bitbm25 build ID in place of its library's.",
        c"32 hex digits; its leader ignores it; empty: the library's.",
        &TEST_WORKER_BUILD_ID,
        GucContext::Suset,
        GucFlags::default(),
    );
    GucRegistry::define_bool_guc(
        c"bitbm25.test_skip_build_unregister",
        c"Test builds: this backend leaves its record in the build registry when it exits.",
        c"As a backend that died without its exit callbacks would.",
        &TEST_SKIP_BUILD_UNREGISTER,
        GucContext::Suset,
        GucFlags::default(),
    );
    GucRegistry::define_string_guc(
        c"bitbm25.test_merge_relabel_tid",
        c"Test builds: the next inserter merge writes one live row under another id (the twin oracles' negative control).",
        c"'<from>=<to>': two packed ids in decimal; empty: off.",
        &TEST_MERGE_RELABEL_TID,
        GucContext::Suset,
        GucFlags::default(),
    );
    GucRegistry::define_bool_guc(
        c"bitbm25.test_unlock_before_exclusion_swap",
        c"Test builds: a bulk delete releases the structure lock before its swap.",
        c"Released at bitbm25-bulkdelete-unlocked and taken again before the swap (a negative control).",
        &TEST_UNLOCK_BEFORE_EXCLUSION_SWAP,
        GucContext::Suset,
        GucFlags::default(),
    );
    GucRegistry::define_string_guc(
        c"bitbm25.test_pending_alloc_blocks",
        c"Test builds: blocks new pending pages take, in order.",
        c"Comma-separated block numbers, each free when taken. Empty: the allocator's choice.",
        &TEST_PENDING_ALLOC_BLOCKS,
        GucContext::Suset,
        GucFlags::default(),
    );
    GucRegistry::define_int_guc(
        c"bitbm25.test_pending_target_block",
        c"Test builds: the pending page before whose read a process pauses.",
        c"0: none. The point bitbm25-pending-before-page runs there.",
        &TEST_PENDING_TARGET_BLOCK,
        0,
        i32::MAX,
        GucContext::Suset,
        GucFlags::default(),
    );
    GucRegistry::define_int_guc(
        c"bitbm25.test_pause_worker",
        c"Test builds: which process pauses at bitbm25.test_pending_target_block.",
        c"0: any; n: parallel worker n, which then waits for bitbm25.test_release_worker(n).",
        &TEST_PAUSE_WORKER,
        0,
        RELEASE_SLOTS as i32 - 1,
        GucContext::Suset,
        GucFlags::default(),
    );
    GucRegistry::define_int_guc(
        c"bitbm25.test_pause_chain",
        c"Test builds: the chain id whose walk pauses after its first page.",
        c"0: none. The point bitbm25-chain-after-first-page-of runs there, in the process bitbm25.test_pause_worker names (0: any).",
        &TEST_PAUSE_CHAIN,
        0,
        i32::MAX,
        GucContext::Suset,
        GucFlags::default(),
    );
    GucRegistry::define_int_guc(
        c"bitbm25.test_body_limit",
        c"Test builds: the longest pending record body, in bytes.",
        c"0: the record format's own limit, 2^31 - 1.",
        &TEST_BODY_LIMIT,
        0,
        i32::MAX,
        GucContext::Suset,
        GucFlags::default(),
    );
    GucRegistry::define_bool_guc(
        c"bitbm25.test_strict_pending_walk",
        c"Test builds: a pending walk refuses a successor of its captured tail.",
        c"Off: a pending walk stops at the tail it captured.",
        &TEST_STRICT_PENDING_WALK,
        GucContext::Suset,
        GucFlags::default(),
    );
    GucRegistry::define_int_guc(
        c"bitbm25.test_position_limit",
        c"Test builds: the builder's position and span limits in this backend.",
        c"0: the engine's own, 2^32 - 1.",
        &TEST_POSITION_LIMIT,
        0,
        i32::MAX,
        GucContext::Suset,
        GucFlags::default(),
    );
    GucRegistry::define_string_guc(
        c"bitbm25.test_validity_blocks",
        c"Test builds: the block count R16's cache rule and in-progress check take.",
        c"Empty: the metapage's. Otherwise a decimal below 2^32.",
        &TEST_VALIDITY_BLOCKS,
        GucContext::Suset,
        GucFlags::default(),
    );
    GucRegistry::define_bool_guc(
        c"bitbm25.test_skip_completion_check",
        c"Test builds: R16's in-progress check accepts every range.",
        c"A negative control only.",
        &TEST_SKIP_COMPLETION_CHECK,
        GucContext::Suset,
        GucFlags::default(),
    );
    GucRegistry::define_bool_guc(
        c"bitbm25.test_reference_leave_one_out",
        c"Test builds: the exactness reference leaves the pending list's first row out.",
        c"The reference check's positive control.",
        &TEST_REFERENCE_LEAVE_ONE_OUT,
        GucContext::Suset,
        GucFlags::default(),
    );
    GucRegistry::define_bool_guc(
        c"bitbm25.test_metapage_in_recovery",
        c"Test builds: a metapage read takes recovery as in progress.",
        c"A standby's read before its promotion, on a primary.",
        &TEST_METAPAGE_IN_RECOVERY,
        GucContext::Suset,
        GucFlags::default(),
    );
}

/// Applies `bitbm25.test_position_limit` to the engine on this thread, when it changed since the
/// last call (before a builder is made or a row is analyzed).
pub(crate) fn apply_test_limits() {
    use std::cell::Cell;
    thread_local! {
        static APPLIED: Cell<i32> = const { Cell::new(0) };
    }
    let n = TEST_POSITION_LIMIT.get();
    if APPLIED.with(|a| a.replace(n)) != n {
        mark("bitbm25-mutation:test_position_limit");
        bitbm25::oracle::set_position_limit(n as u64);
        bitbm25::oracle::set_span_limit(n as u64);
    }
}

/// Refuses a caller who is not a superuser: every mutation function calls it first (R30).
pub(crate) fn require_superuser(what: &str) {
    // SAFETY: reads the session's role.
    if !unsafe { pg_sys::superuser() } {
        crate::diag::Diag::new("permission-denied", PgSqlErrorCode::ERRCODE_INSUFFICIENT_PRIVILEGE, format!("{what} changes an index's pages: only a superuser may call it"))
            .hint("Call it as a superuser (test builds only).")
            .raise();
    }
}

/// Release flags for paused parallel workers, by worker number (`test_release_worker`), in a
/// test-only named DSM segment (Postgres's DSM registry, 17+).
pub(crate) const RELEASE_SLOTS: usize = 64;

#[repr(C)]
struct ReleaseFlags {
    cv: pg_sys::ConditionVariable,
    flags: [std::sync::atomic::AtomicU32; RELEASE_SLOTS],
}

unsafe extern "C-unwind" fn init_release(ptr: *mut std::ffi::c_void) {
    // SAFETY: the new segment, `size_of::<ReleaseFlags>()` bytes, ours to initialize.
    unsafe {
        std::ptr::write_bytes(ptr.cast::<u8>(), 0, std::mem::size_of::<ReleaseFlags>());
        pg_sys::ConditionVariableInit(&raw mut (*ptr.cast::<ReleaseFlags>()).cv);
    }
}

fn release_flags() -> *mut ReleaseFlags {
    let mut found = false;
    // SAFETY: a named segment of this size, initialized once by `init_release`.
    unsafe { pg_sys::GetNamedDSMSegment(c"pg_bitbm25 test worker release".as_ptr(), std::mem::size_of::<ReleaseFlags>(), Some(init_release), &mut found).cast() }
}

/// `test_release_worker(n)`: worker n's release flag set, its waiters woken.
pub(crate) fn release_worker(n: usize) {
    let f = release_flags();
    // SAFETY: the mapped segment.
    unsafe {
        (*f).flags[n].store(1, std::sync::atomic::Ordering::Release);
        pg_sys::ConditionVariableBroadcast(&raw mut (*f).cv);
    }
}

/// Waits for worker n's release flag, then clears it.
fn wait_for_release(n: usize) {
    let f = release_flags();
    // SAFETY: the mapped segment; the sleep takes interrupts.
    unsafe {
        while (*f).flags[n].swap(0, std::sync::atomic::Ordering::AcqRel) == 0 {
            pg_sys::ConditionVariableSleep(&raw mut (*f).cv, pg_sys::PG_WAIT_EXTENSION);
        }
        pg_sys::ConditionVariableCancelSleep();
    }
}

/// Before a pending page is read: the point `bitbm25-pending-before-page` when `block` is
/// `bitbm25.test_pending_target_block` and this process is the one `bitbm25.test_pause_worker`
/// names; a parallel worker named then waits for its release flag too.
pub(crate) fn before_pending_page(block: pg_sys::BlockNumber) {
    let target = TEST_PENDING_TARGET_BLOCK.get();
    if target == 0 || block != target as u32 {
        return;
    }
    mark("bitbm25-mutation:test_pending_target_block");
    let who = TEST_PAUSE_WORKER.get();
    // SAFETY: a plain read of this process's parallel worker number (-1: not a worker).
    let worker = unsafe { pg_sys::ParallelWorkerNumber } + 1;
    if who != 0 && who != worker {
        return;
    }
    crate::inject::injection_point(c"bitbm25-pending-before-page");
    if who != 0 {
        mark("bitbm25-mutation:test_pause_worker");
        wait_for_release(who as usize);
    }
}
