//! Distinct names (terms, keywords) in the order they first came, each with a record of its user's, in
//! a few large blocks.
//!
//! A name is found through a table of numbers. Its bytes are in a slice of an arena, at whose end the
//! user may have room for bytes of its own, and more slices after it.

use std::io;

use crate::analyzed::{self, out_of_memory, Reserve};
use crate::chunked::{list_growth, taken, Chunked};

/// What slices are made of and addresses count, in bytes.
pub(crate) const UNIT: usize = 8;
/// The bytes that u32 addresses reach: 32 GiB.
const MOST: usize = (1 << 32) * UNIT;
/// The longest name in the arena: a longer one has an allocation of its own.
pub(crate) const LONG: usize = 1 << 10;
/// The most units in a slice: a name's with what its user has after it, or one of its user's own.
pub(crate) const WIDEST: usize = 160;

/// Slices of blocks of 32 KiB, none of which spans two.
pub(crate) struct Arena {
    bytes: Chunked<u8, 15>,
    /// The bytes it may have: `MOST`, but for a test.
    pub(crate) most: usize,
}

impl Arena {
    /// The heap that slices of `units` in all take at most, however they are cut, beside what it has.
    /// `usize::MAX` if they may leave it nearly full.
    fn growth(&self, units: usize) -> usize {
        // what a block has left when the next slice doesn't fit is less than one
        let blocks = 1 + units / (Chunked::<u8, 15>::FULL / UNIT - WIDEST);
        let more = (units + blocks * WIDEST) * UNIT;
        match units {
            0 => 0,
            _ if self.bytes.len() + more > self.nearly() => usize::MAX,
            _ => self.bytes.growth(more),
        }
    }

    /// The bytes past which it is nearly full.
    fn nearly(&self) -> usize {
        self.most / 8 * 7
    }

    /// The address of a new slice of `units`, its bytes 0.
    #[inline]
    pub(crate) fn slice(&mut self, units: usize, site: Reserve) -> io::Result<u32> {
        debug_assert!(units <= WIDEST);
        if self.bytes.len() + 2 * WIDEST * UNIT > self.most {
            return Err(crate::refuse("builder-limit", "a segment's terms and postings, and each column's keywords, take at most 32 GiB while it is built: split its rows over more segments"));
        }
        let at = self.bytes.extend(units * UNIT).map_err(|_| out_of_memory(site))?;
        Ok((at / UNIT) as u32)
    }

    /// The `n` bytes at `at`, which are one slice's.
    #[inline]
    pub(crate) fn get(&self, at: usize, n: usize) -> &[u8] {
        &self.bytes.block_from(at)[..n]
    }

    #[inline]
    pub(crate) fn get_mut(&mut self, at: usize, n: usize) -> &mut [u8] {
        &mut self.bytes.block_from_mut(at)[..n]
    }

    #[inline]
    pub(crate) fn set(&mut self, at: usize, b: u8) {
        self.bytes[at] = b;
    }

    pub(crate) fn word(&self, at: usize) -> u32 {
        u32::from_le_bytes(self.get(at, 4).try_into().expect("four bytes"))
    }
}

/// The units of a slice that starts with a name of `len` bytes, `room` after it; and the bytes that such
/// a name takes on its own.
pub(crate) fn slice_of(len: usize, room: usize) -> (usize, usize) {
    match len {
        0..=LONG => ((2 + len + room).div_ceil(UNIT), 0),
        _ => ((14 + room).div_ceil(UNIT), taken(len)),
    }
}

/// The most names without a table.
const FEW: usize = 8;

/// The table's slots for `names`: no more than hashes tell apart.
fn slots_for(names: usize) -> usize {
    if names <= FEW { 0 } else { (2 * names).next_power_of_two().min(1 << 32) }
}

/// A name's place, and what its user keeps of it.
#[derive(Clone, Copy)]
struct Record<R> {
    hash: u32,
    first: u32,
    of: R,
}

/// Names, each with an `R`.
pub(crate) struct Names<R> {
    pub(crate) arena: Arena,
    records: Chunked<Record<R>, 10>,
    /// Each name's number plus 1, at its hash's top bits or after; 0: empty. At most half are used, up to 2^31 names. None
    /// for up to `FEW` names, whose records are looked through.
    slots: Vec<u32>,
    /// The multiplier of the hashes (`analyzed::hash`), odd; 0 until there is a name.
    seed: u64,
    /// Names longer than `LONG`; the slice of such a name holds its place here.
    long: Vec<Box<[u8]>>,
    long_bytes: usize,
    longest: usize,
}

impl<R> Default for Names<R> {
    fn default() -> Self {
        Names { arena: Arena { bytes: Chunked::default(), most: MOST }, records: Chunked::default(), slots: Vec::new(), seed: 0, long: Vec::new(), long_bytes: 0, longest: 0 }
    }
}

impl<R: Copy> Names<R> {
    pub(crate) fn len(&self) -> usize {
        self.records.len()
    }

    /// The heap it holds.
    pub(crate) fn bytes(&self) -> usize {
        self.arena.bytes.bytes() + self.records.bytes() + self.table() + self.long_bytes + taken(self.long.capacity() * size_of::<Box<[u8]>>())
    }

    fn table(&self) -> usize {
        taken(self.slots.capacity() * 4)
    }

    /// The heap that `new` names more take at most while they are added, beside `bytes`: in slices of
    /// `units` in all, `long` bytes of them in allocations of their own.
    pub(crate) fn growth(&self, new: usize, units: usize, long: usize) -> usize {
        let names = if new == 0 {
            0
        } else {
            // the old table goes before the new one is made
            let table = taken(slots_for(self.len() + new) * 4).saturating_sub(self.table());
            self.records.growth(new) + table
        };
        let own = if long > 0 { long + list_growth(self.long.capacity(), self.long.len() + new, size_of::<Box<[u8]>>()) } else { 0 };
        self.arena.growth(units).saturating_add(names + own)
    }

    /// What `sorted` and a number for each name take at most, less the table, which goes first.
    pub(crate) fn sorting(&self, names: usize) -> usize {
        taken(names * 16).saturating_sub(self.table())
    }

    /// Whether another row may take it past what its addresses reach. (A row's names and postings are
    /// far under 4 GiB: its texts are at most 1 GiB, and it has fewer than 2^32 terms.)
    pub(crate) fn nearly_full(&self) -> bool {
        self.arena.bytes.len() > self.arena.nearly()
    }

    /// The length of the longest.
    pub(crate) fn longest(&self) -> usize {
        self.longest
    }

    fn hash(&self, name: &[u8]) -> u32 {
        (analyzed::hash(name, analyzed::key(name).0, self.seed) >> 32) as u32
    }

    /// The place in `slots` that a name of this hash is at, or the ones after it.
    #[inline]
    fn home(&self, hash: u32) -> usize {
        (hash >> (32 - self.slots.len().trailing_zeros())) as usize
    }

    #[inline]
    fn find(&self, name: &[u8], hash: u32) -> Option<u32> {
        if self.slots.is_empty() {
            return self.records.iter().position(|r| r.hash == hash && self.at(r.first).0 == name).map(|n| n as u32);
        }
        let mut s = self.home(hash);
        loop {
            let n = self.slots[s].checked_sub(1)?;
            let r = &self.records[n as usize];
            if r.hash == hash && self.at(r.first).0 == name {
                return Some(n);
            }
            s = (s + 1) & (self.slots.len() - 1);
        }
    }

    pub(crate) fn contains(&self, name: &[u8]) -> bool {
        self.number_of(name).is_some()
    }

    pub(crate) fn number_of(&self, name: &[u8]) -> Option<u32> {
        self.find(name, self.hash(name))
    }

    /// Room in the table and among the records for `more` names. If it fails there may be no table
    /// left: the names can't be used again.
    pub(crate) fn reserve(&mut self, more: usize) -> io::Result<()> {
        let oom = |_| out_of_memory(Reserve::Map);
        analyzed::reservation(Reserve::Map)?;
        self.records.reserve(more).map_err(oom)?;
        if self.seed == 0 {
            use std::hash::BuildHasher;
            self.seed = std::hash::RandomState::new().hash_one(0x6734_u64) | 1;
        }
        let n = slots_for(self.records.len() + more);
        if n <= self.slots.len() {
            return Ok(());
        }
        // the old table goes before there is a new one: the records have what fills it
        self.slots = Vec::new();
        self.slots.try_reserve_exact(n).map_err(oom)?;
        self.slots.resize(n, 0);
        for n in 0..self.records.len() {
            self.enter(n as u32);
        }
        Ok(())
    }

    /// Puts name `n`, which isn't in it, in the table.
    fn enter(&mut self, n: u32) {
        if self.slots.is_empty() {
            return;
        }
        let mut s = self.home(self.records[n as usize].hash);
        while self.slots[s] != 0 {
            s = (s + 1) & (self.slots.len() - 1);
        }
        self.slots[s] = n + 1;
    }

    /// The number of `name`, which is added if it is new: with `room` bytes after it in its slice, and
    /// with what `of` makes of the slice's address and units and of the bytes that the name takes there.
    #[inline]
    pub(crate) fn number(&mut self, name: &[u8], room: impl FnOnce() -> usize, of: impl FnOnce(u32, usize, usize) -> R) -> io::Result<u32> {
        if self.seed == 0 || self.len() >= FEW && 2 * (self.len() + 1) > self.slots.len() {
            self.reserve(1)?; // (before the hash: it may draw the seed)
        }
        let hash = self.hash(name);
        match self.find(name, hash) {
            Some(n) => Ok(n),
            None => self.insert(name, hash, room(), of),
        }
    }

    fn insert(&mut self, name: &[u8], hash: u32, room: usize, of: impl FnOnce(u32, usize, usize) -> R) -> io::Result<u32> {
        analyzed::reservation(Reserve::Key)?;
        self.longest = self.longest.max(name.len());
        let (mut head, mut n, mut len) = ([0u8; 14], 0, name.len());
        while len >= 0x80 {
            head[n] = len as u8 | 0x80;
            (n, len) = (n + 1, len >> 7);
        }
        head[n] = len as u8;
        n += 1;
        let mut held = name;
        if name.len() > LONG {
            let oom = |_| out_of_memory(Reserve::Key);
            let mut own = Vec::new();
            own.try_reserve_exact(name.len()).map_err(oom)?;
            own.extend_from_slice(name);
            self.long.try_reserve(1).map_err(oom)?;
            head[n..n + 4].copy_from_slice(&(self.long.len() as u32).to_le_bytes());
            self.long.push(own.into_boxed_slice());
            self.long_bytes += taken(name.len());
            (n, held) = (n + 4, &[]);
        }
        let used = n + held.len();
        let units = (used + room).div_ceil(UNIT);
        let first = self.arena.slice(units, Reserve::Key)?;
        let slice = self.arena.get_mut(first as usize * UNIT, used);
        slice[..n].copy_from_slice(&head[..n]);
        slice[n..].copy_from_slice(held);
        let number = self.records.len() as u32;
        self.records.push(Record { hash, first, of: of(first, units, used) });
        self.enter(number);
        Ok(number)
    }

    /// The name whose slice is at `first`, and where the slice goes on after it, in bytes.
    #[inline]
    fn at(&self, first: u32) -> (&[u8], usize) {
        let at = first as usize * UNIT;
        let slice = self.arena.bytes.block_from(at);
        let (n, len) = match slice[0] {
            b if b < 0x80 => (1, b as usize),
            b => (2, (b & 0x7f) as usize | (slice[1] as usize) << 7),
        };
        if len <= LONG {
            return (&slice[n..n + len], at + n + len);
        }
        let n = slice.iter().take_while(|&&b| b >= 0x80).count() + 1;
        (&self.long[self.arena.word(at + n) as usize], at + n + 4)
    }

    pub(crate) fn name(&self, n: u32) -> &[u8] {
        self.at(self.records[n as usize].first).0
    }

    /// Where name `n`'s slice starts and where it goes on after the name, in units and in bytes, and
    /// what its user keeps of it.
    pub(crate) fn record(&self, n: u32) -> (u32, usize, &R) {
        let r = &self.records[n as usize];
        (r.first, self.at(r.first).1, &r.of)
    }

    /// What its user keeps of name `n`, and the arena.
    #[inline]
    pub(crate) fn of_mut(&mut self, n: u32) -> (&mut R, &mut Arena) {
        (&mut self.records[n as usize].of, &mut self.arena)
    }

    /// The names' numbers, in the low 32 bits, in the order of their bytes. It takes the table's place:
    /// no name is looked up or added after it.
    pub(crate) fn sorted(&mut self) -> Vec<u128> {
        self.slots = Vec::new();
        let mut order: Vec<u128> = Vec::with_capacity(self.len());
        order.extend(self.records.iter().enumerate().map(|(n, r)| {
            let (key, len) = analyzed::key(self.at(r.first).0);
            analyzed::place(key, len, n as u32)
        }));
        analyzed::sort_terms(&mut order, |n| self.name(n));
        order
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A hash has 32 bits to find a place with.
    #[test]
    fn a_table_has_a_place_for_each_hash_at_most() {
        assert_eq!([0, 8, 9, 1 << 30, 1 << 31, (1 << 31) + 1, u32::MAX as usize].map(slots_for), [0, 0, 32, 1 << 31, 1 << 32, 1 << 32, 1 << 32]);
    }
}
