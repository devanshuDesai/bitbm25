//! The terms of a segment being built, each with its postings so far.
//!
//! A term's postings are varints in a chain of slices of the names' arena. The first slice also holds
//! its name, and is all that most terms have; the slices after it are larger and larger, up to 1 KiB. A
//! full one ends in the address of the next: its last four bytes move on when that is made, so a term
//! with one slice spends nothing on it.

use std::io;

use super::NONE;
use crate::analyzed::{self, Reserve};
use crate::chunked::taken;
use crate::names::{slice_of, Arena, Names, UNIT};

/// The units of a term's second slice, its third, and so on; the last size repeats.
const SLICES: [u8; 13] = [2, 3, 4, 6, 8, 12, 16, 24, 32, 48, 64, 96, 128];
/// The address at the end of a full slice, in bytes.
const LINK: usize = 4;

/// A term's chain.
#[derive(Clone, Copy)]
pub(super) struct Chain {
    /// The last row added, or `NONE`.
    last: u32,
    /// The units of all its slices.
    held: u32,
    /// Where its last slice ends, and the bytes left there.
    end: u32,
    room: u16,
    /// Its slices after the first, at most `SLICES.len()`.
    more: u8,
    /// The units of the first.
    units: u8,
}

/// See the module's comment.
#[derive(Default)]
pub(super) struct BuildTerms {
    names: Names<Chain>,
    /// The most units that the slices of one term have, where they are more than a name's.
    most: u32,
}

impl std::ops::Deref for BuildTerms {
    type Target = Names<Chain>;
    fn deref(&self) -> &Names<Chain> {
        &self.names
    }
}

impl BuildTerms {
    /// `Names::reserve`.
    pub(super) fn reserve(&mut self, more: usize) -> io::Result<()> {
        self.names.reserve(more)
    }

    #[cfg(test)]
    pub(super) fn arena(&mut self) -> &mut Arena {
        &mut self.names.arena
    }

    /// `Names::sorted`.
    pub(super) fn sorted(&mut self) -> Vec<u128> {
        self.names.sorted()
    }

    /// The most bytes that one term's postings have, or a few more: a term of one slice has at most as
    /// many as that holds.
    pub(super) fn most_bytes(&self) -> usize {
        (self.most as usize * UNIT).max(1 << 10)
    }

    /// What a posting of `name` in row `row` adds, its varints after the tf `positions` bytes long: whether
    /// the name is new, the units of its slices, the bytes that the name takes on its own, and the units
    /// that the term then has.
    pub(super) fn step(&self, name: &[u8], row: u32, tf: u32, positions: usize) -> Step {
        let known = self.number_of(name).map(|t| *self.record(t).2);
        let bytes = varint_len(row) + varint_len(tf) + positions;
        let (new, mut units, own, mut room, mut more, before) = match known {
            Some(c) => (false, 0, 0, c.room as usize, c.more as usize, c.held as usize),
            None => {
                let room = room_for(row, tf, positions > 0);
                let (units, own) = slice_of(name.len(), room);
                (true, units, own, room, 0, 0)
            }
        };
        while room < bytes {
            let slice = SLICES[more.min(SLICES.len() - 1)] as usize;
            (units, room, more) = (units + slice, room + slice * UNIT - LINK, more + 1);
        }
        Step { new, units, own, held: before + units }
    }

    /// Appends row `row`'s posting of the term `name`: the row's distance from the term's last (the row
    /// itself for the first), `tf`, and the gaps between its positions, which ascend, where the field
    /// keeps them. A term it doesn't hold is added. After an error the posting may be there in part.
    #[inline]
    pub(super) fn post(&mut self, name: &[u8], row: u32, tf: u32, positions: Option<impl Iterator<Item = u32>>) -> io::Result<()> {
        let room = || room_for(row, tf, positions.is_some());
        let t = self.names.number(name, room, |first, units, used| Chain { last: NONE, held: units as u32, end: first + units as u32, room: (units * UNIT - used) as u16, more: 0, units: units as u8 })?;
        analyzed::reservation(Reserve::Posting)?;
        let (chain, arena) = self.names.of_mut(t);
        let gap = if chain.last == NONE { row } else { row - chain.last };
        chain.last = row;
        let mut out = Tail { chain, arena, most: &mut self.most };
        out.varint(gap)?;
        out.varint(tf)?;
        if let Some(positions) = positions {
            let mut last = 0;
            for at in positions {
                out.varint(at - last)?;
                last = at;
            }
        }
        Ok(())
    }

    /// The bytes of term `t`'s postings, as `post` wrote them; put together in `buf` if they are in
    /// several slices.
    pub(super) fn postings<'a>(&'a self, t: u32, buf: &'a mut Vec<u8>) -> &'a [u8] {
        let (first, mut at, chain) = self.record(t);
        let mut end = first + chain.units as u32;
        let last = chain.end as usize * UNIT - chain.room as usize;
        if end == chain.end {
            return self.arena.get(at, last - at);
        }
        room(buf, chain.held as usize * UNIT, self.most_bytes());
        let mut sizes = SLICES.iter();
        while end != chain.end {
            let link = end as usize * UNIT - LINK;
            buf.extend_from_slice(self.arena.get(at, link - at));
            let next = self.arena.word(link);
            at = next as usize * UNIT;
            end = next + *sizes.next().unwrap_or(&SLICES[SLICES.len() - 1]) as u32;
        }
        buf.extend_from_slice(self.arena.get(at, last - at));
        buf
    }
}

/// What a posting adds to a builder's terms (`BuildTerms::step`).
pub(super) struct Step {
    pub(super) new: bool,
    pub(super) units: usize,
    pub(super) own: usize,
    pub(super) held: usize,
}

/// The bytes left for postings after a new term's name: two varints, and a byte or two a position.
fn room_for(row: u32, tf: u32, positions: bool) -> usize {
    (varint_len(row) + varint_len(tf) + if positions { 2 * tf.min(16) as usize } else { 0 }).max(LINK)
}

/// Bytes a varint of `v` takes.
fn varint_len(v: u32) -> usize {
    super::varint_len(v as u64)
}

/// One term's postings after another, each term's in the order of the segment's rows. Every array is
/// made at its size, the one before gone first.
pub(super) struct Ordered<'r> {
    /// The segment's row of each added one; None if they are the same.
    new_of: Option<&'r [u32]>,
    /// The bytes that a term's postings take at most.
    most: usize,
    pub(super) rows: Vec<u32>,
    pub(super) tfs: Vec<u32>,
    /// With positions, each posting's number as they were added; by that, where its positions end; and the
    /// positions, as added.
    numbers: Vec<u32>,
    ends: Vec<usize>,
    positions: Vec<u32>,
    /// The postings of a term in few rows, to be sorted: the row in the high half, and in the low one the
    /// tf or, with positions, the number.
    keys: Vec<u64>,
    /// Per row of the segment, for a term in many of them: its tf or, with positions, its number plus 1.
    by_row: Vec<u32>,
}

/// A term in more than one row in so many is put in order by row, which takes a look at all of them.
const MANY: usize = 16;

/// Empties `v` and gives it room for `n` items, of which no term has more than `most`. It grows in few
/// steps: the allocator keeps each size that is let go.
fn room<T>(v: &mut Vec<T>, n: usize, most: usize) {
    v.clear();
    if v.capacity() < n {
        *v = Vec::new();
        v.reserve_exact(most.min(4 * n).max(n));
    }
}

impl<'r> Ordered<'r> {
    /// For terms whose postings take up to `most` bytes.
    pub(super) fn new(new_of: Option<&'r [u32]>, most: usize) -> Ordered<'r> {
        Ordered { new_of, most, rows: Vec::new(), tfs: Vec::new(), numbers: Vec::new(), ends: Vec::new(), positions: Vec::new(), keys: Vec::new(), by_row: Vec::new() }
    }

    /// What it takes at most for terms whose postings take up to `bytes`, over `rows` rows: `plain` ones,
    /// ones with `positions`, or both.
    pub(super) fn heap(rows: usize, bytes: usize, plain: bool, positions: bool) -> usize {
        let by_row = taken(rows * 4) + taken(rows.div_ceil(MANY) * 8);
        // each array at its longest, which may be for another term than the others'
        let both = 2 * taken(Self::postings(bytes, !plain) * 4);
        let with = match Self::postings(bytes, true) {
            n if positions => taken(n * 4) + taken(n * 8) + taken(bytes * 4),
            _ => 0,
        };
        by_row + both + with
    }

    /// The most postings in `bytes`: one takes two at least, and one more a position.
    fn postings(bytes: usize, positions: bool) -> usize {
        bytes / if positions { 3 } else { 2 }
    }

    /// Reads a term's `bytes` (`BuildTerms::postings`), with positions if its field keeps them.
    pub(super) fn read(&mut self, bytes: &[u8], positions: bool) {
        let varints = bytes.iter().filter(|&&b| b < 0x80).count();
        let df = if positions { postings_in(bytes) } else { varints / 2 };
        let most = Self::postings(self.most, positions);
        room(&mut self.rows, df, most);
        room(&mut self.tfs, df, most);
        if positions {
            room(&mut self.positions, varints - 2 * df, self.most);
            room(&mut self.ends, df, most);
            room(&mut self.numbers, df, most);
        }
        let Some(new_of) = self.new_of else {
            self.each(bytes, positions, |o, row, tf| {
                o.rows.push(row);
                o.tfs.push(tf);
            });
            self.numbers.extend(0..if positions { df as u32 } else { 0 });
            return;
        };
        if df > new_of.len() / MANY {
            if self.by_row.is_empty() {
                self.by_row = vec![0; new_of.len()];
            }
            let mut n = 0;
            self.each(bytes, positions, |o, row, tf| {
                n += 1;
                o.by_row[new_of[row as usize] as usize] = if positions { n } else { tf };
            });
            for (row, x) in self.by_row.iter_mut().enumerate().filter(|x| *x.1 > 0) {
                let x = std::mem::take(x);
                self.rows.push(row as u32);
                if positions {
                    self.tfs.push(tf_at(&self.ends, x as usize - 1));
                    self.numbers.push(x - 1);
                } else {
                    self.tfs.push(x);
                }
            }
            return;
        }
        room(&mut self.keys, df, new_of.len() / MANY);
        self.each(bytes, positions, |o, row, tf| {
            let low = if positions { o.keys.len() as u32 } else { tf };
            o.keys.push(u64::from(new_of[row as usize]) << 32 | u64::from(low));
        });
        self.keys.sort_unstable();
        self.rows.extend(self.keys.iter().map(|&k| (k >> 32) as u32));
        match positions {
            true => {
                self.numbers.extend(self.keys.iter().map(|&k| k as u32));
                self.tfs.extend(self.numbers.iter().map(|&n| tf_at(&self.ends, n as usize)));
            }
            false => self.tfs.extend(self.keys.iter().map(|&k| k as u32)),
        }
    }

    /// Calls `f(row, tf)` with each posting of `bytes`, its positions, if any, after those before.
    #[inline(always)]
    fn each(&mut self, bytes: &[u8], positions: bool, mut f: impl FnMut(&mut Self, u32, u32)) {
        let (mut at, mut row) = (0, 0u32);
        while at < bytes.len() {
            row += super::get_varint(bytes, &mut at) as u32;
            let tf = super::get_varint(bytes, &mut at) as u32;
            if positions {
                let mut last = 0;
                for _ in 0..tf {
                    last += super::get_varint(bytes, &mut at) as u32;
                    self.positions.push(last);
                }
            }
            f(self, row, tf);
            if positions {
                self.ends.push(self.positions.len());
            }
        }
    }

    /// The positions of the `i`-th posting of `rows`, for a term read with them.
    #[inline]
    pub(super) fn positions(&self, i: usize) -> &[u32] {
        let n = self.numbers[i] as usize;
        &self.positions[if n == 0 { 0 } else { self.ends[n - 1] }..self.ends[n]]
    }
}

/// The tf of posting `n`, whose positions end at `ends[n]`.
#[inline]
fn tf_at(ends: &[usize], n: usize) -> u32 {
    (ends[n] - if n == 0 { 0 } else { ends[n - 1] }) as u32
}

/// How many postings `bytes` hold, which have positions.
fn postings_in(bytes: &[u8]) -> usize {
    let (mut at, mut n) = (0, 0);
    while at < bytes.len() {
        super::skip_varints(bytes, &mut at, 1);
        let tf = super::get_varint(bytes, &mut at) as usize;
        super::skip_varints(bytes, &mut at, tf);
        n += 1;
    }
    n
}

/// Where a term's next bytes go.
struct Tail<'a> {
    chain: &'a mut Chain,
    arena: &'a mut Arena,
    most: &'a mut u32,
}

impl Tail<'_> {
    #[inline]
    fn varint(&mut self, mut v: u32) -> io::Result<()> {
        while v >= 0x80 {
            self.byte(v as u8 | 0x80)?;
            v >>= 7;
        }
        self.byte(v as u8)
    }

    #[inline]
    fn byte(&mut self, b: u8) -> io::Result<()> {
        if self.chain.room == 0 {
            self.grow()?;
        }
        self.arena.set(self.chain.end as usize * UNIT - self.chain.room as usize, b);
        self.chain.room -= 1;
        Ok(())
    }

    /// The term's next slice: the last bytes of the full one move there, and its address takes their
    /// place.
    #[cold]
    #[inline(never)]
    fn grow(&mut self) -> io::Result<()> {
        let units = SLICES[(self.chain.more as usize).min(SLICES.len() - 1)];
        let next = self.arena.slice(units as usize, Reserve::Posting)?;
        let link = self.chain.end as usize * UNIT - LINK;
        let moved = self.arena.word(link);
        self.arena.get_mut(link, LINK).copy_from_slice(&next.to_le_bytes());
        self.arena.get_mut(next as usize * UNIT, LINK).copy_from_slice(&moved.to_le_bytes());
        self.chain.end = next + units as u32;
        self.chain.room = (units as usize * UNIT - LINK) as u16;
        self.chain.more = (self.chain.more + 1).min(SLICES.len() as u8);
        self.chain.held += units as u32;
        *self.most = self.chain.held.max(*self.most);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    /// The bytes `post` writes for these postings: (row, positions).
    fn bytes(postings: &[(u32, Vec<u32>)], positions: bool) -> Vec<u8> {
        let (mut out, mut last) = (Vec::new(), 0);
        for (row, at) in postings {
            super::super::put_varint(&mut out, u64::from(row - last));
            super::super::put_varint(&mut out, at.len() as u64);
            last = *row;
            if positions {
                at.iter().fold(0, |last, &p| {
                    super::super::put_varint(&mut out, u64::from(p - last));
                    p
                });
            }
        }
        out
    }

    /// Terms of all lengths, from one row to thousands, come back in the order of their names, each
    /// with its postings.
    #[test]
    fn terms_come_back() {
        let mut x = 7u64;
        let mut next = |n: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x % n
        };
        for positions in [false, true] {
            let mut terms = BuildTerms::default();
            let mut want: BTreeMap<Vec<u8>, Vec<(u32, Vec<u32>)>> = BTreeMap::new();
            for row in 0..6_000u32 {
                let mut names: Vec<Vec<u8>> = (0..1 + next(12)).map(|_| 3_000f64.powf(next(1000) as f64 / 1000.0) as u32).map(|w| format!("shared-{w}").into_bytes()).collect();
                names.push(vec![b'a'; next(20) as usize]);
                names.push(format!("{row}{}", "\0".repeat(next(3) as usize)).into_bytes());
                if row % 50 == 0 {
                    let long = [120, 127, 128, 129, 1_023, 1_024, 1_025, 40_000][next(8) as usize];
                    names.push(vec![b'l' + (row % 3) as u8; long]);
                }
                names.sort();
                names.dedup();
                for name in names {
                    let tf = if next(400) == 0 { 5_000 } else { 1 + next(3) as u32 };
                    let at: Vec<u32> = (0..tf).scan(0, |p, _| Some(std::mem::replace(p, *p + next(300) as u32))).collect();
                    terms.post(&name, row, tf, positions.then(|| at.iter().copied())).unwrap();
                    assert!(terms.contains(&name));
                    want.entry(name).or_default().push((row, at));
                }
            }
            assert!(!terms.contains(b"shared") && !terms.contains(b"shared-0") && !terms.contains(&[b'l'; 1_026]));
            assert_eq!(terms.len(), want.len());
            let mut buf = Vec::new();
            for (t, (name, postings)) in terms.sorted().into_iter().zip(&want) {
                assert!(terms.name(t as u32) == name, "{} for {}", terms.name(t as u32).escape_ascii(), name.escape_ascii());
                assert!(terms.postings(t as u32, &mut buf) == bytes(postings, positions), "{} in {} rows", name.escape_ascii(), postings.len());
            }
        }
    }

    /// Past what addresses reach it refuses, after it has said that it is nearly full.
    #[test]
    fn a_full_arena_refuses() {
        let mut terms = BuildTerms::default();
        terms.names.arena.most = 16 * (32 << 10);
        let (mut said, mut row) = (0, 0);
        let e = loop {
            said += terms.nearly_full() as u32;
            row += 1;
            if let Err(e) = terms.post(format!("term {row}").as_bytes(), row, 1, None::<std::iter::Empty<u32>>) {
                break e;
            }
        };
        assert!(matches!(crate::diagnostic(&e), Some(crate::Diagnostic::Refused { id: "builder-limit", .. })), "{e}");
        assert!(said > 1_000 && terms.bytes() <= 17 * (32 << 10) + (terms.len() + 1_024) * 44, "{said} terms after it said so, {} bytes", terms.bytes());
    }
}
