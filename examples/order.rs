//! Measures what the order of rows in a segment costs a search (needs a corpus of one normalised
//! document a line).
//!
//!   order fwd <corpus> <docs> <out.fwd> <queries.tsv>   the forward index the orders are computed from;
//!                                                       appends queries of frequent words to the file
//!   order synth <docs> <out.txt> <queries.tsv>          the engine A/B's synthetic text, and its queries
//!   order perm <fwd> <order> <out.perm>                 the rows' order of arrival (see `perm`)
//!   order build <corpus> <perm> <length|added> <out.seg>
//!   order parts <corpus> <perm> <cuts,...> <out.seg>    a part per cut of the arrival order, merged as a build
//!                                                       merges (PREPARED=1: as an inserter and VACUUM do)
//!   order blocks <fwd> <perm> <length|added>            the (term, block) pairs of the order, by the terms' frequency
//!   order plan <rows,...>                              which of a build's files `merge_plan` merges
//!   order bench <seg> <queries.tsv> <label>             instructions and counters by kind of query
//!                                                       (DUMP=<file>: and each query's instructions)
use bitbm25::*;
use std::collections::HashMap;
use std::io::{BufWriter, Write};
use std::time::Instant;

extern "C" {
    fn proc_pid_rusage(pid: i32, flavor: i32, buffer: *mut u64) -> i32;
    fn getpid() -> i32;
}

/// (instructions, cycles, peak footprint) of this process, all threads.
fn usage() -> (u64, u64, u64) {
    let mut b = [0u64; 64];
    // SAFETY: a buffer larger than rusage_info_v4; flavor 4 is RUSAGE_INFO_V4
    assert_eq!(unsafe { proc_pid_rusage(getpid(), 4, b.as_mut_ptr()) }, 0);
    (b[31], b[32], b[30])
}

struct Rng(u64);
impl Rng {
    fn new(seed: u64) -> Rng {
        Rng(0x9e3779b97f4a7c15 ^ (seed + 1).wrapping_mul(0xD1B54A32D192ED03))
    }
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0.wrapping_mul(0x2545F4914F6CDD1D)
    }
    fn below(&mut self, n: usize) -> usize {
        ((self.next() >> 32) as usize * n) >> 32
    }
    fn shuffle<T>(&mut self, v: &mut [T]) {
        for i in (1..v.len()).rev() {
            v.swap(i, self.below(i + 1));
        }
    }
}

/// Every document's distinct terms with their counts.
struct Fwd {
    df: Vec<u32>,
    dl: Vec<u32>,
    at: Vec<u64>,
    terms: Vec<u32>,
    tfs: Vec<u8>, // capped at 255
}

fn bytes_of<T>(v: &[T]) -> &[u8] {
    // SAFETY: plain integers
    unsafe { std::slice::from_raw_parts(v.as_ptr().cast(), std::mem::size_of_val(v)) }
}

fn take<T: Copy>(bytes: &[u8], at: &mut usize) -> Vec<T> {
    let n = u64::from_le_bytes(bytes[*at..*at + 8].try_into().unwrap()) as usize;
    let size = n * std::mem::size_of::<T>();
    let mut v: Vec<T> = Vec::with_capacity(n);
    // SAFETY: plain integers, n of them reserved, copied as bytes
    unsafe {
        std::ptr::copy_nonoverlapping(bytes[*at + 8..*at + 8 + size].as_ptr(), v.as_mut_ptr().cast(), size);
        v.set_len(n);
    }
    *at += 8 + size;
    v
}

impl Fwd {
    fn n(&self) -> usize {
        self.dl.len()
    }
    fn doc(&self, d: u32) -> impl Iterator<Item = (u32, u8)> + '_ {
        let r = self.at[d as usize] as usize..self.at[d as usize + 1] as usize;
        self.terms[r.clone()].iter().copied().zip(self.tfs[r].iter().copied())
    }
    fn save(&self, path: &str) {
        let mut f = BufWriter::new(std::fs::File::create(path).unwrap());
        for (n, b) in [(self.df.len(), bytes_of(&self.df)), (self.dl.len(), bytes_of(&self.dl)), (self.at.len(), bytes_of(&self.at)), (self.terms.len(), bytes_of(&self.terms)), (self.tfs.len(), &self.tfs[..])] {
            f.write_all(&(n as u64).to_le_bytes()).unwrap();
            f.write_all(b).unwrap();
        }
        f.flush().unwrap();
    }
    fn load(path: &str) -> Fwd {
        let b = std::fs::read(path).unwrap();
        let mut at = 0;
        Fwd { df: take(&b, &mut at), dl: take(&b, &mut at), at: take(&b, &mut at), terms: take(&b, &mut at), tfs: take(&b, &mut at) }
    }
    /// BM25's idf over this corpus.
    fn idf(&self, t: u32) -> f64 {
        let (n, df) = (self.n() as f64, self.df[t as usize] as f64);
        (1.0 + (n - df + 0.5) / (df + 0.5)).ln()
    }
}

fn read_lines(path: &str) -> (String, Vec<(usize, usize)>) {
    let text = std::fs::read_to_string(path).unwrap();
    let (mut lines, mut a) = (Vec::new(), 0);
    for (i, b) in text.bytes().enumerate() {
        if b == b'\n' {
            lines.push((a, i));
            a = i + 1;
        }
    }
    (text, lines)
}

fn fwd(corpus: &str, docs: usize, out: &str, queries: &str) {
    let (text, lines) = read_lines(corpus);
    let mut ids: HashMap<&str, u32> = HashMap::new();
    let mut f = Fwd { df: vec![], dl: vec![], at: vec![0], terms: vec![], tfs: vec![] };
    let mut names: Vec<&str> = Vec::new();
    let mut doc: Vec<u32> = Vec::new();
    for &(a, b) in lines.iter().take(docs) {
        doc.clear();
        for w in text[a..b].split(' ').filter(|w| !w.is_empty()) {
            let next = ids.len() as u32;
            let t = *ids.entry(w).or_insert(next);
            if t == next {
                names.push(w);
                f.df.push(0);
            }
            doc.push(t);
        }
        f.dl.push(doc.len() as u32);
        doc.sort_unstable();
        for run in doc.chunk_by(|a, b| a == b) {
            f.df[run[0] as usize] += 1;
            f.terms.push(run[0]);
            f.tfs.push(run.len().min(255) as u8);
        }
        f.at.push(f.terms.len() as u64);
    }
    f.save(out);
    // queries of frequent words: each of the 40 most frequent alone, and 200 sets of three among the 300
    let mut by: Vec<u32> = (0..names.len() as u32).collect();
    by.sort_unstable_by_key(|&t| (std::cmp::Reverse(f.df[t as usize]), t));
    let mut q = std::fs::OpenOptions::new().append(true).create(true).open(queries).unwrap();
    for &t in by.iter().take(40) {
        writeln!(q, "one\t{}", names[t as usize]).unwrap();
    }
    let mut r = Rng::new(7);
    for _ in 0..200 {
        let mut s: Vec<usize> = Vec::new();
        while s.len() < 3 {
            let i = r.below(300);
            if !s.contains(&i) {
                s.push(i);
            }
        }
        writeln!(q, "common\t{}", s.iter().map(|&i| names[by[i] as usize]).collect::<Vec<_>>().join(" ")).unwrap();
    }
    println!("{} docs {} terms {} postings {} tokens", f.n(), f.df.len(), f.terms.len(), f.dl.iter().map(|&d| d as u64).sum::<u64>());
}

/// The engine A/B's text (bench/engine_ab/main.rs).
fn synth(docs: usize, out: &str) {
    let mut x = 0x9e3779b97f4a7c15u64;
    let mut next = || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    let mut f = BufWriter::new(std::fs::File::create(out).unwrap());
    for _ in 0..docs {
        let n = 30 + (next() % 90) as usize;
        let mut s = String::new();
        for i in 0..n {
            let u = (next() % 1_000_000) as f64 / 1e6;
            s.push_str(&format!("{}w{}", if i > 0 { " " } else { "" }, 60_000f64.powf(u) as u64));
        }
        writeln!(f, "{s}").unwrap();
    }
}

// ---- recursive graph bisection ----

struct Side {
    l: Vec<u32>,
    r: Vec<u32>,
    gain: Vec<f32>,
    touched: Vec<u32>,
}

/// The postings a bisection looks at: terms of at least `min` and at most half the documents.
struct Graph {
    at: Vec<u64>,
    terms: Vec<u32>,
    n_terms: usize,
}

impl Graph {
    fn new(f: &Fwd, min: u32, max: f64) -> Graph {
        let mut id = vec![u32::MAX; f.df.len()];
        let mut n_terms = 0;
        for (t, &df) in f.df.iter().enumerate() {
            if df >= min && (df as f64) <= max * f.n() as f64 {
                id[t] = n_terms;
                n_terms += 1;
            }
        }
        let mut g = Graph { at: vec![0], terms: Vec::new(), n_terms: n_terms as usize };
        for d in 0..f.n() as u32 {
            g.terms.extend(f.doc(d).map(|(t, _)| id[t as usize]).filter(|&t| t != u32::MAX));
            g.at.push(g.terms.len() as u64);
        }
        g
    }
    fn doc(&self, d: u32) -> &[u32] {
        &self.terms[self.at[d as usize] as usize..self.at[d as usize + 1] as usize]
    }
}

/// Orders `docs` so that documents sharing terms are near one another: halves, swaps the pairs of
/// documents that make the halves' lists cheapest to code, and goes on in each half down to `leaf`.
fn bisect(g: &Graph, docs: &mut [u32], leaf: usize, iters: usize, threads: usize, s: &mut Side) {
    if docs.len() <= leaf {
        return;
    }
    // halves of whole blocks, so a leaf is one
    let half = (docs.len() / 2).div_ceil(leaf) * leaf;
    let half = if half >= docs.len() { docs.len() / 2 } else { half };
    let (nl, nr) = (half as f32, (docs.len() - half) as f32);
    let cost = |d: u32, n: f32| d as f32 * (n / (d as f32 + 1.0)).log2();
    let mut order: (Vec<(f32, u32)>, Vec<(f32, u32)>) = (Vec::with_capacity(half), Vec::with_capacity(docs.len() - half));
    for &t in docs[..half].iter().flat_map(|&d| g.doc(d)) {
        if s.l[t as usize] == 0 && s.r[t as usize] == 0 { s.touched.push(t); }
        s.l[t as usize] += 1;
    }
    for &t in docs[half..].iter().flat_map(|&d| g.doc(d)) {
        if s.l[t as usize] == 0 && s.r[t as usize] == 0 { s.touched.push(t); }
        s.r[t as usize] += 1;
    }
    for it in 0..iters {
        // gain of moving one of the term's documents left to right; right to left is kept beside it
        let gains = |s: &mut Side, right: bool| {
            for &t in &s.touched {
                let (l, r) = (s.l[t as usize], s.r[t as usize]);
                let now = cost(l, nl) + cost(r, nr);
                s.gain[t as usize] = match right {
                    false if l > 0 => now - cost(l - 1, nl) - cost(r + 1, nr),
                    true if r > 0 => now - cost(l + 1, nl) - cost(r - 1, nr),
                    _ => 0.0,
                };
            }
        };
        let of = |s: &Side, d: u32| g.doc(d).iter().map(|&t| s.gain[t as usize]).sum::<f32>();
        order.0.clear();
        order.1.clear();
        gains(s, false);
        order.0.extend(docs[..half].iter().map(|&d| (of(s, d), d)));
        gains(s, true);
        order.1.extend(docs[half..].iter().map(|&d| (of(s, d), d)));
        let by = |a: &(f32, u32), b: &(f32, u32)| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1));
        order.0.sort_unstable_by(by);
        order.1.sort_unstable_by(by);
        let mut swaps = 0;
        for i in 0..order.0.len().min(order.1.len()) {
            let (a, b) = (order.0[i], order.1[i]);
            if a.0 + b.0 <= it as f32 * 0.5 {
                break; // (the bar rises, so that documents don't swing between the halves)
            }
            for &t in g.doc(a.1) { s.l[t as usize] -= 1; s.r[t as usize] += 1; }
            for &t in g.doc(b.1) { s.l[t as usize] += 1; s.r[t as usize] -= 1; }
            (order.0[i].1, order.1[i].1) = (b.1, a.1);
            swaps += 1;
        }
        docs[..half].iter_mut().zip(&order.0).for_each(|(d, o)| *d = o.1);
        docs[half..].iter_mut().zip(&order.1).for_each(|(d, o)| *d = o.1);
        if swaps * 1000 < docs.len() {
            break;
        }
    }
    for t in s.touched.drain(..) {
        (s.l[t as usize], s.r[t as usize]) = (0, 0);
    }
    drop(order);
    // each half as it stood, by id: the next level starts from the table's own order
    let (a, b) = docs.split_at_mut(half);
    a.sort_unstable();
    b.sort_unstable();
    if threads > 1 && a.len() > 4096 {
        std::thread::scope(|sc| {
            sc.spawn(|| bisect(g, a, leaf, iters, threads / 2, &mut Side::new(g.n_terms)));
            bisect(g, b, leaf, iters, threads - threads / 2, s);
        });
    } else {
        bisect(g, a, leaf, iters, 1, s);
        bisect(g, b, leaf, iters, 1, s);
    }
}

impl Side {
    fn new(n: usize) -> Side {
        Side { l: vec![0; n], r: vec![0; n], gain: vec![0.0; n], touched: Vec::new() }
    }
}

/// Bisects each run of equal `key` in `rows` (sorted by it), `threads` at once.
fn bisect_runs(g: &Graph, rows: &mut [u32], key: &(dyn Fn(u32) -> u32 + Sync), leaf: usize, iters: usize, threads: usize) {
    let mut runs: Vec<&mut [u32]> = rows.chunk_by_mut(|&a, &b| key(a) == key(b)).collect();
    runs.sort_by_key(|r| r.len()); // popped largest first
    let runs = std::sync::Mutex::new(runs);
    std::thread::scope(|sc| {
        for _ in 0..threads {
            sc.spawn(|| {
                let mut s = Side::new(g.n_terms);
                loop {
                    let Some(r) = runs.lock().unwrap().pop() else { break };
                    bisect(g, r, leaf, iters, 1, &mut s);
                }
            });
        }
    });
}

/// The rows in their order of arrival. With order=length the segment sorts them by length and this
/// breaks its ties; with order=added it is the segment's order (names that start with `w-`).
/// `c<s>/` before a name takes lengths in classes of a 2^-s-th of a power of two (an order=added
/// segment: write it `w-c<s>/`), and `e<n>/` splits each length's rows by where they are in the table,
/// in n stretches, before the order applies.
fn perm(f: &Fwd, spec: &str) -> Vec<u32> {
    let (mut inner, mut cls, mut eras) = (spec, None, 1usize);
    while let Some((x, rest)) = inner.split_once('/') {
        let x = x.trim_start_matches("w-");
        match x.split_at(1) {
            ("c", s) => cls = Some(s.parse::<usize>().unwrap()),
            ("e", n) => eras = n.parse().unwrap(),
            _ => panic!("no group {x}"),
        }
        inner = rest;
    }
    let whole = spec.starts_with("w-");
    let spec = inner;
    let iters: usize = std::env::var("ITERS").ok().and_then(|t| t.parse().ok()).unwrap_or(20);
    let threads: usize = std::env::var("THREADS").ok().and_then(|t| t.parse().ok()).unwrap_or(4);
    let min: u32 = std::env::var("MIN_DF").ok().and_then(|t| t.parse().ok()).unwrap_or(16);
    let n = f.n();
    let mut p: Vec<u32> = (0..n as u32).collect();
    let a: Vec<&str> = spec.split(':').collect();
    let num = |i: usize| -> usize { a.get(i).map_or(0, |x| x.parse().unwrap()) };
    let dl = |d: u32| f.dl[d as usize];
    let class = |d: u32, s: usize| { // lengths in steps of a 2^-s-th of a power of two
        let x = dl(d).max(1);
        let e = 31 - x.leading_zeros();
        (e << 8) | if e as usize > s { (x >> (e as usize - s)) & ((1 << s) - 1) } else { (x << (s - e as usize)) & ((1 << s) - 1) }
    };
    let group = |d: u32| -> u32 {
        let l = cls.map_or(dl(d).min(1 << 20), |s| class(d, s));
        l * eras as u32 + (d as usize * eras / n) as u32
    };
    let by_f64 = |p: &mut Vec<u32>, k: &dyn Fn(u32) -> f64| {
        let k: Vec<f64> = (0..n as u32).map(k).collect();
        p.sort_by(|&x, &y| k[x as usize].total_cmp(&k[y as usize]));
    };
    match a[0] {
        "id" | "w-id" => {}
        "rand" | "w-rand" => Rng::new(num(1) as u64).shuffle(&mut p),
        // par:<participants>:<rows a chunk>:<seed>: chunks dealt to whoever is free, participant by participant
        "par" => {
            let (k, chunk, mut r) = (num(1), num(2), Rng::new(num(3) as u64));
            let speed: Vec<usize> = (0..k).map(|_| 60 + r.below(40)).collect();
            let mut of: Vec<Vec<u32>> = vec![Vec::new(); k];
            let total: usize = speed.iter().sum();
            for c in p.chunks(chunk) {
                let (mut x, mut w) = (r.below(total), 0);
                while x >= speed[w] { x -= speed[w]; w += 1; }
                of[w].extend_from_slice(c);
            }
            p = of.concat();
        }
        // a scan that starts part way through the table and wraps (synchronize_seqscans)
        "wrap" => p.rotate_left(n * num(1) / 100),
        // the rarest term of at least <min df>
        "rare" => {
            let least = num(1) as u32;
            let k: Vec<(u32, u32)> = (0..n as u32).map(|d| f.doc(d).map(|(t, _)| (f.df[t as usize], t)).filter(|x| x.0 >= least).min().unwrap_or((u32::MAX, 0))).collect();
            p.sort_by_key(|&d| k[d as usize]);
        }
        "distinct" => p.sort_by_key(|&d| f.at[d as usize + 1] - f.at[d as usize]),
        // what the terms of more than a <x>th of the rows score in it, all together, best first
        "impact" => {
            let least = (n / num(1)) as u32;
            let avg = f.dl.iter().map(|&d| d as f64).sum::<f64>() / n as f64;
            by_f64(&mut p, &|d| -f.doc(d).filter(|x| f.df[x.0 as usize] >= least).map(|(t, tf)| f.idf(t) * 2.2 * tf as f64 / (tf as f64 + 1.2 * (0.25 + 0.75 * dl(d) as f64 / avg))).sum::<f64>());
        }
        // which of the <k> terms nearest to half the rows it has, in Gray code
        "sig" => {
            let mut t: Vec<u32> = (0..f.df.len() as u32).collect();
            t.sort_by_key(|&t| ((f.df[t as usize] as i64 * 2 - n as i64).abs(), t));
            t.truncate(num(1));
            let bit: HashMap<u32, usize> = t.iter().enumerate().map(|(i, &t)| (t, i)).collect();
            let k: Vec<u64> = (0..n as u32).map(|d| {
                let g = f.doc(d).filter_map(|x| bit.get(&x.0)).fold(0u64, |m, &i| m | 1 << (63 - i));
                (0..6).fold(g, |b, s| b ^ b >> (1 << s)) // Gray to binary
            }).collect();
            p.sort_by_key(|&d| k[d as usize]);
        }
        // bp or bp:<leaf>: bisected inside each length (or class, or stretch)
        "bp" => {
            p.sort_by_key(|&d| group(d));
            bisect_runs(&Graph::new(f, min, 0.5), &mut p, &group, num(1).max(64), iters, threads);
        }
        // sigi:<k>: as sig, of the terms that tell most apart, weighted by what they score
        "sigi" => {
            let h = |t: u32| { let x = f.df[t as usize] as f64 / n as f64; -(x * x.log2() + (1.0 - x).max(1e-12) * (1.0 - x).max(1e-12).log2()) * f.idf(t) };
            let mut t: Vec<u32> = (0..f.df.len() as u32).collect();
            t.sort_by(|&a, &b| h(b).total_cmp(&h(a)).then(a.cmp(&b)));
            t.truncate(num(1));
            let bit: HashMap<u32, usize> = t.iter().enumerate().map(|(i, &t)| (t, i)).collect();
            let k: Vec<u64> = (0..n as u32).map(|d| {
                let g = f.doc(d).filter_map(|x| bit.get(&x.0)).fold(0u64, |m, &i| m | 1 << (63 - i));
                (0..6).fold(g, |b, s| b ^ b >> (1 << s))
            }).collect();
            p.sort_by_key(|&d| k[d as usize]);
        }
        // tree:<0|1>: each length's rows split by the term that tells most of them apart (1: weighted
        // by what it scores), then each half by its own, down to a block
        "tree" => {
            p.sort_by_key(|&d| group(d));
            let g = Graph::new(f, min, 1.0);
            let w: Vec<f32> = (0..f.df.len() as u32).filter(|&t| f.df[t as usize] >= min).map(|t| if num(1) == 1 { f.idf(t) as f32 } else { 1.0 }).collect();
            let mut count = vec![0u32; g.n_terms];
            for run in p.chunk_by_mut(|&a, &b| group(a) == group(b)) {
                split(&g, run, &w, &mut count, true);
            }
        }
        // w-bp: bisected whole; w-bp:<leaf>: down to <leaf> rows, each leaf by length
        "w-bp" => {
            let g = Graph::new(f, min, 0.5);
            let leaf = num(1).max(64);
            bisect(&g, &mut p, leaf, iters, threads, &mut Side::new(g.n_terms));
            if a.len() > 1 {
                p.chunks_mut(leaf).for_each(|c| c.sort_by_key(|&d| (dl(d), d)));
            }
        }
        _ => panic!("no order {spec}"),
    }
    if whole && !a[0].starts_with("w-") || eras > 1 {
        p.sort_by_key(|&d| group(d)); // (stable: the order stays inside each group)
    }
    p
}

/// Splits `docs` by the term with the most information about them, those with it on the side of the
/// neighbours that have it (`up`), and goes on in both halves.
fn split(g: &Graph, docs: &mut [u32], w: &[f32], count: &mut [u32], up: bool) {
    if docs.len() <= 64 {
        return;
    }
    let n = docs.len() as f32;
    docs.iter().flat_map(|&d| g.doc(d)).for_each(|&t| count[t as usize] += 1);
    let mut best = (0.0f32, u32::MAX);
    for &t in docs.iter().flat_map(|&d| g.doc(d)) {
        let c = std::mem::take(&mut count[t as usize]) as f32;
        if c > 0.0 && c < n {
            let x = c / n;
            let h = -(x * x.log2() + (1.0 - x) * (1.0 - x).log2()) * w[t as usize];
            if h > best.0 || h == best.0 && t < best.1 {
                best = (h, t);
            }
        }
    }
    if best.1 == u32::MAX {
        return;
    }
    let has = |d: &u32| g.doc(*d).contains(&best.1);
    docs.sort_by_key(|d| has(d) == up); // (stable; Gray: the halves meet on what they share)
    let cut = docs.partition_point(|d| has(d) != up);
    let (a, b) = docs.split_at_mut(cut);
    split(g, a, w, count, true);
    split(g, b, w, count, false);
}

const PAGE: usize = 8000; // a heap page's text

/// Row `i`'s heap address, rows packed into pages by their text's length.
fn tids(lines: &[(usize, usize)]) -> Vec<u64> {
    let (mut page, mut used, mut off) = (0u64, 0, 0u64);
    lines.iter().map(|&(a, b)| {
        let size = (b - a + 60).min(2000); // (a longer one is toasted)
        if used + size > PAGE {
            (page, used, off) = (page + 1, 0, 0);
        }
        used += size;
        off += 1;
        page << 16 | off
    }).collect()
}

fn schema() -> Schema {
    let mut f = FieldSpec::new(Analyzer::whitespace());
    f.positions = true;
    let int = || ColumnSpec::new(ColumnKind::Int, false);
    let mut s = Schema::new(SchemaId::default(), vec![f], vec![int(), int()]);
    s.order_field = Some(0);
    s
}

fn segment(text: &str, lines: &[(usize, usize)], tid: &[u64], rows: &[u32], tuning: &str) -> Segment {
    let mut o = BuildOptions::default();
    o.tuning = format!("order={tuning}");
    o.schema = Some(schema());
    let mut b = Builder::new(o).unwrap();
    for &r in rows {
        let (x, y) = lines[r as usize];
        // a category, and a column that grows with the table (a creation time)
        b.add_row(tid[r as usize], &[Some(TextValue::One(&text[x..y]))], &[Value::Int((r.wrapping_mul(2654435761) >> 22) as i64), Value::Int(r as i64)]).unwrap();
    }
    b.finish().unwrap()
}

fn read_perm(path: &str) -> Vec<u32> {
    std::fs::read(path).unwrap().chunks(4).map(|c| u32::from_le_bytes(c.try_into().unwrap())).collect()
}

fn save(s: &Segment, path: &str) -> u64 {
    let mut f = BufWriter::new(std::fs::File::create(path).unwrap());
    let n = s.write_to(&mut f).unwrap();
    f.flush().unwrap();
    n
}

fn crc(path: &str) -> u64 {
    // FNV over the file's words: to say two files are the same
    std::fs::read(path).unwrap().chunks(8).fold(0xcbf29ce484222325, |h, c| {
        let mut w = [0u8; 8];
        w[..c.len()].copy_from_slice(c);
        (h ^ u64::from_le_bytes(w)).wrapping_mul(0x100000001b3).rotate_left(23)
    })
}

/// A host whose heap has one page in 500 that isn't all visible, and what it was asked.
struct Heap {
    dirty: Vec<u32>, // pages before this one that aren't all visible
    asked: u64,
    fetched: u64,
}

impl Heap {
    fn new(pages: usize) -> Heap {
        let mut r = Rng::new(3);
        let mut dirty = vec![0];
        for _ in 0..pages + 1 {
            dirty.push(dirty.last().unwrap() + (r.below(500) == 0) as u32);
        }
        Heap { dirty, asked: 0, fetched: 0 }
    }
}

impl Visibility for Heap {
    fn all_visible(&mut self, ids: std::ops::RangeInclusive<u64>) -> bool {
        if ids.is_empty() {
            return true; // (a block whose matches the scan left out)
        }
        self.asked += 1;
        let (a, b) = ((ids.start() >> 16) as usize, (ids.end() >> 16) as usize);
        self.dirty[b + 1] == self.dirty[a]
    }
    fn count_visible(&mut self, ids: &[u64]) -> std::io::Result<u64> {
        self.fetched += ids.chunk_by(|a, b| a >> 16 == b >> 16).count() as u64;
        Ok(ids.len() as u64)
    }
}

fn bench(seg: &str, queries: &str, label: &str) {
    let s = Segment::open(seg).unwrap();
    let rows = s.info().rows as i64;
    let parts = vec![Part::new(s.clone(), None)];
    let mut kinds: Vec<(String, Vec<Pred>)> = Vec::new();
    let mut put = |k: &str, p: Pred| match kinds.iter_mut().find(|x| x.0 == k) {
        Some(x) => x.1.push(p),
        None => kinds.push((k.to_string(), vec![p])),
    };
    for line in std::fs::read_to_string(queries).unwrap().lines() {
        let (kind, words) = line.split_once('\t').unwrap();
        let phrase: Vec<String> = words.split(' ').map(str::to_string).collect();
        let mut uniq = phrase.clone();
        uniq.sort_unstable();
        uniq.dedup();
        let terms = || uniq.iter().cloned().map(Query::Term).collect::<Vec<_>>();
        let leaf = |q: Query| Pred::Leaf { field: 0, query: q, weight: Weighting::Bm25 };
        // the newest tenth of the table
        let recent = |q: Query| Pred::And(vec![leaf(q), Pred::Filter(Filter::Cmp { col: 1, op: CmpOp::Ge, value: Value::Int(rows * 9 / 10) })]);
        match kind {
            "or" => {
                put("or", leaf(Query::Or(terms())));
                put("or-recent", recent(Query::Or(terms())));
            }
            "and" => {
                put("and", leaf(Query::And(terms())));
                put("and-recent", recent(Query::And(terms())));
            }
            "phrase" => put("phrase", leaf(Query::Phrase(phrase))),
            "span" => {
                put("span-or", leaf(Query::Or(terms())));
                put("span-and", leaf(Query::And(terms())));
                put("span-phrase", leaf(Query::Phrase(phrase)));
            }
            "one" => put("one", leaf(Query::Term(phrase[0].clone()))),
            "common" => {
                put("common-or", leaf(Query::Or(terms())));
                put("common-and", leaf(Query::And(terms())));
            }
            _ => panic!("kind {kind}"),
        }
    }
    let reps: usize = std::env::var("REPS").ok().and_then(|r| r.parse().ok()).unwrap_or(3);
    let pages = 1 + (0..rows as u64).map(|_| 0).count().max(1); // at most a row a page
    for (kind, preds) in &kinds {
        let make = || preds.iter().map(|p| Search::new(parts.clone(), p.clone()).unwrap()).collect::<Vec<_>>();
        let all = make();
        for mode in ["top10", "count", "visible", "group"] {
            let searches = &all[..if mode == "group" { all.len().min(40) } else { all.len() }]; // (groupings are slow)
            let n = searches.len() as f64;
            if mode != "top10" && !matches!(&kind[..], "or" | "and" | "phrase" | "common-and" | "or-recent" | "and-recent") || mode == "group" && !matches!(&kind[..], "or" | "and") {
                continue;
            }
            let mut heap = Heap::new(pages);
            let mut run = |s: &Search| -> u64 {
                let mix = |h: u64, x: u64| (h ^ x).wrapping_mul(0x100000001b3).rotate_left(17);
                match mode {
                    "top10" => s.top_k(10).unwrap().iter().fold(1, |h, &(id, x)| mix(mix(h, id), x.to_bits() as u64)),
                    "count" => s.count(&mut AllVisible).unwrap(),
                    "visible" => s.count(&mut heap).unwrap(),
                    _ => s.aggregate(&[Agg::Count(None)], &[0], &mut AllVisible).unwrap().groups.len() as u64,
                }
            };
            let (mut instr, mut cycles, mut digest) = (u64::MAX, u64::MAX, 0u64);
            for _ in 0..reps + 1 { // the first pass warms the file's pages
                digest = 0;
                let a = usage();
                for s in searches {
                    digest = digest.wrapping_mul(31).wrapping_add(run(s));
                }
                let b = usage();
                (instr, cycles) = (instr.min(b.0 - a.0), cycles.min(b.1 - a.1));
            }
            // DUMP=<file>: each query's instructions, the least of the passes
            if let (Ok(path), "top10" | "count") = (std::env::var("DUMP"), mode) {
                let mut f = std::fs::OpenOptions::new().create(true).append(true).open(path).unwrap();
                for (i, s) in searches.iter().enumerate() {
                    let one = |_| { let a = usage().0; run(s); usage().0 - a };
                    writeln!(f, "{label}\t{kind}\t{mode}\t{i}\t{}", (0..5).map(one).min().unwrap()).unwrap();
                }
            }
            let counted: Vec<Search> = make().into_iter().take(searches.len()).map(|s| s.with_counters()).collect();
            counted.iter().for_each(|s| { run(s); });
            let c = counted.iter().map(|s| s.counters()).fold([0u64; 4], |x, c| [x[0] + c.blocks_scored, x[1] + c.blocks_skipped_by_bound, x[2] + c.blocks_skipped_by_filter, x[3] + c.rows_scored]);
            let (asked, fetched) = (heap.asked as f64 / (reps + 2) as f64, heap.fetched as f64 / (reps + 2) as f64);
            println!("{label}\t{kind}\t{mode}\t{n}\t{:.2}\t{:.2}\t{:.1}\t{:.1}\t{:.1}\t{:.1}\t{:.1}\t{:.1}\t{digest:016x}", instr as f64 / n / 1e3, cycles as f64 / n / 1e3, c[0] as f64 / n, c[1] as f64 / n, c[2] as f64 / n, c[3] as f64 / n, asked / n, fetched / n);
        }
    }
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let arg = |i: usize| a.get(i).map(String::as_str).expect("see the file header");
    let (t, u) = (Instant::now(), usage());
    let done = |what: String| {
        let v = usage();
        println!("{what}\tseconds {:.1}\tminstr {:.0}\tpeak_mb {:.0}", t.elapsed().as_secs_f64(), (v.0 - u.0) as f64 / 1e6, v.2 as f64 / 1e6);
    };
    match arg(1) {
        "fwd" => fwd(arg(2), arg(3).parse().unwrap(), arg(4), arg(5)),
        "synth" => synth(arg(2).parse().unwrap(), arg(3)),
        "perm" => {
            let f = Fwd::load(arg(2));
            let (t, u) = (Instant::now(), usage());
            let p = perm(&f, arg(3));
            let mut seen = vec![false; p.len()];
            p.iter().for_each(|&d| assert!(!std::mem::replace(&mut seen[d as usize], true)));
            println!("perm\t{}\tseconds {:.1}\tminstr {:.0}", arg(3), t.elapsed().as_secs_f64(), (usage().0 - u.0) as f64 / 1e6);
            std::fs::write(arg(4), bytes_of(&p)).unwrap();
        }
        "blocks" => {
            let f = Fwd::load(arg(2));
            let mut p = read_perm(arg(3));
            if arg(4) == "length" {
                p.sort_by_key(|&d| f.dl[d as usize]);
            }
            // by df: under a 1000th of the rows, a 100th, a 10th, and the rest: postings, blocks
            let (mut last, mut sum) = (vec![u32::MAX; f.df.len()], [[0u64; 2]; 4]);
            for (b, rows) in p.chunks(64).enumerate() {
                for (t, _) in rows.iter().flat_map(|&d| f.doc(d)) {
                    let c = [1000, 100, 10].iter().take_while(|&&x| f.df[t as usize] as usize * x >= f.n()).count();
                    sum[c][0] += 1;
                    if std::mem::replace(&mut last[t as usize], b as u32) != b as u32 {
                        sum[c][1] += 1;
                    }
                }
            }
            println!("blocks\t{}", sum.iter().map(|x| format!("{} {} {:.3}", x[0], x[1], x[1] as f64 / x[0] as f64)).collect::<Vec<_>>().join("\t"));
        }
        "build" => {
            let (text, lines) = read_lines(arg(2));
            let p = read_perm(arg(3));
            let s = segment(&text, &lines, &tids(&lines[..p.len()]), &p, arg(4));
            let n = save(&s, arg(5));
            done(format!("build\t{}\tbytes {n}\tcrc {:016x}", arg(3), crc(arg(5))));
        }
        "parts" => {
            let (text, lines) = read_lines(arg(2));
            let p = read_perm(arg(3));
            let tid = tids(&lines[..p.len()]);
            let mut cuts: Vec<usize> = arg(4).split(',').filter(|c| !c.is_empty()).map(|c| c.parse().unwrap()).collect();
            cuts.push(p.len());
            let (mut parts, mut from) = (Vec::new(), 0);
            for (i, &to) in cuts.iter().enumerate() {
                let path = format!("{}.p{i}", arg(5));
                save(&segment(&text, &lines, &tid, &p[from..to], "length"), &path);
                parts.push(path);
                from = to;
            }
            let u = usage();
            let t = Instant::now();
            let open: Vec<Part> = parts.iter().map(|p| Part::new(Segment::open(p).unwrap(), None)).collect();
            let mut f = BufWriter::new(std::fs::File::create(arg(5)).unwrap());
            let dir = std::path::Path::new(arg(5)).parent().unwrap();
            // PREPARED=1: the inserter's and VACUUM's merge, else the build's
            let bytes = if std::env::var("PREPARED").is_ok() {
                let a = Merge::new(open).unwrap().scratch(dir).prepare().unwrap().assemble().unwrap();
                a.copy_to(&mut f, &|| false).unwrap();
                a.len()
            } else {
                Merge::new(open).unwrap().scratch(dir).write_to(&mut f).unwrap().bytes
            };
            f.flush().unwrap();
            let v = usage();
            println!("merge\t{}\tbytes {}\tcrc {:016x}\tseconds {:.1}\tminstr {:.0}", arg(3), bytes, crc(arg(5)), t.elapsed().as_secs_f64(), (v.0 - u.0) as f64 / 1e6);
            parts.iter().for_each(|p| std::fs::remove_file(p).unwrap());
        }
        "plan" => {
            let rows = arg(2).split(',').map(|r| SegmentStats::new(r.parse().unwrap(), 0, 1)).collect::<Vec<_>>();
            println!("plan\t{}\t{:?}", arg(2), merge_plan(&rows, 0.2));
        }
        "bench" => bench(arg(2), arg(3), arg(4)),
        x => panic!("no command {x}"),
    }
}
