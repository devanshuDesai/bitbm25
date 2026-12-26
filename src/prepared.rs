//! The inserter's budgeted merge (write path R14, design 2): `Merge::prepare` sizes the merge in
//! one walk over its output keys, `PreparedMerge::estimate` sums every class of heap the assembly
//! will hold at its own maximum (E1–E12), and `assemble` writes the segment under scratch with
//! every growing buffer reserved exactly at its share, so the estimate is what the counting
//! allocator sees. W0's `Merge::write_to` and `finish` are untouched (I27).
//!
//! Every allocation the assembly makes is a site of one class (`Charge`); the merge's tests
//! attribute each site's bytes to its charge and drop each charge in turn to see it caught (C22).

use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::Arc;

use crate::bits::{Ticker, TICK};
use crate::seg::{self, EncodeStop, Meta, Order, PositionsStop, Ties, SHIFT};
use crate::walk::{Key, Least, Walk};
use crate::{bad_input, column, interrupted, refuse, refused, Params, Part, Schema, SchemaId, SegView, Segment, SegmentInfo};

/// R14 class A7's engine share: the engine's small structs and allocator overhead in a prepared
/// merge (threads, channels, paths, per-input tables). pg's `FIXED_BYTES` includes it.
pub const MERGE_FIXED: u64 = 1 << 20;

/// The bytes `Assembled::copy_to` reads and writes at a time, its one buffer (R14 class A7: a
/// fixed allocation of the host's `FIXED_BYTES`, itemized there by this constant).
pub const COPY_CHUNK: usize = 1 << 20;

/// Terms between two polls of the stop (R7).
const TERM_TICK: usize = 4096;

/// Blocks of a term's postings decoded between two reports to the ticker: at most `TICK` postings.
const BLOCK_CHUNK: u32 = (TICK >> SHIFT) as u32;

/// Each estimated class (R14's table), in the order `estimate_terms` lists them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
#[cfg_attr(not(feature = "oracle"), allow(dead_code))]
pub(crate) enum Charge {
    E1Rows = 1,
    E2RowMaps,
    E3Ids,
    E4FieldRows,
    E5FieldCopies,
    E6Finalization,
    E7Columns,
    E8Cuts,
    E9Iterators,
    E10TermScratch,
    E11Queue,
    E12Assembler,
    E13Sizing,
}

impl Charge {
    #[cfg_attr(not(feature = "oracle"), allow(dead_code))]
    pub(crate) const ALL: [Charge; 13] = [
        Charge::E1Rows,
        Charge::E2RowMaps,
        Charge::E3Ids,
        Charge::E4FieldRows,
        Charge::E5FieldCopies,
        Charge::E6Finalization,
        Charge::E7Columns,
        Charge::E8Cuts,
        Charge::E9Iterators,
        Charge::E10TermScratch,
        Charge::E11Queue,
        Charge::E12Assembler,
        Charge::E13Sizing,
    ];

    pub(crate) fn name(self) -> &'static str {
        match self {
            Charge::E1Rows => "E1 rows",
            Charge::E2RowMaps => "E2 row maps",
            Charge::E3Ids => "E3 ids",
            Charge::E4FieldRows => "E4 field rows",
            Charge::E5FieldCopies => "E5 field copies",
            Charge::E6Finalization => "E6 finalization",
            Charge::E7Columns => "E7 columns",
            Charge::E8Cuts => "E8 cut table",
            Charge::E9Iterators => "E9 iterators",
            Charge::E10TermScratch => "E10 term scratch",
            Charge::E11Queue => "E11 queue",
            Charge::E12Assembler => "E12 assembler",
            Charge::E13Sizing => "E13 sizing",
        }
    }
}

/// Marks the allocations made while it lives as `charge`'s (tests only: the site attribution of
/// C22). Compiles to nothing without `oracle`.
macro_rules! site {
    ($c:expr) => {
        #[cfg(feature = "oracle")]
        let _site = crate::oracle::Site::enter($c as u8);
    };
}

/// `e` evaluated with its allocations charged to `c` (C22): the sizing pass's records that
/// assembly keeps (E8) are allocated inside the pass (E13).
macro_rules! charged {
    ($c:expr, $e:expr) => {{
        #[cfg(feature = "oracle")]
        let _site = crate::oracle::Site::enter($c as u8);
        $e
    }};
}

/// One batch of the sizing pass (C1): what its `Encoded` holds at most.
#[derive(Clone, Copy, Default, Debug)]
struct BatchSize {
    names: u64,
    terms: u64,
    post_words: u64,
    inline: u64,
    pos_words: u64,
    /// Its fields' positions' words: `pos_records[pos.0..pos.1]`, fields ascending.
    pos: (usize, usize),
    /// Its highest field with packed positions, if any.
    max_field: Option<u16>,
}

impl BatchSize {
    /// R14's bound(b): everything `Encoded` owns for it.
    fn bound(&self) -> u64 {
        // each term can be left out alone by a negative control (C19, F8)
        let k = |name: &str, b: u64| if crate::kept(name) { b } else { 0 };
        k("C19 names", self.names)
            + k("C19 terms", self.terms * std::mem::size_of::<(Meta, usize, usize)>() as u64)
            + k("C19 postings", 8 * self.post_words)
            + k("C19 inline", 4 * self.inline)
            + k("C19 positions", 8 * self.pos_words)
            + k("C19 field vectors", self.max_field.map_or(0, |f| (f as u64 + 1) * std::mem::size_of::<Vec<u64>>() as u64))
    }
}

/// The output's shape, from the inputs and the schema: W0's `merged` decides the same, with the
/// same refusals.
struct Shape {
    nf: usize,
    nc: usize,
    cfgs: Vec<seg::FieldCfg>,
    out_pos: Vec<bool>,
    pre: Vec<bool>, // the input's keys get field 0's prefix
    order: Order,
    meta: seg::SegMeta,
    by: usize,
    specs: Vec<crate::ColumnSpec>,
    impure: Vec<bool>,
}

fn shape(segs: &[SegView], schema: Option<&Schema>) -> io::Result<Shape> {
    let Some(&(first, _)) = segs.first() else {
        return Err(bad_input("a prepared merge needs at least one input"));
    };
    let nf = schema.map_or(first.fields.len(), |s| s.fields.len());
    if schema.is_none() && segs.iter().any(|s| s.0.fields.len() != nf) {
        return Err(bad_input("segments with different text fields merge only under the index's current schema: Merge::in_schema"));
    }
    let mut cfgs = Vec::with_capacity(nf);
    for f in 0..nf {
        let mut have = segs.iter().filter_map(|s| s.0.fields.get(f));
        let cfg = match have.next() {
            Some(fd) => fd.cfg.clone(),
            None => seg::FieldCfg::of(&schema.expect("fields past the parts' come from a schema").fields[f]),
        };
        if have.clone().any(|fd| fd.cfg.params != cfg.params) {
            return Err(refuse("params-mismatch", "segments built with different k1/b can't be merged"));
        }
        if have.any(|fd| fd.has_positions() != cfg.positions) {
            return Err(bad_input("segments with and without positions can't be merged: phrases would stop working"));
        }
        cfgs.push(cfg);
    }
    let pre = segs.iter().map(|s| nf > 1 && !s.0.multi()).collect();
    if segs.iter().any(|(s, del)| !del.is_empty() && del.len() != s.rows().div_ceil(64)) {
        return Err(bad_input("an excluded-rows bitset needs one bit per row: rows.div_ceil(64) words, or none"));
    }
    let (order, meta) = output_order(segs, schema, Ties::Added);
    let by = meta.order_field.unwrap_or(0) as usize;
    let nc = schema.map_or(first.columns.len(), |s| s.columns.len());
    if schema.is_none() && segs.iter().any(|s| s.0.columns.len() != nc) {
        return Err(bad_input("segments with different columns merge only under the index's current schema: Merge::in_schema"));
    }
    let mut specs = Vec::with_capacity(nc);
    let mut impure = Vec::with_capacity(nc);
    for c in 0..nc {
        let spec = match (segs.iter().find_map(|s| s.0.columns.get(c)), schema) {
            (Some(col), _) => col.spec.clone(),
            (None, Some(s)) => s.columns[c].clone(),
            (None, None) => unreachable!("the parts have the column"),
        };
        if segs.iter().any(|s| s.0.columns.get(c).is_some_and(|col| col.spec != spec)) {
            return Err(bad_input(format!("segments whose column {c} differs in kind can't be merged")));
        }
        impure.push(segs.iter().any(|s| s.0.columns.get(c).is_some_and(|col| col.impure)));
        specs.push(spec);
    }
    let out_pos = cfgs.iter().map(|c| c.positions).collect();
    Ok(Shape { nf, nc, cfgs, out_pos, pre, order, meta, by, specs, impure })
}

fn is_live(del: &[u64], row: usize) -> bool {
    del.get(row >> SHIFT).is_none_or(|w| w >> (row & 63) & 1 == 0)
}

const PREFIX: &[u8] = &[0, 0];

/// The field number an input's keys take in the output (`Shape::pre`), or no bytes. Not to compare
/// with: `&[]` is an unmapped address, and glibc's AVX-512 memcmp of no bytes there takes 52 ns on
/// Zen 4, not 2 (`bench/merge_walk.rs empty`).
fn prefix(pre: bool) -> &'static [u8] {
    if pre { PREFIX } else { &[] }
}

/// Input `k`'s next output key, None if it has ended.
fn next_key<'a>(heads: &[Option<Meta>], iters: &'a [seg::TermIter], pre: &[bool], k: usize) -> Option<Key<'a>> {
    heads[k].map(|_| Key::new(pre[k], iters[k].term()))
}

/// The sizing pass's result: what the estimate and the assembly's reservations come from.
struct Sizing {
    shape: Shape,
    live: usize,
    all_rows: usize,
    /// Per input: its longest key at most (`longest_key_bound`).
    keys: Vec<usize>,
    /// The longest output key at most.
    longest: usize,
    cuts: Vec<Vec<u8>>,
    batches: Vec<BatchSize>,
    pos_records: Vec<(u16, u64)>,
    bounds: Vec<u64>,
    /// The largest merged term's live postings, positions and highest tf (each at its own most).
    n_max: usize,
    p_max: usize,
    terms: usize,
    lex_bytes: usize,
    field_pos_words: Vec<usize>,
    fields: Vec<seg::FieldShape>,
    /// The largest column's merge, and the block headers that all the inputs' array columns keep.
    columns: u64,
}

/// Calls the host's stop at R7's intervals from the backend thread: at most `TICK` units of work
/// between two calls, and every `TERM_TICK` terms.
pub(crate) struct HostTicker<'a> {
    stop: &'a dyn Fn() -> bool,
    done: usize,
    terms: usize,
}

impl<'a> HostTicker<'a> {
    pub(crate) fn new(stop: &'a dyn Fn() -> bool) -> Self {
        HostTicker { stop, done: 0, terms: 0 }
    }

    fn call(&mut self) -> bool {
        self.done = 0;
        self.terms = 0;
        (self.stop)()
    }
}

impl Ticker for HostTicker<'_> {
    fn tick(&mut self, n: usize) -> bool {
        if self.done + n > TICK && self.call() {
            return true;
        }
        #[cfg(feature = "oracle")]
        crate::oracle::work(n as u64);
        self.done += n;
        false
    }
}

/// A worker's ticker: workers never call the host; they read the atomic the backend sets (R7).
struct FlagTicker<'a> {
    flag: &'a AtomicBool,
    done: usize,
}

impl Ticker for FlagTicker<'_> {
    fn tick(&mut self, n: usize) -> bool {
        if self.done + n > TICK {
            self.done = 0;
            if self.flag.load(Relaxed) {
                return true;
            }
        }
        #[cfg(feature = "oracle")]
        crate::oracle::work(n as u64);
        self.done += n;
        false
    }
}

/// Per term: whether to poll now (every `TERM_TICK` terms).
trait TermTicker: Ticker {
    fn term(&mut self) -> bool;
}

impl TermTicker for HostTicker<'_> {
    fn term(&mut self) -> bool {
        self.terms += 1;
        self.terms >= TERM_TICK && self.call()
    }
}

impl TermTicker for FlagTicker<'_> {
    fn term(&mut self) -> bool {
        self.flag.load(Relaxed)
    }
}

/// Runs `f` over `0..n` in pieces of at most 2^16, telling `t` of each first (R7, F11): the row
/// loops of the sizing pass and the assembly.
fn pieces(n: usize, t: &mut impl Ticker, mut f: impl FnMut(std::ops::Range<usize>)) -> io::Result<()> {
    let mut at = 0;
    while at < n {
        let end = n.min(at + (1 << 16));
        if t.tick(end - at) {
            return Err(interrupted());
        }
        f(at..end);
        #[cfg(feature = "oracle")]
        crate::oracle::op(end - at);
        at = end;
    }
    Ok(())
}

fn oom(what: &'static str) -> impl Fn(std::collections::TryReserveError) -> io::Error {
    move |_| io::Error::new(io::ErrorKind::OutOfMemory, what)
}

fn batch_bound(msg: impl Into<String>) -> io::Error {
    refused(io::ErrorKind::Other, "merge-batch-bound", msg, None)
}

/// The batches `merged` cuts the terms into (R14 E8): max(8 × threads, input bytes / 16 MiB).
/// None past what the arithmetic holds (F8: a thread count near `usize::MAX`).
fn batch_count(segs: &[SegView], threads: usize) -> Option<usize> {
    let input = segs.iter().try_fold(0u64, |a, s| a.checked_add(s.0.section_bytes() as u64))?;
    usize::try_from(8u64.checked_mul(u64::try_from(threads).ok()?)?.max(input / crate::MERGE_BATCH)).ok()
}

/// Fields whose positions are packed (stored, so a batch may hold a positions vector for them).
fn position_fields(segs: &[SegView], schema: Option<&Schema>) -> usize {
    let nf = schema.map_or_else(|| segs.first().map_or(0, |s| s.0.fields.len()), |s| s.fields.len());
    (0..nf).filter(|&f| segs.iter().find_map(|s| s.0.fields.get(f)).map_or_else(|| schema.is_some_and(|s| s.fields[f].positions), |fd| fd.has_positions())).count()
}

/// R14 E13 from metadata alone (C19): per input an iterator with its key at its longest bound
/// and its head; the name; the cut table at the longest output key; the per-batch records and
/// their per-field positions; the bounds; the per-field and per-input tables; and what reading the
/// widths of arrays keeps of the inputs (`heads_bytes`).
pub(crate) fn sizing_bound(segs: &[SegView], schema: Option<&Schema>, threads: usize) -> Option<u64> {
    let n = segs.len() as u64;
    let nf = schema.map_or_else(|| segs.first().map_or(0, |s| s.0.fields.len()), |s| s.fields.len()) as u64;
    let keys: Vec<u64> = segs.iter().map(|s| s.0.longest_key_bound() as u64).collect();
    let longest = keys.iter().max().copied().unwrap_or(0) + 2;
    let batches = batch_count(segs, threads)? as u64;
    let npf = position_fields(segs, schema) as u64;
    let iters = keys.iter().try_fold(0u64, |a, &k| a.checked_add(seg::TERM_ITER_BYTES as u64 + k))?;
    let heads = n * std::mem::size_of::<Option<Meta>>() as u64 + Walk::bytes(segs.len());
    let cuts = batches.checked_mul(std::mem::size_of::<Vec<u8>>() as u64 + longest)?;
    let records = batches.checked_mul(std::mem::size_of::<BatchSize>() as u64 + 8 + npf * std::mem::size_of::<(u16, u64)>() as u64)?;
    let fields = nf * (std::mem::size_of::<seg::FieldShape>() as u64 + 3 * 8);
    let inputs = n * (8 + 1 + 8 + 16);
    // the shape: each field's settings as `shape` takes them (one built at a time to measure)
    let texts = (0..nf as usize).map(|f| match segs.iter().find_map(|s| s.0.fields.get(f)) {
        Some(fd) => seg::texts_len(&fd.cfg),
        None => schema.map_or(0, |s| seg::texts_len(&seg::FieldCfg::of(&s.fields[f]))),
    });
    let nc = schema.map_or_else(|| segs.first().map_or(0, |s| s.0.columns.len()), |s| s.columns.len());
    let shape = shape_bytes(texts, nc, segs.len());
    let starts: u64 = segs.iter().flat_map(|s| s.0.columns.iter().take(nc)).map(|c| c.heads_bytes()[1]).sum();
    iters.checked_add(heads)?.checked_add(starts)?.checked_add(longest)?.checked_add(cuts)?.checked_add(records)?.checked_add(fields)?.checked_add(inputs)?.checked_add(shape)?.checked_add(4096)
}

/// What `shape` allocates and assembly keeps (E8, E13; F8): each field's settings and texts, two
/// flags a field, each column's spec (a range's boxed kind) and flag, a flag an input.
fn shape_bytes(texts: impl Iterator<Item = usize>, nc: usize, n: usize) -> u64 {
    let fields: u64 = texts.map(|t| (std::mem::size_of::<seg::FieldCfg>() + 2 + t) as u64).sum();
    fields + (nc * (std::mem::size_of::<crate::ColumnSpec>() + std::mem::size_of::<crate::ColumnKind>() + 1)) as u64 + n as u64
}

/// Where a limited sizing pass stopped (`Sized::Over`): a bound on the estimate, and the estimate
/// it predicts.
type Stopped = (u64, u64);

/// The sizing pass (R14 item 1, C1): one walk over assembly's own output keys, cutting where
/// assembly cuts. With `limit` (the estimate's floor, and the limit), every `TERM_TICK` output
/// terms it adds what the walk has found so far of E10, E11 (the largest batch yet, the open one
/// included) and E12 to the floor, and stops once that passes the limit: each is a sum or a
/// maximum that only grows, so the bound is at most the estimate the whole pass would give. E12
/// counts the terms not yet read of the input without exclusions that has the most of them, each
/// at the least a lexicon entry takes: the output holds them all.
fn size(segs: &[SegView], schema: Option<&Schema>, threads: usize, limit: Option<(u64, u64)>, stop: &dyn Fn() -> bool) -> io::Result<Result<Sizing, Stopped>> {
    let mut t = HostTicker::new(stop);
    if t.call() {
        return Err(interrupted());
    }
    // the shape assembly keeps: its field settings (analyzer texts) and column specs (E8, F8)
    let shape = charged!(Charge::E8Cuts, shape(segs, schema)?);
    site!(crate::prepared::Charge::E13Sizing);
    let n = segs.len();
    let mut live = 0usize;
    for (s, del) in segs {
        pieces(s.rows(), &mut t, |r| live += r.filter(|&r| is_live(del, r)).count())?;
    }
    if live >= u32::MAX as usize {
        return Err(refuse("builder-limit", "a segment holds at most 2^32 - 1 rows"));
    }
    let all_rows: usize = segs.iter().map(|s| s.0.rows()).sum();
    let keys: Vec<usize> = charged!(Charge::E8Cuts, segs.iter().map(|s| s.0.longest_key_bound()).collect());
    let longest = (0..n).map(|s| keys[s] + 2 * shape.pre[s] as usize).max().unwrap_or(0);
    // per field: live extended rows, NULLs anywhere, the widest row (length or extent)
    let mut fields = charged!(Charge::E8Cuts, Vec::with_capacity(shape.nf));
    for f in 0..shape.nf {
        let (mut ext, mut widest) = (0usize, 0u32);
        for (idx, del) in segs {
            let Some(fd) = idx.fields.get(f) else { continue };
            for r in 0..idx.rows() {
                if r % (1 << 16) == 0 && t.tick((1 << 16).min(idx.rows() - r)) {
                    return Err(interrupted());
                }
                if is_live(del, r) {
                    let e = fd.extent(r);
                    ext += e.is_some() as usize;
                    widest = widest.max(fd.dl(r)).max(e.unwrap_or(0));
                }
            }
        }
        let nulls = segs.iter().any(|s| s.0.fields.get(f).is_none_or(|fd| fd.has_nulls()));
        fields.push(seg::FieldShape { positions: shape.out_pos[f], nulls, ext, widest, texts: seg::texts_len(&shape.cfgs[f]) });
    }
    // columns: the largest one's merge (E7, C20); the host's stop called every `COLUMN_TICK`
    // rows, as the column merge calls it in assembly (G7)
    let (mut columns, mut heads) = (0u64, 0u64);
    for c in 0..shape.nc {
        let inputs: Vec<Option<&column::ColumnData>> = segs.iter().map(|s| s.0.columns.get(c)).collect();
        heads += inputs.iter().flatten().flat_map(|c| c.heads_bytes()).sum::<u64>();
        let kept = |s: usize, r: usize| is_live(segs[s].1, r);
        let mut tick = |k: usize| {
            #[cfg(feature = "oracle")]
            crate::oracle::work(k as u64);
            let _ = k;
            t.call()
        };
        columns = columns.max(column::merge_column_bound(&shape.specs[c], &inputs, live, &kept, &mut tick)?);
    }
    columns += heads;
    // the cut table, as output keys: W0's, at the largest lexicon's group heads
    let nbatches = batch_count(segs, threads).ok_or_else(|| bad_input("a merge's thread count is past what its batch count holds"))?;
    let mut cuts: Vec<Vec<u8>> = Vec::new();
    if let Some(s) = (0..n).max_by_key(|&s| segs[s].0.terms_count()) {
        let idx = segs[s].0;
        let groups = idx.terms_count().div_ceil(16);
        let k = nbatches.min(groups);
        charged!(Charge::E8Cuts, cuts.reserve_exact(k.saturating_sub(1)));
        for i in 1..k {
            let head = idx.cut_head(i * groups / k);
            let mut key = Vec::new();
            charged!(Charge::E8Cuts, key.try_reserve_exact(head.len() + 2 * shape.pre[s] as usize)).map_err(oom("a merge's cut table"))?;
            key.extend_from_slice(prefix(shape.pre[s]));
            key.extend_from_slice(head);
            cuts.push(key);
        }
    }
    let nb = cuts.len() + 1;
    let npf = shape.out_pos.iter().filter(|&&p| p).count();
    let mut batches = charged!(Charge::E8Cuts, vec![BatchSize::default(); nb]);
    let mut pos_records: Vec<(u16, u64)> = Vec::new();
    charged!(Charge::E8Cuts, pos_records.try_reserve_exact(nb * npf)).map_err(oom("a merge's sizing records"))?;
    let mut field_words = vec![0u64; shape.nf]; // the current batch's
    let mut field_pos_words = charged!(Charge::E8Cuts, vec![0usize; shape.nf]);
    // the walk
    let mut iters: Vec<seg::TermIter> = Vec::with_capacity(n);
    for (s, (idx, _)) in segs.iter().enumerate() {
        let mut buf = Vec::new();
        buf.try_reserve_exact(keys[s]).map_err(oom("a merge's term iterators"))?;
        iters.push(idx.terms_in(buf));
    }
    let mut heads: Vec<Option<Meta>> = iters.iter_mut().map(|it| it.next()).collect();
    let mut walk = Walk::new(n).map_err(oom("a merge's term walk"))?;
    walk.reset(n, |s| next_key(&heads, &iters, &shape.pre, s), |k| t.tick(k)).ok_or_else(interrupted)?;
    let mut name: Vec<u8> = Vec::with_capacity(longest);
    let (mut batch, mut n_max, mut p_max, mut terms, mut lex_bytes) = (0usize, 0usize, 0usize, 0usize, 0usize);
    let (mut read, all_terms) = (0u64, segs.iter().map(|s| s.0.terms_count() as u64).sum::<u64>());
    let flush = |b: &mut BatchSize, field_words: &mut [u64], pos_records: &mut Vec<(u16, u64)>| {
        let start = pos_records.len();
        for (f, w) in field_words.iter_mut().enumerate() {
            if *w > 0 {
                pos_records.push((f as u16, *w));
                *w = 0;
            }
        }
        b.pos = (start, pos_records.len());
    };
    while let Some(&first) = walk.holders().first() {
        let first = first as usize;
        name.clear();
        name.extend_from_slice(prefix(shape.pre[first]));
        name.extend_from_slice(iters[first].term());
        while cuts.get(batch).is_some_and(|cut| name[..] >= cut[..]) {
            flush(&mut batches[batch], &mut field_words, &mut pos_records);
            batch += 1;
        }
        let field = seg::key_field(&name, shape.nf > 1) as usize;
        let positions = shape.out_pos[field];
        let (mut post, mut pos, mut ones, mut big, mut max_tf) = (0usize, 0usize, true, 0usize, 0u32);
        for &s in walk.holders() {
            let s = s as usize;
            let meta = heads[s].expect("a holder has a term");
            let (idx, del) = segs[s];
            let (o, b) = meta.tf_shape();
            if del.is_empty() && (!positions || o) {
                post += meta.df as usize;
                pos += if positions { meta.df as usize } else { 0 };
                ones &= o;
                big += b;
                max_tf = max_tf.max(if o { 1 } else { u32::MAX });
            } else {
                // decoded: its live rows, and their tfs
                let p = idx.postings(&meta);
                let mut left = meta.df as usize;
                let mut at = 0u32;
                while at < idx.blocks() {
                    let end = idx.blocks().min(at.saturating_add(BLOCK_CHUNK));
                    if t.tick(left.min(TICK)) {
                        return Err(interrupted());
                    }
                    p.for_each_block(at..end, |b, mut m, mut i| {
                        while m != 0 {
                            let row = (b << SHIFT | m.trailing_zeros()) as usize;
                            let tf = p.tf(i);
                            left = left.saturating_sub(1);
                            if is_live(del, row) {
                                post += 1;
                                pos += tf as usize;
                                ones &= tf == 1;
                                big += (tf >= 255) as usize;
                                max_tf = max_tf.max(tf);
                            }
                            i += 1;
                            m &= m - 1;
                        }
                    });
                    at = end;
                }
            }
            heads[s] = iters[s].next();
            read += 1;
            // entries read from their metas alone are told of nowhere else
            if read % (1 << 16) == 0 && t.tick(1 << 16) {
                return Err(interrupted());
            }
            #[cfg(feature = "oracle")]
            crate::oracle::term_walked();
        }
        walk.advance(|s| next_key(&heads, &iters, &shape.pre, s), |k| t.tick(k)).ok_or_else(interrupted)?;
        if t.term() {
            return Err(interrupted());
        }
        if post == 0 {
            continue; // a term with no live rows is left out
        }
        let b = &mut batches[batch];
        b.names += name.len() as u64;
        b.terms += 1;
        b.post_words += seg::term_words_bound(post, live, ones, big) as u64;
        let mut inline = 0;
        if positions {
            if post > 2 {
                let w = seg::positions_words_bound(post, pos, max_tf.min(pos as u32), fields[field].widest) as u64;
                b.pos_words += w;
                b.max_field = b.max_field.max(Some(field as u16));
                field_words[field] += w;
                field_pos_words[field] += w as usize;
            } else {
                b.inline += pos as u64;
                inline = pos;
            }
        }
        lex_bytes += seg::lex_entry_bound(name.len(), inline);
        n_max = n_max.max(post);
        p_max = p_max.max(if positions { pos } else { 0 });
        terms += 1;
        if let Some((floor, limit)) = limit.filter(|_| terms % TERM_TICK == 0) {
            let k = |c: Charge, b: u64| if crate::kept(c.name()) { b } else { 0 };
            let e10 = (threads as u64).saturating_mul(24 * n_max as u64 + 8 * p_max as u64 + 32 * n_max.div_ceil(TICK) as u64);
            let e11 = batches[..=batch].iter().map(BatchSize::bound).max().unwrap_or(0);
            let e12 = lex_bytes as u64 + 4 * terms.div_ceil(16) as u64 + 8 * field_pos_words.iter().skip(1).map(|&w| w as u64).sum::<u64>();
            let rest = iters.iter().zip(segs).filter(|(_, s)| s.1.is_empty()).map(|(it, _)| it.left()).max().unwrap_or(0);
            let rest = (rest * seg::lex_entry_bound(0, 0)) as u64;
            let bound = floor.saturating_add(k(Charge::E10TermScratch, e10)).saturating_add(k(Charge::E11Queue, e11)).saturating_add(k(Charge::E12Assembler, e12 + rest));
            if bound > limit {
                let whole = |found: u64| (found as f64 * all_terms as f64 / read as f64) as u64;
                let batched = batches[..=batch].iter().map(BatchSize::bound).sum::<u64>();
                let predicted = floor.saturating_add(e10).saturating_add(e11.max(whole(batched) / nb as u64)).saturating_add(whole(e12));
                return Ok(Err((bound, predicted)));
            }
        }
    }
    flush(&mut batches[batch], &mut field_words, &mut pos_records);
    for b in &mut batches[batch + 1..] {
        b.pos = (pos_records.len(), pos_records.len());
    }
    let mut bounds = charged!(Charge::E8Cuts, Vec::with_capacity(nb));
    for b in &batches {
        bounds.push(b.bound());
    }
    #[cfg(feature = "oracle")]
    if let Some(b) = crate::oracle::overrun_batch() {
        // the hook of `batch_bound_refused`: this batch is reserved no room for its postings,
        // so its first term encodes past what was reserved
        if let Some(rec) = batches.get_mut(b) {
            rec.post_words = 0;
        }
    }
    drop(walk);
    drop(iters);
    drop(heads);
    Ok(Ok(Sizing { shape, live, all_rows, keys, longest, cuts, batches, pos_records, bounds, n_max, p_max, terms, lex_bytes, field_pos_words, fields, columns }))
}

/// How `Merge::prepare_within` ended.
pub enum Sized {
    /// Sized to the end of its walk.
    Prepared(PreparedMerge),
    /// Stopped: `bound`, at most the estimate the whole pass would give, passed the limit.
    /// `predicted` is that estimate if the terms not read are like those read: a guess, to choose
    /// a smaller merge by. `read`: a pass began; else the floor alone passed the limit, and no
    /// input's rows or terms were read.
    Over { bound: u64, predicted: u64, read: bool },
}

/// A prepared merge (R14): sized, its estimate known, not yet assembled.
pub struct PreparedMerge {
    parts: Vec<Part>,
    schema: Option<Arc<Schema>>,
    threads: usize,
    scratch: Option<PathBuf>,
    stop: Option<Box<dyn Fn() -> bool + Send>>,
    s: Sizing,
    queue_bytes: u64,
    scratch_limit: Option<u64>,
    output_limit: Option<u64>,
}

impl crate::Merge {
    /// The sizing pass (R14): one walk over assembly's own output keys (`[pre[s], c]`, compared
    /// prefix-aware), cutting where assembly will cut; assembly takes this cut table and never
    /// recomputes it (C1). It records the longest output key, which sizes each worker's share
    /// (C8; class E10). It polls the Merge's `interrupt` at the stop intervals and checks no
    /// budget: admission is the caller's.
    pub fn prepare(self) -> io::Result<PreparedMerge> {
        match self.sized(None)? {
            Sized::Prepared(p) => Ok(p),
            Sized::Over { .. } => unreachable!("a pass without a limit runs to its end"),
        }
    }

    /// `prepare`, stopped as soon as what the sizing pass has found puts the estimate past
    /// `limit` (Task 10 fix 6): a merge it stops, `estimate()` would refuse too, so a host that
    /// admits by the estimate gives `limit` the engine's share of its budget and pays only the
    /// part of the pass that proves the refusal. Before the pass, the floor alone may stop it
    /// (`estimate_floor`). A merge it prepares can still have an estimate past `limit`.
    pub fn prepare_within(self, limit: u64) -> io::Result<Sized> {
        let floor = self.estimate_floor().unwrap_or(u64::MAX);
        if floor > limit {
            return Ok(Sized::Over { bound: floor, predicted: floor, read: false });
        }
        self.sized(Some((floor, limit)))
    }

    fn sized(self, limit: Option<(u64, u64)>) -> io::Result<Sized> {
        if self.ties != Ties::Added {
            return Err(bad_input("a prepared merge keeps its parts' order of equal lengths: the files of one build (Merge::as_one_build) merge by Merge::write_to or finish"));
        }
        let stop = self.stop.unwrap_or_else(|| Box::new(|| false));
        let s = {
            let views = crate::views(&self.parts);
            match size(&views, self.schema.as_deref(), self.threads, limit, &*stop)? {
                Ok(s) => s,
                Err((bound, predicted)) => return Ok(Sized::Over { bound, predicted, read: true }),
            }
        };
        let largest = s.bounds.iter().copied().max().unwrap_or(0);
        Ok(Sized::Prepared(PreparedMerge { parts: self.parts, schema: self.schema, threads: self.threads, scratch: self.scratch, stop: Some(stop), s, queue_bytes: (16u64 << 20).max(largest), scratch_limit: None, output_limit: None }))
    }

    /// R14 class E13: the sizing pass's own state, from the inputs' metadata (their lexicons'
    /// longest keys, bounded by their group offsets, and term counts) and the threads, before it
    /// runs; None on overflow.
    pub fn prepare_bound(&self) -> Option<u64> {
        if !crate::kept(Charge::E13Sizing.name()) {
            return Some(0); // the negative control of C22
        }
        sizing_bound(&crate::views(&self.parts), self.schema.as_deref(), self.threads)
    }

    /// At most `PreparedMerge::estimate()` (E1–E12) for any queue quota, from the inputs'
    /// metadata alone, before the sizing pass: a merge this refuses, the estimate refuses too
    /// (Task 10 fix 6, F1). None on overflow.
    pub fn estimate_floor(&self) -> Option<u64> {
        self.floor_charges()?.iter().try_fold(0u64, |a, &(_, b)| a.checked_add(b))
    }

    /// At most `estimate_floor()` for a merge of inputs of `rows` rows, `live` of them unexcluded,
    /// into `fields` text fields, whatever they hold: the row terms of E1 to E4. A host refuses by
    /// it a merge whose inputs it hasn't opened (Task 10 fix 7).
    pub fn rows_floor(fields: usize, rows: u64, live: u64) -> u64 {
        4 * rows + (12 + 16 + 4 * fields as u64) * live
    }

    /// Each class of `PreparedMerge::charges` at the least the sizing pass can make it, by
    /// `Charge`: what the inputs' metadata fixes (rows, inputs, fields and their settings, columns,
    /// key bounds, the cut table's length, threads, scratch path) at its value; what only the walk
    /// knows (extents, a column's merge, the largest term, the output's terms, the cut keys, the
    /// batches' bounds) at 0; the live rows as the rows less their exclusions' set bits.
    pub(crate) fn floor_charges(&self) -> Option<Vec<(Charge, u64)>> {
        let segs = crate::views(&self.parts);
        let schema = self.schema.as_deref();
        let first = segs.first()?.0;
        let (n, threads) = (segs.len() as u64, self.threads as u64);
        let nf = schema.map_or(first.fields.len(), |s| s.fields.len());
        let nc = schema.map_or(first.columns.len(), |s| s.columns.len());
        let all_rows = segs.iter().map(|s| s.0.rows() as u64).sum::<u64>();
        let live = segs.iter().map(|(s, del)| (s.rows() as u64).saturating_sub(del.iter().map(|w| u64::from(w.count_ones())).sum())).sum::<u64>();
        // each output field as `size` records it, with no extent
        let fields: Vec<seg::FieldShape> = (0..nf)
            .map(|f| {
                let cfg = segs.iter().find_map(|s| s.0.fields.get(f)).map(|fd| fd.cfg.clone()).or_else(|| schema.map(|s| seg::FieldCfg::of(&s.fields[f])))?;
                let nulls = segs.iter().any(|s| s.0.fields.get(f).is_none_or(|fd| fd.has_nulls()));
                Some(seg::FieldShape { positions: cfg.positions, nulls, ext: 0, widest: 0, texts: seg::texts_len(&cfg) })
            })
            .collect::<Option<_>>()?;
        let keys: Vec<u64> = segs.iter().map(|s| s.0.longest_key_bound() as u64).collect();
        let longest = segs.iter().zip(&keys).map(|(s, &k)| k + 2 * u64::from(nf > 1 && !s.0.multi())).max().unwrap_or(0);
        // the cut table's entries (`size`: one fewer than the batches at the largest lexicon's
        // groups), each key at 0 bytes, and the batches' records
        let groups = segs.iter().map(|s| s.0.terms_count()).max().unwrap_or(0).div_ceil(16);
        let cuts = batch_count(&segs, self.threads)?.min(groups).saturating_sub(1) as u64;
        let nb = cuts + 1;
        let npf = fields.iter().filter(|f| f.positions).count() as u64;
        let e1 = rows_bytes(live, n);
        let e2 = 4 * all_rows + 24 * n + 8;
        let e3 = 16 * live;
        let e4 = fields.iter().map(|f| 4 * live + if f.nulls { live } else { 0 } + f.texts as u64).sum::<u64>() + seg::field_inputs_bytes(nf);
        let e5 = seg::field_copies_bytes(nf, live as usize);
        let e6 = seg::finalization_bound(&fields, nc, live as usize);
        let dir = self.scratch.as_ref().map_or(0, |d| d.as_os_str().len()) as u64 + 2 * 52;
        let kept = std::mem::size_of::<column::Out>() as u64 + 4 * (dir + 1 + 16) + std::mem::size_of::<crate::ColumnKind>() as u64;
        let nc64 = nc as u64;
        let e7 = nc64 * kept + 16 + if nc > 0 { 64 * (n + 4) + dir + 64 } else { 0 };
        let e8 = cuts * std::mem::size_of::<Vec<u8>>() as u64
            + nb * std::mem::size_of::<BatchSize>() as u64
            + nb * npf * std::mem::size_of::<(u16, u64)>() as u64
            + 8 * nb
            + nf as u64 * (std::mem::size_of::<seg::FieldShape>() as u64 + 8)
            + 8 * n
            + shape_bytes(fields.iter().map(|f| f.texts), nc, segs.len());
        let e9 = threads.checked_mul(keys.iter().map(|&k| seg::TERM_ITER_BYTES as u64 + k + std::mem::size_of::<Option<Meta>>() as u64).sum::<u64>() + Walk::bytes(segs.len()) + 16)?;
        let e10 = threads.checked_mul(longest + 32 * (n + 1) + 8 * n)?;
        let e11 = if self.threads == 1 { 0 } else { nb * std::mem::size_of::<Option<(Reserved<'static>, seg::Encoded)>>() as u64 };
        let e12 = longest + seg::header_bytes(nf, nc, seg::sections_of(&fields, nc)) as u64 + 2 * seg::SECTION_WRITER_BYTES as u64;
        let all = [
            (Charge::E1Rows, e1),
            (Charge::E2RowMaps, e2),
            (Charge::E3Ids, e3),
            (Charge::E4FieldRows, e4),
            (Charge::E5FieldCopies, e5),
            (Charge::E6Finalization, e6),
            (Charge::E7Columns, e7),
            (Charge::E8Cuts, e8),
            (Charge::E9Iterators, e9),
            (Charge::E10TermScratch, e10),
            (Charge::E11Queue, e11),
            (Charge::E12Assembler, e12),
        ];
        // a charge a negative control leaves out of the estimate is left out here too (C22)
        Some(all.into_iter().map(|(c, b)| (c, if crate::kept(c.name()) { b } else { 0 })).collect())
    }
}

impl PreparedMerge {
    /// The bytes of each class (R14's E1–E12), each at its maximum, by `Charge`.
    pub(crate) fn charges(&self) -> Option<Vec<(Charge, u64)>> {
        let s = &self.s;
        let (live, n, nf, nc) = (s.live as u64, s.keys.len() as u64, s.shape.nf as u64, s.shape.nc as u64);
        let threads = self.threads as u64;
        let largest = s.bounds.iter().copied().max().unwrap_or(0);
        let e1 = rows_bytes(live, n);
        let e2 = 4 * s.all_rows as u64 + 24 * n + 8;
        let e3 = 16 * live;
        let e4 = s.fields.iter().map(|f| 4 * live + if f.nulls { live } else { 0 } + 8 * f.ext as u64 + f.texts as u64).sum::<u64>() + seg::field_inputs_bytes(s.shape.nf);
        let e5 = seg::field_copies_bytes(s.shape.nf, s.live);
        let e6 = seg::finalization_bound(&s.fields, s.shape.nc, s.live);
        // the largest column's merge, the merged columns' table, and one column's own fixed
        // state: its inputs' table, its name, and each input's feed and heap entry
        // every merged column kept until the header: its `Out` with four paths under the
        // columns' directory, `<scratch>/.bitbm25-prepared-<pid>-<n>/.bitbm25-columns-<pid>-<n>/
        // column-<c>.<k>` (each of the two directories' names at most 52 bytes), and a range's
        // boxed inner kind
        let dir = self.scratch.as_ref().map_or(0, |d| d.as_os_str().len()) as u64 + 2 * 52;
        let kept = std::mem::size_of::<column::Out>() as u64 + 4 * (dir + 1 + 16) + std::mem::size_of::<crate::ColumnKind>() as u64;
        let e7 = s.columns + nc * kept + 16 + if nc > 0 { 64 * (n + 4) + dir + 64 } else { 0 };
        let e8 = s.cuts.iter().map(|c| c.capacity() as u64).sum::<u64>()
            + (s.cuts.capacity() * std::mem::size_of::<Vec<u8>>()) as u64
            + (s.batches.capacity() * std::mem::size_of::<BatchSize>()) as u64
            + (s.pos_records.capacity() * std::mem::size_of::<(u16, u64)>()) as u64
            + 8 * s.bounds.capacity() as u64
            + nf * (std::mem::size_of::<seg::FieldShape>() as u64 + 8)
            + 8 * n
            + shape_bytes(s.fields.iter().map(|f| f.texts), s.shape.nc, s.shape.pre.len());
        // an input's iterator, its key buffer and its head, and the walk over them
        let iter = |k: usize| seg::TERM_ITER_BYTES as u64 + k as u64 + std::mem::size_of::<Option<Meta>>() as u64;
        let e9 = threads.checked_mul(s.keys.iter().map(|&k| iter(k)).sum::<u64>() + Walk::bytes(s.keys.len()) + 16)?;
        // a term's sort runs, each a range of its postings and a place among the runs' heads
        let runs = s.n_max.div_ceil(TICK) + s.keys.len() + 1;
        let share = s.longest as u64 + 24 * s.n_max as u64 + 8 * s.p_max as u64 + 16 * runs as u64 + Least::bytes(runs) + 8 * n;
        let e10 = threads.checked_mul(share)?;
        let slots = s.batches.len() as u64 * std::mem::size_of::<Option<(Reserved<'static>, seg::Encoded)>>() as u64;
        let e11 = if self.threads == 1 { largest } else { self.queue_bytes.checked_add(largest)?.checked_add(slots)? };
        let sections = seg::sections_of(&s.fields, s.shape.nc);
        let e12 = s.lex_bytes as u64
            + 4 * s.terms.div_ceil(16) as u64
            + s.longest as u64
            + 8 * s.field_pos_words.iter().skip(1).map(|&w| w as u64).sum::<u64>()
            + seg::header_bytes(s.shape.nf, s.shape.nc, sections) as u64
            + 2 * seg::SECTION_WRITER_BYTES as u64;
        let all = vec![
            (Charge::E1Rows, e1),
            (Charge::E2RowMaps, e2),
            (Charge::E3Ids, e3),
            (Charge::E4FieldRows, e4),
            (Charge::E5FieldCopies, e5),
            (Charge::E6Finalization, e6),
            (Charge::E7Columns, e7),
            (Charge::E8Cuts, e8),
            (Charge::E9Iterators, e9),
            (Charge::E10TermScratch, e10),
            (Charge::E11Queue, e11),
            (Charge::E12Assembler, e12),
        ];
        // a charge a negative control leaves out is 0 here, in the sum `estimate` returns (C22)
        Some(all.into_iter().map(|(c, b)| (c, if crate::kept(c.name()) { b } else { 0 })).collect())
    }

    /// R14's engine classes E1–E12, each at its maximum, summed; None on overflow.
    pub fn estimate(&self) -> Option<u64> {
        self.charges()?.iter().try_fold(0u64, |a, &(_, b)| a.checked_add(b))
    }

    /// `estimate()` by class (E1–E12), summing to it: Task 10's `terms=` line (measure builds).
    #[doc(hidden)]
    #[cfg(any(feature = "oracle", feature = "measure"))]
    pub fn estimate_terms(&self) -> Vec<(&'static str, u64)> {
        self.charges().unwrap_or_default().into_iter().map(|(c, b)| (c.name(), b)).collect()
    }

    /// The byte quota of encoded batches held at once (R14 item 2): a worker starts batch b only
    /// if it is the next to append or the batches queued plus bound(b) fit. Default max(16 MiB,
    /// the largest bound).
    pub fn queue_bytes(mut self, bytes: u64) -> PreparedMerge {
        self.queue_bytes = bytes;
        self
    }

    /// bound(b) per batch, names included (C1).
    pub fn batch_bounds(&self) -> &[u64] {
        &self.s.bounds
    }

    /// The most bytes the merge's scratch files may hold, counted as they grow; past it:
    /// `merge-scratch-limit`, every file removed.
    pub fn scratch_limit(mut self, bytes: u64) -> PreparedMerge {
        self.scratch_limit = Some(bytes);
        self
    }

    /// The most bytes the assembled segment may take; past it: `merge-scratch-limit`.
    pub fn output_limit(mut self, bytes: u64) -> PreparedMerge {
        self.output_limit = Some(bytes);
        self
    }

    /// The cut table, as output keys (tests: `mixed_schema_cuts`).
    #[cfg(feature = "oracle")]
    pub(crate) fn cuts(&self) -> &[Vec<u8>] {
        &self.s.cuts
    }

    /// The whole segment under scratch; the engine's buffers are freed when it returns.
    pub fn assemble(self) -> io::Result<Assembled> {
        let PreparedMerge { parts, schema, threads, scratch, stop, s, queue_bytes, scratch_limit, output_limit } = self;
        let Some(dir) = scratch else {
            return Err(bad_input("a prepared merge assembles its segment under a scratch directory: set Merge::scratch"));
        };
        let _ = schema;
        let stop = stop.unwrap_or_else(|| Box::new(|| false));
        let views = crate::views(&parts);
        assemble(&views, &s, threads, &dir, queue_bytes, scratch_limit, output_limit, &*stop)
    }
}

/// The assembled segment under scratch (R14 design 2): its exact length and info. Dropping it
/// removes its files.
pub struct Assembled {
    path: PathBuf,
    len: u64,
    info: SegmentInfo,
    _dir: seg::TempDir,
}

impl Assembled {
    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn info(&self) -> &SegmentInfo {
        &self.info
    }

    /// Copies the segment to `out`, 1 MiB at a time, calling `stop` before each: `Interrupted` as
    /// soon as it returns true.
    pub fn copy_to(&self, out: &mut impl Write, stop: &dyn Fn() -> bool) -> io::Result<()> {
        let mut f = std::fs::File::open(&self.path)?;
        let mut buf = vec![0u8; COPY_CHUNK];
        loop {
            if stop() {
                return Err(interrupted());
            }
            let n = read_full(&mut f, &mut buf)?;
            if n == 0 {
                return Ok(());
            }
            #[cfg(feature = "oracle")]
            crate::oracle::work(n as u64);
            out.write_all(&buf[..n])?;
        }
    }
}

/// Reads until `buf` is full or the file ends; how many bytes.
fn read_full(f: &mut impl Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match f.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

/// One worker's buffers, each reserved once at its share (R14 E9, E10).
struct Worker<'s> {
    iters: Vec<seg::TermIter<'s>>,
    heads: Vec<Option<Meta>>,
    walk: Walk,
    name: Vec<u8>,
    pairs: Vec<(u32, u32, usize)>,
    at: Vec<u32>,
    term_rows: Vec<u32>,
    tfs: Vec<u32>,
    sorted: Vec<u32>,
    runs: Vec<(usize, usize)>,
    /// Each run's next posting, as its new row `<< 32` and the run.
    run_heads: Least,
    starts: Vec<usize>,
}

impl<'s> Worker<'s> {
    fn new(segs: &[SegView<'s>], s: &Sizing) -> io::Result<Worker<'s>> {
        let n = segs.len();
        let mut iters = Vec::new();
        {
            site!(Charge::E9Iterators);
            iters.try_reserve_exact(n).map_err(oom("a merge worker's iterators"))?;
            for (k, (idx, _)) in segs.iter().enumerate() {
                let mut buf = Vec::new();
                buf.try_reserve_exact(s.keys[k]).map_err(oom("a merge worker's iterators"))?;
                iters.push(idx.terms_in(buf));
            }
        }
        let (heads, walk) = {
            site!(Charge::E9Iterators);
            let mut h = Vec::new();
            h.try_reserve_exact(n).map_err(oom("a merge worker's iterators"))?;
            (h, Walk::new(n).map_err(oom("a merge's term walk"))?)
        };
        site!(Charge::E10TermScratch);
        let runs_cap = s.n_max.div_ceil(TICK) + n + 1;
        let v = |k: usize| -> io::Result<Vec<u32>> {
            let mut v = Vec::new();
            v.try_reserve_exact(k).map_err(oom("a merge worker's term buffers"))?;
            Ok(v)
        };
        let mut pairs = Vec::new();
        pairs.try_reserve_exact(s.n_max).map_err(oom("a merge worker's term buffers"))?;
        let mut name = Vec::new();
        name.try_reserve_exact(s.longest).map_err(oom("a merge worker's term buffers"))?;
        let mut runs = Vec::new();
        runs.try_reserve_exact(runs_cap).map_err(oom("a merge worker's term buffers"))?;
        let mut starts = Vec::new();
        starts.try_reserve_exact(n).map_err(oom("a merge worker's term buffers"))?;
        Ok(Worker {
            iters,
            heads,
            walk,
            name,
            pairs,
            at: v(s.p_max)?,
            term_rows: v(s.n_max)?,
            tfs: v(s.n_max)?,
            sorted: v(s.p_max)?,
            runs,
            run_heads: Least::new(runs_cap).map_err(oom("a merge worker's term buffers"))?,
            starts,
        })
    }

    /// Encodes batch `b` into an `Encoded` reserved exactly at its bound (C1).
    #[allow(clippy::too_many_arguments)]
    fn encode<T: TermTicker>(&mut self, b: usize, segs: &[SegView<'s>], s: &Sizing, new_of: &[Vec<u32>], enc: &seg::Encoder, t: &mut T) -> io::Result<seg::Encoded> {
        let rec = s.batches[b];
        let mut out = {
            site!(Charge::E11Queue);
            seg::Encoded::reserved(rec.names as usize, rec.terms as usize, rec.post_words as usize, rec.inline as usize, &s.pos_records[rec.pos.0..rec.pos.1])?
        };
        let (from, to) = (b.checked_sub(1).map(|i| &s.cuts[i][..]), s.cuts.get(b).map(|c| &c[..]));
        // the iterators, moved to the batch's start, their key buffers kept
        for (k, it) in self.iters.iter_mut().enumerate() {
            match from {
                None => it.restart(),
                Some(f) if !s.shape.pre[k] => it.seek(f),
                // a promoted input's keys all start with the field: from there on, or all, or none
                Some(f) if f.starts_with(PREFIX) => it.seek(&f[PREFIX.len()..]),
                Some(f) if f < PREFIX => it.restart(),
                Some(_) => it.finish(),
            }
        }
        self.heads.clear();
        for it in &mut self.iters {
            self.heads.push(it.next());
        }
        self.walk.reset(segs.len(), |k| next_key(&self.heads, &self.iters, &s.shape.pre, k), |k| t.tick(k)).ok_or_else(interrupted)?;
        while let Some(&first) = self.walk.holders().first() {
            let (field, term) = (prefix(s.shape.pre[first as usize]), self.iters[first as usize].term());
            self.name.clear();
            if self.name.capacity() < field.len() + term.len() {
                return Err(batch_bound("a merged term's name passed its worker's share"));
            }
            self.name.extend_from_slice(field);
            self.name.extend_from_slice(term);
            if to.is_some_and(|to| self.name[..] >= *to) {
                break;
            }
            self.pairs.clear();
            self.at.clear();
            self.starts.clear();
            for &k in self.walk.holders() {
                let k = k as usize;
                let meta = self.heads[k].expect("a holder has a term");
                self.starts.push(self.pairs.len());
                let (idx, _) = segs[k];
                let p = idx.postings(&meta);
                let positions = idx.fields[meta.field as usize].has_positions();
                let mut cursor = seg::PosCursor::default();
                let mut at_block = 0u32;
                let mut err: Option<io::Error> = None;
                while at_block < idx.blocks() && err.is_none() {
                    let end = idx.blocks().min(at_block.saturating_add(BLOCK_CHUNK));
                    let (pairs, at) = (&mut self.pairs, &mut self.at);
                    p.for_each_block(at_block..end, |blk, mut m, mut i| {
                        // each block's postings told as they are read: a stop inside a row's
                        // positions resets the count, so nothing is told ahead (F11)
                        if err.is_some() {
                            return;
                        }
                        if t.tick(m.count_ones() as usize) {
                            err = Some(interrupted());
                            return;
                        }
                        while m != 0 && err.is_none() {
                            let row = (blk << SHIFT | m.trailing_zeros()) as usize;
                            let tf = p.tf(i);
                            let new = new_of[k][row];
                            if new != u32::MAX {
                                if pairs.len() == pairs.capacity() {
                                    err = Some(batch_bound("a merged term's postings passed its worker's share"));
                                    return;
                                }
                                pairs.push((new, tf, at.len()));
                                #[cfg(feature = "oracle")]
                                crate::oracle::op(1);
                                if positions {
                                    match p.positions_into(i, tf, &mut cursor, at, t) {
                                        Ok(()) => {}
                                        Err(PositionsStop::Stopped) => err = Some(interrupted()),
                                        Err(PositionsStop::Full) => err = Some(batch_bound("a merged term's positions passed its worker's share")),
                                    }
                                }
                            }
                            i += 1;
                            m &= m - 1;
                        }
                    });
                    at_block = end;
                }
                if let Some(e) = err {
                    return Err(e);
                }
                self.heads[k] = self.iters[k].next();
                #[cfg(feature = "oracle")]
                crate::oracle::term_walked();
            }
            self.walk.advance(|k| next_key(&self.heads, &self.iters, &s.shape.pre, k), |k| t.tick(k)).ok_or_else(interrupted)?;
            if t.term() {
                return Err(interrupted());
            }
            if self.pairs.is_empty() {
                continue; // a term with no live rows is left out
            }
            self.term_rows.clear();
            self.tfs.clear();
            self.sorted.clear();
            let field = seg::key_field(&self.name, s.shape.nf > 1) as usize;
            if self.ascending(t)? {
                // nothing to order: the postings' positions already stand in the term's order
                pieces(self.pairs.len(), t, |p| {
                    self.term_rows.extend(self.pairs[p.clone()].iter().map(|x| x.0));
                    self.tfs.extend(self.pairs[p].iter().map(|x| x.1));
                })?;
                std::mem::swap(&mut self.at, &mut self.sorted);
            } else {
                self.sort_runs(t)?;
                self.merge_runs(s.shape.out_pos[field], t)?;
            }
            match enc.term_ticked(&mut out, &self.name, &self.term_rows, &self.tfs, &self.sorted, s.fields[field].widest, t) {
                Ok(()) => {}
                Err(EncodeStop::Stopped) => return Err(interrupted()),
                Err(EncodeStop::Overrun) => return Err(batch_bound(format!("batch {b} encoded past its bound of {} bytes", s.bounds[b]))),
            }
        }
        if out.bytes() > s.bounds[b] || out.reserved_bytes() > s.bounds[b] {
            return Err(batch_bound(format!("batch {b} encoded {} bytes past its bound of {}", out.bytes(), s.bounds[b])));
        }
        Ok(out)
    }

    /// Whether the term's postings, input after input, already ascend by new row. They do in a
    /// merge numbered as added, and in one ordered by length whose rows are all of one length.
    fn ascending<T: TermTicker>(&self, t: &mut T) -> io::Result<bool> {
        let (n, mut ascending) = (self.pairs.len(), true);
        pieces(n, t, |p| ascending = ascending && self.pairs[p.start..n.min(p.end + 1)].is_sorted_by_key(|x| x.0))?;
        Ok(ascending)
    }

    /// Each input's postings arrive ascending by new row (a part ordered by length keeps that
    /// order in the merged rows); sorted in place as runs of at most `TICK`, the ticker told of
    /// each first (R7). Rows within a term are distinct, so this order is W0's stable sort's.
    fn sort_runs<T: TermTicker>(&mut self, t: &mut T) -> io::Result<()> {
        self.runs.clear();
        let len = self.pairs.len();
        for (j, &start) in self.starts.iter().enumerate() {
            let end = self.starts.get(j + 1).copied().unwrap_or(len);
            let mut a = start;
            while a < end {
                let e = end.min(a + TICK);
                if self.runs.len() == self.runs.capacity() {
                    return Err(batch_bound("a merged term's sort runs passed its worker's share"));
                }
                if t.tick(e - a) {
                    return Err(interrupted());
                }
                let run = &mut self.pairs[a..e];
                if !run.is_sorted() {
                    run.sort_unstable();
                }
                self.runs.push((a, e));
                a = e;
            }
        }
        Ok(())
    }

    /// Merges the sorted runs into the term's rows, tfs and positions, the ticker told of each row
    /// first and of its positions a tick's worth at a time (R7, G7).
    fn merge_runs<T: TermTicker>(&mut self, positions: bool, t: &mut T) -> io::Result<()> {
        let head = |pairs: &[(u32, u32, usize)], at: usize, run: usize| (pairs[at].0 as u64) << 32 | run as u64;
        self.run_heads.reset(self.runs.iter().enumerate().map(|(r, &(a, _))| head(&self.pairs, a, r)));
        for _ in 0..self.pairs.len() {
            if t.tick(1) {
                return Err(interrupted());
            }
            let r = self.run_heads.get() as u32 as usize;
            let (a, e) = self.runs[r];
            let (row, tf, start) = self.pairs[a];
            self.term_rows.push(row);
            self.tfs.push(tf);
            #[cfg(feature = "oracle")]
            crate::oracle::op(1);
            if positions {
                for chunk in self.at[start..start + tf as usize].chunks(TICK) {
                    if t.tick(chunk.len()) {
                        return Err(interrupted());
                    }
                    self.sorted.extend_from_slice(chunk);
                    #[cfg(feature = "oracle")]
                    crate::oracle::op(chunk.len());
                }
            }
            self.runs[r].0 = a + 1;
            self.run_heads.set(r, if a + 1 < e { head(&self.pairs, a + 1, r) } else { u64::MAX });
        }
        Ok(())
    }
}

/// The byte-quota queue's state (R14 item 2), under one mutex.
struct QueueState {
    next: usize,
    appended: usize,
    queued: u64,
    stop: bool,
    workers: usize,
}

/// The order of a merge's output, and the identity and order field it records, for at least one input.
///
/// The order is that of the first input that a field orders: one without a field, or merged only from
/// such, can be in the order added because it had nothing to order by. As a rule the first input holds
/// most of the rows. So where the schema names no order field, the output keeps the first one an input
/// has, and rows without text stay input after input. A build's merge (`Ties::Ids`) orders both anew.
pub(crate) fn output_order(segs: &[SegView], schema: Option<&Schema>, ties: Ties) -> (Order, seg::SegMeta) {
    let first = segs[0].0;
    let lead = segs.iter().map(|s| s.0).find(|s| s.meta.order_field.is_some());
    let order = match ties {
        Ties::Added => lead.map_or(Order::Added, |s| s.order()),
        Ties::Ids => lead.unwrap_or(first).order(),
    };
    let field = || match ties {
        Ties::Added => lead?.meta.order_field,
        Ties::Ids => longest_field(segs),
    };
    let meta = match schema {
        Some(s) => seg::SegMeta { schema: s.id, order_field: s.order_field.or_else(field) },
        None => first.meta.clone(),
    };
    (order, meta)
}

/// The field that orders the merge of a build's files where the schema names none (an index of only
/// jsonb columns): the one a builder given all their live rows would pick, whichever each file's own
/// rows had it pick. None if no file has a field.
fn longest_field(segs: &[SegView]) -> Option<u16> {
    let fields = segs.iter().map(|s| s.0.fields.len()).max().unwrap_or(0);
    let sum = |f: usize| {
        segs.iter().filter_map(|&(idx, del)| Some((idx.fields.get(f)?, del))).fold((0, 0), |(len, n), (fd, del)| {
            let gone = (0..64 * del.len()).filter(|&r| !is_live(del, r) && !fd.is_null(r)); // (a build's files have none)
            (len + fd.stats.total_len - gone.clone().map(|r| u64::from(fd.dl(r))).sum::<u64>(), n + fd.stats.n as u64 - gone.count() as u64)
        })
    };
    seg::longest((0..fields).map(sum))
}

/// A live row of a merge: its length in the field that orders the output, its input, its row there.
pub(crate) type MergedRow = (u32, u32, u32);

/// An input's next row while `merge_rows` merges, as one number that orders them: its length (32 bits),
/// then its input (32) and its id (64), or the id and then the input where ties go by id.
type Head = std::cmp::Reverse<u128>;

/// E1: the most `new_order` holds for `n` inputs with `live` rows left, however ties go: the rows, and
/// for each input its place in the heap and the row it is at. (`by_id`'s heap is a build's alone.)
fn rows_bytes(live: u64, n: u64) -> u64 {
    (size_of::<MergedRow>() as u64) * live + (size_of::<Head>() + size_of::<u32>()) as u64 * n
}

/// The inputs' live rows in the order the output numbers them, onto `rows`, and their ids onto `ids`,
/// which have room for them: by their length in field `by`, equal lengths as `ties` says; or as added,
/// input after input. By id, a set of rows has one order under one `by`, however it was split.
///
/// Inputs that ascend by length are merged, without a sort. One whose equal lengths don't go by id
/// keeps its own order among them either way: its rows, like every input's, then ascend in the output
/// too.
pub(crate) fn new_order(segs: &[SegView], order: Order, ties: Ties, by: usize, rows: &mut Vec<MergedRow>, ids: &mut Vec<u64>, t: &mut impl Ticker) -> io::Result<()> {
    // (an input without a field has every length 0 and, in a build, its rows by id; one built before
    // any row had `by` has its rows by another field)
    let ascends = |s: &SegView| s.0.fields.is_empty() || s.0.order() == Order::Length && s.0.meta.order_field.map(|f| f as usize) == Some(by);
    if order != Order::Length || !segs.iter().all(ascends) {
        for (k, &(idx, del)) in segs.iter().enumerate() {
            pieces(idx.rows(), t, |p| rows.extend(p.filter(|&r| is_live(del, r)).map(|r| (length(idx, by, r), k as u32, r as u32))))?;
        }
        match (order, ties) {
            (Order::Added, _) => {}
            (Order::Length, Ties::Added) => rows.sort_unstable(),
            (Order::Length, Ties::Ids) => rows.sort_unstable_by_key(|&(dl, k, r)| (dl, segs[k as usize].0.id(r as usize), k, r)),
        }
        return pieces(rows.len(), t, |p| ids.extend(rows[p].iter().map(|&(_, k, r)| segs[k as usize].0.id(r as usize))));
    }
    match ties {
        Ties::Added => merge_rows::<false>(segs, by, rows, ids, t),
        Ties::Ids if segs.iter().all(|s| s.0.fields.is_empty()) => by_id(segs, rows, ids, t),
        Ties::Ids => merge_rows::<true>(segs, by, rows, ids, t),
    }
}

/// The length of an input's row `r` in field `by`.
#[inline]
fn length(idx: &seg::Index, by: usize, r: usize) -> u32 {
    idx.fields.get(by).map_or(0, |f| f.dl(r))
}

/// `new_order` for inputs that each ascend by length, equal lengths by id (`BY_ID`) or by input.
fn merge_rows<const BY_ID: bool>(segs: &[SegView], by: usize, rows: &mut Vec<MergedRow>, ids: &mut Vec<u64>, t: &mut impl Ticker) -> io::Result<()> {
    let (input_at, id_at) = if BY_ID { (0, 32) } else { (64, 0) };
    let head = |k: usize, idx: &seg::Index, r: usize| std::cmp::Reverse(u128::from(length(idx, by, r)) << 96 | (k as u128) << input_at | u128::from(idx.id(r)) << id_at);
    let mut heap: std::collections::BinaryHeap<Head> = std::collections::BinaryHeap::with_capacity(segs.len());
    heap.extend((0..segs.len()).filter(|&k| segs[k].0.rows() > 0).map(|k| head(k, segs[k].0, 0)));
    let mut at = vec![0u32; segs.len()]; // the row of each input in the heap, excluded or not
    let mut told = 0; // rows the ticker was told of and that are still to be looked at
    while let Some(std::cmp::Reverse(mut x)) = heap.pop() {
        if told == 0 {
            told = 1 << 16;
            if t.tick(told) {
                return Err(interrupted());
            }
        }
        // the first input's rows for as long as they come before the next input's first, so the heap
        // turns once a stretch, not once a row
        let (k, until) = ((x >> input_at) as u32 as usize, heap.peek().map_or(u128::MAX, |h| h.0));
        let (idx, del) = segs[k];
        let (from, n) = (at[k] as usize, idx.rows());
        let mut r = from;
        loop {
            if is_live(del, r) {
                rows.push(((x >> 96) as u32, k as u32, r as u32));
                ids.push((x >> id_at) as u64);
            }
            r += 1;
            if r == n {
                break;
            }
            let next = head(k, idx, r);
            x = next.0;
            if x > until || r == from + told {
                at[k] = r as u32;
                heap.push(next);
                break;
            }
        }
        told -= r - from;
        #[cfg(feature = "oracle")]
        crate::oracle::op(r - from);
    }
    Ok(())
}

/// `new_order` for a build's files without a text field, by id alone. They hold a table's pages in
/// long stretches: the end of each is searched for, and its rows are copied.
fn by_id(segs: &[SegView], rows: &mut Vec<MergedRow>, ids: &mut Vec<u64>, t: &mut impl Ticker) -> io::Result<()> {
    // each input's next row, as (its id, the input, the row)
    let first = |(k, s): (usize, &SegView)| (s.0.rows() > 0).then(|| std::cmp::Reverse((s.0.id(0), k, 0)));
    let mut heap: std::collections::BinaryHeap<_> = segs.iter().enumerate().filter_map(first).collect();
    while let Some(std::cmp::Reverse((_, k, from))) = heap.pop() {
        let (idx, del) = segs[k];
        let until = heap.peek().map_or((u64::MAX, k), |h| (h.0 .0, h.0 .1));
        let (mut end, mut past) = (from + 1, idx.rows());
        while end < past {
            let mid = (end + past) / 2;
            if (idx.id(mid), k) <= until {
                end = mid + 1;
            } else {
                past = mid;
            }
        }
        pieces(end - from, t, |p| {
            let live = (from + p.start..from + p.end).filter(|&r| is_live(del, r));
            rows.extend(live.clone().map(|r| (0, k as u32, r as u32)));
            ids.extend(live.map(|r| idx.id(r)));
        })?;
        if end < idx.rows() {
            heap.push(std::cmp::Reverse((idx.id(end), k, end)));
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn assemble(segs: &[SegView], s: &Sizing, threads: usize, dir: &std::path::Path, queue_bytes: u64, scratch_limit: Option<u64>, output_limit: Option<u64>, stop: &dyn Fn() -> bool) -> io::Result<Assembled> {
    let limit = scratch_limit.map(|m| seg::ScratchLimit::new(m, "scratch"));
    let out_limit = output_limit.map(|m| seg::ScratchLimit::new(m, "output"));
    // the root's count carries both limits, and the segment file below is counted against it: its
    // bytes are released when the root drops, whichever way the assembly ends (RC-I6)
    let root = seg::TempDir::new_in_held(dir, "prepared", seg::Held::limited(limit.clone(), out_limit.clone()))?;
    let path = root.0.join("merged.seg");
    let mut t = HostTicker::new(stop);
    // a call first: the sizing pass's last stretch and assembly's first are two intervals
    if t.call() {
        return Err(interrupted());
    }
    let sh = &s.shape;
    // E3: the ids, filled with the rows
    let mut ids: Vec<u64> = Vec::new();
    {
        site!(Charge::E3Ids);
        ids.try_reserve_exact(s.live).map_err(oom("a merge's ids"))?;
    }
    // E1: every live row as (length in the order field, segment, row), in its new order
    let mut rows: Vec<MergedRow> = Vec::new();
    {
        site!(Charge::E1Rows);
        rows.try_reserve_exact(s.live).map_err(oom("a merge's rows"))?;
        new_order(segs, sh.order, Ties::Added, sh.by, &mut rows, &mut ids, &mut t)?;
    }
    // the twin oracles' negative control (I13): one id renamed here and nowhere else
    #[cfg(feature = "oracle")]
    if let Some((from, to)) = crate::oracle::merge_relabel() {
        ids.iter_mut().filter(|id| **id == from).for_each(|id| *id = to);
    }
    if t.call() {
        return Err(interrupted());
    }
    // E2: the row maps
    const GONE: u32 = u32::MAX;
    let new_of: Vec<Vec<u32>> = {
        site!(Charge::E2RowMaps);
        let mut v = Vec::with_capacity(segs.len());
        for (idx, _) in segs {
            let mut m = Vec::new();
            m.try_reserve_exact(idx.rows()).map_err(oom("a merge's row maps"))?;
            m.resize(idx.rows(), GONE);
            v.push(m);
        }
        v
    };
    let mut new_of = new_of;
    pieces(rows.len(), &mut t, |p| {
        for new in p {
            let (_, k, r) = rows[new];
            new_of[k as usize][r as usize] = new as u32;
        }
    })?;
    // E4: each field's rows
    let inputs: Vec<seg::FieldInput> = {
        site!(Charge::E4FieldRows);
        let mut inputs = Vec::new();
        inputs.try_reserve_exact(sh.nf).map_err(oom("a merge's fields"))?;
        for f in 0..sh.nf {
            if t.call() {
                return Err(interrupted());
            }
            let at = |&(_, k, _): &(u32, u32, u32)| segs[k as usize].0.fields.get(f);
            let null = |x: &(u32, u32, u32)| at(x).is_none_or(|fd| fd.is_null(x.2 as usize));
            let nulls = match s.fields[f].nulls {
                false => None,
                true => {
                    let mut v = Vec::new();
                    v.try_reserve_exact(rows.len()).map_err(oom("a merge's NULL flags"))?;
                    pieces(rows.len(), &mut t, |p| v.extend(rows[p].iter().map(null)))?;
                    Some(v)
                }
            };
            let mut ext = Vec::new();
            ext.try_reserve_exact(s.fields[f].ext).map_err(oom("a merge's extents"))?;
            let mut over = false;
            // (the sizing pass looked for them in these very rows)
            let some = if s.fields[f].ext > 0 { rows.len() } else { 0 };
            pieces(some, &mut t, |p| {
                for new in p {
                    let x = &rows[new];
                    if let Some(e) = at(x).and_then(|fd| fd.extent(x.2 as usize)) {
                        if ext.len() == ext.capacity() {
                            over = true;
                            return;
                        }
                        ext.push((new as u32, e));
                    }
                }
            })?;
            if over {
                return Err(batch_bound("a field's extents passed what the sizing pass counted"));
            }
            let mut dl = Vec::new();
            dl.try_reserve_exact(rows.len()).map_err(oom("a merge's lengths"))?;
            if f == sh.by {
                pieces(rows.len(), &mut t, |p| dl.extend(rows[p].iter().map(|x| x.0)))?;
            } else {
                pieces(rows.len(), &mut t, |p| dl.extend(rows[p].iter().map(|x| at(x).map_or(0, |fd| fd.dl(x.2 as usize)))))?;
            }
            inputs.push(seg::FieldInput { cfg: sh.cfgs[f].try_clone()?, dl, nulls, ext });
        }
        inputs
    };
    // E7: the columns, one at a time
    let mut columns = {
        site!(Charge::E7Columns);
        Vec::with_capacity(sh.nc)
    };
    let col_dir = {
        site!(Charge::E7Columns);
        if sh.nc > 0 { Some(Arc::new(seg::TempDir::new_in_held(&root.0, "columns", seg::Held::limited(limit.clone(), None))?)) } else { None }
    };
    for c in 0..sh.nc {
        site!(Charge::E7Columns);
        let cin: Vec<Option<&column::ColumnData>> = segs.iter().map(|x| x.0.columns.get(c)).collect();
        let mut tick = |k: usize| {
            #[cfg(feature = "oracle")]
            crate::oracle::work(k as u64);
            let _ = k;
            t.call()
        };
        columns.push(column::merge_column_with(&sh.specs[c], sh.impure[c], &cin, &rows, col_dir.as_ref(), &format!("column-{c}"), true, &mut tick)?);
    }
    // E5, E12: the assembler
    let reserve = seg::AsmReserve { lex_bytes: s.lex_bytes, terms: s.terms, longest_key: s.longest, pos_words: s.field_pos_words.clone() };
    let mut asm = {
        site!(Charge::E12Assembler);
        let asm = {
            site!(Charge::E5FieldCopies);
            seg::Assembler::new_exact(sh.order, sh.meta.clone(), inputs, columns, ids, &reserve)?
        };
        asm.to_file_held(&root.0, &path, Some(&root.1), seg::Held::limited(limit.clone(), None))?
    };
    drop(reserve);
    // the batches
    let enc = asm.encoder();
    let nb = s.batches.len();
    if threads <= 1 || nb == 1 {
        let mut w = Worker::new(segs, s)?;
        for b in 0..nb {
            if t.call() {
                return Err(interrupted());
            }
            let e = w.encode(b, segs, s, &new_of, &enc, &mut t)?;
            #[cfg(feature = "oracle")]
            crate::oracle::queued(s.bounds[b]);
            append(&mut asm, b, &e, s, &mut t)?;
            drop(e);
        }
    } else {
        parallel(segs, s, threads, queue_bytes, &new_of, &enc, &mut asm, stop)?;
    }
    drop(enc);
    drop(new_of);
    drop(rows);
    if t.call() {
        return Err(interrupted());
    }
    let mut info = asm.info(0);
    {
        site!(Charge::E6Finalization);
        asm.finish_scratch_file_ticked(&mut |n| t.tick(n))?;
    }
    let len = std::fs::metadata(&path)?.len();
    if output_limit.is_some_and(|m| len > m) {
        return Err(refused(io::ErrorKind::StorageFull, "merge-scratch-limit", format!("this merge's output of {len} bytes passes its limit"), None));
    }
    info.bytes = len;
    Ok(Assembled { path, len, info, _dir: root })
}

/// Appends batch `b` under `t` (its inline positions re-encoded a tick's worth at a time, G7),
/// recording it for the tests (`oracle::take_batches`).
fn append(asm: &mut seg::Assembler, b: usize, e: &seg::Encoded, s: &Sizing, t: &mut impl Ticker) -> io::Result<()> {
    #[cfg(feature = "oracle")]
    crate::oracle::append_panics(b);
    #[cfg(feature = "oracle")]
    crate::oracle::record_batch(e.first_name(), e.bytes(), s.bounds[b]);
    let _ = (b, s);
    asm.append_checked(e, t)
}

type Queue = (std::sync::Mutex<QueueState>, std::sync::Condvar);

fn lock(queue: &Queue) -> std::sync::MutexGuard<'_, QueueState> {
    // nothing panics holding it; a poisoned lock's state is still whole
    queue.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The merge's stop, on the way out of the workers' scope however it is left (F10): the atomic
/// first (workers poll it), then the quota's flag and its waiters, then the fixtures' holds. A
/// host unwind (a panic in `append`, a failed worker start) can't leave a worker waiting.
struct StopOnExit<'a> {
    flag: &'a AtomicBool,
    queue: &'a Queue,
}

impl Drop for StopOnExit<'_> {
    fn drop(&mut self) {
        self.flag.store(true, Relaxed);
        lock(self.queue).stop = true;
        self.queue.1.notify_all();
        #[cfg(feature = "oracle")]
        crate::oracle::wake_holds();
    }
}

/// A batch's share of the quota, released by its owner (F10): `append` releases it as the batch
/// goes in; dropped anywhere else (an error, a cancel, an unwind) it is released all the same.
struct Reserved<'a> {
    queue: &'a Queue,
    bound: u64,
}

impl Reserved<'_> {
    /// Released as batch `at` is appended: the next to append moves on under the same hold.
    fn appended(self, at: usize) {
        let mut q = lock(self.queue);
        q.queued -= self.bound;
        q.appended = at + 1;
        drop(q);
        self.queue.1.notify_all();
        std::mem::forget(self);
    }
}

impl Drop for Reserved<'_> {
    fn drop(&mut self) {
        lock(self.queue).queued -= self.bound;
        self.queue.1.notify_all();
    }
}

/// A worker's finished batch, with its reservation.
type Done<'a> = (usize, Reserved<'a>, std::thread::Result<io::Result<seg::Encoded>>);

/// Workers encode batches under the byte quota; this thread appends them in order, calling the
/// host's stop on every timed receive (10 ms) and every batch (R7, I29).
#[allow(clippy::too_many_arguments)]
fn parallel(segs: &[SegView], s: &Sizing, threads: usize, queue_bytes: u64, new_of: &[Vec<u32>], enc: &seg::Encoder, asm: &mut seg::Assembler, stop: &dyn Fn() -> bool) -> io::Result<()> {
    let nb = s.batches.len();
    let flag = AtomicBool::new(false);
    let queue: Queue = (std::sync::Mutex::new(QueueState { next: 0, appended: 0, queued: 0, stop: false, workers: 0 }), std::sync::Condvar::new());
    let mut panicked = None;
    let done = std::thread::scope(|scope| {
        // set before the first worker starts: whatever ends this scope stops the merge
        let _stop = StopOnExit { flag: &flag, queue: &queue };
        let (send, recv) = std::sync::mpsc::channel::<Done>();
        let mut done = Ok(());
        for k in 0..threads.min(nb) {
            let (send, flag, queue, new_of, enc) = (send.clone(), &flag, &queue, new_of, enc);
            let work = move || {
                #[cfg(feature = "oracle")]
                let _w = crate::oracle::WorkerCount::enter();
                let mut w = match Worker::new(segs, s) {
                    Ok(w) => w,
                    Err(e) => {
                        let _ = send.send((usize::MAX, Reserved { queue, bound: 0 }, Ok(Err(e))));
                        return;
                    }
                };
                loop {
                    let b = {
                        let mut q = lock(queue);
                        if q.stop || q.next >= nb {
                            return;
                        }
                        q.next += 1;
                        q.next - 1
                    };
                    // the fixtures' rendezvous comes before the quota (I40)
                    #[cfg(feature = "oracle")]
                    if !crate::oracle::hold_point(b, flag) {
                        return;
                    }
                    let Some(r) = acquire(queue, b, s.bounds[b], queue_bytes) else { return };
                    let mut t = FlagTicker { flag, done: 0 };
                    let e = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| w.encode(b, segs, s, new_of, enc, &mut t)));
                    if send.send((b, r, e)).is_err() {
                        return;
                    }
                }
            };
            #[cfg(feature = "oracle")]
            let started = if crate::oracle::spawn_fails(k) { Err(io::Error::other(format!("injected spawn failure of worker {k}"))) } else { std::thread::Builder::new().spawn_scoped(scope, work).map(drop) };
            #[cfg(not(feature = "oracle"))]
            let started = std::thread::Builder::new().spawn_scoped(scope, work).map(drop);
            let _ = k;
            if let Err(e) = started {
                // the workers started stop with the scope
                done = Err(e);
                break;
            }
        }
        drop(send);
        // the appends' own polls (G7), beside the one each timed receive makes
        let mut t = HostTicker::new(stop);
        let mut ready: Vec<Option<(Reserved, seg::Encoded)>> = (0..nb).map(|_| None).collect();
        let mut at = 0;
        while at < nb && done.is_ok() && panicked.is_none() {
            match recv.recv_timeout(std::time::Duration::from_millis(10)) {
                Ok((b, r, e)) => match e {
                    Ok(Ok(e)) => ready[b] = Some((r, e)),
                    Ok(Err(e)) => done = Err(e),
                    Err(p) => panicked = Some(p),
                },
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    done = Err(io::Error::other("a merge's workers ended before its batches did"));
                }
            }
            if done.is_err() || panicked.is_some() {
                break;
            }
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(stop)) {
                Ok(false) => {}
                Ok(true) => {
                    done = Err(interrupted());
                    break;
                }
                Err(p) => {
                    panicked = Some(p);
                    break;
                }
            }
            while let Some((r, e)) = ready.get_mut(at).and_then(Option::take) {
                if let Err(err) = append(asm, at, &e, s, &mut t) {
                    done = Err(err);
                    break;
                }
                drop(e);
                r.appended(at);
                at += 1;
            }
        }
        done
    });
    #[cfg(feature = "oracle")]
    crate::oracle::QUEUE_LEFT.store(lock(&queue).queued, Relaxed);
    if let Some(p) = panicked {
        std::panic::resume_unwind(p);
    }
    done
}

/// Starts batch `b` under the quota (R14 item 2, C15): it is the next to append, or the queued
/// batches plus its bound fit; tested and reserved under one hold of the mutex. Its share, or
/// None if the merge stopped.
fn acquire(queue: &Queue, b: usize, bound: u64, quota: u64) -> Option<Reserved<'_>> {
    #[cfg(feature = "oracle")]
    if crate::oracle::quota_mutant() {
        // the RED mutant of `queue_quota_atomic`: tested and reserved under two holds
        loop {
            let q = lock(queue);
            if q.stop {
                return None;
            }
            if b == q.appended || q.queued + bound <= quota {
                break;
            }
            drop(queue.1.wait(q).unwrap_or_else(std::sync::PoisonError::into_inner));
        }
        // a window between the test and the reservation, so that the race shows
        std::thread::sleep(std::time::Duration::from_millis(1));
        let mut q = lock(queue);
        q.queued += bound;
        crate::oracle::queued(q.queued);
        return Some(Reserved { queue, bound });
    }
    let mut q = lock(queue);
    while !q.stop && !(b == q.appended || q.queued + bound <= quota) {
        #[cfg(feature = "oracle")]
        crate::oracle::QUOTA_WAITING.fetch_add(1, Relaxed);
        q = queue.1.wait(q).unwrap_or_else(std::sync::PoisonError::into_inner);
        #[cfg(feature = "oracle")]
        crate::oracle::QUOTA_WAITING.fetch_sub(1, Relaxed);
    }
    if q.stop {
        return None;
    }
    q.queued += bound;
    #[cfg(feature = "oracle")]
    crate::oracle::queued(q.queued);
    let _ = q.workers;
    Some(Reserved { queue, bound })
}

impl Segment {
    /// I12: column `column`'s bounds (as `column_bounds` gives them) with `stop` called every
    /// 4,096 block summaries: `Interrupted` as soon as it returns true. They are kept with the
    /// segment, for the next call, where their heap is at most 1 KiB and within `keep`, which it is
    /// taken from: `keep` is all that a host's calls can add to its heap. Longer ones are borrowed
    /// from the segment's bytes, and read again at each call.
    pub fn column_bounds_with(&self, column: u16, keep: &mut usize, stop: &dyn Fn() -> bool) -> io::Result<crate::ColumnBoundsRef<'_>> {
        match self.index().columns.get(column as usize) {
            None => Ok(crate::ColumnBoundsRef { min_max: None, nulls: true }),
            Some(c) => {
                let b = c.column_bounds_with(keep, stop)?;
                Ok(crate::ColumnBoundsRef { min_max: b.min_max, nulls: b.nulls != 0 })
            }
        }
    }

    /// R31: the length and CRC32 of the bytes this mapping holds, read in place 1 MiB at a time
    /// with `stop` called before each (F7: the held bytes themselves, padding and any bytes past
    /// the sections included, not what `write_to` would write again). A segment built in memory
    /// holds no bytes: its `write_to` output, with the same stops. A stop is
    /// `Err(Interrupted)` (refusal `interrupted`), returned at once: never handed to a
    /// `write_all`, which would retry it.
    pub fn checksum(&self, stop: &dyn Fn() -> bool) -> io::Result<(u64, u32)> {
        if let Some(bytes) = self.0.held_bytes() {
            let mut h = crc32fast::Hasher::new();
            for chunk in bytes.chunks(1 << 20) {
                if stop() {
                    return Err(interrupted());
                }
                h.update(chunk);
                #[cfg(feature = "oracle")]
                crate::oracle::work(chunk.len() as u64);
            }
            return Ok((bytes.len() as u64, h.finalize()));
        }
        struct Crc<'a> {
            h: crc32fast::Hasher,
            n: u64,
            stop: &'a dyn Fn() -> bool,
            pending: usize,
            stopped: bool,
        }
        impl Write for Crc<'_> {
            fn write(&mut self, b: &[u8]) -> io::Result<usize> {
                let mut at = 0;
                while at < b.len() {
                    if self.pending == 0 {
                        if (self.stop)() {
                            // an error `write_all` passes on (it retries `Interrupted`)
                            self.stopped = true;
                            return Err(io::Error::other("the checksum was stopped"));
                        }
                        self.pending = 1 << 20;
                    }
                    let k = self.pending.min(b.len() - at);
                    self.h.update(&b[at..at + k]);
                    #[cfg(feature = "oracle")]
                    crate::oracle::work(k as u64);
                    self.n += k as u64;
                    self.pending -= k;
                    at += k;
                }
                Ok(b.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut c = Crc { h: crc32fast::Hasher::new(), n: 0, stop, pending: 0, stopped: false };
        match self.write_to(&mut c) {
            Ok(_) => Ok((c.n, c.h.finalize())),
            Err(_) if c.stopped => Err(interrupted()),
            Err(e) => Err(e),
        }
    }

    /// R31 for `exclude`: what `checksum` returns for intact bytes, reading only what `exclude`
    /// and `exclusion_from_bytes` read of the file (the header, which names the segment and counts
    /// its rows, and the ids section). The ids section is read a MiB at a time, `stop` called
    /// before each (and once before the header), and checked against the CRC32 the header
    /// records for it: `InvalidData` if it differs. Each other section enters the file's CRC32 by
    /// the length and CRC32 the header records, and the padding as the zeros `write_to` writes
    /// (`InvalidData` for any other layout). So the answer equals the host's record of the
    /// segment's length and CRC32 only if the header is that segment's (bar a CRC32 collision,
    /// as for `checksum`), and then the ids are its ids. Sections it doesn't read are not checked:
    /// `checksum` or `verify` before reading them. A segment built in memory: `checksum`.
    pub fn exclude_checksum(&self, stop: &dyn Fn() -> bool) -> io::Result<(u64, u32)> {
        self.0.exclude_checksum(stop).unwrap_or_else(|| self.checksum(stop))
    }

    /// How many bytes `exclude_checksum` reads: the header and the ids section (`serialized_len`
    /// for a segment built in memory).
    pub fn exclude_checksum_bytes(&self) -> u64 {
        self.0.exclude_checksum_bytes().unwrap_or_else(|| self.serialized_len())
    }

    /// The length and CRC32 that the segment's file had when it was written, by its header alone: the CRC32s
    /// of the sections that it records, and the padding as zeros. A copy with this answer is whole; one of
    /// bytes that have changed since has another. (Opening checked the header against its own checksum.)
    /// `InvalidData` for a layout that `write_to` doesn't write. A segment built in memory: `checksum`.
    pub fn written_checksum(&self) -> io::Result<(u64, u32)> {
        self.0.written_checksum().unwrap_or_else(|| self.checksum(&|| false))
    }

    /// R14 class A3: exactly what opening these bytes allocates (the section table twice, fields
    /// with their analyzer texts, columns), read from the header before anything is built. Err
    /// where opening would refuse the header.
    pub fn metadata_bytes(bytes: &[u8]) -> io::Result<u64> {
        seg::metadata_bytes(bytes).map(seg::Metadata::peak)
    }

    /// The segment's rows, excluded or not.
    pub fn rows(&self) -> u64 {
        self.0.rows() as u64
    }

    /// The length of the bytes this segment was opened from (what `checksum` reads of a mapped
    /// file); None for a segment built in memory.
    pub fn held_len(&self) -> Option<u64> {
        self.0.held_bytes().map(|b| b.len() as u64)
    }

    /// `metadata_bytes` of the bytes this segment was opened from (a mapped file's header); a
    /// segment built in memory has none to read: Err(InvalidInput).
    pub fn held_metadata_bytes(&self) -> io::Result<u64> {
        let buf = self.0.held_bytes().ok_or_else(|| crate::bad_input("a segment built in memory has no header to read"))?;
        seg::metadata_bytes(buf).map(seg::Metadata::peak)
    }

    /// The Rust heap this opened segment retains for its header (what `metadata_bytes` counts,
    /// less the section entries opening frees); Err(InvalidInput) for one built in memory.
    pub fn retained_metadata_bytes(&self) -> io::Result<u64> {
        let buf = self.0.held_bytes().ok_or_else(|| crate::bad_input("a segment built in memory has no header to read"))?;
        seg::metadata_bytes(buf).map(seg::Metadata::retained)
    }

    /// A segment file's bytes, mapped, for `metadata_bytes` to read before `from_bytes` builds
    /// anything from them (R14 class A3). The file must not change while mapped.
    pub fn map_file(file: &std::fs::File) -> io::Result<Arc<dyn AsRef<[u8]> + Send + Sync>> {
        // SAFETY: as `Segment::open`: bitbm25 never writes a file in place.
        Ok(Arc::new(unsafe { memmap2::Mmap::map(file)? }))
    }
}

impl SegmentInfo {
    /// The info of a merge that kept nothing (tests).
    #[doc(hidden)]
    pub fn empty_for_tests() -> SegmentInfo {
        SegmentInfo { rows: 0, format_version: seg::VERSION, params: Params::default(), positions: false, bytes: 0, tuning: String::new(), schema: SchemaId::default(), fields: 0, columns: 0, order_field: None, impure: Vec::new() }
    }
}

