//! Piece 7, Covering: a merge streams its columns, so its heap stays within `memory_needed()` and
//! doesn't grow with value size. Its own binary for the counting allocator; release only (debug
//! builds check every assembled segment deeply, which reads whole columns).

use std::alloc::{GlobalAlloc, Layout, System};
use std::borrow::Cow;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

use bitbm25::{Analyzer, BuildOptions, Builder, ColumnKind as K, ColumnSpec, Decimal, FieldSpec, Merge, Part, RangeFlags, RangeValue, Schema, SchemaId, TextValue, Value};

struct Counting;
static NOW: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(l) };
        if !p.is_null() {
            let now = NOW.fetch_add(l.size(), Relaxed) + l.size();
            PEAK.fetch_max(now, Relaxed);
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        unsafe { System.dealloc(p, l) };
        NOW.fetch_sub(l.size(), Relaxed);
    }
}

#[global_allocator]
static A: Counting = Counting;

fn parts(big: usize) -> Vec<Part> {
    let s = Schema::new(SchemaId::default(), vec![FieldSpec::new(Analyzer::whitespace())], vec![ColumnSpec::new(K::Keyword, false), ColumnSpec::new(K::Keyword, true), ColumnSpec::new(K::Range(Box::new(K::NumericAny)), false)]);
    (0..2u64)
        .map(|p| {
            let mut o = BuildOptions::default();
            o.schema = Some(s.clone());
            let mut b = Builder::new(o).unwrap();
            for i in 0..200u64 {
                let id = p * 1000 + i;
                let kw = |tag: u64, n: usize| Value::Keyword(Cow::Owned({ let mut v = vec![b'a' + (tag % 26) as u8; n]; v.extend(tag.to_le_bytes()); v }));
                let one = if i % 20 == 0 { kw(id, big) } else { kw(id % 7, 8) };
                let many = if i == 7 { Value::Multi(Cow::Owned((0..15).map(|e| kw(id * 100 + e, big / 16)).collect())) } else { Value::Multi(Cow::Owned(vec![kw(i % 3, 4)])) };
                let n = |d: i128, s: i16| Value::Numeric(Decimal::Finite { digits: d, scale: s });
                let range = Value::Range(Box::new(RangeValue { lower: n(-(i as i128) * 10i128.pow(30), 30), upper: n(10i128.pow(37) + i as i128, 2), flags: RangeFlags { lower_inc: true, ..Default::default() } }));
                b.add_row(id, &[Some(TextValue::One("x y"))], &[one, many, range]).unwrap();
            }
            let seg = b.finish().unwrap();
            let ex = seg.exclude(None, |id| id % 9 == 0).unwrap();
            Part::new(seg, Some(ex))
        })
        .collect()
}

/// The merge's peak heap beyond what was live before it, and what it said it needs.
fn merge_peak(parts: Vec<Part>) -> (usize, usize) {
    let dir = std::env::temp_dir().join(format!("bitbm25-cv-mem-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let m = Merge::new(parts).unwrap().scratch(&dir);
    let need = m.memory_needed();
    let m = m.memory(need);
    let base = NOW.load(Relaxed);
    PEAK.store(base, Relaxed);
    m.write_to(&mut std::io::sink()).unwrap();
    let peak = PEAK.load(Relaxed) - base;
    std::fs::remove_dir_all(&dir).unwrap();
    (peak, need)
}

#[test]
#[cfg_attr(debug_assertions, ignore = "release only: debug builds verify every assembled segment deeply")]
fn merge_peak_is_bounded() {
    let (small, need_small) = merge_peak(parts(1 << 20));
    let (large, need_large) = merge_peak(parts(16 << 20));
    eprintln!("peak with 1 MiB values {small}, needs {need_small}; with 16 MiB values {large}, needs {need_large}");
    assert!(small <= need_small && large <= need_large, "a merge passed its memory_needed()");
    assert!(large <= small + (1 << 20), "the merge's heap grew with value size: {small} → {large}");
    assert!(need_large <= need_small + (1 << 20), "memory_needed grew with value size: {need_small} → {need_large}");
}
