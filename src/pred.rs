//! Contract v2's predicate and ordering: the WHERE clause as far as the index can evaluate it,
//! three-valued, and the sort keys a scan supplies.

use std::io;

use crate::{bad_input, Query, Value};

/// A predicate tree over one row space. Leaves (`==>` predicates) are the only scored nodes; a
/// row's score is the sum over the leaves it satisfies (dis-max: the max of its children).
/// Evaluated with SQL's three-valued logic; a row matches only if TRUE. Parts the host can't push
/// down are `True` here and stay heap quals.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq)]
pub enum Pred {
    /// `field ==> query`: UNKNOWN where the row's field is NULL.
    Leaf { field: u16, query: Query, weight: Weighting },
    Filter(Filter),
    And(Vec<Pred>),
    Or(Vec<Pred>),
    Not(Box<Pred>),
    DisMax(Vec<Pred>),
    True,
}

/// Today's search: one query on field 0, scored by BM25.
impl From<Query> for Pred {
    fn from(query: Query) -> Pred {
        Pred::Leaf { field: 0, query, weight: Weighting::Bm25 }
    }
}

/// How a leaf scores a row that satisfies it.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Weighting {
    Bm25,
    /// This score, whatever the row holds.
    Constant(f32),
}

/// A filter on a covered column, with Postgres's semantics for its kind; a NULL value is UNKNOWN.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq)]
pub enum Filter {
    Cmp { col: u16, op: CmpOp, value: Value<'static> },
    In { col: u16, values: Vec<Value<'static>> },
    /// Keyword starts with these bytes.
    Prefix { col: u16, prefix: Vec<u8> },
    IsNull(u16),
    RangeOp { col: u16, op: RangeOp, value: Value<'static> },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CmpOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

/// `&&`, `@>`, `<@`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RangeOp {
    Overlaps,
    Contains,
    ContainedBy,
}

/// One key of a search's order; the id ascending always follows the last.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SortKey {
    /// Score descending.
    Score,
    Column { col: u16, desc: bool, nulls_first: bool },
}

/// A row's place in a search's order: its value for each sort key, then its id.
#[derive(Clone, Debug, PartialEq)]
pub struct SortTuple {
    pub keys: Vec<SortValue>,
    pub id: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub enum SortValue {
    Score(f32),
    Value(Value<'static>),
}

impl SortTuple {
    /// Little-endian: the id (u64), the key count (u16), then per key a tag byte (0: a score as
    /// f32 bits; 1: a value in `Value`'s encoding). For a host that keeps the threshold in shared
    /// memory.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend(self.id.to_le_bytes());
        b.extend((self.keys.len() as u16).to_le_bytes());
        for k in &self.keys {
            match k {
                SortValue::Score(s) => {
                    b.push(0);
                    b.extend(s.to_bits().to_le_bytes());
                }
                SortValue::Value(v) => {
                    b.push(1);
                    v.encode(&mut b);
                }
            }
        }
        b
    }

    pub fn from_bytes(mut b: &[u8]) -> io::Result<SortTuple> {
        let bad = || bad_input("malformed sort tuple bytes");
        let (id, rest) = b.split_first_chunk::<8>().ok_or_else(bad)?;
        let (n, rest) = rest.split_first_chunk::<2>().ok_or_else(bad)?;
        let (id, n) = (u64::from_le_bytes(*id), u16::from_le_bytes(*n));
        b = rest;
        let mut keys = Vec::with_capacity(n as usize);
        for _ in 0..n {
            let (&tag, rest) = b.split_first().ok_or_else(bad)?;
            b = rest;
            keys.push(match tag {
                0 => {
                    let (s, rest) = b.split_first_chunk::<4>().ok_or_else(bad)?;
                    b = rest;
                    SortValue::Score(f32::from_bits(u32::from_le_bytes(*s)))
                }
                1 => SortValue::Value(Value::decode(&mut b)?),
                _ => return Err(bad()),
            });
        }
        if !b.is_empty() {
            return Err(bad());
        }
        Ok(SortTuple { keys, id })
    }
}

/// The threshold a bounded cursor may skip below: the host's k-th best accepted row's tuple,
/// raised only by the host (in shared memory for parallel workers). The engine only reads it and
/// skips only rows that sort strictly after it.
pub trait SharedThreshold: Send + Sync {
    fn get(&self) -> Option<SortTuple>;
}
