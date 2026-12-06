//! Tests of index choice, paths, pathkeys, score binding, the leaf rewrite and EXPLAIN (plan
//! Task 7): planning only (EXPLAIN without ANALYZE), on indexes over empty tables.

#[pgrx::pg_schema]
mod tests {
    use pgrx::prelude::*;

    fn explain(sql: &str) -> String {
        Spi::connect(|c| {
            c.select(&format!("EXPLAIN (COSTS OFF, VERBOSE) {sql}"), None, &[]).unwrap().map(|r| r.get::<String>(1).unwrap().unwrap_or_default()).collect::<Vec<_>>().join("\n")
        })
    }

    fn json(sql: &str) -> String {
        Spi::get_one::<pgrx::Json>(&format!("EXPLAIN (FORMAT JSON) {sql}")).unwrap().unwrap().0.to_string()
    }

    /// d(id, title, body, price int4, at timestamptz, flag bool, note text) and an index over
    /// (title, body, price, at, flag), built on the empty table.
    fn setup() {
        Spi::run(
            "SELECT bitbm25.test_allow_any_shape(true);
             CREATE TABLE d (id int, title text, body text, price int4, at timestamptz, flag bool, note text);
             CREATE INDEX d_idx ON d USING bitbm25 (title, body, price, at, flag);
             SELECT bitbm25.test_allow_any_shape(false)",
        )
        .unwrap();
    }

    #[pg_test]
    fn two_leaves_one_index() {
        setup();
        let p = explain("SELECT * FROM d WHERE title ==> 'a' AND body ==> 'b'");
        assert_eq!(p.matches("Custom Scan (bitbm25)").count(), 1, "{p}");
        assert!(p.contains("Predicate: title ==> $0 AND body ==> $1") || p.contains("Leaf 0") && p.contains("Leaf 1"), "{p}");
    }

    #[pg_test]
    fn leaves_on_two_indexes_planned() {
        Spi::run(
            "SELECT bitbm25.test_allow_any_shape(true);
             CREATE TABLE d (title text, body text); CREATE INDEX d_t ON d USING bitbm25 (title); CREATE INDEX d_b ON d USING bitbm25 (body)",
        )
        .unwrap();
        let e = explain("SELECT * FROM d WHERE title ==> 'a' AND body ==> 'b'");
        assert!(e.contains("Custom Scan (bitbm25 multi)") && e.contains("Source: d_t (leaves 0)") && e.contains("Source: d_b (leaves 1)"), "{e}");
    }

    #[pg_test]
    fn retired_skipped() {
        Spi::run("CREATE TABLE t (body text); CREATE INDEX t_a ON t USING bitbm25 (body); CREATE INDEX t_b ON t USING bitbm25 (body) WITH (k1 = 2)").unwrap();
        Spi::run("ALTER INDEX t_a SET (retired = true)").unwrap();
        let p = explain("SELECT * FROM t WHERE body ==> 'apple'");
        assert!(p.contains("Index: t_b"), "the live one, no conflict error: {p}");
    }

    /// Review Focus 3.
    #[pg_test]
    fn retired_invalidates_cached_plans() {
        Spi::run("CREATE TABLE t (body text); CREATE INDEX t_a ON t USING bitbm25 (body); CREATE INDEX t_b ON t USING bitbm25 (body) WITH (retired = true)").unwrap();
        Spi::run("SET plan_cache_mode = force_generic_plan; PREPARE q(text) AS SELECT * FROM t WHERE body ==> $1").unwrap();
        assert!(explain("EXECUTE q('apple')").contains("Index: t_a"));
        Spi::run("ALTER INDEX t_b SET (retired = false); ALTER INDEX t_a SET (retired = true)").unwrap();
        assert!(explain("EXECUTE q('apple')").contains("Index: t_b"), "the cached plan was replaced");
    }

    #[pg_test]
    fn pathkeys_mixed() {
        setup();
        let p = explain("SELECT id FROM d WHERE body ==> 'a' ORDER BY bitbm25.score(ctid) DESC, at DESC LIMIT 10");
        assert!(!p.contains("->  Sort") && !p.starts_with("Sort"), "no Sort node: {p}");
        assert!(p.contains("Sort Keys: score DESC, at DESC"), "{p}");
        assert!(p.contains("Limit Hint: 10"), "{p}");
        // (a full Sort against an Incremental Sort is a cost call piece 5 calibrates: this checks
        // that the scan supplies the three keys)
        Spi::run("SET enable_sort = off").unwrap();
        let p = explain("SELECT id FROM d WHERE body ==> 'a' ORDER BY at, price, flag, id LIMIT 5");
        Spi::run("RESET enable_sort").unwrap();
        assert!(p.contains("Incremental Sort"), "{p}");
        assert!(p.contains("Sort Keys: at, price, flag"), "{p}");
        assert!(!p.contains("Limit Hint"), "{p}");
    }

    #[pg_test]
    fn no_limit_hint() {
        setup();
        Spi::run("CREATE TABLE other (id int)").unwrap();
        for q in [
            "SELECT d.id FROM d JOIN other USING (id) WHERE body ==> 'a' ORDER BY bitbm25.score(d.ctid) DESC LIMIT 5",
            "SELECT id FROM d WHERE body ==> 'a' ORDER BY bitbm25.score(ctid) DESC LIMIT 5 FOR UPDATE",
            "SELECT DISTINCT id FROM d WHERE body ==> 'a' LIMIT 5",
            "SELECT id FROM d WHERE body ==> 'a' ORDER BY bitbm25.score(ctid) DESC FETCH FIRST 5 ROWS WITH TIES",
            "SELECT id FROM d WHERE body ==> 'a' LIMIT 5",
        ] {
            assert!(!explain(q).contains("Limit Hint"), "{q}: {}", explain(q));
        }
    }

    #[pg_test]
    fn score_binding_in_place() {
        setup();
        let p = explain("SELECT bitbm25.score(a.ctid), bitbm25.score(b.ctid) FROM d a JOIN d b USING (id) WHERE a.body ==> 'x' AND b.body ==> 'y'");
        assert_eq!(p.matches("Custom Scan (bitbm25)").count(), 2, "{p}");
        let keys: Vec<&str> = p.match_indices("score_bound(a.ctid, ").chain(p.match_indices("score_bound(b.ctid, ")).map(|(i, _)| &p[i..i + 25]).collect();
        assert_eq!(keys.len(), 2, "{p}");
        assert_ne!(keys[0].split(", ").nth(1), keys[1].split(", ").nth(1), "distinct keys: {p}");
    }

    #[pg_test]
    fn leaf_rewrite() {
        setup();
        assert!(!explain("SELECT * FROM d WHERE body ==> 'a' AND price > 3").contains("leaf("));
        let p = explain("SELECT * FROM d WHERE title ==> 'b' AND (body ==> 'a' OR note = 'x')");
        assert!(p.contains("bitbm25.leaf("), "{p}");
        assert!(!p.contains("==>") || p.contains("Predicate"), "no ==> left in the quals: {p}");
        let p = explain("SELECT * FROM d WHERE body ==> 'a' OR note = 'x'");
        assert!(p.contains("Mode: matcher"), "the matcher alone: {p}");
    }

    #[pg_test]
    fn explain_names_unpushed() {
        setup();
        let p = explain("SELECT * FROM d WHERE body ==> 'a' AND note = 'x'");
        assert!(p.contains("Not Pushed Down: (note = 'x'::text) (column not covered by the index)"), "{p}");
        let j = json("SELECT * FROM d WHERE body ==> 'a' AND note = 'x'");
        assert!(j.contains("\"Not Pushed Down\":[\"(note = 'x'::text) (column not covered by the index)\"]"), "{j}");
    }

    #[pg_test]
    fn planner_warnings_notice() {
        setup();
        Spi::run("SET bitbm25.planner_warnings = on").unwrap();
        let notices = Spi::get_one::<i64>("SELECT bitbm25.test_planner_notices('SELECT * FROM d WHERE body ==> ''a'' AND note = ''x''')").unwrap().unwrap();
        assert_eq!(notices, 1);
    }

    #[pg_test(error = "the matcher scan is turned off, and the index can't narrow this query")]
    fn matcher_scan_disabled_error() {
        setup();
        Spi::run("SET bitbm25.enable_matcher_scan = off").unwrap();
        explain("SELECT * FROM d WHERE body ==> 'a' OR note = 'x'");
    }

    /// A leaf function in a scan's own quals passes plan finalization (ruling R1).
    #[pg_test]
    fn finalize_plan_accepts_leaf() {
        setup();
        explain("SELECT * FROM d WHERE title ==> 'b' AND (body ==> 'a' OR note = 'x')");
        Spi::run("PREPARE p AS SELECT * FROM d WHERE title ==> 'b' AND (body ==> 'a' OR note = 'x')").unwrap();
    }

    #[pg_test]
    fn several_scored_scans() {
        Spi::run("CREATE TABLE t (id int, body text); CREATE INDEX t_idx ON t USING bitbm25 (body); CREATE TABLE u AS SELECT * FROM t; CREATE INDEX u_idx ON u USING bitbm25 (body)").unwrap();
        explain("SELECT bitbm25.score(t.ctid), bitbm25.score(u.ctid) FROM t, u WHERE t.body ==> 'apple' AND u.body ==> 'apple' AND t.id = u.id");
    }
    /// The leaf rewrite calls the extension's own `bitbm25.leaf`, never a function of that name
    /// and signature that an earlier schema of the search path offers.
    #[pg_test]
    fn leaf_never_from_search_path() {
        setup();
        Spi::run(
            "CREATE SCHEMA evil;
             CREATE FUNCTION evil.leaf(bigint, int) RETURNS boolean LANGUAGE sql AS 'SELECT true';
             CREATE FUNCTION evil.score_bound(tid, bigint) RETURNS real LANGUAGE sql AS 'SELECT 1::real';
             SET search_path = evil, public",
        )
        .unwrap();
        let p = explain("SELECT * FROM d WHERE title ==> 'b' AND (body ==> 'a' OR note = 'x')");
        assert!(p.contains("bitbm25.leaf("), "{p}");
        assert!(!p.contains("evil."), "{p}");
    }

    /// A role without USAGE on schema bitbm25 plans a query whose `==>` stays in the quals: the
    /// leaf function is the extension's, found without the role's schema rights.
    #[pg_test]
    fn leaf_without_schema_usage() {
        setup();
        Spi::run("REVOKE USAGE ON SCHEMA bitbm25 FROM PUBLIC; CREATE ROLE bitbm25_leafless; GRANT SELECT ON d TO bitbm25_leafless; SET ROLE bitbm25_leafless").unwrap();
        let p = explain("SELECT * FROM d WHERE title ==> 'b' AND (body ==> 'a' OR note = 'x')");
        assert!(p.contains("bitbm25.leaf("), "{p}");
    }
}
