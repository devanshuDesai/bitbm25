//! Keywords as words of a group's key (`flat::Flat`). A dictionary's codes mean nothing beside another
//! segment's, so each distinct keyword gets a number when it is first met, whatever part that is in
//! (`Names`), and a row costs a read of the part's codes and one of the numbers they have (`Memos`).
//! Rows on their way to files have no numbers, which differ from pass to pass, but `Marks`.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::io;

use crate::aggregate::each;
use crate::column::ColumnData;
use crate::flat::{Mix, Plan, Table};
use crate::meter::{buffer_of, Meter};
use crate::{ColumnKind, Part};

/// The keywords met as one key of the groups: each has a number, its place in `met`.
pub(crate) struct Names {
    col: u16,
    mix: Mix,
    met: Vec<Name>,
    text: usize, // the bytes of all of them
    table: Table,
    null: Option<u32>, // NULL's number, where it has one (`Names::null`)
}

/// Where a keyword was met first (`ColumnData::keyword_place`), and half of its hash. Its bytes stay
/// there: they are kept once.
#[derive(Clone, Copy)]
pub(crate) struct Name {
    part: u32, // `NONE` for NULL
    at: u32,
    hash: u32,
}

const NONE: u32 = u32::MAX;

/// A keyword's hash.
#[inline]
fn hash_of(mix: Mix, b: &[u8]) -> u64 {
    // 8 bytes at a time, then the last 8, some of them again
    let Some(last) = b.last_chunk::<8>() else { return mix.of(b.iter().fold(b.len() as u64, |h, &x| h << 8 | x as u64)) };
    let whole = b[..b.len() - 1].as_chunks::<8>().0.iter().fold(b.len() as u64, |h, w| mix.of(h ^ u64::from_le_bytes(*w)));
    mix.of(whole ^ u64::from_le_bytes(*last))
}

/// The hash a `Table` has a name by: both its halves are the one kept, so that the table is made again
/// without the keywords.
#[inline]
fn doubled(hash: u32) -> u64 {
    (hash as u64) << 32 | hash as u64
}

impl Names {
    pub(crate) fn new(col: u16) -> Names {
        Names { col, mix: Mix::new(), met: Vec::new(), text: 0, table: Table::default(), null: None }
    }

    fn column<'p>(&self, parts: &'p [Part], part: u32) -> &'p ColumnData {
        &parts[part as usize].segment.index().columns[self.col as usize]
    }

    /// The number of the keyword at `at` of part `part`, for key `key` of `memos`. None where its bytes
    /// are corrupt, which is NULL.
    #[inline]
    pub(crate) fn number(&mut self, key: usize, parts: &[Part], part: usize, at: u32, memos: &mut Memos, m: &mut Meter) -> io::Result<Option<u32>> {
        match memos.get(key, part, at) {
            Some(n) => Ok(Some(n - 1)),
            None => self.look_up(key, parts, part, at, memos, m),
        }
    }

    #[inline(never)]
    fn look_up(&mut self, key: usize, parts: &[Part], part: usize, at: u32, memos: &mut Memos, m: &mut Meter) -> io::Result<Option<u32>> {
        let here = self.column(parts, part as u32);
        let Some(word) = here.keyword_at(at) else { return Ok(None) };
        let n = self.find(parts, &word, Name { part: part as u32, at, hash: (hash_of(self.mix, &word) >> 32) as u32 }, memos, m)?;
        memos.keep(key, part, at, n + 1, here, m)?;
        Ok(Some(n))
    }

    /// The number of `word`, whose place and hash `here` has: its own, or a new one.
    #[inline(always)]
    fn find(&mut self, parts: &[Part], word: &[u8], here: Name, memos: &mut Memos, m: &mut Meter) -> io::Result<u32> {
        let same = |i: usize| self.keyword(parts, i as u32).is_some_and(|w| *w == *word);
        if let Some(n) = self.table.find(doubled(here.hash), same) {
            return Ok(n as u32);
        }
        self.text += word.len();
        self.meet(here, memos, m)
    }

    /// Whether they are so many that a lookup waits for memory: `numbers` is for these.
    pub(crate) fn many(&self) -> bool {
        self.met.len() >= 1 << 14
    }

    /// `number` for a block of part `part`: for its rows `rows`, of which those in `ok` have keywords, at
    /// `at`. From 1, or 0 for a row that `number` is still to be asked about. A lookup reads the keyword, the
    /// table, a name and that name's keyword, each somewhere else in memory. Here all of the block's take one
    /// step before any takes the next, so they wait side by side: in a million groups that takes a third off
    /// the whole time.
    ///
    /// New keywords get their numbers in the rows' order, before the rows are added. Where a number is its
    /// group's place (`own`), NULL's first is given only then, so a block that has it is left to `number`.
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn numbers(&mut self, key: usize, parts: &[Part], part: usize, (rows, ok): (u64, u64), at: &[u64; 64], own: bool, memos: &mut Memos, m: &mut Meter) -> io::Result<[u32; 64]> {
        let here = self.column(parts, part as u32);
        let mut names = [Name { part: part as u32, at: 0, hash: 0 }; 64];
        let (mut out, mut left, mut nulls) = ([0; 64], 0u64, rows & !ok);
        each(rows & ok, |r| {
            names[r].at = u32::try_from(at[r]).unwrap_or(u32::MAX);
            match memos.get(key, part, names[r].at) {
                Some(n) => out[r] = n,
                None => left |= 1 << r,
            }
        });
        let mut words = [const { None }; 64];
        let mut rows = left;
        while rows != 0 {
            let r = rows.trailing_zeros() as usize;
            rows &= rows - 1;
            match here.keyword_at(names[r].at) {
                Some(Cow::Borrowed(w)) => {
                    names[r].hash = (hash_of(self.mix, w) >> 32) as u32;
                    words[r] = Some(Cow::Borrowed(w));
                }
                // (rebuilt, as in a dictionary too large to keep whole: only one is held at a time)
                Some(Cow::Owned(_)) => return Ok([0; 64]),
                None => nulls |= 1 << r, // (its bytes are corrupt)
            }
        }
        if own && nulls != 0 && self.null.is_none() {
            return Ok([0; 64]);
        }
        left &= !nulls;
        // the first name with such a hash, which is nearly always the keyword's if it has one
        let mut like = [None; 64];
        each(left, |r| like[r] = self.table.find(doubled(names[r].hash), |_| true));
        let mut met = [None; 64];
        each(left, |r| met[r] = like[r].map(|n| self.met[n]));
        each(left, |r| {
            let of = |x: Name| self.column(parts, x.part).keyword_at(x.at);
            if met[r].and_then(of) != words[r] {
                like[r] = None;
            }
        });
        while left != 0 {
            let r = left.trailing_zeros() as usize;
            left &= left - 1;
            let n = match (like[r], &words[r]) {
                (Some(n), _) => n as u32,
                (None, Some(word)) => self.find(parts, word, names[r], memos, m)?,
                (None, None) => continue,
            };
            memos.keep(key, part, names[r].at, n + 1, here, m)?;
            out[r] = n + 1;
        }
        Ok(out)
    }

    /// NULL's number, where a key has no word to say that it is NULL.
    pub(crate) fn null(&mut self, memos: &mut Memos, m: &mut Meter) -> io::Result<u32> {
        if self.null.is_none() {
            self.null = Some(self.meet(Name { part: NONE, at: 0, hash: 0 }, memos, m)?);
        }
        Ok(self.null.expect("made above"))
    }

    fn meet(&mut self, name: Name, memos: &mut Memos, m: &mut Meter) -> io::Result<u32> {
        let n = self.met.len();
        if n >= NONE as usize - 1 {
            return Err(m.refusal(0));
        }
        let size = self.table.short(n);
        let grown = if n == self.met.capacity() { (2 * n).max(4) * std::mem::size_of::<Name>() } else { 0 };
        if size.is_some() || grown > 0 {
            memos.give_way(size.unwrap_or(0) * 8 + grown, m);
        }
        if let Some(size) = size {
            self.table.resize(size, self.met.iter().enumerate().filter(|x| x.1.part != NONE).map(|(i, x)| (i, doubled(x.hash))), m)?;
        }
        m.push(&mut self.met, name)?;
        if name.part != NONE {
            self.table.enter(doubled(name.hash), n);
        }
        Ok(n as u32)
    }

    /// Keyword `n`; None for NULL.
    pub(crate) fn keyword<'p>(&self, parts: &'p [Part], n: u32) -> Option<Cow<'p, [u8]>> {
        let x = self.met[n as usize];
        if x.part == NONE {
            return None;
        }
        self.column(parts, x.part).keyword_at(x.at)
    }

    /// The order of keywords `a` and `b`, neither NULL.
    pub(crate) fn cmp(&self, parts: &[Part], a: u32, b: u32) -> Ordering {
        if a == b {
            return Ordering::Equal;
        }
        let [x, y] = [a, b].map(|n| self.met[n as usize]);
        if x.part == y.part && self.column(parts, x.part).is_dict() {
            return x.at.cmp(&y.at); // (codes order as their keywords)
        }
        self.keyword(parts, a).cmp(&self.keyword(parts, b))
    }

    /// The bytes of all the keywords.
    pub(crate) fn text(&self) -> usize {
        self.text
    }

    /// The table is needed no more.
    pub(crate) fn settle(&mut self, m: &mut Meter) {
        self.table.drop_slots(m);
    }
}

/// How many bytes all of `words` begin with alike, where the first `from` are known to be.
pub(crate) fn shared<'w>(mut words: impl Iterator<Item = Cow<'w, [u8]>>, from: usize) -> usize {
    let Some(first) = words.next() else { return from };
    words.fold(first.len(), |n, w| from + first[from..n].iter().zip(&w[from..]).take_while(|(a, b)| a == b).count())
}

/// The first 8 of `word`'s bytes from `from` on, as an integer: of two keywords that share the bytes
/// before, the lesser doesn't have the greater one.
pub(crate) fn head(word: &[u8], from: usize) -> u64 {
    let (mut head, rest) = ([0; 8], word.get(from..).unwrap_or(&[]));
    let n = rest.len().min(8);
    head[..n].copy_from_slice(&rest[..n]);
    u64::from_be_bytes(head)
}

/// For each key, the numbers (from 1) of the codes of one part's dictionary. Only a cache: without it a
/// keyword is found by its bytes. It takes 4 bytes for each entry of the dictionary, and is made where an
/// entry has two rows or more, once a quarter as many rows as there are entries were looked up by their
/// bytes: at most 16 bytes for a row met. The next part's takes its place, and it gives way where the
/// budget has no room for it beside the groups' words, the names of their keywords and the tables that
/// find either: to these alone, not to a sum that has outgrown its words.
pub(crate) struct Memos {
    by_key: Vec<Memo>,
    most: usize, // the most bytes of one
    off: bool,
}

#[derive(Default)]
struct Memo {
    part: usize,
    numbers: Vec<u32>, // by code; 0 for one not met since it was made
    missed: usize, // the rows of the part that were looked up by their bytes, before it was made
}

impl Memos {
    /// For `keys` keys: together they take at most an eighth of `m`'s budget.
    pub(crate) fn new(keys: usize, m: &Meter) -> Memos {
        Memos { by_key: (0..keys).map(|_| Memo::default()).collect(), most: m.share(8) / keys.max(1), off: false }
    }

    #[inline]
    fn get(&self, key: usize, part: usize, at: u32) -> Option<u32> {
        let memo = &self.by_key[key];
        if memo.part != part {
            return None;
        }
        memo.numbers.get(at as usize).copied().filter(|&n| n != 0)
    }

    /// Keeps number `n` for code `at` of `col`, part `part`'s column, if there is a place for it.
    fn keep(&mut self, key: usize, part: usize, at: u32, n: u32, col: &ColumnData, m: &mut Meter) -> io::Result<()> {
        let memo = &mut self.by_key[key];
        if memo.part != part {
            m.give(buffer_of(&memo.numbers));
            *memo = Memo { part, ..Memo::default() };
        }
        if memo.numbers.is_empty() {
            memo.missed += 1;
            let entries = col.entries();
            let bytes = entries * std::mem::size_of::<u32>();
            if entries == 0 || memo.missed < entries.div_ceil(4) || col.rows() < 2 * entries || self.off || bytes > self.most || m.passes(bytes) {
                return Ok(());
            }
            let mut numbers = m.exact(entries)?;
            numbers.resize(entries, 0);
            memo.numbers = numbers;
        }
        if let Some(slot) = memo.numbers.get_mut(at as usize) {
            *slot = n;
        }
        Ok(())
    }

    /// Where `bytes` more would pass the budget, the numbers go, for good.
    pub(crate) fn give_way(&mut self, bytes: usize, m: &mut Meter) {
        if m.passes(bytes) {
            self.forget(m);
            self.off = true;
        }
    }

    pub(crate) fn forget(&mut self, m: &mut Meter) {
        for memo in &mut self.by_key {
            m.give(buffer_of(&memo.numbers));
            memo.numbers = Vec::new();
        }
    }
}

/// The words that keywords have in the keys that rows are split by: `LARGEST` for the keyword of the
/// largest group, whose rows get a tape of their own, and otherwise half of its hash. So the rows of one
/// group have one key in every part, and no other group has the largest one's.
pub(crate) struct Marks {
    largest: Vec<Option<Vec<u8>>>, // per key, its keyword in the largest group
    mix: Mix,
    memos: Memos,
}

/// (No keyword's half of a hash is less than 2.)
pub(crate) const LARGEST: u32 = 1;

impl Marks {
    /// For keys of `plan`, of which `largest` is the largest group's as `Plan::whole_key` makes it: its
    /// keywords are taken off, so that it is as `Marks` has it.
    pub(crate) fn new(plan: &Plan, largest: &mut Option<Vec<u8>>, m: &Meter) -> Marks {
        let mut words = vec![None; plan.keys().len()];
        if let Some(key) = largest {
            let mut rest = key.split_off(8 * plan.keys().len() + 8);
            let nulls = plan.nulls_of(key);
            for (i, _) in plan.keys().iter().enumerate().filter(|(i, k)| k.1 == ColumnKind::Keyword && nulls >> i & 1 == 0) {
                let n = u32::from_ne_bytes(rest[..4].try_into().expect("4 bytes")) as usize;
                let after = rest.split_off(4 + n);
                words[i] = Some(rest.split_off(4));
                rest = after;
            }
        }
        Marks { largest: words, mix: Mix::new(), memos: Memos::new(plan.keys().len(), m) }
    }

    /// The word of the keyword at `at` of part `part`, whose column is `col`, as key `key`. None where its
    /// bytes are corrupt, which is NULL.
    #[inline]
    pub(crate) fn mark(&mut self, key: usize, col: &ColumnData, part: usize, at: u32, m: &mut Meter) -> io::Result<Option<u32>> {
        if let Some(mark) = self.memos.get(key, part, at) {
            return Ok(Some(mark));
        }
        let Some(word) = col.keyword_at(at) else { return Ok(None) };
        let mark = if self.largest[key].as_deref() == Some(&word[..]) { LARGEST } else { (hash_of(self.mix, &word) >> 32) as u32 | 2 };
        self.memos.keep(key, part, at, mark, col, m)?;
        Ok(Some(mark))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Agg, BuildOptions, Builder, ColumnSpec, GroupKey, Schema, SchemaId, Value};

    /// Parts whose one column has these keywords, a row each.
    fn parts(of: &[&[&'static str]]) -> Vec<Part> {
        let part = |words: &[&'static str]| {
            let mut o = BuildOptions::default();
            o.schema = Some(Schema::new(SchemaId::default(), vec![], vec![ColumnSpec::new(ColumnKind::Keyword, false)]));
            let mut b = Builder::new(o).unwrap();
            (0..).zip(words).for_each(|(id, w)| b.add_row(id, &[], &[Value::Keyword(Cow::Borrowed(w.as_bytes()))]).unwrap());
            Part::new(b.finish().unwrap(), None)
        };
        of.iter().map(|w| part(w)).collect()
    }

    fn place(parts: &[Part], part: usize, row: usize) -> u32 {
        parts[part].segment.index().columns[0].keyword_place(row).unwrap()
    }

    /// Keywords whose hashes are the same are told apart by their bytes: numbers, and the largest group's
    /// mark, are never another keyword's.
    #[test]
    fn colliding_keywords_stay_apart() {
        let parts = parts(&[&["one", "two", "six"], &["two", "ten", "one"]]);
        let mut m = Meter::new(1 << 20);
        let (mut names, mut memos) = (Names::new(0), Memos::new(1, &m));
        let mut number = |names: &mut Names, part, row| names.number(0, &parts, part, place(&parts, part, row), &mut memos, &mut m).unwrap().unwrap();
        assert_eq!(number(&mut names, 0, 0), 0);
        // "two" and "ten" find "one" under their hashes, as if theirs were its
        for w in ["two", "ten"] {
            names.table.enter(doubled((hash_of(names.mix, w.as_bytes()) >> 32) as u32), 0);
        }
        let got: Vec<u32> = [(0, 1), (1, 0), (1, 1), (1, 2), (0, 2), (0, 1)].map(|(part, row)| number(&mut names, part, row)).into();
        assert_eq!(got, [1, 1, 2, 0, 3, 1]);

        // a block at a time too; with a NULL that has no number yet, not at all where numbers are places
        let (mut names, mut memos, mut at) = (Names::new(0), Memos::new(1, &m), [0; 64]);
        (0..3).for_each(|row| at[row] = place(&parts, 0, row) as u64);
        names.number(0, &parts, 0, at[0] as u32, &mut memos, &mut m).unwrap();
        names.table.enter(doubled((hash_of(names.mix, b"two") >> 32) as u32), 0);
        let mut block = |names: &mut Names, ok, own| names.numbers(0, &parts, 0, (0b111, ok), &at, own, &mut memos, &mut m).unwrap()[..4].to_vec();
        assert_eq!(block(&mut names, 0b110, true), [0; 4]);
        assert_eq!(names.met.len(), 1);
        assert_eq!(block(&mut names, 0b101, false), [1, 0, 2, 0]);
        assert_eq!(block(&mut names, 0b111, true), [1, 3, 2, 0]);

        let plan = Plan::of(&[], &[GroupKey::Column(0)], &[ColumnSpec::new(ColumnKind::Keyword, false)]).unwrap();
        let mut largest = Some(plan.whole_key(&|_, _| None, &|_, _| Some(b"two".to_vec())));
        let mut marks = Marks::new(&plan, &mut largest, &m);
        assert_eq!(largest.unwrap(), [LARGEST as u64, 0].map(u64::to_ne_bytes).concat());
        let mut mark = |part: usize, row| marks.mark(0, &parts[part].segment.index().columns[0], part, place(&parts, part, row), &mut m).unwrap().unwrap();
        assert_eq!([mark(0, 1), mark(1, 0)], [LARGEST; 2]);
        assert!([mark(0, 0), mark(0, 2), mark(1, 1)].iter().all(|&x| x > LARGEST));
        assert_eq!(mark(0, 0), mark(1, 2), "one keyword, two marks");
    }

    /// Dictionaries too large to keep whole rebuild a keyword each time it is read (here past 4 kB). Beside
    /// a small one that is kept, three such parts give the reference's groups, by their keys and in their
    /// order, and its least and greatest keywords: found, ordered and compared between the parts, whose
    /// codes have nothing in common.
    #[test]
    fn rebuilt_keywords_are_one_between_parts() {
        let column = |kind| ColumnSpec::new(kind, false);
        let s = Schema::new(SchemaId::default(), vec![], vec![column(ColumnKind::Int), column(ColumnKind::Keyword), column(ColumnKind::Keyword)]);
        // (many begin alike for longer than a sort's 8 bytes, some are the start of others, and the parts'
        // least and greatest differ)
        let word = |x: u64| match x % 3 {
            0 => format!("{:0>60}", x),
            1 => format!("{:0>60}{}", x / 40, "+".repeat(x as usize % 40)),
            _ => format!("{x:05} {}", "tail ".repeat(9)),
        };
        let kw = |x: u64| Value::Keyword(Cow::Owned(word(x).into_bytes()));
        let (mut rows, mut parts, mut x) = (Vec::new(), Vec::new(), 1u64);
        for (part, n) in [2_000, 40, 3_000, 2_500].into_iter().enumerate() {
            let from = rows.len();
            for id in from..from + n {
                x = x.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                let (a, b) = ((x >> 33) % 700 + 150 * part as u64, (x >> 43) % 500 + 90 * (4 - part) as u64);
                let values = vec![Value::Int((x >> 53) as i64 % 40), if a % 50 == 7 { Value::Null } else { kw(a) }, if b % 9 == 0 { Value::Null } else { kw(b) }];
                rows.push(crate::oracle::Row { id: id as u64, texts: vec![], values, excluded: false });
            }
            let mut o = BuildOptions::default();
            o.schema = Some(s.clone());
            let mut b = Builder::new(o).unwrap();
            rows[from..].iter().for_each(|r| b.add_row(r.id, &[], &r.values).unwrap());
            let segment = b.finish().unwrap();
            for c in &segment.index().columns[1..] {
                let rebuilt = (0..c.entries() as u32).any(|at| matches!(c.keyword_at(at), Some(Cow::Owned(_))));
                assert_eq!(rebuilt, n > 40, "part {part}");
            }
            parts.push(Part::new(segment, None));
        }
        let search = crate::Search::new(parts, crate::Pred::True).unwrap();
        let aggs = [Agg::Count(None), Agg::Min(1), Agg::Max(1), Agg::Min(2), Agg::Max(2), Agg::Count(Some(2))];
        for keys in [&[1u16][..], &[0, 1], &[2, 1], &[0]] {
            let keys: Vec<GroupKey> = keys.iter().map(|&c| GroupKey::Column(c)).collect();
            assert!(Plan::of(&aggs, &keys, &s.columns).is_some(), "not held in words");
            let want = crate::agg_reference_by(&rows, &s, &crate::Pred::True, &aggs, &keys).unwrap();
            let got = search.aggregate_by(&aggs, &keys, usize::MAX, &mut crate::AllVisible).unwrap();
            let shown = |out: &crate::AggOutput| out.groups.iter().map(|g| format!("{g:?}")).collect::<Vec<_>>();
            let (got, want) = (shown(&got), shown(&want));
            for (g, w) in got.iter().zip(&want) {
                assert!(g == w, "by {keys:?}\n got {g}\nwant {w}");
            }
            assert_eq!(got.len(), want.len(), "by {keys:?}");
        }
    }

    /// `head` orders as the keywords do, where it tells them apart.
    #[test]
    fn heads_order_as_their_keywords() {
        let words: [&[u8]; 12] = [b"", b"\0", b"\0\0", b"a", b"a\0", b"ab", b"abcdefgh", b"abcdefghi", b"abcdefgi", b"b", &[0xff; 8], &[0xff; 9]];
        assert!(words.is_sorted());
        for from in [0, 1] {
            let alike: Vec<&[u8]> = words.iter().filter(|w| from == 0 || w.first() == Some(&b'a')).copied().collect();
            assert_eq!(shared(alike.iter().map(|w| Cow::Borrowed(*w)), 0), from);
            assert!(alike.windows(2).all(|w| head(w[0], from) <= head(w[1], from)));
        }
        assert_eq!(shared([&b"abc"[..], b"abcd", b"abce"].into_iter().map(Cow::Borrowed), 2), 3);
        assert_eq!(shared([].into_iter(), 5), 5);
    }
}
