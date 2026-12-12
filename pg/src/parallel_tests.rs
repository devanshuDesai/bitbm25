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

    /// The workers `sql`'s Gather (or Gather Merge) launched, run under EXPLAIN ANALYZE.
    fn workers_launched(sql: &str) -> i64 {
        fn find(n: &serde_json::Value) -> Option<i64> {
            n.get("Workers Launched").and_then(|w| w.as_i64()).or_else(|| n.get("Plans")?.as_array()?.iter().find_map(find))
        }
        let plan = Spi::get_one::<pgrx::Json>(&format!("EXPLAIN (ANALYZE, FORMAT JSON) {sql}")).unwrap().unwrap().0;
        find(&plan[0]["Plan"]).unwrap_or(0)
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
}
