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

use pgrx::prelude::*;
use pgrx::PgRelation;

use crate::descriptor::Descriptor;
use crate::ids::pack;
use crate::row::OwnedRow;
use crate::page::alloc::{extend, free_now, hold_for_pending, Claim};
use crate::page::chain::{read_chain, stamp_mismatch_error, write_exact, ChainRef, ReadError};
use crate::page::manifest::{structure_lock, structure_lock_waiting, swap, Delta, Flushed, SegmentEntry, StructureGuard};
use crate::page::meta::{self, read_meta, PendingPos, PendingRef};
use crate::page::stamp::{self, Kind, Stamp};
use crate::page::{format_page, page_data, Buf, CAPACITY, DATA_START};

const PENDING_CHAIN: u64 = 0;
/// An entry's start (format 2): the row's id, the descriptor identity it was written under (base
/// fingerprint, path count), then its body's length (with `OVERFLOW` set when the body is in a
/// chain of its own). The body is `OwnedRow::encode`'s.
const HEAD: usize = 24;
const OVERFLOW: u32 = 1 << 31;
/// What follows the head of an overflow entry: the chain's first page, id and pages, and the
/// body's CRC32.
const OVERFLOW_REF: usize = 20;
/// The longest body stored in its entry: one that fits an empty page.
const INLINE_MAX: usize = CAPACITY - HEAD - 4;

/// Appends the row at `tid` (converted, so a flush never needs the heap tuple), written under the
/// descriptor `schema`. An entry always fits one page: a body too long for its entry goes whole
/// into a chain of its own (ruling R7). Returns the list as the append left it.
pub(crate) fn append(index: &PgRelation, tid: pg_sys::ItemPointerData, row: &OwnedRow, schema: bitbm25::SchemaId) -> PendingRef {
    let mut body = Vec::new();
    row.encode(&mut body);
    let mut entry = Vec::with_capacity(HEAD + body.len().min(INLINE_MAX) + 4);
    entry.extend_from_slice(&pack(tid).to_le_bytes());
    entry.extend_from_slice(&schema.base.to_le_bytes());
    entry.extend_from_slice(&schema.paths.to_le_bytes());
    let mut overflow = None;
    if body.len() <= INLINE_MAX {
        entry.extend_from_slice(&(body.len() as u32).to_le_bytes());
        entry.extend_from_slice(&body);
    } else {
        let (chain, crc, claimed) = write_overflow(index, &body);
        entry.extend_from_slice(&(body.len() as u32 | OVERFLOW).to_le_bytes());
        entry.extend_from_slice(&chain.first.to_le_bytes());
        entry.extend_from_slice(&chain.chain_id.to_le_bytes());
        entry.extend_from_slice(&chain.pages.to_le_bytes());
        entry.extend_from_slice(&crc.to_le_bytes());
        overflow = Some(claimed);
        crate::inject::injection_point(c"bitbm25-overflow-after-write");
    }
    entry.extend_from_slice(&crc32fast::hash(&entry).to_le_bytes());
    link(index, &entry, body.len() as u64, overflow)
}

/// `text` as a new chain on exactly the pages it needs, claimed under this transaction.
fn write_overflow(index: &PgRelation, text: &[u8]) -> (ChainRef, u32, Claim) {
    write_exact(index, Kind::Overflow, text, || ())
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
            let free = free_now(index, &m, 1);
            if let Some(block) = free.pages().next() {
                let mut held = m.clone();
                hold_for_pending(&mut held, &free, None);
                if meta::has_room(&held) {
                    m = held;
                    return block;
                }
            }
            extend(index, &mut m, 1)[0]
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
    crate::diag::Diag::new("index-corrupted", PgSqlErrorCode::ERRCODE_DATA_CORRUPTED, format!("bitbm25 index {}: the pending list is corrupt", index.name()))
        .detail(detail)
        .hint("Run REINDEX INDEX on the index.")
        .raise()
}

/// The flushes this backend has published (`bitbm25.backend_flushes`).
pub(crate) static FLUSHES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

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
    let Some(guard) = (if over(pending, 4) { Some(structure_lock_waiting(index)) } else { structure_lock(index, false) }) else { return };
    // whoever held the lock may have flushed already
    if over(&read_meta(index).pending, 1) {
        #[cfg(feature = "measure")]
        let started = std::time::Instant::now();
        let dirs = flush_all(index, &guard);
        drop(guard);
        dirs.sync();
        #[cfg(feature = "measure")]
        crate::measure::flushed(started.elapsed());
    }
}

/// Flushes every entry up to the tail as it is now: a segment built from them and written to its
/// own chain, then one manifest swap that adds it and moves the list's head past them (spec
/// "Flushing"). With `partition_by`, one segment per key range the rows touch, in range order,
/// all added by that one swap (execution-scale spec §5). Each segment's cache file is written from
/// its bytes and installed before the swap, so no query builds it: written and synced as each
/// segment is (its bytes exist only here, under the lock: the list is claimed under it), the WAL of
/// their chain ids flushed once, all renamed into place just before the swap. Entries appended
/// meanwhile stay pending. The caller holds the structure lock, and syncs the files' directory
/// (the `DirSync` returned) once it has released it.
pub(crate) fn flush_all(index: &PgRelation, guard: &StructureGuard) -> crate::cache::DirSync {
    fn raise<T>(e: std::io::Error) -> T {
        crate::diag::raise_engine(e, crate::diag::EngineAt::Other)
    }
    assert_eq!(guard.rel().oid(), index.oid(), "the structure lock of the index flushed");
    let meta = read_meta(index);
    let p = meta.pending;
    if p.head == p.tail {
        return crate::cache::DirSync::none();
    }
    let s = scan(index, &p);
    let desc = crate::descriptor::read_descriptor(index, &meta);
    let rows = decode_rows(index, &desc, &s.rows);
    let bytes_flushed = s.rows.iter().map(|r| r.2.len() as u64).sum();
    // the rows of each key range (one range without partition_by)
    let key_cols = desc.key_columns();
    let mut ranges: std::collections::BTreeMap<u16, Vec<&(u64, bitbm25::SchemaId, OwnedRow)>> = std::collections::BTreeMap::new();
    if key_cols.is_empty() {
        ranges.insert(0, rows.iter().collect());
    } else {
        for r in &rows {
            ranges.entry(desc.range_of_row(&key_cols, &r.2.values)).or_default().push(r);
        }
    }
    let (mut segs, mut claims, mut drafts) = (Vec::with_capacity(ranges.len()), Vec::with_capacity(ranges.len()), Vec::with_capacity(ranges.len()));
    for range in ranges.into_values() {
        let mut b = desc.builder();
        for (id, _, row) in range {
            row.add_to(&mut b, *id).unwrap_or_else(raise);
        }
        let mut bytes = Vec::new();
        let info = b.write_to(&mut bytes).unwrap_or_else(raise);
        let (chain, crc, claimed) = write_exact(index, Kind::Segment, &bytes, || crate::inject::injection_point(c"bitbm25-flush-after-claim"));
        crate::inject::injection_point(c"bitbm25-flush-after-write");
        let entry = SegmentEntry { chain, rows: info.rows, format_version: info.format_version, exclusion: None, excluded: 0, exclusion_crc: 0, header_crc: crc, pages: claimed.pages.clone() };
        drafts.push(crate::cache::Draft::bytes(index, &bytes));
        segs.push(entry);
        claims.push(claimed);
    }
    let wal = crate::cache::flush_wal(index);
    let installed = crate::cache::install(guard, &wal, segs.iter().zip(drafts));
    crate::inject::injection_point(c"bitbm25-flush-ranges-before-swap");
    let flushed = Flushed { head: p.tail, rows: s.rows.len() as u64, bytes: bytes_flushed, pages: s.pages, overflow: s.overflow };
    swap(index, Delta::AddSegments { segs, flushed: Some(flushed), claims });
    FLUSHES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    installed.published()
}

/// The entries' rows, decoded under the current descriptor (an entry written under fewer jsonb
/// paths reads NULL past them; one of another base fingerprint needs REINDEX).
fn decode_rows(index: &PgRelation, desc: &Descriptor, raw: &[(u64, bitbm25::SchemaId, Vec<u8>)]) -> Vec<(u64, bitbm25::SchemaId, OwnedRow)> {
    let base = desc.id().base;
    raw.iter()
        .map(|(id, schema, body)| {
            if schema.base != base {
                crate::view::reindex_needed();
            }
            if schema.paths as usize > desc.paths.len() {
                corrupt(index, format!("an entry names {} jsonb paths, the descriptor {}", schema.paths, desc.paths.len()));
            }
            let row = OwnedRow::decode(desc, body).unwrap_or_else(|| corrupt(index, "an entry's row doesn't decode".into()));
            (*id, *schema, row)
        })
        .collect()
}

/// The entries between `r`'s head and tail, in list order, with every page's stamp and every
/// entry's CRC checked, decoded. Entries appended after `r` was read are not looked at.
pub(crate) fn read_pending(index: &PgRelation, r: &PendingRef) -> Vec<(u64, bitbm25::SchemaId, OwnedRow)> {
    let desc = crate::descriptor::read_descriptor(index, &read_meta(index));
    decode_rows(index, &desc, &scan(index, r).rows)
}

/// The entries between `r`'s head and tail decoded under `desc` (a parallel scan's leader's), not
/// the current metapage's: a descriptor published since (a new jsonb path) names no path these
/// entries use, all appended before the leader read the list.
pub(crate) fn read_pending_under(index: &PgRelation, r: &PendingRef, desc: &crate::descriptor::Descriptor) -> Vec<(u64, bitbm25::SchemaId, OwnedRow)> {
    decode_rows(index, desc, &scan(index, r).rows)
}

/// The overflow chains of the entries between `r`'s head and tail (tests).
#[cfg(any(test, feature = "pg_test"))]
pub(crate) fn overflow_chains(index: &PgRelation, r: &PendingRef) -> Vec<ChainRef> {
    scan(index, r).overflow
}

/// Every page the list between `r`'s head and tail is on: its own pages, the tail's too, and each
/// long text's chain.
pub(crate) fn pages(index: &PgRelation, r: &PendingRef) -> Vec<pg_sys::BlockNumber> {
    let s = scan(index, r);
    let mut pages = s.pages;
    pages.extend((r.tail.block != 0).then_some(r.tail.block));
    pages.extend(s.overflow.iter().flat_map(|c| crate::page::manifest::chain_pages(index, c, Kind::Overflow)));
    pages
}

/// The row of each entry between `r`'s head and tail, in list order (`measure_pending_ids`).
#[cfg(feature = "measure")]
pub(crate) fn tids(index: &PgRelation, r: &PendingRef) -> Vec<u64> {
    scan(index, r).rows.into_iter().map(|(id, _, _)| id).collect()
}

/// A stretch of the list: its entries, and the pages only it uses (the pending pages before its
/// tail's, and each long text's chain), which a flush of it retires.
struct Scanned {
    rows: Vec<(u64, bitbm25::SchemaId, Vec<u8>)>,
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
            let schema = bitbm25::SchemaId { base: u64::from_le_bytes(head[8..16].try_into().unwrap()), paths: u32::from_le_bytes(head[16..20].try_into().unwrap()) };
            let len = u32::from_le_bytes(head[20..].try_into().unwrap());
            let stored = if len & OVERFLOW != 0 { OVERFLOW_REF } else { len as usize };
            let Some((body, rest)) = rest.split_at_checked(stored) else { bad("an entry is cut short") };
            let Some((crc, rest)) = rest.split_at_checked(4) else { bad("an entry is cut short") };
            if crc32fast::hash(&d[..HEAD + stored]) != u32::from_le_bytes(crc.try_into().unwrap()) {
                bad("an entry's bytes differ from what was written (CRC)");
            }
            let body = if len & OVERFLOW != 0 {
                let chain = ChainRef {
                    first: u32::from_le_bytes(body[..4].try_into().unwrap()),
                    chain_id: u64::from_le_bytes(body[4..12].try_into().unwrap()),
                    bytes: (len & !OVERFLOW) as u64,
                    pages: u32::from_le_bytes(body[12..16].try_into().unwrap()),
                };
                let long = read_chain(index, &chain, Kind::Overflow).unwrap_or_else(|e| stamp_mismatch_error(e));
                if crc32fast::hash(long.as_ref()) != u32::from_le_bytes(body[16..].try_into().unwrap()) {
                    bad("a long entry's bytes differ from what was written (CRC)");
                }
                overflow.push(chain);
                long.as_ref().to_vec()
            } else {
                body.to_vec()
            };
            rows.push((id, schema, body));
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
