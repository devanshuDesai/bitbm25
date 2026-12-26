//! Groups held in words of 8 bytes: where every key is a column whose values are one word each, or a
//! keyword, whose number is its word (`keywords`), and every aggregate a count, a sum or average, or an
//! extreme. A group is one run of words in a vector: 48 bytes for a count and a sum by one key, and some
//! 16 more in the table that finds it, where an entry of `Groups`, whose states fit every aggregate,
//! takes several hundred, in three allocations.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;
use std::io;
use std::mem::size_of;
use std::sync::Arc;

use crate::agg::{self, Acc, Agg, AggOutput, AggState, BigSum, Finished, Group, Sum, MAX_DSCALE};
use crate::aggregate::Rows;
use crate::keywords::{head, shared, Memos, Name, Names, LARGEST};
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

/// How a call's groups are held in words: each is `width` of them, its keys' codes or their keywords'
/// numbers (0 for NULL), which keys are NULL with its rows, and what its aggregates keep. One keyword
/// alone is no word of its group: its number is the group's own.
pub(crate) struct Plan {
    keys: Vec<(u16, ColumnKind)>,
    named: bool, // some key is a keyword
    held: usize, // the words of a group before its rows
    keep: Vec<(Keep, ColumnKind)>, // per aggregate; its column's kind
    width: usize,
}

impl Plan {
    /// None where a key or an aggregate needs more than words, and without keys.
    #[inline(never)]
    pub(crate) fn of(aggs: &[Agg], keys: &[GroupKey], columns: &[ColumnSpec]) -> Option<Plan> {
        if keys.is_empty() || keys.len() > MAX_KEYS {
            return None;
        }
        let word = |c: u16| Some(&columns[c as usize]).filter(|s| one_word(s)).map(|s| s.kind.clone());
        let kind = |c: u16| columns[c as usize].kind.clone();
        let keyword = |c: u16| Some(ColumnKind::Keyword).filter(|k| columns[c as usize].kind == *k && !columns[c as usize].multi);
        let keys = keys.iter().map(|k| if let GroupKey::Column(c) = k { Some((*c, word(*c).or_else(|| keyword(*c))?)) } else { None }).collect::<Option<Vec<_>>>()?;
        let named = keys.iter().any(|k| k.1 == ColumnKind::Keyword);
        let held = if named && keys.len() == 1 { 0 } else { keys.len() };
        let mut width = held + 1;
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
        Some(Plan { keys, named, held, keep, width })
    }

    /// The most bytes `n` groups take as they are made: their words and their keywords' names, each in a
    /// vector that doubles, the old half beside the new while it moves, and the tables that find either.
    fn bytes(&self, n: usize) -> usize {
        let doubled = |items: usize, first: usize| items.div_ceil(first).max(1).checked_next_power_of_two().map_or(usize::MAX, |k| k.saturating_mul(first));
        let named = self.keys.iter().filter(|k| k.1 == ColumnKind::Keyword).count();
        let words = doubled(n.saturating_mul(self.width), self.width.max(4)).saturating_mul(8);
        let names = doubled(n, 4).saturating_mul(named * size_of::<Name>());
        let tables = (named + (self.held > 0) as usize) * 8 * Table::default().short(n).unwrap_or(0);
        (words.saturating_add(names) / 2).saturating_mul(3).saturating_add(tables)
    }

    /// The columns of the keys, and their kinds.
    pub(crate) fn keys(&self) -> &[(u16, ColumnKind)] {
        &self.keys
    }

    /// Whether some key is a keyword.
    pub(crate) fn named(&self) -> bool {
        self.named
    }

    /// Whether a key or an aggregate reads a column of keywords.
    pub(crate) fn reads_keywords(&self) -> bool {
        self.named || self.keep.iter().any(|k| k.1 == ColumnKind::Keyword)
    }

    /// A row's key, for whose keys `word` has a word each: the words, and which keys are NULL.
    #[inline]
    fn key(&self, mut word: impl FnMut(usize, u16, &ColumnKind) -> Option<u64>) -> ([u64; MAX_KEYS], u64) {
        let (mut key, mut nulls) = ([0; MAX_KEYS], 0);
        for (i, (c, kind)) in self.keys.iter().enumerate() {
            match word(i, *c, kind) {
                Some(x) => key[i] = x,
                None => nulls |= 1 << i,
            }
        }
        (key, nulls)
    }

    /// `key` as bytes: its words, then which are NULL.
    #[inline]
    pub(crate) fn key_into(&self, word: impl FnMut(usize, u16, &ColumnKind) -> Option<u64>, out: &mut Vec<u8>) {
        let (key, nulls) = self.key(word);
        key[..self.keys.len()].iter().chain([&nulls]).for_each(|w| out.extend_from_slice(&w.to_ne_bytes()));
    }

    /// Which keys are NULL in what `key_into` made.
    pub(crate) fn nulls_of(&self, key: &[u8]) -> u64 {
        u64::from_ne_bytes(key[8 * self.keys.len()..][..8].try_into().expect("8 bytes"))
    }

    /// A key that tells its group from every other in any pass: as `key_into` makes it, `LARGEST` for a
    /// keyword's word, and after that the keywords, each after its length.
    pub(crate) fn whole_key(&self, code: &dyn Fn(usize, u16) -> Option<u64>, keyword: &dyn Fn(usize, u16) -> Option<Vec<u8>>) -> Vec<u8> {
        let (mut out, mut words) = (Vec::new(), Vec::new());
        let word = |i: usize, c: u16, kind: &ColumnKind| match kind {
            ColumnKind::Keyword => keyword(i, c).map(|w| {
                words.extend((w.len() as u32).to_ne_bytes());
                words.extend(w);
                LARGEST as u64
            }),
            _ => code(i, c),
        };
        self.key_into(word, &mut out);
        out.append(&mut words);
        out
    }
}

/// The most bytes that `groups` groups of `aggs` by `keys` take in `Search::aggregate_by` before its
/// output, where it holds them in words of 8 bytes; None where it doesn't. `columns` are the search's.
/// (A sum that outgrows its words, as one near the end of numeric's range can, isn't counted.)
pub fn bytes_in_words(aggs: &[Agg], keys: &[GroupKey], columns: &[ColumnSpec], groups: usize) -> Option<usize> {
    Plan::of(aggs, keys, columns).map(|plan| plan.bytes(groups))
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
    table: Table, // the groups by their keys' hashes; empty where a keyword's number is its group's
    names: Vec<Names>, // per key, where one is a keyword
    memos: Memos,
    text: usize, // the bytes of every group's keywords, where they share them
    ahead: Vec<[u32; 64]>, // per key, the numbers (from 1) of the block's rows that `look_ahead` has looked up
    mix: Mix,
}

/// Items found by their hash: open addressing, each slot 0, or the top half of an item's hash above its
/// number from 1.
#[derive(Default)]
pub(crate) struct Table(Vec<u64>);

impl Table {
    /// The number of the item that has hash `h` and is `same`, given its number: hashes can be equal.
    #[inline]
    pub(crate) fn find(&self, h: u64, same: impl Fn(usize) -> bool) -> Option<usize> {
        if self.0.is_empty() {
            return None;
        }
        let mut at = h as usize & (self.0.len() - 1);
        while self.0[at] != 0 {
            let e = self.0[at];
            if e >> 32 == h >> 32 && same(e as u32 as usize - 1) {
                return Some(e as u32 as usize - 1);
            }
            at = (at + 1) & (self.0.len() - 1);
        }
        None
    }

    /// How many slots it takes for one item more than `n`; None where it has them.
    #[inline]
    pub(crate) fn short(&self, n: usize) -> Option<usize> {
        ((n + 1) * 4 > self.0.len() * 3).then(|| ((n + 1) * 4 / 3 + 1).next_power_of_two().max(16))
    }

    /// `size` slots for `items`, each a number and its hash. The slots it has go first.
    pub(crate) fn resize(&mut self, size: usize, items: impl Iterator<Item = (usize, u64)>, m: &mut Meter) -> io::Result<()> {
        self.drop_slots(m);
        let mut slots = m.exact(size)?;
        slots.resize(size, 0);
        self.0 = slots;
        items.for_each(|(i, h)| self.enter(h, i));
        Ok(())
    }

    pub(crate) fn drop_slots(&mut self, m: &mut Meter) {
        m.give(buffer_of(&self.0));
        self.0 = Vec::new();
    }

    /// Item `i`, whose hash is `h` and which isn't in it.
    pub(crate) fn enter(&mut self, h: u64, i: usize) {
        let mut at = h as usize & (self.0.len() - 1);
        while self.0[at] != 0 {
            at = (at + 1) & (self.0.len() - 1);
        }
        self.0[at] = h >> 32 << 32 | (i as u64 + 1);
    }
}

impl Flat {
    /// For the rows of `parts`; what it keeps to find keywords by is a share of `m`'s budget.
    pub(crate) fn new(plan: Arc<Plan>, parts: Arc<[Part]>, m: &Meter) -> Flat {
        let names: Vec<Names> = if plan.named { plan.keys.iter().map(|k| Names::new(k.0)).collect() } else { Vec::new() };
        Flat { memos: Memos::new(names.len(), m), ahead: vec![[0; 64]; names.len()], plan, parts, words: Vec::new(), wide: Vec::new(), table: Table::default(), names, text: 0, mix: Mix::new() }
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
        let code = |c: u16| rows.code(part, row, c);
        let k = self.plan.held;
        let at = if self.plan.named {
            self.place_named(rows, part, row, m)?
        } else {
            let (key, nulls) = self.plan.key(|_, c, _| code(c));
            self.place(&key[..k], nulls, m)?
        };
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
    #[inline(always)] // (called from two places, it is a call a row)
    fn place(&mut self, key: &[u64], nulls: u64, m: &mut Meter) -> io::Result<usize> {
        let (k, width, h) = (key.len(), self.plan.width, Flat::hash(self.mix, key, nulls));
        let words = &self.words;
        match self.table.find(h, |i| words[i * width + k] >> NULLS == nulls && words[i * width..i * width + k].iter().zip(key).all(|(x, y)| x == y)) {
            Some(i) => Ok(i * width),
            None => self.new_group(key, nulls, h, m),
        }
    }

    /// Looks up the keywords of rows `m` of the block that `rows` has unpacked, all of which are added next.
    #[inline(never)]
    fn look_ahead(&mut self, rows: &Rows, part: usize, m: u64, meter: &mut Meter) -> io::Result<()> {
        for (i, names) in self.names.iter_mut().enumerate().filter(|x| x.1.many()) {
            self.ahead[i] = [0; 64];
            if let Some((ok, at)) = rows.places(self.plan.keys[i].0) {
                let own = self.plan.held == 0;
                self.ahead[i] = names.numbers(i, &self.parts, part, (m, ok), at, own, &mut self.memos, meter)?;
            }
        }
        Ok(())
    }

    /// Before rows `m` of the block that `rows` has unpacked, if it has, are added, every one of them.
    #[inline]
    pub(crate) fn block(&mut self, rows: &Rows, part: usize, m: u64, meter: &mut Meter) -> io::Result<()> {
        if self.plan.named { self.look_ahead(rows, part, m, meter) } else { Ok(()) }
    }

    /// `place` for a row with a keyword among its keys.
    #[inline(never)]
    fn place_named(&mut self, rows: &Rows, part: usize, row: usize, m: &mut Meter) -> io::Result<usize> {
        let Flat { plan, parts, names, memos, ahead, .. } = self;
        let mut number = |i: usize, c: u16, m: &mut Meter| match ahead[i][row & 63] {
            0 => match rows.place(part, row, c) {
                Some(at) => names[i].number(i, parts, part, at, memos, m),
                None => Ok(None),
            },
            n => Ok(Some(n - 1)),
        };
        if plan.held > 0 {
            let mut refused = None;
            let (key, nulls) = plan.key(|i, c, kind| match kind {
                ColumnKind::Keyword => number(i, c, m).unwrap_or_else(|e| { refused = Some(e); None }).map(|n| n as u64),
                _ => rows.code(part, row, c),
            });
            let held = plan.held;
            return match refused {
                None => self.place(&key[..held], nulls, m),
                Some(e) => Err(e),
            };
        }
        let (n, nulls) = match number(0, plan.keys[0].0, m)? {
            Some(n) => (n, 0),
            None => (names[0].null(memos, m)?, 1),
        };
        let at = n as usize * plan.width;
        if at == self.words.len() { self.new_group(&[], nulls, 0, m) } else { Ok(at) }
    }

    #[inline(never)]
    fn new_group(&mut self, key: &[u64], nulls: u64, h: u64, m: &mut Meter) -> io::Result<usize> {
        let (n, width) = (self.len(), self.plan.width);
        let own = self.plan.held == 0;
        // the table is made again from the groups, at the size they need
        let size = if own { None } else { self.table.short(n) };
        let grown = if self.words.capacity() - self.words.len() < width { (2 * self.words.capacity()).max(self.words.len() + width) } else { 0 };
        if self.plan.named && (size.is_some() || grown > 0) {
            self.memos.give_way((size.unwrap_or(0) + grown) * 8, m);
        }
        if let Some(size) = size {
            let (mix, k) = (self.mix, key.len());
            self.table.resize(size, self.words.chunks_exact(width).map(|g| Flat::hash(mix, &g[..k], g[k] >> NULLS)).enumerate(), m)?;
        }
        if n >= u32::MAX as usize {
            return Err(m.refusal(0));
        }
        m.room(&mut self.words, width)?;
        self.words.extend_from_slice(key);
        self.words.push(nulls << NULLS);
        self.words.resize((n + 1) * width, 0);
        if !own {
            self.table.enter(h, n);
        }
        if self.plan.named && !own {
            self.text += (0..self.plan.keys.len()).filter_map(|i| self.keyword(n, i)).map(|w| w.len()).sum::<usize>();
        }
        Ok(n * width)
    }

    /// Whether key `i` of group `g` is NULL.
    fn is_null(&self, g: usize, i: usize) -> bool {
        self.words[g * self.plan.width + self.plan.held] >> (NULLS + i as u32) & 1 == 1
    }

    /// The word of key `i` of group `g`: its code, or its keyword's number.
    fn word(&self, g: usize, i: usize) -> u64 {
        if self.plan.held == 0 { g as u64 } else { self.words[g * self.plan.width + i] }
    }

    /// Key `i` of group `g`, if it is a keyword and not NULL.
    fn keyword(&self, g: usize, i: usize) -> Option<Cow<'_, [u8]>> {
        if self.plan.keys[i].1 != ColumnKind::Keyword || self.is_null(g, i) {
            return None;
        }
        self.names[i].keyword(&self.parts, self.word(g, i) as u32)
    }

    /// The rows added.
    #[inline(never)]
    pub(crate) fn rows(&self) -> u64 {
        self.words.chunks_exact(self.plan.width).map(|g| g[self.plan.held] << MAX_KEYS >> MAX_KEYS).sum()
    }

    /// Group `g`'s key.
    fn key(&self, g: usize) -> io::Result<Vec<Value<'static>>> {
        let mut key = reserved(self.plan.keys.len())?;
        // (numbers alone, whose groups cost little else: the words at once)
        if !self.plan.named {
            let g = &self.words[g * self.plan.width..];
            let nulls = g[self.plan.held] >> NULLS;
            key.extend(self.plan.keys.iter().enumerate().map(|(i, (_, kind))| if nulls >> i & 1 == 1 { Value::Null } else { value_of(kind, g[i]) }));
            return Ok(key);
        }
        for (i, (_, kind)) in self.plan.keys.iter().enumerate() {
            key.push(match kind {
                ColumnKind::Keyword => self.keyword(g, i).map_or(Ok(Value::Null), owned)?,
                _ if self.is_null(g, i) => Value::Null,
                _ => value_of(kind, self.word(g, i)),
            });
        }
        Ok(key)
    }

    /// The key of the group with the most rows, as `Plan::whole_key` makes it. None without groups.
    #[inline(never)]
    pub(crate) fn largest(&self) -> Option<Vec<u8>> {
        let rows = |g: usize| self.words[g * self.plan.width + self.plan.held] << MAX_KEYS;
        let g = (0..self.len()).max_by_key(|&g| rows(g))?;
        Some(self.plan.whole_key(&|i, _| (!self.is_null(g, i)).then(|| self.word(g, i)), &|i, _| self.keyword(g, i).map(Cow::into_owned)))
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
        Ok(Group { key: self.key(i)?, rows: g[self.plan.held] << MAX_KEYS >> MAX_KEYS, states })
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
        self.table.drop_slots(m);
        self.names.iter_mut().for_each(|x| x.settle(m));
        self.memos.forget(m);
        let (n, k) = (self.len(), self.plan.keys.len());
        // each group's first key, to sort by without a look at the group, and its number
        let mut order: Vec<(u64, u32)> = m.exact(n)?;
        if self.plan.keys[0].1 == ColumnKind::Keyword {
            order.extend((0..n as u32).map(|g| (0, g)));
            self.sort_by_keyword(&mut order, 0, 16);
        } else {
            let held = self.plan.held;
            order.extend(self.words.chunks_exact(self.plan.width).zip(0..).map(|(g, i)| (if g[held] >> NULLS & 1 == 1 { u64::MAX } else { g[0] ^ 1 << 63 }, i)));
            order.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| self.cmp(a.1, b.1)));
        }
        // (a wide sum's value takes 4 bytes more than its limbs, which are dropped, and a copy of them)
        let sums = self.plan.keep.iter().filter(|x| matches!(x.0, Keep::Sum(..) | Keep::Tally(..))).count();
        let row = size_of::<Group>() + k * size_of::<Value>() + self.plan.keep.len() * size_of::<AggState>() + sums * 16;
        // what the keywords take on the heap, and the extremes read from their places
        let mut read = if k == 1 && self.plan.named { self.names[0].text() } else { self.text };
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

    /// Sorts groups `order` whose first keys are keywords (or NULL) that share their first `from` bytes: by
    /// the 8 bytes after all that they share, and where those are the same again so, `depth` times at most
    /// before two keywords are compared whole. (Most keywords of a column begin alike, but for a few.)
    fn sort_by_keyword(&self, order: &mut [(u64, u32)], from: usize, depth: u32) {
        let word = |g: u32| self.keyword(g as usize, 0);
        let from = shared(order.iter().filter_map(|x| word(x.1)), from);
        order.iter_mut().for_each(|x| x.0 = word(x.1).map_or(u64::MAX, |w| head(&w, from)));
        order.sort_unstable_by_key(|x| x.0);
        let n = order.len();
        for run in order.chunk_by_mut(|a, b| a.0 == b.0).filter(|run| run.len() > 1) {
            if depth == 0 || run.len() < 16 || run.len() == n {
                run.sort_unstable_by(|a, b| self.cmp(a.1, b.1));
            } else {
                self.sort_by_keyword(run, from, depth - 1);
            }
        }
    }

    /// The order of groups `a` and `b`: key by key, NULLs last. (Out of line, so that the sort's own
    /// compare, of two integers, stays in its loops.)
    #[inline(never)]
    fn cmp(&self, a: u32, b: u32) -> Ordering {
        let (a, b) = (a as usize, b as usize);
        let one = |i: usize| match (self.is_null(a, i), self.is_null(b, i)) {
            (false, false) => match self.plan.keys[i].1 {
                ColumnKind::Keyword => self.names[i].cmp(&self.parts, self.word(a, i) as u32, self.word(b, i) as u32),
                _ => (self.word(a, i) as i64).cmp(&(self.word(b, i) as i64)),
            },
            (x, y) => x.cmp(&y),
        };
        (0..self.plan.keys.len()).map(one).find(|o| o.is_ne()).unwrap_or(Ordering::Equal)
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
            AggState { count, sum: Some(Sum::Float(agg::scaled(sum as f64, scale))), min, max, ..Default::default() }
        }
        ColumnKind::NumericAny => AggState { count, sum: Some(Sum::Exact(exact(sum, scale as i16, false))), ..Default::default() },
        k => AggState { count, sum: Some(Sum::Exact(exact(sum, agg::sum_scale(k), true))), ..Default::default() },
    })
}

/// The column `c` of the part that place `at` is in.
#[inline]
fn column_of(parts: &[Part], c: u16, at: u64) -> &column::ColumnData {
    &parts[(at >> 32) as usize].segment.index().columns[c as usize]
}

/// The value at row `at`, or of the keyword there, of a column of `kind`.
fn value_at(col: &column::ColumnData, kind: &ColumnKind, at: u32) -> io::Result<Value<'static>> {
    match kind {
        ColumnKind::Keyword => col.keyword_at(at).map_or(Ok(Value::Null), owned),
        _ => Ok(col.value(at as usize)),
    }
}

/// `word` as a value of its own.
fn owned(word: Cow<[u8]>) -> io::Result<Value<'static>> {
    let own = match word {
        Cow::Borrowed(w) => {
            let mut own = reserved(w.len())?;
            own.extend_from_slice(w);
            own
        }
        Cow::Owned(w) => w,
    };
    Ok(Value::Keyword(Cow::Owned(own)))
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
