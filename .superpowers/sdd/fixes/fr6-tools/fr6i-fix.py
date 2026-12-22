# fr6i-fix.py: fixes-fr6 phase 2i, the fix commit's edit (run from the worktree root, after fr6i-red.py):
# recovery_in_progress() asks Postgres until it says recovery is over, then answers false.
p='pg/src/page/meta.rs'
s=open(p).read()
old='''/// Whether recovery is in progress, read before a metapage read (promotion is one-way, so a
/// metapage read during recovery is never taken as read after it); in test builds also
/// `bitbm25.test_metapage_in_recovery`.
pub(crate) fn recovery_in_progress() -> bool {
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
    if crate::mutations::TEST_METAPAGE_IN_RECOVERY.get() {
        crate::mutations::mark("bitbm25-mutation:test_metapage_in_recovery");
        return true;
    }
    #[cfg(any(test, feature = "pg_test"))]
    crate::testing::count_recovery_read();
    // SAFETY: a plain read of the recovery state.
    unsafe { pg_sys::RecoveryInProgress() }
}'''
new='''/// Whether recovery is in progress, read before a metapage read (promotion is one-way, so a
/// metapage read during recovery is never taken as read after it); in test builds also
/// `bitbm25.test_metapage_in_recovery`. Once Postgres says recovery is over, this backend doesn't
/// ask again: a backend never sees recovery resume (Postgres's `RecoveryInProgress` caches the same
/// answer in `LocalRecoveryInProgress`), and each ask is a guarded call into Postgres, about 160
/// instructions, made by every metapage read (about twelve a plan of case 17's WHERE).
pub(crate) fn recovery_in_progress() -> bool {
    use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
    static OVER: AtomicBool = AtomicBool::new(false);
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
    if crate::mutations::TEST_METAPAGE_IN_RECOVERY.get() {
        crate::mutations::mark("bitbm25-mutation:test_metapage_in_recovery");
        return true;
    }
    if OVER.load(Relaxed) {
        return false;
    }
    #[cfg(any(test, feature = "pg_test"))]
    crate::testing::count_recovery_read();
    // SAFETY: a plain read of the recovery state.
    let in_recovery = unsafe { pg_sys::RecoveryInProgress() };
    OVER.store(!in_recovery, Relaxed);
    in_recovery
}'''
assert old in s, "recovery_in_progress not as expected"
s=s.replace(old,new,1)
open(p,'w').write(s)
