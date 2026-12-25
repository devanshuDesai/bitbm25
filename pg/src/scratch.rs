//! A build's working files (`bitbm25::Scratch`) over fd.c: Postgres's own temporary files, so
//! `temp_tablespaces`, `temp_file_limit`, `log_temp_files` and `pg_stat_database` hold for them.
//! Not a BufFile, which is split at 1 GB: a run is mapped whole.
//!
//! A file goes with the value that holds it, so an error, a cancel or a rolled back savepoint deletes
//! it as it unwinds, before the transaction or the savepoint ends. These values live in the build's
//! own frames alone: none is left to a memory context, which would drop it after the resource owner
//! had closed the file and fd.c given its number to another. What a FATAL error leaves, fd.c deletes as
//! the process exits, and what a crash leaves, the next start does. Files are let go with interrupts held
//! (`holding`): an error raised while another unwinds would abort the backend.
//!
//! A parallel build's runs are in a `SharedFileSet`, whose files outlive the worker that wrote them.
//! Its last process to leave the shared memory deletes what is still in it.

use std::ffi::{CStr, CString};
use std::io::{self, Seek, SeekFrom, Write};
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
#[cfg(any(test, feature = "pg_test"))]
use std::sync::atomic::Ordering::Relaxed;
use std::sync::Arc;

use bitbm25::{Scratch, ScratchFile, Segment};
use pgrx::prelude::*;
use pgrx::PgRelation;

/// A file's bytes, mapped. The file goes with the last user of them.
pub(crate) type Bytes = Arc<dyn AsRef<[u8]> + Send + Sync>;

/// The most one write asks of the system (macOS refuses 2 GB).
const WRITE: usize = 1 << 30;

const O_RDONLY: std::ffi::c_int = 0; // (pgrx binds no such macro)

/// The write, counted from now on, that finds the disk full (tests); 0: none.
#[cfg(any(test, feature = "pg_test"))]
pub(crate) static FULL_AT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Temporary files of an operation on an index: in `temp_tablespaces`, as any, or in the index's
/// tablespace where that names none.
#[derive(Clone, Copy)]
pub(crate) struct TempFiles {
    tablespace: pg_sys::Oid, // the index's; invalid: where Postgres puts any
}

/// Whether `temp_tablespaces` names a tablespace. The text is asked, not the list that fd.c keeps: there the
/// database's own tablespace is the same named (`pg_default`) as not (`''`).
fn tablespaces_named() -> bool {
    // SAFETY: the setting's text, copied for the parser, which cuts it into the names it lists.
    unsafe {
        let text = pg_sys::pstrdup(pg_sys::GetConfigOption(c"temp_tablespaces".as_ptr(), false, false));
        let mut names = std::ptr::null_mut();
        let parsed = pg_sys::SplitIdentifierString(text, b',' as std::ffi::c_char, &mut names);
        let named = parsed && pgrx::PgList::<std::ffi::c_char>::from_pg(names).iter_ptr().any(|name| *name != 0);
        pg_sys::list_free(names);
        pg_sys::pfree(text.cast());
        named
    }
}

impl TempFiles {
    pub(crate) fn of(index: &PgRelation) -> TempFiles {
        // SAFETY: the open index's catalog row.
        let own = unsafe { (*(*index.as_ptr()).rd_rel).reltablespace };
        TempFiles { tablespace: if tablespaces_named() { pg_sys::InvalidOid } else { own } }
    }

    /// Calls `f`, which makes temporary files, with the tablespaces they go to.
    fn placed<T>(self, f: impl FnOnce() -> T) -> T {
        /// The transaction's list as good as it was: it named none.
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                // SAFETY: a plain store.
                unsafe { pg_sys::SetTempTablespaces(std::ptr::null_mut(), 0) }
            }
        }
        let mut own = self.tablespace;
        // SAFETY: in a transaction. fd.c keeps the pointer it is given, which `Reset` takes back before
        // `own` goes, also from an error.
        unsafe {
            pg_sys::PrepareTempTablespaces();
            let _reset = (own != pg_sys::InvalidOid).then(|| {
                pg_sys::SetTempTablespaces(&raw mut own, 1);
                Reset
            });
            f()
        }
    }

    /// A new file, which goes with the value.
    pub(crate) fn file(self) -> TempFile {
        // SAFETY: in a transaction, whose current resource owner the file is registered with.
        TempFile::new(self.placed(|| unsafe { pg_sys::OpenTemporaryFile(false) }))
    }

    /// Makes `set` a set of files in these tablespaces, which goes with the shared memory `seg`.
    ///
    /// # Safety
    /// `set` is room for one in `seg`.
    pub(crate) unsafe fn share(self, set: *mut pg_sys::SharedFileSet, seg: *mut pg_sys::dsm_segment) {
        // SAFETY: the caller's. The set copies the list of tablespaces.
        self.placed(|| unsafe { pg_sys::SharedFileSetInit(set, seg) });
    }
}

/// The files of a build's merge.
impl Scratch for TempFiles {
    fn create(&self) -> io::Result<Box<dyn ScratchFile>> {
        let file = Box::new(self.file());
        crate::inject::injection_point(c"bitbm25-build-merge-file");
        Ok(file)
    }
}

/// `TempFiles` for the sections of a run that is being written.
pub(crate) struct RunFiles(pub(crate) TempFiles);

impl Scratch for RunFiles {
    fn create(&self) -> io::Result<Box<dyn ScratchFile>> {
        let file = Box::new(self.0.file());
        crate::inject::injection_point(c"bitbm25-build-run-file");
        Ok(file)
    }
}

/// An open temporary file, written from its first byte.
pub(crate) struct TempFile {
    file: pg_sys::File,
    at: u64,
    len: u64,
    backend: PhantomData<*mut ()>, // fd.c's: for the backend's own thread
}

impl TempFile {
    fn new(file: pg_sys::File) -> TempFile {
        TempFile { file, at: 0, len: 0, backend: PhantomData }
    }

    /// Its path, from the data directory, where every backend stands.
    pub(crate) fn path(&self) -> PathBuf {
        // SAFETY: an open file, whose name is copied.
        path_of(unsafe { CStr::from_ptr(pg_sys::FilePathName(self.file)) })
    }

    /// The finished file's bytes. It goes with the last user of them.
    pub(crate) fn mapped(self) -> io::Result<Bytes> {
        Ok(Arc::new(Mapped { bytes: map(&self.path())?, _file: self }))
    }
}

/// The error of a file read back with other bytes than were written to it.
pub(crate) fn changed() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "its bytes differ from what was written to it")
}

fn path_of(name: &CStr) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    Path::new(std::ffi::OsStr::from_bytes(name.to_bytes())).to_path_buf()
}

/// The bytes of the file at `path`. (Its descriptor is one of those that fd.c leaves to code that
/// doesn't ask it, for as long as this takes. A mapping needs none.)
fn map(path: &Path) -> io::Result<Bytes> {
    Segment::map_file(&std::fs::File::open(path)?)
}

impl Write for TempFile {
    /// Past `temp_file_limit` this raises Postgres's own error, and a cancel its own. But not while an
    /// error unwinds: a `BufWriter` it drops writes what it still holds, to a file that is about to go.
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if std::thread::panicking() {
            return Err(io::Error::other("the file goes with an error"));
        }
        pgrx::check_for_interrupts();
        let bytes = &bytes[..bytes.len().min(WRITE)];
        // SAFETY: an open file, and as many bytes as it says.
        let n = unsafe { pg_sys::FileWrite(self.file, bytes.as_ptr().cast(), bytes.len(), self.at as pg_sys::off_t, pg_sys::WaitEventIO::WAIT_EVENT_BUFFILE_WRITE) };
        let Ok(n) = usize::try_from(n) else { return Err(io::Error::last_os_error()) };
        #[cfg(any(test, feature = "pg_test"))]
        let n = if FULL_AT.try_update(Relaxed, Relaxed, |at| at.checked_sub(1)) == Ok(1) { n / 2 } else { n };
        self.at += n as u64;
        grown(self.at.saturating_sub(self.len) as i64);
        self.len = self.len.max(self.at);
        // as fd.c's callers take a short write
        if n < bytes.len() { Err(io::ErrorKind::StorageFull.into()) } else { Ok(n) }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Seek for TempFile {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let at = match to {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::End(n) => self.len.checked_add_signed(n),
            SeekFrom::Current(n) => self.at.checked_add_signed(n),
        };
        self.at = at.ok_or(io::ErrorKind::InvalidInput)?;
        Ok(self.at)
    }
}

impl ScratchFile for TempFile {
    fn name(&self) -> String {
        self.path().display().to_string()
    }

    fn map(self: Box<Self>) -> io::Result<Bytes> {
        self.mapped()
    }
}

/// Runs `f`, which lets a file go, with interrupts held, as Postgres's own abort does. fd.c logs the file's
/// size (`log_temp_files`) or what failed, and a report below ERROR ends in CHECK_FOR_INTERRUPTS, which
/// would raise a pending cancel. Where `f` runs because an error unwinds, that second one would abort the
/// backend and restart the server; and nothing holds them there yet, since an ERROR sets the count to 0.
/// The cancel is heard at the next check, or goes with the statement that failed.
fn holding(f: impl FnOnce()) {
    // SAFETY: this backend's counter, as HOLD_INTERRUPTS raises it.
    unsafe { pg_sys::InterruptHoldoffCount += 1 };
    crate::inject::injection_point(c"bitbm25-build-file-closing");
    f();
    // SAFETY: as RESUME_INTERRUPTS lowers it.
    unsafe { pg_sys::InterruptHoldoffCount -= 1 };
}

impl Drop for TempFile {
    fn drop(&mut self) {
        // SAFETY: the file this opened, which nothing else closes while this lives (see the module). It
        // is deleted, unless a set holds it.
        holding(|| unsafe { pg_sys::FileClose(self.file) });
        grown(-(self.len as i64));
    }
}

/// Tells the server's scratch meter (measurement builds).
#[inline(always)]
fn grown(_bytes: i64) {
    #[cfg(feature = "measure")]
    crate::scratch_server::METER.observe(_bytes);
}

/// A mapped file. The mapping goes first, then the file (fields are dropped in order).
struct Mapped<F> {
    bytes: Bytes,
    _file: F,
}

impl<F> AsRef<[u8]> for Mapped<F> {
    fn as_ref(&self) -> &[u8] {
        (*self.bytes).as_ref()
    }
}

// SAFETY: what other threads can do with it is read bytes that nothing writes any more. Dropping it calls
// into Postgres, which is for the backend's thread alone: a build maps, reads and drops its files there,
// and pgrx's guard around each of those calls panics on any other thread, before Postgres is entered.
unsafe impl<F> Send for Mapped<F> {}
unsafe impl<F> Sync for Mapped<F> {}

/// The files that a parallel build's participants share, in its shared memory.
#[derive(Clone, Copy)]
pub(crate) struct SharedFiles(*mut pg_sys::FileSet);

impl SharedFiles {
    /// # Safety
    /// `set` was made by `TempFiles::share` and this process is attached to it; no copy of the value is
    /// used after the process has left its shared memory. (What `take` gave may be.)
    pub(crate) unsafe fn new(set: *mut pg_sys::SharedFileSet) -> SharedFiles {
        // SAFETY: the caller's.
        SharedFiles(unsafe { &raw mut (*set).fs })
    }

    /// The new file `name`, which counts against this process's `temp_file_limit` while it is open.
    /// Closed, it stays for the build's leader.
    pub(crate) fn file(self, name: &CStr) -> TempFile {
        // SAFETY: an attached set, in a transaction.
        TempFile::new(unsafe { pg_sys::FileSetCreate(self.0, name.as_ptr()) })
    }

    /// The bytes of the file `name`, finished and closed by its writer, and its path. The file goes with
    /// the last user of the bytes.
    pub(crate) fn take(self, name: &CStr) -> io::Result<(Bytes, PathBuf)> {
        /// Deletes the file at a path.
        struct Taken(CString, i64);
        impl Drop for Taken {
            fn drop(&mut self) {
                // SAFETY: a path. (It touches no shared memory.)
                holding(|| unsafe {
                    pg_sys::PathNameDeleteTemporaryFile(self.0.as_ptr(), false);
                });
                grown(-self.1);
            }
        }
        // SAFETY: an attached set, in a transaction; the name is copied before the file is closed.
        let path = unsafe {
            let file = pg_sys::FileSetOpen(self.0, name.as_ptr(), O_RDONLY);
            if file <= 0 {
                return Err(io::Error::new(io::ErrorKind::NotFound, format!("a parallel build's file {}", name.to_string_lossy())));
            }
            let path = CStr::from_ptr(pg_sys::FilePathName(file)).to_owned();
            pg_sys::FileClose(file);
            path
        };
        let at = path_of(&path);
        let bytes = map(&at)?;
        let len = (*bytes).as_ref().len() as i64;
        grown(len);
        Ok((Arc::new(Mapped { bytes, _file: Taken(path, len) }), at))
    }
}
