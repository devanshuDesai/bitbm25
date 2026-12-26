//! Groups held in words of 8 bytes: where every key is a column whose values are one word each, and
//! every aggregate a count, a sum or average, or an extreme. A group is one run of words in a vector:
//! 48 bytes for a count and a sum by one key, and some 16 more in the table that finds it, where an
//! entry of `Groups`, whose states fit every aggregate, takes several hundred, in three allocations.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;
use std::io;
use std::sync::Arc;

use crate::agg::{self, Acc, Agg, AggOutput, AggState, BigSum, Finished, Group, Sum, MAX_DSCALE};
use crate::aggregate::Rows;
use crate::meter::{buffer_of, held, reserved, Meter};
use crate::value::pg_cmp;
use crate::{column, ColumnKind, ColumnSpec, Decimal, GroupKey, Part, Value};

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
    /// The same, of a column whose values aren't one word.
    Present(usize, u16),
    /// Three words: such values, and their sum's halves.
    Sum(usize, u16),
    /// The words of a `tally`: three, and two more for a column of floats.
    Tally(usize, u16),
    /// Two words: such values, and the least of them.
    Least(usize, u16),
    /// ... and the greatest.
    Greatest(usize, u16),
    /// Two words, of a column whose values aren't one word: such values, and where the least (`Less`) or the
    /// greatest (`Greater`) of them is, its part above its row there, or its keyword's place.
    Extreme(usize, u16, Ordering),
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
        let kind = |c: u16| columns[c as usize].kind.clone();
        let keys = keys.iter().map(|k| if let GroupKey::Column(c) = k { Some((*c, word(*c)?)) } else { None }).collect::<Option<Vec<_>>>()?;
        let mut width = keys.len() + 1;
        let keep = aggs.iter().map(|a| {
            let at = width;
            let (keep, kind, words) = match *agg::base_agg(a) {
                Agg::Count(None) => (Keep::Rows(at), ColumnKind::Int, 1),
                Agg::Count(Some(c)) => (if one_word(&columns[c as usize]) { Keep::Count(at, c) } else { Keep::Present(at, c) }, kind(c), 1),
                Agg::Sum(c) | Agg::Avg(c) => match kind(c) {
                    ColumnKind::Int => (Keep::Sum(at, c), ColumnKind::Int, 3),
                    ColumnKind::Float => (Keep::Tally(at, c), ColumnKind::Float, 5),
                    k => (Keep::Tally(at, c), k, 3),
                },
                Agg::Min(c) => (if one_word(&columns[c as usize]) { Keep::Least(at, c) } else { Keep::Extreme(at, c, Ordering::Less) }, kind(c), 2),
                Agg::Max(c) => (if one_word(&columns[c as usize]) { Keep::Greatest(at, c) } else { Keep::Extreme(at, c, Ordering::Greater) }, kind(c), 2),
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
    parts: Arc<[Part]>, // what the words' places are in
    words: Vec<u64>,
    wide: Vec<Acc>, // the sums that three words don't hold
    table: Vec<u64>, // open addressing: 0, or the top half of a key's hash above its group's number from 1
    mix: Mix,
}

impl Flat {
    pub(crate) fn new(plan: Arc<Plan>, parts: Arc<[Part]>) -> Flat {
        Flat { plan, parts, words: Vec::new(), wide: Vec::new(), table: Vec::new(), mix: Mix::new() }
    }

    pub(crate) fn len(&self) -> usize {
        self.words.len() / self.plan.width
    }

    fn hash(mix: Mix, key: &[u64], nulls: u64) -> u64 {
        key.iter().fold(nulls, |h, &x| mix.of(h ^ x))
    }

    /// Adds row `row` of part `part`: `pass` says which aggregates' FILTERs hold.
    #[inline]
    pub(crate) fn add(&mut self, rows: &Rows, part: usize, row: usize, pass: &dyn Fn(usize) -> bool, m: &mut Meter) -> io::Result<()> {
        let k = self.plan.keys.len();
        let code = |c: u16| rows.code(part, row, c);
        let (key, nulls) = self.plan.key(&code);
        let at = self.place(&key[..k], nulls, m)?;
        let group = &mut self.words[at..at + self.plan.width];
        group[k] += 1;
        for (i, (keep, kind)) in self.plan.keep.iter().enumerate() {
            if !pass(i) {
                continue;
            }
            match *keep {
                Keep::Rows(w) => group[w] += 1,
                Keep::Count(w, c) => group[w] += code(c).is_some() as u64,
                Keep::Present(w, c) => group[w] += !rows.is_null(part, row, c) as u64,
                Keep::Extreme(w, c, want) => extreme(&mut group[w..], (c, kind), want, &self.parts, rows, part, row),
                Keep::Sum(w, c) => {
                    if let Some(x) = code(c) {
                        // (2^64 values of 2^63 don't pass an i128)
                        let sum = sum_at(&group[w + 1..]) + x as i64 as i128;
                        group[w] += 1;
                        (group[w + 1], group[w + 2]) = (sum as u64, (sum >> 64) as u64);
                    }
                }
                Keep::Tally(w, c) => tally(&mut group[w..], kind, &rows.value(part, row, c), &mut self.wide, m)?,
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
    fn group(&mut self, i: usize) -> io::Result<Group> {
        let g = &self.words[i * self.plan.width..(i + 1) * self.plan.width];
        let mut states = reserved(self.plan.keep.len())?;
        for (keep, kind) in &self.plan.keep {
            states.push(match *keep {
                Keep::Rows(w) | Keep::Count(w, _) | Keep::Present(w, _) => AggState { count: g[w], ..Default::default() },
                Keep::Sum(w, _) => AggState { count: g[w], sum: (g[w] > 0).then(|| Sum::Exact(exact(sum_at(&g[w + 1..]), 0, true))), ..Default::default() },
                Keep::Tally(w, c) => tallied(&g[w..], kind, c, &mut self.wide)?,
                Keep::Least(w, _) => AggState { count: g[w], min: (g[w] > 0).then(|| value_of(kind, g[w + 1])), ..Default::default() },
                Keep::Greatest(w, _) => AggState { count: g[w], max: (g[w] > 0).then(|| value_of(kind, g[w + 1])), ..Default::default() },
                Keep::Extreme(w, c, want) => {
                    let v = if g[w] > 0 { Some(value_at(column_of(&self.parts, c, g[w + 1]), kind, g[w + 1] as u32)?) } else { None };
                    let (min, max) = if want == Ordering::Less { (v, None) } else { (None, v) };
                    AggState { count: g[w], min, max, ..Default::default() }
                }
            });
        }
        Ok(Group { key: self.key(i)?, rows: g[self.plan.keys.len()] << MAX_KEYS >> MAX_KEYS, states })
    }
}

impl Flat {
    /// The groups' output rows, made one at a time, in no order.
    pub(crate) fn made(mut self) -> impl Iterator<Item = io::Result<Group>> {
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
        // (a wide sum's value takes 4 bytes more than its limbs, which are dropped, and a copy of them)
        let sums = self.plan.keep.iter().filter(|x| matches!(x.0, Keep::Sum(..) | Keep::Tally(..))).count();
        let row = size_of::<Group>() + k * size_of::<Value>() + self.plan.keep.len() * size_of::<AggState>() + sums * 16;
        // what the extremes read from their places take on the heap
        let mut read = 0usize;
        for (keep, kind) in &self.plan.keep {
            if let (Keep::Extreme(w, c, _), ColumnKind::Keyword | ColumnKind::Numeric { .. } | ColumnKind::NumericAny) = (*keep, kind) {
                for g in self.words.chunks_exact(self.plan.width).filter(|g| g[w] > 0) {
                    read += heap_at(column_of(&self.parts, c, g[w + 1]), kind, g[w + 1] as u32);
                }
            }
        }
        let more = n.saturating_mul(row).saturating_add(read).saturating_add(m.sum_room());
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

/// A sum of `sum` at `scale`, as `Acc::sum` gives it.
fn exact(sum: i128, scale: i16, fixed_scale: bool) -> BigSum {
    let bytes = sum.unsigned_abs().to_be_bytes();
    BigSum { negative: sum < 0, magnitude: bytes[sum.unsigned_abs().leading_zeros() as usize / 8..].to_vec(), scale, fixed_scale, ..Default::default() }
}

/// A `tally`'s first word: the values that aren't NULL in its low bits, above them the scale its sum is
/// at, and at the top whether the sum is wide, an `Acc` whose place the next word has.
const WIDE: u64 = 1 << 63;
const SCALE: u32 = 48;

/// Adds `v` to the sum in words `g`: how many, and its halves. It is exact whatever comes: a numeric
/// sum in units of its scale, the column's or the largest of its values yet, a float sum in units of
/// 2^(scale - 1074), the lowest bit of its values yet, and beside it the least and the greatest of
/// them. What an i128 doesn't hold so (a sum past it, an infinity, NaN, a wide numeric) moves the sum
/// as it stands to an `Acc`, which goes on from there.
#[inline]
fn tally(g: &mut [u64], kind: &ColumnKind, v: &Value<'static>, wide: &mut Vec<Acc>, m: &mut Meter) -> io::Result<()> {
    let (head, sum) = (g[0], sum_at(&g[1..]));
    let next = match (v, kind) {
        (Value::Null, _) => return Ok(()),
        _ if head & WIDE != 0 => None,
        (Value::Numeric(Decimal::Finite { digits, scale }), ColumnKind::Numeric { scale: s }) if scale == s => sum.checked_add(*digits).map(|sum| (sum, 0)),
        (Value::Numeric(Decimal::Finite { digits, scale }), ColumnKind::NumericAny) if (0..=MAX_DSCALE).contains(scale) => at_largest(sum, head >> SCALE, *digits, *scale as u64),
        (Value::Float(x), _) if x.is_finite() => {
            let x = x + 0.0; // (-0.0 as 0.0, as `Acc::fold`)
            let (lo, hi) = if head == 0 { (x, x) } else { (f64::from_bits(g[3]).min(x), f64::from_bits(g[4]).max(x)) };
            (g[3], g[4]) = (lo.to_bits(), hi.to_bits());
            at_lowest(sum, head >> SCALE, x)
        }
        _ => None,
    };
    match next {
        Some((sum, scale)) => {
            g[0] = scale << SCALE | (head << (64 - SCALE) >> (64 - SCALE)) + 1;
            (g[1], g[2]) = (sum as u64, (sum >> 64) as u64);
            Ok(())
        }
        None => widened(g, kind, v, wide, m),
    }
}

/// `tally` where words don't do.
#[cold]
#[inline(never)]
fn widened(g: &mut [u64], kind: &ColumnKind, v: &Value<'static>, wide: &mut Vec<Acc>, m: &mut Meter) -> io::Result<()> {
    if g[0] & WIDE == 0 {
        let (count, scale, sum) = (g[0] << (64 - SCALE) >> (64 - SCALE), g[0] >> SCALE, sum_at(&g[1..]));
        let acc = match kind {
            // (a float that is finite is in the range already)
            ColumnKind::Float => Acc::of_floats(count, sum, scale as usize, (count > 0).then(|| (f64::from_bits(g[3]), f64::from_bits(g[4]))), m)?,
            k => Acc::of_sum(count, sum, scale as i16, agg::sum_scale(k), m)?,
        };
        m.push(wide, acc)?;
        (g[0], g[1]) = (WIDE, wide.len() as u64 - 1);
    }
    wide[g[1] as usize].sum_in(v, agg::sum_scale(kind), m)
}

/// `sum` at scale `at` and `digits` at `scale`, added at the larger one; None past an i128.
#[inline]
fn at_largest(sum: i128, at: u64, digits: i128, scale: u64) -> Option<(i128, u64)> {
    let up = |x: i128, by: u64| if by == 0 { Some(x) } else { 10i128.checked_pow(by as u32)?.checked_mul(x) };
    let to = at.max(scale);
    Some((up(sum, to - at)?.checked_add(up(digits, to - scale)?)?, to))
}

/// `sum` in units of 2^(`at` - 1074) and `x`, added in units of the lower one of `at` and `x`'s lowest
/// bit; None past an i128.
#[inline]
fn at_lowest(sum: i128, at: u64, x: f64) -> Option<(i128, u64)> {
    let (exp, frac) = (x.to_bits() >> 52 & 0x7ff, x.to_bits() & ((1 << 52) - 1));
    let (bits, low) = if exp == 0 { (frac as i128, 0) } else { ((frac | 1 << 52) as i128, exp - 1) };
    let x = if x < 0.0 { -bits } else { bits };
    if x == 0 {
        return Some((sum, at));
    }
    if sum == 0 {
        return Some((x, low));
    }
    let up = |x: i128, by: u64| (by < x.unsigned_abs().leading_zeros() as u64).then(|| x << by);
    let to = at.min(low);
    Some((up(sum, at - to)?.checked_add(up(x, low - to)?)?, to))
}

/// The state of the sum in words `g`, of column `c`.
fn tallied(g: &[u64], kind: &ColumnKind, c: u16, wide: &mut [Acc]) -> io::Result<AggState> {
    if g[0] & WIDE != 0 {
        return agg::checked_state(&Agg::Sum(c), std::mem::take(&mut wide[g[1] as usize]), agg::sum_scale(kind));
    }
    let (count, scale, sum) = (g[0] << (64 - SCALE) >> (64 - SCALE), g[0] >> SCALE, sum_at(&g[1..]));
    if count == 0 {
        return Ok(AggState::default());
    }
    Ok(match kind {
        ColumnKind::Float => {
            let [min, max] = [g[3], g[4]].map(|x| Some(Value::Float(f64::from_bits(x))));
            AggState { count, sum: Some(Sum::Float(double(sum, scale))), min, max, ..Default::default() }
        }
        ColumnKind::NumericAny => AggState { count, sum: Some(Sum::Exact(exact(sum, scale as i16, false))), ..Default::default() },
        k => AggState { count, sum: Some(Sum::Exact(exact(sum, agg::sum_scale(k), true))), ..Default::default() },
    })
}

/// The double nearest to `sum` x 2^(`at` - 1074), of two the even one. (An i128's cast rounds so, and
/// what it is multiplied by is a power of two: only a product past every double, or one that had no
/// bit to lose, isn't exact.)
fn double(sum: i128, at: u64) -> f64 {
    sum as f64 * f64::from_bits(if at < 52 { 1 << at } else { (at - 51) << 52 })
}

/// The column `c` of the part that place `at` is in.
#[inline]
fn column_of(parts: &[Part], c: u16, at: u64) -> &column::ColumnData {
    &parts[(at >> 32) as usize].segment.index().columns[c as usize]
}

/// The value at row `at`, or of the keyword there, of a column of `kind`.
fn value_at(col: &column::ColumnData, kind: &ColumnKind, at: u32) -> io::Result<Value<'static>> {
    match kind {
        ColumnKind::Keyword => col.keyword_at(at).map_or(Ok(Value::Null), |k| match k {
            Cow::Borrowed(k) => {
                let mut own = reserved(k.len())?;
                own.extend_from_slice(k);
                Ok(Value::Keyword(Cow::Owned(own)))
            }
            Cow::Owned(k) => Ok(Value::Keyword(Cow::Owned(k))),
        }),
        _ => Ok(col.value(at as usize)),
    }
}

/// The heap bytes `value_at` takes.
fn heap_at(col: &column::ColumnData, kind: &ColumnKind, at: u32) -> usize {
    match kind {
        ColumnKind::Keyword => col.keyword_at(at).map_or(0, |k| k.len()),
        _ => held(&col.value(at as usize)),
    }
}

/// Counts row `row` of part `part` in words `g`, and keeps its place if its value in column `c` comes
/// before (`want` Less) or after (Greater) the one whose place they have; of equal ones, as
/// `Acc::extreme`, the one with the lowest id. Within a dictionary the places order as the keywords do.
#[inline(never)]
fn extreme(g: &mut [u64], (c, kind): (u16, &ColumnKind), want: Ordering, parts: &[Part], rows: &Rows, part: usize, row: usize) {
    let (old, at) = (g[1], |x: u32| (part as u64) << 32 | x as u64);
    let new = if *kind == ColumnKind::Keyword {
        let Some(x) = rows.place(part, row, c) else { return };
        let new = at(x);
        let better = || {
            let (a, b) = (column_of(parts, c, new), column_of(parts, c, old));
            // (equal keywords are one value: whose place it is doesn't show)
            if new >> 32 == old >> 32 && a.is_dict() { x.cmp(&(old as u32)) } else { a.keyword_at(x).cmp(&b.keyword_at(old as u32)) }
        };
        if g[0] == 0 || better() == want { new } else { old }
    } else {
        let v = rows.value(part, row, c);
        if v == Value::Null {
            return;
        }
        let better = || match pg_cmp(&v, &column_of(parts, c, old).value(old as u32 as usize)) {
            Some(Ordering::Equal) => rows.id(part, row) < parts[(old >> 32) as usize].segment.index().id(old as u32 as usize),
            o => o == Some(want),
        };
        if g[0] == 0 || better() { at(row as u32) } else { old }
    };
    g[0] += 1;
    g[1] = new;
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
