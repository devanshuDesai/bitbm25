//! Row ids: a heap tuple's ctid `(block u32, offset u16)` as the engine's u64 id,
//! `block << 16 | offset` (spec "Row ids"). Id order is heap order, so ties go to the lower ctid
//! and ids sorted are heap reads in order. A heap page is the ids `page_ids(block)`.

use std::ops::RangeInclusive;

use pgrx::pg_sys;

pub(crate) fn pack(tid: pg_sys::ItemPointerData) -> u64 {
    let (block, offset) = pgrx::itemptr::item_pointer_get_both(tid);
    (block as u64) << 16 | offset as u64
}

pub(crate) fn unpack(id: u64) -> pg_sys::ItemPointerData {
    let block = (id >> 16) as u32;
    pg_sys::ItemPointerData { ip_blkid: pg_sys::BlockIdData { bi_hi: (block >> 16) as u16, bi_lo: block as u16 }, ip_posid: id as u16 }
}

/// The ids of every tuple a heap page can hold.
pub(crate) fn page_ids(block: pg_sys::BlockNumber) -> RangeInclusive<u64> {
    (block as u64) << 16..=(block as u64) << 16 | 0xFFFF
}

/// A packed row id as its ctid's text, `(block,offset)`.
pub(crate) fn ctid_text(id: u64) -> String {
    format!("({},{})", id >> 16, id & 0xFFFF)
}
