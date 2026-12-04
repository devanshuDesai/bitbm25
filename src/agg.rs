//! Contract v2's aggregates: portable states per group, which the host turns into SQL values with
//! Postgres's own functions.

use std::io;

use crate::{unbuilt, Value};

/// One aggregate over a covered column.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Agg {
    /// `count(*)` with `None`, else the column's non-NULL values.
    Count(Option<u16>),
    Sum(u16),
    Min(u16),
    Max(u16),
    Avg(u16),
}

/// One row per group, in no particular order.
#[non_exhaustive]
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AggOutput {
    pub groups: Vec<Group>,
}

#[non_exhaustive]
#[derive(Clone, Debug, PartialEq)]
pub struct Group {
    /// The group-by columns' values (NULLs group together); empty without `group_by`.
    pub key: Vec<Value<'static>>,
    pub rows: u64,
    /// One per aggregate asked for, in order.
    pub states: Vec<AggState>,
}

/// An aggregate's state: what it needs of count, min, max and sum is filled in.
#[non_exhaustive]
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AggState {
    /// Non-NULL inputs.
    pub count: u64,
    pub min: Option<Value<'static>>,
    pub max: Option<Value<'static>>,
    /// None when there were no non-NULL inputs.
    pub sum: Option<Sum>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Sum {
    /// Integers and numerics: exact.
    Exact(BigSum),
    /// Floats: exactly rounded, specials combined by Postgres's rules.
    Float(f64),
}

/// An exact sum: `(-1)^negative × magnitude × 10^(−scale)`, plus how many NaN and infinite
/// numeric inputs there were.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BigSum {
    pub negative: bool,
    /// Big-endian, no leading zero bytes; empty for zero.
    pub magnitude: Vec<u8>,
    pub scale: i16,
    pub nan: u64,
    pub pos_inf: u64,
    pub neg_inf: u64,
}

impl AggOutput {
    /// Removes `other`'s rows from these groups: counts and exact sums only (anything else must
    /// be recomputed, and fails).
    pub fn subtract(&mut self, _other: &AggOutput) -> io::Result<()> {
        Err(unbuilt("aggregate subtraction", 13))
    }
}
