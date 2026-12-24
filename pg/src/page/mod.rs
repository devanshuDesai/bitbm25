//! Index pages (spec "Storage in index pages"): every page carries a stamp in its special space,
//! data lies between the page header and `pd_lower`, and the index's data is chains of pages.

pub(crate) mod alloc;
pub(crate) mod blocks;
pub(crate) mod chain;
pub(crate) mod manifest;
pub(crate) mod meta;
pub(crate) mod reread;
pub(crate) mod stamp;
#[cfg(any(test, feature = "pg_test"))]
mod tests;

use pgrx::pg_sys;

pub(crate) const BLCKSZ: usize = pg_sys::BLCKSZ as usize;
/// Where a page's data starts: right after its header.
pub(crate) const DATA_START: usize = std::mem::offset_of!(pg_sys::PageHeaderData, pd_linp);
/// Bytes of data a page holds.
pub(crate) const CAPACITY: usize = BLCKSZ - DATA_START - stamp::SIZE;

/// A buffer of the index, pinned, and locked as asked (unless it is local: Postgres locks no
/// local buffer); released (unlocked, unpinned) when dropped, also while unwinding an ERROR.
pub(crate) struct Buf {
    pub(crate) buf: pg_sys::Buffer,
}

/// The content lock a `Buf` takes: always one, since its drop releases one.
#[derive(Clone, Copy)]
pub(crate) enum Lock {
    Share,
    Exclusive,
}

impl Buf {
    /// Block `block` of `rel`'s main fork, read and locked as `lock` says.
    pub(crate) fn read(rel: pg_sys::Relation, block: pg_sys::BlockNumber, lock: Lock) -> Buf {
        let mode = match lock {
            Lock::Share => pg_sys::BUFFER_LOCK_SHARE,
            Lock::Exclusive => pg_sys::BUFFER_LOCK_EXCLUSIVE,
        };
        // SAFETY: a block of an open relation; Postgres errors (not UB) on a block past its end.
        unsafe {
            let buf = pg_sys::ReadBufferExtended(rel, pg_sys::ForkNumber::MAIN_FORKNUM, block, pg_sys::ReadBufferMode::RBM_NORMAL, std::ptr::null_mut());
            pg_sys::LockBuffer(buf, mode as i32);
            Buf { buf }
        }
    }

    /// Block `block`, zeroed and locked exclusively, for writing a whole new page.
    pub(crate) fn zeroed(rel: pg_sys::Relation, block: pg_sys::BlockNumber, strategy: pg_sys::BufferAccessStrategy) -> Buf {
        // SAFETY: RBM_ZERO_AND_LOCK hands back the page zeroed and exclusively locked.
        unsafe {
            let buf = pg_sys::ReadBufferExtended(rel, pg_sys::ForkNumber::MAIN_FORKNUM, block, pg_sys::ReadBufferMode::RBM_ZERO_AND_LOCK, strategy);
            Buf { buf }
        }
    }

    pub(crate) fn page(&self) -> *mut u8 {
        // SAFETY: a pinned buffer's page.
        unsafe { pg_sys::BufferGetPage(self.buf).cast() }
    }
}

impl Drop for Buf {
    fn drop(&mut self) {
        // A shared buffer's content lock holds interrupts off (LWLockAcquire), so a count of 0
        // here means a Postgres ERROR's errfinish zeroed it before its longjmp, and Rust is
        // unwinding past this frame: they are held once more, as LWLockReleaseAll does, for the
        // release's RESUME_INTERRUPTS to undo (t/058). A Rust raise leaves the count alone. A
        // local buffer (BufferIsLocal: a temporary index's) is never locked and its release
        // resumes nothing, so it takes no hold.
        // SAFETY: we hold a pin, and the lock unless the buffer is local; this backend's counter.
        unsafe {
            if self.buf > 0 && pg_sys::InterruptHoldoffCount == 0 {
                pg_sys::InterruptHoldoffCount += 1;
            }
            pg_sys::UnlockReleaseBuffer(self.buf)
        }
    }
}

/// Lays out a new page at `page`: the header, `data` below `pd_lower`, and `stamp`.
pub(crate) unsafe fn format_page(page: *mut u8, data: &[u8], stamp: stamp::Stamp) {
    assert!(data.len() <= CAPACITY);
    // SAFETY: `page` is a whole page we may write.
    unsafe {
        pg_sys::PageInit(page.cast(), BLCKSZ, stamp::SIZE);
        std::ptr::copy_nonoverlapping(data.as_ptr(), page.add(DATA_START), data.len());
        (*page.cast::<pg_sys::PageHeaderData>()).pd_lower = (DATA_START + data.len()) as u16;
        stamp::put(page, stamp);
    }
}

/// The data of a formatted page: from its header to `pd_lower`.
pub(crate) unsafe fn page_data<'a>(page: *const u8) -> &'a [u8] {
    // SAFETY: a page laid out by `format_page`; pd_lower is checked against the page.
    unsafe {
        let lower = ((*page.cast::<pg_sys::PageHeaderData>()).pd_lower as usize).clamp(DATA_START, BLCKSZ - stamp::SIZE);
        std::slice::from_raw_parts(page.add(DATA_START), lower - DATA_START)
    }
}

/// Runs `f` as a critical section (no ERROR may escape it: it would be a PANIC).
pub(crate) unsafe fn critical<T>(f: impl FnOnce() -> T) -> T {
    // SAFETY: START_CRIT_SECTION / END_CRIT_SECTION.
    unsafe {
        pg_sys::CritSectionCount += 1;
        let r = f();
        pg_sys::CritSectionCount -= 1;
        r
    }
}

/// Whether changes to `rel` are WAL-logged: Postgres's RelationNeedsWAL, which Generic WAL goes
/// by too. Not for unlogged or temporary relations, and not, at wal_level = minimal, for one
/// created (or given a new file) in this transaction: that one is synced or logged whole at
/// commit, and a page image logged before then would be replayed over it after a crash.
pub(crate) fn needs_wal(rel: &pgrx::PgRelation) -> bool {
    // SAFETY: an open relation's catalog row and relcache entry, and a GUC.
    unsafe {
        let r = rel.as_ptr();
        let new_file = (*r).rd_createSubid != pg_sys::InvalidSubTransactionId || (*r).rd_firstRelfilelocatorSubid != pg_sys::InvalidSubTransactionId;
        (*(*r).rd_rel).relpersistence == pg_sys::RELPERSISTENCE_PERMANENT as std::ffi::c_char && (pg_sys::wal_level >= pg_sys::WalLevel::WAL_LEVEL_REPLICA as i32 || !new_file)
    }
}
