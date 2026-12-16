//! A page's stamp, in its special space: what chain it belongs to and where. Readers check it under
//! the buffer lock before using a page's contents or following its link, so a page reused by a
//! newer index state is noticed instead of read (spec "Storage in index pages").

use pgrx::pg_sys;
#[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
use pgrx::PgRelation;

#[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
use super::Buf;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Kind {
    Meta = 1,
    Manifest = 2,
    Segment = 3,
    Exclusion = 4,
    Pending = 5,
    Overflow = 6,
    Schema = 7,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[repr(C)]
pub(crate) struct Stamp {
    pub(crate) kind: u8,
    _pad: [u8; 3],
    pub(crate) ordinal: u32, // its place in its chain, from 0
    pub(crate) chain_id: u64,
    pub(crate) next: pg_sys::BlockNumber, // the chain's next page, or InvalidBlockNumber
    _pad2: u32,
}

pub(crate) const SIZE: usize = std::mem::size_of::<Stamp>();
const _: () = assert!(SIZE == 24);

impl Stamp {
    pub(crate) fn new(kind: Kind, chain_id: u64, ordinal: u32, next: pg_sys::BlockNumber) -> Stamp {
        Stamp { kind: kind as u8, ordinal, chain_id, next, ..Default::default() }
    }
}

/// The stamp of a page; None unless its special space is exactly a stamp's (C11: never clamped).
pub(crate) unsafe fn get(page: *const u8) -> Option<Stamp> {
    // SAFETY: a whole page: its header, then pd_special checked before the stamp is read.
    unsafe {
        let special = (*page.cast::<pg_sys::PageHeaderData>()).pd_special as usize;
        (special == super::BLCKSZ - SIZE).then(|| page.add(special).cast::<Stamp>().read_unaligned())
    }
}

pub(crate) unsafe fn put(page: *mut u8, s: Stamp) {
    // SAFETY: a page laid out with a Stamp-sized special space.
    unsafe {
        let special = (*page.cast::<pg_sys::PageHeaderData>()).pd_special as usize;
        page.add(special).cast::<Stamp>().write_unaligned(s)
    }
}

/// The stamp of block `block` (test helper), unchecked: the caller names a block of the file.
#[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
pub(crate) fn read_stamp(rel: &PgRelation, block: pg_sys::BlockNumber) -> Option<Stamp> {
    let b = Buf::read(rel.as_ptr(), block, pg_sys::BUFFER_LOCK_SHARE);
    // SAFETY: a locked page.
    unsafe { get(b.page()) }
}

/// Overwrites block `block`'s stamp, WAL-logged (test helper).
#[cfg(any(test, feature = "pg_test"))]
pub(crate) fn write_stamp_for_test(rel: &PgRelation, block: pg_sys::BlockNumber, s: Stamp) {
    let b = Buf::read(rel.as_ptr(), block, pg_sys::BUFFER_LOCK_EXCLUSIVE);
    // SAFETY: an exclusively locked page, logged whole.
    unsafe {
        super::critical(|| {
            put(b.page(), s);
            pg_sys::MarkBufferDirty(b.buf);
            pg_sys::log_newpage_buffer(b.buf, true);
        })
    }
}
