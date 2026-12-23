//! The relabel hook (write-path plan Task 10, I13, I26): `oracle::set_merge_relabel(Some((from,
//! to)))` makes the next prepared merge this thread assembles write the row whose id is `from`
//! under `to`, at the place the output's ids are made and nowhere else. It is the negative control
//! of the twin oracles: a row renamed, the statistics unchanged.

use bitbm25::{oracle, Analyzer, BuildOptions, Builder, FieldSpec, Merge, Part, Pred, Query, Schema, SchemaId, Search, Segment, TextValue, Weighting};

const ROWS: u64 = 40;

/// Two segments of unique-token rows: row `i` of part `p` is id `p * 1000 + 2 * i` (even ids, so an
/// odd one between two neighbours is free) and holds the token `u<id>`.
fn parts() -> Vec<Part> {
    let schema = Schema::new(SchemaId::default(), vec![FieldSpec::new(Analyzer::whitespace())], vec![]);
    (0..2u64)
        .map(|p| {
            let mut o = BuildOptions::default();
            o.schema = Some(schema.clone());
            let mut b = Builder::new(o).unwrap();
            for i in 0..ROWS {
                let id = p * 1000 + 2 * i;
                b.add_row(id, &[Some(TextValue::One(&format!("common u{id}")))], &[]).unwrap();
            }
            Part::new(b.finish().unwrap(), None)
        })
        .collect()
}

/// The merged segment under `relabel`, assembled under a scratch directory and opened from a file.
fn merged(dir: &std::path::Path, relabel: Option<(u64, u64)>) -> Segment {
    let prepared = Merge::new(parts()).unwrap().scratch(dir).prepare().unwrap();
    oracle::set_merge_relabel(relabel);
    let assembled = prepared.assemble();
    oracle::set_merge_relabel(None);
    let mut bytes = Vec::new();
    assembled.unwrap().copy_to(&mut bytes, &|| false).unwrap();
    let path = dir.join("relabel.seg");
    std::fs::write(&path, &bytes).unwrap();
    Segment::open(&path).unwrap()
}

/// The ids of the rows holding `token`.
fn hits(seg: &Segment, token: &str) -> Vec<u64> {
    let q = Query::parse_tin(&Analyzer::whitespace(), token).unwrap();
    let search = Search::new(vec![Part::new(seg.clone(), None)], Pred::Leaf { field: 0, query: q, weight: Weighting::Bm25 }).unwrap();
    let mut ids: Vec<u64> = search.top_k(1000).unwrap().into_iter().map(|h| h.0).collect();
    ids.sort_unstable();
    ids
}

#[test]
fn relabel_renames_one_id_where_the_output_is_built() {
    let dir = std::env::temp_dir().join(format!("bitbm25-merge-relabel-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (from, to) = (1000 + 2 * 7, 1000 + 2 * 7 + 1);
    let all: Vec<u64> = (0..2u64).flat_map(|p| (0..ROWS).map(move |i| p * 1000 + 2 * i)).collect();

    // unset: every id is its own (the control for what follows)
    let plain = merged(&dir, None);
    for id in &all {
        assert_eq!(hits(&plain, &format!("u{id}")), vec![*id], "no hook: row {id}");
    }
    assert_eq!(hits(&plain, "common").len(), all.len());

    // set: the row `from` is found under `to`, and under no other: statistics (rows, lengths,
    // document frequencies) are the plain merge's
    let relabelled = merged(&dir, Some((from, to)));
    for id in &all {
        let want = if *id == from { vec![to] } else { vec![*id] };
        assert_eq!(hits(&relabelled, &format!("u{id}")), want, "hook {from}={to}: row {id}");
    }
    assert_eq!(hits(&relabelled, "common").len(), all.len(), "no row lost or gained");
    assert!(hits(&relabelled, "common").contains(&to) && !hits(&relabelled, "common").contains(&from));

    std::fs::remove_dir_all(&dir).unwrap();
}
