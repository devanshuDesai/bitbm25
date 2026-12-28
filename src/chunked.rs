//! What a builder holds its rows and terms in, and what that takes of the heap.

use std::collections::TryReserveError;
use std::ops::Index;

/// The most that rounding up to pages adds to a block that is mapped: some Linux kernels for processors
/// other than x86 have pages of 64 KiB, macOS has 16.
const PAGE: usize = if cfg!(all(target_os = "linux", not(any(target_arch = "x86_64", target_arch = "x86")))) { 64 << 10 } else { 16 << 10 };

/// The most the system's allocator takes for a block of `n` bytes. glibc puts a header of 8 bytes before
/// it and rounds up to 16, to 32 at least, or maps it in pages from 128 KiB on. It splits a freed block
/// that is too large, but for a rest of 16 bytes, which is no block and stays with this one. macOS rounds
/// up to a quarter of a power of two, to at least 512 bytes past 1,008 bytes, and past 32 KiB to 16 KiB
/// and a little more. Every block that a build's memory is made of is counted by this rule.
///
/// The rule is of new blocks on macOS, which keeps freed blocks past 32 KiB, and gives one again, whole,
/// to a request for as little as half its size, which nobody can know beforehand. To count each such
/// block double would halve what a build holds there.
pub(crate) const fn taken(n: usize) -> usize {
    if n == 0 {
        return 0;
    }
    if n > 32 << 10 {
        return n + n / 128 + if n > 120 << 10 { PAGE } else { 16 << 10 };
    }
    let quarter = if n > 64 { 1 << ((n - 1).ilog2() - 2) } else { 16 };
    let step = if n > 1_008 && quarter < 512 { 512 } else { quarter };
    let (mac, new) = (n.next_multiple_of(step), (n + 8).next_multiple_of(16));
    let glibc = if new > 32 { new } else { 32 } + 16;
    if mac > glibc { mac } else { glibc }
}

/// The heap of the block that a vector of `capacity` items grows into to hold `len`; 0 if it holds them.
pub(crate) fn list_growth(capacity: usize, len: usize, item: usize) -> usize {
    if len <= capacity { 0 } else { taken(len.max(2 * capacity).max(4) * item) }
}

/// A vector in blocks of 2^SHIFT items, which never moves them: growing takes one block more, not a
/// copy of everything beside the old one, and at most a block is unused. (The first block grows to its
/// size by doubling, so that a few items take little.)
///
/// It is small itself: the builder of a schema with thousands of columns may hold a single row.
pub(crate) struct Chunked<T, const SHIFT: u32> {
    first: Vec<T>,
    rest: Option<Box<Rest<T>>>,
}

/// The blocks after the first, and how many items there are in all.
struct Rest<T> {
    blocks: Vec<Vec<T>>,
    len: usize,
}

impl<T, const SHIFT: u32> Default for Chunked<T, SHIFT> {
    fn default() -> Self {
        Chunked { first: Vec::new(), rest: None }
    }
}

impl<T, const SHIFT: u32> Chunked<T, SHIFT> {
    pub(crate) const FULL: usize = 1 << SHIFT;
    const TAKEN: usize = taken(size_of::<T>() << SHIFT);
    const REST: usize = taken(size_of::<Rest<T>>());

    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.rest.as_ref().map_or(self.first.len(), |r| r.len)
    }

    /// The heap its blocks take.
    pub(crate) fn bytes(&self) -> usize {
        let rest = self.rest.as_ref().map_or(0, |r| Self::REST + r.blocks.len() * Self::TAKEN + taken(r.blocks.capacity() * size_of::<Vec<T>>()));
        taken(self.first.capacity() * size_of::<T>()) + rest
    }

    /// The first block's size once it has room for `want` items, or is full.
    fn first_size(want: usize) -> usize {
        want.next_power_of_two().clamp(Self::FULL.min(4), Self::FULL)
    }

    /// The items there is room for.
    #[inline]
    fn room(&self) -> usize {
        self.rest.as_ref().map_or(self.first.capacity(), |r| (r.blocks.len() + 1) << SHIFT)
    }

    /// The heap that `more` items take at most while they are added, beside `bytes`.
    #[inline]
    pub(crate) fn growth(&self, more: usize) -> usize {
        let want = self.len() + more;
        if want <= self.room() { 0 } else { self.growth_past(want) }
    }

    #[cold]
    fn growth_past(&self, want: usize) -> usize {
        let (has, to) = (self.first.capacity(), Self::first_size(want));
        // the last size it grows to, and the one before if that is new too
        let steps = [to, to / 2].map(|n| if has < n { taken(n * size_of::<T>()) } else { 0 });
        let blocks = want.div_ceil(Self::FULL) - 1;
        let (own, has, list) = self.rest.as_ref().map_or((Self::REST, 0, 0), |r| (0, r.blocks.len(), r.blocks.capacity()));
        let rest = if blocks > has { own + (blocks - has) * Self::TAKEN + list_growth(list, blocks, size_of::<Vec<T>>()) } else { 0 };
        steps[0] + steps[1] + rest
    }

    /// Room for `more` items, which are then pushed without allocating.
    pub(crate) fn reserve(&mut self, more: usize) -> Result<(), TryReserveError> {
        let len = self.len();
        let want = len + more;
        if self.first.capacity() < want.min(Self::FULL) {
            self.first.try_reserve_exact(Self::first_size(want) - self.first.len())?;
        }
        while self.room() < want {
            let mut block = Vec::new();
            block.try_reserve_exact(Self::FULL)?;
            let rest = self.rest.get_or_insert_with(|| Box::new(Rest { blocks: Vec::new(), len }));
            rest.blocks.try_reserve(1)?;
            rest.blocks.push(block);
        }
        Ok(())
    }

    /// The block that item `i` is in.
    #[inline]
    fn block(&self, i: usize) -> &Vec<T> {
        match (i >> SHIFT, &self.rest) {
            (0, _) | (_, None) => &self.first,
            (n, Some(r)) => &r.blocks[n - 1],
        }
    }

    #[inline]
    fn block_mut(&mut self, i: usize) -> &mut Vec<T> {
        match (i >> SHIFT, &mut self.rest) {
            (0, _) | (_, None) => &mut self.first,
            (n, Some(r)) => &mut r.blocks[n - 1],
        }
    }

    #[inline]
    pub(crate) fn push(&mut self, x: T) {
        if self.rest.is_none() && self.first.len() < self.first.capacity() {
            return self.first.push(x);
        }
        if self.growth(1) > 0 {
            self.reserve(1).expect("memory for a builder's rows and terms");
        }
        let at = self.len();
        self.block_mut(at).push(x);
        self.set_len(at + 1);
    }

    fn set_len(&mut self, len: usize) {
        if let Some(r) = &mut self.rest {
            r.len = len;
        }
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = &T> {
        self.first.iter().chain(self.rest.iter().flat_map(|r| r.blocks.iter().flatten()))
    }

    /// The items from the `i`-th to its block's last.
    #[inline]
    pub(crate) fn block_from(&self, i: usize) -> &[T] {
        &self.block(i)[i & (Self::FULL - 1)..]
    }

    #[inline]
    pub(crate) fn block_from_mut(&mut self, i: usize) -> &mut [T] {
        &mut self.block_mut(i)[i & (Self::FULL - 1)..]
    }
}

impl<const SHIFT: u32> Chunked<u8, SHIFT> {
    /// Adds `n` zeros in one block, `n` at most its size: where they start. What is left of the last block,
    /// if they don't fit there, stays unused.
    #[inline]
    pub(crate) fn extend(&mut self, n: usize) -> Result<usize, TryReserveError> {
        let len = self.len();
        let left = Self::FULL - (len & (Self::FULL - 1));
        let skip = if n > left { left } else { 0 };
        if self.growth(skip + n) > 0 {
            self.reserve((skip + n).max(Self::FULL.min(32)))?;
        }
        if skip > 0 {
            self.block_mut(len).resize(Self::FULL, 0);
        }
        let at = len + skip;
        let block = self.block_mut(at);
        block.resize(block.len() + n, 0);
        self.set_len(at + n);
        Ok(at)
    }
}

impl<T, const SHIFT: u32> Index<usize> for Chunked<T, SHIFT> {
    type Output = T;
    #[inline]
    fn index(&self, i: usize) -> &T {
        &self.block(i)[i & (Self::FULL - 1)]
    }
}

impl<T, const SHIFT: u32> std::ops::IndexMut<usize> for Chunked<T, SHIFT> {
    #[inline]
    fn index_mut(&mut self, i: usize) -> &mut T {
        &mut self.block_mut(i)[i & (Self::FULL - 1)]
    }
}

/// A set of row numbers, which takes nothing while it is empty: most columns have no NULL.
#[derive(Default)]
pub(crate) struct Bits(Option<Box<Chunked<u64, 6>>>);

impl Bits {
    pub(crate) fn insert(&mut self, i: usize) {
        let words = self.0.get_or_insert_default();
        while words.len() <= i / 64 {
            words.push(0);
        }
        words[i / 64] |= 1 << (i % 64);
    }

    #[inline]
    pub(crate) fn has(&self, i: usize) -> bool {
        self.0.as_ref().is_some_and(|words| i / 64 < words.len() && words[i / 64] >> (i % 64) & 1 == 1)
    }

    pub(crate) fn len(&self) -> usize {
        self.0.iter().flat_map(|words| words.iter()).map(|w| w.count_ones() as usize).sum()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_none()
    }

    const OWN: usize = taken(size_of::<Chunked<u64, 6>>());

    pub(crate) fn bytes(&self) -> usize {
        self.0.as_ref().map_or(0, |words| Self::OWN + words.bytes())
    }

    /// The heap that adding numbers up to `i` takes at most, beside `bytes`.
    #[inline]
    pub(crate) fn growth(&self, i: usize) -> usize {
        match &self.0 {
            Some(words) => words.growth((i / 64 + 1).saturating_sub(words.len())),
            None => Self::OWN + Chunked::<u64, 6>::default().growth(i / 64 + 1),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// It holds what is pushed, reserved for or not, and never has more than a block to spare.
    #[test]
    fn holds_what_is_pushed() {
        let mut c: Chunked<u32, 4> = Chunked::default();
        for i in 0..100u32 {
            let more = if i % 7 == 0 { i as usize % 40 } else { 1 };
            let most = c.bytes() + c.growth(more.max(1));
            if i % 7 == 0 {
                c.reserve(more).unwrap();
            }
            c.push(i * 3);
            assert_eq!((c.len(), c[i as usize]), (i as usize + 1, i * 3));
            assert!(c.bytes() <= most, "{} bytes for {}, not {most}", c.bytes(), c.len());
            assert!(c.bytes() <= (c.len() + 40).div_ceil(16) * taken(64) + taken(24 * 16), "{} bytes for {}", c.bytes(), c.len());
        }
        c[17] = 1;
        assert!(c.iter().enumerate().all(|(i, &x)| x == if i == 17 { 1 } else { i as u32 * 3 }));
        let mut few: Chunked<u64, 10> = Chunked::default();
        assert_eq!(few.bytes(), 0);
        few.push(1);
        assert!(few.bytes() <= 64, "one item takes {} bytes", few.bytes());
        // bytes that stay together, the ones skipped for that unused
        let mut runs: Chunked<u8, 6> = Chunked::default();
        let mut at = Vec::new();
        for (i, n) in [5usize, 40, 30, 64, 1, 63, 2].into_iter().enumerate() {
            let most = runs.bytes() + runs.growth(n + 64);
            at.push(runs.extend(n).unwrap());
            assert!(runs.bytes() <= most && runs.block_from(at[i])[..n].iter().all(|&b| b == 0));
            runs.block_from_mut(at[i])[..n].fill(i as u8 + 1);
        }
        assert_eq!(at, [0, 5, 64, 128, 192, 193, 256]);
        assert!((runs.block_from(5)[39], runs.block_from(64)[29], runs.block_from(193)[62]) == (2, 3, 6) && runs[45] == 0);
    }

    /// What the system's allocator took for a block.
    #[cfg(any(target_os = "macos", all(target_os = "linux", target_env = "gnu")))]
    fn took(v: &Vec<u8>) -> usize {
        extern "C" {
            #[cfg_attr(target_os = "macos", link_name = "malloc_size")]
            #[cfg_attr(target_os = "linux", link_name = "malloc_usable_size")]
            fn usable(p: *const std::ffi::c_void) -> usize;
        }
        // SAFETY: a live block of the system's allocator.
        (unsafe { usable(v.as_ptr().cast()) }) + if cfg!(target_os = "linux") { 8 } else { 0 }
    }

    /// The rule holds for the allocator under the tests.
    #[test]
    #[cfg(any(target_os = "macos", all(target_os = "linux", target_env = "gnu")))]
    fn the_allocator_takes_no_more() {
        let mut n = 1;
        while n < 100 << 20 {
            let got = took(&Vec::with_capacity(n));
            // (what the other tests of this process freed is given again)
            let again = if cfg!(target_os = "macos") && n > 32 << 10 { 2 } else { 1 };
            assert!(got <= again * taken(n), "{n} bytes take {got}, the rule says {}", taken(n));
            n += 1 + if n > 40_000 { n / 97 } else { 0 };
        }
        assert_eq!([taken(0), taken(8), taken(32 << 10)], [0, 48, (32 << 10) + 32]);
    }

    /// The rule holds for a freed block that is 16 bytes too large, which glibc cannot split.
    #[test]
    #[cfg(any(target_os = "macos", all(target_os = "linux", target_env = "gnu")))]
    fn a_freed_block_takes_no_more() {
        // blocks in use between the freed ones, so that those do not become one
        let mut used = Vec::new();
        // (where macOS rounds up by nothing, so that its part of the rule does not hide the 16 bytes)
        for n in [256, 512, 1_024, 2_048, 4_096, 8_192] {
            let mut freed: Vec<Vec<u8>> = Vec::with_capacity(64);
            for _ in 0..64 {
                freed.push(Vec::with_capacity(n + 16));
                used.push(Vec::<u8>::with_capacity(24));
            }
            drop(std::hint::black_box(freed));
            let again: Vec<Vec<u8>> = (0..64).map(|_| Vec::with_capacity(n)).collect();
            let got = again.iter().map(took).max().unwrap();
            assert!(got <= taken(n), "{n} bytes take {got}, the rule says {}", taken(n));
        }
    }
}
