//! The scratch observer (feature `measure`; write-path plan Task 10, RC-I7, review M4: the W0m half): a host's function
//! `set_scratch_observer` installs is told every change in the bytes scratch files hold, on
//! whatever thread makes it. Two threads write scratch and hold mid-write: the observer's sum is
//! the meter's live bytes; after both drop, it is 0. Its own test binary with one test, since the
//! meter and the observer are process-wide.
#![cfg(feature = "measure")]

use std::borrow::Cow;
use std::sync::atomic::{AtomicI64, Ordering::Relaxed};
use std::sync::{Arc, Barrier};

use bitbm25::{oracle, set_scratch_observer, take_scratch_peak, Analyzer, BuildOptions, Builder, ColumnKind, ColumnSpec, FieldSpec, Merge, Part, Schema, SchemaId, TextValue, Value};

static SUM: AtomicI64 = AtomicI64::new(0);

fn observed(delta: i64) {
    SUM.fetch_add(delta, Relaxed);
}

fn parts(seed: u64) -> Vec<Part> {
    let mut field = FieldSpec::new(Analyzer::whitespace());
    field.positions = true;
    let schema = Schema::new(SchemaId::default(), vec![field], vec![ColumnSpec::new(ColumnKind::Keyword, false)]);
    (0..2u64)
        .map(|p| {
            let mut o = BuildOptions::default();
            o.schema = Some(schema.clone());
            let mut b = Builder::new(o).unwrap();
            for (i, d) in oracle::corpus(3000, seed + p, 40).iter().enumerate() {
                let id = p * 10_000 + i as u64;
                b.add_row(id, &[Some(TextValue::One(d))], &[Value::Keyword(Cow::Owned(format!("k{}", id % 97).into_bytes()))]).unwrap();
            }
            Part::new(b.finish().unwrap(), None)
        })
        .collect()
}

/// A merge to `out` under `dir`, its stop called (from the calling thread) between its batches.
fn merge(seed: u64, dir: &std::path::Path, stop: impl Fn() -> bool + Send + 'static) -> Vec<u8> {
    let mut out = Vec::new();
    Merge::new(parts(seed)).unwrap().scratch(dir).interrupt(stop).write_to(&mut out).unwrap();
    out
}

#[test]
fn scratch_observer_counts_threads() {
    let dir = std::env::temp_dir().join(format!("bitbm25-scratch-observer-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();

    // a solo merge, to find the stop's first call that comes after scratch was written: the
    // observer's sum is nonzero then (a merge is deterministic: so is its call count)
    set_scratch_observer(observed);
    let calls = Arc::new(AtomicI64::new(0));
    let first = Arc::new(AtomicI64::new(-1));
    let (c, f) = (calls.clone(), first.clone());
    let solo = merge(11, &dir, move || {
        let n = c.fetch_add(1, Relaxed);
        if SUM.load(Relaxed) > 0 {
            let _ = f.compare_exchange(-1, n, Relaxed, Relaxed);
        }
        false
    });
    assert!(!solo.is_empty());
    let at = first.load(Relaxed);
    assert!(at >= 0, "the stop is called after scratch was written");
    assert_eq!(SUM.load(Relaxed), 0, "the observer's sum is 0 once the merge dropped its files");
    take_scratch_peak();

    // two threads, each held at its stop's `at`-th call: the main thread reads the sum while both
    // wait, and again once both are done
    let held = Arc::new(Barrier::new(3));
    let threads: Vec<_> = [11u64, 11]
        .into_iter()
        .map(|seed| {
            let (d, b) = (dir.clone(), held.clone());
            let n = std::sync::atomic::AtomicI64::new(0);
            std::thread::spawn(move || {
                merge(seed, &d, move || {
                    if n.fetch_add(1, Relaxed) == at {
                        b.wait(); // both threads are mid-write
                        b.wait(); // the main thread has read
                    }
                    false
                })
            })
        })
        .collect();
    held.wait();
    let sum = SUM.load(Relaxed);
    take_scratch_peak(); // the peak restarts at what is live: the next reading is exactly that
    let live = take_scratch_peak() as i64;
    assert!(sum > 0, "both threads hold scratch");
    assert_eq!(sum, live, "the observer's sum is the meter's live bytes, from two threads");
    held.wait();
    for t in threads {
        t.join().unwrap();
    }
    assert_eq!(SUM.load(Relaxed), 0, "after both dropped, the observer's sum is 0");
    take_scratch_peak();
    assert_eq!(take_scratch_peak(), 0, "and so is the meter's");
    std::fs::remove_dir_all(&dir).unwrap();
}
