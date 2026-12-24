//! The pending list (spec "Inserts and the pending list"): the rows inserted since the last flush,
//! as `(head, body, CRC32)` records appended to a list of pages. The metapage holds its head (where
//! the unflushed records start) and tail (where the next goes).
//!
//! A record never spans pages. A body too long for one page is written first as a chain of its own
//! (kind `Overflow`, claimed like any chain), and its record holds the chain's reference. Either
//! way the record is linked in with one Generic WAL record, under the metapage's exclusive lock.
//!
//! A record is raw (the converted row, `OwnedRow`'s body) or analyzed (write-path spec §4.1: the
//! row's analyzed section, then the same values half), marked by bit 31 of its head's path count.
//! Both read alike. `pending_analyzed` on writes analyzed records; off writes raw ones, except a
//! row whose length doesn't bound its positions (`append`; pg/README.md, "How it stores and
//! maintains the index").
//!
//! Pending pages are one endless chain: chain id 0 (the metapage hands out ids from 1), ordinals
//! counting up from the index's build.

use std::io;
use std::sync::Arc;

use pgrx::prelude::*;
use pgrx::PgRelation;

use crate::descriptor::{with_row_analyzer, Descriptor};
use crate::ids::{ctid_text, pack};
use crate::page::alloc::{extend, free_page, hold_for_pending, Claim, Runs};
use crate::page::blocks::{check_endpoints, check_tail, Walk};
use crate::page::chain::{read_chain, stamp_mismatch_error, write_exact, ChainRef, Mismatch, ReadError};
use crate::page::manifest::{structure_lock, structure_lock_polling, swap, Delta, Flushed, SegmentEntry, StructureGuard, Waiter};
use crate::page::meta::{self, read_meta, Meta, PendingPos, PendingRef};
use crate::page::stamp::{self, Kind, Stamp};
use crate::page::{format_page, page_data, Buf, Lock, BLCKSZ, CAPACITY, DATA_START};
use crate::row::OwnedRow;

#[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
mod testing;
#[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
pub(crate) use testing::*;

const PENDING_CHAIN: u64 = 0;
/// A record's start (format 2): the row's id, the descriptor identity it was written under (base
/// fingerprint, path count, with `ANALYZED_PATHS` set for an analyzed record), then its body's
/// length (with `OVERFLOW` set when the body is in a chain of its own).
const HEAD: usize = 24;
const OVERFLOW: u32 = 1 << 31;
/// Marks an analyzed record in its head's path count (§4.1): W0 reads it as more paths than its
/// descriptor holds, and refuses the record as corrupt.
const ANALYZED_PATHS: u32 = 1 << 31;
const _: () = assert!(crate::row::MAX_JSON_PATHS < ANALYZED_PATHS as usize);
/// The longest body a record holds: its length field's 31 bits.
pub(crate) const MAX_BODY: usize = (1 << 31) - 1;
/// What follows the head of an overflow record: the chain's first page, id and pages, and the
/// body's CRC32.
const OVERFLOW_REF: usize = 20;
/// The longest body stored in its record: one that fits an empty page.
const INLINE_MAX: usize = CAPACITY - HEAD - 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RecordKind {
    Raw,
    Analyzed,
}

/// A record's head: `parse` is the only reader of head bytes, `bytes` the only writer.
#[derive(Clone, Copy, Debug)]
struct Head {
    tid: u64,
    /// The paths without the analyzed flag.
    schema: bitbm25::SchemaId,
    kind: RecordKind,
    /// The body's length, without the overflow flag.
    len: u32,
    overflow: bool,
}

impl Head {
    fn parse(b: &[u8; HEAD]) -> Head {
        let word = |at: usize| u32::from_le_bytes(b[at..at + 4].try_into().expect("4 bytes"));
        let (paths, len) = (word(16), word(20));
        Head {
            tid: u64::from_le_bytes(b[..8].try_into().expect("8 bytes")),
            schema: bitbm25::SchemaId { base: u64::from_le_bytes(b[8..16].try_into().expect("8 bytes")), paths: paths & !ANALYZED_PATHS },
            kind: if paths & ANALYZED_PATHS != 0 { RecordKind::Analyzed } else { RecordKind::Raw },
            len: len & !OVERFLOW,
            overflow: len & OVERFLOW != 0,
        }
    }

    fn bytes(&self) -> [u8; HEAD] {
        let flag = |on: bool, bit: u32| if on { bit } else { 0 };
        let mut b = [0u8; HEAD];
        b[..8].copy_from_slice(&self.tid.to_le_bytes());
        b[8..16].copy_from_slice(&self.schema.base.to_le_bytes());
        b[16..20].copy_from_slice(&(self.schema.paths | flag(self.kind == RecordKind::Analyzed, ANALYZED_PATHS)).to_le_bytes());
        b[20..].copy_from_slice(&(self.len | flag(self.overflow, OVERFLOW)).to_le_bytes());
        b
    }

    /// The bytes the record holds after its head: the body, or an overflow chain's reference.
    fn stored(&self) -> usize {
        if self.overflow { OVERFLOW_REF } else { self.len as usize }
    }
}

/// A record's body, decoded and checked under the descriptor it is read with.
pub(crate) enum PendingBody {
    Raw(OwnedRow),
    /// The analyzed section (validated whole where it is read: `add_analyzed`, `check_sections`),
    /// the text fields it was written under, and its values half.
    Analyzed { section: Box<[u8]>, fields: usize, values: Vec<bitbm25::Value<'static>>, impure: Vec<u16> },
}

/// One pending row, as a flush or a full build takes it.
pub(crate) struct PendingRow {
    pub(crate) tid: u64,
    /// The descriptor identity the record was written under (its paths without the flag).
    #[allow(dead_code)] // read by the tests
    pub(crate) schema: bitbm25::SchemaId,
    pub(crate) body: PendingBody,
}

impl PendingRow {
    /// Its covered columns' values, NULL past its record's paths.
    pub(crate) fn values(&self) -> &[bitbm25::Value<'static>] {
        match &self.body {
            PendingBody::Raw(r) => &r.values,
            PendingBody::Analyzed { values, .. } => values,
        }
    }

    /// The row, for a raw record.
    #[cfg(any(test, feature = "pg_test"))]
    pub(crate) fn raw(&self) -> Option<&OwnedRow> {
        match &self.body {
            PendingBody::Raw(r) => Some(r),
            PendingBody::Analyzed { .. } => None,
        }
    }

    /// Adds the row to `b`: its impure columns marked, then `add_row` (raw) or `add_analyzed`.
    pub(crate) fn add_to(&self, b: &mut bitbm25::Builder) -> io::Result<()> {
        match &self.body {
            PendingBody::Raw(r) => r.add_to(b, self.tid),
            PendingBody::Analyzed { section, fields, values, impure } => {
                for &c in impure {
                    b.mark_impure(c);
                }
                b.add_analyzed(self.tid, *fields, section, values)
            }
        }
    }
}

/// The view's metapage as it was read (write-path R16): what every full build of the pending rows
/// decodes under. `blocks` bounds every walk; `began_in_recovery` is whether the reading began
/// during recovery (a parallel participant's is its leader's or its own).
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Capture {
    pub(crate) incarnation: u64,
    pub(crate) generation: u64,
    pub(crate) blocks: u32,
    pub(crate) began_in_recovery: bool,
}

impl Capture {
    /// The metapage and its capture.
    pub(crate) fn read(rel: &PgRelation) -> (Meta, Capture) {
        let meta = read_meta(rel);
        let capture = Capture::of(&meta);
        (meta, capture)
    }

    /// The capture of a metapage read: it began in recovery when the read did
    /// (`Meta::read_in_recovery`).
    pub(crate) fn of(meta: &Meta) -> Capture {
        Capture { incarnation: meta.incarnation, generation: meta.generation, blocks: meta.blocks, began_in_recovery: meta.read_in_recovery }
    }
}

/// The longest body a record may have: `MAX_BODY`, or in test builds `bitbm25.test_body_limit`.
fn body_limit() -> usize {
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
    {
        let n = crate::mutations::TEST_BODY_LIMIT.get();
        if n != 0 {
            crate::mutations::mark("bitbm25-mutation:test_body_limit");
            return n as usize;
        }
    }
    MAX_BODY
}

/// Refuses a body past the record's limit, before anything is written (write-path R23).
fn too_large(index: &PgRelation, tid: pg_sys::ItemPointerData, what: String) -> ! {
    crate::diag::Diag::new("pending-record-too-large", PgSqlErrorCode::ERRCODE_PROGRAM_LIMIT_EXCEEDED, format!("bitbm25 index {}: the row at {} takes more than one pending record holds", index.name(), ctid_text(pack(tid))))
        .detail(what)
        .hint("Shorten or split the row's text and covered values.")
        .raise()
}

/// The engine's refusal id of `e`, if it is one.
fn refusal(e: &io::Error) -> Option<&'static str> {
    match bitbm25::diagnostic(e) {
        Some(bitbm25::Diagnostic::Refused { id, .. }) => Some(id),
        _ => None,
    }
}

/// `row-positions-over-limit` for the row at `tid` (C16, ruling P1): refused at INSERT, or met in
/// a record stored before the limit was in force, which no build can take while the row is live.
fn positions_over_limit(index: &PgRelation, tid: u64, e: &io::Error) -> ! {
    let (code, _, hint) = crate::diag::engine_mapping("row-positions-over-limit", false);
    crate::diag::Diag::new("row-positions-over-limit", code, format!("bitbm25 index {}: the row at {} passes the position limits", index.name(), ctid_text(tid))).detail(e.to_string()).hint(hint).raise()
}

/// Raises the error an engine refusal of raw row `row` (at `tid`) is: past the position limits
/// (`check_row` decides, as `add_row` refuses) `row-positions-over-limit`, else the engine's own.
pub(crate) fn raise_raw_refusal(index: &PgRelation, desc: &Arc<Descriptor>, tid: u64, row: &OwnedRow, e: io::Error) -> ! {
    let checked = with_row_analyzer(desc, |a, scratch| row.with_texts(|t| a.check_row(scratch, t, &crate::diag::engine_interrupt)));
    match checked {
        Err(c) if refusal(&c) == Some("row-positions-over-limit") => positions_over_limit(index, tid, &c),
        _ => crate::diag::raise_engine(e, crate::diag::EngineAt::Other),
    }
}

/// Adds a pending row to `b`, raising what its refusal is: for a raw record, `raise_raw_refusal`;
/// for an analyzed one, `raise_analyzed`.
pub(crate) fn add_pending(index: &PgRelation, desc: &Arc<Descriptor>, b: &mut bitbm25::Builder, r: &PendingRow) {
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
    crate::mutations::arm_expansion();
    if let Err(e) = r.add_to(b) {
        match &r.body {
            PendingBody::Raw(row) => raise_raw_refusal(index, desc, r.tid, row, e),
            PendingBody::Analyzed { .. } => raise_analyzed(index, r.tid, e),
        }
    }
}

/// An analyzed record's expansion refused (I11): by kind, as the engine reports it. Out of
/// memory is PostgreSQL's own `out of memory` (53200), as a failed palloc is; an interrupt is
/// serviced (`raise_engine`: the pending cancel or timeout, 57014); anything else is the record's
/// bytes, which its writer checked whole: `index-corrupted` with the engine's message.
fn raise_analyzed(index: &PgRelation, tid: u64, e: io::Error) -> ! {
    match e.kind() {
        io::ErrorKind::OutOfMemory => crate::diag::out_of_memory(format!("bitbm25 index {}: expanding the analyzed record of the row at {}: {e}", index.name(), ctid_text(tid))),
        io::ErrorKind::Interrupted => crate::diag::raise_engine(e, crate::diag::EngineAt::Other),
        _ => corrupt(index, format!("the analyzed record of the row at {}: {e}", ctid_text(tid))),
    }
}

/// Why a row has no analyzed record: it would pass the record's limit (`too_large`'s detail), or
/// the engine refused its analysis.
enum NoRecord {
    TooLarge(String),
    Refused(io::Error),
}

thread_local! {
    /// The buffer a backend builds its records in (head, body, CRC): taken by an insert while it
    /// writes, then kept up to `ENTRY_KEPT` bytes, so a backend's records don't regrow one.
    static ENTRY: std::cell::Cell<Vec<u8>> = const { std::cell::Cell::new(Vec::new()) };
}

/// The most a backend's record buffer keeps between inserts.
const ENTRY_KEPT: usize = 256 << 10;

/// Starts an analyzed record in `buf`: room for its head, then for its section's length varint, at
/// most `slot` bytes (the varint of `limit`, which no section passes), after which the section
/// is written in place. Returns `slot`.
fn start_analyzed(buf: &mut Vec<u8>, limit: usize) -> usize {
    let slot = crate::row::varint_len(limit as u64);
    buf.clear();
    buf.resize(HEAD + slot, 0);
    slot
}

/// The section's room in a record body of at most `limit` bytes whose values half takes
/// `values_len`: the rest, less a byte for its length varint at least.
fn section_room(limit: usize, values_len: usize) -> usize {
    limit.saturating_sub(values_len + 1)
}

/// Ends the analyzed record whose section `buf` holds after `HEAD + slot` bytes
/// (`start_analyzed`): the section's length varint just before it, then the values half
/// (`values_len` bytes). Returns where the record (head, then body) starts in `buf`: the varint
/// takes `slot` bytes or fewer, and the head goes right before it. `TooLarge` if the body would pass
/// `limit`.
fn finish_analyzed(buf: &mut Vec<u8>, slot: usize, row: &OwnedRow, values_len: usize, limit: usize) -> Result<usize, NoRecord> {
    let section = buf.len() - HEAD - slot;
    let n = crate::row::varint_len(section as u64);
    let total = n + section + values_len;
    if total > limit {
        return Err(NoRecord::TooLarge(format!("Its record body takes {total} bytes of the {limit} it may hold.")));
    }
    let at = slot - n;
    crate::row::put_varint_into(&mut buf[at + HEAD..HEAD + slot], section as u64);
    buf.reserve(values_len + 4);
    let mut body = bitbm25::BoundedBuf::from_vec(std::mem::take(buf), at + HEAD + total);
    let r = row.encode_values(&mut body);
    *buf = body.into_inner();
    r.map(|()| at).map_err(NoRecord::Refused)
}

/// The row's analyzed record (write-path spec §4.1: the framed section, then the values half) in
/// `buf`, the section written in place (`start_analyzed`), within the room the values leave.
/// Returns where the record starts in `buf`.
fn analyzed_entry(a: &bitbm25::RowAnalyzer, scratch: &mut bitbm25::RowScratch, row: &OwnedRow, texts: &[Option<bitbm25::TextValue>], limit: usize, buf: &mut Vec<u8>) -> Result<usize, NoRecord> {
    let values_len = row.values_len();
    if values_len >= limit {
        return Err(NoRecord::TooLarge(format!("Its covered values take {values_len} bytes of the {limit} a record body holds.")));
    }
    let slot = start_analyzed(buf, limit);
    let mut out = bitbm25::BoundedBuf::from_vec(std::mem::take(buf), HEAD + slot + section_room(limit, values_len));
    let r = a.analyze_row(scratch, texts, &mut out, &crate::diag::engine_interrupt);
    *buf = out.into_inner();
    match r {
        Ok(()) => finish_analyzed(buf, slot, row, values_len, limit),
        Err(e) if refusal(&e) == Some("row-too-large") => Err(NoRecord::TooLarge(format!("Its analyzed terms and covered values take more than the {limit} bytes a record body holds."))),
        Err(e) => Err(NoRecord::Refused(e)),
    }
}

/// C16 for a raw row its text bytes don't bound: analyzed in full, each field once
/// (`analyze_or_check`), and stored as that analysis where its record can be written, `Some` of
/// where it starts in `buf`; else `None`, the row stored raw. Refused as `check_row` refuses.
fn checked_entry(a: &bitbm25::RowAnalyzer, scratch: &mut bitbm25::RowScratch, row: &OwnedRow, texts: &[Option<bitbm25::TextValue>], limit: usize, buf: &mut Vec<u8>) -> io::Result<Option<usize>> {
    let values_len = row.values_len();
    let slot = start_analyzed(buf, limit);
    let mut out = bitbm25::BoundedBuf::from_vec(std::mem::take(buf), HEAD + slot + section_room(limit, values_len));
    let kept = a.analyze_or_check(scratch, texts, &mut out, &crate::diag::engine_interrupt);
    *buf = out.into_inner();
    if !kept? {
        return Ok(None);
    }
    match finish_analyzed(buf, slot, row, values_len, limit) {
        Ok(at) => Ok(Some(at)),
        Err(NoRecord::TooLarge(_)) => Ok(None),
        Err(NoRecord::Refused(e)) => Err(e),
    }
}

/// The raw record of `row` (at `tid`; `OwnedRow`'s encoding) in `buf`, from its start. A row's body is
/// written in one pass, refused past `limit` as it is written, and only then measured. One whose texts
/// and values pass what a backend's buffer keeps is measured first: refused before it is copied, and the
/// buffer made at its size. (A smaller one can still grow the buffer, where the long lengths of its
/// texts and its fields' numbers take more than the room left for them.)
fn raw_entry(index: &PgRelation, tid: pg_sys::ItemPointerData, row: &OwnedRow, limit: usize, buf: &mut Vec<u8>) {
    buf.clear();
    buf.resize(HEAD, 0);
    let refuse = || -> ! { too_large(index, tid, format!("Its record body takes {} bytes of the {limit} it may hold.", row.encoded_len())) };
    let known = row.known_bytes();
    if known <= ENTRY_KEPT {
        buf.reserve(known + 64);
    } else {
        let len = row.encoded_len();
        if len > limit {
            refuse();
        }
        buf.reserve_exact(len + 4);
    }
    let mut body = bitbm25::BoundedBuf::from_vec(std::mem::take(buf), HEAD + limit);
    let encoded = row.encode_texts(&mut body).and_then(|()| row.encode_values(&mut body));
    match encoded {
        Ok(()) => *buf = body.into_inner(),
        Err(e) if refusal(&e) == Some("row-too-large") => refuse(),
        Err(e) => crate::diag::raise_engine(e, crate::diag::EngineAt::Other),
    }
}

/// Appends the row at `tid` (converted, so a flush never needs the heap tuple), written under
/// `desc`: analyzed when `analyzed`, else raw once its positions are known to be within the
/// engine's limits (C16). A raw row whose text bytes don't bound its positions within them is
/// analyzed in full to know, each field once, and stored as that analysis (an analyzed record, so
/// no flush or reader analyzes it again) unless a limit only analyzed records have, the body limit
/// among them, refuses it (`checked_entry`). The record is built whole against `body_limit()`, in
/// the backend's record buffer, before any overflow chain is claimed or any buffer locked. A record
/// always fits one page: a body too long for its record goes whole into a chain of its own (ruling
/// R7). Returns the list as the append left it.
pub(crate) fn append(index: &PgRelation, tid: pg_sys::ItemPointerData, row: &OwnedRow, desc: &Arc<Descriptor>, analyzed: bool) -> PendingRef {
    let limit = body_limit();
    let mut buf = ENTRY.take();
    let (kind, at) = if analyzed {
        match with_row_analyzer(desc, |a, scratch| row.with_texts(|t| analyzed_entry(a, scratch, row, t, limit, &mut buf))) {
            Ok(at) => (RecordKind::Analyzed, at),
            Err(NoRecord::TooLarge(what)) => too_large(index, tid, what),
            Err(NoRecord::Refused(e)) => crate::diag::raise_engine(e, crate::diag::EngineAt::Other),
        }
    } else {
        raw_entry(index, tid, row, limit, &mut buf);
        // C16's preflight: the text bytes bound the positions, else the row is analyzed in full,
        // and stored analyzed when it can be (b)
        let checked = with_row_analyzer(desc, |a, scratch| {
            row.with_texts(|t| {
                let (positions, spans) = bitbm25::row_limits();
                if a.position_bound(t).is_some_and(|bound| bound <= positions.min(spans)) {
                    return Ok((RecordKind::Raw, 0));
                }
                #[cfg(feature = "measure")]
                crate::measure::PREFLIGHT_CHECKED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                // (over the raw record, which is written again if the row stays raw)
                Ok(match checked_entry(a, scratch, row, t, limit, &mut buf)? {
                    Some(at) => (RecordKind::Analyzed, at),
                    None => {
                        raw_entry(index, tid, row, limit, &mut buf);
                        (RecordKind::Raw, 0)
                    }
                })
            })
        });
        match checked {
            Ok(entry) => entry,
            Err(e) if refusal(&e) == Some("row-positions-over-limit") => positions_over_limit(index, pack(tid), &e),
            Err(e) => crate::diag::raise_engine(e, crate::diag::EngineAt::Other),
        }
    };
    let pending = write_record(index, tid, desc, kind, &mut buf, at);
    buf.clear();
    buf.shrink_to(ENTRY_KEPT);
    ENTRY.set(buf);
    pending
}

/// Writes the record `buf[at..]` holds (`HEAD` bytes for its head, then its body) at the list's
/// tail: its head and CRC filled in, a body too long for one page first written to an overflow
/// chain, whose reference the record then holds.
fn write_record(index: &PgRelation, tid: pg_sys::ItemPointerData, desc: &Arc<Descriptor>, kind: RecordKind, buf: &mut Vec<u8>, at: usize) -> PendingRef {
    let len = buf.len() - at - HEAD;
    let overflow = len > INLINE_MAX;
    let head = Head { tid: pack(tid), schema: desc.id(), kind, len: len as u32, overflow };
    let mut claimed = None;
    if overflow {
        let (chain, crc, claim) = write_overflow(index, &buf[at + HEAD..]);
        buf.truncate(at + HEAD);
        buf.extend_from_slice(&chain.first.to_le_bytes());
        buf.extend_from_slice(&chain.chain_id.to_le_bytes());
        buf.extend_from_slice(&chain.pages.to_le_bytes());
        buf.extend_from_slice(&crc.to_le_bytes());
        claimed = Some(claim);
        crate::inject::injection_point(c"bitbm25-overflow-after-write");
    }
    buf[at..at + HEAD].copy_from_slice(&head.bytes());
    let crc = crc32fast::hash(&buf[at..]);
    buf.extend_from_slice(&crc.to_le_bytes());
    link(index, &buf[at..], len as u64, claimed)
}

/// `text` as a new chain on exactly the pages it needs, claimed under this transaction.
fn write_overflow(index: &PgRelation, text: &[u8]) -> (ChainRef, u32, Claim) {
    #[cfg(feature = "measure")]
    let _append = crate::measure::Claimant::Append.enter();
    write_exact(index, Kind::Overflow, text, || ())
}

/// Links `entry` in at the tail: on the tail page if it fits there, else on a new page that
/// becomes the tail (a free page, or a new block). One WAL record for the metapage, the tail page
/// and the new one; an overflow chain's pages pass from their writer's claim to the list with it.
///
/// The metapage's endpoints are checked first, then where the record goes is decided from the
/// metapage alone (a free page found, `alloc::free_page`, or the file extended, while only the
/// metapage is locked), and only then is the tail page locked and checked (C11: `check_tail`):
/// nothing is written to a page that isn't the list's tail as the metapage describes it.
///
/// A record that fits the tail reads no file size. One that needs a new page first checks that the
/// file reaches the metapage's `blocks` (a crash or a standby's promotion can leave it shorter:
/// extensions aren't WAL-logged); if not, it releases the metapage, repairs the file as a claim
/// does (`alloc::repair`), and starts again, so no hold of the metapage repairs.
fn link(index: &PgRelation, entry: &[u8], text_bytes: u64, overflow: Option<Claim>) -> PendingRef {
    #[cfg(feature = "measure")]
    let _append = crate::measure::Claimant::Append.enter();
    loop {
        if let Some(r) = link_once(index, entry, text_bytes, &overflow) {
            return r;
        }
        crate::page::alloc::repair(index, &|| {
            pgrx::check_for_interrupts();
            false
        });
        crate::inject::injection_point(c"bitbm25-append-repaired");
    }
}

/// `link`, or None (nothing changed) when the record needs a new page and the file is shorter than
/// the metapage's `blocks`.
fn link_once(index: &PgRelation, entry: &[u8], text_bytes: u64, overflow: &Option<Claim>) -> Option<PendingRef> {
    let rel = index.as_ptr();
    // the append's hold, a window only if it grew the file
    #[cfg(feature = "measure")]
    let mut window = crate::measure::open(crate::measure::Site::Hold).only_extending();
    let meta_buf = Buf::read(rel, 0, Lock::Exclusive);
    // SAFETY: the metapage and the list's tail, locked exclusively in that order (every appender's
    // order) and changed through Generic WAL's copies. Everything that can raise an error (reading
    // the manifest, extending the file, a full metapage, a tail that isn't one) happens before the
    // record is started.
    unsafe {
        let mut m = meta::get(meta_buf.page());
        check_endpoints(&m.pending, m.blocks).unwrap_or_else(|e| stamp_mismatch_error(e));
        let (tail, blocks) = (m.pending.tail, m.blocks);
        let fits = tail.block != 0 && tail.offset as usize + entry.len() <= CAPACITY;
        if !fits {
            #[cfg(feature = "measure")]
            crate::measure::append_size_read();
            if pg_sys::RelationGetNumberOfBlocksInFork(rel, pg_sys::ForkNumber::MAIN_FORKNUM) < m.blocks {
                return None;
            }
        }
        let new = (!fits).then(|| {
            #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
            if let Some(block) = test_alloc_block(index, &m) {
                hold_for_pending(&mut m, &crate::page::alloc::Runs::from_pages([block]), None);
                return block;
            }
            // a free page, unless noting it would crowd the metapage: then a new block, which
            // needs no note (the manifest doesn't list it free)
            if let Some(block) = free_page(index, &m) {
                let mut held = m.clone();
                hold_for_pending(&mut held, &Runs::from_pages([block]), None);
                if meta::has_room(&held) {
                    m = held;
                    return block;
                }
            }
            let (pages, new) = extend(index, &mut m, 1, 1);
            #[cfg(feature = "measure")]
            window.blocks(new);
            #[cfg(not(feature = "measure"))]
            let _ = new;
            pages[0]
        });
        let old = (tail.block != 0).then(|| Buf::read(rel, tail.block, Lock::Exclusive));
        if let Some(b) = &old {
            check_tail(&*b.page().cast::<[u8; BLCKSZ]>(), tail, blocks).unwrap_or_else(|e| stamp_mismatch_error(e));
        }
        if let Some(c) = overflow {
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
                let page = old_page.expect("a record fits only a tail page");
                std::ptr::copy_nonoverlapping(entry.as_ptr(), page.add(DATA_START + tail.offset as usize), entry.len());
                (*page.cast::<pg_sys::PageHeaderData>()).pd_lower = (DATA_START + new_tail.offset as usize) as u16;
            }
            Some(b) => {
                let page = pg_sys::GenericXLogRegisterBuffer(state, b.buf, pg_sys::GENERIC_XLOG_FULL_IMAGE as i32).cast::<u8>();
                format_page(page, entry, Stamp::new(Kind::Pending, PENDING_CHAIN, new_tail.ordinal, pg_sys::InvalidBlockNumber));
                if let Some(page) = old_page {
                    let mut s = stamp::get(page).expect("the tail page, checked under this lock");
                    s.next = new_tail.block;
                    stamp::put(page, s);
                }
            }
        }
        pg_sys::GenericXLogFinish(state);
        Some(after)
    }
}

/// Tests: the next block of `bitbm25.test_pending_alloc_blocks` for a new pending page (each
/// taken once, in order; the list starts over when the setting changes), refused unless free.
#[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
fn test_alloc_block(index: &PgRelation, m: &Meta) -> Option<pg_sys::BlockNumber> {
    thread_local! {
        static TAKEN: std::cell::RefCell<(String, usize)> = const { std::cell::RefCell::new((String::new(), 0)) };
    }
    let text = crate::mutations::TEST_PENDING_ALLOC_BLOCKS.get().map(|t| t.to_string_lossy().into_owned()).unwrap_or_default();
    if text.trim().is_empty() {
        return None;
    }
    crate::mutations::mark("bitbm25-mutation:test_pending_alloc_blocks");
    let blocks: Vec<pg_sys::BlockNumber> = text
        .split(',')
        .map(|b| b.trim().parse().unwrap_or_else(|_| crate::diag::Diag::new("invalid-input", PgSqlErrorCode::ERRCODE_INVALID_PARAMETER_VALUE, format!("bitbm25.test_pending_alloc_blocks is {text:?}, not block numbers")).raise()))
        .collect();
    let i = TAKEN.with(|t| {
        let mut t = t.borrow_mut();
        if t.0 != text {
            *t = (text.clone(), 0);
        }
        t.1 += 1;
        t.1 - 1
    });
    let block = *blocks.get(i)?;
    if !crate::page::alloc::free_now(index, m, usize::MAX).pages().any(|b| b == block) {
        crate::diag::Diag::new("invalid-input", PgSqlErrorCode::ERRCODE_INVALID_PARAMETER_VALUE, format!("bitbm25.test_pending_alloc_blocks names block {block}, which isn't free")).raise();
    }
    Some(block)
}

thread_local! {
    /// Tests: the TIDs this backend's last pending read decoded (`test_last_pending_tids`).
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
    static LAST_TIDS: std::cell::RefCell<Vec<pg_sys::ItemPointerData>> = const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
pub(crate) fn last_tids() -> Vec<pg_sys::ItemPointerData> {
    LAST_TIDS.with(|t| t.borrow().clone())
}

#[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
pub(crate) fn set_last_tids(tids: Vec<pg_sys::ItemPointerData>) {
    LAST_TIDS.with(|t| *t.borrow_mut() = tids);
}

fn corrupt(index: &PgRelation, detail: String) -> ! {
    crate::diag::Diag::new("index-corrupted", PgSqlErrorCode::ERRCODE_DATA_CORRUPTED, format!("bitbm25 index {}: the pending list is corrupt", index.name()))
        .detail(detail)
        .hint("Run REINDEX INDEX on the index.")
        .raise()
}

/// The flushes this backend has published (`bitbm25.backend_flushes`).
pub(crate) static FLUSHES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// The segments those flushes published, and their encoded bytes (`bitbm25.backend_merges`).
pub(crate) static FLUSHED_SEGMENTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub(crate) static FLUSHED_BYTES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// This backend's waits for the structure lock as an inserter (`manifest::structure_lock_polling`:
/// past four times the threshold, to publish new jsonb paths, or to publish a merge), and their
/// microseconds.
pub(crate) static STRUCTURE_WAITS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub(crate) static STRUCTURE_WAIT_US: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Of those, the waits to publish an inserter's merge.
pub(crate) static PUBLICATION_WAITS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// TIN's row threshold for a flush; the byte threshold is the index's `max_mutable_segment_size`.
const FLUSH_ROWS: u64 = 16_384;

/// Flushes the list if `pending` (what an append just left) is over a threshold and the structure
/// lock is free. Over four times a threshold the inserter waits for the lock instead
/// (backpressure), polling for it so that it never queues behind a VACUUM
/// (`structure_lock_polling`). The caller holds no buffer lock (lock order: the structure lock,
/// then buffers). True iff this call published a flush.
pub(crate) fn maybe_flush(index: &PgRelation, pending: &PendingRef) -> bool {
    let bytes = crate::options::flush_bytes(index);
    let over = |p: &PendingRef, times: u64| p.bytes > bytes * times || p.rows > FLUSH_ROWS * times;
    if !over(pending, 1) {
        return false;
    }
    // the flush's own work, from the structure lock's take (its `publish` window) to its release
    #[cfg(feature = "measure")]
    let _flush = crate::measure::Claimant::Flush.enter();
    let Some(guard) = (if over(pending, 4) { structure_lock_polling(index, Waiter::Threshold, None) } else { structure_lock(index, false) }) else { return false };
    // whoever held the lock may have flushed already
    let now = read_meta(index).pending;
    if !over(&now, 1) || now.head == now.tail {
        return false;
    }
    #[cfg(feature = "measure")]
    let started = std::time::Instant::now();
    flush(index, &guard, writes_files(index));
    LAST_FLUSH_IN.store(this_transaction(), std::sync::atomic::Ordering::Relaxed);
    drop(guard);
    #[cfg(feature = "measure")]
    crate::measure::flushed(started.elapsed());
    true
}

/// `flush`, its cache files written: a VACUUM's, whose bulk delete and merges read them next.
pub(crate) fn flush_all(index: &PgRelation, guard: &StructureGuard) {
    flush(index, guard, true);
}

/// Flushes every record up to the tail as it is now: a segment built from them and written to its
/// own chain, then one manifest swap that adds it and moves the list's head past them (spec
/// "Flushing"). With `partition_by`, one segment per key range the rows touch (routed by each
/// row's values), in range order, all added by that one swap (execution-scale spec §5). Records
/// appended meanwhile stay pending. The caller holds the structure lock.
///
/// With `files`, each segment's cache file is written from its bytes and installed before the swap, so
/// no query builds it: written and synced as each segment is (its bytes exist only here, under the
/// lock: the list is claimed under it), all renamed into place just before the swap.
fn flush(index: &PgRelation, guard: &StructureGuard, files: bool) {
    fn raise<T>(e: std::io::Error) -> T {
        crate::diag::raise_engine(e, crate::diag::EngineAt::Other)
    }
    assert_eq!(guard.rel().oid(), index.oid(), "the structure lock of the index flushed");
    let meta = read_meta(index);
    let p = meta.pending;
    if p.head == p.tail {
        return;
    }
    let desc = crate::descriptor::read_descriptor(index, &meta);
    let s = scan(index, &p, meta.blocks).unwrap_or_else(|e| stamp_mismatch_error(*e));
    let bytes_flushed = s.rows.iter().map(|r| r.0.len as u64).sum();
    let rows = decode_rows(index, &desc, s.rows);
    // the rows of each key range (one range without partition_by)
    let key_cols = desc.key_columns();
    let mut ranges: std::collections::BTreeMap<u16, Vec<&PendingRow>> = std::collections::BTreeMap::new();
    if key_cols.is_empty() {
        ranges.insert(0, rows.iter().collect());
    } else {
        for r in &rows {
            ranges.entry(desc.range_of_row(&key_cols, r.values())).or_default().push(r);
        }
    }
    let (mut segs, mut claims, mut drafts) = (Vec::with_capacity(ranges.len()), Vec::with_capacity(ranges.len()), Vec::with_capacity(ranges.len()));
    for range in ranges.into_values() {
        let mut b = desc.builder();
        for r in range {
            add_pending(index, &desc, &mut b, r);
        }
        let mut bytes = Vec::new();
        let info = b.write_to(&mut bytes).unwrap_or_else(raise);
        let (chain, crc, claimed) = write_exact(index, Kind::Segment, &bytes, || crate::inject::injection_point(c"bitbm25-flush-after-claim"));
        crate::inject::injection_point(c"bitbm25-flush-after-write");
        let entry = SegmentEntry { chain, rows: info.rows, format_version: info.format_version, exclusion: None, excluded: 0, exclusion_crc: 0, header_crc: crc, pages: claimed.pages.clone() };
        drafts.push(files.then(|| crate::cache::Draft::bytes(index, &bytes)));
        segs.push(entry);
        claims.push(claimed);
    }
    let (n, written) = (segs.len() as u64, segs.iter().map(|e| e.chain.bytes).sum::<u64>());
    let (segs, installed) = crate::cache::install(guard, segs.into_iter().zip(drafts));
    crate::inject::injection_point(c"bitbm25-flush-ranges-before-swap");
    let flushed = Flushed { head: p.tail, rows: rows.len() as u64, bytes: bytes_flushed, pages: s.pages, overflow: s.overflow };
    swap(index, Delta::AddSegments { segs, flushed: Some(flushed), claims });
    FLUSHES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    FLUSHED_SEGMENTS.fetch_add(n, std::sync::atomic::Ordering::Relaxed);
    FLUSHED_BYTES.fetch_add(written, std::sync::atomic::Ordering::Relaxed);
    installed.published();
}

/// The top-level transaction in which this backend, as an inserter, last published a flush, of any
/// index, as its local transaction id (0: none yet).
static LAST_FLUSH_IN: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

fn this_transaction() -> u32 {
    // SAFETY: a plain read of this backend's own slot.
    unsafe { (*pg_sys::MyProc).vxid.lxid }
}

/// Whether an inserter's flush of `index` now writes its segments' cache files: the first of its
/// top-level transaction does, over every index, so an INSERT that flushes once leaves nothing for the
/// next search to build. One that flushes many times would sync a file at each, for segments that the
/// next merge often replaces before any search, so its later flushes write none. An index with
/// `merge_on_insert` gets them from every flush, because its merge at the end of the statement maps
/// its inputs' files and builds none.
fn writes_files(index: &PgRelation) -> bool {
    LAST_FLUSH_IN.load(std::sync::atomic::Ordering::Relaxed) != this_transaction() || crate::options::merge_on_insert(index)
}

/// Tests: the next inserter's flush counts as the first of its transaction (a pg_test runs in one).
#[cfg(any(test, feature = "pg_test"))]
pub(crate) fn as_a_new_transaction() {
    LAST_FLUSH_IN.store(0, std::sync::atomic::Ordering::Relaxed);
}

/// The records' rows, decoded strictly under `desc` (write-path I9): a record written under fewer
/// jsonb paths reads NULL past them, and refuses a field or column past its own; one of another
/// base fingerprint needs REINDEX; one naming more paths than `desc` holds is corrupt. A raw body
/// through `OwnedRow::decode`; an analyzed one's framed section kept as bytes, then its values half
/// through `decode_values`. Every byte must be read. A section is validated whole where it is read:
/// by `Builder::add_analyzed` before its row is added (a flush, a query), by `check_sections`
/// (`verify`).
fn decode_rows(index: &PgRelation, desc: &Arc<Descriptor>, raw: Vec<(Head, Vec<u8>)>) -> Vec<PendingRow> {
    let base = desc.id().base;
    raw.into_iter().map(|(head, body)| decode_row(desc, base, head, &body).unwrap_or_else(|e| undecodable(index, e))).collect()
}

/// Why a record doesn't decode under the descriptor it is read with (`decode_row`).
enum Undecodable {
    /// It was written under another base fingerprint: REINDEX.
    Reindex,
    /// Its bytes: `index-corrupted`, this the detail.
    Corrupt(String),
}

fn undecodable(index: &PgRelation, e: Undecodable) -> ! {
    match e {
        Undecodable::Reindex => crate::view::reindex_needed(),
        Undecodable::Corrupt(detail) => corrupt(index, detail),
    }
}

/// One record's row, decoded strictly under `desc`, whose base fingerprint is `base`
/// (`decode_rows`).
fn decode_row(desc: &Arc<Descriptor>, base: u64, head: Head, body: &[u8]) -> Result<PendingRow, Undecodable> {
    if head.schema.base != base {
        return Err(Undecodable::Reindex);
    }
    let paths = head.schema.paths as usize;
    if paths > desc.paths.len() {
        return Err(Undecodable::Corrupt(format!("a record names {} jsonb paths, the descriptor {}", head.schema.paths, desc.paths.len())));
    }
    let row = ctid_text(head.tid);
    let body = match head.kind {
        RecordKind::Raw => PendingBody::Raw(OwnedRow::decode(desc, paths, body).ok_or_else(|| Undecodable::Corrupt(format!("the raw record of the row at {row} doesn't decode")))?),
        RecordKind::Analyzed => {
            let bad = || Undecodable::Corrupt(format!("the analyzed record of the row at {row} doesn't decode"));
            let mut r = body;
            let n = crate::row::read_varint(&mut r).ok_or_else(bad)?;
            let (section, mut rest) = usize::try_from(n).ok().and_then(|n| r.split_at_checked(n)).ok_or_else(bad)?;
            let fields = desc.field_count_for(paths).expect("paths within the descriptor's");
            let (values, impure) = crate::row::decode_values(desc, paths, &mut rest).ok_or_else(bad)?;
            if !rest.is_empty() {
                return Err(bad());
            }
            PendingBody::Analyzed { section: section.into(), fields, values, impure }
        }
    };
    Ok(PendingRow { tid: head.tid, schema: head.schema, body })
}

/// Checks each analyzed record's section whole (`decode_analyzed` into `CheckOnly`, polling the
/// host's interrupt), a refusal raised as `add_pending` raises it (`raise_analyzed`): `verify`'s
/// check of the sections no build reads.
pub(crate) fn check_sections(index: &PgRelation, desc: &Arc<Descriptor>, rows: &[PendingRow]) {
    let schema = crate::descriptor::engine_schema_of(desc);
    for r in rows {
        if let PendingBody::Analyzed { section, fields, .. } = &r.body {
            #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
            crate::mutations::arm_expansion();
            bitbm25::decode_analyzed(&schema, *fields, section, &mut bitbm25::CheckOnly, &crate::diag::engine_interrupt).unwrap_or_else(|e| raise_analyzed(index, r.tid, e));
        }
    }
}

/// The records between `r`'s head and tail, in list order, with every page's stamp and every
/// record's CRC checked, decoded under `desc` (the view's captured descriptor, not the current
/// metapage's: a descriptor published since names no path these records use, all appended before
/// the view was captured). No walk reads a block at or past `capture.blocks`. A read that began
/// in recovery is checked once its pages are read (R16's in-progress rule, `accept_range`). Err: what
/// a page was instead, or what that check says.
pub(crate) fn read_pending_under(index: &PgRelation, r: &PendingRef, desc: &Arc<Descriptor>, capture: Capture) -> Result<Vec<PendingRow>, Mismatch> {
    // after the capture, before any pending page is read: where the tests park a reader while
    // others append
    crate::inject::injection_point(c"bitbm25-pending-before-decode");
    let s = scan(index, r, capture.blocks)?;
    // the range's pages read, before they are accepted: where the tests park a standby's reader
    crate::inject::injection_point(c"bitbm25-pending-after-read");
    crate::view::accept_range(index, &capture)?;
    let rows = decode_rows(index, desc, s.rows);
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
    set_last_tids(rows.iter().map(|r| crate::ids::unpack(r.tid)).collect());
    Ok(rows)
}

/// A stretch of the list: its records (heads, and bodies read whole), and the pages only it uses
/// (the pending pages before its tail's, and each long body's chain), which a flush of it retires.
struct Scanned {
    rows: Vec<(Head, Vec<u8>)>,
    pages: Vec<pg_sys::BlockNumber>,
    overflow: Vec<ChainRef>,
}

/// The largest record vector a scan allocated, in bytes (tests: `scan_allocation_bounded`).
#[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
pub(crate) static SCAN_PEAK: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Every page the list between `r`'s head and tail is on: its own pages, the tail's too, and each
/// long body's chain (no walk reads at or past `blocks`; `page_accounting`).
#[cfg(any(test, feature = "measure"))]
pub(crate) fn pages(index: &PgRelation, r: &PendingRef, blocks: u32) -> Vec<pg_sys::BlockNumber> {
    let s = scan(index, r, blocks).unwrap_or_else(|e| stamp_mismatch_error(*e));
    let mut pages = s.pages;
    pages.extend((r.tail.block != 0).then_some(r.tail.block));
    pages.extend(s.overflow.iter().flat_map(|c| crate::page::manifest::chain_pages(index, c, Kind::Overflow, blocks)));
    pages
}

/// The row of each record between `r`'s head and tail, in list order: heads parsed only, no body
/// read (`measure_pending_ids`).
#[cfg(feature = "measure")]
pub(crate) fn tids(index: &PgRelation, r: &PendingRef, blocks: u32) -> Vec<u64> {
    let mut out = Vec::new();
    let push = |_, _, head: Head, _: &[u8], _: &[u8]| {
        out.push(head.tid);
        Ok(())
    };
    walk_records(index, r, blocks, |_| (), push).unwrap_or_else(|e| stamp_mismatch_error(*e));
    out
}

/// An overflow record's chain reference.
fn overflow_ref(head: &Head, stored: &[u8]) -> ChainRef {
    let word = |at: usize| u32::from_le_bytes(stored[at..at + 4].try_into().expect("4 bytes"));
    ChainRef { first: word(0), chain_id: u64::from_le_bytes(stored[4..12].try_into().expect("8 bytes")), bytes: head.len as u64, pages: word(12) }
}

/// Walks the records between `r`'s head and tail through `Walk::read` (C11): from the head, each
/// link checked, ending at the tail `r` captured (a page appended after it is never followed).
/// `each` gets every record's page and offset into the page's data, its head, the bytes it stores
/// after its head (CRC excluded) and the whole record; every record is cut out of its page before
/// its CRC or chain is looked at. `page` gets each page the walk leaves, every pending page before
/// the tail's. Err: a page that isn't the list's next, or what `each` returned, which ends the walk.
fn walk_records(index: &PgRelation, r: &PendingRef, bound: u32, mut page: impl FnMut(pg_sys::BlockNumber), mut each: impl FnMut(pg_sys::BlockNumber, usize, Head, &[u8], &[u8]) -> Result<(), Mismatch>) -> Result<(), Mismatch> {
    if r.head == r.tail {
        return Ok(());
    }
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
    let strict = crate::mutations::TEST_STRICT_PENDING_WALK.get();
    #[cfg(not(any(test, feature = "pg_test", feature = "injection_points")))]
    let strict = false;
    let mut walk = Walk::pending(r.head.ordinal, bound);
    let mut at = r.head;
    loop {
        pgrx::check_for_interrupts();
        let last = at.block == r.tail.block;
        #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
        crate::mutations::before_pending_page(at.block);
        // the page's records, copied out under its lock
        let (data, next) = walk.read(index, at.block, |page, s| {
            // SAFETY: the page `read` checked and holds locked.
            let all = unsafe { page_data(page.as_ptr()) };
            let end = if last { r.tail.offset as usize } else { all.len() };
            (all.get(at.offset as usize..end).map(<[u8]>::to_vec), s.next)
        })?;
        let Some(data) = data else { corrupt(index, format!("page {} holds fewer bytes than its list says", at.block)) };
        if last && strict && next != pg_sys::InvalidBlockNumber {
            #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
            crate::mutations::mark("bitbm25-mutation:test_strict_pending_walk");
            return Err(ReadError::Link { ordinal: at.ordinal, block: next, why: "follows the captured tail (late terminator)" }.into());
        }
        let (mut d, mut offset) = (&data[..], at.offset as usize);
        while !d.is_empty() {
            let bad = |what: &str| -> ! { corrupt(index, format!("page {}: {what}", at.block)) };
            let Some((head, rest)) = d.split_first_chunk::<HEAD>() else { bad("a record is cut short") };
            let head = Head::parse(head);
            let Some((stored, rest)) = rest.split_at_checked(head.stored()) else { bad("a record is cut short") };
            let Some(rest) = rest.get(4..) else { bad("a record is cut short") };
            let whole = &d[..HEAD + head.stored() + 4];
            each(at.block, offset, head, stored, whole)?;
            offset += whole.len();
            d = rest;
        }
        if last {
            return Ok(());
        }
        page(at.block);
        at = PendingPos { block: next, ordinal: at.ordinal.wrapping_add(1), offset: 0 };
    }
}

/// Calls `f` with a record's body, its CRC checked (and a long body's): the bytes it stores after
/// its head (`stored`), or its overflow chain's, read whole; returns what `f` did, and that chain
/// (Err: what a page of it was instead). `whole` is the record as `walk_records` cut it out.
fn with_body<R>(index: &PgRelation, head: &Head, stored: &[u8], whole: &[u8], bound: u32, f: impl FnOnce(&[u8]) -> R) -> Result<(R, Option<ChainRef>), Mismatch> {
    let bad = |what: &str| -> ! { corrupt(index, format!("the record of the row at {}: {what}", ctid_text(head.tid))) };
    let (sum, crc) = whole.split_at(whole.len() - 4);
    if crc32fast::hash(sum) != u32::from_le_bytes(crc.try_into().expect("4 bytes")) {
        bad("its bytes differ from what was written (CRC)");
    }
    if !head.overflow {
        return Ok((f(stored), None));
    }
    let chain = overflow_ref(head, stored);
    let long = read_chain(index, &chain, Kind::Overflow, bound)?;
    if crc32fast::hash(long.as_ref()) != u32::from_le_bytes(stored[16..].try_into().expect("4 bytes")) {
        bad("its long body differs from what was written (CRC)");
    }
    Ok((f(long.as_ref()), Some(chain)))
}

fn scan(index: &PgRelation, r: &PendingRef, bound: u32) -> Result<Scanned, Mismatch> {
    // the metapage's counts bound what is allocated up front, not what is read; at most 1 MiB
    let up_front = r.rows.min(r.bytes / HEAD as u64 + 1).min(((1 << 20) / std::mem::size_of::<(Head, Vec<u8>)>()) as u64) as usize;
    let (mut rows, mut pages, mut overflow): (Vec<(Head, Vec<u8>)>, Vec<pg_sys::BlockNumber>, Vec<ChainRef>) = (Vec::with_capacity(up_front), Vec::new(), Vec::new());
    let peak = |_rows: &Vec<(Head, Vec<u8>)>| {
        #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
        SCAN_PEAK.fetch_max(_rows.capacity() * std::mem::size_of::<(Head, Vec<u8>)>(), std::sync::atomic::Ordering::Relaxed);
    };
    peak(&rows);
    walk_records(index, r, bound, |p| pages.push(p), |_, _, head, stored, whole| {
        let (body, chain) = with_body(index, &head, stored, whole, bound, |b| b.to_vec())?;
        overflow.extend(chain);
        rows.push((head, body));
        peak(&rows);
        Ok(())
    })?;
    Ok(Scanned { rows, pages, overflow })
}

/// Which of `terms` (sorted, distinct) one row holds in field `field` (`seen`, by index), as a
/// build of it posts its terms: fed a raw row's tokens, or an analyzed section's terms as the
/// section's decoder's sink (`count_terms`).
struct Holds<'t> {
    terms: &'t [String],
    seen: Vec<bool>,
    /// The indexes `seen` has set for the row being read, each once: a row's count adds to those
    /// alone (fixes-fr7 I2: not to every term for every row).
    marked: Vec<usize>,
    field: usize,
    /// Whether the section's field being decoded is `field`.
    here: bool,
}

impl Holds<'_> {
    fn mark(&mut self, term: &[u8]) {
        if let Ok(i) = self.terms.binary_search_by(|t| t.as_bytes().cmp(term)) {
            if !std::mem::replace(&mut self.seen[i], true) {
                self.marked.push(i);
            }
        }
    }

    /// Marks what `row` holds. A raw row's field is placed as `add_row` places it
    /// (`try_field_tokens`), the row refused for its positions as `add_row` refuses it (`check_row`,
    /// where its bytes don't bound them: C16's preflight); an analyzed row's section is decoded,
    /// and refused, as `add_analyzed` decodes it. A refusal is raised as `add_pending` raises it,
    /// if the range is `accepted` (Err: it isn't).
    fn read(&mut self, index: &PgRelation, desc: &Arc<Descriptor>, schema: &bitbm25::Schema, row: &PendingRow, accepted: &dyn Fn() -> Result<(), Mismatch>) -> Result<(), Mismatch> {
        #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
        crate::mutations::arm_expansion();
        match &row.body {
            PendingBody::Raw(r) => {
                let (field, spec) = (self.field, schema.fields.get(self.field));
                let placed = with_row_analyzer(desc, |a, scratch| {
                    r.with_texts(|texts| {
                        let (positions, spans) = bitbm25::row_limits();
                        if !a.position_bound(texts).is_some_and(|bound| bound <= positions.min(spans)) {
                            a.check_row(scratch, texts, &crate::diag::engine_interrupt)?;
                        }
                        match (spec, texts.get(field)) {
                            (Some(spec), Some(Some(value))) => bitbm25::try_field_tokens(&spec.analyzer, spec.gaps, *value, |t, _| self.mark(t.as_bytes())),
                            _ => Ok(()),
                        }
                    })
                });
                if let Err(e) = placed {
                    accepted()?;
                    raise_raw_refusal(index, desc, row.tid, r, e);
                }
            }
            PendingBody::Analyzed { section, fields, .. } => {
                self.here = false;
                if let Err(e) = bitbm25::decode_analyzed(schema, *fields, section, self, &crate::diag::engine_interrupt) {
                    accepted()?;
                    raise_analyzed(index, row.tid, e);
                }
            }
        }
        Ok(())
    }
}

impl bitbm25::AnalyzedSink for Holds<'_> {
    fn field(&mut self, field: usize, _: u32, _: u32) -> io::Result<()> {
        self.here = field == self.field;
        Ok(())
    }

    fn term(&mut self, term: &[u8], _: u32, _: &[u32]) -> io::Result<()> {
        if self.here {
            self.mark(term);
        }
        Ok(())
    }
}

/// For each of `terms` (sorted, distinct), the records from `from` to `to` whose rows hold it in
/// field `field` as a build of them under `desc` posts them (`add_pending`), added to `df` (`df[i]`
/// for `terms[i]`): `read_pending_under`'s read under `capture`, streamed (fixes-fr6 I2). Each
/// record is checked, decoded and analyzed, then dropped, before the next is read, so what is held
/// at once is one page's records, one record's body (a long body's chain read whole), its decoded
/// row and one field value's analysis, whatever the range's length; nothing is cached. A record
/// that doesn't decode, or a row a build refuses, is raised as the build raises it, once the range
/// is accepted (`accept_range`), which `read_pending_under` checks before it decodes. Err as
/// `read_pending_under`'s: `df` then holds part of the range's counts.
pub(crate) fn count_terms(index: &PgRelation, (from, to): (PendingPos, PendingPos), desc: &Arc<Descriptor>, capture: Capture, field: u16, terms: &[String], df: &mut [u64]) -> Result<(), Mismatch> {
    crate::inject::injection_point(c"bitbm25-pending-before-decode");
    let (schema, base) = (crate::descriptor::engine_schema_of(desc), desc.id().base);
    let mut holds = Holds { terms, seen: vec![false; terms.len()], marked: Vec::with_capacity(terms.len()), field: field as usize, here: false };
    let accepted = || crate::view::accept_range(index, &capture);
    let bound = capture.blocks;
    walk_records(index, &PendingRef { head: from, tail: to, rows: 0, bytes: 0 }, bound, |_| (), |_, _, head, stored, whole| {
        pgrx::check_for_interrupts();
        let (read, _) = with_body(index, &head, stored, whole, bound, |body| match decode_row(desc, base, head, body) {
            Ok(row) => holds.read(index, desc, &schema, &row, &accepted),
            Err(e) => {
                accepted()?;
                undecodable(index, e)
            }
        })?;
        read?;
        for i in holds.marked.drain(..) {
            df[i] += 1;
            holds.seen[i] = false;
        }
        Ok(())
    })?;
    crate::inject::injection_point(c"bitbm25-pending-after-read");
    accepted()
}
