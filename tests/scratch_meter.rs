//! The scratch meter (feature `measure`, write-path plan Task 3: `measure_scratch_peak`): a merge's
//! temporary files are counted as they are written, and released with their directories. Its own
//! test binary with one test, so no other merge moves the process's count while it measures.
#![cfg(feature = "measure")]

use std::borrow::Cow;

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
fn scratch_counted_as_written() {
    let dir = std::env::temp_dir().join(format!("bitbm25-scratch-meter-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    take_scratch_peak();
    // positive control: a merge in memory writes no scratch file
    let mut mem = Vec::new();
    Merge::new(parts()).unwrap().write_to(&mut mem).unwrap();
    assert_eq!(take_scratch_peak(), 0, "a merge without scratch");
    // with scratch: the whole segment is assembled there, beside its spilled postings and its
    // column's section files, which are copied into it at the end
    let mut out = Vec::new();
    Merge::new(parts()).unwrap().scratch(&dir).write_to(&mut out).unwrap();
    assert_eq!(out, mem, "the same segment either way");
    let peak = take_scratch_peak();
    assert!(peak > out.len() as u64, "peak {peak}: at least the segment ({}) and what was copied into it", out.len());
    assert!(peak < 3 * out.len() as u64, "peak {peak}: each section is on disk at most twice ({})", out.len());
    assert_eq!(take_scratch_peak(), 0, "every scratch byte released with its directory");
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0, "and the directory is empty");
    std::fs::remove_dir_all(&dir).unwrap();
}
