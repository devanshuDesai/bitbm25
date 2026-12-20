//! The server-wide scratch meter (measure builds; write-path I8, RC-I7, I10, review finding 8 and
//! Task 10 review M4: W0m's half, the same meter as head's pg/src/scratch_server.rs): the bytes every
//! backend's and worker's scratch files hold, summed in one named dynamic shared memory segment
//! (`GetNamedDSMSegment`, PostgreSQL 17 and up, no preload), read by
//! `bitbm25.measure_scratch_server(reset)`.
//!
//! The engine tells the process's observer every change in the bytes its scratch files hold, on
//! whatever thread makes it, so the observer only adds to atomics and never calls PostgreSQL. It is
//! installed when the library loads, and the segment is attached right then (last in `_PG_init`),
//! so a process's scratch counts from before it can grow (finding 8). Every entry point that writes
//! scratch (`ambulkdelete`, `amvacuumcleanup`, `ambuild` and a parallel build's worker; W0 has no
//! inserter merge) calls `attach` again: it attaches a process that is not attached yet (a
//! preloaded library's backend, which `_PG_init` never reached) and reports what that process grew
//! before, and in test builds `bitbm25.test_skip_scratch_attach` makes it skip counting instead.
//!
//! What is counted is the engine's scratch: a merge's directory (VACUUM's merges and a build's,
//! where W0's engine assembles the whole output segment beside its spills). A build's own files
//! (`build.rs`'s cut and merged `.seg` files, written with `File` and `BufWriter`) are not, on
//! head either: both builds count the same bytes, so a comparison of the two is like for like.
//!
//! What is counted is what the process gave to `live`. Growth that is not counted (a skipped
//! attach, or a process with no segment yet) goes to `missed`, in the segment at once when the
//! process has it, else at its next attach or at its exit. A read raises `scratch-meter-incomplete`
//! while `missed` is nonzero: never a short count. A process takes back no more than it gave, and
//! gives back what it still holds when it exits.
//!
//! Reset (`measure_scratch_server(true)`) starts a new interval: peak := live, which is `store`
//! then `fetch_max` with `live` read again, so `peak >= live` holds after it whatever grows
//! meanwhile. It is defined against a quiescent state or a synchronized interval: a writer that
//! grows and releases between the first read and the store is before the reset, and one that grows
//! after the store is in the new interval. It clears `missed` only when `live` is 0, so no counted
//! scratch is held anywhere and an uncounted writer's later releases take nothing from `live`
//! (they take back no more than their process gave); with `live` above 0 it raises and `missed`
//! stays.

use std::sync::atomic::{AtomicBool, AtomicI64, AtomicPtr, AtomicU64, Ordering::{Acquire, Relaxed, Release}};

use pgrx::prelude::*;

/// The segment's name in the DSM registry.
const SEGMENT: &std::ffi::CStr = c"bitbm25_scratch_server";

/// What every process adds to: the segment's whole content.
#[repr(C)]
pub(crate) struct Shared {
    /// The scratch bytes the counting processes hold now.
    pub(crate) live: AtomicI64,
    /// The most `live` was since the last reset.
    pub(crate) peak: AtomicI64,
    /// The bytes some process grew without counting them, since the last reset that found `live` 0.
    pub(crate) missed: AtomicU64,
}

impl Shared {
    pub(crate) const fn new() -> Shared {
        Shared { live: AtomicI64::new(0), peak: AtomicI64::new(0), missed: AtomicU64::new(0) }
    }

    /// (live, peak) as of now, or the bytes missed: never a count that leaves them out.
    pub(crate) fn read(&self) -> Result<(i64, i64), u64> {
        let live = self.live.load(Acquire);
        let peak = self.peak.load(Acquire).max(live);
        match self.missed.load(Acquire) {
            0 => Ok((live, peak)),
            missed => Err(missed),
        }
    }

    /// A new interval: `peak := live`, kept `>= live` against growth meanwhile; `missed` is cleared
    /// if `live` is 0. Then the first reading of the interval.
    pub(crate) fn reset(&self) -> Result<(i64, i64), u64> {
        self.reset_with(|| ())
    }

    /// `reset`, with `between` run after its first read of `live` and before its store to `peak`:
    /// where a writer's growth and release may fall (a test's own, in place of a thread).
    pub(crate) fn reset_with(&self, between: impl FnOnce()) -> Result<(i64, i64), u64> {
        let live = self.live.load(Acquire);
        between();
        self.peak.store(live, Release);
        self.peak.fetch_max(self.live.load(Acquire), Release);
        if self.live.load(Acquire) == 0 {
            self.missed.store(0, Release);
        }
        self.read()
    }
}

/// One process's side: where it adds, what it gave, what it has no segment to tell yet. A static
/// in the backend (and in a worker); a test makes its own.
pub(crate) struct Meter {
    shared: AtomicPtr<Shared>,
    /// What this process added to `live` and has not taken back.
    mine: AtomicI64,
    /// Bytes grown while there was no segment to tell, for the next attach or the exit.
    unreported: AtomicU64,
    /// Growth is not counted: the control of `bitbm25.test_skip_scratch_attach`, set by an entry
    /// point. Test builds alone set it.
    skipping: AtomicBool,
}

impl Meter {
    pub(crate) const fn new() -> Meter {
        Meter { shared: AtomicPtr::new(std::ptr::null_mut()), mine: AtomicI64::new(0), unreported: AtomicU64::new(0), skipping: AtomicBool::new(false) }
    }

    /// The engine's change in the bytes scratch files hold, from any thread.
    pub(crate) fn observe(&self, delta: i64) {
        // SAFETY: null, or the segment, mapped for the process's life (a pinned mapping) or a
        // test's leaked allocation.
        let Some(shared) = (unsafe { self.shared.load(Acquire).as_ref() }) else {
            if delta > 0 {
                self.unreported.fetch_add(delta.unsigned_abs(), Relaxed);
            }
            return;
        };
        if delta > 0 {
            if self.skipping.load(Relaxed) {
                shared.missed.fetch_add(delta.unsigned_abs(), Relaxed);
            } else {
                self.mine.fetch_add(delta, Relaxed);
                let live = shared.live.fetch_add(delta, Relaxed) + delta;
                shared.peak.fetch_max(live, Relaxed);
            }
        } else if delta < 0 {
            // a process takes back no more than it gave
            let (Ok(before) | Err(before)) = self.mine.try_update(Relaxed, Relaxed, |m| Some(m - m.min(-delta)));
            let took = before.min(-delta);
            if took > 0 {
                shared.live.fetch_sub(took, Relaxed);
            }
        }
    }

    /// Starts counting into `shared` (the process's own mapping of the segment), and tells it what
    /// the process grew before it had one.
    pub(crate) fn attach_to(&self, shared: &'static Shared) {
        self.shared.store((shared as *const Shared).cast_mut(), Release);
        let missed = self.unreported.swap(0, Relaxed);
        if missed > 0 {
            shared.missed.fetch_add(missed, Relaxed);
        }
    }

    pub(crate) fn attached(&self) -> bool {
        !self.shared.load(Acquire).is_null()
    }

    /// The process is leaving: what it still holds is not held any more, and what it grew before
    /// it had a segment is reported if it has one now.
    pub(crate) fn leave(&self) {
        // SAFETY: as in `observe`.
        let Some(shared) = (unsafe { self.shared.load(Acquire).as_ref() }) else { return };
        let missed = self.unreported.swap(0, Relaxed);
        if missed > 0 {
            shared.missed.fetch_add(missed, Relaxed);
        }
        let held = self.mine.swap(0, Relaxed);
        if held > 0 {
            shared.live.fetch_sub(held, Relaxed);
        }
    }

    pub(crate) fn unreported(&self) -> u64 {
        self.unreported.load(Relaxed)
    }

    /// Test builds: an entry point's say on whether this process counts.
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
    pub(crate) fn skipping(&self, on: bool) {
        self.skipping.store(on, Relaxed);
    }

    #[cfg(any(test, feature = "pg_test"))]
    pub(crate) fn is_skipping(&self) -> bool {
        self.skipping.load(Relaxed)
    }

    #[cfg(any(test, feature = "pg_test"))]
    pub(crate) fn mine(&self) -> i64 {
        self.mine.load(Relaxed)
    }

    /// A test points this process at a segment of its own, and gets the one it had back.
    #[cfg(any(test, feature = "pg_test"))]
    pub(crate) fn swap_segment(&self, to: Option<&'static Shared>) -> Option<&'static Shared> {
        // SAFETY: as in `observe`.
        unsafe { self.shared.swap(to.map_or(std::ptr::null_mut(), |s| (s as *const Shared).cast_mut()), Acquire).as_ref() }
    }

    /// This process's segment, if attached.
    pub(crate) fn segment(&self) -> Option<&'static Shared> {
        // SAFETY: as in `observe`.
        unsafe { self.shared.load(Acquire).as_ref() }
    }
}

/// This process's meter.
pub(crate) static METER: Meter = Meter::new();

fn observer(delta: i64) {
    METER.observe(delta);
}

#[pg_guard]
unsafe extern "C-unwind" fn init_segment(ptr: *mut std::ffi::c_void) {
    // SAFETY: the segment's `size_of::<Shared>()` bytes, new and not yet seen by any other backend.
    unsafe { ptr.cast::<Shared>().write(Shared::new()) };
}

/// Maps the segment (creating it the first time anyone does) and starts counting into it.
fn map() {
    let mut found = false;
    // SAFETY: the registry's own call, from a backend; the callback initializes a new segment.
    let ptr = unsafe { pg_sys::GetNamedDSMSegment(SEGMENT.as_ptr(), std::mem::size_of::<Shared>(), Some(init_segment), &mut found) };
    // SAFETY: the mapping is pinned for the process's life and holds a `Shared`.
    METER.attach_to(unsafe { &*ptr.cast::<Shared>() });
}

#[pg_guard]
unsafe extern "C-unwind" fn at_exit(_code: std::ffi::c_int, _arg: pg_sys::Datum) {
    // a process that never had the segment reports what it grew, if it can get it now
    if !METER.attached() && METER.unreported() > 0 {
        map();
    }
    METER.leave();
}

/// At library load, last in `_PG_init`: installs the engine's observer, registers the exit
/// report, and attaches the segment unless the library is loading into the postmaster (a
/// preloaded library's backends attach at their first entry point instead).
pub(crate) fn install() {
    ::bitbm25::set_scratch_observer(observer);
    // SAFETY: a callback for this process's exit; it takes no argument.
    unsafe { pg_sys::before_shmem_exit(Some(at_exit), pg_sys::Datum::from(0usize)) };
    // SAFETY: a plain read of the flag the postmaster sets while it loads preloaded libraries.
    if !unsafe { std::ptr::read(&raw const pg_sys::process_shared_preload_libraries_in_progress) } {
        map();
    }
}

/// An entry point that may write scratch (`ambulkdelete`, `amvacuumcleanup`,
/// `ambuild`, a parallel build's worker): this process counts into the server's segment from here.
/// Test builds: with `bitbm25.test_skip_scratch_attach` on it counts nothing, and what the entry
/// grows goes to `missed` (the control that shows a missing attach is seen).
pub(crate) fn scratch_server_attach() {
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
    METER.skipping(TEST_SKIP_SCRATCH_ATTACH.get());
    if !METER.attached() {
        map();
    }
}

/// Test builds: `bitbm25.test_skip_scratch_attach`, the control that shows a missing attach is seen.
/// A setting, as on head, so a parallel build's workers get the leader's value.
#[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
pub(crate) static TEST_SKIP_SCRATCH_ATTACH: pgrx::GucSetting<bool> = pgrx::GucSetting::<bool>::new(false);

/// Test builds: defines `bitbm25.test_skip_scratch_attach` (in `_PG_init`, before the prefix is
/// reserved).
#[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
pub(crate) fn register_gucs() {
    pgrx::GucRegistry::define_bool_guc(
        c"bitbm25.test_skip_scratch_attach",
        c"Test builds: the entry points that may write scratch count nothing into the server-wide scratch meter.",
        c"The meter raises scratch-meter-incomplete until a reset with nothing held (the control of measure_scratch_server).",
        &TEST_SKIP_SCRATCH_ATTACH,
        pgrx::GucContext::Suset,
        pgrx::GucFlags::default(),
    );
}

/// `bitbm25.measure_scratch_server(reset)`: the server's (live, peak) as of now, or with `reset` the
/// first reading of the interval it starts. Raises `scratch-meter-incomplete` while bytes were
/// missed, and after a reset that could not clear them.
pub(crate) fn reading(reset: bool) -> (i64, i64) {
    if !METER.attached() {
        map();
    }
    let shared = METER.segment().expect("attached above");
    match if reset { shared.reset() } else { shared.read() } {
        Ok(r) => r,
        Err(missed) => {
            pgrx::ereport!(
                PgLogLevel::ERROR,
                PgSqlErrorCode::ERRCODE_OBJECT_NOT_IN_PREREQUISITE_STATE,
                format!("scratch-meter-incomplete: {missed} bytes of scratch growth were not counted since the meter's last reset"),
                "Run bitbm25.measure_scratch_server(true) when no session is writing scratch; it clears this only then."
            );
            unreachable!("ereport(ERROR) does not return")
        }
    }
}
