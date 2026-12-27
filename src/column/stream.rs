//! A column of the merge that ends a build (`build_merge`): `merge_column`'s sections, with what
//! that keeps per row, per element and per keyword in spools.
//!
//! A column that may be encoded is read twice, as `encode` reads it: once for its blocks'
//! statistics, once for its bytes. A keyword column's dictionary is merged before, from the runs'
//! dictionaries, each read front to back; a run that kept its keywords plain gets one made first.
//! From then on a keyword is its code, and is looked up only where its bytes are written.

use std::cell::RefCell;
use std::io::{self, Write};

use super::*;
use crate::seg::stream::{shared, Env, Output, Piece, RowOrder, Section};
use crate::scratch::{sorted, Block, Kept, Regions, Spool, Stop, PIECE};
use crate::walk::{Key, Walk};
use crate::{interrupted, Plain};

/// A block's statistics, as `super::Stat`.
#[derive(Clone, Copy, Default)]
#[repr(C)]
struct Stat {
    min: u64,
    max: u64,
    gcd: u64,
    first: u64,
    nulls: u64,
    len: u32,
    nn: u32,
}

// SAFETY: integers with no padding between them or after them.
unsafe impl Plain for Stat {}

/// A sequence being planned: `SeqPlan`.
struct Planning<'s> {
    blocks: Spool<'s, Stat>,
    cur: Stat,
    n: u64,
}

/// A sequence planned: what its header and its blocks' take.
struct Planned {
    blocks: Kept<Stat>,
    n: u64,
    gcd: u64,
    size: usize,
}

fn width(s: &Stat, g: u64) -> u32 {
    if s.nn == 0 { 0 } else { 64 - ((s.max - s.min) / g).leading_zeros() }
}

fn block_bytes(s: &Stat, g: u64) -> usize {
    16 + 8 * (s.nulls != 0) as usize + (s.nn as usize * width(s, g) as usize).div_ceil(64) * 8
}

impl<'s> Planning<'s> {
    fn new(env: &Env<'s>) -> io::Result<Planning<'s>> {
        Ok(Planning { blocks: env.spool()?, cur: Stat::default(), n: 0 })
    }

    #[inline]
    fn push(&mut self, c: Option<u64>) -> io::Result<()> {
        let s = &mut self.cur;
        match c {
            None => s.nulls |= 1 << s.len,
            Some(c) => {
                if s.nn == 0 {
                    (s.min, s.max, s.first) = (c, c, c);
                } else {
                    (s.min, s.max) = (s.min.min(c), s.max.max(c));
                    if s.gcd != 1 {
                        s.gcd = gcd(s.gcd, c.abs_diff(s.first));
                    }
                }
                s.nn += 1;
            }
        }
        s.len += 1;
        self.n += 1;
        if s.len == 64 {
            self.blocks.push(std::mem::take(&mut self.cur))?;
        }
        Ok(())
    }

    fn finish(mut self, stop: &Stop) -> io::Result<Planned> {
        if self.cur.len > 0 {
            self.blocks.push(self.cur)?;
        }
        let blocks = self.blocks.finish()?.checked(stop)?;
        let gcd = blocks.iter().fold(0, |g, s| if g == 1 { 1 } else { gcd(g, s.gcd) }).max(1);
        let size = 16 + 8 * (blocks.len() + 1) + blocks.iter().map(|s| block_bytes(s, gcd)).sum::<usize>();
        Ok(Planned { blocks, n: self.n, gcd, size })
    }
}

/// Writes a planned sequence: `SeqWriter`.
struct Writing<'p> {
    plan: &'p Planned,
    k: usize,
    codes: [u64; 64], // of the block's entries that aren't NULL
    len: u32,
    nn: usize,
}

impl<'p> Writing<'p> {
    fn new(plan: &'p Planned, w: &mut impl Write) -> io::Result<Writing<'p>> {
        w.write_all(&plan.n.to_le_bytes())?;
        w.write_all(&plan.gcd.to_le_bytes())?;
        let mut off = 0u64;
        w.write_all(&off.to_le_bytes())?;
        for s in plan.blocks.iter() {
            off += block_bytes(s, plan.gcd) as u64;
            w.write_all(&off.to_le_bytes())?;
        }
        Ok(Writing { plan, k: 0, codes: [0; 64], len: 0, nn: 0 })
    }

    #[inline]
    fn push(&mut self, c: Option<u64>, w: &mut impl Write) -> io::Result<()> {
        if let Some(c) = c {
            self.codes[self.nn] = c;
            self.nn += 1;
        }
        self.len += 1;
        match self.plan.blocks.get(self.k) {
            Some(s) if self.len < s.len => Ok(()),
            Some(s) => self.block(s, w),
            None => Err(invalid("a sequence got more entries than it was planned with")),
        }
    }

    fn block(&mut self, s: &Stat, w: &mut impl Write) -> io::Result<()> {
        let (g, width) = (self.plan.gcd, width(s, self.plan.gcd));
        let mut words = [0u64; 3 + 64];
        words[0] = width as u64 | ((s.nulls != 0) as u64) << 8;
        words[1] = s.min;
        let mut at = 2;
        if s.nulls != 0 {
            words[2] = s.nulls;
            at = 3;
        }
        if width > 0 {
            let mut used = 0;
            for c in &self.codes[..self.nn] {
                let x = if g == 1 { c - s.min } else { (c - s.min) / g };
                words[at] |= x << used;
                used += width;
                if used >= 64 {
                    used -= 64;
                    at += 1;
                    if used > 0 {
                        words[at] = x >> (width - used);
                    }
                }
            }
            at += (used > 0) as usize;
        }
        (self.k, self.len, self.nn) = (self.k + 1, 0, 0);
        w.write_all(crate::as_bytes(&words[..at]))
    }
}

/// Reads a packed sequence's entries, a block at a time.
struct Codes {
    block: usize, // the one read, or none
    present: u64,
    codes: [u64; 64],
}

impl Codes {
    fn new() -> Codes {
        Codes { block: usize::MAX, present: 0, codes: [0; 64] }
    }

    /// Entry `i`: its code, None if it is NULL.
    #[inline]
    fn get(&mut self, seq: &Seq, b: &[u8], i: usize) -> Option<u64> {
        if i / 64 != self.block {
            self.block = i / 64;
            self.present = seq.block(b, i / 64).map_or(0, |blk| blk.codes(&mut self.codes));
        }
        (self.present >> (i % 64) & 1 == 1).then(|| self.codes[i % 64])
    }
}

/// A run's column, read in the order of its rows.
struct Reader<'a> {
    col: &'a ColumnData,
    elems: Codes,
    starts: Codes,
}

/// One row of a run's column.
enum Row<'a> {
    Null,
    /// The bytes of its value, in `Value`'s encoding: an array's elements are after five of them.
    Plain(&'a [u8]),
    /// Its elements, or for a column of scalars itself, in the packed sequence.
    Coded(std::ops::Range<usize>),
}

fn corrupt() -> io::Error {
    invalid("a merge input's column is corrupt")
}

impl<'a> Reader<'a> {
    #[inline]
    fn row(&mut self, r: usize) -> io::Result<Row<'a>> {
        let col = self.col;
        let Some(c) = &col.code else {
            let b = col.offs.get(r..r + 2).and_then(|o| col.vals.get(o[0] as usize..o[1] as usize)).ok_or_else(corrupt)?;
            return match b.first() {
                Some(0) => Ok(Row::Null),
                Some(_) => Ok(Row::Plain(b)),
                None => Err(corrupt()),
            };
        };
        let Some(starts) = &c.starts else { return Ok(Row::Coded(r..r + 1)) };
        if word(&col.raw_offs, c.row_nulls + r / 64 * 8).ok_or_else(corrupt)? >> (r % 64) & 1 == 1 {
            return Ok(Row::Null);
        }
        let from = self.starts.get(starts, &col.raw_offs, r).ok_or_else(corrupt)? as usize;
        let to = self.starts.get(starts, &col.raw_offs, r + 1).ok_or_else(corrupt)? as usize;
        if from > to || to > c.elems.n {
            return Err(corrupt());
        }
        Ok(Row::Coded(from..to))
    }

    /// Element `i` of its packed sequence.
    #[inline]
    fn code(&mut self, i: usize) -> Option<u64> {
        self.col.code.as_ref().and_then(|c| self.elems.get(&c.elems, &self.col.vals, i))
    }

    fn dict(&self) -> Option<Dict> {
        self.col.code.as_ref().and_then(|c| c.dict)
    }
}

/// An array's elements from the bytes of its value, one at a time.
fn elements(b: &[u8]) -> io::Result<(usize, &[u8])> {
    match (b.first(), half(b, 1)) {
        (Some(13), Some(n)) => Ok((n, &b[5..])),
        _ => Err(corrupt()),
    }
}

/// The four sections of a column as they are written: the first straight into the file.
struct Sections<'x, 'o, 's> {
    offs: Section<'x, 'o>,
    vals: Spool<'s, u8>,
    sum_offs: Spool<'s, u64>,
    sums: Spool<'s, u8>,
}

impl<'x, 'o, 's> Sections<'x, 'o, 's> {
    fn new(env: &Env<'s>, out: &'x mut Output<'o>) -> io::Result<Sections<'x, 'o, 's>> {
        Ok(Sections { offs: Section(out), vals: env.spool()?, sum_offs: env.spool()?, sums: env.spool()? })
    }

    /// A block's summary is about to be written.
    fn summary(&mut self) -> io::Result<()> {
        self.sum_offs.push(self.sums.len())
    }

    fn close(mut self, env: &Env, c: usize) -> io::Result<()> {
        self.summary()?;
        let out = self.offs.0;
        out.close_column(0, c)?;
        out.copy_file(self.vals.finish()?, &env.stop)?;
        out.close_column(1, c)?;
        out.copy_file(self.sum_offs.finish()?, &env.stop)?;
        out.close_column(2, c)?;
        out.copy_file(self.sums.finish()?, &env.stop)?;
        out.close_column(3, c)
    }
}

/// Column `spec` of the output, `c` of its columns, from the runs' (None: a run without it, whose
/// rows are NULL there), into its four sections, whose tags it returns.
pub(crate) fn merge(env: &Env, spec: &ColumnSpec, inputs: &[Option<&ColumnData>], rows: &RowOrder, out: &mut Output, c: usize) -> io::Result<[u16; 4]> {
    let mut readers = env.heap.block(inputs.len())?;
    for col in inputs {
        readers.push(col.map(|col| Reader { col, elems: Codes::new(), starts: Codes::new() }));
    }
    let mut out = Sections::new(env, out)?;
    let tags = match spec.kind {
        ColumnKind::Keyword => keywords(env, spec, &mut readers, rows, &mut out)?,
        _ => values(env, spec, &mut readers, rows, &mut out)?,
    };
    out.close(env, c)?;
    Ok(tags)
}

/// Column `spec`, `c` of the output's columns, of values in memory, with their dictionary if they are
/// keywords: `encode`'s sections.
pub(crate) fn put(env: &Env, spec: &ColumnSpec, values: &dyn Source, dict: Option<&DictPlan>, out: &mut Output, c: usize) -> io::Result<[u16; 4]> {
    let Sections { mut offs, mut vals, mut sum_offs, mut sums } = Sections::new(env, out)?;
    let stop = &mut |n: usize| env.stop.tick(n).is_err();
    let mut direct = false;
    // (`encode` closes the summaries' offsets itself)
    let tags = if !spec.multi && may_take(spec).is_some() {
        let front = RefCell::new(Front { out: &mut *offs.0, vals: &mut vals, c, offs: false, direct: false });
        let tags = encode_with(spec, values, dict, Pick::Smallest, [&mut Offsets(&front), &mut Values(&front), &mut Words(&mut sum_offs), &mut sums], None, stop)?;
        direct = front.into_inner().direct;
        tags
    } else {
        encode_with(spec, values, dict, Pick::Smallest, [&mut offs, &mut vals, &mut Words(&mut sum_offs), &mut sums], None, stop)?
    };
    let out = offs.0;
    if !direct {
        out.close_column(0, c)?;
        out.copy_file(vals.finish()?, &env.stop)?;
    }
    out.close_column(1, c)?;
    out.copy_file(sum_offs.finish()?, &env.stop)?;
    out.close_column(2, c)?;
    out.copy_file(sums.finish()?, &env.stop)?;
    out.close_column(3, c)?;
    Ok(tags)
}

/// The first two sections of a column of one value a row that may be encoded. If it is, its offsets'
/// section is empty, and its values go to the output as they come; else they wait for the offsets.
struct Front<'f, 'o, 's> {
    out: &'f mut Output<'o>,
    vals: &'f mut Spool<'s, u8>,
    c: usize,
    /// Whether an offset has come, which is before any value if one does.
    offs: bool,
    direct: bool,
}

struct Offsets<'r, 'f, 'o, 's>(&'r RefCell<Front<'f, 'o, 's>>);
struct Values<'r, 'f, 'o, 's>(&'r RefCell<Front<'f, 'o, 's>>);

impl Write for Offsets<'_, '_, '_, '_> {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        let f = &mut *self.0.borrow_mut();
        f.offs = true;
        f.out.put(b)?;
        Ok(b.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Write for Values<'_, '_, '_, '_> {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        let f = &mut *self.0.borrow_mut();
        if !f.offs && !f.direct {
            f.out.close_column(0, f.c)?;
            f.direct = true;
        }
        match f.direct {
            true => f.out.put(b)?,
            false => f.vals.extend(b)?,
        }
        Ok(b.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A spool of words as `encode` writes them, one a call.
struct Words<'p, 's>(&'p mut Spool<'s, u64>);

impl Write for Words<'_, '_> {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        self.0.push(u64::from_le_bytes(b.try_into().map_err(io::Error::other)?))?;
        Ok(8)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The tag a column's elements take if that makes it smaller (`encode_with`'s choice).
fn may_take(spec: &ColumnSpec) -> Option<u16> {
    coded_tag(&spec.kind).filter(|&t| !forced_plain() && (spec.multi || t != PACKED))
}

/// A column of anything but keywords.
fn values(env: &Env, spec: &ColumnSpec, readers: &mut [Option<Reader>], rows: &RowOrder, out: &mut Sections) -> io::Result<[u16; 4]> {
    let kind = &spec.kind;
    // the elements' statistics, if codes for them take fewer bytes than their values
    let plan = match may_take(spec) {
        None => None,
        Some(tag) => {
            let (mut elems, mut starts) = (Planning::new(env)?, Planning::new(env)?);
            let (mut plain, mut codable) = (8 * (rows.total + 1), true);
            rows.pieces(env, |p| {
                for i in 0..p.n {
                    let row = match &mut readers[p.run] {
                        None => Row::Null,
                        Some(r) => r.row(p.row(i))?,
                    };
                    if spec.multi {
                        starts.push(Some(elems.n))?;
                    }
                    let mut one = |v: Value| {
                        plain += v.encoded_len();
                        let c = code_of(&v);
                        codable &= c.is_some() || v == Value::Null;
                        elems.push(c)
                    };
                    match row {
                        Row::Null if spec.multi => plain += 1,
                        Row::Null => one(Value::Null)?,
                        Row::Plain(mut b) => {
                            let n = if spec.multi {
                                let (n, els) = elements(b)?;
                                b = els;
                                n
                            } else {
                                1
                            };
                            for _ in 0..n {
                                one(Value::decode_ref(&mut b)?)?;
                            }
                            plain += 5 * spec.multi as usize;
                        }
                        Row::Coded(range) => {
                            let r = readers[p.run].as_mut().expect("its row was read");
                            for i in range {
                                one(r.code(i).map_or(Value::Null, |c| value_of(kind, c)))?;
                            }
                            plain += 5 * spec.multi as usize;
                        }
                    }
                }
                Ok(())
            })?;
            if spec.multi {
                starts.push(Some(elems.n))?;
            }
            let (elems, starts) = (elems.finish(&env.stop)?, starts.finish(&env.stop)?);
            let coded = elems.size + if spec.multi { starts.size + rows.total.div_ceil(64) * 8 } else { 0 };
            (codable && coded < plain).then_some((tag, elems, starts))
        }
    };
    let mut writing = match &plan {
        None => None,
        Some((_, elems, starts)) => Some((Writing::new(elems, &mut out.vals)?, if spec.multi { Some(Writing::new(starts, &mut out.offs)?) } else { None })),
    };
    let mut nulls = Nulls::new(env)?;
    let mut total = 0u64;
    let mut sum = Summ::new(matches!(kind, ColumnKind::Range(_)));
    rows.pieces(env, |p| {
        for i in 0..p.n {
            let row = match &mut readers[p.run] {
                None => Row::Null,
                Some(r) => r.row(p.row(i))?,
            };
            match &mut writing {
                None => out.offs.0.put(&out.vals.len().to_le_bytes())?,
                Some((_, Some(starts))) => starts.push(Some(total), &mut out.offs)?,
                Some(_) => {}
            }
            let mut elems = writing.as_mut().map(|w| &mut w.0);
            match row {
                Row::Null => {
                    sum.nulls += 1;
                    match &mut elems {
                        None => out.vals.push(0)?,
                        Some(_) if spec.multi => nulls.set(p.new + i)?,
                        Some(elems) => elems.push(None, &mut out.vals)?,
                    }
                }
                Row::Plain(b) => {
                    if elems.is_none() {
                        out.vals.extend(b)?; // as its own encoding is
                    }
                    let (n, mut b) = if spec.multi { elements(b)? } else { (1, b) };
                    if n == 0 {
                        sum.flags |= HAS_EMPTY;
                    }
                    for _ in 0..n {
                        let v = Value::decode_ref(&mut b)?;
                        if let Some(elems) = &mut elems {
                            elems.push(code_of(&v), &mut out.vals)?;
                        }
                        match v {
                            Value::Null => sum.flags |= HAS_NULL_ELEMENT,
                            v => sum.one(v),
                        }
                    }
                    total += n as u64;
                }
                Row::Coded(range) => {
                    let (r, n) = (readers[p.run].as_mut().expect("its row was read"), range.len());
                    if elems.is_none() && spec.multi {
                        out.vals.push(13)?;
                        out.vals.extend(&(n as u32).to_le_bytes())?;
                    }
                    if n == 0 {
                        sum.flags |= HAS_EMPTY;
                    }
                    for i in range {
                        let c = r.code(i);
                        let v = c.map_or(Value::Null, |c| value_of(kind, c).shorten());
                        match &mut elems {
                            Some(elems) => elems.push(c, &mut out.vals)?,
                            None => drop(v.write_to(&mut out.vals)?),
                        }
                        match v {
                            Value::Null if spec.multi => sum.flags |= HAS_NULL_ELEMENT,
                            Value::Null => sum.nulls += 1,
                            v => sum.one(v),
                        }
                    }
                    total += n as u64;
                }
            }
            if (p.new + i) % 64 == 63 || p.new + i + 1 == rows.total {
                out.summary()?;
                put_summary(&mut sum, &mut out.sums)?;
            }
        }
        Ok(())
    })?;
    finish(env, spec, writing.map(|w| w.1), plan.as_ref().map(|p| p.0), total, nulls, rows.total, out)
}

/// `Summ::write`, the bytes of a numeric too long for 16 passed straight through.
fn put_summary(sum: &mut Summ, w: &mut Spool<u8>) -> io::Result<()> {
    w.extend(&[std::mem::take(&mut sum.nulls), std::mem::take(&mut sum.flags)])?;
    for v in [sum.min.take(), sum.max.take()] {
        match v {
            None => w.push(0)?,
            Some(Value::WideNumeric(b)) => {
                w.push(14)?;
                w.extend(&(b.len() as u32).to_le_bytes())?;
                w.extend(&b)?;
            }
            Some(v) => drop(v.write_to(w)?),
        }
    }
    Ok(())
}

/// The rows that are NULL in an encoded array column: a bit for each row.
struct Nulls<'s> {
    words: Spool<'s, u64>,
    cur: u64,
}

impl<'s> Nulls<'s> {
    fn new(env: &Env<'s>) -> io::Result<Nulls<'s>> {
        Ok(Nulls { words: env.spool()?, cur: 0 })
    }

    /// Row `r` is NULL; the rows ascend.
    fn set(&mut self, r: usize) -> io::Result<()> {
        self.reach(r / 64)?;
        self.cur |= 1 << (r % 64);
        Ok(())
    }

    fn reach(&mut self, words: usize) -> io::Result<()> {
        while self.words.len() < words as u64 {
            self.words.push(std::mem::take(&mut self.cur))?;
        }
        Ok(())
    }
}

/// What the first section ends with, after the last row; and the sections' tags.
#[allow(clippy::too_many_arguments)]
fn finish(env: &Env, spec: &ColumnSpec, starts: Option<Option<Writing>>, tag: Option<u16>, total: u64, mut nulls: Nulls, rows: usize, out: &mut Sections) -> io::Result<[u16; 4]> {
    match starts {
        None => out.offs.0.put(&out.vals.len().to_le_bytes())?,
        Some(None) => {}
        Some(Some(mut starts)) => {
            starts.push(Some(total), &mut out.offs)?;
            nulls.reach(rows.div_ceil(64))?;
            out.offs.0.copy_file(nulls.words.finish()?, &env.stop)?;
        }
    }
    Ok([if spec.multi && tag.is_some() { PACKED } else { PLAIN }, tag.unwrap_or(PLAIN), PLAIN, PLAIN])
}

// ---- Keywords.

/// A keyword of a run that keeps them plain: where it is in the run's values, and which of the
/// run's keywords it is, counted in the order its rows come in the output.
#[derive(Clone, Copy)]
#[repr(C)]
struct Ref {
    start: u64, // its first eight bytes, which order it before the rest is looked at
    off: u64,
    nth: u64,
    len: u32,
    zero: u32,
}

/// One of a run's distinct keywords: where it is in the run's values.
#[derive(Clone, Copy)]
#[repr(C)]
struct Entry {
    off: u64,
    len: u32,
    zero: u32,
}

/// What a run's code is in the output: the code, and its keyword's length.
#[derive(Clone, Copy, Default)]
#[repr(C)]
struct Global {
    code: u32,
    len: u32,
}

// SAFETY: integers with no padding between them or after them.
unsafe impl Plain for Ref {}
unsafe impl Plain for Entry {}
unsafe impl Plain for Global {}

/// A run's keywords as codes.
enum Local {
    /// The run lacks the column.
    Absent,
    /// The run has a dictionary, and its values are codes.
    Dict(Dict),
    /// A dictionary made here, and each keyword's code in it, in the order `Ref::nth` counts them.
    Made { entries: Kept<Entry>, codes: Kept<u32> },
}

fn bytes_at(vals: &[u8], off: u64, len: u32) -> &[u8] {
    vals.get(off as usize..off as usize + len as usize).unwrap_or(&[])
}

/// Calls `f` with where each element of a plain keyword value is, None for a NULL one.
#[inline]
fn plain_elements(b: &[u8], multi: bool, mut f: impl FnMut(Option<(usize, usize)>) -> io::Result<()>) -> io::Result<usize> {
    let (n, mut at) = if multi { (elements(b)?.0, 5) } else { (1, 0) };
    for _ in 0..n {
        match b.get(at) {
            Some(0) => {
                f(None)?;
                at += 1;
            }
            Some(11) => {
                let len = half(b, at + 1).filter(|&len| at + 5 + len <= b.len()).ok_or_else(corrupt)?;
                f(Some((at + 5, len)))?;
                at += 5 + len;
            }
            _ => return Err(corrupt()),
        }
    }
    Ok(n)
}

/// The code of a run's `nth` keyword.
#[derive(Clone, Copy)]
#[repr(C)]
struct Nth {
    nth: u64,
    code: u32,
    zero: u32,
}

// SAFETY: integers with no padding between them or after them.
unsafe impl Plain for Nth {}

/// The dictionary of a run that keeps its keywords plain. What stays in memory of it comes out of
/// `arrays`, and its sorts take up to `share` bytes.
fn make_dictionary(env: &Env, col: &ColumnData, order: Option<&[u32]>, arrays: &mut usize, share: usize) -> io::Result<Local> {
    let row = |i: usize| order.map_or(i, |s| s[i] as usize);
    let each = |f: &mut dyn FnMut(usize, usize) -> io::Result<()>| -> io::Result<()> {
        let mut reader = Reader { col, elems: Codes::new(), starts: Codes::new() };
        for i in 0..col.rows {
            if i % PIECE == 0 {
                env.stop.tick(PIECE.min(col.rows - i))?;
            }
            if let Row::Plain(b) = reader.row(row(i))? {
                let base = b.as_ptr() as usize - col.vals.as_ptr() as usize;
                plain_elements(b, col.spec.multi, |e| e.map_or(Ok(()), |(at, len)| f(base + at, len)))?;
            }
        }
        Ok(())
    };
    let mut n = 0;
    each(&mut |_, _| {
        n += 1;
        Ok(())
    })?;
    let bytes = |r: &Ref| bytes_at(&col.vals, r.off, r.len);
    let fill = |push: &mut dyn FnMut(Ref) -> io::Result<()>| {
        let mut nth = 0;
        each(&mut |off, len| {
            let mut start = [0; 8];
            let k = len.min(8);
            start[..k].copy_from_slice(&col.vals[off..off + k]);
            push(Ref { start: u64::from_be_bytes(start), off: off as u64, nth, len: len as u32, zero: 0 })?;
            nth += 1;
            Ok(())
        })
    };
    let by = |a: &Ref, b: &Ref| a.start.cmp(&b.start).then_with(|| bytes(a).cmp(bytes(b)));
    let mut entries: Spool<Entry> = env.spool()?;
    let mut last: Option<Ref> = None;
    // each keyword's code, as they come in their order
    let mut code = |r: Ref, to: &mut dyn FnMut(u64, u32) -> io::Result<()>| {
        if last.is_none_or(|l| l.start != r.start || bytes(&l) != bytes(&r)) {
            entries.push(Entry { off: r.off, len: r.len, zero: 0 })?;
        }
        last = Some(r);
        to(r.nth, u32::try_from(entries.len() - 1).map_err(|_| too_many())?)
    };
    let codes: Kept<u32> = if n * std::mem::size_of::<u32>() <= *arrays / 2 {
        *arrays -= n * std::mem::size_of::<u32>();
        let mut codes = env.heap.filled(n, 0u32)?;
        sorted(&env.heap, env.scratch, &env.stop, n, share, by, fill, |r| {
            code(r, &mut |nth, c| {
                codes[nth as usize] = c;
                Ok(())
            })
        })?;
        codes.into()
    } else {
        let mut codes = env.spool()?;
        let coded = |push: &mut dyn FnMut(Nth) -> io::Result<()>| {
            sorted(&env.heap, env.scratch, &env.stop, n, share / 2, by, fill, |r| code(r, &mut |nth, code| push(Nth { nth, code, zero: 0 })))
        };
        sorted(&env.heap, env.scratch, &env.stop, n, share / 2, |a: &Nth, b| a.nth.cmp(&b.nth), coded, |x| codes.push(x.code))?;
        let codes = codes.finish_within(*arrays / 8)?.checked(&env.stop)?;
        *arrays -= codes.heap_bytes().min(*arrays);
        codes
    };
    let entries = entries.finish_within(*arrays / 8)?.checked(&env.stop)?;
    *arrays -= entries.heap_bytes().min(*arrays);
    Ok(Local::Made { entries, codes })
}

fn too_many() -> io::Error {
    crate::refuse("builder-limit", "a segment's keyword column holds at most 2^32 - 1 distinct keywords")
}

/// The keyword a dictionary's reader is at.
#[derive(Clone, Copy)]
enum At {
    /// In the run's values, as it stands there.
    Whole(usize, usize),
    /// Put together from the one before and its own end.
    Built,
    /// Past the last.
    End,
}

/// Reads a run's distinct keywords, ascending.
struct Cursor<'a> {
    vals: &'a [u8],
    local: &'a Local,
    n: usize,
    next: usize,
    pos: usize, // where the next one's bytes start in a run's dictionary
    at: At,
    built: Block<u8>,
}

impl<'a> Cursor<'a> {
    fn new(env: &Env, col: Option<&'a ColumnData>, local: &'a Local) -> io::Result<Cursor<'a>> {
        let (n, longest) = match local {
            Local::Absent => (0, 0),
            Local::Dict(d) => (d.n, col.map_or(0, rebuilt_entry_bound)),
            Local::Made { entries, .. } => (entries.len(), 0),
        };
        let mut c = Cursor { vals: col.map_or(&[], |c| &c.vals), local, n, next: 0, pos: 0, at: At::End, built: env.heap.block(longest)? };
        c.step()?;
        Ok(c)
    }

    fn key(&self) -> Option<&[u8]> {
        match self.at {
            At::Whole(off, len) => Some(&self.vals[off..off + len]),
            At::Built => Some(&self.built),
            At::End => None,
        }
    }

    /// Moves to the next keyword, which must come after this one.
    fn step(&mut self) -> io::Result<()> {
        if self.next == self.n {
            self.at = At::End;
            return Ok(());
        }
        let i = self.next;
        self.next += 1;
        let d = match self.local {
            Local::Absent => return Err(corrupt()),
            Local::Made { entries, .. } => {
                self.at = At::Whole(entries[i].off as usize, entries[i].len as usize);
                return Ok(());
            }
            Local::Dict(d) => d,
        };
        let b = self.vals;
        let whole = |at: usize, len: usize| at.checked_add(len).filter(|&end| end <= d.end).map(|_| At::Whole(at, len)).ok_or_else(corrupt);
        if i.is_multiple_of(16) {
            let at = d.entries + word(b, d.index + i / 2).ok_or_else(corrupt)? as usize;
            let len = half(b, at).ok_or_else(corrupt)?;
            let new = whole(at + 4, len)?;
            if self.key().is_some_and(|last| last >= &b[at + 4..at + 4 + len]) {
                return Err(corrupt());
            }
            self.at = new;
            self.pos = at + 4 + len;
            return Ok(());
        }
        let (at, same, len) = (self.pos + 8, half(b, self.pos).ok_or_else(corrupt)?, half(b, self.pos + 4).ok_or_else(corrupt)?);
        let new = whole(at, len)?;
        let end = &b[at..at + len];
        let last = self.key().ok_or_else(corrupt)?;
        if same > last.len() || last[same..] >= *end {
            return Err(corrupt());
        }
        self.pos = at + len;
        if same == 0 {
            self.at = new;
            return Ok(());
        }
        if same + len > self.built.capacity() {
            return Err(corrupt()); // an entry is no longer than its 16 entries' bytes
        }
        match self.at {
            At::Whole(off, _) => {
                self.built.clear();
                self.built.extend(&b[off..off + same]);
            }
            _ => self.built.truncate(same),
        }
        self.built.extend(end);
        self.at = At::Built;
        Ok(())
    }
}

/// The output's dictionary, and what each run's codes are in it.
struct Merged {
    n: usize,
    index: Kept<u64>,
    body: Kept<u8>,
    global: Kept<Global>,
    /// Where each run's codes start in `global`.
    base: Block<usize>,
    /// The entry looked up last, if it had to be put together.
    built: Block<u8>,
}

impl Merged {
    /// `fits`: what may stay in memory of what each run's codes become.
    fn new(env: &Env, readers: &[Option<Reader>], locals: &[Local], fits: usize) -> io::Result<Merged> {
        let mut cursors = env.heap.block(locals.len())?;
        let mut base = env.heap.block(locals.len())?;
        let mut all = 0;
        for (r, local) in readers.iter().zip(locals) {
            let c = Cursor::new(env, r.as_ref().map(|r| r.col), local)?;
            base.push(all);
            all += c.n;
            cursors.push(c);
        }
        let sizes = (0..locals.len()).map(|k| cursors[k].n);
        let mut global = Regions::new(&env.heap, env.scratch, sizes, all * std::mem::size_of::<Global>() <= fits, env.write())?;
        let (mut index, mut body): (Spool<u64>, Spool<u8>) = (env.spool()?, env.spool()?);
        let _room = env.heap.room(Walk::bytes(locals.len()) as usize);
        let mut walk = Walk::new(locals.len()).map_err(|_| io::Error::new(io::ErrorKind::OutOfMemory, "a merge's keyword walk"))?;
        fn key<'k>(cursors: &'k [Cursor], k: usize) -> Option<Key<'k>> {
            cursors[k].key().map(|b| Key::new(false, b))
        }
        let mut last = env.heap.block::<u8>(0)?;
        let mut big = true; // whether the one before is too long to share a start with
        let mut n = 0usize;
        let tick = |n: usize| env.stop.tick(n).is_err();
        walk.reset(locals.len(), |k| key(&cursors, k), tick).ok_or_else(interrupted)?;
        while let Some(&first) = walk.holders().first() {
            let e = cursors[first as usize].key().expect("a holder has a key");
            let len = u32::try_from(e.len()).map_err(|_| corrupt())?;
            let whole = n.is_multiple_of(16);
            let same = if big || e.len() > BIG_ENTRY || whole { 0 } else { shared(e, &last) };
            if whole {
                index.push(body.len())?;
            } else {
                body.extend(&(same as u32).to_le_bytes())?;
            }
            body.extend(&(len - same as u32).to_le_bytes())?;
            body.extend(&e[same..])?;
            big = e.len() > BIG_ENTRY;
            if !big {
                if e.len() > last.capacity() {
                    last = env.heap.block(e.len().next_power_of_two())?;
                    last.extend(e);
                } else {
                    last.truncate(same);
                    last.extend(&e[same..]);
                }
            }
            for &k in walk.holders() {
                global.extend(k as usize, std::iter::once(Global { code: n as u32, len }))?;
                cursors[k as usize].step()?;
            }
            walk.advance(|k| key(&cursors, k), tick).ok_or_else(interrupted)?;
            n += 1;
            if n > u32::MAX as usize {
                return Err(too_many());
            }
            if n.is_multiple_of(4096) {
                env.stop.call()?;
            }
        }
        Ok(Merged { n, index: index.finish()?.checked(&env.stop)?, body: body.finish()?.checked(&env.stop)?, global: global.finish(&env.stop)?, base, built: last })
    }

    /// Its bytes in a section, after their own length.
    fn len(&self) -> usize {
        dict_len(self.n, self.body.len())
    }

    fn write(&self, env: &Env, w: &mut Spool<u8>) -> io::Result<()> {
        w.extend(&(self.len() as u64).to_le_bytes())?;
        w.extend(&(self.n as u64).to_le_bytes())?;
        w.extend(&(self.body.len() as u64).to_le_bytes())?;
        w.extend(crate::as_bytes(&self.index))?;
        for b in self.body.chunks(1 << 20) {
            env.stop.call()?;
            w.extend(b)?;
        }
        Ok(())
    }

    /// Run `k`'s code `c` in the output.
    #[inline]
    fn global(&self, k: usize, c: u64) -> io::Result<Global> {
        self.global.get(self.base[k] + c as usize).copied().ok_or_else(corrupt)
    }

    /// Writes keyword `c` as a value.
    fn put(&mut self, env: &Env, c: u32, w: &mut Spool<u8>) -> io::Result<()> {
        let e = self.entry(env, c as usize)?;
        w.push(11)?;
        w.extend(&(e.len() as u32).to_le_bytes())?;
        w.extend(e)
    }

    /// The bytes of entry `i`.
    fn entry(&mut self, env: &Env, i: usize) -> io::Result<&[u8]> {
        let b = &self.body;
        let mut at = self.index[i / 16] as usize;
        let len = half(b, at).ok_or_else(corrupt)?;
        // the last entry on the way that shares nothing, then the ends of those after it
        let (mut whole, mut n) = ((at + 4, len), 0);
        at += 4 + len;
        for _ in 0..i % 16 {
            let (same, len) = (half(b, at).ok_or_else(corrupt)?, half(b, at + 4).ok_or_else(corrupt)?);
            if same == 0 {
                (whole, n) = ((at + 8, len), 0);
            } else {
                if self.built.capacity() < same + len {
                    let mut built = env.heap.block((same + len).next_power_of_two())?;
                    built.extend(&self.built[..same.min(self.built.len())]);
                    self.built = built;
                }
                if n == 0 {
                    self.built.clear();
                    self.built.extend(&b[whole.0..whole.0 + same]);
                } else {
                    self.built.truncate(same);
                }
                self.built.extend(&b[at + 8..at + 8 + len]);
                n += 1;
            }
            at += 8 + len;
        }
        Ok(if n == 0 { &b[whole.0..whole.0 + whole.1] } else { &self.built })
    }
}

/// Reads the keywords of the runs' rows as the output's codes.
struct Coder<'x, 'a> {
    readers: &'x mut [Option<Reader<'a>>],
    locals: &'x [Local],
    /// Per run, how many keywords the rows before had, for a dictionary made here.
    used: Block<u64>,
}

impl<'a> Coder<'_, 'a> {
    /// Calls `f` with each element of a row, None for NULL. Returns how many there are, None for a
    /// NULL row, and the bytes of a plain one's value.
    #[inline]
    fn row(&mut self, dict: &Merged, k: usize, r: usize, mut f: impl FnMut(Option<Global>) -> io::Result<()>) -> io::Result<(Option<usize>, Option<&'a [u8]>)> {
        let Some(reader) = &mut self.readers[k] else { return Ok((None, None)) };
        match (reader.row(r)?, &self.locals[k]) {
            (Row::Null, _) => Ok((None, None)),
            (Row::Coded(range), _) => {
                let n = range.len();
                for i in range {
                    match reader.code(i) {
                        Some(c) => f(Some(dict.global(k, c)?))?,
                        None if reader.col.spec.multi => f(None)?,
                        None => return Ok((None, None)),
                    }
                }
                Ok((Some(n), None))
            }
            (Row::Plain(b), Local::Made { codes, .. }) => {
                let used = &mut self.used[k];
                let n = plain_elements(b, reader.col.spec.multi, |e| match e {
                    None => f(None),
                    Some(_) => {
                        let c = *codes.get(*used as usize).ok_or_else(corrupt)?;
                        *used += 1;
                        f(Some(dict.global(k, c as u64)?))
                    }
                })?;
                Ok((Some(n), Some(b)))
            }
            _ => Err(corrupt()),
        }
    }
}

/// A column of keywords.
fn keywords(env: &Env, spec: &ColumnSpec, readers: &mut [Option<Reader>], rows: &RowOrder, out: &mut Sections) -> io::Result<[u16; 4]> {
    let multi = spec.multi;
    let mut locals = env.heap.block(readers.len())?;
    // half of what is left for what each run's keywords leave in memory, a quarter for sorting them
    let (mut arrays, share) = (env.share() / 2, (env.share() / 4).max(4 << 10));
    for (k, r) in readers.iter().enumerate() {
        locals.push(match r {
            None => Local::Absent,
            Some(r) => match r.dict() {
                Some(d) => Local::Dict(d),
                None => make_dictionary(env, r.col, rows.sorted[k].as_deref(), &mut arrays, share)?,
            },
        });
    }
    let mut dict = Merged::new(env, readers, &locals, arrays)?;
    let runs = readers.len();
    let mut coder = Coder { readers, locals: &locals, used: env.heap.filled(runs, 0)? };
    // plain, or as codes: what each takes
    let (mut elems, mut starts) = (Planning::new(env)?, Planning::new(env)?);
    let (mut plain, mut widest) = (8 * (rows.total + 1), 0usize);
    rows.pieces(env, |p: Piece| {
        for i in 0..p.n {
            if multi {
                starts.push(Some(elems.n))?;
            }
            let mut row = 0;
            let (n, _) = coder.row(&dict, p.run, p.row(i), |e| {
                match e {
                    Some(g) => row += g.len as usize,
                    None => plain += 1,
                }
                elems.push(e.map(|g| g.code as u64))?;
                plain += if e.is_some() { 5 } else { 0 };
                Ok(())
            })?;
            plain += row;
            match n {
                None => {
                    plain += 1;
                    if !multi {
                        elems.push(None)?;
                    }
                }
                Some(_) if multi => {
                    plain += 5;
                    widest = widest.max(row);
                }
                Some(_) => {}
            }
        }
        Ok(())
    })?;
    if multi {
        starts.push(Some(elems.n))?;
    }
    let (elems, starts) = (elems.finish(&env.stop)?, starts.finish(&env.stop)?);
    let coded = elems.size + 8 + dict.len();
    let all = coded + if multi { starts.size + rows.total.div_ceil(64) * 8 } else { 0 };
    // (a reader decodes no row into more keyword bytes than the values section holds)
    let encode = may_take(spec).is_some() && all < plain && widest <= coded;

    let mut writing = None;
    if encode {
        dict.write(env, &mut out.vals)?;
        writing = Some((Writing::new(&elems, &mut out.vals)?, if multi { Some(Writing::new(&starts, &mut out.offs)?) } else { None }));
    }
    coder.used.fill(0);
    let mut nulls = Nulls::new(env)?;
    let mut total = 0u64;
    // a block's NULL rows, flags, and least and greatest codes, which order as the keywords do
    let (mut none, mut flags, mut least, mut most) = (0u8, 0u8, u32::MAX, None::<u32>);
    rows.pieces(env, |p| {
        for i in 0..p.n {
            match &mut writing {
                None => out.offs.0.put(&out.vals.len().to_le_bytes())?,
                Some((_, Some(starts))) => starts.push(Some(total), &mut out.offs)?,
                Some(_) => {}
            }
            let vals = &mut out.vals;
            let (n, whole) = coder.row(&dict, p.run, p.row(i), |e| {
                match e {
                    Some(g) => {
                        least = least.min(g.code);
                        most = most.max(Some(g.code));
                    }
                    None => flags |= HAS_NULL_ELEMENT,
                }
                if let Some((elems, _)) = &mut writing {
                    elems.push(e.map(|g| g.code as u64), vals)?;
                }
                Ok(())
            })?;
            total += n.unwrap_or(0) as u64;
            none += n.is_none() as u8;
            if n == Some(0) {
                flags |= HAS_EMPTY;
            }
            match (&mut writing, n, whole) {
                (None, _, Some(b)) => vals.extend(b)?,
                (None, None, None) => vals.push(0)?,
                (None, Some(n), None) => {
                    if multi {
                        vals.push(13)?;
                        vals.extend(&(n as u32).to_le_bytes())?;
                    }
                    let r = coder.readers[p.run].as_mut().expect("its row was read");
                    let Row::Coded(range) = r.row(p.row(i))? else { return Err(corrupt()) };
                    for i in range {
                        match r.code(i) {
                            None => vals.push(0)?,
                            Some(c) => {
                                let g = dict.global(p.run, c)?;
                                dict.put(env, g.code, vals)?;
                            }
                        }
                    }
                }
                (Some(_), None, _) if multi => nulls.set(p.new + i)?,
                (Some((elems, _)), None, _) => elems.push(None, vals)?,
                (Some(_), Some(_), _) => {}
            }
            if (p.new + i) % 64 == 63 || p.new + i + 1 == rows.total {
                out.summary()?;
                out.sums.push(none)?;
                out.sums.push(flags)?;
                match most {
                    None => out.sums.extend(&[0, 0])?,
                    Some(most) => {
                        dict.put(env, least, &mut out.sums)?;
                        dict.put(env, most, &mut out.sums)?;
                    }
                }
                (none, flags, least, most) = (0, 0, u32::MAX, None);
            }
        }
        Ok(())
    })?;
    finish(env, spec, writing.map(|w| w.1), encode.then_some(DICT), total, nulls, rows.total, out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scratch::tests::Files;

    /// A sequence is planned and written as `SeqPlan` and `SeqWriter` do it, for codes at the ends of
    /// 32 and of 64 bits, with every width of code, divisors that large, and NULLs.
    #[test]
    fn streamed_sequence_is_seq_plan() {
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x >> 11
        };
        let ends = [0, 1, 2, (1 << 32) - 2, (1 << 32) - 1, 1 << 32, (1 << 32) + 1, (1 << 63) - 1, 1 << 63, (1 << 63) + 1, u64::MAX - 1, u64::MAX];
        for n in [0usize, 1, 2, 63, 64, 65, 128, 1_000] {
            // codes among the ends, or steps of `1 << k` or three times that from one of them
            for k in 0..=64u32 {
                for one_null_in in [u64::MAX, 3, 1] {
                    let codes: Vec<Option<u64>> = (0..n)
                        .map(|_| {
                            let (null, end, step) = (next() % one_null_in == 0 && one_null_in < u64::MAX, ends[next() as usize % ends.len()], next() % 64);
                            let far = 1u64.checked_shl(k).map_or(end, |unit| step.wrapping_mul(unit).wrapping_mul(1 + 2 * (n as u64 % 2)));
                            (!null).then_some(far)
                        })
                        .collect();
                    let mut plan = SeqPlan::default();
                    codes.iter().for_each(|&c| plan.push(c));
                    plan.finish();
                    let mut want = Vec::new();
                    let mut w = SeqWriter::new(&plan, &mut want).unwrap();
                    codes.iter().for_each(|&c| w.push(c, &mut want).unwrap());
                    for memory in [0, usize::MAX] {
                        let files = Files::default();
                        let env = Env::new(memory, &files, &|| false);
                        let mut plan2 = Planning::new(&env).unwrap();
                        codes.iter().for_each(|&c| plan2.push(c).unwrap());
                        let plan2 = plan2.finish(&env.stop).unwrap();
                        assert_eq!((plan2.gcd, plan2.size), (plan.gcd(), plan.size()), "{n} codes, k {k}");
                        let mut got: Spool<u8> = env.spool().unwrap();
                        let mut w = Writing::new(&plan2, &mut got).unwrap();
                        codes.iter().for_each(|&c| w.push(c, &mut got).unwrap());
                        assert!(got.finish().unwrap().checked(&env.stop).unwrap()[..] == want, "{n} codes, k {k}, a NULL in {one_null_in}");
                    }
                }
            }
        }
    }
}
