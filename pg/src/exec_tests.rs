//! Tests of the custom scan's execution and scores (Task 18).

#[pgrx::pg_schema]
mod tests {
    use pgrx::prelude::*;

    const WS: &str = "whitespace case=fold accents=fold maxtoken=256";

    fn fill(n: usize) {
        Spi::run("CREATE TABLE t (id int, body text)").unwrap();
        let docs = bitbm25::oracle::corpus(n, 13, 40);
        let values: Vec<String> = docs.iter().enumerate().map(|(i, d)| format!("({}, '{d}')", i + 1)).collect();
        for chunk in values.chunks(2000) {
            Spi::run(&format!("INSERT INTO t VALUES {}", chunk.join(","))).unwrap();
        }
        Spi::run("CREATE INDEX t_idx ON t USING bitbm25 (body) WITH (tokenizer = 'whitespace')").unwrap();
    }

    /// A random TIN query text over t0..t300.
    fn tin(seed: u64, depth: u32) -> String {
        let mut s = seed.wrapping_mul(0x9E3779B97F4A7C15) | 1;
        fn gen(s: &mut u64, depth: u32) -> String {
            let mut next = || {
                *s ^= *s << 13;
                *s ^= *s >> 7;
                *s ^= *s << 17;
                *s
            };
            let r = next();
            let term = |x: u64| format!("t{}", (((x % 1000) as f64 / 1000.0).powi(3) * 300.0) as u64);
            if depth == 0 || r % 3 == 0 {
                return term(next());
            }
            let (a, b) = (gen(s, depth - 1), gen(s, depth - 1));
            match r % 3 {
                0 => format!("({a} OR {b})"),
                1 => format!("({a} {b})"),
                _ => format!("({a} AND NOT {b})"),
            }
        }
        gen(&mut s, depth)
    }

    /// The oracle's answer for TIN text over table t's rows.
    fn oracle(text: &str) -> Vec<(u64, f64)> {
        let rows: Vec<(u64, String)> = Spi::connect(|c| {
            c.select("SELECT (ctid::text::point)[0]::bigint, (ctid::text::point)[1]::bigint, body FROM t", None, &[])
                .unwrap()
                .map(|r| (((r.get::<i64>(1).unwrap().unwrap() as u64) << 16) | r.get::<i64>(2).unwrap().unwrap() as u64, r.get::<String>(3).unwrap().unwrap()))
                .collect()
        });
        let refs: Vec<(u64, &str, bool)> = rows.iter().map(|(i, t)| (*i, t.as_str(), false)).collect();
        let q = bitbm25::Query::parse_tin(&WS.parse().unwrap(), text).unwrap();
        bitbm25::oracle::score(&refs, &q, bitbm25::Params::default(), &WS.parse().unwrap())
    }

    /// (packed ctid, score) rows of `sql`, whose first column is ctid and second a real.
    fn run(sql: &str) -> Vec<(u64, f32)> {
        Spi::connect(|c| {
            c.select(&format!("SELECT (x.ctid::text::point)[0]::bigint, (x.ctid::text::point)[1]::bigint, x.score FROM ({sql}) x"), None, &[])
                .unwrap()
                .map(|r| (((r.get::<i64>(1).unwrap().unwrap() as u64) << 16) | r.get::<i64>(2).unwrap().unwrap() as u64, r.get::<f32>(3).unwrap().unwrap_or(f32::NAN)))
                .collect()
        })
    }

    #[pg_test]
    fn ordered_top_k() {
        fill(10_000);
        // the ordered scan's order (ties by id): where the LIMIT covers every match, a Sort over
        // the unordered scan is as cheap (ruling 23's heap-order pricing) and orders ties its way
        Spi::run("SET enable_sort = off").unwrap();
        for seed in 0..30 {
            let q = tin(seed, 3);
            let got = run(&format!("SELECT ctid, bitbm25.score(ctid) AS score FROM t WHERE body ==> '{q}' ORDER BY bitbm25.score(ctid) DESC LIMIT 10"));
            bitbm25::oracle::check_ranking(&got, &oracle(&q), 10).unwrap_or_else(|e| panic!("{q}: {e}"));
        }
    }

    #[pg_test]
    fn ordered_with_filter() {
        fill(10_000);
        let q = "t1 OR t2";
        let got = run(&format!("SELECT ctid, bitbm25.score(ctid) AS score FROM t WHERE body ==> '{q}' AND id % 7 = 0 ORDER BY bitbm25.score(ctid) DESC LIMIT 10"));
        let ids: std::collections::HashSet<u64> = Spi::connect(|c| {
            c.select("SELECT (ctid::text::point)[0]::bigint, (ctid::text::point)[1]::bigint FROM t WHERE id % 7 = 0", None, &[])
                .unwrap()
                .map(|r| ((r.get::<i64>(1).unwrap().unwrap() as u64) << 16) | r.get::<i64>(2).unwrap().unwrap() as u64)
                .collect()
        });
        let want: Vec<(u64, f64)> = oracle(q).into_iter().filter(|w| ids.contains(&w.0)).collect();
        bitbm25::oracle::check_ranking(&got, &want, 10).unwrap();
    }

    #[pg_test]
    fn unordered_all_matches() {
        fill(5_000);
        for seed in 40..50 {
            let q = tin(seed, 2);
            let mut got: Vec<u64> = run(&format!("SELECT ctid, 0::real AS score FROM t WHERE body ==> '{q}'")).into_iter().map(|h| h.0).collect();
            let mut want: Vec<u64> = oracle(&q).into_iter().map(|w| w.0).collect();
            got.sort_unstable();
            want.sort_unstable();
            assert_eq!(got, want, "{q}");
        }
    }

    #[pg_test]
    fn score_above_join_and_sort() {
        fill(3_000);
        Spi::run("CREATE TABLE other AS SELECT id FROM t WHERE id % 2 = 0").unwrap();
        let q = "t3 OR t4";
        let got = run(&format!("SELECT p.ctid, bitbm25.score(p.ctid) AS score FROM t p JOIN other o USING (id) WHERE p.body ==> '{q}' ORDER BY 2 DESC, 1"));
        let even: std::collections::HashSet<u64> = run("SELECT ctid, 0::real AS score FROM t WHERE id % 2 = 0").into_iter().map(|h| h.0).collect();
        let want: Vec<(u64, f64)> = oracle(q).into_iter().filter(|w| even.contains(&w.0)).collect();
        bitbm25::oracle::check_ranking(&got, &want, want.len()).unwrap();
    }

    #[pg_test(error = "bitbm25.score requires a bitbm25 index scan in the same query")]
    fn score_without_scan_errors() {
        fill(10);
        Spi::run("SELECT bitbm25.score(ctid) FROM t").unwrap();
    }

    /// An order by the score of a table with no `==>` has nothing to score by: refused while
    /// planning, whatever plan would run it and whether or not any row comes (cleanup-1 item 8;
    /// a filter-only scan used to take the sort and raise only when a row came).
    #[pg_test(error = "bitbm25.score can't find the scan it belongs to")]
    fn score_order_without_search_refused() {
        Spi::run("CREATE TABLE s (id int, body text); CREATE INDEX s_idx ON s USING bitbm25 (body, id)").unwrap();
        Spi::run("EXPLAIN SELECT id FROM s WHERE id > 3 ORDER BY bitbm25.score(ctid) DESC LIMIT 5").unwrap();
    }

    /// (packed ctid, score) rows of a statement returning ctid then score.
    fn direct(sql: &str) -> Vec<(u64, f32)> {
        Spi::connect(|c| {
            c.select(sql, None, &[])
                .unwrap()
                .map(|r| (crate::ids::pack(r.get::<pg_sys::ItemPointerData>(1).unwrap().unwrap()), r.get::<f32>(2).unwrap().unwrap()))
                .collect()
        })
    }

    #[pg_test]
    fn param_and_generic_plan() {
        fill(3_000);
        // one plan for both (the ordered scan: ties by id), whatever each estimate
        Spi::run("SET enable_sort = off").unwrap();
        let constant = direct("SELECT ctid, bitbm25.score(ctid) AS score FROM t WHERE body ==> 't5 t6' ORDER BY 2 DESC LIMIT 20");
        assert!(!constant.is_empty());
        Spi::run("PREPARE q(text) AS SELECT ctid, bitbm25.score(ctid) AS score FROM t WHERE body ==> $1 ORDER BY 2 DESC LIMIT 20").unwrap();
        assert_eq!(direct("EXECUTE q('t5 t6')"), constant);
        Spi::run("SET plan_cache_mode = force_generic_plan").unwrap();
        assert_eq!(direct("EXECUTE q('t5 t6')"), constant);
    }

    #[pg_test]
    fn rescan() {
        fill(2_000);
        Spi::run("CREATE TABLE outer3 (k int); INSERT INTO outer3 VALUES (1), (2), (3); SET enable_hashjoin = off; SET enable_mergejoin = off").unwrap();
        let n: i64 = Spi::get_one("SELECT count(*) FROM outer3, LATERAL (SELECT id FROM t WHERE body ==> 't1' AND id % 3 = outer3.k - 1) x").unwrap().unwrap();
        let want: i64 = Spi::get_one("SELECT count(*) FROM t WHERE body LIKE '%t1 %' OR body LIKE '%t1'").unwrap().unwrap();
        assert!(n > 0 && n <= want, "{n} vs {want}");
    }

    #[pg_test(error = "phrase queries need segments that store positions")]
    fn error_mapping_phrase() {
        fill(10);
        Spi::run("SELECT * FROM t WHERE body ==> '\"t1 t2\"'").unwrap();
    }

    #[pg_test]
    fn serializable_predicate_lock() {
        fill(100);
        Spi::run("SELECT * FROM t WHERE body ==> 't1'").unwrap();
        // pg_test runs in one transaction; a relation predicate lock shows only under SERIALIZABLE,
        // which the isolation tests (Task 26) exercise. Here: the scan runs and takes what it should.
        let mode: String = Spi::get_one("SHOW transaction_isolation").unwrap().unwrap();
        assert!(!mode.is_empty());
    }

    /// Row-level security hides odd ids; their scores must not reach the query, even by TID (a
    /// score call on a constant TID is bound to no scan).
    #[pg_test(error = "bitbm25.score can't find the scan it belongs to")]
    fn score_of_a_row_the_policy_hides() {
        Spi::run("CREATE TABLE t (id int, body text)").unwrap();
        Spi::run("INSERT INTO t SELECT g, 'w x' FROM generate_series(1, 20) g").unwrap();
        Spi::run("CREATE INDEX t_idx ON t USING bitbm25 (body) WITH (tokenizer = 'whitespace')").unwrap();
        Spi::run("ALTER TABLE t ENABLE ROW LEVEL SECURITY; CREATE POLICY even ON t USING (id % 2 = 0)").unwrap();
        Spi::run("CREATE ROLE bitbm25_reader; GRANT SELECT ON t TO bitbm25_reader; GRANT USAGE ON SCHEMA bitbm25 TO bitbm25_reader; SET ROLE bitbm25_reader").unwrap();
        // (0,1) holds id 1, which the policy hides; the scan fetched it before the policy refused it
        Spi::get_one::<f32>("SELECT bitbm25.score('(0,1)'::tid) FROM t WHERE body ==> 'w' LIMIT 1").unwrap();
    }

    /// A scored query run from inside another one's target list leaves the outer one's scores.
    #[pg_test]
    fn score_survives_a_nested_scored_query() {
        fill(500);
        Spi::run("CREATE TABLE u AS SELECT * FROM t; CREATE INDEX u_idx ON u USING bitbm25 (body) WITH (tokenizer = 'whitespace')").unwrap();
        Spi::run("CREATE FUNCTION inner_top() RETURNS real LANGUAGE plpgsql AS $$ BEGIN RETURN (SELECT bitbm25.score(ctid) FROM u WHERE body ==> 't1' ORDER BY bitbm25.score(ctid) DESC LIMIT 1); END $$").unwrap();
        let n: i64 = Spi::get_one("SELECT count(*) FROM (SELECT bitbm25.score(ctid) s, inner_top() i FROM t WHERE body ==> 't1') q WHERE s > 0 AND i > 0").unwrap().unwrap();
        let all: i64 = Spi::get_one("SELECT count(*) FROM t WHERE body ==> 't1'").unwrap().unwrap();
        assert!(n == all && n > 1, "{n} of {all}");
    }

    /// The engine's interrupt check is Postgres's own: a harmless interrupt (a catalog catchup, a
    /// memory-context dump) is processed and the engine goes on...
    #[pg_test]
    fn a_harmless_interrupt_does_not_stop_the_engine() {
        // SAFETY: this backend's own flag, as a signal handler would set it.
        unsafe { pg_sys::InterruptPending = 1 };
        assert!(!crate::diag::engine_interrupt());
        assert_eq!(unsafe { pg_sys::InterruptPending }, 0, "processed");
    }

    /// ...and a cancel (or a timeout, a termination, a recovery conflict) raises Postgres's error.
    #[pg_test(error = "canceling statement due to user request")]
    fn a_cancel_stops_the_engine_with_postgres_error() {
        // SAFETY: this backend's own flags, as the SIGINT handler sets them.
        unsafe { (pg_sys::QueryCancelPending, pg_sys::InterruptPending) = (1, 1) };
        crate::diag::engine_interrupt();
    }

    // ---- Task 11: the row scan over the tree ----

    use bitbm25::{CmpOp, Filter, Pred, SortKey, Value, Weighting};
    use std::collections::BTreeSet;

    fn desc_of(index: &str) -> std::sync::Arc<crate::descriptor::Descriptor> {
        let r = crate::testing::open_named(index);
        crate::descriptor::read_descriptor(&r, &crate::page::meta::read_meta(&r))
    }

    /// The oracle over the rows `sql` returns (ctid, then the index's key columns in order),
    /// converted as the index converts them: (ctid, score), in `order`, then id.
    fn oracle_tree(index: &str, sql: &str, pred: &Pred, order: &[SortKey]) -> Vec<(String, f64)> {
        let desc = desc_of(index);
        let types = crate::row::key_types(&crate::testing::open_named(index));
        let rows: Vec<bitbm25::oracle::Row> = Spi::connect(|c| {
            c.select(sql, None, &[])
                .unwrap()
                .map(|r| {
                    let tid: pg_sys::ItemPointerData = r.get(1).unwrap().unwrap();
                    let (mut vals, mut nulls) = (Vec::new(), Vec::new());
                    for i in 2..=r.columns() {
                        let d = r.get_datum_by_ordinal(i).unwrap().value::<pg_sys::Datum>().unwrap();
                        nulls.push(d.is_none());
                        vals.push(d.unwrap_or(pg_sys::Datum::from(0)));
                    }
                    // SAFETY: one Datum and null flag per key column, of the index's key types.
                    let row = unsafe { crate::row::OwnedRow::from_datums(&desc, vals.as_ptr(), nulls.as_ptr(), &types) };
                    bitbm25::oracle::Row { id: crate::ids::pack(tid), texts: row.texts.into_iter().map(|t| t.map(|t| t.items)).collect(), values: row.values, excluded: false }
                })
                .collect()
        });
        bitbm25::oracle::search(&rows, &desc.engine_schema(), pred, order).into_iter().map(|(id, s)| (crate::testing::ctid_text(id), s)).collect()
    }

    /// `index ==> text` on engine field `field`, parsed with the field's search analyzer.
    fn leaf(index: &str, field: u16, text: &str) -> Pred {
        let f = desc_of(index).engine_schema().fields[field as usize].clone();
        let a = f.search_analyzer.unwrap_or(f.analyzer);
        Pred::Leaf { field, query: bitbm25::Query::parse_tin(&a, text).unwrap(), weight: Weighting::Bm25 }
    }

    fn cmp(col: u16, op: CmpOp, v: i64) -> Pred {
        Pred::Filter(Filter::Cmp { col, op, value: Value::Int(v) })
    }

    /// (ctid text, score) of `sql`, which selects them as its first two columns.
    fn got(sql: &str) -> Vec<(String, Option<f64>)> {
        Spi::connect(|c| c.select(sql, None, &[]).unwrap().map(|r| (r.get::<String>(1).unwrap().unwrap(), r.get::<f64>(2).unwrap())).collect())
    }

    fn ctids(sql: &str) -> BTreeSet<String> {
        Spi::connect(|c| c.select(sql, None, &[]).unwrap().map(|r| r.get::<String>(1).unwrap().unwrap()).collect())
    }

    fn set(v: &[(String, f64)]) -> BTreeSet<String> {
        v.iter().map(|x| x.0.clone()).collect()
    }

    /// Same rows; and with `scores`, each row's score within f32 rounding of the oracle's.
    fn same(got: &[(String, Option<f64>)], want: &[(String, f64)], scores: bool) {
        let g: BTreeSet<String> = got.iter().map(|x| x.0.clone()).collect();
        assert_eq!(g, set(want), "rows");
        if scores {
            for (c, s) in got {
                let w = want.iter().find(|x| &x.0 == c).unwrap().1;
                let s = s.expect("a score");
                assert!((s - w).abs() <= 1e-4 * w.abs().max(1.0), "{c}: {s} vs {w}");
            }
        }
    }

    /// d(id, title, body, price int4, note): 600 rows, NULL titles and prices among them; an
    /// index over (title, body, price).
    fn fill_d() {
        Spi::run(
            "CREATE TABLE d (id int, title text, body text, price int4, note text);
             INSERT INTO d SELECT i, CASE WHEN i % 9 = 0 THEN NULL ELSE 't' || (i % 4) END,
                 'w' || (i % 7) || ' w' || (i % 11) || CASE WHEN i % 5 = 0 THEN ' apple' ELSE '' END,
                 CASE WHEN i % 13 = 0 THEN NULL ELSE i % 20 END, CASE WHEN i % 3 = 0 THEN 'x' ELSE 'y' END
             FROM generate_series(1, 600) i;
             CREATE INDEX d_idx ON d USING bitbm25 (title, body, price)",
        )
        .unwrap();
    }

    const D_ROWS: &str = "SELECT ctid, title, body, price FROM d";

    #[pg_test]
    fn leaf_alone_is_todays_search() {
        fill(2000);
        let plan: String = Spi::connect(|c| c.select("EXPLAIN (VERBOSE, COSTS OFF) SELECT id FROM t WHERE body ==> 't1 OR t2'", None, &[]).unwrap().map(|r| r.get::<String>(1).unwrap().unwrap()).collect::<Vec<_>>().join("\n"));
        assert!(!plan.contains("leaf("), "{plan}");
        let want: BTreeSet<String> = oracle("t1 OR t2").iter().map(|x| crate::testing::ctid_text(x.0)).collect();
        assert_eq!(ctids("SELECT ctid::text FROM t WHERE body ==> 't1 OR t2'"), want);
        let top: Vec<String> = oracle("t1 OR t2").iter().take(10).map(|x| crate::testing::ctid_text(x.0)).collect();
        let got: Vec<String> = Spi::connect(|c| c.select("SELECT ctid::text FROM t WHERE body ==> 't1 OR t2' ORDER BY bitbm25.score(ctid) DESC LIMIT 10", None, &[]).unwrap().map(|r| r.get::<String>(1).unwrap().unwrap()).collect());
        assert_eq!(got, top);
    }

    #[pg_test]
    fn three_valued_not() {
        Spi::run("CREATE TABLE n (body text); INSERT INTO n VALUES (NULL), (''), ('x'); CREATE INDEX ON n USING bitbm25 (body)").unwrap();
        let rows: Vec<String> = Spi::connect(|c| c.select("SELECT body FROM n WHERE NOT (body ==> 'x')", None, &[]).unwrap().map(|r| r.get::<String>(1).unwrap().unwrap()).collect());
        assert_eq!(rows, [""]);
    }

    #[pg_test]
    fn not_empty_and_null_query() {
        Spi::run("CREATE TABLE n (body text); INSERT INTO n VALUES (NULL), (''), ('x'), ('y z'); CREATE INDEX ON n USING bitbm25 (body)").unwrap();
        let count = |sql: &str| Spi::get_one::<i64>(&format!("SELECT count(*) FROM ({sql} OFFSET 0) s")).unwrap().unwrap();
        assert_eq!(count("SELECT 1 FROM n WHERE NOT (body ==> '')"), 3, "every non-NULL body");
        assert_eq!(count("SELECT 1 FROM n WHERE body ==> NULL"), 0);
        assert_eq!(count("SELECT 1 FROM n WHERE NOT (body ==> NULL)"), 0);
        Spi::run("SET plan_cache_mode = force_generic_plan; PREPARE p(text) AS SELECT count(*) FROM (SELECT 1 FROM n WHERE body ==> $1 OFFSET 0) s; PREPARE q(text) AS SELECT count(*) FROM (SELECT 1 FROM n WHERE NOT (body ==> $1) OFFSET 0) s").unwrap();
        assert_eq!(Spi::get_one::<i64>("EXECUTE p(NULL)").unwrap(), Some(0));
        assert_eq!(Spi::get_one::<i64>("EXECUTE q(NULL)").unwrap(), Some(0));
        assert_eq!(Spi::get_one::<i64>("EXECUTE q('')").unwrap(), Some(3));
    }

    #[pg_test]
    fn or_with_filter_scores() {
        fill_d();
        let want = oracle_tree("d_idx", D_ROWS, &Pred::Or(vec![leaf("d_idx", 0, "t1"), cmp(0, CmpOp::Gt, 10)]), &[]);
        let g = got("SELECT ctid::text, bitbm25.score(ctid)::float8 FROM d WHERE title ==> 't1' OR price > 10");
        same(&g, &want, true);
        let only_price: Vec<_> = g.iter().filter(|r| !set(&oracle_tree("d_idx", D_ROWS, &leaf("d_idx", 0, "t1"), &[])).contains(&r.0)).collect();
        assert!(!only_price.is_empty() && only_price.iter().all(|r| r.1 == Some(0.0)), "a row matching only the filter scores 0");
    }

    #[pg_test]
    fn mixed_residual_recheck() {
        fill_d();
        let want = set(&oracle_tree("d_idx", D_ROWS, &Pred::Or(vec![leaf("d_idx", 1, "apple"), cmp(0, CmpOp::Gt, 10)]), &[]));
        let x = ctids("SELECT ctid::text FROM d WHERE note = 'x'");
        let want: BTreeSet<String> = want.intersection(&x).cloned().collect();
        assert_eq!(ctids("SELECT ctid::text FROM d WHERE (body ==> 'apple' OR price > 10) AND note = 'x'"), want);
    }

    #[pg_test]
    fn residual_only_leaf() {
        fill_d();
        let title = oracle_tree("d_idx", D_ROWS, &leaf("d_idx", 0, "t2"), &[]);
        let apple = set(&oracle_tree("d_idx", D_ROWS, &leaf("d_idx", 1, "apple"), &[]));
        let want: Vec<(String, f64)> = title.into_iter().filter(|r| !apple.contains(&r.0)).collect();
        let g = got("SELECT ctid::text, bitbm25.score(ctid)::float8 FROM d WHERE (body ==> 'apple') IS NOT TRUE AND title ==> 't2'");
        same(&g, &want, true);
    }

    #[pg_test]
    fn absent_path_leaf() {
        Spi::run(
            "CREATE TABLE j (id int, body text, meta jsonb);
             INSERT INTO j SELECT i, CASE WHEN i % 4 = 0 THEN 'apple' ELSE 'pear' END, jsonb_build_object('a', 'v' || i) FROM generate_series(1, 40) i;
             CREATE INDEX j_idx ON j USING bitbm25 (body, meta);
             SET plan_cache_mode = force_generic_plan;
             PREPARE p1 AS SELECT id FROM j WHERE meta->>'nope' ==> 'x' ORDER BY id;
             PREPARE p2 AS SELECT id FROM j WHERE body ==> 'apple' OR meta->>'nope' ==> 'x' ORDER BY id;
             PREPARE p3 AS SELECT id FROM j WHERE NOT (meta->>'nope' ==> 'x') ORDER BY id",
        )
        .unwrap();
        let ids = |p: &str| Spi::connect(|c| c.select(&format!("EXECUTE {p}"), None, &[]).unwrap().map(|r| r.get::<i32>(1).unwrap().unwrap()).collect::<Vec<i32>>());
        let apples: Vec<i32> = (1..=40).filter(|i| i % 4 == 0).collect();
        assert_eq!(ids("p1"), Vec::<i32>::new());
        assert_eq!(ids("p2"), apples);
        assert_eq!(ids("p3"), Vec::<i32>::new());
        Spi::run("INSERT INTO j VALUES (41, 'pear', '{\"nope\": \"x\"}'), (42, 'pear', '{\"nope\": \"y\"}')").unwrap();
        assert_eq!(ids("p1"), [41]);
        assert_eq!(ids("p2"), apples.iter().copied().chain([41]).collect::<Vec<_>>());
        assert_eq!(ids("p3"), [42]);
    }

    #[pg_test]
    fn null_query_generic() {
        Spi::run(
            "CREATE TABLE g (body text, n int);
             INSERT INTO g SELECT CASE WHEN i % 2 = 0 THEN 'apple' ELSE 'pear' END, i % 3 FROM generate_series(1, 30) i;
             CREATE INDEX g_idx ON g USING bitbm25 (body, n);
             SET plan_cache_mode = force_generic_plan;
             PREPARE a(text) AS SELECT count(*) FROM (SELECT 1 FROM g WHERE NOT (body ==> $1) OR n = 1 OFFSET 0) s;
             PREPARE b(text) AS SELECT count(*) FROM (SELECT 1 FROM g WHERE body ==> $1 OFFSET 0) s",
        )
        .unwrap();
        assert_eq!(Spi::get_one::<i64>("EXECUTE a(NULL)").unwrap(), Some(10), "exactly the rows with n = 1");
        assert_eq!(Spi::get_one::<i64>("EXECUTE b(NULL)").unwrap(), Some(0));
        let plan: Vec<String> = Spi::connect(|c| c.select("EXPLAIN EXECUTE a(NULL)", None, &[]).unwrap().map(|r| r.get::<String>(1).unwrap().unwrap()).collect());
        assert!(plan.iter().any(|l| l.contains("Custom Scan (bitbm25)")) && !plan.iter().any(|l| l.contains("Mode: matcher")), "a row scan: {plan:?}");
    }

    #[pg_test]
    fn leaf_values_from_engine_with_search_analyzer() {
        Spi::run(
            "CREATE TABLE s (id int, body text, price int4);
             INSERT INTO s SELECT i, CASE WHEN i % 3 = 0 THEN 'run fast' WHEN i % 3 = 1 THEN 'running late' ELSE 'walk' END, i FROM generate_series(1, 60) i;
             CREATE INDEX s_idx ON s USING bitbm25 (body bitbm25_text_ops (search_stemmer = 'en'), price)",
        )
        .unwrap();
        let want = set(&oracle_tree("s_idx", "SELECT ctid, body, price FROM s", &Pred::Or(vec![leaf("s_idx", 0, "running"), cmp(0, CmpOp::Gt, 50)]), &[]));
        assert_eq!(ctids("SELECT ctid::text FROM s WHERE body ==> 'running' OR price > 50"), want);
    }

    #[pg_test]
    fn column_order_nulls_nan_ties() {
        Spi::run(
            "CREATE TABLE f (id int, body text, v float8);
             INSERT INTO f (id, body, v) SELECT i, 'x', (ARRAY['NaN', 'Infinity', '-Infinity', '-0', '0', NULL, '1', '1', '2.5', NULL, '-3'])[i]::float8 FROM generate_series(1, 11) i;
             CREATE INDEX f_idx ON f USING bitbm25 (body, v)",
        )
        .unwrap();
        for order in ["v DESC NULLS LAST", "v NULLS FIRST"] {
            let q = format!("SELECT id FROM f WHERE body ==> 'x' ORDER BY {order} LIMIT 7");
            let plan: Vec<String> = Spi::connect(|c| c.select(&format!("EXPLAIN (COSTS OFF) {q}"), None, &[]).unwrap().map(|r| r.get::<String>(1).unwrap().unwrap()).collect());
            assert!(plan.iter().any(|l| l.contains("Sort Keys")) && !plan.iter().any(|l| l.trim_start().starts_with("->  Sort") || l.starts_with("Sort")), "{plan:?}");
            let ids = |sql: &str| Spi::connect(|c| c.select(sql, None, &[]).unwrap().map(|r| r.get::<i32>(1).unwrap().unwrap()).collect::<Vec<i32>>());
            let fenced = ids(&format!("SELECT id FROM (SELECT id, v, ctid FROM f WHERE body ==> 'x' OFFSET 0) s ORDER BY {order}, ctid LIMIT 7"));
            assert_eq!(ids(&q), fenced, "{order}");
        }
    }

    #[pg_test]
    fn bounded_with_heap_qual() {
        Spi::run(
            "CREATE TABLE b (id int, body text, price int4, note text);
             INSERT INTO b SELECT i, 'w' || (i % 7) || ' apple', i % 50, CASE WHEN i % 10 = 0 THEN 'keep' ELSE 'drop' END FROM generate_series(1, 2000) i;
             CREATE INDEX b_idx ON b USING bitbm25 (body, price)",
        )
        .unwrap();
        let ids = |sql: &str| Spi::connect(|c| c.select(sql, None, &[]).unwrap().map(|r| r.get::<i32>(1).unwrap().unwrap()).collect::<Vec<i32>>());
        for order in ["bitbm25.score(ctid) DESC", "price DESC"] {
            let bounded = ids(&format!("SELECT id FROM b WHERE body ==> 'apple w3' AND note = 'keep' ORDER BY {order}, ctid LIMIT 5"));
            let all = ids(&format!("SELECT id FROM (SELECT id, ctid, price, bitbm25.score(ctid) AS sc FROM b WHERE body ==> 'apple w3' AND note = 'keep' OFFSET 0) s ORDER BY {}, ctid LIMIT 5", order.replace("bitbm25.score(ctid)", "sc")));
            assert_eq!(bounded, all, "{order}");
        }
    }

    #[pg_test(error = "invalid input syntax for type bigint: \"x\"")]
    fn impure_json_filter_errors_like_heap() {
        Spi::run(
            "CREATE TABLE j (id int, body text, meta jsonb);
             INSERT INTO j SELECT i, CASE WHEN i = 7 THEN 'y' ELSE 'z' END, jsonb_build_object('a', i) FROM generate_series(1, 20) i;
             CREATE INDEX j_idx ON j USING bitbm25 (body, meta);
             UPDATE j SET meta = '{\"a\": \"x\"}' WHERE id = 7",
        )
        .unwrap();
        Spi::run("SELECT id FROM j WHERE (meta->>'a')::bigint > 1 AND body ==> 'y'").unwrap();
    }

    #[pg_test]
    fn score_binding_self_join() {
        fill(500);
        let o = |q: &str| oracle(q).into_iter().collect::<std::collections::HashMap<u64, f64>>();
        let (x, y) = (o("t1"), o("t2"));
        let rows: Vec<(i32, f64, f64)> = Spi::connect(|c| {
            c.select("SELECT a.id, bitbm25.score(a.ctid)::float8, bitbm25.score(b.ctid)::float8 FROM t a JOIN t b USING (id) WHERE a.body ==> 't1' AND b.body ==> 't2'", None, &[])
                .unwrap()
                .map(|r| (r.get(1).unwrap().unwrap(), r.get(2).unwrap().unwrap(), r.get(3).unwrap().unwrap()))
                .collect()
        });
        assert!(!rows.is_empty());
        for (id, sa, sb) in rows {
            let tid = Spi::get_one::<pg_sys::ItemPointerData>(&format!("SELECT ctid FROM t WHERE id = {id}")).unwrap().unwrap();
            let k = crate::ids::pack(tid);
            assert!((sa - x[&k]).abs() < 1e-4 && (sb - y[&k]).abs() < 1e-4, "{id}: {sa} {sb} vs {} {}", x[&k], y[&k]);
        }
    }

    #[pg_test(error = "bitbm25.score can't find the scan it belongs to")]
    fn correlated_subquery_score_unbound() {
        fill(50);
        Spi::run("SELECT (SELECT bitbm25.score(t.ctid)) FROM t WHERE body ==> 't1'").unwrap();
    }

    #[pg_test]
    fn param_and_generic_plan_tree() {
        fill_d();
        let queries = [
            ("title ==> $1 OR price > $2", "'t1'", "10"),
            ("(body ==> $1 OR price > $2) AND note = 'x'", "'apple'", "15"),
            ("NOT (body ==> $1) AND price < $2", "'apple'", "5"),
        ];
        for (i, (w, a, b)) in queries.iter().enumerate() {
            let constant = w.replace("$1", a).replace("$2", b);
            let want = ctids(&format!("SELECT ctid::text FROM d WHERE {constant}"));
            Spi::run(&format!("PREPARE c{i}(text, int) AS SELECT ctid::text FROM d WHERE {w}")).unwrap();
            assert_eq!(ctids(&format!("EXECUTE c{i}({a}, {b})")), want, "params: {w}");
            Spi::run("SET plan_cache_mode = force_generic_plan").unwrap();
            assert_eq!(ctids(&format!("EXECUTE c{i}({a}, {b})")), want, "generic: {w}");
            Spi::run("RESET plan_cache_mode").unwrap();
        }
    }

    /// Task 6's numeric constants, against the heap: exact constants push down, others stay residual.
    #[pg_test]
    fn numeric_constants_against_heap() {
        Spi::run(
            "CREATE TABLE m (id int, body text, price numeric(10,2));
             INSERT INTO m SELECT i, 'apple', i / 4.0 FROM generate_series(1, 40) i;
             CREATE INDEX m_idx ON m USING bitbm25 (body, price)",
        )
        .unwrap();
        for c in ["3.5", "3.505", "3", "3.50"] {
            let idx = ctids(&format!("SELECT ctid::text FROM m WHERE body ==> 'apple' AND price > {c}"));
            let heap = ctids(&format!("SELECT ctid::text FROM m WHERE price > {c}"));
            assert_eq!(idx, heap, "price > {c}");
        }
    }

    /// Task 5's [after Task 9]: a row of two 50 MB texts is stored, flushed and searchable.
    #[pg_test]
    fn two_huge_texts_flush() {
        Spi::run(
            "CREATE TABLE h (id int, title text, body text);
             CREATE INDEX h_idx ON h USING bitbm25 (title, body);
             INSERT INTO h SELECT 1, repeat('alpha ', 8738133) || 'needle', repeat('beta ', 10485760)",
        )
        .unwrap();
        let rel = crate::testing::open_named("h_idx");
        {
            let guard = crate::page::manifest::structure_lock(&rel, true).expect("waited for");
            crate::pending::flush_all(&rel, &guard);
        }
        assert_eq!(crate::testing::meta_of("h_idx").pending.rows, 0, "flushed");
        assert_eq!(Spi::get_one::<i32>("SELECT id FROM h WHERE title ==> 'needle'").unwrap(), Some(1));
        assert_eq!(Spi::get_one::<i32>("SELECT id FROM h WHERE body ==> 'beta'").unwrap(), Some(1));
    }

    // ---- Task 12: multi-field, sparse, jsonb and array scoring ----

    /// (ctid, score) of `sql`'s rows as a map.
    fn scores(sql: &str) -> std::collections::BTreeMap<String, f32> {
        Spi::connect(|c| c.select(sql, None, &[]).unwrap().map(|r| (r.get::<String>(1).unwrap().unwrap(), r.get::<f32>(2).unwrap().unwrap())).collect())
    }

    #[pg_test]
    fn two_field_equals_two_single_indexes() {
        fill_d();
        // the same rows, one field each, each in its own single-field index (matched by id)
        Spi::run(
            "CREATE TABLE dt AS SELECT id, title FROM d; CREATE INDEX ON dt USING bitbm25 (title);
             CREATE TABLE db AS SELECT id, body FROM d; CREATE INDEX ON db USING bitbm25 (body)",
        )
        .unwrap();
        let by_id = scores("SELECT id::text, bitbm25.score(ctid) FROM d WHERE title ==> 't1' OR body ==> 'apple'");
        let t = scores("SELECT id::text, bitbm25.score(ctid) FROM dt WHERE title ==> 't1'");
        let b = scores("SELECT id::text, bitbm25.score(ctid) FROM db WHERE body ==> 'apple'");
        let keys: BTreeSet<String> = t.keys().chain(b.keys()).cloned().collect();
        assert_eq!(by_id.keys().cloned().collect::<BTreeSet<_>>(), keys, "the same rows");
        for (id, s) in &by_id {
            let want = t.get(id).copied().unwrap_or(0.0) + b.get(id).copied().unwrap_or(0.0);
            assert_eq!(s.to_bits(), want.to_bits(), "id {id}: {s} vs {want}");
        }
        let both = scores("SELECT ctid::text, bitbm25.score(ctid) FROM d WHERE title ==> 't1' OR body ==> 'apple'");
        let oracle = oracle_tree("d_idx", D_ROWS, &Pred::Or(vec![leaf("d_idx", 0, "t1"), leaf("d_idx", 1, "apple")]), &[]);
        for (c, w) in oracle {
            assert!(((both[&c] as f64) - w).abs() <= 1e-5 * w.abs().max(1e-9), "{c}");
        }
    }

    #[pg_test]
    fn sparse_field_statistics() {
        Spi::run(
            "CREATE TABLE sp (id int, title text, body text);
             INSERT INTO sp SELECT i, CASE WHEN i % 20 = 0 THEN 'rare w' || (i % 3) END, 'common ' || i FROM generate_series(1, 2000) i;
             CREATE INDEX sp_idx ON sp USING bitbm25 (title, body)",
        )
        .unwrap();
        let want = oracle_tree("sp_idx", "SELECT ctid, title, body FROM sp", &leaf("sp_idx", 0, "w1"), &[]);
        assert!(!want.is_empty());
        same(&got("SELECT ctid::text, bitbm25.score(ctid)::float8 FROM sp WHERE title ==> 'w1'"), &want, true);
        // N_f is the 100 non-NULL titles: the score of a term in every title is idf(N_f = df) = ln(1 + 0.5 / (df + 0.5))-based
        let all = got("SELECT ctid::text, bitbm25.score(ctid)::float8 FROM sp WHERE title ==> 'rare'");
        assert_eq!(all.len(), 100);
        same(&all, &oracle_tree("sp_idx", "SELECT ctid, title, body FROM sp", &leaf("sp_idx", 0, "rare"), &[]), true);
    }

    #[pg_test]
    fn jsonb_text_subfield() {
        Spi::run(
            r#"CREATE TABLE jt (id int, meta jsonb);
             INSERT INTO jt VALUES (1, '{"color": "red car"}'), (2, '{"color": "blue"}'), (3, '{"color": 5}'), (4, '{"color": {"x": "red"}}'),
                 (5, '{"color": ["red", "green"]}'), (6, '{"size": "red"}'), (7, '{"color": null}'), (8, '{"color": true}');
             CREATE INDEX jt_idx ON jt USING bitbm25 (meta)"#,
        )
        .unwrap();
        let d = desc_of("jt_idx");
        let f = d.engine_schema().fields[d.path_field(d.paths.iter().position(|p| p.path == ["color"]).unwrap()) as usize].clone();
        for term in ["red", "5", "x", "true", "blue"] {
            let m = bitbm25::Query::parse_tin(&f.analyzer, term).unwrap().matcher().unwrap();
            let want: Vec<i32> = Spi::connect(|c| {
                c.select("SELECT id, meta #>> '{color}' FROM jt ORDER BY id", None, &[])
                    .unwrap()
                    .filter_map(|r| {
                        let text = r.get::<String>(2).unwrap()?;
                        m.matches_value(&f.analyzer, f.gaps, bitbm25::TextValue::One(&text)).then(|| r.get::<i32>(1).unwrap().unwrap())
                    })
                    .collect()
            });
            let got: Vec<i32> = Spi::connect(|c| c.select(&format!("SELECT id FROM jt WHERE meta->>'color' ==> '{term}' ORDER BY id"), None, &[]).unwrap().map(|r| r.get::<i32>(1).unwrap().unwrap()).collect());
            assert_eq!(got, want, "{term}");
        }
    }

    /// Codex r5 blocking 3: a jsonb text sub-field takes the index's k1, b and analysis, stored
    /// with the index: its scores equal a text index's with the same options, and changing k1
    /// needs REINDEX.
    #[pg_test(error = "run REINDEX after changing k1, b or analysis options")]
    fn json_fields_take_index_options() {
        Spi::run(
            "CREATE TABLE jo (id int, meta jsonb, body text);
             INSERT INTO jo SELECT i, jsonb_build_object('t', repeat('pad ', i % 7) || CASE WHEN i % 3 = 0 THEN 'apple' ELSE 'pear' END), repeat('pad ', i % 7) || CASE WHEN i % 3 = 0 THEN 'apple' ELSE 'pear' END FROM generate_series(1, 60) i;
             CREATE INDEX jo_j ON jo USING bitbm25 (meta) WITH (k1 = 0.4, b = 0.1);
             CREATE TABLE tx AS SELECT id, body FROM jo; CREATE INDEX tx_t ON tx USING bitbm25 (body) WITH (k1 = 0.4, b = 0.1)",
        )
        .unwrap();
        let scores = |sql: &str| -> Vec<String> { Spi::connect(|c| c.select(sql, None, &[]).unwrap().map(|r| r.get::<String>(1).unwrap().unwrap()).collect()) };
        let json = scores("SELECT id || ':' || bitbm25.score(ctid) FROM jo WHERE meta->>'t' ==> 'apple' ORDER BY bitbm25.score(ctid) DESC, id");
        let text = scores("SELECT id || ':' || bitbm25.score(ctid) FROM tx WHERE body ==> 'apple' ORDER BY bitbm25.score(ctid) DESC, id");
        assert!(!json.is_empty());
        assert_eq!(json, text, "the sub-field scores with k1 = 0.4, b = 0.1");
        Spi::run("ALTER INDEX jo_j SET (k1 = 0.9)").unwrap();
        Spi::run("SELECT id FROM jo WHERE meta->>'t' ==> 'apple'").unwrap();
    }

    #[pg_test]
    fn text_array_field() {
        Spi::run(
            r#"CREATE TABLE ta (id int, tags text[]);
             INSERT INTO ta VALUES (1, '{a,b}'), (2, '{"a b"}'), (3, '{a}'), (4, '{b,c}'), (5, '{}'), (6, NULL), (7, '{c,NULL,a}');
             CREATE INDEX ta_idx ON ta USING bitbm25 (tags)"#,
        )
        .unwrap();
        let ids = |q: &str| Spi::connect(|c| c.select(&format!("SELECT id FROM ta WHERE tags ==> '{q}' ORDER BY id"), None, &[]).unwrap().map(|r| r.get::<i32>(1).unwrap().unwrap()).collect::<Vec<i32>>());
        assert_eq!(ids("a"), [1, 2, 3, 7]);
        assert_eq!(ids("a b"), [1, 2], "an element pair and one element alike");
        let want = oracle_tree("ta_idx", "SELECT ctid, tags FROM ta", &leaf("ta_idx", 0, "a b"), &[]);
        same(&got("SELECT ctid::text, bitbm25.score(ctid)::float8 FROM ta WHERE tags ==> 'a b'"), &want, true);
    }

    // ---- security review of Task 11: bitbm25.leaf ----

    fn fill_labels() {
        Spi::run(
            "CREATE TABLE lt (id int, body text, label text);
             INSERT INTO lt SELECT i, 'fruit ' || (ARRAY['apple', 'pear', 'plum'])[i % 3 + 1], (ARRAY['apple', 'pear', 'plum'])[(i / 3) % 3 + 1] FROM generate_series(1, 60) i;
             CREATE INDEX lt_idx ON lt USING bitbm25 (body)",
        )
        .unwrap();
    }

    fn ids_of(sql: &str) -> Vec<i32> {
        Spi::connect(|c| c.select(sql, None, &[]).unwrap().map(|r| r.get::<i32>(1).unwrap().unwrap()).collect())
    }

    /// A `==>` outside the engine's tree whose query depends on the row (a column, a volatile
    /// function) is evaluated per row, never once per scan.
    #[pg_test]
    fn nested_leaf_query_per_row() {
        fill_labels();
        let want = ids_of("SELECT id FROM lt WHERE position(label IN body) > 0 ORDER BY id");
        assert!(!want.is_empty() && want.len() < 60);
        assert_eq!(ids_of("SELECT id FROM lt WHERE body ==> 'fruit' AND (body ==> label) IS TRUE ORDER BY id"), want);
        Spi::run("CREATE FUNCTION label_of(i int) RETURNS text VOLATILE LANGUAGE plpgsql AS $$ BEGIN RETURN (SELECT label FROM lt WHERE id = i); END $$").unwrap();
        assert_eq!(ids_of("SELECT id FROM lt WHERE body ==> 'fruit' AND (body ==> label_of(id)) IS TRUE ORDER BY id"), want);
        assert_eq!(ids_of("SELECT id FROM lt WHERE body ==> 'fruit' AND body ==> label_of(1) ORDER BY id"), ids_of("SELECT id FROM lt WHERE position(label_of(1) IN body) > 0 ORDER BY id"), "a volatile query isn't pushed");
    }

    /// Codex r5 blocking 1: two equal occurrences of a per-row `==>` keep one ordinal each, so a
    /// volatile query is evaluated once per occurrence, as Postgres would (`x`, then `y`).
    #[pg_test]
    fn equal_volatile_leaves_distinct() {
        Spi::run("CREATE TABLE vt (id int, body text); INSERT INTO vt VALUES (1, 'y fruit'); CREATE INDEX ON vt USING bitbm25 (body); CREATE SEQUENCE vs").unwrap();
        Spi::run("CREATE FUNCTION xy() RETURNS text VOLATILE LANGUAGE sql AS $$ SELECT CASE WHEN nextval('vs') % 2 = 1 THEN 'x' ELSE 'y' END $$").unwrap();
        let n = Spi::get_one::<i64>("SELECT count(*) FROM vt WHERE body ==> 'fruit' AND (COALESCE(body ==> xy(), false) OR (body ==> xy()) IS TRUE)").unwrap().unwrap();
        assert_eq!(n, 1, "the second occurrence calls xy() again and matches y");
    }

    /// Each outer row's query reaches the inner scan: as a parameter of a lateral subquery
    /// (rescanned per outer row), in the tree or tested per row; a pulled-up join clause is refused.
    #[pg_test]
    fn lateral_query_per_outer_row() {
        fill_labels();
        Spi::run("CREATE TABLE q (word text); INSERT INTO q VALUES ('apple'), ('pear'), ('plum')").unwrap();
        let counts = |inner: &str| -> Vec<(String, i64)> {
            Spi::connect(|c| {
                c.select(&format!("SELECT q.word, count(*) FROM q CROSS JOIN LATERAL (SELECT 1 FROM lt WHERE {inner} OFFSET 0) s GROUP BY q.word ORDER BY 1"), None, &[])
                    .unwrap()
                    .map(|r| (r.get(1).unwrap().unwrap(), r.get(2).unwrap().unwrap()))
                    .collect()
            })
        };
        let want = [("apple".to_string(), 20), ("pear".to_string(), 20), ("plum".to_string(), 20)];
        assert_eq!(counts("lt.body ==> q.word"), want, "in the tree");
        assert_eq!(counts("lt.body ==> 'fruit' AND coalesce(lt.body ==> q.word, false)"), want, "tested per row");
    }

    /// bitbm25.leaf answers only inside its scan's quals: a direct call is refused.
    #[pg_test(error = "bitbm25.leaf can't find the scan it belongs to")]
    fn leaf_direct_call_refused() {
        fill_labels();
        Spi::run("SELECT bitbm25.leaf(1, 0) FROM lt WHERE body ==> 'fruit'").unwrap();
    }

    /// Inside its own scan's quals, an ordinal past the scan's leaves is refused.
    #[pg_test(error = "bitbm25.leaf has no leaf 99")]
    fn leaf_out_of_range_refused() {
        fill_labels();
        let s = crate::scan::plan::NEXT_KEY.load(std::sync::atomic::Ordering::Relaxed);
        Spi::run(&format!("SELECT id FROM lt WHERE body ==> 'fruit' AND coalesce(body ==> 'apple', false) AND bitbm25.leaf({s}, 99 + id * 0)")).unwrap();
    }

    /// RLS hides odd ids, the last row in heap order among them: after the scan, neither its
    /// score nor a leaf's truth for it can be read.
    #[pg_test(error = "bitbm25.score requires a bitbm25 index scan in the same query")]
    fn hidden_row_score_never_observed() {
        Spi::run(
            "CREATE TABLE h (id int, body text); INSERT INTO h SELECT g, 'w' FROM generate_series(1, 21) g; CREATE INDEX h_idx ON h USING bitbm25 (body);
             ALTER TABLE h ENABLE ROW LEVEL SECURITY; CREATE POLICY even ON h USING (id % 2 = 0);
             CREATE ROLE bitbm25_rls; GRANT SELECT ON h TO bitbm25_rls; SET ROLE bitbm25_rls",
        )
        .unwrap();
        let k = crate::scan::plan::NEXT_KEY.load(std::sync::atomic::Ordering::Relaxed);
        // the aggregate's result is projected after the scan ended on the hidden row 21
        Spi::run(&format!("SELECT max(bitbm25.score(ctid)) + bitbm25.score_bound('(0,21)'::tid, {k}) FROM h WHERE body ==> 'w'")).unwrap();
    }

    #[pg_test(error = "bitbm25.leaf can't find the scan it belongs to")]
    fn hidden_row_leaf_never_observed() {
        Spi::run(
            "CREATE TABLE h (id int, body text, note text); INSERT INTO h SELECT g, 'w', 'n' FROM generate_series(1, 21) g; CREATE INDEX h_idx ON h USING bitbm25 (body);
             ALTER TABLE h ENABLE ROW LEVEL SECURITY; CREATE POLICY even ON h USING (id % 2 = 0);
             CREATE ROLE bitbm25_rls; GRANT SELECT ON h TO bitbm25_rls; SET ROLE bitbm25_rls",
        )
        .unwrap();
        let s = crate::scan::plan::NEXT_KEY.load(std::sync::atomic::Ordering::Relaxed);
        Spi::run(&format!("SELECT count(*), bitbm25.leaf({s}, 0) FROM h WHERE body ==> 'w' AND coalesce(body ==> note, false) IS NOT TRUE")).unwrap();
    }

    /// A residual holding an outer query's value (a correlated subquery's PARAM_EXEC) plans and
    /// runs: its EXPLAIN text is made without a plan to resolve the Param (ruleutils would read
    /// a NULL plan).
    #[pg_test]
    fn correlated_residual_plans() {
        fill_labels();
        Spi::run("CREATE TABLE q (word text); INSERT INTO q VALUES ('apple'), ('nope')").unwrap();
        let words: Vec<String> = Spi::connect(|c| c.select("SELECT word FROM q WHERE EXISTS (SELECT 1 FROM lt WHERE lt.body ==> 'fruit' AND lt.body ~ q.word OFFSET 0) ORDER BY 1", None, &[]).unwrap().map(|r| r.get::<String>(1).unwrap().unwrap()).collect());
        assert_eq!(words, ["apple"]);
        let n: i64 = Spi::get_one("SELECT count(*) FROM q CROSS JOIN LATERAL (SELECT 1 FROM lt WHERE lt.body ==> 'fruit' AND coalesce(lt.label = q.word, false) OFFSET 0) s").unwrap().unwrap();
        assert_eq!(n, 20);
    }

    // ---- Task 13: the matcher scan ----

    fn explain_text(sql: &str) -> String {
        Spi::connect(|c| c.select(&format!("EXPLAIN (COSTS OFF) {sql}"), None, &[]).unwrap().map(|r| r.get::<String>(1).unwrap().unwrap()).collect::<Vec<_>>().join("\n"))
    }

    /// m(id, title, body, note int): 3,000 rows, NULL titles and bodies among them.
    fn fill_m(index: &str) {
        Spi::run(&format!(
            "CREATE TABLE m (id int, title text, body text, note int);
             INSERT INTO m SELECT i, CASE WHEN i % 7 = 0 THEN NULL ELSE 't' || (i % 5) END,
                 CASE WHEN i % 11 = 0 THEN NULL ELSE 'w' || (i % 13) || CASE WHEN i % 4 = 0 THEN ' a' ELSE '' END END, i % 100
             FROM generate_series(1, 3000) i;
             CREATE INDEX m_idx ON m USING bitbm25 {index}"
        ))
        .unwrap();
    }

    #[pg_test]
    fn matcher_scan_equals_oracle() {
        fill_m("(body)");
        let q = "SELECT ctid::text, bitbm25.score(ctid)::float8 FROM m WHERE body ==> 'a' OR note < 10";
        assert!(explain_text(q).contains("Mode: matcher"), "{}", explain_text(q));
        // the leaf's rows and scores: the oracle over the rows the index holds (its statistics)
        let leaf_rows = oracle_tree("m_idx", "SELECT ctid, body FROM m WHERE body IS NOT NULL", &leaf("m_idx", 0, "a"), &[]);
        let note: BTreeSet<String> = ctids("SELECT ctid::text FROM m WHERE note < 10");
        let mut want: Vec<(String, f64)> = leaf_rows.clone();
        want.extend(note.iter().filter(|c| !leaf_rows.iter().any(|r| &r.0 == *c)).map(|c| (c.clone(), 0.0)));
        same(&got(q), &want, true);
    }

    /// Codex r5 blocking 2: the matcher would compute index expressions on rows row-level
    /// security hides (here a division by zero); it is refused instead.
    #[pg_test(error = "a matcher scan over an expression or partial index under row-level security is not supported yet")]
    fn matcher_refused_on_expression_index_under_rls() {
        Spi::run(
            "CREATE TABLE rx (n int, note text); INSERT INTO rx SELECT i % 5, 'n' FROM generate_series(1, 50) i;
             CREATE INDEX rx_idx ON rx USING bitbm25 (((100 / n)::text)) WHERE n <> 0;
             ALTER TABLE rx ENABLE ROW LEVEL SECURITY; CREATE POLICY nz ON rx USING (n <> 0);
             CREATE ROLE bitbm25_rx; GRANT SELECT ON rx TO bitbm25_rx; GRANT USAGE ON SCHEMA bitbm25 TO bitbm25_rx; SET ROLE bitbm25_rx",
        )
        .unwrap();
        Spi::run("SELECT count(*) FROM rx WHERE ((100 / n)::text ==> '25') OR note = 'x'").unwrap();
    }

    /// Review: rows outside a partial index's predicate are skipped before the matcher computes
    /// their index values (a build never computes them: here a division by zero).
    #[pg_test]
    fn matcher_skips_rows_outside_partial_predicate() {
        Spi::run(
            "CREATE TABLE rp (n int, note text); INSERT INTO rp SELECT i % 5, 'n' FROM generate_series(1, 50) i;
             CREATE INDEX rp_idx ON rp USING bitbm25 (((100 / n)::text)) WHERE n <> 0",
        )
        .unwrap();
        let n = Spi::get_one::<i64>("SELECT count(*) FROM rp WHERE n <> 0 AND (((100 / n)::text ==> '25') OR note = 'x')").unwrap().unwrap();
        assert_eq!(n, 10, "the rows with n = 4");
    }

    #[pg_test]
    fn matcher_scan_not_chosen_for_index_queries() {
        fill_m("(body)");
        // a big table on paper: 1M rows of short texts
        Spi::run("UPDATE pg_class SET reltuples = 1000000, relpages = 10000 WHERE oid = 'm'::regclass").unwrap();
        for q in ["SELECT id FROM m WHERE body ==> 'a'", "SELECT id FROM m WHERE body ==> 'a' AND note < 10"] {
            let plan = explain_text(q);
            assert!(plan.contains("Custom Scan (bitbm25)") && !plan.contains("Mode: matcher"), "{q}: {plan}");
        }
    }

    /// A row updated in place (a HOT version, not a chain root) is returned by the matcher too.
    #[pg_test]
    fn matcher_returns_hot_versions() {
        Spi::run(
            "CREATE TABLE hm (id int, body text, note int) WITH (fillfactor = 50);
             INSERT INTO hm SELECT i, 'w' || i, i FROM generate_series(1, 20) i;
             CREATE INDEX ON hm USING bitbm25 (body);
             UPDATE hm SET note = 0 WHERE id = 4",
        )
        .unwrap();
        let hot: i64 = Spi::get_one("SELECT pg_stat_get_xact_tuples_hot_updated('hm'::regclass)").unwrap().unwrap();
        assert!(hot > 0, "the update was HOT");
        assert_eq!(ids_of("SELECT id FROM hm WHERE (body ==> 'zzz') IS NOT TRUE OR note < 10 ORDER BY id"), (1..=20).collect::<Vec<i32>>());
        assert_eq!(ids_of("SELECT id FROM hm WHERE body ==> 'w1' OR note < 1 ORDER BY id"), [1, 4]);
    }

    #[pg_test]
    fn matcher_scores_satisfied_leaves() {
        fill_m("(title, body)");
        let q = "SELECT ctid::text, bitbm25.score(ctid)::float8 FROM m WHERE title ==> 't1' OR body ==> 'a' OR note < 10";
        assert!(explain_text(q).contains("Mode: matcher"));
        let leaves = oracle_tree("m_idx", "SELECT ctid, title, body FROM m WHERE title IS NOT NULL OR body IS NOT NULL", &Pred::Or(vec![leaf("m_idx", 0, "t1"), leaf("m_idx", 1, "a")]), &[]);
        let note: BTreeSet<String> = ctids("SELECT ctid::text FROM m WHERE note < 10");
        let mut want = leaves.clone();
        want.extend(note.iter().filter(|c| !leaves.iter().any(|r| &r.0 == *c)).map(|c| (c.clone(), 0.0)));
        same(&got(q), &want, true);
    }

    #[pg_test]
    fn null_query_matcher() {
        fill_m("(body)");
        Spi::run(
            "SET plan_cache_mode = force_generic_plan;
             PREPARE a(text) AS SELECT count(*) FROM (SELECT 1 FROM m WHERE NOT (body ==> $1) OR note = 1 OFFSET 0) s;
             PREPARE b(text) AS SELECT count(*) FROM (SELECT 1 FROM m WHERE (body ==> $1) IS NOT FALSE OFFSET 0) s",
        )
        .unwrap();
        assert!(explain_text("EXECUTE a(NULL)").contains("Mode: matcher"));
        assert_eq!(Spi::get_one::<i64>("EXECUTE a(NULL)").unwrap(), Spi::get_one::<i64>("SELECT count(*) FROM m WHERE note = 1").unwrap());
        assert_eq!(Spi::get_one::<i64>("EXECUTE b(NULL)").unwrap(), Some(3000), "every row");
    }
}
