//! Tests of VACUUM's index side (Task 23), calling `bulk_delete` as VACUUM does: a pg_test runs
//! in one transaction, where VACUUM itself can't. VACUUM proper is in t/011_vacuum.pl and
//! specs/vacuum.spec.

#[pgrx::pg_schema]
mod tests {
    use std::collections::HashSet;

    use pgrx::prelude::*;

    use crate::testing::{manifest_of, meta_of, open_named};

    const WS: &str = "whitespace case=fold accents=fold maxtoken=256";
    const QUERIES: [&str; 6] = ["t1", "t0 t1", "t3 OR t50", "[t7, t8] AND NOT t0", "ALL OF [t0 t2 t4]", "t299 OR t298"];

    /// What a callback is asked, and the ids it calls dead.
    struct Asked {
        dead: HashSet<u64>,
        seen: Vec<u64>,
    }

    #[pg_guard]
    unsafe extern "C-unwind" fn callback(tid: pg_sys::ItemPointer, state: *mut std::ffi::c_void) -> bool {
        // SAFETY: the TID bulk_delete passes and the test's Asked.
        unsafe {
            let a = &mut *state.cast::<Asked>();
            let id = crate::ids::pack(*tid);
            a.seen.push(id);
            a.dead.contains(&id)
        }
    }

    /// Runs `ambulkdelete` on t_idx with these ids dead; (ids asked about, live rows, removed rows).
    fn bulk_delete(dead: &HashSet<u64>) -> (Vec<u64>, f64, f64) {
        let index = open_named("t_idx");
        let mut asked = Asked { dead: dead.clone(), seen: Vec::new() };
        let mut info = pg_sys::IndexVacuumInfo { index: index.as_ptr(), ..Default::default() };
        // SAFETY: the arguments VACUUM passes: the open index, no earlier result, a callback.
        let stats = unsafe { &*crate::vacuum::bulk_delete(&mut info, std::ptr::null_mut(), Some(callback), (&mut asked as *mut Asked).cast()) };
        (asked.seen, stats.num_index_tuples, stats.tuples_removed)
    }

    fn id_of(r: &pgrx::spi::SpiHeapTupleData, at: usize) -> u64 {
        ((r.get::<i64>(at).unwrap().unwrap() as u64) << 16) | r.get::<i64>(at + 1).unwrap().unwrap() as u64
    }

    /// (packed ctid, body) of t's rows matching `filter`.
    fn rows(filter: &str) -> Vec<(u64, String)> {
        Spi::connect(|c| {
            c.select(&format!("SELECT (ctid::text::point)[0]::bigint, (ctid::text::point)[1]::bigint, body FROM t WHERE {filter}"), None, &[])
                .unwrap()
                .map(|r| (id_of(&r, 1), r.get::<String>(3).unwrap().unwrap()))
                .collect()
        })
    }

    /// Table t: `built` corpus rows before its index, `pending` after.
    fn fill(built: usize, pending: usize) {
        Spi::run("CREATE TABLE t (id int, body text)").unwrap();
        let docs = bitbm25::oracle::corpus(built + pending, 37, 40);
        let insert = |from: usize, to: usize| {
            let values: Vec<String> = (from..to).map(|i| format!("({}, '{}')", i + 1, docs[i])).collect();
            for chunk in values.chunks(1000) {
                Spi::run(&format!("INSERT INTO t VALUES {}", chunk.join(","))).unwrap();
            }
        };
        insert(0, built);
        Spi::run("CREATE INDEX t_idx ON t USING bitbm25 (body) WITH (tokenizer = 'whitespace')").unwrap();
        insert(built, built + pending);
    }

    /// Ordered, unordered and count results for `q` equal the oracle's over t's rows, with the
    /// `dead` rows the index still holds counted in the statistics and never returned.
    fn check(q: &str, dead: &[(u64, String)]) {
        let live = rows("body IS NOT NULL");
        let mut refs: Vec<(u64, &str, bool)> = live.iter().map(|(i, t)| (*i, t.as_str(), false)).collect();
        refs.extend(dead.iter().enumerate().map(|(i, (_, t))| (u64::MAX - i as u64, t.as_str(), true)));
        let a: bitbm25::Analyzer = WS.parse().unwrap();
        let want = bitbm25::oracle::score(&refs, &bitbm25::Query::parse_tin(&a, q).unwrap(), bitbm25::Params::default(), &a);
        let run = |sql: &str| -> Vec<(u64, f32)> {
            Spi::connect(|c| {
                c.select(&format!("SELECT (x.ctid::text::point)[0]::bigint, (x.ctid::text::point)[1]::bigint, x.score FROM ({sql}) x"), None, &[])
                    .unwrap()
                    .map(|r| (id_of(&r, 1), r.get::<f32>(3).unwrap().unwrap_or(f32::NAN)))
                    .collect()
            })
        };
        let top = run(&format!("SELECT ctid, bitbm25.score(ctid) AS score FROM t WHERE body ==> '{q}' ORDER BY bitbm25.score(ctid) DESC LIMIT 10"));
        bitbm25::oracle::check_ranking(&top, &want, 10).unwrap_or_else(|e| panic!("{q}: {e}"));
        let mut all: Vec<u64> = run(&format!("SELECT ctid, 0::real AS score FROM t WHERE body ==> '{q}'")).into_iter().map(|h| h.0).collect();
        let mut ids: Vec<u64> = want.iter().map(|w| w.0).collect();
        all.sort_unstable();
        ids.sort_unstable();
        assert_eq!(all, ids, "{q}");
        let n: i64 = Spi::get_one(&format!("SELECT count(*) FROM t WHERE body ==> '{q}'")).unwrap().unwrap();
        assert_eq!(n, want.len() as i64, "count {q}");
    }

    #[pg_test]
    fn deletes_hidden_after_vacuum() {
        fill(3_000, 500);
        let gone = rows("id % 10 < 3");
        Spi::run("DELETE FROM t WHERE id % 10 < 3").unwrap();
        let (asked, live, removed) = bulk_delete(&gone.iter().map(|r| r.0).collect());
        assert_eq!((asked.len(), live, removed), (3_500, 3_500.0 - gone.len() as f64, gone.len() as f64));
        assert_eq!(meta_of("t_idx").pending.rows, 0, "the pending rows were flushed first");
        let m = manifest_of("t_idx");
        assert_eq!(m.segments.iter().map(|s| s.excluded).sum::<u64>(), gone.len() as u64);
        assert!(m.segments.iter().all(|s| s.exclusion.is_some()), "both segments had deletes");
        for q in QUERIES {
            check(q, &gone); // the deleted rows are still in the statistics
        }
        Spi::run("SELECT bitbm25.verify('t_idx'::regclass)").unwrap();
    }

    #[pg_test]
    fn repeated_rounds_idempotent() {
        fill(2_000, 0);
        let gone = rows("id % 4 = 0");
        Spi::run("DELETE FROM t WHERE id % 4 = 0").unwrap();
        let ids: Vec<u64> = gone.iter().map(|r| r.0).collect();
        // three rounds, as a VACUUM short of memory makes: each with a part of the dead rows
        let (asked, _, removed) = bulk_delete(&ids[..200].iter().copied().collect());
        assert_eq!((asked.len(), removed), (2_000, 200.0));
        let (asked, live, removed) = bulk_delete(&ids[150..].iter().copied().collect());
        assert_eq!((asked.len(), live, removed), (1_800, 1_500.0, 300.0), "rows already excluded aren't asked about again");
        let generation = meta_of("t_idx").generation;
        let (asked, live, removed) = bulk_delete(&ids.iter().copied().collect());
        assert_eq!((asked.len(), live, removed), (1_500, 1_500.0, 0.0));
        assert_eq!(meta_of("t_idx").generation, generation, "a round that excludes nothing publishes nothing");
        for q in QUERIES {
            check(q, &gone);
        }
        Spi::run("SELECT bitbm25.verify('t_idx'::regclass)").unwrap();
    }

    /// The validation pass of CREATE INDEX CONCURRENTLY: every TID is collected, nothing excluded.
    #[pg_test]
    fn collecting_callback_sees_every_row() {
        fill(1_000, 300);
        let (mut asked, live, removed) = bulk_delete(&HashSet::new());
        let mut all: Vec<u64> = rows("true").into_iter().map(|r| r.0).collect();
        asked.sort_unstable();
        all.sort_unstable();
        assert_eq!((asked, live, removed), (all, 1_300.0, 0.0));
        assert!(manifest_of("t_idx").segments.iter().all(|s| s.exclusion.is_none()));
    }
}
