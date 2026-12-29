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
        t_table_with("");
    }

    /// `t_table` with more index options (`with`: ", name = value ..").
    fn t_table_with(with: &str) {
        Spi::run(&format!(
            "CREATE TABLE t (id int PRIMARY KEY, body text, note text, n int);
             INSERT INTO t SELECT g, 'w' || g % 100 || ' w' || g * 7 % 100 || ' w' || g * 13 % 100, CASE WHEN g % 50 = 0 THEN 'x' END, g % 37
               FROM generate_series(1, 20000) g;
             ANALYZE t; SET maintenance_work_mem = '64MB';
             CREATE INDEX t_idx ON t USING bitbm25 (body, n) WITH (tokenizer = 'whitespace', target_segment_count = 8{with})"
        ))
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
        // both forms of score (one argument and the six of the options) and of highlight_bound; match_bound's
        // of a text and an array of texts, each for a query and an array of them
        for (name, forms) in [("score", 2), ("match_bound", 4), ("highlight_bound", 2)] {
            assert_eq!(found.iter().find(|f| f.0 == name).unwrap().1, forms, "{name}");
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

    // ---- Task B3: parallel row scans ----

    /// `t_table` with 500 rows inserted after the build: the pending part.
    fn t_with_pending() {
        t_with_pending_with("");
    }

    /// `t_with_pending` with more index options, as `t_table_with`.
    fn t_with_pending_with(with: &str) {
        t_table_with(with);
        Spi::run(
            "INSERT INTO t SELECT g, 'w' || g % 100 || ' w' || g * 7 % 100 || ' w' || g * 13 % 100, NULL, g % 37 FROM generate_series(20001, 20500) g;
             ANALYZE t",
        )
        .unwrap();
    }

    /// The workers a plan's first Gather (or Gather Merge) launched.
    fn launched(plan: &serde_json::Value) -> i64 {
        fn find(n: &serde_json::Value) -> Option<i64> {
            n.get("Workers Launched").and_then(|w| w.as_i64()).or_else(|| n.get("Plans")?.as_array()?.iter().find_map(find))
        }
        find(plan).unwrap_or(0)
    }

    /// The plan `explain` returns, once its Gather launched a worker: up to 5 runs, 50 ms apart and
    /// doubling, since the tests running at once on the one server can hold every worker slot for
    /// a moment. The last plan if no run launched one (the caller's assertion then fails).
    fn with_worker(explain: impl Fn() -> serde_json::Value) -> serde_json::Value {
        let mut plan = explain();
        for attempt in 0..4 {
            if launched(&plan) >= 1 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50 << attempt));
            plan = explain();
        }
        plan
    }

    /// W9: the server has a worker slot for every worker the tests running at once may plan (the
    /// runner's threads, one per core, times the 4 a test plans at most), so whether a Gather
    /// launches its workers never depends on which tests run beside it.
    #[pg_test]
    fn worker_slots_cover_every_test_thread() {
        let need = std::thread::available_parallelism().map_or(1, |n| n.get()) as i64 * 4;
        for setting in ["max_worker_processes", "max_parallel_workers"] {
            let have: i64 = Spi::get_one::<String>(&format!("SHOW {setting}")).unwrap().unwrap().parse().unwrap();
            assert!(have >= need, "{setting} = {have}, below the {need} workers the test threads may hold at once");
        }
    }

    /// The workers `sql`'s Gather (or Gather Merge) launched, run under EXPLAIN ANALYZE (`with_worker`).
    fn workers_launched(sql: &str) -> i64 {
        launched(&with_worker(|| Spi::get_one::<pgrx::Json>(&format!("EXPLAIN (ANALYZE, FORMAT JSON) {sql}")).unwrap().unwrap().0[0]["Plan"].clone()))
    }

    /// The bitbm25 node of `EXPLAIN (ANALYZE, FORMAT JSON)`'s plan.
    fn scan_node(sql: &str) -> serde_json::Value {
        fn find(n: &serde_json::Value) -> Option<serde_json::Value> {
            if n.get("Custom Plan Provider").and_then(|p| p.as_str()).is_some_and(|p| p.starts_with("bitbm25")) {
                return Some(n.clone());
            }
            n.get("Plans")?.as_array()?.iter().find_map(find)
        }
        let plan = Spi::get_one::<pgrx::Json>(&format!("EXPLAIN (ANALYZE, FORMAT JSON) {sql}")).unwrap().unwrap().0;
        find(&plan[0]["Plan"]).unwrap_or_else(|| panic!("no bitbm25 node: {plan}"))
    }

    /// `sql`'s rows: its first column (int) and its second (real) as bits, in its order.
    fn id_scores(sql: &str) -> Vec<(i32, u32)> {
        Spi::connect(|c| c.select(sql, None, &[]).unwrap().map(|r| (r.get::<i32>(1).unwrap().unwrap(), r.get::<f32>(2).unwrap().unwrap().to_bits())).collect())
    }

    /// `id_scores` with no worker planned.
    fn serial_id_scores(sql: &str) -> Vec<(i32, u32)> {
        let w: String = Spi::get_one("SHOW max_parallel_workers_per_gather").unwrap().unwrap();
        Spi::run("SET max_parallel_workers_per_gather = 0").unwrap();
        let r = id_scores(sql);
        Spi::run(&format!("SET max_parallel_workers_per_gather = {w}")).unwrap();
        r
    }

    /// Every match of `q` in t with its serial score.
    fn score_map(q: &str) -> std::collections::HashMap<i32, u32> {
        serial_id_scores(&format!("SELECT id, bitbm25.score(ctid) FROM t WHERE body ==> '{q}'")).into_iter().collect()
    }

    /// How a parallel answer must equal the serial one (spec §3 "Results").
    #[derive(Clone, Copy, Debug)]
    enum How {
        /// The same rows in the same order (an order ending in a unique key).
        Ordered,
        /// The same rows, in any order (no LIMIT).
        Set,
        /// A LIMIT under an order with ties: rows equal on every key may be other tied rows, so
        /// the same scores, each row a match with its serial score.
        Tied,
        /// A LIMIT with no order: as many rows, each a match with its serial score.
        Any,
    }

    fn same(what: &str, how: How, got: &[(i32, u32)], want: &[(i32, u32)], all: &std::collections::HashMap<i32, u32>) {
        let ids: std::collections::HashSet<i32> = got.iter().map(|g| g.0).collect();
        match how {
            How::Ordered => assert_eq!(got, want, "{what}"),
            How::Set => {
                let (mut g, mut w) = (got.to_vec(), want.to_vec());
                g.sort_unstable();
                w.sort_unstable();
                assert_eq!(g, w, "{what}");
            }
            How::Tied | How::Any => {
                assert_eq!(got.len(), want.len(), "{what}: rows");
                assert_eq!(ids.len(), got.len(), "{what}: a row twice");
                for r in got {
                    assert_eq!(all.get(&r.0), Some(&r.1), "{what}: row {} and its score", r.0);
                }
                if let How::Tied = how {
                    let mut g: Vec<u32> = got.iter().map(|r| r.1).collect();
                    let mut w: Vec<u32> = want.iter().map(|r| r.1).collect();
                    g.sort_unstable();
                    w.sort_unstable();
                    assert_eq!(g, w, "{what}: scores");
                }
            }
        }
    }

    /// 30 queries × five shapes × 1, 3 and 7 workers × leader participation on and off: each
    /// parallel answer is the serial plan's, as sets of (id, score bits), in order where the
    /// order ends in `id` (8 segments and a pending part; positions stored, for the phrases).
    #[pg_test]
    fn parallel_equals_serial() {
        t_with_pending_with(", positions = true");
        let mut queries: Vec<String> = (0..10).map(|i| format!("w{}", i * 9)).collect();
        queries.extend((0..10).map(|i| format!("w{i} OR w{}", (i * 7 + 3) % 100)));
        queries.extend((1..6).map(|i| format!("w{i} w{}", i * 7 % 100)));
        queries.extend((1..4).map(|i| format!("\"w{i} w{}\"", i * 7 % 100)));
        queries.extend(["w1^2 OR w3".to_string(), "w2^-1 OR w5".to_string()]);
        assert_eq!(queries.len(), 30);
        let shapes = [
            ("SELECT id, bitbm25.score(ctid) FROM t WHERE body ==> '{q}'", How::Set),
            ("SELECT id, bitbm25.score(ctid) FROM t WHERE body ==> '{q}' ORDER BY bitbm25.score(ctid) DESC LIMIT 10", How::Tied),
            ("SELECT id, bitbm25.score(ctid) FROM t WHERE body ==> '{q}' LIMIT 100", How::Any),
            ("SELECT id, bitbm25.score(ctid) FROM t WHERE body ==> '{q}' ORDER BY n, id LIMIT 50", How::Ordered),
            ("SELECT id, bitbm25.score(ctid) FROM t WHERE body ==> '{q}' ORDER BY bitbm25.score(ctid) DESC, id", How::Ordered),
        ];
        let sql = |shape: &str, q: &str| shape.replace("{q}", q);
        let mut serial = Vec::new();
        for q in &queries {
            let all = score_map(q);
            let answers: Vec<_> = shapes.iter().map(|(s, _)| serial_id_scores(&sql(s, q))).collect();
            serial.push((all, answers));
        }
        force_parallel(3);
        let first = sql(shapes[0].0, &queries[0]);
        assert!(plan_of(&first).contains("Parallel Custom Scan (bitbm25)"), "{}", plan_of(&first));
        assert!(workers_launched(&first) >= 1);
        for w in [1, 3, 7] {
            for lead in ["on", "off"] {
                force_parallel(w);
                Spi::run(&format!("SET parallel_leader_participation = {lead}")).unwrap();
                for (q, (all, answers)) in queries.iter().zip(&serial) {
                    for ((shape, how), want) in shapes.iter().zip(answers) {
                        let s = sql(shape, q);
                        same(&format!("{s} (workers {w}, leader {lead})"), *how, &id_scores(&s), want, all);
                    }
                }
            }
        }
    }

    /// Scores read above a Gather Merge are the scan's columns (R6): a subquery's top rows, a
    /// score in an expression, a window over the top rows.
    #[pg_test]
    fn parallel_scores_above_gather_merge() {
        t_table();
        force_parallel(4);
        let all = score_map("w1");
        let top = "SELECT id, bitbm25.score(ctid) s FROM t WHERE body ==> 'w1' ORDER BY s DESC LIMIT 20";
        let q1 = format!("SELECT id, s FROM ({top}) q ORDER BY id");
        assert!(plan_of(&q1).contains("Parallel Custom Scan (bitbm25)"), "{}", plan_of(&q1));
        assert!(workers_launched(&q1) >= 1);
        same(&q1, How::Tied, &id_scores(&q1), &serial_id_scores(&q1), &all);
        let q2 = "SELECT id, bitbm25.score(ctid) * 2 FROM t WHERE body ==> 'w1'";
        assert!(plan_of(q2).contains("Parallel Custom Scan (bitbm25)"), "{}", plan_of(q2));
        // (real × integer is double precision: its bits, as a set)
        let doubled = |sql: &str| {
            let mut v: Vec<(i32, u64)> = Spi::connect(|c| c.select(sql, None, &[]).unwrap().map(|r| (r.get::<i32>(1).unwrap().unwrap(), r.get::<f64>(2).unwrap().unwrap().to_bits())).collect());
            v.sort_unstable();
            v
        };
        let got = doubled(q2);
        Spi::run("SET max_parallel_workers_per_gather = 0").unwrap();
        let want = doubled(q2);
        force_parallel(4);
        assert_eq!(got, want, "{q2}");
        assert_eq!(got.len(), all.len(), "{q2}");
        let q3 = format!("SELECT (rank() OVER (ORDER BY s DESC))::int, s FROM ({top}) q");
        assert!(plan_of(&q3).contains("Parallel Custom Scan (bitbm25)"), "{}", plan_of(&q3));
        same(&q3, How::Set, &id_scores(&q3), &serial_id_scores(&q3), &all);
    }

    /// The shared threshold is raised only from rows that passed every qual: the 20 best rows of
    /// `w1` are hidden from the reader by row-level security, so a threshold from them would
    /// leave the visible top 10 out.
    #[pg_test]
    fn parallel_threshold_from_accepted_only() {
        Spi::run(
            "CREATE TABLE t (id int PRIMARY KEY, body text, note text, n int);
             INSERT INTO t SELECT g, CASE WHEN g % 7 = 0 AND g <= 140 THEN 'w1 w1 w1' ELSE 'w' || g % 100 || ' w' || g * 7 % 100 || ' w' || g * 13 % 100 END, NULL, g % 37
               FROM generate_series(1, 20000) g;
             ANALYZE t; SET maintenance_work_mem = '64MB';
             CREATE INDEX t_idx ON t USING bitbm25 (body, n) WITH (tokenizer = 'whitespace', target_segment_count = 8);
             ALTER TABLE t ENABLE ROW LEVEL SECURITY; CREATE POLICY seven ON t USING (id % 7 <> 0);
             CREATE ROLE bitbm25_parallel_reader; GRANT SELECT ON t TO bitbm25_parallel_reader;
             GRANT USAGE ON SCHEMA bitbm25 TO bitbm25_parallel_reader; SET ROLE bitbm25_parallel_reader",
        )
        .unwrap();
        let all = score_map("w1");
        assert!(all.keys().all(|id| id % 7 != 0));
        force_parallel(4);
        let q = "SELECT id, bitbm25.score(ctid) FROM t WHERE body ==> 'w1' ORDER BY bitbm25.score(ctid) DESC LIMIT 10";
        assert!(plan_of(q).contains("Parallel Custom Scan (bitbm25)"), "{}", plan_of(q));
        assert!(workers_launched(q) >= 1);
        for _ in 0..5 {
            same(q, How::Tied, &id_scores(q), &serial_id_scores(q), &all);
        }
    }

    /// The pending part built by its claimant from the leader's entries
    /// (`bitbm25.parallel_pending_bytes = 0`).
    #[pg_test]
    fn parallel_pending_from_entries() {
        t_with_pending();
        Spi::run("SET bitbm25.parallel_pending_bytes = 0").unwrap();
        force_parallel(4);
        for q in ["w1", "w2 OR w77", "w20 w40"] {
            let all = score_map(q);
            let unordered = format!("SELECT id, bitbm25.score(ctid) FROM t WHERE body ==> '{q}'");
            assert!(workers_launched(&unordered) >= 1);
            same(&unordered, How::Set, &id_scores(&unordered), &serial_id_scores(&unordered), &all);
            let ordered = format!("{unordered} ORDER BY bitbm25.score(ctid) DESC, id");
            same(&ordered, How::Ordered, &id_scores(&ordered), &serial_id_scores(&ordered), &all);
            assert!(all.keys().any(|&id| id > 20000), "{q} matches a pending row");
        }
    }

    /// A Gather rescanned with a new query text from an initplan parameter: its statistics are
    /// computed again (ReInitializeDSM).
    #[pg_test]
    fn parallel_rescan_new_text() {
        t_table();
        Spi::run(
            "CREATE TABLE qs (id int, q text); INSERT INTO qs VALUES (1, 'w1'), (2, 'w2 OR w3'), (3, 'w40');
             CREATE TABLE o (id int, qid int); INSERT INTO o VALUES (1, 1), (2, 2), (3, 3); ANALYZE qs, o",
        )
        .unwrap();
        force_parallel(4);
        let q = "SELECT o.id, (SELECT array_agg(s ORDER BY s) FROM (SELECT bitbm25.score(ctid) s FROM t WHERE body ==> (SELECT q FROM qs WHERE qs.id = o.qid)
                   ORDER BY s DESC LIMIT 5) x)::text FROM o ORDER BY o.id";
        assert!(plan_of(q).contains("Parallel Custom Scan (bitbm25)"), "{}", plan_of(q));
        assert_eq!(sorted(rows(q)), sorted(serial_rows(q)));
        let distinct: std::collections::HashSet<String> = rows(q).into_iter().collect();
        assert_eq!(distinct.len(), 3, "three texts, three answers");
    }

    /// A Gather Merge rescanned under a nested loop: the part counter and the threshold start
    /// over (ReInitializeDSM), the view stays.
    #[pg_test]
    fn parallel_rescan() {
        t_table();
        Spi::run("SET enable_material = off; SET enable_hashjoin = off; SET enable_mergejoin = off").unwrap();
        force_parallel(4);
        let q = "SELECT g, q.s FROM generate_series(1, 3) g, LATERAL (SELECT bitbm25.score(ctid) s FROM t WHERE body ==> 'w1' ORDER BY s DESC LIMIT g + 2) q";
        assert!(plan_of(q).contains("Parallel Custom Scan (bitbm25)"), "{}", plan_of(q));
        assert!(workers_launched(q) >= 1);
        assert_eq!(sorted(rows(q)), sorted(serial_rows(q)));
        assert_eq!(rows(q).len(), 3 + 4 + 5);
    }

    /// EXPLAIN ANALYZE of a parallel scan counts every participant's searches: an unordered scan
    /// with no score and no LIMIT reads every part once, as the serial one does.
    #[pg_test]
    fn parallel_counters() {
        t_with_pending();
        let q = "SELECT id FROM t WHERE body ==> 'w1'";
        Spi::run("SET max_parallel_workers_per_gather = 0").unwrap();
        let serial = scan_node(q);
        force_parallel(3);
        assert!(workers_launched(q) >= 1);
        let par = scan_node(q);
        assert_eq!(par["Parallel Aware"], serde_json::json!(true), "{par}");
        for label in ["Segments", "Rows Scored", "Pending Rows Searched"] {
            assert_eq!(par[label], serial[label], "{label}: {par} against {serial}");
        }
        assert!(par.get("Worker Engine Counters").is_none(), "{par}");
    }

    /// With no shared state (`TEST_NO_DSA`: as with no DSA area) the leader scans every part.
    #[pg_test]
    fn parallel_no_dsa() {
        t_with_pending();
        let all = score_map("w1");
        crate::scan::exec::TEST_NO_DSA.store(true, std::sync::atomic::Ordering::Relaxed);
        force_parallel(4);
        let unordered = "SELECT id, bitbm25.score(ctid) FROM t WHERE body ==> 'w1'";
        let ordered = "SELECT id, bitbm25.score(ctid) FROM t WHERE body ==> 'w1' ORDER BY bitbm25.score(ctid) DESC, id LIMIT 30";
        let got = (id_scores(unordered), id_scores(ordered));
        crate::scan::exec::TEST_NO_DSA.store(false, std::sync::atomic::Ordering::Relaxed);
        same(unordered, How::Set, &got.0, &serial_id_scores(unordered), &all);
        same(ordered, How::Ordered, &got.1, &serial_id_scores(ordered), &all);
    }

    /// A row-limited execution runs the parallel-aware scan with no DSM (18: PL/pgSQL's SELECT
    /// INTO, an SPI call with a count): it scans every part alone.
    #[pg_test]
    fn parallel_plan_without_dsm() {
        t_table();
        Spi::run(
            "CREATE FUNCTION top_scores() RETURNS real[] LANGUAGE plpgsql AS $$
               DECLARE r real[];
               BEGIN
                 SELECT array_agg(s ORDER BY s) INTO r FROM (SELECT bitbm25.score(ctid) s FROM t WHERE body ==> 'w1' ORDER BY s DESC LIMIT 10) x;
                 RETURN r;
               END $$",
        )
        .unwrap();
        force_parallel(4);
        let top = "SELECT id, bitbm25.score(ctid) s FROM t WHERE body ==> 'w1' ORDER BY s DESC LIMIT 10";
        assert!(plan_of(top).contains("Parallel Custom Scan (bitbm25)"), "{}", plan_of(top));
        assert!(workers_launched(top) >= 1);
        assert_eq!(rows("SELECT top_scores()"), serial_rows("SELECT top_scores()"));
        let five = |c: &pgrx::spi::SpiClient| c.select(top, Some(5), &[]).unwrap().map(|r| r.get::<f32>(2).unwrap().unwrap().to_bits()).collect::<Vec<_>>();
        let got = Spi::connect(|c| five(&c));
        Spi::run("SET max_parallel_workers_per_gather = 0").unwrap();
        let want = Spi::connect(|c| five(&c));
        assert_eq!(got, want);
        assert_eq!(got.len(), 5);
    }

    // ---- Task B4: parallel matcher scans ----

    /// A matcher scan (an OR with an uncovered column) in parallel: Postgres's parallel heap scan
    /// deals the heap's blocks out, each batch scored with the leader's statistics; rows and score
    /// bits equal the serial plan's, with and without the leader, and through a row-limited
    /// execution (no DSM: a serial heap scan).
    #[pg_test]
    fn parallel_matcher_equals_serial() {
        t_with_pending();
        let q = "SELECT id, bitbm25.score(ctid) FROM t WHERE body ==> 'w1' OR note = 'x'";
        let want = serial_id_scores(q);
        let all: std::collections::HashMap<i32, u32> = want.iter().copied().collect();
        assert!(want.len() > 400 && all.keys().any(|&id| id > 20000), "matches over every block and the pending rows: {}", want.len());
        force_parallel(3);
        let plan = plan_of(q);
        assert!(plan.contains("Parallel Custom Scan (bitbm25)") && plan.contains("Mode: matcher"), "{plan}");
        assert!(workers_launched(q) >= 1);
        for lead in ["on", "off"] {
            Spi::run(&format!("SET parallel_leader_participation = {lead}")).unwrap();
            same(&format!("{q} (leader {lead})"), How::Set, &id_scores(q), &want, &all);
        }
        Spi::run("SET parallel_leader_participation = on").unwrap();
        let top = format!("{q} ORDER BY bitbm25.score(ctid) DESC, id LIMIT 20");
        assert!(plan_of(&top).contains("Mode: matcher"), "{}", plan_of(&top));
        same(&top, How::Ordered, &id_scores(&top), &serial_id_scores(&top), &all);
        let five = |c: &pgrx::spi::SpiClient| c.select(q, Some(5), &[]).unwrap().map(|r| (r.get::<i32>(1).unwrap().unwrap(), r.get::<f32>(2).unwrap().unwrap().to_bits())).collect::<Vec<_>>();
        let got = Spi::connect(|c| five(&c));
        same(&format!("{q} (5 rows, no DSM)"), How::Any, &got, &want[..5], &all);
    }

    /// The matcher with no shared state scans the whole heap in the leader; rescanned with a new
    /// query text, its statistics are computed again.
    #[pg_test]
    fn parallel_matcher_no_dsa_and_rescan() {
        t_table();
        let q = "SELECT id, bitbm25.score(ctid) FROM t WHERE body ==> 'w2' OR note = 'x'";
        let want = serial_id_scores(q);
        let all: std::collections::HashMap<i32, u32> = want.iter().copied().collect();
        crate::scan::exec::TEST_NO_DSA.store(true, std::sync::atomic::Ordering::Relaxed);
        force_parallel(4);
        let plan = plan_of(q);
        assert!(plan.contains("Parallel Custom Scan (bitbm25)") && plan.contains("Mode: matcher"), "{plan}");
        let got = id_scores(q);
        crate::scan::exec::TEST_NO_DSA.store(false, std::sync::atomic::Ordering::Relaxed);
        same(q, How::Set, &got, &want, &all);
        // (o scanned by the leader alone, so the Gather is the subquery's, run once per row of o;
        // OFFSET 0 keeps the scores' subquery from being pulled up into the aggregate's level,
        // where B2 offers a scored scan no partial path)
        Spi::run(
            "CREATE TABLE qs (id int, q text); INSERT INTO qs VALUES (1, 'w1'), (2, 'w2 OR w3'), (3, 'w40');
             CREATE TABLE o (id int, qid int) WITH (parallel_workers = 0); INSERT INTO o VALUES (1, 1), (2, 2), (3, 3); ANALYZE qs, o",
        )
        .unwrap();
        let r = "SELECT o.id, (SELECT array_agg(s ORDER BY s) FROM (SELECT bitbm25.score(ctid) s FROM t WHERE body ==> (SELECT q FROM qs WHERE qs.id = o.qid) OR note = 'x' OFFSET 0) x)::text
                 FROM o ORDER BY o.id";
        let plan = plan_of(r);
        assert!(plan.contains("Parallel Custom Scan (bitbm25)") && plan.contains("Mode: matcher"), "{plan}");
        assert_eq!(rows(r), serial_rows(r));
        let distinct: std::collections::HashSet<String> = rows(r).into_iter().collect();
        assert_eq!(distinct.len(), 3, "three texts, three answers");
    }

    /// A matcher's participants build each heap row's index values: an index expression that
    /// isn't parallel safe keeps it serial (as Postgres's own parallel index build checks), and
    /// one marked safe lets it run in parallel.
    #[pg_test]
    fn parallel_matcher_unsafe_index_expression() {
        Spi::run(
            "CREATE FUNCTION tag(x int) RETURNS text IMMUTABLE LANGUAGE plpgsql AS $$ BEGIN RETURN 'w' || x % 100; END $$;
             CREATE TABLE u (id int PRIMARY KEY, body text, note text, n int);
             INSERT INTO u SELECT g, 'w' || g % 100 || ' w' || g * 7 % 100, CASE WHEN g % 50 = 0 THEN 'x' END, g FROM generate_series(1, 20000) g;
             ANALYZE u;
             CREATE INDEX u_idx ON u USING bitbm25 (body, (tag(n))) WITH (tokenizer = 'whitespace')",
        )
        .unwrap();
        let q = "SELECT id, bitbm25.score(ctid) FROM u WHERE body ==> 'w1' OR note = 'x'";
        let want = serial_id_scores(q);
        let all: std::collections::HashMap<i32, u32> = want.iter().copied().collect();
        force_parallel(4);
        let plan = plan_of(q);
        assert!(plan.contains("Mode: matcher") && !plan.contains("Parallel") && !plan.contains("Gather"), "{plan}");
        same(q, How::Set, &id_scores(q), &want, &all);
        Spi::run("ALTER FUNCTION tag(int) PARALLEL SAFE").unwrap();
        let plan = plan_of(q);
        assert!(plan.contains("Parallel Custom Scan (bitbm25)") && plan.contains("Mode: matcher"), "{plan}");
        same(q, How::Set, &id_scores(q), &want, &all);
    }

    /// (startup, total, rows) of `sql`'s first plan node whose line holds `node`.
    fn node_cost_rows(sql: &str, node: &str) -> (f64, f64, f64) {
        let plan: Vec<String> = Spi::connect(|c| c.select(&format!("EXPLAIN {sql}"), None, &[]).unwrap().map(|r| r.get::<String>(1).unwrap().unwrap()).collect());
        let l = plan.iter().find(|l| l.contains(node)).unwrap_or_else(|| panic!("no {node}: {plan:?}"));
        let c = &l[l.find("cost=").unwrap() + 5..];
        let (a, b) = c.split(' ').next().unwrap().split_once("..").unwrap();
        let rows = c[c.find("rows=").unwrap() + 5..].split(' ').next().unwrap();
        (a.parse().unwrap(), b.parse().unwrap(), rows.parse().unwrap())
    }

    /// M-5, Y's partial site (`partial_row_scan`): a participant of an ordered top k fetches the k
    /// rows' heap whole (the rows a Gather Merge returns come from any participant, and each
    /// fetches its own), so the Limit's share of the participant's run (k over the relation's rows
    /// of it, a Limit's) is the serial scan's: its heap, and its tuples' CPU divided among the
    /// participants.
    #[pg_test]
    fn partial_top_k_heap_is_whole() {
        t_table();
        Spi::run("SET enable_sort = off").unwrap();
        let q = "SELECT id FROM t WHERE body ==> 'w1' ORDER BY bitbm25.score(ctid) DESC LIMIT 10";
        let (s, t, rows) = node_cost_rows(q, "Custom Scan (bitbm25)");
        let serial = (t - s) * 10.0 / rows;
        force_parallel(4);
        let (ps, pt, _) = node_cost_rows(q, "Parallel Custom Scan (bitbm25)");
        let partial = (pt - ps) * 10.0 / rows;
        // the serial share holds its ten tuples' CPU (0.1), the participant's a fraction of it
        assert!(partial <= serial && partial >= serial - 0.1, "the Limit's share: a participant's {partial}, the serial scan's {serial}");
    }

    /// M-4: decision 25's option C takes out exactly the unordered scans, the serial one and the
    /// partial one, for a generic top k: off, the paths offered are on's and those two, each at the
    /// same costs (the baseline: what the planner offered before the switch existed); on, the
    /// ordered serial and partial scans remain.
    #[pg_test]
    fn generic_order_pushdown_takes_only_the_unordered_scans() {
        t_table();
        force_parallel(4);
        let paths = |on: bool| -> Vec<(String, f64, f64)> {
            Spi::run(&format!(
                "SET plan_cache_mode = force_generic_plan; SET bitbm25.enable_generic_order_pushdown = {};
                 PREPARE g(text) AS SELECT id FROM t WHERE body ==> $1 ORDER BY bitbm25.score(ctid) DESC LIMIT 10",
                if on { "on" } else { "off" }
            ))
            .unwrap();
            crate::scan::plan::LAST_PATH_COSTS.with(|p| p.borrow_mut().clear());
            plan_of("EXECUTE g('w1')");
            Spi::run("DEALLOCATE g").unwrap();
            let mut v = crate::scan::plan::LAST_PATH_COSTS.with(|p| p.borrow().clone());
            v.sort_by(|a, b| a.partial_cmp(b).unwrap());
            v
        };
        let (on, off) = (paths(true), paths(false));
        assert!(on.iter().any(|p| p.0 == "bitbm25 Row ordered") && on.iter().any(|p| p.0 == "bitbm25 Row ordered partial"), "{on:?}");
        let mut taken = off.clone();
        for p in &on {
            let i = taken.iter().position(|q| q == p).unwrap_or_else(|| panic!("{p:?} is offered on, not off: on {on:?}, off {off:?}"));
            taken.remove(i);
        }
        assert_eq!(taken.iter().map(|p| p.0.as_str()).collect::<Vec<_>>(), ["bitbm25 Row", "bitbm25 Row partial"], "off {off:?}, on {on:?}");
    }

    // ---- Task 4: the parallel claim contract with complete accounting (C2) ----

    /// C2's settings: two workers, no costs, any number of matches; the leader not participating,
    /// so the workers claim the parts (a participating leader claims them all before a worker
    /// has started, at these sizes).
    fn c2_settings() {
        force_parallel(2);
        Spi::run("SET parallel_leader_participation = off").unwrap();
    }

    /// p(id, body): 6,000 rows of w0–w99 and "common" (three of them "rare") in at least three
    /// flushed segments; then, with reuse on, pending batches of 400, 100 and 50 rows (batch k's
    /// words v<k>, its first row "rare"), each read as it lands: the leader's parts [400, 100, 50].
    fn p_table(t: &str) {
        Spi::run(&format!(
            "CREATE TABLE {t} (id int PRIMARY KEY, body text, note text);
             INSERT INTO {t} SELECT g, 'w' || g % 100 || ' common' || CASE WHEN g % 2000 = 7 THEN ' rare' ELSE '' END, CASE WHEN g % 50 = 0 THEN 'x' END FROM generate_series(1, 6000) g;
             ANALYZE {t}; SET maintenance_work_mem = '64MB';
             CREATE INDEX {t}_idx ON {t} USING bitbm25 (body) WITH (tokenizer = 'whitespace', target_segment_count = 3, max_mutable_segment_size = 67108864)"
        ))
        .unwrap();
        assert!(crate::testing::manifest_of(&format!("{t}_idx")).segments.len() >= 3);
        Spi::run("SET bitbm25.enable_pending_reuse = on").unwrap();
        let mut from = 10_001;
        for (k, n) in [400, 100, 50].into_iter().enumerate() {
            Spi::run(&format!(
                "INSERT INTO {t} SELECT g, 'v{} common w' || g % 100 || CASE WHEN g = {from} THEN ' rare' ELSE '' END, NULL FROM generate_series({from}, {}) g",
                k + 1,
                from + n - 1
            ))
            .unwrap();
            from += n;
            Spi::run(&format!("SELECT count(*) FROM {t} WHERE body ==> 'v1'")).unwrap();
        }
        Spi::run(&format!("ANALYZE {t}")).unwrap();
        assert_eq!(pending_parts(&format!("{t}_idx")), [400, 100, 50]);
    }

    /// This backend's pending parts' rows (`test_pending_parts`).
    fn pending_parts(index: &str) -> Vec<i64> {
        Spi::connect(|c| c.select(&format!("SELECT rows FROM bitbm25.test_pending_parts('{index}'::regclass)"), None, &[]).unwrap().map(|r| r.get::<i64>(1).unwrap().unwrap()).collect())
    }

    /// Kind 1's frame of this backend's parts: 4 + Σ (36 + cached length).
    fn framed(index: &str) -> i64 {
        4 + Spi::get_one::<i64>(&format!("SELECT sum(36 + cached_len)::int8 FROM bitbm25.test_pending_parts('{index}'::regclass)")).unwrap().unwrap_or(0)
    }

    /// `EXPLAIN (ANALYZE, VERBOSE, FORMAT JSON)`'s plan of `sql`.
    fn analyzed(sql: &str) -> serde_json::Value {
        Spi::get_one::<pgrx::Json>(&format!("EXPLAIN (ANALYZE, VERBOSE, FORMAT JSON) {sql}")).unwrap().unwrap().0[0]["Plan"].clone()
    }

    /// C2's topology of `sql`, run once a worker launched (`with_worker`): a Gather or Gather Merge
    /// that launched a worker over the parallel bitbm25 scan, whose accounting is complete, with
    /// `claims` pending claims when given, and, when the leader doesn't participate, a worker that
    /// returned rows (an actual partial scan). The scan node.
    fn topology(sql: &str, claims: Option<i64>) -> serde_json::Value {
        let plan = with_worker(|| analyzed(sql));
        fn gather(n: &serde_json::Value) -> Option<serde_json::Value> {
            if matches!(n["Node Type"].as_str(), Some("Gather" | "Gather Merge")) {
                return Some(n.clone());
            }
            n.get("Plans")?.as_array()?.iter().find_map(gather)
        }
        fn scan(n: &serde_json::Value) -> Option<serde_json::Value> {
            if n.get("Custom Plan Provider").and_then(|p| p.as_str()).is_some_and(|p| p.starts_with("bitbm25")) {
                return Some(n.clone());
            }
            n.get("Plans")?.as_array()?.iter().find_map(scan)
        }
        let g = gather(&plan).unwrap_or_else(|| panic!("{sql}: no Gather: {plan}"));
        assert!(g["Workers Launched"].as_i64().is_some_and(|w| w >= 1), "{sql}: no worker launched: {g}");
        let n = scan(&g).unwrap_or_else(|| panic!("{sql}: no bitbm25 scan under the Gather: {plan}"));
        assert_eq!(n["Parallel Aware"], serde_json::json!(true), "{sql}: {n}");
        assert_eq!(n["Pending Accounting"], serde_json::json!("complete"), "{sql}: {n}");
        if let Some(c) = claims {
            assert_eq!(n["Pending Claims"], serde_json::json!(c), "{sql}: {n}");
        }
        if Spi::get_one::<String>("SHOW parallel_leader_participation").unwrap().as_deref() == Some("off") {
            let workers = n["Workers"].as_array().cloned().unwrap_or_default();
            assert!(workers.iter().any(|w| w["Actual Rows"].as_f64().is_some_and(|r| r > 0.0)), "{sql}: no worker returned a row: {n}");
        }
        n
    }

    fn kind() -> u32 {
        crate::scan::exec::parallel::LAST_KIND.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Parallel answers equal the serial plan's and the exactness reference holds.
    fn exact(t: &str, sql: &str, how: How) {
        let got = id_scores(sql);
        let want = serial_id_scores(sql);
        let all: std::collections::HashMap<i32, u32> = want.iter().copied().collect();
        same(sql, how, &got, &want, &all);
        crate::test_helpers::reference_ok(&format!("{t}_idx"), &["common", "rare", "v1 OR v2 OR v3", "w7 OR v3"]);
    }

    /// Kind 1, every shipped part claimed once: ordered (top 10 over fewer matches) and unordered
    /// scans exact; "Pending Built" 0 and "Pending Prepared" 0 (the leader's parts were prepared
    /// by `p_table`'s reads; the workers' come in the frame), "Pending Claims" the parts', with
    /// the leader participating or not.
    #[pg_test]
    fn parallel_parts_disjoint_terms() {
        p_table("p");
        c2_settings();
        let ordered = "SELECT id, bitbm25.score(ctid) FROM p WHERE body ==> 'rare' ORDER BY bitbm25.score(ctid) DESC, id LIMIT 10";
        let unordered = "SELECT id, bitbm25.score(ctid) FROM p WHERE body ==> 'v1 OR v2 OR v3 OR rare'";
        for leader in ["off", "on"] {
            Spi::run(&format!("SET parallel_leader_participation = {leader}")).unwrap();
            for (sql, how) in [(ordered, How::Ordered), (unordered, How::Set)] {
                let n = topology(sql, Some(3));
                assert_eq!(kind(), 1, "leader {leader}: {sql}");
                assert_eq!(n["Pending Built"], serde_json::json!(0), "leader {leader}: {n}");
                assert_eq!(n["Pending Prepared"], serde_json::json!(0), "leader {leader}: the parts were prepared already: {n}");
                exact("p", sql, how);
            }
        }
        assert_eq!(id_scores(ordered).len(), 6, "every rare row, fewer than the limit");
    }

    /// The pending peak combines by max, never summed: a leader's and its workers' counters
    /// (`add_counters`, every other count summed), and one participant's preparations across
    /// executions (`Counting::prepared_since` after two compactions, each with a peak of its own).
    #[pg_test]
    fn pending_peaks_combine_by_max() {
        use crate::scan::exec::{Counting, HostCounters};
        let a = HostCounters { pending_peak: 5, pending_rewritten: 1, pending_claims: 2, ..Default::default() };
        let b = HostCounters { pending_peak: 7, pending_rewritten: 2, pending_claims: 3, ..Default::default() };
        let c = crate::scan::exec::parallel::add_counters(a, &b);
        assert_eq!((c.pending_peak, c.pending_rewritten, c.pending_claims), (7, 3, 5), "the peaks' max, the counts' sum");
        Spi::run("SET bitbm25.enable_pending_reuse = on; CREATE TABLE pk (id int, body text); CREATE INDEX pk_idx ON pk USING bitbm25 (body) WITH (tokenizer = 'whitespace', max_mutable_segment_size = 67108864)").unwrap();
        let batch = |from: i32, n: i32| Spi::run(&format!("INSERT INTO pk SELECT g, 'c w' || g % 10 FROM generate_series({from}, {}) g", from + n - 1)).unwrap();
        let read = || Spi::run("SELECT count(*) FROM pk WHERE body ==> 'c'").unwrap();
        batch(1, 50);
        read();
        let counting = Counting::default();
        let mut peaks = Vec::new();
        // [50] and 50 more compact into [100]; [100] and 100 more into [200]
        for (from, n) in [(51, 50), (101, 100)] {
            batch(from, n);
            let m = crate::view::prepared_mark();
            read();
            peaks.push(crate::view::prepared_since(m).2);
            counting.prepared_since(m);
        }
        assert_eq!(pending_parts("pk_idx"), [200]);
        assert!(peaks.iter().all(|&p| p > 0) && peaks[1] > peaks[0], "two compactions, each with its peak: {peaks:?}");
        assert_eq!(counting.read().pending_peak, peaks[1], "the larger peak, not their sum: {peaks:?}");
    }

    /// A count over the parallel row scan (no bitbm25 count node): a part searched twice or missed
    /// would change it.
    #[pg_test]
    fn parallel_parts_duplicate_sensitive_count() {
        p_table("p");
        c2_settings();
        let sql = "SELECT count(*) FROM (SELECT id FROM p WHERE body ==> 'common' OFFSET 0) s";
        let plan = plan_of(sql);
        assert!(!plan.contains("bitbm25 count") && plan.contains("Parallel Custom Scan (bitbm25)"), "{plan}");
        topology(sql, Some(3));
        let count: i64 = Spi::get_one(sql).unwrap().unwrap();
        assert_eq!(count, 6550);
        assert_eq!(serial_rows(sql), vec!["(6550)".to_string()]);
    }

    /// A rescoring scan (a scoring option: every participant reads every part) exact to the bit,
    /// with the parts shipped (kind 1) and as the leader's range (kind 2).
    #[pg_test]
    fn parallel_parts_rescoring() {
        p_table("p");
        c2_settings();
        let sql = "SELECT id, bitbm25.score(ctid, dense_ratio => NULL, k1 => 2) FROM p WHERE body ==> 'rare OR v2 OR w3'";
        for (cap, want) in [("256MB", 1), ("0", 2)] {
            Spi::run(&format!("SET bitbm25.parallel_pending_bytes = '{cap}'")).unwrap();
            let n = topology(sql, None);
            assert_eq!(kind(), want, "cap {cap}");
            if want == 2 {
                assert!(n["Pending Built"].as_i64().is_some_and(|b| (1..=3).contains(&b)), "{n}");
            }
            exact("p", sql, How::Set);
        }
    }

    /// A matcher that doesn't rescore searches heap batches: no part opened, nothing shipped
    /// (kind 0), no claim, no build; exact.
    #[pg_test]
    fn parallel_matcher_without_rescoring() {
        p_table("p");
        c2_settings();
        let sql = "SELECT id, bitbm25.score(ctid) FROM p WHERE body ==> 'rare' OR note = 'x'";
        assert!(plan_of(sql).contains("Mode: matcher"), "{}", plan_of(sql));
        let n = topology(sql, Some(0));
        assert_eq!(kind(), 0);
        assert_eq!(n["Pending Built"], serde_json::json!(0), "{n}");
        let (got, want) = (id_scores(sql), serial_id_scores(sql));
        let all = want.iter().copied().collect();
        same(sql, How::Set, &got, &want, &all);
    }

    /// No pending rows: kind 0, no claim, exact.
    #[pg_test]
    fn parallel_empty_list() {
        p_table("p");
        crate::test_helpers::flush_all("p_idx");
        c2_settings();
        let sql = "SELECT id, bitbm25.score(ctid) FROM p WHERE body ==> 'v1 OR rare'";
        topology(sql, Some(0));
        assert_eq!(kind(), 0);
        exact("p", sql, How::Set);
    }

    /// Twin tables p and q, each with parts [400, 100, 50] and 50 more rows landed unread: the
    /// next reader compacts as it prepares ([400, 200]).
    fn twins_with_compaction() {
        for t in ["p", "q"] {
            p_table(t);
            Spi::run(&format!("INSERT INTO {t} SELECT g, 'v4 common w' || g % 100, NULL FROM generate_series(20001, 20050) g")).unwrap();
        }
    }

    /// "Pending Peak" of a node (0 when absent).
    fn peak(n: &serde_json::Value) -> i64 {
        n["Pending Peak"].as_i64().unwrap_or_else(|| panic!("no Pending Peak: {n}"))
    }

    /// A nested-loop rescan of the Gather: counts add across executions, "Pending Peak" is the
    /// largest single execution's (q's, measured apart from a twin state), and the answer exact.
    #[pg_test]
    fn parallel_parts_rescan() {
        twins_with_compaction();
        Spi::run("SET enable_material = off; SET enable_hashjoin = off; SET enable_mergejoin = off").unwrap();
        c2_settings();
        let once = topology("SELECT id, bitbm25.score(ctid) FROM q WHERE body ==> 'rare OR v4' ORDER BY bitbm25.score(ctid) DESC, id LIMIT 100", None);
        assert_eq!(pending_parts("q_idx"), [400, 200], "q compacted as it prepared");
        let single = peak(&once);
        assert!(single > 0, "{once}");
        let sql = "SELECT g, x.id FROM generate_series(1, 3) g, LATERAL (SELECT id FROM p WHERE body ==> 'rare OR v4' ORDER BY bitbm25.score(ctid) DESC, id LIMIT g + 50) x";
        assert!(plan_of(sql).contains("Parallel Custom Scan (bitbm25)"), "{}", plan_of(sql));
        let n = topology(sql, None);
        assert_eq!(peak(&n), single, "the largest execution's peak, not a sum: {n}");
        // each execution claims each of the two parts once
        assert_eq!(n["Pending Claims"], serde_json::json!(6), "{n}");
        assert_eq!(sorted(rows(sql)), sorted(serial_rows(sql)));
        assert_eq!(rows(sql).len(), 51 + 52 + 53);
    }

    /// An aggregate reader's rescan (a count over the Gather, per outer row): the same checks.
    #[pg_test]
    fn parallel_aggregate_rescan() {
        twins_with_compaction();
        Spi::run("SET enable_material = off; SET enable_hashjoin = off; SET enable_mergejoin = off").unwrap();
        c2_settings();
        let once = topology("SELECT count(*) FROM (SELECT id FROM q WHERE body ==> 'common' OFFSET 0) s", None);
        let single = peak(&once);
        assert!(single > 0, "{once}");
        let sql = "SELECT g, x.c FROM generate_series(1, 3) g, LATERAL (SELECT count(*) + 0 * g AS c FROM (SELECT id FROM p WHERE body ==> 'common' OFFSET 0) s) x";
        assert!(plan_of(sql).contains("Parallel Custom Scan (bitbm25)"), "{}", plan_of(sql));
        let n = topology(sql, None);
        assert_eq!(peak(&n), single, "{n}");
        assert_eq!(n["Pending Claims"], serde_json::json!(6), "{n}");
        assert_eq!(rows(sql), ["(1,6600)", "(2,6600)", "(3,6600)"]);
        assert_eq!(rows(sql), serial_rows(sql));
    }

    /// The cap at the frame's size − 1 ships the range (kind 2: at most one build per
    /// participant) and at the frame's size the parts (kind 1: no build), with the leader
    /// participating or not; exact each time.
    #[pg_test]
    fn parallel_rescoring_across_cap() {
        p_table("p");
        c2_settings();
        let sql = "SELECT id, bitbm25.score(ctid, dense_ratio => NULL, k1 => 2) FROM p WHERE body ==> 'rare OR v3 OR w9'";
        let f = framed("p_idx");
        for leader in ["on", "off"] {
            Spi::run(&format!("SET parallel_leader_participation = {leader}")).unwrap();
            Spi::run(&format!("SET bitbm25.parallel_pending_bytes = {}", f - 1)).unwrap();
            let n = topology(sql, None);
            assert_eq!(kind(), 2, "leader {leader}: {f} - 1");
            let participants = 1 + n["Workers"].as_array().map_or(0, Vec::len) as i64;
            assert!(n["Pending Built"].as_i64().is_some_and(|b| b >= 1 && b <= participants), "leader {leader}: {n}");
            exact("p", sql, How::Set);
            Spi::run(&format!("SET bitbm25.parallel_pending_bytes = {f}")).unwrap();
            let n = topology(sql, None);
            assert_eq!(kind(), 1, "leader {leader}: {f}");
            assert_eq!(n["Pending Built"], serde_json::json!(0), "leader {leader}: {n}");
            exact("p", sql, How::Set);
        }
    }

    /// A LIMIT stops the leader while its workers hold their reports (`test_hold_worker_report`):
    /// its shutdown snapshots "incomplete" before releasing them, and the statement returns.
    /// The leader participates: it returns the LIMIT's row itself (a worker's tuples reach the
    /// leader only once the worker detaches its queue, after its report). Positive control:
    /// without the hold and the LIMIT, "complete".
    #[pg_test]
    fn parallel_limit_incomplete() {
        p_table("p");
        c2_settings();
        Spi::run("SET parallel_leader_participation = on; SELECT bitbm25.test_hold_worker_report(true)").unwrap();
        let plan = with_worker(|| analyzed("SELECT id FROM p WHERE body ==> 'common' LIMIT 1"));
        Spi::run("SELECT bitbm25.test_hold_worker_report(false)").unwrap();
        let text = plan.to_string();
        assert!(text.contains("\"Workers Launched\":1") || text.contains("\"Workers Launched\":2"), "{plan}");
        assert!(text.contains("\"Pending Accounting\":\"incomplete\""), "{plan}");
        Spi::run("SET parallel_leader_participation = off").unwrap();
        topology("SELECT id FROM p WHERE body ==> 'common'", Some(3));
    }

    /// I30: the data-dependent pending counters print under the engine counters' decision: an
    /// owner sees them; a role a row-level security policy restricts sees none (its engine
    /// counters hidden too: the positive control), also through a partitioned table. Each plan
    /// is C2's parallel topology (the restricted role's claims unread: they're hidden).
    #[pg_test]
    fn pending_counters_respect_rls() {
        p_table("p");
        Spi::run(
            "CREATE TABLE pp (id int, grp int, body text) PARTITION BY LIST (grp);
             CREATE TABLE pp0 PARTITION OF pp FOR VALUES IN (0); CREATE TABLE pp1 PARTITION OF pp FOR VALUES IN (1);
             INSERT INTO pp SELECT g, g % 2, 'w' || g % 10 || ' common' FROM generate_series(1, 6000) g;
             ANALYZE pp; SET maintenance_work_mem = '64MB';
             CREATE INDEX pp_idx ON pp USING bitbm25 (body) WITH (tokenizer = 'whitespace', target_segment_count = 3, max_mutable_segment_size = 67108864);
             INSERT INTO pp SELECT g, g % 2, 'v1 common' FROM generate_series(10001, 10100) g;
             ANALYZE pp;
             CREATE ROLE bitbm25_rls; GRANT SELECT ON p, pp TO bitbm25_rls; GRANT USAGE ON SCHEMA bitbm25 TO bitbm25_rls;
             CREATE POLICY even ON p USING (id % 2 = 0); CREATE POLICY even ON pp USING (id % 2 = 0)",
        )
        .unwrap();
        c2_settings();
        let gated = ["Pending Built", "Pending Bytes", "Pending Peak", "Pending Rewritten", "Pending Claims"];
        let nodes = |plan: &serde_json::Value| -> Vec<serde_json::Value> {
            fn walk(n: &serde_json::Value, out: &mut Vec<serde_json::Value>) {
                if n.get("Custom Plan Provider").and_then(|p| p.as_str()).is_some_and(|p| p.starts_with("bitbm25")) {
                    out.push(n.clone());
                }
                for c in n.get("Plans").and_then(|p| p.as_array()).into_iter().flatten() {
                    walk(c, out);
                }
            }
            let mut out = Vec::new();
            walk(plan, &mut out);
            assert!(!out.is_empty(), "no bitbm25 scan: {plan}");
            out
        };
        for (sql, claims) in [("SELECT id FROM p WHERE body ==> 'v1 OR rare'", Some(3)), ("SELECT id FROM pp WHERE body ==> 'v1'", None)] {
            topology(sql, claims);
            for n in nodes(&analyzed(sql)) {
                for g in gated {
                    assert!(n[g].is_i64(), "the owner sees {g}: {n}");
                }
                assert!(n.get("Engine Counters").is_none(), "{n}");
            }
            Spi::run("ALTER TABLE p ENABLE ROW LEVEL SECURITY; ALTER TABLE pp ENABLE ROW LEVEL SECURITY; SET ROLE bitbm25_rls").unwrap();
            topology(sql, None);
            let plan = analyzed(sql);
            Spi::run("RESET ROLE; ALTER TABLE p DISABLE ROW LEVEL SECURITY; ALTER TABLE pp DISABLE ROW LEVEL SECURITY").unwrap();
            for n in nodes(&plan) {
                for g in gated {
                    assert!(n.get(g).is_none(), "{sql}: a restricted role sees no {g}: {n}");
                }
                assert_eq!(n["Engine Counters"], serde_json::json!("hidden (row-level security)"), "{sql}: positive control: {n}");
                assert!(n["Pending Prepared"].is_i64() && n["Heap Fetches"].is_i64(), "{sql}: {n}");
            }
        }
    }

    /// Parts across the ordinal wrap, shipped and claimed: exact.
    #[pg_test]
    fn parallel_parts_across_wrap() {
        Spi::run(
            "CREATE TABLE p (id int PRIMARY KEY, body text, note text);
             INSERT INTO p SELECT g, 'w' || g % 100 || ' common' || CASE WHEN g % 2000 = 7 THEN ' rare' ELSE '' END, NULL FROM generate_series(1, 6000) g;
             ANALYZE p; SET maintenance_work_mem = '64MB';
             CREATE INDEX p_idx ON p USING bitbm25 (body) WITH (tokenizer = 'whitespace', target_segment_count = 3, max_mutable_segment_size = 67108864, pending_analyzed = false);
             INSERT INTO p VALUES (9000, 'seed common', NULL)",
        )
        .unwrap();
        crate::test_helpers::flush_all("p_idx");
        Spi::run(&format!("SELECT bitbm25.test_set_pending_ordinal('p_idx'::regclass, {})", u32::MAX - 2)).unwrap();
        Spi::run("SET bitbm25.enable_pending_reuse = on").unwrap();
        let mut from = 10_001;
        for (k, n) in [160, 40, 20].into_iter().enumerate() {
            Spi::run(&format!(
                "INSERT INTO p SELECT g, 'v{} common w' || g % 100 || ' ' || repeat('pad' || g % 13 || ' ', 40) || CASE WHEN g = {from} THEN ' rare' ELSE '' END, NULL FROM generate_series({from}, {}) g",
                k + 1,
                from + n - 1
            ))
            .unwrap();
            from += n;
            Spi::run("SELECT count(*) FROM p WHERE body ==> 'v1'").unwrap();
        }
        Spi::run("ANALYZE p").unwrap();
        let m = crate::testing::meta_of("p_idx").pending;
        assert!(m.tail.ordinal < m.head.ordinal, "the ordinals wrapped: {m:?}");
        assert_eq!(pending_parts("p_idx"), [160, 40, 20]);
        c2_settings();
        let sql = "SELECT id, bitbm25.score(ctid) FROM p WHERE body ==> 'v1 OR v2 OR v3 OR rare'";
        topology(sql, Some(3));
        assert_eq!(kind(), 1);
        exact("p", sql, How::Set);
    }
}
