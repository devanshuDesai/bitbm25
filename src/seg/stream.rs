//! A segment written front to back, for the merge that ends a build (`build_merge`): a term's
//! postings read from the runs in the output's order, and encoded without going back over what was
//! written, so that neither has to fit in memory.
//!
//! The bytes are those of `Merge::as_one_build`. That merge's encoders (`write_term`,
//! `write_positions`, `Meta::write`) have copies here instead of new callers: a second caller changes how
//! the compiler lays out the first one's loops, and once cost that merge 0.76% more instructions.

use std::io::{self, Seek, SeekFrom, Write};
use std::ops::Range;

use super::*;
use crate::scratch::{damaged, vector, Block, Finished, Heap, Kept, Room, Scratch, Spool, Stop, PIECE, REGION};

/// A stretch of the output's rows that one run holds one after another.
#[derive(Clone, Copy, Debug, PartialEq)]
#[repr(C)]
pub(crate) struct Stretch {
    pub(crate) run: u32,
    pub(crate) len: u32,
}

// SAFETY: two u32s, no padding.
unsafe impl crate::Plain for Stretch {}

/// What a merge's parts share: the heap, the files, the host's interrupt check, and the size of
/// each write buffer.
pub(crate) struct Env<'s> {
    pub(crate) heap: Heap,
    pub(crate) scratch: &'s dyn Scratch,
    pub(crate) stop: Stop<'s>,
    write: std::cell::Cell<usize>,
}

/// The write buffers a merge may have open at once, spools that grow counted at half as much again:
/// what it keeps free for them where it sizes anything else.
const BUFFERS: usize = 14;

impl<'s> Env<'s> {
    /// For a merge in `memory` bytes.
    pub(crate) fn new(memory: usize, scratch: &'s dyn Scratch, stop: &'s dyn Fn() -> bool) -> Env<'s> {
        let env = Env { heap: Heap::new(memory), scratch, stop: Stop::new(stop), write: Default::default() };
        env.size_buffers();
        env
    }

    /// Sizes the write buffers made from now on by what is left of the budget.
    pub(crate) fn size_buffers(&self) {
        self.write.set((self.heap.left() / 128).clamp(8 << 10, 1 << 20));
    }

    /// The bytes of a write buffer.
    pub(crate) fn write(&self) -> usize {
        self.write.get()
    }

    /// What is left of the budget for something whose size is a choice.
    pub(crate) fn share(&self) -> usize {
        self.heap.left().saturating_sub(BUFFERS * self.write())
    }

    /// A spool whose share is one write buffer.
    pub(crate) fn spool<T: crate::Plain>(&self) -> io::Result<Spool<'s, T>> {
        Spool::new(&self.heap, self.scratch, self.write())
    }
}

/// The output's rows in their order, as the runs' rows.
pub(crate) struct RowOrder<'a> {
    pub(crate) runs: &'a [Index],
    /// For a run whose rows don't ascend in the output's order: its rows in that order.
    pub(crate) sorted: Block<Option<Kept<u32>>>,
    pub(crate) stretches: Kept<Stretch>,
    pub(crate) total: usize,
}

/// Rows of one run, one after another in the output: `run`'s places `place..place + n`, which are its
/// rows unless they were sorted, become the rows from `new`.
#[derive(Clone, Copy)]
pub(crate) struct Piece<'r> {
    pub(crate) run: usize,
    pub(crate) place: usize,
    pub(crate) n: usize,
    pub(crate) new: usize,
    pub(crate) sorted: Option<&'r [u32]>,
}

impl Piece<'_> {
    /// Its rows in the run, if they are a range.
    #[inline]
    pub(crate) fn range(&self) -> Option<Range<usize>> {
        self.sorted.is_none().then_some(self.place..self.place + self.n)
    }

    /// The row in the run of its `i`-th.
    #[inline]
    pub(crate) fn row(&self, i: usize) -> usize {
        self.sorted.map_or(self.place + i, |s| s[i] as usize)
    }
}

impl RowOrder<'_> {
    /// Calls `f` on every row's piece, in the output's order; at most `PIECE` rows each.
    pub(crate) fn pieces(&self, env: &Env, mut f: impl FnMut(Piece) -> io::Result<()>) -> io::Result<()> {
        let mut at = env.heap.filled(self.runs.len(), 0u32)?;
        let mut new = 0;
        for s in self.stretches.iter() {
            let (run, mut left) = (s.run as usize, s.len as usize);
            while left > 0 {
                let (n, place) = (left.min(PIECE), at[run] as usize);
                env.stop.tick(n)?;
                f(Piece { run, place, n, new, sorted: self.sorted[run].as_ref().map(|s| &s[place..place + n]) })?;
                at[run] += n as u32;
                new += n;
                left -= n;
            }
        }
        Ok(())
    }
}

// ---- Bits.

/// Packs fields one after another into the words of a spool.
struct Pack<'p, 's> {
    out: &'p mut Spool<'s, u64>,
    acc: u64,
    used: u32, // bits of `acc`, under 64
}

impl<'p, 's> Pack<'p, 's> {
    fn new(out: &'p mut Spool<'s, u64>) -> Self {
        Pack { out, acc: 0, used: 0 }
    }

    /// The `w` bits of `v`, which has no others; `w` from 1 to 64.
    #[inline(always)] // as every piece of the encoder's loops: a call for each posting shows
    fn put(&mut self, v: u64, w: u32) -> io::Result<()> {
        self.acc |= v << self.used;
        let used = self.used + w;
        if used >= 64 {
            self.out.push(self.acc)?;
            self.acc = v >> 1 >> (63 - self.used);
            self.used = used - 64;
        } else {
            self.used = used;
        }
        Ok(())
    }

    fn done(self) -> io::Result<()> {
        if self.used > 0 {
            self.out.push(self.acc)?;
        }
        Ok(())
    }
}

/// Writes bits whose places ascend: the words between them are zeros. (It asks for no interrupt but at
/// its end: a call from `or` would have its words in memory, not in registers, for every posting. Where a
/// term's rows are far apart, the zeros between them go out a buffer at a time, and the host sees that.)
struct Sparse<'p, 's> {
    out: &'p mut Spool<'s, u64>,
    acc: u64,
    at: usize, // the word `acc` is
}

impl<'p, 's> Sparse<'p, 's> {
    fn new(out: &'p mut Spool<'s, u64>) -> Self {
        Sparse { out, acc: 0, at: 0 }
    }

    /// `bits`, which stay inside a word, from bit `pos` on.
    #[inline(always)]
    fn or(&mut self, pos: usize, bits: u64) -> io::Result<()> {
        while self.at < pos >> 6 {
            self.out.push(self.acc)?;
            self.acc = 0;
            self.at += 1;
        }
        self.acc |= bits << (pos & 63);
        Ok(())
    }

    /// Zeros up to `words` words in all.
    fn done(mut self, words: usize, stop: &Stop) -> io::Result<()> {
        while self.at < words {
            self.out.push(self.acc)?;
            self.acc = 0;
            self.at += 1;
            if self.at % PIECE == 0 {
                stop.tick(PIECE)?;
            }
        }
        Ok(())
    }
}

// ---- Encoding a term.

/// Bound bytes kept for (length, tf) pairs: most postings' are ones the last few had.
const MEMO: usize = 1 << 10;

/// What a field's terms are encoded against.
pub(crate) struct Against {
    params: Params,
    avgdl: f64,
    dl: Kept<u32>,
    /// The larger of each row's length and extent; None where no extent passes a length.
    wid: Option<Kept<u32>>,
    /// Per pair's slot, the pair and one more (`length << 3 | tf`, tf under 8), `<< 8`, and its byte.
    memo: Block<u64>,
}

impl Against {
    pub(crate) fn new(env: &Env, params: Params, avgdl: f64, dl: Kept<u32>, wid: Option<Kept<u32>>) -> io::Result<Against> {
        Ok(Against { params, avgdl, dl, wid, memo: env.heap.filled(MEMO, 0)? })
    }

    #[inline]
    fn byte(&mut self, tf: u32, row: u32) -> u8 {
        let dl = self.dl[row as usize];
        if tf >= 8 {
            return bound_byte(tf, dl, self.avgdl, self.params);
        }
        let pair = (dl as u64) << 3 | tf as u64;
        let slot = &mut self.memo[pair as usize % MEMO];
        if *slot >> 8 != pair + 1 {
            *slot = (pair + 1) << 8 | bound_byte(tf, dl, self.avgdl, self.params) as u64;
        }
        *slot as u8
    }
}

/// For each of `n` ranges of `1 << shift` rows, calls `f` with its number and how many of `rows` come
/// before it. (A range may be longer than a u32 counts: a rare term's samples are that far apart.)
#[inline(always)]
fn starts(rows: &[u32], shift: u32, n: usize, stop: &Stop, mut f: impl FnMut(usize, usize) -> io::Result<()>) -> io::Result<()> {
    let mut g = 0;
    for (c, rows) in rows.chunks(PIECE).enumerate() {
        stop.tick(rows.len())?;
        for (i, &r) in rows.iter().enumerate() {
            while g <= (r as u64 >> shift) as usize {
                f(g, c * PIECE + i)?;
                g += 1;
                if g % PIECE == 0 {
                    stop.tick(PIECE)?;
                }
            }
        }
    }
    while g < n {
        f(g, rows.len())?;
        g += 1;
        if g % PIECE == 0 {
            stop.tick(PIECE)?;
        }
    }
    Ok(())
}

/// `write_term`, front to back: each part of the encoding is made from the start of `rows` and
/// `tfs` again, so nothing is held but a word. `rows` and `tfs` may be mapped files.
pub(crate) fn write_term(rows: &[u32], tfs: &[u32], f: &mut Against, post: &mut Spool<u64>, stop: &Stop) -> io::Result<Meta> {
    let n_rows = f.dl.len();
    let df = rows.len();
    let mut m = Meta { df: df as u32, ..Default::default() };
    if df <= 2 {
        for i in 0..df {
            m.inline[i] = (rows[i], tfs[i]);
        }
        return Ok(m);
    }
    m.off = post.len();
    let blocks = n_rows.div_ceil(64);
    let eighths = blocks.div_ceil(8);
    // the blocks, and the 8-row groups, that hold a row: counted unless the term is too rare for
    // either to say anything (a mask form is then larger than Elias-Fano even with one group)
    let l = (n_rows / df).max(1).ilog2().max(SHIFT);
    let bytes_words = |groups: usize| eighths + eighths + 1 + groups.div_ceil(8) + 1;
    let bitmap = blocks + eighths.div_ceil(2);
    let rare = 4 * df < blocks && bitmap.min(bytes_words(1)) * 64 * 10 > Ef::bits(df, n_rows, l, ef_samples(false, l)) * 13;
    let (mut entries, mut groups) = (1, 1);
    if !rare {
        (entries, groups) = (0, 0);
        let mut last = !rows[0];
        for rows in rows.chunks(PIECE) {
            stop.tick(rows.len())?;
            for &r in rows {
                entries += (r >> SHIFT != last >> SHIFT) as usize;
                groups += (r >> 3 != last >> 3) as usize;
                last = r;
            }
        }
    }
    let summary = 4 * entries >= blocks;
    if 2 * entries >= blocks {
        m.kind |= DENSE;
    }
    let s = ef_samples(m.kind & DENSE != 0, l);
    let (bitmap, bytes) = (64 * bitmap, 64 * bytes_words(groups));
    if bitmap.min(bytes) * 10 > Ef::bits(df, n_rows, l, s) * 13 {
        m.l = l as u8;
        write_ef(rows, n_rows, l, s, post, stop)?;
    } else if bitmap <= bytes {
        m.kind |= FORM_BITMAP;
        let mut w = Sparse::new(post);
        for rows in rows.chunks(PIECE) {
            stop.tick(rows.len())?;
            for &r in rows {
                w.or(r as usize, 1)?;
            }
        }
        w.done(blocks, stop)?;
        let mut rank = Pack::new(post);
        starts(rows, SHIFT + 3, eighths, stop, |_, i| rank.put(i as u64, 32))?;
        rank.done()?;
    } else {
        m.kind |= FORM_BYTES;
        // which 8-row groups of each block hold a row
        let mut w = Sparse::new(post);
        for rows in rows.chunks(PIECE) {
            stop.tick(rows.len())?;
            for &r in rows {
                w.or((r >> 3) as usize, 1)?;
            }
        }
        w.done(eighths, stop)?;
        // the groups and the rows before every 8th block, and in all
        let (mut n, mut last, mut g) = (0u64, NONE, 0usize);
        for (c, rows) in rows.chunks(PIECE).enumerate() {
            stop.tick(rows.len())?;
            for (i, &r) in rows.iter().enumerate() {
                while g <= (r >> (SHIFT + 3)) as usize {
                    post.push(n | ((c * PIECE + i) as u64) << 32)?;
                    g += 1;
                    if g % PIECE == 0 {
                        stop.tick(PIECE)?;
                    }
                }
                n += (r >> 3 != last) as u64;
                last = r >> 3;
            }
        }
        while g <= eighths {
            post.push(n | (df as u64) << 32)?;
            g += 1;
            if g % PIECE == 0 {
                stop.tick(PIECE)?;
            }
        }
        // each such group's rows, and a spare word
        let mut w = Sparse::new(post);
        let (mut n, mut last) = (0usize, rows[0] >> 3);
        for rows in rows.chunks(PIECE) {
            stop.tick(rows.len())?;
            for &r in rows {
                n += (r >> 3 != last) as usize;
                last = r >> 3;
                w.or(8 * n + (r & 7) as usize, 1)?;
            }
        }
        w.done(groups.div_ceil(8) + 1, stop)?;
    }
    write_tfs(tfs, &mut m, post, stop)?;

    // Bounds: the largest byte of any row, and by block or by stretch of an Elias-Fano term.
    let by = if summary { Some((blocks, 0)) } else { stretches(m.kind, n_rows, m.l as u32) };
    if summary {
        m.kind |= BOUNDS;
    }
    let (n, shift) = by.unwrap_or((0, 0));
    let mut w = Sparse::new(post);
    let (mut at, mut most) = (0usize, 0u8);
    for c in 0..df.div_ceil(PIECE) {
        let c = c * PIECE..df.min((c + 1) * PIECE);
        stop.tick(c.len())?;
        for (&r, &tf) in rows[c.clone()].iter().zip(&tfs[c]) {
            let byte = f.byte(tf, r);
            m.top = m.top.max(byte);
            if by.is_some() {
                let b = (r >> SHIFT >> shift) as usize;
                if b != at {
                    w.or(8 * at, most as u64)?;
                    (at, most) = (b, 0);
                }
                most = most.max(byte);
            }
        }
    }
    if by.is_some() {
        w.or(8 * at, most as u64)?;
    }
    w.done(n.div_ceil(8), stop)?;
    Ok(m)
}

/// `Ef::write`, front to back.
#[inline(always)]
fn write_ef(rows: &[u32], universe: usize, l: u32, s: u32, out: &mut Spool<u64>, stop: &Stop) -> io::Result<()> {
    let (_, high, _) = Ef::words(rows.len(), universe, l, s);
    let mut low = Pack::new(out);
    let mask = (1u32 << l) - 1; // (l is 6 to 31)
    for rows in rows.chunks(PIECE) {
        stop.tick(rows.len())?;
        for &r in rows {
            low.put((r & mask) as u64, l)?;
        }
    }
    low.done()?;
    let mut w = Sparse::new(out);
    for (c, rows) in rows.chunks(PIECE).enumerate() {
        stop.tick(rows.len())?;
        for (i, &r) in rows.iter().enumerate() {
            w.or((r >> l) as usize + c * PIECE + i, 1)?;
        }
    }
    w.done(high, stop)?;
    // a bucket starts after a zero for each one before it and a one for each row before it
    let buckets = ((universe.max(1) - 1) >> l) + 1;
    let mut samples = Pack::new(out);
    starts(rows, l + s, buckets.div_ceil(1 << s), stop, |g, i| samples.put(((g << s) + i) as u32 as u64, 32))?;
    samples.done()
}

/// A term's frequencies: nothing when all are 1, else the smaller of two-bit codes and bytes.
fn write_tfs(tfs: &[u32], m: &mut Meta, post: &mut Spool<u64>, stop: &Stop) -> io::Result<()> {
    let df = tfs.len();
    let (mut any, mut escapes, mut big_small, mut big_bytes) = (0u32, 0usize, 0usize, 0usize);
    for tfs in tfs.chunks(PIECE) {
        stop.tick(tfs.len())?;
        for &tf in tfs {
            any |= tf ^ 1;
            escapes += (tf >= 4) as usize;
            big_small += (tf >= 19) as usize;
            big_bytes += (tf >= 255) as usize;
        }
    }
    if any == 0 {
        return Ok(());
    }
    let small = 2 * df + 32 * df.div_ceil(256) + 4 * escapes + 64 * big_small;
    let (cap, big) = if small <= 8 * df + 64 * big_bytes { (19, big_small) } else { (255, big_bytes) };
    m.n_big = big as u32;
    let mut p = Pack::new(post);
    if cap == 19 {
        m.kind |= TF_SMALL;
        m.n_esc = escapes as u32;
        for tfs in tfs.chunks(PIECE) {
            stop.tick(tfs.len())?;
            for &tf in tfs {
                p.put((tf.min(4) - 1) as u64, 2)?;
            }
        }
        p.done()?;
        // the escapes before every 256th posting, then their nibbles
        let mut p = Pack::new(post);
        let mut before = 0u64;
        for tfs in tfs.chunks(PIECE) {
            stop.tick(tfs.len())?;
            for tfs in tfs.chunks(256) {
                p.put(before, 32)?;
                if escapes > 0 {
                    before += tfs.iter().filter(|&&tf| tf >= 4).count() as u64;
                }
            }
        }
        p.done()?;
        if escapes > 0 {
            let mut p = Pack::new(post);
            for tfs in tfs.chunks(PIECE) {
                stop.tick(tfs.len())?;
                for &tf in tfs.iter().filter(|&&tf| tf >= 4) {
                    p.put((tf - 4).min(15) as u64, 4)?;
                }
            }
            p.done()?;
        }
    } else {
        m.kind |= TF_BYTES;
        for tfs in tfs.chunks(PIECE) {
            stop.tick(tfs.len())?;
            for &tf in tfs {
                p.put(tf.min(255) as u64, 8)?;
            }
        }
        p.done()?;
    }
    if big > 0 {
        for (c, tfs) in tfs.chunks(PIECE).enumerate() {
            stop.tick(tfs.len())?;
            for (i, &tf) in tfs.iter().enumerate().filter(|x| *x.1 >= cap) {
                post.push(((c * PIECE + i) as u64) << 32 | tf as u64)?;
            }
        }
    }
    Ok(())
}

/// The width that holds any position of 64 postings: of the widest row, and wide enough for
/// Elias-Fano's split of the largest tf (which is returned too).
#[inline]
fn width_of(rows: &[u32], tfs: &[u32], wid: &[u32]) -> (u32, u32) {
    let longest = rows.iter().fold(2, |m, &r| m.max(wid[r as usize]));
    let most = tfs.iter().fold(1, |m, &tf| m.max(tf));
    ((32 - (longest - 1).leading_zeros()).max(most.ilog2()), most)
}

/// `write_positions`, front to back. `of(i, tf)` gives the `i`-th posting's positions, and is called
/// once for each posting, in order.
pub(crate) fn write_positions<'x>(rows: &[u32], tfs: &[u32], mut of: impl FnMut(usize, usize) -> &'x [u32], f: &Against, out: &mut Spool<u64>, stop: &Stop) -> io::Result<()> {
    let wid: &[u32] = f.wid.as_ref().unwrap_or(&f.dl);
    // where the positions of each 64 postings start, and their width
    let mut bits = 0u64;
    for (rows, tfs) in rows.chunks(PIECE).zip(tfs.chunks(PIECE)) {
        stop.tick(rows.len())?;
        for (rows, tfs) in rows.chunks(64).zip(tfs.chunks(64)) {
            let (width, most) = width_of(rows, tfs, wid);
            out.push(bits | (width as u64) << 56)?;
            bits += match most {
                1 => tfs.len() as u64 * width as u64,
                _ => tfs.iter().map(|&tf| pos_bits(tf, width) as u64).sum(),
            };
        }
    }
    let mut p = Pack::new(out);
    let mut i = 0;
    for (rows, tfs) in rows.chunks(64).zip(tfs.chunks(64)) {
        stop.tick(rows.len())?;
        let (width, _) = width_of(rows, tfs, wid);
        for &tf in tfs {
            let at = of(i, tf as usize);
            i += 1;
            if let [x] = at {
                p.put(*x as u64, width)?;
                continue;
            }
            let log = tf.ilog2();
            let l = width - log;
            if l > 0 {
                for at in at.chunks(PIECE) {
                    stop.tick(at.len())?;
                    for &x in at {
                        p.put((x & ((1 << l) - 1)) as u64, l)?;
                    }
                }
            }
            // each position's high part in unary, as `write_pos` writes it: the `k`-th one after as
            // many zeros as the part
            let bits = at.len() + (1 << log);
            let (mut word, mut from) = (0u64, 0usize);
            for (c, at) in at.chunks(PIECE).enumerate() {
                stop.tick(at.len())?;
                for (k, &x) in at.iter().enumerate() {
                    let bit = (x >> l) as usize + c * PIECE + k;
                    while bit - from >= 64 {
                        p.put(word, 64)?;
                        (word, from) = (0, from + 64);
                    }
                    word |= 1 << (bit - from);
                }
            }
            while bits - from > 64 {
                p.put(word, 64)?;
                (word, from) = (0, from + 64);
            }
            p.put(word, (bits - from) as u32)?;
        }
    }
    p.done()
}

// ---- Reading a term.

/// A run's postings of the term being merged: those in `rows` of its rows.
pub(crate) struct Part<'a> {
    pub(crate) run: usize,
    pub(crate) p: Postings<'a>,
    pub(crate) rows: Range<u32>,
    /// For a term taken in stretches, of a run whose rows don't ascend in the output's order: its
    /// postings in that order, of which `rows` are the ones meant.
    listed: Option<Kept<Listed>>,
}

/// A posting by its output's row: which of its run's postings of the term it is.
#[derive(Clone, Copy)]
#[repr(C)]
struct Listed {
    new: u32,
    nth: u32,
}

// SAFETY: two u32s, no padding.
unsafe impl crate::Plain for Listed {}

impl<'a> Part<'a> {
    /// All postings of `m` in `idx`, the `run`-th of the runs.
    pub(crate) fn new(run: usize, idx: &'a Index, m: &Meta) -> io::Result<Part<'a>> {
        let p = if m.df > 2 {
            idx.postings(m)
        } else {
            // as `postings` gives them, without the bound that a query wants
            let [(r0, tf0), (r1, tf1)] = m.inline;
            let positions = match &idx.fields[m.field as usize].pos {
                Some(_) => Positions::Inline { lex: &idx.lex, at: [m.pos as u32 as usize, (m.pos >> 32) as usize] },
                None => Positions::None,
            };
            Postings { df: m.df as usize, rows: Rows::Inline([r0, r1]), tfs: Tfs::Inline([tf0, tf1]), bounds: None, top: 0, segs: None, positions }
        };
        if p.df != m.df as usize {
            return Err(invalid("a run's term has no postings where its lexicon says"));
        }
        Ok(Part { run, p, rows: 0..idx.rows() as u32, listed: None })
    }
}

/// The output's rows of a run's postings in `rows`, onto `out`: the index of the first among the
/// run's, and how many. None if `out` is too short for them.
#[inline]
fn read_rows(p: &Postings, rows: Range<u32>, map: &[u32], out: &mut [u32]) -> Option<(usize, usize)> {
    let (mut n, mut first) = (0, 0);
    if rows.is_empty() {
        return Some((0, 0));
    }
    let mut block = |b: u32, mut m: u64, mut i: usize| -> bool {
        // the rows of the first and the last block that are in the range
        if b == rows.start >> SHIFT {
            let gone = m & ((1 << (rows.start & 63)) - 1);
            m ^= gone;
            i += gone.count_ones() as usize;
        }
        if b == (rows.end - 1) >> SHIFT {
            m &= !0 >> (63 - ((rows.end - 1) & 63));
        }
        let k = m.count_ones() as usize;
        if n == 0 {
            first = i;
        }
        let (Some(out), base) = (out.get_mut(n..n + k), (b << SHIFT) as usize) else { return false };
        let map = &map[base..map.len().min(base + 64)];
        for o in out {
            *o = map[m.trailing_zeros() as usize];
            m &= m - 1;
        }
        n += k;
        true
    };
    let blocks = rows.start >> SHIFT..((rows.end - 1) >> SHIFT) + 1;
    let mut room = true;
    match &p.rows {
        Rows::Inline(r) => {
            for (i, &r) in r[..p.df].iter().enumerate().filter(|x| rows.contains(x.1)) {
                if n == 0 {
                    first = i;
                }
                *out.get_mut(n)? = map[r as usize];
                n += 1;
            }
        }
        Rows::Ef(ef) => ef.scan(rows.start, |i, r| {
            if r >= rows.end {
                return false;
            }
            if n == 0 {
                first = i;
            }
            room = n < out.len();
            if room {
                out[n] = map[r as usize];
                n += 1;
            }
            room
        }),
        Rows::Bitmap { words, .. } if blocks.start == 0 => {
            let mut i = 0;
            for b in blocks {
                let m = words[b as usize];
                if m != 0 {
                    room = room && block(b, m, i);
                    i += m.count_ones() as usize;
                }
            }
        }
        _ => p.for_each_block(blocks, |b, m, i| room = room && block(b, m, i)),
    }
    room.then_some((first, n))
}

/// The tfs of a run's postings from the `first`-th on, onto all of `out`.
fn read_tfs(p: &Postings, first: usize, out: &mut [u32]) {
    let big_at = |big: &[u64]| if first == 0 { 0 } else { big.partition_point(|&e| ((e >> 32) as usize) < first) };
    match &p.tfs {
        Tfs::Ones => out.fill(1),
        Tfs::Inline(t) => out.copy_from_slice(&t[first..first + out.len()]),
        Tfs::Bytes { bytes, big } => {
            let mut big = big[big_at(big)..].iter();
            for (o, &b) in out.iter_mut().zip(&bits::as_u8(bytes)[first..]) {
                *o = if b == u8::MAX { big.next().map_or(0, |&e| e as u32) } else { b as u32 };
            }
        }
        Tfs::Small { codes, nibs, big, .. } => {
            let mut nib = if first == 0 { 0 } else { p.escapes_before(first) };
            let mut big = big[big_at(big)..].iter();
            for (c, out) in out.chunks_mut(32).enumerate() {
                let w = bits::window(codes, 2 * (first + 32 * c));
                for (k, o) in out.iter_mut().enumerate() {
                    *o = (w >> (2 * k) & 3) as u32 + 1;
                }
                let mut escapes = w & w >> 1 & ESCAPES & !0 >> (64 - 2 * out.len());
                while escapes != 0 {
                    out[escapes.trailing_zeros() as usize / 2] = match bits::get(nibs, 4 * nib, 4) {
                        15 => big.next().map_or(0, |&e| e as u32),
                        v => 4 + v,
                    };
                    nib += 1;
                    escapes &= escapes - 1;
                }
            }
        }
    }
}

/// The positions of a run's postings from the `first`-th on, whose tfs are `tfs`, onto all of `out`.
fn read_positions(p: &Postings, first: usize, tfs: &[u32], out: &mut [u32], stop: &Stop) -> io::Result<()> {
    let mut n = 0;
    match p.positions {
        Positions::None => {}
        Positions::Inline { lex, at } => {
            for (&start, &tf) in at[first..].iter().zip(tfs) {
                let (mut pos, mut last) = (start, 0);
                for out in out[n..n + tf as usize].chunks_mut(PIECE) {
                    stop.tick(out.len())?;
                    for o in out {
                        last += get_varint(lex, &mut pos) as u32;
                        *o = last;
                    }
                }
                n += tf as usize;
            }
        }
        Positions::Packed { chunks, data } => {
            let (mut i, mut bit, mut width, mut told) = (first, 0, 0, 0);
            for &tf in tfs {
                if i % 64 == 0 || i == first {
                    stop.tick((n - told).min(PIECE))?;
                    told = n;
                    let chunk = chunks[i >> 6];
                    (bit, width) = ((chunk & (!0 >> 8)) as usize, (chunk >> 56) as u32);
                    if i % 64 != 0 {
                        bit += p.pos_bits_between(i & !63, i, width);
                    }
                }
                i += 1;
                if tf == 1 {
                    out[n] = bits::get(data, bit, width);
                    n += 1;
                    bit += width as usize;
                    continue;
                }
                // as `read_pos` reads them, a word of the high parts at a time
                let l = width - tf.ilog2();
                let high_at = bit + (tf * l) as usize;
                let (mut k, mut from) = (0u32, high_at);
                let out = &mut out[n..n + tf as usize];
                while k < tf {
                    let mut w = bits::window(data, from);
                    if k as usize % PIECE < 64 && tf as usize > PIECE {
                        stop.tick(PIECE)?;
                    }
                    while w != 0 && k < tf {
                        let high = (from + w.trailing_zeros() as usize - high_at) as u32 - k;
                        let low = if l > 0 { bits::get(data, bit + (k * l) as usize, l) } else { 0 };
                        out[k as usize] = high << l | low;
                        k += 1;
                        w &= w - 1;
                    }
                    from += 64;
                }
                n += tf as usize;
                bit += pos_bits(tf, width);
            }
        }
    }
    Ok(())
}

/// The positions of a run's `nth` posting, whose tf is `tf`, onto `out`, however many they are.
fn copy_positions(p: &Postings, nth: usize, tf: u32, out: &mut Spool<u32>, stop: &Stop) -> io::Result<()> {
    match p.positions {
        Positions::None => {}
        Positions::Inline { lex, at } => {
            let (mut pos, mut last) = (at[nth], 0);
            for k in 0..tf as usize {
                if k % PIECE == 0 {
                    stop.tick(PIECE)?;
                }
                last += get_varint(lex, &mut pos) as u32;
                out.push(last)?;
            }
        }
        Positions::Packed { chunks, data } => {
            let chunk = chunks[nth >> 6];
            let width = (chunk >> 56) as u32;
            let mut bit = (chunk & (!0 >> 8)) as usize;
            if !nth.is_multiple_of(64) {
                bit += p.pos_bits_between(nth & !63, nth, width);
            }
            if tf == 1 {
                return out.push(bits::get(data, bit, width));
            }
            // as `read_positions`
            let l = width - tf.ilog2();
            let high_at = bit + (tf * l) as usize;
            let (mut k, mut from, mut told) = (0u32, high_at, 0);
            while k < tf {
                if k >= told {
                    stop.tick(PIECE)?;
                    told = k + PIECE as u32;
                }
                let mut w = bits::window(data, from);
                while w != 0 && k < tf {
                    let high = (from + w.trailing_zeros() as usize - high_at) as u32 - k;
                    let low = if l > 0 { bits::get(data, bit + (k * l) as usize, l) } else { 0 };
                    out.push(high << l | low)?;
                    k += 1;
                    w &= w - 1;
                }
                from += 64;
            }
        }
    }
    Ok(())
}

/// The arena's words as u32s, two for each.
fn as_u32_mut(words: &mut [u64]) -> &mut [u32] {
    // SAFETY: a u64's storage is two u32s', aligned for them, and any bits are a valid u32.
    unsafe { std::slice::from_raw_parts_mut(words.as_mut_ptr().cast(), 2 * words.len()) }
}

/// Merges two ascending runs of keys, no two equal, onto `out`.
fn merge_two(a: &[u64], b: &[u64], out: &mut [u64], stop: &Stop) -> io::Result<()> {
    let (mut i, mut j) = (0, 0);
    for out in out.chunks_mut(PIECE) {
        stop.tick(out.len())?;
        for o in out {
            // which of two comes next is as good as random: no branch on it
            *o = match (a.get(i), b.get(j)) {
                (Some(&x), Some(&y)) => {
                    i += (x < y) as usize;
                    j += (x > y) as usize;
                    x.min(y)
                }
                (Some(&x), None) => {
                    i += 1;
                    x
                }
                (None, y) => {
                    j += 1;
                    *y.expect("as many places as keys")
                }
            };
        }
    }
    Ok(())
}

/// The postings of one term, or those of a stretch of the output's rows, gathered from the runs.
///
/// The arena holds, for room for `most` postings of which there are `n`: their rows and tfs in the
/// order they are read, run after run (`most` words). If that isn't the output's order, their keys
/// (`row << 32 | place`) and as much room to merge them in (`2 n`), then where each place's
/// positions start and the tfs in the output's order (`n`). Then the positions, as they are read.
pub(crate) struct Gather {
    arena: Block<u64>,
    /// The most words the arena may take.
    limit: usize,
    /// Per part, where its postings start; and the first one's index among the run's.
    from: Block<u32>,
    first: Block<u32>,
    /// Where each ascending stretch of the keys starts, while they are merged.
    cuts: Block<u32>,
}

/// What `Gather::read` gathered: postings in the output's order.
#[derive(Clone, Copy)]
pub(crate) struct Gathered<'g> {
    pub(crate) rows: &'g [u32],
    pub(crate) tfs: &'g [u32],
    positions: &'g [u32],
    /// Where they were merged: each one's key, and where each place's positions start.
    merged: Option<(&'g [u64], &'g [u32])>,
}

impl<'g> Gathered<'g> {
    /// The positions of each posting, for `write_positions`: the calls go up from the first.
    pub(crate) fn positions(&self) -> impl FnMut(usize, usize) -> &'g [u32] {
        let (positions, merged) = (self.positions, self.merged);
        let mut next = 0;
        move |i, tf| {
            let from = match merged {
                None => next,
                Some((keys, from)) => from[keys[i] as u32 as usize] as usize,
            };
            next += tf;
            &positions[from..from + tf]
        }
    }
}

/// How the arena took a term.
enum Filled {
    Fits { n: usize, positions: usize, merged: bool, second: bool },
    /// It takes this many words.
    Needs(usize),
    /// There are more postings than `most`.
    Over,
}

impl Gather {
    /// For terms that up to `runs` runs hold, in an arena of up to `bytes`.
    pub(crate) fn new(heap: &Heap, runs: usize, bytes: usize) -> io::Result<Gather> {
        let limit = bytes / 8;
        // a run's keys are one stretch, or, where they are sorted here, one a piece
        let cuts = runs + 2 + (limit / 4).min(u32::MAX as usize) / PIECE;
        Ok(Gather { arena: heap.block(0)?, limit, from: heap.block(runs + 1)?, first: heap.block(runs)?, cuts: heap.block(cuts)? })
    }

    /// The postings of `parts`, at most `most` of them, in the output's order. None if there are more,
    /// or the arena can't hold them. `maps`: for each run, the output's row of each of its rows, which
    /// ascends unless `sorted` has the run.
    pub(crate) fn read(&mut self, env: &Env, parts: &[Part], most: usize, positions: bool, maps: &[&[u32]], sorted: &[Option<Kept<u32>>]) -> io::Result<Option<Gathered<'_>>> {
        let mut need = most;
        let (n, total, merged, second) = loop {
            if need > self.limit {
                return Ok(None);
            }
            if need > self.arena.len() {
                let words = need.max((2 * self.arena.len()).max(1 << 9).min(self.limit));
                self.arena = env.heap.block(0)?; // the old one goes before the new one comes
                self.arena = env.heap.filled(words, 0)?;
            }
            match self.fill(parts, most, positions, maps, sorted, &env.stop)? {
                Filled::Fits { n, positions, merged, second } => break (n, positions, merged, second),
                Filled::Needs(words) => need = words,
                Filled::Over => return Ok(None),
            }
        };
        let (read, rest) = self.arena.split_at(most);
        let (rows, tfs) = bits::as_u32(read).split_at(most);
        if !merged {
            return Ok(Some(Gathered { rows: &rows[..n], tfs: &tfs[..n], positions: &bits::as_u32(rest)[..total], merged: None }));
        }
        let (keys, rest) = rest.split_at(2 * n);
        let (after, rest) = rest.split_at(n);
        let (from, tfs) = bits::as_u32(after).split_at(n);
        let keys = if second { &keys[n..] } else { &keys[..n] };
        Ok(Some(Gathered { rows: &rows[..n], tfs, positions: &bits::as_u32(rest)[..total], merged: Some((keys, from)) }))
    }

    fn fill(&mut self, parts: &[Part], most: usize, positions: bool, maps: &[&[u32]], sorted: &[Option<Kept<u32>>], stop: &Stop) -> io::Result<Filled> {
        let (read, rest) = self.arena.split_at_mut(most);
        let (rows, tfs) = as_u32_mut(read).split_at_mut(most);
        self.from.clear();
        self.first.clear();
        let (mut n, mut ascend) = (0, true);
        for part in parts {
            let (map, start) = (maps[part.run], n);
            if let Some(list) = &part.listed {
                let list = &list[part.rows.start as usize..part.rows.end as usize];
                if list.len() > most - n {
                    return Ok(Filled::Over);
                }
                for x in list {
                    rows[n] = x.new;
                    read_tfs(&part.p, x.nth as usize, &mut tfs[n..n + 1]);
                    n += 1;
                }
                stop.tick(list.len().min(PIECE))?;
                ascend = ascend && (start == 0 || start == n || rows[start - 1] < rows[start]);
                self.from.push(start as u32);
                self.first.push(part.rows.start);
                continue;
            }
            let mut first = 0;
            // a run's rows a piece at a time, if a piece may not hold all of its postings
            let step = if part.p.df > PIECE { PIECE as u32 } else { u32::MAX };
            let mut at = part.rows.start;
            while at < part.rows.end {
                let end = at.saturating_add(step).min(part.rows.end);
                let Some((i, k)) = read_rows(&part.p, at..end, map, &mut rows[n..]) else { return Ok(Filled::Over) };
                if n == start {
                    first = i;
                }
                stop.tick(k)?;
                n += k;
                at = end;
            }
            for (c, tfs) in tfs[start..n].chunks_mut(PIECE).enumerate() {
                read_tfs(&part.p, first + c * PIECE, tfs);
            }
            ascend = ascend && sorted[part.run].is_none() && (start == 0 || start == n || rows[start - 1] < rows[start]);
            self.from.push(start as u32);
            self.first.push(first as u32);
        }
        self.from.push(n as u32);
        let mut total = 0;
        if positions {
            for tfs in tfs[..n].chunks(PIECE) {
                stop.tick(tfs.len())?;
                total += tfs.iter().map(|&tf| tf as usize).sum::<usize>();
            }
        }
        let need = most + if ascend { 0 } else { 3 * n } + total.div_ceil(2);
        if total > u32::MAX as usize {
            return Ok(Filled::Needs(usize::MAX));
        }
        if need > most + rest.len() {
            return Ok(Filled::Needs(need));
        }
        let (merge, at) = rest.split_at_mut(if ascend { 0 } else { 3 * n });
        if positions {
            let at = as_u32_mut(at);
            let mut p = 0;
            for (j, part) in parts.iter().enumerate() {
                let (start, end) = (self.from[j] as usize, self.from[j + 1] as usize);
                if let Some(list) = &part.listed {
                    for (x, tf) in list[self.first[j] as usize..].iter().zip(&tfs[start..end]) {
                        read_positions(&part.p, x.nth as usize, std::slice::from_ref(tf), &mut at[p..p + *tf as usize], stop)?;
                        p += *tf as usize;
                    }
                    continue;
                }
                for (c, tfs) in tfs[start..end].chunks(PIECE).enumerate() {
                    let k: usize = tfs.iter().map(|&tf| tf as usize).sum();
                    stop.tick(tfs.len())?;
                    read_positions(&part.p, self.first[j] as usize + c * PIECE, tfs, &mut at[p..p + k], stop)?;
                    p += k;
                }
            }
        }
        if ascend {
            return Ok(Filled::Fits { n, positions: total, merged: false, second: false });
        }
        let (keys, after) = merge.split_at_mut(2 * n);
        let (mut a, mut b) = keys.split_at_mut(n);
        for (c, (keys, rows)) in a.chunks_mut(PIECE).zip(rows[..n].chunks(PIECE)).enumerate() {
            stop.tick(rows.len())?;
            for (i, (k, &r)) in keys.iter_mut().zip(rows).enumerate() {
                *k = (r as u64) << 32 | (c * PIECE + i) as u64;
            }
        }
        self.cuts.clear();
        for (j, part) in parts.iter().enumerate() {
            let (start, end) = (self.from[j], self.from[j + 1]);
            if sorted[part.run].is_none() || part.listed.is_some() {
                self.cuts.push(start);
                continue;
            }
            for (c, keys) in a[start as usize..end as usize].chunks_mut(PIECE).enumerate() {
                stop.tick(keys.len())?;
                keys.sort_unstable();
                self.cuts.push(start + (c * PIECE) as u32);
            }
        }
        // pairs of stretches, then pairs of those, until one is left
        let (cuts, mut second) = (&mut self.cuts, false);
        let mut runs = cuts.len();
        while runs > 1 {
            for j in 0..runs.div_ceil(2) {
                let at = |i: usize| if i < runs { cuts[i] as usize } else { n };
                let (lo, mid, hi) = (at(2 * j), at(2 * j + 1), at(2 * j + 2));
                merge_two(&a[lo..mid], &a[mid..hi], &mut b[lo..hi], stop)?;
                cuts[j] = lo as u32;
            }
            runs = runs.div_ceil(2);
            std::mem::swap(&mut a, &mut b);
            second = !second;
        }
        let (from, merged) = as_u32_mut(after).split_at_mut(n);
        if positions {
            let mut p = 0;
            for (from, tfs) in from.chunks_mut(PIECE).zip(tfs[..n].chunks(PIECE)) {
                stop.tick(tfs.len())?;
                for (from, &tf) in from.iter_mut().zip(tfs) {
                    *from = p;
                    p += tf;
                }
            }
        }
        for ((rows, merged), keys) in rows.chunks_mut(PIECE).zip(merged.chunks_mut(PIECE)).zip(a.chunks(PIECE)) {
            stop.tick(keys.len())?;
            for ((row, tf), &k) in rows.iter_mut().zip(merged).zip(keys) {
                *row = (k >> 32) as u32;
                *tf = tfs[k as u32 as usize];
            }
        }
        Ok(Filled::Fits { n, positions: total, merged: true, second })
    }
}

/// A term too large for the arena, in files: its postings in the output's order.
pub(crate) struct Spilled {
    rows: Kept<u32>,
    tfs: Kept<u32>,
    positions: Kept<u32>,
}

impl Spilled {
    pub(crate) fn view(&self) -> Gathered<'_> {
        Gathered { rows: &self.rows, tfs: &self.tfs, positions: &self.positions, merged: None }
    }
}

impl Gather {
    /// `read` for a term of any size: a stretch of the output's rows at a time, each as large as the
    /// arena takes, into files. One row is one posting of one run: where the arena can't take its
    /// positions either, they are copied as they are read.
    pub(crate) fn read_stretches(&mut self, env: &Env, parts: &mut [Part], positions: bool, maps: &[&[u32]], sorted: &[Option<Kept<u32>>], total: usize) -> io::Result<Spilled> {
        let part = || Spool::sized(&env.heap, env.scratch, env.write() / 4);
        let (mut rows, mut tfs, mut at): (Spool<u32>, Spool<u32>, Spool<u32>) = (part()?, part()?, part()?);
        for part in parts.iter_mut() {
            if sorted[part.run].is_some() {
                part.listed = Some(list(env, &part.p, maps[part.run])?);
            }
            part.rows = 0..0;
        }
        // half of the arena is for the postings and their merge, the other for their positions
        let most = (self.limit / 8).max(1);
        let (mut from, mut len) = (0usize, most);
        while from < total {
            let end = total.min(from + len);
            // each run's rows, or listed postings, go on from the last stretch's
            for part in parts.iter_mut() {
                let start = part.rows.end;
                let rest = match &part.listed {
                    Some(list) => list[start as usize..].partition_point(|x| (x.new as usize) < end),
                    None => maps[part.run][start as usize..].partition_point(|&new| (new as usize) < end),
                };
                part.rows = start..start + rest as u32;
            }
            match self.read(env, parts, most.min(end - from).max(1), positions, maps, sorted)? {
                Some(got) => {
                    rows.extend(got.rows)?;
                    tfs.extend(got.tfs)?;
                    if positions {
                        let mut of = got.positions();
                        for (i, &tf) in got.tfs.iter().enumerate() {
                            at.extend(of(i, tf as usize))?;
                        }
                    }
                    if got.rows.len() < most / 4 {
                        len = len.saturating_mul(2).min(total);
                    }
                }
                None if len == 1 => {
                    let (row, tf) = match self.read(env, parts, 1, false, maps, sorted)? {
                        Some(Gathered { rows: &[row], tfs: &[tf], .. }) => (row, tf),
                        _ => return Err(invalid("a run's term holds more rows than its lexicon says")),
                    };
                    rows.push(row)?;
                    tfs.push(tf)?;
                    let j = (0..parts.len()).find(|&j| self.from[j] < self.from[j + 1]).expect("the posting is a part's");
                    let first = self.first[j] as usize;
                    copy_positions(&parts[j].p, parts[j].listed.as_ref().map_or(first, |list| list[first].nth as usize), tf, &mut at, &env.stop)?;
                }
                // again from the same row, half as far
                None => {
                    parts.iter_mut().for_each(|p| p.rows.end = p.rows.start);
                    len = (len / 2).max(1);
                    continue;
                }
            }
            from = end;
        }
        Ok(Spilled { rows: rows.finish()?.checked(&env.stop)?, tfs: tfs.finish()?.checked(&env.stop)?, positions: at.finish()?.checked(&env.stop)? })
    }
}

/// A run's postings of a term by the output's row, where the run's own order isn't the output's.
fn list(env: &Env, p: &Postings, map: &[u32]) -> io::Result<Kept<Listed>> {
    let mut out: Spool<Listed> = env.spool()?;
    let fill = |push: &mut dyn FnMut(Listed) -> io::Result<()>| {
        let mut nth = 0;
        let mut rows = [0; 64];
        for b in 0..map.len().div_ceil(64) as u32 {
            let end = map.len().min((b as usize + 1) * 64) as u32;
            let (_, n) = read_rows(p, b * 64..end, map, &mut rows).ok_or_else(|| invalid("a block holds more rows than it has"))?;
            for &new in &rows[..n] {
                push(Listed { new, nth })?;
                nth += 1;
            }
        }
        Ok(())
    };
    crate::scratch::sorted(&env.heap, env.scratch, &env.stop, p.df, env.write(), |a: &Listed, b| a.new.cmp(&b.new), fill, |x| out.push(x))?;
    out.finish_within(REGION)?.checked(&env.stop) // each run may have one
}

// ---- The lexicon.

/// The bytes of a group of keys that `key_room` takes for the longest of them.
const SHORT_GROUP: usize = 4 << 10;

/// `LexWriter`, its two arrays going to spools.
pub(crate) struct Lexicon<'s> {
    pub(crate) heads: Spool<'s, u32>,
    pub(crate) bytes: Spool<'s, u8>,
    prev: Block<u8>,
    pub(crate) n: usize,
}

/// A posting that a term of one or two rows keeps in the lexicon: its row and tf, and its positions
/// as their gaps' varints, None if its field stores none.
pub(crate) type Inline<'g> = (u32, u32, Option<&'g [u8]>);

/// The bytes of a u64 as a varint.
fn varint(mut v: u64) -> ([u8; 10], usize) {
    let (mut b, mut n) = ([0; 10], 0);
    while v >= 0x80 {
        b[n] = v as u8 | 0x80;
        n += 1;
        v >>= 7;
    }
    b[n] = v as u8;
    (b, n + 1)
}

/// How many bytes two keys have in common at their start.
pub(crate) fn shared(a: &[u8], b: &[u8]) -> usize {
    let words = a.as_chunks::<8>().0.iter().zip(b.as_chunks::<8>().0).take_while(|(a, b)| a == b).count() * 8;
    words + a[words..].iter().zip(&b[words..]).take_while(|(a, b)| a == b).count()
}

impl<'s> Lexicon<'s> {
    /// For keys of at most `longest` bytes.
    pub(crate) fn new(env: &Env<'s>, longest: usize) -> io::Result<Lexicon<'s>> {
        Ok(Lexicon { heads: env.spool()?, bytes: env.spool()?, prev: env.heap.block(longest)?, n: 0 })
    }

    fn varint(&mut self, v: u64) -> io::Result<()> {
        if v < 0x80 {
            return self.bytes.push(v as u8);
        }
        let (b, n) = varint(v);
        self.bytes.extend(&b[..n])
    }

    /// The next term's key: `field`, then `term`.
    fn key(&mut self, field: &[u8], term: &[u8]) -> io::Result<()> {
        // Groups and inline terms' positions are found by u32 offsets into the lexicon.
        let len = field.len() + term.len();
        if self.bytes.len() + len as u64 + 64 > u32::MAX as u64 {
            return Err(crate::refuse("builder-limit", "a segment's lexicon is limited to 4 GiB: split its rows over more segments"));
        }
        let mut same = 0;
        if self.n.is_multiple_of(LEX_GROUP) {
            self.heads.push(self.bytes.len() as u32)?;
        } else {
            same = shared(&self.prev, field);
            if same == field.len() {
                same += shared(&self.prev[same..], term);
            }
        }
        self.varint(same as u64)?;
        self.varint((len - same) as u64)?;
        let field = &field[same.min(field.len())..];
        let new = &term[term.len() - (len - same - field.len())..];
        self.bytes.extend(field)?;
        self.bytes.extend(new)?;
        self.prev.truncate(same);
        self.prev.extend(field);
        self.prev.extend(new);
        self.n += 1;
        Ok(())
    }

    /// A term in three rows or more, whose encoding `meta` describes; `positions` says whether its
    /// field stores them.
    pub(crate) fn push(&mut self, field: &[u8], term: &[u8], meta: &Meta, positions: bool) -> io::Result<()> {
        self.key(field, term)?;
        self.varint(meta.df as u64)?;
        self.bytes.extend(&[meta.kind, meta.l, meta.top])?;
        self.varint(meta.off)?;
        if meta.kind & TF_MASK != 0 {
            self.varint(meta.n_esc as u64)?;
            self.varint(meta.n_big as u64)?;
        }
        if positions {
            self.varint(meta.pos)?;
        }
        Ok(())
    }

    /// A term in one or two rows, ascending.
    pub(crate) fn push_inline(&mut self, field: &[u8], term: &[u8], postings: &[Inline]) -> io::Result<()> {
        self.key(field, term)?;
        self.varint(postings.len() as u64)?;
        for &(row, tf, positions) in postings {
            self.varint(row as u64)?;
            self.varint(tf as u64)?;
            if let Some(gaps) = positions {
                self.varint(gaps.len() as u64)?;
                self.bytes.extend(gaps)?;
            }
        }
        Ok(())
    }
}

impl Index {
    /// Reads every section and compares it with its checksum in the header. `name`: its file's.
    pub(crate) fn check_sections(&self, stop: &Stop, name: &str) -> io::Result<()> {
        let (Some(table), Some(buf)) = (&self.table, &self.buf) else { return Ok(()) };
        let bytes: &[u8] = (**buf).as_ref();
        for &(off, len, want) in table {
            let mut crc = crc32fast::Hasher::new();
            for b in bytes[off as usize..(off + len) as usize].chunks(1 << 20) {
                stop.call()?;
                crc.update(b);
            }
            if crc.finalize() != want {
                return Err(damaged(name));
            }
        }
        Ok(())
    }

    /// Whether each row's id passes the one before it, but for rows that `may` be lower.
    pub(crate) fn ids_ascend_but(&self, stop: &Stop, may: impl Fn(usize) -> bool) -> io::Result<bool> {
        fn go<T: Copy + PartialOrd>(ids: &[T], stop: &Stop, may: impl Fn(usize) -> bool) -> io::Result<bool> {
            for from in (1..ids.len()).step_by(64) {
                stop.tick(64)?;
                let to = ids.len().min(from + 64);
                // all are compared, without a branch between, as several at once
                let falls = ids[from - 1..to - 1].iter().zip(&ids[from..to]).fold(false, |f, (a, b)| f | (a >= b));
                if falls && (from..to).any(|r| ids[r - 1] >= ids[r] && !may(r)) {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        match &self.ids {
            Column::U16(ids) => go(ids, stop, may),
            Column::U32(ids) => go(ids, stop, may),
            Column::U64(ids) => go(ids, stop, may),
        }
    }

    /// At least the length of its longest key, and at most that or `SHORT_GROUP`, without a key read
    /// into memory. A group of the lexicon is no shorter than its keys. A longer group is looked into: rare
    /// terms have their positions there too.
    pub(crate) fn key_room(&self, stop: &Stop) -> io::Result<usize> {
        let (lex, heads) = (&self.lex[..], &self.lex_heads[..]);
        let mut longest = 0;
        for (g, heads_of) in heads.chunks(PIECE).enumerate() {
            stop.tick(heads_of.len())?;
            for (i, &at) in heads_of.iter().enumerate() {
                let g = g * PIECE + i;
                let len = heads.get(g + 1).map_or(lex.len(), |&e| e as usize).min(lex.len()).saturating_sub(at as usize);
                if len <= longest.max(SHORT_GROUP) {
                    longest = longest.max(len);
                    continue;
                }
                stop.tick(LEX_GROUP)?;
                let (mut pos, mut field) = (at as usize, [0; 2]);
                for _ in 0..LEX_GROUP.min(self.n_terms.saturating_sub(g * LEX_GROUP)) {
                    let shared = get_varint(lex, &mut pos) as usize;
                    let len = get_varint(lex, &mut pos) as usize;
                    longest = longest.max(shared.saturating_add(len).min(lex.len()));
                    // the key's first two bytes, which say its field
                    for (i, b) in field.iter_mut().enumerate().skip(shared) {
                        *b = lex.get(pos.saturating_add(i - shared)).copied().unwrap_or(0);
                    }
                    pos = pos.saturating_add(len);
                    let f = key_field(&field, self.multi()) as usize;
                    Meta::skip(lex, &mut pos, self.fields.get(f).is_some_and(|f| f.pos.is_some()));
                }
            }
        }
        Ok(longest)
    }

    /// The postings of `m`, which has one or two, as another segment's lexicon would keep them; their
    /// rows are this segment's.
    pub(crate) fn inline(&self, m: &Meta) -> impl Iterator<Item = Inline<'_>> {
        let positions = self.fields[m.field as usize].pos.is_some();
        let (at, inline) = ([m.pos as u32 as usize, (m.pos >> 32) as usize], m.inline);
        (0..m.df as usize).map(move |i| {
            // their length comes just before them; it was read with the meta, so read it again
            // from the gaps: they end where the entry's next varint starts
            let gaps = positions.then(|| {
                let mut end = at[i];
                skip_varints(&self.lex, &mut end, inline[i].1 as usize);
                self.lex.get(at[i]..end).unwrap_or(&[])
            });
            (inline[i].0, inline[i].1, gaps)
        })
    }
}

// ---- The output.

/// What a segment is written to. It starts at its first byte.
pub(crate) trait Target: Write + Seek {}
impl<T: Write + Seek + ?Sized> Target for T {}

/// A segment file being written: its sections front to back, and its header last, at its start.
pub(crate) struct Output<'o> {
    to: &'o mut dyn Target,
    buf: Block<u8>,
    summed: usize, // bytes of `buf` that `crc` has, or that belong to closed sections
    len: u64,      // the open section's bytes so far
    crc: crc32fast::Hasher,
    /// The sections closed: kind, field or column, length, checksum.
    secs: Block<(u16, u16, u64, u32)>,
    /// The bytes of the file, without the open section's.
    bytes: u64,
}

impl<'o> Output<'o> {
    /// A file whose header takes `head` bytes, and its sections' entries `secs`.
    pub(crate) fn new(env: &Env, to: &'o mut dyn Target, head: usize, secs: Block<(u16, u16, u64, u32)>) -> io::Result<Output<'o>> {
        to.seek(SeekFrom::Start(head as u64))?;
        Ok(Output { to, buf: env.heap.block(env.write())?, summed: 0, len: 0, crc: crc32fast::Hasher::new(), secs, bytes: head as u64 })
    }

    fn flush(&mut self) -> io::Result<()> {
        self.crc.update(&self.buf[self.summed..]);
        self.to.write_all(&self.buf)?;
        self.buf.clear();
        self.summed = 0;
        Ok(())
    }

    /// More bytes of the open section.
    #[inline]
    pub(crate) fn put(&mut self, b: &[u8]) -> io::Result<()> {
        self.len += b.len() as u64;
        if b.len() > self.buf.capacity() - self.buf.len() {
            self.flush()?;
            if b.len() > self.buf.capacity() {
                self.crc.update(b);
                return self.to.write_all(b);
            }
        }
        self.buf.extend(b);
        Ok(())
    }

    /// More bytes of the open section, however many.
    pub(crate) fn copy(&mut self, b: &[u8], stop: &Stop) -> io::Result<()> {
        for b in b.chunks(1 << 20) {
            stop.call()?;
            self.put(b)?;
        }
        Ok(())
    }

    /// `copy`, and the checksum of the bytes: the section's own is made of it.
    pub(super) fn copy_summed(&mut self, b: &[u8], stop: &Stop) -> io::Result<crc32fast::Hasher> {
        self.sum();
        let before = std::mem::take(&mut self.crc);
        self.copy(b, stop)?;
        self.sum();
        let crc = std::mem::replace(&mut self.crc, before);
        self.crc.combine(&crc);
        Ok(crc)
    }

    /// `copy` of an array, which is checked against what was written of it.
    pub(crate) fn copy_file<T: crate::Plain>(&mut self, a: Finished<T>, stop: &Stop) -> io::Result<()> {
        let crc = self.copy_summed(a.bytes(), stop)?;
        a.check(crc)
    }

    /// Takes what the buffer has of the open section into its checksum.
    fn sum(&mut self) {
        self.crc.update(&self.buf[self.summed..]);
        self.summed = self.buf.len();
    }

    /// Closes the open section: it is `kind`, of field or column `index`.
    pub(super) fn close(&mut self, kind: u16, index: usize) -> io::Result<()> {
        self.crc.update(&self.buf[self.summed..]);
        let (len, crc) = (std::mem::take(&mut self.len), std::mem::take(&mut self.crc));
        self.summed = self.buf.len();
        self.secs.push((kind, index as u16, len, crc.finalize()));
        let pad = (len.next_multiple_of(8) - len) as usize;
        if pad > self.buf.capacity() - self.buf.len() {
            self.flush()?;
        }
        self.buf.extend(&[0; 8][..pad]);
        self.summed = self.buf.len();
        self.bytes += len + pad as u64;
        Ok(())
    }

    /// Closes the `k`-th of column `c`'s four sections.
    pub(crate) fn close_column(&mut self, k: u16, c: usize) -> io::Result<()> {
        self.close(S_COL_OFFS + k, c)
    }

    /// Writes the header, in the room that `header_room` made for it: the file's length.
    pub(crate) fn finish(mut self, env: &Env, s: &Summary, room: Room) -> io::Result<u64> {
        self.flush()?;
        drop(room);
        let mut heads = env.heap.block(s.fields.len())?;
        s.fields.iter().for_each(|f| heads.push(FieldHead { cfg: &f.cfg, dl_code: f.dl_code, rows: f.n, total_len: f.total_len, avgdl: f.avgdl }));
        let bytes = header_bytes(s.fields.len(), s.columns.len(), self.secs.len());
        let _room = env.heap.room(bytes);
        let head = header_in(vector(bytes)?, s.order, s.ids_code, s.rows as u64, s.terms as u64, s.meta, &heads, s.columns, &self.secs);
        self.to.seek(SeekFrom::Start(0))?;
        self.to.write_all(&head)?;
        self.to.flush()?;
        Ok(self.bytes)
    }
}

/// Room for the header of a segment of so many fields, columns and sections, which is made last.
pub(crate) fn header_room(env: &Env, fields: usize, columns: usize, sections: usize) -> Room {
    env.heap.room(header_bytes(fields, columns, sections) + fields * std::mem::size_of::<FieldHead>())
}

/// What a segment's header says beside its sections.
pub(crate) struct Summary<'x> {
    pub(crate) order: Order,
    pub(crate) ids_code: u32,
    pub(crate) rows: usize,
    pub(crate) terms: usize,
    pub(crate) meta: &'x SegMeta,
    pub(crate) fields: &'x [FieldPlan],
    pub(crate) columns: &'x [(&'x ColumnSpec, bool, [u16; 4])],
}

impl Summary<'_> {
    /// `Segment::info` of the segment, whose file has `bytes` bytes.
    pub(crate) fn info(&self, bytes: u64) -> SegmentInfo {
        SegmentInfo {
            rows: self.rows as u64,
            format_version: VERSION,
            params: self.fields.first().map_or_else(Params::default, |f| f.cfg.params),
            positions: self.fields.first().is_some_and(|f| f.cfg.positions),
            bytes,
            tuning: tuning_text(self.order),
            schema: self.meta.schema,
            fields: self.fields.len() as u16,
            columns: self.columns.len() as u16,
            order_field: self.meta.order_field,
            impure: self.columns.iter().enumerate().filter(|c| c.1 .1).map(|c| c.0 as u16).collect(),
        }
    }
}

/// The open section of an output, as the file a spool writes through to.
pub(crate) struct Section<'x, 'o>(pub(crate) &'x mut Output<'o>);

impl Write for Section<'_, '_> {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        self.0.put(b)?;
        Ok(b.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Seek for Section<'_, '_> {
    fn seek(&mut self, _: SeekFrom) -> io::Result<u64> {
        Err(io::Error::other("a section is written front to back"))
    }
}

impl crate::scratch::ScratchFile for Section<'_, '_> {
    fn map(self: Box<Self>) -> io::Result<Arc<dyn AsRef<[u8]> + Send + Sync>> {
        Err(io::Error::other("a section is part of its segment's file"))
    }
}

// ---- Fields and rows.

/// What a merge knows of one text field before it reads a term.
pub(crate) struct FieldPlan {
    /// Its settings, without its analyzers' texts.
    pub(crate) cfg: FieldCfg,
    /// Whether the output has its NULL rows' section, and its extents'.
    pub(super) nulls: bool,
    pub(crate) ext: bool,
    pub(super) dl_code: u32,
    n: u64,
    total_len: u64,
    pub(crate) avgdl: f64,
}

/// The run that has field `f`, if any, for its settings; else they are the schema's.
fn having(runs: &[Index], f: usize) -> Option<&FieldData> {
    runs.iter().find_map(|s| s.fields.get(f))
}

impl FieldPlan {
    /// Field `f` of a merge of `runs`, with `Merge::write_to`'s refusals. Its statistics are the sums
    /// of the runs', no row being left out; and as each run's lengths take the narrowest width that
    /// holds them, the output's take the widest of those.
    pub(crate) fn new(runs: &[Index], schema: Option<&Schema>, f: usize) -> io::Result<FieldPlan> {
        let (params, positions, gaps) = match (having(runs, f), schema) {
            (Some(fd), _) => (fd.cfg.params, fd.cfg.positions, fd.cfg.gaps),
            (None, Some(s)) => (s.fields[f].params, s.fields[f].positions, s.fields[f].gaps),
            (None, None) => return Err(bad_input("a merge's fields are its runs' or its schema's")),
        };
        let mut p = FieldPlan { cfg: FieldCfg { params, positions, gaps, analyzer: String::new(), search_analyzer: String::new() }, nulls: false, ext: false, dl_code: 1, n: 0, total_len: 0, avgdl: 0.0 };
        for s in runs {
            let Some(fd) = s.fields.get(f) else {
                p.nulls = true;
                continue;
            };
            if fd.cfg.params != params {
                return Err(crate::refuse("params-mismatch", "segments built with different k1/b can't be merged"));
            }
            if fd.has_positions() != positions {
                return Err(bad_input("segments with and without positions can't be merged: phrases would stop working"));
            }
            p.nulls |= fd.has_nulls();
            p.ext |= fd.ext.is_some();
            p.dl_code = p.dl_code.max(fd.dl.code());
            p.n += fd.stats.n as u64;
            p.total_len += fd.stats.total_len;
        }
        p.avgdl = Stats::new(p.n as usize, p.total_len, params).avgdl;
        Ok(p)
    }

    /// Of rows in memory, `n` of them not NULL, whose lengths are at most `most`.
    pub(super) fn of(cfg: FieldCfg, nulls: bool, ext: bool, most: u32, n: u64, total_len: u64) -> FieldPlan {
        let avgdl = Stats::new(n as usize, total_len, cfg.params).avgdl;
        FieldPlan { cfg, nulls, ext, dl_code: if most > u32::from(u16::MAX) { 2 } else { 1 }, n, total_len, avgdl }
    }

    /// How many sections it takes.
    pub(crate) fn sections(&self) -> usize {
        3 + self.cfg.positions as usize + self.nulls as usize + 2 * self.ext as usize
    }
}

/// Calls `f(row, extent)` with the output's row for each row of `p` whose extent passes its length,
/// ascending. `at`: how many of the run's such rows the pieces before had.
fn extents(fd: &FieldData, p: &Piece, at: &mut u32, mut f: impl FnMut(usize, u32) -> io::Result<()>) -> io::Result<()> {
    let Some((rows, ext)) = &fd.ext else { return Ok(()) };
    let Some(range) = p.range() else {
        return (0..p.n).try_for_each(|i| fd.extent(p.row(i)).map_or(Ok(()), |e| f(p.new + i, e)));
    };
    while let Some(&r) = rows.get(*at as usize).filter(|&&r| (r as usize) < range.end) {
        f(p.new + r as usize - range.start, ext[*at as usize])?;
        *at += 1;
    }
    Ok(())
}

/// Field `f`'s length of each row in the output's order, or with `wide` the larger of it and the
/// row's extent. In memory if `fits`, else in a file.
pub(crate) fn lengths<'s>(env: &Env<'s>, rows: &RowOrder, f: usize, wide: bool, fits: bool) -> io::Result<Kept<u32>> {
    let mut out: Spool<u32> = Spool::sized(&env.heap, env.scratch, if fits { rows.total } else { env.write() / 4 })?;
    let mut at = env.heap.filled(if wide { rows.runs.len() } else { 0 }, 0u32)?;
    rows.pieces(env, |p| {
        let Some(fd) = rows.runs[p.run].fields.get(f) else { return out.extend_from((0..p.n).map(|_| 0)) };
        if wide && fd.ext.is_some() {
            let mut next = 0;
            extents(fd, &p, &mut at[p.run], |new, e| {
                let i = new - p.new;
                (next..i).try_for_each(|i| out.push(fd.dl(p.row(i))))?;
                next = i + 1;
                out.push(fd.dl(p.row(i)).max(e))
            })?;
            return (next..p.n).try_for_each(|i| out.push(fd.dl(p.row(i))));
        }
        match (&fd.dl, p.range()) {
            (Column::U16(a), Some(r)) => out.extend_from(a[r].iter().map(|&x| x as u32)),
            (Column::U32(a), Some(r)) => out.extend(&a[r]),
            _ => out.extend_from((0..p.n).map(|i| fd.dl(p.row(i)))),
        }
    })?;
    out.finish()?.checked(&env.stop)
}

/// `col`'s values of the piece `p`, each `2 << code` bytes wide, into the open section.
fn put_column(out: &mut Output, col: Option<&Column>, p: &Piece, code: u32) -> io::Result<()> {
    match (col, p.range()) {
        (Some(Column::U16(a)), Some(r)) if code == 1 => return out.put(as_bytes(&a[r])),
        (Some(Column::U32(a)), Some(r)) if code == 2 => return out.put(as_bytes(&a[r])),
        (Some(Column::U64(a)), Some(r)) if code == 3 => return out.put(as_bytes(&a[r])),
        _ => {}
    }
    (0..p.n).try_for_each(|i| out.put(&col.map_or(0, |c| c.get(p.row(i))).to_le_bytes()[..1 << code]))
}

/// The ids' section, and the width code of its values: the runs' widest, each run's being the
/// narrowest that holds its ids.
pub(crate) fn put_ids(env: &Env, rows: &RowOrder, out: &mut Output) -> io::Result<u32> {
    let code = rows.runs.iter().map(|s| s.ids.code()).max().unwrap_or(0).max(2);
    rows.pieces(env, |p| put_column(out, Some(&rows.runs[p.run].ids), &p, code))?;
    out.close(S_IDS, 0)?;
    Ok(code)
}

/// The postings', the lexicon's and the first field's positions' sections, which come before the
/// ids. `first`: the kind of the section already in the open one.
pub(crate) fn put_terms(env: &Env, out: &mut Output, post: Option<Spool<u64>>, heads: Spool<u32>, lex: Spool<u8>) -> io::Result<()> {
    if let Some(post) = post {
        out.close(S_POS, 0)?;
        out.copy_file(post.finish()?, &env.stop)?;
    }
    out.close(S_POST, 0)?;
    out.copy_file(heads.finish()?, &env.stop)?;
    out.close(S_LEX_HEADS, 0)?;
    out.copy_file(lex.finish()?, &env.stop)?;
    out.close(S_LEX, 0)
}

/// The class of a block whose shortest row that isn't NULL is `least` long, if it has one.
pub(super) fn class(least: Option<u32>) -> u8 {
    match least {
        Some(dl) => len_class(dl),
        None => 255,
    }
}

/// An analyzer's text form as a field's texts have it: its length, then its bytes, never held whole.
fn put_text(out: &mut Output, text: &dyn std::fmt::Display) -> io::Result<()> {
    use std::fmt::Write;
    struct Length(u32);
    impl Write for Length {
        fn write_str(&mut self, s: &str) -> std::fmt::Result {
            self.0 += s.len() as u32;
            Ok(())
        }
    }
    struct Bytes<'x, 'o>(&'x mut Output<'o>, io::Result<()>);
    impl Write for Bytes<'_, '_> {
        fn write_str(&mut self, s: &str) -> std::fmt::Result {
            self.1 = self.0.put(s.as_bytes());
            self.1.as_ref().map_or(Err(std::fmt::Error), |_| Ok(()))
        }
    }
    let mut n = Length(0);
    write!(n, "{text}").map_err(io::Error::other)?;
    out.put(&n.0.to_le_bytes())?;
    let mut to = Bytes(out, Ok(()));
    let done = write!(to, "{text}");
    to.1?;
    done.map_err(io::Error::other)
}

/// Field `f`'s sections; `pos` its positions, if they aren't the file's first section, which `read` has
/// the checksum of after those of the fields before.
#[allow(clippy::too_many_arguments)]
pub(crate) fn put_field(env: &Env, rows: &RowOrder, schema: Option<&Schema>, f: usize, plan: &FieldPlan, pos: &[u8], read: &mut crc32fast::Hasher, out: &mut Output) -> io::Result<()> {
    let field = |p: &Piece| rows.runs[p.run].fields.get(f);
    if plan.cfg.positions && f > 0 {
        read.combine(&out.copy_summed(pos, &env.stop)?);
        out.close(S_POS, f)?;
    }
    rows.pieces(env, |p| put_column(out, field(&p).map(|fd| &fd.dl), &p, plan.dl_code))?;
    out.close(S_LENGTHS, f)?;
    // each block's class: of its shortest row that isn't NULL
    let mut least = None::<u32>;
    rows.pieces(env, |p| {
        let mut i = 0;
        while i < p.n {
            let end = p.n.min(i + 64 - (p.new + i) % 64);
            if let Some(fd) = field(&p) {
                for i in i..end {
                    let r = p.row(i);
                    if !fd.is_null(r) {
                        least = Some(least.unwrap_or(u32::MAX).min(fd.dl(r)));
                    }
                }
            }
            i = end;
            if (p.new + i) % 64 == 0 {
                out.put(&[class(least.take())])?;
            }
        }
        Ok(())
    })?;
    if !rows.total.is_multiple_of(64) {
        out.put(&[class(least)])?;
    }
    out.close(S_BLEN, f)?;
    match having(rows.runs, f) {
        Some(fd) => {
            put_text(out, &fd.cfg.analyzer)?;
            put_text(out, &fd.cfg.search_analyzer)?;
        }
        // as `FieldCfg::of` has them
        None => {
            let spec = &schema.expect("a field no run has is the schema's").fields[f];
            put_text(out, &spec.analyzer)?;
            match &spec.search_analyzer {
                Some(a) => put_text(out, a)?,
                None => put_text(out, &"")?,
            }
        }
    }
    out.close(S_TEXTS, f)?;
    if plan.nulls {
        let mut bits: Spool<u64> = env.spool()?;
        let mut w = Sparse::new(&mut bits);
        rows.pieces(env, |p| match field(&p) {
            Some(fd) if !fd.has_nulls() => Ok(()),
            fd => (0..p.n).filter(|&i| fd.is_none_or(|fd| fd.is_null(p.row(i)))).try_for_each(|i| w.or(p.new + i, 1)),
        })?;
        w.done(rows.total.div_ceil(64), &env.stop)?;
        out.copy_file(bits.finish()?, &env.stop)?;
        out.close(S_NULLS, f)?;
    }
    if plan.ext {
        for (kind, which) in [(S_EXT_ROWS, 0), (S_EXT, 1)] {
            let mut at = env.heap.filled(rows.runs.len(), 0u32)?;
            rows.pieces(env, |p| field(&p).map_or(Ok(()), |fd| extents(fd, &p, &mut at[p.run], |r, e| out.put(&[r as u32, e][which].to_le_bytes()))))?;
            out.close(kind, f)?;
        }
    }
    Ok(())
}

impl Meta {
    /// Where the term's positions start in its field's section.
    pub(crate) fn set_pos(&mut self, at: u64) {
        self.pos = at;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scratch::tests::Files;

    /// A term's words, and its positions', by `write_term` and `write_positions` of the prepared
    /// merge's kind and of this module's, in memory and through files: the same. Returns its kind.
    /// `dl` and `wid` make its field's lengths and widths, an entry for each of the segment's rows.
    /// Without `positions` only the first is asked.
    fn same_term(what: &str, rows: &[u32], tfs: &[u32], positions: Option<&[Vec<u32>]>, dl: &dyn Fn() -> Kept<u32>, wid: &dyn Fn() -> Kept<u32>) -> u8 {
        let (mut post, mut pos) = (vec![5u64], vec![6u64, 7]);
        let p = Params::default();
        let mut meta = super::super::write_term(rows, tfs, &dl(), 41.5, p, &mut post);
        let positions = positions.filter(|_| rows.len() > 2);
        if let Some(positions) = positions {
            meta.pos = pos.len() as u64;
            super::super::write_positions(rows, tfs, &positions.concat(), &wid(), &mut pos);
        }
        for memory in [0, usize::MAX] {
            let files = Files::default();
            let env = Env::new(memory, &files, &|| false);
            let mut f = Against::new(&env, p, 41.5, dl(), Some(wid())).unwrap();
            let (mut post2, mut pos2): (Spool<u64>, Spool<u64>) = (env.spool().unwrap(), env.spool().unwrap());
            post2.push(5).unwrap();
            pos2.extend(&[6, 7]).unwrap();
            let mut meta2 = write_term(rows, tfs, &mut f, &mut post2, &env.stop).unwrap();
            if let Some(positions) = positions {
                meta2.set_pos(pos2.len());
                write_positions(rows, tfs, |i, _| &positions[i][..], &f, &mut pos2, &env.stop).unwrap();
            }
            assert_eq!(meta2, meta, "{what}");
            assert!(post2.finish().unwrap().checked(&env.stop).unwrap()[..] == post, "{what}: postings");
            assert!(pos2.finish().unwrap().checked(&env.stop).unwrap()[..] == pos, "{what}: positions");
        }
        meta.kind
    }

    fn xorshift(mut x: u64) -> impl FnMut() -> u64 {
        move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x >> 11
        }
    }

    /// Terms in every form of rows, frequencies and bounds encode to `write_term`'s and
    /// `write_positions`' words, whether the words stay in memory or go to a file; and are read back.
    #[test]
    fn streamed_term_is_write_term() {
        let mut next = xorshift(0x9e37_79b9_7f4a_7c15);
        let mut kinds = std::collections::BTreeSet::new();
        for n in [1usize, 63, 64, 65, 512, 4_097, 70_000, 300_000] {
            let dl: Vec<u32> = (0..n).map(|r| 1 + (r * 40 / n) as u32 * 9 + (next() % 3) as u32).collect();
            let wid: Vec<u32> = dl.iter().map(|&d| d + (next() % 20) as u32 * 50).collect();
            let heap = Heap::new(usize::MAX);
            let kept = |v: &[u32]| {
                let mut b = heap.block(v.len()).unwrap();
                b.extend(v);
                Kept::from(b)
            };
            for one_in in [1u64, 2, 5, 9, 14, 30, 130, 3_000, 40_000] {
                for shape in 0..5u64 {
                    // together in stretches, or anywhere
                    let rows: Vec<u32> = (0..n as u32).filter(|r| if shape % 2 == 0 { next() % one_in == 0 } else { u64::from(r / 700) % one_in == 0 && next() % 8 > 0 }).collect();
                    if rows.is_empty() {
                        continue;
                    }
                    let tfs: Vec<u32> = rows
                        .iter()
                        .map(|_| match (shape, next() % 100) {
                            (0, _) => 1,
                            (1, r) => 1 + (r % 3) as u32,
                            (2, 0..5) => 4 + (next() % 30) as u32,
                            (3, r) => 30 + r as u32,
                            (4, 0..3) => 250 + (next() % 10) as u32,
                            _ => 1,
                        })
                        .collect();
                    let positions: Vec<Vec<u32>> = rows
                        .iter()
                        .zip(&tfs)
                        .map(|(&r, &tf)| {
                            let mut p: Vec<u32> = (0..tf).map(|_| (next() % wid[r as usize] as u64) as u32).collect();
                            p.sort_unstable();
                            p
                        })
                        .collect();
                    kinds.insert(same_term(&format!("{} of {n} rows, shape {shape}", rows.len()), &rows, &tfs, Some(&positions), &|| kept(&dl), &|| kept(&wid)));
                }
            }
        }
        // every form of rows, with every form of frequencies
        for rows in [0, FORM_BITMAP, FORM_BYTES] {
            for tfs in [0, TF_SMALL, TF_BYTES] {
                assert!(kinds.iter().any(|k| k & FORM_MASK == rows && k & TF_MASK == tfs), "no term of rows {rows} and frequencies {tfs}");
            }
        }
    }

    /// The most rows a segment holds, and numbers of rows around the powers of two where a width or a
    /// shift that follows them changes.
    const UNIVERSES: [usize; 14] =
        [1 << 16, (1 << 20) + 1, (1 << 26) - 1, 1 << 26, (1 << 26) + 1, (3 << 26) - 1, 3 << 26, (3 << 26) + 1, 1 << 30, (1 << 31) - 1, 1 << 31, (1 << 31) + 1, u32::MAX as usize - 64, u32::MAX as usize - 1];

    /// `df` rows of `n`: at the start, at the end, and from one end to the other.
    fn spread(df: usize, n: usize) -> [Vec<u32>; 3] {
        [(0..df).map(|i| i as u32).collect(), (n - df..n).map(|r| r as u32).collect(), (0..df).map(|i| (i * (n - 1) / (df - 1)) as u32).collect()]
    }

    /// `write_ef` writes `Ef::write`'s words, however few rows there are of however many: a sample's
    /// stretch of rows can be longer than a u32 counts.
    #[test]
    fn streamed_ef_is_ef_in_any_universe() {
        for n in UNIVERSES {
            for df in [3, 4, 7, 64, 65, 1_000] {
                for rows in spread(df, n) {
                    let l = (n / df).ilog2().max(SHIFT);
                    for s in [3, 6] {
                        let mut want = vec![9];
                        Ef::write(&rows, n, l, s, &mut want);
                        let files = Files::default();
                        let env = Env::new(usize::MAX, &files, &|| false);
                        let mut got: Spool<u64> = env.spool().unwrap();
                        got.push(9).unwrap();
                        write_ef(&rows, n, l, s, &mut got, &env.stop).unwrap();
                        assert!(got.finish().unwrap().checked(&env.stop).unwrap()[..] == want, "{df} of {n} rows from {}, a sample every {} buckets", rows[0], 1 << s);
                    }
                }
            }
        }
    }

    /// `streamed_term_is_write_term` for terms in segments of any size, their rows' lengths and
    /// positions up to 32 bits too.
    #[test]
    fn streamed_term_is_write_term_in_any_universe() {
        let mut next = xorshift(0x2545_f491_4f6c_dd1d);
        let wide = [1u32, 2, 3, 1 << 16, (1 << 31) - 1, 1 << 31, (1 << 31) + 1, u32::MAX];
        for n in UNIVERSES {
            for df in [1, 2, 3, 4, 64, 65, 300] {
                for rows in spread(df.max(2), n) {
                    let rows = &rows[..df];
                    let wids: Vec<u32> = rows.iter().map(|_| wide[next() as usize % wide.len()]).collect();
                    let tfs: Vec<u32> = rows.iter().map(|_| [1, 1, 2, 3, 4, 18, 19, 255, 3_000][next() as usize % 9]).collect();
                    let positions: Vec<Vec<u32>> = wids
                        .iter()
                        .zip(&tfs)
                        .map(|(&wid, &tf)| {
                            let mut p: Vec<u32> = (0..tf).map(|k| if k == 0 { wid - 1 } else { (next() % wid as u64) as u32 }).collect();
                            p.sort_unstable();
                            p
                        })
                        .collect();
                    let table = |x: &[u32]| crate::scratch::tests::zeros_but(n, rows.iter().map(|&r| r as usize).zip(x.iter().copied()));
                    same_term(&format!("{df} of {n} rows from {}", rows[0]), rows, &tfs, Some(&positions), &|| table(&wids), &|| table(&wids));
                }
            }
        }
        // the mask forms, which need a row in a few of the segment's
        let n = (1 << 26) + 1;
        for (form, rows) in [(FORM_BITMAP, (0..n as u32).step_by(8).collect::<Vec<_>>()), (FORM_BYTES, ((n - (1 << 23)) as u32..n as u32).collect())] {
            let tfs = vec![1; rows.len()];
            let none = || crate::scratch::tests::zeros_but(n, std::iter::empty());
            assert_eq!(same_term(&format!("form {form} of {n} rows"), &rows, &tfs, None, &none, &none) & FORM_MASK, form);
        }
    }

    /// The rows of a term in a segment of any size are read back.
    #[test]
    fn rows_are_read_in_any_universe() {
        for n in UNIVERSES {
            for rows in spread(5, n) {
                let l = (n / 5).ilog2().max(SHIFT);
                let mut words = Vec::new();
                Ef::write(&rows, n, l, 6, &mut words);
                let p = Postings { df: 5, rows: Rows::Ef(Ef::read(&words, 5, n, l, 6).0), tfs: Tfs::Ones, bounds: None, top: 0, segs: None, positions: Positions::None };
                let map = crate::scratch::tests::zeros_but(n, rows.iter().map(|&r| (r as usize, !r)));
                let new: Vec<u32> = rows.iter().map(|&r| !r).collect();
                for (from, to) in [(0, 5), (0, 1), (4, 5), (1, 4)] {
                    let range = if from == 0 { 0 } else { rows[from] }..if to == 5 { n as u32 } else { rows[to - 1] + 1 };
                    let mut out = [0; 5];
                    assert_eq!(read_rows(&p, range.clone(), &map, &mut out), Some((from, to - from)), "{range:?} of {n}");
                    assert_eq!(out[..to - from], new[from..to], "{range:?} of {n}");
                }
            }
        }
    }
}
