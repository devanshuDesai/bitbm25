//! The upgrade rule (docs/upgrading.md): one build of pg_bitbm25 writes a server's indexes at a
//! time. A backend loads the library once and keeps it, so after new files are installed without a
//! restart, backends that started before keep the old build while new ones load the new one. Two
//! builds' write paths interleaved can damage an index: an old VACUUM can publish a merge of
//! segments a new inserter has already merged, which lists their rows twice, and two allocators can
//! lose pages between them.
//!
//! Every index write calls [`check`] first: `ambuild`, `ambuildempty`, `aminsert` (whose flush and
//! merge, and `aminsertcleanup`'s, follow only its own), `ambulkdelete`, `amvacuumcleanup` outside
//! ANALYZE. Once a backend may write, the check is one branch on a flag in its own memory. Before
//! that, it takes the registry's lock and scans the registry: when no live backend of another build
//! is recorded, it records this backend's build and keeps the answer for the rest of its life;
//! otherwise it raises `restart-required` naming those backends, and the next write checks again, so
//! turnover alone ends a refusal. A backend is recorded only once allowed, and stays recorded until
//! it exits; its check and its record happen under one hold of the lock. So of two backends of
//! different builds, the one that checks second sees the first and is refused while the first lives,
//! which keeps a cached answer exact. Recording at the first write rather than at load leaves the
//! query path as it was, and a backend that only reads blocks no other build.
//!
//! The registry is a named dynamic shared memory segment (`GetNamedDSMSegment`: PostgreSQL 17 and
//! up, no preload), which lasts as long as the postmaster: a restart, or the crash restart that any
//! backend's crash brings, starts it empty. It has one slot per PGPROC, at the backend's ProcNumber,
//! holding its PID, build ID and version. A backend clears its own slot when it exits
//! (`before_shmem_exit`). A record is live while the PGPROC at its ProcNumber still has its PID, so
//! a record left by a backend that never ran its exit callback refuses nothing.
//!
//! The segment's name and layout are a contract between every build that has this check, past and
//! future: a build that changed either would not see the backends of this one. A new layout needs a
//! new name, and the build that brings it must check this one too.
//!
//! Reads are not checked against the registry: the index's formats are versioned, and a build
//! refuses one it can't read. What a leader shares with its parallel workers has no version, and a
//! worker loads the library itself, so the one installed when it starts. The leader therefore puts
//! its build ID first in that memory, for a scan and for an index build, and a worker of another
//! build raises `restart-required` before it reads the rest ([`check_leader`]). That place, the first
//! 16 bytes, is a contract between builds too; an older build has other bytes there, which differ.
//!
//! Builds from before this check record nothing, so an upgrade from one needs the restart, with
//! nothing to stop its writes if the restart is skipped.

use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering::Relaxed};

use pgrx::prelude::*;

/// This library's build ID: 128 random bits from `build.rs`, new whenever anything compiled into
/// the library changes.
const BUILD_ID: [u8; 16] = match parse_id(env!("BITBM25_BUILD_ID").as_bytes()) {
    Some(id) => id,
    None => panic!("BITBM25_BUILD_ID is not 32 hex digits"),
};
const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The registry's name in the DSM registry (the contract above).
const SEGMENT: &std::ffi::CStr = c"pg_bitbm25 builds v1";
/// `Header::magic`.
const MAGIC: u32 = u32::from_be_bytes(*b"bb25");

/// The segment's first bytes; `Header::slots` slots follow.
#[repr(C)]
struct Header {
    magic: u32,
    /// `ProcGlobal->allProcCount` when the segment was made, fixed for the postmaster's life.
    slots: u32,
    /// The lock's tranche, made with the segment.
    tranche: i32,
    _reserved: u32,
    lock: pg_sys::LWLock,
}

/// One backend's record. `pid` 0: an empty slot.
#[repr(C)]
#[derive(Clone, Copy)]
struct Slot {
    pid: i32,
    _reserved: u32,
    build: [u8; 16],
    /// The library's version, NUL-padded.
    version: [u8; 16],
}

/// Whether this backend may write: set by its first check that passes, never cleared.
static ALLOWED: AtomicBool = AtomicBool::new(false);
/// The registry, mapped in this backend; null before its first check.
static REGISTRY: AtomicPtr<Header> = AtomicPtr::new(std::ptr::null_mut());
/// Whether this backend's exit callback is registered.
static ON_EXIT: AtomicBool = AtomicBool::new(false);

/// Before any write to `index`: refuses it, with `restart-required`, while a live backend of
/// another build is allowed to write. Once this backend is allowed it only reads its own flag.
#[inline(always)]
pub(crate) fn check(index: pg_sys::Relation) {
    if !ALLOWED.load(Relaxed) {
        first_check(index);
    }
}

#[cold]
#[inline(never)]
fn first_check(index: pg_sys::Relation) {
    let me = this_build();
    let others = record(me);
    if !others.is_empty() {
        refuse(index, me, &others);
    }
}

/// In a parallel worker, before it reads anything else in `shared`, the memory its leader filled for
/// `what` (scan, index build): refuses it, with `restart-required`, unless the leader's build, its
/// first 16 bytes, is this one.
///
/// # Safety
/// `shared` points to at least 16 readable bytes, written before the worker started.
pub(crate) unsafe fn check_leader<T>(shared: *const T, what: &str) {
    // SAFETY: the caller's; no alignment is assumed.
    let leader = unsafe { shared.cast::<[u8; 16]>().read_unaligned() };
    let me = this_build();
    if leader != me {
        crate::diag::Diag::new("restart-required", PgSqlErrorCode::ERRCODE_OBJECT_IN_USE, format!("a parallel worker of a bitbm25 {what} runs another build of pg_bitbm25 than its leader"))
            .detail(format!("The worker runs pg_bitbm25 {VERSION} (build {}); its leader, the session's backend, loaded the library before new files were installed.", hex(&me)))
            .hint("Restart Postgres to finish the upgrade. Without a restart, reconnect this session, so that its backend loads the installed build.")
            .raise();
    }
}

/// Under the registry's lock: the live records of other builds; when there are none, this backend
/// is recorded and allowed.
fn record(me: [u8; 16]) -> Vec<Slot> {
    let reg = registry();
    on_exit();
    // SAFETY: the mapped registry; its slots are read and written only under its lock, held here
    // in exclusive mode.
    unsafe {
        let mine = my_slot(reg);
        let lock = &raw mut (*reg).lock;
        pg_sys::LWLockAcquire(lock, pg_sys::LWLockMode::LW_EXCLUSIVE);
        let all = slots(reg);
        // our own slot too: a live record of another build there is a second library in this backend
        let others: Vec<Slot> = all.iter().enumerate().filter(|&(i, s)| s.pid != 0 && s.build != me && alive(i, s.pid)).map(|(_, s)| *s).collect();
        if others.is_empty() {
            let mut version = [0u8; 16];
            let v = &VERSION.as_bytes()[..VERSION.len().min(16)];
            version[..v.len()].copy_from_slice(v);
            all[mine] = Slot { pid: pg_sys::MyProcPid, _reserved: 0, build: me, version };
            ALLOWED.store(true, Relaxed);
        }
        pg_sys::LWLockRelease(lock);
        others
    }
}

/// This process's build: the library's, or in test builds `bitbm25.test_build_id`'s (in a parallel
/// worker `bitbm25.test_worker_build_id`'s first).
pub(crate) fn this_build() -> [u8; 16] {
    // SAFETY: a plain read of this process's worker number (-1: not a worker).
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
    if let Some(v) = crate::mutations::TEST_WORKER_BUILD_ID.get().and_then(|c| c.into_string().ok()).filter(|s| !s.is_empty() && unsafe { pg_sys::ParallelWorkerNumber } >= 0) {
        crate::mutations::mark("bitbm25-mutation:test_worker_build_id");
        return parse_id(v.as_bytes()).unwrap_or_else(|| pgrx::error!("bitbm25.test_worker_build_id = '{v}': expected 32 hex digits"));
    }
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
    if let Some(v) = crate::mutations::TEST_BUILD_ID.get().and_then(|c| c.into_string().ok()).filter(|s| !s.is_empty()) {
        crate::mutations::mark("bitbm25-mutation:test_build_id");
        return parse_id(v.as_bytes()).unwrap_or_else(|| pgrx::error!("bitbm25.test_build_id = '{v}': expected 32 hex digits"));
    }
    BUILD_ID
}

/// The registry, mapped (made the first time any backend asks).
fn registry() -> *mut Header {
    let reg = REGISTRY.load(Relaxed);
    if !reg.is_null() {
        return reg;
    }
    let mut found = false;
    // SAFETY: the DSM registry's call, from a backend; `init` fills a new segment.
    let reg = unsafe { pg_sys::GetNamedDSMSegment(SEGMENT.as_ptr(), size(), Some(init), &mut found) }.cast::<Header>();
    // SAFETY: the segment, mapped for the rest of this process's life; its header is written once,
    // by `init`, before any backend can map it.
    let (magic, slots, tranche) = unsafe { ((*reg).magic, (*reg).slots, (*reg).tranche) };
    if magic != MAGIC || slots != proc_count() {
        crate::diag::Diag::new("internal", PgSqlErrorCode::ERRCODE_INTERNAL_ERROR, format!("pg_bitbm25's build registry has magic {magic:#x} and {slots} slots, not {MAGIC:#x} and {}", proc_count()))
            .hint("Report this as a bug in pg_bitbm25; restarting Postgres makes the registry again.")
            .raise();
    }
    // SAFETY: names the tranche in this backend's wait events; the name is static.
    unsafe { pg_sys::LWLockRegisterTranche(tranche, c"pg_bitbm25 builds".as_ptr()) };
    REGISTRY.store(reg, Relaxed);
    reg
}

/// The PGPROCs there are, so the ProcNumbers a backend can have.
fn proc_count() -> u32 {
    // SAFETY: set up with shared memory, before any backend starts, and fixed after.
    unsafe { (*pg_sys::ProcGlobal).allProcCount }
}

fn size() -> usize {
    std::mem::size_of::<Header>() + proc_count() as usize * std::mem::size_of::<Slot>()
}

#[pg_guard]
unsafe extern "C-unwind" fn init(ptr: *mut std::ffi::c_void) {
    // SAFETY: the new segment's `size()` bytes (not zeroed by dsm_create), seen by no other backend
    // until the registry's entry lock is released.
    unsafe {
        std::ptr::write_bytes(ptr.cast::<u8>(), 0, size());
        let h = ptr.cast::<Header>();
        (*h).magic = MAGIC;
        (*h).slots = proc_count();
        (*h).tranche = pg_sys::LWLockNewTrancheId();
        pg_sys::LWLockInitialize(&raw mut (*h).lock, (*h).tranche);
    }
}

/// The registry's slots.
///
/// # Safety
/// `reg` is the mapped registry, and the caller holds its lock.
unsafe fn slots<'a>(reg: *mut Header) -> &'a mut [Slot] {
    // SAFETY: `Header::slots` slots follow the header, as `size` made the segment.
    unsafe { std::slice::from_raw_parts_mut(reg.add(1).cast::<Slot>(), (*reg).slots as usize) }
}

/// This backend's slot: its ProcNumber.
///
/// # Safety
/// `reg` is the mapped registry.
unsafe fn my_slot(reg: *mut Header) -> usize {
    // SAFETY: this backend's ProcNumber, set before any index is opened; the header's count.
    let (n, slots) = unsafe { (pg_sys::MyProcNumber, (*reg).slots) };
    match usize::try_from(n) {
        Ok(i) if i < slots as usize => i,
        _ => crate::diag::Diag::new("internal", PgSqlErrorCode::ERRCODE_INTERNAL_ERROR, format!("ProcNumber {n} is outside pg_bitbm25's build registry of {slots} slots"))
            .hint("Report this as a bug in pg_bitbm25.")
            .raise(),
    }
}

/// Whether backend `pid` still holds the PGPROC at `procno`: a record whose backend exited without
/// its exit callback is not alive, whoever has its PID or its ProcNumber now.
///
/// The PID is read without the PGPROC's locks. A backend whose record is live can't give up its
/// PGPROC meanwhile: it clears the record first (`at_exit`), under the registry's lock, which the
/// caller holds. For a dead record the PID read may be one just replaced, which at worst refuses one
/// write that the next check allows.
///
/// # Safety
/// From a backend, with shared memory attached and the registry's lock held.
unsafe fn alive(procno: usize, pid: i32) -> bool {
    // SAFETY: a PGPROC of the fixed array, or null for an unused one; its PID is an aligned int
    // other processes may write, so it is read once, volatile.
    unsafe {
        let p = pg_sys::ProcNumberGetProc(procno as pg_sys::ProcNumber);
        !p.is_null() && (&raw const (*p).pid).read_volatile() == pid
    }
}

/// Registers, once, the callback that clears this backend's record when it exits.
fn on_exit() {
    if !ON_EXIT.load(Relaxed) {
        // SAFETY: a callback for this process's exit; it takes no argument.
        unsafe { pg_sys::before_shmem_exit(Some(at_exit), pg_sys::Datum::from(0usize)) };
        ON_EXIT.store(true, Relaxed);
    }
}

#[pg_guard]
unsafe extern "C-unwind" fn at_exit(_code: std::ffi::c_int, _arg: pg_sys::Datum) {
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
    if crate::mutations::TEST_SKIP_BUILD_UNREGISTER.get() {
        crate::mutations::mark("bitbm25-mutation:test_skip_build_unregister");
        return;
    }
    let reg = REGISTRY.load(Relaxed);
    if reg.is_null() || !ALLOWED.load(Relaxed) {
        return;
    }
    // SAFETY: the registry, still mapped (before_shmem_exit runs before DSM detaches); this
    // backend's own slot, under the lock.
    unsafe {
        let mine = my_slot(reg);
        let lock = &raw mut (*reg).lock;
        pg_sys::LWLockAcquire(lock, pg_sys::LWLockMode::LW_EXCLUSIVE);
        let slot = &mut slots(reg)[mine];
        if slot.pid == pg_sys::MyProcPid {
            slot.pid = 0;
        }
        pg_sys::LWLockRelease(lock);
    }
}

/// Raises `restart-required` for a write to `index` by build `me`, naming `others`' backends.
fn refuse(index: pg_sys::Relation, me: [u8; 16], others: &[Slot]) -> ! {
    // SAFETY: the open index the caller would write, and its pg_index row.
    let (name, oid, heap) = unsafe { (pgrx::PgRelation::from_pg(index).name().to_string(), (*index).rd_id, (*(*index).rd_index).indrelid) };
    // their backends, by build: "backend 7 runs ...", "backends 7, 9 run ..."
    let mut builds: Vec<([u8; 16], [u8; 16], Vec<i32>)> = Vec::new();
    for s in others {
        match builds.iter_mut().find(|b| b.0 == s.build && b.1 == s.version) {
            Some(b) => b.2.push(s.pid),
            None => builds.push((s.build, s.version, vec![s.pid])),
        }
    }
    let theirs: Vec<String> = builds
        .iter_mut()
        .map(|(build, version, pids)| {
            pids.sort_unstable();
            let mut who: Vec<String> = pids.iter().take(10).map(i32::to_string).collect();
            if pids.len() > 10 {
                who.push(format!("and {} more", pids.len() - 10));
            }
            let (backends, run) = if pids.len() == 1 { ("backend", "runs") } else { ("backends", "run") };
            let version = String::from_utf8_lossy(&version[..version.iter().position(|&c| c == 0).unwrap_or(16)]).into_owned();
            format!("{backends} {} {run} pg_bitbm25 {version} (build {})", who.join(", "), hex(build))
        })
        .collect();
    crate::diag::Diag::new("restart-required", PgSqlErrorCode::ERRCODE_OBJECT_IN_USE, format!("bitbm25 index \"{name}\" can't be written while backends run another build of pg_bitbm25"))
        .detail(format!("This backend runs pg_bitbm25 {VERSION} (build {}); {} and may write. Two builds never write a server's indexes at once.", hex(&me), theirs.join("; ")))
        .hint("Restart Postgres to finish the upgrade. Without a restart, end every session that started before the new files were installed, this one included if it did. Writes resume once one build is left.")
        .relation(heap, oid)
        .raise()
}

/// 32 hex digits as a build ID.
const fn parse_id(s: &[u8]) -> Option<[u8; 16]> {
    if s.len() != 32 {
        return None;
    }
    let mut id = [0u8; 16];
    let mut i = 0;
    while i < 32 {
        let d = match s[i] {
            c @ b'0'..=b'9' => c - b'0',
            c @ b'a'..=b'f' => c - b'a' + 10,
            c @ b'A'..=b'F' => c - b'A' + 10,
            _ => return None,
        };
        id[i / 2] |= d << (4 * (1 - i % 2));
        i += 1;
    }
    Some(id)
}

fn hex(id: &[u8; 16]) -> String {
    id.iter().map(|b| format!("{b:02x}")).collect()
}

/// Test builds: the registry's records, live or not, as (pid, build) (t/059).
#[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
pub(crate) fn records() -> Vec<(i32, String)> {
    let reg = registry();
    // SAFETY: the mapped registry, read under its lock.
    unsafe {
        let lock = &raw mut (*reg).lock;
        pg_sys::LWLockAcquire(lock, pg_sys::LWLockMode::LW_SHARED);
        let out = slots(reg).iter().filter(|s| s.pid != 0).map(|s| (s.pid, hex(&s.build))).collect();
        pg_sys::LWLockRelease(lock);
        out
    }
}

/// Test builds: the first check again, though this backend is allowed: what a second build loaded
/// into one backend runs, its own flags unset (t/059 (g)).
#[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
pub(crate) fn check_again(index: pg_sys::Relation) {
    first_check(index);
}

/// Test builds: the check's cost (t/059 (f)), run as a backend's first write runs it (in a new
/// backend, with the registry's attach), then again: microseconds each, and the registry's slots.
#[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
pub(crate) fn check_cost() -> (f64, f64, i32) {
    let me = this_build();
    let timed = || {
        let t = std::time::Instant::now();
        let others = record(me);
        let us = t.elapsed().as_secs_f64() * 1e6;
        assert!(others.is_empty(), "another build is recorded");
        us
    };
    let first = timed();
    let again = timed();
    // SAFETY: the registry `record` mapped.
    (first, again, unsafe { (*registry()).slots } as i32)
}
