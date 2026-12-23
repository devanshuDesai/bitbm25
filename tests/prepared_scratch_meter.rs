//! The prepared merge's scratch meter (feature `measure`, write-path plan Task 10, RC-I6): the
//! segment `PreparedMerge::assemble` writes is counted against its directory's own count, so it is
//! released when that directory drops, on every ending: assembled and dropped, refused partway by
//! the output limit, and cancelled through its stop. Its own test binary with one test, so no other
//! merge moves the process's count while it measures.
#![cfg(feature = "measure")]

use std::borrow::Cow;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::sync::Arc;

use bitbm25::{oracle, take_scratch_peak, Analyzer, BuildOptions, Builder, ColumnKind, ColumnSpec, FieldSpec, Merge, Part, Schema, SchemaId, TextValue, Value};

/// Two segments of a field with positions (a merge to a file spills its postings) and a keyword
/// column (whose sections go through files too).
fn parts() -> Vec<Part> {
    let mut field = FieldSpec::new(Analyzer::whitespace());
    field.positions = true;
    let schema = Schema::new(SchemaId::default(), vec![field], vec![ColumnSpec::new(ColumnKind::Keyword, false)]);
    (0..2u64)
        .map(|p| {
            let mut o = BuildOptions::default();
            o.schema = Some(schema.clone());
            let mut b = Builder::new(o).unwrap();
            for (i, d) in oracle::corpus(3000, 11 + p, 40).iter().enumerate() {
                let id = p * 10_000 + i as u64;
                b.add_row(id, &[Some(TextValue::One(d))], &[Value::Keyword(Cow::Owned(format!("k{}", id % 97).into_bytes()))]).unwrap();
            }
            Part::new(b.finish().unwrap(), None)
        })
        .collect()
}

#[test]
fn prepared_scratch_released() {
    let dir = std::env::temp_dir().join(format!("bitbm25-prepared-scratch-meter-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    take_scratch_peak();

    // ten assembles of a small prepared merge, each dropped
    let mut len = 0;
    for _ in 0..10 {
        let a = Merge::new(parts()).unwrap().scratch(&dir).prepare().unwrap().assemble().unwrap();
        assert!(a.len() > 0);
        len = a.len();
        drop(a);
    }
    assert!(take_scratch_peak() >= len, "the control: the assembled segment was counted while it lived");

    // one whose output limit refuses partway: some of the segment was written first
    let e = Merge::new(parts()).unwrap().scratch(&dir).prepare().unwrap().output_limit(len / 2).assemble().err().expect("refused");
    assert!(e.to_string().contains("merge-scratch-limit") || format!("{e:?}").contains("merge-scratch-limit"), "{e}");
    assert!(take_scratch_peak() > 0, "the control: the refused merge wrote scratch before it was refused");

    // and ones cancelled through their stop, at each point they can be: the stop answers true from
    // its n-th call on, once assembly has begun
    let mut cancelled_with_bytes = 0;
    for n in 0.. {
        let calls = Arc::new(AtomicUsize::new(0));
        let armed = Arc::new(AtomicBool::new(false));
        let (c, a) = (calls.clone(), armed.clone());
        let stop = move || a.load(Relaxed) && c.fetch_add(1, Relaxed) >= n;
        let prepared = Merge::new(parts()).unwrap().scratch(&dir).interrupt(stop).prepare().unwrap();
        armed.store(true, Relaxed);
        take_scratch_peak();
        match prepared.assemble() {
            Ok(a) => {
                drop(a);
                break;
            }
            Err(e) => {
                assert_eq!(e.kind(), std::io::ErrorKind::Interrupted, "{e}");
                cancelled_with_bytes += usize::from(take_scratch_peak() > 0);
            }
        }
        assert!(n < 10_000, "a stop that never lets assembly finish");
    }
    assert!(cancelled_with_bytes > 0, "the control: some cancelled merge had written scratch");

    // every assembled file and directory is dropped: nothing is held
    take_scratch_peak();
    assert_eq!(take_scratch_peak(), 0, "every scratch byte released with its directory");
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0, "and the directory is empty");
    std::fs::remove_dir_all(&dir).unwrap();
}
