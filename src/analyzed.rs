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
use std::ops::Range;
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

    fn truncate(&mut self, len: usize) {
        self.buf.truncate(len);
    }

    fn varint(&mut self, mut v: u64) -> io::Result<()> {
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
    /// A field's terms, back to back.
    text: String,
    /// Each term's place in `text`, and its position.
    spans: Vec<(Range<usize>, u32)>,
    /// The field's terms by term, then token order: positions ascend within a term.
    order: Vec<u32>,
}

impl RowScratch {
    pub fn new() -> RowScratch {
        RowScratch::default()
    }

    /// The heap bytes the buffers hold.
    pub fn retained_bytes(&self) -> usize {
        self.text.capacity() + self.spans.capacity() * std::mem::size_of::<(Range<usize>, u32)>() + self.order.capacity() * 4
    }

    /// Gives back what a large row grew the buffers to, keeping at most `bytes` (R1: the host
    /// calls it after each row, so one oversized row costs one shrink).
    pub fn shrink_to(&mut self, bytes: usize) {
        if self.retained_bytes() <= bytes {
            return;
        }
        self.text.clear();
        self.spans.clear();
        self.order.clear();
        self.text.shrink_to(bytes / 2);
        self.spans.shrink_to(bytes / 4 / std::mem::size_of::<(Range<usize>, u32)>());
        self.order.shrink_to(bytes / 4 / 4);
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
        let r = self.encode(scratch, texts, out, stop);
        if r.is_err() {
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

    fn encode(&self, scratch: &mut RowScratch, texts: &[Option<TextValue>], out: &mut BoundedBuf, stop: &dyn Fn() -> bool) -> io::Result<()> {
        out.varint(texts.iter().flatten().count() as u64)?;
        let RowScratch { text, spans, order } = scratch;
        let (mut tokens, mut total, mut term_bytes) = (0u64, 0u64, 0u64);
        for (f, value) in texts.iter().enumerate() {
            let Some(value) = value else { continue };
            let spec = &self.schema.fields[f];
            text.clear();
            spans.clear();
            let mut stopped = false;
            try_field_tokens(&spec.analyzer, spec.gaps, *value, |t, p| {
                if stopped {
                    return;
                }
                tokens += 1;
                if tokens % STOP_EVERY == 0 && stop() {
                    stopped = true;
                    return;
                }
                text.push_str(t);
                spans.push((text.len() - t.len()..text.len(), p));
            })?;
            if stopped {
                return Err(crate::interrupted());
            }
            total += spans.len() as u64;
            if total > span_limit() {
                return Err(invalid(format!("a row holds at most {} terms", limit_text(span_limit()))));
            }
            // within the span limit, so a u32; positions ascend, the last is the largest, and it
            // is below the position limit, so one past it is a u32 too
            let dl = spans.len() as u32;
            let extent = spans.last().map_or(0, |s| s.1 + 1).max(dl);
            order.clear();
            order.extend(0..dl);
            let term = |i: u32| &text.as_bytes()[spans[i as usize].0.clone()];
            order.sort_unstable_by(|&a, &b| term(a).cmp(term(b)).then(a.cmp(&b)));
            let limit = term_limit(&spec.analyzer);
            let mut count = 0u64;
            for run in order.chunk_by(|&a, &b| term(a) == term(b)) {
                let len = term(run[0]).len();
                if limit.is_some_and(|m| len > m) {
                    return Err(invalid(format!("a term of {len} bytes where field {f}'s analyzer emits at most {}", limit.unwrap_or(0))));
                }
                term_bytes += len as u64;
                if term_bytes > term_bytes_limit() {
                    return Err(invalid(format!("a row's distinct terms hold at most {} bytes", limit_text(term_bytes_limit()))));
                }
                count += 1;
            }
            out.varint(f as u64)?;
            out.varint(dl.into())?;
            out.varint((extent - dl).into())?;
            out.varint(count)?;
            let mut prev: &[u8] = &[];
            for run in order.chunk_by(|&a, &b| term(a) == term(b)) {
                let t = term(run[0]);
                let shared = prev.iter().zip(t).take_while(|(a, b)| a == b).count();
                out.varint(shared as u64)?;
                out.varint((t.len() - shared) as u64)?;
                out.extend(&t[shared..])?;
                out.varint(run.len() as u64)?;
                if spec.positions {
                    let mut last = 0;
                    for &i in run {
                        let p = spans[i as usize].1;
                        out.varint((p - last).into())?;
                        last = p;
                    }
                }
                prev = t;
            }
        }
        Ok(())
    }

    /// C16: an upper bound on the row's largest position + 1 and on its span total, from text
    /// bytes alone (ruling P5): over the fields present, each element's bytes times
    /// `positions_per_byte`, plus 99 per element after the first under `Preserve` (the gap's
    /// increment of 1 is the element's first token's own), saturating. None if a present field's
    /// analyzer gives no bound.
    pub fn position_bound(&self, texts: &[Option<TextValue>]) -> Option<u64> {
        let mut bound = 0u64;
        for (f, value) in texts.iter().enumerate() {
            let Some(value) = value else { continue };
            let spec = self.schema.fields.get(f)?;
            let per_byte = spec.analyzer.positions_per_byte()?;
            let els = elements(value);
            let bytes = els.iter().fold(0u64, |n, e| n.saturating_add(e.len() as u64));
            let gaps = if spec.gaps == PositionGaps::Preserve { (els.len().saturating_sub(1) as u64).saturating_mul(99) } else { 0 };
            bound = bound.saturating_add(bytes.saturating_mul(per_byte)).saturating_add(gaps);
        }
        Some(bound)
    }

    /// C16: the row's full checked analysis, keeping nothing but counts: what `add_row` would
    /// refuse for its positions or span total is `row-positions-over-limit`. `stop` as in
    /// `analyze_row`.
    pub fn check_row(&self, _scratch: &mut RowScratch, texts: &[Option<TextValue>], stop: &dyn Fn() -> bool) -> io::Result<()> {
        self.check_width(texts)?;
        let (mut tokens, mut total) = (0u64, 0u64);
        for (f, value) in texts.iter().enumerate() {
            let Some(value) = value else { continue };
            let spec = &self.schema.fields[f];
            let mut stopped = false;
            try_field_tokens(&spec.analyzer, spec.gaps, *value, |_, _| {
                if stopped {
                    return;
                }
                tokens += 1;
                total += 1;
                stopped = tokens % STOP_EVERY == 0 && stop();
            })?;
            if stopped {
                return Err(crate::interrupted());
            }
            if total > span_limit() {
                return Err(positions_over_limit(format!("a row holds at most {} terms", limit_text(span_limit()))));
            }
        }
        Ok(())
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
pub fn decode_analyzed(schema: &Schema, record_fields: usize, section: &[u8], sink: &mut impl AnalyzedSink) -> io::Result<()> {
    let fields = &schema.fields;
    decode(record_fields, fields.len(), |f| (term_limit(&fields[f].analyzer), fields[f].positions), section, sink)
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
pub(crate) fn decode(record_fields: usize, fields: usize, field: impl Fn(usize) -> (Option<usize>, bool), section: &[u8], sink: &mut impl AnalyzedSink) -> io::Result<()> {
    if record_fields > fields {
        return Err(invalid(format!("a section written under {record_fields} fields, for a schema of {fields}")));
    }
    let mut r = Reader(section);
    let present = r.varint()?;
    if present > record_fields as u64 {
        return Err(invalid(format!("{present} fields present in a record of {record_fields}")));
    }
    let (mut total, mut term_bytes, mut last_field) = (0u64, 0u64, None);
    let (mut term, mut positions): (Vec<u8>, Vec<u32>) = (Vec::new(), Vec::new());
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
            let suffix = r.take(len)?;
            if k > 0 && suffix <= &term[shared as usize..] {
                return Err(invalid(format!("field {f}: terms not ascending")));
            }
            term.truncate(shared as usize);
            term.extend_from_slice(suffix);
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
                let mut p = 0u64;
                for _ in 0..tf {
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
