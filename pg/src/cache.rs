//! Cache files (spec "Cache files"): each segment's bytes copied once from its pages into a file
//! every backend maps, so the only in-memory copy is the OS page cache.
//!
//! `$PGDATA/bitbm25_cache/<tablespace>/<database>/<relfilenumber>-<incarnation>/<chain>-<crc>.seg`
//! (an unlogged index's directory also names the server's start, `-<start>`). A stamp file holds
//! the cluster's system identifier, its timeline and how durable its files are (`fsync`); when any
//! of them changes (a restored backup, PITR, promotion, pg_rewind; `fsync` turned on or off; under
//! `fsync = off`, any start of the server) the whole cache is deleted before use.
//!
//! How a file is made (lead decision 24): written to a temporary name beside its own, synced as
//! Postgres syncs its files (`pg_fsync`), then put in place by a rename (a build links where a
//! publisher renames: `publish`), so `fsync` and `wal_sync_method` govern it as they govern the data
//! files. A file is trusted only once its bytes are synced and put in place: a crash leaves a file
//! whole or absent (absent when its rename, its link or its directory's entry didn't reach the disk;
//! `ensure` rebuilds it). So a directory's sync buys no correctness for a file put in place, and only
//! CREATE INDEX and REINDEX ask for one (`sync_index_dir`): there a lost entry costs a copy of the
//! whole index. The files of unlogged and temporary indexes, which no crash preserves, are never
//! synced.
//!
//! The publisher of a segment (a build, a flush, a VACUUM merge, an inserter's) writes its file
//! before the swap that publishes it (`Draft`, `install`): everything but the rename before the
//! structure lock where its bytes exist before it, the rename under it just before the swap. A
//! transaction's second flush and later write none (`pending::flush_all`). A file that must still be
//! built (after one of those, a wipe or a crash, or when a draft failed) has one builder; the other
//! backends that need it wait for its lock (`Builder`), except a VACUUM, which builds it itself and
//! never takes that lock (`Build::Alone`). A build puts its file in place only where none is
//! (`publish`): where the file system makes hard links, it never replaces a good file a backend may
//! have mapped. The file I/O reports wait events of its own (`Event`).
//!
//! Strays. No publisher flushes WAL, so a crash can lose the allocation of a chain id and leave a file
//! that bears it. The id is then handed out again, and a new segment of the same CRC32 has the stray's
//! name. So a swap publishes only what `install` has made `Publishable`: just before the swap, under
//! the structure lock, it removes whatever is at the segment's path, and syncs the directory if there
//! was something, so that a second crash can't bring it back. No reader knows the path before the
//! swap, and no backend outlives a crash, so when an entry becomes visible its path holds its
//! publisher's file or nothing. Where there was nothing, nothing can come back, because every removal
//! of a file is on the disk before its name can matter again: the sweep removes and syncs under the
//! same lock (`remove_unlisted`), a damaged file's removal is synced (`remove_damaged`), a retired
//! segment's id is spent (`remove`), and what the server removed before it stopped uncleanly Postgres
//! syncs as it starts (`SyncDataDirectory`). What this doesn't cover is in docs/operations.md ("The
//! cache stamp").

use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Write};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};

use bitbm25::Segment;
use pgrx::prelude::*;
use pgrx::PgRelation;

use crate::page::chain::{copy_chain, stamp_mismatch_error, Mismatch, ReadError};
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

/// The syncs this backend asked of `pg_fsync` for cache files and their directories, whatever
/// `fsync` says (under `fsync = off` `pg_fsync` returns at once); and those asked while it held a
/// structure lock (tests: where each publisher syncs).
pub(crate) static SYNC_REQUESTS: AtomicU64 = AtomicU64::new(0);
pub(crate) static SYNC_REQUESTS_LOCKED: AtomicU64 = AtomicU64::new(0);

/// Tests: a publisher's draft gets one byte wrong.
#[cfg(any(test, feature = "pg_test"))]
pub(crate) static MANGLE: AtomicBool = AtomicBool::new(false);

/// The extension's wait events, in pg_stat_activity's `Extension` class (Postgres 17+): writing a
/// cache file, and making it durable (sync, link or rename, a build's sync of the directory); and an
/// inserter's polling for the structure lock (`manifest::structure_lock_polling`). A backend
/// waiting for another's build of a file waits for its lock, as for any lock (`Lock:page`).
#[derive(Clone, Copy)]
enum Event {
    Write,
    Sync,
    StructureLock,
}

/// The events' ids, 0 until registered; the generic `Extension` event stands in for one that
/// isn't.
static EVENT_IDS: [AtomicU32; 3] = [const { AtomicU32::new(0) }; 3];

/// Registers the extension's wait events by name (`WaitEventExtensionNew`), once per backend, where
/// a failure can be caught: in an internal subtransaction (`diag::catching`), so a cluster with no
/// room for another custom wait event (Postgres raises "too many custom wait events") logs it once
/// and reports these waits as the generic `Extension` event, and never fails the statement.
/// Called at the start of every path that writes a cache file or polls for the structure lock,
/// never inside a write, a critical section or while an LWLock is held (it is skipped there, to be
/// tried at the next start).
fn register_events() {
    static TRIED: AtomicBool = AtomicBool::new(false);
    if TRIED.load(Relaxed) {
        return;
    }
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
    // SAFETY: a plain read of this backend's hold-off count.
    REGISTRATION_HOLDOFF.store(unsafe { std::ptr::read(&raw const pg_sys::InterruptHoldoffCount) } as i32, Relaxed);
    if !crate::diag::can_catch() {
        return;
    }
    TRIED.store(true, Relaxed);
    // SAFETY: NUL-terminated names shorter than NAMEDATALEN; Postgres returns each event's id,
    // registering the name once for the cluster.
    match crate::diag::catching(|| unsafe {
        [
            pg_sys::WaitEventExtensionNew(c"Bitbm25CacheFileWrite".as_ptr()),
            pg_sys::WaitEventExtensionNew(c"Bitbm25CacheFileSync".as_ptr()),
            pg_sys::WaitEventExtensionNew(c"Bitbm25StructureLock".as_ptr()),
        ]
    }) {
        Ok(ids) => {
            for (slot, id) in EVENT_IDS.iter().zip(ids) {
                slot.store(id, Relaxed);
            }
        }
        Err(e) => pgrx::log!("bitbm25: the extension's wait events are reported as Extension: {e}"),
    }
}

/// Test builds: this backend's hold-off count at the latest registration attempt that wasn't
/// already done (-1: none yet), which `test_held_interrupts_registration` reads (RC-M1).
#[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
static REGISTRATION_HOLDOFF: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

#[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
pub(crate) fn registration_holdoff() -> i32 {
    REGISTRATION_HOLDOFF.load(Relaxed)
}

/// Test builds: whether the extension's wait events are registered in this backend.
#[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
pub(crate) fn events_registered() -> bool {
    EVENT_IDS.iter().all(|id| id.load(Relaxed) != 0)
}

/// `e`'s wait event info: its id, or the generic `Extension` event while it isn't registered.
fn event_info(e: Event) -> u32 {
    match EVENT_IDS[e as usize].load(Relaxed) {
        0 => pg_sys::PG_WAIT_EXTENSION,
        id => id,
    }
}

/// The wait event an inserter polling for the structure lock reports, `Bitbm25StructureLock`
/// (registered first, with the cache's events).
pub(crate) fn structure_wait_event() -> u32 {
    register_events();
    event_info(Event::StructureLock)
}

/// `f`, reported as `e` while it runs. Postgres's wait events don't nest, so `f` is a leaf: a
/// system call, not anything that reads pages (which report their own).
fn waiting<T>(e: Event, f: impl FnOnce() -> T) -> T {
    let info = event_info(e);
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

/// `fd` synced by Postgres's `pg_fsync`: `fsync(2)`, `F_FULLFSYNC` only under `wal_sync_method =
/// fsync_writethrough` (where the platform has it), nothing under `fsync = off`. The one place the
/// extension syncs anything (`tests::one_sync_primitive`).
fn sync_fd(fd: i32) -> io::Result<()> {
    SYNC_REQUESTS.fetch_add(1, Relaxed);
    if crate::page::manifest::HELD.load(Relaxed) > 0 {
        SYNC_REQUESTS_LOCKED.fetch_add(1, Relaxed);
    }
    waiting(Event::Sync, || {
        // SAFETY: an open descriptor (a file opened for writing, a directory for reading, as
        // `pg_fsync` asserts); errno read before anything else can set it.
        match unsafe { pg_sys::pg_fsync(fd) } {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        }
    })
}

/// `dir` synced after something in it was removed or replaced, so that a crash of the operating system
/// can't undo that. A directory gone meanwhile holds nothing; another failure is logged.
fn sync_removal(dir: &Path) {
    match sync_dir(dir) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => {
            pgrx::log!("bitbm25: could not sync {} after removing cache files ({e}); a crash of the operating system soon could bring them back", dir.display())
        }
        _ => {}
    }
}

/// `rel`'s cache directory synced, once CREATE INDEX or REINDEX has published its segments and
/// released the structure lock: one sync in a long build, so that a crash of the operating system
/// doesn't cost the first query a copy of the whole index. Best effort, and nothing for an unlogged
/// or temporary index.
pub(crate) fn sync_index_dir(rel: &PgRelation) {
    if !permanent(rel) {
        return;
    }
    let dir = index_dir(rel, read_meta(rel).incarnation);
    if let Err(e) = sync_dir(&dir) {
        pgrx::log!("bitbm25: could not sync the cache directory {} ({e}); its files stay (their bytes were synced before they were renamed into place)", dir.display());
    }
}

#[cfg(any(test, feature = "pg_test"))]
thread_local! {
    /// Tests: run with each directory about to be synced.
    pub(crate) static BEFORE_DIR_SYNC: std::cell::Cell<Option<fn(&Path)>> = const { std::cell::Cell::new(None) };
}

/// The directory `dir` synced, as `fsync_fname_ext` syncs one (`durable_rename`): opened for
/// reading, a platform that syncs no directory (EBADF or EINVAL) ignored.
fn sync_dir(dir: &Path) -> io::Result<()> {
    // (the same numbers on macOS, Linux and the BSDs)
    const EBADF: i32 = 9;
    const EINVAL: i32 = 22;
    #[cfg(any(test, feature = "pg_test"))]
    if let Some(f) = BEFORE_DIR_SYNC.get() {
        f(dir);
    }
    let d = File::open(dir)?;
    match sync_fd(d.as_raw_fd()) {
        Err(e) if matches!(e.raw_os_error(), Some(EBADF | EINVAL)) => Ok(()),
        r => r,
    }
}

/// Whether `rel` survives a crash: a permanent relation, whose cache files are synced. An unlogged
/// index is reset to its init fork by a crash and a temporary one is gone, so their files are never
/// synced.
fn permanent(rel: &PgRelation) -> bool {
    // SAFETY: an open relation's catalog row.
    unsafe { (*(*rel.as_ptr()).rd_rel).relpersistence == pg_sys::RELPERSISTENCE_PERMANENT as std::ffi::c_char }
}

/// `MAPPED` and `BUILT` as they stand.
pub(crate) fn files() -> (u64, u64) {
    (MAPPED.load(Relaxed), BUILT.load(Relaxed))
}

/// The cache's stamp: the cluster's identity, its timeline, and how durable the files are. With
/// `fsync` on a file is as durable as Postgres's own (decision 24); with it off nothing was synced,
/// and since only a new start of the server follows an OS crash, the stamp names that start
/// (`PgStartTime`, set by the postmaster alone: a crash-restart of the backends, which loses no
/// file the OS holds, keeps it).
pub(crate) fn current_stamp() -> String {
    // SAFETY: plain reads of the cluster's identity, its current timeline and the settings.
    let (system, timeline, fsync, start) = unsafe {
        let tli = if pg_sys::RecoveryInProgress() {
            let mut tli = 0;
            pg_sys::GetXLogReplayRecPtr(&mut tli);
            tli
        } else {
            pg_sys::GetWALInsertionTimeLine()
        };
        (pg_sys::GetSystemIdentifier(), tli, pg_sys::enableFsync, pg_sys::PgStartTime)
    };
    if fsync {
        format!("system {system} timeline {timeline} fsync on\n")
    } else {
        format!("system {system} timeline {timeline} fsync off start {start}\n")
    }
}

/// Who asks `stamp_matches`: the inserter's planning, before its first probe, or its merge's draft.
#[derive(Clone, Copy)]
pub(crate) enum StampAt {
    Plan,
    Draft,
}

/// R19's stamp rule, read-only: the cache's STAMP names this cluster history and durability. It
/// never writes and never wipes (the next `check_stamp_file` does): the inserter's merge asks it,
/// and a mismatch leaves the cache alone. Test builds: `bitbm25.test_stamp_mismatch` fails it at
/// the check it names ('plan', 'draft'), the file untouched.
pub(crate) fn stamp_matches(at: StampAt) -> bool {
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
    if crate::mutations::stamp_mismatch(match at {
        StampAt::Plan => "plan",
        StampAt::Draft => "draft",
    }) {
        return false;
    }
    let _ = at;
    fs::read_to_string(Path::new(ROOT).join("STAMP")).ok().as_deref() == Some(&current_stamp())
}

/// Wipes the cache if it was made by another cluster history or under other durability, and
/// stamps it as this one's.
pub(crate) fn check_stamp_file() {
    restamp(Path::new(ROOT), &current_stamp());
}

/// Wipes the cache at `root` unless its stamp says `want`, and stamps it so. The removal is made
/// durable before the new stamp vouches for what is there, so a crash can't leave the old files under
/// it.
pub(crate) fn restamp(root: &Path, want: &str) {
    let stamp = root.join("STAMP");
    if fs::read_to_string(&stamp).ok().as_deref() == Some(want) {
        return;
    }
    if root.exists() {
        let _ = fs::remove_dir_all(root); // other backends' open maps stay valid; their builds retry
        sync_removal(root.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new(".")));
    }
    let _ = fs::create_dir_all(root);
    let tmp = root.join(format!("STAMP.tmp.{}", std::process::id()));
    if fs::write(&tmp, want).and_then(|_| fs::rename(&tmp, &stamp)).is_err() {
        let _ = fs::remove_file(&tmp); // a concurrent wipe; the next open stamps it
    }
}

/// The index's cache directory for this incarnation. An unlogged index's names the server's start
/// too: its files are never synced, and a clean shutdown keeps the index (and its incarnation)
/// while an OS crash after it may leave them torn, so each start of the server begins a new one.
pub(crate) fn index_dir(rel: &PgRelation, incarnation: u64) -> PathBuf {
    // SAFETY: an open relation's locator and catalog row; the postmaster's start time.
    let (l, unlogged, start) = unsafe { ((*rel.as_ptr()).rd_locator, (*(*rel.as_ptr()).rd_rel).relpersistence == pg_sys::RELPERSISTENCE_UNLOGGED as std::ffi::c_char, pg_sys::PgStartTime) };
    let name = if unlogged { format!("{}-{incarnation:016x}-{start}", l.relNumber.to_u32()) } else { format!("{}-{incarnation:016x}", l.relNumber.to_u32()) };
    Path::new(ROOT).join(l.spcOid.to_u32().to_string()).join(l.dbOid.to_u32().to_string()).join(name)
}

pub(crate) fn segment_path(rel: &PgRelation, incarnation: u64, e: &SegmentEntry) -> PathBuf {
    file_path(rel, incarnation, e.chain.chain_id, e.header_crc)
}

fn file_path(rel: &PgRelation, incarnation: u64, chain_id: u64, header_crc: u32) -> PathBuf {
    index_dir(rel, incarnation).join(format!("{chain_id}-{header_crc:08x}.seg"))
}

/// Deletes the cache file of a segment whose pages were recycled, if there is one (best effort:
/// the sweep removes what this leaves). Not synced: its chain id was handed out to that very segment,
/// so while the server runs no other can get its name, and Postgres syncs the removal if it stops
/// uncleanly (the module's "Strays").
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

/// A mapping proved to hold the manifest entry's bytes (R31), those its check's `Scope` read: the
/// length and CRC32 found equal the entry's chain length and header CRC (`Segment::checksum`,
/// `Segment::exclude_checksum`). It owns the segment (an `Arc` of
/// one mapping); `token` is its `SEGMENTS` slot's per-backend counter, never an address, so a
/// slot mapped again carries a new token. (The entry it was proved against is the caller's.)
#[derive(Clone)]
pub(crate) struct Verified {
    pub(crate) seg: Segment,
    /// The entry it was proved against (Task 10's attempt checks its inputs against them).
    #[allow(dead_code)]
    pub(crate) chain_id: u64,
    #[allow(dead_code)]
    pub(crate) header_crc: u32,
    pub(crate) token: u64,
}

// Task 10's attempt reads a verified input through these; until then only the tests do.
#[cfg_attr(not(any(test, feature = "pg_test")), allow(dead_code))]
impl Verified {
    pub(crate) fn of(seg: Segment, e: &SegmentEntry, token: u64) -> Verified {
        Verified { seg, chain_id: e.chain.chain_id, header_crc: e.header_crc, token }
    }

    pub(crate) fn segment(&self) -> &Segment {
        &self.seg
    }

    pub(crate) fn token(&self) -> u64 {
        self.token
    }
}

/// What `open_verified` found.
pub(crate) enum Opened {
    Verified(Verified),
    /// The file's bytes are not the segment's; it was removed (an inserter doesn't build).
    Damaged,
    /// No cache file (the inserter's probe, which never builds; Task 10's attempt returns it).
    #[allow(dead_code)]
    Missing,
    /// The stop said stop: nothing is taken for verified (F7).
    Stopped,
}

/// What a check of a mapping against its entry reads (R31).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Scope {
    /// Every byte (`Segment::checksum`): what a merge, or anything else that may read any of it,
    /// needs.
    File,
    /// What a bulk delete's exclusion reads, the header and the ids section
    /// (`Segment::exclude_checksum`): proved so, a mapping is never taken for one whose every byte
    /// is (its slot stays unverified).
    Exclude,
}

/// Whether `seg`'s bytes are entry `e`'s, those `scope` reads: Some(true) or Some(false), None if
/// `stop` said stop (never a verified mapping: F7). Any other failure to read the mapping is a
/// mismatch.
pub(crate) fn checksum_matches(seg: &Segment, e: &SegmentEntry, scope: Scope, stop: &dyn Fn() -> bool) -> Option<bool> {
    #[cfg(feature = "diag_skip_input_crc")]
    {
        // the diagnostic build (never packaged): R31's input check compiled out, t/054's negative
        // control; it reads nothing, so it counts nothing
        let _ = (seg, e, scope, stop);
        std::hint::black_box("bitbm25-mutation:diag_skip_input_crc");
        return Some(true);
    }
    #[cfg(not(feature = "diag_skip_input_crc"))]
    match counted_checksum(seg, scope, stop) {
        Ok(got) => Some(got == (e.chain.bytes, e.header_crc)),
        Err(err) if err.kind() == io::ErrorKind::Interrupted => None,
        Err(_) => Some(false),
    }
}

/// Bytes this backend's checksums of mappings read (R31's cost).
pub(crate) static CHECKSUMMED: AtomicU64 = AtomicU64::new(0);

/// `seg.checksum(stop)` or `seg.exclude_checksum(stop)`, as `scope` says, adding to `CHECKSUMMED`
/// the bytes it read (Codex N8), however it ends: what it reads when it finishes (the mapping's
/// length, or `exclude_checksum_bytes`); else a chunk of at most 1 MiB for each call of the stop
/// that said go on (each is called before each chunk it reads), an error the stop raises
/// unwinding included.
fn counted_checksum(seg: &Segment, scope: Scope, stop: &dyn Fn() -> bool) -> io::Result<(u64, u32)> {
    struct Read(std::cell::Cell<u64>);
    impl Drop for Read {
        fn drop(&mut self) {
            CHECKSUMMED.fetch_add(self.0.get(), Relaxed);
        }
    }
    let read = Read(std::cell::Cell::new(0));
    let counting = || {
        let stopped = stop();
        if !stopped {
            read.0.set(read.0.get() + (1 << 20));
        }
        stopped
    };
    let r = match scope {
        Scope::File => seg.checksum(&counting),
        Scope::Exclude => seg.exclude_checksum(&counting),
    };
    if let Ok((len, _)) = r {
        read.0.set(match scope {
            Scope::File => len,
            Scope::Exclude => seg.exclude_checksum_bytes(),
        });
    }
    r
}

/// Map probes this backend made (`map_raw` calls, misses included; R19).
pub(crate) static PROBES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A cache file's bytes, mapped.
pub(crate) type Bytes = std::sync::Arc<dyn AsRef<[u8]> + Send + Sync>;

/// A file's (device, inode), from the open file it was mapped from (I18's unlinked mappings).
pub(crate) type FileId = (u64, u64);

pub(crate) fn file_id(f: &File) -> Option<FileId> {
    use std::os::unix::fs::MetadataExt;
    f.metadata().ok().map(|m| (m.dev(), m.ino()))
}

/// `Segment::open(path)` (the file opened, mapped, its header read), and in measure builds the
/// mapped file's id from the open file (Codex N7: a later stat of the path may see a file put
/// there since); None in other builds.
fn open_file(path: &Path) -> io::Result<(Segment, Option<FileId>)> {
    let f = File::open(path)?;
    #[cfg(feature = "measure")]
    let id = file_id(&f);
    #[cfg(not(feature = "measure"))]
    let id = None;
    Ok((Segment::from_bytes(Segment::map_file(&f)?)?, id))
}

/// The (device, inode) at `path` now.
#[cfg(feature = "measure")]
pub(crate) fn path_id(path: &Path) -> Option<FileId> {
    use std::os::unix::fs::MetadataExt;
    fs::metadata(path).ok().map(|m| (m.dev(), m.ino()))
}

/// Entry `e`'s cache file's bytes mapped, nothing built from them (A3: the caller admits the
/// header `Segment::metadata_bytes` reads before `Segment::from_bytes` builds it), with the
/// file's id: never builds, never waits, never wipes. Every call is one probe; a missing file or
/// one that doesn't map is None.
pub(crate) fn map_raw(rel: &PgRelation, incarnation: u64, e: &SegmentEntry) -> Option<(Bytes, Option<FileId>)> {
    PROBES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let f = File::open(segment_path(rel, incarnation, e)).ok()?;
    let id = file_id(&f);
    Segment::map_file(&f).ok().map(|b| (b, id))
}

/// C18: drops this index's SEGMENTS and EXCLUSIONS slots whose chains `live` (the manifest now)
/// no longer holds, and the backend's misses no entry of `live` fixes (`Rejections::keep`), in
/// passes `halt` can end at any entry (finding 2, Codex M1): once it has, no pass begins. Planner
/// slots past the 8 indexes planned most recently go first (`view::drop_planner_slots`).
pub(crate) fn prune_slots(rel: &PgRelation, live: &[SegmentEntry], halt: &mut impl crate::view::Halt) {
    let incarnation = read_meta(rel).incarnation;
    if crate::view::prune_slots_with(rel, incarnation, live, halt) {
        return;
    }
    crate::merge::REJECTIONS.with(|r| r.borrow_mut().keep(rel.oid(), incarnation, live, halt));
}

/// Removes entry `e`'s cache file, found damaged, and logs `cache-file-mismatch` naming it. The removal
/// is synced: the damage can be past what opening a file checks, so a crash that undid it would give
/// queries the damaged bytes again.
pub(crate) fn remove_damaged(rel: &PgRelation, incarnation: u64, e: &SegmentEntry) {
    let path = segment_path(rel, incarnation, e);
    pgrx::log!("bitbm25: removing the cache file {} whose bytes differ from its segment's (cache-file-mismatch)", path.display());
    if fs::remove_file(&path).is_ok() && permanent(rel) {
        sync_removal(path.parent().expect("a file in a directory"));
    }
}

/// How a backend that needs a missing cache file gets it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Build {
    /// It waits for the file's `Builder` lock and builds the file if it then finds none, so one
    /// backend builds it and the others map what it built: every backend but a VACUUM.
    WaitForBuilder,
    /// It builds the file itself, never taking or waiting for that lock: a VACUUM's
    /// (`ambulkdelete`, `amvacuumcleanup` and its merges; review round 2, I1). A query that waits
    /// for a lock an autovacuum worker holds cancels the worker after `deadlock_timeout`
    /// (`ProcSleep`), which loses its heap pass, and a VACUUM that waits for a query's build holds
    /// back what it holds meanwhile (`ambulkdelete` the structure lock, so the flushes); GIN's
    /// pending-list cleanup keeps user processes from waiting on autovacuum the same way. Its cost
    /// is a duplicate build when a query builds the same file at the same moment (after a wipe,
    /// where the queries and an autovacuum worker walk the same segments in the same order): every
    /// builder of a file writes the same bytes, and the later finds the earlier's file in place and
    /// uses it (`publish`): where the file system makes hard links, no good file others may have
    /// mapped is replaced (review round 3, I1; `publish` says where one can be).
    Alone,
}

/// The segment, mapped from its cache file, built from its pages first if there is none.
/// (The stamp is checked here, where a file is read or made, not at every view: a backend
/// whose segments are all mapped touches no file.) A missing or damaged file is judged again
/// under its `Builder` lock, so one backend builds it and the others map what it built (a VACUUM
/// builds it itself: `Build::Alone`). Only a file or directory gone (NotFound, `vanished`) is
/// retried, up to 8 rounds; the file system's other errors raise at once (`io-error`, DETAIL the step
/// and the OS error: a failed sync of a file among them, so it is never used), and a file whose bytes
/// are damaged is rebuilt from the pages and replaced (`publish`), as Postgres rebuilds its relcache
/// init file. Err: a page that isn't what the chain says, which leaves no file.
pub(crate) fn ensure(rel: &PgRelation, incarnation: u64, blocks: u32, e: &SegmentEntry, how: Build) -> Result<Segment, Mismatch> {
    ensure_built(rel, incarnation, blocks, e, how).map(|(seg, ..)| seg)
}

/// `ensure`, whether the mapping is one its own build verified (F6: the build's CRC over the
/// bytes it wrote, or its checksum of a competitor's file it kept; `build`), which a VACUUM then
/// needn't checksum again, and the mapped file's id (measure builds: `open_file`).
pub(crate) fn ensure_built(rel: &PgRelation, incarnation: u64, blocks: u32, e: &SegmentEntry, how: Build) -> Result<(Segment, bool, Option<FileId>), Mismatch> {
    crate::view::require_current_format([e]); // another format is old, not corrupt
    register_events();
    check_stamp_file();
    let path = segment_path(rel, incarnation, e);
    let fail = |what: &str, err: io::Error| -> ! { crate::diag::raise_io(&format!("{what} bitbm25 cache file {}", path.display()), err) };
    // a header of another length or row count is another segment's (a copy of a data directory can
    // hold one: docs/operations.md), and as damaged
    let open = || {
        let (s, id) = open_file(&path).map_err(|err| vanished(&path, err))?;
        match (s.held_len(), s.rows()) == (Some(e.chain.bytes), e.rows) {
            true => Ok((s, id)),
            false => Err(io::Error::new(io::ErrorKind::InvalidData, "its length or its rows aren't the segment's")),
        }
    };
    let mapped = |(s, id): (Segment, Option<FileId>)| {
        MAPPED.fetch_add(1, Relaxed);
        Ok((s, false, id))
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
        // one builder per file: the others wait here, then map what it built (a VACUUM doesn't)
        let _builder = (how == Build::WaitForBuilder).then(|| Builder::lock(rel, e));
        match open() {
            Ok(s) => return mapped(s),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) if err.raw_os_error().is_some() => fail("open", step("open", err)),
            Err(err) => {
                // (left in place: the build replaces it if it still finds it damaged, and uses a
                // file another builder put there since)
                pgrx::log!("bitbm25: rebuilding damaged cache file {}: {err}", path.display());
            }
        }
        match build(rel, blocks, e, &path) {
            Ok((v, id)) => {
                BUILT.fetch_add(1, Relaxed);
                MAPPED.fetch_add(1, Relaxed);
                return Ok((v.seg, true, id)); // the mapping of the file at the path, verified
            }
            Err(Unbuilt::Page(err)) => return Err(err),
            Err(Unbuilt::File(err)) if err.kind() == io::ErrorKind::NotFound => last = Some(err),
            Err(Unbuilt::File(err)) => fail("build", err),
        }
    }
    let last = last.map_or_else(String::new, |e| format!(", the last: {e}"));
    fail("build", io::Error::other(format!("8 attempts failed{last}")))
}

/// The lock that makes one backend the builder of a cache file (lead decision 24 (3)): a
/// heavyweight lock on the index page that begins the segment's chain, the kind of lock the
/// structure lock is on page 0 (and GIN's on its pending list). Others that need the file wait for
/// it as for any Postgres lock (`LockPage`): pg_locks shows the wait and pg_blocking_pids the
/// builder, it reports `Lock:page`, `lock_timeout`, `statement_timeout`, a cancel or a termination
/// ends it, and the deadlock detector sees it. A VACUUM never takes it (`Build::Alone`), so no
/// query waits on an autovacuum worker. A builder that errors out, is cancelled or exits releases
/// it with its transaction or its process, and the next waiter takes it, finds no file and builds
/// it. (Within a parallel query's lock group the lock doesn't exclude: a leader and its worker may
/// both build, as any two backends did before.)
struct Builder<'a>(&'a PgRelation, pg_sys::BlockNumber);

impl<'a> Builder<'a> {
    const MODE: pg_sys::LOCKMODE = pg_sys::ExclusiveLock as pg_sys::LOCKMODE;

    fn lock(rel: &'a PgRelation, e: &SegmentEntry) -> Builder<'a> {
        let block = e.chain.first;
        // SAFETY: a page lock on an open relation, released by the guard (or with the transaction).
        unsafe { pg_sys::LockPage(rel.as_ptr(), block, Self::MODE) };
        Builder(rel, block)
    }
}

impl Drop for Builder<'_> {
    fn drop(&mut self) {
        // SAFETY: held since `lock`.
        unsafe { pg_sys::UnlockPage(self.0.as_ptr(), self.1, Self::MODE) }
    }
}

/// The cache file of a segment a publisher (a build, a flush, a VACUUM merge) is about to publish,
/// written to a temporary name from bytes the publisher holds, so that no query builds it (lead
/// decision 24 (2)): its bytes' CRC computed as they are written (or read back, for a file copied),
/// then synced (a permanent index's), all before the structure lock where the bytes exist before
/// it. `install` checks the CRC against the segment's and renames it into place. Best effort: a
/// draft that fails holds its error, logged at `install`, and the first query that needs the file
/// builds it (`ensure`); a cache file is never needed for correctness.
pub(crate) struct Draft(DraftState);

/// The writer a draft streams through (R14 class A7: one of the attempt's fixed allocations,
/// itemized by this constant in `merge::fixed_items`).
pub(crate) const DRAFT_BUFFER: usize = 1 << 20;

enum DraftState {
    Writing(Temp, Crc<BufWriter<Reported>>),
    Ready(Temp, u32),
    Failed(io::Error),
}

impl Draft {
    /// A draft for `rel` written as the publisher streams its bytes (`write`, `Teed`), made ready by
    /// `finish` (a merge's).
    pub(crate) fn stream(rel: &PgRelation) -> Draft {
        Draft::writing(Temp::create(rel))
    }

    /// `stream` for the inserter's merge, which never repairs the cache's stamp (I3): a stamp that
    /// isn't this cluster's (`stamp_matches`) leaves the draft failed and the cache untouched;
    /// `install` then places no file, and the first query that needs it wipes, stamps and builds.
    pub(crate) fn stream_unrepaired(rel: &PgRelation) -> Draft {
        if !stamp_matches(StampAt::Draft) {
            return Draft(DraftState::Failed(io::Error::other("the cache's stamp is not this cluster's")));
        }
        Draft::writing(Temp::create_in(rel))
    }

    fn writing(created: io::Result<(Temp, File)>) -> Draft {
        Draft(match created {
            Ok((temp, f)) => DraftState::Writing(temp, Crc(BufWriter::with_capacity(DRAFT_BUFFER, Reported(f)), crc32fast::Hasher::new())),
            Err(e) => DraftState::Failed(e),
        })
    }

    /// A draft of `bytes` (a flush's segment), written and synced.
    pub(crate) fn bytes(rel: &PgRelation, bytes: &[u8]) -> Draft {
        let mut d = Draft::stream(rel);
        d.write(bytes);
        d.finish(rel)
    }

    /// A draft copied from the local file `src` (a build's segment) through the same CRC as a
    /// streamed one, then synced.
    pub(crate) fn copy(rel: &PgRelation, src: &Path) -> Draft {
        let mut d = Draft::stream(rel);
        let r = read_whole(src, |b| {
            d.write(b);
            Ok(())
        });
        if let Err(e) = r {
            d.0 = DraftState::Failed(step("read", e));
        }
        d.finish(rel)
    }

    fn write(&mut self, b: &[u8]) {
        #[cfg(any(test, feature = "pg_test"))]
        let mangled: Vec<u8>;
        #[cfg(any(test, feature = "pg_test"))]
        let b = if MANGLE.load(Relaxed) && !b.is_empty() {
            mangled = b.iter().enumerate().map(|(i, &x)| if i == 0 { !x } else { x }).collect();
            &mangled[..]
        } else {
            b
        };
        if let DraftState::Writing(_, w) = &mut self.0 {
            if let Err(e) = w.write_all(b) {
                self.0 = DraftState::Failed(step("write", e)); // (its temporary file removed)
            }
        }
    }

    /// The streamed bytes written out and synced (a permanent index's): ready to install.
    pub(crate) fn finish(self, rel: &PgRelation) -> Draft {
        let DraftState::Writing(temp, Crc(w, crc)) = self.0 else { return self };
        let r = (|| -> io::Result<u32> {
            let f = at("write", w.into_inner().map_err(|e| e.into_error()))?.0;
            if permanent(rel) {
                at("sync", sync_file(&f))?;
            }
            Ok(crc.finalize())
        })();
        Draft(match r {
            Ok(crc) => DraftState::Ready(temp, crc),
            Err(e) => DraftState::Failed(e),
        })
    }
}

/// Calls `each` with the bytes of the file at `path`, 1 MB at a time. A cancel is heard before each.
pub(crate) fn read_whole(path: &Path, mut each: impl FnMut(&[u8]) -> io::Result<()>) -> io::Result<()> {
    let mut f = File::open(path)?;
    let mut buf = vec![0u8; 1 << 20];
    loop {
        pgrx::check_for_interrupts();
        match f.read(&mut buf)? {
            0 => return Ok(()),
            n => each(&buf[..n])?,
        }
    }
}

/// A writer that also writes what it accepts into a `Draft`.
pub(crate) struct Teed<'a, W: Write>(pub(crate) W, pub(crate) &'a mut Draft);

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

/// A segment a swap may publish (`manifest::Delta`): at its cache path is its publisher's file, or
/// nothing. Only `install` makes one.
#[derive(Clone, Debug)]
pub(crate) struct Publishable(SegmentEntry);

impl Publishable {
    pub(crate) fn into_entry(self) -> SegmentEntry {
        self.0
    }

    /// Tests: `e` as it is, whatever is at its path.
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
    pub(crate) fn unchecked(e: SegmentEntry) -> Publishable {
        Publishable(e)
    }
}

#[cfg(any(test, feature = "pg_test"))]
impl std::ops::Deref for Publishable {
    type Target = SegmentEntry;
    fn deref(&self) -> &SegmentEntry {
        &self.0
    }
}

/// Makes the segments of one publication ready for the swap that publishes them, under the structure
/// lock of their index, `held` from here through the swap: each one's cache path is cleared (`clear`),
/// then its draft, if it has one, renamed into place if its CRC is the segment's. A draft that failed,
/// or whose bytes differ from its segment's, is logged and leaves no file, and the first query that
/// needs it builds it. The `Installed` returned removes the files again unless `published` is called
/// after the swap: if the publication fails before it, nothing it installed is left for the sweep.
pub(crate) fn install<'g>(held: &'g StructureGuard, segments: impl IntoIterator<Item = (SegmentEntry, Option<Draft>)>) -> (Vec<Publishable>, Installed<'g>) {
    let rel = held.rel();
    let incarnation = read_meta(rel).incarnation;
    let mut installed = Installed { paths: Vec::new(), armed: true, _held: std::marker::PhantomData };
    let mut ready = Vec::new();
    for (e, draft) in segments {
        let path = segment_path(rel, incarnation, &e);
        clear(rel, &path);
        if let Some(d) = draft {
            let r = match d.finish(rel).0 {
                DraftState::Ready(temp, crc) if crc == e.header_crc => at("rename", waiting(Event::Sync, || rename_into(&temp.0, &path))).map(|()| drop(temp.disarm())),
                DraftState::Ready(..) => Err(io::Error::new(io::ErrorKind::InvalidData, "its bytes differ from its chain's")),
                DraftState::Failed(e) => Err(e),
                DraftState::Writing(..) => unreachable!("finished above"),
            };
            match r {
                Ok(()) => installed.paths.push(path),
                Err(err) => pgrx::log!("bitbm25: could not write the cache file {} of a segment being published ({err}); the first query that needs it builds it", path.display()),
            }
        }
        ready.push(Publishable(e));
    }
    (ready, installed)
}

#[cfg(any(test, feature = "pg_test"))]
thread_local! {
    /// Tests: run once by the next `clear`, with its path.
    pub(crate) static BEFORE_CLEAR: std::cell::Cell<Option<fn(&Path)>> = const { std::cell::Cell::new(None) };
}

#[cfg(any(test, feature = "pg_test"))]
thread_local! {
    /// Tests: the next `clear`'s unlink fails with this OS error, doing nothing.
    pub(crate) static FAIL_UNLINK: std::cell::Cell<Option<i32>> = const { std::cell::Cell::new(None) };
}

/// Removes whatever is at `path`, the cache path of a segment of `rel` about to be published: a
/// stray, left by a crash that lost its chain id's allocation (the module's "Strays"). Normally there
/// is nothing, or no directory yet. Where there was something the directory is synced, so another
/// crash can't bring it back. An error is raised, and the segment not published, only where something
/// is there and can't be removed for good, or nobody can tell: an unlink can fail before it looks the
/// name up (Linux's EROFS), so then the name itself is asked for.
fn clear(rel: &PgRelation, path: &Path) {
    #[cfg(any(test, feature = "pg_test"))]
    if let Some(f) = BEFORE_CLEAR.take() {
        f(path);
    }
    let fail = |did: &str, e: io::Error| -> ! { crate::diag::raise_io(&format!("clear the cache path of a segment being published in index {}", rel.name()), step(did, e)) };
    let gone = |e: &io::Error| e.kind() == io::ErrorKind::NotFound;
    #[cfg(any(test, feature = "pg_test"))]
    let unlinked = FAIL_UNLINK.take().map_or_else(|| fs::remove_file(path), |n| Err(io::Error::from_raw_os_error(n)));
    #[cfg(not(any(test, feature = "pg_test")))]
    let unlinked = fs::remove_file(path);
    if let Err(e) = unlinked.map_err(|e| vanished(path, e)) {
        if gone(&e) || fs::symlink_metadata(path).is_err_and(|m| gone(&vanished(path, m))) {
            return;
        }
        fail(&format!("remove {}", path.display()), e);
    }
    pgrx::log!("bitbm25: removed the cache file {}, which a crash had left under a chain id now handed out again", path.display());
    if permanent(rel) {
        let dir = path.parent().expect("a file in a directory");
        match sync_dir(dir).map_err(|e| vanished(path, e)) {
            Err(e) if !gone(&e) => fail(&format!("sync {}", dir.display()), e),
            _ => {} // (a directory gone meanwhile took the stray with it)
        }
    }
}

/// The cache files `install` put in place for segments not yet published, removed on drop (an
/// error unwinding before the swap, while the structure lock is still held: the guard is declared
/// after the lock's, so it drops first) unless `published` was called.
#[must_use = "call published() after the swap"]
pub(crate) struct Installed<'a> {
    paths: Vec<PathBuf>,
    armed: bool,
    _held: std::marker::PhantomData<&'a StructureGuard<'a>>,
}

impl Installed<'_> {
    /// The segments were published: their files stay. Clears a flag and allocates nothing, for a
    /// swap's `on_commit` (I2).
    pub(crate) fn published(mut self) {
        self.armed = false;
    }
}

impl Drop for Installed<'_> {
    fn drop(&mut self) {
        if self.armed {
            for p in &self.paths {
                let _ = fs::remove_file(p); // (plain file system calls: safe while unwinding)
            }
        }
    }
}

fn sync_file(f: &File) -> io::Result<()> {
    sync_fd(f.as_raw_fd())
}

/// A temporary name in a cache directory, removed on drop (`disarm` skips that once it was renamed;
/// a drop after a rename finds nothing to remove, since no one else can take the name).
struct Temp(PathBuf);

impl Temp {
    /// A new temporary file in `rel`'s cache directory (created if missing), for a publisher's draft.
    fn create(rel: &PgRelation) -> io::Result<(Temp, File)> {
        register_events();
        check_stamp_file();
        Temp::create_in(rel)
    }

    /// `create` without the stamp's repair: the caller checked `stamp_matches`.
    fn create_in(rel: &PgRelation) -> io::Result<(Temp, File)> {
        register_events();
        let dir = index_dir(rel, read_meta(rel).incarnation);
        let base = dir.join("draft.seg");
        at("create the directory", fs::create_dir_all(&dir).map_err(|e| vanished(&base, e)))?;
        Temp::beside(&base)
    }

    /// A new temporary file beside `path`: `<path>.tmp.<pid>.<backend start>.<random>`, created
    /// only where no file is (another name is drawn if one is). The sweep removes one whose process
    /// is gone or started before the server did.
    fn beside(path: &Path) -> io::Result<(Temp, File)> {
        // SAFETY: a plain read of this backend's start.
        let start = unsafe { pg_sys::MyStartTimestamp };
        for _ in 0..8 {
            let mut rand = [0u8; 4];
            // SAFETY: a buffer of the size asked for.
            if !unsafe { pg_sys::pg_strong_random(rand.as_mut_ptr().cast(), 4) } {
                return Err(io::Error::other("could not generate random bytes for a temporary file's name"));
            }
            let temp = Temp(PathBuf::from(format!("{}.tmp.{}.{start}.{:08x}", path.display(), std::process::id(), u32::from_le_bytes(rand))));
            match create_temp(&temp.0) {
                Ok(f) => return Ok((temp, f)),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => drop(temp.disarm()), // (someone else's)
                Err(e) => return Err(step("create", e)),
            }
        }
        Err(io::Error::new(io::ErrorKind::AlreadyExists, "8 temporary names drawn were all taken"))
    }
}

impl Temp {
    /// The name, no longer removed on drop (renamed into place, or someone else's): its path
    /// freed with it, not leaked as `std::mem::forget` would (I38).
    fn disarm(self) -> PathBuf {
        let me = std::mem::ManuallyDrop::new(self);
        // SAFETY: `me` is never dropped, so its path is moved out exactly once.
        unsafe { std::ptr::read(&me.0) }
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Tests (I38): the Rust heap `n` temporary names leave once disarmed, as `install` and
/// `publish` disarm a renamed one.
#[cfg(any(test, feature = "pg_test"))]
pub(crate) fn heap_after_disarming(n: usize) -> usize {
    let before = crate::measure::live_heap();
    for i in 0..n {
        let t = Temp(PathBuf::from(format!("/nonexistent/bitbm25-disarm-test/{i:08}.tmp")));
        drop(t.disarm());
    }
    crate::measure::live_heap().saturating_sub(before)
}

/// Creates the temporary file `path`, only if no file is there (O_EXCL).
pub(crate) fn create_temp(path: &Path) -> io::Result<File> {
    fs::OpenOptions::new().write(true).create_new(true).open(path).map_err(|e| vanished(path, e))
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

/// Why a build made no file: a page of the segment's chain that isn't what the chain says, or the
/// file system's error.
enum Unbuilt {
    Page(Mismatch),
    File(io::Error),
}

impl From<ReadError> for Unbuilt {
    fn from(e: ReadError) -> Unbuilt {
        Unbuilt::Page(e.into())
    }
}

impl From<io::Error> for Unbuilt {
    fn from(e: io::Error) -> Unbuilt {
        Unbuilt::File(e)
    }
}

/// Copies the segment's pages into a temporary file, checks it, and makes it the cache file at
/// `path`: synced (a permanent index's), then put in place (`publish`). The caller holds the file's
/// `Builder` lock, or builds alone (a VACUUM), when another builder may put the file in place first;
/// `publish` then uses that file. A failed sync leaves nothing at `path`; a directory that vanished
/// (NotFound) leaves nothing either, its file gone with it, and `ensure` retries. Its directory is
/// synced only where the file replaced a damaged one: elsewhere the file is whole after a crash,
/// since its bytes were synced before it was put in place, or absent and built again.
fn build(rel: &PgRelation, blocks: u32, e: &SegmentEntry, path: &Path) -> Result<(Verified, Option<FileId>), Unbuilt> {
    let (temp, file) = copy_out(rel, blocks, e, path)?;
    // the engine's own checks of those bytes: a failed one (InvalidData) is the index's damage too;
    // an OS error, opening or mapping the file, stays the file's
    let content = |err: io::Error| {
        if err.kind() == io::ErrorKind::InvalidData {
            crate::verify::corrupt(rel, "segment", &e.chain, err.to_string());
        }
        err
    };
    let mine = at("map", open_file(&temp.0).map_err(content))?;
    at("verify", mine.0.verify().map_err(content))?;
    if permanent(rel) {
        at("sync", sync_file(&file))?;
    }
    drop(file);
    let (seg, id, replaced) = publish(temp, mine, path, (e.chain.bytes, e.header_crc))?;
    if replaced && permanent(rel) {
        sync_removal(path.parent().expect("a file in a directory")); // (else a crash could bring the damaged one back)
    }
    Ok((Verified::of(seg, e, 0), id))
}

/// The segment's pages copied into a temporary file beside `path`, their CRC the entry's. The file
/// is removed however the build ends (a cancel unwinds through here), unless it is renamed.
fn copy_out(rel: &PgRelation, blocks: u32, e: &SegmentEntry, path: &Path) -> Result<(Temp, File), Unbuilt> {
    at("create the directory", fs::create_dir_all(path.parent().expect("a file in a directory")).map_err(|e| vanished(path, e)))?;
    let (temp, file) = Temp::beside(path)?;
    let mut w = Crc(BufWriter::new(Reported(file)), crc32fast::Hasher::new());
    at("write", copy_chain(rel, &e.chain, Kind::Segment, blocks, &mut w)?)?;
    at("write", w.flush())?;
    let crc = w.1.finalize();
    let file = at("write", w.0.into_inner().map_err(|e| e.into_error()))?.0;
    if crc != e.header_crc {
        // the index's pages are damaged, not the file: corruption, as verify reports it
        crate::verify::corrupt(rel, "segment", &e.chain, "its bytes differ from what was written (CRC)".into());
    }
    crate::inject::injection_point(c"bitbm25-cache-build-after-copy");
    Ok((temp, file))
}

/// Entry `e`'s cache file's bytes mapped for a VACUUM's merge, nothing built from them (A3: the
/// caller admits the header first), and whether they are proved the segment's: a file it had to
/// build itself is (`Build::Alone`), one it found is not. The mapping outlives the file's name.
pub(crate) fn map_or_build(rel: &PgRelation, incarnation: u64, blocks: u32, e: &SegmentEntry) -> (Bytes, bool) {
    crate::view::require_current_format([e]); // another format is old, not corrupt
    register_events();
    check_stamp_file();
    let path = segment_path(rel, incarnation, e);
    let fail = |what: &str, err: io::Error| -> ! { crate::diag::raise_io(&format!("{what} bitbm25 cache file {}", path.display()), err) };
    let mut last = None;
    for _ in 0..8 {
        match File::open(&path).map(|f| map_file(&f)).map_err(|err| vanished(&path, err)) {
            Ok(Ok(bytes)) => {
                MAPPED.fetch_add(1, Relaxed);
                return (bytes, false);
            }
            // the system's refusal (a limit on maps, no memory) says nothing of the file, which stays
            Ok(Err(err)) if err.raw_os_error().is_some() => fail("open", step("map", err)),
            Ok(Err(_)) => remove_damaged(rel, incarnation, e),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => fail("open", err),
        }
        match build_mapped(rel, blocks, e, &path) {
            Ok(Some(bytes)) => {
                BUILT.fetch_add(1, Relaxed);
                MAPPED.fetch_add(1, Relaxed);
                return (bytes, true);
            }
            Ok(None) => {} // another builder's file is there now
            Err(err) if err.kind() == io::ErrorKind::NotFound => last = Some(err),
            Err(err) => fail("build", err),
        }
    }
    let last = last.map_or_else(String::new, |e| format!(", the last: {e}"));
    fail("build", io::Error::other(format!("8 attempts failed{last}")))
}

#[cfg(any(test, feature = "pg_test"))]
thread_local! {
    /// Tests: `map_or_build`'s next mapping fails as at a limit on memory maps (ENOMEM).
    pub(crate) static FAIL_MAP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn map_file(f: &File) -> io::Result<Bytes> {
    #[cfg(any(test, feature = "pg_test"))]
    if FAIL_MAP.take() {
        return Err(io::Error::from_raw_os_error(12));
    }
    Segment::map_file(f)
}

/// `build` for `map_or_build`: the file's bytes mapped, and read back against the entry's CRC, with
/// no header opened. None: another file was at `path`, and stays.
fn build_mapped(rel: &PgRelation, blocks: u32, e: &SegmentEntry, path: &Path) -> io::Result<Option<Bytes>> {
    let (temp, file) = copy_out(rel, blocks, e, path).or_else(|e| match e {
        Unbuilt::Page(e) => stamp_mismatch_error(*e),
        Unbuilt::File(e) => Err(e),
    })?;
    let bytes = at("map", File::open(&temp.0).and_then(|f| Segment::map_file(&f)))?;
    let mut crc = crc32fast::Hasher::new();
    for chunk in (*bytes).as_ref().chunks(1 << 20) {
        if crate::diag::engine_interrupt() {
            crate::diag::canceled();
        }
        crc.update(chunk);
    }
    if crc.finalize() != e.header_crc {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "verify: the file's bytes differ from what was written"));
    }
    if permanent(rel) {
        at("sync", sync_file(&file))?;
    }
    let placed = waiting(Event::Sync, || link_into(&temp.0, path))?;
    Ok(matches!(placed, Linked::Placed).then_some(bytes))
}

/// Puts a build's finished, synced temporary file in place at `path` unless a file is there
/// (`link_into`; review rounds 3 and 4). A file there was put by another builder since this one
/// found none (a VACUUM builds alone), with the same bytes, and others may have mapped it: it is
/// used instead (`ensure` maps it), since a replaced file stays allocated for as long as anything
/// maps it. The one file a build replaces is one it finds damaged there, as `ensure` judges one;
/// two builders that both judge the same file damaged can still, within microseconds, replace the
/// good file the other has just put in place (POSIX has no compare-and-rename). Where the file
/// system makes no hard links `link_into` renames, and two builds at once can then replace a copy
/// a backend has mapped, held until its mappers exit. The temporary name is removed however it
/// ends. NotFound (the file or its directory gone) is `ensure`'s to retry.
///
/// I6, I18: a header-valid file found there is checksummed against the entry's length and CRC
/// (`Segment::checksum`, its stop the host's interrupt every 1 MiB): equal, it is kept (the
/// temporary file removed, so no unlinked copy is left to map); else the verified temporary file
/// is renamed over it and `cache-file-mismatch` is logged. So the path holds verified bytes
/// whenever this returns, and it returns their mapping (I18): `mine` (the temporary file's, its
/// bytes the build's CRC checked) when it was placed or replaced a damaged file, else the
/// competitor's just checksummed, `mine` dropped with its name; each with its file's id
/// (`open_file`), and whether it replaced a damaged file.
fn publish(temp: Temp, mine: (Segment, Option<FileId>), path: &Path, expect: (u64, u32)) -> io::Result<(Segment, Option<FileId>, bool)> {
    let tmp = &temp.0;
    if let Linked::Placed = waiting(Event::Sync, || link_into(tmp, path))? {
        return Ok((mine.0, mine.1, false)); // (the temporary name removed as `temp` drops; the inode is the path's)
    }
    match open_file(path).map_err(|err| vanished(path, err)) {
        Ok(theirs) => match counted_checksum(&theirs.0, Scope::File, &crate::diag::engine_interrupt) {
            Ok(got) if got == expect => Ok((theirs.0, theirs.1, false)),
            Ok(_) => {
                drop(theirs);
                pgrx::log!("bitbm25: replacing the cache file {} whose bytes differ from its segment's (cache-file-mismatch)", path.display());
                at("rename", waiting(Event::Sync, || rename_into(tmp, path)))?;
                drop(temp.disarm());
                Ok((mine.0, mine.1, true))
            }
            Err(err) => Err(step("checksum", err)),
        },
        Err(err) if err.kind() == io::ErrorKind::NotFound || err.raw_os_error().is_some() => Err(step("open", err)),
        Err(_) => {
            at("rename", waiting(Event::Sync, || rename_into(tmp, path)))?; // damaged: replaced
            drop(temp.disarm());
            Ok((mine.0, mine.1, true))
        }
    }
}

/// What `link_into` did.
enum Linked {
    /// The file is at its path.
    Placed,
    /// A file was there already: left as it is.
    Taken,
}

/// Gives the finished temporary file `tmp` the name `path` as well, unless a file has it (`link`,
/// which never replaces one): `Taken` then. When `link` fails otherwise (`link_failed`) it is
/// renamed instead, which replaces any file there. Its errors are labelled by the step that
/// failed ("link", "rename").
fn link_into(tmp: &Path, path: &Path) -> io::Result<Linked> {
    match fs::hard_link(tmp, path).map_err(|e| vanished(path, e)) {
        Ok(()) => Ok(Linked::Placed),
        Err(e) => match link_failed(&e) {
            LinkFailed::Taken => Ok(Linked::Taken),
            LinkFailed::Gone => Err(step("link", e)),
            LinkFailed::Rename => at("rename", rename_into(tmp, path)).map(|()| Linked::Placed),
        },
    }
}

/// What a failed `link` leaves `link_into` to do.
#[derive(Debug, PartialEq, Eq)]
enum LinkFailed {
    /// A file is at the path: left as it is.
    Taken,
    /// The temporary file or its directory is gone: `ensure`'s to retry.
    Gone,
    /// The rename instead.
    Rename,
}

/// `e`, a failed `link`'s error (through `vanished`), classified (review round 4, I1): EEXIST is
/// `Taken`, NotFound `Gone`, and every other error `Rename`. A file system that makes no hard
/// links may say so with any of many errors: EPERM (Linux's `vfs_link`; FUSE since 6.15), ENOSYS
/// (FUSE before 6.15: rclone, gcsfuse, blobfuse2), ENOTSUP or EOPNOTSUPP (CIFS, msdosfs, smbfs),
/// ENOTSUPP (524, leaked by Linux's NFSv4), EINVAL; and the rename raises a real problem (EACCES,
/// EROFS, ENOSPC, EIO) itself. The kernel reports EEXIST before it asks the file system to link
/// (Linux's `filename_create`, XNU's `linkat`), so even there the rename replaces only a file put
/// in place since.
fn link_failed(e: &io::Error) -> LinkFailed {
    match e.kind() {
        io::ErrorKind::AlreadyExists => LinkFailed::Taken,
        io::ErrorKind::NotFound => LinkFailed::Gone,
        _ => LinkFailed::Rename,
    }
}

/// Renames the finished temporary file `tmp` to `path`, replacing any file there.
fn rename_into(tmp: &Path, path: &Path) -> io::Result<()> {
    fs::rename(tmp, path).map_err(|e| vanished(path, e))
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

/// Removes this database's cache files nobody will use again: final files of this index absent from
/// its manifest (whose segments are `listed`, as the caller read them; `remove_unlisted`),
/// temporary files no process is writing (`stale_temp`), and directories of old incarnations or of
/// relations no transaction has or may still have (`relfilenumber_in_use`); and once an hour what
/// no backend sweeps for, in every database (`sweep_databases`). At most once a minute
/// per backend unless forced. Best effort, and never an error of the statement that ran it (review
/// M5): it runs in an internal subtransaction (`diag::catching`), and whatever fails (a file system
/// error, a lock or catalog read refused, a standby's recovery conflict) is logged and waits for
/// the next sweep. A cancel or a `statement_timeout` that arrives during it still ends the
/// statement (`catching` raises it again).
pub(crate) fn sweep(rel: &PgRelation, incarnation: u64, listed: &[SegmentEntry], force: bool) {
    static LAST: AtomicU64 = AtomicU64::new(0);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    if (!force && now.saturating_sub(LAST.load(Relaxed)) < 60) || !crate::diag::can_catch() {
        return;
    }
    LAST.store(now, Relaxed);
    if let Err(e) = crate::diag::catching(|| sweep_now(rel, incarnation, listed, force)) {
        pgrx::log!("bitbm25: could not sweep the cache of index {}: {e}", rel.name());
    }
}

fn sweep_now(rel: &PgRelation, incarnation: u64, listed: &[SegmentEntry], force: bool) {
    let keep: Vec<PathBuf> = listed.iter().map(|e| segment_path(rel, incarnation, e)).collect();
    let mine = index_dir(rel, incarnation);
    let Some(db_dir) = mine.parent() else { return };
    // SAFETY: an open relation's locator, the database's default tablespace, the server's start.
    let (l, default_spc, server_start) = unsafe { ((*rel.as_ptr()).rd_locator, pg_sys::MyDatabaseTableSpace, pg_sys::PgStartTime) };
    let mut doomed = Vec::new();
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
                    Some((_, rest)) if stale_temp(rest, server_start) => {
                        let _ = fs::remove_file(&p);
                    }
                    Some(_) => {}
                    None if !keep.contains(&p) => unlisted.push(p),
                    None => {}
                }
            }
            remove_unlisted(rel, &dir, &unlisted);
            continue;
        }
        let spc = if l.spcOid == default_spc { pg_sys::InvalidOid } else { l.spcOid };
        if relnum == l.relNumber.to_u32() || !relfilenumber_in_use(spc, relnum) {
            doomed.push(dir); // another incarnation of this index, or a dropped one
        }
    }
    // The loop above reads the catalogue, which can raise or be cancelled; nothing from here on can. So
    // what is removed is synced away too (a relfilenumber can come back to a tablespace with its index's
    // incarnation), by one sync, however many partitions a dropped table had.
    for dir in &doomed {
        let _ = fs::remove_dir_all(dir);
    }
    if !doomed.is_empty() {
        sync_removal(db_dir);
    }
    if force || databases_due() {
        sweep_databases();
    }
}

/// Whether the cache of databases and indexes that are gone is to be looked for: once an hour on the whole
/// server, by the backend that finds the last time (a file's) that long ago. Every session's first query asks, so it
/// is one `stat`. Where the time can't be noted, on a full disk say, each of them looks: the space may be
/// what is wanted.
fn databases_due() -> bool {
    let last = Path::new(ROOT).join("SWEPT");
    let recent = |m: fs::Metadata| m.modified().is_ok_and(|t| t.elapsed().is_ok_and(|d| d.as_secs() < 3600));
    if fs::metadata(&last).is_ok_and(recent) {
        return false;
    }
    let _ = fs::write(&last, "the last look for the cache of databases and indexes that are gone\n");
    true
}

/// Removes what no backend sweeps for, in any database of the server. First the cache of each database
/// that has no directory in its tablespace any more: it was dropped, or moved to another. Postgres makes a
/// database's directory in a tablespace before the first relation's file there, so a cache without one is
/// nobody's, unless the whole tablespace is away (`database_gone`). Then, in the other databases, the
/// directory of each index whose file is gone (`indexes_gone`): dropped, or moved to another tablespace,
/// with no other bitbm25 index beside it whose queries would sweep; and the database's own, once empty. (A
/// backend about to use a directory that goes empty makes it again: `vanished`.) It costs a listing of the
/// root and of each tablespace's and each database's directory, and a `stat` for each database and each
/// index that has a cache.
fn sweep_databases() {
    for (spc, dir) in numbered(Path::new(ROOT)) {
        if spc == pg_sys::GLOBALTABLESPACE_OID.to_u32() {
            continue; // (no index is there, and GetDatabasePath asserts that no database is)
        }
        let mut removed = false;
        for (db, cache) in numbered(&dir) {
            let home = database_dir(spc, db);
            if database_gone(&home) {
                let _ = fs::remove_dir_all(&cache);
                removed = true;
                continue;
            }
            let gone = indexes_gone(&cache, &home);
            for index in &gone {
                let _ = fs::remove_dir_all(index);
            }
            let emptied = fs::remove_dir(&cache).is_ok(); // (fails unless it is empty)
            if !gone.is_empty() && !emptied {
                sync_removal(&cache);
            }
            removed |= emptied;
        }
        if removed {
            sync_removal(&dir);
        }
    }
}

/// The entries of `dir` whose names are numbers, as the cache names tablespaces and databases.
fn numbered(dir: &Path) -> Vec<(u32, PathBuf)> {
    fs::read_dir(dir).into_iter().flatten().flatten().filter_map(|e| Some((e.file_name().to_str()?.parse::<u32>().ok()?, e.path()))).collect()
}

/// The directory of database `db` in tablespace `spc`, which isn't `pg_global`.
fn database_dir(spc: u32, db: u32) -> PathBuf {
    // SAFETY: a palloc'd, NUL-terminated path, copied and freed.
    unsafe {
        let p = pg_sys::GetDatabasePath(pg_sys::Oid::from(db), pg_sys::Oid::from(spc));
        let path = std::ffi::CStr::from_ptr(p).to_string_lossy().into_owned();
        pg_sys::pfree(p.cast());
        path.into()
    }
}

fn missing(p: &Path) -> bool {
    fs::symlink_metadata(p).is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
}

/// Whether the database whose directory in a tablespace is `database` has none there, and the tablespace
/// is there itself or was dropped. (A tablespace whose volume isn't mounted has its link in the data
/// directory, and no directory of Postgres's behind it.)
fn database_gone(database: &Path) -> bool {
    let home = database.parent().expect("a directory of databases");
    missing(database) && (!missing(home) || home.parent().is_some_and(missing))
}

/// The directories in `cache`, a database's cache in one tablespace, of the indexes with no file in
/// `database`, its directory there. Postgres makes an index's file before the index can have a cache, and
/// unlinks it only once a drop or a move is committed (on a primary, at the next checkpoint). So a live
/// index is never one of them, whether a drop was rolled back or a crash came between, on a standby as on
/// a primary. A temporary index's file is `t<backend>_<relfilenumber>`. Where `database` can't be listed,
/// as with its volume away, none is known to be gone.
fn indexes_gone(cache: &Path, database: &Path) -> Vec<PathBuf> {
    let index = |e: fs::DirEntry| Some((e.file_name().to_str()?.split_once('-')?.0.parse::<u32>().ok()?, e.path()));
    let mut gone: Vec<(u32, PathBuf)> = fs::read_dir(cache).into_iter().flatten().flatten().filter_map(index).collect();
    gone.retain(|(relnum, _)| missing(&database.join(relnum.to_string())));
    if gone.is_empty() {
        return Vec::new();
    }
    let Ok(files) = fs::read_dir(database).and_then(|d| d.collect::<io::Result<Vec<_>>>()) else { return Vec::new() };
    let temporary: std::collections::HashSet<u32> = files.iter().filter_map(|f| f.file_name().to_str()?.strip_prefix('t')?.split_once('_')?.1.parse().ok()).collect();
    gone.into_iter().filter(|(relnum, _)| !temporary.contains(relnum)).map(|(_, dir)| dir).collect()
}

/// Whether a temporary file named `<name>.tmp.<rest>` is no process's: its process is gone, or
/// (named with its backend's start, `Temp::beside`) it was made before the server started and its
/// pid has been reused since. (A pid reused after a crash-restart of the same postmaster isn't told
/// from its first owner: such a file waits until that backend exits.)
fn stale_temp(rest: &str, server_start: pg_sys::TimestampTz) -> bool {
    let mut parts = rest.split('.');
    let Some(Ok(pid)) = parts.next().map(str::parse::<i32>) else { return false };
    let start = match (parts.next(), parts.next()) {
        (Some(s), Some(_)) => s.parse::<pg_sys::TimestampTz>().ok(),
        _ => None, // `<pid>.<random>`: before the backend's start was in the name
    };
    !running(pid) || start.is_some_and(|s| s < server_start)
}

/// Removes those of `files` (final files in the index's directory `dir` that the manifest a view read
/// doesn't list) that the current manifest, read under the structure lock, doesn't list either, and
/// whose chain id the index has handed out: each belongs to a segment retired, or to a publication
/// that crashed or is still to come. A publisher renames its file into place under the lock and
/// publishes it before releasing it (`install`; one that fails first removes it), and the removal is
/// under the same hold as the read, so no file a segment uses goes. The directory was listed before
/// this read, so a file built for a segment published since the view's read is listed by it. With the
/// lock busy (a publication under way) none goes: they wait for the next sweep.
///
/// A stray's removal is synced before the lock is released. A merge takes its chain id before the lock,
/// so a stray of that very id can be here: its publisher will find nothing at its path and sync nothing
/// (`clear`), and an unsynced removal could be undone by a crash of the operating system, under a
/// listed name. A stray whose id is still to be handed out is left to the publisher that takes the id,
/// so that a sync that fails here matters only to a merge under way. A file the manifest names as a
/// retired segment's is no stray and needs no sync: its id is spent on that very segment (`remove`).
/// Those are what a VACUUM leaves behind, listed from the swap that retires them to the later
/// VACUUM's that recycles their pages and removes the files itself.
fn remove_unlisted(rel: &PgRelation, dir: &Path, files: &[PathBuf]) {
    if files.is_empty() {
        return;
    }
    let Some(_guard) = structure_lock(rel, false) else { return };
    crate::inject::injection_point(c"bitbm25-sweep-reread");
    let meta = read_meta(rel);
    let m = read_manifest(rel, &meta);
    let listed: Vec<PathBuf> = m.segments.iter().map(|e| segment_path(rel, meta.incarnation, e)).collect();
    let retired: Vec<PathBuf> = m.retired.iter().filter_map(|r| r.cache).map(|(id, crc)| file_path(rel, meta.incarnation, id, crc)).collect();
    let chain = |p: &Path| p.file_name()?.to_str()?.split_once('-')?.0.parse::<u64>().ok();
    let mut stray = false;
    for p in files.iter().filter(|p| !listed.contains(p) && chain(p).is_none_or(|id| id < meta.next_chain_id)) {
        stray |= fs::remove_file(p).is_ok() && !retired.contains(p);
    }
    if stray && permanent(rel) {
        sync_removal(dir);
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
    use std::io::Write;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    /// A temporary file is created only where no file is (O_EXCL), so two writers that drew the
    /// same name never write into one file (review M9).
    #[test]
    fn create_temp_never_reuses_a_name() {
        let dir = std::env::temp_dir().join(format!("bitbm25-excl-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("3.seg.tmp.1.2.3");
        fs::write(&path, b"someone's").unwrap();
        let r = create_temp(&path);
        let kept = fs::read(&path).unwrap();
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(r.err().map(|e| e.kind()), Some(io::ErrorKind::AlreadyExists), "creating over an existing file fails");
        assert_eq!(kept, b"someone's", "and leaves it as it was");
    }

    /// Every sync of a cache file or directory goes through the one counted call of `pg_fsync`
    /// (review I3), so `fsync` and `wal_sync_method` govern all of them and the counts the pg_tests
    /// read (`cache_tests::cache_file_sync_requests`) see all of them: the extension's code calls no
    /// other sync primitive (std's, libc's, `fcntl(F_FULLFSYNC)`, Postgres's `fsync_fname*`).
    #[test]
    fn one_sync_primitive() {
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let forbidden = [concat!("sync", "_all("), concat!("sync", "_data("), concat!("F_FULL", "FSYNC"), concat!("fdata", "sync"), concat!("fsync", "_fname"), concat!("sync", "_file_range")];
        let (mut hits, mut pg_fsync) = (Vec::new(), Vec::new());
        let mut stack = vec![src];
        while let Some(d) = stack.pop() {
            for e in fs::read_dir(&d).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    stack.push(p);
                    continue;
                }
                if p.extension().is_none_or(|x| x != "rs") {
                    continue;
                }
                for (n, line) in fs::read_to_string(&p).unwrap().lines().enumerate() {
                    let code = line.split("//").next().unwrap_or("");
                    let at = format!("{}:{}", p.display(), n + 1);
                    if forbidden.iter().any(|f| code.contains(f)) {
                        hits.push(at.clone());
                    }
                    for (i, _) in code.match_indices(concat!("fsync", "(")) {
                        if code[..i].ends_with("pg_") {
                            pg_fsync.push(at.clone());
                        } else {
                            hits.push(at.clone());
                        }
                    }
                }
            }
        }
        assert!(hits.is_empty(), "sync calls other than pg_fsync: {hits:?}");
        assert_eq!(pg_fsync.len(), 1, "pg_fsync called from one place, the counted one: {pg_fsync:?}");
    }

    /// The cache directory is removed (a wipe; before cleanup-1 item 11, another backend's sweep
    /// of a relation it couldn't see) while this backend creates its temporary file there or
    /// renames it into place. APFS fails either with EINVAL, not ENOENT, and the query raised
    /// 58030 (`could not build bitbm25 cache file`, os error 22: `create`, then `rename`). Both
    /// must read as the directory vanishing (NotFound), which `ensure` retries.
    #[test]
    fn create_in_a_vanishing_directory_reads_as_not_found() {
        a_vanishing_directory_reads_as_not_found("rename", rename_into);
    }

    /// `create_temp`, then `step`, in a directory that is gone, and in one being removed: NotFound.
    ///
    /// Gone is certain on any file system. Being removed is a race with a sweeper, which on APFS
    /// alone fails with EINVAL, so there both steps must meet that error; elsewhere a race that
    /// never came about is only reported.
    fn a_vanishing_directory_reads_as_not_found(name: &str, step: fn(&Path, &Path) -> io::Result<()>) {
        const ENOUGH: u32 = 20;
        const LIMIT: Duration = Duration::from_secs(20);
        let not_found = |e: &io::Error| e.kind() == io::ErrorKind::NotFound;
        let dir = std::env::temp_dir().join(format!("bitbm25-vanishing-{name}-{}", std::process::id()));
        let (tmp, path) = (dir.join("3-1.seg.tmp"), dir.join("3-1.seg"));
        let einval = || io::Error::from_raw_os_error(22);

        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        create_temp(&tmp).unwrap();
        assert!(!not_found(&vanished(&path, einval())), "EINVAL in a directory that is there stays itself");
        fs::remove_dir_all(&dir).unwrap();
        assert!(not_found(&step(&tmp, &path).unwrap_err()), "{name} in a directory that is gone");
        assert!(not_found(&create_temp(&tmp).unwrap_err()), "create in a directory that is gone");
        assert!(not_found(&vanished(&path, einval())), "EINVAL in a directory that is gone");

        let stop = Arc::new(AtomicBool::new(false));
        let sweeper = std::thread::spawn({
            let (dir, stop) = (dir.clone(), stop.clone());
            move || {
                while !stop.load(Relaxed) {
                    let _ = fs::remove_dir_all(&dir);
                }
            }
        });
        // on macOS only EINVAL counts, which `vanished` words so
        let hit = |e: &io::Error| not_found(e) && (!cfg!(target_os = "macos") || e.to_string().contains("its directory vanished"));
        let (mut hits, mut other, start) = ([0, 0], Vec::new(), Instant::now());
        while hits.iter().any(|&n| n < ENOUGH) && start.elapsed() < LIMIT {
            let _ = fs::create_dir_all(&dir);
            let (at, r) = match create_temp(&tmp) {
                Ok(_) => (1, step(&tmp, &path)),
                Err(e) => (0, Err(e)),
            };
            match r {
                Err(e) if !not_found(&e) => other.push(e),
                Err(e) if hit(&e) => hits[at] += 1,
                _ => {}
            }
            // left behind, they would keep the sweeper from removing the directory
            let _ = fs::remove_file(&tmp);
            let _ = fs::remove_file(&path);
        }
        stop.store(true, Relaxed);
        sweeper.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
        assert!(other.is_empty(), "{} steps failed otherwise, the first: {:?}", other.len(), other.first());
        for (at, n) in ["create", name].into_iter().zip(hits) {
            if n == 0 {
                let missed = format!("the sweep never removed the directory under a {at} in {LIMIT:?}: that race wasn't run");
                assert!(!cfg!(target_os = "macos"), "{missed}");
                // not eprintln, whose output the harness hides when a test passes
                let _ = writeln!(io::stderr(), "bitbm25 {name} test: {missed}");
            }
        }
    }

    /// A build puts its file in place only where none is (review round 3, I1): a file already at
    /// the path keeps its inode and bytes, so a backend that mapped it pins no replaced copy.
    #[test]
    fn link_into_never_replaces_a_file() {
        use std::os::unix::fs::MetadataExt;
        let dir = std::env::temp_dir().join(format!("bitbm25-link-into-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("3-1.seg");
        let (first, second) = (dir.join("3-1.seg.tmp.a"), dir.join("3-1.seg.tmp.b"));
        fs::write(&first, b"first").unwrap();
        fs::write(&second, b"second").unwrap();
        assert!(matches!(link_into(&first, &path).unwrap(), Linked::Placed), "no file there: put in place");
        let inode = fs::metadata(&path).unwrap().ino();
        assert_eq!(inode, fs::metadata(&first).unwrap().ino(), "the temporary file itself, not a copy");
        assert!(matches!(link_into(&second, &path).unwrap(), Linked::Taken), "a file there: left as it is");
        assert_eq!(fs::metadata(&path).unwrap().ino(), inode);
        assert_eq!(fs::read(&path).unwrap(), b"first");
        let _ = fs::remove_dir_all(&dir);
    }

    /// Every error of a failed `link` but EEXIST (a file in place) and NotFound (gone: `ensure`
    /// retries) falls back to the rename (review round 4, I1): a file system that makes no hard
    /// links may say so with any of them (FUSE before Linux 6.15 with ENOSYS, Linux's NFSv4 with
    /// ENOTSUPP), and the rename raises a real problem itself.
    #[test]
    fn a_failed_link_falls_back_to_the_rename() {
        #[cfg(target_os = "linux")]
        let (enosys, enotsup) = (38, vec![("ENOTSUP", 95)]);
        #[cfg(not(target_os = "linux"))]
        let (enosys, enotsup) = (78, vec![("ENOTSUP", 45), ("EOPNOTSUPP", 102)]);
        let mut want: Vec<(&str, io::Error, LinkFailed)> = [("ENOSYS", enosys), ("ENOTSUPP", 524), ("EPERM", 1), ("EINVAL", 22), ("EACCES", 13), ("EIO", 5)]
            .into_iter()
            .chain(enotsup)
            .map(|(name, n)| (name, io::Error::from_raw_os_error(n), LinkFailed::Rename))
            .collect();
        want.push(("EEXIST", io::Error::from_raw_os_error(17), LinkFailed::Taken));
        want.push(("ENOENT", io::Error::from_raw_os_error(2), LinkFailed::Gone));
        want.push(("a directory vanished", vanished(Path::new("/nonexistent-bitbm25/3-1.seg"), io::Error::from_raw_os_error(22)), LinkFailed::Gone));
        let wrong: Vec<String> = want
            .into_iter()
            .filter_map(|(name, e, want)| {
                let got = link_failed(&e);
                (got != want).then(|| format!("{name} ({e}): {got:?}, not {want:?}"))
            })
            .collect();
        assert!(wrong.is_empty(), "classified wrongly: {}", wrong.join("; "));
    }

    /// `link_into` in a directory being removed reads as the directory vanishing (NotFound), as
    /// `create_temp` and `rename_into` do (`create_in_a_vanishing_directory_reads_as_not_found`).
    #[test]
    fn link_in_a_vanishing_directory_reads_as_not_found() {
        a_vanishing_directory_reads_as_not_found("link", |tmp, path| link_into(tmp, path).map(drop));
    }
}
