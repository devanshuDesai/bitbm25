//! Cache files (spec "Cache files"): each segment's bytes copied once from its pages into a file
//! every backend maps, so the only in-memory copy is the OS page cache.
//!
//! `$PGDATA/bitbm25_cache/<tablespace>/<database>/<relfilenumber>-<incarnation>/<chain>-<crc>.seg`.
//! A stamp file holds the cluster's system identifier and timeline; when either changes (a
//! restored backup, PITR, promotion, pg_rewind) the whole cache is deleted before use.

use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use bitbm25::Segment;
use pgrx::prelude::*;
use pgrx::PgRelation;

use crate::page::chain::{copy_chain, stamp_mismatch_error};
use crate::page::manifest::SegmentEntry;
use crate::page::stamp::Kind;

/// The cache's root, relative to the data directory (every backend's working directory).
pub(crate) const ROOT: &str = "bitbm25_cache";

/// The cache files this backend has mapped and built (`ensure`), so far: an instrumented scan
/// reads them before and after it opens its views (`EXPLAIN ANALYZE`'s `Cache Files Mapped` and
/// `Cache Files Built`). A file built is then mapped, and counts in both.
pub(crate) static MAPPED: AtomicU64 = AtomicU64::new(0);
pub(crate) static BUILT: AtomicU64 = AtomicU64::new(0);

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
/// whose segments are all mapped touches no file.) Only a file or directory gone (NotFound,
/// `vanished`) is retried, up to 8 rounds; the file system's other errors raise at once (`io-error`,
/// DETAIL the step and the OS error), and a file whose bytes are damaged is rebuilt from the pages,
/// as Postgres rebuilds its relcache init file.
pub(crate) fn ensure(rel: &PgRelation, incarnation: u64, e: &SegmentEntry) -> Segment {
    crate::view::require_current_format([e]); // another format is old, not corrupt
    check_stamp_file();
    let path = segment_path(rel, incarnation, e);
    let fail = |what: &str, err: io::Error| -> ! { crate::diag::raise_io(&format!("{what} bitbm25 cache file {}", path.display()), err) };
    let mut last = None;
    for _ in 0..8 {
        match Segment::open(&path).map_err(|err| vanished(&path, err)) {
            Ok(s) => {
                MAPPED.fetch_add(1, Relaxed);
                return s;
            }
            // none yet, or wiped meanwhile (a new cluster history's stamp, a file system cleanup;
            // a sweep never removes a directory a live transaction may use: `relfilenumber_in_use`)
            Err(err) if err.kind() == io::ErrorKind::NotFound => last = Some(step("open", err)),
            // the file system refused it (permissions, open files): nothing to rebuild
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

/// Writes a just-published segment's cache file, so that no first query builds it: copied from
/// `src`, a local file of the same bytes (a build's). Best effort: `ensure` builds whatever this
/// leaves, and a cache file is never needed for correctness. (A VACUUM merge needs no seed: its
/// next round's view maps the output before VACUUM returns.)
pub(crate) fn seed(rel: &PgRelation, e: &SegmentEntry, src: &Path) {
    check_stamp_file();
    let incarnation = crate::page::meta::read_meta(rel).incarnation;
    let path = segment_path(rel, incarnation, e);
    if path.exists() {
        return;
    }
    let _ = copy_in(src, &path);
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

/// Copies `src` (APFS clones it, Linux copies in the kernel) and renames it into place, synced.
fn copy_in(src: &Path, path: &Path) -> io::Result<()> {
    fs::create_dir_all(path.parent().expect("a file in a directory"))?;
    let tmp = Temp::beside(path);
    fs::copy(src, &tmp.0)?;
    File::open(&tmp.0)?.sync_all()?;
    fs::rename(&tmp.0, path)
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

/// Copies the segment's pages into a temporary file, checks it, syncs it, renames it into place.
fn build(rel: &PgRelation, e: &SegmentEntry, path: &Path) -> io::Result<()> {
    at("create the directory", fs::create_dir_all(path.parent().expect("a file in a directory")).map_err(|e| vanished(path, e)))?;
    // removed however the build ends (a cancel unwinds through here), unless it was renamed
    let temp = Temp::beside(path);
    let tmp = &temp.0;
    (|| {
        let mut w = Crc(BufWriter::new(at("create", create_temp(tmp))?), crc32fast::Hasher::new());
        match copy_chain(rel, &e.chain, Kind::Segment, &mut w) {
            Ok(r) => at("write", r)?,
            Err(stamp) => stamp_mismatch_error(stamp),
        }
        at("write", w.flush())?;
        let crc = w.1.finalize();
        let file = at("write", w.0.into_inner().map_err(|e| e.into_error()))?;
        if crc != e.header_crc {
            // the index's pages are damaged, not the file: corruption, as verify reports it
            crate::verify::corrupt(rel, "segment", &e.chain, "its bytes differ from what was written (CRC)".into());
        }
        // the engine's own checks of those bytes: a failed one (InvalidData) is the index's damage
        // too; an OS error, opening or mapping the file, stays the file's
        let content = |err: io::Error| {
            if err.kind() == io::ErrorKind::InvalidData {
                crate::verify::corrupt(rel, "segment", &e.chain, err.to_string());
            }
            err
        };
        at("verify", at("map", Segment::open(&tmp).map_err(content))?.verify().map_err(content))?;
        at("sync", file.sync_all())?;
        at("rename", rename_into(tmp, path))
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
/// from its manifest, temporary files of processes no longer running, and directories of old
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
            for f in fs::read_dir(&dir).into_iter().flatten().flatten() {
                let p = f.path();
                let fname = f.file_name().to_string_lossy().into_owned();
                let stale = match fname.split_once(".tmp.") {
                    Some((_, rest)) => rest.split('.').next().and_then(|pid| pid.parse::<i32>().ok()).is_some_and(|pid| !running(pid)),
                    None => !keep.contains(&p),
                };
                if stale {
                    let _ = fs::remove_file(&p);
                }
            }
            continue;
        }
        let spc = if l.spcOid == default_spc { pg_sys::InvalidOid } else { l.spcOid };
        if relnum == l.relNumber.to_u32() || !relfilenumber_in_use(spc, relnum) {
            let _ = fs::remove_dir_all(&dir); // another incarnation of this index, or a dropped one
        }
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
