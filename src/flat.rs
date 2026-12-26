//! Groups held in words of 8 bytes: where every key is a column whose values are one word each, and
//! every aggregate a count, an integer sum or average, or an extreme of such a column. A group is one
//! run of words in a vector: 48 bytes for a count and a sum by one key, and some 16 more in the
//! table that finds it, where an entry of `Groups`, whose states fit every aggregate, takes several
//! hundred, in three allocations.

use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;
use std::io;
use std::sync::Arc;

use crate::agg::{self, Agg, AggOutput, AggState, BigSum, Finished, Group, Sum};
use crate::meter::{buffer_of, reserved, Meter};
use crate::{ColumnKind, ColumnSpec, GroupKey, Value};

/// A value of a kind that `one_word` takes, or a float, in 8 bytes; None for NULL alone. Equal values
/// have one code.
#[inline]
pub(crate) fn code_of(v: &Value) -> Option<u64> {
    match *v {
        Value::Int(x) | Value::Time(x) => Some(x as u64),
        Value::Date(x) => Some(x as u64),
        Value::Bool(x) => Some(x as u64),
        Value::Float(x) if x.is_nan() => Some(f64::NAN.to_bits()),
        Value::Float(x) => Some((x + 0.0).to_bits()), // (-0.0 with 0.0)
        _ => {
            debug_assert!(*v == Value::Null, "{v:?} has no code");
            None
        }
    }
}

/// The value of `code` in a column of `kind`.
#[inline]
pub(crate) fn value_of(kind: &ColumnKind, code: u64) -> Value<'static> {
    match kind {
        ColumnKind::Date => Value::Date(code as i32),
        ColumnKind::Timestamp | ColumnKind::TimestampTz => Value::Time(code as i64),
        ColumnKind::Bool => Value::Bool(code != 0),
        ColumnKind::Float => Value::Float(f64::from_bits(code)),
        _ => Value::Int(code as i64),
    }
}

/// Whether equal values of column `c` are one value, which `code_of` and `value_of` turn into 8 bytes
/// and back. (Codes order as their values do, as signed integers.)
pub(crate) fn one_word(c: &ColumnSpec) -> bool {
    !c.multi && matches!(c.kind, ColumnKind::Int | ColumnKind::Date | ColumnKind::Timestamp | ColumnKind::TimestampTz | ColumnKind::Bool)
}

/// Codes' hash, of which every bit depends on every bit of the code and no two codes have the same;
/// and how many of its top bits the codes at hand share, from the splits before.
#[derive(Clone, Copy)]
pub(crate) struct Mix {
    seed: u64,
    used: u32,
}

impl Mix {
    pub(crate) fn new() -> Mix {
        Mix { seed: RandomState::new().hash_one(0), used: 0 }
    }

    #[inline]
    pub(crate) fn of(self, code: u64) -> u64 {
        // (MurmurHash3's finalizer)
        let mut h = code ^ self.seed;
        h = (h ^ h >> 33).wrapping_mul(0xff51_afd7_ed55_8ccd);
        h = (h ^ h >> 33).wrapping_mul(0xc4ce_b9fe_1a85_ec53);
        h ^ h >> 33
    }

    /// For the codes that one of `parts` got.
    pub(crate) fn after(self, parts: usize) -> Mix {
        Mix { used: self.used + parts.trailing_zeros(), ..self }
    }

    /// Which of `parts`, a power of two, `code` goes to: the next bits. (Once all are used the codes at
    /// hand are one code.)
    #[inline]
    pub(crate) fn part(self, code: u64, parts: usize) -> usize {
        (self.of(code).checked_shl(self.used).unwrap_or(0) >> (64 - parts.trailing_zeros())) as usize
    }
}

impl BuildHasher for Mix {
    type Hasher = Mixed;
    fn build_hasher(&self) -> Mixed {
        Mixed(*self, 0)
    }
}

pub(crate) struct Mixed(Mix, u64);

impl std::hash::Hasher for Mixed {
    fn finish(&self) -> u64 {
        self.1
    }
    fn write(&mut self, _: &[u8]) {
        unreachable!("codes are hashed as u64s")
    }
    fn write_u64(&mut self, code: u64) {
        // (a table takes its tags from the top bits, which are the ones used)
        self.1 = self.0.of(code).rotate_left(32);
    }
}

/// The most key columns: more are grouped by `Groups`.
const MAX_KEYS: usize = 8;

/// The top bits of the word after a group's keys say which of them are NULL, the others count its rows.
const NULLS: u32 = 64 - MAX_KEYS as u32;

/// What a group keeps for an aggregate, in its words from the given one on.
#[derive(Clone, Copy)]
enum Keep {
    /// One word: the rows.
    Rows(usize),
    /// One word: the column's values that aren't NULL.
    Count(usize, u16),
    /// Three words: such values, and their sum's halves.
    Sum(usize, u16),
    /// Two words: such values, and the least of them.
    Least(usize, u16),
    /// ... and the greatest.
    Greatest(usize, u16),
}

/// How a call's groups are held in words: each is `width` of them, its keys' codes (0 for NULL), which
/// keys are NULL with its rows, and what its aggregates keep.
pub(crate) struct Plan {
    keys: Vec<(u16, ColumnKind)>,
    keep: Vec<(Keep, ColumnKind)>, // per aggregate; its column's kind
    width: usize,
}

impl Plan {
    /// None where a key or an aggregate needs more than words.
    #[inline(never)]
    pub(crate) fn of(aggs: &[Agg], keys: &[GroupKey], columns: &[ColumnSpec]) -> Option<Plan> {
        if keys.len() > MAX_KEYS {
            return None;
        }
        let word = |c: u16| Some(&columns[c as usize]).filter(|s| one_word(s)).map(|s| s.kind.clone());
        let keys = keys.iter().map(|k| if let GroupKey::Column(c) = k { Some((*c, word(*c)?)) } else { None }).collect::<Option<Vec<_>>>()?;
        let mut width = keys.len() + 1;
        let keep = aggs.iter().map(|a| {
            let at = width;
            let (keep, kind, words) = match *agg::base_agg(a) {
                Agg::Count(None) => (Keep::Rows(at), ColumnKind::Int, 1),
                Agg::Count(Some(c)) => (Keep::Count(at, c), word(c)?, 1),
                Agg::Sum(c) | Agg::Avg(c) => (Keep::Sum(at, c), word(c).filter(|k| *k == ColumnKind::Int)?, 3),
                Agg::Min(c) => (Keep::Least(at, c), word(c)?, 2),
                Agg::Max(c) => (Keep::Greatest(at, c), word(c)?, 2),
                _ => return None,
            };
            width += words;
            Some((keep, kind))
        });
        let keep = keep.collect::<Option<Vec<_>>>()?;
        Some(Plan { keys, keep, width })
    }

    /// A row's key, whose columns' codes `code` has: a word each, and which of them are NULL.
    #[inline]
    fn key(&self, code: &dyn Fn(u16) -> Option<u64>) -> ([u64; MAX_KEYS], u64) {
        let (mut key, mut nulls) = ([0; MAX_KEYS], 0);
        for (i, (c, _)) in self.keys.iter().enumerate() {
            match code(*c) {
                Some(x) => key[i] = x,
                None => nulls |= 1 << i,
            }
        }
        (key, nulls)
    }

    /// `key` as bytes: its words, then which are NULL.
    #[inline]
    pub(crate) fn key_into(&self, code: &dyn Fn(u16) -> Option<u64>, out: &mut Vec<u8>) {
        let (key, nulls) = self.key(code);
        key[..self.keys.len()].iter().chain([&nulls]).for_each(|w| out.extend_from_slice(&w.to_ne_bytes()));
    }
}

/// The hash of a key that `Plan::key_into` made.
#[inline]
pub(crate) fn hash_words(mix: Mix, key: &[u8]) -> u64 {
    key.chunks_exact(8).fold(0, |h, w| mix.of(h ^ u64::from_ne_bytes(w.try_into().expect("8 bytes"))))
}

/// The groups of one call.
pub(crate) struct Flat {
    plan: Arc<Plan>,
    words: Vec<u64>,
    table: Vec<u64>, // open addressing: 0, or the top half of a key's hash above its group's number from 1
    mix: Mix,
}

impl Flat {
    pub(crate) fn new(plan: Arc<Plan>) -> Flat {
        Flat { plan, words: Vec::new(), table: Vec::new(), mix: Mix::new() }
    }

    pub(crate) fn len(&self) -> usize {
        self.words.len() / self.plan.width
    }

    fn hash(mix: Mix, key: &[u64], nulls: u64) -> u64 {
        key.iter().fold(nulls, |h, &x| mix.of(h ^ x))
    }

    /// Adds a row: `code` has its columns' codes, `pass` says which aggregates' FILTERs hold.
    #[inline]
    pub(crate) fn add(&mut self, code: &dyn Fn(u16) -> Option<u64>, pass: &dyn Fn(usize) -> bool, m: &mut Meter) -> io::Result<()> {
        let k = self.plan.keys.len();
        let (key, nulls) = self.plan.key(code);
        let at = self.place(&key[..k], nulls, m)?;
        let group = &mut self.words[at..at + self.plan.width];
        group[k] += 1;
        for (i, (keep, _)) in self.plan.keep.iter().enumerate() {
            if !pass(i) {
                continue;
            }
            match *keep {
                Keep::Rows(w) => group[w] += 1,
                Keep::Count(w, c) => group[w] += code(c).is_some() as u64,
                Keep::Sum(w, c) => {
                    if let Some(x) = code(c) {
                        // (2^64 values of 2^63 don't pass an i128)
                        let sum = sum_at(&group[w + 1..]) + x as i64 as i128;
                        group[w] += 1;
                        (group[w + 1], group[w + 2]) = (sum as u64, (sum >> 64) as u64);
                    }
                }
                Keep::Least(w, c) => {
                    if let Some(x) = code(c) {
                        if group[w] == 0 || (x as i64) < group[w + 1] as i64 {
                            group[w + 1] = x;
                        }
                        group[w] += 1;
                    }
                }
                Keep::Greatest(w, c) => {
                    if let Some(x) = code(c) {
                        if group[w] == 0 || (x as i64) > group[w + 1] as i64 {
                            group[w + 1] = x;
                        }
                        group[w] += 1;
                    }
                }
            }
        }
        Ok(())
    }

    /// Where the words of the group of `key` begin: its own, or a new group's.
    #[inline]
    fn place(&mut self, key: &[u64], nulls: u64, m: &mut Meter) -> io::Result<usize> {
        let (k, h) = (key.len(), Flat::hash(self.mix, key, nulls));
        if !self.table.is_empty() {
            let mut i = h as usize & (self.table.len() - 1);
            while self.table[i] != 0 {
                let e = self.table[i];
                if e >> 32 == h >> 32 {
                    let at = (e as u32 as usize - 1) * self.plan.width;
                    if self.words[at + k] >> NULLS == nulls && self.words[at..at + k].iter().zip(key).all(|(x, y)| x == y) {
                        return Ok(at);
                    }
                }
                i = (i + 1) & (self.table.len() - 1);
            }
        }
        self.new_group(key, nulls, h, m)
    }

    #[inline(never)]
    fn new_group(&mut self, key: &[u64], nulls: u64, h: u64, m: &mut Meter) -> io::Result<usize> {
        let n = self.len();
        if (n + 1) * 4 > self.table.len() * 3 {
            // the table is made again from the groups, at the size they need: the old one goes first
            m.give(buffer_of(&self.table));
            let size = ((n + 1) * 4 / 3 + 1).next_power_of_two().max(16);
            self.table = Vec::new();
            let mut table = m.exact(size)?;
            table.resize(size, 0);
            self.table = table;
            for (i, g) in self.words.chunks_exact(self.plan.width).enumerate() {
                let h = Flat::hash(self.mix, &g[..key.len()], g[key.len()] >> NULLS);
                enter(&mut self.table, h, i);
            }
        }
        if n >= u32::MAX as usize {
            return Err(m.refusal(0));
        }
        m.room(&mut self.words, self.plan.width)?;
        self.words.extend_from_slice(key);
        self.words.push(nulls << NULLS);
        self.words.resize((n + 1) * self.plan.width, 0);
        enter(&mut self.table, h, n);
        Ok(n * self.plan.width)
    }

    /// The rows added.
    #[inline(never)]
    pub(crate) fn rows(&self) -> u64 {
        self.words.chunks_exact(self.plan.width).map(|g| g[self.plan.keys.len()] << MAX_KEYS >> MAX_KEYS).sum()
    }

    fn key(&self, i: usize) -> io::Result<Vec<Value<'static>>> {
        let g = &self.words[i * self.plan.width..];
        let nulls = g[self.plan.keys.len()] >> NULLS;
        let mut key = reserved(self.plan.keys.len())?;
        key.extend(self.plan.keys.iter().enumerate().map(|(i, (_, kind))| if nulls >> i & 1 == 1 { Value::Null } else { value_of(kind, g[i]) }));
        Ok(key)
    }

    /// The key of the group with the most rows, as `Plan::key_into` makes it. None without groups.
    #[inline(never)]
    pub(crate) fn largest(&self) -> Option<Vec<u8>> {
        let rows = |i: usize| self.words[i * self.plan.width + self.plan.keys.len()] << MAX_KEYS;
        let i = (0..self.len()).max_by_key(|&i| rows(i))?;
        let key = &self.words[i * self.plan.width..][..self.plan.keys.len() + 1];
        let (nulls, codes) = key.split_last().expect("a word more than the keys");
        Some(codes.iter().chain([&(nulls >> NULLS)]).flat_map(|w| w.to_ne_bytes()).collect())
    }

    /// Group `i`'s output row.
    fn group(&self, i: usize) -> io::Result<Group> {
        let g = &self.words[i * self.plan.width..(i + 1) * self.plan.width];
        let mut states = reserved(self.plan.keep.len())?;
        for (keep, kind) in &self.plan.keep {
            states.push(match *keep {
                Keep::Rows(w) | Keep::Count(w, _) => AggState { count: g[w], ..Default::default() },
                Keep::Sum(w, _) => AggState { count: g[w], sum: (g[w] > 0).then(|| Sum::Exact(exact(sum_at(&g[w + 1..])))), ..Default::default() },
                Keep::Least(w, _) => AggState { count: g[w], min: (g[w] > 0).then(|| value_of(kind, g[w + 1])), ..Default::default() },
                Keep::Greatest(w, _) => AggState { count: g[w], max: (g[w] > 0).then(|| value_of(kind, g[w + 1])), ..Default::default() },
            });
        }
        Ok(Group { key: self.key(i)?, rows: g[self.plan.keys.len()] << MAX_KEYS >> MAX_KEYS, states })
    }
}

impl Flat {
    /// The groups' output rows, made one at a time, in no order.
    pub(crate) fn made(self) -> impl Iterator<Item = io::Result<Group>> {
        (0..self.len()).map(move |i| self.group(i))
    }

    /// The output, sorted by `cmp_tuple`, as `Groups::finish` gives it.
    #[inline(never)]
    pub(crate) fn finish(mut self, m: &mut Meter) -> io::Result<Finished> {
        use std::mem::size_of;
        m.give(buffer_of(&self.table));
        self.table = Vec::new();
        let (n, k) = (self.len(), self.plan.keys.len());
        // each group's first key, to sort by without a look at the group, and its number
        let mut order: Vec<(u64, u32)> = m.exact(n)?;
        order.extend(self.words.chunks_exact(self.plan.width).zip(0..).map(|(g, i)| (if g[k] >> NULLS & 1 == 1 { u64::MAX } else { g[0] ^ 1 << 63 }, i)));
        order.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| self.cmp(a.1, b.1)));
        let sums = self.plan.keep.iter().filter(|x| matches!(x.0, Keep::Sum(..))).count();
        let row = size_of::<Group>() + k * size_of::<Value>() + self.plan.keep.len() * size_of::<AggState>() + sums * 16;
        let more = n.saturating_mul(row);
        let need = m.used().saturating_add(more);
        let whole = !m.passes(more);
        let mut made = order.into_iter().map(move |(_, i)| self.group(i as usize));
        if !whole {
            return Ok(Finished::Each { need, groups: Box::new(made) });
        }
        m.take(more)?;
        let mut groups = reserved(n)?;
        made.try_for_each(|g| Ok::<_, io::Error>(groups.push(g?)))?;
        Ok(Finished::Whole(AggOutput { groups }))
    }

    /// The order of groups `a` and `b`: key by key, NULLs last.
    fn cmp(&self, a: u32, b: u32) -> std::cmp::Ordering {
        let k = self.plan.keys.len();
        let [a, b] = [a, b].map(|i| &self.words[i as usize * self.plan.width..][..k + 1]);
        let key = |g: &[u64], i: usize| (g[k] >> NULLS + i as u32 & 1, g[i] as i64);
        (0..k).map(|i| key(a, i).cmp(&key(b, i))).find(|o| o.is_ne()).unwrap_or(std::cmp::Ordering::Equal)
    }
}

/// A sum as `Acc::sum` gives an integer column's.
fn exact(sum: i128) -> BigSum {
    let bytes = sum.unsigned_abs().to_be_bytes();
    BigSum { negative: sum < 0, magnitude: bytes[sum.unsigned_abs().leading_zeros() as usize / 8..].to_vec(), fixed_scale: true, ..Default::default() }
}

/// The sum whose halves are the first two of `words`.
fn sum_at(words: &[u64]) -> i128 {
    (words[1] as i128) << 64 | words[0] as i128
}

/// Group `i`, whose key's hash is `h` and which isn't in `table`, into it.
fn enter(table: &mut [u64], h: u64, i: usize) {
    let mut at = h as usize & (table.len() - 1);
    while table[at] != 0 {
        at = (at + 1) & (table.len() - 1);
    }
    table[at] = h >> 32 << 32 | (i as u64 + 1);
}
