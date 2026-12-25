//! A covered column of a segment being built: its values so far, in as little as their kind takes, and
//! the column that is made of them.

use super::*;
use crate::chunked::{taken, Bits, Chunked};
use crate::names::Names;
use crate::seg::stream::{Env, Output};

/// A row without a keyword.
const NONE: u32 = u32::MAX;

/// A column's values, one a row.
enum Held {
    /// Of a kind that a word holds: the words, 0 for NULL, and the NULL rows.
    Words(Chunked<u64, 9>, Bits),
    Keywords(Box<Keywords>),
    /// Of any other kind, and arrays.
    Values(Chunked<Value<'static>, 7>, Own),
}

/// The distinct keywords, and each row's number among them, or `NONE`.
#[derive(Default)]
struct Keywords {
    names: Names<()>,
    rows: Chunked<u32, 10>,
}

/// What values take beside their places.
#[derive(Default)]
struct Own {
    /// The heap of all of them, and of the one that takes the most.
    bytes: usize,
    most: usize,
    /// The elements of all arrays.
    elements: usize,
}

pub(crate) struct ColumnBuild {
    pub(crate) spec: ColumnSpec,
    pub(crate) impure: bool,
    held: Held,
}

impl ColumnBuild {
    pub(crate) fn new(spec: ColumnSpec) -> ColumnBuild {
        use ColumnKind::*;
        let held = match (&spec.kind, spec.multi) {
            (Int | Float | Bool | Date | Timestamp | TimestampTz, false) => Held::Words(Chunked::default(), Bits::default()),
            (Keyword, false) => Held::Keywords(Box::default()),
            _ => Held::Values(Chunked::default(), Own::default()),
        };
        ColumnBuild { spec, impure: false, held }
    }

    /// One of these values.
    pub(crate) fn of(spec: ColumnSpec, values: &[Value]) -> ColumnBuild {
        let mut b = ColumnBuild::new(spec);
        values.iter().for_each(|v| b.push(v).expect("memory for a column's values"));
        b
    }

    /// The next row's value, which fits the column (`check_value`). If it fails, the column can't be used
    /// again.
    pub(crate) fn push(&mut self, v: &Value) -> io::Result<()> {
        match &mut self.held {
            Held::Words(words, nulls) => {
                let word = match *v {
                    Value::Int(x) | Value::Time(x) => x as u64,
                    Value::Date(x) => x as u64,
                    Value::Bool(x) => x as u64,
                    Value::Float(x) => x.to_bits(),
                    _ => {
                        nulls.insert(words.len());
                        0
                    }
                };
                words.push(word);
            }
            Held::Keywords(k) => k.rows.push(match v {
                Value::Keyword(name) => k.names.number(name, || 0, |_, _, _| ())?,
                _ => NONE,
            }),
            Held::Values(values, own) => {
                let v = v.clone().into_owned();
                let bytes = own_bytes(&v);
                *own = Own { bytes: own.bytes + bytes, most: own.most.max(bytes), elements: own.elements + elements(&v) };
                values.push(v);
            }
        }
        Ok(())
    }

    fn len(&self) -> usize {
        match &self.held {
            Held::Words(words, _) => words.len(),
            Held::Keywords(k) => k.rows.len(),
            Held::Values(values, _) => values.len(),
        }
    }

    /// The heap it holds.
    pub(crate) fn bytes(&self) -> usize {
        match &self.held {
            Held::Words(words, nulls) => words.bytes() + nulls.bytes(),
            Held::Keywords(k) => taken(size_of::<Keywords>()) + k.names.bytes() + k.rows.bytes(),
            Held::Values(values, own) => values.bytes() + own.bytes,
        }
    }

    /// What `v` counts for in `growth` and `work`: a keyword's bytes, or the heap that a value takes.
    #[inline]
    pub(crate) fn weight(&self, v: &Value) -> usize {
        match (&self.held, v) {
            (Held::Words(..), _) => 0,
            (_, Value::Keyword(k)) => k.len(),
            (_, v) => own_bytes(v),
        }
    }

    /// The heap that `rows` values more take at most, beside `bytes`, which weigh `weight` in all.
    pub(crate) fn growth(&self, rows: usize, weight: usize) -> usize {
        match &self.held {
            Held::Words(words, nulls) => words.growth(rows) + nulls.growth(words.len() + rows),
            Held::Keywords(k) => {
                let long = if weight > crate::names::LONG { 2 * weight + 64 * rows } else { 0 };
                k.names.growth(rows, 2 * rows + weight.div_ceil(8), long).saturating_add(k.rows.growth(rows))
            }
            Held::Values(values, _) => values.growth(rows) + weight,
        }
    }

    /// The heap that making the column of its values, and of `rows` more that weigh `weight`, takes at most
    /// beside them, a run's buffers apart.
    pub(crate) fn work(&self, more: usize, weight: usize) -> usize {
        // a sequence's block of 64 codes has its 48 bytes in a vector that doubles
        let plan = |codes: usize| if codes == 0 { 0 } else { 2 * taken(2 * codes.div_ceil(64).next_power_of_two().max(4) * 48) };
        let rows = self.len() + more;
        match &self.held {
            Held::Words(..) => if self.spec.kind == ColumnKind::Float { plan(rows) } else { 0 },
            Held::Keywords(k) => {
                let n = k.names.len() + more;
                k.names.sorting(n) + 2 * taken(n * 4) + index(n) + plan(rows)
            }
            Held::Values(_, own) => {
                let n = own.elements + weight / size_of::<Value>(); // (an array takes that for each)
                // a keyword's place in the set that sorts them: a sixth of a node of the tree, or of one above
                let sorting = if self.spec.kind == ColumnKind::Keyword { taken(n * 16) + (n.div_ceil(5) + 1) * (taken(224) + taken(320) / 5) + index(n) } else { 0 };
                // the value being read, and its block's least and greatest
                let read = 4 * own.most.max(weight);
                read + sorting + if self.spec.multi { plan(n) + plan(rows + 1) + taken(rows.div_ceil(64) * 8) } else { 0 }
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn arena(&mut self) -> &mut crate::names::Arena {
        match &mut self.held {
            Held::Keywords(k) => &mut k.names.arena,
            _ => panic!("a column of keywords"),
        }
    }

    /// `Names::nearly_full`.
    pub(crate) fn nearly_full(&self) -> bool {
        matches!(&self.held, Held::Keywords(k) if k.names.nearly_full())
    }

    /// Calls `f` with the values, in the order they came or, with `order`, the one it names their rows
    /// by, and with their dictionary if they are keywords.
    fn read<T>(mut self, order: Option<&[u32]>, f: impl FnOnce(&ColumnSpec, &Read, Option<&DictPlan>) -> io::Result<T>) -> io::Result<T> {
        // the distinct keywords in order, by number
        let keywords: Vec<u32> = match &mut self.held {
            Held::Keywords(k) => k.names.sorted().into_iter().map(|n| n as u32).collect(),
            _ => Vec::new(),
        };
        let read = Read { kind: &self.spec.kind, held: &self.held, order, rows: order.map_or(self.len(), <[u32]>::len) };
        match &self.held {
            Held::Keywords(k) => {
                let mut codes = vec![0u32; keywords.len()];
                keywords.iter().enumerate().for_each(|(code, &n)| codes[n as usize] = code as u32);
                let entry = |i: usize| Ok(Cow::Borrowed(k.names.name(keywords[i])));
                let code = |i: usize, _: usize, _: &[u8]| codes.get(k.rows[read.row(i)] as usize).map(|&c| c as u64);
                with_dict(keywords.len(), &entry, &code, |plan| f(&self.spec, &read, Some(plan)))
            }
            Held::Values(values, _) if self.spec.kind == ColumnKind::Keyword => {
                let entries = dict_of(values.iter());
                let entry = |i: usize| Ok(Cow::Borrowed(entries[i]));
                let code = |_: usize, _: usize, k: &[u8]| entries.binary_search_by(|e| (*e).cmp(k)).ok().map(|i| i as u64);
                with_dict(entries.len(), &entry, &code, |plan| f(&self.spec, &read, Some(plan)))
            }
            _ => f(&self.spec, &read, None),
        }
    }

    /// Its sections in memory, encoded as `pick` says, and their tags.
    pub(crate) fn sections(self, order: Option<&[u32]>, pick: Pick) -> io::Result<([u16; 4], [Vec<u8>; 4])> {
        let mut secs: [Vec<u8>; 4] = Default::default();
        let [a, b, c, d] = &mut secs;
        let tags = self.read(order, |spec, values, dict| encode(spec, values, dict, pick, [a, b, c, d]))?;
        Ok((tags, secs))
    }

    /// The column in memory, in its smallest encoding.
    pub(crate) fn finish(self, order: Option<&[u32]>) -> ColumnData {
        let (spec, impure, rows) = (self.spec.clone(), self.impure, order.map_or(self.len(), <[u32]>::len));
        let (tags, secs) = self.sections(order, Pick::Smallest).expect("writing to memory");
        ColumnData::from_sections(spec, impure, tags, secs, rows).expect("a column encodes to what it reads")
    }

    /// Writes `finish`'s sections as column `c` of `out`; their tags.
    pub(crate) fn write(self, env: &Env, order: Option<&[u32]>, out: &mut Output, c: usize) -> io::Result<[u16; 4]> {
        self.read(order, |spec, values, dict| stream::put(env, spec, values, dict, out, c))
    }
}

/// The heap of a value's own, beside its place.
fn own_bytes(v: &Value) -> usize {
    match v {
        Value::Keyword(b) | Value::WideNumeric(b) => taken(b.len()),
        Value::Range(r) => taken(size_of::<crate::RangeValue>()) + own_bytes(&r.lower) + own_bytes(&r.upper),
        Value::Multi(els) => taken(els.len() * size_of::<Value>()) + els.iter().map(own_bytes).sum::<usize>(),
        _ => 0,
    }
}

fn elements(v: &Value) -> usize {
    if let Value::Multi(els) = v { els.len() } else { 0 }
}

/// The index of a dictionary of `n` entries (`write_dict`).
fn index(n: usize) -> usize {
    taken(n.div_ceil(16) * 8)
}

/// Calls `f` with the plan of a dictionary of `n` entries, `entry` giving each and `code` as in
/// `DictPlan`.
fn with_dict<'e, T>(n: usize, entry: &dyn Fn(usize) -> io::Result<Cow<'e, [u8]>>, code: &dyn Fn(usize, usize, &[u8]) -> Option<u64>, f: impl FnOnce(&DictPlan) -> io::Result<T>) -> io::Result<T> {
    let (body, index) = write_dict(n, entry, None)?;
    let write = |w: &mut dyn Write| write_planned_dict(n, body, &index, entry, w);
    f(&DictPlan { len: dict_len(n, body), write: &write, code })
}

/// What an encoder reads of a `ColumnBuild`.
struct Read<'b> {
    kind: &'b ColumnKind,
    held: &'b Held,
    order: Option<&'b [u32]>,
    rows: usize,
}

impl Read<'_> {
    #[inline]
    fn row(&self, i: usize) -> usize {
        self.order.map_or(i, |o| o[i] as usize)
    }
}

impl Source for Read<'_> {
    fn len(&self) -> usize {
        self.rows
    }

    fn get(&self, i: usize) -> Value<'_> {
        let r = self.row(i);
        match self.held {
            Held::Words(_, nulls) if nulls.has(r) => Value::Null,
            Held::Words(words, _) => match self.kind {
                ColumnKind::Float => Value::Float(f64::from_bits(words[r])),
                ColumnKind::Bool => Value::Bool(words[r] != 0),
                ColumnKind::Date => Value::Date(words[r] as i32),
                ColumnKind::Timestamp | ColumnKind::TimestampTz => Value::Time(words[r] as i64),
                _ => Value::Int(words[r] as i64),
            },
            Held::Keywords(k) => match k.rows[r] {
                NONE => Value::Null,
                n => Value::Keyword(Cow::Borrowed(k.names.name(n))),
            },
            Held::Values(values, _) => values[r].clone().shorten(),
        }
    }
}
