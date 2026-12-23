//! The metapage (block 0): what the index is and where everything starts. Read under a share lock
//! and copied out; changed under the exclusive lock with Generic WAL (spec "WAL").

use pgrx::prelude::*;
use pgrx::PgRelation;

use super::alloc::{Claim, Runs};
use super::chain::ChainRef;
use super::stamp::{Kind, Stamp};
use super::{format_page, page_data, Buf, Lock, CAPACITY, DATA_START};

const MAGIC: u32 = u32::from_le_bytes(*b"BBMT");
/// 2: the analyzer text and k1/b gave way to the schema descriptor's chain.
pub(crate) const LAYOUT_VERSION: u32 = 2;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PendingPos {
    /// A pending page (0, the metapage's block, while the list has never had one).
    pub(crate) block: pg_sys::BlockNumber,
    /// That page's place in the list since the index was built: what its stamp must say.
    pub(crate) ordinal: u32,
    /// Bytes into the page's data.
    pub(crate) offset: u16,
}

impl PendingPos {
    /// The list order of two positions (R16): pages by ordinal in serial-number arithmetic (the
    /// wrapping difference read as signed, so u32::MAX comes before 0), then bytes into the page.
    /// Meaningful only for positions fewer than 2^31 pages apart: the revisit window's bound.
    pub(crate) fn serial_cmp(&self, other: &PendingPos) -> std::cmp::Ordering {
        (self.ordinal.wrapping_sub(other.ordinal) as i32).cmp(&0).then(self.offset.cmp(&other.offset))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PendingRef {
    pub(crate) head: PendingPos,
    pub(crate) tail: PendingPos,
    pub(crate) rows: u64,
    pub(crate) bytes: u64,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Meta {
    pub(crate) layout_version: u32,
    pub(crate) incarnation: u64,
    /// The schema descriptor's chain (`crate::descriptor`).
    pub(crate) schema: ChainRef,
    pub(crate) next_chain_id: u64,
    pub(crate) generation: u64,
    pub(crate) pending: PendingRef,
    pub(crate) manifest: ChainRef,
    /// The blocks the index has handed out or recorded: the file can be longer after a crash or
    /// an error between extending it and recording the new blocks.
    pub(crate) blocks: pg_sys::BlockNumber,
    pub(crate) in_flight: Vec<Claim>,
    /// `ReadNextFullTransactionId()` as the last swap published its manifest: the horizon of the
    /// chains that swap retired (`manifest::AT_PUBLICATION`). It follows what was layout 2's last
    /// field, there or not by the page's length alone. An older build ignores it and doesn't write
    /// it back, so None says that one wrote the metapage last, or that no swap has published yet.
    pub(crate) retired_at: Option<u64>,
    /// Whether recovery was in progress when `read_meta` read this metapage (never stored): every
    /// chain read under it reports a page that isn't what its reference says as replay's reuse
    /// (`stamp_mismatch_error_in`), as a server promoted since the read can have reused it.
    pub(crate) read_in_recovery: bool,
}

/// Little-endian fields, back to back.
struct Out(Vec<u8>);
impl Out {
    fn u16(&mut self, v: u16) {
        self.0.extend_from_slice(&v.to_le_bytes())
    }
    fn u32(&mut self, v: u32) {
        self.0.extend_from_slice(&v.to_le_bytes())
    }
    fn u64(&mut self, v: u64) {
        self.0.extend_from_slice(&v.to_le_bytes())
    }
}

struct In<'a>(&'a [u8]);
impl In<'_> {
    fn take<const N: usize>(&mut self) -> [u8; N] {
        let (head, rest) = self.0.split_at_checked(N).unwrap_or_else(|| crate::diag::Diag::new("index-corrupted", PgSqlErrorCode::ERRCODE_INDEX_CORRUPTED, "bitbm25 metapage is corrupt (too short)").hint("Run REINDEX INDEX on the index.").raise());
        self.0 = rest;
        head.try_into().unwrap()
    }
    fn u16(&mut self) -> u16 {
        u16::from_le_bytes(self.take())
    }
    fn u32(&mut self) -> u32 {
        u32::from_le_bytes(self.take())
    }
    fn u64(&mut self) -> u64 {
        u64::from_le_bytes(self.take())
    }
    /// A count of entries that each take at least `entry` bytes, refused past what the bytes left
    /// hold before anything is sized by it (a Vec collected from `0..n` reserves n entries). Inlined,
    /// its error out of line: a statement decodes the metapage several times.
    #[inline]
    fn count(&mut self, entry: usize) -> u32 {
        let n = self.u32();
        if n as usize > self.0.len() / entry {
            past_its_bytes(n, entry, self.0.len());
        }
        n
    }
}

#[cold]
#[inline(never)]
fn past_its_bytes(n: u32, entry: usize, left: usize) -> ! {
    crate::diag::Diag::new("index-corrupted", PgSqlErrorCode::ERRCODE_INDEX_CORRUPTED, "bitbm25 metapage is corrupt (a count past its bytes)").detail(format!("{n} entries of at least {entry} bytes each in {left} bytes")).hint("Run REINDEX INDEX on the index.").raise()
}

/// Encoded sizes, the least each entry takes (`encode`): a run (start, length); an in-flight
/// claim with no runs (owner, run count).
const RUN_BYTES: usize = 8;
const CLAIM_BYTES: usize = 8;

fn encode(m: &Meta) -> Vec<u8> {
    let mut o = Out(Vec::with_capacity(256));
    o.u32(MAGIC);
    o.u32(m.layout_version);
    o.u64(m.incarnation);
    let r = &m.schema;
    (o.u32(r.first), o.u64(r.chain_id), o.u64(r.bytes), o.u32(r.pages));
    o.u64(m.next_chain_id);
    o.u64(m.generation);
    let p = &m.pending;
    for pos in [p.head, p.tail] {
        o.u32(pos.block);
        o.u32(pos.ordinal);
        o.u16(pos.offset);
    }
    o.u64(p.rows);
    o.u64(p.bytes);
    let r = &m.manifest;
    (o.u32(r.first), o.u64(r.chain_id), o.u64(r.bytes), o.u32(r.pages));
    o.u32(m.blocks);
    o.u32(m.in_flight.len() as u32);
    for c in &m.in_flight {
        o.u32(c.owner.into_inner());
        let runs = c.pages.runs();
        o.u32(runs.len() as u32);
        for &(start, len) in runs {
            (o.u32(start), o.u32(len));
        }
    }
    if let Some(id) = m.retired_at {
        o.u64(id);
    }
    o.0
}

/// The metapage `b`, read with recovery in progress or not (`Meta::read_in_recovery`): built in
/// place, as the caller returns it (fixes-fr6 phase 2i: a copy setting the flag after `decode`
/// moved the whole struct, about 22 instructions a metapage read).
fn decode(b: &[u8], read_in_recovery: bool) -> Meta {
    let mut i = In(b);
    if i.u32() != MAGIC {
        crate::diag::Diag::new("index-corrupted", PgSqlErrorCode::ERRCODE_INDEX_CORRUPTED, "not a bitbm25 metapage").hint("Run REINDEX INDEX on the index.").raise();
    }
    let layout_version = i.u32();
    if layout_version != LAYOUT_VERSION {
        crate::view::reindex_needed();
    }
    let incarnation = i.u64();
    let schema = ChainRef { first: i.u32(), chain_id: i.u64(), bytes: i.u64(), pages: i.u32() };
    let (next_chain_id, generation) = (i.u64(), i.u64());
    let mut pos = || PendingPos { block: i.u32(), ordinal: i.u32(), offset: i.u16() };
    let (head, tail) = (pos(), pos());
    let pending = PendingRef { head, tail, rows: i.u64(), bytes: i.u64() };
    let manifest = ChainRef { first: i.u32(), chain_id: i.u64(), bytes: i.u64(), pages: i.u32() };
    let blocks = i.u32();
    let claims = i.count(CLAIM_BYTES);
    let in_flight = (0..claims)
        .map(|_| {
            let owner = pg_sys::TransactionId::from(i.u32());
            let runs = i.count(RUN_BYTES);
            let pages = Runs::from_runs((0..runs).map(|_| (i.u32(), i.u32())).collect());
            Claim { owner, pages, unused: Runs::default() }
        })
        .collect();
    let retired_at = i.0.first_chunk().map(|id| u64::from_le_bytes(*id));
    Meta { layout_version, incarnation, schema, next_chain_id, generation, pending, manifest, blocks, in_flight, retired_at, read_in_recovery }
}

/// Whether recovery is in progress, read before a metapage read (promotion is one-way, so a
/// metapage read during recovery is never taken as read after it); in test builds also
/// `bitbm25.test_metapage_in_recovery`. Once Postgres says recovery is over, this backend doesn't
/// ask again: a backend never sees recovery resume (Postgres's `RecoveryInProgress` caches the same
/// answer in `LocalRecoveryInProgress`), and each ask is a guarded call into Postgres, about 160
/// instructions, made by every metapage read (about twelve a plan of case 17's WHERE). Inlined:
/// a read after recovery is over pays a load and a branch; the ask is out of line, so its guard's
/// registers aren't saved on every read (fixes-fr6 phase 2i: about 25 instructions a read).
#[inline(always)]
pub(crate) fn recovery_in_progress() -> bool {
    #[cfg(any(test, feature = "pg_test"))]
    crate::testing::count_recovery_check();
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
    if crate::mutations::TEST_METAPAGE_IN_RECOVERY.get() {
        crate::mutations::mark("bitbm25-mutation:test_metapage_in_recovery");
        return true;
    }
    if RECOVERY_OVER.load(std::sync::atomic::Ordering::Relaxed) {
        return false;
    }
    ask_recovery()
}

/// Whether this backend has seen recovery over (`recovery_in_progress`).
static RECOVERY_OVER: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// `recovery_in_progress`'s ask of Postgres, while it hasn't said recovery is over.
#[cold]
#[inline(never)]
fn ask_recovery() -> bool {
    #[cfg(any(test, feature = "pg_test"))]
    crate::testing::count_recovery_read();
    // SAFETY: a plain read of the recovery state.
    let in_recovery = unsafe { pg_sys::RecoveryInProgress() };
    RECOVERY_OVER.store(!in_recovery, std::sync::atomic::Ordering::Relaxed);
    in_recovery
}

/// The metapage's content, copied out under a share lock, with whether recovery was in progress
/// before it was read (a reader on a standby can be).
pub(crate) fn read_meta(rel: &PgRelation) -> Meta {
    read_meta_as(rel, recovery_in_progress())
}

/// `read_meta` for a backend writing the index (`aminsert`): a backend in recovery writes no
/// index, so recovery is not in progress and is not read (fixes-fr6 M4: 98eb1cb's insert read
/// no recovery state; `read_meta` added a `RecoveryInProgress()` to every row).
pub(crate) fn read_meta_writing(rel: &PgRelation) -> Meta {
    read_meta_as(rel, false)
}

/// The metapage's content, read with the recovery state the caller established before it.
fn read_meta_as(rel: &PgRelation, read_in_recovery: bool) -> Meta {
    let b = Buf::read(rel.as_ptr(), 0, Lock::Share);
    // SAFETY: the locked metapage.
    unsafe {
        if super::stamp::get(b.page()).is_none_or(|s| s.kind != Kind::Meta as u8) {
            crate::diag::Diag::new("index-corrupted", PgSqlErrorCode::ERRCODE_INDEX_CORRUPTED, format!("bitbm25 index {} has no metapage", rel.name())).hint("Run REINDEX INDEX on the index.").raise();
        }
        decode(page_data(b.page()), read_in_recovery)
    }
}

/// The content of the metapage at `page` (the locked buffer's, or Generic WAL's copy of it), as
/// its writer reads it: not in recovery.
pub(crate) unsafe fn get(page: *const u8) -> Meta {
    // SAFETY: the caller's metapage.
    decode(unsafe { page_data(page) }, false)
}

/// `m` as the metapage's bytes; an error if they don't fit the page.
pub(crate) fn bytes_of(m: &Meta) -> Vec<u8> {
    let bytes = encode(m);
    if bytes.len() > CAPACITY {
        crate::diag::Diag::new("metapage-full", PgSqlErrorCode::ERRCODE_PROGRAM_LIMIT_EXCEEDED, "bitbm25 metapage is full")
            .detail(format!("{} pages are claimed by writers in flight.", m.in_flight.iter().map(|c| c.pages.len()).sum::<usize>()))
            .hint("Run VACUUM on the table: it frees the claims of writers that died.")
            .raise();
    }
    bytes
}

/// How many bytes of the metapage `m` takes.
pub(crate) fn encoded_len(m: &Meta) -> usize {
    encode(m).len()
}

/// Whether `m` leaves half the metapage for the claims of writers that can't do without one.
pub(crate) fn has_room(m: &Meta) -> bool {
    encode(m).len() <= CAPACITY / 2
}

/// Writes `bytes` (from `bytes_of`) as the content of the metapage at `page`, Generic WAL's copy.
pub(crate) unsafe fn put(page: *mut u8, bytes: &[u8]) {
    // SAFETY: the caller's copy of the metapage; `bytes` fit it.
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), page.add(DATA_START), bytes.len());
        (*page.cast::<pg_sys::PageHeaderData>()).pd_lower = (DATA_START + bytes.len()) as u16;
    }
}

/// Changes the metapage under its exclusive lock, WAL-logged with Generic WAL, and returns what
/// `f` returned. `f` may raise an error (claims refuse a full metapage, extending can fail): it
/// changes a copy, and the lock is released as the error unwinds. Of the calls from
/// `GenericXLogStart` to `GenericXLogFinish`, only `GenericXLogStart` can raise: its palloc of
/// the state, out of memory, before anything is registered or changed. That ERROR unwinds past
/// this frame with the metapage's `Buf` held, whose drop releases it by R34's rule (Task 9 Step
/// 0: the hold-off count errfinish zeroed is taken once more for the release to resume; t/058).
/// Registering the buffer allocates nothing, and `GenericXLogFinish` runs in a critical section.
pub(crate) fn update_meta<T>(rel: &PgRelation, f: impl FnOnce(&mut Meta) -> T) -> T {
    update_meta_lsn(rel, f).0
}

/// `update_meta`, and the end of its WAL record (`GenericXLogFinish`'s LSN; 0 for an index that
/// writes no WAL).
pub(crate) fn update_meta_lsn<T>(rel: &PgRelation, f: impl FnOnce(&mut Meta) -> T) -> (T, pg_sys::XLogRecPtr) {
    let b = Buf::read(rel.as_ptr(), 0, Lock::Exclusive);
    // SAFETY: the exclusively locked metapage, changed through Generic WAL's copy of it.
    unsafe {
        let mut m = get(b.page());
        let out = f(&mut m);
        let bytes = bytes_of(&m);
        let state = pg_sys::GenericXLogStart(rel.as_ptr());
        put(pg_sys::GenericXLogRegisterBuffer(state, b.buf, 0).cast(), &bytes);
        let lsn = pg_sys::GenericXLogFinish(state);
        (out, lsn)
    }
}

/// A chain id no chain of this index has had. An unlogged index that a crash reset to its init
/// fork (whose metapage it then is: its incarnation and its chain ids, reset each time) first takes
/// a new random incarnation, so no segment it publishes names a cache file that a segment of an
/// earlier reset named (review M6). Its chains are untouched: an incarnation names only the cache.
pub(crate) fn new_chain_id(rel: &PgRelation) -> u64 {
    let reset = reset_unlogged(rel);
    update_meta(rel, |m| take_chain_id(m, reset))
}

/// The next chain id, taken in the caller's update of the locked metapage `m`. `reset` is
/// `reset_unlogged`'s pair, read before the lock: the incarnation is replaced only if the locked
/// metapage still holds the init fork's, since a concurrent caller may have taken a new one first.
pub(crate) fn take_chain_id(m: &mut Meta, reset: Option<(u64, u64)>) -> u64 {
    if let Some((init, new)) = reset {
        if m.incarnation == init {
            m.incarnation = new;
        }
    }
    m.next_chain_id += 1;
    m.next_chain_id - 1
}

/// For an unlogged index whose metapage still holds its init fork's incarnation (a crash reset it):
/// that incarnation and a new random one. None for any other index, and for an unlogged one whose
/// init fork isn't written yet (its build: the init fork is written after it, with an incarnation
/// of its own).
pub(crate) fn reset_unlogged(rel: &PgRelation) -> Option<(u64, u64)> {
    // SAFETY: an open relation's catalog row and storage; the init fork's metapage read and locked
    // as the main fork's is (`Buf`), released on drop.
    let init = unsafe {
        if (*(*rel.as_ptr()).rd_rel).relpersistence != pg_sys::RELPERSISTENCE_UNLOGGED as std::ffi::c_char || !pg_sys::smgrexists(pg_sys::RelationGetSmgr(rel.as_ptr()), pg_sys::ForkNumber::INIT_FORKNUM) {
            return None;
        }
        let buf = pg_sys::ReadBufferExtended(rel.as_ptr(), pg_sys::ForkNumber::INIT_FORKNUM, 0, pg_sys::ReadBufferMode::RBM_NORMAL, std::ptr::null_mut());
        pg_sys::LockBuffer(buf, pg_sys::BUFFER_LOCK_SHARE as i32);
        let b = Buf { buf };
        decode(page_data(b.page()), false).incarnation
    };
    if read_meta(rel).incarnation != init {
        return None;
    }
    Some((init, random_incarnation()))
}

/// A random incarnation (`pg_strong_random`).
fn random_incarnation() -> u64 {
    let mut incarnation = [0u8; 8];
    // SAFETY: a buffer of the size asked for.
    if !unsafe { pg_sys::pg_strong_random(incarnation.as_mut_ptr().cast(), 8) } {
        crate::diag::Diag::new("internal", PgSqlErrorCode::ERRCODE_INTERNAL_ERROR, "could not get random bytes for the index's incarnation").hint("Check the server's random source; this is not expected.").raise();
    }
    u64::from_le_bytes(incarnation)
}

/// A fresh metapage's content for an index built with these settings: a new random incarnation.
pub(crate) fn fresh() -> Meta {
    Meta {
        layout_version: LAYOUT_VERSION,
        incarnation: random_incarnation(),
        schema: ChainRef::none(),
        next_chain_id: 1,
        generation: 1,
        pending: PendingRef::default(),
        manifest: ChainRef::none(),
        blocks: 1,
        in_flight: Vec::new(),
        retired_at: None,
        read_in_recovery: false,
    }
}

/// Writes `m` as block 0 of an index with no blocks yet, logged whole.
pub(crate) fn init_meta(rel: &PgRelation, m: &Meta) {
    // SAFETY: P_NEW extends the relation by one block, returned zeroed and locked.
    unsafe {
        if pg_sys::RelationGetNumberOfBlocksInFork(rel.as_ptr(), pg_sys::ForkNumber::MAIN_FORKNUM) != 0 {
            crate::diag::Diag::new("internal", PgSqlErrorCode::ERRCODE_INTERNAL_ERROR, format!("bitbm25 index {} already has a metapage", rel.name())).hint("This is a bug in pg_bitbm25; please report it.").raise();
        }
        let b = Buf::zeroed(rel.as_ptr(), pg_sys::InvalidBlockNumber, std::ptr::null_mut());
        assert_eq!(pg_sys::BufferGetBlockNumber(b.buf), 0);
        super::critical(|| {
            format_page(b.page(), &encode(m), Stamp::new(Kind::Meta, 0, 0, pg_sys::InvalidBlockNumber));
            pg_sys::MarkBufferDirty(b.buf);
            if super::needs_wal(rel) {
                pg_sys::log_newpage_buffer(b.buf, true);
            }
        });
    }
}

/// The metapage for the init fork of an unlogged index (`ambuildempty`), as bytes of a page.
pub(crate) fn page_bytes(m: &Meta) -> Vec<u8> {
    let mut page = vec![0u8; super::BLCKSZ];
    // SAFETY: a whole page of our own memory.
    unsafe { format_page(page.as_mut_ptr(), &encode(m), Stamp::new(Kind::Meta, 0, 0, pg_sys::InvalidBlockNumber)) };
    page
}

#[cfg(test)]
mod position_tests {
    use super::PendingPos;
    use std::cmp::Ordering::{Equal, Greater, Less};

    fn at(ordinal: u32, offset: u16) -> PendingPos {
        PendingPos { block: 7, ordinal, offset }
    }

    /// R16: ordinals compare by serial-number arithmetic, across the wrap, then offsets.
    #[test]
    fn serial_cmp_wraps() {
        assert_eq!(at(u32::MAX, 5).serial_cmp(&at(0, 0)), Less);
        assert_eq!(at(0, 0).serial_cmp(&at(1, 0)), Less);
        assert_eq!(at(u32::MAX, 5).serial_cmp(&at(1, 0)), Less);
        assert_eq!(at(1, 0).serial_cmp(&at(u32::MAX, 5)), Greater);
        assert_eq!(at(7, 3).serial_cmp(&at(7, 4)), Less);
        assert_eq!(at(7, 4).serial_cmp(&at(7, 3)), Greater);
        // 2^31 - 1 pages apart, from either side of the wrap
        for base in [0u32, 5, u32::MAX - 3, 1 << 31] {
            let far = base.wrapping_add((1 << 31) - 1);
            assert_eq!(at(base, 9).serial_cmp(&at(far, 0)), Less, "{base}");
            assert_eq!(at(far, 0).serial_cmp(&at(base, 9)), Greater, "{base}");
        }
        assert_eq!(at(u32::MAX, 5).serial_cmp(&at(u32::MAX, 5)), Equal);
        assert_eq!(at(0, 0).serial_cmp(&at(0, 0)), Equal);
    }
}

#[cfg(test)]
mod count_tests {
    use super::*;

    /// The metapage's in-flight counts set to u32::MAX with nothing after them (task 2 review,
    /// Important 3): index-corrupted, refused before anything is sized by the count.
    #[test]
    fn corrupt_counts_are_refused_before_allocating() {
        let meta = Meta { layout_version: LAYOUT_VERSION, ..Default::default() };
        let claimed = Meta { in_flight: vec![Claim { owner: pg_sys::TransactionId::from(5u32), pages: Runs::default(), unused: Runs::default() }], ..meta.clone() };
        let mut bad = Vec::new();
        for (what, m) in [("claims", meta), ("a claim's runs", claimed)] {
            let mut b = encode(&m);
            let at = b.len() - 4;
            b[at..].copy_from_slice(&u32::MAX.to_le_bytes());
            let (r, biggest) = crate::alloc_probe::raised(|| decode(&b, false));
            match r {
                Err((_, PgSqlErrorCode::ERRCODE_INDEX_CORRUPTED)) if biggest < 1 << 20 => {}
                r => bad.push(format!("{what}: {:?} after asking for {biggest} bytes at once", r.map(|_| ()))),
            }
        }
        assert!(bad.is_empty(), "{bad:#?}");
    }
}

#[cfg(test)]
mod retired_at_tests {
    use super::*;

    /// The last publication's id is there or not by the metapage's length alone: any value is one,
    /// 0 too, and what comes before it is byte for byte what a build without it writes.
    #[test]
    fn a_publication_id_is_there_by_the_length() {
        let claim = Claim { owner: pg_sys::TransactionId::from(5u32), pages: Runs::from_runs(vec![(7, 2)]), unused: Runs::default() };
        for in_flight in [Vec::new(), vec![claim]] {
            let without = Meta { layout_version: LAYOUT_VERSION, in_flight, ..Default::default() };
            let old = encode(&without);
            assert_eq!(decode(&old, false), without);
            for id in [0, 1, u64::MAX] {
                let with = Meta { retired_at: Some(id), ..without.clone() };
                let new = encode(&with);
                assert_eq!((new.len(), &new[..old.len()]), (old.len() + 8, &old[..]), "{id}");
                assert_eq!(decode(&new, false), with, "{id}");
            }
        }
    }
}
