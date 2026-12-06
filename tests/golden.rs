//! Today's one-field bytes and answers, pinned before format 7 (foundation plan, Task 2). A later
//! change may move these constants only where the parity foundation spec allows it.

use bitbm25::{oracle, AllVisible, Analyzer, BuildOptions, Builder, Part, Query, Search, Segment};

fn segment(positions: bool) -> Segment {
    let mut o = BuildOptions::default();
    (o.analyzer, o.positions) = (Analyzer::whitespace(), positions);
    let mut b = Builder::new(o).unwrap();
    for (i, d) in oracle::corpus(20_000, 7, 60).iter().enumerate() {
        b.add(i as u64, d).unwrap();
    }
    b.finish().unwrap()
}

/// FNV-1a, 64 bits: a stable digest with no dependency.
fn fnv(h: &mut u64, bytes: &[u8]) {
    for &b in bytes {
        *h = (*h ^ b as u64).wrapping_mul(0x100000001b3);
    }
}

#[test]
fn one_field_bytes() {
    let got = oracle::section_crcs(&segment(false));
    let want: &[(&str, u32)] = &[("lexicon heads", 3756698748), ("lexicon", 3973825223), ("postings", 1307271470), ("lengths", 2912836772), ("ids", 1721516355), ("block length classes", 813438614), ("positions", 0)];
    assert_eq!(got, want);
}

/// Whether `q` names each scoring term once (plain terms and phrase words, never under a NOT).
fn names_each_once(q: &Query) -> bool {
    fn walk<'a>(q: &'a Query, out: &mut Vec<&'a str>) {
        match q {
            Query::Term(t) => out.push(t),
            Query::Phrase(ts) => out.extend(ts.iter().map(String::as_str)),
            Query::And(qs) | Query::Or(qs) => qs.iter().for_each(|q| walk(q, out)),
            Query::Boost(q, _) => walk(q, out),
            _ => {}
        }
    }
    let mut terms = Vec::new();
    walk(q, &mut terms);
    let n = terms.len();
    terms.sort_unstable();
    terms.dedup();
    terms.len() == n
}

#[test]
fn one_field_answers() {
    let parts = vec![Part::new(segment(true), None)];
    // `once`: the top-k answers of the queries that name each scoring term once, which revision 5
    // (additive term weights) leaves bit for bit as they were
    let (mut h, mut once, mut matched) = (0xcbf29ce484222325u64, 0xcbf29ce484222325u64, 0);
    for seed in 0..200 {
        let q = oracle::random_query(seed, 3);
        let each_once = names_each_once(&q);
        let Ok(s) = Search::new(parts.clone(), q) else {
            fnv(&mut h, b"refused");
            continue;
        };
        for k in [10, 1000] {
            for (id, score) in s.top_k(k).unwrap() {
                fnv(&mut h, &id.to_le_bytes());
                fnv(&mut h, &score.to_bits().to_le_bytes());
                if each_once {
                    fnv(&mut once, &id.to_le_bytes());
                    fnv(&mut once, &score.to_bits().to_le_bytes());
                }
            }
        }
        let n = s.count(&mut AllVisible).unwrap();
        matched += (n > 0) as usize;
        fnv(&mut h, &n.to_le_bytes());
    }
    assert!(matched >= 100, "only {matched} queries matched: a weak pin");
    assert_eq!(once, 9068145779215905723, "151 queries, pinned before revision 5");
    // revision 5 moved it: the other 49 queries name a term twice, which now weighs it twice
    assert_eq!(h, 16615354691727747309);
}
