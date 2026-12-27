//! Covered columns in a segment: each row's value in row order, and a summary per 64-row block.
//!
//! The one encoding so far (`PLAIN`) keeps each row's value in `Value`'s own byte encoding, found
//! through a u64 offset per row, and per block the count of NULL rows, flags, and the least and
//! greatest non-NULL value (of every element, for arrays) in Postgres's order. Piece 7 adds
//! encodings under new tags; the format carries the tag per section.

use std::borrow::Cow;
use std::io::{self, Write};

use crate::value::pg_cmp;
use crate::{invalid, Arr, ColumnKind, ColumnSpec, Decimal, Value};

mod build;
pub(crate) mod stream;

pub(crate) use build::ColumnBuild;

/// Summary flags.
pub(crate) const HAS_NAN: u8 = 1; // a float or numeric NaN among the values
pub(crate) const HAS_EMPTY: u8 = 2; // an empty array
pub(crate) const HAS_NULL_ELEMENT: u8 = 4; // a NULL element in an array

/// One covered column of a segment.
pub(crate) struct ColumnData {
    pub(crate) spec: ColumnSpec,
    pub(crate) impure: bool,
    tags: [u16; 4],     // each section's encoding: offsets, values, summary offsets, summaries
    offs: Arr<u64>,     // `PLAIN`: per row and one more, where each row's value starts in `vals`
    raw_offs: Arr<u8>,  // an encoded multi-valued column's row starts and NULL rows; else empty
    vals: Arr<u8>,      // `PLAIN`: each row's value, encoded; else the packed elements
    sum_offs: Arr<u64>, // per block and one more, into `sums`
    sums: Arr<u8>,      // per block: NULL rows (u8), flags (u8), least value, greatest value
    bounds: std::sync::OnceLock<Bounds<'static>>, // see `column_bounds`
    stride: usize, // every row's value this many bytes (a fixed-width kind, no NULL), else 0
    rows: usize,
    code: Option<Coded>, // the parsed layout of an encoded column
    expanded: std::sync::OnceLock<Option<Expanded>>, // a `DICT` column's entries, rebuilt once
    heads: [std::sync::OnceLock<Vec<Head>>; 2],       // an encoded column's block headers: elements, row starts
}

/// A block's header, read once: where its words start in the values section, its width, NULL
/// rows and least code (`width` 255: a corrupt block, every row NULL).
#[derive(Clone, Copy)]
struct Head {
    at: usize,
    min: u64,
    nulls: u64,
    width: u8,
}

/// Block `k`'s header in `b` (a corrupt one: every row NULL).
fn head_of(seq: &Seq, b: &[u8], k: usize) -> Head {
    match seq.block(b, k) {
        Some(blk) => Head { at: blk.words.as_ptr() as usize - b.as_ptr() as usize, min: blk.min, nulls: blk.nulls, width: blk.width as u8 },
        None => Head { at: 0, min: 0, nulls: !0, width: 255 },
    }
}

/// A dictionary's entries rebuilt back to back (`DICT` reads by code without walking its front
/// coding), kept only when they take at most `EXPAND_RATIO` times the values section.
struct Expanded {
    bytes: Vec<u8>,
    ends: Vec<usize>, // where each entry ends in `bytes`
}

const EXPAND_RATIO: usize = 8;
/// The most heap a column's read caches (expanded dictionary, block headers) may take each: past
/// it, reads walk the mapped bytes instead (no per-process cost proportional to a large column).
/// (Unit tests use a small cap, so they read both ways.)
const CACHE_CAP: usize = if cfg!(test) { 4 << 10 } else { 16 << 20 };

/// Where an encoded column's parts sit in its sections.
#[derive(Clone, Copy, Debug)]
struct Coded {
    scalar_packed: bool,  // a scalar column of numeric codes (no dictionary): `cmp_few` applies
    elems: Seq,           // in `vals`: one code per element (a row, for a scalar column)
    dict: Option<Dict>,   // in `vals`, before `elems`: a `DICT` column's dictionary
    starts: Option<Seq>,  // in `raw_offs`: a multi-valued column's element starts, rows + 1
    row_nulls: usize,     // in `raw_offs`: where its NULL-row bitmap starts
}

/// A comparison with every row's value in the same room (`ColumnData::ints`).
pub(crate) struct Ints<'a> {
    vals: &'a [u8], // a row's value: `tag`, then the integer
    tag: u8,
    from: i64, // TRUE for this integer and the `span` after it
    span: u64,
    not: bool, // ...or for all others
}

impl Ints<'_> {
    const ROOM: usize = 9;

    /// Block `b`'s rows among `rows` for which it is TRUE. None if one of them has no such value,
    /// as only a corrupt column's can.
    #[inline]
    pub(crate) fn passing(&self, b: u32, rows: u64) -> Option<u64> {
        let (mut t, mut m) = (0u64, rows);
        while m != 0 {
            let r = m.trailing_zeros();
            m &= m - 1;
            let at = (b as usize * 64 + r as usize) * Self::ROOM;
            let (tag, x) = self.vals.get(at..at + Self::ROOM)?.split_first()?;
            if *tag != self.tag {
                return None;
            }
            let x = i64::from_le_bytes(x.try_into().expect("8 bytes"));
            t |= (((x.wrapping_sub(self.from) as u64 <= self.span) != self.not) as u64) << r;
        }
        Some(t)
    }
}

/// A row's value as `ColumnData::number` reads it.
pub(crate) enum Number {
    Null,
    Int(i64), // int, date, timestamp
    Float(f64),
    Other,
}

/// A block's summary.
pub(crate) struct Summary<'a> {
    pub(crate) nulls: u8,
    pub(crate) flags: u8,
    pub(crate) min: Value<'a>, // Null if the block has no non-NULL value
    pub(crate) max: Value<'a>,
}

/// The most heap that `ColumnData::column_bounds_with` keeps for one column's two values.
const KEPT_BOUNDS: usize = 1024;

/// A whole column's summary, from its blocks' (`ColumnData::column_bounds`).
pub(crate) struct Bounds<'a> {
    /// The least and greatest non-NULL value (of every element, for arrays) in Postgres's order;
    /// None when no row holds one, for a range column (its summaries hold no order), and where
    /// the summaries don't bound the values.
    pub(crate) min_max: Option<(Value<'a>, Value<'a>)>,
    /// The rows that are NULL.
    pub(crate) nulls: usize,
    /// Every block's flags.
    pub(crate) flags: u8,
}

/// Whether `v` (not NULL) is a value of `kind`.
fn of_kind(kind: &ColumnKind, v: &Value) -> bool {
    match (kind, v) {
        (ColumnKind::Int, Value::Int(_)) | (ColumnKind::Float, Value::Float(_)) | (ColumnKind::Bool, Value::Bool(_)) | (ColumnKind::Uuid, Value::Uuid(_)) => true,
        (ColumnKind::Date, Value::Date(_)) | (ColumnKind::Timestamp | ColumnKind::TimestampTz, Value::Time(_)) | (ColumnKind::Keyword, Value::Keyword(_)) => true,
        (ColumnKind::Numeric { scale }, Value::Numeric(d)) => !matches!(d, Decimal::Finite { scale: s, .. } if s != scale),
        (ColumnKind::Numeric { scale }, Value::WideNumeric(b)) => crate::value::wide_fits(b, *scale),
        // unconstrained: each value at its own display scale, never negative (Postgres's)
        (ColumnKind::NumericAny, Value::Numeric(d)) => !matches!(d, Decimal::Finite { scale, .. } if !(0..=16_383).contains(scale)),
        (ColumnKind::NumericAny, Value::WideNumeric(b)) => crate::value::wide_parse(b).is_some() && i16::from_be_bytes([b[b.len() - 2], b[b.len() - 1]]) >= 0,
        (ColumnKind::Range(inner), Value::Range(r)) => {
            let bound = |v: &Value, inf: bool| (inf && *v == Value::Null) || (!inf && of_kind(inner, v)) || r.flags.empty;
            bound(&r.lower, r.flags.lower_inf) && bound(&r.upper, r.flags.upper_inf)
        }
        _ => false,
    }
}

/// Whether `v` may be stored in a column of `spec`: NULL, or a value of its kind (an array of
/// them, NULLs allowed, for a multi-valued column).
pub(crate) fn fits(spec: &ColumnSpec, v: &Value) -> bool {
    match (spec.multi, v) {
        (_, Value::Null) => true,
        (true, Value::Multi(els)) => els.iter().all(|e| *e == Value::Null || of_kind(&spec.kind, e)),
        (false, v) => of_kind(&spec.kind, v),
        (true, _) => false,
    }
}

/// Whether a filter's constant `v` suits a column of `spec`: NULL, a value of its kind, or for a
/// range column an element of the range's kind; for arrays, an array of them too.
pub(crate) fn constant_fits(spec: &ColumnSpec, v: &Value) -> bool {
    let one = |v: &Value| *v == Value::Null || of_kind(&spec.kind, v) || matches!(&spec.kind, ColumnKind::Range(inner) if of_kind(inner, v));
    match v {
        Value::Multi(els) => spec.multi && els.iter().all(one),
        v => one(v),
    }
}

/// The header's tag for a kind: the range of a kind is 16 + that kind's.
pub(crate) fn kind_tag(kind: &ColumnKind) -> u16 {
    match kind {
        ColumnKind::Int => 1,
        ColumnKind::Float => 2,
        ColumnKind::Numeric { .. } => 3,
        ColumnKind::Bool => 4,
        ColumnKind::Uuid => 5,
        ColumnKind::Date => 6,
        ColumnKind::Timestamp => 7,
        ColumnKind::TimestampTz => 8,
        ColumnKind::Keyword => 9,
        ColumnKind::NumericAny => 10,
        ColumnKind::Range(inner) => 16 + kind_tag(inner),
    }
}

pub(crate) fn kind_of(tag: u16, scale: i16) -> io::Result<ColumnKind> {
    Ok(match tag {
        1 => ColumnKind::Int,
        2 => ColumnKind::Float,
        3 => ColumnKind::Numeric { scale },
        4 => ColumnKind::Bool,
        5 => ColumnKind::Uuid,
        6 => ColumnKind::Date,
        7 => ColumnKind::Timestamp,
        8 => ColumnKind::TimestampTz,
        9 => ColumnKind::Keyword,
        10 => ColumnKind::NumericAny,
        t @ 17..=26 => ColumnKind::Range(Box::new(kind_of(t - 16, scale)?)),
        t => return Err(invalid(format!("column kind tag {t} is not one this build reads"))),
    })
}

pub(crate) fn scale_of(kind: &ColumnKind) -> i16 {
    match kind {
        ColumnKind::Numeric { scale } => *scale,
        ColumnKind::Range(inner) => scale_of(inner),
        _ => 0,
    }
}

// ---- Encodings (format 7 section tags).

/// Section encodings: `PLAIN` is 0a's; the others hold one code per element in packed blocks.
pub(crate) const PLAIN: u16 = 1;
pub(crate) const PACKED: u16 = 2;
pub(crate) const DICT: u16 = 3;
pub(crate) const FLOAT_PACKED: u16 = 4;
/// A dictionary entry longer than this is stored whole (no shared prefix), so reading any entry
/// borrows it or rebuilds at most this many bytes.
const BIG_ENTRY: usize = 64 << 10;
const SIGN: u64 = 1 << 63;

#[cfg(test)]
thread_local! {
    /// `ColumnData::value` calls on this thread (tests count what filters decode).
    pub(crate) static VALUE_READS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(any(test, feature = "oracle"))]
thread_local! {
    static FORCE_PLAIN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
thread_local! {
    /// How often this thread placed a filter's constants (`ColumnData::place`).
    static PLACED: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Builds on this thread write every column `PLAIN` while `on` (tests compare encodings).
#[cfg(any(test, feature = "oracle"))]
#[doc(hidden)]
pub fn force_plain_columns(on: bool) {
    FORCE_PLAIN.with(|f| f.set(on));
}

fn forced_plain() -> bool {
    #[cfg(any(test, feature = "oracle"))]
    return FORCE_PLAIN.with(|f| f.get());
    #[cfg(not(any(test, feature = "oracle")))]
    false
}

fn word(b: &[u8], at: usize) -> Option<u64> {
    b.get(at..at.checked_add(8)?).map(|x| u64::from_le_bytes(x.try_into().expect("8 bytes")))
}

fn half(b: &[u8], at: usize) -> Option<usize> {
    b.get(at..at.checked_add(4)?).map(|x| u32::from_le_bytes(x.try_into().expect("4 bytes")) as usize)
}

/// The tag a column's elements take when encoded.
fn coded_tag(kind: &ColumnKind) -> Option<u16> {
    match kind {
        ColumnKind::Int | ColumnKind::Date | ColumnKind::Timestamp | ColumnKind::TimestampTz | ColumnKind::Numeric { .. } => Some(PACKED),
        ColumnKind::Float => Some(FLOAT_PACKED),
        ColumnKind::Keyword => Some(DICT),
        _ => None,
    }
}

/// A float's order-preserving code: NaN greatest, `-0.0` just below `0.0`.
fn float_key(x: f64) -> u64 {
    let b = x.to_bits();
    if b & SIGN != 0 { !b } else { b | SIGN }
}

fn float_of(k: u64) -> f64 {
    f64::from_bits(if k & SIGN != 0 { k & !SIGN } else { !k })
}

/// `v`'s code in its kind's order-preserving code space; None if it has none (a numeric special
/// or one past i64, a NaN of other bits than `f64::NAN`, a keyword: those are dictionary codes).
#[inline]
fn code_of(v: &Value) -> Option<u64> {
    match *v {
        Value::Int(i) | Value::Time(i) => Some(i as u64 ^ SIGN),
        Value::Date(d) => Some(d as i64 as u64 ^ SIGN),
        Value::Numeric(Decimal::Finite { digits, .. }) => i64::try_from(digits).ok().map(|d| d as u64 ^ SIGN),
        Value::Float(x) if !x.is_nan() || x.to_bits() == f64::NAN.to_bits() => Some(float_key(x)),
        _ => None,
    }
}

/// The value of code `c` in a column of `kind` (not a keyword).
fn value_of(kind: &ColumnKind, c: u64) -> Value<'static> {
    let i = (c ^ SIGN) as i64;
    match kind {
        ColumnKind::Int => Value::Int(i),
        ColumnKind::Timestamp | ColumnKind::TimestampTz => Value::Time(i),
        ColumnKind::Date => i32::try_from(i).map_or(Value::Null, Value::Date),
        ColumnKind::Numeric { scale } => Value::Numeric(Decimal::Finite { digits: i as i128, scale: *scale }),
        ColumnKind::Float => Value::Float(float_of(c)),
        _ => Value::Null,
    }
}

/// A packed sequence inside a section: `n` entries, each a code or NULL, in blocks of 64. Bytes:
/// `n` u64, `gcd` u64, a table of (blocks + 1) u64 offsets into the data, then per block `width`
/// u8, `has_nulls` u8, 6 zero bytes, `min` u64, the NULL mask u64 if `has_nulls`, and each
/// non-NULL entry's `(code − min) / gcd` in `width` bits, little-endian in u64 words.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Seq {
    n: usize,
    gcd: u64,
    table: usize,
    data: usize,
    end: usize, // one past its last byte
}

/// One block of a `Seq`.
pub(crate) struct Blk<'b> {
    width: u32,
    min: u64,
    gcd: u64,
    nulls: u64,
    words: &'b [u8],
    len: usize,
}

impl Seq {
    /// The sequence at `at` in `b`, its header and table in bounds; None if they aren't.
    fn parse(b: &[u8], at: usize) -> Option<Seq> {
        let (n, gcd) = (usize::try_from(word(b, at)?).ok()?, word(b, at + 8)?);
        let table = at.checked_add(16)?;
        let data = table.checked_add(n.div_ceil(64).checked_add(1)?.checked_mul(8)?)?;
        let end = data.checked_add(usize::try_from(word(b, data.checked_sub(8)?)?).ok()?)?;
        (end <= b.len() && word(b, table)? == 0 && gcd != 0).then_some(Seq { n, gcd, table, data, end })
    }

    fn blocks(&self) -> usize {
        self.n.div_ceil(64)
    }

    /// Block `k`, its parts in bounds; None if they aren't.
    fn block<'b>(&self, b: &'b [u8], k: usize) -> Option<Blk<'b>> {
        let (lo, hi) = (word(b, self.table + 8 * k)? as usize, word(b, self.table + 8 * k + 8)? as usize);
        let s = b.get(self.data.checked_add(lo)?..self.data.checked_add(hi)?.min(self.end))?;
        let (width, has) = (*s.first()? as u32, *s.get(1)? != 0);
        let (min, (nulls, at)) = (word(s, 8)?, if has { (word(s, 16)?, 24) } else { (0, 16) });
        let len = self.n.checked_sub(64 * k)?.min(64);
        (width <= 64).then_some(Blk { width, min, gcd: self.gcd, nulls, words: s.get(at..)?, len })
    }

    /// Entry `i`'s code; None if it is NULL (or its bytes are corrupt).
    fn get(&self, b: &[u8], i: usize) -> Option<u64> {
        self.block(b, i / 64)?.get(i % 64)
    }

}

impl Blk<'_> {
    fn bits(&self, k: usize) -> Option<u64> {
        if self.width == 0 {
            return Some(0);
        }
        let (p, w) = (k * self.width as usize, self.width as usize);
        let (at, sh) = (p / 64 * 8, p % 64);
        let mut v = word(self.words, at)? >> sh;
        if sh + w > 64 {
            v |= word(self.words, at + 8)? << (64 - sh);
        }
        Some(if w == 64 { v } else { v & ((1 << w) - 1) })
    }

    /// Entry `r`'s code; None if NULL.
    fn get(&self, r: usize) -> Option<u64> {
        if r >= self.len || self.nulls >> r & 1 == 1 {
            return None;
        }
        let k = r - (self.nulls & ((1u64 << r) - 1)).count_ones() as usize;
        Some(self.min.wrapping_add(self.gcd.wrapping_mul(self.bits(k)?)))
    }

    /// Every entry's code into `out`; returns the mask of entries that are not NULL.
    /// Always inlined, as it was while filters alone called it: with `stream::merge` a second caller,
    /// the compiler left it, and the others marked so here, out of its first one's loop.
    #[inline(always)]
    pub(crate) fn codes(&self, out: &mut [u64; 64]) -> u64 {
        let all = if self.len == 64 { !0u64 } else { (1u64 << self.len) - 1 };
        let present = all & !self.nulls;
        let nn = present.count_ones() as usize;
        let w = self.width as usize;
        // the block's words, read once (a short or corrupt block reads as many as it holds)
        let mut words = [0u64; 65];
        let need = (nn * w).div_ceil(64);
        for (i, x) in words.iter_mut().enumerate().take(need) {
            match word(self.words, i * 8) {
                Some(v) => *x = v,
                None => return 0, // corrupt: every row reads NULL
            }
        }
        let mask = if w == 64 { !0 } else { (1u64 << w) - 1 };
        let (mut m, mut p) = (present, 0usize);
        while m != 0 {
            let r = m.trailing_zeros() as usize;
            m &= m - 1;
            let x = if w == 0 {
                0
            } else {
                let (i, sh) = (p / 64, p % 64);
                let mut v = words[i] >> sh;
                if sh + w > 64 {
                    v |= words[i + 1] << (64 - sh);
                }
                v & mask
            };
            out[r] = self.min.wrapping_add(self.gcd.wrapping_mul(x));
            p += w;
        }
        present
    }
}

/// A block's statistics while a sequence is planned: all an encoder keeps per 64 entries.
#[derive(Clone, Copy, Debug, Default)]
struct Stat {
    min: u64,
    max: u64,
    gcd: u64, // of each code's distance from the block's first
    first: u64,
    nulls: u64,
    len: u8,
    nn: u8,
}

fn gcd(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a
}

/// A sequence's plan: its blocks' statistics, from one pass over its entries.
#[derive(Debug, Default)]
pub(crate) struct SeqPlan {
    blocks: Vec<Stat>,
    cur: Stat,
    n: usize,
}

impl SeqPlan {
    fn push(&mut self, c: Option<u64>) {
        let s = &mut self.cur;
        match c {
            None => s.nulls |= 1 << s.len,
            Some(c) => {
                if s.nn == 0 {
                    (s.min, s.max, s.first) = (c, c, c);
                } else {
                    (s.min, s.max, s.gcd) = (s.min.min(c), s.max.max(c), gcd(s.gcd, c.abs_diff(s.first)));
                }
                s.nn += 1;
            }
        }
        s.len += 1;
        self.n += 1;
        if s.len == 64 {
            self.blocks.push(std::mem::take(&mut self.cur));
        }
    }

    fn finish(&mut self) {
        if self.cur.len > 0 {
            self.blocks.push(std::mem::take(&mut self.cur));
        }
    }

    /// The column's gcd: of every block's (1 when every block holds one value at most).
    fn gcd(&self) -> u64 {
        match self.blocks.iter().fold(0, |g, s| gcd(g, s.gcd)) {
            0 => 1,
            g => g,
        }
    }

    fn width(s: &Stat, g: u64) -> u32 {
        if s.nn == 0 { 0 } else { 64 - ((s.max - s.min) / g).leading_zeros() }
    }

    fn block_bytes(s: &Stat, g: u64) -> usize {
        16 + 8 * (s.nulls != 0) as usize + (s.nn as usize * SeqPlan::width(s, g) as usize).div_ceil(64) * 8
    }

    fn size(&self) -> usize {
        let g = self.gcd();
        16 + 8 * (self.blocks.len() + 1) + self.blocks.iter().map(|s| SeqPlan::block_bytes(s, g)).sum::<usize>()
    }
}

/// Writes a planned sequence: the header and table at once, then each block as its entries come.
struct SeqWriter<'p> {
    plan: &'p SeqPlan,
    g: u64,
    k: usize,
    buf: Vec<Option<u64>>,
}

impl<'p> SeqWriter<'p> {
    fn new(plan: &'p SeqPlan, w: &mut dyn Write) -> io::Result<SeqWriter<'p>> {
        let g = plan.gcd();
        w.write_all(&(plan.n as u64).to_le_bytes())?;
        w.write_all(&g.to_le_bytes())?;
        let mut off = 0u64;
        w.write_all(&off.to_le_bytes())?;
        for s in &plan.blocks {
            off += SeqPlan::block_bytes(s, g) as u64;
            w.write_all(&off.to_le_bytes())?;
        }
        Ok(SeqWriter { plan, g, k: 0, buf: Vec::with_capacity(64) })
    }

    fn push(&mut self, c: Option<u64>, w: &mut dyn Write) -> io::Result<()> {
        self.buf.push(c);
        let s = self.plan.blocks.get(self.k).ok_or_else(|| invalid("a sequence got more entries than it was planned with"))?;
        if self.buf.len() < s.len as usize {
            return Ok(());
        }
        let width = SeqPlan::width(s, self.g);
        w.write_all(&[width as u8, (s.nulls != 0) as u8, 0, 0, 0, 0, 0, 0])?;
        w.write_all(&s.min.to_le_bytes())?;
        if s.nulls != 0 {
            w.write_all(&s.nulls.to_le_bytes())?;
        }
        let (mut acc, mut used) = (0u64, 0u32);
        for c in self.buf.drain(..).flatten() {
            if width == 0 {
                continue;
            }
            let x = (c - s.min) / self.g;
            acc |= x << used;
            let room = 64 - used;
            if width >= room {
                w.write_all(&acc.to_le_bytes())?;
                acc = if room == 64 { 0 } else { x >> room };
                used = width - room;
            } else {
                used += width;
            }
        }
        if used > 0 {
            w.write_all(&acc.to_le_bytes())?;
        }
        self.k += 1;
        Ok(())
    }
}

/// A `DICT` dictionary inside a section: `n` u64, the entries' byte length u64, a u64 offset per 16
/// entries into them, then the entries, strictly ascending: the first of each 16 as a u32 length
/// and its bytes, every other one as the u32 length it shares with the one before, a u32 suffix
/// length and the suffix (sharing nothing when either is over `BIG_ENTRY`).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Dict {
    n: usize,
    index: usize,
    entries: usize,
    end: usize,
}

impl Dict {
    fn parse(b: &[u8], at: usize) -> Option<Dict> {
        let (n, len) = (usize::try_from(word(b, at)?).ok()?, usize::try_from(word(b, at + 8)?).ok()?);
        let index = at.checked_add(16)?;
        let entries = index.checked_add(n.div_ceil(16).checked_mul(8)?)?;
        let end = entries.checked_add(len)?;
        (end <= b.len()).then_some(Dict { n, index, entries, end })
    }

    pub(crate) fn len(&self) -> usize {
        self.n
    }

    /// Entry `i`: borrowed, or rebuilt (at most `BIG_ENTRY` bytes); None if its bytes are corrupt.
    pub(crate) fn entry<'b>(&self, b: &'b [u8], i: usize) -> Option<Cow<'b, [u8]>> {
        if i >= self.n {
            return None;
        }
        let blk = i / 16;
        let lo = self.entries.checked_add(word(b, self.index + 8 * blk)? as usize)?;
        let hi = if blk + 1 < self.n.div_ceil(16) { self.entries.checked_add(word(b, self.index + 8 * blk + 8)? as usize)? } else { self.end };
        let s = b.get(lo..hi.min(self.end))?;
        let n0 = half(s, 0)?;
        // what each entry up to `i` shares with the one before, and the rest of it
        let mut steps: [(usize, &[u8]); 16] = [(0, s.get(4..4usize.checked_add(n0)?)?); 16];
        let (mut at, mut full, last) = (4 + n0, n0, i % 16);
        for step in &mut steps[1..=last] {
            let (shared, len) = (half(s, at)?, half(s, at + 4)?);
            let suffix = s.get(at + 8..(at + 8).checked_add(len)?)?;
            if shared > 0 && (shared > full || shared + len > BIG_ENTRY) {
                return None;
            }
            (at, full, *step) = (at + 8 + len, shared + len, (shared, suffix));
        }
        let (shared, suffix) = steps[last];
        if shared == 0 {
            return Some(Cow::Borrowed(suffix));
        }
        let mut v = vec![0; full];
        v[shared..].copy_from_slice(suffix);
        // the bytes before, from the end: an entry has those past what it shares itself
        let mut left = shared;
        for (shared, suffix) in steps[..last].iter().rev() {
            if *shared < left {
                v[*shared..left].copy_from_slice(&suffix[..left - shared]);
                left = *shared;
            }
        }
        Some(Cow::Owned(v))
    }

    /// Every entry rebuilt back to back, block by block (one buffer, no walk per entry); None if
    /// they would pass `cap` bytes or their bytes are corrupt.
    fn expand(&self, b: &[u8], cap: usize) -> Option<Expanded> {
        let mut out = Expanded { bytes: Vec::new(), ends: Vec::with_capacity(self.n) };
        let mut cur: Vec<u8> = Vec::new();
        for blk in 0..self.n.div_ceil(16) {
            let lo = self.entries.checked_add(word(b, self.index + 8 * blk)? as usize)?;
            let hi = if blk + 1 < self.n.div_ceil(16) { self.entries.checked_add(word(b, self.index + 8 * blk + 8)? as usize)? } else { self.end };
            let s = b.get(lo..hi.min(self.end))?;
            let n0 = half(s, 0)?;
            cur.clear();
            cur.extend_from_slice(s.get(4..4usize.checked_add(n0)?)?);
            let mut at = 4 + n0;
            for i in 0..(self.n - 16 * blk).min(16) {
                if i > 0 {
                    let (shared, len) = (half(s, at)?, half(s, at + 4)?);
                    let suffix = s.get(at + 8..(at + 8).checked_add(len)?)?;
                    at += 8 + len;
                    if shared > cur.len() || (shared > 0 && shared + len > BIG_ENTRY) {
                        return None;
                    }
                    cur.truncate(shared);
                    cur.extend_from_slice(suffix);
                }
                if out.bytes.len() + cur.len() > cap {
                    return None;
                }
                out.bytes.extend_from_slice(&cur);
                out.ends.push(out.bytes.len());
            }
        }
        Some(out)
    }

    /// Where `key` is: its code if present (`Ok`), else the code it would take (`Err`).
    pub(crate) fn find(&self, b: &[u8], key: &[u8]) -> Result<usize, usize> {
        // the last block whose first entry is at most `key`, then a walk through it
        let (mut lo, mut hi) = (0, self.n.div_ceil(16));
        while lo < hi {
            let mid = (lo + hi) / 2;
            match self.entry(b, mid * 16).map(|e| e.as_ref() <= key) {
                Some(true) => lo = mid + 1,
                _ => hi = mid,
            }
        }
        let start = lo.saturating_sub(1) * 16;
        for i in start..(start + 16).min(self.n) {
            match self.entry(b, i).as_deref().map(|e| e.cmp(key)) {
                Some(std::cmp::Ordering::Equal) => return Ok(i),
                Some(std::cmp::Ordering::Greater) | None => return Err(i),
                Some(std::cmp::Ordering::Less) => {}
            }
        }
        Err((start + 16).min(self.n))
    }
}

/// The entries of a dictionary of `n` entries (strictly ascending), `entry(i)` giving each:
/// with `w`, written; without, their length and the index of every 16th computed. Front coding
/// shares a prefix with the entry before only when both are at most `BIG_ENTRY` bytes. Only the
/// entry before is held.
pub(crate) fn write_dict<'e>(n: usize, entry: &dyn Fn(usize) -> io::Result<Cow<'e, [u8]>>, mut w: Option<&mut dyn Write>) -> io::Result<(usize, Vec<u64>)> {
    let (mut body, mut idx) = (0usize, Vec::with_capacity(if w.is_none() { n.div_ceil(16) } else { 0 }));
    let mut prev: Option<Cow<[u8]>> = None;
    let body_bytes = |w: &mut Option<&mut dyn Write>, b: &[u8], body: &mut usize| -> io::Result<()> {
        if let Some(w) = w.as_deref_mut() {
            w.write_all(b)?;
        }
        *body += b.len();
        Ok(())
    };
    for i in 0..n {
        let e = entry(i)?;
        if i % 16 == 0 {
            // the index is computed in the sizing pass only: the write pass (`w`) has it (F8)
            if w.is_none() {
                idx.push(body as u64);
            }
            body_bytes(&mut w, &(e.len() as u32).to_le_bytes(), &mut body)?;
            body_bytes(&mut w, &e, &mut body)?;
        } else {
            let p = prev.as_deref().unwrap_or(&[]);
            let shared = if e.len() > BIG_ENTRY || p.len() > BIG_ENTRY { 0 } else { e.iter().zip(p).take_while(|(a, b)| a == b).count() };
            body_bytes(&mut w, &(shared as u32).to_le_bytes(), &mut body)?;
            body_bytes(&mut w, &((e.len() - shared) as u32).to_le_bytes(), &mut body)?;
            body_bytes(&mut w, &e[shared..], &mut body)?;
        }
        prev = Some(e);
    }
    Ok((body, idx))
}

/// A dictionary's whole bytes, header included, for `n` entries.
pub(crate) fn dict_len(n: usize, body: usize) -> usize {
    16 + n.div_ceil(16) * 8 + body
}

/// Writes a planned dictionary: header, index, then the entries.
pub(crate) fn write_planned_dict<'e>(n: usize, body: usize, index: &[u64], entry: &dyn Fn(usize) -> io::Result<Cow<'e, [u8]>>, w: &mut dyn Write) -> io::Result<()> {
    w.write_all(&(n as u64).to_le_bytes())?;
    w.write_all(&(body as u64).to_le_bytes())?;
    index.iter().try_for_each(|x| w.write_all(&x.to_le_bytes()))?;
    write_dict(n, entry, Some(w)).map(drop)
}

/// What an encoder reads: values by position, borrowed where they can be.
pub(crate) trait Source {
    fn len(&self) -> usize;
    fn get(&self, i: usize) -> Value<'_>;
}

/// How a column is encoded: by the smallest size, or as a given values tag.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Pick {
    Smallest,
    Tag(u16),
}

/// A keyword column's dictionary as an encoder takes it: its length in bytes, how to write it,
/// and the code of element `j` (0 for a scalar) of row `i`, whose bytes are given.
pub(crate) struct DictPlan<'d> {
    pub(crate) len: usize,
    pub(crate) write: &'d dyn Fn(&mut dyn Write) -> io::Result<()>,
    pub(crate) code: &'d dyn Fn(usize, usize, &[u8]) -> Option<u64>,
}

/// Writes column `spec` of `src`'s values into its four sections (offsets, values, summary
/// offsets, summaries) under the encoding `pick` gives, and says the sections' tags. Two passes
/// over `src`: block statistics, then the bytes; nothing is held whole but a keyword dictionary.
pub(crate) fn encode(spec: &ColumnSpec, src: &dyn Source, dict: Option<&DictPlan>, pick: Pick, out: [&mut dyn Write; 4]) -> io::Result<[u16; 4]> {
    encode_with(spec, src, dict, pick, out, None, &mut |_| false)
}

/// `encode` for a prepared merge: its plans' block statistics reserved for `hint`'s elements
/// and row starts (R14 E7: no growth), and `tick` told of every `COLUMN_TICK` rows of each pass
/// first (R7); true from it stops the encoding with `Interrupted`.
pub(crate) fn encode_with(spec: &ColumnSpec, src: &dyn Source, dict: Option<&DictPlan>, pick: Pick, out: [&mut dyn Write; 4], hint: Option<(usize, usize)>, tick: &mut dyn FnMut(usize) -> bool) -> io::Result<[u16; 4]> {
    let [w_offs, w_vals, w_soffs, w_sums] = out;
    let rows = src.len();
    // by speed as well as size: a scalar int, date, timestamp or numeric column stays PLAIN by
    // choice (its fixed-stride reads beat a packed one's per row in sorts and aggregates by about
    // 3%); arrays, floats and keywords encode when smaller (no read they serve is slower)
    let slower = !spec.multi && coded_tag(&spec.kind) == Some(PACKED);
    let tag = coded_tag(&spec.kind).filter(|_| (!forced_plain() && !slower) || pick != Pick::Smallest);
    // element `j` of row `i`'s code: a dictionary's, or its kind's; a keyword the dictionary
    // lacks is corrupt input (a merge's), never coded as another
    let missing = std::cell::Cell::new(false);
    let code = |i: usize, j: usize, v: &Value| -> Option<u64> {
        match (v, dict) {
            (Value::Keyword(k), Some(d)) => {
                let c = (d.code)(i, j, k);
                missing.set(missing.get() || c.is_none());
                c
            }
            (Value::Keyword(_), None) => None,
            (v, _) => code_of(v),
        }
    };
    // pass 1: PLAIN's size and the sequences' plans
    let (mut plain, mut codable) = (8 * (rows + 1), tag.is_some() && pick != Pick::Tag(PLAIN));
    let (mut elems, mut starts) = (SeqPlan::default(), SeqPlan::default());
    if let Some((e, st)) = hint {
        elems.blocks.reserve_exact(e.div_ceil(64));
        starts.blocks.reserve_exact(st.div_ceil(64));
    }
    let (mut total, mut widest) = (0u64, 0usize); // elements so far; a row's most keyword bytes
    for i in 0..rows {
        if i % COLUMN_TICK == 0 && tick(COLUMN_TICK.min(rows - i)) {
            return Err(crate::interrupted());
        }
        let v = src.get(i);
        plain += v.encoded_len();
        if let Value::Multi(els) = &v {
            widest = widest.max(els.iter().map(|e| if let Value::Keyword(k) = e { k.len() } else { 0 }).sum());
        }
        if !codable {
            continue;
        }
        match (&v, spec.multi) {
            (Value::Multi(els), true) => {
                starts.push(Some(total));
                for (j, e) in els.iter().enumerate() {
                    let c = if *e == Value::Null { None } else { code(i, j, e) };
                    codable &= c.is_some() || *e == Value::Null;
                    elems.push(c);
                }
                total += els.len() as u64;
            }
            (Value::Null, true) => starts.push(Some(total)),
            (Value::Null, false) => elems.push(None),
            (v, _) => {
                let c = code(i, 0, v);
                codable &= c.is_some();
                elems.push(c);
            }
        }
    }
    if missing.get() {
        return Err(invalid("a keyword its column's dictionary lacks"));
    }
    if codable {
        if spec.multi {
            starts.push(Some(total));
        }
        elems.finish();
        starts.finish();
    }
    let values_tag = match (pick, tag) {
        (Pick::Tag(t), _) => t,
        (_, Some(t)) if codable => {
            let dict_size = dict.map_or(0, |d| 8 + d.len);
            let coded = elems.size() + dict_size + if spec.multi { starts.size() + rows.div_ceil(64) * 8 } else { 0 };
            // a reader decodes no row into more keyword bytes than the values section holds
            // (`ColumnData::value`), so a dictionary row past that stays PLAIN
            if coded < plain && widest <= elems.size() + dict_size { t } else { PLAIN }
        }
        _ => PLAIN,
    };
    if values_tag != PLAIN && (Some(values_tag) != tag || !codable) {
        return Err(invalid(format!("column of {:?} can't take encoding {values_tag}", spec.kind)));
    }
    // pass 2: the bytes
    let mut sum_off = 0u64;
    let mut nulls = vec![0u64; if spec.multi && values_tag != PLAIN { rows.div_ceil(64) } else { 0 }];
    let mut writers = if values_tag != PLAIN {
        if let (DICT, Some(d)) = (values_tag, dict) {
            w_vals.write_all(&(d.len as u64).to_le_bytes())?;
            (d.write)(w_vals)?;
        }
        let e = SeqWriter::new(&elems, w_vals)?;
        let s = if spec.multi { Some(SeqWriter::new(&starts, w_offs)?) } else { None };
        Some((e, s))
    } else {
        None
    };
    let (mut off, mut total) = (0u64, 0u64);
    let mut sum = Summ::new(matches!(spec.kind, ColumnKind::Range(_)));
    for i in 0..rows {
        if i % COLUMN_TICK == 0 && tick(COLUMN_TICK.min(rows - i)) {
            return Err(crate::interrupted());
        }
        let v = src.get(i);
        match &mut writers {
            None => {
                w_offs.write_all(&off.to_le_bytes())?;
                off += v.write_to(w_vals)? as u64;
            }
            Some((e, s)) => match (&v, s) {
                (Value::Multi(els), Some(s)) => {
                    s.push(Some(total), w_offs)?;
                    for (j, x) in els.iter().enumerate() {
                        e.push(if *x == Value::Null { None } else { code(i, j, x) }, w_vals)?;
                    }
                    total += els.len() as u64;
                }
                (_, Some(s)) => {
                    s.push(Some(total), w_offs)?;
                    nulls[i / 64] |= 1 << (i % 64);
                }
                (Value::Null, None) => e.push(None, w_vals)?,
                (v, None) => e.push(code(i, 0, v), w_vals)?,
            },
        }
        sum.add(v);
        if i % 64 == 63 || i + 1 == rows {
            w_soffs.write_all(&sum_off.to_le_bytes())?;
            sum_off += sum.write(w_sums)? as u64;
        }
    }
    w_soffs.write_all(&sum_off.to_le_bytes())?;
    match &mut writers {
        None => w_offs.write_all(&off.to_le_bytes())?,
        Some((_, Some(s))) => {
            s.push(Some(total), w_offs)?;
            nulls.iter().try_for_each(|w| w_offs.write_all(&w.to_le_bytes()))?;
        }
        Some(_) => {}
    }
    let offs_tag = if spec.multi && values_tag != PLAIN { PACKED } else { PLAIN };
    Ok([offs_tag, values_tag, PLAIN, PLAIN])
}

/// A block's summary as its rows come: NULL rows, flags, the least and greatest non-NULL value
/// (elements of arrays apart; none for ranges, whose filters go row by row). Only those two values
/// are held, as they were read.
struct Summ<'a> {
    nulls: u8,
    flags: u8,
    min: Option<Value<'a>>,
    max: Option<Value<'a>>,
    ranges: bool,
}

impl<'a> Summ<'a> {
    fn new(ranges: bool) -> Summ<'a> {
        Summ { nulls: 0, flags: 0, min: None, max: None, ranges }
    }

    fn one(&mut self, v: Value<'a>) {
        if matches!(v, Value::Float(f) if f.is_nan()) || v == Value::Numeric(Decimal::NaN) {
            self.flags |= HAS_NAN;
        }
        if self.ranges {
            return;
        }
        // the first of equal values, in row order
        if self.max.as_ref().is_none_or(|m| pg_cmp(&v, m) == Some(std::cmp::Ordering::Greater)) {
            self.max = Some(v.clone());
        }
        if self.min.as_ref().is_none_or(|m| pg_cmp(&v, m) == Some(std::cmp::Ordering::Less)) {
            self.min = Some(v);
        }
    }

    fn add(&mut self, v: Value<'a>) {
        match v {
            Value::Null => self.nulls += 1,
            Value::Multi(els) => {
                if els.is_empty() {
                    self.flags |= HAS_EMPTY;
                }
                for e in els.into_owned() {
                    match e {
                        Value::Null => self.flags |= HAS_NULL_ELEMENT,
                        e => self.one(e),
                    }
                }
            }
            v => self.one(v),
        }
    }

    /// Writes the block's summary and starts the next; returns its length.
    fn write(&mut self, w: &mut dyn Write) -> io::Result<usize> {
        w.write_all(&[self.nulls, self.flags])?;
        let n = 2 + self.min.take().unwrap_or(Value::Null).write_to(w)? + self.max.take().unwrap_or(Value::Null).write_to(w)?;
        (self.nulls, self.flags) = (0, 0);
        Ok(n)
    }
}

/// A writer that checks the bytes written equal `want`, as `check_deep` compares a column
/// encoded again with its sections, block by block.
struct Same<'a> {
    want: &'a [u8],
    at: usize,
    ok: bool,
}

impl Write for Same<'_> {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        self.ok &= self.want.get(self.at..self.at + b.len()) == Some(b);
        self.at += b.len();
        Ok(b.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The keywords among these values, sorted, each once.
pub(crate) fn dict_of<'v>(values: impl Iterator<Item = &'v Value<'static>>) -> Vec<&'v [u8]> {
    let mut set = std::collections::BTreeSet::new();
    for v in values {
        match v {
            Value::Keyword(k) => drop(set.insert(k.as_ref())),
            Value::Multi(els) => els.iter().for_each(|e| if let Value::Keyword(k) = e { set.insert(k.as_ref()); }),
            _ => {}
        }
    }
    set.into_iter().collect()
}

impl ColumnData {
    /// A column of `values`, one per row in row order (each one `fits` checked), in its smallest
    /// encoding.
    pub(crate) fn build(spec: ColumnSpec, impure: bool, values: &[Value<'static>]) -> ColumnData {
        let mut b = ColumnBuild::of(spec, values);
        b.impure = impure;
        b.finish(None)
    }

    /// A column from its sections in memory.
    pub(crate) fn from_sections(spec: ColumnSpec, impure: bool, tags: [u16; 4], secs: [Vec<u8>; 4], rows: usize) -> io::Result<ColumnData> {
        let [offs, vals, sum_offs, sums] = secs;
        let words = |b: &[u8]| -> Arr<u64> { b.chunks(8).map(|c| u64::from_le_bytes(c.try_into().unwrap_or([0; 8]))).collect::<Vec<u64>>().into() };
        let plain_offs = if tags[0] == PLAIN && !offs.is_empty() { words(&offs) } else { Vec::new().into() };
        let raw = if tags[0] == PLAIN { Vec::new() } else { offs };
        ColumnData::open(spec, impure, tags, plain_offs, raw.into(), vals.into(), words(&sum_offs), sums.into(), rows)
    }

    /// A column from its sections, checked to fit `rows`: `offs` mapped as words when its tag is
    /// `PLAIN`, `raw_offs` as bytes otherwise.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn open(spec: ColumnSpec, impure: bool, tags: [u16; 4], offs: Arr<u64>, raw_offs: Arr<u8>, vals: Arr<u8>, sum_offs: Arr<u64>, sums: Arr<u8>, rows: usize) -> io::Result<ColumnData> {
        // O(1), as opening a segment is; `check` reads every byte. Bytes never checked read as
        // NULLs or empty summaries, never a panic.
        let ok = |o: &Arr<u64>, n: usize, len: usize| o.len() == n + 1 && o[0] == 0 && o[n] as usize == len;
        if !ok(&sum_offs, rows.div_ceil(64), sums.len()) || tags[2] != PLAIN || tags[3] != PLAIN {
            return Err(invalid("a column's summary sections don't fit its rows"));
        }
        let code = match tags {
            [PLAIN, PLAIN, ..] => {
                if !ok(&offs, rows, vals.len()) {
                    return Err(invalid("a column's sections don't fit its rows"));
                }
                None
            }
            [o, t, ..] if Some(t) == coded_tag(&spec.kind) && o == if spec.multi { PACKED } else { PLAIN } && (spec.multi || raw_offs.is_empty()) => {
                let bad = || invalid("an encoded column's sections are corrupt");
                let (dict, at) = if t == DICT {
                    let len = usize::try_from(word(&vals, 0).ok_or_else(bad)?).map_err(|_| bad())?;
                    (Some(Dict::parse(&vals, 8).filter(|d| d.end == 8 + len).ok_or_else(bad)?), len.checked_add(8).ok_or_else(bad)?)
                } else {
                    (None, 0)
                };
                let elems = Seq::parse(&vals, at).filter(|s| s.end == vals.len()).ok_or_else(bad)?;
                let (starts, row_nulls) = if spec.multi {
                    let s = Seq::parse(&raw_offs, 0).filter(|s| s.n == rows + 1).ok_or_else(bad)?;
                    if raw_offs.len() != s.end + rows.div_ceil(64) * 8 || s.get(&raw_offs, rows) != Some(elems.n as u64) {
                        return Err(bad());
                    }
                    (Some(s), s.end)
                } else {
                    if elems.n != rows {
                        return Err(bad());
                    }
                    (None, 0)
                };
                Some(Coded { scalar_packed: !spec.multi && dict.is_none(), elems, dict, starts, row_nulls })
            }
            [o, t, ..] if [o, t].iter().all(|t| (PLAIN..=FLOAT_PACKED).contains(t)) => return Err(invalid(format!("a column of {:?} with encodings {o} and {t}", spec.kind))),
            [o, t, ..] => return Err(crate::incompatible("column encoding", if (PLAIN..=FLOAT_PACKED).contains(&o) { t } else { o } as u32, PLAIN as u32..=FLOAT_PACKED as u32)),
        };
        // a value of these kinds is its tag and a fixed-width number, or a 1-byte NULL: if the
        // values take `width` bytes a row, none is NULL
        let width = match (&spec.kind, spec.multi, &code) {
            (ColumnKind::Int | ColumnKind::Float | ColumnKind::Timestamp | ColumnKind::TimestampTz, false, None) => 9,
            (ColumnKind::Date, false, None) => 5,
            _ => 0,
        };
        let stride = if width != 0 && vals.len() == rows * width { width } else { 0 };
        Ok(ColumnData { spec, impure, tags, offs, raw_offs, vals, sum_offs, sums, bounds: Default::default(), stride, rows, code, expanded: Default::default(), heads: Default::default() })
    }

    /// The bytes of item `i` (a row's value, a block's summary); empty if the offsets are corrupt.
    fn slice<'s>(data: &'s [u8], offs: &[u64], i: usize) -> &'s [u8] {
        offs.get(i..i + 2).and_then(|o| data.get(o[0] as usize..o[1] as usize)).unwrap_or(&[])
    }

    /// The whole column's `Bounds`, from its block summaries on first use (nothing is read at
    /// open), then kept.
    pub(crate) fn column_bounds(&self) -> &Bounds<'static> {
        self.bounds.get_or_init(|| self.bounds_polled(&|| false).expect("never stopped"))
    }

    /// `column_bounds` for a host's maintenance (I12), its values borrowed: computed with `stop` called
    /// every 4,096 block summaries (`Interrupted` as soon as it returns true), and kept once computed if
    /// their heap is within `KEPT_BOUNDS` and what is left of `keep`, which it is taken from. Others are
    /// read again at each call.
    pub(crate) fn column_bounds_with(&self, keep: &mut usize, stop: &dyn Fn() -> bool) -> io::Result<Bounds<'_>> {
        if let Some(b) = self.bounds.get() {
            let min_max = b.min_max.as_ref().map(|(lo, hi)| (lo.borrowed(), hi.borrowed()));
            return Ok(Bounds { min_max, nulls: b.nulls, flags: b.flags });
        }
        let b = self.bounds_in_place(stop)?;
        // (a value of another kind has none)
        let heap = |v: &Value| match v {
            Value::Keyword(v) | Value::WideNumeric(v) => crate::chunked::taken(v.len()),
            _ => 0,
        };
        let heap = b.min_max.as_ref().map_or(0, |(lo, hi)| heap(lo) + heap(hi));
        if heap <= KEPT_BOUNDS.min(*keep) {
            *keep -= heap;
            let min_max = b.min_max.clone().map(|(lo, hi)| (lo.into_owned(), hi.into_owned()));
            let _ = self.bounds.set(Bounds { min_max, nulls: b.nulls, flags: b.flags });
        }
        Ok(b)
    }

    fn bounds_polled(&self, stop: &dyn Fn() -> bool) -> io::Result<Bounds<'static>> {
        let b = self.bounds_in_place(stop)?;
        Ok(Bounds { min_max: b.min_max.map(|(lo, hi)| (lo.into_owned(), hi.into_owned())), nulls: b.nulls, flags: b.flags })
    }

    /// `column_bounds`, its values borrowed from the column's bytes and nothing kept: no
    /// allocation holds a value, however long.
    pub(crate) fn bounds_in_place(&self, stop: &dyn Fn() -> bool) -> io::Result<Bounds<'_>> {
        {
            let mut out = Bounds { min_max: None, nulls: 0, flags: 0 };
            // a range's summary holds no least or greatest value
            let mut ordered = !matches!(self.spec.kind, ColumnKind::Range(_));
            for b in 0..self.sum_offs.len().saturating_sub(1) {
                if b % 4096 == 0 && stop() {
                    return Err(crate::interrupted());
                }
                #[cfg(feature = "oracle")]
                crate::oracle::work(1);
                let s = self.summary_in_place(b as u32);
                out.nulls += s.nulls as usize;
                out.flags |= s.flags;
                if !ordered {
                    continue;
                }
                if s.min == Value::Null || s.max == Value::Null {
                    // a block with no non-NULL value (or element); a summary that says otherwise
                    // bounds nothing
                    let rows = self.rows.saturating_sub(b << crate::seg::SHIFT).min(1 << crate::seg::SHIFT);
                    if s.nulls as usize != rows && !(self.spec.multi && s.flags & (HAS_EMPTY | HAS_NULL_ELEMENT) != 0) {
                        (ordered, out.min_max) = (false, None);
                    }
                    continue;
                }
                out.min_max = match out.min_max.take() {
                    None => Some((s.min, s.max)),
                    Some((lo, hi)) => match (pg_cmp(&s.min, &lo), pg_cmp(&s.max, &hi)) {
                        (Some(l), Some(h)) => Some((if l.is_lt() { s.min } else { lo }, if h.is_gt() { s.max } else { hi })),
                        _ => {
                            ordered = false; // values that don't compare bound nothing
                            None
                        }
                    },
                };
            }
            Ok(out)
        }
    }

    pub(crate) fn rows(&self) -> usize {
        self.rows
    }

    /// A `DICT` column's row `row` as codes: each element's (one for a scalar; None: a NULL
    /// element) to `f`, and whether the row is non-NULL; None if the column isn't `DICT`.
    pub(crate) fn dict_codes(&self, row: usize, f: &mut dyn FnMut(Option<u64>)) -> Option<bool> {
        let c = self.code.as_ref().filter(|c| c.dict.is_some())?;
        if !self.spec.multi {
            return Some(match self.code_at(c, row) {
                Some(k) => {
                    f(Some(k));
                    true
                }
                None => false,
            });
        }
        Some(match self.elements(c, row) {
            Some(r) => {
                r.for_each(|i| f(self.code_at(c, i)));
                true
            }
            None => false,
        })
    }

    /// Whether this is a `DICT` column.
    pub(crate) fn is_dict(&self) -> bool {
        self.code.as_ref().is_some_and(|c| c.dict.is_some())
    }

    /// A `DICT` column's keyword of code `k` (NULL past its dictionary).
    pub(crate) fn dict_value(&self, k: u64) -> Value<'static> {
        match self.code.as_ref().and_then(|c| c.dict) {
            Some(d) => self.entry(&d, k as usize).map_or(Value::Null, |e| Value::Keyword(Cow::Owned(e.into_owned()))),
            None => Value::Null,
        }
    }

    /// A `DICT` column's canonical key bytes for code `k` (a keyword's encoding).
    pub(crate) fn dict_canon(&self, k: u64, out: &mut Vec<u8>) -> bool {
        match self.code.as_ref().and_then(|c| c.dict).and_then(|d| self.entry(&d, k as usize)) {
            Some(e) => {
                out.push(11);
                out.extend((e.len() as u32).to_le_bytes());
                out.extend_from_slice(&e);
                true
            }
            None => false,
        }
    }

    /// Where row `row`'s keyword is in this scalar column, for `keyword_at`: its code, or without a
    /// dictionary the row. None for NULL.
    #[inline]
    pub(crate) fn keyword_place(&self, row: usize) -> Option<u32> {
        match &self.code {
            Some(c) => self.code_at(c, row).map(|k| u32::try_from(k).unwrap_or(u32::MAX)), // (past every dictionary)
            None => (!self.is_null(row)).then_some(row as u32),
        }
    }

    /// The keyword at `at` (`keyword_place`); None where its bytes are corrupt, which `value` reads as
    /// NULL.
    pub(crate) fn keyword_at(&self, at: u32) -> Option<Cow<'_, [u8]>> {
        match self.code.as_ref().map(|c| c.dict) {
            Some(d) => self.entry(&d?, at as usize),
            None => match self.plain_ref(at as usize) {
                Value::Keyword(k) => Some(k),
                _ => None,
            },
        }
    }

    /// How many entries its dictionary has: 0 without one.
    pub(crate) fn entries(&self) -> usize {
        self.code.as_ref().and_then(|c| c.dict).map_or(0, |d| d.len())
    }

    /// Whether the column is encoded (not `PLAIN`).
    #[inline]
    pub(crate) fn coded(&self) -> bool {
        self.code.is_some()
    }

    /// Each section's encoding tag.
    pub(crate) fn tags(&self) -> [u16; 4] {
        self.tags
    }

    /// An encoded column's element `i`: its code, or None for NULL.
    fn element(&self, c: &Coded, i: usize) -> Value<'static> {
        match (self.code_at(c, i), &c.dict) {
            (None, _) => Value::Null,
            (Some(code), Some(d)) => self.entry(d, code as usize).map_or(Value::Null, |e| Value::Keyword(Cow::Owned(e.into_owned()))),
            (Some(code), None) => value_of(&self.spec.kind, code),
        }
    }

    /// Row `row`'s code in an encoded scalar column (None: NULL), through the block headers read
    /// once.
    #[inline]
    fn code_at(&self, c: &Coded, row: usize) -> Option<u64> {
        self.code_in(&c.elems, &self.vals, 0, row)
    }

    /// The block headers of sequence `seq` (in `b`; `which`: 0 elements, 1 row starts), read once.
    #[inline]
    fn heads_of(&self, seq: &Seq, b: &[u8], which: usize) -> &[Head] {
        self.heads[which].get_or_init(|| {
            if seq.blocks().saturating_mul(std::mem::size_of::<Head>()) > CACHE_CAP {
                return Vec::new(); // too many to keep: each read parses its block's header
            }
            (0..seq.blocks()).map(|k| head_of(seq, b, k)).collect()
        })
    }

    /// The heap of the block headers that a merge's reads leave behind (`heads_of`): an array's elements',
    /// and its row starts'. (A merge reads a column of one value a row without them: `element_ref`.)
    pub(crate) fn heads_bytes(&self) -> [u64; 2] {
        let of = |seq: &Seq| match seq.blocks().saturating_mul(std::mem::size_of::<Head>()) {
            n if n > CACHE_CAP => 0,
            n => n as u64,
        };
        self.code.as_ref().and_then(|c| Some([of(&c.elems), of(c.starts.as_ref()?)])).unwrap_or_default()
    }

    /// What a merge leaves of `heads_bytes`, once the widths of the live rows were read: what is kept by
    /// now (the row starts, unless each of those rows is NULL), and the elements' if a live row has `some`.
    fn heads_left(&self, some: bool) -> u64 {
        let [elements, starts] = self.heads_bytes();
        let kept = |which: usize| self.heads[which].get().is_some();
        (if some || kept(0) { elements } else { 0 }) + if kept(1) { starts } else { 0 }
    }

    /// Block `k`'s header of sequence `seq`: kept, or parsed now.
    #[inline]
    fn head(&self, seq: &Seq, b: &[u8], which: usize, k: usize) -> Option<Head> {
        let heads = self.heads_of(seq, b, which);
        if heads.is_empty() {
            return (k < seq.blocks()).then(|| head_of(seq, b, k));
        }
        heads.get(k).copied()
    }

    /// Entry `i` of sequence `seq` (in `b`, headers `which`): its code, or None for NULL.
    fn code_in(&self, seq: &Seq, b: &[u8], which: usize, i: usize) -> Option<u64> {
        let h = &self.head(seq, b, which, i / 64)?;
        let r = i % 64;
        if h.nulls >> r & 1 == 1 || h.width > 64 || i >= seq.n {
            return None;
        }
        let w = h.width as usize;
        if w == 0 {
            return Some(h.min);
        }
        let p = (r - (h.nulls & ((1u64 << r) - 1)).count_ones() as usize) * w;
        let (j, sh) = (p / 64, p % 64);
        let ws = b.get(h.at + j * 8..)?;
        let mut v = u64::from_le_bytes(*ws.first_chunk::<8>()?) >> sh;
        if sh + w > 64 {
            v |= u64::from_le_bytes(*ws.get(8..)?.first_chunk::<8>()?) << (64 - sh);
        }
        let v = if w == 64 { v } else { v & ((1 << w) - 1) };
        Some(h.min.wrapping_add(seq.gcd.wrapping_mul(v)))
    }

    /// A comparison over block `k` of an encoded scalar column, as code ranges `[lo, hi)` that pass
    /// (an empty one `(0, 0)`): TRUE rows and NULL rows among `want`. Few candidate rows are read
    /// one by one; else the block's packed offsets are unpacked at once and compared, branch-free,
    /// against the ranges turned into offset space (`(code − min) / gcd`) once per block.
    #[inline]
    fn cmp_block(&self, c: &Coded, k: usize, want: u64, ranges: &[(u128, u128); 2]) -> (u64, u64) {
        let Some(h) = self.head(&c.elems, &self.vals, 0, k).filter(|h| h.width <= 64) else { return (0, want) }; // corrupt: NULL
        let len = c.elems.n.saturating_sub(k * 64).min(64);
        let all = if len == 64 { !0u64 } else { (1u64 << len) - 1 };
        let present = want & all & !h.nulls;
        let nulls = want & !present;
        let w = h.width as usize;
        if w == 0 || w == 64 {
            // one value (or full-width codes): each row's code against the ranges directly
            let pass = |x: u128| ranges.iter().any(|&(lo, hi)| lo <= x && x < hi);
            if w == 0 {
                return (if pass(h.min as u128) { present } else { 0 }, nulls);
            }
            let (mut t, mut m) = (0u64, present);
            while m != 0 {
                let r = m.trailing_zeros() as usize;
                m &= m - 1;
                match self.code_at(c, k * 64 + r) {
                    Some(x) => t |= (pass(x as u128) as u64) << r,
                    None => return (0, want),
                }
            }
            return (t, nulls);
        }
        // the ranges in offset space, once: code min + gcd·p is in [lo, hi) iff p is in [a, a + span)
        let (g, min) = (c.elems.gcd, h.min);
        let limit = 1u64 << w;
        // in u64 (a bound past the codes is past every offset); one division only when gcd > 1
        let to_offset = |x: u128| match u64::try_from(x) {
            Ok(x) if x <= min => 0,
            Ok(x) if g == 1 => (x - min).min(limit),
            Ok(x) => (x - min).div_ceil(g).min(limit),
            Err(_) => limit,
        };
        let span = |(lo, hi): (u128, u128)| if hi == 0 { (0, 0) } else { let a = to_offset(lo); (a, to_offset(hi).saturating_sub(a)) };
        let (s0, s1) = (span(ranges[0]), span(ranges[1]));
        let hit = |p: u64| ((p.wrapping_sub(s0.0) < s0.1) | (p.wrapping_sub(s1.0) < s1.1)) as u64;
        let mask = (1u64 << w) - 1;
        // the block's packed words, bounds-checked once
        let nn = len - (h.nulls & all).count_ones() as usize;
        let Some(ws) = self.vals.get(h.at..h.at + (nn * w).div_ceil(64) * 8) else { return (0, want) };
        let at = |i: usize| ws.get(i * 8..i * 8 + 8).map_or(0, |b| u64::from_le_bytes(b.try_into().expect("8 bytes")));
        if present.count_ones() <= 16 || h.nulls != 0 {
            // few rows (or NULLs among them): each one's offset where it is
            let (mut t, mut m) = (0u64, present);
            while m != 0 {
                let r = m.trailing_zeros() as usize;
                m &= m - 1;
                let e = if h.nulls == 0 { r } else { r - (h.nulls & ((1u64 << r) - 1)).count_ones() as usize };
                let bit = e * w;
                let (i, sh) = (bit >> 6, bit & 63);
                let p = ((at(i) >> sh) | ((at(i + 1) << 1) << (63 - sh))) & mask;
                t |= hit(p) << r;
            }
            return (t, nulls);
        }
        // many rows, no NULL: the block's words once, every offset unpacked and compared
        let mut words = [0u64; 65];
        for (i, x) in words.iter_mut().enumerate().take((len * w).div_ceil(64)) {
            *x = at(i);
        }
        let mut t = 0u64;
        for r in 0..64 {
            let bit = r * w;
            let (i, sh) = (bit >> 6, bit & 63);
            let p = ((words[i] >> sh) | ((words[i + 1] << 1) << (63 - sh))) & mask;
            t |= hit(p) << r;
        }
        (t & present, nulls)
    }

    /// `= ANY` filters (`Cmp`, `In`) and `&&` over an encoded array column, from each row's element
    /// codes, three-valued as `filter_row`: TRUE if an element passes; else UNKNOWN if an element
    /// is NULL (or, for `IN` with a NULL constant, the row isn't empty); else FALSE. NULL rows are
    /// UNKNOWN. None for other filters (they go row by row).
    fn array_code_filter(&self, c: &Coded, b: u32, placed: &Placed, valid: u64) -> Option<(u64, u64)> {
        let starts = c.starts.as_ref()?;
        // the ranges, any of which passes; whether misses are UNKNOWN; && never reads a NULL element so
        let (sets, null_const, overlap): (&[(u128, u128)], bool, bool) = match placed {
            Placed::Cmp(ranges) => (ranges, false, false),
            Placed::Any(ranges, null) => (ranges, *null, false),
            Placed::Overlaps(ranges) => (ranges, false, true),
            Placed::Nulls | Placed::Nothing => return None,
        };
        let (mut t, mut u) = (0u64, 0u64);
        let mut m = valid;
        while m != 0 {
            let r = m.trailing_zeros() as usize;
            m &= m - 1;
            let row = (b as usize) << 6 | r;
            let Some(range) = self.elements(c, row) else {
                u |= 1 << r; // a NULL row
                continue;
            };
            let _ = starts;
            let (mut hit, mut null_el) = (false, false);
            for i in range.clone() {
                match self.code_at(c, i) {
                    None => null_el = true,
                    Some(x) => {
                        let x = x as u128;
                        if sets.iter().any(|&(lo, hi)| lo <= x && x < hi) {
                            hit = true;
                            break;
                        }
                    }
                }
            }
            if hit {
                t |= 1 << r;
            } else if !overlap && (null_el || (null_const && !range.is_empty())) {
                u |= 1 << r;
            }
        }
        Some((t, u))
    }

    /// The codes of block `k`'s rows in `want` into `out` (only those decoded); returns which of
    /// them are not NULL.
    fn codes_of(&self, c: &Coded, k: usize, want: u64, out: &mut [u64; 64]) -> u64 {
        let Some(h) = self.head(&c.elems, &self.vals, 0, k) else { return 0 };
        if h.width > 64 {
            return 0;
        }
        let len = c.elems.n.saturating_sub(k * 64).min(64);
        let all = if len == 64 { !0u64 } else { (1u64 << len) - 1 };
        let present = want & all & !h.nulls;
        let w = h.width as usize;
        let mask = if w == 64 { !0 } else { (1u64 << w) - 1 };
        // many rows wanted: the block's words read once; few: each row's read where it is
        let mut words = [0u64; 65];
        let bulk = present.count_ones() > 16 && w > 0;
        if bulk {
            let need = ((len - (h.nulls & all).count_ones() as usize) * w).div_ceil(64);
            for (i, x) in words.iter_mut().enumerate().take(need) {
                match word(&self.vals, h.at + i * 8) {
                    Some(v) => *x = v,
                    None => return 0, // corrupt: every row NULL
                }
            }
        }
        let (mut m, mut got) = (present, present);
        while m != 0 {
            let r = m.trailing_zeros() as usize;
            m &= m - 1;
            if w == 0 {
                out[r] = h.min;
                continue;
            }
            let p = (r - (h.nulls & ((1u64 << r) - 1)).count_ones() as usize) * w;
            let (i, sh) = (p / 64, p % 64);
            let v = if bulk {
                Some((words[i] >> sh | if sh + w > 64 { words[i + 1] << (64 - sh) } else { 0 }) & mask)
            } else {
                match (word(&self.vals, h.at + i * 8), if sh + w > 64 { word(&self.vals, h.at + i * 8 + 8) } else { Some(0) }) {
                    (Some(lo), Some(hi)) => Some((lo >> sh | if sh + w > 64 { hi << (64 - sh) } else { 0 }) & mask),
                    _ => None,
                }
            };
            match v {
                Some(v) => out[r] = h.min.wrapping_add(c.elems.gcd.wrapping_mul(v)),
                None => got &= !(1 << r), // corrupt: NULL
            }
        }
        got
    }

    /// Where `key` is in dictionary `d`: through the expanded entries when there are.
    fn find(&self, d: &Dict, key: &[u8]) -> Result<usize, usize> {
        match self.expanded.get_or_init(|| d.expand(&self.vals, EXPAND_RATIO.saturating_mul(self.vals.len()).min(CACHE_CAP))) {
            Some(x) => {
                let at = |i: usize| &x.bytes[if i == 0 { 0 } else { x.ends[i - 1] }..x.ends[i]];
                let (mut lo, mut hi) = (0, x.ends.len());
                while lo < hi {
                    let mid = (lo + hi) / 2;
                    match at(mid).cmp(key) {
                        std::cmp::Ordering::Less => lo = mid + 1,
                        std::cmp::Ordering::Equal => return Ok(mid),
                        std::cmp::Ordering::Greater => hi = mid,
                    }
                }
                Err(lo)
            }
            None => d.find(&self.vals, key),
        }
    }

    /// Dictionary entry `i`: from the expanded entries when they fit (built on first use), else
    /// rebuilt from the front coding.
    fn entry<'s>(&'s self, d: &Dict, i: usize) -> Option<Cow<'s, [u8]>> {
        match self.expanded.get_or_init(|| d.expand(&self.vals, EXPAND_RATIO.saturating_mul(self.vals.len()).min(CACHE_CAP))) {
            Some(x) => {
                let lo = if i == 0 { 0 } else { *x.ends.get(i - 1)? };
                Some(Cow::Borrowed(x.bytes.get(lo..*x.ends.get(i)?)?))
            }
            None => d.entry(&self.vals, i),
        }
    }

    /// Dictionary entry `i` from the expanded entries if they were built, else rebuilt from the
    /// front coding: what a merge reads (it builds no cache its memory doesn't count).
    fn entry_uncached<'s>(&'s self, d: &Dict, i: usize) -> Option<Cow<'s, [u8]>> {
        match self.expanded.get() {
            Some(Some(x)) => {
                let lo = if i == 0 { 0 } else { *x.ends.get(i - 1)? };
                Some(Cow::Borrowed(x.bytes.get(lo..*x.ends.get(i)?)?))
            }
            _ => d.entry(&self.vals, i),
        }
    }

    /// An encoded multi-valued column's row `row`: its elements' range, or None for NULL.
    fn elements(&self, c: &Coded, row: usize) -> Option<std::ops::Range<usize>> {
        let s = c.starts.as_ref()?;
        if word(&self.raw_offs, c.row_nulls + row / 64 * 8).is_none_or(|w| w >> (row % 64) & 1 == 1) {
            return None;
        }
        let (a, b) = (self.code_in(s, &self.raw_offs, 1, row)? as usize, self.code_in(s, &self.raw_offs, 1, row + 1)? as usize);
        (a <= b && b <= c.elems.n && b - a <= self.vals.len()).then_some(a..b)
    }

    /// Row `row`'s value.
    #[inline(always)]
    pub(crate) fn value(&self, row: usize) -> Value<'static> {
        #[cfg(test)]
        VALUE_READS.with(|n| n.set(n.get() + 1));
        if self.code.is_none() {
            let mut b = ColumnData::slice(&self.vals, &self.offs, row);
            return Value::decode(&mut b).unwrap_or(Value::Null); // checked by `verify`; a corrupt value reads NULL
        }
        self.coded_value(row)
    }

    /// Block `b` of an encoded scalar column of numeric codes (not a dictionary's): the codes of
    /// its rows among `want` into `out` (by row in the block), and which of those aren't NULL,
    /// each read as `code_at` reads it but with the block's header looked up once. None for any
    /// other column. `code_value` turns a code into the row's value.
    #[inline]
    pub(crate) fn block_codes(&self, b: u32, want: u64, out: &mut [u64; 64]) -> Option<u64> {
        let c = self.code.as_ref().filter(|c| c.scalar_packed)?;
        self.codes_in(c, b, want, out)
    }

    /// `block_codes` of a scalar `DICT` column: its keywords' places (`keyword_place`).
    pub(crate) fn block_places(&self, b: u32, want: u64, out: &mut [u64; 64]) -> Option<u64> {
        let c = self.code.as_ref().filter(|c| c.dict.is_some() && !self.spec.multi)?;
        self.codes_in(c, b, want, out)
    }

    /// `block_codes` of an encoded scalar column.
    #[inline(always)]
    fn codes_in(&self, c: &Coded, b: u32, want: u64, out: &mut [u64; 64]) -> Option<u64> {
        let Some(h) = self.head(&c.elems, &self.vals, 0, b as usize).filter(|h| h.width <= 64) else { return Some(0) }; // corrupt: NULL
        let rows = match c.elems.n.saturating_sub(b as usize * 64) {
            k if k >= 64 => !0u64,
            k => (1u64 << k) - 1,
        };
        let present = want & rows & !h.nulls;
        let w = h.width as usize;
        let mask = if w == 64 { !0 } else { (1u64 << w) - 1 };
        let ws = self.vals.get(h.at..).unwrap_or(&[]);
        let word = |i: usize| ws.get(i * 8..i * 8 + 8).map(|x| u64::from_le_bytes(x.try_into().expect("8 bytes")));
        let (mut ok, mut m) = (present, present);
        while m != 0 {
            let r = m.trailing_zeros() as usize;
            m &= m - 1;
            let x = if w == 0 {
                Some(0)
            } else {
                let bit = (r - (h.nulls & ((1u64 << r) - 1)).count_ones() as usize) * w;
                let (i, sh) = (bit >> 6, bit & 63);
                match (word(i), sh + w > 64) {
                    (Some(lo), false) => Some(lo >> sh & mask),
                    (Some(lo), true) => word(i + 1).map(|hi| (lo >> sh | hi << (64 - sh)) & mask),
                    (None, _) => None,
                }
            };
            match x {
                Some(x) => out[r] = h.min.wrapping_add(c.elems.gcd.wrapping_mul(x)),
                None => ok &= !(1u64 << r), // its bytes are cut short: NULL, as `code_at` reads it
            }
        }
        Some(ok)
    }

    /// The value of code `k` of an encoded scalar column (from `block_codes`).
    #[inline]
    pub(crate) fn code_value(&self, k: u64) -> Value<'static> {
        value_of(&self.spec.kind, k)
    }

    /// `value` of an encoded column: out of line, so the PLAIN path inlines as it did.
    #[inline(never)]
    fn coded_value(&self, row: usize) -> Value<'static> {
        match &self.code {
            None => Value::Null,
            Some(c) if c.scalar_packed => self.code_at(c, row).map_or(Value::Null, |k| value_of(&self.spec.kind, k)),
            Some(c) if self.spec.multi => match self.elements(c, row) {
                None => Value::Null,
                Some(r) => match self.elements_of(c, r, true) {
                    Some(out) => Value::Multi(Cow::Owned(out.into_iter().map(Value::into_owned).collect())),
                    None => Value::Null,
                },
            },
            Some(c) => self.element(c, row),
        }
    }

    /// Row `row`'s value when it is NULL or a fixed-width number (int, date, timestamp, float),
    /// read straight from its bytes: what filters compare without decoding a `Value`.
    #[inline]
    pub(crate) fn number(&self, row: usize) -> Number {
        // PLAIN only: an encoded column's filters take `code_filter` (its `offs` are empty: NULL)
        let b = match self.stride {
            0 => ColumnData::slice(&self.vals, &self.offs, row),
            w => self.vals.get(row * w..row * w + w).unwrap_or(&[]),
        };
        let at = |n: usize| b.get(1..1 + n);
        match b.first() {
            Some(0) | None => Number::Null,
            Some(1) | Some(10) => at(8).map_or(Number::Other, |x| Number::Int(i64::from_le_bytes(x.try_into().expect("8 bytes")))),
            Some(9) => at(4).map_or(Number::Other, |x| Number::Int(i32::from_le_bytes(x.try_into().expect("4 bytes")) as i64)),
            Some(2) => at(8).map_or(Number::Other, |x| Number::Float(f64::from_bits(u64::from_le_bytes(x.try_into().expect("8 bytes"))))),
            _ => Number::Other,
        }
    }

    /// Row `row`'s value in a PLAIN column as `flat::code_of` has it: an integer, a date, a timestamp
    /// or a boolean straight from its bytes.
    #[inline]
    pub(crate) fn plain_code(&self, row: usize) -> Option<u64> {
        let b = match self.stride {
            0 => ColumnData::slice(&self.vals, &self.offs, row),
            w => self.vals.get(row * w..row * w + w).unwrap_or(&[]),
        };
        match b {
            [1 | 10, x @ ..] => x.first_chunk().map(|x| u64::from_le_bytes(*x)),
            [9, x @ ..] => x.first_chunk().map(|x| i32::from_le_bytes(*x) as u64),
            [7, x, ..] => Some((*x != 0) as u64),
            [0, ..] | [] => None,
            _ => crate::flat::code_of(&self.value(row)),
        }
    }

    /// The comparison `f` ready for any of this column's blocks, if the column holds 8-byte integers (or
    /// timestamps) as they are and no NULL, and the constant is a fixed-width integer too.
    pub(crate) fn ints(&self, f: &crate::Filter) -> Option<Ints<'_>> {
        use crate::{CmpOp, Filter};
        let tag = match self.spec.kind {
            ColumnKind::Int => 1,
            ColumnKind::Timestamp | ColumnKind::TimestampTz => 10,
            _ => return None,
        };
        let Filter::Cmp { op, value, .. } = f else { return None };
        let c = match value {
            Value::Int(x) | Value::Time(x) => *x,
            Value::Date(x) => *x as i64,
            _ => return None,
        };
        let (from, to, not) = match op {
            CmpOp::Eq => (c, c, false),
            CmpOp::Ne => (c, c, true),
            CmpOp::Le => (i64::MIN, c, false),
            CmpOp::Gt => (i64::MIN, c, true),
            CmpOp::Ge => (c, i64::MAX, false),
            CmpOp::Lt => (c, i64::MAX, true),
        };
        (self.stride == Ints::ROOM).then(|| Ints { vals: &self.vals, tag, from, span: to.wrapping_sub(from) as u64, not })
    }

    pub(crate) fn is_null(&self, row: usize) -> bool {
        match &self.code {
            None => ColumnData::slice(&self.vals, &self.offs, row).first().is_none_or(|&t| t == 0), // `Value::Null`'s tag
            Some(c) if self.spec.multi => self.elements(c, row).is_none(),
            Some(c) => self.code_at(c, row).is_none(),
        }
    }

    /// Block `b`'s summary.
    pub(crate) fn summary(&self, b: u32) -> Summary<'static> {
        let s = ColumnData::slice(&self.sums, &self.sum_offs, b as usize);
        let mut rest = s.get(2..).unwrap_or(&[]);
        let min = Value::decode(&mut rest).unwrap_or(Value::Null);
        let max = Value::decode(&mut rest).unwrap_or(Value::Null);
        Summary { nulls: s.first().copied().unwrap_or(0), flags: s.get(1).copied().unwrap_or(0), min, max }
    }

    /// `summary`, its keywords borrowed from the column's bytes.
    pub(crate) fn summary_in_place(&self, b: u32) -> Summary<'_> {
        let s = ColumnData::slice(&self.sums, &self.sum_offs, b as usize);
        let mut rest = s.get(2..).unwrap_or(&[]);
        let min = Value::decode_ref(&mut rest).unwrap_or(Value::Null);
        let max = Value::decode_ref(&mut rest).unwrap_or(Value::Null);
        Summary { nulls: s.first().copied().unwrap_or(0), flags: s.get(1).copied().unwrap_or(0), min, max }
    }

    /// Its sections' bytes: offsets, values, summary offsets, summaries.
    pub(crate) fn sections(&self) -> [&[u8]; 4] {
        let offs = if self.tags[0] == PLAIN { crate::as_bytes(&self.offs) } else { &self.raw_offs };
        [offs, &self.vals, crate::as_bytes(&self.sum_offs), &self.sums]
    }

    /// `check`, then the column encoded again from its values under its own tags, compared with
    /// its sections as they are written (summaries included, which filters trust to skip blocks),
    /// as `verify_deep` checks: nothing held whole but a keyword dictionary.
    pub(crate) fn check_deep(&self) -> io::Result<()> {
        self.check()?;
        // the dictionary re-encoded from its own entries, read in place (check found them
        // ascending), codes found in it by binary search: nothing copied whole
        let dict = self.code.as_ref().and_then(|c| c.dict);
        let entry = |i: usize| dict.and_then(|d| d.entry(&self.vals, i)).ok_or_else(|| invalid("a column's dictionary is corrupt"));
        let n = dict.map_or(0, |d| d.n);
        let (body, index) = if dict.is_some() { write_dict(n, &entry, None)? } else { (0, Vec::new()) };
        let write = |w: &mut dyn Write| write_planned_dict(n, body, &index, &entry, w);
        let find = |_: usize, _: usize, k: &[u8]| dict.and_then(|d| d.find(&self.vals, k).ok()).map(|i| i as u64);
        let plan = (self.tags[1] == DICT).then(|| DictPlan { len: dict_len(n, body), write: &write, code: &find });
        let [a, b, c, d] = self.sections();
        let mut sinks = [Same { want: a, at: 0, ok: true }, Same { want: b, at: 0, ok: true }, Same { want: c, at: 0, ok: true }, Same { want: d, at: 0, ok: true }];
        let [w, x, y, z] = &mut sinks;
        let tags = encode(&self.spec, self, plan.as_ref(), Pick::Tag(self.tags[1]), [w, x, y, z])?;
        if tags != self.tags || !sinks.iter().all(|s| s.ok && s.at == s.want.len()) {
            return Err(invalid("a column's summaries are corrupt"));
        }
        // every dictionary entry is used (a builder keeps only the live ones)
        if let Some(d) = self.code.as_ref().and_then(|c| c.dict) {
            let mut used = vec![false; d.n];
            (0..self.code.as_ref().map_or(0, |c| c.elems.n)).for_each(|i| if let Some(k) = self.code.as_ref().and_then(|c| c.elems.get(&self.vals, i)) { if let Some(u) = used.get_mut(k as usize) { *u = true; } });
            if used.contains(&false) {
                return Err(invalid("a column's dictionary holds an unused entry"));
            }
        }
        Ok(())
    }

    /// Every value decodes, as `verify` checks.
    pub(crate) fn check(&self) -> io::Result<()> {
        if !self.sum_offs.windows(2).all(|w| w[0].saturating_add(2) <= w[1]) {
            return Err(invalid("a column's offsets are corrupt"));
        }
        match &self.code {
            // every value at least its tag byte: offsets rise
            None if !self.offs.windows(2).all(|w| w[0] < w[1]) => return Err(invalid("a column's offsets are corrupt")),
            None => {
                for row in 0..self.rows() {
                    let mut b = ColumnData::slice(&self.vals, &self.offs, row);
                    match Value::decode(&mut b) {
                        Ok(v) if b.is_empty() && fits(&self.spec, &v) => {}
                        _ => return Err(invalid(format!("row {row}'s value in a column is corrupt"))),
                    }
                }
            }
            Some(c) => self.check_coded(c)?,
        }
        for blk in 0..self.sum_offs.len() - 1 {
            let mut b = &ColumnData::slice(&self.sums, &self.sum_offs, blk)[2..];
            let two = Value::decode(&mut b).and_then(|_| Value::decode(&mut b));
            if two.is_err() || !b.is_empty() {
                return Err(invalid(format!("block {blk}'s summary in a column is corrupt")));
            }
        }
        Ok(())
    }

    /// An encoded column's structure: every block exactly as long as its width and NULLs say,
    /// codes in their space (a dictionary's: below its length), the dictionary strictly
    /// ascending, row starts rising to the element count, NULL rows empty.
    fn check_coded(&self, c: &Coded) -> io::Result<()> {
        let bad = |what: &str| invalid(format!("an encoded column's {what} is corrupt"));
        let seq = |s: &Seq, b: &[u8]| -> io::Result<()> {
            for k in 0..s.blocks() {
                let blk = s.block(b, k).ok_or_else(|| bad("block"))?;
                let (lo, hi) = (word(b, s.table + 8 * k).unwrap_or(0), word(b, s.table + 8 * k + 8).unwrap_or(0));
                let nn = blk.len.saturating_sub(blk.nulls.count_ones() as usize);
                let want = 16 + 8 * (blk.nulls != 0) as usize + (nn * blk.width as usize).div_ceil(64) * 8;
                if hi < lo || (hi - lo) as usize != want || (blk.len < 64 && blk.nulls >> blk.len != 0) || (blk.nulls != 0 && b.get(s.data + lo as usize + 1) != Some(&1)) {
                    return Err(bad("block"));
                }
                let mut codes = [0u64; 64];
                let mask = blk.codes(&mut codes);
                if mask.count_ones() as usize != nn || (0..blk.len).any(|r| mask >> r & 1 == 1 && codes[r] < blk.min) {
                    return Err(bad("block"));
                }
            }
            Ok(())
        };
        seq(&c.elems, &self.vals)?;
        if let Some(d) = &c.dict {
            let mut prev: Option<Vec<u8>> = None;
            for i in 0..d.n {
                let e = d.entry(&self.vals, i).ok_or_else(|| bad("dictionary"))?;
                if prev.as_deref().is_some_and(|p| p >= e.as_ref()) {
                    return Err(bad("dictionary"));
                }
                prev = Some(e.into_owned());
            }
            if (0..c.elems.n).any(|i| c.elems.get(&self.vals, i).is_some_and(|k| k as usize >= d.n)) {
                return Err(bad("code"));
            }
        }
        if let Some(s) = &c.starts {
            seq(s, &self.raw_offs)?;
            let mut prev = 0;
            for row in 0..=self.rows {
                let x = s.get(&self.raw_offs, row).ok_or_else(|| bad("row starts"))?;
                let null = row < self.rows && word(&self.raw_offs, c.row_nulls + row / 64 * 8).is_some_and(|w| w >> (row % 64) & 1 == 1);
                if x < prev || (row == 0 && x != 0) || (row == self.rows && x as usize != c.elems.n) || (null && s.get(&self.raw_offs, row + 1) != Some(x)) {
                    return Err(bad("row starts"));
                }
                prev = x;
            }
        }
        for row in 0..self.rows {
            let v = self.value(row);
            // a NULL read of a row with elements: one decoding past the column's bytes
            if !fits(&self.spec, &v) || (v == Value::Null && c.starts.is_some() && self.elements(c, row).is_some()) {
                return Err(invalid(format!("row {row}'s value in a column is corrupt")));
            }
        }
        Ok(())
    }
}

impl ColumnData {
    /// Where constant `c` falls among this column's codes: how many codes sort strictly below
    /// it, and how many at or below it (equal codes lie between). Floats: both zeros are one
    /// value. None when `c` has no code (a numeric special, a NaN of other bits, another kind).
    #[inline]
    fn bounds(&self, c: &Value) -> Option<(u128, u128)> {
        let coded = self.code.as_ref()?;
        // codes are the column's: a constant of another kind (or numeric scale) has none here
        let same = match (&self.spec.kind, c) {
            (ColumnKind::Int, Value::Int(_)) | (ColumnKind::Float, Value::Float(_)) | (ColumnKind::Date, Value::Date(_)) | (ColumnKind::Keyword, Value::Keyword(_)) => true,
            (ColumnKind::Timestamp | ColumnKind::TimestampTz, Value::Time(_)) => true,
            (ColumnKind::Numeric { scale }, Value::Numeric(Decimal::Finite { scale: s, .. })) => s == scale,
            _ => false,
        };
        if !same {
            return None;
        }
        Some(match (c, &coded.dict) {
            (Value::Keyword(k), Some(d)) => match self.find(d, k) {
                Ok(i) => (i as u128, i as u128 + 1),
                Err(i) => (i as u128, i as u128),
            },
            (_, Some(_)) => return None,
            (Value::Float(x), None) if *x == 0.0 => (float_key(-0.0) as u128, float_key(0.0) as u128 + 1),
            (Value::Float(_), None) if self.spec.kind != ColumnKind::Float => return None,
            (c, None) => {
                let k = code_of(c)?;
                (k as u128, k as u128 + 1)
            }
        })
    }

    /// `code op value` over the few rows `want` of block `b` of a packed scalar column (not a
    /// dictionary's, not a float zero): each row's code read where it is and compared as u64,
    /// with nothing set up per block but its header. None when this path doesn't apply.
    #[inline]
    pub(crate) fn cmp_few(&self, b: u32, op: crate::CmpOp, value: &Value, want: u64) -> Option<(u64, u64)> {
        use crate::CmpOp;
        let c = self.code.as_ref().filter(|c| c.scalar_packed)?;
        // the constant's code, only for a constant of the column's kind and scale (its code
        // space); both float zeros, a NaN of other bits, wide digits: decline
        let k = match (&self.spec.kind, value) {
            (ColumnKind::Int, Value::Int(i)) | (ColumnKind::Timestamp | ColumnKind::TimestampTz, Value::Time(i)) => *i as u64 ^ SIGN,
            (ColumnKind::Date, Value::Date(d)) => *d as i64 as u64 ^ SIGN,
            (ColumnKind::Numeric { scale }, Value::Numeric(Decimal::Finite { digits, scale: s })) if s == scale => i64::try_from(*digits).ok()? as u64 ^ SIGN,
            (ColumnKind::Float, Value::Float(x)) if *x != 0.0 && (!x.is_nan() || x.to_bits() == f64::NAN.to_bits()) => float_key(*x),
            _ => return None,
        };
        let h = self.head(&c.elems, &self.vals, 0, b as usize)?;
        let w = h.width as usize;
        if w > 64 {
            return Some((0, want)); // corrupt: NULL
        }
        let rows = if (b as usize + 1) * 64 <= c.elems.n { !0u64 } else { (1u64 << (c.elems.n - (b as usize) * 64).min(63)) - 1 };
        let present = want & rows & !h.nulls;
        let mask = if w == 64 { !0 } else { (1u64 << w) - 1 };
        let ws = &self.vals[h.at.min(self.vals.len())..];
        let at = |i: usize| ws.get(i * 8..i * 8 + 8).map_or(0, |b| u64::from_le_bytes(b.try_into().expect("8 bytes")));
        let (mut t, mut m) = (0u64, present);
        while m != 0 {
            let r = m.trailing_zeros() as usize;
            m &= m - 1;
            let x = if w == 0 {
                h.min
            } else {
                let e = if h.nulls == 0 { r } else { r - (h.nulls & ((1u64 << r) - 1)).count_ones() as usize };
                let bit = e * w;
                let (i, sh) = (bit >> 6, bit & 63);
                let mut p = at(i) >> sh;
                if sh + w > 64 {
                    p |= at(i + 1) << (64 - sh);
                }
                h.min.wrapping_add(c.elems.gcd.wrapping_mul(p & mask))
            };
            let pass = match op {
                CmpOp::Eq => x == k,
                CmpOp::Ne => x != k,
                CmpOp::Lt => x < k,
                CmpOp::Le => x <= k,
                CmpOp::Gt => x > k,
                CmpOp::Ge => x >= k,
            };
            t |= (pass as u64) << r;
        }
        Some((t, want & !present))
    }

    /// Filter `f` placed among this encoded column's codes, for `code_filter` over any of its blocks;
    /// None when `f` or the column has no code path.
    pub(crate) fn place(&self, f: &crate::Filter) -> Option<Placed> {
        use crate::{CmpOp, Filter, RangeOp};
        #[cfg(test)]
        PLACED.set(PLACED.get() + 1);
        let coded = self.code.as_ref()?;
        let sets = |values: &[Value]| values.iter().filter(|v| **v != Value::Null).map(|v| self.bounds(v)).collect::<Option<Vec<_>>>();
        Some(match f {
            Filter::Cmp { op, value, .. } if *value != Value::Null => {
                let (below, upto) = self.bounds(value)?;
                const TOP: u128 = u128::MAX;
                Placed::Cmp(match op {
                    CmpOp::Eq => [(below, upto), (0, 0)],
                    CmpOp::Ne => [(0, below), (upto, TOP)],
                    CmpOp::Lt => [(0, below), (0, 0)],
                    CmpOp::Le => [(0, upto), (0, 0)],
                    CmpOp::Gt => [(upto, TOP), (0, 0)],
                    CmpOp::Ge => [(below, TOP), (0, 0)],
                })
            }
            Filter::In { values, .. } if !values.is_empty() => Placed::Any(sets(values)?, values.contains(&Value::Null)),
            Filter::RangeOp { op: RangeOp::Overlaps, value: Value::Multi(els), .. } if self.spec.multi => Placed::Overlaps(sets(els)?),
            Filter::IsNull(_) if !self.spec.multi => Placed::Nulls,
            Filter::In { .. } if !self.spec.multi => Placed::Nothing,
            Filter::Prefix { prefix, .. } if !self.spec.multi => {
                let d = coded.dict.as_ref()?;
                let at = |key: &[u8]| self.find(d, key).unwrap_or_else(|i| i) as u128;
                // the first entry past every one starting with `prefix`
                let mut next = prefix.clone();
                while next.last() == Some(&0xff) {
                    next.pop();
                }
                let hi = match next.last_mut() {
                    None => d.len() as u128,
                    Some(last) => {
                        *last += 1;
                        at(&next)
                    }
                };
                Placed::Cmp([(at(prefix), hi), (0, 0)])
            }
            _ => return None,
        })
    }

    /// The filter `placed` (`place`) over block `b` of this encoded column, from the block's codes
    /// alone: the rows TRUE and the rows UNKNOWN among `valid`. None when it has no code path.
    #[inline]
    pub(crate) fn code_filter(&self, b: u32, placed: &Placed, valid: u64) -> Option<(u64, u64)> {
        let coded = self.code.as_ref()?;
        if self.spec.multi {
            return self.array_code_filter(coded, b, placed, valid);
        }
        let ranges = match placed {
            Placed::Cmp(ranges) => return Some(self.cmp_block(coded, b as usize, valid, ranges)),
            Placed::Nothing => return Some((0, 0)),
            Placed::Nulls => &[][..],
            Placed::Any(ranges, _) | Placed::Overlaps(ranges) => &ranges[..],
        };
        let mut codes = [0u64; 64];
        let present = self.codes_of(coded, b as usize, valid, &mut codes);
        let nulls = valid & !present;
        if let Placed::Nulls = placed {
            return Some((nulls, 0));
        }
        let (mut t, mut m) = (0u64, present);
        while m != 0 {
            let r = m.trailing_zeros();
            m &= m - 1;
            let x = codes[r as usize] as u128;
            t |= (ranges.iter().any(|&(lo, hi)| lo <= x && x < hi) as u64) << r;
        }
        // a NULL among the constants: every non-matching row is UNKNOWN
        Some((t, if let Placed::Any(_, true) = placed { valid & !t } else { nulls }))
    }
}

/// A filter's constants among an encoded column's codes (`ColumnData::place`), the same for each of
/// its blocks. A range `[lo, hi)` holds codes for which the filter is TRUE.
#[derive(Debug)]
pub(crate) enum Placed {
    /// A comparison's ranges, or a prefix's one ((0, 0): none).
    Cmp([(u128, u128); 2]),
    /// `IN`'s, and whether a NULL constant makes what none holds UNKNOWN.
    Any(Vec<(u128, u128)>, bool),
    /// An array's `&&`.
    Overlaps(Vec<(u128, u128)>),
    /// `IS NULL`.
    Nulls,
    /// `IN` of no values: FALSE in every row.
    Nothing,
}

impl ColumnData {
    /// Row `row`'s value as `value` reads it, keywords borrowed from the column's bytes (a
    /// front-coded dictionary entry rebuilt: at most `BIG_ENTRY` bytes).
    pub(crate) fn value_ref(&self, row: usize) -> Value<'_> {
        match &self.code {
            None => Value::decode_ref(&mut ColumnData::slice(&self.vals, &self.offs, row)).unwrap_or(Value::Null),
            Some(c) if self.spec.multi => match self.elements(c, row).and_then(|r| self.elements_of(c, r, false)) {
                None => Value::Null,
                Some(out) => Value::Multi(Cow::Owned(out)),
            },
            Some(c) => self.element_ref(c, row),
        }
    }

    /// Row `row`'s value in a PLAIN column, its keywords borrowed from the column's bytes: a filter's
    /// reader. `value_ref` is the merge's alone: with a second caller it was compiled out of the
    /// merge's loop, 43 instructions a row (`bench/empty_compares.rs rows`).
    pub(crate) fn plain_ref(&self, row: usize) -> Value<'_> {
        Value::decode_ref(&mut ColumnData::slice(&self.vals, &self.offs, row)).unwrap_or(Value::Null)
    }

    fn element_ref(&self, c: &Coded, i: usize) -> Value<'_> {
        match (c.elems.get(&self.vals, i), &c.dict) {
            (None, _) => Value::Null,
            (Some(code), Some(d)) => self.entry_uncached(d, code as usize).map_or(Value::Null, Value::Keyword),
            (Some(code), None) => value_of(&self.spec.kind, code).shorten(),
        }
    }

    /// The elements in `r`, keywords borrowed; None past the column's bytes: no row decodes into
    /// more keyword bytes than the values section holds (a builder never writes one; `check`
    /// refuses it), so crafted bytes can't amplify.
    fn elements_of(&self, c: &Coded, r: std::ops::Range<usize>, cache: bool) -> Option<Vec<Value<'_>>> {
        let (mut out, mut bytes, mut over) = (Vec::with_capacity(r.len()), 0usize, false);
        r.for_each(|i| {
            let code = self.code_at(c, i);
            if over {
                return;
            }
            let e = match (code, &c.dict) {
                (None, _) => Value::Null,
                (Some(k), Some(d)) => (if cache { self.entry(d, k as usize) } else { self.entry_uncached(d, k as usize) }).map_or(Value::Null, Value::Keyword),
                (Some(k), None) => value_of(&self.spec.kind, k).shorten(),
            };
            bytes += if let Value::Keyword(k) = &e { k.len() } else { 0 };
            over = bytes > self.vals.len();
            out.push(e);
        });
        (!over).then_some(out)
    }

    /// A `DICT` column's code of element `j` (0 for a scalar) of row `row`.
    fn input_code(&self, row: usize, j: usize) -> Option<u64> {
        let c = self.code.as_ref()?;
        let i = if self.spec.multi { self.elements(c, row)?.start + j } else { row };
        c.elems.get(&self.vals, i)
    }

    /// How many elements row `row` has (0 for NULL; 1 for a scalar).
    fn width(&self, row: usize) -> usize {
        match (&self.code, self.spec.multi) {
            (_, false) => 1,
            (Some(c), true) => self.elements(c, row).map_or(0, |r| r.len()),
            (None, true) => {
                // an array's tag and count, the count capped by the bytes its elements need (one each)
                let b = ColumnData::slice(&self.vals, &self.offs, row);
                match (b.first(), half(b, 1)) {
                    (Some(13), Some(n)) if n <= b.len() - 5 => n,
                    _ => 0,
                }
            }
        }
    }

    /// Each keyword element of PLAIN row `row` once, in order: its index in the row, and where its
    /// bytes are in the values section (offset, length); stops at the first corrupt element.
    fn plain_keywords(&self, row: usize, f: &mut dyn FnMut(usize, usize, usize)) {
        let Some(&[lo, hi]) = self.offs.get(row..row + 2).map(|o| <&[u64; 2]>::try_from(o).expect("two")) else { return };
        let (lo, hi) = (lo as usize, (hi as usize).min(self.vals.len()));
        let b = self.vals.get(lo..hi).unwrap_or(&[]);
        let one = |at: usize| -> Option<usize> { if b.get(at)? == &11 { Some(half(b, at + 1)?) } else { None } };
        if !self.spec.multi {
            if let Some(n) = one(0).filter(|n| 5 + n <= b.len()) {
                f(0, lo + 5, n);
            }
            return;
        }
        let mut at = 5;
        for j in 0..self.width(row) {
            match b.get(at) {
                Some(0) => at += 1,
                Some(11) => match one(at).filter(|n| at + 5 + n <= b.len()) {
                    Some(n) => {
                        f(j, lo + at + 5, n);
                        at += 5 + n;
                    }
                    None => return,
                },
                _ => return,
            }
        }
    }
}

/// A column a merge wrote: in memory, or as four section files (path, length, checksum).
pub(crate) enum Out {
    Mem(ColumnData),
    /// The files live in `_dir`, removed when the last column of the merge goes.
    File { spec: ColumnSpec, impure: bool, tags: [u16; 4], files: [(std::path::PathBuf, u64, u32); 4], _dir: std::sync::Arc<crate::seg::TempDir> },
}

impl Out {
    pub(crate) fn spec(&self) -> &ColumnSpec {
        match self {
            Out::Mem(c) => &c.spec,
            Out::File { spec, .. } => spec,
        }
    }

    pub(crate) fn impure(&self) -> bool {
        match self {
            Out::Mem(c) => c.impure,
            Out::File { impure, .. } => *impure,
        }
    }

    pub(crate) fn tags(&self) -> [u16; 4] {
        match self {
            Out::Mem(c) => c.tags(),
            Out::File { tags, .. } => *tags,
        }
    }
}

/// A section file being written: its length and checksum as it goes.
struct FileSink {
    w: io::BufWriter<crate::seg::ScratchFile>,
    len: u64,
    crc: crc32fast::Hasher,
}

impl Write for FileSink {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        let n = self.w.write(b)?;
        self.crc.update(&b[..n]);
        self.len += n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.w.flush()
    }
}

/// Each write buffer of a merge's column sections: four per column, one column at a time.
pub(crate) const MERGE_BUFFER: usize = 256 << 10;

/// The heap a merge's column part holds at its height, beyond the values' bytes, for inputs of
/// `columns` (each part's, or None) over `live` output rows: the four write buffers, the
/// sequences' block statistics, the dictionary's input maps (4 bytes and a bit per input entry, 16
/// bytes per output entry) and the reference sort of `PLAIN` keyword inputs (24 bytes per
/// element), a rebuilt entry per input and two more, and a block of summaries.
pub(crate) fn merge_column_needs(columns: &[Option<&ColumnData>], live: usize) -> usize {
    let elements: usize = columns.iter().flatten().map(|c| match &c.code {
        Some(k) if c.spec.multi => k.elems.n,
        _ if c.spec.multi => (0..c.rows).map(|r| c.width(r)).sum(),
        _ => c.rows,
    }).sum();
    // the output's block statistics, and each input's block headers (read once, while read)
    let stats = (live / 64 + elements / 64 + 4) * 2 * std::mem::size_of::<Stat>() + (columns.iter().flatten().map(|c| c.rows).sum::<usize>() / 64 + elements / 64 + 2 * columns.len()) * std::mem::size_of::<Head>();
    let dict = if columns.iter().flatten().any(|c| c.spec.kind == ColumnKind::Keyword) {
        let entries: usize = columns.iter().flatten().map(|c| c.code.as_ref().and_then(|k| k.dict).map_or(0, |d| d.n)).sum();
        let plain: usize = columns.iter().flatten().filter(|c| c.code.is_none()).map(|c| if c.spec.multi { (0..c.rows).map(|r| c.width(r)).sum() } else { c.rows }).sum();
        // a rebuilt head entry per input, and the entry before while the dictionary is written
        entries * 5 + (entries + plain) * 16 + plain * 24 + (columns.len() + 2) * BIG_ENTRY
    } else {
        0
    };
    // a row is read whole: its elements' values (keywords borrowed, or rebuilt: each front-coded
    // entry is at most `BIG_ENTRY`, and no row decodes past its column's bytes)
    let widest = columns.iter().flatten().filter(|c| c.spec.multi).map(|c| (0..c.rows).map(|r| c.width(r)).max().unwrap_or(0)).max().unwrap_or(1);
    4 * MERGE_BUFFER + stats + dict + 64 * 64 + 2 * widest * std::mem::size_of::<Value>()
}

/// Column `spec` of a merge: output row `i` is row `rows[i].2` of part `rows[i].1`, whose column
/// is `inputs[part]` (None: a part built before the column existed, NULL). Values are read in
/// place from the parts and written through buffers into files under `dir` (named from `name`),
/// or into memory without one; a keyword dictionary is merged from the inputs' (a `PLAIN` input's
/// keywords sorted by reference). The output equals a fresh build of the same rows.
pub(crate) fn merge_column(spec: &ColumnSpec, impure: bool, inputs: &[Option<&ColumnData>], rows: &[(u32, u32, u32)], dir: Option<&std::sync::Arc<crate::seg::TempDir>>, name: &str) -> io::Result<Out> {
    merge_column_with(spec, impure, inputs, rows, dir, name, false, &mut |_| false)
}

/// Rows of a column merge between two calls of a prepared merge's tick (R7).
pub(crate) const COLUMN_TICK: usize = 1 << 16;

/// A keyword column's dictionary feed in a merge: each part's live keywords in order, merged.
enum Feed {
    Dict { live: Vec<u64>, remap: Vec<u32> },
    Plain { refs: Vec<(u32, u32, u32, u64, u32)> }, // (row, element, code, offset, length)
    Absent,
}

/// The most bytes one input's rebuilt dictionary entry takes (C20): an entry is its block's first
/// one extended by suffixes inside the block, and no rebuilt one passes `BIG_ENTRY`. 0 for an
/// input without a dictionary (its keywords are borrowed in place). Always inlined (`Blk::codes`).
#[inline(always)]
pub(crate) fn rebuilt_entry_bound(c: &ColumnData) -> usize {
    let Some(d) = c.code.as_ref().and_then(|k| k.dict) else { return 0 };
    let blocks = d.n.div_ceil(16);
    let at = |blk: usize| word(&c.vals, d.index + 8 * blk).map_or(0, |w| w as usize);
    (0..blocks).map(|blk| if blk + 1 < blocks { at(blk + 1) } else { d.end - d.entries }.saturating_sub(at(blk))).max().unwrap_or(0).min(BIG_ENTRY)
}

/// What a numeric column's summary may keep owned of wide numerics (F8): its two kept values, a
/// range's two bounds each, at most `MAX_WIDE_BYTES` apiece and never past the values section.
fn wide_kept(kind: &ColumnKind, vals: usize) -> usize {
    let wide = |k: &ColumnKind| matches!(k, ColumnKind::NumericAny | ColumnKind::Numeric { .. });
    let n = match kind {
        k if wide(k) => 2,
        ColumnKind::Range(k) if wide(k) => 4,
        _ => return 0,
    };
    (n * (crate::value::MAX_WIDE_BYTES + 4)).min(n * vals)
}

/// R14 class E7 for one column of a prepared merge (C20): the most `merge_column_with` in exact
/// mode allocates for these inputs, whose rows `live(s, r)` says are kept, over `live` output
/// rows. Every term is a site of that function: the four write buffers; the two plans' block
/// statistics and the array NULL bitmap, at the live elements and rows; for a keyword column the
/// feeds, each dictionary input's live bits and code map, the `PLAIN` inputs' references and the
/// merged entries (reserved exactly, sorted in place), the merge's heads and the dictionary's
/// index; and the widest live row decoded whole, each range element in its own box (G5), with its
/// rebuilt keywords (at most the largest input's values section, `elements_of`), the summary's two
/// kept values and the entries rebuilt around them. Apart from that, as the second number: what the
/// inputs keep once they are read (`heads_left`), since every column's stays.
pub(crate) fn merge_column_bound(spec: &ColumnSpec, inputs: &[Option<&ColumnData>], live: usize, kept: &dyn Fn(usize, usize) -> bool, tick: &mut dyn FnMut(usize) -> bool) -> io::Result<(u64, u64)> {
    let keyword = spec.kind == ColumnKind::Keyword;
    let (mut elements, mut plain, mut widest, mut left) = (0usize, 0usize, 0usize, 0u64);
    for (s, c) in inputs.iter().enumerate() {
        let Some(c) = c else { continue };
        let before = elements;
        let is_plain = keyword && c.code.as_ref().and_then(|k| k.dict).is_none();
        for r in 0..c.rows {
            if r % COLUMN_TICK == 0 && tick(COLUMN_TICK.min(c.rows - r)) {
                return Err(crate::interrupted());
            }
            #[cfg(feature = "oracle")]
            crate::oracle::column_row();
            if !kept(s, r) {
                continue;
            }
            let w = c.width(r);
            elements += w;
            widest = widest.max(w);
            if is_plain {
                plain += w;
            }
        }
        left += c.heads_left(elements > before);
    }
    let elements = if spec.multi { elements } else { live };
    let widest = if spec.multi { widest } else { 1 };
    // the negative control of C20 leaves out only this term (`bitbm25::negative`)
    let payload = if crate::kept("E7 payload") { inputs.iter().flatten().map(|c| rebuilt_entry_bound(c)).max().unwrap_or(0) } else { 0 };
    let vals = inputs.iter().flatten().map(|c| c.vals.len()).max().unwrap_or(0);
    let n = inputs.len();
    let stat = std::mem::size_of::<Stat>();
    // a decoded range is boxed (`Value::Range`): one box an element of the widest row (G5)
    let element = std::mem::size_of::<Value>() + if matches!(spec.kind, ColumnKind::Range(_)) { std::mem::size_of::<crate::RangeValue>() } else { 0 };
    let mut b = 4 * (MERGE_BUFFER + std::mem::size_of::<FileSink>() + 256) // the four sinks and their paths
        + (elements.div_ceil(64) + (live + 1).div_ceil(64) + 2) * stat // the plans
        + 8 * live.div_ceil(64) // an array's NULL rows
        + widest * element + (widest * payload).min(vals) + 4 * payload // a row, its summary
        + wide_kept(&spec.kind, vals); // the summary's kept wide numerics, owned (F8)
    if keyword {
        let dict: usize = inputs.iter().flatten().filter_map(|c| c.code.as_ref().and_then(|k| k.dict)).map(|d| 8 * d.n.div_ceil(64) + 4 * d.n).sum();
        let entries: usize = inputs.iter().flatten().filter_map(|c| c.code.as_ref().and_then(|k| k.dict)).map(|d| d.n).sum::<usize>() + plain;
        b += n * std::mem::size_of::<Feed>() + dict + plain * std::mem::size_of::<(u32, u32, u32, u64, u32)>() + entries * std::mem::size_of::<(u32, u64, u32)>()
            + n * (8 + std::mem::size_of::<Option<Cow<[u8]>>>()) + 8 * entries.div_ceil(16) // the merge's cursors and heads, the index
            + (n + 8) * payload; // the heads' and the dictionary's rebuilt entries
    }
    Ok((b as u64, left))
}

/// `merge_column`, in exact mode for a prepared merge (R14 E7): the `PLAIN` inputs' references
/// counted first and reserved exactly, sorted in place, the merged entries reserved at their most,
/// and the plans' statistics reserved (`encode_with`), so nothing grows; `tick` told of every
/// `COLUMN_TICK` rows or entries of each pass first (R7). W0's merge calls it not exact.
#[allow(clippy::too_many_arguments)]
pub(crate) fn merge_column_with(spec: &ColumnSpec, impure: bool, inputs: &[Option<&ColumnData>], rows: &[(u32, u32, u32)], dir: Option<&std::sync::Arc<crate::seg::TempDir>>, name: &str, exact: bool, tick: &mut dyn FnMut(usize) -> bool) -> io::Result<Out> {
    struct Merged<'a> {
        inputs: &'a [Option<&'a ColumnData>],
        rows: &'a [(u32, u32, u32)],
    }
    impl Source for Merged<'_> {
        fn len(&self) -> usize {
            self.rows.len()
        }
        fn get(&self, i: usize) -> Value<'_> {
            let (_, s, r) = self.rows[i];
            self.inputs[s as usize].map_or(Value::Null, |c| c.value_ref(r as usize))
        }
    }
    let src = Merged { inputs, rows };
    let corrupt = || invalid("a merge input's keyword column is corrupt");
    let keyword = spec.kind == ColumnKind::Keyword;
    let dict_of = |c: &ColumnData| c.code.as_ref().and_then(|k| k.dict);
    let mut feeds: Vec<Feed> = inputs
        .iter()
        .map(|c| match c.map(dict_of) {
            _ if !keyword => Feed::Absent,
            Some(Some(d)) => Feed::Dict { live: vec![0; d.n.div_ceil(64)], remap: vec![u32::MAX; d.n] },
            Some(None) => Feed::Plain { refs: Vec::new() },
            None => Feed::Absent,
        })
        .collect();
    if exact && keyword {
        // the references each PLAIN input takes, counted first and reserved exactly
        let mut count = vec![0usize; feeds.len()];
        for (k, &(_, s, r)) in rows.iter().enumerate() {
            if k % COLUMN_TICK == 0 && tick(COLUMN_TICK.min(rows.len() - k)) {
                return Err(crate::interrupted());
            }
            if let (Some(c), Feed::Plain { .. }) = (inputs[s as usize], &feeds[s as usize]) {
                count[s as usize] += c.width(r as usize);
            }
        }
        for (feed, n) in feeds.iter_mut().zip(count) {
            if let Feed::Plain { refs } = feed {
                refs.reserve_exact(n);
            }
        }
    }
    // an input's dictionary is trusted only once each entry decodes and they strictly ascend
    if keyword {
        for c in inputs.iter().flatten() {
            if let Some(d) = dict_of(c) {
                let mut prev: Option<Cow<[u8]>> = None;
                for i in 0..d.n {
                    if i % COLUMN_TICK == 0 && tick(COLUMN_TICK.min(d.n - i)) {
                        return Err(crate::interrupted());
                    }
                    let e = d.entry(&c.vals, i).ok_or_else(corrupt)?;
                    if prev.as_ref().is_some_and(|p| *p >= e) {
                        return Err(corrupt());
                    }
                    prev = Some(e);
                }
            }
        }
    }
    fn plain_bytes(c: &ColumnData, off: u64, len: u32) -> &[u8] {
        c.vals.get(off as usize..off as usize + len as usize).unwrap_or(&[])
    }
    let mut entries: Vec<(u32, u64, u32)> = Vec::new(); // (part, entry, u32::MAX) or (part, offset, length)
    if exact && keyword {
        let most = feeds.iter().map(|f| match f {
            Feed::Dict { remap, .. } => remap.len(),
            Feed::Plain { refs } => refs.capacity(),
            Feed::Absent => 0,
        });
        entries.reserve_exact(most.sum());
    }
    if keyword {
        for (k, &(_, s, r)) in rows.iter().enumerate() {
            if k % COLUMN_TICK == 0 && tick(COLUMN_TICK.min(rows.len() - k)) {
                return Err(crate::interrupted());
            }
            let (Some(c), feed) = (inputs[s as usize], &mut feeds[s as usize]) else { continue };
            match feed {
                Feed::Dict { live, .. } => {
                    for j in 0..c.width(r as usize) {
                        if let Some(k) = c.input_code(r as usize, j) {
                            if k as usize >= live.len() * 64 || k as usize >= dict_of(c).map_or(0, |d| d.n) {
                                return Err(corrupt());
                            }
                            live[k as usize / 64] |= 1 << (k % 64);
                        }
                    }
                }
                Feed::Plain { refs } => c.plain_keywords(r as usize, &mut |j, off, len| refs.push((r, j as u32, 0, off as u64, len as u32))),
                Feed::Absent => {}
            }
        }
        for (s, feed) in feeds.iter_mut().enumerate() {
            if let (Feed::Plain { refs }, Some(c)) = (feed, inputs[s]) {
                if exact {
                    // in place: equal keywords get one code whichever comes first, so the order
                    // among them (here by row and element) changes nothing written
                    refs.sort_unstable_by(|a, b| plain_bytes(c, a.3, a.4).cmp(plain_bytes(c, b.3, b.4)).then((a.0, a.1).cmp(&(b.0, b.1))));
                } else {
                    refs.sort_by(|a, b| plain_bytes(c, a.3, a.4).cmp(plain_bytes(c, b.3, b.4)));
                }
            }
        }
        // the k-way merge: each feed's next keyword, the least taken, every equal one coded alike
        let mut at = vec![0usize; feeds.len()];
        let head = |s: usize, at: usize, feeds: &[Feed]| -> io::Result<Option<Cow<[u8]>>> {
            let Some(c) = inputs[s] else { return Ok(None) };
            Ok(match &feeds[s] {
                Feed::Dict { .. } if at < dict_of(c).map_or(0, |d| d.n) => Some(dict_of(c).and_then(|d| d.entry(&c.vals, at)).ok_or_else(corrupt)?),
                Feed::Plain { refs } => refs.get(at).map(|r| Cow::Borrowed(plain_bytes(c, r.3, r.4))),
                _ => None,
            })
        };
        let skip_dead = |s: usize, at: &mut usize, feeds: &[Feed]| {
            if let (Feed::Dict { live, .. }, Some(d)) = (&feeds[s], inputs[s].and_then(dict_of)) {
                while *at < d.n && live[*at / 64] >> (*at % 64) & 1 == 0 {
                    *at += 1;
                }
            }
        };
        loop {
            if entries.len() % COLUMN_TICK == 0 && tick(COLUMN_TICK) {
                return Err(crate::interrupted());
            }
            for s in 0..feeds.len() {
                skip_dead(s, &mut at[s], &feeds);
            }
            let heads = (0..feeds.len()).map(|s| head(s, at[s], &feeds)).collect::<io::Result<Vec<_>>>()?;
            let Some(least) = heads.iter().flatten().min().cloned() else { break };
            let code = entries.len() as u32;
            let mut first = None;
            for s in 0..feeds.len() {
                while head(s, at[s], &feeds)?.as_deref() == Some(&least) {
                    match &mut feeds[s] {
                        Feed::Dict { remap, .. } => {
                            remap[at[s]] = code;
                            first.get_or_insert((s as u32, at[s] as u64, u32::MAX));
                        }
                        Feed::Plain { refs } => {
                            refs[at[s]].2 = code;
                            first.get_or_insert((s as u32, refs[at[s]].3, refs[at[s]].4));
                        }
                        Feed::Absent => {}
                    }
                    at[s] += 1;
                    skip_dead(s, &mut at[s], &feeds);
                }
            }
            entries.push(first.expect("the least head is some feed's"));
        }
        for feed in &mut feeds {
            if let Feed::Plain { refs } = feed {
                refs.sort_unstable_by_key(|r| (r.0, r.1));
            }
        }
    }
    let entry = |k: usize| -> io::Result<Cow<[u8]>> {
        let (s, a, b) = entries[k];
        let c = inputs[s as usize].ok_or_else(corrupt)?;
        if b == u32::MAX {
            dict_of(c).and_then(|d| d.entry(&c.vals, a as usize)).ok_or_else(corrupt)
        } else {
            Ok(Cow::Borrowed(plain_bytes(c, a, b)))
        }
    };
    // a live keyword without a code is corrupt input: encode refuses a missing code
    let code = |i: usize, j: usize, _: &[u8]| -> Option<u64> {
        let (_, s, r) = rows[i];
        let c = inputs[s as usize]?;
        match &feeds[s as usize] {
            Feed::Dict { remap, .. } => remap.get(c.input_code(r as usize, j)? as usize).filter(|&&x| x != u32::MAX).map(|&x| x as u64),
            Feed::Plain { refs } => refs.binary_search_by_key(&(r, j as u32), |x| (x.0, x.1)).ok().map(|at| refs[at].2 as u64),
            Feed::Absent => None,
        }
    };
    let (body, index) = if keyword { write_dict(entries.len(), &entry, None)? } else { (0, Vec::new()) };
    let write = |w: &mut dyn Write| write_planned_dict(entries.len(), body, &index, &entry, w);
    let plan = keyword.then(|| DictPlan { len: dict_len(entries.len(), body), write: &write, code: &code });
    match dir {
        None => {
            let mut secs: [Vec<u8>; 4] = Default::default();
            let [a, b, c, d] = &mut secs;
            let tags = encode(spec, &src, plan.as_ref(), Pick::Smallest, [a, b, c, d])?;
            Ok(Out::Mem(ColumnData::from_sections(spec.clone(), impure, tags, secs, rows.len())?))
        }
        Some(dir) => {
            // each path at its exact length: a prepared merge keeps four per column (R14 E7)
            let path = |k: usize| {
                let tail = format!("{name}.{k}");
                let mut p = std::path::PathBuf::with_capacity(dir.0.as_os_str().len() + 1 + tail.len());
                p.push(&dir.0);
                p.push(&tail);
                p
            };
            let paths: Vec<std::path::PathBuf> = (0..4).map(path).collect();
            let mut sinks = paths.iter().map(|p| Ok(FileSink { w: io::BufWriter::with_capacity(MERGE_BUFFER, crate::seg::scratch_file(p, Some(&dir.1))?), len: 0, crc: crc32fast::Hasher::new() })).collect::<io::Result<Vec<_>>>()?;
            let [a, b, c, d] = &mut sinks[..] else { unreachable!("four sections") };
            let hint = exact.then(|| (if spec.multi { rows.iter().map(|&(_, s, r)| inputs[s as usize].map_or(0, |c| c.width(r as usize))).sum() } else { rows.len() }, rows.len() + 1));
            let tags = encode_with(spec, &src, plan.as_ref(), Pick::Smallest, [a, b, c, d], hint, tick)?;
            let mut files = Vec::with_capacity(4);
            for (sink, path) in sinks.into_iter().zip(paths) {
                let FileSink { mut w, len, crc } = sink;
                w.flush()?;
                files.push((path, len, crc.finalize()));
            }
            Ok(Out::File { spec: spec.clone(), impure, tags, files: files.try_into().map_err(|_| invalid("four sections"))?, _dir: dir.clone() })
        }
    }
}

/// The column as an encoder's source: what `check_deep` encodes again, read in place.
impl Source for ColumnData {
    fn len(&self) -> usize {
        self.rows
    }
    fn get(&self, i: usize) -> Value<'_> {
        self.value_ref(i)
    }
}

/// Refuses a schema with a column no segment could be read back with: a range of ranges.
pub(crate) fn check_kinds(columns: &[ColumnSpec]) -> io::Result<()> {
    let unreadable = |k: &ColumnKind| matches!(k, ColumnKind::Range(inner) if matches!(**inner, ColumnKind::Range(_)));
    match columns.iter().position(|c| unreadable(&c.kind)) {
        Some(i) => Err(crate::refuse("column-kind-unsupported", format!("column {i} is {:?}: a range of ranges", columns[i].kind))),
        None => Ok(()),
    }
}

/// Refuses a value that doesn't fit its column.
pub(crate) fn check_value(col: usize, spec: &ColumnSpec, v: &Value) -> io::Result<()> {
    if fits(spec, v) {
        Ok(())
    } else {
        Err(crate::refuse("value-out-of-range", format!("column {col} is {:?}{}; {v:?} doesn't fit it", spec.kind, if spec.multi { "[]" } else { "" })))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use crate::oracle::{random_rows, Row};
    use crate::seg::Index;
    use crate::{AllVisible, Analyzer, BuildOptions, Builder, ColumnKind as K, ColumnSpec, FieldSpec, Part, Schema, SchemaId, Segment, TextValue, Value};

    fn schema() -> Schema {
        let kinds = [K::Int, K::Float, K::Numeric { scale: 3 }, K::Bool, K::Uuid, K::Date, K::Timestamp, K::TimestampTz, K::Keyword, K::Range(Box::new(K::Int)), K::Range(Box::new(K::Numeric { scale: 3 }))];
        let mut cols: Vec<ColumnSpec> = kinds.iter().map(|k| ColumnSpec::new(k.clone(), false)).collect();
        cols.extend(kinds.iter().take(9).map(|k| ColumnSpec::new(k.clone(), true)));
        Schema::new(SchemaId::default(), vec![FieldSpec::new(Analyzer::whitespace())], cols)
    }

    fn build(s: &Schema, rows: &[Row]) -> Segment {
        let mut o = BuildOptions::default();
        o.schema = Some(s.clone());
        let mut b = Builder::new(o).unwrap();
        for r in rows {
            let t: Vec<&str> = r.texts[0].as_ref().map_or_else(Vec::new, |t| t.iter().map(String::as_str).collect());
            b.add_row(r.id, &[r.texts[0].as_ref().map(|_| TextValue::Many(&t))], &r.values).unwrap();
        }
        b.finish().unwrap()
    }

    fn bytes(v: &Value) -> Vec<u8> {
        let mut b = Vec::new();
        v.encode(&mut b);
        b
    }

    /// (id, each column's value as bytes), by id.
    fn values(idx: &Index) -> Vec<(u64, Vec<Vec<u8>>)> {
        let mut out: Vec<_> = (0..idx.rows()).map(|r| (idx.id(r), idx.columns.iter().map(|c| bytes(&c.value(r))).collect())).collect();
        out.sort();
        out
    }

    fn want(rows: &[Row]) -> Vec<(u64, Vec<Vec<u8>>)> {
        let mut out: Vec<_> = rows.iter().map(|r| (r.id, r.values.iter().map(bytes).collect())).collect();
        out.sort();
        out
    }

    #[test]
    fn round_trip() {
        let s = schema();
        let rows = random_rows(41, &s, 3_000);
        let seg = build(&s, &rows);
        assert_eq!(values(seg.index()), want(&rows));
        let mut b = Vec::new();
        seg.index().write_to(&mut b).unwrap();
        let words: Vec<u64> = b.chunks(8).map(|c| u64::from_le_bytes(c.try_into().unwrap())).collect();
        struct W(Vec<u64>);
        impl AsRef<[u8]> for W {
            fn as_ref(&self) -> &[u8] {
                crate::as_bytes(&self.0)
            }
        }
        let again = Segment::from_bytes(Arc::new(W(words))).unwrap();
        again.verify().unwrap();
        assert_eq!(values(again.index()), want(&rows));
        assert_eq!(again.info().columns, s.columns.len() as u16);
        // a value of the wrong kind is refused, and nothing is added
        let mut o = BuildOptions::default();
        o.schema = Some(s.clone());
        let mut bad = Builder::new(o).unwrap();
        assert!(bad.add_row(1, &[None], &[Value::Float(1.0)]).is_err());
        assert!(bad.add_row(1, &[None], &[Value::Int(1), Value::Float(1.0), Value::Numeric(crate::Decimal::Finite { digits: 1, scale: 2 })]).is_err());
        assert_eq!(bad.rows(), 0);
    }

    /// A column of `rows` rows from raw section bytes, or the error opening or checking it gives;
    /// reading every row's value and every block's summary must not panic either way.
    fn raw(rows: usize, offs: Vec<u64>, vals: Vec<u8>, sum_offs: Vec<u64>, sums: Vec<u8>) -> std::io::Result<()> {
        let spec = ColumnSpec::new(K::Int, true);
        let c = super::ColumnData::open(spec, false, [super::PLAIN; 4], offs.into(), Vec::new().into(), vals.into(), sum_offs.into(), sums.into(), rows)?;
        let read = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            (0..rows).for_each(|r| drop(c.value(r)));
            (0..rows.div_ceil(64) as u32).for_each(|b| drop(c.summary(b)));
        }));
        assert!(read.is_ok(), "reading a corrupt column panicked");
        c.check()
    }

    fn good_sum() -> Vec<u8> {
        let mut s = vec![0u8, 0];
        Value::Int(1).encode(&mut s);
        Value::Int(2).encode(&mut s);
        s
    }

    #[test]
    fn corrupt_columns_are_errors() {
        use std::io::ErrorKind::InvalidData;
        let int = |v: i64| {
            let mut b = Vec::new();
            Value::Multi(vec![Value::Int(v)].into()).encode(&mut b);
            b
        };
        let one = int(1);
        let s = good_sum();
        assert!(raw(1, vec![0, one.len() as u64], one.clone(), vec![0, s.len() as u64], s.clone()).is_ok());
        let kind = |r: std::io::Result<()>| r.err().map(|e| e.kind());
        // nested arrays, far deeper than any column holds
        let mut deep = Vec::new();
        for _ in 0..100_000 {
            deep.extend([13u8, 1, 0, 0, 0]);
        }
        deep.push(0);
        assert_eq!(kind(raw(1, vec![0, deep.len() as u64], deep, vec![0, s.len() as u64], s.clone())), Some(InvalidData));
        // a value of another kind than the column's (a keyword in an int array column)
        let mut kw = Vec::new();
        Value::Multi(vec![Value::Keyword(b"x".as_slice().into())].into()).encode(&mut kw);
        assert_eq!(kind(raw(1, vec![0, kw.len() as u64], kw, vec![0, s.len() as u64], s.clone())), Some(InvalidData));
        // an array that claims more elements than there are bytes
        let huge = vec![13u8, 0xff, 0xff, 0xff, 0xff];
        assert_eq!(kind(raw(1, vec![0, 5], huge, vec![0, s.len() as u64], s.clone())), Some(InvalidData));
        // summaries: too short, a value missing, a value too many
        assert_eq!(kind(raw(1, vec![0, one.len() as u64], one.clone(), vec![0, 1], vec![0])), Some(InvalidData));
        let missing = s[..s.len() - 9].to_vec();
        assert_eq!(kind(raw(1, vec![0, one.len() as u64], one.clone(), vec![0, missing.len() as u64], missing)), Some(InvalidData));
        let mut extra = s.clone();
        Value::Int(3).encode(&mut extra);
        assert_eq!(kind(raw(1, vec![0, one.len() as u64], one.clone(), vec![0, extra.len() as u64], extra)), Some(InvalidData));
        // offsets that go backwards, or leave a row empty
        let two = [int(1), int(2)].concat();
        assert_eq!(kind(raw(2, vec![0, 12, 10], two.clone(), vec![0, s.len() as u64], s.clone())), Some(InvalidData));
        assert_eq!(kind(raw(2, vec![0, 0, 10], two.clone(), vec![0, s.len() as u64], s.clone())), Some(InvalidData));
    }

    /// A column built under `tag` (a scalar number column builders keep PLAIN, packed here).
    fn build_tagged(spec: &ColumnSpec, values: &[Value<'static>], tag: u16) -> super::ColumnData {
        let (tags, secs) = super::ColumnBuild::of(spec.clone(), values).sections(None, super::Pick::Tag(tag)).unwrap();
        super::ColumnData::from_sections(spec.clone(), false, tags, secs, values.len()).unwrap()
    }

    fn kw(x: &[u8]) -> Value<'static> {
        Value::Keyword(std::borrow::Cow::Owned(x.to_vec()))
    }

    fn arr(els: Vec<Value<'static>>) -> Value<'static> {
        Value::Multi(els.into())
    }

    /// A filter's constants are looked up among a column's codes once a segment, however many blocks
    /// ask, beside a leaf (`count_with`) and alone in a tree.
    #[test]
    fn a_filters_constants_are_placed_once_a_segment() {
        use crate::{CmpOp, Filter, Pred, Query, Search, Weighting};
        let segment = |from: u64| {
            let mut o = BuildOptions::default();
            o.schema = Some(Schema::new(SchemaId::default(), vec![FieldSpec::new(Analyzer::whitespace())], vec![ColumnSpec::new(K::Keyword, false)]));
            let mut b = Builder::new(o).unwrap();
            for i in from..from + 6_400 {
                // every block holds values on both sides of the constants, so its summary settles nothing
                b.add_row(i, &[Some(TextValue::One("x"))], &[kw(format!("k{:03}", i * 7 % 500).as_bytes())]).unwrap();
            }
            Part::new(b.finish().unwrap(), None)
        };
        let parts = vec![segment(0), segment(10_000)];
        let k = |n: u32| kw(format!("k{n:03}").as_bytes());
        for f in [
            Filter::Cmp { col: 0, op: CmpOp::Lt, value: k(250) },
            Filter::Cmp { col: 0, op: CmpOp::Eq, value: k(250) },
            Filter::In { col: 0, values: vec![k(100), k(400)] },
            Filter::Prefix { col: 0, prefix: b"k2".to_vec() },
        ] {
            let leaf = Pred::Leaf { field: 0, query: Query::Term("x".into()), weight: Weighting::Bm25 };
            for p in [Pred::And(vec![leaf, Pred::Filter(f.clone())]), Pred::Filter(f.clone())] {
                let search = Search::new(parts.clone(), p.clone()).unwrap();
                super::PLACED.set(0);
                assert!(search.count(&mut AllVisible).unwrap() > 0, "{p:?}");
                assert_eq!(super::PLACED.get(), 2, "once for each of two segments of 100 blocks: {p:?}");
            }
        }
    }

    /// `Ints` says of each row what the comparison says of its integer, at both ends of their range, for
    /// any of a block's rows. There is one only for 8-byte integers kept as they are, none of them NULL.
    #[test]
    fn ints_are_the_comparison() {
        use crate::{CmpOp, Filter};
        const EDGE: [i64; 9] = [i64::MIN, i64::MIN + 1, -7, -1, 0, 1, 7, i64::MAX - 1, i64::MAX];
        const OPS: [CmpOp; 6] = [CmpOp::Eq, CmpOp::Ne, CmpOp::Lt, CmpOp::Le, CmpOp::Gt, CmpOp::Ge];
        let holds = |op: CmpOp, x: i64, c: i64| match op {
            CmpOp::Eq => x == c,
            CmpOp::Ne => x != c,
            CmpOp::Lt => x < c,
            CmpOp::Le => x <= c,
            CmpOp::Gt => x > c,
            CmpOp::Ge => x >= c,
        };
        let build = |kind: K, values: &[Value<'static>]| super::ColumnData::build(ColumnSpec::new(kind, false), false, values);
        let cmp = |op, value| Filter::Cmp { col: 0, op, value };
        let rows: Vec<i64> = (0..100).map(|i| EDGE[i * 5 % 9]).collect(); // two blocks, the second cut short
        for (kind, of) in [(K::Int, Value::Int as fn(i64) -> Value<'static>), (K::Timestamp, Value::Time), (K::TimestampTz, Value::Time)] {
            let mut col = build(kind, &rows.iter().map(|&x| of(x)).collect::<Vec<_>>());
            for op in OPS {
                for c in EDGE {
                    let f = cmp(op, of(c));
                    let ints = col.ints(&f).unwrap();
                    for (b, all) in [(0u32, !0u64), (1, (1 << 36) - 1)] {
                        let want = (0..64).filter(|r| all >> r & 1 == 1 && holds(op, rows[b as usize * 64 + r], c)).fold(0u64, |m, r| m | 1 << r);
                        for among in [all, 0, 1, 0x8000_0000_0000_0001 & all, 0x0f0f_0f0f_0f0f_0f0f & all] {
                            assert_eq!(ints.passing(b, among), Some(want & among), "{op:?} {c} in block {b} among {among:x}");
                        }
                    }
                    assert_eq!(ints.passing(1, 1 << 36), None, "a row past the last");
                }
            }
            // a tag that isn't the column's: the row by row reading decides (`number`: NULL)
            let mut vals = col.vals.to_vec();
            vals[3 * 9] = 0;
            col.vals = vals.into();
            let f = cmp(CmpOp::Ge, of(i64::MIN));
            assert_eq!((col.ints(&f).unwrap().passing(0, 0b0111), col.ints(&f).unwrap().passing(0, 0b1111)), (Some(0b0111), None));
        }
        let ints = |kind: K, values: &[Value<'static>], f: &Filter| build(kind, values).ints(f).is_some();
        let one = [Value::Int(1), Value::Int(2)];
        assert!(ints(K::Int, &one, &cmp(CmpOp::Eq, Value::Int(1))));
        assert!(!ints(K::Int, &[Value::Int(1), Value::Null], &cmp(CmpOp::Eq, Value::Int(1))), "a NULL");
        assert!(!ints(K::Int, &one, &cmp(CmpOp::Eq, Value::Null)) && !ints(K::Int, &one, &cmp(CmpOp::Eq, Value::Float(1.0))), "another kind of constant");
        assert!(!ints(K::Int, &one, &Filter::IsNull(0)) && !ints(K::Float, &[Value::Float(1.0)], &cmp(CmpOp::Eq, Value::Float(1.0))));
        assert!(build_tagged(&ColumnSpec::new(K::Int, false), &(0..200).map(Value::Int).collect::<Vec<_>>(), super::PACKED).ints(&cmp(CmpOp::Eq, Value::Int(1))).is_none(), "codes");
    }

    /// Whole searches over two integer columns without NULLs in two segments: a comparison beside a word
    /// that is in all of a block's rows, in some and in at most two, under a NOT, and beside one with the
    /// other column, counted and ranked; and alone, counted.
    #[test]
    fn integer_filters_find_their_rows() {
        use crate::{CmpOp, Filter, Pred, Query, Search, Weighting};
        let x = |i: u64| (i.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 40) as i64 % 50 - 25;
        let y = |i: u64| (i.wrapping_mul(0xD1B5_4A32_D192_ED03) >> 40) as i64 % 50 - 25;
        for (kind, of) in [(K::Int, Value::Int as fn(i64) -> Value<'static>), (K::Timestamp, Value::Time)] {
            let mut o = BuildOptions::default();
            o.schema = Some(Schema::new(SchemaId::default(), vec![FieldSpec::new(Analyzer::whitespace())], vec![ColumnSpec::new(kind, false), ColumnSpec::new(K::Int, false)]));
            let segment = |rows: std::ops::Range<u64>| {
                let mut b = Builder::new(o.clone()).unwrap();
                for i in rows {
                    let text = format!("all{}{}{}", if i % 5 == 0 { " some" } else { "" }, if i % 97 == 0 { " rare" } else { "" }, " pad".repeat(i as usize % 7));
                    b.add_row(i, &[Some(TextValue::One(&text))], &[of(x(i)), Value::Int(y(i))]).unwrap();
                }
                Part::new(b.finish().unwrap(), None)
            };
            let parts = vec![segment(0..1_300), segment(1_300..2_000)];
            for (op, holds) in [
                (CmpOp::Eq, (|x, c| x == c) as fn(i64, i64) -> bool),
                (CmpOp::Ne, |x, c| x != c),
                (CmpOp::Lt, |x, c| x < c),
                (CmpOp::Le, |x, c| x <= c),
                (CmpOp::Gt, |x, c| x > c),
                (CmpOp::Ge, |x, c| x >= c),
            ] {
                for c in [-26, -25, 0, 3, 24, 25] {
                    let f = Pred::Filter(Filter::Cmp { col: 0, op, value: of(c) });
                    let found = |p: Pred, want: &dyn Fn(u64) -> bool, what: &str| {
                        let want: Vec<u64> = (0..2_000).filter(|&i| want(i)).collect();
                        let s = Search::new(parts.clone(), p).unwrap();
                        assert_eq!(s.count(&mut AllVisible).unwrap(), want.len() as u64, "{what} {op:?} {c}");
                        let mut top: Vec<u64> = s.top_k(3_000).unwrap().iter().map(|t| t.0).collect();
                        top.sort_unstable();
                        assert_eq!(top, want, "{what} {op:?} {c}, ranked");
                    };
                    for (word, every) in [("all", 1), ("some", 5), ("rare", 97)] {
                        let leaf = || Pred::Leaf { field: 0, query: Query::Term(word.into()), weight: Weighting::Bm25 };
                        found(Pred::And(vec![leaf(), f.clone()]), &|i| i % every == 0 && holds(x(i), c), word);
                        found(Pred::And(vec![leaf(), Pred::Not(Box::new(f.clone()))]), &|i| i % every == 0 && !holds(x(i), c), word);
                        let other = Pred::Filter(Filter::Cmp { col: 1, op: CmpOp::Gt, value: Value::Int(-3) });
                        found(Pred::And(vec![leaf(), other, f.clone()]), &|i| i % every == 0 && holds(x(i), c) && y(i) > -3, word);
                    }
                    assert_eq!(Search::new(parts.clone(), f).unwrap().count(&mut AllVisible).unwrap(), (0..2_000).filter(|&i| holds(x(i), c)).count() as u64, "alone {op:?} {c}");
                }
            }
        }
    }

    /// A NULL's tag where the column has none, as only a damaged file has it: that row passes no
    /// comparison, and its block's other rows are still told apart, whether few of them are asked about or
    /// all.
    #[test]
    fn a_damaged_integer_fails_a_filter_alone() {
        use crate::{scan::SegFilters, CmpOp, Filter};
        let mut o = BuildOptions::default();
        o.schema = Some(Schema::new(SchemaId::default(), vec![FieldSpec::new(Analyzer::whitespace())], vec![ColumnSpec::new(K::Int, false)]));
        let mut b = Builder::new(o).unwrap();
        for i in 0..128 {
            b.add_row(i, &[Some(TextValue::One("x"))], &[Value::Int(i as i64)]).unwrap();
        }
        let mut idx = b.finish_index();
        let filters = [Filter::Cmp { col: 0, op: CmpOp::Lt, value: Value::Int(10) }];
        assert_eq!(SegFilters::new(&idx, &filters).all_true(&idx, 0, !0), 0x3ff);
        let mut vals = idx.columns[0].vals.to_vec();
        vals[3 * 9] = 0;
        idx.columns[0].vals = vals.into();
        let f = SegFilters::new(&idx, &filters);
        assert_eq!(f.all_true(&idx, 0, !0), 0x3ff & !(1 << 3), "all rows");
        assert_eq!(f.all_true(&idx, 0, 1 << 2 | 1 << 3 | 1 << 12), 1 << 2, "three rows");
        assert_eq!(f.all_true(&idx, 1, !0), 0);
    }

    /// Columns of edge values, each built encoded and `PLAIN`: equal values and summaries, the
    /// encoded one's tags as given, `check` and `check_deep` passing, written and read back.
    fn edge_columns() -> Vec<(ColumnSpec, Vec<Value<'static>>, u16)> {
        let n = |v: Option<i64>| v.map_or(Value::Null, Value::Int);
        let many = |f: &dyn Fn(usize) -> Value<'static>, k: usize| (0..k).map(f).collect::<Vec<_>>();
        let dec = |d: i128| Value::Numeric(crate::Decimal::Finite { digits: d, scale: 2 });
        vec![
            (ColumnSpec::new(K::Int, false), many(&|_| Value::Null, 130), super::PACKED), // all NULL
            (ColumnSpec::new(K::Int, false), many(&|i| n((i == 70).then_some(5)), 130), super::PACKED),
            (ColumnSpec::new(K::Int, false), many(&|i| n(Some(i as i64)), 1), super::PLAIN), // one row: the header outweighs it
            (ColumnSpec::new(K::Int, false), many(&|i| n(Some(7 + 0 * i as i64)), 200), super::PACKED), // width 0
            (ColumnSpec::new(K::Int, false), many(&|i| n(Some(if i % 2 == 0 { i64::MIN } else { i64::MAX })), 200), super::PACKED), // width 64
            (ColumnSpec::new(K::Int, false), many(&|i| n(if i % 7 == 0 { None } else { Some(i as i64 * 1000 - 50_000) }), 1000), super::PACKED),
            (ColumnSpec::new(K::Timestamp, false), many(&|i| Value::Time(i as i64 * 1_000_000 + 7), 500), super::PACKED),
            (ColumnSpec::new(K::Date, false), many(&|i| Value::Date([i32::MIN, i32::MAX, 0, -5][i % 4]), 300), super::PACKED),
            (ColumnSpec::new(K::Numeric { scale: 2 }, false), many(&|i| dec(i as i128 * 25 - 999), 400), super::PACKED),
            (ColumnSpec::new(K::Numeric { scale: 2 }, false), many(&|i| if i == 3 { Value::Numeric(crate::Decimal::NaN) } else { dec(i as i128) }, 400), super::PLAIN),
            (ColumnSpec::new(K::Numeric { scale: 2 }, false), many(&|i| dec(if i == 3 { 1 << 80 } else { i as i128 }), 400), super::PLAIN),
            (ColumnSpec::new(K::Float, false), many(&|i| Value::Float([-0.0, 0.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 1.5, -2.25][i % 7]), 300), super::FLOAT_PACKED),
            (ColumnSpec::new(K::Float, false), many(&|i| Value::Float(if i == 9 { f64::from_bits(0x7ff8_0000_0000_0001) } else { i as f64 }), 300), super::PLAIN),
            (ColumnSpec::new(K::Keyword, false), many(&|i| [kw(b""), kw(b"\xff"), kw(b"red"), Value::Null, kw(b"redder")][i % 5].clone(), 400), super::DICT),
            (ColumnSpec::new(K::Keyword, false), many(&|i| if i == 1 { kw(&vec![b'q'; 70 << 10]) } else { kw(&[b'q', (i % 9) as u8]) }, 100), super::DICT),
            (ColumnSpec::new(K::Int, true), many(&|i| [Value::Null, arr(vec![]), arr(vec![Value::Null]), arr(vec![Value::Int(3), Value::Null, Value::Int(-4)]), arr(vec![Value::Int(i as i64)])][i % 5].clone(), 600), super::PACKED),
            (ColumnSpec::new(K::Keyword, true), many(&|i| [Value::Null, arr(vec![]), arr(vec![kw(b"a"), Value::Null]), arr(vec![kw(b"b"), kw(b"a")])][i % 4].clone(), 600), super::DICT),
            (ColumnSpec::new(K::Int, true), many(&|_| arr(vec![]), 100), super::PACKED),
            (ColumnSpec::new(K::Bool, false), many(&|i| Value::Bool(i % 3 == 0), 100), super::PLAIN),
        ]
    }

    #[test]
    fn encodings_round_trip_edges() {
        for (spec, values, tag) in edge_columns() {
            // a scalar number column: builders keep it PLAIN (by speed); PACKED still reads
            let scalar_number = !spec.multi && super::coded_tag(&spec.kind) == Some(super::PACKED);
            if scalar_number {
                assert_eq!(super::ColumnData::build(spec.clone(), false, &values).tags()[1], super::PLAIN, "{spec:?}");
            }
            let enc = if scalar_number && tag == super::PACKED { build_tagged(&spec, &values, super::PACKED) } else { super::ColumnData::build(spec.clone(), false, &values) };
            super::force_plain_columns(true);
            let plain = super::ColumnData::build(spec.clone(), false, &values);
            super::force_plain_columns(false);
            assert_eq!(enc.tags()[1], tag, "{spec:?}");
            assert_eq!(plain.tags(), [super::PLAIN; 4]);
            if tag != super::PLAIN {
                let size = |c: &super::ColumnData| c.sections()[..2].iter().map(|s| s.len()).sum::<usize>();
                assert!(size(&enc) < size(&plain), "{spec:?}: {} vs {}", size(&enc), size(&plain));
            }
            for (r, v) in values.iter().enumerate() {
                assert_eq!(bytes(&enc.value(r)), bytes(v), "{spec:?} row {r}");
                assert_eq!(enc.is_null(r), *v == Value::Null);
            }
            // a block's codes unpacked at once (an aggregate's reads) read as each row does: every
            // row, and every third; rows past the column none
            for b in 0..values.len().div_ceil(64) {
                for want in [!0u64, 0x9249_2492_4924_9249] {
                    let mut out = [0u64; 64];
                    let ok = enc.block_codes(b as u32, want, &mut out);
                    assert_eq!(ok.is_some(), !spec.multi && (tag == super::FLOAT_PACKED || tag == super::PACKED), "{spec:?}");
                    let Some(ok) = ok else { continue };
                    for r in 0..64 {
                        match values.get(b * 64 + r).filter(|_| want >> r & 1 == 1) {
                            Some(v) => assert_eq!(bytes(&if ok >> r & 1 == 1 { enc.code_value(out[r]) } else { Value::Null }), bytes(v), "{spec:?} row {}", b * 64 + r),
                            None => assert_eq!(ok >> r & 1, 0, "{spec:?} block {b} row {r}"),
                        }
                    }
                }
            }
            for b in 0..values.len().div_ceil(64) as u32 {
                let (x, y) = (enc.summary(b), plain.summary(b));
                assert_eq!((x.nulls, x.flags, bytes(&x.min), bytes(&x.max)), (y.nulls, y.flags, bytes(&y.min), bytes(&y.max)));
            }
            enc.check().unwrap();
            enc.check_deep().unwrap();
            plain.check_deep().unwrap(); // a PLAIN column stays PLAIN under check_deep
        }
    }

    #[test]
    fn segments_carry_tags() {
        let s = Schema::new(SchemaId::default(), vec![FieldSpec::new(Analyzer::whitespace())], vec![ColumnSpec::new(K::Float, false), ColumnSpec::new(K::Keyword, true)]);
        let rows: Vec<Row> = (0..3000u64).map(|i| Row { id: i, texts: vec![Some(vec!["x".into()])], values: vec![Value::Float(i as f64 * 0.5), arr(vec![kw(&[b'a' + (i % 5) as u8])])], excluded: false }).collect();
        let seg = build(&s, &rows);
        let mut b = Vec::new();
        seg.index().write_to(&mut b).unwrap();
        let words: Vec<u64> = b.chunks(8).map(|c| { let mut w = [0u8; 8]; w[..c.len()].copy_from_slice(c); u64::from_le_bytes(w) }).collect();
        struct W(Vec<u64>, usize);
        impl AsRef<[u8]> for W {
            fn as_ref(&self) -> &[u8] {
                &crate::as_bytes(&self.0)[..self.1]
            }
        }
        let again = Segment::from_bytes(Arc::new(W(words.clone(), b.len()))).unwrap();
        again.verify_deep().unwrap();
        assert_eq!(again.index().columns[0].tags(), [super::PLAIN, super::FLOAT_PACKED, super::PLAIN, super::PLAIN]);
        assert_eq!(again.index().columns[1].tags(), [super::PACKED, super::DICT, super::PLAIN, super::PLAIN]);
        assert_eq!(values(again.index()), want(&rows));
        // an unknown tag on a column section is Incompatible, on another section too
        let (n_fields, n_cols) = (u16::from_le_bytes([b[52], b[53]]) as usize, u16::from_le_bytes([b[54], b[55]]) as usize);
        let n_secs = u32::from_le_bytes(b[12..16].try_into().unwrap()) as usize;
        let (table, crc_at) = crate::seg::header_layout(n_fields, n_cols, n_secs);
        for (kind, tag) in [(13u16, 9u16), (1, 2)] {
            let mut bad = b.clone();
            let e = (0..n_secs).map(|k| table + 32 * k).find(|&e| u16::from_le_bytes([bad[e], bad[e + 1]]) == kind).unwrap();
            bad[e + 4..e + 6].copy_from_slice(&tag.to_le_bytes());
            let crc = crc32fast::hash(&bad[..crc_at]);
            bad[crc_at..crc_at + 4].copy_from_slice(&crc.to_le_bytes());
            let words: Vec<u64> = bad.chunks(8).map(|c| { let mut w = [0u8; 8]; w[..c.len()].copy_from_slice(c); u64::from_le_bytes(w) }).collect();
            let e = Segment::from_bytes(Arc::new(W(words, bad.len()))).err().expect("refused");
            assert!(matches!(crate::diagnostic(&e), Some(crate::Diagnostic::Incompatible(_))), "{e:?}");
        }
    }

    #[test]
    fn corrupt_encoded_columns_are_errors() {
        let multi: Vec<Value<'static>> = (0..200).map(|i| if i % 9 == 0 { Value::Null } else { arr(vec![kw(&[b'a' + (i % 13) as u8]), Value::Null]) }).collect();
        let ints: Vec<Value<'static>> = (0..200).map(|i| if i % 9 == 0 { Value::Null } else { Value::Int(i * 1000) }).collect();
        for (spec, values) in [(ColumnSpec::new(K::Keyword, true), multi), (ColumnSpec::new(K::Int, false), ints)] {
            let good = if spec.multi { super::ColumnData::build(spec.clone(), false, &values) } else { build_tagged(&spec, &values, super::PACKED) };
            assert_ne!(good.tags()[1], super::PLAIN);
            let secs: Vec<Vec<u8>> = good.sections().iter().map(|s| s.to_vec()).collect();
            let tags = good.tags();
            // set every byte of the offsets and values sections in turn to 0xff and 0x41: open or
            // check may fail, or the column may read other values (a checksum's job); reading
            // never panics
            for sec in [0, 1] {
                for at in 0..secs[sec].len() {
                    for x in [0xffu8, 0x41] {
                        let mut s = secs.clone();
                        s[sec][at] = x;
                        let r = std::panic::catch_unwind(|| {
                            if let Ok(c) = super::ColumnData::from_sections(spec.clone(), false, tags, [s[0].clone(), s[1].clone(), s[2].clone(), s[3].clone()], values.len()) {
                                (0..values.len()).for_each(|r| drop((c.value(r), c.is_null(r), c.number(r))));
                                let _ = (c.check(), c.check_deep());
                            }
                        });
                        assert!(r.is_ok(), "{spec:?} section {sec} byte {at} = {x:#x} panicked");
                    }
                }
            }
        }
        let values: Vec<Value<'static>> = (0..300).map(|i| if i % 9 == 0 { Value::Null } else { kw(&[b'a' + (i % 13) as u8]) }).collect();
        let spec = ColumnSpec::new(K::Keyword, false);
        let good = super::ColumnData::build(spec.clone(), false, &values);
        let secs: Vec<Vec<u8>> = good.sections().iter().map(|s| s.to_vec()).collect();
        // known tags in the wrong place are corrupt; unknown ones Incompatible
        let open = |t: [u16; 4]| super::ColumnData::from_sections(spec.clone(), false, t, [secs[0].clone(), secs[1].clone(), secs[2].clone(), secs[3].clone()], values.len()).err().map(|e| crate::diagnostic(&e).is_some_and(|d| matches!(d, crate::Diagnostic::Incompatible(_))));
        assert_eq!(open([super::PLAIN, super::PACKED, super::PLAIN, super::PLAIN]), Some(false));
        assert_eq!(open([super::PLAIN, 9, super::PLAIN, super::PLAIN]), Some(true));
    }

    #[test]
    fn packed_filter_reads_no_values() {
        use crate::{CmpOp, Filter, Pred};
        let s = Schema::new(SchemaId::default(), vec![FieldSpec::new(Analyzer::whitespace())], vec![ColumnSpec::new(K::Float, false), ColumnSpec::new(K::Keyword, false), ColumnSpec::new(K::Float, false)]);
        let rows: Vec<Row> = (0..5000u64).map(|i| Row { id: i, texts: vec![Some(vec!["x".into()])], values: vec![if i % 11 == 0 { Value::Null } else { Value::Float((i % 700) as f64) }, kw(&[b'a' + (i % 7) as u8]), Value::Float((i % 9) as f64 - 4.0)], excluded: false }).collect();
        let seg = build(&s, &rows);
        assert_eq!(seg.index().columns[0].tags()[1], super::FLOAT_PACKED);
        let parts = vec![Part::new(seg, None)];
        for f in [
            Filter::Cmp { col: 0, op: CmpOp::Lt, value: Value::Float(300.0) },
            Filter::Cmp { col: 0, op: CmpOp::Ne, value: Value::Float(5.0) },
            Filter::In { col: 1, values: vec![kw(b"b"), kw(b"zz")] },
            Filter::Prefix { col: 1, prefix: b"c".to_vec() },
            Filter::Cmp { col: 2, op: CmpOp::Ge, value: Value::Float(-0.0) },
        ] {
            let search = crate::Search::new(parts.clone(), Pred::Filter(f.clone())).unwrap();
            super::VALUE_READS.with(|n| n.set(0));
            let n = search.count(&mut AllVisible).unwrap();
            assert_eq!(super::VALUE_READS.with(|n| n.get()), 0, "{f:?} decoded values");
            let live: Vec<&Row> = rows.iter().filter(|r| crate::value::filter_truth(&f, &r.values) == Some(true)).collect();
            assert_eq!(n, live.len() as u64, "{f:?}");
        }
    }

    /// A dictionary's entry rebuilt alone is the one that `expand` rebuilds after all before it, whatever
    /// each shares with the last; and where its bytes, or those of an entry it is built on, are corrupt,
    /// there is none.
    #[test]
    fn entries_rebuilt_alone_are_the_dictionarys() {
        let mut words: Vec<Vec<u8>> = (0..400u32).map(|i| format!("{}{}", &"abcdefghij"[..(i % 11) as usize], i * 7919 % 1000).into_bytes()).collect();
        words.extend((0..40).map(|i| [vec![b'l'; 30 * i], vec![b'm'; i % 3]].concat()));
        words.extend([super::BIG_ENTRY - 1, super::BIG_ENTRY, super::BIG_ENTRY + 1, super::BIG_ENTRY + 2].map(|n| vec![b'z'; n]));
        words.sort();
        words.dedup();
        let entry = |i: usize| Ok(std::borrow::Cow::Borrowed(&words[i][..]));
        let (body, index) = super::write_dict(words.len(), &entry, None).unwrap();
        let mut b = Vec::new();
        super::write_planned_dict(words.len(), body, &index, &entry, &mut b).unwrap();
        let all = |b: &[u8]| -> Vec<Option<Vec<u8>>> {
            let d = super::Dict::parse(b, 0).unwrap();
            (0..d.len()).map(|i| d.entry(b, i).map(|e| e.into_owned())).collect()
        };
        assert!(all(&b).iter().zip(&words).all(|(e, w)| e.as_ref() == Some(w)));
        // block 0's second entry says it shares more than the first one has: the first is there, no other
        let at = super::Dict::parse(&b, 0).unwrap().entries + 4 + words[0].len();
        b[at..at + 4].copy_from_slice(&(words[0].len() as u32 + 1).to_le_bytes());
        let got = all(&b);
        assert_eq!(got[0].as_ref(), Some(&words[0]));
        assert!(got[1..16].iter().all(|e| e.is_none()) && got[16..].iter().zip(&words[16..]).all(|(e, w)| e.as_ref() == Some(w)));
    }

    /// Security review: a crafted `DICT` array column whose one row holds many elements all coding
    /// one big entry must not decode into far more bytes than the column holds.
    #[test]
    fn dict_rows_decode_within_their_bytes() {
        let big: &'static [u8] = Box::leak(vec![b'q'; 70 << 10].into_boxed_slice());
        let row = arr((0..20_000).map(|_| Value::Keyword(std::borrow::Cow::Borrowed(big))).collect());
        let values = vec![row, arr(vec![kw(b"a")])];
        let spec = ColumnSpec::new(K::Keyword, true);
        // no builder picks DICT for it: the row decodes past the coded column's bytes
        assert_eq!(super::ColumnData::build(spec.clone(), false, &values).tags()[1], super::PLAIN);
        // forced (as a crafted segment would be): the row reads as NULL, and check refuses it
        let (tags, secs) = super::ColumnBuild::of(spec.clone(), &values).sections(None, super::Pick::Tag(super::DICT)).unwrap();
        let vals_len = secs[1].len();
        assert!(vals_len < 200 << 10, "{vals_len}");
        let col = super::ColumnData::from_sections(spec, false, tags, secs, values.len()).unwrap();
        assert_eq!(col.value(0), Value::Null);
        assert_eq!(bytes(&col.value(1)), bytes(&values[1]));
        assert!(col.check().is_err());
    }

    /// A merge through a scratch directory streams each column; its sections equal a fresh build
    /// of the live rows byte for byte, from encoded and from PLAIN inputs alike, under a schema
    /// that gained a column after the first part was built.
    #[test]
    fn streaming_merge_equals_build() {
        let mut s = schema();
        s.columns.push(ColumnSpec::new(K::Range(Box::new(K::NumericAny)), false));
        let mut old = s.clone();
        old.columns.pop();
        let mut rows = random_rows(43, &s, 3_000);
        rows[..900].iter_mut().for_each(|r| *r.values.last_mut().unwrap() = Value::Null); // built before the column
        let dir = std::env::temp_dir().join(format!("bitbm25-cv-merge-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for plain in [false, true] {
            super::force_plain_columns(plain);
            let part = |s: &Schema, rs: &[Row]| {
                let seg = build(s, rs);
                let ex = seg.exclude(None, |id| id % 5 == 0).unwrap();
                Part::new(seg, Some(ex))
            };
            let mut trimmed: Vec<Row> = rows[..900].to_vec();
            trimmed.iter_mut().for_each(|r| drop(r.values.pop()));
            let parts = vec![part(&old, &trimmed), part(&s, &rows[900..2000]), part(&s, &rows[2000..])];
            super::force_plain_columns(false);
            let mut out = Vec::new();
            crate::Merge::in_schema(Arc::new(s.clone()), parts.clone()).unwrap().scratch(&dir).write_to(&mut out).unwrap();
            let words: Vec<u64> = out.chunks(8).map(|c| { let mut w = [0u8; 8]; w[..c.len()].copy_from_slice(c); u64::from_le_bytes(w) }).collect();
            struct W(Vec<u64>, usize);
            impl AsRef<[u8]> for W {
                fn as_ref(&self) -> &[u8] {
                    &crate::as_bytes(&self.0)[..self.1]
                }
            }
            let merged = Segment::from_bytes(Arc::new(W(words, out.len()))).unwrap();
            merged.verify_deep().unwrap();
            let live: Vec<Row> = rows.iter().filter(|r| r.id % 5 != 0).cloned().collect();
            let mut by_order: Vec<Row> = live.clone();
            // a fresh build orders rows as the merge does (by the order field's length), so compare
            // each column's values by id, and its sections against a build of the merged order
            let idx = merged.index();
            let order: std::collections::HashMap<u64, usize> = (0..idx.rows()).map(|r| (idx.id(r), r)).collect();
            by_order.sort_by_key(|r| order[&r.id]);
            for (c, col) in idx.columns.iter().enumerate() {
                let vals: Vec<Value<'static>> = by_order.iter().map(|r| r.values[c].clone()).collect();
                let fresh = super::ColumnData::build(s.columns[c].clone(), false, &vals);
                assert_eq!(col.tags(), fresh.tags(), "column {c} plain inputs {plain}");
                assert!(col.sections() == fresh.sections(), "column {c} plain inputs {plain}: merged sections differ from a fresh build");
            }
            assert_eq!(values(idx), want(&live));
        }
        let left: Vec<_> = std::fs::read_dir(&dir).unwrap().collect();
        assert!(left.is_empty(), "the merge left files behind: {left:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Security review: a merge refuses an input dictionary out of order or undecodable
    /// (`index-corrupt`) rather than dropping or miscoding its values.
    /// `merge_column_bound` counts the block headers that the merge leaves in its input: for arrays whose
    /// live rows need them, and nothing for other columns or past `CACHE_CAP`.
    #[test]
    fn a_merge_keeps_the_headers_that_are_counted() {
        use super::{ColumnBuild, ColumnData, Head};
        use crate::ColumnKind;
        let word = |i: usize| Value::Keyword(format!("word {}", i % 9).into_bytes().into());
        let int = |i: usize| Value::Int(i as i64 % 50);
        let array = |n: usize, v: &dyn Fn(usize) -> Value<'static>| Value::Multi((0..n).map(v).collect::<Vec<_>>().into());
        // a column's kind, whether it is an array, its values, the live rows, and which headers stay
        type Case<'a> = (ColumnKind, bool, &'a dyn Fn(usize) -> Value<'static>, &'a dyn Fn(usize) -> bool, [bool; 2]);
        let all = |_: usize| true;
        let cases: [Case; 10] = [
            (ColumnKind::Keyword, false, &word, &all, [false, false]),
            (ColumnKind::Float, false, &|i| Value::Float((i % 5) as f64), &all, [false, false]),
            (ColumnKind::Int, false, &int, &all, [false, false]),
            (ColumnKind::Keyword, true, &|i| array(i % 3, &word), &all, [true, true]),
            (ColumnKind::Int, true, &|i| array(i % 3, &int), &all, [true, true]),
            (ColumnKind::Keyword, true, &|_| Value::Null, &all, [false, false]),
            (ColumnKind::Int, true, &|_| Value::Null, &all, [false, false]),
            (ColumnKind::Int, true, &|i| if i % 2 == 0 { Value::Null } else { array(0, &int) }, &all, [false, true]),
            // the rows with elements are deleted
            (ColumnKind::Int, true, &|i| if i % 2 == 0 { Value::Null } else { array(2, &int) }, &|i| i % 2 == 0, [false, false]),
            (ColumnKind::Keyword, true, &|i| array(i % 2 * 2, &word), &|i| i % 2 == 0, [false, true]),
        ];
        for (at, (kind, multi, value, live, stay)) in cases.into_iter().enumerate() {
            for n in [500, 20_000] {
                let what = format!("case {at}, {kind:?}, multi {multi}, {n} rows");
                let spec = ColumnSpec::new(kind.clone(), multi);
                let c = ColumnBuild::of(spec.clone(), &(0..n).map(value).collect::<Vec<_>>()).finish(None);
                let kept = |c: &ColumnData| [0, 1].map(|w| c.heads[w].get().map_or(0, |h| (h.capacity() * std::mem::size_of::<Head>()) as u64));
                assert_eq!(kept(&c), [0, 0], "{what}: nothing has read it");
                assert!(c.code.is_some() || !multi, "{what}: encoded, so it has headers to keep");
                let rows: Vec<(u32, u32, u32)> = (0..n).filter(|&r| live(r)).map(|r| (0, 0, r as u32)).collect();
                let (_, counted) = super::merge_column_bound(&spec, &[Some(&c)], rows.len(), &|_, r| live(r), &mut |_| false).unwrap();
                super::merge_column(&spec, false, &[Some(&c)], &rows, None, "t").unwrap();
                assert_eq!(kept(&c).iter().sum::<u64>(), counted, "{what}, {:?}", c.tags());
                if n == 500 {
                    assert_eq!(kept(&c).map(|k| k > 0), stay, "{what}: elements, row starts");
                }
            }
        }
    }

    /// The same of several inputs: each counts by its own rows, and all of them add up.
    #[test]
    fn a_merge_counts_the_headers_of_each_input() {
        use super::{ColumnBuild, Head};
        let spec = ColumnSpec::new(K::Int, true);
        let of = |n: usize| ColumnBuild::of(spec.clone(), &vec![Value::Multi((0..n as i64).map(Value::Int).collect::<Vec<_>>().into()); 500]).finish(None);
        let columns = [of(2), of(0), of(1)];
        let inputs: Vec<_> = columns.iter().map(Some).collect();
        let rows: Vec<(u32, u32, u32)> = (0..3).flat_map(|s| (0..500).map(move |r| (0, s, r))).collect();
        let (_, counted) = super::merge_column_bound(&spec, &inputs, rows.len(), &|_, _| true, &mut |_| false).unwrap();
        super::merge_column(&spec, false, &inputs, &rows, None, "t").unwrap();
        let kept = |which: usize| columns.each_ref().map(|c| c.heads[which].get().map_or(0, |h| h.capacity() * std::mem::size_of::<Head>()));
        // 1,000, 0 and 500 elements, and 501 row starts each, in blocks of 64
        assert_eq!((kept(0), kept(1)), ([16 * 32, 0, 8 * 32], [8 * 32; 3]));
        assert_eq!(counted, (16 + 8 + 3 * 8) * 32);
    }

    #[test]
    fn merge_refuses_corrupt_dictionaries() {
        let spec = ColumnSpec::new(K::Keyword, false);
        let values: Vec<Value<'static>> = (0..200).map(|i| kw(&[b'b' + (i % 3) as u8, b'x'])).collect();
        let good = super::ColumnData::build(spec.clone(), false, &values);
        assert_eq!(good.tags()[1], super::DICT);
        let secs: Vec<Vec<u8>> = good.sections().iter().map(|s| s.to_vec()).collect();
        let rows: Vec<(u32, u32, u32)> = (0..200).map(|r| (0, 0, r)).collect();
        let merge = |vals: Vec<u8>| {
            let c = super::ColumnData::from_sections(spec.clone(), false, good.tags(), [secs[0].clone(), vals, secs[2].clone(), secs[3].clone()], 200).unwrap();
            super::merge_column(&spec, false, &[Some(&c)], &rows, None, "t").err().map(|e| crate::diagnostic(&e).cloned())
        };
        assert_eq!(merge(secs[1].clone()), None, "the honest column merges");
        // the values: the dictionary's length; the dictionary: n, body length, one index word, then
        // "bx" whole, "cx" and "dx" front-coded
        let body = 8 + 8 + 8 + 8;
        assert_eq!(&secs[1][body + 4..body + 6], b"bx");
        // out of order: the first entry becomes "zx"
        let mut v = secs[1].clone();
        v[body + 4] = b'z';
        let e = merge(v).expect("refused");
        assert!(matches!(e, Some(crate::Diagnostic::Refused { id: "index-corrupt", .. })), "{e:?}");
        // undecodable: the second entry's suffix runs past the section
        let mut v = secs[1].clone();
        v[body + 6 + 4..body + 6 + 8].copy_from_slice(&u32::MAX.to_le_bytes());
        let e = merge(v).expect("refused");
        assert!(matches!(e, Some(crate::Diagnostic::Refused { id: "index-corrupt", .. })), "{e:?}");
    }

    /// Security review: a PLAIN array row is walked once per use, and a crafted element count
    /// is capped by the row's bytes.
    #[test]
    fn plain_rows_walk_once() {
        let spec = ColumnSpec::new(K::Keyword, true);
        let wide = arr((0..100_000u32).map(|i| kw(&i.to_be_bytes())).collect());
        super::force_plain_columns(true);
        let col = super::ColumnData::build(spec.clone(), false, &[wide, arr(vec![kw(b"a")])]);
        super::force_plain_columns(false);
        assert_eq!(col.tags()[1], super::PLAIN);
        let t = std::time::Instant::now();
        let out = super::merge_column(&spec, false, &[Some(&col)], &[(0, 0, 0), (0, 0, 1)], None, "t").unwrap();
        assert!(t.elapsed() < std::time::Duration::from_secs(3), "merging a 100k-element row took {:?}", t.elapsed());
        let super::Out::Mem(m) = out else { panic!("in memory") };
        assert_eq!(bytes(&m.value(0)), bytes(&col.value(0)));
        // a crafted count past the row's bytes
        let mut secs: Vec<Vec<u8>> = col.sections().iter().map(|s| s.to_vec()).collect();
        let at = u64::from_le_bytes(secs[0][8..16].try_into().unwrap()) as usize; // row 1's start
        secs[1][at + 1..at + 5].copy_from_slice(&u32::MAX.to_le_bytes());
        let bad = super::ColumnData::from_sections(spec.clone(), false, col.tags(), [secs[0].clone(), secs[1].clone(), secs[2].clone(), secs[3].clone()], 2).unwrap();
        assert!(bad.width(1) <= secs[1].len() - at);
        assert!(bad.check().is_err());
        let t = std::time::Instant::now();
        let _ = super::merge_column(&spec, false, &[Some(&bad)], &[(0, 0, 0), (0, 0, 1)], None, "t");
        assert!(t.elapsed() < std::time::Duration::from_secs(3));
    }

    /// Security review: a constant of another kind (or numeric scale) than the column's never
    /// takes the code paths (whose code spaces are the column's): they decline, and the row path
    /// answers as for PLAIN.
    #[test]
    fn code_paths_refuse_other_kinds() {
        use crate::{CmpOp, Filter};
        let ints: Vec<Value<'static>> = (0..200).map(|i| Value::Int(i * 3)).collect();
        let col = build_tagged(&ColumnSpec::new(K::Int, false), &ints, super::PACKED);
        assert_eq!(col.tags()[1], super::PACKED);
        let dec = |d: i128, sc: i16| Value::Numeric(crate::Decimal::Finite { digits: d, scale: sc });
        let nums: Vec<Value<'static>> = (0..200).map(|i| dec(i * 7, 2)).collect();
        let num = build_tagged(&ColumnSpec::new(K::Numeric { scale: 2 }, false), &nums, super::PACKED);
        assert_eq!(num.tags()[1], super::PACKED);
        for (c, v) in [(&col, Value::Float(100.0)), (&col, Value::Time(100)), (&col, dec(100, 0)), (&num, dec(100, 0)), (&num, dec(1000, 3)), (&num, Value::Int(5))] {
            for op in [CmpOp::Eq, CmpOp::Lt, CmpOp::Ge] {
                assert_eq!(c.cmp_few(0, op, &v, 0xff), None, "{v:?}");
                let f = Filter::Cmp { col: 0, op, value: v.clone() };
                assert!(c.place(&f).is_none(), "{v:?}");
            }
        }
        // the same kind and scale do take them
        assert!(col.cmp_few(0, CmpOp::Lt, &Value::Int(30), 0xff).is_some());
        assert!(num.cmp_few(0, CmpOp::Lt, &dec(30, 2), 0xff).is_some());
    }

    #[test]
    fn deep_sort_tuples_are_errors() {
        let mut b = vec![0u8; 8];
        b.extend(1u16.to_le_bytes());
        b.push(1);
        for _ in 0..100_000 {
            b.extend([12u8, 0]); // ranges inside ranges
        }
        assert!(crate::SortTuple::from_bytes(&b).is_err());
    }

    #[test]
    fn merge_equals_rebuild() {
        let s = schema();
        let rows = random_rows(42, &s, 3_000);
        let parts: Vec<Part> = rows
            .chunks(1_000)
            .map(|c| {
                let seg = build(&s, c);
                let ex = seg.exclude(None, |id| id % 5 == 0).unwrap();
                Part::new(seg, Some(ex))
            })
            .collect();
        let views: Vec<crate::SegView> = parts.iter().map(|p| (p.segment.index(), &p.exclusion.as_ref().unwrap().bits[..])).collect();
        let merged = crate::merge(&views).unwrap();
        let live: Vec<Row> = rows.iter().filter(|r| r.id % 5 != 0).cloned().collect();
        assert_eq!(values(&merged), want(&live));
        let rebuilt = build(&s, &live);
        for (a, b) in merged.columns.iter().zip(&rebuilt.index().columns) {
            for blk in 0..merged.blocks() {
                let (x, y) = (a.summary(blk), b.summary(blk));
                assert_eq!((x.nulls, x.flags), (y.nulls, y.flags));
            }
        }
        let n = crate::Search::new(vec![Part::new(Segment(Arc::new(merged)), None)], crate::Pred::True).unwrap().count(&mut AllVisible).unwrap();
        assert_eq!(n, live.len() as u64);
    }
}
