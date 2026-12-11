//! Cache files (spec "Cache files"): each segment's bytes copied once from its pages into a file
//! every backend maps, so the only in-memory copy is the OS page cache.
//!
//! `$PGDATA/bitbm25_cache/<tablespace>/<database>/<relfilenumber>-<incarnation>/<chain>-<crc>.seg`.
//! A stamp file holds the cluster's system identifier and timeline; when either changes (a
//! restored backup, PITR, promotion, pg_rewind) the whole cache is deleted before use.
//!
//! How a file is made (lead decision 24): written to a temporary name beside its own, then made
//! durable as Postgres makes its files durable (`pg_fsync`, rename, the directory synced), so
//! `fsync` and `wal_sync_method` govern it as they govern the data files. The publisher of a
//! segment (a build, a flush, a VACUUM merge) writes its file from the bytes it holds before the
//! swap that publishes it (`seed`, `Tee`). A file that must still be built (after a wipe or a
//! crash, or when a seed failed) has one builder; the other backends that need it wait for it
//! (`Builder`). The waits and the file I/O report wait events of their own (`Event`).

use std::ffi::CString;
use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed};

use bitbm25::Segment;
use pgrx::prelude::*;
use pgrx::PgRelation;

use crate::page::chain::{copy_chain, stamp_mismatch_error};
use crate::page::manifest::{read_manifest, structure_lock, SegmentEntry, StructureGuard};
use crate::page::meta::read_meta;
use crate::page::stamp::Kind;

/// The cache's root, relative to the data directory (every backend's working directory).
pub(crate) const ROOT: &str = "bitbm25_cache";

/// The cache files this backend has mapped and built (`ensure`), so far: an instrumented scan
/// reads them before and after it opens its views (`EXPLAIN ANALYZE`'s `Cache Files Mapped` and
/// `Cache Files Built`). A file built is then mapped, and counts in both.
pub(crate) static MAPPED: AtomicU64 = AtomicU64::new(0);
pub(crate) static BUILT: AtomicU64 = AtomicU64::new(0);

/// Device flushes this backend's cache-file writes asked for (tests): each `pg_fsync` of a file
/// and each sync of its directory while Postgres's `fsync` is on. Under `fsync = off` `pg_fsync`
/// returns at once and issues no system call (fd.c's `pg_fsync_no_writethrough` and
/// `pg_fsync_writethrough` both test `enableFsync` first), so none is counted.
pub(crate) static SYNCS: AtomicU64 = AtomicU64::new(0);

/// The cache's wait events, in pg_stat_activity's `Extension` class (registered by name on first
/// use, `WaitEventExtensionNew`, Postgres 17+): writing a file, making it durable (sync, rename,
/// the directory's sync), and waiting for another backend's build of the same file.
#[derive(Clone, Copy)]
enum Event {
    Write,
    Sync,
    Wait,
}

impl Event {
    fn info(self) -> u32 {
        static IDS: [AtomicU32; 3] = [const { AtomicU32::new(0) }; 3];
        let slot = &IDS[self as usize];
        match slot.load(Relaxed) {
            0 => {
                let name = match self {
                    Event::Write => c"Bitbm25CacheFileWrite",
                    Event::Sync => c"Bitbm25CacheFileSync",
                    Event::Wait => c"Bitbm25CacheFileWait",
                };
                // SAFETY: a NUL-terminated name shorter than NAMEDATALEN; Postgres returns the
                // event's id, registering the name once for the cluster.
                let id = unsafe { pg_sys::WaitEventExtensionNew(name.as_ptr()) };
                slot.store(id, Relaxed);
                id
            }
            id => id,
        }
    }
}

/// `f`, reported as `e` while it runs. Postgres's wait events don't nest, so `f` is a leaf: a
/// system call, not anything that reads pages (which report their own).
fn waiting<T>(e: Event, f: impl FnOnce() -> T) -> T {
    let info = e.info();
    // SAFETY: this backend's wait-event slot; an error inside `f` is reset by the abort.
    unsafe { pg_sys::pgstat_report_wait_start(info) };
    let out = f();
    // SAFETY: as above.
    unsafe { pg_sys::pgstat_report_wait_end() };
    out
}

/// A cache file being written: each write reports `Bitbm25CacheFileWrite`.
struct Reported(File);

impl Write for Reported {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        waiting(Event::Write, || self.0.write(b))
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn count_sync() {
    // SAFETY: a plain read of the setting `pg_fsync` reads.
    if unsafe { pg_sys::enableFsync } {
        SYNCS.fetch_add(1, Relaxed);
    }
}

/// `file`'s bytes made durable by Postgres's `pg_fsync`: `fsync(2)`, `F_FULLFSYNC` only under
/// `wal_sync_method = fsync_writethrough` (where the platform has it), nothing under `fsync = off`.
fn sync_file(file: &File) -> io::Result<()> {
    count_sync();
    // SAFETY: an open descriptor, opened for writing (as `pg_fsync` asserts of a file).
    match waiting(Event::Sync, || unsafe { pg_sys::pg_fsync(file.as_raw_fd()) }) {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

/// The directory `dir` synced, as `durable_rename` syncs a renamed file's directory
/// (`fsync_fname_ext`, which ignores what a platform doesn't allow for directories). Its failure is
/// logged by Postgres at LOG and returned: never `fsync_fname`'s `data_sync_elevel`, a PANIC for
/// data files, since a cache file is derived data.
fn sync_dir(dir: &Path) -> io::Result<()> {
    count_sync();
    let c = CString::new(dir.as_os_str().as_bytes()).map_err(io::Error::other)?;
    // SAFETY: a NUL-terminated path; the call logs its own error and returns -1.
    match waiting(Event::Sync, || unsafe { pg_sys::fsync_fname_ext(c.as_ptr(), true, false, pg_sys::LOG as i32) }) {
        0 => Ok(()),
        _ => Err(io::Error::other("the server log has the error")),
    }
}

/// Makes the written temporary file `tmp` (`file`) the cache file `path`: synced, renamed into
/// place, its directory synced. Whatever fails, nothing is left at `path`: a file whose sync
/// failed is never used (the temporary one is its `Temp`'s to remove).
fn install(file: File, tmp: &Path, path: &Path) -> io::Result<()> {
    at("sync", sync_file(&file))?;
    drop(file);
    at("rename", waiting(Event::Sync, || rename_into(tmp, path)))?;
    if let Err(e) = sync_dir(path.parent().expect("a file in a directory")) {
        let _ = fs::remove_file(path); // (another backend may have mapped it: its bytes are whole)
        return Err(step("sync the directory", e));
    }
    Ok(())
}

/// `MAPPED` and `BUILT` as they stand.
pub(crate) fn files() -> (u64, u64) {
    (MAPPED.load(Relaxed), BUILT.load(Relaxed))
}

fn current_stamp() -> String {
    // SAFETY: plain reads of the cluster's identity and its current timeline.
    let (system, timeline) = unsafe {
        let tli = if pg_sys::RecoveryInProgress() {
            let mut tli = 0;
            pg_sys::GetXLogReplayRecPtr(&mut tli);
            tli
        } else {
            pg_sys::GetWALInsertionTimeLine()
        };
        (pg_sys::GetSystemIdentifier(), tli)
    };
    format!("system {system} timeline {timeline}\n")
}

/// Wipes the cache if it was made by another cluster history, and stamps it as this one's.
pub(crate) fn check_stamp_file() {
    let want = current_stamp();
    let stamp = Path::new(ROOT).join("STAMP");
    if fs::read_to_string(&stamp).ok().as_deref() == Some(&want) {
        return;
    }
    if Path::new(ROOT).exists() {
        let _ = fs::remove_dir_all(ROOT); // other backends' open maps stay valid; their builds retry
    }
    let _ = fs::create_dir_all(ROOT);
    let tmp = Path::new(ROOT).join(format!("STAMP.tmp.{}", std::process::id()));
    if fs::write(&tmp, &want).and_then(|_| fs::rename(&tmp, &stamp)).is_err() {
        let _ = fs::remove_file(&tmp); // a concurrent wipe; the next open stamps it
    }
}

/// The index's cache directory for this incarnation.
pub(crate) fn index_dir(rel: &PgRelation, incarnation: u64) -> PathBuf {
    // SAFETY: an open relation's locator.
    let l = unsafe { (*rel.as_ptr()).rd_locator };
    Path::new(ROOT).join(l.spcOid.to_u32().to_string()).join(l.dbOid.to_u32().to_string()).join(format!("{}-{incarnation:016x}", l.relNumber.to_u32()))
}

pub(crate) fn segment_path(rel: &PgRelation, incarnation: u64, e: &SegmentEntry) -> PathBuf {
    file_path(rel, incarnation, e.chain.chain_id, e.header_crc)
}

fn file_path(rel: &PgRelation, incarnation: u64, chain_id: u64, header_crc: u32) -> PathBuf {
    index_dir(rel, incarnation).join(format!("{chain_id}-{header_crc:08x}.seg"))
}

/// Deletes the cache file of a segment whose pages were recycled, if there is one (best effort:
/// the sweep removes what this leaves).
pub(crate) fn remove(rel: &PgRelation, incarnation: u64, chain_id: u64, header_crc: u32) {
    let _ = fs::remove_file(file_path(rel, incarnation, chain_id, header_crc));
}

/// Writes through, computing the CRC32 of what passes.
struct Crc<W: Write>(W, crc32fast::Hasher);
impl<W: Write> Write for Crc<W> {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        let n = self.0.write(b)?;
        self.1.update(&b[..n]);
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

/// The segment, mapped from its cache file, built from its pages first if there is none.
/// (The stamp is checked here, where a file is read or made, not at every view: a backend
/// whose segments are all mapped touches no file.) A missing or damaged file is judged again
/// under its `Builder` lock, so one backend builds it and the others map what it built. Only a
/// file or directory gone (NotFound, `vanished`) is retried, up to 8 rounds; the file system's
/// other errors raise at once (`io-error`, DETAIL the step and the OS error: a failed sync among
/// them, so its file is never used), and a file whose bytes are damaged is rebuilt from the pages,
/// as Postgres rebuilds its relcache init file.
pub(crate) fn ensure(rel: &PgRelation, incarnation: u64, e: &SegmentEntry) -> Segment {
    check_stamp_file();
    let path = segment_path(rel, incarnation, e);
    let fail = |what: &str, err: io::Error| -> ! { crate::diag::raise_io(&format!("{what} bitbm25 cache file {}", path.display()), err) };
    let open = || Segment::open(&path).map_err(|err| vanished(&path, err));
    let mapped = |s: Segment| {
        MAPPED.fetch_add(1, Relaxed);
        s
    };
    let mut last = None;
    for _ in 0..8 {
        match open() {
            Ok(s) => return mapped(s),
            // none yet, or wiped meanwhile (a new cluster history's stamp, a file system cleanup;
            // a sweep never removes a directory a live transaction may use: `relfilenumber_in_use`)
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            // the file system refused it (permissions, open files): nothing to rebuild
            Err(err) if err.raw_os_error().is_some() => fail("open", step("open", err)),
            Err(_) => {} // damaged: judged again under the lock
        }
        // one builder per file: the others wait here, then map what it built
        let _builder = Builder::lock(rel, e);
        match open() {
            Ok(s) => return mapped(s),
            Err(err) if err.kind() == io::ErrorKind::NotFound => last = Some(step("open", err)),
            Err(err) if err.raw_os_error().is_some() => fail("open", step("open", err)),
            Err(err) => {
                pgrx::log!("bitbm25: rebuilding damaged cache file {}: {err}", path.display());
                match fs::remove_file(&path) {
                    Err(rm) if rm.kind() != io::ErrorKind::NotFound => fail("remove", step("remove", rm)),
                    _ => last = Some(step("open", err)),
                }
            }
        }
        match build(rel, e, &path) {
            Ok(()) => {
                BUILT.fetch_add(1, Relaxed);
                continue; // renamed into place: open it
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => last = Some(err),
            Err(err) => fail("build", err),
        }
    }
    let last = last.map_or_else(String::new, |e| format!(", the last: {e}"));
    fail("build", io::Error::other(format!("8 attempts failed{last}")))
}

/// Reads `path` through (`bitbm25.prewarm`), so its pages are in the OS cache: `posix_fadvise`
/// `WILLNEED` first where the platform has it (not macOS), then the bytes in 1 MB reads,
/// interrupts checked between. Returns the bytes read.
pub(crate) fn read_through(path: &Path) -> io::Result<u64> {
    use std::io::Read;
    let mut f = fs::File::open(path)?;
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        unsafe extern "C" {
            fn posix_fadvise(fd: i32, offset: i64, len: i64, advice: i32) -> i32;
        }
        const POSIX_FADV_WILLNEED: i32 = 3;
        // SAFETY: an open file's descriptor; advice only.
        unsafe { posix_fadvise(f.as_raw_fd(), 0, 0, POSIX_FADV_WILLNEED) };
    }
    let mut buf = vec![0u8; 1 << 20];
    let mut n = 0u64;
    loop {
        pgrx::check_for_interrupts();
        match f.read(&mut buf)? {
            0 => return Ok(n),
            k => n += k as u64,
        }
    }
}

/// The lock that makes one backend the builder of a cache file (lead decision 24 (3)): a
/// heavyweight lock on the index page that begins the segment's chain, the kind of lock the
/// structure lock is on page 0 (and GIN's on its pending list). Others that need the file wait for
/// it as Postgres waits for another backend's work to finish, under a wait event of their own
/// (`Bitbm25CacheFileWait`): asked for conditionally, then slept for on the latch between asks
/// (1 ms, doubling to 10), with interrupts checked at every wake, so a cancel, `statement_timeout`
/// or a termination ends the wait. A builder that errors out, is cancelled or exits releases it
/// with its transaction or its process (Postgres's lock manager), and the next waiter takes it,
/// finds no file and builds it. (Within a parallel query's lock group the lock doesn't exclude:
/// a leader and its worker may both build, as any two backends did before.)
struct Builder<'a>(&'a PgRelation, pg_sys::BlockNumber);

impl<'a> Builder<'a> {
    const MODE: pg_sys::LOCKMODE = pg_sys::ExclusiveLock as pg_sys::LOCKMODE;

    fn lock(rel: &'a PgRelation, e: &SegmentEntry) -> Builder<'a> {
        let block = e.chain.first;
        let mut sleep_ms = 1;
        // SAFETY: a page lock on an open relation, released by the guard (or with the transaction).
        while !unsafe { pg_sys::ConditionalLockPage(rel.as_ptr(), block, Self::MODE) } {
            // SAFETY: this backend's latch; WaitLatch reports the wait event while it sleeps.
            unsafe {
                pg_sys::WaitLatch(pg_sys::MyLatch, (pg_sys::WL_LATCH_SET | pg_sys::WL_TIMEOUT | pg_sys::WL_EXIT_ON_PM_DEATH) as i32, sleep_ms, Event::Wait.info());
                pg_sys::ResetLatch(pg_sys::MyLatch);
            }
            pgrx::check_for_interrupts();
            sleep_ms = (sleep_ms * 2).min(10);
        }
        Builder(rel, block)
    }
}

impl Drop for Builder<'_> {
    fn drop(&mut self) {
        // SAFETY: held since `lock`.
        unsafe { pg_sys::UnlockPage(self.0.as_ptr(), self.1, Self::MODE) }
    }
}

/// What a publisher writes a segment's cache file from.
pub(crate) enum Source<'a> {
    /// The segment's bytes, in memory (a flush's).
    Bytes(&'a [u8]),
    /// A local file of them (a build's), copied (APFS clones it, Linux copies in the kernel).
    File(&'a Path),
}

/// Writes the cache file of `e`, a segment its publisher (a build, a flush) is about to publish,
/// from bytes it holds, so that no query builds it (lead decision 24 (2)). Best effort: a failure
/// is logged, and the first query that needs the file builds it (`ensure`); a cache file is never
/// needed for correctness. The caller holds the structure lock and publishes `e` before releasing
/// it (the sweep's rule, `remove_unlisted`).
pub(crate) fn seed(rel: &PgRelation, e: &SegmentEntry, src: Source<'_>, _held: &StructureGuard) {
    check_stamp_file();
    let path = segment_path(rel, read_meta(rel).incarnation, e);
    let r = (|| {
        at("create the directory", fs::create_dir_all(path.parent().expect("a file in a directory")).map_err(|e| vanished(&path, e)))?;
        let temp = Temp::beside(&path);
        let file = match src {
            Source::Bytes(b) => {
                let mut w = Reported(at("create", create_temp(&temp.0))?);
                at("write", w.write_all(b))?;
                w.0
            }
            Source::File(src) => {
                at("write", waiting(Event::Write, || fs::copy(src, &temp.0)))?;
                at("open", fs::OpenOptions::new().write(true).open(&temp.0))?
            }
        };
        publish_file(file, &temp, &path)
    })();
    if let Err(err) = r {
        pgrx::log!("bitbm25: could not write the cache file {} of a segment being published ({err}); the first query that needs it builds it", path.display());
    }
}

/// Installs a publisher's written file. The WAL this backend has written is flushed first, as a
/// commit flushes it (`XLogFlush(XactLastRecEnd)`): it holds the allocation of the segment's chain
/// id, so a file that outlives a crash before the swap names a chain id the index never hands out
/// again. Such an orphan names no segment the index has or will have, and the sweep removes it.
fn publish_file(file: File, temp: &Temp, path: &Path) -> io::Result<()> {
    // SAFETY: the end of this backend's last WAL record in this transaction (0: none, a no-op).
    unsafe { pg_sys::XLogFlush(pg_sys::XactLastRecEnd) };
    install(file, &temp.0, path)
}

/// A VACUUM merge's cache file, written beside the merge's pages as the merge streams its output
/// (`Teed`), and installed (`install`) under the structure lock just before the swap that publishes
/// the merged segment, if its CRC is the chain's. A write that fails stops it: the error is logged
/// at `install`, and the first query that needs the file builds it.
pub(crate) struct Tee {
    draft: Option<(Temp, Crc<BufWriter<Reported>>)>,
    error: Option<io::Error>,
}

impl Tee {
    /// A tee for the chain `chain_id` of `rel`, about to be written.
    pub(crate) fn new(rel: &PgRelation, chain_id: u64) -> Tee {
        check_stamp_file();
        let dir = index_dir(rel, read_meta(rel).incarnation);
        let base = dir.join(format!("{chain_id}.seg"));
        let r = (|| {
            at("create the directory", fs::create_dir_all(&dir).map_err(|e| vanished(&base, e)))?;
            let temp = Temp::beside(&base);
            let w = BufWriter::with_capacity(1 << 20, Reported(at("create", create_temp(&temp.0))?));
            Ok((temp, Crc(w, crc32fast::Hasher::new())))
        })();
        match r {
            Ok(d) => Tee { draft: Some(d), error: None },
            Err(e) => Tee { draft: None, error: Some(e) },
        }
    }

    fn write(&mut self, b: &[u8]) {
        if let Some((_, w)) = &mut self.draft {
            if let Err(e) = w.write_all(b) {
                self.error = Some(step("write", e));
                self.draft = None; // (its temporary file removed)
            }
        }
    }

    /// The file made `e`'s cache file, `e` the merge's output about to be published.
    pub(crate) fn install(self, rel: &PgRelation, e: &SegmentEntry, _held: &StructureGuard) {
        let path = segment_path(rel, read_meta(rel).incarnation, e);
        let r = match (self.draft, self.error) {
            (Some((temp, Crc(w, crc))), None) => at("write", w.into_inner().map_err(|e| e.into_error())).and_then(|f| {
                if crc.finalize() != e.header_crc {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "the merge's bytes differ from its chain's"));
                }
                publish_file(f.0, &temp, &path)
            }),
            (_, Some(e)) => Err(e),
            (None, None) => unreachable!("a tee holds a draft or its error"),
        };
        if let Err(err) = r {
            pgrx::log!("bitbm25: could not write the cache file {} of a merged segment ({err}); the first query that needs it builds it", path.display());
        }
    }
}

/// A writer that also writes what it accepts into a `Tee`.
pub(crate) struct Teed<'a, W: Write>(pub(crate) W, pub(crate) &'a mut Tee);

impl<W: Write> Write for Teed<'_, W> {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        let n = self.0.write(b)?;
        self.1.write(&b[..n]);
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

/// A temporary name beside `path`, removed on drop unless renamed.
struct Temp(PathBuf);
impl Temp {
    fn beside(path: &Path) -> Temp {
        let mut rand = [0u8; 4];
        // SAFETY: a buffer of the size asked for.
        unsafe { pg_sys::pg_strong_random(rand.as_mut_ptr().cast(), 4) };
        Temp(PathBuf::from(format!("{}.tmp.{}.{:08x}", path.display(), std::process::id(), u32::from_le_bytes(rand))))
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Creates the temporary file `path`.
fn create_temp(path: &Path) -> io::Result<File> {
    File::create(path).map_err(|e| vanished(path, e))
}

/// `e`, from using `path` in its directory, as NotFound (the directory vanishing, which `ensure`
/// retries) when it is EINVAL or AlreadyExists and the directory is gone: APFS fails
/// `open(O_CREAT)` and `rename` with EINVAL, not ENOENT, in a directory being removed, and
/// `create_dir_all` reports AlreadyExists when the directory goes between its `mkdir` and check.
fn vanished(path: &Path, e: io::Error) -> io::Error {
    const EINVAL: i32 = 22; // macOS, Linux and the BSDs alike
    match path.parent() {
        Some(dir) if (e.raw_os_error() == Some(EINVAL) || e.kind() == io::ErrorKind::AlreadyExists) && !dir.exists() => {
            io::Error::new(io::ErrorKind::NotFound, format!("its directory vanished ({e})"))
        }
        _ => e,
    }
}

/// `r`'s error prefixed with the step that failed, its kind kept (`ensure` retries on NotFound).
fn at<T>(name: &str, r: io::Result<T>) -> io::Result<T> {
    r.map_err(|e| step(name, e))
}

fn step(name: &str, e: io::Error) -> io::Error {
    io::Error::new(e.kind(), format!("{name}: {e}"))
}

/// Copies the segment's pages into a temporary file, checks it, and installs it (synced, renamed
/// into place). The caller holds the file's `Builder` lock.
fn build(rel: &PgRelation, e: &SegmentEntry, path: &Path) -> io::Result<()> {
    at("create the directory", fs::create_dir_all(path.parent().expect("a file in a directory")).map_err(|e| vanished(path, e)))?;
    // removed however the build ends (a cancel unwinds through here), unless it was renamed
    let temp = Temp::beside(path);
    let tmp = &temp.0;
    (|| {
        let mut w = Crc(BufWriter::new(Reported(at("create", create_temp(tmp))?)), crc32fast::Hasher::new());
        match copy_chain(rel, &e.chain, Kind::Segment, &mut w) {
            Ok(r) => at("write", r)?,
            Err(stamp) => stamp_mismatch_error(stamp),
        }
        at("write", w.flush())?;
        let crc = w.1.finalize();
        let file = at("write", w.0.into_inner().map_err(|e| e.into_error()))?.0;
        if crc != e.header_crc {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "the pages' bytes differ from what was written"));
        }
        crate::inject::injection_point(c"bitbm25-cache-build-after-copy");
        at("verify", at("map", Segment::open(&tmp))?.verify())?;
        install(file, tmp, path)
    })()
}

/// Renames the finished temporary file `tmp` to `path`, beside it.
fn rename_into(tmp: &Path, path: &Path) -> io::Result<()> {
    fs::rename(tmp, path).map_err(|e| vanished(path, e))
}

/// The CRC32 of a cache file's bytes, if it exists (for `bitbm25.verify`).
pub(crate) fn file_crc(path: &Path) -> Option<io::Result<u32>> {
    let mut f = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return None,
        Err(e) => return Some(Err(e)),
    };
    let (mut h, mut buf) = (crc32fast::Hasher::new(), vec![0u8; 1 << 16]);
    loop {
        match f.read(&mut buf) {
            Ok(0) => return Some(Ok(h.finalize())),
            Ok(n) => h.update(&buf[..n]),
            Err(e) => return Some(Err(e)),
        }
    }
}

/// Whether some relation of tablespace `spc` (InvalidOid: the database's default) has or may have
/// relfilenumber `relnum`: `pg_class` read under a dirty snapshot, which also sees the rows of
/// transactions still in progress (a relation created or given a new relfilenumber, not yet
/// committed, whose files Postgres keeps until that transaction aborts; a drop not yet
/// committed). A relation whose creator aborted, or whose drop committed, is not seen.
fn relfilenumber_in_use(spc: pg_sys::Oid, relnum: u32) -> bool {
    // SAFETY: a scan of pg_class by its (reltablespace, relfilenode) index, closed before return.
    unsafe {
        let class = pg_sys::table_open(pg_sys::RelationRelationId, pg_sys::AccessShareLock as pg_sys::LOCKMODE);
        let mut dirty: pg_sys::SnapshotData = std::mem::zeroed();
        dirty.snapshot_type = pg_sys::SnapshotType::SNAPSHOT_DIRTY;
        let mut keys: [pg_sys::ScanKeyData; 2] = std::mem::zeroed();
        let eq = pg_sys::Oid::from(pg_sys::F_OIDEQ);
        pg_sys::ScanKeyInit(&mut keys[0], pg_sys::Anum_pg_class_reltablespace as i16, pg_sys::BTEqualStrategyNumber as u16, eq, spc.into());
        pg_sys::ScanKeyInit(&mut keys[1], pg_sys::Anum_pg_class_relfilenode as i16, pg_sys::BTEqualStrategyNumber as u16, eq, pg_sys::Oid::from(relnum).into());
        let scan = pg_sys::systable_beginscan(class, pg_sys::Oid::from(pg_sys::ClassTblspcRelfilenodeIndexId), true, &mut dirty, 2, keys.as_mut_ptr());
        let found = !pg_sys::systable_getnext(scan).is_null();
        pg_sys::systable_endscan(scan);
        pg_sys::table_close(class, pg_sys::AccessShareLock as pg_sys::LOCKMODE);
        found
    }
}

/// Removes this database's cache files nobody will use again: final files of this index absent
/// from its manifest (`remove_unlisted`), temporary files of processes no longer running, and directories of old
/// incarnations or of relations no transaction has or may still have (`relfilenumber_in_use`).
/// At most once a minute per backend unless forced. Best effort: whatever it can't remove waits
/// for the next sweep.
pub(crate) fn sweep(rel: &PgRelation, incarnation: u64, keep: &[PathBuf], force: bool) {
    static LAST: AtomicU64 = AtomicU64::new(0);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    if !force && now.saturating_sub(LAST.load(Relaxed)) < 60 {
        return;
    }
    LAST.store(now, Relaxed);
    let mine = index_dir(rel, incarnation);
    let Some(db_dir) = mine.parent() else { return };
    // SAFETY: an open relation's locator and the database's default tablespace.
    let (l, default_spc) = unsafe { ((*rel.as_ptr()).rd_locator, pg_sys::MyDatabaseTableSpace) };
    for entry in fs::read_dir(db_dir).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some((relnum, _inc)) = name.split_once('-') else { continue };
        let Ok(relnum) = relnum.parse::<u32>() else { continue };
        let dir = entry.path();
        if dir == mine {
            let mut unlisted = Vec::new();
            for f in fs::read_dir(&dir).into_iter().flatten().flatten() {
                let p = f.path();
                let fname = f.file_name().to_string_lossy().into_owned();
                match fname.split_once(".tmp.") {
                    Some((_, rest)) => {
                        if rest.split('.').next().and_then(|pid| pid.parse::<i32>().ok()).is_some_and(|pid| !running(pid)) {
                            let _ = fs::remove_file(&p);
                        }
                    }
                    None if !keep.contains(&p) => unlisted.push(p),
                    None => {}
                }
            }
            remove_unlisted(rel, &unlisted);
            continue;
        }
        let spc = if l.spcOid == default_spc { pg_sys::InvalidOid } else { l.spcOid };
        if relnum == l.relNumber.to_u32() || !relfilenumber_in_use(spc, relnum) {
            let _ = fs::remove_dir_all(&dir); // another incarnation of this index, or a dropped one
        }
    }
}

/// Removes those of `files` (final files in the index's directory that the manifest a view read
/// doesn't list) that the current manifest doesn't list either, read under the structure lock. A
/// publisher writes its segment's file before the swap that publishes it and holds the lock from
/// before the file exists until the swap (`seed`, `Tee::install`), so a file the manifest doesn't
/// list while the lock is free belongs to no segment the index has or will have: one retired, or
/// one whose publication failed or crashed before its swap. The directory was listed before this
/// read, so a file built for a segment published since the view's read is listed by it. With the
/// lock busy (a publication under way) they wait for the next sweep.
fn remove_unlisted(rel: &PgRelation, files: &[PathBuf]) {
    if files.is_empty() {
        return;
    }
    let Some(_guard) = structure_lock(rel, false) else { return };
    let meta = read_meta(rel);
    let listed: Vec<PathBuf> = read_manifest(rel, &meta).segments.iter().map(|e| segment_path(rel, meta.incarnation, e)).collect();
    for p in files.iter().filter(|p| !listed.contains(p)) {
        let _ = fs::remove_file(p);
    }
}

fn running(pid: i32) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    unsafe { libc_kill(pid, 0) == 0 }
}

unsafe extern "C" {
    #[link_name = "kill"]
    fn libc_kill(pid: i32, sig: i32) -> i32;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
    use std::sync::Arc;

    /// The cache directory is removed (a wipe; before cleanup-1 item 11, another backend's sweep
    /// of a relation it couldn't see) while this backend creates its temporary file there or
    /// renames it into place. APFS fails either with EINVAL, not ENOENT, and the query raised
    /// 58030 (`could not build bitbm25 cache file`, os error 22: `create`, then `rename`). Both
    /// must read as the directory vanishing (NotFound), which `ensure` retries.
    #[test]
    fn create_in_a_vanishing_directory_reads_as_not_found() {
        let dir = std::env::temp_dir().join(format!("bitbm25-vanishing-{}", std::process::id()));
        let stop = Arc::new(AtomicBool::new(false));
        let sweeper = std::thread::spawn({
            let (dir, stop) = (dir.clone(), stop.clone());
            move || {
                while !stop.load(Relaxed) {
                    let _ = fs::remove_dir_all(&dir);
                }
            }
        });
        let (mut vanished, mut other) = (0, Vec::new());
        for i in 0..20_000 {
            let _ = fs::create_dir_all(&dir);
            let tmp = dir.join(format!("3-{i}.seg.tmp"));
            match create_temp(&tmp).and_then(|_| rename_into(&tmp, &dir.join(format!("3-{i}.seg")))) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => vanished += 1,
                Err(e) => other.push(e),
            }
        }
        stop.store(true, Relaxed);
        sweeper.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
        assert!(other.is_empty(), "{} creates failed otherwise, the first: {:?}", other.len(), other.first());
        assert!(vanished > 0, "the sweep never removed the directory under a create: the race wasn't run");
    }
}
