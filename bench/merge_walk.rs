//! Candidates for a prepared merge's two orderings, timed alone: `walk`, which inputs hold the next output term;
//! `rows`, a term's postings from every input put in the output's row order. No dependency but src/walk.rs, which the
//! engine runs (the candidates `engine`):
//!     rustc -O --edition 2021 bench/merge_walk.rs -o merge_walk
//!     ./merge_walk walk [n,..|-] [shape,..|-] [terms,..|-] [fields,..|-] [rounds] [entries]
//!     ./merge_walk rows [n,..|-] [shape,..|-] [rounds]
//!     ./merge_walk empty
//! `empty` times the comparison of no bytes that made b6467e3's heap slow: what `prefix` in src/prepared.rs avoids.
//! Each figure is the median time of the rounds, the candidates in turn in each round, and half the range between
//! its quartiles (a candidate that has taken a second in all gets no more rounds). Every candidate's output is checked
//! against the oldest one's. Pin it to one quiet core.
use std::cmp::Ordering;
use std::hint::black_box;
#[path = "../src/walk.rs"]
#[allow(dead_code)]
mod engine;

// ---------- times
/// The median and half the interquartile range.
fn middle(v: &mut [f64]) -> (f64, f64) { v.sort_by(f64::total_cmp); (v[v.len() / 2], (v[v.len() * 3 / 4] - v[v.len() / 4]) / 2.0) }
/// Per candidate against the better of two others, all in time: the geometric mean of its ratios and its three worst cases.
#[derive(Default)]
struct Against(Vec<Vec<(f64, String)>>);
impl Against {
    fn add(&mut self, c: usize, ratio: f64, case: &str) { if self.0.len() <= c { self.0.resize_with(c + 1, Vec::new); } self.0[c].push((ratio, case.to_string())); }
    fn print(&mut self, names: &[&str], what: &str) {
        println!("\n{what}");
        for (r, name) in self.0.iter_mut().zip(names) {
            if r.is_empty() { continue; }
            let mean = (r.iter().map(|x| x.0.ln()).sum::<f64>() / r.len() as f64).exp();
            r.sort_by(|a, b| b.0.total_cmp(&a.0));
            println!("{name:>12}: mean {mean:.2}, worst {}", r.iter().take(3).map(|x| format!("{:.2} ({})", x.0, x.1)).collect::<Vec<_>>().join(", "));
        }
    }
}

// ---------- a lexicon like the engine's: front-coded in groups of 16, a small meta after each key
struct Lex { bytes: Vec<u8>, n: usize }
fn put(v: &mut Vec<u8>, mut x: u64) { while x >= 128 { v.push(x as u8 | 128); x >>= 7; } v.push(x as u8); }
#[inline]
fn get(b: &[u8], pos: &mut usize) -> u64 {
    let (mut x, mut s) = (0u64, 0);
    loop { let c = b[*pos]; *pos += 1; x |= ((c & 127) as u64) << s; if c < 128 { return x; } s += 7; }
}
impl Lex {
    fn new(terms: &[&[u8]]) -> Lex {
        let mut bytes = Vec::new();
        let mut prev: &[u8] = &[];
        for (i, t) in terms.iter().enumerate() {
            let shared = if i % 16 == 0 { 0 } else { t.iter().zip(prev).take_while(|(a, b)| a == b).count() };
            put(&mut bytes, shared as u64);
            put(&mut bytes, (t.len() - shared) as u64);
            bytes.extend_from_slice(&t[shared..]);
            put(&mut bytes, 1 + i as u64 % 300); // df
            put(&mut bytes, i as u64 * 7); // offset
            bytes.push(3);
            prev = t;
        }
        Lex { bytes, n: terms.len() }
    }
}
struct Iter<'a> { lex: &'a Lex, pos: usize, left: usize, term: Vec<u8>, head: bool, pre: bool, meta: u64, first: u64 }
impl<'a> Iter<'a> {
    fn new(lex: &'a Lex, pre: bool) -> Self { let mut it = Iter { lex, pos: 0, left: lex.n, term: Vec::with_capacity(512), head: false, pre, meta: 0, first: 0 }; it.next_coded(); it }
    #[inline]
    fn next(&mut self) {
        if self.left == 0 { self.head = false; return; }
        self.left -= 1;
        let b = &self.lex.bytes[..];
        let shared = get(b, &mut self.pos) as usize;
        let len = get(b, &mut self.pos) as usize;
        self.term.truncate(shared);
        self.term.extend_from_slice(&b[self.pos..self.pos + len]);
        self.pos += len;
        self.meta = get(b, &mut self.pos) ^ get(b, &mut self.pos);
        self.pos += 1;
        self.head = true;
    }
    /// `next`, the term's first 8 bytes kept as an integer too, from the lexicon's bytes: reading them back from
    /// `term` just after two copies wrote them can stall.
    #[inline]
    fn next_coded(&mut self) {
        if self.left > 0 {
            let (b, mut pos) = (&self.lex.bytes[..], self.pos);
            let shared = get(b, &mut pos) as usize;
            let len = get(b, &mut pos) as usize;
            if shared < 8 {
                let word = match b[pos..].first_chunk::<8>() { Some(w) => u64::from_be_bytes(*w), None => { let mut w = [0; 8]; w[..b.len() - pos].copy_from_slice(&b[pos..]); u64::from_be_bytes(w) } };
                let word = if len < 8 { word & !(u64::MAX >> (8 * len)) } else { word };
                self.first = if shared == 0 { word } else { self.first & !(u64::MAX >> (8 * shared)) | word >> (8 * shared) };
            }
        }
        self.next();
    }
    #[inline]
    fn engine_key(&self) -> Option<engine::Key<'_>> { if self.head { Some(engine::Key::new(self.pre, &self.term)) } else { None } }
    #[inline]
    fn lexicon_key(&self) -> Option<engine::Key<'_>> {
        let f = 2 * self.pre as usize;
        if self.head { Some(engine::Key { code: self.first >> (8 * f) & !0xff | 8.min(self.term.len() + f) as u64, pre: self.pre, term: &self.term }) } else { None }
    }
    #[inline]
    fn key(&self) -> Option<Key<'_>> { if self.head { Some(Key { pre: self.pre, term: &self.term }) } else { None } }
}

mod walk {
    use std::cmp::Ordering;
    use std::collections::TryReserveError;

    #[derive(Clone, Copy)]
    pub struct Key<'a> {
        pub pre: bool,
        pub term: &'a [u8],
    }

    const END: u64 = u64::MAX;
    const LONG: u64 = 8;

    impl Key<'_> {
        #[inline]
        pub fn code(self) -> u64 {
            let t = self.term;
            let n = t.len();
            let word = if let Some(b) = t.first_chunk::<8>() {
                u64::from_be_bytes(*b)
            } else if n >= 4 {
                let hi = u32::from_be_bytes(*t.first_chunk::<4>().unwrap()) as u64;
                let lo = u32::from_be_bytes(*t.last_chunk::<4>().unwrap()) as u64;
                hi << 32 | lo << (64 - 8 * n)
            } else if n > 0 {
                (t[0] as u64) << 56 | (t[n / 2] as u64) << (56 - 8 * (n / 2)) | (t[n - 1] as u64) << (56 - 8 * (n - 1))
            } else {
                0
            };
            let p = 2 * self.pre as usize;
            (word >> (8 * p)) & !0xff | (n + p).min(LONG as usize) as u64
        }
        pub fn cmp(self, o: Key) -> Ordering {
            if self.pre == o.pre {
                return self.term.cmp(o.term);
            }
            let p = |k: bool| if k { &[0u8, 0][..] } else { &[] };
            p(self.pre).iter().chain(self.term).cmp(p(o.pre).iter().chain(o.term))
        }
    }

    /// Tournament (winner) tree with ties.
    pub struct Walk<const MASK: bool, const DENSE: bool> {
        codes: Vec<u64>, // a power of two of them; END: no key
        nodes: Vec<u32>, // winner << 2 | TIED | BOTH; the leaves from codes.len()
        holders: Vec<u32>,
    }

    const BOTH: u32 = 1; // both halves hold the winner's key
    const TIED: u32 = 2; // more than one input below holds it

    impl<const MASK: bool, const DENSE: bool> Walk<MASK, DENSE> {
        pub fn new(n: usize) -> Result<Self, TryReserveError> {
            let size = n.next_power_of_two();
            let (mut codes, mut nodes, mut holders) = (Vec::new(), Vec::new(), Vec::new());
            codes.try_reserve_exact(size)?;
            nodes.try_reserve_exact(2 * size)?;
            holders.try_reserve_exact(n)?;
            codes.resize(size, END);
            nodes.resize(size, 0);
            nodes.extend((0..size as u32).map(|k| k << 2));
            Ok(Walk { codes, nodes, holders })
        }

        #[inline]
        fn play<'a>(&mut self, node: usize, key: &impl Fn(usize) -> Option<Key<'a>>) {
            let (l, r) = (self.nodes[2 * node], self.nodes[2 * node + 1]);
            let (a, b) = (self.codes[(l >> 2) as usize], self.codes[(r >> 2) as usize]);
            self.nodes[node] = if a != b {
                if MASK {
                    (r ^ (l ^ r) & ((a < b) as u32).wrapping_neg()) & !BOTH
                } else {
                    (if a < b { l } else { r }) & !BOTH
                }
            } else {
                let o = if a & 0xff == LONG { key((l >> 2) as usize).unwrap().cmp(key((r >> 2) as usize).unwrap()) } else { Ordering::Equal };
                match o {
                    Ordering::Less => l & !BOTH,
                    Ordering::Greater => r & !BOTH,
                    Ordering::Equal => l | BOTH | TIED,
                }
            };
        }

        pub fn reset<'a>(&mut self, n: usize, key: impl Fn(usize) -> Option<Key<'a>>) {
            for k in 0..n {
                self.codes[k] = key(k).map_or(END, Key::code);
            }
            for node in (1..self.codes.len()).rev() {
                self.play(node, &key);
            }
            self.gather();
        }

        pub fn holders(&self) -> &[u32] {
            &self.holders
        }

        #[inline]
        fn gather(&mut self) {
            self.holders.clear();
            let w = self.nodes[1];
            if self.codes[(w >> 2) as usize] == END {
                return;
            }
            if w & TIED == 0 {
                self.holders.push(w >> 2);
            } else {
                self.descend(1);
            }
        }

        fn descend(&mut self, node: usize) {
            let size = self.codes.len();
            let w = self.nodes[node];
            if w & TIED == 0 {
                self.holders.push(w >> 2);
            } else if w & BOTH != 0 {
                self.descend(2 * node);
                self.descend(2 * node + 1);
            } else {
                // the child on the winner's side
                let level = node.leading_zeros() - size.leading_zeros(); // levels above the leaves
                self.descend((size + (w >> 2) as usize) >> (level - 1));
            }
        }

        #[inline]
        pub fn advance<'a>(&mut self, key: impl Fn(usize) -> Option<Key<'a>>) {
            let size = self.codes.len();
            for i in 0..self.holders.len() {
                let k = self.holders[i] as usize;
                self.codes[k] = key(k).map_or(END, Key::code);
            }
            if let [k] = self.holders[..] {
                let mut node = (size + k as usize) >> 1;
                while node > 0 {
                    self.play(node, &key);
                    node >>= 1;
                }
            } else if DENSE && 4 * self.holders.len() >= size {
                for node in (1..size).rev() {
                    self.play(node, &key);
                }
            } else {
                // the holders' paths to the root, a level at a time
                for h in &mut self.holders { *h += size as u32; }
                let mut len = self.holders.len();
                while self.holders[0] > 1 {
                    let (mut out, mut last) = (0, 0);
                    for i in 0..len {
                        let p = self.holders[i] >> 1;
                        if p != last {
                            self.play(p as usize, &key);
                            self.holders[out] = p;
                            out += 1;
                            last = p;
                        }
                    }
                    len = out;
                }
            }
            self.gather();
        }
    }
}
use walk::{Key, Walk};

// ---------- what a walk yields: each output term's name once, then its inputs in order
#[derive(Default)]
struct Sink { h: u64, terms: u64, entries: u64 }
impl Sink {
    #[inline]
    fn term(&mut self, name: &[u8]) {
        self.terms += 1;
        let mut x = name.len() as u64;
        if let Some(b) = name.last_chunk::<8>() { x ^= u64::from_le_bytes(*b); } else { for &c in name { x = x << 8 | c as u64; } }
        self.h = (self.h ^ x).wrapping_mul(0x9E3779B97F4A7C15).rotate_left(23);
    }
    #[inline]
    fn input(&mut self, k: usize, meta: u64) { self.entries += 1; self.h = (self.h ^ (k as u64) << 32 ^ meta).wrapping_mul(0x9E3779B97F4A7C15).rotate_left(23); }
}
static PRE: [u8; 2] = [0, 0];
/// No bytes of a static where there is no prefix, so that no candidate but `heap_empty` hands memcmp an unmapped address.
fn pfx(p: bool) -> &'static [u8] { &PRE[..2 * p as usize] }
fn name_of(name: &mut Vec<u8>, it: &Iter) { name.clear(); name.extend_from_slice(pfx(it.pre)); name.extend_from_slice(&it.term); }

fn iterate(its: &mut [Iter], s: &mut Sink) { // the floor: every input read alone, no merge
    let mut name = Vec::with_capacity(600);
    for (k, it) in its.iter_mut().enumerate() { while it.head { if k == 0 { name_of(&mut name, it); s.term(&name); } s.input(k, it.meta); it.next(); } }
}
/// 43f277c's `merged` and 787c096's walks: two scans of every input, keys compared as chained bytes.
fn scan_chain(its: &mut [Iter], s: &mut Sink) {
    let n = its.len();
    let mut name: Vec<u8> = Vec::with_capacity(600);
    loop {
        let key = |k: usize| pfx(its[k].pre).iter().chain(&its[k].term);
        let Some(first) = (0..n).filter(|&k| its[k].head).min_by(|&a, &b| key(a).cmp(key(b))) else { break };
        name_of(&mut name, &its[first]);
        s.term(&name);
        for k in 0..n {
            if !its[k].head || !pfx(its[k].pre).iter().chain(&its[k].term).eq(name.iter()) { continue; }
            s.input(k, its[k].meta);
            its[k].next();
        }
    }
}
/// 43f277c's `merge_needs`: the same scans over the terms' slices (one kind of key only).
fn scan_slice(its: &mut [Iter], s: &mut Sink) {
    let n = its.len();
    let mut name: Vec<u8> = Vec::with_capacity(600);
    loop {
        let Some(first) = (0..n).filter(|&k| its[k].head).min_by(|&a, &b| Key { pre: its[a].pre, term: &its[a].term }.cmp(Key { pre: its[b].pre, term: &its[b].term })) else { break };
        name_of(&mut name, &its[first]);
        s.term(&name);
        for k in 0..n {
            if !its[k].head || !is(&name, &its[k]) { continue; }
            s.input(k, its[k].meta);
            its[k].next();
        }
    }
}
#[inline]
fn is(name: &[u8], it: &Iter) -> bool { let p = pfx(it.pre); name.len() == p.len() + it.term.len() && name.starts_with(p) && name[p.len()..] == it.term[..] }

/// b6467e3's heap: one input at a time, keys compared as slices. EMPTY: as it did that, the prefixes compared first, two
/// `&[]` for most keys. glibc's AVX-512 memcmp of no bytes at their unmapped address takes 52 ns on Zen 4, and that was
/// most of what b6467e3 cost there. Without it, the heap at its best.
fn heap_slice<const EMPTY: bool>(its: &mut [Iter], s: &mut Sink) {
    #[inline]
    fn before<const EMPTY: bool>(its: &[Iter], a: u32, b: u32) -> bool {
        let (x, y) = (&its[a as usize], &its[b as usize]);
        if EMPTY {
            let p = |pre: bool| -> &'static [u8] { if pre { &PRE } else { &[] } };
            let (p, q) = (p(x.pre), p(y.pre));
            let o = if p == q { x.term.cmp(&y.term) } else { p.iter().chain(&x.term).cmp(q.iter().chain(&y.term)) };
            return o.then(a.cmp(&b)).is_lt();
        }
        Key { pre: x.pre, term: &x.term }.cmp(Key { pre: y.pre, term: &y.term }).then(a.cmp(&b)).is_lt()
    }
    fn sift<const EMPTY: bool>(h: &mut [u32], mut i: usize, its: &[Iter]) {
        loop {
            let (l, r) = (2 * i + 1, 2 * i + 2);
            let mut least = i;
            if l < h.len() && before::<EMPTY>(its, h[l], h[least]) { least = l; }
            if r < h.len() && before::<EMPTY>(its, h[r], h[least]) { least = r; }
            if least == i { return; }
            h.swap(i, least);
            i = least;
        }
    }
    let mut h: Vec<u32> = (0..its.len() as u32).filter(|&k| its[k as usize].head).collect();
    for i in (0..h.len() / 2).rev() { sift::<EMPTY>(&mut h, i, its); }
    let mut name: Vec<u8> = Vec::with_capacity(600);
    while let Some(&first) = h.first() {
        name_of(&mut name, &its[first as usize]);
        s.term(&name);
        while let Some(k) = h.first().map(|&k| k as usize).filter(|&k| is(&name, &its[k])) {
            s.input(k, its[k].meta);
            its[k].next();
            if !its[k].head { h.swap_remove(0); }
            sift::<EMPTY>(&mut h, 0, its);
        }
    }
}

const LONG: u64 = 8;
const END: u64 = u64::MAX;
#[inline]
fn code(it: &Iter) -> u64 { it.key().map_or(END, Key::code) }
#[inline]
fn cmp_coded(its: &[Iter], a: (u64, u32), b: (u64, u32)) -> Ordering {
    match a.0.cmp(&b.0) {
        Ordering::Equal if a.0 & 0xff == LONG => { let (x, y) = (&its[a.1 as usize], &its[b.1 as usize]); Key { pre: x.pre, term: &x.term }.cmp(Key { pre: y.pre, term: &y.term }) }
        o => o,
    }
}
/// The scan over an array of 8-byte codes.
fn scan8(its: &mut [Iter], s: &mut Sink) {
    let n = its.len();
    let mut codes: Vec<u64> = its.iter().map(code).collect();
    let mut name: Vec<u8> = Vec::with_capacity(600);
    let mut same: Vec<u32> = Vec::with_capacity(n);
    loop {
        let min = codes.iter().copied().min().unwrap();
        if min == END { break; }
        same.clear();
        for (k, &c) in codes.iter().enumerate() {
            if c != min { continue; }
            if min & 0xff == LONG && !same.is_empty() {
                match cmp_coded(its, (c, k as u32), (min, same[0])) { Ordering::Less => same.clear(), Ordering::Equal => {} Ordering::Greater => continue }
            }
            same.push(k as u32);
        }
        name_of(&mut name, &its[same[0] as usize]);
        s.term(&name);
        for &k in &same { let k = k as usize; s.input(k, its[k].meta); its[k].next(); codes[k] = code(&its[k]); }
    }
}
type Node = (u64, u32);
#[inline]
fn sift8(h: &mut [Node], mut i: usize, its: &[Iter], ties: bool) {
    let before = |a: Node, b: Node| { let o = cmp_coded(its, a, b); if ties { o.then(a.1.cmp(&b.1)).is_lt() } else { o.is_lt() } };
    loop {
        let (l, r) = (2 * i + 1, 2 * i + 2);
        let mut least = i;
        if l < h.len() && before(h[l], h[least]) { least = l; }
        if r < h.len() && before(h[r], h[least]) { least = r; }
        if least == i { return; }
        h.swap(i, least);
        i = least;
    }
}
/// The heap over codes, one input at a time.
fn heap8(its: &mut [Iter], s: &mut Sink) {
    let mut h: Vec<Node> = (0..its.len()).filter(|&k| its[k].head).map(|k| (code(&its[k]), k as u32)).collect();
    for i in (0..h.len() / 2).rev() { sift8(&mut h, i, its, true); }
    let mut name: Vec<u8> = Vec::with_capacity(600);
    while let Some(&(_, first)) = h.first() {
        name_of(&mut name, &its[first as usize]);
        s.term(&name);
        while let Some(k) = h.first().map(|h| h.1 as usize).filter(|&k| is(&name, &its[k])) {
            s.input(k, its[k].meta);
            its[k].next();
            if its[k].head { h[0].0 = code(&its[k]); } else { h.swap_remove(0); }
            sift8(&mut h, 0, its, true);
        }
    }
}
/// The heap over codes, a term's inputs taken at once (the nodes equal to the top hang together under it) and only
/// their places restored, last first.
fn group8(its: &mut [Iter], s: &mut Sink) {
    let n = its.len();
    let mut h: Vec<Node> = (0..n).map(|k| (code(&its[k]), k as u32)).collect();
    for i in (0..h.len() / 2).rev() { sift8(&mut h, i, its, false); }
    let mut name: Vec<u8> = Vec::with_capacity(600);
    let (mut at, mut ks): (Vec<u32>, Vec<u32>) = (Vec::with_capacity(n), Vec::with_capacity(n));
    while h[0].0 != END {
        at.clear();
        at.push(0);
        let mut i = 0;
        while i < at.len() {
            for c in [2 * at[i] + 1, 2 * at[i] + 2] { if (c as usize) < n && cmp_coded(its, h[c as usize], h[0]).is_eq() { at.push(c); } }
            i += 1;
        }
        ks.clear();
        ks.extend(at.iter().map(|&i| h[i as usize].1));
        if ks.len() > 1 { ks.sort_unstable(); }
        name_of(&mut name, &its[ks[0] as usize]);
        s.term(&name);
        for &k in &ks { let k = k as usize; s.input(k, its[k].meta); its[k].next(); }
        for &i in &at { h[i as usize].0 = code(&its[h[i as usize].1 as usize]); }
        for &i in at.iter().rev() { sift8(&mut h, i as usize, its, false); } // breadth first: places ascend
    }
}
/// A loser tree over codes, one input at a time.
fn loser8(its: &mut [Iter], s: &mut Sink) {
    let n = its.len();
    let mut codes: Vec<u64> = its.iter().map(code).collect();
    let mut tree: Vec<u32> = vec![u32::MAX; n.max(2)];
    let before = |its: &[Iter], codes: &[u64], a: u32, b: u32| cmp_coded(its, (codes[a as usize], a), (codes[b as usize], b)).then(a.cmp(&b)).is_lt();
    let mut win = u32::MAX;
    for k in 0..n as u32 {
        let (mut c, mut i) = (k, (n as u32 + k) / 2);
        while i > 0 { let o = tree[i as usize]; if o == u32::MAX { tree[i as usize] = c; c = u32::MAX; break; } if before(its, &codes, o, c) { tree[i as usize] = c; c = o; } i /= 2; }
        if c != u32::MAX { win = c; }
    }
    let mut name: Vec<u8> = Vec::with_capacity(600);
    while codes[win as usize] != END {
        name_of(&mut name, &its[win as usize]);
        s.term(&name);
        while codes[win as usize] != END && is(&name, &its[win as usize]) {
            let k = win as usize;
            s.input(k, its[k].meta);
            its[k].next();
            codes[k] = code(&its[k]);
            let mut i = (n + k) / 2;
            while i > 0 { let o = tree[i]; if before(its, &codes, o, win) { tree[i] = win; win = o; } i /= 2; }
        }
    }
}
/// The winner tree over codes that keeps ties (walk.rs), a term's inputs at once.
fn tree8<const M: bool, const D: bool>(its: &mut [Iter], s: &mut Sink) {
    let mut w = Walk::<M, D>::new(its.len()).unwrap();
    w.reset(its.len(), |k| its[k].key());
    let mut name: Vec<u8> = Vec::with_capacity(600);
    while let Some(&first) = w.holders().first() {
        name_of(&mut name, &its[first as usize]);
        s.term(&name);
        for &k in w.holders() { let k = k as usize; s.input(k, its[k].meta); its[k].next(); }
        w.advance(|k| its[k].key());
    }
}

/// What the engine runs (src/walk.rs), its integers read from the iterators' terms (LEX false) or the lexicons.
fn engine_walk<const LEX: bool>(its: &mut [Iter], s: &mut Sink) {
    let n = its.len();
    let mut w = engine::Walk::new(n).unwrap();
    // the engine's tickers count the same way
    let mut done = 0usize;
    let mut tick = |n: usize| { if done + n > TICK { done = 0; if black_box(false) { return true; } } done += n; false };
    if LEX { w.reset(n, |k| its[k].lexicon_key(), &mut tick) } else { w.reset(n, |k| its[k].engine_key(), &mut tick) }.unwrap();
    let mut name: Vec<u8> = Vec::with_capacity(600);
    while let Some(&first) = w.holders().first() {
        name_of(&mut name, &its[first as usize]);
        s.term(&name);
        for &k in w.holders() { let k = k as usize; s.input(k, its[k].meta); if LEX { its[k].next_coded() } else { its[k].next() } }
        if LEX { w.advance(|k| its[k].lexicon_key(), &mut tick) } else { w.advance(|k| its[k].engine_key(), &mut tick) }.unwrap();
    }
}

// ---------- the inputs
struct Rng(u64);
impl Rng { fn next(&mut self) -> u64 { self.0 ^= self.0 << 13; self.0 ^= self.0 >> 7; self.0 ^= self.0 << 17; self.0.wrapping_mul(0x2545F4914F6CDD1D) } fn below(&mut self, n: usize) -> usize { ((self.next() >> 32) as usize * n) >> 32 } fn unit(&mut self) -> f64 { (self.next() >> 11) as f64 / (1u64 << 53) as f64 } }
fn vocab(kind: &str, n: usize, r: &mut Rng) -> Vec<Vec<u8>> {
    let mut v: Vec<Vec<u8>> = (0..n).map(|i| match kind {
        "short" => format!("w{i}").into_bytes(),
        "words" => { let len = 3 + r.below(9); let mut t: Vec<u8> = (0..len).map(|_| b'a' + r.below(26) as u8).collect(); t.extend(format!("{:x}", i % 256).bytes()); t }
        "long" => { let len = 40 + r.below(160); (0..len).map(|_| b'a' + r.below(26) as u8).collect() }
        "prefix" => format!("https://www.example.org/a/long/path/that/every/term/shares/{:09}", i as u64 * 7919 % 1_000_000_007).into_bytes(),
        _ => panic!(),
    }).collect();
    v.sort();
    v.dedup();
    v
}
/// Which inputs hold term `i` of the vocabulary.
fn deal(shape: &str, n: usize, entries: usize) -> (usize, Box<dyn Fn(usize, usize, &mut Rng) -> bool>) {
    match shape {
        "shared" => (entries / n, Box::new(|_, _, _| true)),
        // F3: word k drawn about 45,400 / k times by each segment
        "zipf" => (50_000.min(entries / (n / 2).max(1)), Box::new(|rank, _, r| r.unit() < 1.0 - (-45_400.0 / (rank as f64 + 1.0)).exp())),
        "disjoint" => (entries, Box::new(move |i, k, _| (i as u64).wrapping_mul(0x9E3779B97F4A7C15) >> 32 & 0xffffff == k as u64 + ((i as u64).wrapping_mul(0x9E3779B97F4A7C15) >> 32 & 0xffffff) / n as u64 * n as u64)),
        // a 50th of the terms in every input, the others in one: half the entries each at n = 50
        "mixed" => (entries * 50 / (49 + n), Box::new(move |i, k, _| i % 50 == 0 || (i * 7919) % n == k)),
        // a term in 3 inputs of n
        "few" => (entries / 3.min(n), Box::new(move |i, k, _| (0..3).any(|j| (i.wrapping_mul(2654435761) >> (3 * j)) % n == k))),
        _ => panic!(),
    }
}
fn walks(args: &[String]) {
    let pick = |i: usize, all: &str| -> Vec<String> { args.get(i).filter(|a| *a != "-").cloned().unwrap_or(all.to_string()).split(',').map(String::from).collect() };
    let ns = pick(0, "2,8,61,153,1000");
    let shapes = pick(1, "shared,zipf,disjoint,mixed,few");
    let kinds = pick(2, "short,words,long,prefix");
    let fields = pick(3, "1,3");
    let rounds: usize = args.get(4).map_or(9, |a| a.parse().unwrap());
    let entries: usize = args.get(5).map_or(100_000, |a| a.parse().unwrap());
    let cands: Vec<(&str, fn(&mut [Iter], &mut Sink))> = vec![("iterate", iterate), ("scan_chain", scan_chain), ("scan_slice", scan_slice), ("heap_empty", heap_slice::<true>), ("heap_slice", heap_slice::<false>), ("scan8", scan8), ("heap8", heap8), ("loser8", loser8), ("group8", group8), ("tree8", tree8::<false, false>), ("tree8m", tree8::<true, false>), ("tree8d", tree8::<false, true>), ("tree8md", tree8::<true, true>), ("engine", engine_walk::<false>), ("engine+lex", engine_walk::<true>)];
    let names: Vec<&str> = cands.iter().map(|c| c.0).collect();
    println!("walk: ns a term entry (one input's one term), its reading included; `iterate` only reads. Median +- half the IQR of {rounds} rounds");
    print!("{:>4} {:8} {:6} f {:>6} {:>7}", "n", "shape", "terms", "terms", "entries");
    for c in &names { print!(" {c:>12}"); }
    println!();
    let mut sum = Against::default();
    for n in &ns { for shape in &shapes { for kind in &kinds { for f in &fields {
        let case = format!("n={n} {shape} {kind} f={f}");
        let (n, f): (usize, usize) = (n.parse().unwrap(), f.parse().unwrap());
        let mut r = Rng(0x1234_5678_9abc_def1);
        let (size, holds) = deal(shape, n, entries);
        let v = vocab(kind, size, &mut r);
        // ranks apart from the terms' order
        let mut lists: Vec<Vec<Vec<u8>>> = vec![Vec::new(); n];
        for (i, t) in v.iter().enumerate() {
            let rank = (i as u64 * 48_271 % 2_147_483_647) as usize % v.len();
            for k in 0..n { if holds(if shape == "zipf" { rank } else { i }, k, &mut r) {
                // several fields: a two-byte field first; every fifth input has field 0 alone, its keys without it
                if f > 1 && k % 5 != 0 { let mut t2 = ((i % f) as u16).to_be_bytes().to_vec(); t2.extend(t); lists[k].push(t2); } else if f == 1 || i % f == 0 { lists[k].push(t.clone()); }
            } }
        }
        if f > 1 { for l in &mut lists { l.sort(); } }
        let lex: Vec<Lex> = lists.iter().map(|l| Lex::new(&l.iter().map(|t| &t[..]).collect::<Vec<_>>())).collect();
        let total: usize = lex.iter().map(|l| l.n).sum();
        let mut times: Vec<Vec<f64>> = vec![Vec::new(); cands.len()];
        let mut sums: Vec<Option<(u64, u64, u64)>> = vec![None; cands.len()];
        for round in 0..rounds { for c in 0..cands.len() {
            let c = (c + round) % cands.len();
            if times[c].iter().sum::<f64>() * total as f64 > 1e9 { continue; } // a second is enough for a hopeless one
            let mut its: Vec<Iter> = lex.iter().enumerate().map(|(k, l)| Iter::new(l, f > 1 && k % 5 == 0)).collect();
            let mut s = Sink::default();
            let t = std::time::Instant::now();
            (cands[c].1)(black_box(&mut its), &mut s);
            times[c].push(t.elapsed().as_nanos() as f64 / total as f64);
            sums[c] = Some((black_box(s.h), s.terms, s.entries));
        } }
        for c in 2..cands.len() { assert_eq!(sums[c], sums[1], "{} differs from the old scan", names[c]); }
        assert_eq!(sums[1].unwrap().2 as usize, total);
        print!("{n:4} {shape:8} {kind:6} {f} {:6} {total:7}", sums[1].unwrap().1);
        let mid: Vec<(f64, f64)> = times.iter_mut().map(|t| middle(t)).collect();
        for (t, d) in &mid { print!(" {t:>7.1}+-{d:<3.1}"); }
        println!();
        let old = mid[1].0.min(mid[2].0).min(mid[4].0);
        for c in 1..cands.len() { sum.add(c, mid[c].0 / old, &case); }
    } } } }
    sum.print(&names, "walk, against the best of the old scans and the heap (heap_slice), the reading included:");
}

// ---------- a term's postings in the output's row order
/// One term's postings as the inputs give them: (new row, tf) by input, and each posting's positions.
struct Term { inputs: Vec<(u32, u32)>, rows: Vec<u32>, tfs: Vec<u32>, positions: Vec<u32> }
/// A worker's buffers for one term, as `Worker` has them: `pairs`, `at`, `starts`, `runs`; then the output's.
#[derive(Default)]
struct Bufs { pairs: Vec<(u32, u32, usize)>, at: Vec<u32>, starts: Vec<usize>, runs: Vec<(usize, usize)>, rows: Vec<u32>, tfs: Vec<u32>, sorted: Vec<u32>, heap: std::collections::BinaryHeap<std::cmp::Reverse<(u32, usize)>>, nodes: Vec<u64>, least: Option<(engine::Least, usize)>, polls: usize }
const TICK: usize = 1 << 20;
impl Bufs {
    #[inline]
    fn tick(&mut self, n: usize) { self.polls += n; if self.polls > TICK { black_box(&mut self.polls); self.polls = 0; } }
    fn read(&mut self, t: &Term) {
        (self.pairs.clear(), self.at.clear(), self.starts.clear(), self.rows.clear(), self.tfs.clear(), self.sorted.clear());
        let mut p = 0;
        for &(a, b) in &t.inputs {
            self.starts.push(self.pairs.len());
            for i in a as usize..b as usize {
                self.pairs.push((t.rows[i], t.tfs[i], self.at.len()));
                self.at.extend_from_slice(&t.positions[p..p + t.tfs[i] as usize]);
                p += t.tfs[i] as usize;
            }
        }
    }
    /// `sort_runs`: runs of at most TICK postings of one input, each ascending.
    fn sort_runs(&mut self) {
        self.runs.clear();
        for j in 0..self.starts.len() {
            let (mut a, end) = (self.starts[j], self.starts.get(j + 1).copied().unwrap_or(self.pairs.len()));
            while a < end { let e = end.min(a + TICK); self.tick(e - a); if !self.pairs[a..e].is_sorted() { self.pairs[a..e].sort_unstable(); } self.runs.push((a, e)); a = e; }
        }
    }
    #[inline]
    fn emit(&mut self, i: usize) {
        self.tick(1);
        let (row, tf, start) = self.pairs[i];
        self.rows.push(row);
        self.tfs.push(tf);
        for c in 0..(tf as usize).div_ceil(TICK) { let _ = c; self.tick(tf as usize); let at = &self.at[start..start + tf as usize]; self.sorted.extend_from_slice(at); }
    }
    fn emit_plain(&mut self) { for i in 0..self.pairs.len() { self.emit(i); } }
}
/// 43f277c: a stable sort of the whole term (it allocates up to half the term again), then a copy.
fn sort_all(b: &mut Bufs) { b.pairs.sort(); b.emit_plain(); }
fn sort_unstable(b: &mut Bufs) { b.pairs.sort_unstable_by_key(|p| p.0); b.emit_plain(); }
/// 787c096: the runs' heads in a heap, a pop and a push a posting.
fn heap_pop(b: &mut Bufs) {
    use std::cmp::Reverse;
    b.sort_runs();
    b.heap.clear();
    for (r, &(a, e)) in b.runs.iter().enumerate() { if a < e { b.heap.push(Reverse((b.pairs[a].0, r))); } }
    while let Some(Reverse((_, r))) = b.heap.pop() {
        let (a, e) = b.runs[r];
        b.emit(a);
        b.runs[r].0 = a + 1;
        if a + 1 < e { b.heap.push(Reverse((b.pairs[a + 1].0, r))); }
    }
}
/// The heap, its top replaced instead of popped.
fn heap_replace(b: &mut Bufs) {
    use std::cmp::Reverse;
    b.sort_runs();
    b.heap.clear();
    for (r, &(a, e)) in b.runs.iter().enumerate() { if a < e { b.heap.push(Reverse((b.pairs[a].0, r))); } }
    while let Some(&Reverse((_, r))) = b.heap.peek() {
        let (a, e) = b.runs[r];
        b.emit(a);
        b.runs[r].0 = a + 1;
        let mut top = b.heap.peek_mut().unwrap();
        if a + 1 < e { *top = Reverse((b.pairs[a + 1].0, r)); } else { std::collections::binary_heap::PeekMut::pop(top); }
    }
}
/// The heap, the top run's postings taken as far as the next run's head.
fn stretches(b: &mut Bufs) {
    use std::cmp::Reverse;
    b.sort_runs();
    b.heap.clear();
    for (r, &(a, e)) in b.runs.iter().enumerate() { if a < e { b.heap.push(Reverse((b.pairs[a].0, r))); } }
    while let Some(Reverse((_, r))) = b.heap.pop() {
        let (mut a, e) = b.runs[r];
        let until = b.heap.peek().map_or(u32::MAX, |h| h.0 .0);
        loop { b.emit(a); a += 1; if a == e || b.pairs[a].0 > until { break; } }
        b.runs[r].0 = a;
        if a < e { b.heap.push(Reverse((b.pairs[a].0, r))); }
    }
}
/// Nothing to order when the postings already ascend (their positions are then `at` itself); else F.
fn ascending<const F: u8>(b: &mut Bufs) {
    let n = b.pairs.len();
    b.tick(n.min(TICK));
    if b.pairs.windows(2).all(|w| w[0].0 < w[1].0) {
        b.tick(n.min(TICK));
        b.rows.extend(b.pairs.iter().map(|p| p.0));
        b.tfs.extend(b.pairs.iter().map(|p| p.1));
        std::mem::swap(&mut b.at, &mut b.sorted);
        return;
    }
    match F { 0 => heap_pop(b), 1 => stretches(b), 2 => tree_min(b), _ => sort_unstable(b) }
}
/// A tournament of the runs' heads, (row, run) in one integer, its minima taken without a branch.
fn tree_min(b: &mut Bufs) {
    b.sort_runs();
    let size = b.runs.len().next_power_of_two();
    b.nodes.clear();
    b.nodes.resize(2 * size, u64::MAX);
    for (r, &(a, _)) in b.runs.iter().enumerate() { b.nodes[size + r] = (b.pairs[a].0 as u64) << 32 | r as u64; }
    for i in (1..size).rev() { b.nodes[i] = b.nodes[2 * i].min(b.nodes[2 * i + 1]); }
    for _ in 0..b.pairs.len() {
        let r = b.nodes[1] as u32 as usize;
        let (a, e) = b.runs[r];
        b.emit(a);
        b.runs[r].0 = a + 1;
        let mut v = if a + 1 < e { (b.pairs[a + 1].0 as u64) << 32 | r as u64 } else { u64::MAX };
        let mut i = size + r;
        b.nodes[i] = v;
        while i > 1 { v = v.min(b.nodes[i ^ 1]); i >>= 1; b.nodes[i] = v; }
    }
}
/// What the engine runs: nothing to order, or `Least` over the runs' heads.
fn engine_rows(b: &mut Bufs) {
    let n = b.pairs.len();
    b.tick(n.min(TICK));
    if b.pairs.is_sorted_by_key(|p| p.0) {
        b.tick(n.min(TICK));
        b.rows.extend(b.pairs.iter().map(|p| p.0));
        b.tfs.extend(b.pairs.iter().map(|p| p.1));
        std::mem::swap(&mut b.at, &mut b.sorted);
        return;
    }
    b.sort_runs();
    let mut least = b.least.take().filter(|l| l.1 >= b.runs.len()).unwrap_or_else(|| (engine::Least::new(b.runs.len()).unwrap(), b.runs.len()));
    let head = |pairs: &[(u32, u32, usize)], a: usize, r: usize| (pairs[a].0 as u64) << 32 | r as u64;
    least.0.reset(b.runs.iter().enumerate().map(|(r, &(a, _))| head(&b.pairs, a, r)));
    for _ in 0..n {
        let r = least.0.get() as u32 as usize;
        let (a, e) = b.runs[r];
        b.emit(a);
        b.runs[r].0 = a + 1;
        least.0.set(r, if a + 1 < e { head(&b.pairs, a + 1, r) } else { u64::MAX });
    }
    b.least = Some(least);
}
/// The terms of a merge of `n` segments of 1,000,000 / n rows of about 30 words from the 50,000 of F3, every
/// `step`th word. `shape`: f3, every row of 30 words, so that the output's length order keeps each input's rows
/// together; lengths, rows of log-normal length; random, the rows in no order of input.
fn postings(shape: &str, n: usize, step: usize) -> Vec<Term> {
    let mut r = Rng(0x1234_5678_9abc_def1);
    let rows = 1_000_000 / n;
    let mut all: Vec<(u32, u32, u32)> = Vec::new();
    for k in 0..n {
        let mut lens: Vec<u32> = (0..rows).map(|_| match shape {
            "f3" => 30,
            "lengths" => { let g = (0..12).map(|_| r.unit()).sum::<f64>() - 6.0; (30.0 * (0.8 * g).exp()).max(1.0) as u32 }
            "random" => r.next() as u32,
            _ => panic!(),
        }).collect();
        lens.sort_unstable();
        all.extend(lens.iter().enumerate().map(|(i, &l)| (l, k as u32, i as u32)));
    }
    all.sort_unstable();
    let mut new_of = vec![vec![0u32; rows]; n];
    for (new, &(_, k, i)) in all.iter().enumerate() { new_of[k as usize][i as usize] = new as u32; }
    let mut terms = Vec::new();
    let mut words: Vec<usize> = (1..50_000).step_by(step).collect();
    for i in (1..words.len()).rev() { words.swap(i, r.below(i + 1)); }
    for w in words {
        let one = ((w as f64 + 1.0).ln() - (w as f64).ln()) / 50_000f64.ln();
        let some = 1.0 - (1.0 - one).powi(30);
        let mut t = Term { inputs: Vec::new(), rows: Vec::new(), tfs: Vec::new(), positions: Vec::new() };
        for new_of in &new_of {
            let (from, mut at) = (t.rows.len() as u32, 0usize);
            loop {
                at += (r.unit().max(1e-300).ln() / (1.0 - some).ln()) as usize;
                if at >= rows { break; }
                let tf = 1 + (r.unit() < 29.0 * one) as u32;
                t.rows.push(new_of[at]);
                t.tfs.push(tf);
                t.positions.extend((0..tf).map(|p| p * 7 + r.below(7) as u32));
                at += 1;
            }
            if t.rows.len() as u32 > from { t.inputs.push((from, t.rows.len() as u32)); }
        }
        if !t.rows.is_empty() { terms.push(t); }
    }
    terms
}
fn rows(args: &[String]) {
    let pick = |i: usize, all: &str| -> Vec<String> { args.get(i).filter(|a| *a != "-").cloned().unwrap_or(all.to_string()).split(',').map(String::from).collect() };
    let (ns, shapes) = (pick(0, "2,8,61,153"), pick(1, "f3,lengths,random"));
    let rounds: usize = args.get(2).map_or(9, |a| a.parse().unwrap());
    let cands: Vec<(&str, fn(&mut Bufs))> = vec![("read", |_| ()), ("sort_all", sort_all), ("heap_pop", heap_pop), ("heap_replace", heap_replace), ("stretches", stretches), ("tree_min", tree_min), ("sort_unst", sort_unstable), ("asc+heap", ascending::<0>), ("asc+stretch", ascending::<1>), ("asc+tree", ascending::<2>), ("asc+sort", ascending::<3>), ("engine", engine_rows)];
    let names: Vec<&str> = cands.iter().map(|c| c.0).collect();
    println!("rows: ns a posting, its reading into the pairs included; `read` only reads. Median +- half the IQR of {rounds} rounds");
    print!("{:>4} {:8} {:>6} {:>8} {:>7}", "n", "shape", "terms", "postings", "stretch");
    for c in &names { print!(" {c:>12}"); }
    println!();
    let mut sum = Against::default();
    for n in &ns { for shape in &shapes {
        let terms = postings(shape, n.parse().unwrap(), 7);
        let total: usize = terms.iter().map(|t| t.rows.len()).sum();
        // the mean of the postings one run gives before another's come
        let mut b = Bufs::default();
        let mut turns = 0usize;
        for t in &terms {
            let mut v: Vec<(u32, usize)> = t.inputs.iter().enumerate().flat_map(|(j, &(a, e))| t.rows[a as usize..e as usize].iter().map(move |&x| (x, j))).collect();
            v.sort_unstable();
            turns += 1 + v.windows(2).filter(|w| w[0].1 != w[1].1).count();
        }
        let mut times: Vec<Vec<f64>> = vec![Vec::new(); cands.len()];
        let mut sums: Vec<u64> = vec![0; cands.len()];
        for round in 0..rounds + 1 { for c in 0..cands.len() {
            let c = (c + round) % cands.len();
            let mut h = 0u64;
            let mut ns = 0u128;
            let t0 = std::time::Instant::now();
            for t in &terms { b.read(t); (cands[c].1)(&mut b); if round == 0 { for x in b.rows.iter().chain(&b.tfs).chain(&b.sorted) { h = (h ^ *x as u64).wrapping_mul(0x9E3779B97F4A7C15).rotate_left(23); } } black_box((&b.rows, &b.tfs, &b.sorted, &b.at)); }
            ns += t0.elapsed().as_nanos();
            // the first round warms the buffers and checks the output
            if round == 0 { sums[c] = h; } else { times[c].push(ns as f64 / total as f64); }
        } }
        for c in 2..cands.len() { assert_eq!(sums[c], sums[1], "{} differs from the sort", names[c]); }
        print!("{n:>4} {shape:8} {:6} {total:8} {:7.1}", terms.len(), total as f64 / turns as f64);
        let mid: Vec<(f64, f64)> = times.iter_mut().map(|t| middle(t)).collect();
        for (t, d) in &mid { print!(" {t:>7.1}+-{d:<3.1}"); }
        println!();
        for c in 1..cands.len() { sum.add(c, mid[c].0 / mid[1].0.min(mid[2].0), &format!("n={n} {shape}")); }
    } }
    sum.print(&names, "rows, against the better of 43f277c's sort and 787c096's heap, the reading included:");
}
/// Comparisons of no bytes. An empty `&[]`, `Vec::new()` or `String::new()` has the address 1, which is not mapped, and
/// `==`, `cmp` and `starts_with` hand it to memcmp. On a Zen 4 processor glibc's AVX-512 memcmp took 52.5 ns a call there,
/// 1.56 at a mapped address, and 1.75 at either with its AVX-512 routines switched off. An Apple M4 shows no difference.
fn empty() {
    let (none, real): (&[u8], &[u8]) = (black_box(&[]), black_box(&PRE[..0]));
    let time = |name: &str, f: &dyn Fn() -> bool| {
        let mut t: Vec<f64> = (0..9).map(|_| { let t = std::time::Instant::now(); for _ in 0..1_000_000 { black_box(f()); } t.elapsed().as_nanos() as f64 / 1e6 }).collect();
        let (mid, d) = middle(&mut t);
        println!("{name:44} {mid:6.2}+-{d:<5.2}");
    };
    println!("empty: ns a call, median +- half the IQR of 9 rounds of 1,000,000; no bytes at {:p} and {:p}", none.as_ptr(), real.as_ptr());
    time("==, both unmapped", &|| black_box(none) == black_box(none));
    time("==, one unmapped", &|| black_box(real) == black_box(none));
    time("==, both mapped", &|| black_box(real) == black_box(real));
    time("cmp of an unmapped one with \"w12345\"", &|| black_box(none).cmp(black_box(b"w12345")).is_lt());
    time("cmp of a mapped one with \"w12345\"", &|| black_box(real).cmp(black_box(b"w12345")).is_lt());
    time("\"w12345\" starts with an unmapped one", &|| black_box(&b"w12345"[..]).starts_with(black_box(none)));
    time("\"w12345\" starts with a mapped one", &|| black_box(&b"w12345"[..]).starts_with(black_box(real)));
}
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(|a| &a[..]) {
        Some("empty") => empty(),
        Some("walk") => walks(&args[1..]),
        Some("rows") => rows(&args[1..]),
        _ => { walks(&[]); println!(); rows(&[]); }
    }
}
