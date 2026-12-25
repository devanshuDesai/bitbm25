//! A run of a build (`Builder::write_run`): the segment that the builder writes otherwise.

use std::io::Cursor;

use bitbm25::oracle::{random_rows, Row};

use super::build::{assert_same, everything, filled, forms, plain_tags, Files};
use super::*;

/// Rows whose runs have every form of every section: (name, schema, tuning, rows).
fn run_cases() -> Vec<(String, Schema, &'static str, Vec<Row>)> {
    let row = |id: u64, (texts, values): (Vec<Option<String>>, Vec<Value<'static>>)| Row { id, texts: texts.into_iter().map(|t| t.map(|t| vec![t])).collect(), values, excluded: false };
    let mut all = Vec::new();
    for order in [Some(1), Some(2), None] {
        let s = everything(order);
        for n in [0, 1, 64, 5_000] {
            all.push((format!("{n} rows of everything by {order:?}"), s.clone(), "", random_rows(71, &s, n)));
        }
        all.push((format!("added, {order:?}"), s.clone(), "order=added", random_rows(72, &s, 900)));
    }
    let (text, mut r) = (one_field(true), Rng(9));
    all.push(("forms".into(), text.clone(), "", (0..30_000).map(|id| row(id, forms(id, &mut r))).collect()));
    all.push(("forms without positions".into(), one_field(false), "", (0..30_000).map(|id| row(id, forms(id, &mut r))).collect()));
    // ids out of order and past 32 bits, a length past 16, and names past what a builder's blocks take
    let long = |id: u64| match id % 300 {
        7 => words(70_000, |k| format!("d{}", k % 900)),
        8 => format!("{} {}", "l".repeat(1_500 + id as usize), "m".repeat(40_000)),
        _ => format!("d{} e", id % 60),
    };
    all.push(("wide".into(), text, "", (0..900).map(|i| (i * 7919 % 900, i)).map(|(id, i)| row(id << 30 | i, (vec![Some(long(id))], vec![]))).collect()));
    let mut s = Schema::new(SchemaId { base: 4400, paths: 0 }, vec![], vec![ColumnSpec::new(ColumnKind::Keyword, false), ColumnSpec::new(ColumnKind::Keyword, false), ColumnSpec::new(ColumnKind::Keyword, true), ColumnSpec::new(ColumnKind::Int, true)]);
    s.order_field = None;
    let word = |s: String| Value::Keyword(s.into_bytes().into());
    let values = |id: u64| vec![word(format!("{:0>200x}", id.wrapping_mul(0x9e37_79b9_7f4a_7c15))), if id % 9 == 0 { Value::Null } else { word(format!("k{}", id % 30)) }, plain_tags(id, 3_000, 5_000), Value::Multi((0..id % 4).map(|k| Value::Int((id * k) as i64)).collect::<Vec<_>>().into())];
    all.push(("keywords".into(), s.clone(), "", (0..3_000).map(|i| i * 7919 % 3_000).map(|id| row(id, (vec![], values(id)))).collect()));
    all.push(("keywords as added".into(), s, "order=added", (0..700).map(|id| row(id, (vec![], values(id)))).collect()));
    all
}

/// A run is the segment its builder writes otherwise, whatever memory it is given, and leaves no file.
#[test]
fn a_run_is_the_builders_segment() {
    let _g = serial();
    let mut most = 0;
    for (name, s, tuning, rows) in run_cases() {
        for set in [Builder::as_one_build as fn(Builder) -> Builder, |b| b] {
            let mut want = Vec::new();
            let info = filled(set, &s, tuning, &rows).write_to(&mut want).unwrap();
            let mut made = [0; 2];
            for (memory, made) in [1 << 30, 0].into_iter().zip(&mut made) {
                let (files, mut out) = (Files::new("run"), Cursor::new(Vec::new()));
                let got = filled(set, &s, tuning, &rows).write_run(memory, &files, &mut out).unwrap();
                assert_same(&format!("{name} in {memory}"), out.get_ref(), &want);
                assert_eq!(got, info, "{name} in {memory}");
                assert_eq!(files.counts.live.load(Relaxed), 0, "{name} in {memory}: files left");
                *made = files.counts.made.load(Relaxed);
            }
            assert_eq!(made[0], 0, "{name}: files where there is memory");
            most = most.max(made[1]);
        }
    }
    assert!(most > 20, "{most} files at most");
}

/// What ends a run early is an error, at whatever call of the files, the output or the host's stop, and
/// no file is left.
#[test]
fn a_run_fails_cleanly() {
    let _g = serial();
    let s = everything(None);
    let rows = random_rows(5, &s, 2_500);
    let run = |fail: u64, damage: u64, stop: u64| {
        let files = Files::new("run");
        files.counts.fail.store(fail, Relaxed);
        files.counts.damage.store(damage, Relaxed);
        let stops = Arc::new(AtomicU64::new(0));
        let mine = stops.clone();
        // (the rows are added before the calls count)
        let b = filled(Builder::as_one_build, &s, "", &rows).interrupt(move || mine.fetch_add(1, Relaxed) + 1 == stop);
        let r = b.write_run(0, &files, &mut Cursor::new(Vec::new()));
        assert_eq!(files.counts.live.load(Relaxed), 0, "files left");
        (r.map(drop), files.counts.calls.load(Relaxed), files.counts.maps.load(Relaxed), stops.load(Relaxed))
    };
    let (r, calls, maps, stops) = run(0, 0, 0);
    r.unwrap();
    assert!(calls > 20 && maps > 5 && stops > 5, "{calls} calls, {maps} maps, {stops} stops");
    for n in 1..=calls {
        assert_eq!(run(n, 0, 0).0.unwrap_err().kind(), io::ErrorKind::StorageFull, "call {n} of {calls}");
    }
    for n in 1..=maps {
        assert_eq!(run(0, n, 0).0.unwrap_err().kind(), io::ErrorKind::InvalidData, "file {n} of {maps}, changed");
    }
    for n in 1..=stops {
        assert_eq!(run(0, 0, n).0.unwrap_err().kind(), io::ErrorKind::Interrupted, "stop {n} of {stops}");
    }
}
