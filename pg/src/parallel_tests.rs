//! Tests of execution and scale, Part B's scans: parallel-safe markers and partial paths (Task B2),
//! parallel row scans (B3) and parallel matcher scans (B4).

#[pgrx::pg_schema]
mod tests {
    use pgrx::prelude::*;

    /// Plans with `w` workers wherever the planner may: no setup or tuple cost, any table size,
    /// any number of matches.
    fn force_parallel(w: i32) {
        Spi::run(&format!(
            "SET max_parallel_workers_per_gather = {w}; SET parallel_setup_cost = 0; SET parallel_tuple_cost = 0;
             SET min_parallel_table_scan_size = 0; SET bitbm25.max_parallel_workers = {w}; SET bitbm25.parallel_min_matches = 0"
        ))
        .unwrap();
    }

    /// t(id, body, note, n): 20,000 rows of words w0–w99 (`note` 'x' on every 50th row, uncovered),
    /// a bitbm25 index on (body, n) built into 8 segments.
    fn t_table() {
        Spi::run(
            "CREATE TABLE t (id int PRIMARY KEY, body text, note text, n int);
             INSERT INTO t SELECT g, 'w' || g % 100 || ' w' || g * 7 % 100 || ' w' || g * 13 % 100, CASE WHEN g % 50 = 0 THEN 'x' END, g % 37
               FROM generate_series(1, 20000) g;
             ANALYZE t; SET maintenance_work_mem = '64MB';
             CREATE INDEX t_idx ON t USING bitbm25 (body, n) WITH (tokenizer = 'whitespace', target_segment_count = 8)",
        )
        .unwrap();
        assert_eq!(crate::testing::manifest_of("t_idx").segments.len(), 8);
    }

    fn plan_of(sql: &str) -> String {
        Spi::connect(|c| c.select(&format!("EXPLAIN (COSTS OFF) {sql}"), None, &[]).unwrap().map(|r| r.get::<String>(1).unwrap().unwrap()).collect::<Vec<_>>().join("\n"))
    }

    /// `sql`'s rows as text, in its order.
    fn rows(sql: &str) -> Vec<String> {
        Spi::connect(|c| c.select(&format!("SELECT x::text FROM ({sql}) x"), None, &[]).unwrap().map(|r| r.get::<String>(1).unwrap().unwrap()).collect())
    }

    /// `sql`'s rows with no worker planned, as `rows` gives them.
    fn serial_rows(sql: &str) -> Vec<String> {
        let w: String = Spi::get_one("SHOW max_parallel_workers_per_gather").unwrap().unwrap();
        Spi::run("SET max_parallel_workers_per_gather = 0").unwrap();
        let r = rows(sql);
        Spi::run(&format!("SET max_parallel_workers_per_gather = {w}")).unwrap();
        r
    }

    fn sorted(mut v: Vec<String>) -> Vec<String> {
        v.sort();
        v
    }

    // ---- Task B2: markers and partial paths ----

    /// Every function a bitbm25 query calls is `PARALLEL SAFE` (spec §3): Postgres decides
    /// `parallelModeOK` from them before the scan is planned.
    #[pg_test]
    fn functions_parallel_safe() {
        let names = [
            "bitbm25_match",
            "bitbm25_match_array",
            "match_bound",
            "score",
            "score_bound",
            "leaf",
            "score_variant_bound",
            "max_score",
            "max_score_bound",
            "explain_score",
            "explain_score_bound",
            "highlight_bound",
        ];
        let list = names.iter().map(|n| format!("'{n}'")).collect::<Vec<_>>().join(", ");
        let found: Vec<(String, i64, i64)> = Spi::connect(|c| {
            c.select(
                &format!(
                    "SELECT p.proname::text, count(*), count(*) FILTER (WHERE p.proparallel = 's') FROM pg_proc p
                      WHERE p.proname IN ({list}) AND p.pronamespace IN ('bitbm25'::regnamespace, (SELECT pronamespace FROM pg_proc WHERE proname = 'bitbm25_match'))
                      GROUP BY 1 ORDER BY 1"
                ),
                None,
                &[],
            )
            .unwrap()
            .map(|r| (r.get::<String>(1).unwrap().unwrap(), r.get::<i64>(2).unwrap().unwrap(), r.get::<i64>(3).unwrap().unwrap()))
            .collect()
        });
        assert_eq!(found.len(), names.len(), "{found:?}");
        for (name, all, safe) in &found {
            assert_eq!(all, safe, "{name}: {safe} of {all} forms are PARALLEL SAFE");
        }
        // both forms of score (one argument and the six of the options), of match_bound and of highlight_bound
        for twice in ["score", "match_bound", "highlight_bound"] {
            assert_eq!(found.iter().find(|f| f.0 == twice).unwrap().1, 2, "{twice}");
        }
    }

    /// A row scan's partial paths: Gather over the unordered scan, Gather Merge over the ordered
    /// one, 4 workers (8 segments allow 7); the matcher's over Postgres's parallel heap scan.
    #[pg_test]
    fn partial_paths_offered() {
        t_table();
        force_parallel(4);
        let p = plan_of("SELECT id FROM t WHERE body ==> 'w1'");
        assert!(p.contains("Gather\n") || p.starts_with("Gather"), "{p}");
        assert!(p.contains("Parallel Custom Scan (bitbm25)") && p.contains("Workers Planned: 4"), "{p}");
        let p = plan_of("SELECT id FROM t WHERE body ==> 'w1' ORDER BY bitbm25.score(ctid) DESC LIMIT 10");
        assert!(p.contains("Gather Merge") && p.contains("Parallel Custom Scan (bitbm25)") && p.contains("Workers Planned: 4"), "{p}");
        let p = plan_of("SELECT id FROM t WHERE body ==> 'w1' OR note = 'x'");
        assert!(p.contains("Parallel Custom Scan (bitbm25)") && p.contains("Mode: matcher"), "{p}");
    }

    /// No partial path where the scan must stay serial (spec §3, R6, R14): each query plans
    /// without one under `force_parallel` and answers as its serial plan does.
    #[pg_test]
    fn partial_paths_withheld() {
        t_table();
        Spi::run(
            "CREATE TABLE authors (id int PRIMARY KEY, name text);
             INSERT INTO authors SELECT g, 'a' || g FROM generate_series(0, 36) g;
             CREATE TABLE t2 (id int, a text, b text);
             INSERT INTO t2 SELECT g, 'w' || g % 10, 'w' || g % 7 FROM generate_series(1, 20000) g;
             CREATE INDEX t2_a ON t2 USING bitbm25 (a) WITH (tokenizer = 'whitespace', target_segment_count = 8);
             CREATE INDEX t2_b ON t2 USING bitbm25 (b) WITH (tokenizer = 'whitespace', target_segment_count = 8);
             CREATE TABLE t1 (id int, body text);
             INSERT INTO t1 SELECT id, body FROM t;
             CREATE INDEX t1_idx ON t1 USING bitbm25 (body) WITH (tokenizer = 'whitespace');
             ANALYZE",
        )
        .unwrap();
        let top = "SELECT id, bitbm25.score(ctid) FROM t WHERE body ==> 'w1' ORDER BY 2 DESC, id LIMIT 10";
        let check = |what: &str, sql: &str, settings: &str| {
            force_parallel(4);
            Spi::run(settings).unwrap();
            let p = plan_of(sql);
            assert!(!p.contains("Parallel Custom Scan"), "{what}: {p}");
            if sql.contains("random()") {
                Spi::run("SELECT setseed(0.5)").unwrap();
            }
            let got = rows(sql);
            if sql.contains("random()") {
                Spi::run("SELECT setseed(0.5)").unwrap();
            }
            assert_eq!(sorted(got), sorted(serial_rows(sql)), "{what}");
        };
        // the count scan (67.6 here) is cheaper than Postgres's parallel aggregate over the partial
        // row scan (156.4), even with no parallel costs; it is made from the relation's row path,
        // which a Gather over the partial one evicts from `pathlist`
        check("count(*), the count scan", "SELECT count(*) FROM t WHERE body ==> 'w1'", "");
        assert!(plan_of("SELECT count(*) FROM t WHERE body ==> 'w1'").contains("Custom Scan (bitbm25 count)"));
        check("two indexes", "SELECT id FROM t2 WHERE a ==> 'w1' AND b ==> 'w2'", "");
        check(
            "a LATERAL scan per outer row",
            "SELECT o.q, x.id FROM (VALUES ('w1'), ('w2')) o(q) CROSS JOIN LATERAL (SELECT id FROM t WHERE body ==> o.q ORDER BY bitbm25.score(ctid) DESC, id LIMIT 3) x",
            "",
        );
        check("max_score", "SELECT id, bitbm25.max_score(ctid) FROM t WHERE body ==> 'w1'", "");
        check("too few matches", top, "SET bitbm25.parallel_min_matches = 1000000");
        check("no bitbm25 workers", top, "SET bitbm25.max_parallel_workers = 0");
        check("one segment", "SELECT id, bitbm25.score(ctid) FROM t1 WHERE body ==> 'w1' ORDER BY 2 DESC, id LIMIT 10", "");
        check("a scored join", "SELECT t.id, a.name FROM t JOIN authors a ON a.id = t.n WHERE t.body ==> 'w1' ORDER BY bitbm25.score(t.ctid) DESC, t.id LIMIT 10", "");
        // R6: the bound calls would be evaluated above the Gather
        check("an ordered aggregate", "SELECT array_agg(id ORDER BY bitbm25.score(ctid), id) FROM t WHERE body ==> 'w1'", "");
        check("an ordered-set aggregate", "SELECT percentile_cont(0.5) WITHIN GROUP (ORDER BY bitbm25.score(ctid)) FROM t WHERE body ==> 'w1'", "");
        check("a DISTINCT aggregate", "SELECT count(DISTINCT bitbm25.score(ctid)) FROM t WHERE body ==> 'w1'", "");
        check("a window", "SELECT id, sum(bitbm25.score(ctid)) OVER () FROM t WHERE body ==> 'w1'", "");
        check("HAVING", "SELECT n, max(bitbm25.score(ctid)) FROM t WHERE body ==> 'w1' GROUP BY n HAVING max(bitbm25.score(ctid)) > 1", "");
        check("pagination", "SELECT id, bitbm25.score(ctid) s, count(*) OVER () FROM t WHERE body ==> 'w1' ORDER BY s DESC, id LIMIT 10", "");
        check("GROUP BY a key", "SELECT id, bitbm25.score(ctid) FROM t WHERE body ==> 'w1' GROUP BY id", "");
        check("a volatile target", "SELECT bitbm25.score(ctid) + random() FROM t WHERE body ==> 'w1' ORDER BY 1", "");
    }

    /// The plan's top node as `EXPLAIN (FORMAT JSON)` gives it.
    fn top_node(sql: &str) -> serde_json::Value {
        Spi::get_one::<pgrx::Json>(&format!("EXPLAIN (FORMAT JSON) {sql}")).unwrap().unwrap().0[0]["Plan"].clone()
    }

    /// The upper paths made from the relation's row path (the count and aggregate scans, the
    /// window count over an ordered child) are offered under `force_parallel`, where a Gather or
    /// Gather Merge over a partial path evicts the serial path from `pathlist` (`add_path`): made
    /// from the partial path's tree, they are serial, with the relation's rows and costs, as with
    /// no workers.
    #[pg_test]
    fn upper_paths_beside_partial_paths() {
        t_table();
        let same_as_serial = |sql: &str| {
            force_parallel(4);
            let p = plan_of(sql);
            assert!(p.contains("Custom Scan (bitbm25 count)") && !p.contains("Parallel") && !p.contains("Gather"), "{sql}: {p}");
            let par = top_node(sql);
            Spi::run("SET max_parallel_workers_per_gather = 0").unwrap();
            let serial = top_node(sql);
            for k in ["Startup Cost", "Total Cost", "Plan Rows"] {
                assert_eq!(par[k], serial[k], "{sql}: {k}");
            }
        };
        same_as_serial("SELECT count(*) FROM t WHERE body ==> 'w1'");
        same_as_serial("SELECT n, count(*) FROM t WHERE body ==> 'w1' GROUP BY n");
        let window = "SELECT id, n, count(*) OVER () FROM t WHERE body ==> 'w1' ORDER BY n LIMIT 10";
        same_as_serial(window);
        let values = format!("SELECT n, count FROM ({window}) w");
        force_parallel(4);
        assert_eq!(rows(&values), serial_rows(&values));
    }

    /// A forced multi-index form is the plan (`bitbm25.debug_multi_index`): the partial paths go
    /// with 0b's paths.
    #[pg_test]
    fn forced_multi_form_beside_partial_paths() {
        t_table();
        force_parallel(4);
        // (a residual the primary key's bitmap reads: unforced, the Gather is the cheaper plan)
        let sql = "SELECT id FROM t WHERE body ==> 'w1' AND id < 19000";
        assert!(plan_of(sql).contains("Parallel Custom Scan (bitbm25)"), "{}", plan_of(sql));
        Spi::run("SET bitbm25.debug_multi_index = 'intersect'").unwrap();
        let p = plan_of(sql);
        assert!(!p.contains("Parallel") && p.contains("Custom Scan (bitbm25 multi)") && p.contains("t_pkey"), "{p}");
        assert_eq!(sorted(rows(sql)), sorted(serial_rows(sql)));
    }

    /// At Postgres's default `max_parallel_workers_per_gather = 2` and the registered
    /// `bitbm25.max_parallel_workers = 0`, plans are W3's (pinned), joins included: the markers
    /// make `parallelModeOK` true for every `==>` statement, so a join may now gather another table.
    #[pg_test]
    fn plain_plans_unchanged() {
        t_table();
        Spi::run(
            "CREATE TABLE authors (id int PRIMARY KEY, name text);
             INSERT INTO authors SELECT g, 'a' || g FROM generate_series(0, 36) g;
             CREATE TABLE big (post_id int, v int);
             INSERT INTO big SELECT g % 20000 + 1, g FROM generate_series(1, 200000) g;
             ANALYZE",
        )
        .unwrap();
        let w: String = Spi::get_one("SHOW max_parallel_workers_per_gather").unwrap().unwrap();
        let cap: String = Spi::get_one("SHOW bitbm25.max_parallel_workers").unwrap().unwrap();
        assert_eq!((w.as_str(), cap.as_str()), ("2", "0"));
        for (sql, w3) in PINNED {
            assert_eq!(plan_of(sql), *w3, "{sql}");
        }
    }

    /// W3's plans (piece-es-b be84bb4, before the markers) at the default settings: the B2 tables on
    /// that install, `EXPLAIN (COSTS OFF)`.
    const PINNED: [(&str, &str); 5] = [
        (
            "SELECT id FROM t WHERE body ==> 'w1' ORDER BY bitbm25.score(ctid) DESC LIMIT 10",
            r#"Limit
  ->  Result
        ->  Custom Scan (bitbm25) on t
              Index: t_idx
              Predicate: Leaf 0
              Sort Keys: score DESC
              Limit Hint: 10"#,
        ),
        (
            "SELECT count(*) FROM t WHERE body ==> 'w1'",
            r#"Custom Scan (bitbm25 count)
  Index: t_idx
  Predicate: Leaf 0"#,
        ),
        (
            "SELECT id FROM t WHERE body ==> 'w1' AND n = 3",
            r#"Custom Scan (bitbm25) on t
  Filter: (n = 3)
  Index: t_idx
  Predicate: Leaf 0 AND filter Cmp(Eq) on column 0"#,
        ),
        (
            "SELECT t.id, a.name FROM t JOIN authors a ON a.id = t.n WHERE t.body ==> 'w1' ORDER BY bitbm25.score(t.ctid) DESC LIMIT 10",
            r#"Limit
  ->  Nested Loop
        ->  Custom Scan (bitbm25) on t
              Index: t_idx
              Predicate: Leaf 0
              Sort Keys: score DESC
        ->  Memoize
              Cache Key: t.n
              Cache Mode: logical
              ->  Index Scan using authors_pkey on authors a
                    Index Cond: (id = t.n)"#,
        ),
        (
            "SELECT t.id, big.v FROM t JOIN big ON big.post_id = t.id WHERE t.body ==> 'w1'",
            r#"Hash Join
  Hash Cond: (big.post_id = t.id)
  ->  Seq Scan on big
  ->  Hash
        ->  Custom Scan (bitbm25) on t
              Index: t_idx
              Predicate: Leaf 0"#,
        ),
    ];
}
