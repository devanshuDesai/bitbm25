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
    // SQL functions that change an index's pages
    "bitbm25-mutation:test_rewrite_pending_body",
    "bitbm25-mutation:test_append_head",
    "bitbm25-mutation:test_set_pending_rows",
    "bitbm25-mutation:test_corrupt_chain_link",
    "bitbm25-mutation:test_set_meta_endpoint",
    "bitbm25-mutation:test_set_pending_ordinal",
    "bitbm25-mutation:test_advance_generation",
    "bitbm25-mutation:test_exclusion_swap",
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

pub(crate) fn register_gucs() {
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
