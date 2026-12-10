//! Tests of partitioned tables and inheritance children (wave 4, Part C, spec §4): children planned
//! with their own indexes (C1).

#[pgrx::pg_schema]
mod tests {
    use pgrx::prelude::*;

    use crate::diag_tests::tests::fields;

    /// docs_p(id, tenant, body), range-partitioned by id: four partitions of 2,500 rows (the first
    /// from MINVALUE) and a default one holding 500 more, words w0–w99, one bitbm25 index on body.
    fn docs_p() {
        Spi::run(
            "CREATE TABLE docs_p (id int, tenant int, body text) PARTITION BY RANGE (id);
             CREATE TABLE docs_p1 PARTITION OF docs_p FOR VALUES FROM (MINVALUE) TO (2500);
             CREATE TABLE docs_p2 PARTITION OF docs_p FOR VALUES FROM (2500) TO (5000);
             CREATE TABLE docs_p3 PARTITION OF docs_p FOR VALUES FROM (5000) TO (7500);
             CREATE TABLE docs_p4 PARTITION OF docs_p FOR VALUES FROM (7500) TO (10000);
             CREATE TABLE docs_pd PARTITION OF docs_p DEFAULT;
             INSERT INTO docs_p SELECT g, g % 10, 'w' || g % 100 || ' w' || g * 7 % 100 || ' w' || g * 13 % 100 FROM generate_series(0, 10499) g;",
        )
        .unwrap();
    }

    const LEAVES: [&str; 5] = ["docs_p1", "docs_p2", "docs_p3", "docs_p4", "docs_pd"];

    fn ids(sql: &str) -> Vec<i32> {
        let mut v: Vec<i32> = Spi::connect(|c| c.select(sql, None, &[]).unwrap().map(|r| r.get::<i32>(1).unwrap().unwrap()).collect());
        v.sort_unstable();
        v
    }

    /// The union of `sql` (a query naming `docs_p`) run over each of `tables` alone.
    fn union_of(sql: &str, from: &str, tables: &[&str]) -> Vec<i32> {
        let mut v: Vec<i32> = tables.iter().flat_map(|t| ids(&sql.replace(from, t))).collect();
        v.sort_unstable();
        v
    }

    fn explain(sql: &str) -> String {
        Spi::connect(|c| c.select(&format!("EXPLAIN (COSTS OFF) {sql}"), None, &[]).unwrap().map(|r| r.get::<String>(1).unwrap().unwrap()).collect::<Vec<_>>().join("\n"))
    }

    fn scans(plan: &str) -> usize {
        plan.matches("Custom Scan (bitbm25)").count()
    }

    /// `==>` over a partitioned table plans each partition with its own index under an Append; the
    /// rows are the union of each partition queried alone.
    #[pg_test]
    fn partitions_plan_children() {
        docs_p();
        Spi::run("CREATE INDEX docs_p_idx ON docs_p USING bitbm25 (body); ANALYZE docs_p").unwrap();
        let q = "SELECT id FROM docs_p WHERE body ==> 'w1'";
        let e = explain(q);
        assert!(e.contains("Append") && scans(&e) == 5, "{e}");
        for leaf in LEAVES {
            assert!(e.contains(&format!("on {leaf}")), "{leaf}: {e}");
        }
        let got = ids(q);
        assert!(!got.is_empty());
        assert_eq!(got, union_of(q, "docs_p", &LEAVES));
    }

    /// Postgres's pruning leaves one partition to scan; a filter no partition holds rows for
    /// returns nothing, with no error.
    #[pg_test]
    fn partition_pruning() {
        docs_p();
        Spi::run("CREATE INDEX docs_p_idx ON docs_p USING bitbm25 (body); ANALYZE docs_p").unwrap();
        let q = "SELECT id FROM docs_p WHERE body ==> 'w1' AND id < 2000";
        let e = explain(q);
        assert!(scans(&e) == 1 && e.contains("on docs_p1"), "{e}");
        let got = ids(q);
        assert!(!got.is_empty());
        assert_eq!(got, ids("SELECT id FROM docs_p1 WHERE body ==> 'w1' AND id < 2000"));
        assert!(ids("SELECT id FROM docs_p WHERE body ==> 'w1' AND id < 0").is_empty());
        // children proven empty (constraint exclusion with pruning off) keep their empty paths
        Spi::run("SET enable_partition_pruning = off; SET constraint_exclusion = on").unwrap();
        let q = "SELECT id FROM docs_p WHERE body ==> 'w1' AND id >= 2500 AND id < 5000";
        assert_eq!(ids(q), ids("SELECT id FROM docs_p2 WHERE body ==> 'w1'"));
    }

    /// A partition that is itself partitioned: its leaves are scanned.
    #[pg_test]
    fn intermediate_partitioned() {
        Spi::run(
            "CREATE TABLE docs_q (id int, tenant int, body text) PARTITION BY RANGE (id);
             CREATE TABLE docs_q1 PARTITION OF docs_q FOR VALUES FROM (MINVALUE) TO (5000);
             CREATE TABLE docs_q2 PARTITION OF docs_q FOR VALUES FROM (5000) TO (MAXVALUE) PARTITION BY LIST (tenant);
             CREATE TABLE docs_q2a PARTITION OF docs_q2 FOR VALUES IN (0, 1, 2, 3, 4);
             CREATE TABLE docs_q2b PARTITION OF docs_q2 DEFAULT;
             INSERT INTO docs_q SELECT g, g % 10, 'w' || g % 100 || ' w' || g * 7 % 100 FROM generate_series(0, 9999) g;
             CREATE INDEX docs_q_idx ON docs_q USING bitbm25 (body); ANALYZE docs_q",
        )
        .unwrap();
        let q = "SELECT id FROM docs_q WHERE body ==> 'w1'";
        let e = explain(q);
        assert!(scans(&e) == 3 && e.contains("on docs_q2a") && e.contains("on docs_q2b"), "{e}");
        assert_eq!(ids(q), union_of(q, "docs_q", &["docs_q1", "docs_q2a", "docs_q2b"]));
    }

    /// Traditional inheritance: the parent is a member of its own append relation, searched
    /// through its own index; without one, operator-without-index names it. A child its CHECK
    /// constraint excludes is skipped.
    #[pg_test]
    fn inheritance_children_planned() {
        Spi::run(
            "CREATE TABLE base (id int, tenant int, body text);
             CREATE TABLE c1 (CHECK (id > 300 AND id <= 600)) INHERITS (base); CREATE TABLE c2 () INHERITS (base);
             INSERT INTO base SELECT g, g % 10, 'w' || g % 100 || ' w' || g * 7 % 100 FROM generate_series(1, 300) g;
             INSERT INTO c1 SELECT g, g % 10, 'w' || g % 100 || ' w' || g * 7 % 100 FROM generate_series(301, 600) g;
             INSERT INTO c2 SELECT g, g % 10, 'w' || g % 100 || ' w' || g * 7 % 100 FROM generate_series(601, 900) g;
             CREATE INDEX c1_idx ON c1 USING bitbm25 (body); CREATE INDEX c2_idx ON c2 USING bitbm25 (body)",
        )
        .unwrap();
        let q = "SELECT id FROM base WHERE body ==> 'w1'";
        let f = fields(q);
        assert_eq!(f[1], "==> on base.body needs a bitbm25 index on that column", "{f:?}");
        assert!(f[3].ends_with("See bitbm25 error operator-without-index."), "{f:?}");
        Spi::run("CREATE INDEX base_idx ON base USING bitbm25 (body)").unwrap();
        let e = explain(q);
        assert!(e.contains("Append") && scans(&e) == 3, "{e}");
        let got = ids(q);
        assert!(!got.is_empty());
        let mut want = ids("SELECT id FROM ONLY base WHERE body ==> 'w1'");
        want.extend(ids("SELECT id FROM c1 WHERE body ==> 'w1'"));
        want.extend(ids("SELECT id FROM c2 WHERE body ==> 'w1'"));
        want.sort_unstable();
        assert_eq!(got, want);
        // c1's CHECK excludes it: two scans, its rows not among them
        let q = "SELECT id FROM base WHERE body ==> 'w1' AND id > 600";
        let e = explain(q);
        assert!(scans(&e) == 2 && !e.contains("on c1"), "{e}");
        assert_eq!(ids(q), ids("SELECT id FROM c2 WHERE body ==> 'w1'"));
    }

    /// R37: flattened UNION ALL arms are member relations too, but keep W3's behaviour (one table
    /// can stand in two arms): an outer `==>` over arms Postgres pulls up is refused as at W3. Arms
    /// with their own WHERE are never pulled up (an append member can't carry quals), so each is
    /// planned as its own query, as at W3; `OFFSET 0` in each arm does the same.
    #[pg_test]
    fn union_all_arms_unchanged() {
        Spi::run(
            "CREATE TABLE t (id int, body text);
             INSERT INTO t SELECT g, 'w' || g % 100 || ' w' || g * 7 % 100 FROM generate_series(1, 2000) g;
             CREATE INDEX t_idx ON t USING bitbm25 (body)",
        )
        .unwrap();
        let f = fields("SELECT id FROM (SELECT id, body FROM t UNION ALL SELECT id, body FROM t) u WHERE body ==> 'w1'");
        assert_eq!((f[0].as_str(), f[1].as_str()), ("0A000", "==> can only be used with a bitbm25 index scan"), "{f:?}");
        assert!(f[3].ends_with("See bitbm25 error operator-without-index."), "{f:?}");
        let mut want = ids("SELECT id FROM t WHERE body ==> 'w1'");
        want.extend(ids("SELECT id FROM t WHERE body ==> 'w2'"));
        want.sort_unstable();
        assert!(!want.is_empty());
        let e = explain("SELECT id FROM t WHERE body ==> 'w1' UNION ALL SELECT id FROM t WHERE body ==> 'w2'");
        assert!(e.contains("Append") && scans(&e) == 2, "{e}");
        assert_eq!(ids("SELECT id FROM t WHERE body ==> 'w1' UNION ALL SELECT id FROM t WHERE body ==> 'w2'"), want);
        assert_eq!(ids("(SELECT id FROM t WHERE body ==> 'w1' OFFSET 0) UNION ALL (SELECT id FROM t WHERE body ==> 'w2' OFFSET 0)"), want);
    }

    /// Children get 0b's filter-only paths, competing on cost as a base relation's do.
    #[pg_test]
    fn children_filter_only_paths() {
        Spi::run(
            "CREATE TABLE fp (id int, n int, body text) PARTITION BY RANGE (id);
             CREATE TABLE fp1 PARTITION OF fp FOR VALUES FROM (MINVALUE) TO (1000);
             CREATE TABLE fp2 PARTITION OF fp FOR VALUES FROM (1000) TO (2000);
             CREATE TABLE fp3 PARTITION OF fp FOR VALUES FROM (2000) TO (MAXVALUE);
             INSERT INTO fp SELECT g, g % 50, 'w' || g % 100 FROM generate_series(0, 2999) g;
             CREATE INDEX fp_idx ON fp USING bitbm25 (body, n); ANALYZE fp;
             CREATE TABLE fp_plain AS SELECT * FROM fp",
        )
        .unwrap();
        crate::scan::plan::LAST_PATHS.with(|p| p.borrow_mut().clear());
        explain("SELECT id FROM fp WHERE n = 5");
        let paths = crate::scan::plan::LAST_PATHS.with(|p| p.borrow().clone());
        assert_eq!(paths.iter().filter(|p| p.as_str() == "bitbm25 Row").count(), 3, "{paths:?}");
        let got = ids("SELECT id FROM fp WHERE n = 5");
        assert_eq!(got.len(), 60);
        assert_eq!(got, ids("SELECT id FROM fp_plain WHERE n = 5"));
    }

    /// A partition with no bitbm25 index (the parent's made ON ONLY, one partition left out)
    /// raises operator-without-index naming it.
    #[pg_test]
    fn unindexed_partition_raises() {
        docs_p();
        Spi::run(
            "CREATE INDEX docs_p_idx ON ONLY docs_p USING bitbm25 (body);
             CREATE INDEX ON docs_p1 USING bitbm25 (body); CREATE INDEX ON docs_p2 USING bitbm25 (body);
             CREATE INDEX ON docs_p3 USING bitbm25 (body); CREATE INDEX ON docs_pd USING bitbm25 (body)",
        )
        .unwrap();
        let f = fields("SELECT id FROM docs_p WHERE body ==> 'w1'");
        assert_eq!((f[0].as_str(), f[1].as_str()), ("42704", "==> on docs_p4.body needs a bitbm25 index on that column"), "{f:?}");
        assert!(f[3].starts_with("CREATE INDEX ON docs_p4 USING bitbm25 (body)") && f[3].ends_with("See bitbm25 error operator-without-index."), "{f:?}");
        // pruned away, it isn't planned
        assert!(!ids("SELECT id FROM docs_p WHERE body ==> 'w1' AND id < 7500").is_empty());
    }

    /// The count mode stays single-relation: Postgres's Aggregate over the Append of row scans,
    /// exact.
    #[pg_test]
    fn count_over_partitions() {
        docs_p();
        Spi::run("CREATE INDEX docs_p_idx ON docs_p USING bitbm25 (body); ANALYZE docs_p").unwrap();
        let q = "SELECT count(*) FROM docs_p WHERE body ==> 'w1'";
        let e = explain(q);
        assert!(e.contains("Aggregate") && e.contains("Append") && scans(&e) == 5 && !e.contains("bitbm25 count"), "{e}");
        let n: i64 = Spi::get_one(q).unwrap().unwrap();
        let want: i64 = LEAVES.iter().map(|l| Spi::get_one::<i64>(&q.replace("docs_p", l)).unwrap().unwrap()).sum();
        assert!(want > 0);
        assert_eq!(n, want);
    }

    /// Row-level security on the parent governs its children's scans (Postgres applies the
    /// parent's policies, and a child's RTE carries none of its own): the matcher over an
    /// expression index is refused, estimates tell nothing of hidden rows, and the engine counters
    /// are hidden; a role with SELECT on the parent alone sees the counters without a policy.
    #[pg_test]
    fn partition_row_security() {
        Spi::run(
            "CREATE TABLE rx (n int, note text) PARTITION BY LIST (n);
             CREATE TABLE rx_a PARTITION OF rx FOR VALUES IN (0, 1, 2); CREATE TABLE rx_b PARTITION OF rx DEFAULT;
             INSERT INTO rx SELECT i % 5, 'n' FROM generate_series(1, 50) i;
             CREATE INDEX rx_idx ON rx USING bitbm25 (((100 / n)::text)) WHERE n <> 0;
             ALTER TABLE rx ENABLE ROW LEVEL SECURITY; CREATE POLICY nz ON rx USING (n <> 0);
             CREATE ROLE bitbm25_prx; GRANT SELECT ON rx TO bitbm25_prx; GRANT USAGE ON SCHEMA bitbm25 TO bitbm25_prx",
        )
        .unwrap();
        Spi::run("SET ROLE bitbm25_prx").unwrap();
        let f = fields("SELECT count(*) FROM rx WHERE ((100 / n)::text ==> '25') OR note = 'x'");
        assert_eq!(f[1], "a matcher scan over an expression or partial index under row-level security is not supported yet", "{f:?}");
        Spi::run("RESET ROLE").unwrap();
        Spi::run(
            "CREATE TABLE h (id int, body text, secret bool) PARTITION BY RANGE (id);
             CREATE TABLE h1 PARTITION OF h FOR VALUES FROM (MINVALUE) TO (2500); CREATE TABLE h2 PARTITION OF h FOR VALUES FROM (2500) TO (MAXVALUE);
             INSERT INTO h SELECT i, CASE WHEN i % 10 = 0 THEN 'hiddenterm common' ELSE 'common' END, i % 10 = 0 FROM generate_series(1, 5000) i;
             CREATE INDEX h_idx ON h USING bitbm25 (body); ANALYZE h;
             CREATE ROLE bitbm25_ph; GRANT SELECT ON h TO bitbm25_ph; GRANT USAGE ON SCHEMA bitbm25 TO bitbm25_ph",
        )
        .unwrap();
        let rows = |sql: &str| -> f64 {
            fn find(n: &serde_json::Value) -> Option<f64> {
                if n.get("Custom Plan Provider").and_then(|p| p.as_str()) == Some("bitbm25") {
                    return n.get("Plan Rows")?.as_f64();
                }
                n.get("Plans")?.as_array()?.iter().find_map(find)
            }
            let plan = Spi::get_one::<pgrx::Json>(&format!("EXPLAIN (FORMAT JSON) {sql}")).unwrap().unwrap().0;
            find(&plan[0]["Plan"]).unwrap_or_else(|| panic!("no bitbm25 node: {plan}"))
        };
        let counters = |sql: &str| Spi::connect(|c| c.select(&format!("EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF) {sql}"), None, &[]).unwrap().map(|r| r.get::<String>(1).unwrap().unwrap()).collect::<Vec<_>>().join("\n"));
        let (hq, aq) = ("SELECT * FROM h WHERE body ==> 'hiddenterm'", "SELECT * FROM h WHERE body ==> 'absentterm'");
        // no policy: the role with SELECT on the parent only sees the real estimate and the counters
        Spi::run("SET ROLE bitbm25_ph").unwrap();
        assert!(rows(hq) > 5.0 * rows(aq), "{} vs {}", rows(hq), rows(aq));
        let text = counters(hq);
        assert!(text.contains("Rows Scored") && !text.contains("Engine Counters"), "{text}");
        Spi::run("RESET ROLE; ALTER TABLE h ENABLE ROW LEVEL SECURITY; CREATE POLICY open ON h USING (NOT secret); SET ROLE bitbm25_ph").unwrap();
        assert_eq!(rows(hq), rows(aq), "a hidden-only term and an absent one estimate alike");
        let text = counters(hq);
        assert!(text.contains("Engine Counters: hidden (row-level security)") && !text.contains("Rows Scored"), "{text}");
    }
}
