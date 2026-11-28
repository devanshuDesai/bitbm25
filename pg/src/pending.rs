//! The pending list (spec "Inserts and the pending list"): the rows inserted since the last flush,
//! as `(ctid, text length, text, CRC32)` entries appended to a list of pages. The metapage holds
//! its head (where the unflushed entries start) and tail (where the next goes).
//!
//! An entry never spans pages. A text too long for one page is written first as a chain of its own
//! (kind `Overflow`, claimed like any chain), and its entry holds the chain's reference. Either
//! way the entry is linked in with one Generic WAL record, under the metapage's exclusive lock.
//!
//! Pending pages are one endless chain: chain id 0 (the metapage hands out ids from 1), ordinals
//! counting up from the index's build.

use std::io::Write;

use pgrx::prelude::*;
use pgrx::PgRelation;

use crate::ids::pack;
use crate::page::alloc::{claim, extend, free_now, hold_for_pending, Claim};
use crate::page::chain::{read_chain, stamp_mismatch_error, ChainRef, ChainWriter, ReadError};
use crate::page::manifest::{structure_lock, swap, Delta, Flushed, SegmentEntry, StructureGuard};
use crate::page::meta::{self, new_chain_id, read_meta, PendingPos, PendingRef};
use crate::page::stamp::{self, Kind, Stamp};
use crate::page::{format_page, page_data, Buf, CAPACITY, DATA_START};

const PENDING_CHAIN: u64 = 0;
/// An entry's start: the row's id, then its text's length (with `OVERFLOW` set when the text is in
/// a chain of its own).
const HEAD: usize = 12;
const OVERFLOW: u32 = 1 << 31;
/// What follows the head of an overflow entry: the chain's first page, id and pages, and the
/// text's CRC32.
const OVERFLOW_REF: usize = 20;
/// The longest text stored in its entry: one that fits an empty page.
const INLINE_MAX: usize = CAPACITY - HEAD - 4;

/// Appends the row at `tid` with this text (detoasted, so a flush never needs the heap tuple).
/// Returns the list as the append left it.
pub(crate) fn append(index: &PgRelation, tid: pg_sys::ItemPointerData, text: &str) -> PendingRef {
    let mut entry = Vec::with_capacity(HEAD + text.len().min(INLINE_MAX) + 4);
    entry.extend_from_slice(&pack(tid).to_le_bytes());
    let mut overflow = None;
    if text.len() <= INLINE_MAX {
        entry.extend_from_slice(&(text.len() as u32).to_le_bytes());
        entry.extend_from_slice(text.as_bytes());
    } else {
        let (chain, crc, claimed) = write_overflow(index, text.as_bytes());
        entry.extend_from_slice(&(text.len() as u32 | OVERFLOW).to_le_bytes());
        entry.extend_from_slice(&chain.first.to_le_bytes());
        entry.extend_from_slice(&chain.chain_id.to_le_bytes());
        entry.extend_from_slice(&chain.pages.to_le_bytes());
        entry.extend_from_slice(&crc.to_le_bytes());
        overflow = Some(claimed);
        crate::inject::injection_point(c"bitbm25-overflow-after-write");
    }
    entry.extend_from_slice(&crc32fast::hash(&entry).to_le_bytes());
    link(index, &entry, text.len() as u64, overflow)
}

/// `text` as a new chain on exactly the pages it needs, claimed under this transaction.
fn write_overflow(index: &PgRelation, text: &[u8]) -> (ChainRef, u32, Claim) {
    write_chain(index, Kind::Overflow, text, || ())
}

/// `bytes` as a new chain of `kind` on exactly the pages they need, claimed under this
/// transaction; `claimed` runs once the claim is recorded, before any page is written.
fn write_chain(index: &PgRelation, kind: Kind, bytes: &[u8], claimed: impl FnOnce()) -> (ChainRef, u32, Claim) {
    let id = new_chain_id(index);
    let c = claim(index, bytes.len().div_ceil(CAPACITY).max(1) as u32);
    claimed();
    let mut w = ChainWriter::with_pages(index, kind, id, c.pages.clone());
    w.write_all(bytes).expect("writing pages");
    let (chain, crc, _) = w.finish().expect("writing pages");
    (chain, crc, c)
}

/// Links `entry` in at the tail: on the tail page if it fits there, else on a new page that
/// becomes the tail (a free page, or a new block). One WAL record for the metapage, the tail page
/// and the new one; an overflow chain's pages pass from their writer's claim to the list with it.
fn link(index: &PgRelation, entry: &[u8], text_bytes: u64, overflow: Option<Claim>) -> PendingRef {
    let rel = index.as_ptr();
    let meta_buf = Buf::read(rel, 0, pg_sys::BUFFER_LOCK_EXCLUSIVE);
    // SAFETY: the metapage and the list's tail, locked exclusively in that order (every appender's
    // order) and changed through Generic WAL's copies. Everything that can raise an error (reading
    // the manifest, extending the file, a full metapage) happens before the record is started.
    unsafe {
        let mut m = meta::get(meta_buf.page());
        let tail = m.pending.tail;
        let old = (tail.block != 0).then(|| Buf::read(rel, tail.block, pg_sys::BUFFER_LOCK_EXCLUSIVE));
        let fits = old.is_some() && tail.offset as usize + entry.len() <= CAPACITY;
        let new = (!fits).then(|| {
            // a free page, unless noting it would crowd the metapage: then a new block, which
            // needs no note (the manifest doesn't list it free)
            if let Some(&free) = free_now(index, &m, 1).first() {
                let mut held = m.clone();
                hold_for_pending(&mut held, &[free], None);
                if meta::has_room(&held) {
                    m = held;
                    return free;
                }
            }
            extend(index, 1)[0]
        });
        if let Some(c) = &overflow {
            hold_for_pending(&mut m, &c.pages, Some(c.owner));
        }
        let p = &mut m.pending;
        (p.rows, p.bytes) = (p.rows + 1, p.bytes + text_bytes);
        match new {
            None => p.tail.offset += entry.len() as u16,
            Some(block) => {
                p.tail = PendingPos { block, ordinal: if old.is_some() { tail.ordinal.wrapping_add(1) } else { 0 }, offset: entry.len() as u16 };
                if old.is_none() {
                    p.head = PendingPos { offset: 0, ..p.tail };
                }
            }
        }
        let (after, new_tail) = (*p, p.tail);
        let bytes = meta::bytes_of(&m);
        let new_buf = new.map(|block| Buf::zeroed(rel, block, std::ptr::null_mut()));

        let state = pg_sys::GenericXLogStart(rel);
        meta::put(pg_sys::GenericXLogRegisterBuffer(state, meta_buf.buf, 0).cast(), &bytes);
        let old_page = old.as_ref().map(|b| pg_sys::GenericXLogRegisterBuffer(state, b.buf, 0).cast::<u8>());
        match &new_buf {
            None => {
                let page = old_page.expect("an entry fits only a tail page");
                std::ptr::copy_nonoverlapping(entry.as_ptr(), page.add(DATA_START + tail.offset as usize), entry.len());
                (*page.cast::<pg_sys::PageHeaderData>()).pd_lower = (DATA_START + new_tail.offset as usize) as u16;
            }
            Some(b) => {
                let page = pg_sys::GenericXLogRegisterBuffer(state, b.buf, pg_sys::GENERIC_XLOG_FULL_IMAGE as i32).cast::<u8>();
                format_page(page, entry, Stamp::new(Kind::Pending, PENDING_CHAIN, new_tail.ordinal, pg_sys::InvalidBlockNumber));
                if let Some(page) = old_page {
                    let mut s = stamp::get(page);
                    s.next = new_tail.block;
                    stamp::put(page, s);
                }
            }
        }
        pg_sys::GenericXLogFinish(state);
        after
    }
}

fn corrupt(index: &PgRelation, detail: String) -> ! {
    ereport!(ERROR, PgSqlErrorCode::ERRCODE_DATA_CORRUPTED, format!("bitbm25 index {}: the pending list is corrupt", index.name()), detail);
    unreachable!()
}

/// TIN's row threshold for a flush; the byte threshold is the index's `max_mutable_segment_size`.
const FLUSH_ROWS: u64 = 16_384;

/// Flushes the list if `pending` (what an append just left) is over a threshold and the structure
/// lock is free. Over four times a threshold the inserter waits for the lock instead: backpressure.
/// The caller holds no buffer lock (lock order: the structure lock, then buffers).
pub(crate) fn maybe_flush(index: &PgRelation, pending: &PendingRef) {
    let bytes = crate::options::flush_bytes(index);
    let over = |p: &PendingRef, times: u64| p.bytes > bytes * times || p.rows > FLUSH_ROWS * times;
    if !over(pending, 1) {
        return;
    }
    let Some(guard) = structure_lock(index, over(pending, 4)) else { return };
    // whoever held the lock may have flushed already
    if over(&read_meta(index).pending, 1) {
        flush_all(index, &guard);
    }
}

/// Flushes every entry up to the tail as it is now: a segment built from them and written to its
/// own chain, then one manifest swap that adds it and moves the list's head past them (spec
/// "Flushing"). Entries appended meanwhile stay pending. The caller holds the structure lock.
pub(crate) fn flush_all(index: &PgRelation, _guard: &StructureGuard) {
    fn raise<T>(e: std::io::Error) -> T {
        crate::errors::raise(e, crate::errors::Context::Other)
    }
    let p = read_meta(index).pending;
    if p.head == p.tail {
        return;
    }
    let s = scan(index, &p);
    let options = crate::build::options_for(&crate::options::from_relation(index));
    let mut b = bitbm25::Builder::new(options).unwrap_or_else(raise).interrupt(crate::errors::engine_interrupt);
    for (id, text) in &s.rows {
        b.add(*id, text).unwrap_or_else(raise);
    }
    let mut bytes = Vec::new();
    let info = b.write_to(&mut bytes).unwrap_or_else(raise);
    let (chain, crc, claimed) = write_chain(index, Kind::Segment, &bytes, || crate::inject::injection_point(c"bitbm25-flush-after-claim"));
    crate::inject::injection_point(c"bitbm25-flush-after-write");
    let seg = SegmentEntry { chain, rows: info.rows, format_version: info.format_version, exclusion: None, excluded: 0, exclusion_crc: 0, header_crc: crc };
    let flushed = Flushed { head: p.tail, rows: s.rows.len() as u64, bytes: s.rows.iter().map(|r| r.1.len() as u64).sum(), pages: s.pages, overflow: s.overflow };
    swap(index, Delta::AddSegment { seg, flushed: Some(flushed), claims: vec![claimed] });
}

/// The entries between `r`'s head and tail, in list order, with every page's stamp and every
/// entry's CRC checked. Entries appended after `r` was read are not looked at.
pub(crate) fn read_pending(index: &PgRelation, r: &PendingRef) -> Vec<(u64, String)> {
    scan(index, r).rows
}

/// A stretch of the list: its entries, and the pages only it uses (the pending pages before its
/// tail's, and each long text's chain), which a flush of it retires.
struct Scanned {
    rows: Vec<(u64, String)>,
    pages: Vec<pg_sys::BlockNumber>,
    overflow: Vec<ChainRef>,
}

fn scan(index: &PgRelation, r: &PendingRef) -> Scanned {
    let (mut rows, mut pages, mut overflow) = (Vec::with_capacity(r.rows as usize), Vec::new(), Vec::new());
    let mut at = r.head;
    while at != r.tail {
        pgrx::check_for_interrupts();
        // the page's entries, copied out under its lock
        let (data, next) = {
            let b = Buf::read(index.as_ptr(), at.block, pg_sys::BUFFER_LOCK_SHARE);
            // SAFETY: the locked page; nothing from it is used before its stamp is checked.
            let found = unsafe { stamp::get(b.page()) };
            let expected = Stamp::new(Kind::Pending, PENDING_CHAIN, at.ordinal, found.next);
            if found != expected {
                stamp_mismatch_error(ReadError::StampMismatch { block: at.block, expected, found });
            }
            // SAFETY: as above.
            let all = unsafe { page_data(b.page()) };
            let end = if at.block == r.tail.block { r.tail.offset as usize } else { all.len() };
            match all.get(at.offset as usize..end) {
                Some(d) => (d.to_vec(), found.next),
                None => corrupt(index, format!("page {} holds {} bytes, not the {end} its list says", at.block, all.len())),
            }
        };
        let mut d = &data[..];
        while !d.is_empty() {
            let bad = |what: &str| corrupt(index, format!("page {}: {what}", at.block));
            let Some((head, rest)) = d.split_at_checked(HEAD) else { bad("an entry is cut short") };
            let id = u64::from_le_bytes(head[..8].try_into().unwrap());
            let len = u32::from_le_bytes(head[8..].try_into().unwrap());
            let stored = if len & OVERFLOW != 0 { OVERFLOW_REF } else { len as usize };
            let Some((body, rest)) = rest.split_at_checked(stored) else { bad("an entry is cut short") };
            let Some((crc, rest)) = rest.split_at_checked(4) else { bad("an entry is cut short") };
            if crc32fast::hash(&d[..HEAD + stored]) != u32::from_le_bytes(crc.try_into().unwrap()) {
                bad("an entry's bytes differ from what was written (CRC)");
            }
            let text = if len & OVERFLOW != 0 {
                let chain = ChainRef {
                    first: u32::from_le_bytes(body[..4].try_into().unwrap()),
                    chain_id: u64::from_le_bytes(body[4..12].try_into().unwrap()),
                    bytes: (len & !OVERFLOW) as u64,
                    pages: u32::from_le_bytes(body[12..16].try_into().unwrap()),
                };
                let text = read_chain(index, &chain, Kind::Overflow).unwrap_or_else(|e| stamp_mismatch_error(e));
                if crc32fast::hash(text.as_ref()) != u32::from_le_bytes(body[16..].try_into().unwrap()) {
                    bad("a long text's bytes differ from what was written (CRC)");
                }
                overflow.push(chain);
                std::str::from_utf8(text.as_ref()).map(str::to_owned)
            } else {
                std::str::from_utf8(body).map(str::to_owned)
            };
            rows.push((id, text.unwrap_or_else(|_| bad("a text is not UTF-8"))));
            d = rest;
        }
        if at.block == r.tail.block {
            break;
        }
        pages.push(at.block);
        at = PendingPos { block: next, ordinal: at.ordinal.wrapping_add(1), offset: 0 };
    }
    Scanned { rows, pages, overflow }
}
