//! The two orderings of a prepared merge, as tournaments: `Walk`, which inputs hold the next output
//! key, and `Least`, which run holds a term's next row. Pure code with no use of the rest of the
//! crate, so that `bench/merge_walk.rs` times it alone, against the scans and heaps it replaced.

use std::cmp::Ordering;
use std::collections::TryReserveError;

/// An input's next output key: `term`, after a zero field number if `pre` (a one-field input's keys
/// in a merge into several fields).
#[derive(Clone, Copy)]
pub(crate) struct Key<'a> {
    /// The key's first 7 bytes, zeros past its end, then its length up to 8, as one big-endian
    /// integer: codes order as their keys do, and equal codes are equal keys unless `LONG`.
    pub(crate) code: u64,
    pub(crate) pre: bool,
    pub(crate) term: &'a [u8],
}

/// The code of an input with no key left: after every key's.
const END: u64 = u64::MAX;
/// The low byte of the codes of keys of 8 bytes or more, which may be equal for different keys.
const LONG: u64 = 8;
/// The most a walk does between two ticks: bytes of two long keys compared, or, in a walk of more
/// inputs than this, keys read, nodes played or holders collected.
const PIECE: usize = 1 << 16;

impl<'a> Key<'a> {
    #[inline]
    pub(crate) fn new(pre: bool, term: &'a [u8]) -> Key<'a> {
        let n = term.len();
        let first = if let Some(b) = term.first_chunk::<8>() {
            u64::from_be_bytes(*b)
        } else if let (Some(a), Some(b)) = (term.first_chunk::<4>(), term.last_chunk::<4>()) {
            (u32::from_be_bytes(*a) as u64) << 32 | (u32::from_be_bytes(*b) as u64) << (64 - 8 * n)
        } else {
            term.iter().fold(0, |c, &b| c << 8 | b as u64).checked_shl(64 - 8 * n as u32).unwrap_or(0)
        };
        let field = 2 * pre as usize;
        Key { code: first >> (8 * field) & !0xff | LONG.min((field + n) as u64), pre, term }
    }

    /// What follows the 7 bytes the code holds of a `LONG` key: a byte at least, so memcmp is never
    /// asked to compare no bytes, which can take it 52 ns (`bench/merge_walk.rs empty`).
    #[inline]
    fn rest(self) -> &'a [u8] {
        &self.term[7 - 2 * self.pre as usize..]
    }
}

/// Orders the rests of two `LONG` keys of one code. `tick` is told of the bytes first, a piece at a
/// time; None once it says stop.
#[inline]
fn cmp_rests(mut a: &[u8], mut b: &[u8], tick: &mut impl FnMut(usize) -> bool) -> Option<Ordering> {
    loop {
        let n = a.len().min(b.len()).min(PIECE);
        if tick(n) {
            return None;
        }
        #[cfg(feature = "oracle")]
        crate::oracle::key_bytes(n);
        if n < PIECE {
            return Some(a.cmp(b));
        }
        let (x, y);
        ((x, a), (y, b)) = (a.split_at(n), b.split_at(n));
        let o = x.cmp(y);
        if o.is_ne() || a.is_empty() || b.is_empty() {
            return Some(o.then(a.len().cmp(&b.len())));
        }
    }
}

/// Tests only: a key read, a node played or a holder collected, for what a walk does between ticks.
#[cfg(test)]
fn done() {
    tests::DONE.with(|d| d.set(d.get() + 1));
}

/// Both halves of a node hold its winner's key.
const BOTH: u32 = 1;
/// More than one input under a node holds its winner's key.
const TIED: u32 = 2;

/// Which inputs hold the least key left, for a walk over the inputs' merged terms: a tournament of
/// the inputs' next keys that keeps its ties. A term's holders are read off the tree without a
/// comparison, in input order, and take their next keys together: one comparison for each node
/// above them, at most `min(k log2 n, n)` for a term `k` of `n` inputs hold (`n` rounded up to a
/// power of two), nearly all of two integers. So neither shape of vocabulary is a bad case: not one
/// the inputs share, where a heap sinks each of `n` equal keys from its root, nor one they don't,
/// where a scan compares every input's key for each term. Inputs that stay where they are aren't
/// compared with each other again.
///
/// `tick` is told of the bytes of long keys, and in a walk of more than `PIECE` inputs of the rest
/// of its work too, at most a piece at a time; the caller tells its own of the holders it reads. A
/// walk whose `tick` says stop returns None and is over.
pub(crate) struct Walk {
    /// Each input's next key's code; a power of two of them, `END` past the inputs.
    codes: Vec<u64>,
    /// A node's winner (the first input under it with the least key) `<< 2`, with `TIED` and
    /// `BOTH`; node `i`'s halves are `2 * i` and `2 * i + 1`, the root 1, the leaves the last half.
    nodes: Vec<u32>,
    holders: Vec<u32>,
}

impl Walk {
    /// The most inputs of a walk: a node keeps an input's number beside its two flags in a u32.
    pub(crate) const MOST: usize = 1 << 30;

    /// What `new(n)` allocates.
    pub(crate) fn bytes(n: usize) -> u64 {
        (16 * n.next_power_of_two() + 4 * n) as u64
    }

    /// A walk over `n` inputs, at most `MOST` (`Merge::new` refuses more), for `reset` to start.
    pub(crate) fn new(n: usize) -> Result<Walk, TryReserveError> {
        debug_assert!(n <= Walk::MOST);
        let size = n.next_power_of_two();
        let mut w = Walk { codes: Vec::new(), nodes: Vec::new(), holders: Vec::new() };
        w.codes.try_reserve_exact(size)?;
        w.nodes.try_reserve_exact(2 * size)?;
        w.holders.try_reserve_exact(n)?;
        w.codes.resize(size, END);
        w.nodes.resize(size, 0);
        w.nodes.extend((0..size as u32).map(|k| k << 2));
        Ok(w)
    }

    /// Starts over: `key(k)` is input `k`'s first key, None if it has none.
    pub(crate) fn reset<'a>(&mut self, n: usize, key: impl Fn(usize) -> Option<Key<'a>>, mut tick: impl FnMut(usize) -> bool) -> Option<()> {
        for k in 0..n {
            if k % PIECE == 0 && tick(PIECE.min(n - k)) {
                return None;
            }
            self.codes[k] = key(k).map_or(END, |key| key.code);
            #[cfg(test)]
            done();
        }
        for node in (1..self.codes.len()).rev() {
            if node % PIECE == 0 && tick(PIECE) {
                return None;
            }
            self.play(node, &key, &mut tick)?;
        }
        match self.codes.len() > PIECE {
            true => self.gather::<true>(&mut tick),
            false => self.gather::<false>(&mut tick),
        }
    }

    /// The inputs that hold the least key left, ascending; empty once every input has ended.
    pub(crate) fn holders(&self) -> &[u32] {
        &self.holders
    }

    /// Every holder has moved on: `key(k)` is now input `k`'s next key, None if it has ended.
    pub(crate) fn advance<'a>(&mut self, key: impl Fn(usize) -> Option<Key<'a>>, mut tick: impl FnMut(usize) -> bool) -> Option<()> {
        match self.codes.len() > PIECE {
            true => self.advance_in::<true>(&key, &mut tick),
            false => self.advance_in::<false>(&key, &mut tick),
        }
    }

    /// `advance`, telling `tick` of all its work if the walk is `LARGE`: any other's is a piece or
    /// so a term, and isn't slowed by asking.
    #[inline]
    fn advance_in<'a, const LARGE: bool>(&mut self, key: &impl Fn(usize) -> Option<Key<'a>>, tick: &mut impl FnMut(usize) -> bool) -> Option<()> {
        let size = self.codes.len() as u32;
        for i in 0..self.holders.len() {
            if LARGE && i % PIECE == 0 && tick(PIECE.min(self.holders.len() - i)) {
                return None;
            }
            let k = self.holders[i];
            self.codes[k as usize] = key(k as usize).map_or(END, |key| key.code);
            self.holders[i] = size + k; // its leaf
            #[cfg(test)]
            done();
        }
        // each node above those leaves once, a level at a time, the level's nodes in the holders'
        // place: they ascend as the leaves do, so the two halves of a node stand side by side
        let mut level = self.holders.len();
        while level > 0 && self.holders[0] > 1 {
            let (mut above, mut last) = (0, 0);
            for i in 0..level {
                if LARGE && i % PIECE == 0 && tick(PIECE.min(level - i)) {
                    return None;
                }
                let node = self.holders[i] / 2;
                if node != last {
                    self.play(node as usize, key, tick)?;
                    self.holders[above] = node;
                    (above, last) = (above + 1, node);
                }
            }
            level = above;
        }
        self.gather::<LARGE>(tick)
    }

    // out of line, it took a walk over long keys 40% longer, each of its keys made again
    #[inline(always)]
    fn play<'a>(&mut self, node: usize, key: &impl Fn(usize) -> Option<Key<'a>>, tick: &mut impl FnMut(usize) -> bool) -> Option<()> {
        #[cfg(feature = "oracle")]
        crate::oracle::key_compared();
        #[cfg(test)]
        done();
        let (l, r) = (self.nodes[2 * node], self.nodes[2 * node + 1]);
        let (a, b) = (self.codes[(l >> 2) as usize], self.codes[(r >> 2) as usize]);
        self.nodes[node] = if a != b {
            // the lesser by a mask: which half wins is as good as random, so a branch on it mispredicts
            (r ^ (l ^ r) & u32::from(a < b).wrapping_neg()) & !BOTH
        } else {
            // only a key has this code: not an input that ended, nor a leaf past the inputs
            let rest = |w: u32| key((w >> 2) as usize).expect("a LONG code is a key's").rest();
            match if a & 0xff == LONG { cmp_rests(rest(l), rest(r), tick)? } else { Ordering::Equal } {
                Ordering::Less => l & !BOTH,
                Ordering::Greater => r & !BOTH,
                Ordering::Equal => l | BOTH | TIED,
            }
        };
        Some(())
    }

    fn gather<const LARGE: bool>(&mut self, tick: &mut impl FnMut(usize) -> bool) -> Option<()> {
        self.holders.clear();
        match self.codes[(self.nodes[1] >> 2) as usize] {
            END => Some(()),
            _ => self.gather_under::<LARGE>(1, tick),
        }
    }

    fn gather_under<const LARGE: bool>(&mut self, node: usize, tick: &mut impl FnMut(usize) -> bool) -> Option<()> {
        let w = self.nodes[node];
        if w & TIED == 0 {
            self.holders.push(w >> 2);
            #[cfg(test)]
            done();
        } else {
            // a node with a piece of inputs under it: every holder but a lone one is under one such
            if LARGE && self.codes.len() >> node.ilog2() == PIECE && tick(PIECE) {
                return None;
            }
            if w & BOTH != 0 {
                self.gather_under::<LARGE>(2 * node, tick)?;
                self.gather_under::<LARGE>(2 * node + 1, tick)?;
            } else {
                // the half the winner is in, whose winner it is too
                let left = self.nodes[2 * node];
                self.gather_under::<LARGE>(2 * node + usize::from(left >> 2 != w >> 2), tick)?;
            }
        }
        Some(())
    }
}

/// The least of some integers that change one at a time: a tournament whose minima are taken
/// without a branch. The integers are different, or equal ones are interchangeable.
pub(crate) struct Least(Vec<u64>);

impl Least {
    /// What `new(n)` allocates.
    pub(crate) fn bytes(n: usize) -> u64 {
        16 * n as u64
    }

    /// For at most `n` integers.
    pub(crate) fn new(n: usize) -> Result<Least, TryReserveError> {
        let mut nodes = Vec::new();
        nodes.try_reserve_exact(2 * n)?;
        Ok(Least(nodes))
    }

    /// Starts over with `keys`, at least one.
    pub(crate) fn reset(&mut self, keys: impl ExactSizeIterator<Item = u64>) {
        let (nodes, n) = (&mut self.0, keys.len());
        nodes.clear();
        nodes.resize(n, u64::MAX);
        nodes.extend(keys);
        for i in (1..n).rev() {
            nodes[i] = nodes[2 * i].min(nodes[2 * i + 1]);
        }
    }

    #[inline]
    pub(crate) fn get(&self) -> u64 {
        self.0[1]
    }

    /// The `i`-th integer is now `key`.
    #[inline]
    pub(crate) fn set(&mut self, i: usize, mut key: u64) {
        let nodes = &mut self.0[..];
        let mut at = nodes.len() / 2 + i;
        nodes[at] = key;
        while at > 1 {
            key = key.min(nodes[at ^ 1]);
            at /= 2;
            nodes[at] = key;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    thread_local! {
        pub(super) static DONE: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    /// What a walk may tell: something, and at most a piece.
    fn told(n: usize) -> bool {
        assert!((1..=PIECE).contains(&n), "told of {n}");
        false
    }

    type Inputs = [(bool, Vec<Vec<u8>>)];

    /// Walks `inputs` (each ascending, with whether its keys take the field) to the end: each output
    /// key's bytes with the inputs that hold it.
    fn walked(inputs: &Inputs) -> Vec<(Vec<u8>, Vec<u32>)> {
        let mut at = vec![0; inputs.len()];
        let mut out = Vec::new();
        let mut walk = Walk::new(inputs.len()).unwrap();
        let key = |at: &[usize], k: usize| inputs[k].1.get(at[k]).map(|t| Key::new(inputs[k].0, t));
        walk.reset(inputs.len(), |k| key(&at, k), told).unwrap();
        while let Some(&first) = walk.holders().first() {
            let k = key(&at, first as usize).unwrap();
            out.push(([if k.pre { &[0, 0][..] } else { &[] }, k.term].concat(), walk.holders().to_vec()));
            for &k in walk.holders() {
                at[k as usize] += 1;
            }
            walk.advance(|k| key(&at, k), told).unwrap();
        }
        out
    }

    /// The same by sorting every (output key, input).
    fn sorted(inputs: &Inputs) -> Vec<(Vec<u8>, Vec<u32>)> {
        let mut m = std::collections::BTreeMap::<Vec<u8>, Vec<u32>>::new();
        for (k, (pre, terms)) in inputs.iter().enumerate() {
            for t in terms {
                m.entry([if *pre { &[0, 0][..] } else { &[] }, t].concat()).or_default().push(k as u32);
            }
        }
        m.into_iter().collect()
    }

    /// Every number of inputs to 40, over keys chosen to collide in their codes: lengths about 7 and
    /// 8, zeros and 0xff at the end, long common starts, the empty key, with and without the field.
    #[test]
    fn walk_merges_as_a_sort_does() {
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        let mut below = |n: usize| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 33) as usize % n
        };
        let mut keys: Vec<Vec<u8>> = vec![vec![]];
        for start in [&b""[..], b"\0\0", b"\0\x01", b"abc", b"sharedst", b"\xff\xff\xff\xff\xff\xff\xff", b"a long start every key here shares "] {
            for end in [&b""[..], b"\0", b"\0\0", b"a", b"ab", b"abcd", b"abcde", b"abcdef", b"\xff", b"\xff\xff"] {
                keys.push([start, end].concat());
            }
        }
        keys.sort();
        keys.dedup();
        for n in 0..=40usize {
            for share in [1, 2, 8, 40] {
                let inputs: Vec<(bool, Vec<Vec<u8>>)> = (0..n).map(|k| (n % 3 == 0 && k % 2 == 1, keys.iter().filter(|_| below(40) < share).cloned().collect())).collect();
                assert_eq!(walked(&inputs), sorted(&inputs), "{n} inputs, each key in {share} of 40");
            }
        }
    }

    /// Long keys whose rests end about where a piece does: one the start of another, or apart at
    /// their last byte or on either side of a piece's end, promoted and not. They come in a sort's
    /// order, and no comparison is of no bytes (`told`).
    #[test]
    fn long_keys_end_about_a_piece() {
        let mut keys: Vec<Vec<u8>> = Vec::new();
        for rest in [PIECE - 1, PIECE, PIECE + 1, 2 * PIECE, 2 * PIECE + 1, 3 * PIECE + 5] {
            // from the field's two zeros, which a promoted input's terms leave out
            let mut key = vec![b'q'; 7 + rest];
            key[..2].fill(0);
            for at in [None, Some(6 + rest), Some(6 + PIECE), Some(7 + PIECE)] {
                let mut key = key.clone();
                if let Some(b) = at.and_then(|at| key.get_mut(at)) {
                    *b = b'r';
                }
                keys.push(key);
            }
        }
        keys.sort();
        keys.dedup();
        for n in [2, 3, 5] {
            for apart in [1, 2, 3] {
                let inputs: Vec<(bool, Vec<Vec<u8>>)> = (0..n).map(|k| (k % 2 == 1, keys.iter().enumerate().filter(|(i, _)| (i + k) % apart == 0).map(|(_, key)| key[2 * (k % 2)..].to_vec()).collect())).collect();
                assert!(walked(&inputs) == sorted(&inputs), "{n} inputs, each key in one of {apart}");
            }
        }
    }

    /// A walk of more inputs than a piece tells of its work inside its loops: between two ticks it
    /// reads, plays and collects at most two pieces, whether the inputs share a term or few hold it.
    /// It ends once told to stop.
    #[test]
    fn large_walk_ticks_in_its_loops() {
        let n = 200_000;
        for share in [1, 1_000] {
            for stop in [usize::MAX, 0, 5] {
                let mut at = vec![0; n];
                let key = |at: &[usize], k: usize| if k % share == 0 { [b"a", b"b"].get(at[k]) } else { [b"c"].get(at[k]) }.map(|t| Key::new(false, *t));
                let (most, calls) = (std::cell::Cell::new(0), std::cell::Cell::new(0));
                let since = || most.set(most.get().max(DONE.take()));
                let tick = |n: usize| {
                    since();
                    calls.set(calls.get() + 1);
                    told(n) || calls.get() > stop
                };
                DONE.set(0);
                let mut walk = Walk::new(n).unwrap();
                let mut going = walk.reset(n, |k| key(&at, k), tick);
                let mut out = Vec::new();
                while going.is_some() && !walk.holders().is_empty() {
                    out.push(walk.holders().len());
                    for &k in walk.holders() {
                        at[k as usize] += 1;
                    }
                    going = walk.advance(|k| key(&at, k), tick);
                }
                since();
                assert!(most.get() <= 2 * PIECE, "each term in one of {share}: {} between two ticks", most.get());
                assert_eq!(going.is_some(), stop == usize::MAX, "stopped at call {stop}");
                if stop == usize::MAX {
                    assert_eq!(out, if share == 1 { vec![n, n] } else { vec![200, 200, n - 200] });
                }
            }
        }
    }

    /// The last input's number survives a node, beside both flags, and its leaf's place a u32.
    #[test]
    fn most_inputs_fit_a_node() {
        let last = (Walk::MOST - 1) as u32;
        assert_eq!((last << 2 | BOTH | TIED) >> 2, last);
        assert!(u32::try_from(2 * Walk::MOST - 1).is_ok());
        assert_eq!((Walk::MOST as u32) << 2, 0, "one more input would be numbered 0");
    }

    /// `Least` merges ascending runs of any number: always the least of what is left.
    #[test]
    fn least_merges_runs() {
        for n in 1..=33u64 {
            let runs: Vec<Vec<u64>> = (0..n).map(|r| (0..1 + r * 5 % 7).map(|i| i * i * 64 + r).collect()).collect();
            let mut want: Vec<u64> = runs.concat();
            want.sort_unstable();
            let mut at = vec![0; runs.len()];
            let mut least = Least::new(runs.len()).unwrap();
            least.reset(runs.iter().map(|r| r[0]));
            let mut got = Vec::new();
            while least.get() != u64::MAX {
                let v = least.get();
                got.push(v);
                let r = v as usize % 64;
                at[r] += 1;
                least.set(r, runs[r].get(at[r]).copied().unwrap_or(u64::MAX));
            }
            assert_eq!(got, want, "{n} runs");
        }
    }
}
