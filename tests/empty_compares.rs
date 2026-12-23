//! No search compares nothing once a term, a block or a row. An empty `Vec`'s address is unmapped, and
//! glibc's AVX-512 `memcmp` of no bytes there takes about 52 ns on Zen 4, against 1.6 at a mapped one
//! (`bench/empty_compares.rs`). This binary has its own `memcmp` and `bcmp`, which count such calls on
//! the calling thread, so the test shows on any machine what only some are slow at.

use std::borrow::Cow;
use std::cell::Cell;
use std::ffi::c_void;
use std::hint::black_box;

use bitbm25::{Agg, AllVisible, Analyzer, BuildOptions, Builder, CmpOp, ColumnKind, ColumnSpec, FieldSpec, Filter, Merge, Part, Pred, Query, Schema, SchemaId, Search, Segment, TextValue, Value};

thread_local! {
    static EMPTY: Cell<u64> = const { Cell::new(0) };
}

/// C's `memcmp`, a byte at a time (volatile: the compiler must not find a `memcmp` in it).
#[no_mangle]
unsafe extern "C" fn memcmp(a: *const c_void, b: *const c_void, n: usize) -> i32 {
    let (a, b) = (a.cast::<u8>(), b.cast::<u8>());
    if n == 0 && (a as usize).min(b as usize) < 4096 {
        EMPTY.set(EMPTY.get() + 1);
    }
    for i in 0..n {
        // SAFETY: the caller's two runs of `n` bytes.
        let (x, y) = unsafe { (a.add(i).read_volatile(), b.add(i).read_volatile()) };
        if x != y {
            return i32::from(x) - i32::from(y);
        }
    }
    0
}

#[no_mangle]
unsafe extern "C" fn bcmp(a: *const c_void, b: *const c_void, n: usize) -> i32 {
    // SAFETY: as `memcmp`.
    unsafe { memcmp(a, b, n) }
}

/// The comparisons of no bytes at an unmapped address that `f` makes, and its result.
fn empty<T>(f: impl FnOnce() -> T) -> (u64, T) {
    let before = EMPTY.get();
    let r = f();
    (EMPTY.get() - before, r)
}

const TERMS: usize = 5_000;
const ROWS: u64 = 64_000;

/// What a pattern, a filter or an aggregate may compare for nothing: a few times a segment.
const ONCE: u64 = 40;

#[test]
fn the_counter_counts() {
    let nothing: Vec<u8> = Vec::new();
    assert_eq!(empty(|| black_box(&nothing[..]) == black_box(&nothing[..])).0, 1);
    assert_eq!(empty(|| black_box(&nothing[..]).cmp(black_box(b"a"))).0, 1);
    assert_eq!(empty(|| black_box(&b"b"[..]) == black_box(b"a")).0, 0);
}

/// Patterns that must look at every term of a lexicon: no prefix, no suffix, no lower bound.
#[test]
fn patterns_compare_nothing_a_term() {
    let mut b = Builder::new(BuildOptions::default()).unwrap();
    for i in 0..TERMS {
        b.add(i as u64, &format!("a{i}foo{}", i % 7)).unwrap();
    }
    let part = Part::new(b.finish().unwrap(), None);
    let fuzzy = |prefix| Query::Fuzzy { term: "a12foo3".into(), distance: 1, prefix, transpositions: false };
    let mut bad = Vec::new();
    for (q, rows) in [
        (Query::Wildcard("*foo3*".into()), TERMS.div_ceil(7) as u64),
        (Query::Wildcard("*9foo3".into()), 0),
        (Query::Wildcard("a*foo3*".into()), TERMS.div_ceil(7) as u64),
        (Query::Regex(".*1foo3".into()), 0),
        (fuzzy(0), 0),
        (Query::Range { lower: None, upper: Some("a2".into()) }, 0),
        (Query::Range { lower: None, upper: None }, TERMS as u64),
    ] {
        let search = || Search::new(vec![part.clone()], q.clone()).unwrap().count(&mut AllVisible).unwrap();
        let (n, found) = empty(search);
        assert!(found > 0 && (rows == 0 || found.abs_diff(rows) <= 1), "{q:?} found {found} rows");
        if n > ONCE {
            bad.push(format!("{q:?}: {n}"));
        }
    }
    assert!(bad.is_empty(), "comparisons of nothing over {TERMS} terms: {bad:#?}");
}

/// The encodings of a keyword column: codes into a dictionary, or each row's bytes.
const KINDS: [(&str, bool); 2] = [("codes", false), ("values", true)];

/// Rows of one keyword column, every fourth '' and the others of 1,000 kinds, as a segment kept as
/// its values if `plain`.
fn keywords(from: u64, plain: bool) -> Segment {
    bitbm25::force_plain_columns(plain);
    let mut o = BuildOptions::default();
    o.schema = Some(Schema::new(SchemaId::default(), vec![FieldSpec::new(Analyzer::whitespace())], vec![ColumnSpec::new(ColumnKind::Keyword, false)]));
    let mut b = Builder::new(o).unwrap();
    for i in from..from + ROWS {
        let k = if i % 4 == 0 { Vec::new() } else { format!("k{:06}", i * 7 % 1_000).into_bytes() };
        b.add_row(i, &[Some(TextValue::One("x"))], &[Value::Keyword(Cow::Owned(k))]).unwrap();
    }
    let s = b.finish().unwrap();
    bitbm25::force_plain_columns(false);
    s
}

/// A filter's constant '' over a column of either encoding: nothing is compared once a block, nor
/// once a row.
#[test]
fn filters_compare_nothing_a_block() {
    let nothing = || Value::Keyword(Cow::Owned(Vec::new()));
    let mut bad = Vec::new();
    for (kind, plain) in KINDS {
        let part = Part::new(keywords(0, plain), None);
        let cmp = |op| Filter::Cmp { col: 0, op, value: nothing() };
        for (f, rows) in [
            (cmp(CmpOp::Eq), ROWS / 4),
            (cmp(CmpOp::Ne), ROWS / 4 * 3),
            (cmp(CmpOp::Le), ROWS / 4),
            (cmp(CmpOp::Gt), ROWS / 4 * 3),
            (Filter::In { col: 0, values: vec![nothing(), Value::Keyword(Cow::Borrowed(b"z"))] }, ROWS / 4),
            (Filter::Prefix { col: 0, prefix: Vec::new() }, ROWS),
        ] {
            // beside a leaf (`keep`), and alone in a tree (`tri`)
            let leaf = Pred::Leaf { field: 0, query: Query::Term("x".into()), weight: bitbm25::Weighting::Bm25 };
            for (path, p) in [("beside a leaf", Pred::And(vec![leaf.clone(), Pred::Filter(f.clone())])), ("alone", Pred::Filter(f.clone()))] {
                let (n, found) = empty(|| Search::new(vec![part.clone()], p).unwrap().count(&mut AllVisible).unwrap());
                assert_eq!(found, rows, "{kind}, {path}: {f:?}");
                if n > ONCE {
                    bad.push(format!("{kind}, {path}, {f:?}: {n}"));
                }
            }
        }
    }
    assert!(bad.is_empty(), "comparisons of nothing over {ROWS} rows: {bad:#?}");
}

/// Rows whose key is '': built, merged, grouped and counted by value.
#[test]
fn rows_of_nothing_compare_nothing() {
    let mut bad = Vec::new();
    for (kind, plain) in KINDS {
        let (n, one) = empty(|| keywords(0, plain));
        let two = keywords(ROWS, plain);
        let mut seen = vec![("a build", n)];
        let parts = || vec![Part::new(one.clone(), None), Part::new(two.clone(), None)];
        let (n, info) = empty(|| Merge::new(parts()).unwrap().write_to(&mut std::io::sink()).unwrap());
        assert_eq!(info.rows, 2 * ROWS);
        seen.push(("a merge", n));
        for (what, aggs, by) in [("a facet", Agg::Facet(0), vec![]), ("min", Agg::Min(0), vec![]), ("count distinct", Agg::CountDistinct(0), vec![]), ("a group by", Agg::Count(None), vec![0u16])] {
            let (n, _) = empty(|| Search::new(parts(), Pred::True).unwrap().aggregate(&[aggs], &by, &mut AllVisible).unwrap());
            seen.push((what, n));
        }
        bad.extend(seen.into_iter().filter(|(_, n)| *n > ONCE).map(|(what, n)| format!("{kind}, {what}: {n}")));
    }
    assert!(bad.is_empty(), "comparisons of nothing over {ROWS} rows, a quarter of them '': {bad:#?}");
}
