//! Tests of the planner hook (Task 17).

#[pgrx::pg_schema]
mod tests {
    use pgrx::prelude::*;

    fn setup() {
        Spi::run("CREATE TABLE t (id int, body text, published bool); INSERT INTO t SELECT g, 'apple ' || g, g % 2 = 0 FROM generate_series(1, 10) g;").unwrap();
    }

    fn plan(sql: &str) -> String {
        Spi::get_one::<pgrx::Json>(&format!("EXPLAIN (FORMAT JSON) {sql}")).unwrap().unwrap().0.to_string()
    }

    #[pg_test]
    fn custom_scan_chosen() {
        setup();
        Spi::run("CREATE INDEX t_idx ON t USING bitbm25 (body); SET enable_seqscan = on").unwrap();
        let p = plan("SELECT * FROM t WHERE body ==> 'apple'");
        assert!(p.contains("\"Custom Plan Provider\":\"bitbm25\""), "{p}");
        assert!(p.contains("t_idx"), "EXPLAIN names the index: {p}");
    }

    #[pg_test]
    fn ordered_path_has_no_sort() {
        setup();
        Spi::run("CREATE INDEX t_idx ON t USING bitbm25 (body)").unwrap();
        let p = plan("SELECT id FROM t WHERE body ==> 'apple' ORDER BY bitbm25.score(ctid) DESC LIMIT 10");
        assert!(p.contains("bitbm25") && !p.contains("\"Node Type\":\"Sort\""), "{p}");
    }

    #[pg_test]
    fn partial_index() {
        setup();
        Spi::run("CREATE INDEX t_pub ON t USING bitbm25 (body) WHERE published").unwrap();
        assert!(plan("SELECT * FROM t WHERE published AND body ==> 'apple'").contains("t_pub"));
    }

    #[pg_test(error = "==> on t.body needs a bitbm25 index on that column")]
    fn partial_index_not_implied() {
        setup();
        Spi::run("CREATE INDEX t_pub ON t USING bitbm25 (body) WHERE published").unwrap();
        plan("SELECT * FROM t WHERE body ==> 'apple'");
    }

    #[pg_test(error = "==> on t.body needs a bitbm25 index on that column")]
    fn no_index() {
        setup();
        plan("SELECT * FROM t WHERE body ==> 'apple'");
    }

    #[pg_test]
    fn two_indexes_same_settings() {
        setup();
        Spi::run("CREATE INDEX t_a ON t USING bitbm25 (body); CREATE INDEX t_b ON t USING bitbm25 (body)").unwrap();
        let p = plan("SELECT * FROM t WHERE body ==> 'apple'");
        assert!(p.contains("t_a") || p.contains("t_b"), "{p}");
    }

    #[pg_test(error = "bitbm25 indexes t_a and t_b on t.body have different settings; drop one")]
    fn two_indexes_different_settings() {
        setup();
        Spi::run("CREATE INDEX t_a ON t USING bitbm25 (body); CREATE INDEX t_b ON t USING bitbm25 (body) WITH (k1 = 2)").unwrap();
        plan("SELECT * FROM t WHERE body ==> 'apple'");
    }

    /// The tree `sql` was planned from (several leaves, OR and NOT were refused before Task 6's
    /// restriction tree; they plan now, and execute from Task 11 on).
    fn planned(sql: &str) -> String {
        Spi::get_one::<String>(&format!("SELECT bitbm25.test_tree({})", pgrx::spi::quote_literal(sql))).unwrap().unwrap()
    }

    #[pg_test]
    fn two_matches() {
        setup();
        Spi::run("CREATE INDEX t_idx ON t USING bitbm25 (body)").unwrap();
        assert_eq!(planned("SELECT * FROM t WHERE body ==> 'apple' AND body ==> 'pie'"), "And(Leaf 0, Leaf 1)");
    }

    #[pg_test]
    fn under_or() {
        setup();
        Spi::run("CREATE INDEX t_idx ON t USING bitbm25 (body)").unwrap();
        assert_eq!(planned("SELECT * FROM t WHERE body ==> 'apple' OR id = 3"), "And(Or(Leaf 0, Residual(UncoveredColumn)))");
    }

    #[pg_test]
    fn under_not() {
        setup();
        Spi::run("CREATE INDEX t_idx ON t USING bitbm25 (body)").unwrap();
        assert_eq!(planned("SELECT * FROM t WHERE NOT (body ==> 'apple')"), "And(Not(Leaf 0))");
    }

    /// Query text from another table plans (query shape: `match_bound`) and returns each text's
    /// rows as the constant query does.
    #[pg_test]
    fn query_from_another_table_plans() {
        setup();
        Spi::run("CREATE INDEX t_idx ON t USING bitbm25 (body); CREATE TABLE q (txt text); INSERT INTO q VALUES ('apple'), ('3'), (NULL)").unwrap();
        plan("SELECT * FROM t, q WHERE t.body ==> q.txt");
        let n = Spi::get_one::<i64>("SELECT count(*) FROM t, q WHERE t.body ==> q.txt").unwrap().unwrap();
        let want = Spi::get_one::<i64>("SELECT (SELECT count(*) FROM t WHERE body ==> 'apple') + (SELECT count(*) FROM t WHERE body ==> '3')").unwrap().unwrap();
        assert_eq!((n, want), (11, 11));
    }

    /// Two scored scans in one query plan, each with its own binding (Task 7).
    #[pg_test]
    fn score_two_scans() {
        setup();
        Spi::run("CREATE INDEX t_idx ON t USING bitbm25 (body); CREATE TABLE u AS SELECT * FROM t; CREATE INDEX u_idx ON u USING bitbm25 (body)").unwrap();
        plan("SELECT bitbm25.score(t.ctid), bitbm25.score(u.ctid) FROM t, u WHERE t.body ==> 'apple' AND u.body ==> 'apple' AND t.id = u.id");
    }

    #[pg_test(error = "run REINDEX after changing k1, b, analysis options or a column's type")]
    fn options_changed_needs_reindex() {
        setup();
        Spi::run("CREATE INDEX t_idx ON t USING bitbm25 (body); ALTER INDEX t_idx SET (k1 = 2)").unwrap();
        plan("SELECT * FROM t WHERE body ==> 'apple'");
    }

    #[pg_test(error = "==> on t.body needs a bitbm25 index on that column")]
    fn plan_invalidated_on_drop() {
        setup();
        Spi::run("CREATE INDEX t_idx ON t USING bitbm25 (body); PREPARE p AS SELECT id FROM t WHERE body ==> 'apple'").unwrap();
        plan("EXECUTE p");
        Spi::run("DROP INDEX t_idx").unwrap();
        plan("EXECUTE p");
    }

    /// The operator is found through the index's operator class, not by its name on the search
    /// path: a schema-qualified `OPERATOR(...)`, a function with its own search_path and a
    /// materialized view's refresh (which runs with a restricted one) all plan the scan.
    #[pg_test]
    fn operator_found_off_the_search_path() {
        setup();
        Spi::run("CREATE INDEX t_idx ON t USING bitbm25 (body)").unwrap();
        let schema: String = Spi::get_one("SELECT oprnamespace::regnamespace::text FROM pg_operator WHERE oprname = '==>'").unwrap().unwrap();
        let table: String = Spi::get_one("SELECT 't'::regclass::oid::regclass::text").unwrap().unwrap();
        let here: String = Spi::get_one("SELECT relnamespace::regnamespace::text FROM pg_class WHERE oid = 't'::regclass").unwrap().unwrap();
        let _ = table;
        let want: i64 = Spi::get_one("SELECT count(*) FROM (SELECT id FROM t WHERE body ==> 'apple' OFFSET 0) x").unwrap().unwrap();
        assert!(want > 0);
        Spi::run("CREATE MATERIALIZED VIEW apples AS SELECT id FROM t WHERE body ==> 'apple'").unwrap();
        Spi::run("REFRESH MATERIALIZED VIEW apples").unwrap();
        assert_eq!(Spi::get_one::<i64>("SELECT count(*) FROM apples").unwrap().unwrap(), want);
        Spi::run("SET search_path = pg_catalog").unwrap();
        let n: i64 = Spi::get_one(&format!("SELECT count(*) FROM (SELECT id FROM {here}.t WHERE body OPERATOR({schema}.==>) 'apple' OFFSET 0) x")).unwrap().unwrap();
        assert_eq!(n, want);
    }

    /// A partition is searched through its own index, and so is the partitioned table: each
    /// partition through its own (Part C, C1).
    #[pg_test]
    fn partitioned_table_planned() {
        Spi::run("CREATE TABLE p (id int, body text) PARTITION BY RANGE (id)").unwrap();
        Spi::run("CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (0) TO (100); CREATE TABLE p2 PARTITION OF p FOR VALUES FROM (100) TO (200)").unwrap();
        Spi::run("INSERT INTO p SELECT g, CASE WHEN g % 3 = 0 THEN 'apple ' ELSE 'pear ' END || g FROM generate_series(0, 199) g").unwrap();
        Spi::run("CREATE INDEX p_idx ON p USING bitbm25 (body)").unwrap();
        let n: i64 = Spi::get_one("SELECT count(*) FROM p1 WHERE body ==> 'apple'").unwrap().unwrap();
        assert_eq!(n, 34);
        let top: i32 = Spi::get_one("SELECT id FROM p2 WHERE body ==> 'apple' ORDER BY bitbm25.score(ctid) DESC, id LIMIT 1").unwrap().unwrap();
        assert!(top >= 100 && top % 3 == 0);
        let n: i64 = Spi::get_one("SELECT count(*) FROM (SELECT id FROM p WHERE body ==> 'apple' OFFSET 0) x").unwrap().unwrap();
        assert_eq!(n, 67);
    }

    /// An inheritance parent's children are planned with their own indexes (C1): a child with
    /// none raises operator-without-index naming it; `ONLY` searches the parent alone.
    #[pg_test(error = "==> on kid.body needs a bitbm25 index on that column")]
    fn inheritance_parent() {
        setup();
        Spi::run("CREATE INDEX t_idx ON t USING bitbm25 (body); CREATE TABLE kid () INHERITS (t); INSERT INTO kid SELECT * FROM t").unwrap();
        let alone: i64 = Spi::get_one("SELECT count(*) FROM (SELECT id FROM ONLY t WHERE body ==> 'apple' OFFSET 0) x").unwrap().unwrap();
        assert!(alone > 0);
        Spi::run("SELECT id FROM t WHERE body ==> 'apple'").unwrap();
    }

    #[pg_test]
    fn expression_index() {
        setup();
        Spi::run("CREATE INDEX t_low ON t USING bitbm25 (lower(body))").unwrap();
        assert!(plan("SELECT * FROM t WHERE lower(body) ==> 'apple'").contains("t_low"));
    }

    // ---- Task 15: selectivity and costs ----

    fn explain_lines(sql: &str) -> Vec<String> {
        Spi::connect(|c| c.select(&format!("EXPLAIN {sql}"), None, &[]).unwrap().map(|r| r.get::<String>(1).unwrap().unwrap()).collect())
    }

    /// (rows, total cost) of the first plan line containing `node`.
    fn node_estimate(sql: &str, node: &str) -> (f64, f64) {
        let lines = explain_lines(sql);
        let l = lines.iter().find(|l| l.contains(node)).unwrap_or_else(|| panic!("no {node} in {lines:?}"));
        let num = |key: &str| -> f64 {
            let at = l.find(key).unwrap() + key.len();
            l[at..].chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect::<String>().parse().unwrap()
        };
        let cost = l[l.find("cost=").unwrap() + 5..].split("..").nth(1).unwrap().split(' ').next().unwrap().parse().unwrap();
        (num("rows="), cost)
    }

    fn fill_sel() {
        Spi::run(
            "CREATE TABLE s (id int, body text, price int4);
             INSERT INTO s SELECT i, CASE WHEN i % 2 = 0 THEN 'common' ELSE 'other' END || CASE WHEN i % 1000 = 0 THEN ' rare' ELSE '' END, i % 100 FROM generate_series(1, 10000) i;
             CREATE INDEX s_idx ON s USING bitbm25 (body, price);
             ANALYZE s",
        )
        .unwrap();
    }

    #[pg_test]
    fn selectivity_tracks_df() {
        fill_sel();
        let (rare, _) = node_estimate("SELECT * FROM s WHERE body ==> 'rare'", "Custom Scan");
        assert!((5.0..=20.0).contains(&rare), "rare: {rare}");
        let (common, _) = node_estimate("SELECT * FROM s WHERE body ==> 'common'", "Custom Scan");
        assert!((2500.0..=10000.0).contains(&common), "common: {common}");
    }

    #[pg_test]
    fn join_order_uses_estimate() {
        fill_sel();
        Spi::run("CREATE TABLE small AS SELECT i % 10000 AS id FROM generate_series(1, 200000) i; CREATE INDEX ON small (id); ANALYZE small").unwrap();
        let plan = explain_lines("SELECT * FROM small JOIN s ON small.id = s.id WHERE s.body ==> 'rare'").join("\n");
        let (nl, scan) = (plan.find("Nested Loop"), plan.find("Custom Scan"));
        assert!(nl.is_some() && scan.is_some() && plan[scan.unwrap()..].contains("Index"), "the bitbm25 scan outer, the index probe inner: {plan}");
        let plan = explain_lines("SELECT * FROM small JOIN s ON small.id = s.id WHERE s.body ==> 'common'").join("\n");
        assert!(plan.contains("Hash Join"), "{plan}");
    }

    #[pg_test]
    fn filter_only_path_competes() {
        fill_sel();
        Spi::run("CREATE INDEX s_id ON s (id); ANALYZE s").unwrap();
        let plan = explain_lines("SELECT * FROM s WHERE id = 5").join("\n");
        assert!(plan.contains("Index Scan using s_id"), "{plan}");
        let plan = Spi::connect(|c| c.select("EXPLAIN (VERBOSE) SELECT * FROM s WHERE price > 10 ORDER BY price LIMIT 5", None, &[]).unwrap().map(|r| r.get::<String>(1).unwrap().unwrap()).collect::<Vec<_>>().join("\n"));
        assert!(plan.contains("Custom Scan (bitbm25)") && plan.contains("Sort Keys: price") && plan.contains("Limit Hint: 5"), "{plan}");
    }

    /// M-2: a filter-only ordered scan (no `==>`) is added beside Postgres's paths, so a btree on its
    /// order column is a competitor with the same pathkeys, priced with Postgres's proration where
    /// the ordered scan is scaled by Y. Under a LIMIT Postgres keeps a path whose startup is cheaper
    /// (`consider_startup`), and a Limit's cost is a convex mix of startup and total, so `add_path`
    /// drops a path only when the other is cheaper under every LIMIT: the plan is the cheaper of the
    /// two after the Limit. Three copies of one table (each sampled whole by ANALYZE): with the
    /// bitbm25 index only, the btree only, and both; with both, the plan costs the lesser of the
    /// other two for each category and LIMIT, and each of the two plans is the cheaper somewhere.
    #[pg_test]
    fn filter_only_order_beside_a_btree() {
        for t in ["cb", "ct", "cd"] {
            Spi::run(&format!(
                "CREATE TABLE {t} (id int, cat int, price int, body text);
                 INSERT INTO {t} SELECT g, CASE WHEN g % 1000 = 0 THEN 1 ELSE 2 + g % 2 END, (g * 7919) % 10007, 'x' FROM generate_series(1, 20000) g"
            ))
            .unwrap();
        }
        Spi::run(
            "CREATE INDEX cb_idx ON cb USING bitbm25 (body, cat, price) WITH (tokenizer = 'whitespace');
             CREATE INDEX cd_idx ON cd USING bitbm25 (body, cat, price) WITH (tokenizer = 'whitespace');
             CREATE INDEX ct_price ON ct (price); CREATE INDEX cd_price ON cd (price);
             ANALYZE cb, ct, cd",
        )
        .unwrap();
        let (mut ours, mut btree) = (false, false);
        // a category of 20 rows and one of 10,000, at each LIMIT
        for (cat, k) in [1, 2].into_iter().flat_map(|c| [1, 10, 100].map(|k| (c, k))) {
            let q = |t: &str| format!("SELECT id FROM {t} WHERE cat = {cat} ORDER BY price LIMIT {k}");
            let (b, t, d) = (costs(&q("cb"), "Limit").1, costs(&q("ct"), "Limit").1, costs(&q("cd"), "Limit").1);
            let plan = explain_lines(&q("cd")).join("\n");
            assert!((d - b.min(t)).abs() <= 0.01, "cat {cat}, LIMIT {k}: both indexes {d}, bitbm25 alone {b}, the btree alone {t}: {plan}");
            ours |= b < t && plan.contains("Sort Keys: price");
            btree |= t < b && plan.contains("Index Scan using cd_price");
        }
        assert!(ours && btree, "each plan the cheaper at some LIMIT: ordered bitbm25 {ours}, btree {btree}");
    }

    #[pg_test]
    fn count_cheaper_than_scan_plus_agg() {
        fill_sel();
        let (_, count) = node_estimate("SELECT count(*) FROM s WHERE body ==> 'common'", "bitbm25 count");
        let (_, agg) = node_estimate("SELECT count(*) FROM (SELECT 1 FROM s WHERE body ==> 'common' OFFSET 0) x", "Aggregate");
        assert!(count < agg, "{count} vs {agg}");
    }

    #[pg_test]
    fn param_query_default_sel() {
        fill_sel();
        Spi::run("SET plan_cache_mode = force_generic_plan; PREPARE p(text) AS SELECT * FROM s WHERE body ==> $1").unwrap();
        let (rows, _) = node_estimate("EXECUTE p('rare')", "Custom Scan");
        assert_eq!(rows, 50.0, "0.005 of 10,000 rows");
    }

    #[pg_test]
    fn prepared_top_k_keeps_generic_plan() {
        fill_sel();
        Spi::run("PREPARE q(text) AS SELECT id FROM s WHERE body ==> $1 ORDER BY bitbm25.score(ctid) DESC LIMIT 10").unwrap();
        for _ in 0..10 {
            Spi::run("EXECUTE q('common')").unwrap();
        }
        let generic = Spi::get_one::<i64>("SELECT generic_plans FROM pg_prepared_statements WHERE name = 'q'").unwrap().unwrap();
        assert!(generic > 0, "a prepared top-k settles on its cached plan, as a btree one does");
    }

    /// (startup, total) of the first plan line containing `node`.
    fn costs(sql: &str, node: &str) -> (f64, f64) {
        let lines = explain_lines(sql);
        let l = lines.iter().find(|l| l.contains(node)).unwrap_or_else(|| panic!("no {node} in {lines:?}"));
        let c = l[l.find("cost=").unwrap() + 5..].split(' ').next().unwrap();
        let (a, b) = c.split_once("..").unwrap();
        (a.parse().unwrap(), b.parse().unwrap())
    }

    /// What a Limit of `k` rows takes of the bitbm25 scan's run past its startup: k over the scan's
    /// rows of it (`adjust_limit_rows_costs`), from the scan's own line (a Result between them
    /// adds its own per-row costs).
    fn scan_share(sql: &str, k: f64) -> f64 {
        let lines = explain_lines(sql);
        let l = lines.iter().find(|l| l.contains("Custom Scan (bitbm25)")).unwrap_or_else(|| panic!("no scan in {lines:?}"));
        let c = &l[l.find("cost=").unwrap() + 5..];
        let (a, b) = c.split(' ').next().unwrap().split_once("..").unwrap();
        let rows: f64 = c[c.find("rows=").unwrap() + 5..].split(' ').next().unwrap().parse().unwrap();
        (b.parse::<f64>().unwrap() - a.parse::<f64>().unwrap()) * (k / rows).min(1.0)
    }

    /// An ordered scan's heap under LIMIT k is its k rows' pages, whatever the matches past them (D4:
    /// the calibration's top 10s read 10 heap pages at every count of matches, 94 to 305,043). With
    /// no residual the Limit's share of the run is those ten rows' heap and tuples, the same for 10,
    /// 5,000 and 10,000 matches, while the search before the first row (the startup) grows with them.
    /// Prorating every match's heap (k/rows of it) would shrink the share as matches grow, and
    /// charging every match's heap would grow it (M-5: the search alone can't pass this).
    #[pg_test]
    fn top_k_heap_is_k_rows_whatever_the_matches() {
        fill_sel();
        Spi::run("SET LOCAL enable_sort = off").unwrap();
        let sql = |q: &str| format!("SELECT id FROM s WHERE body ==> '{q}' ORDER BY bitbm25.score(ctid) DESC LIMIT 10");
        let [rare, common, both] = ["rare", "common", "common OR other"].map(|q| (costs(&sql(q), "Custom Scan").0, scan_share(&sql(q), 10.0)));
        assert!(rare.0 < common.0 && common.0 < both.0, "the search grows: startups {}, {}, {}", rare.0, common.0, both.0);
        let same = |a: f64, b: f64| (a - b).abs() <= 0.02;
        assert!(rare.1 > 0.0 && same(rare.1, common.1) && same(common.1, both.1), "10, 5,000 and 10,000 matches: the Limit's share {}, {}, {}", rare.1, common.1, both.1);
    }

    /// I-2: with a residual, an ordered top k pays its k returned rows' heap whole, and the matches the
    /// residual rejects on the way are prorated as Postgres prorates an index scan's (their share of
    /// every match's heap). `id % 7 = 0` takes Postgres's default selectivity (0.005), so the top 10
    /// of 'common' (5,000 matches) expects to read 2,000: its share is above a top 10's with no
    /// residual and below a top 2,000's, which pays 2,000 rows' heap whole.
    #[pg_test]
    fn top_k_heap_prorates_rejected_rows() {
        fill_sel();
        Spi::run("SET LOCAL enable_sort = off").unwrap();
        let top = |w: &str, k: u32| scan_share(&format!("SELECT id FROM s WHERE body ==> 'common'{w} ORDER BY bitbm25.score(ctid) DESC LIMIT {k}"), k as f64);
        let (residual, top10, top2000) = (top(" AND id % 7 = 0", 10), top("", 10), top("", 2000));
        assert!(top10 < residual && residual < 0.75 * top2000, "the residual's top 10 {residual}, a top 10 {top10}, a top 2,000 {top2000}");
    }

    /// The lead's condition 1 on the top-k heap (D4): the ordered scan's run is k rows' work scaled
    /// by rows/k only under a known LIMIT k. A generic plan's `LIMIT $2` and no LIMIT both leave
    /// it unscaled: the same cost under each, no less than the unordered scan's (it reads every
    /// match), and below its cost under a known LIMIT 10 (ten rows' random reads for every ten).
    #[pg_test]
    fn top_k_scaling_needs_a_known_limit() {
        fill_sel();
        let order = "ORDER BY bitbm25.score(ctid) DESC";
        Spi::run(&format!(
            "SET LOCAL enable_sort = off; SET LOCAL plan_cache_mode = force_generic_plan;
             PREPARE lim(text, int) AS SELECT id FROM s WHERE body ==> $1 {order} LIMIT $2;
             PREPARE nolim(text) AS SELECT id FROM s WHERE body ==> $1 {order}"
        ))
        .unwrap();
        let scan = |sql: &str| node_estimate(sql, "Custom Scan").1;
        let (generic_limit, generic_none) = (scan("EXECUTE lim('common', 10)"), scan("EXECUTE nolim('common')"));
        assert_eq!(generic_limit, generic_none, "a generic LIMIT $2 is no known k");
        let none = scan(&format!("SELECT id FROM s WHERE body ==> 'common' {order}"));
        let unordered = scan("SELECT id FROM s WHERE body ==> 'common'");
        let known = scan(&format!("SELECT id FROM s WHERE body ==> 'common' {order} LIMIT 10"));
        assert!(unordered <= none && none < known, "unordered {unordered}, ordered with no LIMIT {none}, under LIMIT 10 {known}");
    }

    /// The lead's condition 2 on the top-k heap (D4): the k of an ordered scan's heap is LIMIT +
    /// OFFSET (the scan returns the skipped rows too), so `LIMIT 10 OFFSET 90` costs `LIMIT 100`'s,
    /// within Postgres's fuzz factor (1%).
    #[pg_test]
    fn top_k_offset_costs_its_rows() {
        fill_sel();
        Spi::run("SET LOCAL enable_sort = off").unwrap();
        let limit = |tail: &str| node_estimate(&format!("SELECT id FROM s WHERE body ==> 'common' ORDER BY bitbm25.score(ctid) DESC {tail}"), "Limit").1;
        let (offset, plain) = (limit("LIMIT 10 OFFSET 90"), limit("LIMIT 100"));
        assert!((offset - plain).abs() <= 0.01 * offset.max(plain), "LIMIT 10 OFFSET 90: {offset}, LIMIT 100: {plain}");
    }

    /// M-5: `limit_hint`'s other gates leave the ordered scan unscaled, costing what it costs with no
    /// LIMIT: WITH TIES (rows past the k-th tied with it are returned too).
    #[pg_test]
    fn top_k_unscaled_with_ties() {
        fill_sel();
        Spi::run("SET LOCAL enable_sort = off").unwrap();
        let scan = |tail: &str| costs(&format!("SELECT id FROM s WHERE body ==> 'common' ORDER BY bitbm25.score(ctid) DESC {tail}"), "Custom Scan");
        assert_eq!(scan("FETCH FIRST 10 ROWS WITH TIES"), scan(""));
    }

    /// M-5: a generic `LIMIT 10 OFFSET $1` is no known k (Postgres's limit_tuples is unknown, though
    /// the LIMIT is a constant): the scan costs what it costs with no LIMIT.
    #[pg_test]
    fn top_k_unscaled_with_a_generic_offset() {
        fill_sel();
        let order = "ORDER BY bitbm25.score(ctid) DESC";
        Spi::run(&format!(
            "SET LOCAL enable_sort = off; SET LOCAL plan_cache_mode = force_generic_plan;
             PREPARE off1(int) AS SELECT id FROM s WHERE body ==> 'common' {order} LIMIT 10 OFFSET $1"
        ))
        .unwrap();
        assert_eq!(costs("EXECUTE off1(5)", "Custom Scan"), costs(&format!("SELECT id FROM s WHERE body ==> 'common' {order}"), "Custom Scan"));
    }

    /// M-5: row locks (`FOR UPDATE`, a LockRows above the scan) leave the scan unscaled.
    #[pg_test]
    fn top_k_unscaled_with_row_locks() {
        fill_sel();
        Spi::run("SET LOCAL enable_sort = off").unwrap();
        let scan = |tail: &str| costs(&format!("SELECT id FROM s WHERE body ==> 'common' ORDER BY bitbm25.score(ctid) DESC {tail}"), "Custom Scan");
        assert_eq!(scan("LIMIT 10 FOR UPDATE"), scan(""));
    }

    /// M-5: a window's count beside an ordered top k (`window_count`) is credited the heap its child
    /// is charged, the k rows' (on a table with no all-visible page the count reads every match's
    /// page, the child's among them): the plain count's cost less the window count's own is that top
    /// 10's heap, not every match's.
    #[pg_test]
    fn window_count_credits_the_k_rows_heap() {
        fill_sel();
        Spi::run("SET LOCAL enable_sort = off").unwrap();
        let plain = costs("SELECT count(*) FROM s WHERE body ==> 'common'", "bitbm25 count").1;
        let win = "SELECT id, count(*) OVER () FROM s WHERE body ==> 'common' ORDER BY bitbm25.score(ctid) DESC LIMIT 10";
        let own = costs(win, "bitbm25 count").1 - costs(win, "Custom Scan (bitbm25)").1;
        // a top 10's share less its ten tuples (cpu_tuple_cost each): its heap
        let heap = scan_share("SELECT id FROM s WHERE body ==> 'common' ORDER BY bitbm25.score(ctid) DESC LIMIT 10", 10.0) - 0.1;
        assert!((plain - own - heap).abs() <= 0.05, "credited {}, the top 10's heap {heap} (plain count {plain}, the window's count {own})", plain - own);
    }

    /// Whether a plan has a `node` node (EXPLAIN's text form: its name, then its costs).
    fn has_node(lines: &[String], node: &str) -> bool {
        lines.iter().any(|l| l.trim_start().trim_start_matches("->").trim_start().starts_with(&format!("{node}  (")))
    }

    /// Whether a plan sorts: a `Sort` or an `Incremental Sort` node (M-4).
    fn has_sort(lines: &[String]) -> bool {
        has_node(lines, "Sort") || has_node(lines, "Incremental Sort")
    }

    /// Whether a bitbm25 scan of the plan gives an order (the scan's `Sort Keys:`; a Sort's is
    /// `Sort Key:`).
    fn pushed(lines: &[String]) -> bool {
        lines.iter().any(|l| l.trim_start().starts_with("Sort Keys: "))
    }

    /// `lines` with each scan's score key (`'<n>'::bigint`, a counter per planned scan) as `'k'`.
    fn unkeyed(lines: Vec<String>) -> Vec<String> {
        lines
            .into_iter()
            .map(|l| {
                let mut out = String::new();
                let mut rest = l.as_str();
                while let Some(i) = rest.find("::bigint") {
                    let head = &rest[..i];
                    let digits = head.strip_suffix('\'').and_then(|h| h.rfind('\'').map(|q| (q, &h[q + 1..])));
                    match digits {
                        Some((q, d)) if !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()) => out.push_str(&format!("{}'k'::bigint", &head[..q])),
                        _ => out.push_str(&rest[..i + 8]),
                    }
                    rest = &rest[i + 8..];
                }
                out + rest
            })
            .collect()
    }

    /// EXPLAIN's lines for the generic plan of `sql` (its `$n` typed `types`, run with `args`) with
    /// bitbm25.enable_generic_order_pushdown on or off: prepared afresh under that setting, as a
    /// cached plan keeps the shape it was made with.
    fn generic(sql: &str, types: &str, args: &str, on: bool) -> Vec<String> {
        let (t, a) = if types.is_empty() { (String::new(), String::new()) } else { (format!("({types})"), format!("({args})")) };
        Spi::run(&format!("SET LOCAL plan_cache_mode = force_generic_plan; SET LOCAL bitbm25.enable_generic_order_pushdown = {}; PREPARE g{t} AS {sql}", if on { "on" } else { "off" })).unwrap();
        let lines = unkeyed(explain_lines(&format!("EXECUTE g{a}")));
        Spi::run("DEALLOCATE g").unwrap();
        lines
    }

    /// The paths offered for the generic plan of `sql` (as `generic`'s).
    fn generic_paths(sql: &str, types: &str, args: &str, on: bool) -> Vec<String> {
        crate::scan::plan::LAST_PATHS.with(|p| p.borrow_mut().clear());
        generic(sql, types, args, on);
        crate::scan::plan::LAST_PATHS.with(|p| p.borrow().clone())
    }

    /// For C's gate: `sql`'s generic plan is the same on as off.
    fn c_same(sql: &str, types: &str, args: &str) -> Result<(), String> {
        let (off, on) = (generic(sql, types, args, false), generic(sql, types, args, true));
        if on != off {
            return Err(format!("{sql}: on {on:?}, off {off:?}"));
        }
        Ok(())
    }

    /// For C's gate: `sql`'s generic plan reads the unordered scan off, and is the same on.
    fn c_leaves(sql: &str, types: &str, args: &str) -> Result<(), String> {
        let off = generic(sql, types, args, false);
        if pushed(&off) {
            return Err(format!("off, {sql} reads the ordered scan: {off:?}"));
        }
        c_same(sql, types, args)
    }

    /// For C's gate: off, `sql`'s generic plan sorts the unordered scan; on, it takes the pushed
    /// order with no Sort.
    fn c_takes(sql: &str, types: &str, args: &str) -> Result<(), String> {
        let off = generic(sql, types, args, false);
        if !has_sort(&off) || pushed(&off) {
            return Err(format!("off, {sql} doesn't sort the unordered scan: {off:?}"));
        }
        let on = generic(sql, types, args, true);
        if has_sort(&on) || !pushed(&on) {
            return Err(format!("on, {sql} doesn't take the pushed order: {on:?}"));
        }
        Ok(())
    }

    /// Every case's error, together (one run shows each failing case).
    fn all_ok(results: Vec<Result<(), String>>) {
        let errors: Vec<String> = results.into_iter().filter_map(Result::err).collect();
        assert!(errors.is_empty(), "{}", errors.join("\n"));
    }

    /// I-1: C needs a constant LIMIT (and OFFSET). With none, or a generic `LIMIT $2` or `OFFSET $2`,
    /// the ordered scan isn't bounded (its passes refill from 10 rows, doubling, eightfold for a
    /// column), so the generic plan keeps the unordered scan, offered with C on and the plan the same
    /// as off; so under DISTINCT (where Postgres's limit_tuples is unknown). (Off, `LIMIT $2` already
    /// plans the ordered scan, at Postgres's guess of a tenth of the rows: the paths show C's part.)
    #[pg_test]
    fn generic_order_pushdown_needs_a_constant_limit() {
        fill_sel();
        let q = "SELECT id FROM s WHERE body ==> $1";
        let cases = [
            (format!("{q} ORDER BY price"), "text", "'common'"),
            (format!("{q} ORDER BY bitbm25.score(ctid) DESC"), "text", "'common'"),
            (format!("{q} ORDER BY price LIMIT $2"), "text, int", "'common', 1000"),
            (format!("{q} ORDER BY price LIMIT 1000 OFFSET $2"), "text, int", "'common', 10"),
            ("SELECT DISTINCT price FROM s WHERE body ==> $1 ORDER BY price LIMIT 10".to_string(), "text", "'common'"),
        ];
        all_ok(
            cases
                .iter()
                .map(|(sql, types, args)| {
                    let p = generic_paths(sql, types, args, true);
                    if p.iter().any(|t| t == "bitbm25 Row") { c_same(sql, types, args) } else { Err(format!("on, {sql} offers no unordered scan: {p:?}")) }
                })
                .collect(),
        );
    }

    /// I-1: in a window's query C bounds the scan through the count beside the top k (agg.rs's path,
    /// under a constant LIMIT + OFFSET). With no LIMIT, or where that path isn't offered (array_agg,
    /// which it leaves to WindowAgg), the generic plan is the same as off: a WindowAgg over the
    /// ordered scan would read every match in refills.
    #[pg_test]
    fn generic_order_pushdown_window_needs_its_count() {
        fill_sel();
        let order = "FROM s WHERE body ==> $1 ORDER BY bitbm25.score(ctid) DESC";
        all_ok(vec![
            c_leaves(&format!("SELECT id, count(*) OVER () {order}"), "text", "'common'"),
            c_leaves(&format!("SELECT id, array_agg(id) OVER () {order} LIMIT 1000"), "text", "'common'"),
            c_takes(&format!("SELECT id, count(*) OVER () {order} LIMIT 1000"), "text", "'common'"),
        ]);
    }

    /// M-3: C fires only when the `==>` that drives the estimate (the most selective restriction
    /// holding a `==>` outside NOT, by Postgres's selectivity) takes a parameter. A rarer literal
    /// beside it bounds the matches below the default estimate, and a negated parameter only removes
    /// rows: the unordered scan is offered with C on (the plan is the ordered scan either way at
    /// such estimates, so the paths show it). A commoner literal leaves the parameter driving.
    #[pg_test]
    fn generic_order_pushdown_needs_a_driving_parameter() {
        fill_sel();
        let mut bad = Vec::new();
        for (sql, offered) in [
            ("SELECT id FROM s WHERE body ==> 'rare' AND body ==> $1 ORDER BY price LIMIT 10", true),
            ("SELECT id FROM s WHERE body ==> 'rare' AND NOT body ==> $1 ORDER BY price LIMIT 10", true),
            ("SELECT id FROM s WHERE body ==> 'common' AND body ==> $1 ORDER BY price LIMIT 10", false),
        ] {
            let p = generic_paths(sql, "text", "'common'", true);
            if !p.iter().any(|t| t == "bitbm25 Row ordered") || p.iter().any(|t| t == "bitbm25 Row") != offered {
                bad.push(format!("{sql}: the unordered scan should{} be offered: {p:?}", if offered { "" } else { " not" }));
            }
        }
        assert!(bad.is_empty(), "{}", bad.join("\n"));
        all_ok(vec![c_takes("SELECT id FROM s WHERE body ==> 'common' AND body ==> $1 ORDER BY price LIMIT 1000", "text", "'common'")]);
    }

    /// M-3: a parameter read through a function, an operator, a cast or `= ANY` is as unknown at
    /// planning as `$1` alone: C takes the pushed order for each.
    #[pg_test]
    fn generic_order_pushdown_reads_parameters_in_expressions() {
        fill_sel();
        let tail = "ORDER BY price LIMIT 1000";
        all_ok(vec![
            c_takes(&format!("SELECT id FROM s WHERE body ==> lower($1) {tail}"), "text", "'COMMON'"),
            c_takes(&format!("SELECT id FROM s WHERE body ==> ($1 || '') {tail}"), "text", "'common'"),
            c_takes(&format!("SELECT id FROM s WHERE body ==> $1::text {tail}"), "int", "5"),
            c_takes(&format!("SELECT id FROM s WHERE body ==> ANY ($1) {tail}"), "text[]", "'{common}'"),
        ]);
    }

    /// M-4: each of C's other conditions alone keeps the generic plan as it is off (each query meets
    /// every condition but the one it shows): an order the scan gives only a prefix of, GROUP BY, an
    /// aggregate's ORDER BY, another relation (by a join, or a lateral reference), a window's ORDER
    /// BY, row locks, WITH TIES, a set-returning function.
    #[pg_test]
    fn generic_order_pushdown_gate() {
        fill_sel();
        Spi::run("CREATE TABLE o (x int); INSERT INTO o SELECT generate_series(0, 99); ANALYZE o").unwrap();
        let w = "FROM s WHERE body ==> $1";
        let cases = [
            format!("SELECT id {w} ORDER BY price, id LIMIT 1000"),
            format!("SELECT price, count(*) {w} GROUP BY price ORDER BY price LIMIT 10"),
            format!("SELECT array_agg(id ORDER BY price) {w} LIMIT 1"),
            "SELECT s.id FROM s JOIN o ON o.x = s.id WHERE s.body ==> $1 ORDER BY s.price LIMIT 1000".into(),
            "SELECT l.id FROM o CROSS JOIN LATERAL (SELECT id, price FROM s WHERE body ==> $1 AND price > o.x) l ORDER BY l.price LIMIT 1000".into(),
            format!("SELECT id, row_number() OVER (ORDER BY price) {w} ORDER BY price LIMIT 1000"),
            format!("SELECT id {w} ORDER BY price LIMIT 1000 FOR UPDATE"),
            format!("SELECT id {w} ORDER BY price FETCH FIRST 1000 ROWS WITH TIES"),
            format!("SELECT id, generate_series(1, 2) {w} ORDER BY price LIMIT 1000"),
        ];
        all_ok(cases.iter().map(|q| c_same(q, "text", "'common'")).collect());
    }

    /// M-3: a LANGUAGE sql function's statement takes its arguments as `$n`. Postgres 17 plans it
    /// without their values on every call (functions.c), a generic plan, so C applies from the first
    /// call; Postgres 18 plans it through the plan cache, custom plans first, so C applies once the
    /// cache plans it generic (here forced). Off, the unordered scan is offered either way.
    #[pg_test]
    fn generic_order_pushdown_in_sql_functions() {
        fill_sel();
        let n = std::cell::Cell::new(0);
        // the paths planned for the statement of a new function's first call (setting `on`,
        // plan_cache_mode `mode`): a function of its own each time, as Postgres 18 keeps a
        // function's plans for the session
        let paths = |on: bool, mode: &str| {
            n.set(n.get() + 1);
            let f = format!("top_price_{}", n.get());
            Spi::run(&format!(
                "CREATE FUNCTION {f}(q text) RETURNS SETOF int LANGUAGE sql AS $$ SELECT id FROM s WHERE body ==> q ORDER BY price LIMIT 1000 $$;
                 SET LOCAL bitbm25.enable_generic_order_pushdown = {}; SET LOCAL plan_cache_mode = {mode}",
                if on { "on" } else { "off" }
            ))
            .unwrap();
            crate::scan::plan::LAST_PATHS.with(|p| p.borrow_mut().clear());
            assert_eq!(Spi::get_one::<i64>(&format!("SELECT count(*) FROM {f}('common')")).unwrap(), Some(1000));
            let p = crate::scan::plan::LAST_PATHS.with(|p| p.borrow().clone());
            assert!(p.iter().any(|t| t == "bitbm25 Row ordered"), "{p:?}");
            p.iter().any(|t| t == "bitbm25 Row")
        };
        assert!(paths(false, "auto") && paths(false, "force_generic_plan"), "off, the unordered scan is offered");
        #[cfg(feature = "pg17")]
        assert!(!paths(true, "auto") && !paths(true, "force_custom_plan"), "Postgres 17: every call is planned generic");
        #[cfg(feature = "pg18")]
        assert!(paths(true, "auto") && !paths(true, "force_generic_plan"), "Postgres 18: the first call is a custom plan");
    }

    /// M-7: like Postgres's own planner switches, the setting is listed by EXPLAIN (SETTINGS) when it
    /// isn't its default.
    #[pg_test]
    fn generic_order_pushdown_shown_by_explain_settings() {
        fill_sel();
        Spi::run("SET LOCAL bitbm25.enable_generic_order_pushdown = on").unwrap();
        let e = explain_lines("(SETTINGS) SELECT id FROM s WHERE body ==> 'common' ORDER BY price LIMIT 10").join("\n");
        assert!(e.contains("bitbm25.enable_generic_order_pushdown = 'on'"), "{e}");
    }

    /// For decision 25's switch: generic plans (the `==> $1` estimate is the default 0.5% of rows,
    /// 50 of `s`'s 10,000, below each LIMIT) of a top 1000 of 'common' (5,000 matches) by a
    /// covered column (`a`), and of a count beside a top 1000 by score (`w`).
    fn generic_prepares() {
        Spi::run(
            "SET LOCAL plan_cache_mode = force_generic_plan;
             PREPARE a(text) AS SELECT id FROM s WHERE body ==> $1 ORDER BY price LIMIT 1000;
             PREPARE w(text) AS SELECT id, count(*) OVER () FROM s WHERE body ==> $1 ORDER BY bitbm25.score(ctid) DESC LIMIT 1000",
        )
        .unwrap();
    }

    /// Decision 25 (option C): `bitbm25.enable_generic_order_pushdown` exists, is off, and off
    /// leaves the generic plans as they were: the unordered scan under a Sort (the top 1000 by a
    /// column) and under a WindowAgg and a Sort (the count beside a top 1000).
    #[pg_test]
    fn generic_order_pushdown_off_changes_no_plan() {
        fill_sel();
        assert_eq!(Spi::get_one::<String>("SHOW bitbm25.enable_generic_order_pushdown").unwrap().as_deref(), Some("off"));
        generic_prepares();
        let default = (unkeyed(explain_lines("EXECUTE a('common')")), unkeyed(explain_lines("EXECUTE w('common')")));
        assert!(has_node(&default.0, "Sort") && has_node(&default.1, "Sort") && has_node(&default.1, "WindowAgg"), "off: the generic plans sort the unordered scan: {default:?}");
        // (statements prepared afresh: a cached plan keeps its shape)
        Spi::run("SET LOCAL bitbm25.enable_generic_order_pushdown = off; DEALLOCATE a; DEALLOCATE w").unwrap();
        generic_prepares();
        assert_eq!((unkeyed(explain_lines("EXECUTE a('common')")), unkeyed(explain_lines("EXECUTE w('common')"))), default);
    }

    /// Decision 25 (option C): on, a generic plan's `==> $1` whose ordered path gives the whole
    /// ORDER BY is not offered the unordered scan, so the broad top 1000 by a column and the count
    /// beside a top 1000 take the pushed order (no Sort).
    #[pg_test]
    fn generic_order_pushdown_takes_the_pushed_path() {
        fill_sel();
        Spi::run("SET LOCAL bitbm25.enable_generic_order_pushdown = on").unwrap();
        generic_prepares();
        let (sort, win) = (explain_lines("EXECUTE a('common')"), explain_lines("EXECUTE w('common')"));
        assert!(!has_sort(&sort) && sort.iter().any(|l| l.contains("Sort Keys: price")), "the top 1000 by price: {sort:?}");
        assert!(!has_sort(&win) && win.iter().any(|l| l.contains("Sort Keys: score DESC")), "the count beside the top 1000: {win:?}");
    }

    /// Decision 25 (option C): the switch moves generic plans only. A literal query and a custom
    /// plan (the parameter's value planned as a constant) keep their plans, on or off; with a
    /// residual of default selectivity (`id % 7 = 0`) both put the unordered scan under a Sort.
    #[pg_test]
    fn generic_order_pushdown_leaves_plain_and_custom_plans() {
        fill_sel();
        Spi::run(
            "SET LOCAL plan_cache_mode = force_custom_plan;
             PREPARE r(text) AS SELECT id FROM s WHERE body ==> $1 AND id % 7 = 0 ORDER BY price LIMIT 10;
             PREPARE a(text) AS SELECT id FROM s WHERE body ==> $1 ORDER BY price LIMIT 1000",
        )
        .unwrap();
        let plans = || {
            [
                "SELECT id FROM s WHERE body ==> 'common' AND id % 7 = 0 ORDER BY price LIMIT 10",
                "EXECUTE r('common')",
                "SELECT id FROM s WHERE body ==> 'common' ORDER BY price LIMIT 1000",
                "EXECUTE a('common')",
            ]
            .map(explain_lines)
        };
        Spi::run("SET LOCAL bitbm25.enable_generic_order_pushdown = off").unwrap();
        let off = plans();
        assert!(has_node(&off[0], "Sort") && has_node(&off[1], "Sort"), "the residual's literal and custom plans sort the unordered scan: {off:?}");
        Spi::run("SET LOCAL bitbm25.enable_generic_order_pushdown = on").unwrap();
        assert_eq!(plans(), off);
    }

    /// The coordinator's ruling: a count costs the postings it reads, so a selective AND of common
    /// terms (few matches, many postings) is no cheaper custom than generic, and a prepared count
    /// settles on its cached plan after Postgres's five custom tries.
    #[pg_test]
    fn prepared_selective_count_keeps_generic_plan() {
        fill_sel();
        Spi::run("PREPARE c(text) AS SELECT count(*) FROM s WHERE body ==> $1").unwrap();
        for _ in 0..6 {
            Spi::run("EXECUTE c('common rare')").unwrap();
        }
        let generic = Spi::get_one::<i64>("SELECT generic_plans FROM pg_prepared_statements WHERE name = 'c'").unwrap().unwrap();
        assert_eq!(generic, 1, "the sixth execution uses the generic plan");
    }

    #[pg_test]
    fn planning_reads_no_pending() {
        fill_sel();
        Spi::run("INSERT INTO s SELECT i, 'pending x', 1 FROM generate_series(1, 1000) i").unwrap();
        assert!(crate::testing::meta_of("s_idx").pending.rows > 0, "rows are pending");
        let builds = || Spi::get_one::<i64>("SELECT bitbm25.test_pending_builds()").unwrap().unwrap();
        let opens = || Spi::get_one::<i64>("SELECT bitbm25.test_part_opens()").unwrap().unwrap();
        let (b0, o0) = (builds(), opens());
        explain_lines("SELECT * FROM s WHERE body ==> 'x'");
        let o1 = opens();
        explain_lines("SELECT * FROM s WHERE body ==> 'x'");
        assert_eq!(builds(), b0, "planning built no pending segment");
        assert_eq!(opens(), o1, "the second planning read no statistics");
        assert!(o1 > o0, "the first one did");
        // positive control: a search does build them, and the counter sees it
        Spi::run("SELECT * FROM s WHERE body ==> 'x' ORDER BY bitbm25.score(ctid) DESC LIMIT 10").unwrap();
        assert!(builds() > b0, "a search built the pending rows");
    }

    /// Under row-level security the estimate tells nothing about hidden rows (the CVE-2017-7484
    /// class): a term only hidden rows hold and a term no row holds estimate alike; the owner
    /// still gets the real estimate.
    #[pg_test]
    fn estimates_respect_row_security() {
        Spi::run(
            "CREATE TABLE h (id int, body text, secret bool);
             INSERT INTO h SELECT i, CASE WHEN i % 10 = 0 THEN 'hiddenterm common' ELSE 'common' END, i % 10 = 0 FROM generate_series(1, 5000) i;
             CREATE INDEX h_idx ON h USING bitbm25 (body);
             ANALYZE h;
             ALTER TABLE h ENABLE ROW LEVEL SECURITY; CREATE POLICY open ON h USING (NOT secret);
             CREATE ROLE bitbm25_est; GRANT SELECT ON h TO bitbm25_est",
        )
        .unwrap();
        let (owner_hidden, _) = node_estimate("SELECT * FROM h WHERE body ==> 'hiddenterm'", "Custom Scan");
        let (owner_absent, _) = node_estimate("SELECT * FROM h WHERE body ==> 'absentterm'", "Custom Scan");
        assert!(owner_hidden > 5.0 * owner_absent, "the owner sees the real estimate: {owner_hidden} vs {owner_absent}");
        Spi::run("SET ROLE bitbm25_est").unwrap();
        let (hidden, _) = node_estimate("SELECT * FROM h WHERE body ==> 'hiddenterm'", "Custom Scan");
        let (absent, _) = node_estimate("SELECT * FROM h WHERE body ==> 'absentterm'", "Custom Scan");
        assert_eq!(hidden, absent, "a hidden-only term and an absent one estimate alike");
    }

    /// A user with SELECT on the columns a `==>` reads, not on the table, gets the real estimate
    /// (Postgres's acl_ok for its own statistics): the columns are read only when the table-level
    /// check fails (C8's planning gate), and must still be the document's.
    #[pg_test]
    fn estimates_with_a_column_grant() {
        Spi::run(
            "CREATE TABLE cg (id int, body text, other text);
             INSERT INTO cg SELECT i, CASE WHEN i % 10 = 0 THEN 'rareterm common' ELSE 'common' END, 'x' FROM generate_series(1, 5000) i;
             CREATE INDEX cg_idx ON cg USING bitbm25 (body);
             ANALYZE cg;
             CREATE ROLE bitbm25_cols; GRANT SELECT (id, body) ON cg TO bitbm25_cols",
        )
        .unwrap();
        Spi::run("SET ROLE bitbm25_cols").unwrap();
        let (rare, _) = node_estimate("SELECT id FROM cg WHERE body ==> 'rareterm'", "Custom Scan");
        let (absent, _) = node_estimate("SELECT id FROM cg WHERE body ==> 'absentterm'", "Custom Scan");
        Spi::run("RESET ROLE").unwrap();
        assert!(rare > 5.0 * absent, "a column grant shows the statistics: {rare} vs {absent}");
    }

    /// Review fix: TABLESAMPLE is never ignored by a bitbm25 scan.
    #[pg_test(error = "==> with TABLESAMPLE is not supported yet")]
    fn tablesample_refused() {
        fill_sel();
        Spi::run("SELECT count(*) FROM s TABLESAMPLE BERNOULLI (1) REPEATABLE (1) WHERE body ==> 'common'").unwrap();
    }

    /// Review fix: a base rel computing a lateral value (a PlaceHolderVar) is refused, not planned
    /// with an unparameterized scan.
    /// Query shape (Task 15): a relation with lateral references plans with every path
    /// parameterized by them, and returns plain SQL's rows.
    #[pg_test]
    fn lateral_placeholder_planned() {
        fill_sel();
        Spi::run("CREATE TABLE o (x int); INSERT INTO o VALUES (1), (2)").unwrap();
        let q = "SELECT o.x, l.id, l.ox FROM o LEFT JOIN LATERAL (SELECT s.id, o.x AS ox FROM s WHERE s.body ==> 'rare') l ON true";
        let n = Spi::get_one::<i64>(&format!("SELECT count(*) FROM ({q}) z")).unwrap().unwrap();
        let rare = Spi::get_one::<i64>("SELECT count(*) FROM s WHERE body ==> 'rare'").unwrap().unwrap();
        assert_eq!(n, 2 * rare.max(1));
        assert!(plan(q).contains("bitbm25"), "{}", plan(q));
    }

    /// Review fix: the estimator answers the default for ==> over a non-relation (here a
    /// subquery's output), never failing the plan.
    #[pg_test]
    fn estimate_over_subquery_plans() {
        fill_sel();
        explain_lines("SELECT * FROM (SELECT id, body FROM s OFFSET 0) q WHERE q.id < 0 AND q.body ==> 'x'");
    }

    /// Review fix: `#>>` with an array subscript (or the empty path) is no jsonb object path: a
    /// filter on it stays a heap qual, and a ==> on it needs an index on that expression.
    #[pg_test]
    fn json_array_path_not_an_object_path() {
        Spi::run(
            "CREATE TABLE j (id int, doc jsonb); CREATE INDEX ON j USING bitbm25 (doc);
             INSERT INTO j VALUES (1, '{\"a\": {\"0\": \"red\"}, \"t\": \"x\"}'), (2, '{\"a\": [\"red\"], \"t\": \"x\"}')",
        )
        .unwrap();
        let ids: Vec<i32> = Spi::connect(|c| c.select("SELECT id FROM j WHERE doc->>'t' ==> 'x' AND doc #>> '{a,0}' = 'red' ORDER BY id", None, &[]).unwrap().map(|r| r.get::<i32>(1).unwrap().unwrap()).collect());
        assert_eq!(ids, [1, 2]);
    }

    #[pg_test(error = "==> on j.(expression) needs a bitbm25 index on that column")]
    fn json_array_path_leaf_refused() {
        Spi::run("CREATE TABLE j (id int, doc jsonb); CREATE INDEX ON j USING bitbm25 (doc); INSERT INTO j VALUES (2, '{\"a\": [\"red\"]}')").unwrap();
        Spi::run("SELECT id FROM j WHERE doc #>> '{a,0}' ==> 'red'").unwrap();
    }

    /// Review fix: a LIKE prefix under a nondeterministic collation stays a heap qual (PG18's
    /// LIKE matches case-insensitively there; a byte prefix wouldn't).
    #[cfg(feature = "pg18")]
    #[pg_test]
    fn like_under_nondeterministic_collation() {
        Spi::run(
            "CREATE COLLATION IF NOT EXISTS bench_ci (provider = icu, locale = 'und-u-ks-level2', deterministic = false);
             CREATE TABLE k (id int, body text, cat text COLLATE \"C\"); CREATE INDEX ON k USING bitbm25 (body, cat bitbm25_keyword_ops);
             INSERT INTO k VALUES (1, 'x', 'abc'), (2, 'x', 'ABD'), (3, 'x', 'zz')",
        )
        .unwrap();
        let ids: Vec<i32> = Spi::connect(|c| c.select("SELECT id FROM k WHERE body ==> 'x' AND cat LIKE 'AB%' COLLATE bench_ci ORDER BY id", None, &[]).unwrap().map(|r| r.get::<i32>(1).unwrap().unwrap()).collect());
        assert_eq!(ids, [1, 2]);
    }

    fn ids(sql: &str) -> Vec<i32> {
        Spi::connect(|c| c.select(sql, None, &[]).unwrap().map(|r| r.get::<i32>(1).unwrap().unwrap()).collect())
    }

    /// A table read through a view: the pulled-up subquery leaves it at range table index 2, and
    /// a residual is printed in its own names (found-ext-0b raised "bogus varno: 2" while
    /// planning `SELECT body FROM dv WHERE id = 1`).
    #[pg_test]
    fn residual_through_a_view() {
        setup();
        Spi::run("CREATE INDEX t_idx ON t USING bitbm25 (body); CREATE VIEW dv AS SELECT * FROM t").unwrap();
        assert_eq!(Spi::get_one::<String>("SELECT body FROM dv WHERE id = 1").unwrap().as_deref(), Some("apple 1"));
        let p = plan("SELECT id FROM dv WHERE body ==> 'apple' AND id = 1");
        assert!(p.contains("\"Custom Plan Provider\":\"bitbm25\"") && p.contains("\"Not Pushed Down\":[\"(id = 1) ("), "{p}");
        assert_eq!(ids("SELECT id FROM dv WHERE body ==> 'apple' AND id = 1"), [1]);
    }

    /// Planning, warm, parses no analyzer: a count's aggregate path reads the descriptor's columns
    /// alone, and an estimate for a new text uses the descriptor's cached engine schema.
    #[pg_test]
    fn warm_planning_builds_no_engine_schema() {
        setup();
        Spi::run("CREATE INDEX t_idx ON t USING bitbm25 (body)").unwrap();
        let _ = plan("SELECT count(*) FROM t WHERE body ==> 'apple'");
        let before = crate::testing::engine_schemas();
        for sql in [
            "SELECT count(*) FROM t WHERE body ==> 'apple'",
            "SELECT count(*) FROM t WHERE body ==> 'apple OR pear'",
            "SELECT id, count(*) OVER () FROM t WHERE body ==> 'apple' ORDER BY bitbm25.score(ctid) DESC LIMIT 3",
        ] {
            let p = plan(sql);
            assert!(p.contains("\"Custom Plan Provider\":\"bitbm25"), "{p}");
        }
        assert_eq!(crate::testing::engine_schemas() - before, 0, "warm plans build no engine schema");
    }

    /// Another relation in the query: `t` at range table index 2 beside `o` at 1 in a nested loop
    /// whose join qual stays with the join (the scan's tree is built from `t`'s own restrictions,
    /// and its paths aren't parameterized), so its residual names only `t`'s columns; and in a
    /// correlated subquery the outer value is a parameter, printed as one.
    #[pg_test]
    fn residual_beside_another_relation() {
        setup();
        Spi::run(
            "CREATE INDEX t_idx ON t USING bitbm25 (body); CREATE TABLE o (x int, y int); INSERT INTO o VALUES (2, 1), (3, 5), (4, 0);
             SET LOCAL enable_hashjoin = off; SET LOCAL enable_mergejoin = off",
        )
        .unwrap();
        let join = "SELECT t.id FROM o JOIN t ON t.id = o.x + o.y WHERE t.body ==> 'apple' AND t.id % 2 = 1";
        let p = plan(join);
        assert!(p.contains("\"Node Type\":\"Nested Loop\"") && p.contains("\"Custom Plan Provider\":\"bitbm25\""), "{p}");
        assert!(p.contains("\"Not Pushed Down\":[\"((id % 2) = 1) ("), "{p}");
        assert!(p.contains("\"Join Filter\":\"((o.x + o.y) = t.id)\""), "the join qual stays with the join: {p}");
        assert_eq!(ids(join), [3]);
        let correlated = "SELECT (SELECT count(*) FROM t WHERE t.body ==> 'apple' AND t.id > o.x)::int FROM o ORDER BY o.x";
        let p = plan(correlated);
        assert!(p.contains("\"Custom Plan Provider\":\"bitbm25\"") && p.contains("\"Not Pushed Down\":[\"(id > $"), "{p}");
        assert_eq!(ids(correlated), [8, 7, 6]);
    }

    /// Planning a query again asks Postgres for the recovery state no more once recovery is
    /// over (fixes-fr6 phase 2i: each metapage read made a guarded `RecoveryInProgress()` call,
    /// about 160 instructions, and a plan of case 17's WHERE reads the metapage about twelve times).
    #[pg_test]
    fn planning_again_reads_no_recovery_state() {
        Spi::run(
            "CREATE TABLE r AS SELECT g AS id, 't' || (g % 7) AS title, 'apple w' || g AS body, 'k' || (g % 5) AS tag FROM generate_series(1, 50) g;
             CREATE INDEX r_idx ON r USING bitbm25 (title, body, tag bitbm25_keyword_ops)",
        )
        .unwrap();
        let q = "EXPLAIN (COSTS OFF) SELECT id FROM r WHERE title ==> 't3' AND body ==> 'apple' AND tag = 'k2'";
        Spi::run(q).unwrap();
        let before = crate::testing::recovery_reads();
        for _ in 0..10 {
            Spi::run(q).unwrap();
        }
        assert_eq!(crate::testing::recovery_reads() - before, 0, "ten plans after the first asked for the recovery state");
    }
}
