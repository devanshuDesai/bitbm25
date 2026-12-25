//! A row analyzed once, when it is inserted, into a compact section the builder takes without
//! analyzing it again (the write path's pre-analyzed pending records: plan 2026-12-14, R21, R23).
//!
//! The section, written under a schema's `n` fields:
//! 1. a varint count of the fields present (not NULL);
//! 2. per field present, ascending: varint field number, varint `dl` (its terms), varint
//!    `extent - dl` (its positions' effective extent, max(past the last position, dl), as
//!    `commit` records it), varint count of distinct terms;
//! 3. per term, ascending: varint length of the prefix it shares with the term before, varint
//!    length of the rest, the rest's bytes, varint tf;
//! 4. when the field keeps positions, after each term's tf its tf positions as varint gaps
//!    (zero gaps where tokens stack).
//!
//! `RowAnalyzer::analyze_row` writes it through the tokenizing `Builder::add_row` runs
//! (`try_field_tokens`), and refuses as it writes everything `decode_analyzed` would refuse, so
//! a section the reader would refuse is never written. `decode_analyzed` reads one streaming,
//! holding one term and one term's positions, and validates all of it; `Builder::add_analyzed`
//! is its sink.

use std::io;
use std::sync::Arc;

use crate::analyzer::{elements, limit_text, position_limit, positions_over_limit, span_limit, term_bytes_limit, try_field_tokens};
use crate::{Analyzer, PositionGaps, Schema, TextValue};

/// `analyzed-row-invalid` (InvalidData): a section the decoder refuses, or a row the writer
/// refuses because the decoder would.
fn invalid(msg: impl Into<String>) -> io::Error {
    crate::refused(io::ErrorKind::InvalidData, "analyzed-row-invalid", msg, None)
}

/// The longest term a field's sections may hold: its analyzer's `max_term_bytes`, under the term
/// limit a test set for its thread (`oracle::set_term_limit`).
pub(crate) fn term_limit(a: &Analyzer) -> Option<usize> {
    let derived = a.max_term_bytes();
    #[cfg(any(test, feature = "oracle"))]
    if let Some(cap) = crate::oracle::term_limit() {
        return Some(derived.map_or(cap, |d| d.min(cap)));
    }
    derived
}

/// A byte buffer that refuses to grow past its limit (M2): a write that would pass it appends
/// nothing and is `row-too-large`. What `analyze_row` writes a section into, so a row's encoding
/// stops at the room its record has (R23).
pub struct BoundedBuf {
    buf: Vec<u8>,
    limit: usize,
}

impl BoundedBuf {
    pub fn new(limit: usize) -> BoundedBuf {
        BoundedBuf { buf: Vec::new(), limit }
    }

    /// `buf`, its bytes kept, refusing to grow past `limit` bytes in all (past its length if it is
    /// longer). Its capacity is kept too: a buffer reserved or reused grows no further within it.
    pub fn from_vec(buf: Vec<u8>, limit: usize) -> BoundedBuf {
        BoundedBuf { limit: limit.max(buf.len()), buf }
    }

    pub fn push(&mut self, b: u8) -> io::Result<()> {
        self.extend(&[b])
    }

    pub fn extend(&mut self, b: &[u8]) -> io::Result<()> {
        if b.len() > self.limit - self.buf.len() {
            return Err(crate::refuse("row-too-large", format!("a row's analyzed section passes its {} bytes", self.limit)));
        }
        self.buf.extend_from_slice(b);
        Ok(())
    }

    pub fn len(&self) -> usize {
        self.buf.len()
    }

    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    pub fn into_inner(self) -> Vec<u8> {
        self.buf
    }

    /// Room for `n` more bytes, within the limit, so the writes after it don't regrow the buffer.
    fn reserve(&mut self, n: usize) {
        self.buf.reserve(n.min(self.limit - self.buf.len()));
    }

    fn truncate(&mut self, len: usize) {
        self.buf.truncate(len);
    }

    fn varint(&mut self, mut v: u64) -> io::Result<()> {
        if self.limit - self.buf.len() >= 10 {
            // room for the longest varint: straight into the buffer
            while v >= 0x80 {
                self.buf.push(v as u8 | 0x80);
                v >>= 7;
            }
            self.buf.push(v as u8);
            return Ok(());
        }
        let (mut b, mut n) = ([0u8; 10], 0);
        while v >= 0x80 {
            b[n] = v as u8 | 0x80;
            v >>= 7;
            n += 1;
        }
        b[n] = v as u8;
        self.extend(&b[..=n])
    }
}

/// The buffers one row's analysis reuses (M4): one per backend, shared by every `RowAnalyzer`.
#[derive(Default)]
pub struct RowScratch {
    /// A field's distinct terms, back to back.
    text: String,
    /// Per token, its position.
    pos: Vec<u32>,
    /// The field's distinct terms, in order of first use.
    terms: Vec<Term>,
    /// The field's distinct terms by term: each one's (`key`, `capped_len`, index in `terms`).
    sorted: Vec<u128>,
    /// Per token, the next token of its term (`END` after the last): a term's tokens in token
    /// order, so its positions ascend.
    next: Vec<u32>,
    /// An open-addressing table from a term to its index in `terms` plus 1 (0: empty), at most
    /// half full.
    slots: Vec<u32>,
    /// The odd multiplier hashing terms into `slots`, drawn from std's random hasher keys once a
    /// backend (0 until then), so no row is built to collide.
    seed: u64,
}

/// No next token.
const END: u32 = u32::MAX;

/// A distinct term of a field: its first 8 bytes big-endian (zero-padded), its length capped at 9,
/// its first and last tokens, its token count, its bytes in `text` and its hash. Ordering by
/// (`key`, `capped_len`), then by the terms' bytes where both of those are equal, is the terms'
/// byte order. Keys that differ differ as the terms do: at the first byte where the keys differ,
/// either both terms have that byte or the shorter term ends there, a prefix of the other. Equal
/// keys of terms of at most 8 bytes leave their lengths to compare (the longer one's extra bytes
/// are 0, the shorter its prefix), and a term of at most 8 bytes comes before a longer one of its
/// key (its prefix), so lengths capped at 9 order those too. Only terms of over 8 bytes that share
/// a key compare their bytes: most comparisons read no term.
#[derive(Clone, Copy)]
struct Term {
    key: u64,
    capped_len: u32,
    first: u32,
    last: u32,
    tf: u32,
    start: usize,
    end: usize,
    hash: u64,
}

/// `term`'s sort key (see `Term`), its bytes shifted in (no copy through a buffer).
pub(crate) fn key(term: &[u8]) -> (u64, u32) {
    let k = match term.first_chunk::<8>() {
        Some(b) => u64::from_be_bytes(*b),
        None => (be(term) << (8 * (7 - term.len()))) << 8,
    };
    (k, term.len().min(9) as u32)
}

/// Up to 8 bytes as a big-endian number.
fn be(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0, |k, &b| k << 8 | u64::from(b))
}

/// Multiply-shift hashing of a term whose key is `key`, under the odd multiplier `m`: the key and
/// length, then each further 8 bytes. The table's index is the high bits.
pub(crate) fn hash(term: &[u8], key: u64, m: u64) -> u64 {
    let mut h = (key ^ term.len() as u64).wrapping_mul(m);
    for c in term.get(8..).unwrap_or_default().chunks(8) {
        h = (h.rotate_left(32) ^ be(c)).wrapping_mul(m);
    }
    h
}

impl RowScratch {
    pub fn new() -> RowScratch {
        RowScratch::default()
    }

    /// The heap bytes the buffers hold.
    pub fn retained_bytes(&self) -> usize {
        self.text.capacity()
            + (self.pos.capacity() + self.next.capacity() + self.slots.capacity()) * 4
            + self.terms.capacity() * std::mem::size_of::<Term>()
            + self.sorted.capacity() * 16
    }

    /// Gives back what a large row grew the buffers to, keeping at most `bytes` (R1: the host
    /// calls it after each row, so one oversized row costs one shrink).
    pub fn shrink_to(&mut self, bytes: usize) {
        if self.retained_bytes() <= bytes {
            return;
        }
        self.clear(0);
        self.text.shrink_to(bytes / 4);
        self.terms.shrink_to(bytes / 8 / std::mem::size_of::<Term>());
        self.sorted.shrink_to(bytes / 8 / 16);
        self.slots.shrink_to(bytes / 8 / 4);
        self.pos.shrink_to(bytes / 16 / 4);
        self.next.shrink_to(bytes / 16 / 4);
    }

    /// Empties the buffers for a field, the table `cap` slots (a power of two, or 0).
    fn clear(&mut self, cap: usize) {
        self.text.clear();
        self.pos.clear();
        self.next.clear();
        self.terms.clear();
        self.slots.clear();
        self.slots.resize(cap, 0);
        if self.seed == 0 {
            use std::hash::BuildHasher;
            self.seed = std::hash::RandomState::new().hash_one(0x6734_u64) | 1;
        }
    }

    /// Adds the field's next token, `t` at position `p`: to its term if `t` was seen, else as a
    /// new term whose bytes are copied to `text`.
    #[inline]
    fn add(&mut self, t: &str, p: u32) {
        let RowScratch { text, pos, next, terms, slots, seed, .. } = self;
        // tokens are counted within the span limit first, so a u32
        let i = pos.len() as u32;
        pos.push(p);
        next.push(END);
        let b = t.as_bytes();
        let (k, capped_len) = key(b);
        let h = hash(b, k, *seed);
        let mask = slots.len() - 1;
        let mut s = (h >> (64 - slots.len().trailing_zeros())) as usize;
        loop {
            let e = slots[s];
            if e == 0 {
                break;
            }
            let term = &mut terms[e as usize - 1];
            if term.key == k && term.capped_len == capped_len && (capped_len <= 8 || text.as_bytes()[term.start..term.end] == *b) {
                next[term.last as usize] = i;
                term.last = i;
                term.tf += 1;
                return;
            }
            s = (s + 1) & mask;
        }
        // a term count is at most the token count: a u32
        slots[s] = terms.len() as u32 + 1;
        text.push_str(t);
        terms.push(Term { key: k, capped_len, first: i, last: i, tf: 1, start: text.len() - b.len(), end: text.len(), hash: h });
        if 2 * terms.len() > slots.len() {
            self.grow();
        }
    }

    /// Doubles the table, putting every term back.
    #[cold]
    fn grow(&mut self) {
        let cap = 2 * self.slots.len();
        let shift = 64 - cap.trailing_zeros();
        self.slots.clear();
        self.slots.resize(cap, 0);
        for (at, t) in self.terms.iter().enumerate() {
            let mut s = (t.hash >> shift) as usize;
            while self.slots[s] != 0 {
                s = (s + 1) & (cap - 1);
            }
            self.slots[s] = at as u32 + 1;
        }
    }

    /// Orders the field's terms by term in `sorted`: by (key, length up to 9) as one integer, then
    /// terms over 8 bytes that share a key by their bytes (distinct terms: equal keys and lengths
    /// up to 8 bytes cannot both hold).
    fn sort(&mut self) {
        let RowScratch { text, terms, sorted, .. } = self;
        sorted.clear();
        sorted.extend(terms.iter().enumerate().map(|(at, t)| place(t.key, t.capped_len, at as u32)));
        sort_terms(sorted, |at| {
            let t = &terms[at as usize];
            &text.as_bytes()[t.start..t.end]
        });
    }
}

/// What `sort_terms` sorts: a term's `key` and the number its caller gives it.
pub(crate) fn place(key: u64, capped_len: u32, number: u32) -> u128 {
    u128::from(key) << 64 | u128::from(capped_len) << 32 | u128::from(number)
}

/// Orders distinct terms, each one's `place`, by their bytes, which `bytes` gives by number.
#[inline]
pub(crate) fn sort_terms<'t>(places: &mut [u128], bytes: impl Fn(u32) -> &'t [u8]) {
    places.sort_unstable();
    for run in places.chunk_by_mut(|a, b| a >> 32 == b >> 32).filter(|r| r.len() > 1) {
        run.sort_unstable_by(|a, b| bytes(*a as u32).cmp(bytes(*b as u32)));
    }
}

/// How a row's fields are analyzed, for one schema (R1): each field's analyzer, gaps mode and
/// positions flag, all read from the shared schema, so it holds nothing of its own beyond it.
/// Immutable.
pub struct RowAnalyzer {
    schema: Arc<Schema>,
}

/// The tokens between two calls of a host's stop check (I15).
const STOP_EVERY: u64 = 4096;

impl RowAnalyzer {
    pub fn new(schema: Arc<Schema>) -> RowAnalyzer {
        RowAnalyzer { schema }
    }

    /// Appends one section (unframed) for `texts`, one per schema field (None = NULL; missing
    /// trailing ones are NULL). `stop` runs every 4,096 tokens (Err(Interrupted) when it says so).
    /// Every limit the decoder checks (term length against `max_term_bytes`, the whole-row span
    /// total, counts) is checked here as the section is encoded; a violation is refusal
    /// `analyzed-row-invalid`. A position past the builder's limit is `row-positions-over-limit`,
    /// as `try_field_tokens` raises it, and a full buffer `row-too-large`. On any error `out` is
    /// as it was (C14).
    pub fn analyze_row(&self, scratch: &mut RowScratch, texts: &[Option<TextValue>], out: &mut BoundedBuf, stop: &dyn Fn() -> bool) -> io::Result<()> {
        self.check_width(texts)?;
        let start = out.len();
        let r = self.encode(scratch, texts, out, stop, false).map(drop);
        if r.is_err() {
            out.truncate(start);
        }
        r
    }

    /// C16 for a row stored raw unless its analysis is kept: `analyze_row` into `out`, Ok(true).
    /// Where the section can't be kept (`out` full, or a term past a limit only sections have:
    /// its length, the row's distinct term bytes), `out` is as it was, the rest of the row is
    /// checked as `check_row` checks it, and the answer is Ok(false). What `check_row` refuses is
    /// refused as it refuses it, a span total past its limit too (`row-positions-over-limit`). Each
    /// field is tokenized once.
    pub fn analyze_or_check(&self, scratch: &mut RowScratch, texts: &[Option<TextValue>], out: &mut BoundedBuf, stop: &dyn Fn() -> bool) -> io::Result<bool> {
        self.check_width(texts)?;
        let start = out.len();
        let r = self.encode(scratch, texts, out, stop, true);
        if r.as_ref().map_or(true, |kept| !kept) {
            out.truncate(start);
        }
        r
    }

    fn check_width(&self, texts: &[Option<TextValue>]) -> io::Result<()> {
        match texts.len() > self.schema.fields.len() {
            true => Err(crate::bad_input(format!("a row of {} texts for {} text fields", texts.len(), self.schema.fields.len()))),
            false => Ok(()),
        }
    }

    /// `analyze_row`'s encoding, Ok(true). With `check`, what `out` can't hold or a section's own
    /// limit refuses ends the section, not the row: the rest is tokenized for its counts alone,
    /// a span total past its limit is `row-positions-over-limit` (as `check_row` refuses it), and
    /// the answer is Ok(false), `out` holding part of a section.
    fn encode(&self, scratch: &mut RowScratch, texts: &[Option<TextValue>], out: &mut BoundedBuf, stop: &dyn Fn() -> bool, check: bool) -> io::Result<bool> {
        // whether the section goes on after a write: under `check`, a refusal of it ends it
        let goes_on = |r: io::Result<()>| match r {
            Ok(()) => Ok(true),
            Err(_) if check => Ok(false),
            Err(e) => Err(e),
        };
        let mut writing = goes_on(out.varint(texts.iter().flatten().count() as u64))?;
        let (mut tokens, mut total, mut term_bytes) = (0u64, 0u64, 0u64);
        for (f, value) in texts.iter().enumerate() {
            let Some(value) = value else { continue };
            let spec = &self.schema.fields[f];
            // past the span limit the row is refused below: count, keep nothing; and nothing once
            // the section ended
            let room = match writing {
                true => span_limit().saturating_sub(total),
                false => 0,
            };
            if writing {
                scratch.clear(16);
            }
            let (mut stopped, mut dl) = (false, 0u64);
            try_field_tokens(&spec.analyzer, spec.gaps, *value, |t, p| {
                if stopped {
                    return;
                }
                tokens += 1;
                if tokens % STOP_EVERY == 0 && stop() {
                    stopped = true;
                    return;
                }
                dl += 1;
                if dl <= room {
                    scratch.add(t, p);
                }
            })?;
            if stopped {
                return Err(crate::interrupted());
            }
            total += dl;
            if total > span_limit() {
                let what = format!("a row holds at most {} terms", limit_text(span_limit()));
                return Err(if check { positions_over_limit(what) } else { invalid(what) });
            }
            if writing {
                // within the span limit, so a u32
                writing = goes_on(self.encode_field(scratch, f, dl as u32, &mut term_bytes, out))?;
            }
        }
        Ok(writing)
    }

    /// Encodes field `f` from the scratch, which holds its `dl` tokens: its terms in byte order,
    /// each with its count and, under positions, its positions. A term past the field's limit, or
    /// the row's distinct term bytes (`term_bytes`, so far) past theirs, is `analyzed-row-invalid`.
    fn encode_field(&self, scratch: &mut RowScratch, f: usize, dl: u32, term_bytes: &mut u64, out: &mut BoundedBuf) -> io::Result<()> {
        let spec = &self.schema.fields[f];
        // positions ascend, the last is the largest, and it is below the position limit, so one
        // past it is a u32 too
        let extent = scratch.pos.last().map_or(0, |p| p + 1).max(dl);
        scratch.sort();
        let RowScratch { text, pos, terms, sorted, next, .. } = &*scratch;
        let term = |t: &Term| &text.as_bytes()[t.start..t.end];
        let by_term = || sorted.iter().map(|&o| &terms[o as u32 as usize]);
        let limit = term_limit(&spec.analyzer);
        let mut field_bytes = 0;
        for t in by_term() {
            let len = term(t).len();
            field_bytes += len;
            if limit.is_some_and(|m| len > m) {
                return Err(invalid(format!("a term of {len} bytes where field {f}'s analyzer emits at most {}", limit.unwrap_or(0))));
            }
            *term_bytes += len as u64;
            if *term_bytes > term_bytes_limit() {
                return Err(invalid(format!("a row's distinct terms hold at most {} bytes", limit_text(term_bytes_limit()))));
            }
        }
        // the field's bytes when no term shares a prefix, its varints of one byte each
        out.reserve(4 + field_bytes + 3 * terms.len() + if spec.positions { pos.len() } else { 0 });
        out.varint(f as u64)?;
        out.varint(dl.into())?;
        out.varint((extent - dl).into())?;
        out.varint(terms.len() as u64)?;
        let mut prev: &[u8] = &[];
        for t in by_term() {
            let b = term(t);
            let shared = prev.iter().zip(b).take_while(|(a, b)| a == b).count();
            out.varint(shared as u64)?;
            out.varint((b.len() - shared) as u64)?;
            out.extend(&b[shared..])?;
            out.varint(t.tf.into())?;
            if spec.positions {
                let (mut last, mut i) = (0, t.first);
                while i != END {
                    let p = pos[i as usize];
                    out.varint((p - last).into())?;
                    last = p;
                    i = next[i as usize];
                }
            }
            prev = b;
        }
        Ok(())
    }

    /// C16: an upper bound on the row's largest position + 1 and on its span total, from text
    /// bytes alone (ruling P5): over the fields present, each element's bytes times
    /// `positions_per_byte`, plus 99 per element after the first under `Preserve` (the gap's
    /// increment of 1 is the element's first token's own), saturating. Under `convert=` the bytes
    /// are the converted text's and the factor the tokenizer's own (`tokens_per_byte`): the
    /// conversion runs, the tokenizing doesn't. None if a present field's analyzer gives no bound.
    pub fn position_bound(&self, texts: &[Option<TextValue>]) -> Option<u64> {
        let mut bound = 0u64;
        for (f, value) in texts.iter().enumerate() {
            let Some(value) = value else { continue };
            let spec = self.schema.fields.get(f)?;
            let per_byte = spec.analyzer.tokens_per_byte()?;
            let els = elements(value);
            let bytes = els.iter().fold(0u64, |n, e| n.saturating_add(spec.analyzer.tokenized_len(e)));
            let gaps = if spec.gaps == PositionGaps::Preserve { (els.len().saturating_sub(1) as u64).saturating_mul(99) } else { 0 };
            bound = bound.saturating_add(bytes.saturating_mul(per_byte)).saturating_add(gaps);
        }
        Some(bound)
    }

    /// C16: the row's full checked analysis, keeping nothing but counts: what `add_row` would
    /// refuse for its positions or span total is `row-positions-over-limit`. `stop` as in
    /// `analyze_row`.
    pub fn check_row(&self, scratch: &mut RowScratch, texts: &[Option<TextValue>], stop: &dyn Fn() -> bool) -> io::Result<()> {
        // a section with no room ends at once: what is left is the check
        self.analyze_or_check(scratch, texts, &mut BoundedBuf::new(0), stop).map(drop)
    }
}

/// Called by the decoder for each field present, then each of its terms, in order.
pub trait AnalyzedSink {
    fn field(&mut self, field: usize, dl: u32, extent: u32 /* effective: max(actual, dl) */) -> io::Result<()>;
    fn term(&mut self, term: &[u8], tf: u32, positions: &[u32] /* empty without */) -> io::Result<()>;
}

/// A sink that keeps nothing: `decode_analyzed` into it validates a section.
pub struct CheckOnly;

impl AnalyzedSink for CheckOnly {
    fn field(&mut self, _: usize, _: u32, _: u32) -> io::Result<()> {
        Ok(())
    }
    fn term(&mut self, _: &[u8], _: u32, _: &[u32]) -> io::Result<()> {
        Ok(())
    }
}

/// Decodes exactly `section`, written under `record_fields` fields, streaming: one term buffer
/// (at most the field's `max_term_bytes`, else the section's length, since a term is a shared
/// prefix of the previous term plus a suffix of the bytes left) and one positions buffer of at
/// most the bytes left. Validates everything R21 lists, including the whole-row span total;
/// sums are checked u64. Errors: InvalidData, refusal id `analyzed-row-invalid`.
///
/// Both buffers grow fallibly (`OutOfMemory`), and `stop` is called first, then every 4,096 terms, before a
/// term that would take the expanded bytes since the last call past 1 MiB, and every 2^18
/// positions within one term, whatever the sink (I11, I20): `Interrupted` once it returns true.
pub fn decode_analyzed(schema: &Schema, record_fields: usize, section: &[u8], sink: &mut impl AnalyzedSink, stop: &dyn Fn() -> bool) -> io::Result<()> {
    #[cfg(feature = "fail_reservation")]
    let _pass = crate::oracle::Pass::enter(crate::oracle::PASS_CHECK);
    let fields = &schema.fields;
    decode(record_fields, fields.len(), |f| (term_limit(&fields[f].analyzer), fields[f].positions), section, sink, stop)
}

/// Where an analyzed row's expansion reserves memory: what `oracle::fail_reservation` names (I34).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Reserve {
    /// The decoder's term buffer.
    Term = 0,
    /// The decoder's position list.
    Positions = 1,
    /// A new key the builder keeps.
    Key = 2,
    /// The builder's term map and posting lists, before a row's terms are posted.
    Map = 3,
    /// A posting list, before a posting is appended.
    Posting = 4,
    /// A several-field segment's lexicon key.
    LexiconKey = 5,
    /// A highlight's tokens as placed, and the value's elements.
    Placed = 6,
    /// A highlight's distinct terms: their map and their bytes.
    Terms = 7,
    /// A highlight's per-term lists: the matcher's positions and term sequence, the marker's
    /// tokens.
    Rows = 8,
    /// A highlight's marks: raw, joined, merged, and their tokens, parts and terms.
    Marks = 9,
    /// A highlight's span slots: each slot's positions and matched tokens.
    Slots = 10,
    /// The tokens a highlight hands back (`Highlights::tokens`), and the events fragments are
    /// cut from.
    Tokens = 11,
    /// A highlight's rendering: tags around marks.
    Render = 12,
}


/// `OutOfMemory` for a reservation at `site` that the allocator (or the test hook) refused. It
/// allocates nothing (fixes-fr2 F2: a message formatted here would need the heap that just ran
/// out); the host names what ran out of memory.
pub(crate) fn out_of_memory(_site: Reserve) -> io::Error {
    io::Error::from(io::ErrorKind::OutOfMemory)
}

/// `QuotaExceeded`: a highlight's heap would pass the budget its host set (fixes-fr2 F2). It
/// allocates nothing; the host names the budget.
pub(crate) fn over_budget() -> io::Error {
    io::Error::from(io::ErrorKind::QuotaExceeded)
}

/// Room for `extra` more entries in `m`, fallibly.
#[inline]
pub(crate) fn reserve_map<K: Eq + std::hash::Hash, V>(m: &mut std::collections::HashMap<K, V>, extra: usize, site: Reserve) -> io::Result<()> {
    reservation(site)?;
    m.try_reserve(extra).map_err(|_| out_of_memory(site))
}

/// A copy of `s`, fallibly.
#[inline]
pub(crate) fn copy_str(s: &str, site: Reserve) -> io::Result<String> {
    let mut out = String::new();
    reservation(site)?;
    out.try_reserve_exact(s.len()).map_err(|_| out_of_memory(site))?;
    out.push_str(s);
    Ok(out)
}

/// The test hook's turn at a reservation at `site`; nothing outside `fail_reservation` builds.
#[inline(always)]
pub(crate) fn reservation(_site: Reserve) -> io::Result<()> {
    #[cfg(feature = "fail_reservation")]
    if crate::oracle::reservation_fails(_site as u8) {
        return Err(out_of_memory(_site));
    }
    Ok(())
}

/// Room for `extra` more items in `v`, fallibly (amortized growth).
#[inline]
pub(crate) fn reserve<T>(v: &mut Vec<T>, extra: usize, site: Reserve) -> io::Result<()> {
    reservation(site)?;
    v.try_reserve(extra).map_err(|_| out_of_memory(site))
}

/// Room for exactly `extra` more items in `v`, fallibly.
#[inline]
pub(crate) fn reserve_exact<T>(v: &mut Vec<T>, extra: usize, site: Reserve) -> io::Result<()> {
    reservation(site)?;
    v.try_reserve_exact(extra).map_err(|_| out_of_memory(site))
}

/// How often the decoder calls its stop: terms, expanded term bytes, positions within a term.
const POLL_TERMS: usize = 4096;
const POLL_BYTES: u64 = 1 << 20;
const POLL_POSITIONS: u64 = 1 << 18;

pub(crate) fn polled(stop: &dyn Fn() -> bool) -> io::Result<()> {
    #[cfg(feature = "fail_reservation")]
    crate::oracle::expansion_polled();
    match stop() {
        true => Err(crate::interrupted()),
        false => Ok(()),
    }
}

/// The section's bytes not yet read.
struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn left(&self) -> u64 {
        self.0.len() as u64
    }

    /// A LEB128 varint: at most 10 bytes, the tenth 0 or 1.
    fn varint(&mut self) -> io::Result<u64> {
        let mut v = 0u64;
        for i in 0..10 {
            let Some((&b, rest)) = self.0.split_first() else { return Err(invalid("a section cut short")) };
            self.0 = rest;
            if i == 9 && b > 1 {
                return Err(invalid("a varint past 64 bits"));
            }
            v |= u64::from(b & 0x7f) << (7 * i);
            if b & 0x80 == 0 {
                return Ok(v);
            }
        }
        unreachable!("a tenth byte above 1 is refused")
    }

    fn take(&mut self, n: u64) -> io::Result<&'a [u8]> {
        if n > self.left() {
            return Err(invalid(format!("{n} bytes where {} are left", self.left())));
        }
        let (taken, rest) = self.0.split_at(n as usize);
        self.0 = rest;
        Ok(taken)
    }
}

/// `decode_analyzed` over `fields` fields, `field(f)` giving field `f`'s term limit and whether
/// it keeps positions. Limits the builder also checks (the span total, positions) are checked
/// after `sink` has seen the item, so a builder sink refuses with its own `builder-limit`.
pub(crate) fn decode(record_fields: usize, fields: usize, field: impl Fn(usize) -> (Option<usize>, bool), section: &[u8], sink: &mut impl AnalyzedSink, stop: &dyn Fn() -> bool) -> io::Result<()> {
    if record_fields > fields {
        return Err(invalid(format!("a section written under {record_fields} fields, for a schema of {fields}")));
    }
    // a call at the start, so that each pass's first stretch is bounded as its others are
    polled(stop)?;
    let mut r = Reader(section);
    let present = r.varint()?;
    if present > record_fields as u64 {
        return Err(invalid(format!("{present} fields present in a record of {record_fields}")));
    }
    let (mut total, mut term_bytes, mut last_field) = (0u64, 0u64, None);
    let (mut term, mut positions): (Vec<u8>, Vec<u32>) = (Vec::new(), Vec::new());
    // terms, expanded bytes and positions since the stop's last call, each counted across terms
    // (positions too: G7), all restarting at each call
    let (mut since_terms, mut since_bytes, mut since_positions) = (0usize, 0u64, 0u64);
    for _ in 0..present {
        let f = r.varint()?;
        if f >= record_fields as u64 || last_field.is_some_and(|l| f <= l) {
            return Err(invalid(format!("field {f} after {last_field:?} in a record of {record_fields}")));
        }
        last_field = Some(f);
        let f = f as usize;
        let dl = r.varint()?;
        let extent = dl.checked_add(r.varint()?).filter(|&e| e <= u64::from(u32::MAX));
        let Some(extent) = extent else { return Err(invalid(format!("field {f}: an extent past 2^32 - 1"))) };
        let count = r.varint()?;
        if count > r.left() {
            return Err(invalid(format!("field {f}: {count} terms in {} bytes", r.left())));
        }
        let (limit, keeps) = field(f);
        // dl <= extent <= 2^32 - 1
        sink.field(f, dl as u32, extent as u32)?;
        total += dl;
        if total > span_limit() {
            return Err(invalid(format!("a row of more than {} terms", limit_text(span_limit()))));
        }
        term.clear();
        let mut tfs = 0u64;
        for k in 0..count {
            let shared = r.varint()?;
            if shared > term.len() as u64 {
                return Err(invalid(format!("field {f}: a prefix of {shared} bytes shared with a term of {}", term.len())));
            }
            let len = r.varint()?;
            if limit.is_some_and(|m| shared.saturating_add(len) > m as u64) {
                return Err(invalid(format!("field {f}: a term of {} bytes where its analyzer emits at most {}", shared.saturating_add(len), limit.unwrap_or(0))));
            }
            // the row's distinct term bytes, before any is held: a term may share the whole term
            // before, so a short section can describe terms quadratic in its length
            term_bytes = term_bytes.saturating_add(shared).saturating_add(len);
            if term_bytes > term_bytes_limit() {
                return Err(invalid(format!("a row's distinct terms hold at most {} bytes", limit_text(term_bytes_limit()))));
            }
            // the shared prefix counted before the term, its suffix as it is copied a mebibyte
            // at a time: one long term does not suspend byte polling (ruling 476 overturned, F11)
            if since_terms + 1 > POLL_TERMS || since_bytes.saturating_add(shared) > POLL_BYTES {
                polled(stop)?;
                (since_terms, since_bytes, since_positions) = (0, 0, 0);
            }
            (since_terms, since_bytes) = (since_terms + 1, since_bytes.saturating_add(shared));
            #[cfg(feature = "oracle")]
            crate::oracle::expanded(1, shared, 0);
            let suffix = r.take(len)?;
            if k > 0 && suffix <= &term[shared as usize..] {
                return Err(invalid(format!("field {f}: terms not ascending")));
            }
            term.truncate(shared as usize);
            reserve(&mut term, suffix.len(), Reserve::Term)?;
            for chunk in suffix.chunks(POLL_BYTES as usize) {
                let n = chunk.len() as u64;
                if since_bytes.saturating_add(n) > POLL_BYTES {
                    polled(stop)?;
                    (since_terms, since_bytes, since_positions) = (0, 0, 0);
                }
                term.extend_from_slice(chunk);
                since_bytes = since_bytes.saturating_add(n);
                #[cfg(feature = "oracle")]
                crate::oracle::expanded(0, n, 0);
            }
            let tf = r.varint()?;
            if tf == 0 || keeps && tf > r.left() {
                return Err(invalid(format!("field {f}: a tf of {tf} with {} bytes left", r.left())));
            }
            tfs = match tfs.checked_add(tf).filter(|&t| t <= u64::from(u32::MAX)) {
                Some(t) => t,
                None => return Err(invalid(format!("field {f}: tfs past 2^32 - 1"))),
            };
            positions.clear();
            if keeps {
                // tf <= the bytes left (checked above)
                reserve(&mut positions, tf as usize, Reserve::Positions)?;
                let mut p = 0u64;
                for _ in 0..tf {
                    if since_positions == POLL_POSITIONS {
                        polled(stop)?;
                        (since_terms, since_bytes, since_positions) = (0, 0, 0);
                    }
                    since_positions += 1;
                    #[cfg(feature = "oracle")]
                    crate::oracle::expanded(0, 0, 1);
                    p = p.saturating_add(r.varint()?);
                    if p >= extent {
                        return Err(invalid(format!("field {f}: a position at or past its extent {extent}")));
                    }
                    positions.push(p as u32);
                }
            }
            sink.term(&term, tf as u32, &positions)?;
            if positions.last().is_some_and(|&p| u64::from(p) >= position_limit()) {
                return Err(invalid(format!("field {f}: a position past the builder's limit")));
            }
        }
        if tfs != dl {
            return Err(invalid(format!("field {f}: tfs summing to {tfs}, not its length {dl}")));
        }
    }
    if r.left() != 0 {
        return Err(invalid(format!("{} bytes after the last field", r.left())));
    }
    Ok(())
}
