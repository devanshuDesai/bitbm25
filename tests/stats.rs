//! Two-phase search: N segments, each searched on its own with the statistics of all of them added
//! up, give the same top-k and scores, bit for bit, as one index of every row.

use bitbm25::{Analyzer, BuildOptions, Builder, CollectionStats, Part, Query, Search, Segment};

fn corpus(n: usize) -> Vec<String> {
    let mut s = 0x2545f4914f6cdd1du64;
    let mut rnd = move || {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        s
    };
    (0..n)
        .map(|_| {
            let len = 1 + rnd() % 80;
            (0..len).map(|_| format!("w{}", (rnd() % 300).pow(2) / 300)).collect::<Vec<_>>().join(" ")
        })
        .collect()
}

fn build(docs: impl Iterator<Item = (u64, String)>) -> Segment {
    let mut o = BuildOptions::default();
    o.positions = true; // for the phrase query
    let mut b = Builder::new(o).unwrap();
    for (id, t) in docs {
        b.add(id, &t).unwrap();
    }
    b.finish().unwrap()
}

fn search(s: &Segment, q: &Query) -> Search {
    Search::new(vec![Part::new(s.clone(), None)], q.clone()).unwrap()
}

#[test]
fn split_segments_score_as_one_index() {
    let docs = corpus(12_000);
    // uneven parts, as files are; id = file << 32 | ordinal in the file
    let cuts = [0, 1_000, 4_500, 5_000, 12_000];
    let id = |i: usize| {
        let f = cuts.iter().rposition(|&c| c <= i).unwrap();
        (f as u64) << 32 | (i - cuts[f]) as u64
    };
    let one = build(docs.iter().enumerate().map(|(i, t)| (id(i), t.clone())));
    let parts: Vec<Segment> = cuts.windows(2).map(|w| build((w[0]..w[1]).map(|i| (id(i), docs[i].clone())))).collect();

    let a = Analyzer::default();
    for qs in ["w1 w7", "w3 AND w5", "w2 -w4", "\"w0 w1\"", "w20*", "w250 w9 w1", "w299 w298"] {
        let q = Query::parse(&a, qs).unwrap();
        // phase one: every part's statistics, added up (round-tripped through bytes, as between hosts)
        let mut st = CollectionStats::default();
        for p in &parts {
            let s = search(p, &q).stats().unwrap();
            st.add(&CollectionStats::from_bytes(&s.to_bytes()).unwrap());
        }
        assert_eq!(st, search(&one, &q).stats().unwrap(), "{qs}: statistics");
        for k in [1, 10, 100] {
            // phase two: each part's top k under the sum, then the best k of all of them
            let mut hits: Vec<(u64, f32)> = parts.iter().flat_map(|p| search(p, &q).with_stats(st.clone()).top_k(k).unwrap()).collect();
            hits.sort_by(|x, y| y.1.total_cmp(&x.1).then(x.0.cmp(&y.0)));
            hits.truncate(k);
            let want = search(&one, &q).top_k(k).unwrap();
            assert!(!want.is_empty(), "{qs}: no matches, a weak test");
            let bits = |h: &[(u64, f32)]| h.iter().map(|&(i, s)| (i, s.to_bits())).collect::<Vec<_>>();
            assert_eq!(bits(&hits), bits(&want), "{qs}: top {k}");
        }
    }
    // statistics missing a query term are refused, not used
    let q = Query::parse(&a, "w1 w2").unwrap();
    let st = search(&parts[0], &Query::parse(&a, "w1").unwrap()).stats().unwrap();
    assert!(search(&parts[0], &q).with_stats(st).top_k(10).is_err());
}
