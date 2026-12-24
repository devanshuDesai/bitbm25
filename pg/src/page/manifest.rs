//! The manifest: the segment list, the retired chains and the free list, as a chain of pages,
//! replaced copy-on-write (a new chain, then one metapage update). Every change is a delta,
//! applied to the manifest as it is when the change is published, under the structure lock and
//! then the metapage's exclusive lock (spec "Manifest swaps are deltas").
//!
//! A page is free when the manifest lists it as free and no in-flight claim holds it, so a claim
//! never has to rewrite the manifest: the swap that publishes it does.

use std::io::Write;

use pgrx::prelude::*;
use pgrx::PgRelation;

use super::alloc::{claim_for_swap, owner_kind, Claim, OwnerKind, Runs, PENDING_OWNER, RELEASED_OWNER};
use super::blocks::check_runs;
use super::chain::{read_chain_pages, read_chain_pages_until, stamp_mismatch_error, stamp_mismatch_error_in, walk, ChainRef, ChainWriter, Mismatch};
use super::meta::{new_chain_id, read_meta, update_meta_lsn, Meta, PendingPos};
use super::stamp::Kind;
use crate::cache::Publishable;

/// One segment as the manifest records it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SegmentEntry {
    pub(crate) chain: ChainRef,
    pub(crate) rows: u64,
    pub(crate) format_version: u32,
    pub(crate) exclusion: Option<ChainRef>,
    pub(crate) excluded: u64,
    pub(crate) exclusion_crc: u32,
    /// The CRC32 of the segment's bytes (`ChainWriter::finish`): names its cache file, checks copies.
    pub(crate) header_crc: u32,
    /// The pages its chain is written on, so that retiring it reads none of them.
    pub(crate) pages: Runs,
}

impl SegmentEntry {
    pub(crate) fn stats(&self) -> bitbm25::SegmentStats {
        bitbm25::SegmentStats::new(self.rows, self.excluded, self.chain.bytes)
    }
}

/// A chain no longer in the manifest, kept until no snapshot that could read it is open.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Retired {
    pub(crate) pages: Runs,
    /// `ReadNextFullTransactionId()` as the swap that unlinked it was published, or
    /// `AT_PUBLICATION`, in the manifest which that swap wrote (`settle` resolves it).
    pub(crate) horizon: u64,
    /// For a segment: (chain id, header CRC), which name its cache file.
    pub(crate) cache: Option<(u64, u32)>,
}

/// The horizon of a chain retired by the swap that wrote the manifest: the id that swap read as it
/// published it, which the metapage holds (`Meta::retired_at`), since the manifest was written
/// before. `GlobalVisCheckRemovableFullXid` never passes it, so a build that takes it for an id
/// leaves the pages alone.
pub(crate) const AT_PUBLICATION: u64 = u64::MAX;

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Manifest {
    pub(crate) segments: Vec<SegmentEntry>, // oldest first
    pub(crate) retired: Vec<Retired>,
    pub(crate) free: Runs,
}

/// What a flush took off the pending list: where the list now starts, how much it flushed, and
/// the pages that held it (pending pages before the new head's, and long texts' own chains).
pub(crate) struct Flushed {
    pub(crate) head: PendingPos,
    pub(crate) rows: u64,
    pub(crate) bytes: u64,
    pub(crate) pages: Vec<pg_sys::BlockNumber>,
    pub(crate) overflow: Vec<ChainRef>,
}

pub(crate) enum Delta {
    /// New segments, all published by this one swap: a build's, or a flush's (one per key range
    /// its rows touch, spec §5) with what it flushed, so a crash leaves every one of them and the
    /// moved pending head, or none.
    AddSegments { segs: Vec<Publishable>, flushed: Option<Flushed>, claims: Vec<Claim> },
    /// A bulk delete's exclusions, each published only if its segment is still in the manifest
    /// with the exclusion it replaces; else none is and the swap is refused (R8).
    ReplaceExclusions { exclusions: Vec<ExclusionUpdate>, claims: Vec<Claim> },
    /// A merge: its inputs leave, and its output (none when no row of them was left) stands where
    /// the first of them stood; only if every input is still in the manifest with the exclusion
    /// its merger read, else nothing changes and the swap is refused (R8).
    ReplaceSegments { inputs: Vec<MergeInput>, output: Option<Publishable>, claims: Vec<Claim> },
    Recycle,
    ReclaimInFlight,
    /// A new schema descriptor chain (written on the claim's pages) in place of the current one.
    ReplaceSchema { chain: ChainRef, claim: Claim },
}

/// A merge's input as its merger read it (R8): its segment's chain id and its exclusion's (None:
/// none). A swap replaces it only while the manifest holds exactly that.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct MergeInput {
    pub(crate) chain_id: u64,
    pub(crate) exclusion: Option<u64>,
}

impl MergeInput {
    pub(crate) fn of(e: &SegmentEntry) -> MergeInput {
        MergeInput { chain_id: e.chain.chain_id, exclusion: e.exclusion.map(|c| c.chain_id) }
    }
}

/// The inputs' chain ids, sorted (test builds count the comparisons).
fn sorted_ids(inputs: &[MergeInput]) -> Vec<u64> {
    let mut ids: Vec<u64> = inputs.iter().map(|i| i.chain_id).collect();
    ids.sort_unstable_by(|a, b| {
        #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
        crate::page::alloc::work::add(|w| w.input_sort_cmps += 1);
        a.cmp(b)
    });
    ids
}

/// Whether `m` holds every input as it was read: each entry looked up once among the inputs
/// sorted by chain id, and the inputs matched counted (RC-I20; chain ids are unique in a manifest).
fn all_current(inputs: &[MergeInput], m: &Manifest) -> bool {
    let mut sorted: Vec<&MergeInput> = inputs.iter().collect();
    sorted.sort_unstable_by(|a, b| {
        #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
        crate::page::alloc::work::add(|w| w.input_sort_cmps += 1);
        a.chain_id.cmp(&b.chain_id)
    });
    let bits = u64::from(usize::BITS - sorted.len().leading_zeros());
    let mut matched = 0;
    for s in &m.segments {
        #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
        crate::page::alloc::work::add(|w| w.stale_cmps += bits);
        let _ = bits;
        if let Ok(k) = sorted.binary_search_by(|i| i.chain_id.cmp(&s.chain.chain_id)) {
            if *sorted[k] == MergeInput::of(s) {
                matched += 1;
            }
        }
    }
    matched == sorted.len()
}

/// A bulk delete's new exclusion of `segment` (R8): its chain, rows and CRC, in place of the
/// exclusion chain `replaces` (None: the segment had none).
#[derive(Clone, Debug)]
pub(crate) struct ExclusionUpdate {
    pub(crate) segment: u64,
    pub(crate) replaces: Option<u64>,
    pub(crate) chain: ChainRef,
    pub(crate) excluded: u64,
    pub(crate) crc: u32,
}

// ---- bytes ----

fn put_chain(o: &mut Vec<u8>, c: &ChainRef) {
    o.extend_from_slice(&c.first.to_le_bytes());
    o.extend_from_slice(&c.chain_id.to_le_bytes());
    o.extend_from_slice(&c.bytes.to_le_bytes());
    o.extend_from_slice(&c.pages.to_le_bytes());
}

fn put_pages(o: &mut Vec<u8>, pages: &Runs) {
    let r = pages.runs();
    o.extend_from_slice(&(r.len() as u32).to_le_bytes());
    for &(start, len) in r {
        o.extend_from_slice(&start.to_le_bytes());
        o.extend_from_slice(&len.to_le_bytes());
    }
}

pub(crate) fn encode(m: &Manifest) -> Vec<u8> {
    let mut o = Vec::new();
    o.extend_from_slice(&(m.segments.len() as u32).to_le_bytes());
    for s in &m.segments {
        put_chain(&mut o, &s.chain);
        o.extend_from_slice(&s.rows.to_le_bytes());
        o.extend_from_slice(&s.format_version.to_le_bytes());
        o.push(s.exclusion.is_some() as u8);
        put_chain(&mut o, &s.exclusion.unwrap_or_default());
        o.extend_from_slice(&s.excluded.to_le_bytes());
        o.extend_from_slice(&s.exclusion_crc.to_le_bytes());
        o.extend_from_slice(&s.header_crc.to_le_bytes());
        put_pages(&mut o, &s.pages);
    }
    o.extend_from_slice(&(m.retired.len() as u32).to_le_bytes());
    for r in &m.retired {
        o.extend_from_slice(&r.horizon.to_le_bytes());
        o.push(r.cache.is_some() as u8);
        let (id, crc) = r.cache.unwrap_or_default();
        o.extend_from_slice(&id.to_le_bytes());
        o.extend_from_slice(&crc.to_le_bytes());
        put_pages(&mut o, &r.pages);
    }
    put_pages(&mut o, &m.free);
    o
}

struct In<'a>(&'a [u8]);
impl In<'_> {
    fn take<const N: usize>(&mut self) -> [u8; N] {
        let Some((h, rest)) = self.0.split_at_checked(N) else {
            crate::diag::Diag::new("index-corrupted", PgSqlErrorCode::ERRCODE_INDEX_CORRUPTED, "bitbm25 manifest is corrupt (too short)").hint("Run REINDEX INDEX on the index.").raise();
        };
        self.0 = rest;
        h.try_into().unwrap()
    }
    fn u8(&mut self) -> u8 {
        self.take::<1>()[0]
    }
    fn u32(&mut self) -> u32 {
        u32::from_le_bytes(self.take())
    }
    fn u64(&mut self) -> u64 {
        u64::from_le_bytes(self.take())
    }
    fn chain(&mut self) -> ChainRef {
        ChainRef { first: self.u32(), chain_id: self.u64(), bytes: self.u64(), pages: self.u32() }
    }
    /// A count of entries that each take at least `entry` bytes, refused past what the bytes left
    /// hold before anything is sized by it (a Vec collected from `0..n` reserves n entries).
    fn count(&mut self, entry: usize) -> u32 {
        let n = self.u32();
        if n as usize > self.0.len() / entry {
            crate::diag::Diag::new("index-corrupted", PgSqlErrorCode::ERRCODE_INDEX_CORRUPTED, "bitbm25 manifest is corrupt (a count past its bytes)").detail(format!("{n} entries of at least {entry} bytes each in {} bytes", self.0.len())).hint("Run REINDEX INDEX on the index.").raise();
        }
        n
    }
    fn pages(&mut self) -> Runs {
        let n = self.count(RUN_BYTES);
        Runs::from_runs((0..n).map(|_| (self.u32(), self.u32())).collect())
    }
    /// `pages`, `ask` told before each run the bytes decoded of the `len` there are.
    fn pages_asking(&mut self, len: usize, ask: &mut impl FnMut(usize) -> Result<(), Stopped>) -> Result<Runs, Stopped> {
        let n = self.count(RUN_BYTES);
        let mut runs = Vec::with_capacity(n as usize);
        for _ in 0..n {
            ask(len - self.0.len())?;
            runs.push((self.u32(), self.u32()));
        }
        Ok(Runs::from_runs(runs))
    }
}

/// Encoded sizes, the least each entry takes (`encode`): a run (start, length); a chain
/// reference; a segment entry with no runs; a retired entry with no runs.
pub(crate) const RUN_BYTES: usize = 8;
pub(crate) const CHAIN_BYTES: usize = 24;
pub(crate) const SEGMENT_BYTES: usize = CHAIN_BYTES + 8 + 4 + 1 + CHAIN_BYTES + 8 + 4 + 4 + 4;
pub(crate) const RETIRED_BYTES: usize = 8 + 1 + 8 + 4 + 4;

fn decode(b: &[u8]) -> Manifest {
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
    crate::page::alloc::work::add(|w| w.decodes += 1);
    let mut i = In(b);
    let n = i.count(SEGMENT_BYTES);
    let segments = (0..n)
        .map(|_| {
            let (chain, rows, format_version) = (i.chain(), i.u64(), i.u32());
            let (has, ex) = (i.u8() == 1, i.chain());
            SegmentEntry { chain, rows, format_version, exclusion: has.then_some(ex), excluded: i.u64(), exclusion_crc: i.u32(), header_crc: i.u32(), pages: i.pages() }
        })
        .collect();
    let n = i.count(RETIRED_BYTES);
    let retired = (0..n)
        .map(|_| {
            let horizon = i.u64();
            let (has, id, crc) = (i.u8() == 1, i.u64(), i.u32());
            Retired { horizon, cache: has.then_some((id, crc)), pages: i.pages() }
        })
        .collect();
    Manifest { segments, retired, free: i.pages() }
}

/// The bytes the inserter's planning decodes between two asks of its stop (R7): 1 MiB.
pub(crate) const DECODE_STRIDE: usize = 1 << 20;

/// A decode ended by its stop.
#[derive(Debug)]
pub(crate) struct Stopped;

/// Planning's ask for `decode_asking` (R7): `stop` once each DECODE_STRIDE bytes decoded.
fn every_stride(mut stop: impl FnMut() -> bool) -> impl FnMut(usize) -> Result<(), Stopped> {
    let mut next = DECODE_STRIDE;
    move |decoded| {
        if decoded < next {
            return Ok(());
        }
        next = decoded + DECODE_STRIDE;
        #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
        crate::mutations::at("decode");
        match stop() {
            true => Err(Stopped),
            false => Ok(()),
        }
    }
}

/// `decode` for the inserter's planning: `ask` told the bytes decoded so far before each record
/// (a segment entry, a retired entry, a run), an Err from it ending the decode (R7, Codex M1).
/// The same reads in the same order as `decode`, each collection reserved at its count as there;
/// every other reader decodes through `decode`, which asks nothing.
fn decode_asking(b: &[u8], mut ask: impl FnMut(usize) -> Result<(), Stopped>) -> Result<Manifest, Stopped> {
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
    crate::page::alloc::work::add(|w| w.decodes += 1);
    let len = b.len();
    let mut i = In(b);
    let n = i.count(SEGMENT_BYTES);
    let mut segments = Vec::with_capacity(n as usize);
    for _ in 0..n {
        ask(len - i.0.len())?;
        let (chain, rows, format_version) = (i.chain(), i.u64(), i.u32());
        let (has, ex) = (i.u8() == 1, i.chain());
        let (excluded, exclusion_crc, header_crc) = (i.u64(), i.u32(), i.u32());
        let pages = i.pages_asking(len, &mut ask)?;
        segments.push(SegmentEntry { chain, rows, format_version, exclusion: has.then_some(ex), excluded, exclusion_crc, header_crc, pages });
    }
    let n = i.count(RETIRED_BYTES);
    let mut retired = Vec::with_capacity(n as usize);
    for _ in 0..n {
        ask(len - i.0.len())?;
        let horizon = i.u64();
        let (has, id, crc) = (i.u8() == 1, i.u64(), i.u32());
        let pages = i.pages_asking(len, &mut ask)?;
        retired.push(Retired { horizon, cache: has.then_some((id, crc)), pages });
    }
    let free = i.pages_asking(len, &mut ask)?;
    Ok(Manifest { segments, retired, free })
}

/// Segment entries in the manifest's own encoding: what a parallel scan's leader hands its
/// workers, so each opens exactly the leader's segments and exclusions (R13).
pub(crate) fn entries_to_bytes(e: &[SegmentEntry]) -> Vec<u8> {
    encode(&Manifest { segments: e.to_vec(), ..Default::default() })
}

/// The entries `entries_to_bytes` wrote.
pub(crate) fn entries_from_bytes(b: &[u8]) -> Vec<SegmentEntry> {
    decode(b).segments
}

/// The manifest `meta` points at, its runs checked (`check_runs`): pages that aren't what the
/// reference says are replay's reuse when the metapage was read in recovery
/// (`Meta::read_in_recovery`), as `stamp_mismatch_error_in` has it.
pub(crate) fn read_manifest(rel: &PgRelation, meta: &Meta) -> Manifest {
    try_read_manifest(rel, meta).unwrap_or_else(|e| stamp_mismatch_error_in(*e, meta.read_in_recovery))
}

/// `read_manifest`, or what a page of it was instead.
pub(crate) fn try_read_manifest(rel: &PgRelation, meta: &Meta) -> Result<Manifest, Mismatch> {
    read_manifest_pages(rel, meta).map(|(m, ..)| m)
}

/// The manifest `meta` points at, and the pages free now (`check_runs`' set: its free list less
/// every in-flight claim's pages).
pub(crate) fn read_manifest_free(rel: &PgRelation, meta: &Meta) -> (Manifest, Runs) {
    let (m, _, free) = read_manifest_pages(rel, meta).unwrap_or_else(|e| stamp_mismatch_error_in(*e, meta.read_in_recovery));
    (m, free)
}

/// The pages the inserter's planning walks between stops: 128 (1 MiB).
pub(crate) const WALK_STRIDE: u32 = 128;

/// The manifest `meta` points at, its runs checked, read for the inserter's planning under its
/// hold-off (R7, finding 2): the walk asks `stop` every `WALK_STRIDE` pages, the decoding every
/// `DECODE_STRIDE` bytes (Codex M1), and once after `check_runs`, whose sorts
/// `INSERT_MANIFEST_BYTES` bounds; None once it says stop. Test builds log the
/// chain and its pages, and pause at `bitbm25-insert-merge-walk`, after the first page: planning's
/// walk alone, never a flush's.
pub(crate) fn read_manifest_with(rel: &PgRelation, meta: &Meta, stop: fn() -> bool) -> Option<Manifest> {
    if meta.manifest.pages == 0 && meta.manifest.bytes == 0 {
        return Some(Manifest::default());
    }
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
    let stride = crate::mutations::walk_stride().unwrap_or(WALK_STRIDE);
    #[cfg(not(any(test, feature = "pg_test", feature = "injection_points")))]
    let stride = WALK_STRIDE;
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
    crate::mutations::at("walk");
    let mut stop_at = |ordinal: u32| {
        #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
        if ordinal == 1 {
            pgrx::log!("bitbm25: planning walks manifest chain {} of {} pages", meta.manifest.chain_id, meta.manifest.pages);
            crate::inject::injection_point(c"bitbm25-insert-merge-walk");
        }
        ordinal % stride == 0 && stop()
    };
    let (bytes, pages) = match read_chain_pages_until(rel, &meta.manifest, Kind::Manifest, meta.blocks, &mut stop_at) {
        Ok(Some(read)) => read,
        Ok(None) => return None,
        Err(e) => stamp_mismatch_error_in(e, meta.read_in_recovery),
    };
    let Ok(m) = decode_asking(bytes.as_ref(), every_stride(stop)) else { return None };
    drop(bytes);
    check_runs(meta, &m, &Runs::from_pages(pages)).unwrap_or_else(|e| stamp_mismatch_error_in(e, meta.read_in_recovery));
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
    crate::mutations::at("decode");
    (!stop()).then_some(m)
}

/// The manifest `meta` points at, its own chain's pages and the pages free now.
fn read_manifest_pages(rel: &PgRelation, meta: &Meta) -> Result<(Manifest, Runs, Runs), Mismatch> {
    let (m, pages) = if meta.manifest.pages == 0 && meta.manifest.bytes == 0 {
        (Manifest::default(), Runs::default())
    } else {
        let (bytes, pages) = read_chain_pages(rel, &meta.manifest, Kind::Manifest, meta.blocks)?;
        (decode(bytes.as_ref()), Runs::from_pages(pages))
    };
    let free = check_runs(meta, &m, &pages)?;
    Ok((m, pages, free))
}

/// The pages of a chain, in order, walked through `Walk::read` (nothing read at or past `bound`);
/// at most 64 Ki of them allocated up front, both counts being the metapage's or the manifest's.
pub(crate) fn chain_pages(rel: &PgRelation, c: &ChainRef, kind: Kind, bound: u32) -> Vec<pg_sys::BlockNumber> {
    let mut out = Vec::with_capacity(c.pages.min(bound).min(1 << 16) as usize);
    walk(rel, c, kind, bound, |block, _| out.push(block)).unwrap_or_else(|e| stamp_mismatch_error(e));
    out
}

#[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
thread_local! {
    /// Pages the next swap retires, one entry each (`test_pad_manifest`: a manifest of many pages
    /// without a block of its own for each, which t/051 (s) needs to claim more than 64).
    pub(crate) static PAD_RETIRED: std::cell::RefCell<Vec<u32>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// The next transaction id: at least the xmin of every snapshot taken so far.
fn next_xid() -> u64 {
    // SAFETY: a plain read of the transaction counter.
    unsafe { pg_sys::ReadNextFullTransactionId() }.value
}

/// Retires these pages: theirs to read until no snapshot that could is open.
fn retire_pages(m: &mut Manifest, pages: Runs, cache: Option<(u64, u32)>) {
    if !pages.is_empty() {
        m.retired.push(Retired { pages, horizon: AT_PUBLICATION, cache });
    }
}

/// Gives `m`'s retired chains their horizons, `meta` being the metapage that names it: those the
/// last swap retired take the id it left there. Where it holds none, a build that read its horizons
/// before it published wrote last, and a reader can hold one of its manifests under an xmin past
/// them: every chain then takes the id read now. True if so: the manifest is to be written with
/// these horizons even if nothing else changes. The caller holds the structure lock.
pub(crate) fn settle(meta: &Meta, m: &mut Manifest) -> bool {
    let early = meta.retired_at.is_none() && !m.retired.is_empty();
    let id = meta.retired_at.unwrap_or_else(next_xid);
    for r in m.retired.iter_mut().filter(|r| early || r.horizon == AT_PUBLICATION) {
        r.horizon = id;
    }
    early
}

/// Retires a short chain (an exclusion, a manifest, a long text), walking it for its pages.
fn retire(rel: &PgRelation, m: &mut Manifest, c: &ChainRef, kind: Kind, bound: u32) {
    retire_pages(m, Runs::from_pages(chain_pages(rel, c, kind, bound)), None);
}

/// What a swap did: the chains it retired for good (their pages now free; segments' cache files
/// to delete), and whether it was refused (R8: an input or an exclusion it replaces had changed;
/// its claims are then published unused and nothing else changes).
pub(crate) struct Swapped {
    pub(crate) recycled: Vec<Retired>,
    pub(crate) refused: bool,
}

/// Applies `d` to the current manifest and publishes it: a new manifest chain, then one metapage
/// update (manifest pointer, generation + 1, the pending head and counts for a flush, the delta's
/// claims out of flight). The pending tail is never written. The caller holds the structure lock.
pub(crate) fn swap(rel: &PgRelation, d: Delta) -> Swapped {
    swap_then(rel, d, |_| {})
}

/// `swap`, with `on_commit` run right after the metapage is written, for a publication and a
/// refusal alike (a swap that publishes nothing runs none). It must not raise or allocate: it runs
/// once the swap is durable in the WAL buffers, before anything else can fail (write-path R7).
pub(crate) fn swap_then(rel: &PgRelation, d: Delta, on_commit: impl FnOnce(&Swapped)) -> Swapped {
    let _site = am_site!(A6);
    // (`Recycle` and `ReclaimInFlight` with nothing to do publish nothing: no new manifest)
    let meta = read_meta(rel);
    let mut m = read_manifest(rel, &meta);
    let restamped = settle(&meta, &mut m);
    #[cfg(feature = "measure")]
    let mut traced = crate::measure::Traced::of(&d, m.segments.len());
    let (mut published, mut moved, mut recycled, mut schema, mut refused) = (Vec::new(), None, Vec::new(), None, false);
    // a refused swap's claims: every page of theirs back to the free list
    let unused = |claims: Vec<Claim>| -> Vec<Claim> { claims.into_iter().map(|c| Claim { unused: c.pages.clone(), ..c }).collect() };
    let stale = matches!(&d, Delta::ReplaceSegments { inputs, .. } if !all_current(inputs, &m));
    // what cancelled writers gave back (`alloc::release`): freed by whichever swap publishes next,
    // and reason enough to publish
    let released: Option<Claim> = meta.in_flight.iter().find(|c| c.owner == RELEASED_OWNER).map(|c| Claim { unused: c.pages.clone(), ..c.clone() });
    match d {
        Delta::AddSegments { segs, flushed, claims } => {
            #[cfg(feature = "measure")]
            if let Some(t) = traced.as_mut() {
                t.added = segs.len();
            }
            m.segments.extend(segs.into_iter().map(Publishable::into_entry));
            published = claims;
            if let Some(f) = flushed {
                retire_pages(&mut m, Runs::from_pages(f.pages), None);
                for c in &f.overflow {
                    retire(rel, &mut m, c, Kind::Overflow, meta.blocks);
                }
                moved = Some((f.head, f.rows, f.bytes));
            }
        }
        Delta::ReplaceExclusions { exclusions, claims } => {
            let current = |u: &ExclusionUpdate| m.segments.iter().any(|s| s.chain.chain_id == u.segment && s.exclusion.map(|c| c.chain_id) == u.replaces);
            if !exclusions.iter().all(current) {
                refused = true;
                published = unused(claims);
            } else {
                for u in exclusions {
                    let i = m.segments.iter().position(|s| s.chain.chain_id == u.segment).expect("checked above");
                    if let Some(old) = m.segments[i].exclusion {
                        retire(rel, &mut m, &old, Kind::Exclusion, meta.blocks);
                    }
                    let s = &mut m.segments[i];
                    (s.exclusion, s.excluded, s.exclusion_crc) = (Some(u.chain), u.excluded, u.crc);
                }
                published = claims;
            }
        }
        Delta::ReplaceSegments { claims, .. } if stale => {
            refused = true;
            published = unused(claims);
        }
        Delta::ReplaceSegments { inputs, output, claims } => {
            // the inputs sorted once, each entry then one binary search (RC-I20)
            let inputs = sorted_ids(&inputs);
            let is_input = |id: u64| {
                #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
                crate::page::alloc::work::add(|w| w.replace_cmps += u64::from(usize::BITS - inputs.len().leading_zeros()));
                inputs.binary_search(&id).is_ok()
            };
            let at = m.segments.iter().position(|s| is_input(s.chain.chain_id)).unwrap_or(m.segments.len());
            let gone: Vec<SegmentEntry> = m.segments[at..].iter().filter(|s| is_input(s.chain.chain_id)).cloned().collect();
            for s in &gone {
                retire_pages(&mut m, s.pages.clone(), Some((s.chain.chain_id, s.header_crc)));
                if let Some(ex) = s.exclusion {
                    retire(rel, &mut m, &ex, Kind::Exclusion, meta.blocks);
                }
            }
            m.segments.retain(|s| !is_input(s.chain.chain_id));
            #[cfg(feature = "measure")]
            if let Some(t) = traced.as_mut() {
                (t.added, t.removed) = (usize::from(output.is_some()), gone.len());
            }
            if let Some(output) = output {
                m.segments.insert(at.min(m.segments.len()), output.into_entry());
            }
            published = claims;
        }
        Delta::Recycle => {
            let (now, keep): (Vec<Retired>, Vec<Retired>) = m.retired.drain(..).partition(|r| {
                // SAFETY: a horizon test; a null relation asks about every database's snapshots.
                unsafe { pg_sys::GlobalVisCheckRemovableFullXid(std::ptr::null_mut(), pg_sys::FullTransactionId { value: r.horizon }) }
            });
            m.retired = keep;
            if now.is_empty() && released.is_none() && !restamped {
                return Swapped { recycled, refused: false };
            }
            m.free = now.iter().fold(m.free, |free, r| free.union(&r.pages));
            recycled = now;
        }
        Delta::ReplaceSchema { chain, claim } => {
            if meta.schema.pages > 0 {
                retire(rel, &mut m, &meta.schema, Kind::Schema, meta.blocks);
            }
            schema = Some(chain);
            published = vec![claim];
        }
        Delta::ReclaimInFlight => {
            // SAFETY: plain reads of transaction state.
            let me = unsafe { pg_sys::GetTopTransactionIdIfAny() };
            for c in &meta.in_flight {
                if owner_kind(c.owner, me) == OwnerKind::Ended {
                    m.free = m.free.union(&c.pages);
                    published.push(Claim { unused: c.pages.clone(), ..c.clone() });
                }
            }
            if published.is_empty() && released.is_none() {
                return Swapped { recycled, refused: false };
            }
        }
    }
    published.extend(released);
    // What the pending list took since the last swap is in use, and leaves its claim with this one.
    published.extend(meta.in_flight.iter().filter(|c| c.owner == PENDING_OWNER).cloned());
    // A published claim's written pages are in use now; its unwritten ones are free.
    for c in &published {
        m.free = m.free.minus(&c.written()).union(&c.unused);
    }
    // test builds: pages `test_pad_manifest` set aside, each retired on its own
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
    for p in PAD_RETIRED.take() {
        retire_pages(&mut m, Runs::from_pages([p]), None);
    }
    // The old manifest goes the way of every replaced chain.
    if meta.manifest.pages > 0 {
        retire(rel, &mut m, &meta.manifest, Kind::Manifest, meta.blocks);
    }
    // The new manifest's own pages are claimed like any chain's, free pages first, and leave
    // its free list. Taking a page can split a run of free pages in two (8 bytes more), so the
    // pages are counted with that much to spare each, and the bytes padded to use them all.
    let pages = encode(&m).len().div_ceil(super::CAPACITY - 8).max(1);
    let claimed = claim_for_swap(rel, pages as u32);
    #[cfg(feature = "measure")]
    crate::measure::manifest_claim(rel, meta.incarnation, meta.generation + 1, &claimed);
    let own = claimed.claim;
    m.free = m.free.minus(&own.pages);
    let mut bytes = encode(&m);
    bytes.resize(bytes.len().max((pages - 1) * super::CAPACITY + 1), 0);
    let id = new_chain_id(rel);
    let mut w = ChainWriter::with_pages(rel, Kind::Manifest, id, own.pages.pages().collect());
    w.write_all(&bytes).expect("writing pages");
    let (chain, _, _) = w.finish().expect("writing pages");
    let done = published.iter().chain([&own]).fold(Runs::default(), |done, c| done.union(&c.pages));
    let publish = |meta: &mut Meta| {
        meta.manifest = chain;
        meta.generation += 1;
        // Read with the metapage locked, as nbtree reads a deleted page's under the locks that
        // unlink it: whoever read the old manifest's place there did so before, under a snapshot
        // whose xmin is at most this. Read any earlier, it can be passed by a snapshot taken before
        // the publication: a VACUUM's own id holds back none.
        meta.retired_at = Some(next_xid());
        if let Some(s) = schema {
            meta.schema = s;
        }
        if let Some((head, rows, bytes)) = moved {
            let p = &mut meta.pending;
            (p.head, p.rows, p.bytes) = (head, p.rows - rows, p.bytes - bytes);
        }
        // the published pages (and the new manifest's own) leave the in-flight records, one sort
        // and one sweep each time this runs (the preview, then the locked update, which reads the
        // metapage afresh: other writers may have changed its records since); a record left with
        // none goes
        crate::page::alloc::take_done(&mut meta.in_flight, &done);
    };
    // the allocation runs as the metapage will hold them, checked before it is written (C11)
    let mut after = read_meta(rel);
    publish(&mut after);
    check_runs(&after, &m, &own.pages).unwrap_or_else(|e| stamp_mismatch_error(e));
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
    {
        crate::mutations::swap_point(c"bitbm25-insert-merge-in-publish");
        crate::mutations::swap_error_at("before-meta");
    }
    // every swap's: the new manifest written, the metapage still naming the old one
    crate::inject::injection_point(c"bitbm25-swap-before-meta");
    let (_, _lsn) = {
        #[cfg(feature = "measure")]
        let _window = crate::measure::open(crate::measure::Site::Swap);
        update_meta_lsn(rel, publish)
    };
    let swapped = Swapped { recycled, refused };
    on_commit(&swapped);
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
    {
        crate::mutations::swap_error_at("after-meta");
        crate::mutations::swap_point(c"bitbm25-insert-merge-after-swap");
    }
    #[cfg(feature = "measure")]
    if let Some(t) = traced {
        t.log(rel, meta.incarnation, after.generation, _lsn, claimed.lsn, refused);
    }
    swapped
}

/// The structure lock (spec "Locks"): a heavyweight lock on the index's block 0, the mechanism GIN
/// uses for its pending list. Every change to the segment list or the exclusions holds it. It must
/// be taken before any buffer lock (lock order: structure lock, then buffers).
pub(crate) struct StructureGuard<'a>(
    &'a PgRelation,
    /// Measure builds: the window of the lock's hold (`publish`), recorded as it is released.
    #[cfg(feature = "measure")]
    Option<crate::measure::Open>,
);

/// The structure locks this backend holds (`structure_lock`'s guards alive): the cache counts the
/// syncs it asks for while one is held (tests).
pub(crate) static HELD: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

pub(crate) fn structure_lock(rel: &PgRelation, wait: bool) -> Option<StructureGuard<'_>> {
    const MODE: pg_sys::LOCKMODE = pg_sys::ExclusiveLock as pg_sys::LOCKMODE;
    // SAFETY: a heavyweight page lock on an open relation, released by the guard (or at abort).
    unsafe {
        if wait {
            pg_sys::LockPage(rel.as_ptr(), 0, MODE);
        } else if !pg_sys::ConditionalLockPage(rel.as_ptr(), 0, MODE) {
            return None;
        }
    }
    HELD.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    Some(StructureGuard(
        rel,
        #[cfg(feature = "measure")]
        Some(crate::measure::open(crate::measure::Site::Publish)),
    ))
}

/// Why an inserter waits for the structure lock (`measure_waits` counts each apart, through an
/// exhaustive match: a new variant needs counters of its own to compile).
#[derive(Clone, Copy)]
pub(crate) enum Waiter {
    /// To flush a pending list past four times its threshold (`pending::maybe_flush`).
    Threshold,
    /// To publish a row's new jsonb paths (`descriptor::extend`).
    Extend,
    /// To publish an inserter's merge (`insert_merge`), giving up after `INSERT_PUBLISH_POLLS`.
    Publication,
}

/// The structure lock an inserter waits for, by polling (write-path spec §4.3, R29). A backend
/// queued for it in the lock manager behind an autovacuum worker's `ambulkdelete` would have its
/// deadlock check cancel the worker after `deadlock_timeout` (`ProcSleep`), so an inserter never
/// queues: it tries `ConditionalLockPage`, and while the lock is busy sleeps on its latch under
/// the wait event `Bitbm25StructureLock` (1 ms, doubling to 10 ms; each wait starts again at 1 ms),
/// resets the latch and checks for interrupts, as `lazy_truncate_heap` polls for its lock. So a
/// cancel, `statement_timeout` or `transaction_timeout` ends the wait and `lock_timeout` doesn't,
/// and the waiter has no place in a queue: at each release another backend can take the lock
/// first. With `abandon`, it is asked after each sleep instead of checking for interrupts, and true
/// gives up (None).
///
/// The caller holds no buffer lock and is in no critical section. A lock taken at once is no wait;
/// every other call is one wait, counted in `pending::STRUCTURE_WAITS` and `STRUCTURE_WAIT_US`, a
/// publication's also in `pending::PUBLICATION_WAITS` (in measure builds also by `path`, with its
/// polls and time) however it ends.
pub(crate) fn structure_lock_polling<'a>(rel: &'a PgRelation, path: Waiter, abandon: Option<&dyn Fn() -> bool>) -> Option<StructureGuard<'a>> {
    let event = crate::cache::structure_wait_event();
    if let Some(g) = structure_lock(rel, false) {
        return Some(g);
    }
    let mut wait = Wait::begin(path);
    let mut sleep_ms = 1;
    loop {
        // SAFETY: this backend's latch, waited on and reset as Postgres's own polling loops do;
        // WL_EXIT_ON_PM_DEATH exits the process if the postmaster dies.
        unsafe {
            pg_sys::WaitLatch(pg_sys::MyLatch, (pg_sys::WL_LATCH_SET | pg_sys::WL_TIMEOUT | pg_sys::WL_EXIT_ON_PM_DEATH) as i32, sleep_ms, event);
            pg_sys::ResetLatch(pg_sys::MyLatch);
        }
        wait.polled();
        match abandon {
            Some(abandon) if abandon() => return None,
            Some(_) => {}
            None => pgrx::check_for_interrupts(),
        }
        if let Some(g) = structure_lock(rel, false) {
            return Some(g);
        }
        sleep_ms = (sleep_ms * 2).min(10);
    }
}

/// One wait for the structure lock, counted when it ends: the lock taken, given up, or an error
/// (a cancel) unwinding through it.
struct Wait {
    started: std::time::Instant,
    path: Waiter,
    #[cfg(feature = "measure")]
    polls: u64,
}

impl Wait {
    fn begin(path: Waiter) -> Wait {
        Wait {
            started: std::time::Instant::now(),
            path,
            #[cfg(feature = "measure")]
            polls: 0,
        }
    }

    fn polled(&mut self) {
        #[cfg(feature = "measure")]
        {
            self.polls += 1;
        }
    }
}

impl Drop for Wait {
    fn drop(&mut self) {
        use std::sync::atomic::Ordering::Relaxed;
        let us = u64::try_from(self.started.elapsed().as_micros()).unwrap_or(u64::MAX);
        crate::pending::STRUCTURE_WAITS.fetch_add(1, Relaxed);
        crate::pending::STRUCTURE_WAIT_US.fetch_add(us, Relaxed);
        if matches!(self.path, Waiter::Publication) {
            crate::pending::PUBLICATION_WAITS.fetch_add(1, Relaxed);
        }
        #[cfg(feature = "measure")]
        crate::measure::waited(self.path, us, self.polls);
    }
}

impl StructureGuard<'_> {
    /// The index whose structure lock this is.
    pub(crate) fn rel(&self) -> &PgRelation {
        self.0
    }
}

impl Drop for StructureGuard<'_> {
    fn drop(&mut self) {
        HELD.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        #[cfg(feature = "measure")]
        drop(self.1.take());
        // SAFETY: held since `structure_lock`.
        unsafe { pg_sys::UnlockPage(self.0.as_ptr(), 0, pg_sys::ExclusiveLock as pg_sys::LOCKMODE) }
    }
}

#[cfg(test)]
mod decode_stop_tests {
    use super::*;

    /// Codex M1: planning's decode asks its stop once every DECODE_STRIDE bytes, inside one large
    /// run list too: a stop said at the first ask ends the decode within a stride and one record of
    /// its start, and never stopped, it decodes what `decode` does (RED: the decode ran to the end
    /// of more than 3 MiB before it asked).
    #[test]
    fn planning_decode_stops_each_stride() {
        let chain = |id: u64| ChainRef { first: 1, chain_id: id, bytes: 8192, pages: 1 };
        let entry = |k: u32| SegmentEntry { chain: chain(k.into()), rows: 1, format_version: 1, exclusion: None, excluded: 0, exclusion_crc: 0, header_crc: k, pages: Runs::from_runs(vec![(2 * k, 1)]) };
        let entries = Manifest { segments: (0..40_000).map(entry).collect(), ..Default::default() };
        let one_list = Manifest { free: Runs::from_runs((0..400_000u32).map(|k| (2 * k, 1)).collect()), ..Default::default() };
        for (what, m) in [("segment entries", entries), ("one run list", one_list)] {
            let b = encode(&m);
            assert!(b.len() > 3 * DECODE_STRIDE, "{what}: {} bytes", b.len());
            let (mut asks, mut heard) = (0, None);
            let mut stride = every_stride(|| {
                asks += 1;
                true
            });
            let r = decode_asking(&b, |decoded| {
                let r = stride(decoded);
                if r.is_err() {
                    heard.get_or_insert(decoded);
                }
                r
            });
            drop(stride);
            assert!(r.is_err(), "{what}: decoded past the stop");
            assert_eq!(asks, 1, "{what}");
            let at = heard.expect("the stop was heard");
            assert!((DECODE_STRIDE..DECODE_STRIDE + SEGMENT_BYTES + RUN_BYTES).contains(&at), "{what}: stopped at byte {at} of {}", b.len());
            let all = decode_asking(&b, every_stride(|| false)).unwrap_or_else(|s| panic!("{what}: stopped unasked: {s:?}"));
            assert!(all == decode(&b), "{what}: decoded otherwise than `decode`");
        }
    }
}

#[cfg(test)]
mod count_tests {
    use super::*;

    /// A manifest's counts, each set to u32::MAX with nothing after it (task 2 review, Important
    /// 3): index-corrupted, refused before anything is sized by the count. The bytes are written
    /// out by hand, independent of `encode`.
    #[test]
    fn corrupt_counts_are_refused_before_allocating() {
        let words = |w: &[u32]| w.iter().flat_map(|w| w.to_le_bytes()).collect::<Vec<u8>>();
        let max = u32::MAX;
        let one_segment = [words(&[1]), vec![0; SEGMENT_BYTES - 4], words(&[max])].concat();
        let one_retired = [words(&[0, 1]), vec![0; RETIRED_BYTES - 4], words(&[max])].concat();
        let mut bad = Vec::new();
        for (what, b) in [("segments", words(&[max])), ("retired", words(&[0, max])), ("free runs", words(&[0, 0, max])), ("a segment's runs", one_segment), ("a retired entry's runs", one_retired)] {
            let (r, biggest) = crate::alloc_probe::raised(|| decode(&b));
            match r {
                Err((_, PgSqlErrorCode::ERRCODE_INDEX_CORRUPTED)) if biggest < 1 << 20 => {}
                r => bad.push(format!("{what}: {:?} after asking for {biggest} bytes at once", r.map(|_| ()))),
            }
        }
        assert!(bad.is_empty(), "{bad:#?}");
    }
}
