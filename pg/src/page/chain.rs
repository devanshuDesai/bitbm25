//! Page chains: a run of bytes (a segment, an exclusion, a manifest) as stamped pages linked
//! through their stamps. `ChainWriter` is an `io::Write`, so the engine's `write_to` writes into
//! pages directly; `read_chain` copies a chain back, checking every stamp under its buffer lock.

use std::collections::VecDeque;
use std::io::{self, Write};

use pgrx::prelude::*;
use pgrx::PgRelation;

use super::alloc::{claim, Claim, Runs};
use super::stamp::{self, Kind, Stamp};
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
        }
    }

    fn next_block(&mut self) -> pg_sys::BlockNumber {
        match &mut self.mode {
            WriteMode::Bulk(b) => {
                b.next += 1;
                b.next - 1
            }
            WriteMode::Shared => {
                if self.unused.is_empty() {
                    assert!(!self.preset, "a chain outgrew the pages given for it");
                    let c = claim(self.rel, CLAIM.max(self.pages / 4));
                    self.unused.extend(c.pages.pages());
                    self.claims.push(c);
                }
                self.unused.pop_front().expect("just claimed")
            }
        }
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
            None => self.next_block(),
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
                    None => self.next_block(),
                };
                let next = self.next_block();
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
    /// A page's stamp isn't what the chain's next page must have: the page was reused.
    StampMismatch { block: pg_sys::BlockNumber, expected: Stamp, found: Stamp },
    /// The chain held another number of bytes than its reference says.
    Length { expected: u64, found: u64 },
}

/// Calls `each` with every page's data in order, checking stamps.
fn walk(rel: &PgRelation, r: &ChainRef, kind: Kind, mut each: impl FnMut(&[u8])) -> Result<(), ReadError> {
    let (mut block, mut total) = (r.first, 0u64);
    for ordinal in 0..r.pages {
        pgrx::check_for_interrupts(); // (held off while the caller holds a buffer lock)
        if ordinal == 1 {
            // between a chain's first page and its second, with no page locked: where the tests
            // pause a reader while the pages ahead of it are reused
            crate::inject::injection_point(c"bitbm25-chain-after-first-page");
        }
        let b = Buf::read(rel.as_ptr(), block, pg_sys::BUFFER_LOCK_SHARE);
        // SAFETY: the locked page; nothing from it is used before its stamp is checked.
        let found = unsafe { stamp::get(b.page()) };
        let expected = Stamp::new(kind, r.chain_id, ordinal, found.next);
        if found != expected {
            return Err(ReadError::StampMismatch { block, expected, found });
        }
        // SAFETY: as above.
        let data = unsafe { page_data(b.page()) };
        total += data.len() as u64;
        each(data);
        block = found.next;
    }
    match total == r.bytes {
        true => Ok(()),
        false => Err(ReadError::Length { expected: r.bytes, found: total }),
    }
}

pub(crate) fn read_chain(rel: &PgRelation, r: &ChainRef, kind: Kind) -> Result<AlignedBytes, ReadError> {
    let mut words = vec![0u64; (r.bytes as usize).div_ceil(8)];
    let mut at = 0usize;
    {
        // SAFETY: the Vec<u64> is `words.len() * 8` bytes we may write.
        let out = unsafe { std::slice::from_raw_parts_mut(words.as_mut_ptr().cast::<u8>(), words.len() * 8) };
        walk(rel, r, kind, |data| {
            let end = (at + data.len()).min(out.len());
            out[at..end].copy_from_slice(&data[..end - at]);
            at += data.len();
        })?;
    }
    Ok(AlignedBytes(words, r.bytes as usize))
}

pub(crate) fn copy_chain(rel: &PgRelation, r: &ChainRef, kind: Kind, w: &mut impl Write) -> Result<io::Result<()>, ReadError> {
    let mut result = Ok(());
    walk(rel, r, kind, |data| {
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
            ReadError::StampMismatch { block, .. } => format!("Block {block} holds a page of another chain or kind than the one being read."),
            ReadError::Length { expected, found } => format!("The chain holds {found} bytes where its reference says {expected}."),
            #[allow(unreachable_patterns)]
            _ => "A page of the chain is not what its reference says.".to_string(),
        }
    }
}

pub(crate) fn stamp_mismatch_error(e: ReadError) -> ! {
    // SAFETY: a plain read of the recovery state.
    if unsafe { pg_sys::RecoveryInProgress() } {
        crate::diag::Diag::new("replica-page-reused", PgSqlErrorCode::ERRCODE_T_R_SERIALIZATION_FAILURE, "replay reused pages this query was reading; retry")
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
    let b = Buf::read(rel.as_ptr(), block, pg_sys::BUFFER_LOCK_SHARE);
    // SAFETY: a locked page.
    unsafe { page_data(b.page()).len() }
}
