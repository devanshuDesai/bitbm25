//! Piece 7, Covering (`docs/superpowers/specs/2026-12-03-covering-design.md`): conformance through
//! the public API, against the oracle.

use std::borrow::Cow;
use std::sync::Arc;

use bitbm25::oracle::{self, Row};
use bitbm25::{Analyzer, BuildOptions, Builder, ColumnKind as K, ColumnSpec, Decimal, FieldSpec, Part, Pred, Schema, SchemaId, Search, SharedThreshold, SortKey, SortTuple, Value};

/// A segment of `rows` under `s`, and its part with the rows marked excluded left out.
fn build_rows(s: &Schema, rows: &[Row]) -> Part {
    let mut o = BuildOptions::default();
    o.schema = Some(s.clone());
    let mut b = Builder::new(o).unwrap();
    for r in rows {
        let els: Vec<Vec<&str>> = r.texts.iter().take(s.fields.len()).map(|t| t.as_ref().map_or_else(Vec::new, |t| t.iter().map(String::as_str).collect())).collect();
        let texts: Vec<Option<bitbm25::TextValue>> = r.texts.iter().take(s.fields.len()).zip(&els).map(|(t, e)| t.as_ref().map(|_| bitbm25::TextValue::Many(e))).collect();
        b.add_row(r.id, &texts, &r.values[..s.columns.len().min(r.values.len())]).unwrap();
    }
    let seg = b.finish().unwrap();
    let ex = seg.exclude(None, |id| rows.iter().any(|r| r.id == id && r.excluded)).unwrap();
    Part::new(seg, Some(ex))
}

fn schema(kinds: &[(K, bool)]) -> Schema {
    Schema::new(SchemaId { base: 7, paths: 0 }, vec![FieldSpec::new(Analyzer::whitespace())], kinds.iter().map(|(k, m)| ColumnSpec::new(k.clone(), *m)).collect())
}

fn ids(h: &[(u64, f32)]) -> Vec<u64> {
    h.iter().map(|x| x.0).collect()
}

struct Never;
impl SharedThreshold for Never {
    fn get(&self) -> Option<SortTuple> {
        None
    }
}

mod order {
    use super::*;

    #[test]
    fn range_sort_keys_equal_oracle() {
        let s = schema(&[(K::Int, false), (K::Range(Box::new(K::Int)), false), (K::Range(Box::new(K::NumericAny)), false)]);
        let rows = oracle::random_rows(3, &s, 3_000);
        let parts: Vec<Part> = rows.chunks(1_000).map(|c| build_rows(&s, c)).collect();
        let live: Vec<Row> = rows.iter().filter(|r| !r.excluded).cloned().collect();
        for col in [1u16, 2] {
            for (desc, nulls_first) in [(false, false), (false, true), (true, false), (true, true)] {
                for first in [true, false] {
                    let key = SortKey::Column { col, desc, nulls_first };
                    let keys = if first { vec![key] } else { vec![SortKey::Column { col: 0, desc: false, nulls_first: false }, key] };
                    let want: Vec<u64> = oracle::search(&live, &s, &Pred::True, &keys).into_iter().map(|x| x.0).collect();
                    let got: Vec<(u64, f32)> = Search::new(parts.clone(), Pred::True).unwrap().order(keys.clone()).unwrap().cursor().map(|r| r.unwrap()).collect();
                    assert_eq!(ids(&got), want, "col {col} desc {desc} nulls_first {nulls_first} first {first}");
                    let top: Vec<(u64, f32)> = Search::new(parts.clone(), Pred::True).unwrap().order(keys).unwrap().bounded(10, Arc::new(Never)).take(10).map(|r| r.unwrap()).collect();
                    assert_eq!(ids(&top), want[..10]);
                }
            }
        }
    }

    #[test]
    fn numeric_any_only_inside_a_range() {
        let s = schema(&[(K::NumericAny, false), (K::Range(Box::new(K::NumericAny)), false)]);
        let mut o = BuildOptions::default();
        o.schema = Some(s);
        let mut b = Builder::new(o).unwrap();
        let one = Value::Numeric(Decimal::Finite { digits: 15, scale: 1 });
        assert!(b.add_row(1, &[None], &[one.clone()]).is_err(), "a bare NumericAny value is refused");
        let r = Value::Range(Box::new(bitbm25::RangeValue { lower: one, upper: Value::Numeric(Decimal::Finite { digits: 200, scale: 2 }), flags: Default::default() }));
        b.add_row(1, &[None], &[Value::Null, r]).unwrap();
        let _ = Cow::<[u8]>::Borrowed(&[]);
    }
}
