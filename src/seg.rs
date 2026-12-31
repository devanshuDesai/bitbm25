//! One immutable segment: what it stores, how it is built, and how a term's postings are read.
//!
//! Rows are numbered by position and grouped into 64-row blocks. By default a segment orders its
//! rows by length (`Order::Length`), so the rows of a block are about equally long and a term's
//! best possible score in a block follows from the largest tf it has there and the block's shortest
//! row: nothing about bounds is stored per posting. `ids` maps a row back to the host's id.
//!
//! Terms present in at least a quarter of the blocks do keep a bound, one byte per block: the
//! largest length-dependent score part there, rounded up to a 255th of its ceiling (k1 + 1). Queries
//! sum those bytes eight blocks at a time, and they are tight in either row order. Below that, an
//! Elias-Fano term keeps one such byte per stretch of 64 of its buckets (one per Elias-Fano sample):
//! about a byte per 64 to 128 postings, which bounds it in the blocks it was not decoded for.
//!
//! A term's rows are stored in one of four forms, by how many it has:
//!   - one or two rows: inline in the lexicon;
//!   - a bitmap of all rows (one word per block), for terms in more than about a sixth of them;
//!   - two levels of bytes, for terms with two or more rows a block: per block, which of its eight
//!     8-row groups hold the term, then one byte of rows per such group. A block's mask is one table
//!     lookup away, which is what counts and ORs of such terms spend their time on;
//!   - Elias-Fano over the row numbers with at least six low bits, so a bucket is a block (or a
//!     power-of-two run of blocks for rare terms) and a block's rows are found in O(1).
//!
//! Term frequencies are nothing (all ones), two bits with a nibble for 4..18, or a byte; larger
//! values sit in a short sorted table.
//!
//! Positions (optional) are a stream per term, in posting order. A posting with one occurrence
//! stores its position in as many bits as the longest row of its 64-posting chunk needs; one with
//! more stores them as Elias-Fano over the same range. Both sizes follow from the tf and the chunk's
//! width, so there are no per-posting headers, only a bit offset and a width per chunk.
//!
//! The lexicon is sorted and front-coded in groups of 16 terms, each entry followed by where its
//! postings are.

use std::fs::File;
use std::io::{self, BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use memmap2::Mmap;

use build_terms::{BuildTerms, Ordered};

use crate::bits::{self, Ef, Packer, Ticker, TICK};
use crate::chunked::{taken, Bits, Chunked};
use crate::column::{ColumnBuild, ColumnData};
use crate::{as_bytes, bad_input, invalid, publish, replace_file, Analyzer, Arr, Buf, ColumnSpec, Params, PositionGaps, Schema, SchemaId, Stats, TextValue, Value};

mod build_run;
mod build_terms;
pub(crate) mod stream;

pub(crate) const SHIFT: u32 = 6; // 64 rows per block
const LEX_GROUP: usize = 16;
const NONE: u32 = u32::MAX;

/// How a segment numbers its rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Order {
    /// Shortest rows first, equal lengths as `Ties` says. Bounds for ranked search are tight; a host maps
    /// rows to its ids with `Index::ids`. Without a text field, only a build's rows have an order to
    /// take, their ids'; all others are `Added`.
    #[default]
    Length,
    /// As added (or, after a merge, segment by segment). Row masks then line up with the host's own
    /// row order, at the price of looser bounds for ranked search.
    Added,
}

/// Which of two rows of one length comes first (`Order::Length`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Ties {
    /// The one added first; in a merge the earlier input's, and an input's rows in its own order. What
    /// inserts and VACUUM write goes so: where the heap reuses freed pages, ids come out of order and
    /// lie among older segments', and by id a term's postings would have to be put in order anew.
    Added,
    /// The one of the lower id. One build's rows go so (`Builder::as_one_build`, `Merge::as_one_build`),
    /// all of them if there is no text field: a build gives a set of rows one order, however its files
    /// split it.
    Ids,
}

/// Lower edges of the 256 length classes: every length up to 32, then steps of a sixteenth. A
/// block's class is that of its shortest row, so a bound computed from the edge is never too low.
pub(crate) const EDGES: [u32; 256] = {
    let mut e = [0u32; 256];
    let mut c = 1;
    while c < 256 {
        let step = e[c - 1] >> 4;
        e[c] = e[c - 1] + if step == 0 { 1 } else { step };
        c += 1;
    }
    e
};

/// The length-dependent part of BM25 for one term: tf * (k1 + 1) / (tf + k1 * (1 - b + b * dl / avgdl)).
fn tf_part(tf: f64, dl: f64, avgdl: f64, p: Params) -> f64 {
    tf * (p.k1 + 1.0) / (tf + p.k1 * (1.0 - p.b + p.b * dl / avgdl))
}

/// tf_part of one row as a bound byte: units of (k1 + 1) / 255, rounded up.
fn bound_byte(tf: u32, dl: u32, avgdl: f64, p: Params) -> u8 {
    let units = tf_part(tf as f64, dl as f64, avgdl, p) / ((p.k1 + 1.0) / 255.0);
    (units.ceil() as u32).clamp(1, 255) as u8 // tf_part < k1 + 1, so at most 255
}

/// Always inlined, as it was while `Assembler::field_arrays` alone called it.
#[inline(always)]
fn len_class(dl: u32) -> u8 {
    (EDGES.partition_point(|&e| e <= dl) - 1) as u8
}

const FORM_BITMAP: u8 = 1; // a word of rows per block
const FORM_BYTES: u8 = 2; // two levels of bytes
const FORM_MASK: u8 = 3; // neither: Elias-Fano
const TF_SMALL: u8 = 1 << 2; // two bits, a nibble for 4..18, a table beyond
const TF_BYTES: u8 = 2 << 2; // a byte, a table for 255 and more
const TF_MASK: u8 = 3 << 2; // neither: every tf is 1
const BOUNDS: u8 = 1 << 4; // a bound byte per block follows
const DENSE: u8 = 1 << 5; // in at least half the blocks: Elias-Fano samples every 8th bucket

/// Where a term's postings are, as the lexicon records it.
#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub(crate) struct Meta {
    pub(crate) df: u32,
    kind: u8,
    l: u8,                  // Elias-Fano low bits
    top: u8,                // the largest bound byte any of its rows has (see `Postings::top`)
    off: u64,               // first word in `post`
    n_esc: u32,             // TF_SMALL: postings with tf >= 4
    n_big: u32,             // postings whose tf is in the table
    inline: [(u32, u32); 2], // (row, tf) when df <= 2
    pos: u64,               // first word of its positions in `pos`; when df <= 2, where each row's are in the lexicon
    pub(crate) field: u16,  // the text field it is a term of (its key's first two bytes, if several)
}

fn put_varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push(v as u8 | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

#[cfg(test)]
thread_local! {
    /// Varints read, so tests can tell a walk from a skip.
    pub(crate) static VARINTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Deep checks run (`check_terms`), so tests can tell `verify` from `verify_deep`.
    pub(crate) static TERMS_CHECKED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Bytes `put_varint` takes for `v`.
fn varint_len(v: u64) -> usize {
    (64 - (v | 1).leading_zeros() as usize).div_ceil(7)
}

/// The varint at `pos` (0 if the bytes end first: only a corrupt lexicon does that).
fn get_varint(bytes: &[u8], pos: &mut usize) -> u64 {
    #[cfg(test)]
    VARINTS.with(|v| v.set(v.get() + 1));
    varint_checked(bytes, pos).unwrap_or(0)
}

/// The varint at `pos`, or None if the bytes end first.
#[inline]
fn varint_checked(bytes: &[u8], pos: &mut usize) -> Option<u64> {
    let (mut v, mut shift) = (0u64, 0);
    loop {
        let b = *bytes.get(*pos)?;
        *pos += 1;
        v |= ((b & 0x7f) as u64) << shift;
        if b < 0x80 || shift >= 56 {
            return Some(v);
        }
        shift += 7;
    }
}

/// Moves `pos` past `n` varints (1 or more), as `get_varint` would.
#[inline]
fn skip_varints(bytes: &[u8], pos: &mut usize, n: usize) {
    if let Some(word) = bytes.get(*pos..pos.saturating_add(8)) {
        // the last byte of each varint among these 8: the one without a high bit
        let mut ends = !u64::from_le_bytes(word.try_into().expect("8 bytes")) & 0x8080_8080_8080_8080;
        for _ in 1..n {
            ends &= ends.wrapping_sub(1);
        }
        if ends != 0 {
            *pos += ends.trailing_zeros() as usize / 8 + 1;
            return;
        }
    }
    for _ in 0..n {
        get_varint(bytes, pos);
    }
}

impl Meta {
    /// `positions`: with them stored, each posting's (in posting order, back to back) for an inline
    /// term; otherwise None.
    fn write(&self, out: &mut Vec<u8>, positions: Option<&[u32]>) {
        put_varint(out, self.df as u64);
        if self.df <= 2 {
            let mut at = 0;
            for &(row, tf) in &self.inline[..self.df as usize] {
                put_varint(out, row as u64);
                put_varint(out, tf as u64);
                if let Some(p) = positions {
                    // their byte count first, so a lookup skips them in O(1)
                    let gaps = || p[at..at + tf as usize].iter().scan(0, |last, &x| Some(x - std::mem::replace(last, x))); // non-decreasing
                    put_varint(out, gaps().map(|g| varint_len(g as u64)).sum::<usize>() as u64);
                    gaps().for_each(|g| put_varint(out, g as u64));
                    at += tf as usize;
                }
            }
            return;
        }
        out.extend_from_slice(&[self.kind, self.l, self.top]);
        put_varint(out, self.off);
        if self.kind & TF_MASK != 0 {
            put_varint(out, self.n_esc as u64);
            put_varint(out, self.n_big as u64);
        }
        if positions.is_some() {
            put_varint(out, self.pos);
        }
    }

    /// `write` for a prepared merge (R7, G7): the same bytes, an inline term's positions' gaps
    /// measured and then written a tick's worth at a time, `t` told of each piece first; false if
    /// it said stop, `out` then holding part of the entry. Its own copy, so that W0's `write`
    /// keeps its one caller.
    fn write_ticked(&self, out: &mut Vec<u8>, positions: Option<&[u32]>, t: &mut impl Ticker) -> bool {
        put_varint(out, self.df as u64);
        if self.df <= 2 {
            let mut at = 0;
            for &(row, tf) in &self.inline[..self.df as usize] {
                put_varint(out, row as u64);
                put_varint(out, tf as u64);
                if let Some(p) = positions {
                    let p = &p[at..at + tf as usize];
                    // each position's gap from the one before it in the posting (the first's from 0)
                    let gap = |i: usize| p[i] - if i == 0 { 0 } else { p[i - 1] };
                    let mut len = 0usize;
                    if chunked(p.len(), t, |r| r.for_each(|i| len += varint_len(gap(i) as u64))).is_none() {
                        return false;
                    }
                    put_varint(out, len as u64);
                    if chunked(p.len(), t, |r| r.for_each(|i| put_varint(out, gap(i) as u64))).is_none() {
                        return false;
                    }
                    at += tf as usize;
                }
            }
            return true;
        }
        out.extend_from_slice(&[self.kind, self.l, self.top]);
        put_varint(out, self.off);
        if self.kind & TF_MASK != 0 {
            put_varint(out, self.n_esc as u64);
            put_varint(out, self.n_big as u64);
        }
        if positions.is_some() {
            put_varint(out, self.pos);
        }
        true
    }

    /// Moves `pos` past an entry as `read` does.
    #[inline]
    fn skip(bytes: &[u8], pos: &mut usize, positions: bool) {
        let df = get_varint(bytes, pos) as u32;
        if df <= 2 {
            for _ in 0..df {
                skip_varints(bytes, pos, 2);
                if positions {
                    let len = get_varint(bytes, pos) as usize;
                    *pos = pos.saturating_add(len);
                }
            }
            return;
        }
        let kind = bytes.get(*pos).copied().unwrap_or(0);
        *pos = pos.saturating_add(3);
        skip_varints(bytes, pos, 1 + if kind & TF_MASK != 0 { 2 } else { 0 } + positions as usize);
    }

    fn read(bytes: &[u8], pos: &mut usize, positions: bool, field: u16) -> Meta {
        let mut m = Meta { df: get_varint(bytes, pos) as u32, field, ..Default::default() };
        if m.df <= 2 {
            for i in 0..m.df as usize {
                m.inline[i] = (get_varint(bytes, pos) as u32, get_varint(bytes, pos) as u32);
                if positions {
                    let len = get_varint(bytes, pos) as usize;
                    m.pos |= (*pos as u64) << (32 * i); // where this row's positions start
                    *pos = pos.saturating_add(len);
                }
            }
            return m;
        }
        let byte = |i: usize| bytes.get(pos.saturating_add(i)).copied().unwrap_or(0); // corrupt: read as 0
        (m.kind, m.l, m.top) = (byte(0), byte(1), byte(2));
        *pos = pos.saturating_add(3);
        m.off = get_varint(bytes, pos);
        if m.kind & TF_MASK != 0 {
            m.n_esc = get_varint(bytes, pos) as u32;
            m.n_big = get_varint(bytes, pos) as u32;
        }
        if positions {
            m.pos = get_varint(bytes, pos);
        }
        m
    }
}

/// Bits the positions of a posting take: `tf` of them, each below `2^width`.
fn pos_bits(tf: u32, width: u32) -> usize {
    match tf {
        1 => width as usize,
        // Elias-Fano with the top log2(tf) bits of each position in unary
        tf => (tf * (width - tf.ilog2() + 1)) as usize + (1 << tf.ilog2()),
    }
}

/// Appends one posting's positions (ascending, each below `2^width`).
fn write_pos(p: &mut Packer, positions: &[u32], width: u32) {
    let tf = positions.len() as u32;
    if tf == 1 {
        return p.push(positions[0], width);
    }
    let l = width - tf.ilog2();
    if l > 0 {
        positions.iter().for_each(|&x| p.push(x & ((1 << l) - 1), l));
    }
    // each position's high part in unary: a zero per bucket passed, then a one
    let zeros = |p: &mut Packer, mut n: u32| {
        while n > 0 {
            let k = n.min(32);
            p.push(0, k);
            n -= k;
        }
    };
    let mut bucket = 0;
    for &x in positions {
        if bucket < x >> l {
            zeros(p, (x >> l) - bucket);
            bucket = x >> l;
        }
        p.push(1, 1);
    }
    zeros(p, (1u32 << (width - l)).saturating_sub(bucket)); // every bucket ends with a zero
}

/// `write_pos`, reporting the positions to `t` first, at most `TICK` at a time; false if `t` said stop.
fn write_pos_ticked(p: &mut Packer, positions: &[u32], width: u32, t: &mut impl Ticker) -> bool {
    let tf = positions.len() as u32;
    if tf == 1 {
        if t.tick(1) {
            return false;
        }
        p.push(positions[0], width);
        return true;
    }
    let l = width - tf.ilog2();
    if l > 0 {
        for chunk in positions.chunks(TICK) {
            if t.tick(chunk.len()) {
                return false;
            }
            chunk.iter().for_each(|&x| p.push(x & ((1 << l) - 1), l));
        }
    }
    // each position's high part in unary: a zero per bucket passed, then a one
    let zeros = |p: &mut Packer, mut n: u32| {
        while n > 0 {
            let k = n.min(32);
            p.push(0, k);
            n -= k;
        }
    };
    let mut bucket = 0;
    for chunk in positions.chunks(TICK) {
        if t.tick(chunk.len()) {
            return false;
        }
        for &x in chunk {
            if bucket < x >> l {
                zeros(p, (x >> l) - bucket);
                bucket = x >> l;
            }
            p.push(1, 1);
        }
    }
    zeros(p, (1u32 << (width - l)).saturating_sub(bucket)); // every bucket ends with a zero
    true
}

/// Reads a posting's `tf` positions, written by `write_pos` at bit `at` of `data`, onto `out`.
fn read_pos(data: &[u64], at: usize, tf: u32, width: u32, out: &mut Vec<u32>) {
    if tf == 1 {
        return out.push(bits::get(data, at, width));
    }
    let l = width - tf.ilog2();
    let high_at = at + (tf * l) as usize;
    let (mut k, mut from) = (0, high_at);
    while k < tf {
        let mut w = bits::window(data, from);
        while w != 0 && k < tf {
            // the k-th one sits at (its high part) + k
            let high = (from + w.trailing_zeros() as usize - high_at) as u32 - k;
            let low = if l > 0 { bits::get(data, at + (k * l) as usize, l) } else { 0 };
            out.push(high << l | low);
            k += 1;
            w &= w - 1;
        }
        from += 64;
    }
}

/// `read_pos` for a prepared merge, reporting the positions to `t` first, at most `TICK` at a
/// time (R7); false if `t` said stop. Kept apart so that a query's reads stay as they were.
fn read_pos_ticked(data: &[u64], at: usize, tf: u32, width: u32, out: &mut Vec<u32>, t: &mut impl Ticker) -> bool {
    if tf == 1 {
        if t.tick(1) {
            return false;
        }
        #[cfg(feature = "oracle")]
        crate::oracle::op(1);
        out.push(bits::get(data, at, width));
        return true;
    }
    let l = width - tf.ilog2();
    let high_at = at + (tf * l) as usize;
    let (mut k, mut from, mut ticked) = (0, high_at, 0u32);
    while k < tf {
        let mut w = bits::window(data, from);
        while w != 0 && k < tf {
            if k == ticked {
                let n = (tf - k).min(TICK as u32);
                if t.tick(n as usize) {
                    return false;
                }
                // the operations counted a piece at a time, as they are told (G7)
                #[cfg(feature = "oracle")]
                crate::oracle::op(n as usize);
                ticked = k + n;
            }
            // the k-th one sits at (its high part) + k
            let high = (from + w.trailing_zeros() as usize - high_at) as u32 - k;
            let low = if l > 0 { bits::get(data, at + (k * l) as usize, l) } else { 0 };
            out.push(high << l | low);
            k += 1;
            w &= w - 1;
        }
        from += 64;
    }
    true
}

/// Why `positions_into` gave up: its ticker said stop, or the buffer lacked the room.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PositionsStop {
    Stopped,
    Full,
}

/// A posting of a term and the bit where its positions start: see `Postings::positions`.
#[derive(Clone, Copy)]
pub(crate) struct PosCursor {
    posting: usize,
    bit: usize,
}

impl Default for PosCursor {
    fn default() -> Self {
        PosCursor { posting: usize::MAX, bit: 0 } // in no chunk
    }
}

/// Where a term's positions are.
#[derive(Clone, Copy)]
enum Positions<'a> {
    None,
    /// Gap-coded varints in the lexicon; each row's start at `at`.
    Inline { lex: &'a [u8], at: [usize; 2] },
    /// `chunks`: for every 64 postings, the bit in `data` where their positions start (low 56 bits)
    /// and their width.
    Packed { chunks: &'a [u64], data: &'a [u64] },
}

/// A term's rows.
#[derive(Clone, Copy)]
enum Rows<'a> {
    Inline([u32; 2]),
    Ef(Ef<'a>),
    Bitmap { words: &'a [u64], rank: &'a [u32] }, // rank: rows before every 8th block
    /// `present`: a byte per block, a bit per 8-row group holding the term. `groups`: a byte of rows
    /// per such group (and eight spare bytes, so eight can be read from any of them). `at`: for
    /// every 8th block, the group bytes and the rows before it (and, last, in all).
    Bytes { present: &'a [u8], at: &'a [u32], groups: &'a [u8] },
}

/// For a block's presence byte, where each of its eight row bytes comes from among the stored ones
/// (255: nowhere, the group is empty).
const SPREAD: [[u8; 8]; 256] = {
    let mut t = [[255u8; 8]; 256];
    let mut p = 0;
    while p < 256 {
        let (mut k, mut n) = (0, 0);
        while k < 8 {
            if p >> k & 1 == 1 {
                t[p][k] = n;
                n += 1;
            }
            k += 1;
        }
        p += 1;
    }
    t
};

/// Eight bytes of `bytes` from `at`, as a word.
#[inline]
fn word_at(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().expect("eight bytes"))
}

/// A block's row mask from its presence byte and its stored row bytes (the low bytes of `stored`).
#[inline]
fn spread(stored: u64, present: u8) -> u64 {
    #[cfg(target_arch = "aarch64")]
    // SAFETY: NEON is part of aarch64's baseline; the load reads one 8-byte row of the table.
    unsafe {
        use std::arch::aarch64::*;
        vget_lane_u64(vreinterpret_u64_u8(vtbl1_u8(vcreate_u8(stored), vld1_u8(SPREAD[present as usize].as_ptr()))), 0)
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        let (mut m, mut stored, mut p) = (0u64, stored, present);
        while p != 0 {
            m |= (stored & 255) << (8 * p.trailing_zeros());
            stored >>= 8;
            p &= p - 1;
        }
        m
    }
}

/// Row bytes of the blocks before `b` in its group of eight: the bits set in their presence bytes.
#[inline]
fn groups_before(present: &[u8], b: usize) -> usize {
    (word_at(present, b & !7) & ((1u64 << (8 * (b & 7))) - 1)).count_ones() as usize
}

/// `first` as `Postings::block` returns it when finding it would cost extra: ask `Postings::first`.
pub(crate) const UNKNOWN: usize = usize::MAX;

/// A term's frequencies, by posting.
#[derive(Clone, Copy)]
enum Tfs<'a> {
    Ones,
    Inline([u32; 2]),
    Small { codes: &'a [u64], rank: &'a [u32], nibs: &'a [u64], big: &'a [u64] }, // rank: escapes before every 256th posting
    Bytes { bytes: &'a [u64], big: &'a [u64] },
}

const ESCAPES: u64 = 0x5555_5555_5555_5555; // low bit of each two-bit code

/// A term's postings in one segment: its rows in ascending order, a tf for each.
#[derive(Clone, Copy)]
pub(crate) struct Postings<'a> {
    pub(crate) df: usize,
    rows: Rows<'a>,
    tfs: Tfs<'a>,
    /// A byte per block, for terms in at least a quarter of them: the largest tf_part any of its rows
    /// there has (under the segment's own average length), in 255ths of k1 + 1, rounded up; 0 where
    /// the term is absent.
    pub(crate) bounds: Option<&'a [u64]>,
    /// The largest such byte over all the term's rows: the most it can score anywhere.
    pub(crate) top: u8,
    /// For an Elias-Fano term without bound bytes that spans several of its sampled stretches (2^s
    /// buckets each), the largest byte in each stretch, and log2 of the blocks a stretch covers.
    segs: Option<(&'a [u8], u32)>,
    positions: Positions<'a>,
}

impl<'a> Postings<'a> {
    /// How the rows and the frequencies are stored, for reports.
    #[cfg_attr(not(feature = "lab"), allow(dead_code))]
    pub(crate) fn forms(&self) -> (&'static str, &'static str) {
        let rows = match self.rows {
            Rows::Inline(_) => "inline",
            Rows::Ef(_) => "elias-fano",
            Rows::Bitmap { .. } => "bitmap",
            Rows::Bytes { .. } => "bytes",
        };
        let tfs = match self.tfs {
            Tfs::Ones | Tfs::Inline(_) => "ones",
            Tfs::Small { .. } => "2-bit",
            Tfs::Bytes { .. } => "bytes",
        };
        (rows, tfs)
    }

    /// The term's rows in block `b` as a mask, and the index of the first among its postings
    /// (`UNKNOWN` where that takes more work: see `first`).
    #[cfg_attr(feature = "prof", inline(never))]
    #[cfg_attr(not(feature = "prof"), inline)]
    pub(crate) fn block(&self, b: u32) -> Option<(u64, usize)> {
        match &self.rows {
            Rows::Inline(r) => {
                let (mut m, mut first) = (0u64, usize::MAX);
                for (i, &row) in r[..self.df].iter().enumerate() {
                    if row >> SHIFT == b {
                        m |= 1 << (row & 63);
                        first = first.min(i);
                    }
                }
                (m != 0).then_some((m, first))
            }
            Rows::Bitmap { words, .. } => match words[b as usize] {
                0 => None,
                w => Some((w, UNKNOWN)),
            },
            Rows::Bytes { present, at, groups } => {
                let p = present[b as usize];
                if p == 0 {
                    return None;
                }
                let o = at[2 * (b as usize >> 3)] as usize + groups_before(present, b as usize);
                Some((spread(word_at(groups, o), p), UNKNOWN))
            }
            Rows::Ef(ef) if ef.l == SHIFT => {
                let (first, n) = ef.bucket(b as usize);
                (n != 0).then(|| (low_mask(ef, first, n), first))
            }
            Rows::Ef(ef) => {
                let sub_bits = ef.l - SHIFT;
                let (first, n) = ef.bucket((b >> sub_bits) as usize);
                let sub = b & ((1 << sub_bits) - 1);
                let (mut m, mut at) = (0u64, usize::MAX);
                for i in first..first + n {
                    let low = ef.low(i);
                    if low >> SHIFT == sub {
                        m |= 1 << (low & 63);
                        at = at.min(i);
                    }
                }
                (m != 0).then_some((m, at))
            }
        }
    }

    /// ORs the term's rows in blocks `from..from + out.len()` into `out`, a word per block.
    #[cfg_attr(feature = "prof", inline(never))]
    pub(crate) fn or_into(&self, from: u32, out: &mut [u64]) {
        let to = from + out.len() as u32;
        match &self.rows {
            Rows::Bitmap { words, .. } => out.iter_mut().zip(&words[from as usize..]).for_each(|(o, w)| *o |= w),
            Rows::Bytes { present, at, groups } => {
                let start = from as usize;
                let mut o = at[2 * (start >> 3)] as usize + groups_before(present, start);
                for (out, &p) in out.iter_mut().zip(&present[start..]) {
                    if p != 0 {
                        *out |= spread(word_at(groups, o), p);
                        o += p.count_ones() as usize;
                    }
                }
            }
            Rows::Ef(ef) => ef.scan(from << SHIFT, |_, row| {
                let b = row >> SHIFT;
                if b < to {
                    out[(b - from) as usize] |= 1 << (row & 63);
                }
                b < to
            }),
            Rows::Inline(_) => self.for_each_block(from..to, |b, m, _| out[(b - from) as usize] |= m),
        }
    }

    /// The index, among the term's postings, of its first row in block `b` (or the first after it).
    pub(crate) fn first(&self, b: u32) -> usize {
        match &self.rows {
            Rows::Bitmap { words, rank } => {
                let b = b as usize;
                rank[b >> 3] as usize + words[b & !7..b].iter().map(|w| w.count_ones() as usize).sum::<usize>()
            }
            Rows::Bytes { present, at, groups } => {
                // rows before this group of eight blocks, plus those in its row bytes up to this block
                let (g, n) = (b as usize >> 3, groups_before(present, b as usize));
                let (o, mut rows) = (at[2 * g] as usize, at[2 * g + 1] as usize);
                for i in (0..n).step_by(8) {
                    let part = word_at(groups, o + i);
                    rows += (if n - i < 8 { part & ((1u64 << (8 * (n - i))) - 1) } else { part }).count_ones() as usize;
                }
                rows
            }
            _ => self.block(b).map_or(0, |c| c.1), // the other forms always say
        }
    }

    /// Calls `f(block, rows mask, index of the first posting)` for each of `blocks` the term is in,
    /// in order.
    #[cfg_attr(feature = "prof", inline(never))]
    #[cfg_attr(not(feature = "prof"), inline)]
    pub(crate) fn for_each_block(&self, blocks: std::ops::Range<u32>, mut f: impl FnMut(u32, u64, usize)) {
        match &self.rows {
            Rows::Inline(_) => {
                let mut last = NONE;
                for i in 0..self.df {
                    let Rows::Inline(r) = &self.rows else { unreachable!() };
                    let b = r[i] >> SHIFT;
                    if b != last && blocks.contains(&b) {
                        let (m, first) = self.block(b).expect("the row is in this block");
                        f(b, m, first);
                    }
                    last = b;
                }
            }
            Rows::Bitmap { words, rank } => {
                let start = blocks.start as usize;
                if start >= words.len() {
                    return;
                }
                let before: u32 = words[start & !7..start].iter().map(|w| w.count_ones()).sum();
                let mut idx = (rank[start >> 3] + before) as usize;
                for b in start..(blocks.end as usize).min(words.len()) {
                    let w = words[b];
                    if w != 0 {
                        f(b as u32, w, idx);
                        idx += w.count_ones() as usize;
                    }
                }
            }
            Rows::Bytes { present, at, groups } => {
                let (start, end) = (blocks.start as usize, (blocks.end as usize).min(present.len())); // blocks past the last are absent
                if start >= end {
                    return;
                }
                let mut idx = self.first(blocks.start);
                let mut o = at[2 * (start >> 3)] as usize + groups_before(present, start);
                for b in start..end {
                    let p = present[b];
                    if p != 0 {
                        let m = spread(word_at(groups, o), p);
                        f(b as u32, m, idx);
                        o += p.count_ones() as usize;
                        idx += m.count_ones() as usize;
                    }
                }
            }
            Rows::Ef(ef) if ef.l == SHIFT => ef.runs(blocks.start as usize, |b, first, n| {
                if b as u32 >= blocks.end {
                    return false;
                }
                f(b as u32, low_mask(ef, first, n), first);
                true
            }),
            Rows::Ef(ef) => {
                // a bucket spans several blocks: split its rows by block
                let sub_bits = ef.l - SHIFT;
                ef.runs((blocks.start >> sub_bits) as usize, |h, first, n| {
                    let (mut cur, mut mask, mut at) = (NONE, 0u64, 0);
                    for i in first..first + n {
                        let low = ef.low(i);
                        let b = (h as u32) << sub_bits | low >> SHIFT;
                        if b != cur {
                            if cur != NONE && cur >= blocks.start {
                                f(cur, mask, at);
                            }
                            if b >= blocks.end {
                                return false;
                            }
                            (cur, mask, at) = (b, 0, i);
                        }
                        mask |= 1 << (low & 63);
                    }
                    if cur >= blocks.start {
                        f(cur, mask, at); // a bucket handed over is not empty
                    }
                    true
                });
            }
        }
    }

    /// The term's tf in row `row`: 0 where the row doesn't hold it.
    pub(crate) fn tf_at(&self, row: usize) -> u32 {
        let (b, bit) = ((row >> SHIFT) as u32, row & 63);
        match self.block(b) {
            Some((m, first)) if m >> bit & 1 == 1 => self.tf(if first == UNKNOWN { self.first(b) } else { first } + (m & ((1u64 << bit) - 1)).count_ones() as usize),
            _ => 0,
        }
    }

    /// The tf of posting `i`.
    #[cfg_attr(feature = "prof", inline(never))]
    #[cfg_attr(not(feature = "prof"), inline)]
    pub(crate) fn tf(&self, i: usize) -> u32 {
        let big = |big: &[u64]| {
            let at = big.partition_point(|&e| (e >> 32) < i as u64);
            big[at] as u32 // an escaped posting always has an entry
        };
        match &self.tfs {
            Tfs::Ones => 1,
            Tfs::Inline(t) => t[i],
            Tfs::Bytes { bytes, big: table } => match (bytes[i >> 3] >> (8 * (i & 7))) as u8 {
                u8::MAX => big(table),
                tf => tf as u32,
            },
            Tfs::Small { codes, nibs, big: table, .. } => {
                let code = bits::get(codes, 2 * i, 2);
                if code < 3 {
                    return code + 1;
                }
                match bits::get(nibs, 4 * self.escapes_before(i), 4) {
                    15 => big(table),
                    nib => 4 + nib,
                }
            }
        }
    }

    /// Like `for_each_block`, also passing the largest tf in the block. One pass over the postings,
    /// their tfs read in sequence: the way to read a term that keeps no bounds.
    #[cfg_attr(feature = "prof", inline(never))]
    #[cfg_attr(not(feature = "prof"), inline)]
    pub(crate) fn for_each_bounded(&self, blocks: std::ops::Range<u32>, mut f: impl FnMut(u32, u64, usize, u32)) {
        let Rows::Ef(ef) = &self.rows else {
            return self.for_each_block(blocks, |b, m, first| f(b, m, first, self.max_tf(first, m.count_ones() as usize)));
        };
        // Two-bit codes: an escape's value is the next nibble, so count escapes as they pass.
        let mut escapes = None;
        let mut tf = |i: usize| match &self.tfs {
            Tfs::Small { codes, nibs, .. } => match bits::get(codes, 2 * i, 2) {
                3 => {
                    let n = escapes.get_or_insert_with(|| self.escapes_before(i));
                    *n += 1;
                    match bits::get(nibs, 4 * (*n - 1), 4) {
                        15 => self.tf(i),
                        nib => 4 + nib,
                    }
                }
                code => code + 1,
            },
            _ => self.tf(i),
        };
        let (mut cur, mut mask, mut first, mut max) = (NONE, 0u64, 0usize, 0u32);
        ef.scan(blocks.start << SHIFT, |i, row| {
            let b = row >> SHIFT;
            if b != cur {
                if cur != NONE {
                    f(cur, mask, first, max);
                }
                if b >= blocks.end {
                    cur = NONE;
                    return false;
                }
                (cur, mask, first, max) = (b, 0, i, 0);
            }
            mask |= 1 << (row & 63);
            max = max.max(tf(i));
            true
        });
        if cur != NONE {
            f(cur, mask, first, max);
        }
    }

    /// `tf(i)` for postings read in mostly ascending order: an escape's count of escapes before it
    /// is carried on from `near` (a posting and the escapes before it, moved to `i`) when that is a
    /// little behind, which costs a word or two instead of a walk from the last sample.
    #[cfg_attr(feature = "prof", inline(never))]
    #[cfg_attr(not(feature = "prof"), inline)]
    pub(crate) fn tf_near(&self, i: usize, near: &mut (usize, usize)) -> u32 {
        let Tfs::Small { codes, nibs, .. } = &self.tfs else { return self.tf(i) };
        let code = bits::get(codes, 2 * i, 2);
        if code < 3 {
            return code + 1;
        }
        let n = match near.0 <= i && i - near.0 < 256 {
            true => near.1 + escapes_in(codes, near.0, i),
            false => self.escapes_before(i),
        };
        *near = (i, n);
        match bits::get(nibs, 4 * n, 4) {
            15 => self.tf(i),
            nib => 4 + nib,
        }
    }

    /// Postings before `i` whose two-bit code is an escape.
    fn escapes_before(&self, i: usize) -> usize {
        let Tfs::Small { codes, rank, .. } = &self.tfs else { return 0 };
        let (mut n, first, last) = (rank[i >> 8] as usize, (i >> 8) * 8, i >> 5);
        for w in first..last {
            n += (codes[w] & codes[w] >> 1 & ESCAPES).count_ones() as usize;
        }
        let part = codes[last] & ((1u64 << (2 * (i & 31))) - 1);
        n + (part & part >> 1 & ESCAPES).count_ones() as usize
    }

    /// The largest tf among postings `first..first + n`.
    #[cfg_attr(feature = "prof", inline(never))]
    #[cfg_attr(not(feature = "prof"), inline)]
    pub(crate) fn max_tf(&self, first: usize, n: usize) -> u32 {
        let (mut max, end) = (0, first + n);
        let mut i = first;
        while i < end {
            // Two-bit codes: 32 postings at a time, unless one of them is an escape.
            let mut k = 1;
            if let Tfs::Small { codes, .. } = &self.tfs {
                k = (end - i).min(32);
                let w = bits::window(codes, 2 * i) & (!0u64 >> (64 - 2 * k));
                if w & w >> 1 & ESCAPES == 0 {
                    max = max.max(if w & ESCAPES << 1 != 0 { 3 } else if w != 0 { 2 } else { 1 });
                    i += k;
                    continue;
                }
            }
            max = (i..i + k).fold(max, |m, j| m.max(self.tf(j)));
            i += k;
        }
        max
    }

    /// The term's bound byte for block `b` (0: absent), if it keeps bounds.
    #[inline]
    pub(crate) fn bound(&self, b: u32) -> Option<u8> {
        self.bounds.map(|s| (s[b as usize >> 3] >> (8 * (b & 7))) as u8)
    }

    /// The largest bound byte of the term's rows in the blocks `blocks`: from its stretches' bytes
    /// where it keeps them, else `top` (rows may be absent: this only bounds).
    #[inline]
    pub(crate) fn bound_over(&self, blocks: std::ops::Range<u32>) -> u8 {
        match self.segs {
            Some((segs, shift)) if !blocks.is_empty() => {
                segs[(blocks.start >> shift) as usize..=((blocks.end - 1) >> shift) as usize].iter().copied().max().unwrap_or(0)
            }
            _ => self.top,
        }
    }

    /// The blocks of each stretch the term keeps a byte for, in order (all of `blocks` as one when
    /// it keeps none).
    pub(crate) fn stretches(&self, blocks: u32) -> impl Iterator<Item = std::ops::Range<u32>> {
        let shift = self.segs.map_or(32, |(_, shift)| shift);
        (0..blocks.div_ceil(1u32.checked_shl(shift).unwrap_or(u32::MAX).max(1)))
            .map(move |g| g.checked_shl(shift).unwrap_or(0)..(g + 1).checked_shl(shift).unwrap_or(blocks).min(blocks))
    }

    /// The largest tf in block `b`, given what `block` returned for it.
    #[inline]
    pub(crate) fn block_tf(&self, b: u32, mask: u64, first: usize) -> u32 {
        self.max_tf(if first == UNKNOWN { self.first(b) } else { first }, mask.count_ones() as usize)
    }

    /// Calls `f(row, tf, index)` for every posting, in row order.
    pub(crate) fn for_each(&self, blocks: u32, mut f: impl FnMut(u32, u32, usize)) {
        self.for_each_block(0..blocks, |b, mut m, mut i| {
            while m != 0 {
                f(b << SHIFT | m.trailing_zeros(), self.tf(i), i);
                i += 1;
                m &= m - 1;
            }
        });
    }

    /// Replaces `out` with posting `i`'s positions, ascending; `tf` is its tf. Empty if none are
    /// stored. `at` remembers where the last posting read was, so reading postings in ascending
    /// order doesn't walk a chunk again for each.
    pub(crate) fn positions(&self, i: usize, tf: u32, at: &mut PosCursor, out: &mut Vec<u32>) {
        out.clear();
        match self.positions {
            Positions::None => {}
            Positions::Inline { lex, at } => {
                let (mut pos, mut last) = (at[i], 0);
                for _ in 0..tf {
                    last += get_varint(lex, &mut pos) as u32;
                    out.push(last);
                }
            }
            Positions::Packed { chunks, data } => {
                let width = (chunks[i >> 6] >> 56) as u32;
                // A posting's bits start where the previous one's end: count from the chunk's start,
                // or from the last posting read if that is in this chunk and not past this one.
                if at.posting >> 6 != i >> 6 || at.posting > i {
                    *at = PosCursor { posting: i & !63, bit: (chunks[i >> 6] & (!0 >> 8)) as usize };
                }
                at.bit += self.pos_bits_between(at.posting, i, width);
                at.posting = i;
                read_pos(data, at.bit, tf, width, out);
            }
        }
    }

    /// `positions` for a prepared merge: appends posting `i`'s positions to `out` (never
    /// clearing it), reporting them to `t` first at most `TICK` at a time (R7). False if `t` said
    /// stop, or if `out` lacks the capacity for them (C1: the worker's share is reserved once, and
    /// a term past it is `merge-batch-bound`, never growth).
    pub(crate) fn positions_into(&self, i: usize, tf: u32, at: &mut PosCursor, out: &mut Vec<u32>, t: &mut impl Ticker) -> Result<(), PositionsStop> {
        if out.capacity() - out.len() < tf as usize {
            return Err(PositionsStop::Full);
        }
        match self.positions {
            Positions::None => {}
            Positions::Inline { lex, at } => {
                let (mut pos, mut last) = (at[i], 0);
                let mut k = 0;
                while k < tf {
                    let n = (tf - k).min(TICK as u32);
                    if t.tick(n as usize) {
                        return Err(PositionsStop::Stopped);
                    }
                    for _ in 0..n {
                        last += varint_checked(lex, &mut pos).unwrap_or(0) as u32;
                        out.push(last);
                    }
                    #[cfg(feature = "oracle")]
                    crate::oracle::op(n as usize);
                    k += n;
                }
            }
            Positions::Packed { chunks, data } => {
                let width = (chunks[i >> 6] >> 56) as u32;
                if at.posting >> 6 != i >> 6 || at.posting > i {
                    *at = PosCursor { posting: i & !63, bit: (chunks[i >> 6] & (!0 >> 8)) as usize };
                }
                at.bit += self.pos_bits_between(at.posting, i, width);
                at.posting = i;
                if !read_pos_ticked(data, at.bit, tf, width, out, t) {
                    return Err(PositionsStop::Stopped);
                }
            }
        }
        Ok(())
    }

    /// Bits the positions of postings `from..to` take, `width` wide: by their tfs, which for two-bit
    /// codes are counted a word (32 postings) at a time, the rare escapes read one by one.
    /// Always inlined: a phrase's `positions` calls it for every row it checks, and once a merge's
    /// `positions_into` became a second caller the compiler left it out of line, 21 instructions
    /// more a call (count phrase: over 100,000 calls a query, 5% of it).
    #[cfg_attr(feature = "prof", inline(never))]
    #[cfg_attr(not(feature = "prof"), inline(always))]
    fn pos_bits_between(&self, from: usize, to: usize, width: u32) -> usize {
        let Tfs::Small { codes, nibs, .. } = &self.tfs else {
            return match self.tfs {
                Tfs::Ones => (to - from) * width as usize,
                _ => (from..to).map(|j| pos_bits(self.tf(j), width)).sum(),
            };
        };
        let (b1, b2, b3) = (pos_bits(1, width), pos_bits(2, width), pos_bits(3, width));
        let (mut bits, mut i, mut nib) = (0, from, None);
        while i < to {
            let k = (to - i).min(32);
            let w = bits::window(codes, 2 * i) & (!0u64 >> (64 - 2 * k));
            let (lo, hi) = (w & ESCAPES, w >> 1 & ESCAPES);
            let (twos, threes, mut escapes) = ((lo & !hi).count_ones() as usize, (hi & !lo).count_ones() as usize, lo & hi);
            bits += (k - twos - threes - escapes.count_ones() as usize) * b1 + twos * b2 + threes * b3;
            while escapes != 0 {
                // an escape's tf is 4 plus the next nibble, or in the table when that is 15
                let j = i + escapes.trailing_zeros() as usize / 2;
                let n = nib.get_or_insert_with(|| self.escapes_before(j));
                bits += pos_bits(match bits::get(nibs, 4 * *n, 4) { 15 => self.tf(j), v => 4 + v }, width);
                *n += 1;
                escapes &= escapes - 1;
            }
            i += k;
        }
        bits
    }
}

/// Two-bit codes of postings `from..to` that are escapes (3).
#[inline]
fn escapes_in(codes: &[u64], mut from: usize, to: usize) -> usize {
    let mut n = 0;
    while from < to {
        let k = (to - from).min(32);
        let w = bits::window(codes, 2 * from) & (!0u64 >> (64 - 2 * k));
        n += (w & w >> 1 & ESCAPES).count_ones() as usize;
        from += k;
    }
    n
}

/// The row mask of one block from the `n` six-bit low parts starting at value `first`.
#[inline]
fn low_mask(ef: &Ef, first: usize, n: usize) -> u64 {
    let (mut m, mut i, end) = (0u64, first, first + n);
    while i < end {
        let (mut w, k) = (ef.lows(i), (end - i).min(10)); // ten six-bit parts per word
        for _ in 0..k {
            m |= 1 << (w & 63);
            w >>= 6;
        }
        i += k;
    }
    m
}

/// Appends a term's postings (`rows` ascending, a tf for each) to `post`; returns where they are.
/// W0's encoder, its code unchanged (I27): `write_term_ticked` is the prepared merge's copy, which
/// must write the same bytes (tests/merge_memory.rs compares every prepared output with W0's).
fn write_term(rows: &[u32], tfs: &[u32], dl: &[u32], avgdl: f64, params: Params, post: &mut Vec<u64>) -> Meta {
    let n_rows = dl.len();
    let df = rows.len();
    let mut m = Meta { df: df as u32, ..Default::default() };
    if df <= 2 {
        for i in 0..df {
            m.inline[i] = (rows[i], tfs[i]);
        }
        return m;
    }
    m.off = post.len() as u64;
    let blocks = n_rows.div_ceil(64);

    // A term in at least a quarter of the blocks keeps bounds (below). In at least half, its
    // Elias-Fano samples every 8th block instead of every 64th bucket, since queries will look it up
    // in most blocks they score.
    let entries = 1 + rows.windows(2).filter(|w| w[0] >> SHIFT != w[1] >> SHIFT).count();
    let summary = 4 * entries >= blocks;
    if 2 * entries >= blocks {
        m.kind |= DENSE;
    }
    let l = (n_rows / df).max(1).ilog2().max(SHIFT);
    let s = ef_samples(m.kind & DENSE != 0, l);
    let rank_words = blocks.div_ceil(8).div_ceil(2);
    let n_groups = 1 + rows.windows(2).filter(|w| w[0] >> 3 != w[1] >> 3).count(); // 8-row groups with a row
    let at_words = blocks.div_ceil(8) + 1; // two u32s for every 8th block, and for the end
    let (bitmap, bytes) = (64 * (blocks + rank_words), 64 * (blocks.div_ceil(8) + at_words + n_groups.div_ceil(8) + 1));
    // The two mask forms decode a block several times faster than Elias-Fano, so the smaller of
    // them is taken when it costs at most 30% more.
    if bitmap.min(bytes) * 10 > Ef::bits(df, n_rows, l, s) * 13 {
        m.l = l as u8;
        Ef::write(rows, n_rows, l, s, post);
    } else if bitmap <= bytes {
        m.kind |= FORM_BITMAP;
        let at = post.len();
        post.resize(at + blocks + rank_words, 0);
        for &r in rows {
            post[at + (r >> SHIFT) as usize] |= 1 << (r & 63);
        }
        let mut before = 0u64;
        for g in 0..blocks.div_ceil(8) {
            post[at + blocks + g / 2] |= before << (32 * (g % 2));
            before += post[at + 8 * g..at + (8 * g + 8).min(blocks)].iter().map(|w| w.count_ones() as u64).sum::<u64>();
        }
    } else {
        m.kind |= FORM_BYTES;
        let present = post.len();
        post.resize(present + blocks.div_ceil(8) + at_words + n_groups.div_ceil(8) + 1, 0); // a spare word: see Rows::Bytes
        let at = present + blocks.div_ceil(8);
        let groups = at + at_words;
        let (mut n, mut last) = (0usize, NONE); // row bytes so far; the last group written
        let mut sampled = 0; // blocks whose samples are written: (row bytes, rows) before every 8th
        let mut sample = |post: &mut Vec<u64>, upto: usize, n: usize, i: usize| {
            while sampled < upto {
                if sampled % 8 == 0 {
                    post[at + sampled / 8] = n as u64 | (i as u64) << 32;
                }
                sampled += 1;
            }
        };
        for (i, &r) in rows.iter().enumerate() {
            let b = (r >> SHIFT) as usize;
            sample(post, b + 1, n, i);
            if r >> 3 != last {
                post[present + b / 8] |= 1 << (8 * (b % 8) as u32 + (r >> 3 & 7));
                (n, last) = (n + 1, r >> 3);
            }
            post[groups + (n - 1) / 8] |= 1 << (8 * ((n - 1) % 8) as u32 + (r & 7));
        }
        sample(post, blocks, n, df);
        post[at + blocks.div_ceil(8)] = n as u64 | (df as u64) << 32; // the totals
    }

    // Frequencies: nothing when all are 1, else the smaller of two-bit codes and bytes.
    if tfs.iter().any(|&tf| tf != 1) {
        let count = |min: u32| tfs.iter().filter(|&&tf| tf >= min).count();
        let (n_esc, big_small, big_bytes) = (count(4), count(19), count(255));
        let small = 2 * df + 32 * df.div_ceil(256) + 4 * n_esc + 64 * big_small;
        let (kind, cap) = if small <= 8 * df + 64 * big_bytes { (TF_SMALL, 19) } else { (TF_BYTES, 255) };
        m.kind |= kind;
        let mut p = Packer::new(post);
        if kind == TF_SMALL {
            (m.n_esc, m.n_big) = (n_esc as u32, big_small as u32);
            tfs.iter().for_each(|&tf| p.push(tf.min(4) - 1, 2));
            let mut escapes = 0u32;
            let rank: Vec<u32> = tfs
                .chunks(256)
                .map(|c| {
                    let before = escapes;
                    escapes += c.iter().filter(|&&tf| tf >= 4).count() as u32;
                    before
                })
                .collect();
            let mut p = Packer::new(post);
            rank.iter().for_each(|&r| p.push(r, 32));
            let mut p = Packer::new(post);
            tfs.iter().filter(|&&tf| tf >= 4).for_each(|&tf| p.push((tf - 4).min(15), 4));
        } else {
            m.n_big = big_bytes as u32;
            tfs.iter().for_each(|&tf| p.push(tf.min(255), 8));
        }
        post.extend(tfs.iter().enumerate().filter(|(_, &tf)| tf >= cap).map(|(i, &tf)| (i as u64) << 32 | tf as u64));
    }

    // Bounds: the largest tf_part of the term's rows, over all of them and, for terms in at least a
    // quarter of the blocks, per block; for other Elias-Fano terms, per sampled stretch.
    let at = post.len();
    if summary {
        m.kind |= BOUNDS;
        post.resize(at + blocks.div_ceil(8), 0);
    }
    let stretches = stretches(m.kind, n_rows, m.l as u32);
    let segs = post.len();
    if let Some((n, _)) = stretches {
        post.resize(segs + n.div_ceil(8), 0);
    }
    let put = |post: &mut Vec<u64>, at: usize, i: usize, byte: u8| {
        let (w, o) = (at + i / 8, 8 * (i % 8));
        post[w] = post[w] & !(255 << o) | (post[w] >> o & 255).max(byte as u64) << o;
    };
    for (&r, &tf) in rows.iter().zip(tfs) {
        let byte = bound_byte(tf, dl[r as usize], avgdl, params);
        m.top = m.top.max(byte);
        if summary {
            put(post, at, (r >> SHIFT) as usize, byte);
        }
        if let Some((_, shift)) = stretches {
            put(post, segs, (r >> SHIFT >> shift) as usize, byte);
        }
    }
    m
}

/// Calls `f` on `0..n` in pieces of at most `TICK`, each reported to `t` first; None if `t` said
/// stop. What a prepared merge's encoder loops over a term's postings with (R7).
#[inline]
fn chunked(n: usize, t: &mut impl Ticker, mut f: impl FnMut(std::ops::Range<usize>)) -> Option<()> {
    let mut at = 0;
    while at < n {
        let end = n.min(at + TICK);
        if t.tick(end - at) {
            return None;
        }
        f(at..end);
        #[cfg(feature = "oracle")]
        crate::oracle::op(end - at);
        at = end;
    }
    Some(())
}

/// `write_term`, reporting its work to `t` at most `TICK` postings at a time (R7); None if `t`
/// said stop, `post` then holding a partial term for the caller to discard.
fn write_term_ticked(rows: &[u32], tfs: &[u32], dl: &[u32], avgdl: f64, params: Params, post: &mut Vec<u64>, t: &mut impl Ticker) -> Option<Meta> {
    let n_rows = dl.len();
    let df = rows.len();
    let mut m = Meta { df: df as u32, ..Default::default() };
    if df <= 2 {
        for i in 0..df {
            m.inline[i] = (rows[i], tfs[i]);
        }
        return Some(m);
    }
    m.off = post.len() as u64;
    let blocks = n_rows.div_ceil(64);

    // A term in at least a quarter of the blocks keeps bounds (below). In at least half, its
    // Elias-Fano samples every 8th block instead of every 64th bucket, since queries will look it up
    // in most blocks they score.
    let (mut entries, mut n_groups) = (1, 1); // and 8-row groups with a row
    chunked(df - 1, t, |r| {
        for w in rows[r.start..=r.end].windows(2) {
            entries += (w[0] >> SHIFT != w[1] >> SHIFT) as usize;
            n_groups += (w[0] >> 3 != w[1] >> 3) as usize;
        }
    })?;
    let summary = 4 * entries >= blocks;
    if 2 * entries >= blocks {
        m.kind |= DENSE;
    }
    let l = (n_rows / df).max(1).ilog2().max(SHIFT);
    let s = ef_samples(m.kind & DENSE != 0, l);
    let rank_words = blocks.div_ceil(8).div_ceil(2);
    let at_words = blocks.div_ceil(8) + 1; // two u32s for every 8th block, and for the end
    let (bitmap, bytes) = (64 * (blocks + rank_words), 64 * (blocks.div_ceil(8) + at_words + n_groups.div_ceil(8) + 1));
    // The two mask forms decode a block several times faster than Elias-Fano, so the smaller of
    // them is taken when it costs at most 30% more.
    if bitmap.min(bytes) * 10 > Ef::bits(df, n_rows, l, s) * 13 {
        m.l = l as u8;
        if Ef::write_ticked(rows, n_rows, l, s, post, t) {
            return None;
        }
    } else if bitmap <= bytes {
        m.kind |= FORM_BITMAP;
        let at = post.len();
        post.resize(at + blocks + rank_words, 0);
        chunked(df, t, |r| {
            for &r in &rows[r] {
                post[at + (r >> SHIFT) as usize] |= 1 << (r & 63);
            }
        })?;
        let mut before = 0u64;
        chunked(blocks.div_ceil(8), t, |gs| {
            for g in gs {
                post[at + blocks + g / 2] |= before << (32 * (g % 2));
                before += post[at + 8 * g..at + (8 * g + 8).min(blocks)].iter().map(|w| w.count_ones() as u64).sum::<u64>();
            }
        })?;
    } else {
        m.kind |= FORM_BYTES;
        let present = post.len();
        post.resize(present + blocks.div_ceil(8) + at_words + n_groups.div_ceil(8) + 1, 0); // a spare word: see Rows::Bytes
        let at = present + blocks.div_ceil(8);
        let groups = at + at_words;
        let (mut n, mut last) = (0usize, NONE); // row bytes so far; the last group written
        let mut sampled = 0; // blocks whose samples are written: (row bytes, rows) before every 8th
        let mut sample = |post: &mut Vec<u64>, upto: usize, n: usize, i: usize| {
            while sampled < upto {
                if sampled % 8 == 0 {
                    post[at + sampled / 8] = n as u64 | (i as u64) << 32;
                }
                sampled += 1;
            }
        };
        chunked(df, t, |range| {
            for i in range {
                let r = rows[i];
                let b = (r >> SHIFT) as usize;
                sample(post, b + 1, n, i);
                if r >> 3 != last {
                    post[present + b / 8] |= 1 << (8 * (b % 8) as u32 + (r >> 3 & 7));
                    (n, last) = (n + 1, r >> 3);
                }
                post[groups + (n - 1) / 8] |= 1 << (8 * ((n - 1) % 8) as u32 + (r & 7));
            }
        })?;
        sample(post, blocks, n, df);
        post[at + blocks.div_ceil(8)] = n as u64 | (df as u64) << 32; // the totals
    }

    // Frequencies: nothing when all are 1, else the smaller of two-bit codes and bytes.
    let (mut n_esc, mut big_small, mut big_bytes, mut any) = (0usize, 0usize, 0usize, false);
    chunked(df, t, |r| {
        for &tf in &tfs[r] {
            any |= tf != 1;
            n_esc += (tf >= 4) as usize;
            big_small += (tf >= 19) as usize;
            big_bytes += (tf >= 255) as usize;
        }
    })?;
    if any {
        let small = 2 * df + 32 * df.div_ceil(256) + 4 * n_esc + 64 * big_small;
        let (kind, cap) = if small <= 8 * df + 64 * big_bytes { (TF_SMALL, 19) } else { (TF_BYTES, 255) };
        m.kind |= kind;
        let mut p = Packer::new(post);
        if kind == TF_SMALL {
            (m.n_esc, m.n_big) = (n_esc as u32, big_small as u32);
            chunked(df, t, |r| tfs[r].iter().for_each(|&tf| p.push(tf.min(4) - 1, 2)))?;
            // each 256 postings' escapes before them, then the escapes' nibbles
            let mut p = Packer::new(post);
            let mut escapes = 0u32;
            chunked(df.div_ceil(256), t, |cs| {
                for c in cs {
                    p.push(escapes, 32);
                    escapes += tfs[256 * c..(256 * c + 256).min(df)].iter().filter(|&&tf| tf >= 4).count() as u32;
                }
            })?;
            let mut p = Packer::new(post);
            chunked(df, t, |r| tfs[r].iter().filter(|&&tf| tf >= 4).for_each(|&tf| p.push((tf - 4).min(15), 4)))?;
        } else {
            m.n_big = big_bytes as u32;
            chunked(df, t, |r| tfs[r].iter().for_each(|&tf| p.push(tf.min(255), 8)))?;
        }
        chunked(df, t, |r| post.extend(tfs[r.clone()].iter().zip(r).filter(|(&tf, _)| tf >= cap).map(|(&tf, i)| (i as u64) << 32 | tf as u64)))?;
    }

    // Bounds: the largest tf_part of the term's rows, over all of them and, for terms in at least a
    // quarter of the blocks, per block; for other Elias-Fano terms, per sampled stretch.
    let at = post.len();
    if summary {
        m.kind |= BOUNDS;
        post.resize(at + blocks.div_ceil(8), 0);
    }
    let stretches = stretches(m.kind, n_rows, m.l as u32);
    let segs = post.len();
    if let Some((n, _)) = stretches {
        post.resize(segs + n.div_ceil(8), 0);
    }
    let put = |post: &mut Vec<u64>, at: usize, i: usize, byte: u8| {
        let (w, o) = (at + i / 8, 8 * (i % 8));
        post[w] = post[w] & !(255 << o) | (post[w] >> o & 255).max(byte as u64) << o;
    };
    chunked(df, t, |range| {
        for i in range {
            let (r, tf) = (rows[i], tfs[i]);
            let byte = bound_byte(tf, dl[r as usize], avgdl, params);
            m.top = m.top.max(byte);
            if summary {
                put(post, at, (r >> SHIFT) as usize, byte);
            }
            if let Some((_, shift)) = stretches {
                put(post, segs, (r >> SHIFT >> shift) as usize, byte);
            }
        }
    })?;
    Some(m)
}

/// The most words `write_term` appends for a term of `df` postings in a segment of `n_rows`
/// rows, whose tfs are all 1 if `ones`, else with at most `big` of them 255 or more (C1, R14:
/// what a batch's bound counts for it, Task 9 Step 3). The rows' form is the smaller of the two
/// mask forms when Elias-Fano costs more than 30% over it, so it takes at most
/// min(⌊1.3 × Elias-Fano⌋, bitmap, bytes) words; the tfs at most the byte form's, rounded up
/// for each of the three packers; the bounds the larger of the per-block bytes and the stretches.
pub(crate) fn term_words_bound(df: usize, n_rows: usize, ones: bool, big: usize) -> usize {
    if df <= 2 {
        return 0;
    }
    let blocks = n_rows.div_ceil(64);
    let l = (n_rows / df).max(1).ilog2().max(SHIFT);
    let s = if l == SHIFT { 3 } else { 6 }; // a dense term samples more
    let (lw, hw, sw) = Ef::words(df, n_rows, l, s);
    let ef = lw + hw + sw;
    let bitmap = blocks + blocks.div_ceil(8).div_ceil(2);
    let bytes = blocks.div_ceil(8) + blocks.div_ceil(8) + 1 + df.min(n_rows.div_ceil(8)).div_ceil(8) + 1;
    let rows = (13 * ef / 10).min(bitmap).min(bytes);
    let tfs = if ones { 0 } else { df.div_ceil(8) + big + 3 };
    let summary = if 4 * df.min(blocks) >= blocks { blocks.div_ceil(8) } else { 0 };
    let buckets = ((n_rows.max(1) - 1) >> l) + 1;
    let stretch = match buckets.div_ceil(1 << 6) {
        n if n > 1 => n.div_ceil(8),
        _ => 0,
    };
    rows + tfs + summary.max(stretch)
}

/// The most words `write_positions` appends for a term of `df` postings holding `positions`
/// positions in all, the largest `max_tf`, in a field whose rows' widths (length or extent) are
/// at most `wid` (C1): a chunk word per 64 postings, and at most width + 2 bits a position.
pub(crate) fn positions_words_bound(df: usize, positions: usize, max_tf: u32, wid: u32) -> usize {
    let width = (32 - (wid.max(2) - 1).leading_zeros()).max(1).max(max_tf.max(1).ilog2()) as usize;
    df.div_ceil(64) + (positions * (width + 2)).div_ceil(64) + 1
}

/// For an Elias-Fano term without bound bytes: how many stretches of 2^s buckets (one Elias-Fano
/// sample each) its rows span, and log2 of the blocks one covers, if more than one. Each gets the
/// largest bound byte of its rows, a block bound for terms too sparse to keep one per block: about
/// one byte per 64 to 128 postings.
fn stretches(kind: u8, n_rows: usize, l: u32) -> Option<(usize, u32)> {
    if kind & (FORM_MASK | BOUNDS) != 0 {
        return None; // a mask form, or bound bytes
    }
    let s = ef_samples(false, l);
    let buckets = ((n_rows.max(1) - 1) >> l) + 1;
    let n = buckets.div_ceil(1 << s);
    (n > 1).then_some((n, s + l - SHIFT))
}

/// Appends a term's positions (each posting's, back to back, in posting order) to `out`. W0's,
/// unchanged (I27); `write_positions_ticked` is the prepared merge's copy.
fn write_positions(rows: &[u32], tfs: &[u32], positions: &[u32], wid: &[u32], out: &mut Vec<u64>) {
    let chunks = out.len();
    out.resize(chunks + rows.len().div_ceil(64), 0);
    let (data, mut bits, mut at) = (out.len(), 0usize, 0usize); // first data word; bits written; positions consumed
    for (c, (rows, tfs)) in rows.chunks(64).zip(tfs.chunks(64)).enumerate() {
        // wide enough for any position in the chunk's widest row, and for Elias-Fano's split of
        // its largest tf (equal positions can make a tf exceed the extent)
        let longest = rows.iter().map(|&r| wid[r as usize]).max().expect("chunks are not empty");
        let most = tfs.iter().max().expect("chunks are not empty");
        let width = (32 - (longest.max(2) - 1).leading_zeros()).max(1).max(most.ilog2());
        out[chunks + c] = bits as u64 | (width as u64) << 56;
        for &tf in tfs {
            // each posting starts where the last ended, so pack them one after another
            out.truncate(data + bits.div_ceil(64));
            let mut p = Packer::resume(out, data, bits);
            write_pos(&mut p, &positions[at..at + tf as usize], width);
            bits += pos_bits(tf, width);
            at += tf as usize;
        }
    }
    out.resize(data + bits.div_ceil(64), 0);
}

/// `write_positions`, reporting each posting's positions to `t` first, at most `TICK` at a time
/// (R7); false if `t` said stop, `out` then holding a partial term.
fn write_positions_ticked(rows: &[u32], tfs: &[u32], positions: &[u32], wid: &[u32], out: &mut Vec<u64>, t: &mut impl Ticker) -> bool {
    let chunks = out.len();
    out.resize(chunks + rows.len().div_ceil(64), 0);
    let (data, mut bits, mut at) = (out.len(), 0usize, 0usize); // first data word; bits written; positions consumed
    for (c, (rows, tfs)) in rows.chunks(64).zip(tfs.chunks(64)).enumerate() {
        // wide enough for any position in the chunk's widest row, and for Elias-Fano's split of
        // its largest tf (equal positions can make a tf exceed the extent)
        let longest = rows.iter().map(|&r| wid[r as usize]).max().expect("chunks are not empty");
        let most = tfs.iter().max().expect("chunks are not empty");
        let width = (32 - (longest.max(2) - 1).leading_zeros()).max(1).max(most.ilog2());
        out[chunks + c] = bits as u64 | (width as u64) << 56;
        for &tf in tfs {
            // each posting starts where the last ended, so pack them one after another
            out.truncate(data + bits.div_ceil(64));
            let mut p = Packer::resume(out, data, bits);
            if !write_pos_ticked(&mut p, &positions[at..at + tf as usize], width, t) {
                return false;
            }
            bits += pos_bits(tf, width);
            at += tf as usize;
        }
    }
    out.resize(data + bits.div_ceil(64), 0);
    true
}

/// Elias-Fano's sample interval (as a shift): every 8th bucket when buckets are blocks and the term
/// is in most of them, else every 64th.
fn ef_samples(dense: bool, l: u32) -> u32 {
    if dense && l == SHIFT {
        3
    } else {
        6
    }
}

/// Builds the sorted, front-coded lexicon: terms must come in ascending order.
#[derive(Default)]
struct LexWriter {
    heads: Vec<u32>, // where each group of LEX_GROUP terms starts in `bytes`
    bytes: Vec<u8>,
    prev: Vec<u8>,
    n: usize,
}

impl LexWriter {
    fn push(&mut self, term: &[u8], meta: &Meta, positions: Option<&[u32]>) -> io::Result<()> {
        // Groups and inline terms' positions are found by u32 offsets into the lexicon.
        if self.bytes.len() + term.len() + 64 > u32::MAX as usize {
            return Err(crate::refuse("builder-limit", "a segment's lexicon is limited to 4 GiB: split its rows over more segments"));
        }
        let shared = if self.n.is_multiple_of(LEX_GROUP) {
            self.heads.push(self.bytes.len() as u32);
            0
        } else {
            self.prev.iter().zip(term).take_while(|(a, b)| a == b).count()
        };
        put_varint(&mut self.bytes, shared as u64);
        put_varint(&mut self.bytes, (term.len() - shared) as u64);
        self.bytes.extend_from_slice(&term[shared..]);
        meta.write(&mut self.bytes, positions);
        self.prev.clear();
        self.prev.extend_from_slice(term);
        self.n += 1;
        Ok(())
    }

    /// `push` for a prepared merge (R7, G7): the same bytes, an inline term's positions re-encoded
    /// under `t` (`Meta::write_ticked`); false if it said stop, the entry then left partial.
    fn push_ticked(&mut self, term: &[u8], meta: &Meta, positions: Option<&[u32]>, t: &mut impl Ticker) -> io::Result<bool> {
        if self.bytes.len() + term.len() + 64 > u32::MAX as usize {
            return Err(crate::refuse("builder-limit", "a segment's lexicon is limited to 4 GiB: split its rows over more segments"));
        }
        let shared = if self.n.is_multiple_of(LEX_GROUP) {
            self.heads.push(self.bytes.len() as u32);
            0
        } else {
            self.prev.iter().zip(term).take_while(|(a, b)| a == b).count()
        };
        put_varint(&mut self.bytes, shared as u64);
        put_varint(&mut self.bytes, (term.len() - shared) as u64);
        self.bytes.extend_from_slice(&term[shared..]);
        if !meta.write_ticked(&mut self.bytes, positions, t) {
            return Ok(false);
        }
        self.prev.clear();
        self.prev.extend_from_slice(term);
        self.n += 1;
        Ok(true)
    }
}

pub struct Index {
    lex_heads: Arr<u32>,
    lex: Arr<u8>,
    post: Arr<u64>,
    ids: Column, // each row's id
    pub(crate) fields: Vec<FieldData>,
    pub(crate) columns: Vec<ColumnData>,
    n_terms: usize,
    order: Order,
    pub(crate) meta: SegMeta,
    table: Option<Vec<(u64, u64, u32)>>, // each section's offset, bytes and crc, when opened from a file
    header_crc: std::sync::OnceLock<u32>,  // the checksum of its file header: what names it (`identity`)
    buf: Option<Buf>,                      // the bytes it was opened from, if any
    // ponytail: each block's lowest id, made from the ids on first use and kept with the segment
    // (8 bytes a block); a format section would spare the first query the pass over the ids
    block_min: std::sync::OnceLock<Box<[u64]>>,
    id_range: std::sync::OnceLock<(u64, u64)>, // the rows' lowest and highest id (`id_range`)
    ids_read: std::sync::atomic::AtomicU64,    // ids that counts read before it was made (`ids_were_read`)
}

/// One text field of a segment: per row its length and whether it is NULL, per block the length
/// class of its shortest non-NULL row, its positions, and its statistics.
pub(crate) struct FieldData {
    dl: Column,                     // exact length of each row (0 where NULL)
    pub(crate) blen: Arr<u8>,       // per block, the length class of its shortest non-NULL row (255: none)
    pos: Option<Arr<u64>>,          // positions, if stored
    nulls: Option<Arr<u64>>,        // a bit per row, set where NULL; absent if none is
    ext: Option<(Arr<u32>, Arr<u32>)>, // rows (ascending) whose extent passes their length, and those extents
    pub(crate) stats: Stats,        // over its non-NULL rows
    pub(crate) cfg: FieldCfg,
}

impl FieldData {
    /// Row `row`'s exact length.
    #[inline]
    pub(crate) fn dl(&self, row: usize) -> u32 {
        self.dl.get(row) as u32
    }

    pub(crate) fn is_null(&self, row: usize) -> bool {
        self.nulls.as_ref().is_some_and(|n| n[row / 64] >> (row % 64) & 1 == 1)
    }

    /// The field's NULL rows of block `b`, as a mask.
    #[allow(dead_code)] // the predicate evaluation (foundation task 9) reads it
    pub(crate) fn nulls_in(&self, b: u32) -> u64 {
        self.nulls.as_ref().map_or(0, |n| n[b as usize])
    }

    pub(crate) fn has_positions(&self) -> bool {
        self.pos.is_some()
    }

    pub(crate) fn has_nulls(&self) -> bool {
        self.nulls.is_some()
    }

    /// Row `row`'s positions' extent, if it passes its length.
    pub(crate) fn extent(&self, row: usize) -> Option<u32> {
        let (rows, ext) = self.ext.as_ref()?;
        rows.binary_search(&(row as u32)).ok().map(|i| ext[i])
    }
}

/// An immutable segment: a set of rows, each the host's id and the terms of its text. Opened from
/// the bytes `Builder::write_to` and `Merge::write_to` write, which the host stores without reading
/// inside, or built in memory. Cheap to clone (an `Arc` inside); `Send + Sync + 'static`.
#[derive(Clone)]
pub struct Segment(pub(crate) Arc<Index>);

/// What a segment is, as a host may need to know it.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq)]
pub struct SegmentInfo {
    /// Rows it holds, excluded or not.
    pub rows: u64,
    /// The version of its byte format (see `SEGMENT_FORMATS`).
    pub format_version: u32,
    /// The k1 and b its scores use.
    pub params: Params,
    /// Whether it stores positions, which phrases need.
    pub positions: bool,
    /// How many bytes `write_to` writes for it.
    pub bytes: u64,
    /// The tuning it was built with, every knob written out (`BuildOptions::tuning`).
    pub tuning: String,
    /// The schema identity it was built under (`BuildOptions::schema`).
    pub schema: SchemaId,
    /// How many text fields and covered columns it holds.
    pub fields: u16,
    pub columns: u16,
    /// The field whose lengths order its rows: the one its first build picked, which the host
    /// records and passes as `Schema::order_field` from then on. None for an index with no text
    /// field.
    pub order_field: Option<u16>,
    /// Typed columns that saw a value not of their kind (`Builder::mark_impure`).
    pub impure: Vec<u16>,
}

impl Segment {
    /// Opens a segment from its bytes, held by the host: a mapped file, a cache, any buffer whose
    /// address is 8-byte aligned (`InvalidInput` otherwise). O(1): nothing is copied or read beyond
    /// the header; the segment keeps the buffer alive. Bytes never checked with `verify` may give
    /// errors or wrong results and, in a search's inner loops, panics; never undefined behaviour.
    /// Looking terms up reads with checks, and never panics (see `verify` and `verify_deep`).
    pub fn from_bytes(bytes: Arc<dyn AsRef<[u8]> + Send + Sync>) -> io::Result<Segment> {
        Index::from_bytes(bytes).map(|i| Segment(Arc::new(i)))
    }

    /// Opens a segment file by mapping it. The file must not change while open.
    pub fn open(path: impl AsRef<Path>) -> io::Result<Segment> {
        Index::open(path).map(|i| Segment(Arc::new(i)))
    }

    /// Reads every byte and checks it against the segment's checksums, and its columns' values:
    /// what to run on open (about as fast as reading the bytes). A segment built in memory has
    /// nothing to check against and passes. Bytes crafted to pass (checksums recomputed) but that
    /// a builder couldn't write may still give an error, a wrong result or a panic mid-search,
    /// never undefined behaviour; `verify_deep` refuses them.
    pub fn verify(&self) -> io::Result<()> {
        self.0.verify()
    }

    /// `verify`, then every term read with checked reads and encoded again, which must give back
    /// its bytes (lexicon, postings, positions): what passes is what a builder writes, which
    /// searches read without panicking (`InvalidData` otherwise, also for damage whose checksums
    /// were recomputed). Costs about a tenth of building the segment: for an explicit check (an
    /// amcheck-style function), not for every open.
    pub fn verify_deep(&self) -> io::Result<()> {
        self.0.verify_deep()
    }

    pub fn info(&self) -> SegmentInfo {
        let i = &self.0;
        SegmentInfo {
            rows: i.rows() as u64,
            format_version: VERSION,
            params: i.params(),
            positions: i.has_positions(),
            bytes: i.file_bytes(),
            tuning: tuning_text(i.order()),
            schema: i.meta.schema,
            fields: i.fields.len() as u16,
            columns: i.columns.len() as u16,
            order_field: i.meta.order_field,
            impure: i.columns.iter().enumerate().filter(|c| c.1.impure).map(|c| c.0 as u16).collect(),
        }
    }

    pub(crate) fn index(&self) -> &Index {
        &self.0
    }

    /// Writes the segment in its byte format (what `from_bytes` opens, and what the
    /// `Builder::write_to` or `Merge::write_to` that made it would have written), front to back;
    /// returns how many bytes.
    pub fn write_to(&self, out: &mut impl Write) -> io::Result<u64> {
        struct Counted<'a, W>(&'a mut W, u64);
        impl<W: Write> Write for Counted<'_, W> {
            fn write(&mut self, b: &[u8]) -> io::Result<usize> {
                let n = self.0.write(b)?;
                self.1 += n as u64;
                Ok(n)
            }
            fn flush(&mut self) -> io::Result<()> {
                self.0.flush()
            }
        }
        let mut w = Counted(out, 0);
        self.0.write_to(&mut w)?;
        Ok(w.1)
    }

    /// How many bytes `write_to` writes, from the sections' lengths alone (`info().bytes` reads
    /// every section to checksum it).
    pub fn serialized_len(&self) -> u64 {
        self.0.file_len()
    }
}

/// How to build a segment.
#[non_exhaustive]
#[derive(Clone, Debug, Default)]
pub struct BuildOptions {
    pub params: Params,
    pub analyzer: Analyzer,
    /// Whether to store positions: about twice the size, and what phrase queries need.
    pub positions: bool,
    /// The most threads the engine may start (0 or 1: none beyond the caller's).
    pub threads: usize,
    /// Engine-specific build knobs, as space-separated `key=value`: today `order=length` (the
    /// default) or `order=added`. They change speed and size, never results. Unknown keys are
    /// refused. A segment records its tuning, and a merge keeps its inputs' (`Merge::new` has the
    /// exception).
    pub tuning: String,
    /// The text fields and covered columns (contract v2). `None`: one field from `analyzer`,
    /// `params` and `positions`, as before.
    pub schema: Option<Schema>,
}

/// The knobs in `tuning` text (see `BuildOptions::tuning`).
pub(crate) fn parse_tuning(text: &str) -> io::Result<Order> {
    let mut order = None;
    for kv in text.split_ascii_whitespace() {
        let bad = || bad_input(format!("unknown tuning {kv:?}: the knobs are order=length and order=added"));
        let (key, value) = kv.split_once('=').ok_or_else(bad)?;
        let o = match (key, value) {
            ("order", "length") => Order::Length,
            ("order", "added") => Order::Added,
            _ => return Err(bad()),
        };
        if order.replace(o).is_some() {
            return Err(bad_input(format!("tuning {text:?} sets order twice")));
        }
    }
    Ok(order.unwrap_or_default())
}

/// The tuning text of a segment ordered `order`, every knob written out.
pub(crate) fn tuning_text(order: Order) -> String {
    match order {
        Order::Length => "order=length",
        Order::Added => "order=added",
    }
    .into()
}

/// Per-row numbers (lengths, ids), as narrow as the largest of them allows; a file's sections say
/// the width themselves (their bytes over the rows).
enum Column {
    U16(Arr<u16>),
    U32(Arr<u32>),
    U64(Arr<u64>),
}

impl Column {
    /// `values` in the narrowest of 2, 4 or 8 bytes each, at least `min`, that holds them all.
    fn new(values: impl Iterator<Item = u64> + Clone, min: usize) -> Column {
        Column::try_new(values, min).expect("memory for a per-row column")
    }

    /// `new`, its one allocation fallible (F12).
    fn try_new(values: impl Iterator<Item = u64> + Clone, min: usize) -> io::Result<Column> {
        fn packed<T>(n: usize, values: impl Iterator<Item = T>) -> io::Result<Arr<T>> {
            let mut v = Vec::new();
            v.try_reserve_exact(n).map_err(|_| io::Error::new(io::ErrorKind::OutOfMemory, "a segment's per-row column"))?;
            v.extend(values);
            Ok(v.into())
        }
        let n = values.clone().count();
        Ok(match values.clone().max().map_or(0, |m| (64 - m.leading_zeros()).div_ceil(8) as usize).max(min) {
            0..=2 => Column::U16(packed(n, values.map(|v| v as u16))?),
            3 | 4 => Column::U32(packed(n, values.map(|v| v as u32))?),
            _ => Column::U64(packed(n, values)?),
        })
    }

    /// The section at `off`, of `rows` values `2 << code` bytes wide each (the header says).
    fn mapped(map: &Buf, (off, bytes): (u64, u64), rows: u64, code: u32) -> io::Result<Column> {
        if code == 0 || bytes != rows * (1 << code) {
            return Err(invalid("a per-row section's size doesn't fit its rows and width"));
        }
        Ok(match code {
            1 => Column::U16(Arr::mapped(map, off, bytes)?),
            2 => Column::U32(Arr::mapped(map, off, bytes)?),
            _ => Column::U64(Arr::mapped(map, off, bytes)?),
        })
    }

    /// Its width as the header records it: bytes per value are 2 << code.
    fn code(&self) -> u32 {
        match self {
            Column::U16(_) => 1,
            Column::U32(_) => 2,
            Column::U64(_) => 3,
        }
    }

    #[inline]
    fn get(&self, i: usize) -> u64 {
        match self {
            Column::U16(a) => a[i] as u64,
            Column::U32(a) => a[i] as u64,
            Column::U64(a) => a[i],
        }
    }

    /// The least and the greatest value; None without rows, or once `stop` says so.
    fn range(&self, stop: &dyn Fn() -> bool) -> Option<(u64, u64)> {
        fn of<T: Copy + Ord + Into<u64>>(v: &[T], stop: &dyn Fn() -> bool) -> Option<(u64, u64)> {
            let first = *v.first()?;
            let (mut lo, mut hi) = (first, first);
            for chunk in v.chunks(1 << 16) {
                if stop() {
                    return None;
                }
                (lo, hi) = chunk.iter().fold((lo, hi), |(lo, hi), &x| (lo.min(x), hi.max(x)));
            }
            Some((lo.into(), hi.into()))
        }
        match self {
            Column::U16(a) => of(a, stop),
            Column::U32(a) => of(a, stop),
            Column::U64(a) => of(a, stop),
        }
    }

    fn len(&self) -> usize {
        match self {
            Column::U16(a) => a.len(),
            Column::U32(a) => a.len(),
            Column::U64(a) => a.len(),
        }
    }

    fn bytes(&self) -> &[u8] {
        match self {
            Column::U16(a) => as_bytes(a),
            Column::U32(a) => as_bytes(a),
            Column::U64(a) => as_bytes(a),
        }
    }
}

const MAGIC: &[u8; 8] = b"BITBM25\0";
pub(crate) const VERSION: u32 = 7;
#[cfg(any(test, feature = "oracle", feature = "lab"))]
const SECTIONS: usize = 7; // the arrays of a one-field segment, as `sections` lists them
// Format 7. Header: magic, version u32, section count u32, block shift u32, flags u32 (bit 0: rows
// as added; bits 4-5: the ids' width, 2 << code bytes), rows u64, terms u64, the schema's base
// fingerprint u64 and path count u32, field count u16, column count u16, order field u16 (FFFF:
// none), zero to 64 bytes. Then per field 64 bytes: k1 f64, b f64, flags u32 (bit 0: positions;
// bit 1: preserved gaps; bits 2-3: the lengths' width code), zero u32, non-NULL rows u64, total
// length u64, the average length its bound bytes were computed under f64, zero to 64. Then per
// column 8 bytes (kind u16, multi u8, impure u8, scale i16, zero u16). Then per section 32 bytes:
// kind u16, field or column u16, encoding u16, zero u16, offset u64, bytes u64, crc32 u32, zero
// u32. Then a crc32 of all of that. Sections follow in table order, each 8-byte aligned.
pub(crate) const ROWS_AT: usize = 24;
const FIELDS_AT: usize = 64;
const FIELD_BYTES: usize = 64;
const COLUMN_BYTES: usize = 8;
const SECTION_BYTES: usize = 32;

// Section kinds. Per segment: lexicon group heads, lexicon, postings, ids; per field (the table
// says which): lengths, block length classes, positions, the analyzers' text forms, the NULL rows,
// and the rows whose positions reach past their length with those extents.
const S_LEX_HEADS: u16 = 1;
const S_LEX: u16 = 2;
const S_POST: u16 = 3;
const S_IDS: u16 = 4;
const S_LENGTHS: u16 = 5;
const S_BLEN: u16 = 6;
const S_POS: u16 = 7;
const S_TEXTS: u16 = 8;
const S_NULLS: u16 = 9;
const S_EXT_ROWS: u16 = 10;
const S_EXT: u16 = 11;
const S_COL_OFFS: u16 = 12; // per column: where each row's value starts
const S_COL_VALS: u16 = 13; // the values
const S_COL_SUM_OFFS: u16 = 14; // where each block's summary starts
const S_COL_SUMS: u16 = 15; // the summaries
const PLAIN: u16 = 1; // the one encoding of every section so far

/// Most text fields, covered columns and sections a segment may have: far past any real index,
/// and small enough that a header's size can't overflow.
pub(crate) const MAX_FIELDS: usize = 1 << 12;
const MAX_COLUMNS: usize = 1 << 12;
const MAX_SECTIONS: usize = 1 << 16;

/// Where a format 7 header's section table and checksum are, from its counts (within the limits
/// above, so nothing overflows).
pub(crate) fn header_layout(fields: usize, columns: usize, sections: usize) -> (usize, usize) {
    let table = FIELDS_AT + FIELD_BYTES * fields + COLUMN_BYTES * columns;
    (table, table + SECTION_BYTES * sections)
}

/// What a segment records about itself beyond its rows, fields and terms.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SegMeta {
    pub(crate) schema: SchemaId,
    pub(crate) order_field: Option<u16>,
}

/// A text field's configuration, as its segments record it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct FieldCfg {
    pub(crate) params: Params,
    pub(crate) positions: bool,
    pub(crate) gaps: PositionGaps,
    pub(crate) analyzer: String,
    pub(crate) search_analyzer: String, // empty: the index analyzer
}

impl FieldCfg {
    /// A copy whose texts are reserved fallibly (a prepared merge's E4, F12).
    pub(crate) fn try_clone(&self) -> io::Result<FieldCfg> {
        let text = |t: &String| -> io::Result<String> {
            let mut c = String::new();
            c.try_reserve_exact(t.len()).map_err(|_| io::Error::new(io::ErrorKind::OutOfMemory, "a merge's field settings"))?;
            c.push_str(t);
            Ok(c)
        };
        Ok(FieldCfg { params: self.params, positions: self.positions, gaps: self.gaps, analyzer: text(&self.analyzer)?, search_analyzer: text(&self.search_analyzer)? })
    }

    pub(crate) fn of(f: &crate::FieldSpec) -> FieldCfg {
        // each text held at its length (a written `String` grows by doubling): what `texts_len`
        // counts is what a merge's shape keeps (E8, F8)
        let exact = |mut t: String| {
            t.shrink_to_fit();
            t
        };
        let search_analyzer = f.search_analyzer.as_ref().map_or_else(String::new, |a| exact(a.to_string()));
        FieldCfg { params: f.params, positions: f.positions, gaps: f.gaps, analyzer: exact(f.analyzer.to_string()), search_analyzer }
    }

    /// The field-texts section: its analyzers' text forms, each a u32 length and bytes.
    fn texts(&self) -> Vec<u8> {
        let mut b = Vec::new();
        for t in [&self.analyzer, &self.search_analyzer] {
            b.extend((t.len() as u32).to_le_bytes());
            b.extend(t.as_bytes());
        }
        b
    }
}

/// One field's entry in the header.
struct FieldHead<'a> {
    cfg: &'a FieldCfg,
    dl_code: u32,
    rows: u64,
    total_len: u64,
    avgdl: f64,
}

/// The header of a segment file whose sections, in file order, are `secs` (kind, index, length,
/// crc), up to its checksum's end.
fn header(order: Order, ids_code: u32, rows: u64, terms: u64, meta: &SegMeta, fields: &[FieldHead], columns: &[(&ColumnSpec, bool, [u16; 4])], secs: &[(u16, u16, u64, u32)]) -> Vec<u8> {
    header_in(Vec::with_capacity(header_bytes(fields.len(), columns.len(), secs.len())), order, ids_code, rows, terms, meta, fields, columns, secs)
}

/// `header`, in `h`, which is empty.
#[allow(clippy::too_many_arguments)]
fn header_in(mut h: Vec<u8>, order: Order, ids_code: u32, rows: u64, terms: u64, meta: &SegMeta, fields: &[FieldHead], columns: &[(&ColumnSpec, bool, [u16; 4])], secs: &[(u16, u16, u64, u32)]) -> Vec<u8> {
    let (table, crc_at) = header_layout(fields.len(), columns.len(), secs.len());
    let data_at = (crc_at + 4).next_multiple_of(8);
    h.extend_from_slice(MAGIC);
    h.extend_from_slice(&VERSION.to_le_bytes());
    h.extend_from_slice(&(secs.len() as u32).to_le_bytes());
    h.extend_from_slice(&SHIFT.to_le_bytes());
    h.extend_from_slice(&(order as u32 | ids_code << 4).to_le_bytes());
    h.extend_from_slice(&rows.to_le_bytes());
    h.extend_from_slice(&terms.to_le_bytes());
    h.extend_from_slice(&meta.schema.base.to_le_bytes());
    h.extend_from_slice(&meta.schema.paths.to_le_bytes());
    h.extend_from_slice(&(fields.len() as u16).to_le_bytes());
    h.extend_from_slice(&(columns.len() as u16).to_le_bytes());
    h.extend_from_slice(&meta.order_field.unwrap_or(u16::MAX).to_le_bytes());
    h.resize(FIELDS_AT, 0);
    for f in fields {
        let at = h.len();
        h.extend_from_slice(&f.cfg.params.k1.to_le_bytes());
        h.extend_from_slice(&f.cfg.params.b.to_le_bytes());
        let flags = f.cfg.positions as u32 | ((f.cfg.gaps == PositionGaps::Preserve) as u32) << 1 | f.dl_code << 2;
        h.extend_from_slice(&flags.to_le_bytes());
        h.extend_from_slice(&[0; 4]);
        h.extend_from_slice(&f.rows.to_le_bytes());
        h.extend_from_slice(&f.total_len.to_le_bytes());
        h.extend_from_slice(&f.avgdl.to_le_bytes());
        h.resize(at + FIELD_BYTES, 0);
    }
    for &(c, impure, _) in columns {
        h.extend_from_slice(&crate::column::kind_tag(&c.kind).to_le_bytes());
        h.extend_from_slice(&[c.multi as u8, impure as u8]);
        h.extend_from_slice(&crate::column::scale_of(&c.kind).to_le_bytes());
        h.extend_from_slice(&[0; 2]);
    }
    debug_assert_eq!(h.len(), table);
    let mut off = data_at as u64;
    for &(kind, index, len, crc) in secs {
        h.extend_from_slice(&kind.to_le_bytes());
        h.extend_from_slice(&index.to_le_bytes());
        // a column section's tag is its column's; every other section's PLAIN
        let enc = match kind {
            S_COL_OFFS..=S_COL_SUMS => columns.get(index as usize).map_or(PLAIN, |c| c.2[(kind - S_COL_OFFS) as usize]),
            _ => PLAIN,
        };
        h.extend_from_slice(&enc.to_le_bytes());
        h.extend_from_slice(&[0; 2]);
        h.extend_from_slice(&off.to_le_bytes());
        h.extend_from_slice(&len.to_le_bytes());
        h.extend_from_slice(&crc.to_le_bytes());
        h.extend_from_slice(&[0; 4]);
        off = (off + len).next_multiple_of(8);
    }
    h.extend_from_slice(&crc32fast::hash(&h).to_le_bytes());
    h
}

/// The text field a lexicon key belongs to: its first two bytes in a segment of several fields.
pub(crate) fn key_field(key: &[u8], multi: bool) -> u16 {
    match (multi, key) {
        (true, [a, b, ..]) => u16::from_be_bytes([*a, *b]),
        _ => 0, // one field, or a corrupt key (which verify refuses)
    }
}

impl Index {
    /// Builds an in-memory index with default params and the `whitespace` analyzer; id = position in
    /// `docs`. Panics past the limits `Builder::add` reports as errors.
    #[cfg(test)]
    pub(crate) fn build<S: AsRef<str>>(docs: &[S]) -> Self {
        let mut b = Builder::raw(Params::default(), Analyzer::whitespace()).expect("default params are valid");
        for (id, d) in docs.iter().enumerate() {
            b.add(id as u64, d.as_ref()).expect("within a segment's limits");
        }
        b.finish_index()
    }

    /// Number of rows, deleted or not.
    pub fn rows(&self) -> usize {
        self.ids.len()
    }

    pub(crate) fn blocks(&self) -> u32 {
        self.ids.len().div_ceil(64) as u32
    }

    /// Row `row`'s id: how a host maps rows back to its own ids.
    #[inline]
    pub fn id(&self, row: usize) -> u64 {
        self.ids.get(row)
    }

    /// The lowest id of block `b`'s rows (all of them, matching or not), for a top-k whose
    /// matches all score alike: a block whose lowest id can't beat the k-th kept is passed by.
    pub(crate) fn block_min_id(&self, b: u32) -> u64 {
        let mins = self.block_min.get_or_init(|| {
            let rows = self.ids.len();
            (0..rows.div_ceil(1 << SHIFT)).map(|b| (b << SHIFT..((b + 1) << SHIFT).min(rows)).map(|r| self.ids.get(r)).min().unwrap_or(u64::MAX)).collect()
        });
        mins[b as usize]
    }

    /// The rows' lowest and highest id, once made (`ids_were_read`).
    pub(crate) fn id_range(&self) -> Option<(u64, u64)> {
        self.id_range.get().copied()
    }

    /// Notes that a count read `n` of the ids and found them all visible. Once such counts have read
    /// as many as the segment has rows, the one that gets there makes `id_range`, with a pass over
    /// every id: so all of them together read at most about twice what they would have.
    pub(crate) fn ids_were_read(&self, n: usize, stop: &dyn Fn() -> bool) {
        use std::sync::atomic::Ordering::Relaxed;
        if self.id_range.get().is_none() && self.ids_read.fetch_add(n as u64, Relaxed) + n as u64 >= self.ids.len() as u64 {
            if let Some(range) = self.ids.range(stop) {
                let _ = self.id_range.set(range);
            }
        }
    }

    /// Row `row`'s exact length in field 0.
    #[cfg(test)]
    pub(crate) fn dl(&self, row: usize) -> u32 {
        self.fields[0].dl(row)
    }

    /// Field 0's k1 and b.
    pub fn params(&self) -> Params {
        self.fields.first().map_or_else(Params::default, |f| f.stats.params)
    }

    /// Whether the lexicon's keys start with their field (several fields).
    pub(crate) fn multi(&self) -> bool {
        self.fields.len() > 1
    }

    /// A term's text without its field.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn term_text<'k>(&self, key: &'k [u8]) -> &'k [u8] {
        if self.multi() { key.get(2..).unwrap_or(&[]) } else { key }
    }

    pub fn order(&self) -> Order {
        self.order
    }

    /// Whether field 0 stores positions, which phrase queries need.
    pub fn has_positions(&self) -> bool {
        self.fields.first().is_some_and(|f| f.pos.is_some())
    }

    /// The first term of group `g`.
    fn head(&self, g: usize) -> &[u8] {
        let mut pos = self.lex_heads[g] as usize + 1; // a group's first entry shares nothing
        let len = get_varint(&self.lex, &mut pos) as usize;
        self.lex.get(pos..pos.saturating_add(len)).unwrap_or(&[])
    }

    /// How many groups start with a term <= `term`: if it is here, it is in the last of them.
    fn groups_upto(&self, term: &[u8]) -> usize {
        let (mut lo, mut hi) = (0, self.lex_heads.len());
        while lo < hi {
            let mid = (lo + hi) / 2;
            if self.head(mid) <= term {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo
    }

    /// Where field 0's `term`'s postings are, if the segment has it.
    #[cfg(any(test, feature = "lab"))]
    pub(crate) fn lookup(&self, term: &[u8]) -> Option<Meta> {
        self.lookup_in(0, term)
    }

    /// Where `term`'s postings in field `field` are, if the segment has them.
    pub(crate) fn lookup_in(&self, field: u16, term: &[u8]) -> Option<Meta> {
        if field as usize >= self.fields.len() {
            return None;
        }
        if !self.multi() {
            return self.lookup_key(term);
        }
        let mut key = Vec::with_capacity(term.len() + 2);
        key.extend_from_slice(&field.to_be_bytes());
        key.extend_from_slice(term);
        self.lookup_key(&key)
    }

    /// Where the term with lexicon key `term` is.
    fn lookup_key(&self, term: &[u8]) -> Option<Meta> {
        // The last group whose first term is <= `term`, then its entries in order. `matched` is how
        // many leading bytes of `term` the previous (smaller) entry shares with it.
        let g = self.groups_upto(term).checked_sub(1)?;
        let (mut pos, mut matched, mut head) = (self.lex_heads[g] as usize, 0, [0u8; 2]);
        for _ in 0..LEX_GROUP.min(self.n_terms.saturating_sub(g * LEX_GROUP)) {
            let shared = get_varint(&self.lex, &mut pos) as usize;
            let len = get_varint(&self.lex, &mut pos) as usize;
            let suffix = self.lex.get(pos..pos.saturating_add(len)).unwrap_or(&[]);
            pos = pos.saturating_add(len);
            // the entry's field: its key's first two bytes, from the entries before where shared
            for (i, h) in head.iter_mut().enumerate().skip(shared.min(2)) {
                *h = suffix.get(i - shared).copied().unwrap_or(0);
            }
            let field = if self.multi() { u16::from_be_bytes(head) } else { 0 };
            let meta = Meta::read(&self.lex, &mut pos, self.fields.get(field as usize).is_some_and(|f| f.pos.is_some()), field);
            if shared < matched {
                return None; // this entry already differs from `term` where the last one agreed
            }
            if shared == matched {
                let Some(rest) = term.get(matched..) else { return None };
                let common = suffix.iter().zip(rest).take_while(|(a, b)| a == b).count();
                if common == suffix.len() && common == rest.len() {
                    return Some(meta);
                }
                if common == rest.len() || (common < suffix.len() && suffix[common] > rest[common]) {
                    return None; // past `term`
                }
                matched += common;
            }
        }
        None
    }

    /// The terms in ascending order, one `next` at a time.
    pub(crate) fn terms(&self) -> TermIter<'_> {
        TermIter { idx: self, pos: 0, left: self.n_terms, term: Vec::new() }
    }

    pub(crate) fn terms_count(&self) -> usize {
        self.n_terms
    }

    /// `terms`, its key kept in `buf` (cleared; a prepared merge reserves it once at
    /// `longest_key_bound`, so the walk never grows it: C21).
    pub(crate) fn terms_in(&self, mut buf: Vec<u8>) -> TermIter<'_> {
        buf.clear();
        TermIter { idx: self, pos: 0, left: self.n_terms, term: buf }
    }

    /// The first key of group `g`: where W0's merge cuts its batches.
    pub(crate) fn cut_head(&self, g: usize) -> &[u8] {
        self.head(g)
    }

    /// At least the length of its longest key, from the lexicon's group offsets alone, without
    /// reading a key (C19): a key is its group's first key extended by suffixes, every byte of
    /// which lies in its group, so none is longer than its group's bytes. O(groups), no
    /// allocation; holds for any bytes, damaged ones included.
    pub(crate) fn longest_key_bound(&self) -> usize {
        let (heads, lex) = (&self.lex_heads, self.lex.len());
        (0..heads.len()).map(|g| heads.get(g + 1).map_or(lex, |&e| e as usize).min(lex).saturating_sub(heads[g] as usize)).max().unwrap_or(0)
    }

    /// Up to `n - 1` of its terms, ascending and evenly spaced: where to cut its lexicon into `n` ranges.
    pub(crate) fn cuts(&self, n: usize) -> Vec<Vec<u8>> {
        let (groups, n) = (self.lex_heads.len(), n.min(self.lex_heads.len()));
        (1..n).map(|i| self.head(i * groups / n).to_vec()).collect()
    }

    /// The terms from the first one >= `from`, in ascending order.
    pub(crate) fn terms_from(&self, from: &[u8]) -> TermIter<'_> {
        // That term is in the last group starting at or before `from`, or it starts the group after.
        let g = self.groups_upto(from).saturating_sub(1);
        let pos = self.lex_heads.get(g).map_or(0, |&at| at as usize);
        let mut terms = TermIter { idx: self, pos, left: self.n_terms.saturating_sub(g * LEX_GROUP), term: Vec::new() };
        loop {
            let before = (terms.pos, terms.left);
            if terms.next_name().is_none() || terms.term() >= from {
                // Step back, so that `next` gives this term. Reading it again is sound: an entry
                // holds what follows the bytes shared with the term before, and this term has them.
                (terms.pos, terms.left) = before;
                return terms;
            }
        }
    }

    pub(crate) fn postings(&self, m: &Meta) -> Postings<'_> {
        self.postings_sized(m).0
    }

    /// A term's postings, and the words its rows, frequencies and summary take in `post`. A meta
    /// the sections can't hold (only from bytes `verify` refuses) gives no postings, not a panic.
    pub(crate) fn postings_sized(&self, m: &Meta) -> (Postings<'_>, [usize; 3]) {
        const NO_POSTINGS: Postings<'static> = Postings { df: 0, rows: Rows::Inline([0; 2]), tfs: Tfs::Ones, bounds: None, top: 0, segs: None, positions: Positions::None };
        self.postings_checked(m).unwrap_or((NO_POSTINGS, [0; 3]))
    }

    fn postings_checked(&self, m: &Meta) -> Option<(Postings<'_>, [usize; 3])> {
        let df = m.df as usize;
        let f = self.fields.get(m.field as usize)?;
        let n_rows = self.rows();
        if df <= 2 {
            if m.inline[..df].iter().any(|&(row, _)| row as usize >= n_rows) {
                return None;
            }
            let (rows, tfs) = ([m.inline[0].0, m.inline[1].0], [m.inline[0].1, m.inline[1].1]);
            let positions = match &f.pos {
                Some(_) => Positions::Inline { lex: &self.lex, at: [m.pos as u32 as usize, (m.pos >> 32) as usize] },
                None => Positions::None,
            };
            let byte = |&(row, tf): &(u32, u32)| bound_byte(tf, f.dl(row as usize), f.stats.avgdl, f.stats.params);
            let top = m.inline[..df].iter().map(byte).max().unwrap_or(0);
            return Some((Postings { df, rows: Rows::Inline(rows), tfs: Tfs::Inline(tfs), bounds: None, top, segs: None, positions }, [0; 3]));
        }
        let blocks = n_rows.div_ceil(64);
        if df > n_rows || m.l >= 32 || (m.kind & FORM_MASK == 0 && (m.l as u32) < SHIFT) {
            return None;
        }
        let w = &mut self.post.get(m.off as usize..)?;
        let start = w.len();
        let rows = if m.kind & FORM_MASK == FORM_BITMAP {
            let words = take_checked(w, blocks)?;
            Rows::Bitmap { words, rank: bits::as_u32(take_checked(w, blocks.div_ceil(8).div_ceil(2))?) }
        } else if m.kind & FORM_MASK == FORM_BYTES {
            let present = bits::as_u8(take_checked(w, blocks.div_ceil(8))?); // whole words: bytes past the last block are 0
            let at = bits::as_u32(take_checked(w, blocks.div_ceil(8) + 1)?);
            let n_groups = at[2 * blocks.div_ceil(8)] as usize;
            Rows::Bytes { present, at, groups: bits::as_u8(take_checked(w, n_groups.div_ceil(8) + 1)?) }
        } else {
            let (l, s) = (m.l as u32, ef_samples(m.kind & DENSE != 0, m.l as u32));
            let (lw, hw, sw) = Ef::words(df, n_rows, l, s);
            let (ef, used) = Ef::read(w.get(..lw + hw + sw)?, df, n_rows, l, s);
            take_checked(w, used)?;
            Rows::Ef(ef)
        };
        let stretches = stretches(m.kind, n_rows, m.l as u32);
        let (big, after_rows) = (m.n_big as usize, w.len());
        let tfs = match m.kind & TF_MASK {
            TF_SMALL => {
                let codes = take_checked(w, (2 * df).div_ceil(64))?;
                let rank = bits::as_u32(take_checked(w, df.div_ceil(256).div_ceil(2))?);
                let nibs = take_checked(w, (4 * m.n_esc as usize).div_ceil(64))?;
                Tfs::Small { codes, rank, nibs, big: take_checked(w, big)? }
            }
            TF_BYTES => Tfs::Bytes { bytes: take_checked(w, df.div_ceil(8))?, big: take_checked(w, big)? },
            _ => Tfs::Ones,
        };
        let after_tfs = w.len();
        let bounds = match m.kind & BOUNDS != 0 {
            true => Some(take_checked(w, blocks.div_ceil(8))?),
            false => None,
        };
        let segs = match stretches {
            Some((n, shift)) => Some((bits::as_u8(take_checked(w, n.div_ceil(8))?), shift)),
            None => None,
        };
        let positions = match &f.pos {
            Some(pos) => {
                let (chunks, data) = pos.get(m.pos as usize..)?.split_at_checked(df.div_ceil(64))?;
                Positions::Packed { chunks, data }
            }
            None => Positions::None,
        };
        Some((Postings { df, rows, tfs, bounds, top: m.top, segs, positions }, [start - after_rows, after_rows - after_tfs, after_tfs - w.len()]))
    }

    /// The checksum of the segment's file header, which covers its parameters and every section's
    /// checksum: what an exclusion names its segment by. A segment built in memory gets the one its
    /// file would have (computed once), so it and the file it is written to agree.
    pub(crate) fn identity(&self) -> u32 {
        *self.header_crc.get_or_init(|| {
            let (head, _) = self.file_parts();
            u32::from_le_bytes(head[head.len() - 4..].try_into().unwrap()) // padding to 8 follows only if needed
        })
    }

    /// Its file: the header (up to its checksum's end) and the sections in file order.
    fn file_parts(&self) -> (Vec<u8>, Vec<(u16, u16, Part<'_>)>) {
        let parts = self.parts();
        let secs: Vec<(u16, u16, u64, u32)> = parts.iter().map(|(k, i, p)| (*k, *i, p.len_crc().0, p.len_crc().1)).collect();
        let fields: Vec<FieldHead> = self.fields.iter().map(|f| FieldHead { cfg: &f.cfg, dl_code: f.dl.code(), rows: f.stats.n as u64, total_len: f.stats.total_len, avgdl: f.stats.avgdl }).collect();
        let cols: Vec<(&ColumnSpec, bool, [u16; 4])> = self.columns.iter().map(|c| (&c.spec, c.impure, c.tags())).collect();
        let h = header(self.order, self.ids.code(), self.rows() as u64, self.n_terms as u64, &self.meta, &fields, &cols, &secs);
        (h, parts)
    }

    /// The sections in file order: field 0's positions and the postings first (a file assembled on
    /// disk writes the first non-empty of them in place), then the rest.
    fn parts(&self) -> Vec<(u16, u16, Part<'_>)> {
        let mut p = Vec::with_capacity(8 + 6 * self.fields.len());
        if let Some(pos) = self.fields.first().and_then(|f| f.pos.as_ref()) {
            p.push((S_POS, 0, Part::Bytes(as_bytes(pos))));
        }
        p.extend([
            (S_POST, 0, Part::Bytes(as_bytes(&self.post))),
            (S_LEX_HEADS, 0, Part::Bytes(as_bytes(&self.lex_heads))),
            (S_LEX, 0, Part::Bytes(&self.lex)),
            (S_IDS, 0, Part::Bytes(self.ids.bytes())),
        ]);
        for (i, f) in self.fields.iter().enumerate() {
            let i = i as u16;
            if let (Some(pos), true) = (&f.pos, i > 0) {
                p.push((S_POS, i, Part::Bytes(as_bytes(pos))));
            }
            p.extend([(S_LENGTHS, i, Part::Bytes(f.dl.bytes())), (S_BLEN, i, Part::Bytes(&f.blen)), (S_TEXTS, i, Part::Owned(f.cfg.texts()))]);
            if let Some(n) = &f.nulls {
                p.push((S_NULLS, i, Part::Bytes(as_bytes(n))));
            }
            if let Some((rows, ext)) = &f.ext {
                p.extend([(S_EXT_ROWS, i, Part::Bytes(as_bytes(rows))), (S_EXT, i, Part::Bytes(as_bytes(ext)))]);
            }
        }
        for (i, c) in self.columns.iter().enumerate() {
            let [offs, vals, sum_offs, sums] = c.sections();
            let i = i as u16;
            p.extend([(S_COL_OFFS, i, Part::Bytes(offs)), (S_COL_VALS, i, Part::Bytes(vals)), (S_COL_SUM_OFFS, i, Part::Bytes(sum_offs)), (S_COL_SUMS, i, Part::Bytes(sums))]);
        }
        p
    }

    /// `size_bytes` without building the section table or checksumming a section: what a
    /// prepared merge cuts its batches by, allocating nothing (R14 E13).
    pub(crate) fn section_bytes(&self) -> usize {
        let mut n = 8 * self.post.len() + 4 * self.lex_heads.len() + self.lex.len() + self.ids.bytes().len();
        for f in &self.fields {
            n += f.pos.as_ref().map_or(0, |p| 8 * p.len()) + f.dl.bytes().len() + f.blen.len() + 8 + texts_len(&f.cfg);
            n += f.nulls.as_ref().map_or(0, |x| 8 * x.len());
            n += f.ext.as_ref().map_or(0, |(rows, ext)| 4 * (rows.len() + ext.len()));
        }
        for c in &self.columns {
            n += c.sections().iter().map(|s| s.len()).sum::<usize>();
        }
        n
    }

    /// Bytes of its lexicon: what a merge's output lexicon grows with.
    pub(crate) fn lexicon_bytes(&self) -> usize {
        self.lex.len() + self.lex_heads.len() * 4
    }

    /// How many bytes `write_to` writes: the header, then each section padded to 8 bytes.
    pub(crate) fn file_bytes(&self) -> u64 {
        let (head, parts) = self.file_parts();
        (head.len() as u64).next_multiple_of(8) + parts.iter().map(|(_, _, p)| p.len_crc().0.next_multiple_of(8)).sum::<u64>()
    }

    /// `file_bytes` without reading a section: the header's length depends only on how many
    /// fields, columns and sections it lists.
    pub(crate) fn file_len(&self) -> u64 {
        let parts = self.parts();
        let (_, crc_at) = header_layout(self.fields.len(), self.columns.len(), parts.len());
        ((crc_at + 4).next_multiple_of(8) as u64) + parts.iter().map(|(_, _, p)| p.len().next_multiple_of(8)).sum::<u64>()
    }

    /// Size of the index's arrays, which is also its file size less a few hundred bytes of header.
    #[cfg_attr(not(any(test, feature = "lab")), allow(dead_code))]
    pub fn size_bytes(&self) -> usize {
        self.parts().iter().map(|(_, _, p)| p.len_crc().0 as usize).sum()
    }

    /// Field 0's arrays and the shared ones as bytes, as format 6 had them: what tests pin.
    #[cfg(any(test, feature = "oracle", feature = "lab"))]
    pub(crate) fn sections(&self) -> [&[u8]; SECTIONS] {
        let f = &self.fields[0];
        let pos = f.pos.as_deref().unwrap_or(&[]);
        [as_bytes(&self.lex_heads), as_bytes(&self.lex), as_bytes(&self.post), f.dl.bytes(), self.ids.bytes(), as_bytes(&f.blen), as_bytes(pos)]
    }

    /// Writes the index to `path`, atomically: it goes to `path.tmp`, is synced, then renamed, so a
    /// crash leaves the old file or the new one, and processes with the old file open keep reading it.
    /// Fails, touching nothing, if `path.tmp` exists (a crash can leave one).
    pub fn save(&self, path: impl AsRef<Path>) -> io::Result<()> {
        Ok(replace_file(path.as_ref(), |w| self.write_to(w))?)
    }

    /// Writes the index in its file format: what `save` puts in a file and `from_bytes` reads.
    pub fn write_to(&self, w: &mut impl Write) -> io::Result<()> {
        let (head, parts) = self.file_parts();
        w.write_all(&head)?;
        w.write_all(&[0; 8][..head.len().next_multiple_of(8) - head.len()])?;
        write_parts(w, parts.into_iter().map(|(_, _, p)| p).collect())
    }

    /// Opens a saved index by mapping it: nothing is read until queries touch it, so this is
    /// instant at any size, and the OS page cache is the only copy in memory. Checks the header and
    /// that the sections fit together; `verify` checks their contents.
    ///
    /// The file must not be modified while open (`save` never does; it replaces files).
    pub fn open(path: impl AsRef<Path>) -> io::Result<Index> {
        let file = File::open(path)?;
        // SAFETY: see above. Writes to the file by another process would be visible through the
        // map; bitbm25 itself never writes to a file in place.
        Self::from_bytes(Arc::new(unsafe { Mmap::map(&file)? }))
    }

    /// Opens an index from bytes in its file format, held by the host: a mapped file, a cache, any
    /// buffer whose address is 8-byte aligned. Nothing is copied; the index keeps the buffer alive.
    /// Checks the header and that the sections fit together; `verify` checks their contents.
    pub fn from_bytes(buf: Arc<dyn AsRef<[u8]> + Send + Sync>) -> io::Result<Index> {
        let map: Buf = buf;
        let h: &[u8] = (*map).as_ref();
        if !(h.as_ptr() as usize).is_multiple_of(8) {
            return Err(bad_input("buffer is not 8-byte aligned"));
        }
        if h.len() < FIELDS_AT || &h[..8] != MAGIC {
            return Err(invalid("not a bitbm25 index"));
        }
        let u16_at = |o: usize| u16::from_le_bytes(h[o..o + 2].try_into().unwrap());
        let u32_at = |o: usize| u32::from_le_bytes(h[o..o + 4].try_into().unwrap());
        let u64_at = |o: usize| u64::from_le_bytes(h[o..o + 8].try_into().unwrap());
        let version = u32_at(8);
        if version != VERSION {
            return Err(crate::incompatible("segment", version, crate::SEGMENT_FORMATS));
        }
        // The counts decide where everything else is, so they are checked before anything is read
        // past the first 64 bytes: within the limits, and the header long enough for what they say.
        let (n_secs, shift, flags) = (u32_at(12) as usize, u32_at(16), u32_at(20));
        let (n_fields, n_cols) = (u16_at(52) as usize, u16_at(54) as usize);
        if n_fields > MAX_FIELDS || n_cols > MAX_COLUMNS || n_secs > MAX_SECTIONS {
            return Err(invalid(format!("index header counts out of range: {n_fields} fields, {n_cols} columns, {n_secs} sections")));
        }
        let (table, crc_at) = header_layout(n_fields, n_cols, n_secs);
        if h.len() < (crc_at + 4).next_multiple_of(8) {
            return Err(invalid("index header is truncated"));
        }
        if u32_at(crc_at) != crc32fast::hash(&h[..crc_at]) {
            return Err(invalid("index header is corrupt (checksum mismatch)"));
        }
        if shift != SHIFT || flags & !0x31 != 0 {
            return Err(invalid(format!("index built with block shift {shift}, flags {flags}")));
        }
        let (rows, n_terms) = (u64_at(ROWS_AT), u64_at(32) as usize);
        let mut entries = Vec::with_capacity(n_secs);
        for k in 0..n_secs {
            let e = table + SECTION_BYTES * k;
            // column sections may carry the column encodings; every other section is PLAIN
            let (kind, enc) = (u16_at(e), u16_at(e + 4));
            let known = if (S_COL_OFFS..=S_COL_SUMS).contains(&kind) { (crate::column::PLAIN..=crate::column::FLOAT_PACKED).contains(&enc) } else { enc == PLAIN };
            if !known {
                return Err(crate::incompatible("column encoding", enc as u32, PLAIN as u32..=crate::column::FLOAT_PACKED as u32));
            }
            entries.push(((kind, u16_at(e + 2)), (u64_at(e + 8), u64_at(e + 16), u32_at(e + 24)), enc));
        }
        let sec = |kind: u16, i: usize| entries.iter().find(|e| e.0 == (kind, i as u16)).map(|e| (e.1 .0, e.1 .1));
        let need = |kind: u16, i: usize| sec(kind, i).ok_or_else(|| invalid(format!("index lacks section kind {kind} of field {i}")));
        macro_rules! arr {
            ($kind:expr, $i:expr) => {{
                let (off, bytes) = need($kind, $i)?;
                Arr::mapped(&map, off, bytes)
            }};
        }
        let blocks = (rows as usize).div_ceil(64);
        let mut fields = Vec::with_capacity(n_fields);
        for i in 0..n_fields {
            let f = FIELDS_AT + FIELD_BYTES * i;
            let params = Params { k1: f64::from_bits(u64_at(f)), b: f64::from_bits(u64_at(f + 8)) };
            let fflags = u32_at(f + 16);
            if fflags >> 4 != 0 || !params.valid() {
                return Err(invalid(format!("field {i} built with {params:?}, flags {fflags}")));
            }
            let (n, total_len) = (u64_at(f + 24), u64_at(f + 32));
            let (analyzer, search_analyzer) = match sec(S_TEXTS, i) {
                Some((off, len)) => {
                    let mut b = h.get(off as usize..off.saturating_add(len) as usize).ok_or_else(|| invalid("field texts out of bounds"))?;
                    let mut text = || -> io::Result<String> {
                        let (n, rest) = b.split_first_chunk::<4>().ok_or_else(|| invalid("field texts are truncated"))?;
                        let n = u32::from_le_bytes(*n) as usize;
                        let t = rest.get(..n).ok_or_else(|| invalid("field texts are truncated"))?;
                        b = &rest[n..];
                        String::from_utf8(t.to_vec()).map_err(|_| invalid("field texts are not UTF-8"))
                    };
                    (text()?, text()?)
                }
                None => Default::default(),
            };
            let gaps = if fflags & 2 != 0 { PositionGaps::Preserve } else { PositionGaps::Collapse };
            let cfg = FieldCfg { params, positions: fflags & 1 != 0, gaps, analyzer, search_analyzer };
            let ext = match sec(S_EXT_ROWS, i) {
                Some(_) => Some((arr!(S_EXT_ROWS, i)?, arr!(S_EXT, i)?)),
                None => None,
            };
            let fd = FieldData {
                dl: Column::mapped(&map, need(S_LENGTHS, i)?, rows, fflags >> 2 & 3)?,
                blen: arr!(S_BLEN, i)?,
                pos: if cfg.positions { Some(arr!(S_POS, i)?) } else { None },
                nulls: match sec(S_NULLS, i) {
                    Some(_) => Some(arr!(S_NULLS, i)?),
                    None => None,
                },
                ext,
                stats: Stats::new(n as usize, total_len, params),
                cfg,
            };
            let fits = fd.blen.len() == blocks
                && fd.nulls.as_ref().is_none_or(|n| n.len() == blocks)
                && fd.ext.as_ref().is_none_or(|(r, e)| r.len() == e.len()); // their order: `verify` (opening is O(1))
            if !fits {
                return Err(invalid(format!("field {i}'s sections have inconsistent sizes")));
            }
            fields.push(fd);
        }
        let mut columns = Vec::with_capacity(n_cols);
        for i in 0..n_cols {
            let c = FIELDS_AT + FIELD_BYTES * n_fields + COLUMN_BYTES * i;
            let kind = crate::column::kind_of(u16_at(c), i16::from_le_bytes([h[c + 4], h[c + 5]]))?;
            let spec = ColumnSpec::new(kind, h[c + 2] != 0);
            let tag = |kind: u16| entries.iter().find(|e| e.0 == (kind, i as u16)).map_or(PLAIN, |e| e.2);
            let tags = [tag(S_COL_OFFS), tag(S_COL_VALS), tag(S_COL_SUM_OFFS), tag(S_COL_SUMS)];
            let offs = if tags[0] == PLAIN { arr!(S_COL_OFFS, i)? } else { Arr::from(Vec::new()) };
            let raw_offs = if tags[0] == PLAIN { Arr::from(Vec::new()) } else { arr!(S_COL_OFFS, i)? };
            columns.push(ColumnData::open(spec, h[c + 3] != 0, tags, offs, raw_offs, arr!(S_COL_VALS, i)?, arr!(S_COL_SUM_OFFS, i)?, arr!(S_COL_SUMS, i)?, rows as usize)?);
        }
        let order_field = match u16_at(56) {
            u16::MAX => None,
            f if (f as usize) < n_fields => Some(f),
            f => return Err(invalid(format!("order field {f} of {n_fields}"))),
        };
        let idx = Index {
            lex_heads: arr!(S_LEX_HEADS, 0)?,
            lex: arr!(S_LEX, 0)?,
            post: arr!(S_POST, 0)?,
            ids: Column::mapped(&map, need(S_IDS, 0)?, rows, flags >> 4 & 3)?,
            fields,
            columns,
            n_terms,
            order: if flags & 1 == 0 { Order::Length } else { Order::Added },
            meta: SegMeta { schema: SchemaId { base: u64_at(40), paths: u32_at(48) }, order_field },
            table: Some(entries.iter().map(|e| e.1).collect()),
            header_crc: Default::default(),
            block_min: Default::default(),
            id_range: Default::default(),
            ids_read: Default::default(),
            buf: None,
        };
        let _ = idx.header_crc.set(u32_at(crc_at));
        let idx = Index { buf: Some(map.clone()), ..idx };
        if idx.ids.len() as u64 != rows || idx.lex_heads.len() != n_terms.div_ceil(LEX_GROUP) {
            return Err(invalid("index sections have inconsistent sizes"));
        }
        Ok(idx)
    }

    /// `held_bytes`, shared.
    pub(crate) fn held(&self) -> Option<Buf> {
        self.buf.clone()
    }

    /// The bytes it was opened from, if any.
    pub(crate) fn held_bytes(&self) -> Option<&[u8]> {
        self.buf.as_ref().map(|b| (**b).as_ref())
    }

    /// Tests (pg's `test_replace_cache_file`): where the stored id `id` is in the bytes this index
    /// was opened from, and its width; None if no row has it or nothing was opened.
    #[cfg(feature = "oracle")]
    pub(crate) fn stored_id_at(&self, id: u64) -> Option<(u64, usize)> {
        let h = self.held_bytes()?;
        let u16_at = |o: usize| u16::from_le_bytes(h[o..o + 2].try_into().unwrap());
        let u32_at = |o: usize| u32::from_le_bytes(h[o..o + 4].try_into().unwrap());
        let u64_at = |o: usize| u64::from_le_bytes(h[o..o + 8].try_into().unwrap());
        let (table, _) = header_layout(u16_at(52) as usize, u16_at(54) as usize, u32_at(12) as usize);
        let off = (0..u32_at(12) as usize).map(|k| table + SECTION_BYTES * k).find(|&e| u16_at(e) == S_IDS && u16_at(e + 2) == 0).map(|e| u64_at(e + 8))?;
        let width = 1usize << self.ids.code();
        let row = (0..self.ids.len()).find(|&r| self.ids.get(r) == id)?;
        Some((off + (row * width) as u64, width))
    }

    /// Reads every byte of an opened index and checks it against the checksums written by `save`.
    /// An index that was built in memory has nothing to check against and always passes.
    pub fn verify(&self) -> io::Result<()> {
        let (Some(table), Some(buf)) = (&self.table, &self.buf) else { return Ok(()) };
        let b: &[u8] = (**buf).as_ref();
        for (i, &(off, len, want)) in table.iter().enumerate() {
            let s = b.get(off as usize..(off + len) as usize).ok_or_else(|| invalid(format!("index section {i} is out of bounds")))?;
            if crc32fast::hash(s) != want {
                return Err(invalid(format!("index section {i} is corrupt (checksum mismatch)")));
            }
        }
        // The bytes no checksum covers: everything that is neither the checksummed header nor a
        // section (the header's tail, each section's padding) must be zero.
        self.columns.iter().try_for_each(ColumnData::check)?;
        // rows whose extents pass their lengths: ascending, each a row of the segment
        let n_rows = self.rows();
        if self.fields.iter().filter_map(|f| f.ext.as_ref()).any(|(r, _)| !r.windows(2).all(|w| w[0] < w[1]) || r.last().is_some_and(|&r| r as usize >= n_rows)) {
            return Err(invalid("a field's extents are out of order or past its rows"));
        }
        let crc_at = header_layout(self.fields.len(), self.columns.len(), table.len()).1;
        let mut covered: Vec<(usize, usize)> = table.iter().map(|&(o, l, _)| (o as usize, (o + l) as usize)).collect();
        covered.push((0, crc_at + 4));
        covered.sort_unstable();
        let (mut gaps, mut at) = (Vec::with_capacity(covered.len() + 1), 0);
        for (start, end) in covered {
            gaps.push(at..start.max(at));
            at = at.max(end);
        }
        gaps.push(at..b.len());
        if gaps.into_iter().any(|g| b.get(g).is_none_or(|g| g.iter().any(|&x| x != 0))) {
            return Err(invalid("index padding is corrupt (not zero)"));
        }
        Ok(())
    }

    /// Where the held header ends (its checksum included) and which section table entry holds
    /// the ids (the first of their kind, as opening took it): what `exclude_checksum` reads. None
    /// for an index built in memory.
    fn exclude_reads(&self) -> Option<(usize, usize)> {
        let (table, b) = (self.table.as_ref()?, self.held_bytes()?);
        let (at, crc_at) = header_layout(self.fields.len(), self.columns.len(), table.len());
        let u16_at = |o: usize| u16::from_le_bytes([b[o], b[o + 1]]);
        let ids = (0..table.len()).position(|k| (u16_at(at + SECTION_BYTES * k), u16_at(at + SECTION_BYTES * k + 2)) == (S_IDS, 0))?;
        Some((crc_at + 4, ids))
    }

    /// `Segment::exclude_checksum_bytes` of the held bytes; None for an index built in memory.
    pub(crate) fn exclude_checksum_bytes(&self) -> Option<u64> {
        let (head, ids) = self.exclude_reads()?;
        Some(head as u64 + self.table.as_ref()?[ids].1)
    }

    /// `Segment::exclude_checksum` of the held bytes; None for an index built in memory.
    pub(crate) fn exclude_checksum(&self, stop: &dyn Fn() -> bool) -> Option<io::Result<(u64, u32)>> {
        let (head, ids) = self.exclude_reads()?;
        Some(file_checksum_reading(self.held_bytes()?, self.table.as_ref()?, head, Some(ids), stop))
    }

    /// `Segment::written_checksum` of the held bytes; None for an index built in memory.
    pub(crate) fn written_checksum(&self) -> Option<io::Result<(u64, u32)>> {
        let (head, _) = self.exclude_reads()?;
        Some(file_checksum_reading(self.held_bytes()?, self.table.as_ref()?, head, None, &|| false))
    }
}

/// The length and CRC32 of file `b` whose sections `table` lists (offset, bytes, CRC32), reading
/// only its first `head` bytes and section `ids`, if any (checked against its CRC32, `stop` called before
/// each MiB): each other section enters by its listed bytes and CRC32, the padding as zeros.
/// InvalidData for a damaged ids section or a layout `write_to` doesn't write.
fn file_checksum_reading(b: &[u8], table: &[(u64, u64, u32)], head: usize, ids: Option<usize>, stop: &dyn Fn() -> bool) -> io::Result<(u64, u32)> {
    if stop() {
        return Err(crate::interrupted());
    }
    let mut file = crc32fast::Hasher::new();
    file.update(&b[..head]);
    #[cfg(feature = "oracle")]
    crate::oracle::work(head as u64);
    let mut end = head as u64;
    for (k, &(off, len, crc)) in table.iter().enumerate() {
        // each section 8-byte aligned after the one before, the padding zeros: the only layout
        // `write_to` writes
        let at = end.next_multiple_of(8);
        if off != at {
            return Err(invalid(format!("index section {k} is not where its file's layout puts it")));
        }
        file.update(&[0; 8][..(at - end) as usize]);
        end = off.checked_add(len).filter(|&e| e <= b.len() as u64).ok_or_else(|| invalid(format!("index section {k} is out of bounds")))?;
        if Some(k) == ids {
            let mut h = crc32fast::Hasher::new();
            for chunk in b[off as usize..end as usize].chunks(1 << 20) {
                if stop() {
                    return Err(crate::interrupted());
                }
                h.update(chunk);
                #[cfg(feature = "oracle")]
                crate::oracle::work(chunk.len() as u64);
            }
            if h.finalize() != crc {
                return Err(invalid(format!("index section {k} is corrupt (checksum mismatch)")));
            }
        }
        file.combine(&crc32fast::Hasher::new_with_initial_len(crc, len));
    }
    let at = end.next_multiple_of(8);
    file.update(&[0; 8][..(at - end) as usize]);
    if at != b.len() as u64 {
        return Err(invalid("index file's length isn't its sections'"));
    }
    Ok((at, file.finalize()))
}

/// `verify_deep`'s walk of a segment's terms: each read with every access checked, then encoded
/// again, which must give back the stored bytes (the lexicon and its group heads, each term's
/// postings and positions). So the readers, which trust these bytes, only ever meet what a
/// builder wrote.
impl Index {
    /// `verify`, then every term read with checked reads and encoded again (see `Segment::verify_deep`).
    pub(crate) fn verify_deep(&self) -> io::Result<()> {
        self.verify()?;
        self.checks_deep()
    }

    /// `verify_deep`'s checks past `verify`'s (which a segment built in memory has no use for).
    pub(crate) fn checks_deep(&self) -> io::Result<()> {
        self.check_fields()?;
        self.columns.iter().try_for_each(ColumnData::check_deep)?;
        self.check_terms()
    }

    /// Each text field's per-row and per-block arrays against each other: NULL rows have no
    /// length, every block's length class is its shortest row's, the statistics are the lengths'
    /// (what bounds and scores trust), and an extent passes its row's length.
    fn check_fields(&self) -> io::Result<()> {
        let n_rows = self.rows();
        for (i, f) in self.fields.iter().enumerate() {
            let bad = |what: &str| invalid(format!("index field {i}'s {what} is corrupt"));
            let (mut n, mut total) = (0usize, 0u64);
            for b in 0..n_rows.div_ceil(64) {
                let mut least = None;
                for r in b * 64..(b * 64 + 64).min(n_rows) {
                    let dl = f.dl(r);
                    match f.is_null(r) {
                        true if dl != 0 => return Err(bad("lengths")),
                        true => {}
                        false => (n, total, least) = (n + 1, total + dl as u64, Some(least.map_or(dl, |l: u32| l.min(dl)))),
                    }
                }
                if f.blen.get(b).copied() != Some(least.map_or(255, len_class)) {
                    return Err(bad("block length classes"));
                }
            }
            let tail = n_rows % 64;
            if f.nulls.as_ref().is_some_and(|w| tail != 0 && w.last().is_some_and(|&x| x >> tail != 0)) {
                return Err(bad("NULL rows"));
            }
            if f.stats.n != n as f64 || f.stats.total_len != total {
                return Err(bad("statistics"));
            }
            if let Some((rows, ext)) = &f.ext {
                if rows.iter().zip(ext.iter()).any(|(&r, &e)| f.is_null(r as usize) || e <= f.dl(r as usize)) {
                    return Err(bad("extents"));
                }
            }
        }
        Ok(())
    }

    #[inline(never)]
    pub(crate) fn check_terms(&self) -> io::Result<()> {
        #[cfg(test)]
        TERMS_CHECKED.with(|n| n.set(n.get() + 1));
        let n_rows = self.rows();
        let corrupt = |t: usize, what: &str| invalid(format!("index term {t}'s {what} is corrupt"));
        // per field: each row's length (bound bytes) and width (positions)
        let dls: Vec<Vec<u32>> = self.fields.iter().map(|f| (0..n_rows).map(|r| f.dl(r)).collect()).collect();
        let wids: Vec<Vec<u32>> = self
            .fields
            .iter()
            .zip(&dls)
            .map(|(f, dl)| {
                let mut w = dl.clone();
                if let Some((rows, ext)) = &f.ext {
                    rows.iter().zip(ext.iter()).for_each(|(&r, &e)| w[r as usize] = w[r as usize].max(e)); // rows checked at open
                }
                w
            })
            .collect();
        let (mut lw, mut key, mut prev) = (LexWriter::default(), Vec::new(), Vec::new());
        let (mut post, mut pw, mut rows, mut tfs, mut ps) = (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
        let mut at = 0;
        for t in 0..self.n_terms {
            let lex = &self.lex[..];
            let shared = varint_checked(lex, &mut at).ok_or_else(|| corrupt(t, "lexicon entry"))? as usize;
            let len = varint_checked(lex, &mut at).ok_or_else(|| corrupt(t, "lexicon entry"))? as usize;
            let suffix = lex.get(at..at.saturating_add(len)).ok_or_else(|| corrupt(t, "lexicon entry"))?;
            if shared > key.len() {
                return Err(corrupt(t, "lexicon entry"));
            }
            key.truncate(shared);
            key.extend_from_slice(suffix);
            at += len;
            if (t > 0 && key <= prev) || (self.multi() && key.len() < 2) {
                return Err(corrupt(t, "key"));
            }
            let field = key_field(&key, self.multi());
            let f = self.fields.get(field as usize).ok_or_else(|| corrupt(t, "field"))?;
            let m = Meta::read(lex, &mut at, f.pos.is_some(), field);
            if at > lex.len() {
                return Err(corrupt(t, "meta"));
            }
            (rows.clear(), tfs.clear(), ps.clear());
            let df = m.df as usize;
            let read = if df <= 2 {
                m.inline[..df].iter().for_each(|&(r, tf)| (rows.push(r), tfs.push(tf)).1);
                Some(())
            } else {
                self.rows_tfs_checked(&m, &mut rows, &mut tfs)
            };
            let rows_ok = read.is_some() && rows.len() == df && rows.windows(2).all(|w| w[0] < w[1]) && rows.last().is_none_or(|&r| (r as usize) < n_rows) && !rows.iter().any(|&r| f.is_null(r as usize));
            // a tf is at most its row's width: what bounds the positions' bits
            if !rows_ok || rows.iter().zip(&tfs).any(|(&r, &tf)| tf == 0 || tf > wids[field as usize][r as usize].max(1)) {
                return Err(corrupt(t, "postings"));
            }
            if f.pos.is_some() {
                let read = match df <= 2 {
                    true => (0..df).try_for_each(|i| {
                        let (mut p, mut last) = ((m.pos >> (32 * i)) as u32 as usize, 0u32);
                        (0..tfs[i]).try_for_each(|_| {
                            last = last.checked_add(u32::try_from(varint_checked(lex, &mut p)?).ok()?)?;
                            ps.push(last);
                            Some(())
                        })
                    }),
                    false => self.positions_checked(f, &m, &tfs, &mut ps),
                };
                // every position below its row's width (its length, or its positions' extent)
                let mut i = 0;
                let inside = rows.iter().zip(&tfs).all(|(&r, &tf)| {
                    let w = wids[field as usize][r as usize];
                    let ok = ps.get(i..i + tf as usize).is_some_and(|p| p.iter().all(|&p| p < w));
                    i += tf as usize;
                    ok
                });
                if read.is_none() || !inside {
                    return Err(corrupt(t, "positions"));
                }
            }
            // encoded again: the same meta, postings and positions
            post.clear();
            let mut again = write_term(&rows, &tfs, &dls[field as usize], f.stats.avgdl, f.stats.params, &mut post);
            (again.off, again.pos, again.field) = (m.off, m.pos, m.field);
            fn stored(words: &[u64], from: u64, n: usize) -> &[u64] {
                words.get(from as usize..).and_then(|w| w.get(..n)).unwrap_or(&[])
            }
            if again != m || (df > 2 && stored(&self.post, m.off, post.len()) != &post[..]) {
                return Err(corrupt(t, "postings"));
            }
            if let (Some(pos), true) = (&f.pos, df > 2) {
                pw.clear();
                write_positions(&rows, &tfs, &ps, &wids[field as usize], &mut pw);
                if stored(pos, m.pos, pw.len()) != &pw[..] {
                    return Err(corrupt(t, "positions"));
                }
            }
            lw.push(&key, &again, f.pos.is_some().then_some(&ps[..]))?;
            std::mem::swap(&mut key, &mut prev);
            key.clone_from(&prev);
        }
        if lw.bytes[..] != self.lex[..] || lw.heads[..] != self.lex_heads[..] {
            return Err(invalid("index lexicon is corrupt"));
        }
        Ok(())
    }

    /// Term `m`'s rows and tfs (it is in more than two rows), every read checked: None where the
    /// bytes don't fit what its meta says.
    #[inline(never)]
    fn rows_tfs_checked(&self, m: &Meta, rows: &mut Vec<u32>, tfs: &mut Vec<u32>) -> Option<()> {
        let (df, n_rows) = (m.df as usize, self.rows());
        let blocks = n_rows.div_ceil(64);
        if df > n_rows {
            return None;
        }
        let w = &mut self.post.get(m.off as usize..)?;
        match m.kind & FORM_MASK {
            FORM_BITMAP => {
                for (b, &x) in take_checked(w, blocks)?.iter().enumerate() {
                    let mut x = x;
                    while x != 0 && rows.len() <= df {
                        rows.push((b * 64 + x.trailing_zeros() as usize) as u32);
                        x &= x - 1;
                    }
                }
                take_checked(w, blocks.div_ceil(8).div_ceil(2))?;
            }
            FORM_BYTES => {
                let present = bits::as_u8(take_checked(w, blocks.div_ceil(8))?);
                let at = bits::as_u32(take_checked(w, blocks.div_ceil(8) + 1)?);
                let groups = bits::as_u8(take_checked(w, (*at.get(2 * blocks.div_ceil(8))? as usize).div_ceil(8) + 1)?);
                let mut n = 0;
                for (b, &p) in present.iter().take(blocks).enumerate() {
                    let mut p = p;
                    while p != 0 && rows.len() <= df {
                        let k = p.trailing_zeros() as usize;
                        p &= p - 1;
                        let mut g = *groups.get(n)?;
                        n += 1;
                        while g != 0 {
                            rows.push((b * 64 + k * 8 + g.trailing_zeros() as usize) as u32);
                            g &= g - 1;
                        }
                    }
                }
            }
            0 => {
                let l = m.l as u32;
                if !(SHIFT..32).contains(&l) {
                    return None;
                }
                let s = ef_samples(m.kind & DENSE != 0, l);
                let (lw, hw, sw) = Ef::words(df, n_rows, l, s);
                let (low, high) = (take_checked(w, lw)?, take_checked(w, hw)?);
                take_checked(w, sw)?;
                for (wi, &x) in high.iter().enumerate() {
                    let mut x = x;
                    while x != 0 && rows.len() < df {
                        let (p, i) = (wi * 64 + x.trailing_zeros() as usize, rows.len());
                        x &= x - 1;
                        let v = ((p - i) as u64) << l | bits::get(low, i * l as usize, l) as u64; // i < df: inside `low`
                        rows.push(u32::try_from(v).ok()?);
                    }
                }
            }
            _ => return None,
        }
        let (esc, big) = (m.n_esc as usize, m.n_big as usize);
        let table = |big: &[u64], j: &mut usize, i: usize| -> Option<u32> {
            let x = *big.get(*j)?;
            *j += 1;
            ((x >> 32) as usize == i).then_some(x as u32)
        };
        match m.kind & TF_MASK {
            TF_SMALL => {
                let codes = take_checked(w, (2 * df).div_ceil(64))?;
                take_checked(w, df.div_ceil(256).div_ceil(2))?;
                let (nibs, big) = (take_checked(w, (4 * esc).div_ceil(64))?, take_checked(w, big)?);
                let (mut e, mut j) = (0, 0);
                for i in 0..df {
                    tfs.push(match bits::get(codes, 2 * i, 2) {
                        c @ 0..3 => c + 1,
                        _ if e >= esc => return None,
                        _ => {
                            e += 1;
                            match bits::get(nibs, 4 * (e - 1), 4) {
                                15 => table(big, &mut j, i)?,
                                v => 4 + v,
                            }
                        }
                    });
                }
            }
            TF_BYTES => {
                let (bytes, big) = (take_checked(w, df.div_ceil(8))?, take_checked(w, big)?);
                let mut j = 0;
                for i in 0..df {
                    tfs.push(match bits::get(bytes, 8 * i, 8) {
                        255 => table(big, &mut j, i)?,
                        v => v,
                    });
                }
            }
            0 => tfs.resize(df, 1),
            _ => return None,
        }
        Some(())
    }

    /// The positions of term `m`'s postings (in more than two rows), whose tfs are `tfs`, every read
    /// checked.
    #[inline(never)]
    fn positions_checked(&self, f: &FieldData, m: &Meta, tfs: &[u32], out: &mut Vec<u32>) -> Option<()> {
        let (chunks, data) = f.pos.as_ref()?.get(m.pos as usize..)?.split_at_checked(tfs.len().div_ceil(64))?;
        let n_bits = data.len() * 64;
        let get = |p: usize, w: u32| (p.checked_add(w as usize)? <= n_bits).then(|| bits::get(data, p, w));
        for (c, tfs) in tfs.chunks(64).enumerate() {
            let (mut bit, width) = ((chunks[c] & (!0 >> 8)) as usize, (chunks[c] >> 56) as u32);
            for &tf in tfs {
                if !(1..=32).contains(&width) || tf.ilog2() > width {
                    return None;
                }
                if tf == 1 {
                    out.push(get(bit, width)?);
                    bit += width as usize;
                    continue;
                }
                // as `read_pos`: the low parts, then the high parts in unary
                let l = (width - tf.ilog2()) as usize;
                let high_at = bit.checked_add(tf as usize * l)?;
                let end = high_at.checked_add(tf as usize + (1 << tf.ilog2()))?;
                if end > n_bits {
                    return None;
                }
                let (mut k, mut from) = (0usize, high_at);
                while k < tf as usize && from < end {
                    let left = end - from; // bits of this posting still to read; `from` < `end` <= the data's
                    let mut w = bits::window(data, from) & if left >= 64 { !0 } else { (1u64 << left) - 1 };
                    while w != 0 && k < tf as usize {
                        let p = from + w.trailing_zeros() as usize;
                        w &= w - 1;
                        let low = if l > 0 { get(bit + k * l, l as u32)? } else { 0 };
                        out.push(((p - high_at - k) as u32) << l | low);
                        k += 1;
                    }
                    from += 64;
                }
                if k < tf as usize {
                    return None;
                }
                bit = end;
            }
        }
        // each row's positions ascending (equal ones allowed)
        let mut at = 0;
        tfs.iter().all(|&tf| {
            let ok = out[at..at + tf as usize].windows(2).all(|w| w[0] <= w[1]);
            at += tf as usize;
            ok
        })
        .then_some(())
    }
}

/// The first `n` words of `w`, which then starts after them; None if it has fewer.
fn take_checked<'a>(w: &mut &'a [u64], n: usize) -> Option<&'a [u64]> {
    let (head, rest) = w.split_at_checked(n)?;
    *w = rest;
    Some(head)
}

/// A walk over a segment's terms in ascending order.
pub(crate) struct TermIter<'a> {
    idx: &'a Index,
    pos: usize,
    left: usize,
    term: Vec<u8>,
}

impl TermIter<'_> {
    /// Moves to the next term; `term` then names it.
    pub(crate) fn next(&mut self) -> Option<Meta> {
        self.advance()?;
        let (positions, field) = self.entry();
        Some(Meta::read(&self.idx.lex, &mut self.pos, positions, field))
    }

    /// `next` for a caller with no use for the term's statistics: how many leading bytes the term
    /// keeps of the one this walk read before it.
    pub(crate) fn next_name(&mut self) -> Option<usize> {
        let shared = self.advance()?;
        let (positions, _) = self.entry();
        Meta::skip(&self.idx.lex, &mut self.pos, positions);
        Some(shared)
    }

    /// Reads the next term's name, up to its statistics: how many leading bytes it keeps. (Inlined, and
    /// apart from what reads the statistics: handed on together, the two cost `next` 7% more instructions
    /// on x86-64, in a VACUUM's merge.)
    #[inline(always)]
    fn advance(&mut self) -> Option<usize> {
        self.left = self.left.checked_sub(1)?;
        let lex = &self.idx.lex;
        let shared = get_varint(lex, &mut self.pos) as usize;
        let len = get_varint(lex, &mut self.pos) as usize;
        self.term.truncate(shared);
        self.term.extend_from_slice(lex.get(self.pos..self.pos.saturating_add(len)).unwrap_or(&[]));
        self.pos = self.pos.saturating_add(len);
        Some(shared)
    }

    /// Whether the term's statistics have positions, and its field.
    #[inline(always)]
    fn entry(&self) -> (bool, u16) {
        let field = key_field(&self.term, self.idx.multi());
        (self.idx.fields.get(field as usize).is_some_and(|f| f.pos.is_some()), field)
    }

    /// How many terms `next` has yet to give.
    pub(crate) fn left(&self) -> usize {
        self.left
    }

    pub(crate) fn term(&self) -> &[u8] {
        &self.term
    }

    /// This walk with no terms left.
    pub(crate) fn past_end(mut self) -> Self {
        self.left = 0;
        self
    }

    /// Moves this walk to the first term, its key buffer kept.
    pub(crate) fn restart(&mut self) {
        (self.pos, self.left) = (0, self.idx.n_terms);
        self.term.clear();
    }

    /// Moves this walk to the first term >= `from` (`terms_from`), its key buffer kept.
    pub(crate) fn seek(&mut self, from: &[u8]) {
        let idx = self.idx;
        let g = idx.groups_upto(from).saturating_sub(1);
        self.pos = idx.lex_heads.get(g).map_or(0, |&at| at as usize);
        self.left = idx.n_terms.saturating_sub(g * LEX_GROUP);
        self.term.clear();
        loop {
            let before = (self.pos, self.left);
            if self.next_name().is_none() || self.term() >= from {
                (self.pos, self.left) = before;
                return;
            }
        }
    }

    /// Ends this walk: no terms left.
    pub(crate) fn finish(&mut self) {
        self.left = 0;
    }


    /// For a caller with no use for terms that start with the current term's first `n` bytes: skips
    /// the groups that hold nothing else. Such terms in the group this stops in are still read.
    pub(crate) fn skip_groups(&mut self, n: usize) {
        let idx = self.idx;
        // Terms are sorted: if a later group's first term starts with those bytes, so does every term up to it.
        let next = (idx.n_terms - self.left).div_ceil(LEX_GROUP); // the group after the current term's
        let run = (next..idx.lex_heads.len()).take_while(|&g| idx.head(g).starts_with(&self.term[..n.min(self.term.len())])).count();
        if run > 0 {
            let last = next + run - 1;
            (self.pos, self.left) = (idx.lex_heads[last] as usize, idx.n_terms.saturating_sub(last * LEX_GROUP));
        }
    }
}

/// Where an assembler's postings (or positions) go: memory, or a file. In a segment file being
/// assembled, the first of the two in the file (see `PLACE`) is written straight into it and the
/// other to a temporary file, copied in at the end; either way one term at a time is in memory.
enum Words {
    Mem(Vec<u64>),
    File { w: BufWriter<ScratchFile>, path: PathBuf, words: u64, crc: crc32fast::Hasher },
}

impl Words {
    fn len(&self) -> u64 {
        match self {
            Words::Mem(v) => v.len() as u64,
            Words::File { words, .. } => *words,
        }
    }

    fn put(&mut self, more: &[u64]) -> io::Result<()> {
        match self {
            Words::Mem(v) => v.extend_from_slice(more),
            Words::File { w, words, crc, .. } => {
                w.write_all(as_bytes(more))?;
                crc.update(as_bytes(more));
                *words += more.len() as u64;
            }
        }
        Ok(())
    }
}

/// One section of a segment file about to be written: bytes at hand, a file of them, or bytes
/// already written in place; the last two with their length in bytes and checksum.
enum Part<'a> {
    Bytes(&'a [u8]),
    Owned(Vec<u8>),
    File(&'a Path, u64, u32),
    Written(u64, u32),
}

impl Part<'_> {
    fn len(&self) -> u64 {
        match self {
            Part::Bytes(s) => s.len() as u64,
            Part::Owned(s) => s.len() as u64,
            Part::File(_, len, _) | Part::Written(len, _) => *len,
        }
    }

    fn len_crc(&self) -> (u64, u32) {
        #[cfg(feature = "oracle")]
        if let Part::Bytes(s) = self {
            crate::oracle::op(s.len());
        }
        match self {
            Part::Bytes(s) => (s.len() as u64, crc32fast::hash(s)),
            Part::Owned(s) => (s.len() as u64, crc32fast::hash(s)),
            Part::File(_, len, crc) | Part::Written(len, crc) => (*len, *crc),
        }
    }
}

impl Part<'_> {
    /// `len_crc`, an in-memory section's checksum taken a mebibyte at a time, `tick` told first.
    fn len_crc_ticked(&self, tick: &mut dyn FnMut(usize) -> bool) -> io::Result<(u64, u32)> {
        let s = match self {
            Part::Bytes(s) => *s,
            Part::Owned(s) => &s[..],
            Part::File(..) | Part::Written(..) => return Ok(self.len_crc()),
        };
        let mut crc = crc32fast::Hasher::new();
        for chunk in s.chunks(1 << 20) {
            if tick(chunk.len()) {
                return Err(crate::interrupted());
            }
            crc.update(chunk);
            #[cfg(feature = "oracle")]
            crate::oracle::op(chunk.len());
        }
        Ok((s.len() as u64, crc.finalize()))
    }
}

/// A reader that tells `tick` of each read first; a stop is an error `io::copy` doesn't retry
/// (never `Interrupted`, which it would), noted in `stopped`.
struct TickedRead<'t, R> {
    r: R,
    tick: &'t mut dyn FnMut(usize) -> bool,
    stopped: bool,
}

impl<R: io::Read> io::Read for TickedRead<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if (self.tick)(buf.len()) {
            self.stopped = true;
            return Err(io::Error::other("the merge was stopped"));
        }
        let n = self.r.read(buf)?;
        #[cfg(feature = "oracle")]
        crate::oracle::op(n);
        Ok(n)
    }
}

/// `write_parts`, every section written or copied a mebibyte (a read) at a time, `tick` told of
/// each first (R7, F11): `Interrupted` once it says stop.
fn write_parts_ticked<'a>(w: &mut impl Write, parts: impl Iterator<Item = Part<'a>>, tick: &mut dyn FnMut(usize) -> bool) -> io::Result<()> {
    fn bytes(w: &mut impl Write, s: &[u8], tick: &mut dyn FnMut(usize) -> bool) -> io::Result<u64> {
        for chunk in s.chunks(1 << 20) {
            if tick(chunk.len()) {
                return Err(crate::interrupted());
            }
            w.write_all(chunk)?;
            #[cfg(feature = "oracle")]
            crate::oracle::op(chunk.len());
        }
        Ok(s.len() as u64)
    }
    for part in parts {
        let len = match &part {
            Part::Bytes(s) => bytes(w, s, tick)?,
            Part::Owned(s) => bytes(w, s, tick)?,
            Part::File(path, len, _) => {
                let mut r = TickedRead { r: File::open(path)?, tick: &mut *tick, stopped: false };
                match io::copy(&mut r, w) {
                    Ok(_) => {}
                    Err(_) if r.stopped => return Err(crate::interrupted()),
                    Err(e) => return Err(e),
                }
                *len
            }
            Part::Written(len, _) => *len,
        };
        w.write_all(&[0; 8][..(len.next_multiple_of(8) - len) as usize])?;
    }
    Ok(())
}

/// Writes the sections after the header, in file order, each 8-byte aligned. A `Written` part must
/// be the first non-empty one, with `w` just past it.
fn write_parts(w: &mut impl Write, parts: Vec<Part>) -> io::Result<()> {
    for part in parts {
        let len = match &part {
            Part::Bytes(s) => {
                w.write_all(s)?;
                s.len() as u64
            }
            Part::Owned(s) => {
                w.write_all(s)?;
                s.len() as u64
            }
            Part::File(path, len, _) => {
                io::copy(&mut File::open(path)?, w)?;
                *len
            }
            Part::Written(len, _) => *len,
        };
        #[cfg(feature = "oracle")]
        if !matches!(part, Part::Written(..)) {
            crate::oracle::op(len as usize);
        }
        w.write_all(&[0; 8][..(len.next_multiple_of(8) - len) as usize])?;
    }
    Ok(())
}

/// What one field's terms are encoded against: its rows' lengths in their final order, and its
/// parameters.
struct FieldEnc {
    params: Params,
    avgdl: f64,     // of its non-NULL rows: what its bound bytes are computed under
    dl: Arc<[u32]>, // per row
    wid: Arc<[u32]>, // per row, the larger of its length and its positions' extent
    positions: bool,
}

/// What terms are encoded against: a segment's fields. Cheap to clone, so that several threads can
/// encode terms for one assembler. Its arrays are allocated infallibly, as W0's always were
/// (F20: an `Arc<Vec<u32>>` a field cost W0's merge 0.66% more instructions).
#[derive(Clone)]
pub(crate) struct Encoder {
    fields: Arc<[FieldEnc]>,
}

/// Terms an `Encoder` encoded, in ascending order, for an assembler to append. Offsets in their
/// metas count from the start of `post` and of their field's `pos` here.
#[derive(Default)]
pub(crate) struct Encoded {
    post: Vec<u64>,
    pos: Vec<Vec<u64>>, // per field
    names: Vec<u8>,
    inline: Vec<u32>, // positions of the terms in at most 2 rows, which the lexicon holds
    terms: Vec<(Meta, usize, usize)>, // each term's meta, and where its name and its inline positions end
}

impl Encoded {
    pub(crate) fn clear(&mut self) {
        self.post.clear();
        self.pos.iter_mut().for_each(Vec::clear);
        self.names.clear();
        self.inline.clear();
        self.terms.clear();
    }
}

impl Encoded {
    /// An empty batch whose vectors are reserved at exactly these sizes (C1: a prepared merge's
    /// batch bound, its share per vector): names' bytes, terms, postings' words, inline
    /// positions, and each field's positions' words (fields up to the last listed).
    pub(crate) fn reserved(names: usize, terms: usize, post: usize, inline: usize, pos: &[(u16, u64)]) -> io::Result<Encoded> {
        let mut e = Encoded::default();
        let oom = |_| io::Error::new(io::ErrorKind::OutOfMemory, "a merge batch's buffers");
        e.names.try_reserve_exact(names).map_err(oom)?;
        e.terms.try_reserve_exact(terms).map_err(oom)?;
        e.post.try_reserve_exact(post).map_err(oom)?;
        e.inline.try_reserve_exact(inline).map_err(oom)?;
        if let Some(&(last, _)) = pos.last() {
            e.pos.try_reserve_exact(last as usize + 1).map_err(oom)?;
            e.pos.resize_with(last as usize + 1, Vec::new);
            for &(f, words) in pos {
                e.pos[f as usize].try_reserve_exact(words as usize).map_err(oom)?;
            }
        }
        Ok(e)
    }

    /// Its first term's name (empty if it has none).
    #[cfg_attr(not(feature = "oracle"), allow(dead_code))]
    pub(crate) fn first_name(&self) -> &[u8] {
        &self.names[..self.terms.first().map_or(0, |t| t.1)]
    }

    /// The bytes its vectors hold: what a batch's bound must cover (`oracle::take_batches`).
    pub(crate) fn bytes(&self) -> u64 {
        (self.names.len() + self.terms.len() * std::mem::size_of::<(Meta, usize, usize)>() + 8 * self.post.len() + 4 * self.inline.len() + self.pos.len() * std::mem::size_of::<Vec<u64>>() + 8 * self.pos.iter().map(Vec::len).sum::<usize>()) as u64
    }

    /// The bytes its vectors have reserved.
    pub(crate) fn reserved_bytes(&self) -> u64 {
        (self.names.capacity() + self.terms.capacity() * std::mem::size_of::<(Meta, usize, usize)>() + 8 * self.post.capacity() + 4 * self.inline.capacity() + self.pos.capacity() * std::mem::size_of::<Vec<u64>>() + 8 * self.pos.iter().map(Vec::capacity).sum::<usize>()) as u64
    }
}

/// Why a prepared merge's encoder gave up on a term.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EncodeStop {
    /// Its ticker said stop.
    Stopped,
    /// The batch's reserved vectors lack the room the term's bound needs (`merge-batch-bound`).
    Overrun,
}

impl Encoder {
    /// `term` for a prepared merge (R7, C1): checks first that the batch's reserved vectors have
    /// room for the term at its bound (`term_words_bound`, `positions_words_bound`), so encoding
    /// never grows them; reports its work to `t`. `widest` is its field's widest live row
    /// (`FieldShape::widest`), by which the sizing pass reserved each term's room: no term it
    /// reserved for is refused, and one past the room is, the bound being no smaller than by the
    /// term's own rows.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn term_ticked(&self, out: &mut Encoded, name: &[u8], rows: &[u32], tfs: &[u32], positions: &[u32], widest: u32, t: &mut impl Ticker) -> Result<(), EncodeStop> {
        let field = key_field(name, self.fields.len() > 1);
        let f = &self.fields[field as usize];
        let room = |len: usize, cap: usize, need: usize| cap - len >= need;
        let (mut ones, mut big, mut max_tf) = (true, 0usize, 0u32);
        // the term's tfs scanned a tick's worth at a time, counted across terms (F11)
        chunked(rows.len(), t, |p| {
            for &tf in &tfs[p] {
                ones &= tf == 1;
                big += (tf >= 255) as usize;
                max_tf = max_tf.max(tf);
            }
        })
        .ok_or(EncodeStop::Stopped)?;
        let post_need = term_words_bound(rows.len(), f.dl.len(), ones, big);
        let mut ok = room(out.names.len(), out.names.capacity(), name.len()) && room(out.terms.len(), out.terms.capacity(), 1) && room(out.post.len(), out.post.capacity(), post_need);
        let packed = f.positions && rows.len() > 2;
        if packed {
            let need = positions_words_bound(rows.len(), positions.len(), max_tf, widest);
            ok &= out.pos.get(field as usize).is_some_and(|p| room(p.len(), p.capacity(), need));
        } else if f.positions {
            ok &= room(out.inline.len(), out.inline.capacity(), positions.len());
        }
        if !ok {
            return Err(EncodeStop::Overrun);
        }
        let mut meta = write_term_ticked(rows, tfs, &f.dl, f.avgdl, f.params, &mut out.post, t).ok_or(EncodeStop::Stopped)?;
        meta.field = field;
        if packed {
            meta.pos = out.pos[field as usize].len() as u64;
            if !write_positions_ticked(rows, tfs, positions, &f.wid, &mut out.pos[field as usize], t) {
                return Err(EncodeStop::Stopped);
            }
        } else if f.positions {
            let inline = &mut out.inline;
            chunked(positions.len(), t, |p| inline.extend_from_slice(&positions[p])).ok_or(EncodeStop::Stopped)?;
        }
        out.names.extend_from_slice(name);
        out.terms.push((meta, out.names.len(), out.inline.len()));
        Ok(())
    }

    /// Encodes a term, `name` being its lexicon key: its rows ascending, a tf for each and, if its
    /// field stores positions, each row's positions ascending, back to back. Terms must come in
    /// ascending order.
    pub(crate) fn term(&self, out: &mut Encoded, name: &[u8], rows: &[u32], tfs: &[u32], positions: &[u32]) {
        let field = key_field(name, self.fields.len() > 1);
        let f = &self.fields[field as usize];
        let mut meta = write_term(rows, tfs, &f.dl, f.avgdl, f.params, &mut out.post);
        meta.field = field;
        if f.positions {
            if rows.len() > 2 {
                if out.pos.len() <= field as usize {
                    out.pos.resize_with(field as usize + 1, Vec::new);
                }
                meta.pos = out.pos[field as usize].len() as u64;
                write_positions(rows, tfs, positions, &f.wid, &mut out.pos[field as usize]);
            } else {
                out.inline.extend_from_slice(positions);
            }
        }
        out.names.extend_from_slice(name);
        out.terms.push((meta, out.names.len(), out.inline.len()));
    }
}

/// One field's rows for an assembler, in their final order.
pub(crate) struct FieldInput {
    pub(crate) cfg: FieldCfg,
    pub(crate) dl: Vec<u32>,
    pub(crate) nulls: Option<Vec<bool>>,
    pub(crate) ext: Vec<(u32, u32)>, // (row, extent), rows ascending, where the extent passes the length
}

/// R14 class A3 (`Segment::metadata_bytes`): the most heap `Segment::from_bytes` holds at once
/// for these bytes, from the header and the texts' lengths alone: the section table read
/// (`entries`) or the `Arc` the index then moves into, whichever is larger, beside the table
/// kept, the fields with their analyzer texts, the columns and a range column's inner kind. Err
/// where opening refuses the header.
pub(crate) fn metadata_bytes(h: &[u8]) -> io::Result<Metadata> {
    if h.len() < FIELDS_AT || &h[..8] != MAGIC {
        return Err(invalid("not a bitbm25 index"));
    }
    let u16_at = |o: usize| u16::from_le_bytes(h[o..o + 2].try_into().unwrap());
    let u32_at = |o: usize| u32::from_le_bytes(h[o..o + 4].try_into().unwrap());
    let u64_at = |o: usize| u64::from_le_bytes(h[o..o + 8].try_into().unwrap());
    let version = u32_at(8);
    if version != VERSION {
        return Err(crate::incompatible("segment", version, crate::SEGMENT_FORMATS));
    }
    let (n_secs, shift, flags) = (u32_at(12) as usize, u32_at(16), u32_at(20));
    let (n_fields, n_cols) = (u16_at(52) as usize, u16_at(54) as usize);
    if n_fields > MAX_FIELDS || n_cols > MAX_COLUMNS || n_secs > MAX_SECTIONS {
        return Err(invalid(format!("index header counts out of range: {n_fields} fields, {n_cols} columns, {n_secs} sections")));
    }
    let (table, crc_at) = header_layout(n_fields, n_cols, n_secs);
    if h.len() < (crc_at + 4).next_multiple_of(8) {
        return Err(invalid("index header is truncated"));
    }
    if u32_at(crc_at) != crc32fast::hash(&h[..crc_at]) {
        return Err(invalid("index header is corrupt (checksum mismatch)"));
    }
    if shift != SHIFT || flags & !0x31 != 0 {
        return Err(invalid(format!("index built with block shift {shift}, flags {flags}")));
    }
    // each field's texts: the first texts section listed for it, two lengths and their bytes, in
    // one pass over the section table: work in sections, not sections times fields (the
    // inserter's planning reads this under its hold-off with no stop inside: write-path finding 2)
    let mut seen = [0u64; MAX_FIELDS / 64];
    let mut texts = 0usize;
    for k in 0..n_secs {
        let e = table + SECTION_BYTES * k;
        let i = u16_at(e + 2) as usize;
        if u16_at(e) == S_TEXTS && i < n_fields && seen[i / 64] & (1 << (i % 64)) == 0 {
            seen[i / 64] |= 1 << (i % 64);
            let (off, len) = (u64_at(e + 8) as usize, u64_at(e + 16) as usize);
            let b = h.get(off..off.saturating_add(len)).unwrap_or(&[]);
            let n1 = b.get(..4).map_or(0, |x| u32::from_le_bytes(x.try_into().unwrap()) as usize).min(b.len().saturating_sub(4));
            let rest = b.get(4 + n1..).unwrap_or(&[]);
            let n2 = rest.get(..4).map_or(0, |x| u32::from_le_bytes(x.try_into().unwrap()) as usize).min(rest.len().saturating_sub(4));
            texts += n1 + n2;
        }
    }
    let ranges = (0..n_cols).filter(|&c| (17..=26).contains(&u16_at(FIELDS_AT + FIELD_BYTES * n_fields + COLUMN_BYTES * c))).count();
    let entries = n_secs * std::mem::size_of::<((u16, u16), (u64, u64, u32), u16)>();
    let arc = 2 * std::mem::size_of::<usize>() + std::mem::size_of::<Index>();
    let kept = n_secs * std::mem::size_of::<(u64, u64, u32)>() + n_fields * std::mem::size_of::<FieldData>() + texts + n_cols * std::mem::size_of::<ColumnData>() + ranges * std::mem::size_of::<crate::ColumnKind>();
    Ok(Metadata { kept: kept as u64, opening: entries as u64, arc: arc as u64 })
}

/// What opening a header allocates (R14 class A3): `kept` stays with the segment, with its `Arc`
/// and `Index` (`arc`); `opening` (the section entries) is scratch freed before `from_bytes`
/// returns, which never overlaps the `Arc`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Metadata {
    pub(crate) kept: u64,
    pub(crate) opening: u64,
    pub(crate) arc: u64,
}

impl Metadata {
    /// The most opening holds at once.
    pub(crate) fn peak(self) -> u64 {
        self.kept + self.opening.max(self.arc)
    }

    /// What the opened segment retains.
    pub(crate) fn retained(self) -> u64 {
        self.kept + self.arc
    }
}

/// One output field as a prepared merge's estimate sees it (R14 E4–E6).
pub(crate) struct FieldShape {
    pub(crate) positions: bool,
    pub(crate) nulls: bool,
    /// Live rows whose positions' extent passes their length.
    pub(crate) ext: usize,
    /// Its widest live row: the larger of a length and a positions' extent.
    pub(crate) widest: u32,
    /// Its analyzers' text forms' bytes (`FieldCfg::texts`, without the lengths).
    pub(crate) texts: usize,
}

/// How many sections a segment of these fields and `columns` columns has (`Assembler::section_count`).
pub(crate) fn sections_of(fields: &[FieldShape], columns: usize) -> usize {
    4 + fields.iter().map(|f| 3 + f.positions as usize + f.nulls as usize + 2 * (f.ext > 0) as usize).sum::<usize>() + 4 * columns
}

/// The bytes of a segment's header, padded: `to_file`'s placeholder and `complete_file`'s header.
pub(crate) fn header_bytes(fields: usize, columns: usize, sections: usize) -> usize {
    (header_layout(fields, columns, sections).1 + 4).next_multiple_of(8)
}

/// R14 E5: the assembler's shared arrays, each field's lengths and widths (`new_exact`), and
/// their table.
pub(crate) fn field_copies_bytes(fields: usize, live: usize) -> u64 {
    // two `Arc<[u32]>` a field (lengths, widths): the counts after the two counters, rounded up
    // to the counters' alignment; the fields' `Arc<[FieldEnc]>` likewise
    (fields * (2 * (4 * live + 16).next_multiple_of(8) + std::mem::size_of::<FieldEnc>()) + 16) as u64
}

/// R14 E4's per-field inputs' own table.
pub(crate) fn field_inputs_bytes(fields: usize) -> u64 {
    (fields * std::mem::size_of::<FieldInput>()) as u64
}

/// R14 E6 (C21): what `complete_file` holds at once: every field's arrays (`field_arrays`: packed
/// lengths at most 4 bytes a row, block classes, the NULL bitmap, the unzipped extents, the text
/// forms as `texts` grows them), the closed sections, the parts and section table, the field
/// heads, the column table and the header itself. The ids' packed copy is E3's.
pub(crate) fn finalization_bound(fields: &[FieldShape], columns: usize, live: usize) -> u64 {
    type Arrays = (Column, Vec<u8>, Option<Vec<u64>>, Option<(Vec<u32>, Vec<u32>)>, Stats);
    let sections = sections_of(fields, columns);
    let per_field: usize = fields
        .iter()
        .map(|f| 4 * live + live.div_ceil(64) + if f.nulls { 8 * live.div_ceil(64) } else { 0 } + 8 * f.ext + 3 * (8 + f.texts) + 16)
        .sum();
    let tables = fields.len() * (std::mem::size_of::<Arrays>() + std::mem::size_of::<Closed>() + std::mem::size_of::<FieldHead>())
        + sections * (std::mem::size_of::<(u16, u16, Part)>() + std::mem::size_of::<(u16, u16, u64, u32)>())
        + columns * std::mem::size_of::<(&ColumnSpec, bool, [u16; 4])>();
    (per_field + tables + header_bytes(fields.len(), columns, sections)) as u64
}

/// Its analyzers' text forms' bytes.
pub(crate) fn texts_len(cfg: &FieldCfg) -> usize {
    cfg.analyzer.len() + cfg.search_analyzer.len()
}

/// R14 E9's iterator: its state, without its key.
pub(crate) const TERM_ITER_BYTES: usize = std::mem::size_of::<TermIter<'static>>();

/// R14 E12's section writer: the 1 MiB buffer `to_file` gives each open section file, and its path.
pub(crate) const SECTION_WRITER_BYTES: usize = (1 << 20) + 512;

impl Meta {
    /// For a merge's sizing pass, without decoding: whether every tf is 1, and at most how many
    /// tfs are 255 or more (C1: `term_words_bound`'s input).
    pub(crate) fn tf_shape(&self) -> (bool, usize) {
        if self.df <= 2 {
            let tfs = self.inline[..self.df as usize].iter().map(|&(_, tf)| tf);
            return (tfs.clone().all(|tf| tf == 1), tfs.filter(|&tf| tf >= 255).count());
        }
        match self.kind & TF_MASK {
            0 => (true, 0),
            _ => (false, self.n_big as usize), // two-bit codes: tfs of 19 and more; bytes: 255 and more
        }
    }
}

/// What a prepared merge reserves its assembler at (R14 E12), from the sizing pass.
pub(crate) struct AsmReserve {
    /// The lexicon's bytes at most (each term's `lex_entry_bound`, summed).
    pub(crate) lex_bytes: usize,
    /// The terms at most, for the group heads.
    pub(crate) terms: usize,
    /// The longest output key at most (the previous key `LexWriter` keeps).
    pub(crate) longest_key: usize,
    /// Each field's positions' words at most (only fields after the first are held in memory).
    pub(crate) pos_words: Vec<usize>,
}

/// The most bytes one lexicon entry takes: its two length varints and key, then its meta (at
/// most 38 bytes: `Meta::write`) and inline positions' gaps (a count varint each posting, a
/// varint each position, at most 5 bytes: they are u32).
pub(crate) fn lex_entry_bound(key: usize, inline_positions: usize) -> usize {
    key + 2 * varint_len(key as u64) + 38 + 5 * inline_positions
}

/// Puts a segment together from its rows (already in their final order) and then each term's
/// postings, terms in ascending order.
pub(crate) struct Assembler {
    order: Order,
    meta: SegMeta,
    enc: Encoder,
    inputs: Vec<FieldInput>,
    columns: Vec<crate::column::Out>,
    ids: Vec<u64>,
    post: Words,
    pos: Vec<Option<Words>>, // per field, if it stores them
    scratch: Encoded,        // the term being added by `term`
    lex: LexWriter,
    file: Option<SegFile>,
}

/// A segment file being assembled: where it is written, where it goes when done, and a directory
/// for the section that is copied in at the end.
struct SegFile {
    tmp: Created,
    path: PathBuf,
    _spill: TempDir,
}

/// A file this process created, removed when dropped (a failed build leaves nothing for the next
/// to refuse) unless it was published.
struct Created(PathBuf);

impl Created {
    /// The file was renamed into place: nothing is left to remove.
    fn published(mut self) {
        self.0 = PathBuf::new();
    }
}

impl Drop for Created {
    fn drop(&mut self) {
        if !self.0.as_os_str().is_empty() {
            let _ = std::fs::remove_file(&self.0);
        }
    }
}

/// A directory this process made for its own temporary files, removed with them when dropped; and
/// the bytes its scratch files grew by (feature `measure`).
pub(crate) struct TempDir(pub(crate) PathBuf, pub(crate) Held);

impl TempDir {
    /// A new directory in `dir`, named so that no other file, nor another of ours, is touched.
    pub(crate) fn new_in(dir: &Path, what: &str) -> io::Result<TempDir> {
        Self::new_in_held(dir, what, Held::default())
    }

    /// `new_in`, its scratch files counted against `held` (a prepared merge's limits).
    pub(crate) fn new_in_held(dir: &Path, what: &str, held: Held) -> io::Result<TempDir> {
        for n in 0.. {
            let path = dir.join(format!(".bitbm25-{what}-{}-{n}", std::process::id()));
            match std::fs::create_dir(&path) {
                Ok(()) => return Ok(TempDir(path, held)),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        unreachable!("some name is free")
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0); // only our files are in it
        #[cfg(feature = "measure")]
        meter::released(&self.1);
    }
}

/// What the scratch files of one directory grew by, counted as they are written (feature
/// `measure`, for a host's measurement builds), and the limits a prepared merge puts on them.
#[derive(Clone, Default)]
pub(crate) struct Held {
    #[cfg(feature = "measure")]
    count: Arc<std::sync::atomic::AtomicU64>,
    /// The whole merge's scratch (`PreparedMerge::scratch_limit`).
    limit: Option<Arc<ScratchLimit>>,
    /// The segment file's own length (`PreparedMerge::output_limit`).
    out: Option<Arc<ScratchLimit>>,
}

impl Held {
    /// Counted against `limit` and, for the segment file itself, `out` as well.
    pub(crate) fn limited(limit: Option<Arc<ScratchLimit>>, out: Option<Arc<ScratchLimit>>) -> Held {
        Held { limit, out, ..Held::default() }
    }

    /// Reserves `n` bytes of growth before a write, unless a limit would be passed: then
    /// `merge-scratch-limit`, nothing reserved (the write that would grow the file is not made).
    fn reserve(&self, n: u64) -> io::Result<()> {
        for l in [&self.out, &self.limit].into_iter().flatten() {
            if !l.fits(n) {
                return Err(crate::refused(io::ErrorKind::StorageFull, "merge-scratch-limit", format!("this merge's {} would pass its limit of {} bytes", l.what, l.max), None));
            }
        }
        for l in [&self.out, &self.limit].into_iter().flatten() {
            l.used.fetch_add(n, std::sync::atomic::Ordering::Relaxed);
        }
        Ok(())
    }

    /// After the write: `reserved` bytes were reserved and the file grew by `grew` of them; the
    /// rest goes back (a short or failed write is charged only for what it wrote, F15).
    fn settle(&self, reserved: u64, grew: u64) {
        let back = reserved - grew;
        if back > 0 {
            for l in [&self.out, &self.limit].into_iter().flatten() {
                l.used.fetch_sub(back, std::sync::atomic::Ordering::Relaxed);
            }
        }
        #[cfg(feature = "measure")]
        meter::grew(self, grew);
    }
}

/// A limit on bytes written to scratch files, counted as they grow (R14, design 2).
pub(crate) struct ScratchLimit {
    used: std::sync::atomic::AtomicU64,
    max: u64,
    what: &'static str,
}

impl ScratchLimit {
    pub(crate) fn new(max: u64, what: &'static str) -> Arc<ScratchLimit> {
        Arc::new(ScratchLimit { used: Default::default(), max, what })
    }

    fn fits(&self, n: u64) -> bool {
        self.used.load(std::sync::atomic::Ordering::Relaxed).checked_add(n).is_some_and(|t| t <= self.max)
    }
}

/// The bytes this process's scratch files hold, counted where they are written: a file's growth
/// is added as it happens, and a directory's whole count removed with the directory.
#[cfg(feature = "measure")]
mod meter {
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    use std::sync::OnceLock;

    static LIVE: AtomicU64 = AtomicU64::new(0);
    static PEAK: AtomicU64 = AtomicU64::new(0);
    /// The host's function told each change, on whatever thread makes it (`set_scratch_observer`).
    static OBSERVER: OnceLock<fn(i64)> = OnceLock::new();

    /// Installs `f`, which is told every change in the bytes scratch files hold: positive as a file
    /// grows, negative as a directory's whole count is released. It runs on the thread that made the
    /// change (a merge's workers included) and so must neither block nor call into the host. Once per
    /// process: a second function, or `f` twice, is a host's mistake and panics.
    pub fn set_scratch_observer(f: fn(i64)) {
        if OBSERVER.set(f).is_err() {
            panic!("the scratch observer is installed once per process");
        }
    }

    fn observe(delta: i64) {
        if let Some(f) = OBSERVER.get() {
            f(delta);
        }
    }

    pub(super) fn grew(held: &super::Held, n: u64) {
        held.count.fetch_add(n, Relaxed);
        let live = LIVE.fetch_add(n, Relaxed) + n;
        PEAK.fetch_max(live, Relaxed);
        if n > 0 {
            observe(i64::try_from(n).unwrap_or(i64::MAX));
        }
    }

    pub(super) fn released(held: &super::Held) {
        let n = held.count.swap(0, Relaxed);
        LIVE.fetch_sub(n, Relaxed);
        if n > 0 {
            observe(-i64::try_from(n).unwrap_or(i64::MAX));
        }
    }

    /// The most bytes this process's scratch files held at once since the last call (or since the
    /// process began); the next call's count starts from what they hold now.
    pub fn take_scratch_peak() -> u64 {
        let live = LIVE.load(Relaxed);
        PEAK.swap(live, Relaxed).max(live)
    }
}

#[cfg(feature = "measure")]
pub use meter::{set_scratch_observer, take_scratch_peak};

/// A scratch file: its growth is counted against `held` (its directory's count and limits) as it
/// is written; seeking back and writing over bytes it holds adds nothing.
pub(crate) struct ScratchFile<F = File> {
    f: F,
    at: u64,
    len: u64,
    held: Option<Held>,
}

/// A new scratch file at `path`, counted against `held`. In a directory this process made: a file
/// at `path` is opened over.
pub(crate) fn scratch_file(path: &Path, held: Option<&Held>) -> io::Result<ScratchFile> {
    Ok(counted(File::create(path)?, held))
}

/// The empty file `f`, counted against `held` (None: not a scratch file, never counted).
fn counted(f: File, held: Option<&Held>) -> ScratchFile {
    ScratchFile { f, at: 0, len: 0, held: held.cloned() }
}

/// The file under a scratch file.
pub(crate) fn into_file(f: ScratchFile) -> File {
    f.f
}

impl<F: Write> Write for ScratchFile<F> {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        // the growth this write may make, reserved first; settled at what it made
        let reserved = (self.at + b.len() as u64).saturating_sub(self.len);
        if let (Some(h), true) = (&self.held, reserved > 0) {
            h.reserve(reserved)?;
        }
        let r = self.f.write(b);
        let len = match &r {
            Ok(n) => self.len.max(self.at + *n as u64),
            Err(_) => self.len,
        };
        if let Some(h) = &self.held {
            h.settle(reserved, len - self.len);
        }
        let n = r?;
        self.at += n as u64;
        self.len = len;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.f.flush()
    }
}

impl<F: Seek> Seek for ScratchFile<F> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.at = self.f.seek(pos)?;
        Ok(self.at)
    }
}

impl Assembler {
    pub(crate) fn new(order: Order, meta: SegMeta, mut inputs: Vec<FieldInput>, columns: Vec<crate::column::Out>, ids: Vec<u64>) -> Self {
        let fields: Vec<FieldEnc> = inputs
            .iter_mut()
            .map(|f| {
                let null = |r: usize| f.nulls.as_ref().is_some_and(|n| n[r]);
                let n = (0..f.dl.len()).filter(|&r| !null(r)).count();
                let avgdl = Stats::new(n, f.dl.iter().map(|&d| d as u64).sum(), f.cfg.params).avgdl;
                let dl: Arc<[u32]> = std::mem::take(&mut f.dl).into(); // the encoder's from now on
                let mut wid = dl.clone();
                if !f.ext.is_empty() {
                    let wid = Arc::make_mut(&mut wid);
                    f.ext.iter().for_each(|&(r, e)| wid[r as usize] = wid[r as usize].max(e));
                }
                FieldEnc { params: f.cfg.params, avgdl, dl, wid, positions: f.cfg.positions }
            })
            .collect();
        let pos = inputs.iter().map(|f| f.cfg.positions.then(|| Words::Mem(Vec::new()))).collect();
        let enc = Encoder { fields: fields.into() };
        Assembler { order, meta, enc, inputs, columns, ids, post: Words::Mem(Vec::new()), pos, scratch: Encoded::default(), lex: LexWriter::default(), file: None }
    }

    /// `new` for a prepared merge (R14 E5, E12): each field's lengths and widths built straight
    /// into their shared arrays (no transient copies), the lexicon, its group heads and the last
    /// key reserved at the sizing pass's totals, and each field after the first's positions at
    /// their words (field 0's, and the postings, go to files). E5's arrays are allocated
    /// infallibly, as E7's columns are (F20); E12's are reserved fallibly (F12).
    pub(crate) fn new_exact(order: Order, meta: SegMeta, inputs: Vec<FieldInput>, columns: Vec<crate::column::Out>, ids: Vec<u64>, r: &AsmReserve) -> io::Result<Self> {
        let oom = |_| io::Error::new(io::ErrorKind::OutOfMemory, "a merge's assembler");
        let shared = |n: usize, at: &dyn Fn(usize) -> u32| -> Arc<[u32]> {
            let mut a = Arc::<[u32]>::new_uninit_slice(n);
            let slots = Arc::get_mut(&mut a).expect("just made");
            for (i, s) in slots.iter_mut().enumerate() {
                s.write(at(i));
            }
            // SAFETY: every slot was written above.
            unsafe { a.assume_init() }
        };
        // collected from an iterator of known length: one allocation, the `Arc`'s own
        let fields: Arc<[FieldEnc]> = inputs
            .iter()
            .map(|f| {
                let null = |r: usize| f.nulls.as_ref().is_some_and(|n| n[r]);
                let n = (0..f.dl.len()).filter(|&r| !null(r)).count();
                let avgdl = Stats::new(n, f.dl.iter().map(|&d| d as u64).sum(), f.cfg.params).avgdl;
                let dl = shared(f.dl.len(), &|r| f.dl[r]);
                let mut wid = shared(f.dl.len(), &|r| f.dl[r]);
                let w = Arc::get_mut(&mut wid).expect("just made");
                f.ext.iter().for_each(|&(r, e)| w[r as usize] = w[r as usize].max(e));
                FieldEnc { params: f.cfg.params, avgdl, dl, wid, positions: f.cfg.positions }
            })
            .collect();
        // the positions held in memory and the lexicon: R14 E12, beside E5's field copies above
        #[cfg(feature = "oracle")]
        let _site = crate::oracle::Site::enter(crate::prepared::Charge::E12Assembler as u8);
        let mut pos = Vec::with_capacity(inputs.len());
        for (i, f) in inputs.iter().enumerate() {
            pos.push(match f.cfg.positions {
                false => None,
                true if i == 0 => Some(Words::Mem(Vec::new())), // replaced by a file
                true => {
                    let mut v = Vec::new();
                    v.try_reserve_exact(r.pos_words.get(i).copied().unwrap_or(0)).map_err(oom)?;
                    Some(Words::Mem(v))
                }
            });
        }
        let mut lex = LexWriter::default();
        lex.heads.try_reserve_exact(r.terms.div_ceil(LEX_GROUP)).map_err(oom)?;
        lex.bytes.try_reserve_exact(r.lex_bytes).map_err(oom)?;
        lex.prev.try_reserve_exact(r.longest_key).map_err(oom)?;
        let enc = Encoder { fields };
        Ok(Assembler { order, meta, enc, inputs, columns, ids, post: Words::Mem(Vec::new()), pos, scratch: Encoded::default(), lex, file: None })
    }

    /// `append` for a prepared merge: each term's lexicon entry, and each field's positions held
    /// in memory, must fit what `new_exact` reserved (C1), else `merge-batch-bound`, never growth;
    /// an inline term's positions are re-encoded under `t` (R7, G7): `Interrupted` if it says stop.
    pub(crate) fn append_checked(&mut self, e: &Encoded, t: &mut impl Ticker) -> io::Result<()> {
        let over = || crate::refused(io::ErrorKind::Other, "merge-batch-bound", "a merge's lexicon or positions passed what its sizing pass reserved", None);
        for (out, more) in self.pos.iter().zip(&e.pos) {
            if let Some(Words::Mem(v)) = out {
                if v.capacity() - v.len() < more.len() {
                    return Err(over());
                }
            }
        }
        let (mut name, mut inline, mut need, mut longest) = (0, 0, 0usize, 0usize);
        for &(meta, name_end, inline_end) in &e.terms {
            let p = if self.pos[meta.field as usize].is_some() { inline_end - inline } else { 0 };
            need += lex_entry_bound(name_end - name, p);
            longest = longest.max(name_end - name);
            (name, inline) = (name_end, inline_end);
        }
        let lex = &self.lex;
        let heads = (lex.n + e.terms.len()).div_ceil(LEX_GROUP) - lex.n.div_ceil(LEX_GROUP);
        if lex.bytes.capacity() - lex.bytes.len() < need || lex.heads.capacity() - lex.heads.len() < heads || lex.prev.capacity() < longest {
            return Err(over());
        }
        // `append`'s steps, its lexicon entries pushed under `t` (W0's `append` keeps its own code)
        let post = self.post.len();
        let pos: Vec<u64> = self.pos.iter().map(|p| p.as_ref().map_or(0, Words::len)).collect();
        self.post.put(&e.post)?;
        for (out, more) in self.pos.iter_mut().zip(&e.pos) {
            if let Some(out) = out {
                out.put(more)?;
            }
        }
        let (mut name, mut inline) = (0, 0);
        for &(mut meta, name_end, inline_end) in &e.terms {
            if meta.df > 2 {
                (meta.off, meta.pos) = (meta.off + post, meta.pos + pos[meta.field as usize]);
            }
            let positions = self.pos[meta.field as usize].as_ref().map(|_| &e.inline[inline..inline_end]);
            if !self.lex.push_ticked(&e.names[name..name_end], &meta, positions, t)? {
                return Err(crate::interrupted());
            }
            (name, inline) = (name_end, inline_end);
        }
        Ok(())
    }

    /// The segment's info, from what it is assembled from (`Segment::info` without reading the
    /// file back), `bytes` being its file's length.
    pub(crate) fn info(&self, bytes: u64) -> crate::SegmentInfo {
        crate::SegmentInfo {
            rows: self.ids.len() as u64,
            format_version: VERSION,
            params: self.inputs.first().map_or_else(Params::default, |f| f.cfg.params),
            positions: self.inputs.first().is_some_and(|f| f.cfg.positions),
            bytes,
            tuning: tuning_text(self.order),
            schema: self.meta.schema,
            fields: self.inputs.len() as u16,
            columns: self.columns.len() as u16,
            order_field: self.meta.order_field,
            impure: self.columns.iter().enumerate().filter(|c| c.1.impure()).map(|c| c.0 as u16).collect(),
        }
    }

    /// Assembles the segment as a file at `path` (under a temporary name until `finish_durable_file`,
    /// or `finish_scratch_file`, renames it) rather than in memory, with temporary files in
    /// `scratch`. Call before adding
    /// terms. Field 0's positions, or else the postings, go straight into the file; other fields'
    /// positions are held in memory. `out` is the scratch directory `path` is in, if it is one.
    pub(crate) fn to_file(self, scratch: &Path, path: &Path, out: Option<&Held>) -> io::Result<Self> {
        self.to_file_held(scratch, path, out, Held::default())
    }

    /// `to_file`, the spilled section's file counted against `spill` (a prepared merge's limits).
    pub(crate) fn to_file_held(mut self, scratch: &Path, path: &Path, out: Option<&Held>, spill: Held) -> io::Result<Self> {
        let spill = TempDir::new_in_held(scratch, "merge", spill)?;
        let mut tmp = path.as_os_str().to_owned();
        tmp.push(".tmp");
        let tmp = PathBuf::from(tmp);
        let file = |w: ScratchFile, path: &Path, skip: usize| {
            let mut w = BufWriter::with_capacity(1 << 20, w);
            w.write_all(&vec![0; skip])?; // the header's place, filled in at the end
            Ok::<_, io::Error>(Words::File { w, path: path.to_path_buf(), words: 0, crc: crc32fast::Hasher::new() })
        };
        // the header's size follows from the sections, which are known now
        // `path.tmp` is in the caller's directory: it is created, never opened over, so a file or a
        // link already there is neither truncated nor followed. The spill file is in `spill`, which
        // this call just made.
        let created = std::fs::OpenOptions::new().write(true).create_new(true).open(&tmp).map_err(|e| match e.kind() {
            io::ErrorKind::AlreadyExists => io::Error::new(e.kind(), format!("{} exists and is not replaced; remove it if a crash left it", tmp.display())),
            _ => e,
        })?;
        let tmp = Created(tmp);
        let first = file(counted(created, out), &tmp.0, (header_layout(self.inputs.len(), self.columns.len(), self.section_count()).1 + 4).next_multiple_of(8))?;
        if self.pos.first().is_some_and(Option::is_some) {
            self.pos[0] = Some(first);
            let post = spill.0.join("post");
            self.post = file(scratch_file(&post, Some(&spill.1))?, &post, 0)?;
        } else {
            self.post = first;
        }
        self.file = Some(SegFile { tmp, path: path.to_path_buf(), _spill: spill });
        Ok(self)
    }

    /// How many sections the segment will have (`Index::parts` lists them).
    fn section_count(&self) -> usize {
        4 + self.inputs.iter().map(|f| 3 + f.cfg.positions as usize + f.nulls.is_some() as usize + 2 * !f.ext.is_empty() as usize).sum::<usize>() + 4 * self.columns.len()
    }

    /// What encodes terms for this segment, on any thread, for `append`.
    pub(crate) fn encoder(&self) -> Encoder {
        self.enc.clone()
    }

    /// Adds a term (`name` its lexicon key): its rows ascending, a tf for each and, if its field
    /// stores positions, each row's positions ascending, back to back. Terms must be added in
    /// ascending order.
    pub(crate) fn term(&mut self, name: &[u8], rows: &[u32], tfs: &[u32], positions: &[u32]) -> io::Result<()> {
        let mut e = std::mem::take(&mut self.scratch);
        e.clear();
        self.enc.term(&mut e, name, rows, tfs, positions);
        let added = self.append(&e);
        self.scratch = e;
        added
    }

    /// Adds encoded terms, which must follow every term added so far.
    pub(crate) fn append(&mut self, e: &Encoded) -> io::Result<()> {
        let post = self.post.len();
        let pos: Vec<u64> = self.pos.iter().map(|p| p.as_ref().map_or(0, Words::len)).collect();
        self.post.put(&e.post)?;
        for (out, more) in self.pos.iter_mut().zip(&e.pos) {
            if let Some(out) = out {
                out.put(more)?;
            }
        }
        let (mut name, mut inline) = (0, 0);
        for &(mut meta, name_end, inline_end) in &e.terms {
            if meta.df > 2 {
                (meta.off, meta.pos) = (meta.off + post, meta.pos + pos[meta.field as usize]);
            }
            let positions = self.pos[meta.field as usize].as_ref().map(|_| &e.inline[inline..inline_end]);
            self.lex.push(&e.names[name..name_end], &meta, positions)?;
            (name, inline) = (name_end, inline_end);
        }
        Ok(())
    }

    /// Each field's arrays: lengths, block length classes (of the shortest non-NULL row; 255 for
    /// a block with none), NULL bits, extents, and statistics.
    /// Each field's per-row sections, every allocation fallible (F12).
    #[allow(clippy::type_complexity)]
    fn field_arrays(&self) -> io::Result<Vec<(Column, Vec<u8>, Option<Vec<u64>>, Option<(Vec<u32>, Vec<u32>)>, Stats)>> {
        fn vec<T>(n: usize) -> io::Result<Vec<T>> {
            let mut v = Vec::new();
            v.try_reserve_exact(n).map_err(|_| io::Error::new(io::ErrorKind::OutOfMemory, "a segment's per-row sections"))?;
            Ok(v)
        }
        let mut out = vec(self.inputs.len())?;
        for (f, enc) in self.inputs.iter().zip(&*self.enc.fields) {
            let dl = &enc.dl[..];
            let null = |r: usize| f.nulls.as_ref().is_some_and(|n| n[r]);
            let mut blen = vec(dl.len().div_ceil(64))?;
            blen.extend((0..dl.len().div_ceil(64)).map(|b| (b * 64..(b * 64 + 64).min(dl.len())).filter(|&r| !null(r)).map(|r| dl[r]).min().map_or(255, len_class)));
            let nulls = match &f.nulls {
                None => None,
                Some(n) => {
                    let mut w = vec(n.len().div_ceil(64))?;
                    w.resize(n.len().div_ceil(64), 0u64);
                    n.iter().enumerate().filter(|x| *x.1).for_each(|(r, _)| w[r / 64] |= 1 << (r % 64));
                    Some(w)
                }
            };
            let ext = match f.ext.is_empty() {
                true => None,
                false => {
                    let (mut rows, mut ends) = (vec(f.ext.len())?, vec(f.ext.len())?);
                    f.ext.iter().for_each(|&(r, e)| {
                        rows.push(r);
                        ends.push(e);
                    });
                    Some((rows, ends))
                }
            };
            let n = dl.len() - f.nulls.as_ref().map_or(0, |n| n.iter().filter(|&&x| x).count());
            out.push((Column::try_new(dl.iter().map(|&d| d as u64), 2)?, blen, nulls, ext, Stats::new(n, dl.iter().map(|&d| d as u64).sum(), f.cfg.params)));
        }
        Ok(out)
    }

    /// The segment, in memory. Only for an assembler not made `to_file`.
    pub(crate) fn finish(self) -> Index {
        let words = |w: Words| match w {
            Words::Mem(v) => v,
            Words::File { .. } => unreachable!("an assembler made to_file is finished as a file"),
        };
        let arrays = self.field_arrays().expect("memory for a segment's per-row sections");
        let fields = arrays
            .into_iter()
            .zip(self.pos)
            .zip(&self.inputs)
            .map(|(((dl, blen, nulls, ext, stats), pos), f)| FieldData {
                dl,
                blen: blen.into(),
                pos: pos.map(|p| words(p).into()),
                nulls: nulls.map(Into::into),
                ext: ext.map(|(r, e): (Vec<u32>, Vec<u32>)| (r.into(), e.into())),
                stats,
                cfg: f.cfg.clone(),
            })
            .collect();
        let idx = Index {
            lex_heads: self.lex.heads.into(),
            lex: self.lex.bytes.into(),
            post: words(self.post).into(),
            ids: Column::new(self.ids.iter().copied(), 4),
            fields,
            columns: self
                .columns
                .into_iter()
                .map(|c| match c {
                    crate::column::Out::Mem(c) => c,
                    crate::column::Out::File { .. } => unreachable!("an assembler with column files is finished as a file"),
                })
                .collect(),
            n_terms: self.lex.n,
            order: self.order,
            meta: self.meta,
            table: None,
            header_crc: Default::default(),
            block_min: Default::default(),
            id_range: Default::default(),
            ids_read: Default::default(),
            buf: None,
        };
        #[cfg(debug_assertions)]
        idx.checks_deep().expect("a builder writes what verify_deep reads");
        idx
    }

    /// Completes the file of an assembler made `to_file` at a path that outlives the merge (a
    /// caller's): synced and renamed into place, and the rename synced (`publish`).
    pub(crate) fn finish_durable_file(self) -> io::Result<()> {
        let (file, tmp, path) = self.complete_file(None)?;
        publish(file, &tmp.0, &path)?;
        tmp.published();
        check_deep(&path)
    }

    /// Completes the file of an assembler made `to_file` in a scratch directory, whose maker copies
    /// it out and removes it with the directory: renamed into place and never synced, since no crash
    /// can need it. A sync would write the whole output to the disk once more than its copy does.
    pub(crate) fn finish_scratch_file(self) -> io::Result<()> {
        check_deep(&self.complete_scratch(None)?)
    }

    /// `finish_scratch_file` for a prepared merge: no debug-build deep check (it reads the whole
    /// segment back into memory; the merge's tests compare its bytes with W0's instead).
    /// Its sections checksummed and copied a mebibyte at a time, `tick` told of each first (R7, F11):
    /// `Interrupted` once it says stop.
    pub(crate) fn finish_scratch_file_ticked(self, tick: &mut dyn FnMut(usize) -> bool) -> io::Result<()> {
        self.complete_scratch(Some(tick)).map(drop)
    }

    fn complete_scratch(self, tick: Option<&mut dyn FnMut(usize) -> bool>) -> io::Result<PathBuf> {
        let (_, tmp, path) = self.complete_file(tick)?;
        std::fs::rename(&tmp.0, &path)?;
        tmp.published();
        Ok(path)
    }

    /// Writes the sections after the one written in place, then the header at the start: the whole
    /// file, still under its temporary name, and the name it is for.
    fn complete_file(mut self, mut tick: Option<&mut dyn FnMut(usize) -> bool>) -> io::Result<(File, Created, PathBuf)> {
        // (`_spill`: the copied section's file, which goes with its directory on return)
        let SegFile { tmp, path, _spill } = self.file.take().expect("a file is completed for an assembler made to_file");
        let arrays = self.field_arrays()?;
        let ids = {
            // the ids' packed copy: R14 E3, beside the ids themselves
            #[cfg(feature = "oracle")]
            let _site = crate::oracle::Site::enter(crate::prepared::Charge::E3Ids as u8);
            Column::try_new(self.ids.iter().copied(), 4)?
        };
        // The section written in place keeps its writer; the copied one is closed.
        let mut w = None;
        let mut close = |words: Option<Words>| -> io::Result<Closed> {
            match words {
                None => Ok(Closed::None),
                Some(Words::Mem(v)) => Ok(Closed::Mem(v)),
                Some(Words::File { w: out, path, words, crc }) if path == tmp.0 => {
                    w = Some(out);
                    Ok(Closed::InPlace(words * 8, crc.finalize()))
                }
                Some(Words::File { w: out, path, words, crc }) => {
                    out.into_inner().map_err(|e| e.into_error())?;
                    Ok(Closed::File(path, words * 8, crc.finalize()))
                }
            }
        };
        let post = close(Some(std::mem::replace(&mut self.post, Words::Mem(Vec::new()))))?;
        let oom = |_| io::Error::new(io::ErrorKind::OutOfMemory, "a segment's section table");
        let mut pos: Vec<Closed> = Vec::new();
        pos.try_reserve_exact(self.pos.len()).map_err(oom)?;
        for words in std::mem::take(&mut self.pos) {
            pos.push(close(words)?);
        }
        let mut w = w.expect("one section is written in place");
        // the order `Index::parts` writes them in
        let mut parts: Vec<(u16, u16, Part)> = Vec::new();
        parts.try_reserve_exact(self.section_count()).map_err(oom)?;
        if pos.first().is_some_and(|p| !matches!(p, Closed::None)) {
            parts.push((S_POS, 0, pos[0].part()));
        }
        parts.extend([
            (S_POST, 0, post.part()),
            (S_LEX_HEADS, 0, Part::Bytes(as_bytes(&self.lex.heads))),
            (S_LEX, 0, Part::Bytes(&self.lex.bytes)),
            (S_IDS, 0, Part::Bytes(ids.bytes())),
        ]);
        for (i, ((dl, blen, nulls, ext, _), f)) in arrays.iter().zip(&self.inputs).enumerate() {
            let i = i as u16;
            if i > 0 && !matches!(pos[i as usize], Closed::None) {
                parts.push((S_POS, i, pos[i as usize].part()));
            }
            parts.extend([(S_LENGTHS, i, Part::Bytes(dl.bytes())), (S_BLEN, i, Part::Bytes(blen)), (S_TEXTS, i, Part::Owned(f.cfg.texts()))]);
            if let Some(n) = nulls {
                parts.push((S_NULLS, i, Part::Bytes(as_bytes(n))));
            }
            if let Some((rows, e)) = ext {
                parts.extend([(S_EXT_ROWS, i, Part::Bytes(as_bytes(rows))), (S_EXT, i, Part::Bytes(as_bytes(e)))]);
            }
        }
        for (i, c) in self.columns.iter().enumerate() {
            let i = i as u16;
            let secs: [Part; 4] = match c {
                crate::column::Out::Mem(c) => c.sections().map(Part::Bytes),
                crate::column::Out::File { files, .. } => [0, 1, 2, 3].map(|k| Part::File(&files[k].0, files[k].1, files[k].2)),
            };
            let [offs, vals, sum_offs, sums] = secs;
            parts.extend([(S_COL_OFFS, i, offs), (S_COL_VALS, i, vals), (S_COL_SUM_OFFS, i, sum_offs), (S_COL_SUMS, i, sums)]);
        }
        debug_assert_eq!(parts.len(), self.section_count());
        let secs: Vec<(u16, u16, u64, u32)> = match tick.as_deref_mut() {
            None => parts.iter().map(|(k, i, p)| (*k, *i, p.len_crc().0, p.len_crc().1)).collect(),
            Some(tick) => {
                let mut secs = Vec::new();
                secs.try_reserve_exact(parts.len()).map_err(|_| io::Error::new(io::ErrorKind::OutOfMemory, "a segment's section table"))?;
                for (k, i, p) in &parts {
                    let (len, crc) = p.len_crc_ticked(tick)?;
                    secs.push((*k, *i, len, crc));
                }
                secs
            }
        };
        let heads: Vec<FieldHead> = arrays.iter().zip(&self.inputs).map(|((dl, _, _, _, st), f)| FieldHead { cfg: &f.cfg, dl_code: dl.code(), rows: st.n as u64, total_len: st.total_len, avgdl: st.avgdl }).collect();
        let cols: Vec<(&ColumnSpec, bool, [u16; 4])> = self.columns.iter().map(|c| (c.spec(), c.impure(), c.tags())).collect();
        let h = header(self.order, ids.code(), self.ids.len() as u64, self.lex.n as u64, &self.meta, &heads, &cols, &secs);
        match tick {
            None => write_parts(&mut w, parts.into_iter().map(|(_, _, p)| p).collect())?,
            Some(tick) => write_parts_ticked(&mut w, parts.into_iter().map(|(_, _, p)| p), tick)?,
        }
        let mut f = w.into_inner().map_err(|e| e.into_error())?;
        f.seek(SeekFrom::Start(0))?;
        f.write_all(&h)?;
        Ok((into_file(f), tmp, path))
    }
}

/// Debug builds: the segment file at `path` read back and checked whole.
fn check_deep(path: &Path) -> io::Result<()> {
    if cfg!(debug_assertions) {
        Index::open(path)?.verify_deep().expect("a builder writes what verify_deep reads");
    }
    Ok(())
}

/// A section an assembler held, once its writer is closed.
enum Closed {
    None,
    Mem(Vec<u64>),
    InPlace(u64, u32),
    File(PathBuf, u64, u32),
}

impl Closed {
    fn part(&self) -> Part<'_> {
        match self {
            Closed::None => Part::Bytes(&[]),
            Closed::Mem(v) => Part::Bytes(as_bytes(v)),
            Closed::InPlace(len, crc) => Part::Written(*len, *crc),
            Closed::File(path, len, crc) => Part::File(path, *len, *crc),
        }
    }
}

/// A term of the row being added: its place in the row's text, its position and its field.
type Span = (std::ops::Range<usize>, u32, u16);

/// Streaming index construction: docs are added one at a time and not retained, so a corpus never
/// has to be in memory alongside its index. Ids are the host's, in any order.
pub struct Builder {
    stop: Option<Box<dyn Fn() -> bool + Send>>, // the host's interrupt check
    meta: SegMeta,
    order: Order,
    ties: Ties,
    fields: Vec<FieldBuild>,
    text: String,                         // one row's terms, back to back, reused
    spans: Vec<Span>, // each term's place in `text`, its position and field
    by_text: Vec<u32>,                    // the row's terms, sorted by field, term and position
    terms: BuildTerms,                    // by lexicon key (the field first if several)
    ids: Chunked<u64, 12>,
    columns: Vec<ColumnBuild>,
    lens: Vec<u32>,               // scratch: the row's emitted terms per field
    exts: Vec<u32>,               // scratch: its positions' extent per field
    key: Vec<u8>,                 // scratch: a lexicon key
    present: Vec<bool>,           // scratch: which fields an analyzed row holds
    settings: usize,              // heap bytes of the fields' and columns' settings
    empty: usize,                 // what `held` was before there was a row
    allowance: build_run::Allowance, // what `add_row_within` found room for
    poisoned: Option<(io::ErrorKind, String)>, // a row was added in part: every later call fails so
}

/// One text field while building: its configuration, analyzer and per-row figures.
struct FieldBuild {
    cfg: FieldCfg,
    analyzer: Analyzer,
    dl: Chunked<u32, 10>,
    nulls: Bits,
    ext: Chunked<(u32, u32), 6>, // (row, extent) for rows whose extent passes their length
}

impl FieldBuild {
    fn new(cfg: FieldCfg, analyzer: Analyzer) -> FieldBuild {
        FieldBuild { cfg, analyzer, dl: Chunked::default(), nulls: Bits::default(), ext: Chunked::default() }
    }

    /// The rows that aren't NULL.
    fn rows(&self) -> u64 {
        (self.dl.len() - self.nulls.len()) as u64
    }

    fn total_len(&self) -> u64 {
        self.dl.iter().map(|&d| u64::from(d)).sum()
    }
}

/// `builder-limit` for a position past the builder's limit (I21): what `add_row` raises for a
/// `PositionOverflow`, and `add_analyzed` for a decoded position past it.
fn positions_limit() -> io::Error {
    crate::refuse("builder-limit", crate::analyzer::position_overflow_text())
}

/// `builder-limit` for a row whose new terms would pass the segment's `limit` on distinct terms.
fn distinct_terms_limit(limit: u64) -> io::Error {
    crate::refuse("builder-limit", format!("a segment holds at most {} distinct terms", crate::analyzer::limit_text(limit)))
}

/// The whole-row span count (I21): a row's terms over all its fields, which `commit` sorts by a
/// permutation of u32 indexes, are at most the span limit (2^32 - 1), else `builder-limit`.
fn check_spans(n: usize) -> io::Result<()> {
    let limit = crate::analyzer::span_limit();
    match n as u64 > limit {
        true => Err(crate::refuse("builder-limit", format!("a row holds at most {} terms", crate::analyzer::limit_text(limit)))),
        false => Ok(()),
    }
}

/// Records the next row: its id, the columns' values (missing trailing ones are NULL), and each
/// field's NULL bit (`null`), length (`lens`) and positions' extent (`exts`, kept where it passes the
/// length). Returns its number. After an error it is there in part.
fn push_row(ids: &mut Chunked<u64, 12>, columns: &mut [ColumnBuild], fields: &mut [FieldBuild], id: u64, values: &[Value], lens: &[u32], exts: &[u32], null: impl Fn(usize) -> bool) -> io::Result<u32> {
    let row = ids.len();
    ids.push(id);
    for (i, c) in columns.iter_mut().enumerate() {
        c.push(values.get(i).unwrap_or(&Value::Null))?;
    }
    for (f, field) in fields.iter_mut().enumerate() {
        if null(f) {
            field.nulls.insert(row);
        }
        field.dl.push(lens[f]);
        if exts[f] > lens[f] {
            field.ext.push((row as u32, exts[f]));
        }
    }
    Ok(row as u32)
}

/// `add_analyzed`'s first pass over a section: the decoder validates it whole, and this checks
/// the builder's own limits as `add_row` does (refused alike, `builder-limit`) and gathers the
/// row's figures: each field's presence, length and extent, and its new keys, counted and summed
/// exactly by looking each term up (C4), so that the term map and posting lists are reserved for
/// them before the second pass posts them from the section again.
struct RowCheck<'a> {
    present: &'a mut Vec<bool>,
    lens: &'a mut Vec<u32>,
    exts: &'a mut Vec<u32>,
    total: u64,
    terms: &'a BuildTerms,
    multi: bool,
    key: &'a mut Vec<u8>,
    field: u16,
    new: usize,
    new_bytes: usize,
}

impl crate::analyzed::AnalyzedSink for RowCheck<'_> {
    fn field(&mut self, field: usize, dl: u32, extent: u32) -> io::Result<()> {
        self.total += u64::from(dl);
        check_spans(usize::try_from(self.total).unwrap_or(usize::MAX))?;
        self.present[field] = true;
        self.lens[field] = dl;
        self.exts[field] = extent;
        self.field = field as u16;
        Ok(())
    }

    fn term(&mut self, term: &[u8], _: u32, positions: &[u32]) -> io::Result<()> {
        if positions.last().is_some_and(|&p| u64::from(p) >= crate::analyzer::position_limit()) {
            return Err(positions_limit());
        }
        let known = match self.multi {
            true => {
                lexicon_key_checked(self.key, self.field, term)?;
                self.terms.contains(self.key)
            }
            false => self.terms.contains(term),
        };
        if !known {
            self.new += 1;
            self.new_bytes += term.len() + if self.multi { 2 } else { 0 };
        }
        Ok(())
    }
}

/// `add_analyzed`'s second pass: posts each term of a section the first pass accepted.
struct RowPost<'a> {
    terms: &'a mut BuildTerms,
    fields: &'a [FieldBuild],
    key: &'a mut Vec<u8>,
    row: u32,
    field: u16,
}

impl crate::analyzed::AnalyzedSink for RowPost<'_> {
    fn field(&mut self, field: usize, _: u32, _: u32) -> io::Result<()> {
        self.field = field as u16;
        Ok(())
    }

    fn term(&mut self, term: &[u8], tf: u32, positions: &[u32]) -> io::Result<()> {
        let keep = self.fields[self.field as usize].cfg.positions.then(|| positions.iter().copied());
        let name = match self.fields.len() > 1 {
            true => {
                lexicon_key_checked(self.key, self.field, term)?;
                &self.key[..]
            }
            false => term,
        };
        self.terms.post(name, self.row, tf, keep)
    }
}

/// Whether two of a row's terms are one: of the same field, if there are several, with the same bytes.
fn same_term<'r>(text: &'r str, spans: &'r [Span], multi: bool) -> impl Fn(&u32, &u32) -> bool + 'r {
    move |a, b| {
        let (x, y) = (&spans[*a as usize], &spans[*b as usize]);
        (!multi || x.2 == y.2) && text[x.0.clone()] == text[y.0.clone()]
    }
}

/// `posted`, of a row's values or terms: its error is every later call's too (`Builder::poison`).
fn keep_error<T>(poisoned: &mut Option<(io::ErrorKind, String)>, posted: io::Result<T>) -> io::Result<T> {
    if let Err(e) = &posted {
        *poisoned = Some((e.kind(), e.to_string()));
    }
    posted
}

/// What the decoder reads per field of `fields`: its term limit and whether it keeps positions.
fn field_limits(fields: &[FieldBuild]) -> impl Fn(usize) -> (Option<usize>, bool) + '_ {
    |f| (crate::analyzed::term_limit(&fields[f].analyzer), fields[f].cfg.positions)
}

/// A several-field segment's lexicon key: the field (big-endian), then the term; its buffer
/// grown fallibly (an analyzed row's, I20).
fn lexicon_key_checked(key: &mut Vec<u8>, field: u16, term: &[u8]) -> io::Result<()> {
    key.clear();
    crate::analyzed::reserve(key, 2 + term.len(), crate::analyzed::Reserve::LexiconKey)?;
    key.extend_from_slice(&field.to_be_bytes());
    key.extend_from_slice(term);
    Ok(())
}

/// The bits of a length that one pass of `by_length` sorts by.
const DIGIT: u32 = 11;

/// The rows of these lengths and ids, by length, equal lengths as `ties` says; without lengths (no text
/// field), by that alone. And the place of each row among them. A function of its own: inlined in
/// `Builder::assemble`, its loops made the ones over postings there dearer.
#[inline(never)]
fn by_length(lengths: Option<&Chunked<u32, 10>>, ids: &Chunked<u64, 12>, ties: Ties) -> (Vec<u32>, Vec<u32>) {
    let n = ids.len();
    let (mut rows, mut other): (Vec<u32>, Vec<u32>) = ((0..n as u32).collect(), vec![0; n]);
    if ties == Ties::Ids && !ids.iter().is_sorted() {
        rows.sort_by_key(|&r| ids[r as usize]);
    }
    if let Some(lengths) = lengths {
        let most = lengths.iter().copied().max().unwrap_or(0);
        if n < 1 << (DIGIT - 3) {
            rows.sort_by_key(|&r| lengths[r as usize]);
        } else {
            // by the lowest digit first, rows of the same digit staying in their order
            for shift in (0..32 - most.leading_zeros()).step_by(DIGIT as usize) {
                let digit = |r: u32| (lengths[r as usize] >> shift) as usize & ((1 << DIGIT) - 1);
                let mut at = [0u32; 1 << DIGIT];
                rows.iter().for_each(|&r| at[digit(r)] += 1);
                at.iter_mut().fold(0, |sum, n| sum + std::mem::replace(n, sum));
                for &r in &rows {
                    let to = &mut at[digit(r)];
                    other[*to as usize] = r;
                    *to += 1;
                }
                std::mem::swap(&mut rows, &mut other);
            }
        }
    }
    rows.iter().enumerate().for_each(|(new, &old)| other[old as usize] = new as u32);
    (rows, other)
}

/// The field that orders rows where the schema names none: the longest on average, equal ones the
/// first. `fields`: each one's tokens and non-NULL rows. None without a field.
pub(crate) fn longest(fields: impl Iterator<Item = (u64, u64)>) -> Option<u16> {
    let avg = fields.map(|(len, n)| len as f64 / n.max(1) as f64).enumerate();
    avg.max_by(|a, b| a.1.total_cmp(&b.1).then(b.0.cmp(&a.0))).map(|(f, _)| f as u16)
}

impl Builder {
    /// A builder for a segment as `o` says. Fails on k1 outside [0, 1000], b outside [0, 1], or
    /// tuning it doesn't know.
    pub fn new(o: BuildOptions) -> io::Result<Builder> {
        let order = parse_tuning(&o.tuning)?;
        let Some(schema) = o.schema else { return Ok(Builder::raw(o.params, o.analyzer)?.order(order).positions(o.positions)) };
        crate::column::check_kinds(&schema.columns)?;
        if schema.fields.len() > MAX_FIELDS || schema.columns.len() > MAX_COLUMNS {
            return Err(bad_input(format!("a segment holds up to {MAX_FIELDS} text fields and {MAX_COLUMNS} columns; not {} and {}", schema.fields.len(), schema.columns.len())));
        }
        if schema.order_field.is_some_and(|f| f as usize >= schema.fields.len()) {
            return Err(bad_input(format!("order field {:?} is not one of the {} fields", schema.order_field, schema.fields.len())));
        }
        if let Some(f) = schema.fields.iter().find(|f| !f.params.valid()) {
            return Err(bad_input(format!("k1 must be in [0, 1000] and b in [0, 1]; got {:?}", f.params)));
        }
        let fields = schema.fields.iter().map(|f| FieldBuild::new(FieldCfg::of(f), f.analyzer.clone())).collect();
        let meta = SegMeta { schema: schema.id, order_field: schema.order_field };
        let columns = schema.columns.iter().map(|c| ColumnBuild::new(c.clone())).collect();
        Ok(Builder { meta, order, fields, columns, ..Builder::empty() }.settled())
    }

    /// This builder, whose fields and columns are its last, their settings counted.
    fn settled(mut self) -> Builder {
        let texts: usize = self.fields.iter().map(|f| taken(f.cfg.analyzer.capacity()) + taken(f.cfg.search_analyzer.capacity())).sum();
        let kinds = self.columns.iter().filter(|c| matches!(c.spec.kind, crate::ColumnKind::Range(_))).count() * taken(size_of::<crate::ColumnKind>());
        self.settings = taken(self.fields.capacity() * size_of::<FieldBuild>()) + taken(self.columns.capacity() * size_of::<ColumnBuild>()) + texts + kinds;
        self.empty = self.held();
        self
    }

    fn empty() -> Builder {
        Builder {
            stop: None,
            meta: SegMeta { schema: SchemaId::default(), order_field: None },
            order: Order::default(),
            ties: Ties::Added,
            fields: Vec::new(),
            text: String::new(),
            spans: Vec::new(),
            by_text: Vec::new(),
            terms: Default::default(),
            ids: Chunked::default(),
            columns: Vec::new(),
            lens: Vec::new(),
            exts: Vec::new(),
            key: Vec::new(),
            present: Vec::new(),
            settings: 0,
            empty: 0,
            allowance: Default::default(),
            poisoned: None,
        }
    }

    /// Calls `f` between bounded pieces of work in `add`, `finish` and `write_to`, which then fail
    /// with `Interrupted` as soon as it returns true.
    pub fn interrupt(mut self, f: impl Fn() -> bool + Send + 'static) -> Builder {
        self.stop = Some(Box::new(f));
        self
    }

    /// The segment is one of the files that a build splits its rows into: rows of one length go by id,
    /// whatever order they are added in, and so do all rows if there is no text field.
    /// `Merge::as_one_build` merges such files. (Under `order=added` rows stay as added.)
    ///
    /// Only a build needs this. It costs more where ids come out of order, so without it rows of one
    /// length, and rows without text, stay as added.
    pub fn as_one_build(mut self) -> Builder {
        self.ties = Ties::Ids;
        self
    }

    fn interrupted(&self) -> io::Result<()> {
        match &self.stop {
            Some(f) if f() => Err(crate::interrupted()),
            _ => Ok(()),
        }
    }

    /// The error that a row left when it was added in part, which every later call returns.
    fn poison(&self) -> io::Result<()> {
        match &self.poisoned {
            None => Ok(()),
            Some((kind, msg)) => Err(io::Error::new(*kind, format!("the builder failed earlier: {msg}"))),
        }
    }

    /// The heap bytes that the builder takes now, with what the allocator adds to them, but for its
    /// analyzers' word lists: what a host cuts segments by. It never goes down while rows are added.
    /// `usize::MAX` once its terms and postings, or a column's keywords, take 28 GiB: it refuses a row
    /// that takes them past 32.
    pub fn memory_bytes(&self) -> usize {
        if self.terms.nearly_full() || self.columns.iter().any(ColumnBuild::nearly_full) {
            return usize::MAX;
        }
        self.held()
    }

    /// `memory_bytes`, however full it is.
    fn held(&self) -> usize {
        let fields: usize = self.fields.iter().map(|f| f.dl.bytes() + f.nulls.bytes() + f.ext.bytes()).sum();
        let columns: usize = self.columns.iter().map(ColumnBuild::bytes).sum();
        let rows = fields + columns + self.ids.bytes();
        let words = taken(self.text.capacity()) + taken(self.spans.capacity() * size_of::<Span>()) + taken(self.by_text.capacity() * 4);
        let scratch = words + taken(self.lens.capacity() * 4) + taken(self.exts.capacity() * 4) + taken(self.key.capacity()) + taken(self.present.capacity());
        rows + self.terms.bytes() + scratch + self.settings
    }

    /// The segment, in memory. Fails only if interrupted.
    pub fn finish(self) -> io::Result<Segment> {
        self.poison()?;
        self.assemble().map(|i| Segment(Arc::new(i)))
    }

    /// Writes the segment in its byte format to `out`, front to back, and says what it wrote.
    pub fn write_to(self, out: &mut impl Write) -> io::Result<SegmentInfo> {
        let seg = self.finish()?;
        seg.0.write_to(out)?;
        Ok(seg.info())
    }

    /// Writes the segment that `write_to` writes, without having it in memory: for the runs of a
    /// build, which `BuildMerge` merges. `out` holds a segment only if this returns one.
    ///
    /// Beside what the builder holds it takes a few words a row and a term, and buffers. `memory` is
    /// what all of that may take: with less left, more goes to `scratch`.
    pub fn write_run(self, memory: usize, scratch: &dyn crate::Scratch, out: &mut (impl Write + Seek)) -> io::Result<SegmentInfo> {
        self.poison()?;
        build_run::write(self, memory, scratch, out)
    }

    /// `finish` for the crate's own tests, which set no interrupt.
    #[cfg(test)]
    pub(crate) fn finish_index(self) -> Index {
        self.assemble().expect("only an interrupt fails a build")
    }

    /// A builder for a one-field segment scored with `params`, turning text into terms with
    /// `analyzer`, positions kept.
    pub(crate) fn raw(params: Params, analyzer: Analyzer) -> io::Result<Builder> {
        if !params.valid() {
            return Err(bad_input(format!("k1 must be in [0, 1000] and b in [0, 1]; got {params:?}")));
        }
        let cfg = FieldCfg { params, positions: true, gaps: PositionGaps::Collapse, analyzer: analyzer.to_string(), search_analyzer: String::new() };
        let meta = SegMeta { schema: SchemaId::default(), order_field: Some(0) };
        Ok(Builder { meta, fields: vec![FieldBuild::new(cfg, analyzer)], ..Builder::empty() }.settled())
    }

    /// How the segment will number its rows (`Order::Length` unless set).
    pub(crate) fn order(mut self, order: Order) -> Builder {
        self.order = order;
        self
    }

    /// Whether a one-field builder stores positions (it does unless turned off). Without them the
    /// index is about half the size and phrase queries are refused.
    pub(crate) fn positions(mut self, positions: bool) -> Builder {
        self.fields[0].cfg.positions = positions;
        self
    }

    /// Adds `text` as a row with the host's `id`, in a one-field segment (`add_row` with one text).
    /// Fails, changing nothing, past a segment's limits: 2^32 - 1 rows, terms in a row, or
    /// distinct terms.
    pub fn add(&mut self, id: u64, text: &str) -> io::Result<()> {
        self.add_row(id, &[Some(TextValue::One(text))], &[])
    }

    /// Adds a row with the host's `id`: `texts` holds each text field's value in schema order
    /// (`None` is NULL; missing trailing ones are NULL), `values` each covered column's. Fails,
    /// changing nothing, on more texts than fields or past a segment's limits.
    pub fn add_row(&mut self, id: u64, texts: &[Option<TextValue>], values: &[Value]) -> io::Result<()> {
        self.place_row(id, texts, values, None).map(drop)
    }

    /// `add_row`, unless the builder could then take more than `room` bytes, now or while `write_run`
    /// writes it, or could leave less than `spare` of them: false, and nothing has changed. The words of the
    /// row itself, which it is split into before that is known, are apart: about 30 bytes each.
    ///
    /// A host that gets false writes a run, of this builder or of another that shares the memory, and asks
    /// again with `add_refused`. Where there is nothing left to write, that takes the row without a limit.
    pub fn add_row_within(&mut self, room: usize, spare: usize, id: u64, texts: &[Option<TextValue>], values: &[Value]) -> io::Result<bool> {
        self.place_row(id, texts, values, Some((room, spare)))
    }

    /// `add_row_within`'s room and spare `within`, or none, for the row that it just refused, here or in
    /// the builder that `take_refused` was given: the same `texts` and `values`, not analyzed again.
    pub fn add_refused(&mut self, within: Option<(usize, usize)>, id: u64, texts: &[Option<TextValue>], values: &[Value]) -> io::Result<bool> {
        self.poison()?;
        self.commit(id, texts, values, within)
    }

    /// Takes the words of the row that `from`, a builder like this one, just refused, for `add_refused`.
    /// Call it before `from` is written: `memory_bytes` says what they take here.
    pub fn take_refused(&mut self, from: &mut Builder) {
        // (without the room that a longer row before it needed)
        fn moved<T>(from: &mut Vec<T>) -> Vec<T> {
            let mut v = std::mem::take(from);
            if v.capacity() / 2 > v.len() {
                v.shrink_to_fit();
            }
            v
        }
        self.text = String::from_utf8(moved(&mut std::mem::take(&mut from.text).into_bytes())).expect("a string's bytes");
        self.spans = moved(&mut from.spans);
        self.by_text = moved(&mut from.by_text);
        self.lens = moved(&mut from.lens);
        self.exts = moved(&mut from.exts);
    }

    /// `add_row`; with `within`, `add_row_within`.
    fn place_row(&mut self, id: u64, texts: &[Option<TextValue>], values: &[Value], within: Option<(usize, usize)>) -> io::Result<bool> {
        self.poison()?;
        if texts.len() > self.fields.len() {
            return Err(bad_input(format!("a row of {} texts for {} text fields", texts.len(), self.fields.len())));
        }
        self.check_values(values)?;
        let (buf, spans) = (&mut self.text, &mut self.spans);
        buf.clear();
        spans.clear();
        // the common case, one string in one field whose gaps collapse, placed as `try_place`
        // places it without its per-token checks: positions never fall, so the last is the
        // highest, and one check after the loop refuses what `try_place` would (any position at
        // or past the limit, before narrowing); nothing is committed before it
        if let ([field], [Some(TextValue::One(text))]) = (&self.fields[..], texts) {
            if field.cfg.gaps == PositionGaps::Collapse {
                let mut last = -1i64;
                field.analyzer.for_each_token(text, |t, _, inc| {
                    last += i64::from(inc.min(1));
                    buf.push_str(t);
                    spans.push((buf.len() - t.len()..buf.len(), last as u32, 0));
                });
                if last >= 0 && last as u64 >= crate::analyzer::position_limit() {
                    return Err(positions_limit());
                }
                self.arrange()?;
                return self.commit(id, texts, values, within);
            }
        }
        for (f, (field, text)) in self.fields.iter().zip(texts).enumerate() {
            if let Some(v) = text {
                crate::analyzer::try_place(&field.analyzer, field.cfg.gaps, crate::analyzer::elements(v), |t, p| {
                    buf.push_str(t);
                    spans.push((buf.len() - t.len()..buf.len(), p, f as u16));
                })
                .map_err(|_| positions_limit())?;
            }
        }
        self.arrange()?;
        self.commit(id, texts, values, within)
    }

    /// Adds a row with the host's `id` from its analyzed section (`RowAnalyzer::analyze_row`,
    /// written under `record_fields` fields; the others are NULL) and `values`, each covered
    /// column's: the segment `add_row` builds from the row's texts, without analyzing them again.
    /// Two passes over the section, holding no term between them: the first validates it whole
    /// (`decode_analyzed`) and checks the segment's limits, looking no term up unless the row's term
    /// count could pass the distinct-term limit; the second, only once all of it passed, posts its
    /// terms. So a refusal changes nothing: a malformed section is `analyzed-row-invalid`, a row
    /// past a segment's limits `builder-limit` as in `add_row`.
    pub fn add_analyzed(&mut self, id: u64, record_fields: usize, section: &[u8], values: &[Value]) -> io::Result<()> {
        self.poison()?;
        self.check_values(values)?;
        self.row_room()?;
        let n = self.fields.len();
        (self.present.clear(), self.lens.clear(), self.exts.clear());
        self.present.resize(n, false);
        self.lens.resize(n, 0);
        self.exts.resize(n, 0);
        let stop: &dyn Fn() -> bool = match &self.stop {
            Some(f) => &**f,
            None => &|| false,
        };
        let (new, new_bytes) = {
            #[cfg(feature = "fail_reservation")]
            let _pass = crate::oracle::Pass::enter(crate::oracle::PASS1);
            let mut check = RowCheck { present: &mut self.present, lens: &mut self.lens, exts: &mut self.exts, total: 0, terms: &self.terms, multi: n > 1, key: &mut self.key, field: 0, new: 0, new_bytes: 0 };
            crate::analyzed::decode(record_fields, n, field_limits(&self.fields), section, &mut check, stop)?;
            let (new, new_bytes) = (check.new, check.new_bytes);
            let limit = crate::analyzer::distinct_term_limit();
            if (self.terms.len() + new) as u64 > limit {
                return Err(distinct_terms_limit(limit));
            }
            // the row's new terms get their places before any is posted
            let reserved = self.terms.reserve(new);
            keep_error(&mut self.poisoned, reserved)?;
            (new, new_bytes)
        };
        #[cfg(feature = "oracle")]
        crate::oracle::set_new_key_bytes(new_bytes as u64);
        let _ = (new, new_bytes);
        let present = &self.present;
        let row = push_row(&mut self.ids, &mut self.columns, &mut self.fields, id, values, &self.lens, &self.exts, |f| !present[f]);
        let row = keep_error(&mut self.poisoned, row)?;
        let fields = &self.fields;
        let mut posts = RowPost { terms: &mut self.terms, fields, key: &mut self.key, row, field: 0 };
        // the same bytes, decoded the same way: what the first pass accepted, this one does, but
        // memory or the host's stop can still fail it half posted, which poisons the builder
        let posted = {
            #[cfg(feature = "fail_reservation")]
            let _pass = crate::oracle::Pass::enter(crate::oracle::PASS2);
            crate::analyzed::decode(record_fields, n, field_limits(fields), section, &mut posts, stop)
        };
        keep_error(&mut self.poisoned, posted)
    }

    /// Checks `values`, each covered column's.
    fn check_values(&self, values: &[Value]) -> io::Result<()> {
        if values.len() > self.columns.len() {
            return Err(bad_input(format!("a row of {} values for {} columns", values.len(), self.columns.len())));
        }
        values.iter().zip(&self.columns).enumerate().try_for_each(|(i, (v, c))| crate::column::check_value(i, &c.spec, v))
    }

    /// Whether another row fits (2^32 - 1 rows), and the host's interrupt every 1,024 rows.
    fn row_room(&self) -> io::Result<()> {
        if self.ids.len().is_multiple_of(1024) {
            self.interrupted()?;
        }
        if self.ids.len() >= NONE as usize {
            return Err(crate::refuse("builder-limit", "a segment holds at most 2^32 - 1 rows"));
        }
        Ok(())
    }

    /// `add_row` with terms already placed: `(term, position)` of field `field`, the other fields
    /// NULL. For tests of what analyzers can't emit yet (several terms at one position).
    #[cfg(test)]
    pub(crate) fn add_placed(&mut self, id: u64, field: u16, terms: &[(&str, u32)]) -> io::Result<()> {
        let (buf, spans) = (&mut self.text, &mut self.spans);
        buf.clear();
        spans.clear();
        for &(t, p) in terms {
            buf.push_str(t);
            spans.push((buf.len() - t.len()..buf.len(), p, field));
        }
        let texts: Vec<Option<TextValue>> = (0..self.fields.len()).map(|f| (f == field as usize).then_some(TextValue::One(""))).collect();
        self.arrange()?;
        self.commit(id, &texts, &[], None).map(drop)
    }

    /// Puts the terms in `text` and `spans` in order, and counts the row's lengths.
    fn arrange(&mut self) -> io::Result<()> {
        // the permutation below holds u32 indexes
        check_spans(self.spans.len())?;
        let (buf, spans) = (&self.text, &self.spans);
        // terms grouped by field and term, positions ascending within each
        let by_text = &mut self.by_text;
        by_text.clear();
        by_text.extend(0..spans.len() as u32);
        // by text, then token order: a field's tokens come after the previous field's, and in
        // position order within it, so equal texts of one field are contiguous, positions ascending
        by_text.sort_unstable_by(|&a, &b| buf[spans[a as usize].0.clone()].cmp(&buf[spans[b as usize].0.clone()]).then(a.cmp(&b)));
        let same = same_term(buf, spans, self.fields.len() > 1);
        // per field: emitted terms and positions' extent (reused, no allocation per row); within
        // the span count, a field's terms fit a u32, and a position below its limit leaves room
        // past it
        let (lens, ext) = (&mut self.lens, &mut self.exts);
        lens.clear();
        lens.resize(self.fields.len(), 0);
        ext.clear();
        ext.resize(self.fields.len(), 0);
        for (_, p, f) in spans.iter() {
            lens[*f as usize] += 1;
            ext[*f as usize] = ext[*f as usize].max(p.checked_add(1).ok_or_else(positions_limit)?);
        }
        // the row's distinct term bytes (`term_bytes_limit`) are at most its tokens' bytes, `buf`:
        // counted only past the limit
        let limit = crate::analyzer::term_bytes_limit();
        if buf.len() as u64 > limit && by_text.chunk_by(same).map(|r| spans[r[0] as usize].0.len() as u64).sum::<u64>() > limit {
            return Err(crate::refuse("builder-limit", format!("a row's distinct terms hold at most {} bytes", crate::analyzer::limit_text(limit))));
        }
        Ok(())
    }

    /// Adds the row that `arrange` was called for; `texts` says which fields are NULL.
    /// False if it doesn't fit `within` (`add_row_within`).
    fn commit(&mut self, id: u64, texts: &[Option<TextValue>], values: &[Value], within: Option<(usize, usize)>) -> io::Result<bool> {
        self.row_room()?;
        let multi = self.fields.len() > 1;
        let (buf, spans, by_text) = (&self.text, &self.spans, &self.by_text);
        let key = |i: u32, k: &mut Vec<u8>| {
            let (r, _, f) = &spans[i as usize];
            k.clear();
            if multi {
                k.extend_from_slice(&f.to_be_bytes());
            }
            k.extend_from_slice(buf[r.clone()].as_bytes());
        };
        let same = same_term(buf, spans, multi);
        let mut k = std::mem::take(&mut self.key);
        // the terms it doesn't hold yet, counted only where they could pass the limit
        let limit = crate::analyzer::distinct_term_limit();
        if (self.terms.len() + spans.len()) as u64 > limit {
            let new = |r: &&[u32]| match multi {
                true => {
                    key(r[0], &mut k);
                    !self.terms.contains(&k)
                }
                false => !self.terms.contains(buf[spans[r[0] as usize].0.clone()].as_bytes()),
            };
            if (self.terms.len() + by_text.chunk_by(&same).filter(new).count()) as u64 > limit {
                self.key = k;
                return Err(distinct_terms_limit(limit));
            }
        }
        if let Some((room, spare)) = within {
            let mut allowance = std::mem::take(&mut self.allowance);
            let fits = build_run::fits(self, &mut allowance, room, spare, texts, values, &mut k);
            self.allowance = allowance;
            if !fits {
                self.key = k;
                return Ok(false);
            }
        }
        let row = push_row(&mut self.ids, &mut self.columns, &mut self.fields, id, values, &self.lens, &self.exts, |f| texts.get(f).is_none_or(Option::is_none));
        let row = keep_error(&mut self.poisoned, row)?;
        let posted = by_text.chunk_by(same).try_for_each(|run| {
            let field = spans[run[0] as usize].2 as usize;
            let positions = self.fields[field].cfg.positions.then(|| run.iter().map(|&i| spans[i as usize].1));
            let name = match multi {
                true => {
                    key(run[0], &mut k);
                    &k[..]
                }
                false => buf[spans[run[0] as usize].0.clone()].as_bytes(), // one field: a term's key is its text
            };
            self.terms.post(name, row, run.len() as u32, positions)
        });
        self.key = k;
        keep_error(&mut self.poisoned, posted)?;
        Ok(true)
    }

    /// Records that typed column `col` saw a value not of its kind (a jsonb path that isn't
    /// type-pure), which the host passed as `Null`. The segment reports it (`SegmentInfo::impure`).
    pub fn mark_impure(&mut self, col: u16) {
        if let Some(c) = self.columns.get_mut(col as usize) {
            c.impure = true;
        }
    }

    /// Rows added so far.
    pub fn rows(&self) -> usize {
        self.ids.len()
    }

    /// How the segment numbers its rows, no more of which are added; the field that orders them is
    /// `meta`'s from now on: the schema's, else (a first build) the longest on average.
    fn settle_order(&mut self) -> Order {
        (self.text, self.spans, self.by_text) = Default::default(); // the last row's words
        self.meta.order_field = self.meta.order_field.or_else(|| longest(self.fields.iter().map(|f| (f.total_len(), f.rows()))));
        match self.fields.is_empty() && self.ties == Ties::Added {
            true => Order::Added,
            false => self.order,
        }
    }

    /// The added row at each of the segment's, and the segment's row of each added one, under
    /// `Order::Length`.
    fn row_order(&self) -> (Vec<u32>, Vec<u32>) {
        by_length(self.meta.order_field.map(|f| &self.fields[f as usize].dl), &self.ids, self.ties)
    }

    fn assemble(mut self) -> io::Result<Index> {
        self.interrupted()?;
        let order = self.settle_order();
        let (by_new, new_of) = match order {
            Order::Length => self.row_order(),
            Order::Added => ((0..self.ids.len() as u32).collect(), (0..self.ids.len() as u32).collect()),
        };
        let Builder { stop, meta, fields, mut terms, ids, columns, .. } = self;
        let positions: Vec<bool> = fields.iter().map(|f| f.cfg.positions).collect();
        let multi = fields.len() > 1;
        let inputs = fields
            .into_iter()
            .map(|f| {
                let nulls = (!f.nulls.is_empty()).then(|| by_new.iter().map(|&r| f.nulls.has(r as usize)).collect());
                let mut ext: Vec<(u32, u32)> = f.ext.iter().map(|&(r, e)| (new_of[r as usize], e)).collect();
                ext.sort_unstable();
                FieldInput { dl: by_new.iter().map(|&r| f.dl[r as usize]).collect(), cfg: f.cfg, nulls, ext }
            })
            .collect();
        let columns = columns.into_iter().map(|c| crate::column::Out::Mem(c.finish(Some(&by_new)))).collect();
        let mut asm = Assembler::new(order, meta, inputs, columns, by_new.iter().map(|&r| ids[r as usize]).collect());
        drop((ids, by_new));
        let names = terms.sorted();
        let mut term = Ordered::new((order == Order::Length).then_some(&new_of[..]), terms.most_bytes());
        let (mut sorted, mut buf) = (Vec::new(), Vec::new());
        for (i, t) in names.into_iter().map(|t| t as u32).enumerate() {
            if i % 1024 == 1023 && stop.as_ref().is_some_and(|f| f()) {
                return Err(crate::interrupted());
            }
            let name = terms.name(t);
            let positions = positions[key_field(name, multi) as usize];
            term.read(terms.postings(t, &mut buf), positions);
            sorted.clear();
            if positions {
                (0..term.rows.len()).for_each(|i| sorted.extend_from_slice(term.positions(i)));
            }
            asm.term(name, &term.rows, &term.tfs, &sorted).expect("appending to memory can't fail");
        }
        drop((terms, term, sorted, buf));
        Ok(asm.finish())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A sink that takes at most `max` bytes a call, then fails once `fail_at` bytes are in.
    struct Short {
        max: usize,
        fail_at: usize,
        got: Vec<u8>,
    }

    impl Write for Short {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            if self.got.len() >= self.fail_at {
                return Err(io::Error::other("the sink refuses"));
            }
            let n = b.len().min(self.max);
            self.got.extend_from_slice(&b[..n]);
            Ok(n)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// F15 (Codex M2): a short write is charged for the bytes it wrote, once; a refused write is
    /// charged nothing: a limit of exactly the bytes written is never passed.
    #[test]
    fn short_scratch_writes_charged_once() {
        let limit = ScratchLimit::new(1000, "scratch");
        let held = Held::limited(Some(limit.clone()), None);
        let mut f = ScratchFile { f: Short { max: 100, fail_at: usize::MAX, got: Vec::new() }, at: 0, len: 0, held: Some(held.clone()) };
        f.write_all(&[7u8; 1000]).expect("1,000 bytes under a limit of 1,000, 100 at a time");
        assert_eq!(f.f.got.len(), 1000);
        assert_eq!(limit.used.load(std::sync::atomic::Ordering::Relaxed), 1000, "charged once");
        // a sink that fails: nothing charged for the refused write
        let limit = ScratchLimit::new(1000, "scratch");
        let mut g = ScratchFile { f: Short { max: 1000, fail_at: 300, got: Vec::new() }, at: 0, len: 0, held: Some(Held::limited(Some(limit.clone()), None)) };
        g.write_all(&[1u8; 300]).unwrap();
        assert!(g.write_all(&[2u8; 500]).is_err());
        assert_eq!(limit.used.load(std::sync::atomic::Ordering::Relaxed), 300, "the refused write is not charged");
    }

    /// I21: the whole-row span count, the builder's permutation limit: 2^32 - 1 spans pass, one
    /// more is `builder-limit`, checked before the permutation is built.
    #[test]
    fn span_count_limit() {
        assert!(check_spans(u32::MAX as usize).is_ok());
        let e = check_spans(u32::MAX as usize + 1).unwrap_err();
        assert!(matches!(crate::diagnostic(&e), Some(crate::Diagnostic::Refused { id: "builder-limit", .. })), "{e}");
        assert!(check_spans(0).is_ok());
    }

    /// Rows go by length, equal lengths as added or by id, however many and however long they are.
    #[test]
    fn rows_go_by_length() {
        let mut x = 5u64;
        let mut next = |n: u64| {
            x = x.wrapping_mul(0x5851_f42d_4c95_7f2d).wrapping_add(1);
            (x >> 20) % n
        };
        for n in [0usize, 1, 2, 255, 256, 5_000] {
            for most in [1, 40, 3_000, 1 << 23, 1 << 32] {
                for (ties, spread) in [(Ties::Added, 0), (Ties::Ids, 0), (Ties::Ids, 1_000_000)] {
                    let (mut lengths, mut ids) = (Chunked::default(), Chunked::default());
                    for i in 0..n {
                        lengths.push(next(most) as u32);
                        ids.push(if spread > 0 { next(spread) * 10_000 + i as u64 } else { i as u64 });
                    }
                    let id = |r: u32| if ties == Ties::Ids { ids[r as usize] } else { 0 };
                    for by in [None, Some(&lengths)] {
                        let mut want: Vec<u32> = (0..n as u32).collect();
                        want.sort_by_key(|&r| (by.map_or(0, |l| l[r as usize]), id(r)));
                        let (rows, places) = by_length(by, &ids, ties);
                        assert!(rows == want, "{n} rows of up to {most}, {ties:?}, ids {spread}");
                        assert!(rows.iter().enumerate().all(|(new, &r)| places[r as usize] as usize == new));
                    }
                }
            }
        }
    }

    #[test]
    fn length_classes_bound_from_below() {
        assert!(EDGES.windows(2).all(|w| w[0] < w[1]));
        for dl in (0..5000).chain([u32::MAX / 2, u32::MAX]) {
            let c = len_class(dl) as usize;
            assert!(EDGES[c] <= dl && (c == 255 || dl < EDGES[c + 1]), "dl {dl} class {c}");
        }
    }

    /// An index of hundreds of terms (dozens of lexicon groups) that share prefixes, one of them two
    /// bytes long, and its terms in order, each with where its postings are. Some terms are in one
    /// row (stored inline, positions in the lexicon), the others in several.
    fn lexicon() -> (Index, Vec<(Vec<u8>, Meta)>) {
        let stems = ["a", "ab", "abc", "b", "ba", "é", "éa", "z"];
        let words: Vec<String> = (0..700).map(|i| format!("{}{}", stems[i % 8], i * 37 % 450)).collect();
        let some: Vec<&str> = words.iter().step_by(3).map(String::as_str).collect();
        let idx = Index::build(&[words.join(" "), some.join(" "), some.join(" "), some.join(" ")]);
        let (mut all, mut terms) = (Vec::new(), idx.terms());
        while let Some(meta) = terms.next() {
            all.push((terms.term().to_vec(), meta));
        }
        let mut sorted: Vec<&[u8]> = words.iter().map(|w| w.as_bytes()).collect();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(all.iter().map(|t| &t.0[..]).collect::<Vec<_>>(), sorted);
        assert!(all.len() > 20 * LEX_GROUP);
        (idx, all)
    }

    /// `terms_from` gives the terms from the first one >= its key, whatever the key.
    #[test]
    fn terms_start_at_any_key() {
        let (idx, all) = lexicon();
        // Keys before the first term and after the last; then every term, and for each the keys just
        // before it, just after it and past all it starts. Since the first and last term of every
        // group get them too, some keys fall between groups.
        let mut keys: Vec<Vec<u8>> = vec![vec![], vec![0], b"a".to_vec(), b"zzz".to_vec(), vec![0xff]];
        for (term, _) in &all {
            let (before, mut past) = (&term[..term.len() - 1], term.clone());
            *past.last_mut().unwrap() += 1;
            keys.extend([term.clone(), before.to_vec(), [&term[..], &[0]].concat(), past]);
        }
        for key in keys {
            let want = &all[all.partition_point(|t| t.0 < key)..];
            let mut terms = idx.terms_from(&key);
            for (term, meta) in want {
                assert_eq!(terms.next(), Some(*meta), "from {key:?}");
                assert_eq!(terms.term(), term, "from {key:?}");
            }
            assert_eq!(terms.next(), None, "from {key:?}");
        }
        assert_eq!(Index::build::<&str>(&[]).terms_from(b"a").next(), None);
    }

    /// `skip_groups` goes on from the last group that starts with the bytes given, passing over
    /// nothing but terms that start with them.
    #[test]
    fn groups_of_one_prefix_are_skipped() {
        let (idx, all) = lexicon();
        let mut skipped = 0;
        for (at, (term, _)) in all.iter().enumerate() {
            for prefix in (0..=term.len().min(3)).map(|n| &term[..n]) {
                let mut terms = idx.terms_from(term);
                terms.next();
                terms.skip_groups(prefix.len());
                // where it goes on: the first term of the last such group, or the next term
                let later = at / LEX_GROUP + 1..all.len().div_ceil(LEX_GROUP);
                let last = later.take_while(|g| all[g * LEX_GROUP].0.starts_with(prefix)).last();
                let resumed = last.map_or(at + 1, |g| g * LEX_GROUP);
                assert!(all[at + 1..resumed].iter().all(|t| t.0.starts_with(prefix)), "{term:?} {prefix:?}");
                skipped += resumed - at - 1;
                for (term, meta) in all[resumed..].iter().take(2 * LEX_GROUP) {
                    assert_eq!(terms.next(), Some(*meta), "after {prefix:?} from {at}");
                    assert_eq!(terms.term(), term, "after {prefix:?} from {at}");
                }
                assert_eq!(terms.next().is_none(), resumed + 2 * LEX_GROUP >= all.len());
            }
        }
        assert!(skipped > 10 * all.len(), "{skipped}");
    }

    /// Every posting shape reads back: densities from two rows to all rows, tfs across every code.
    #[test]
    fn postings_read_back() {
        let mut s = 0x9E3779B97F4A7C15u64;
        let mut next = move || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s
        };
        for n_rows in [1usize, 64, 65, 1000, 5000] {
            let mut cases = Vec::new(); // (rows, tfs) per term
            for (keep_one_in, tf_range) in [(1u64, 1u64), (1, 300), (2, 3), (3, 20), (5, 4), (10, 1), (10, 5), (20, 2), (30, 9), (50, 300), (200, 2), (1000, 1), (1000, 40)] {
                let rows: Vec<u32> = (0..n_rows as u32).filter(|_| next() % keep_one_in == 0).collect();
                let tfs: Vec<u32> = rows.iter().map(|_| 1 + (next() % tf_range) as u32 * (next() % 3 == 0) as u32).collect();
                cases.push((rows, tfs));
            }
            cases.push((vec![0], vec![7]));
            cases.push((vec![n_rows as u32 - 1], vec![1]));
            // rows of every length, and for each posting `tf` ascending positions below its row's length
            let dl: Vec<u32> = (0..n_rows).map(|r| 400 + (r as u32 * 7919) % 3000).collect();
            let positions: Vec<Vec<u32>> = cases
                .iter()
                .map(|(rows, tfs)| {
                    let mut out = Vec::new();
                    for (&row, &tf) in rows.iter().zip(tfs) {
                        let (len, mut at) = (dl[row as usize], next() as u32 % 3);
                        for k in 0..tf {
                            out.push(at.min(len - tf + k)); // room is left for the rest
                            at = out[out.len() - 1] + 1 + next() as u32 % (len / tf).max(1);
                        }
                    }
                    out
                })
                .collect();
            let mut asm = Assembler::new(
                Order::Added,
                SegMeta { schema: SchemaId::default(), order_field: Some(0) },
                vec![FieldInput { cfg: FieldCfg { params: Params::default(), positions: true, gaps: PositionGaps::Collapse, analyzer: String::new(), search_analyzer: String::new() }, dl, nulls: None, ext: Vec::new() }],
                Vec::new(),
                (0..n_rows as u64).collect(),
            );
            for (i, (rows, tfs)) in cases.iter().enumerate() {
                asm.term(format!("term{i:03}").as_bytes(), rows, tfs, &positions[i]).unwrap();
            }
            let idx = asm.finish();
            let blocks = idx.blocks();
            assert!(idx.lookup(b"term").is_none() && idx.lookup(b"term0000").is_none() && idx.lookup(b"zzz").is_none());
            let (mut terms, mut seen) = (idx.terms(), 0);
            while let Some(meta) = terms.next() {
                assert_eq!(idx.lookup(terms.term()), Some(meta));
                seen += 1;
            }
            assert_eq!(seen, cases.len());
            for (i, (rows, tfs)) in cases.iter().enumerate() {
                let meta = idx.lookup(format!("term{i:03}").as_bytes()).unwrap_or_else(|| panic!("term {i} of {n_rows} rows"));
                let p = idx.postings(&meta);
                assert_eq!(p.df, rows.len());
                let (mut got, mut got_pos, mut buf, mut cursor) = (Vec::new(), Vec::new(), Vec::new(), PosCursor::default());
                p.for_each(blocks, |row, tf, at| {
                    got.push((row, tf));
                    p.positions(at, tf, &mut cursor, &mut buf);
                    got_pos.extend_from_slice(&buf);
                });
                // in any order too: every 7th posting, backwards
                let mut start = 0;
                let starts: Vec<usize> = tfs.iter().map(|&tf| (start, start += tf as usize).0).collect();
                for at in (0..rows.len()).rev().step_by(7) {
                    p.positions(at, tfs[at], &mut cursor, &mut buf);
                    assert_eq!(buf, positions[i][starts[at]..starts[at] + tfs[at] as usize], "posting {at} of term {i}");
                }
                let want: Vec<(u32, u32)> = rows.iter().copied().zip(tfs.iter().copied()).collect();
                assert_eq!(got, want, "term {i} of {n_rows} rows");
                assert_eq!(got_pos, positions[i], "positions of term {i} of {n_rows} rows");
                for b in 0..blocks {
                    let in_block: Vec<usize> = (0..rows.len()).filter(|&j| rows[j] >> SHIFT == b).collect();
                    let mask = in_block.iter().fold(0u64, |m, &j| m | 1 << (rows[j] & 63));
                    let known = |c: (u64, usize)| (c.0, if c.1 == UNKNOWN { p.first(b) } else { c.1 });
                    assert_eq!(p.block(b).map(known), in_block.first().map(|&first| (mask, first)), "term {i} block {b}");
                    if let Some(&first) = in_block.first() {
                        let max = in_block.iter().map(|&j| tfs[j]).max().unwrap();
                        assert_eq!(p.block_tf(b, mask, first), max, "term {i} block {b}");
                    }
                    if let Some(byte) = p.bound(b) {
                        assert_eq!(byte == 0, in_block.is_empty(), "term {i} block {b}");
                    }
                    // a scan may start at any block
                    let mut ored = vec![0u64; (blocks - b).min(70) as usize];
                    p.or_into(b, &mut ored);
                    let want: Vec<u64> = (b..b + ored.len() as u32).map(|b| p.block(b).map_or(0, |c| c.0)).collect();
                    assert_eq!(ored, want, "term {i} from block {b}");
                    let mut bounded = Vec::new();
                    p.for_each_bounded(b..blocks, |b, m, first, tf| {
                        assert_eq!(tf, p.max_tf(first, m.count_ones() as usize), "term {i} block {b}");
                        bounded.push((b, m, first));
                    });
                    let mut from_here = Vec::new();
                    p.for_each_block(b..blocks, |b, m, first| from_here.push((b, m, first)));
                    let want: Vec<(u32, u64, usize)> = (b..blocks).filter_map(|b| p.block(b).map(|(m, _)| (b, m, p.first(b)))).collect();
                    assert_eq!(from_here, want, "term {i} from block {b}");
                    assert_eq!(bounded, want, "term {i} from block {b}");
                }
            }
        }
    }
}

#[cfg(test)]
mod v7 {
    use super::*;
    use crate::{oracle, AllVisible, Part, Search};

    fn built(positions: bool, n: usize) -> Segment {
        let mut o = BuildOptions::default();
        (o.analyzer, o.positions) = (Analyzer::whitespace(), positions);
        let mut b = Builder::new(o).unwrap();
        for (i, d) in oracle::corpus(n, 7, 60).iter().enumerate() {
            b.add(i as u64, d).unwrap();
        }
        b.finish().unwrap()
    }

    fn bytes_of(s: &Segment) -> Vec<u64> {
        let mut v = Vec::new();
        s.index().write_to(&mut v).unwrap();
        let mut words = vec![0u64; v.len().div_ceil(8)];
        // SAFETY: the u64s hold at least v.len() bytes
        unsafe { std::slice::from_raw_parts_mut(words.as_mut_ptr().cast::<u8>(), v.len()) }.copy_from_slice(&v);
        words.truncate(v.len() / 8);
        words
    }

    fn reopen(words: Vec<u64>) -> io::Result<Segment> {
        struct W(Vec<u64>);
        impl AsRef<[u8]> for W {
            fn as_ref(&self) -> &[u8] {
                as_bytes(&self.0)
            }
        }
        Segment::from_bytes(Arc::new(W(words)))
    }

    #[test]
    fn round_trip() {
        let mem = built(true, 3_000);
        let file = reopen(bytes_of(&mem)).unwrap();
        file.verify().unwrap();
        let info = file.info();
        assert_eq!((info.format_version, info.order_field, info.fields, info.schema), (7, Some(0), 1, SchemaId::default()));
        assert_eq!(info.bytes, mem.info().bytes);
        let search = |s: &Segment, q| Search::new(vec![Part::new(s.clone(), None)], q).unwrap();
        for seed in 0..60 {
            let q = oracle::random_query(seed, 3);
            let (a, b) = (search(&mem, q.clone()), search(&file, q));
            assert_eq!(a.top_k(50).unwrap(), b.top_k(50).unwrap(), "seed {seed}");
            assert_eq!(a.count(&mut AllVisible).unwrap(), b.count(&mut AllVisible).unwrap());
        }
    }

    #[test]
    fn v6_refused() {
        let mut words = bytes_of(&built(false, 100));
        words[1] = (words[1] & !0xffff_ffff) | 6; // the version, after the 8-byte magic
        let e = reopen(words).err().expect("refused");
        let Some(crate::Diagnostic::Incompatible(inc)) = crate::diagnostic(&e) else { panic!("an Incompatible payload") };
        assert_eq!((inc.what, inc.found), ("segment", 6));
    }

    /// A format 7 header with these counts, `len` bytes long, its checksum made to match where
    /// the counts put it (if it fits).
    fn header_with(fields: u16, cols: u16, secs: u32, len: usize) -> Vec<u64> {
        let mut h = vec![0u8; len.next_multiple_of(8)];
        h[..8].copy_from_slice(MAGIC);
        h[8..12].copy_from_slice(&VERSION.to_le_bytes());
        h[12..16].copy_from_slice(&secs.to_le_bytes());
        h[16..20].copy_from_slice(&SHIFT.to_le_bytes());
        h[52..54].copy_from_slice(&fields.to_le_bytes());
        h[54..56].copy_from_slice(&cols.to_le_bytes());
        h[56..58].copy_from_slice(&u16::MAX.to_le_bytes()); // no order field
        let crc_at = FIELDS_AT as u64 + 64 * fields as u64 + 8 * cols as u64 + 32 * secs as u64;
        if crc_at + 4 <= h.len() as u64 {
            let crc = crc32fast::hash(&h[..crc_at as usize]);
            h[crc_at as usize..crc_at as usize + 4].copy_from_slice(&crc.to_le_bytes());
        }
        h.chunks(8).map(|c| u64::from_le_bytes(c.try_into().unwrap())).collect()
    }

    /// Every section's checksum and the header's made to match the bytes again.
    fn reseal(words: &mut [u64]) {
        let b: &mut [u8] = bytemuck_bytes(words);
        let u16_at = |b: &[u8], o: usize| u16::from_le_bytes(b[o..o + 2].try_into().unwrap()) as usize;
        let u64_at = |b: &[u8], o: usize| u64::from_le_bytes(b[o..o + 8].try_into().unwrap()) as usize;
        let secs = u32::from_le_bytes(b[12..16].try_into().unwrap()) as usize;
        let (table, crc_at) = header_layout(u16_at(b, 52), u16_at(b, 54), secs);
        for k in 0..secs {
            let e = table + SECTION_BYTES * k;
            let (off, len) = (u64_at(b, e + 8), u64_at(b, e + 16));
            let crc = crc32fast::hash(&b[off..off + len]);
            b[e + 24..e + 28].copy_from_slice(&crc.to_le_bytes());
        }
        let crc = crc32fast::hash(&b[..crc_at]);
        b[crc_at..crc_at + 4].copy_from_slice(&crc.to_le_bytes());
    }

    fn bytemuck_bytes(words: &mut [u64]) -> &mut [u8] {
        // SAFETY: u64s are 8 initialized bytes each
        unsafe { std::slice::from_raw_parts_mut(words.as_mut_ptr().cast::<u8>(), words.len() * 8) }
    }

    /// Where each section of kind `kind` is: (offset, bytes).
    fn sections_of(words: &[u64], kinds: &[u16]) -> Vec<(usize, usize)> {
        let b = as_bytes(words);
        let u16_at = |o: usize| u16::from_le_bytes(b[o..o + 2].try_into().unwrap());
        let u64_at = |o: usize| u64::from_le_bytes(b[o..o + 8].try_into().unwrap()) as usize;
        let secs = u32::from_le_bytes(b[12..16].try_into().unwrap()) as usize;
        let (table, _) = header_layout(u16_at(52) as usize, u16_at(54) as usize, secs);
        (0..secs).map(|k| table + SECTION_BYTES * k).filter(|&e| kinds.contains(&u16_at(e))).map(|e| (u64_at(e + 8), u64_at(e + 16))).collect()
    }

    /// Follow-up 3: bytes changed in the lexicon, its group heads, the postings or the positions,
    /// every checksum recomputed, never panic the open, a term walk, lookups or `verify_deep`,
    /// which refuses them with InvalidData; a segment that still passes answers every term's search.
    #[test]
    fn resealed_damage_is_invalid_data_never_a_panic() {
        for (positions, n) in [(true, 3_000), (false, 1_500)] {
            let seg = built(positions, n);
            let good = bytes_of(&seg);
            let mut terms = Vec::new();
            let mut it = seg.index().terms();
            while it.next().is_some() {
                terms.push(it.term().to_vec());
            }
            let spans = sections_of(&good, &[S_LEX_HEADS, S_LEX, S_POST, S_POS]);
            let (mut x, mut caught) = (5u64, 0);
            const TRIES: usize = 400;
            for _ in 0..TRIES {
                x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                let (off, len) = spans[(x >> 40) as usize % spans.len()];
                let (at, bit) = (off + (x >> 8) as usize % len.max(1), (x >> 3) as u8 % 8);
                let mut w = good.clone();
                bytemuck_bytes(&mut w)[at] ^= 1 << bit;
                reseal(&mut w);
                let run = std::panic::catch_unwind(|| {
                    let seg = reopen(w).expect("only the header is read at open");
                    let idx = seg.index();
                    let mut it = idx.terms();
                    while it.next().is_some() {}
                    for t in &terms {
                        if let Some(m) = idx.lookup(t) {
                            let _ = idx.postings(&m);
                        }
                    }
                    match seg.verify_deep() {
                        Err(e) => Some(e.kind()),
                        Ok(()) => {
                            // what verifies is safe to search
                            for t in &terms {
                                let q = crate::Query::Term(String::from_utf8_lossy(t).into_owned());
                                let s = Search::new(vec![Part::new(seg.clone(), None)], q).unwrap();
                                s.top_k(10).unwrap();
                                s.count(&mut AllVisible).unwrap();
                            }
                            None
                        }
                    }
                });
                match run {
                    Err(_) => panic!("a resealed flip at byte {at} panicked"),
                    Ok(Some(kind)) => {
                        assert_eq!(kind, io::ErrorKind::InvalidData, "flip at byte {at}");
                        caught += 1;
                    }
                    Ok(None) => {}
                }
            }
            // many flips leave a segment that is consistent, just different (a position, a row of a
            // term in one or two rows, a term's text): what checksums are for; the rest are caught
            assert!(caught * 2 >= TRIES, "verify caught only {caught} of {TRIES} resealed flips");
            assert!(reopen(good).unwrap().verify_deep().is_ok());
        }
    }

    /// One string in one collapsing field and the same string as a one-element list place every
    /// token alike (stacked ones share a place), so the segments are byte for byte the same.
    #[test]
    fn fast_path_places_as_field_tokens() {
        for config in ["whitespace", "standard stop=english", "standard stem=english stop=english maxtoken=4"] {
            let mut o = BuildOptions::default();
            o.analyzer = config.parse().unwrap();
            o.positions = true;
            let (mut one, mut many) = (Builder::new(o.clone()).unwrap(), Builder::new(o).unwrap());
            for (i, d) in oracle::corpus(300, 9, 40).iter().enumerate() {
                let d = format!("{d} the and of internationalization {d}");
                one.add_row(i as u64, &[Some(TextValue::One(&d))], &[]).unwrap();
                many.add_row(i as u64, &[Some(TextValue::Many(&[&d]))], &[]).unwrap();
            }
            assert_eq!(bytes_of(&one.finish().unwrap()), bytes_of(&many.finish().unwrap()), "{config}");
        }
    }

    /// Codex r3 #2, #3: `verify_deep` checks what a block's bounds and filters trust besides the
    /// postings: block length classes, field statistics, NULL rows, and column summaries.
    #[test]
    fn deep_checks_lengths_and_summaries() {
        let mut o = BuildOptions::default();
        o.schema = Some(Schema::new(SchemaId::default(), vec![crate::FieldSpec::new(Analyzer::whitespace())], vec![crate::ColumnSpec::new(crate::ColumnKind::Int, false)]));
        let mut b = Builder::new(o).unwrap();
        for (i, d) in oracle::corpus(300, 7, 30).iter().enumerate() {
            b.add_row(i as u64, &[(i % 17 != 0).then_some(TextValue::One(d))], &[Value::Int(i as i64 % 9)]).unwrap();
        }
        let good = bytes_of(&b.finish().unwrap());
        assert!(reopen(good.clone()).unwrap().verify_deep().is_ok());
        let damaged = |kind: u16, at: usize, byte: u8| {
            let mut w = good.clone();
            let (off, len) = sections_of(&w, &[kind])[0];
            bytemuck_bytes(&mut w)[off + at.min(len / 2)] = byte; // usize::MAX: the middle
            reseal(&mut w);
            let seg = reopen(w).unwrap();
            assert!(seg.verify().is_ok(), "kind {kind}: the cheap checks pass");
            seg.verify_deep().err().map(|e| e.kind())
        };
        assert_eq!(damaged(S_BLEN, 1, 255), Some(io::ErrorKind::InvalidData), "a block's length class");
        assert_eq!(damaged(S_COL_SUMS, 0, 64), Some(io::ErrorKind::InvalidData), "a summary's NULL count");
        assert_eq!(damaged(S_LENGTHS, usize::MAX, 0xff), Some(io::ErrorKind::InvalidData), "a row's length, against the statistics");
    }

    /// Codex r3 #10: opening reads no per-row array (the extents' order is `verify`'s to check).
    #[test]
    fn extents_checked_by_verify_not_open() {
        let mut f = crate::FieldSpec::new("standard stop=english".parse().unwrap());
        (f.positions, f.gaps) = (true, PositionGaps::Preserve);
        let mut o = BuildOptions::default();
        o.schema = Some(Schema::new(SchemaId::default(), vec![f], vec![]));
        let mut b = Builder::new(o).unwrap();
        for i in 0..200u64 {
            let texts = ["alpha the beta", "of and the", "gamma"];
            let els: Vec<&str> = texts.iter().copied().cycle().skip(i as usize % 3).take(2).collect();
            b.add_row(i, &[Some(TextValue::Many(&els))], &[]).unwrap();
        }
        let mut w = bytes_of(&b.finish().unwrap());
        let (off, len) = sections_of(&w, &[S_EXT_ROWS])[0];
        assert!(len >= 8, "a few rows have extents past their lengths");
        let bytes = bytemuck_bytes(&mut w);
        bytes.copy_within(off..off + 4, off + len - 4); // the last row now repeats the first: out of order
        reseal(&mut w);
        let seg = reopen(w).expect("opening checks sizes, not order");
        assert_eq!(seg.verify().err().map(|e| e.kind()), Some(io::ErrorKind::InvalidData));
    }

    /// Wide numerics in a covered column: blocks whose summaries mix narrow and wide (a narrow
    /// min and a wide max, and the reverse) filter exactly whatever the constant (on, between and
    /// past them); wide bytes made unreadable, every checksum recomputed, fail `verify` with
    /// InvalidData and never panic a search.
    #[test]
    fn wide_numeric_columns() {
        use crate::{CmpOp, ColumnKind, ColumnSpec, Filter, Pred, Query};
        let schema = Schema::new(SchemaId::default(), vec![crate::FieldSpec::new(Analyzer::whitespace())], vec![ColumnSpec::new(ColumnKind::Numeric { scale: 2 }, false)]);
        let num = |t: &str| Value::numeric_from_text(t, Some(2)).unwrap();
        let huge = |k: usize, neg: bool| num(&format!("{}{k}{}", if neg { "-" } else { "" }, "0".repeat(45)));
        // block 0: narrow, one wide max; block 1: wide, one narrow min; block 2: narrow; block 3: wide negatives
        let values: Vec<Value<'static>> = (0..256usize)
            .map(|i| match i / 64 {
                0 if i == 10 => huge(5, false),
                0 => num(&format!("{i}.25")),
                1 if i == 70 => num("-3.50"),
                1 => huge(i % 9 + 1, false),
                2 => num(&format!("-{i}")),
                _ => huge(i % 7 + 1, true),
            })
            .collect();
        let mut o = BuildOptions::default();
        (o.schema, o.analyzer) = (Some(schema.clone()), Analyzer::whitespace());
        let mut b = Builder::new(o).unwrap();
        for (i, v) in values.iter().enumerate() {
            b.add_row(i as u64, &[Some(TextValue::One("a"))], std::slice::from_ref(v)).unwrap();
        }
        let seg = b.finish().unwrap();
        let rows: Vec<oracle::Row> = values.iter().enumerate().map(|(i, v)| oracle::Row { id: i as u64, texts: vec![Some(vec!["a".into()])], values: vec![v.clone()], excluded: false }).collect();
        let consts = [num("-3.50"), num("10.25"), num("0"), huge(5, false), huge(1, false), huge(9, false), num(&format!("9{}", "9".repeat(60))), huge(1, true), huge(7, true), num("-200")];
        for c in &consts {
            for op in [CmpOp::Lt, CmpOp::Le, CmpOp::Eq, CmpOp::Ge, CmpOp::Gt, CmpOp::Ne] {
                let p = Pred::And(vec![Pred::Leaf { field: 0, query: Query::Term("a".into()), weight: crate::Weighting::Bm25 }, Pred::Filter(Filter::Cmp { col: 0, op, value: c.clone() })]);
                let got = Search::new(vec![Part::new(seg.clone(), None)], p.clone()).unwrap().count(&mut AllVisible).unwrap();
                assert_eq!(got, oracle::search(&rows, &schema, &p, &[]).len() as u64, "{op:?} {c:?}");
            }
        }
        // the first wide value's exponent set past Postgres's limit, checksums recomputed
        let mut w = bytes_of(&seg);
        let (off, len) = sections_of(&w, &[S_COL_VALS])[0];
        let bytes = bytemuck_bytes(&mut w);
        let at = (off..off + len).find(|&i| bytes[i] == 14).expect("a wide value");
        bytes[at + 6..at + 10].copy_from_slice(&((i32::MAX as u32) ^ 0x8000_0000).to_be_bytes());
        reseal(&mut w);
        let bad = reopen(w).expect("opening reads no value");
        assert_eq!(bad.verify().err().map(|e| e.kind()), Some(io::ErrorKind::InvalidData));
        assert!(bad.verify_deep().is_err());
        let p = Pred::Filter(Filter::Cmp { col: 0, op: CmpOp::Gt, value: num("0") });
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| Search::new(vec![Part::new(bad.clone(), None)], p).unwrap().count(&mut AllVisible)));
        assert!(r.is_ok(), "a search over the unverified bytes panicked");
    }

    /// `verify` is what runs on open: checksums and columns, no work per term or posting (a fixed
    /// budget: no term walked, no varint read), while `verify_deep` walks every term.
    #[test]
    fn verify_stays_cheap() {
        let seg = reopen(bytes_of(&built(true, 3_000))).unwrap();
        let counts = || (TERMS_CHECKED.with(|n| n.get()), VARINTS.with(|n| n.get()));
        let before = counts();
        seg.verify().unwrap();
        assert_eq!(counts(), before, "verify read terms");
        seg.verify_deep().unwrap();
        assert_eq!(counts().0, before.0 + 1);
    }

    /// Where the header of these bytes ends, its checksum included.
    fn header_end(words: &[u64]) -> usize {
        let b = as_bytes(words);
        let u16_at = |o: usize| u16::from_le_bytes([b[o], b[o + 1]]) as usize;
        header_layout(u16_at(52), u16_at(54), u32::from_le_bytes(b[12..16].try_into().unwrap()) as usize).1 + 4
    }

    /// The header's checksum made to match its bytes again (where its counts put it, if inside).
    fn reseal_header(words: &mut [u64]) {
        let b: &mut [u8] = bytemuck_bytes(words);
        let u16_at = |b: &[u8], o: usize| u16::from_le_bytes([b[o], b[o + 1]]) as usize;
        let (_, crc_at) = header_layout(u16_at(b, 52), u16_at(b, 54), u32::from_le_bytes(b[12..16].try_into().unwrap()) as usize);
        if crc_at + 4 <= b.len() {
            let crc = crc32fast::hash(&b[..crc_at]);
            b[crc_at..crc_at + 4].copy_from_slice(&crc.to_le_bytes());
        }
    }

    /// Bulk delete's R31 check (`exclude_checksum`, write-path Task 9 follow-up): intact bytes
    /// give `checksum`'s answer; a damaged byte of the ids section is refused (InvalidData); a
    /// damaged header byte is refused at open, and with the header's checksum made to match (as
    /// in another segment's header) it is never accepted where `checksum` refuses it (CRC-32's
    /// residue: a header followed by its own CRC32 adds the same to a file's CRC32 whatever its
    /// fields, so neither sees those), and a changed section CRC32 in it is refused (`checksum`
    /// doesn't see that one); a byte changed in a section it doesn't read leaves its answer as it
    /// was (`checksum`'s changes); a stop is Interrupted.
    #[test]
    fn exclude_checksum_covers_header_and_ids() {
        let good = bytes_of(&built(true, 3_000));
        let seg = reopen(good.clone()).unwrap();
        let want = (as_bytes(&good).len() as u64, crc32fast::hash(as_bytes(&good)));
        assert_eq!(seg.checksum(&|| false).unwrap(), want);
        assert_eq!(seg.exclude_checksum(&|| false).unwrap(), want);
        assert_eq!(seg.written_checksum().unwrap(), want);
        assert_eq!(built(true, 3_000).written_checksum().unwrap(), want, "one built in memory");
        let flipped = |at: usize, header: bool| {
            let mut w = good.clone();
            bytemuck_bytes(&mut w)[at] ^= 0x5a;
            if header {
                reseal_header(&mut w);
            }
            reopen(w)
        };
        let (off, len) = sections_of(&good, &[S_IDS])[0];
        for at in [off, off + len / 2, off + len - 1] {
            let r = flipped(at, false).unwrap().exclude_checksum(&|| false);
            assert_eq!(r.map_err(|e| e.kind()), Err(io::ErrorKind::InvalidData), "ids byte {at} (section at {off}, {len} bytes)");
        }
        let head = header_end(&good);
        for at in 0..head {
            assert!(flipped(at, false).is_err(), "header byte {at} of {head} opened unsealed");
            if let Ok(s) = flipped(at, at < head - 4) {
                if s.exclude_checksum(&|| false).ok() == Some(want) {
                    assert_eq!(s.checksum(&|| false).unwrap(), want, "header byte {at} of {head}: accepted where checksum refuses");
                }
            }
        }
        let secs = u32::from_le_bytes(as_bytes(&good)[12..16].try_into().unwrap()) as usize;
        for k in 0..secs {
            let s = flipped(head - 4 - SECTION_BYTES * (secs - k) + 24, true).unwrap();
            assert_ne!(s.exclude_checksum(&|| false).ok(), Some(want), "section {k}'s recorded CRC32 changed");
        }
        for (off, len) in sections_of(&good, &[S_LEX_HEADS, S_LEX, S_POST, S_POS, S_LENGTHS, S_BLEN]) {
            let s = flipped(off + len / 2, false).unwrap();
            assert_eq!(s.exclude_checksum(&|| false).unwrap(), want, "a section at {off} it doesn't read");
            assert_eq!(s.written_checksum().unwrap(), want, "a section at {off}: what was written");
            assert_ne!(s.checksum(&|| false).unwrap(), want, "a section at {off}: the whole file's checksum");
        }
        assert_eq!(seg.exclude_checksum(&|| true).map_err(|e| e.kind()), Err(io::ErrorKind::Interrupted));
        assert_eq!(seg.exclude_checksum_bytes(), head as u64 + len as u64, "the header and the ids section");
    }

    /// `exclude_checksum` reads no byte of the sections it doesn't cover: their whole pages made
    /// unreadable (PROT_NONE; a read there ends the test process with SIGBUS or SIGSEGV), it
    /// still gives `checksum`'s answer of the intact bytes, and `exclude` excludes from the ids.
    #[cfg(unix)]
    #[test]
    fn exclude_checksum_reads_no_other_section() {
        extern "C" {
            fn mprotect(addr: *mut std::ffi::c_void, len: usize, prot: i32) -> i32;
        }
        const PROT_NONE: i32 = 0;
        const PAGES: usize = 1 << 16; // a multiple of each page size this runs on (4, 16, 64 KiB)
        let good = bytes_of(&built(true, 20_000));
        let b = as_bytes(&good);
        let want = (b.len() as u64, crc32fast::hash(b));
        let mut map = memmap2::MmapMut::map_anon(b.len()).unwrap();
        map.copy_from_slice(b);
        let base = map.as_ptr() as usize;
        let mut hidden = Vec::new();
        for (off, len) in sections_of(&good, &[S_LEX_HEADS, S_LEX, S_POST, S_POS, S_LENGTHS, S_BLEN]) {
            let (from, to) = (off.next_multiple_of(PAGES), (off + len) / PAGES * PAGES);
            if to > from {
                // SAFETY: whole pages of the mapping (its start is page-aligned), inside one section
                assert_eq!(unsafe { mprotect((base + from) as *mut std::ffi::c_void, to - from, PROT_NONE) }, 0);
                hidden.push(to - from);
            }
        }
        assert!(hidden.len() >= 2 && hidden.iter().sum::<usize>() * 2 >= b.len(), "most of the file hidden: {hidden:?} of {}", b.len());
        let seg = Segment::from_bytes(Arc::new(map)).unwrap();
        assert_eq!(seg.exclude_checksum(&|| false).unwrap(), want);
        let ex = seg.exclude(None, |id| id % 7 == 0).unwrap();
        assert_eq!(ex.excluded(), (0..20_000u64).filter(|id| id % 7 == 0).count() as u64);
    }

    #[test]
    fn bad_headers_are_errors() {
        for (fields, cols, secs, len, what) in [
            (0, 0, 0, 72, "zero fields and no sections"),
            (1, 0, 0, 72, "truncated in the field table"),
            (1, 0, 3, 128 + 8, "truncated in the section table"),
            (u16::MAX, u16::MAX, u32::MAX, 4096, "huge counts"),
            (1, 0, u32::MAX, 200, "a section count that overflows"),
            (2, 0, 0, 200, "two fields and nothing else"),
        ] {
            let r = std::panic::catch_unwind(|| reopen(header_with(fields, cols, secs, len)).map(drop));
            let r = r.unwrap_or_else(|_| panic!("{what}: panicked"));
            assert!(r.is_err(), "{what}: opened");
        }
    }

    /// Stepping over a term's statistics ends where reading them does, on any bytes: a walk by name
    /// gives the terms that a walk with statistics gives.
    #[test]
    fn statistics_are_stepped_over_as_they_are_read() {
        let mut x = 7u64;
        let mut byte = |n: u64| {
            x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            ((x >> 33) % n) as u8
        };
        for case in 0..200_000 {
            let len = byte(40) as usize;
            // mostly short varints, some of any length, some cut short by the end
            let mut bytes: Vec<u8> = (0..len).map(|_| if byte(4) == 0 { 0x80 | byte(128) } else { byte(128) }).collect();
            if let (Some(df), true) = (bytes.first_mut(), case % 2 == 0) {
                *df = byte(5);
            }
            for positions in [false, true] {
                let (mut read, mut skipped) = (0, 0);
                Meta::read(&bytes, &mut read, positions, 0);
                Meta::skip(&bytes, &mut skipped, positions);
                assert_eq!(skipped, read, "{bytes:?} {positions}");
            }
        }
        // one field without positions, one with, and one of each
        for fields in [&[false][..], &[true], &[true, false], &[false, true]] {
            let field = |&positions: &bool| {
                let mut f = crate::FieldSpec::new(Analyzer::whitespace());
                f.positions = positions;
                f
            };
            let mut o = BuildOptions::default();
            o.schema = Some(Schema::new(SchemaId::default(), fields.iter().map(field).collect(), vec![]));
            let mut b = Builder::new(o).unwrap();
            for i in 0..3_000 {
                let text = format!("w{i} w{} x{} all all", i % 90, i / 2); // terms of one row, of two and of many
                b.add_row(i, &vec![Some(crate::TextValue::One(&text)); fields.len()], &[]).unwrap();
            }
            let seg = b.finish().unwrap();
            let idx = seg.index();
            let (mut named, mut read) = (idx.terms(), idx.terms());
            let mut before = Vec::new();
            while read.next().is_some() {
                let shared = named.next_name().unwrap();
                assert_eq!((named.term(), named.pos), (read.term(), read.pos));
                assert!(shared <= before.len() && before.get(..shared) == read.term().get(..shared), "what a term keeps of the one before");
                before = read.term().to_vec();
            }
            assert!(named.next_name().is_none() && idx.terms_count() == 4_501 * fields.len());
        }
    }

    #[test]
    fn inline_positions_skip() {
        // a term in one row, a thousand times: its positions sit in the lexicon
        let mut b = Builder::raw(Params::default(), Analyzer::whitespace()).unwrap();
        b.add(1, &"x ".repeat(1_000)).unwrap();
        b.add(2, "y").unwrap();
        let idx = b.finish_index();
        VARINTS.with(|v| v.set(0));
        let m = idx.lookup(b"x").unwrap();
        assert_eq!(m.df, 1);
        assert!(VARINTS.with(|v| v.get()) < 40, "{} varints read to look x up", VARINTS.with(|v| v.get()));
        let (mut out, mut at) = (Vec::new(), PosCursor::default());
        idx.postings(&m).positions(0, 1_000, &mut at, &mut out);
        assert_eq!(out, (0..1_000).collect::<Vec<u32>>());
    }
}

#[cfg(test)]
mod fields {
    use super::*;
    use crate::{oracle, FieldSpec, Part};

    fn schema(n: usize, gaps: PositionGaps, positions: bool, order_field: Option<u16>) -> Schema {
        let mut f = FieldSpec::new(Analyzer::whitespace());
        (f.gaps, f.positions) = (gaps, positions);
        let mut s = Schema::new(SchemaId { base: 77, paths: 0 }, vec![f; n], vec![]);
        s.order_field = order_field;
        s
    }

    fn builder(s: Schema) -> Builder {
        let mut o = BuildOptions::default();
        o.schema = Some(s);
        Builder::new(o).unwrap()
    }

    type Doc = (u64, Option<String>, Option<String>);

    fn docs(n: usize, seed: u64) -> Vec<Doc> {
        let (titles, bodies) = (oracle::corpus(n, seed, 6), oracle::corpus(n, seed + 1, 40));
        (0..n)
            .map(|i| {
                let title = match i % 20 {
                    0 | 1 => None,
                    2 => Some(String::new()),
                    _ => Some(titles[i].clone()),
                };
                (i as u64 * 3, title, Some(bodies[i].clone()))
            })
            .collect()
    }

    fn build(s: &Schema, d: &[Doc]) -> Segment {
        let mut b = builder(s.clone());
        for (id, t, body) in d {
            b.add_row(*id, &[t.as_deref().map(TextValue::One), body.as_deref().map(TextValue::One)], &[]).unwrap();
        }
        b.finish().unwrap()
    }

    /// Per row (by id): each field's length or None, and each field's terms with their positions.
    fn rows_of(idx: &Index) -> Vec<(u64, Vec<Option<u32>>, Vec<Vec<(String, u32)>>)> {
        let nf = idx.fields.len();
        let mut out: Vec<(u64, Vec<Option<u32>>, Vec<Vec<(String, u32)>>)> = (0..idx.rows())
            .map(|r| (idx.id(r), (0..nf).map(|f| (!idx.fields[f].is_null(r)).then(|| idx.fields[f].dl(r))).collect(), vec![Vec::new(); nf]))
            .collect();
        let mut terms = idx.terms();
        while let Some(m) = terms.next() {
            let (f, name) = (m.field as usize, String::from_utf8(idx.term_text(terms.term()).to_vec()).unwrap());
            let p = idx.postings(&m);
            let (mut cur, mut buf) = (PosCursor::default(), Vec::new());
            p.for_each(idx.blocks(), |row, tf, i| {
                p.positions(i, tf, &mut cur, &mut buf);
                assert_eq!(buf.len() as u32, if idx.fields[f].pos.is_some() { tf } else { 0 });
                for &x in &buf {
                    out[row as usize].2[f].push((name.clone(), x));
                }
            });
        }
        for r in &mut out {
            r.2.iter_mut().for_each(|t| t.sort());
        }
        out.sort_by_key(|r| r.0);
        out
    }

    fn want_rows(s: &Schema, d: &[Doc]) -> Vec<(u64, Vec<Option<u32>>, Vec<Vec<(String, u32)>>)> {
        let mut out: Vec<_> = d
            .iter()
            .map(|(id, t, b)| {
                let mut lens = Vec::new();
                let mut terms = Vec::new();
                for (f, text) in [t, b].into_iter().enumerate() {
                    let mut toks = Vec::new();
                    if let Some(text) = text {
                        crate::analyzer::try_field_tokens(&s.fields[f].analyzer, s.fields[f].gaps, TextValue::One(text), |w, p| toks.push((w.to_string(), p))).unwrap();
                    }
                    lens.push(text.as_ref().map(|_| toks.len() as u32));
                    toks.sort();
                    terms.push(toks);
                }
                (*id, lens, terms)
            })
            .collect();
        out.sort_by_key(|r| r.0);
        out
    }

    #[test]
    fn two_field_build() {
        let s = schema(2, PositionGaps::Collapse, true, None);
        let d = docs(5_000, 3);
        let seg = build(&s, &d);
        let idx = seg.index();
        assert_eq!(idx.fields.len(), 2);
        assert_eq!(seg.info().order_field, Some(1), "bodies are longer");
        assert_eq!(rows_of(idx), want_rows(&s, &d));
        let nonnull = d.iter().filter(|r| r.1.is_some()).count();
        assert_eq!(idx.fields[0].stats.n as usize, nonnull);
        assert_eq!(idx.fields[1].stats.n as usize, d.len());
        // the same word in two fields is two lexicon entries
        let t0 = idx.lookup_in(0, b"t0").unwrap();
        let t1 = idx.lookup_in(1, b"t0").unwrap();
        assert_ne!(t0.df, t1.df);
        // and a reopened file says the same
        let mut bytes = Vec::new();
        idx.write_to(&mut bytes).unwrap();
        let words: Vec<u64> = bytes.chunks(8).map(|c| u64::from_le_bytes(c.try_into().unwrap())).collect();
        let again = Index::from_bytes(Arc::new(Words8(words))).unwrap();
        again.verify().unwrap();
        assert_eq!(rows_of(&again), want_rows(&s, &d));
        assert_eq!(again.fields[0].stats.n, idx.fields[0].stats.n);
    }

    struct Words8(Vec<u64>);
    impl AsRef<[u8]> for Words8 {
        fn as_ref(&self) -> &[u8] {
            as_bytes(&self.0)
        }
    }

    #[test]
    fn one_field_add_row_is_add() {
        let docs = oracle::corpus(2_000, 5, 30);
        let mut a = Builder::raw(Params::default(), Analyzer::whitespace()).unwrap();
        let mut b = Builder::raw(Params::default(), Analyzer::whitespace()).unwrap();
        for (i, d) in docs.iter().enumerate() {
            a.add(i as u64, d).unwrap();
            b.add_row(i as u64, &[Some(TextValue::One(d))], &[]).unwrap();
        }
        let (mut x, mut y) = (Vec::new(), Vec::new());
        a.finish_index().write_to(&mut x).unwrap();
        b.finish_index().write_to(&mut y).unwrap();
        assert!(x == y);
    }

    #[test]
    fn merge_equals_rebuild() {
        let s = schema(2, PositionGaps::Preserve, true, Some(1));
        let d = docs(3_000, 9);
        let parts: Vec<Segment> = d.chunks(1_000).map(|c| build(&s, c)).collect();
        // leave out every seventh row of each part
        let gone = |id: u64| id % 7 == 0;
        let views: Vec<Part> = parts.iter().map(|p| Part::new(p.clone(), Some(p.exclude(None, |id| gone(id)).unwrap()))).collect();
        let segs: Vec<crate::SegView> = views.iter().map(|p| (p.segment.index(), &p.exclusion.as_ref().unwrap().bits[..])).collect();
        let merged = crate::merge(&segs).unwrap();
        let live: Vec<Doc> = d.iter().filter(|r| !gone(r.0)).cloned().collect();
        assert_eq!(rows_of(&merged), want_rows(&s, &live));
        assert_eq!(merged.fields[0].stats.n, build(&s, &live).index().fields[0].stats.n);
    }

    #[test]
    fn refusals() {
        let mut b = builder(schema(2, PositionGaps::Collapse, false, None));
        let e = b.add_row(1, &[None, None, Some(TextValue::One("x"))], &[]).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(b.rows(), 0);
        b.add_row(2, &[Some(TextValue::One("a"))], &[]).unwrap(); // a missing trailing field is NULL
        let idx = b.finish_index();
        assert!(idx.fields[1].is_null(0) && !idx.fields[0].is_null(0));
    }

    #[test]
    fn order_field_kept() {
        let s = schema(2, PositionGaps::Collapse, false, None);
        let first = build(&s, &docs(500, 1));
        assert_eq!(first.info().order_field, Some(1));
        // now titles are the longer field, but the index orders by field 1
        let flipped: Vec<Doc> = docs(500, 2).into_iter().map(|(id, t, b)| (id, b, t)).collect();
        let mut s1 = s.clone();
        s1.order_field = Some(1);
        let later = build(&s1, &flipped);
        assert_eq!(later.info().order_field, Some(1));
        let idx = later.index();
        let lens: Vec<u32> = (0..idx.rows()).map(|r| idx.fields[1].dl(r)).collect();
        assert!(lens.windows(2).all(|w| w[0] <= w[1]), "rows follow field 1's lengths");
    }

    #[test]
    fn equal_positions() {
        // one token callback can't emit increment 0 yet (piece 6's analyzers do), so the builder's
        // position input is driven directly: the same term four times at position 0, and a term in
        // three rows with repeated positions
        let mut b = builder(schema(1, PositionGaps::Collapse, true, None));
        b.add_placed(1, 0, &[("x", 0), ("x", 0), ("x", 0), ("x", 0), ("y", 1)]).unwrap();
        for id in 2..5 {
            b.add_placed(id, 0, &[("z", 0), ("z", 0), ("z", 3), ("z", 3), ("w", 7)]).unwrap();
        }
        let idx = b.finish_index();
        let got = rows_of(&idx);
        assert_eq!(got[0].2[0], [("x".into(), 0), ("x".into(), 0), ("x".into(), 0), ("x".into(), 0), ("y".into(), 1)]);
        for r in &got[1..] {
            assert_eq!(r.2[0], [("w".into(), 7), ("z".into(), 0), ("z".into(), 0), ("z".into(), 3), ("z".into(), 3)]);
        }
        let mut bytes = Vec::new();
        idx.write_to(&mut bytes).unwrap();
        let again = Index::from_bytes(Arc::new(Words8(bytes.chunks(8).map(|c| u64::from_le_bytes(c.try_into().unwrap())).collect()))).unwrap();
        assert_eq!(rows_of(&again), got);
        assert_eq!(rows_of(&crate::merge(&[(&idx, &[]), (&again, &[])]).unwrap()).len(), 8);
    }

    #[test]
    fn gaps_and_extents() {
        let stop: Analyzer = "standard stop=english".parse().unwrap();
        for gaps in [PositionGaps::Collapse, PositionGaps::Preserve] {
            let mut f = FieldSpec::new(stop.clone());
            (f.gaps, f.positions) = (gaps, true);
            let s = Schema::new(SchemaId::default(), vec![f], vec![]);
            let mut b = builder(s.clone());
            b.add_row(1, &[Some(TextValue::One("the cat of the hat"))], &[]).unwrap();
            b.add_row(2, &[Some(TextValue::Many(&["a b", "c"]))], &[]).unwrap();
            // a term in many rows whose extents are far past their lengths
            let long = format!("{} cat {} hat", "the of ".repeat(300), "and ".repeat(200));
            for id in 3..80 {
                b.add_row(id, &[Some(TextValue::Many(&[&long, "cat", &long]))], &[]).unwrap();
            }
            let seg = b.finish().unwrap();
            let idx = seg.index();
            let want = |id: u64, v: TextValue| {
                let mut toks = Vec::new();
                crate::analyzer::try_field_tokens(&stop, gaps, v, |w, p| toks.push((w.to_string(), p))).unwrap();
                toks.sort();
                (id, toks)
            };
            let got: Vec<(u64, Vec<(String, u32)>)> = rows_of(idx).into_iter().map(|r| (r.0, r.2[0].clone())).collect();
            assert_eq!(got[0], want(1, TextValue::One("the cat of the hat")));
            assert_eq!(got[1], want(2, TextValue::Many(&["a b", "c"])));
            assert_eq!(got[5], want(6, TextValue::Many(&[&long, "cat", &long])));
            let merged = crate::merge(&[(idx, &[]), (idx, &[])]).unwrap();
            assert_eq!(rows_of(&merged).iter().filter(|r| r.0 == 6).count(), 2);
            assert!(rows_of(&merged).iter().filter(|r| r.0 == 6).all(|r| r.2[0] == want(6, TextValue::Many(&[&long, "cat", &long])).1));
            // phrases through a search
            let search = |q: &str| crate::Search::new(vec![Part::new(seg.clone(), None)], crate::Query::parse(&stop, q).unwrap()).unwrap().count(&mut crate::AllVisible).unwrap();
            let collapse = gaps == PositionGaps::Collapse;
            assert_eq!(search("\"cat hat\"") > 0, collapse, "{gaps:?}");
            assert_eq!(search("\"b c\"") > 0, collapse, "{gaps:?}");
        }
    }
}
