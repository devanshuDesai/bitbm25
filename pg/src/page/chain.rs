//! Page chains: a run of bytes (a segment, an exclusion, a manifest) as stamped pages linked
//! through their stamps. `ChainWriter` is an `io::Write`, so the engine's `write_to` writes into
//! pages directly; `read_chain` copies a chain back, checking every stamp under its buffer lock.

use std::collections::VecDeque;
use std::io::{self, Write};

use pgrx::prelude::*;
use pgrx::PgRelation;

use super::alloc::{claim, claim_admitted, Claim, Runs};
use super::stamp::{Kind, Stamp};
use super::blocks::Walk;
use super::{critical, format_page, page_data, Buf, CAPACITY};

/// Where a chain is: its first page, id, length in bytes and pages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ChainRef {
    pub(crate) first: pg_sys::BlockNumber,
    pub(crate) chain_id: u64,
    pub(crate) bytes: u64,
    pub(crate) pages: u32,
}

impl Default for ChainRef {
    fn default() -> Self {
        ChainRef::none()
    }
}

impl ChainRef {
    pub(crate) fn none() -> ChainRef {
        ChainRef { first: pg_sys::InvalidBlockNumber, chain_id: 0, bytes: 0, pages: 0 }
    }
}

/// How a writer gets its pages and writes them.
pub(crate) enum WriteMode<'a> {
    /// The build of a new relation no other backend sees yet: Postgres's bulk writer, pages
    /// numbered by the build in order (no claims), logged whole when the build finishes.
    Bulk(&'a mut Bulk),
    /// Any later writer: claimed pages through shared buffers, with a bulk-write ring so a large
    /// chain doesn't evict the cache, each page logged whole.
    Shared,
}

/// A build's bulk writer and the next block it hands out.
pub(crate) struct Bulk {
    pub(crate) state: *mut pg_sys::BulkWriteState,
    pub(crate) next: pg_sys::BlockNumber,
}

/// Pages claimed at a time, at least: a chain claims a quarter of its length so far when that is
/// more. Each claim can be a run of its own in the metapage (other writers extend the file in
/// between), and the metapage holds about a thousand runs; growing steps keep a chain of any
/// length within a few dozen, for at most a quarter more pages claimed than written.
const CLAIM: u32 = 64;

pub(crate) struct ChainWriter<'a> {
    rel: &'a PgRelation,
    kind: Kind,
    chain_id: u64,
    mode: WriteMode<'a>,
    strategy: pg_sys::BufferAccessStrategy,
    page: Vec<u8>, // the data of the page being filled
    at: Option<pg_sys::BlockNumber>,
    first: pg_sys::BlockNumber,
    pages: u32,
    bytes: u64,
    crc: crc32fast::Hasher,
    claims: Vec<Claim>,
    unused: VecDeque<pg_sys::BlockNumber>,
    preset: bool, // pages given up front: never claims more
    /// Asked with the manifest's encoded size before each claim, which decodes it (`admitting`).
    admit: Option<&'a dyn Fn(u64) -> bool>,
}

/// Why an `admitting` writer stopped: its next claim was refused, and claimed nothing. What it
/// claimed before is its caller's to give back (`ChainWriter::abandon`).
#[derive(Debug)]
pub(crate) struct Unadmitted;

impl std::fmt::Display for Unadmitted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a claim for the chain was refused at the manifest's size")
    }
}

impl std::error::Error for Unadmitted {}

impl Unadmitted {
    pub(crate) fn is(e: &io::Error) -> bool {
        e.get_ref().is_some_and(|i| i.is::<Unadmitted>())
    }
}

impl<'a> ChainWriter<'a> {
    /// A writer onto exactly these pages, already claimed (the manifest's own chain).
    pub(crate) fn with_pages(rel: &'a PgRelation, kind: Kind, chain_id: u64, pages: Vec<pg_sys::BlockNumber>) -> ChainWriter<'a> {
        let mut w = ChainWriter::new(rel, kind, chain_id, WriteMode::Shared);
        w.unused = pages.into();
        w.preset = true;
        w
    }

    pub(crate) fn new(rel: &'a PgRelation, kind: Kind, chain_id: u64, mode: WriteMode<'a>) -> ChainWriter<'a> {
        // SAFETY: a bulk-write ring, freed when the writer is dropped; none in an autovacuum
        // worker, whose I/O statistics have no bulk-write context (an assert-enabled server
        // aborts it). FreeAccessStrategy takes NULL.
        let strategy = unsafe {
            if pg_sys::MyBackendType == pg_sys::BackendType::B_AUTOVAC_WORKER {
                std::ptr::null_mut()
            } else {
                pg_sys::GetAccessStrategy(pg_sys::BufferAccessStrategyType::BAS_BULKWRITE)
            }
        };
        ChainWriter {
            rel,
            kind,
            chain_id,
            mode,
            strategy,
            page: Vec::with_capacity(CAPACITY),
            at: None,
            first: pg_sys::InvalidBlockNumber,
            pages: 0,
            bytes: 0,
            crc: crc32fast::Hasher::new(),
            claims: Vec::new(),
            unused: VecDeque::new(),
            preset: false,
            admit: None,
        }
    }

    /// This writer, each of its claims made only if `admit` takes the manifest's encoded size then:
    /// a write that needs one refused fails with `Unadmitted`.
    pub(crate) fn admitting(mut self, admit: &'a dyn Fn(u64) -> bool) -> ChainWriter<'a> {
        self.admit = Some(admit);
        self
    }

    /// What a writer that gives up has claimed.
    pub(crate) fn abandon(mut self) -> Vec<Claim> {
        std::mem::take(&mut self.claims)
    }

    fn next_block(&mut self) -> io::Result<pg_sys::BlockNumber> {
        Ok(match &mut self.mode {
            WriteMode::Bulk(b) => {
                b.next += 1;
                b.next - 1
            }
            WriteMode::Shared => {
                if self.unused.is_empty() {
                    assert!(!self.preset, "a chain outgrew the pages given for it");
                    #[cfg(any(test, feature = "pg_test"))]
                    test_claims::before(self.claims.len());
                    let n = CLAIM.max(self.pages / 4);
                    let c = match self.admit {
                        None => claim(self.rel, n),
                        Some(admit) => claim_admitted(self.rel, n, admit).ok_or_else(|| io::Error::other(Unadmitted))?,
                    };
                    self.unused.extend(c.pages.pages());
                    self.claims.push(c);
                }
                self.unused.pop_front().expect("just claimed")
            }
        })
    }

    /// Writes the page being filled to `block`, linking it to `next`.
    fn put(&mut self, block: pg_sys::BlockNumber, next: pg_sys::BlockNumber) {
        let s = Stamp::new(self.kind, self.chain_id, self.pages, next);
        let data = &self.page[..self.page.len().min(CAPACITY)];
        // SAFETY: a page we own, written whole: through the bulk writer, or zeroed and locked in a
        // shared buffer and logged as a full image.
        unsafe {
            match &mut self.mode {
                WriteMode::Bulk(b) => {
                    let buf = pg_sys::smgr_bulk_get_buf(b.state);
                    format_page(buf.cast(), data, s);
                    pg_sys::smgr_bulk_write(b.state, block, buf, true);
                }
                WriteMode::Shared => {
                    let b = Buf::zeroed(self.rel.as_ptr(), block, self.strategy);
                    critical(|| {
                        format_page(b.page(), data, s);
                        pg_sys::MarkBufferDirty(b.buf);
                        if super::needs_wal(self.rel) {
                            pg_sys::log_newpage_buffer(b.buf, true);
                        }
                    });
                }
            }
        }
        if self.pages == 0 {
            self.first = block;
        }
        self.pages += 1;
    }

    /// Writes what is left and says where the chain is, its bytes' CRC32, and the claims it made
    /// (pages of them it didn't use stay in them, for the publishing swap to free).
    pub(crate) fn finish(mut self) -> io::Result<(ChainRef, u32, Vec<Claim>)> {
        let block = match self.at {
            Some(b) => b,
            None => self.next_block()?, // the chain's first claim: no other is lost with the writer
        };
        self.put(block, pg_sys::InvalidBlockNumber);
        let r = ChainRef { first: self.first, chain_id: self.chain_id, bytes: self.bytes, pages: self.pages };
        let crc = std::mem::take(&mut self.crc).finalize();
        let mut claims = std::mem::take(&mut self.claims);
        let left = Runs::from_pages(self.unused.iter().copied());
        for c in &mut claims {
            c.unused = c.pages.both(&left);
        }
        Ok((r, crc, claims))
    }
}

/// Tests: what else happens while a chain is written.
#[cfg(any(test, feature = "pg_test"))]
pub(crate) mod test_claims {
    use std::cell::Cell;

    thread_local! {
        /// Run once, before the claim a writer makes after this many.
        pub(crate) static BEFORE: Cell<Option<(usize, fn())>> = const { Cell::new(None) };
        /// The claims writers have asked for since it ran, that one included.
        pub(crate) static SINCE: Cell<usize> = const { Cell::new(0) };
    }

    pub(super) fn before(made: usize) {
        match BEFORE.get() {
            Some((n, f)) if n == made => {
                BEFORE.set(None);
                f();
                SINCE.set(1);
            }
            _ => SINCE.set(SINCE.get() + 1),
        }
    }
}

impl Write for ChainWriter<'_> {
    fn write(&mut self, mut data: &[u8]) -> io::Result<usize> {
        let n = data.len();
        self.crc.update(data);
        self.bytes += n as u64;
        while !data.is_empty() {
            // A page is written once more data follows it, so that its link can name the next page.
            if self.page.len() == CAPACITY {
                let block = match self.at {
                    Some(b) => b,
                    None => self.next_block()?,
                };
                let next = self.next_block()?;
                self.put(block, next);
                self.page.clear();
                self.at = Some(next);
            }
            let take = (CAPACITY - self.page.len()).min(data.len());
            self.page.extend_from_slice(&data[..take]);
            data = &data[take..];
        }
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for ChainWriter<'_> {
    fn drop(&mut self) {
        // SAFETY: the ring made in `new`.
        unsafe { pg_sys::FreeAccessStrategy(self.strategy) }
    }
}

/// `bytes` as a new chain of `kind` on exactly the pages they need, claimed under this
/// transaction; `claimed` runs once the claim is recorded, before any page is written. Returns
/// the chain, its bytes' CRC32, and the claim for the swap that publishes it.
pub(crate) fn write_exact(rel: &PgRelation, kind: Kind, bytes: &[u8], claimed: impl FnOnce()) -> (ChainRef, u32, Claim) {
    let id = super::meta::new_chain_id(rel);
    let c = claim(rel, bytes.len().div_ceil(CAPACITY).max(1) as u32);
    claimed();
    let mut w = ChainWriter::with_pages(rel, kind, id, c.pages.pages().collect());
    w.write_all(bytes).expect("writing pages");
    let (chain, crc, _) = w.finish().expect("writing pages");
    (chain, crc, c)
}

/// A chain's bytes, 8-aligned (backed by u64 words), as `Segment::from_bytes` takes them.
pub(crate) struct AlignedBytes(Vec<u64>, usize);

impl AsRef<[u8]> for AlignedBytes {
    fn as_ref(&self) -> &[u8] {
        // SAFETY: the Vec<u64> holds at least `self.1` initialised bytes.
        unsafe { std::slice::from_raw_parts(self.0.as_ptr().cast(), self.1) }
    }
}

#[derive(Debug)]
pub(crate) enum ReadError {
    /// A link names a block no reference may name, or a page that isn't the chain's next.
    Link { ordinal: u32, block: pg_sys::BlockNumber, why: &'static str },
    /// The reference itself can't be right (pages and bytes that disagree, or past the file).
    Shape { why: &'static str },
    /// The chain held another number of bytes than its reference says.
    Length { expected: u64, found: u64 },
    /// Every page read was as its reference says, but since `generation` replay has changed the index
    /// so often that one of them could be another's (`view::accept_range`).
    Overtaken { generation: u64 },
}

/// A `ReadError` on its way up through a query's reads, which return one pointer for it: what they
/// return is no larger than what they read.
pub(crate) type Mismatch = Box<ReadError>;

/// The most a chain read allocates before it has read the pages that hold the bytes (C11).
const UP_FRONT: u64 = 1 << 20;

/// The largest buffer a chain read held (test builds: `test_read_chain`'s peak).
#[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
pub(crate) static READ_PEAK: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Calls `each` with every page's block and data in order, through `Walk::read`: links, stamps,
/// terminators and the bytes each page may hold checked, nothing read past `bound`.
pub(crate) fn walk(rel: &PgRelation, r: &ChainRef, kind: Kind, bound: u32, each: impl FnMut(pg_sys::BlockNumber, &[u8])) -> Result<(), ReadError> {
    walk_until(rel, r, kind, bound, &mut |_| false, each).map(|_| ())
}

/// `walk`, asking `stop_at(ordinal)` before each page after the first: Ok(false) once it says
/// stop (the inserter's planning, whose hold-off makes the ordinary check inert: finding 2).
fn walk_until(rel: &PgRelation, r: &ChainRef, kind: Kind, bound: u32, stop_at: &mut dyn FnMut(u32) -> bool, mut each: impl FnMut(pg_sys::BlockNumber, &[u8])) -> Result<bool, ReadError> {
    if r.pages == 0 {
        return if r.bytes == 0 { Ok(true) } else { Err(ReadError::Shape { why: "a chain of no pages holds bytes" }) };
    }
    if r.pages >= bound {
        return Err(ReadError::Shape { why: "a chain of more pages than the index has" });
    }
    if r.bytes > r.pages as u64 * CAPACITY as u64 {
        return Err(ReadError::Shape { why: "a chain holds more bytes than its pages can" });
    }
    let mut w = Walk::chain(kind, r.chain_id, r.pages, bound);
    let (mut block, mut total) = (r.first, 0u64);
    for ordinal in 0..r.pages {
        if ordinal > 0 && stop_at(ordinal) {
            return Ok(false);
        }
        pgrx::check_for_interrupts(); // (held off while the caller holds a buffer lock)
        if ordinal == 1 {
            // between a chain's first page and its second, with no page locked: where the tests
            // pause a reader while the pages ahead of it are reused
            crate::inject::injection_point(c"bitbm25-chain-after-first-page");
            #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
            crate::mutations::pause_chain(r.chain_id, block);
        }
        block = w.read(rel, block, |page, s| {
            // SAFETY: the page `read` checked and holds locked.
            let data = unsafe { page_data(page.as_ptr()) };
            total += data.len() as u64;
            if total <= r.bytes {
                each(block, data);
            }
            s.next
        })?;
        #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
        crate::mutations::op_done(crate::mutations::Op::Page);
        if total > r.bytes {
            return Err(ReadError::Length { expected: r.bytes, found: total });
        }
    }
    match total == r.bytes {
        true => Ok(true),
        false => Err(ReadError::Length { expected: r.bytes, found: total }),
    }
}

/// Grows `words` to hold `end` bytes of a chain of `total` bytes (`walk` passes none past it):
/// its capacity grows only once the pages read fill it (H1), doubling but never past `total`, so
/// a read holds at most its chain's bytes and twice the bytes it has read past its first
/// allocation, and while it grows the old block and the new, under twice them (A1, K_READ).
fn grow(words: &mut Vec<u64>, end: usize, total: u64) {
    let need = end.div_ceil(8);
    if need > words.capacity() {
        let cap = words.capacity().saturating_mul(2).min(usize::try_from(total.div_ceil(8)).unwrap_or(usize::MAX)).max(need);
        words.reserve_exact(cap - words.len());
    }
    if need > words.len() {
        words.resize(need, 0);
    }
}

/// A chain's bytes, allocated as the pages are read: at most min(bytes, 1 MiB) up front, then
/// grown by `grow`.
pub(crate) fn read_chain(rel: &PgRelation, r: &ChainRef, kind: Kind, bound: u32) -> Result<AlignedBytes, ReadError> {
    let mut words: Vec<u64> = Vec::with_capacity(r.bytes.min(UP_FRONT).div_ceil(8) as usize);
    let mut at = 0usize;
    walk(rel, r, kind, bound, |_, data| {
        let end = at + data.len();
        if end > words.len() * 8 {
            grow(&mut words, end, r.bytes);
            #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
            READ_PEAK.fetch_max(words.capacity() * 8, std::sync::atomic::Ordering::Relaxed);
        }
        // SAFETY: the Vec<u64> holds `words.len() * 8 >= end` initialised bytes.
        let out = unsafe { std::slice::from_raw_parts_mut(words.as_mut_ptr().cast::<u8>(), words.len() * 8) };
        out[at..end].copy_from_slice(data);
        at = end;
    })?;
    Ok(AlignedBytes(words, r.bytes as usize))
}

/// A chain's bytes and its pages (the manifest's, for `check_runs`).
pub(crate) fn read_chain_pages(rel: &PgRelation, r: &ChainRef, kind: Kind, bound: u32) -> Result<(AlignedBytes, Vec<pg_sys::BlockNumber>), ReadError> {
    read_chain_pages_until(rel, r, kind, bound, &mut |_| false).map(|read| read.expect("never stopped"))
}

/// `read_chain_pages` through `walk_until`: None once `stop_at` says stop.
pub(crate) fn read_chain_pages_until(rel: &PgRelation, r: &ChainRef, kind: Kind, bound: u32, stop_at: &mut dyn FnMut(u32) -> bool) -> Result<Option<(AlignedBytes, Vec<pg_sys::BlockNumber>)>, ReadError> {
    let mut pages = Vec::new();
    let mut words: Vec<u64> = Vec::with_capacity(r.bytes.min(UP_FRONT).div_ceil(8) as usize);
    let mut at = 0usize;
    let whole = walk_until(rel, r, kind, bound, stop_at, |block, data| {
        pages.push(block);
        let end = at + data.len();
        grow(&mut words, end, r.bytes);
        // SAFETY: as in `read_chain`.
        let out = unsafe { std::slice::from_raw_parts_mut(words.as_mut_ptr().cast::<u8>(), words.len() * 8) };
        out[at..end].copy_from_slice(data);
        at = end;
    })?;
    Ok(whole.then(|| (AlignedBytes(words, r.bytes as usize), pages)))
}

pub(crate) fn copy_chain(rel: &PgRelation, r: &ChainRef, kind: Kind, bound: u32, w: &mut impl Write) -> Result<io::Result<()>, ReadError> {
    let mut result = Ok(());
    walk(rel, r, kind, bound, |_, data| {
        if result.is_ok() {
            result = w.write_all(data);
        }
    })?;
    Ok(result)
}

/// Raises the error a stamp mismatch is: corruption on a primary; during recovery, replay reusing
/// pages a query was reading, which the client should retry (spec "Replicas").
impl ReadError {
    /// What went wrong, for an error's DETAIL (the full stamps go to the server log).
    pub(crate) fn summary(&self) -> String {
        match self {
            ReadError::Link { ordinal, block, why } => format!("The link to page {ordinal} of the chain, block {block}, {why}."),
            ReadError::Shape { why } => format!("The chain's reference is impossible: {why}."),
            ReadError::Length { expected, found } => format!("The chain holds {found} bytes where its reference says {expected}."),
            ReadError::Overtaken { generation } => format!("The query read the index's pending rows at generation {generation}; replay has moved it too far since."),
        }
    }
}

pub(crate) fn stamp_mismatch_error(e: ReadError) -> ! {
    stamp_mismatch_error_in(e, false)
}

/// A page that isn't what its reference says: replay's reuse, a serialization failure to retry,
/// when recovery is in progress or the read began during it (`began_in_recovery`, R16: a server
/// promoted while the read ran); corruption otherwise.
pub(crate) fn stamp_mismatch_error_in(e: ReadError, began_in_recovery: bool) -> ! {
    // SAFETY: a plain read of the recovery state.
    if began_in_recovery || unsafe { pg_sys::RecoveryInProgress() } {
        let what = if matches!(e, ReadError::Overtaken { .. }) { "replay may have reused pages this query was reading; retry" } else { "replay reused pages this query was reading; retry" };
        crate::diag::Diag::new("replica-page-reused", PgSqlErrorCode::ERRCODE_T_R_SERIALIZATION_FAILURE, what)
            .detail(e.summary())
            .hint("Run the statement again.")
            .detail_log(format!("{e:?}"))
            .raise();
    }
    crate::diag::Diag::new("index-corrupted", PgSqlErrorCode::ERRCODE_DATA_CORRUPTED, "bitbm25 index page chain is corrupt")
        .detail(e.summary())
        .hint("Run REINDEX INDEX on the index; bitbm25.verify(index) checks its current data.")
        .detail_log(format!("{e:?}"))
        .raise()
}

/// The data length of block `block` (test helper).
#[cfg(any(test, feature = "pg_test"))]
pub(crate) fn page_data_len(rel: &PgRelation, block: pg_sys::BlockNumber) -> usize {
    let b = Buf::read(rel.as_ptr(), block, super::Lock::Share);
    // SAFETY: a locked page.
    unsafe { page_data(b.page()).len() }
}
