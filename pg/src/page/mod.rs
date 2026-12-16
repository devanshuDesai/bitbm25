//! Index pages (spec "Storage in index pages"): every page carries a stamp in its special space,
//! data lies between the page header and `pd_lower`, and the index's data is chains of pages.

pub(crate) mod alloc;
pub(crate) mod chain;
pub(crate) mod manifest;
pub(crate) mod meta;
pub(crate) mod stamp;
#[cfg(any(test, feature = "pg_test"))]
mod tests;

use pgrx::pg_sys;

pub(crate) const BLCKSZ: usize = pg_sys::BLCKSZ as usize;
/// Where a page's data starts: right after its header.
pub(crate) const DATA_START: usize = std::mem::offset_of!(pg_sys::PageHeaderData, pd_linp);
/// Bytes of data a page holds.
pub(crate) const CAPACITY: usize = BLCKSZ - DATA_START - stamp::SIZE;

/// A buffer of the index, pinned, and locked as asked; released (unlocked, unpinned) when dropped.
pub(crate) struct Buf {
    pub(crate) buf: pg_sys::Buffer,
}

impl Buf {
    /// Block `block` of `rel`'s main fork, read and locked (`pg_sys::BUFFER_LOCK_SHARE` or `_EXCLUSIVE`).
    pub(crate) fn read(rel: pg_sys::Relation, block: pg_sys::BlockNumber, lock: u32) -> Buf {
        // SAFETY: a block of an open relation; Postgres errors (not UB) on a block past its end.
        unsafe {
            let buf = pg_sys::ReadBufferExtended(rel, pg_sys::ForkNumber::MAIN_FORKNUM, block, pg_sys::ReadBufferMode::RBM_NORMAL, std::ptr::null_mut());
            pg_sys::LockBuffer(buf, lock as i32);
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
        // SAFETY: we hold a pin and a lock on it.
        unsafe { pg_sys::UnlockReleaseBuffer(self.buf) }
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

/// Where every block of `rel` is: (in its structures, i.e. metapage, manifest, segments, exclusions
/// and pending list; free; retired; claimed by a writer and not in use; none of those). Panics if a
/// block is in two structures, or in one and free (`bitbm25.test_page_accounting`, and measurement
/// builds' `measure_page_accounting`).
#[cfg(any(test, feature = "pg_test", feature = "injection_points", feature = "measure"))]
pub(crate) fn accounting(rel: &pgrx::PgRelation) -> (i64, i64, i64, i64, i64) {
    use crate::page::manifest::chain_pages;
    use crate::page::stamp::Kind;
    let meta = crate::page::meta::read_meta(rel);
    let m = crate::page::manifest::read_manifest(rel, &meta);
    // SAFETY: an open relation's main fork.
    let blocks = unsafe { pg_sys::RelationGetNumberOfBlocksInFork(rel.as_ptr(), pg_sys::ForkNumber::MAIN_FORKNUM) } as usize;
    const REACHABLE: u8 = 1;
    const FREE: u8 = 2;
    const RETIRED: u8 = 4;
    const CLAIMED: u8 = 8;
    let mut state = vec![0u8; blocks];
    let mut mark = |p: u32, what: u8| {
        let s = state.get_mut(p as usize).unwrap_or_else(|| panic!("block {p} is past the file's {blocks} blocks"));
        assert!(what != REACHABLE || *s & REACHABLE == 0, "block {p} is in two structures");
        *s |= what;
    };
    mark(0, REACHABLE);
    let mut chains = vec![(meta.manifest, Kind::Manifest), (meta.schema, Kind::Schema)];
    chains.extend(m.segments.iter().flat_map(|s| [Some((s.chain, Kind::Segment)), s.exclusion.map(|e| (e, Kind::Exclusion))]).flatten());
    for (chain, kind) in chains.into_iter().filter(|c| c.0.pages > 0) {
        chain_pages(rel, &chain, kind).into_iter().for_each(|p| mark(p, REACHABLE));
    }
    crate::pending::pages(rel, &meta.pending).into_iter().for_each(|p| mark(p, REACHABLE));
    m.free.pages().for_each(|p| mark(p, FREE));
    m.retired.iter().flat_map(|r| r.pages.pages()).for_each(|p| mark(p, RETIRED));
    meta.in_flight.iter().flat_map(|c| c.pages.pages()).for_each(|p| mark(p, CLAIMED));
    let count = |f: &dyn Fn(u8) -> bool| state.iter().filter(|&&s| f(s)).count() as i64;
    for (p, &s) in state.iter().enumerate() {
        // (a free page a claim holds is the claim's; one the pending list took is in use)
        assert!(s & REACHABLE == 0 || s & RETIRED == 0, "block {p} is in use and retired");
        assert!(s & REACHABLE == 0 || s & FREE == 0 || s & CLAIMED != 0, "block {p} is in use and free");
        assert!(s & RETIRED == 0 || s & FREE == 0, "block {p} is retired and free");
    }
    // blocks past the recorded size were extended and never handed out: the next extension's
    let spare = (meta.blocks as usize..blocks).filter(|&p| state[p] == 0).count() as i64;
    (
        count(&|s| s & REACHABLE != 0),
        count(&|s| s & (REACHABLE | CLAIMED) == 0 && s & FREE != 0) + spare,
        count(&|s| s & RETIRED != 0),
        count(&|s| s & CLAIMED != 0 && s & REACHABLE == 0),
        count(&|s| s == 0) - spare,
    )
}
