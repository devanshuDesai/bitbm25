//! Tests of partitioned tables and inheritance children (wave 4, Part C, spec §4): children planned
//! with their own indexes (C1), scores bound by (tableoid, ctid) (C2), global statistics (C3), and
//! the parent rule's root in a flattened UNION ALL (the security finding after C3).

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
        assert_eq!((f[0].as_str(), f[1].as_str()), ("0A000", "==> has no bitbm25 index to read its left side with"), "{f:?}");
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

    fn counts(plan: &str) -> usize {
        plan.matches("Custom Scan (bitbm25 count)").count()
    }

    /// `SELECT what FROM table WHERE cond` equals the same over the rows themselves, and counts
    /// `scans` partitions in their indexes. (`what` can end in a HAVING, after a `|`.)
    fn check_count(what: &str, table: &str, cond: &str, scans: usize) {
        let (what, having) = what.split_once('|').unwrap_or((what, ""));
        let sql = format!("SELECT {what} FROM {table} WHERE {cond} {having}");
        let e = explain(&sql);
        assert_eq!(counts(&e), scans, "{sql}: {e}");
        let text = |sql: &str| Spi::get_one::<String>(&format!("SELECT (SELECT r::text FROM ({sql}) r)")).unwrap();
        assert_eq!(text(&sql), text(&format!("SELECT {what} FROM (SELECT * FROM {table} WHERE {cond} OFFSET 0) s {having}")), "{sql}");
    }

    /// A count over a partitioned table is each partition's own, from its index, added up by
    /// Postgres: with every row visible, and with new, deleted and updated rows.
    #[pg_test]
    fn count_over_partitions() {
        docs_p();
        Spi::run("CREATE INDEX docs_p_idx ON docs_p USING bitbm25 (body, id); ANALYZE docs_p").unwrap();
        let q = "SELECT count(*) FROM docs_p WHERE body ==> 'w1'";
        let e = explain(q);
        assert!(e.contains("Aggregate") && e.contains("Append") && scans(&e) == 0, "{e}");
        let each: i64 = LEAVES.iter().map(|l| Spi::get_one::<i64>(&q.replace("docs_p", l)).unwrap().unwrap()).sum();
        assert!(each > 0);
        assert_eq!(Spi::get_one::<i64>(q).unwrap(), Some(each));
        for round in 0..2 {
            for (what, cond, scans) in [
                ("count(*)", "body ==> 'w1'", 5),
                ("count(*)", "body ==> 'nosuchword'", 0), // too few matches to be worth it
                ("count(*) + 1 AS n, count(id) AS ids", "body ==> 'w1 OR w2'", 5),
                ("count(*)|HAVING count(*) > 100000", "body ==> 'w1'", 5),
                ("count(*)|HAVING count(id) > 10", "body ==> 'w1'", 5),
                ("count(*)", "body ==> 'w1' AND id < 2500", 1),
                ("count(*)", "body ==> 'w1' AND id BETWEEN 2600 AND 5100", 2),
                ("count(tenant)", "body ==> 'w1'", 0), // tenant isn't in the index
                ("count(*)", "body ==> 'w1' AND tenant = 1", 0),
                ("count(DISTINCT id)", "body ==> 'w1'", 0),
                ("count(*), max(id)", "body ==> 'w1'", 0),
            ] {
                check_count(what, "docs_p", cond, scans);
            }
            if round == 0 {
                Spi::run(
                    "INSERT INTO docs_p SELECT g, 1, 'w1 new' FROM generate_series(100, 12000, 7) g; DELETE FROM docs_p WHERE id % 11 = 0;
                     UPDATE docs_p SET body = 'w1 changed' WHERE id % 13 = 0; UPDATE docs_p SET id = id + 5000 WHERE id BETWEEN 10 AND 90",
                )
                .unwrap();
            }
        }
        assert_ne!(Spi::get_one::<i64>(q).unwrap(), Some(each));
        let filtered = "SELECT count(*) FILTER (WHERE body ==> 'w2') FROM docs_p WHERE body ==> 'w1'";
        assert_eq!(counts(&explain(filtered)), 0);
        assert_eq!(Spi::get_one::<i64>(filtered).unwrap(), Spi::get_one::<i64>("SELECT count(*) FROM docs_p WHERE body ==> 'w1 AND w2'").unwrap());
        let e = verbose("SELECT count(*) FROM docs_p WHERE body ==> 'w1' HAVING count(id) > 10");
        assert!(e.contains("PARTIAL count(") && e.contains("Filter: (count("), "{e}");
        Spi::run("SET LOCAL enable_partition_pruning = off").unwrap();
        check_count("count(*)", "docs_p", "body ==> 'w1 OR w2 OR w3' AND id < 2500", 5);
        // beside the paths of Postgres's own partitionwise aggregation
        Spi::run("SET LOCAL enable_partitionwise_aggregate = on").unwrap();
        check_count("count(*), count(id)", "docs_p", "body ==> 'w1'", 5);
        check_count("count(*), max(id)", "docs_p", "body ==> 'w1'", 0);
        Spi::run("SET LOCAL bitbm25.enable_aggregate_scan = off").unwrap();
        check_count("count(*)", "docs_p", "body ==> 'w1'", 0);
    }

    /// A partition without an index of its own, and every kind of partition that is counted: of
    /// another column order, partitioned itself, empty.
    #[pg_test]
    fn count_over_unlike_partitions() {
        Spi::run(
            "CREATE TABLE m (id int, body text, k int) PARTITION BY LIST (k);
             CREATE TABLE m1 (k int, dropped int, body text, id int); ALTER TABLE m1 DROP COLUMN dropped; ALTER TABLE m ATTACH PARTITION m1 FOR VALUES IN (1);
             CREATE TABLE m2 PARTITION OF m FOR VALUES IN (2) PARTITION BY RANGE (id);
             CREATE TABLE m2a PARTITION OF m2 FOR VALUES FROM (MINVALUE) TO (300); CREATE TABLE m2b PARTITION OF m2 FOR VALUES FROM (300) TO (MAXVALUE);
             CREATE TABLE m3 PARTITION OF m FOR VALUES IN (3);
             INSERT INTO m SELECT g, 'w' || g % 7 || ' w' || g % 5, 1 + g % 2 FROM generate_series(1, 1000) g;
             CREATE INDEX m_idx ON m USING bitbm25 (body, k, id); ANALYZE m",
        )
        .unwrap();
        for (what, table, cond, scans) in [
            ("count(*)", "m", "body ==> 'w1'", 4),
            ("count(id)", "m", "body ==> 'w1' AND k = 2", 2),
            ("count(*)", "m", "body ==> 'w1' AND k = 2 AND id > 500", 1),
            ("count(*)", "m", "body ==> 'w1' AND k = 3", 0), // an empty table's row scan is as cheap
            ("count(*)", "m2", "body ==> 'w1 AND NOT w4'", 2),
        ] {
            check_count(what, table, cond, scans);
        }
        // no partition is left: Postgres's own answer
        assert_eq!(Spi::get_one::<i64>("SELECT count(*) FROM m WHERE body ==> 'w1' AND k = 9").unwrap(), Some(0));
        // `==>` needs an index in every partition, a filter doesn't: the plan falls back whole
        Spi::run("CREATE TABLE n (id int, k int) PARTITION BY LIST (k); CREATE TABLE n1 PARTITION OF n FOR VALUES IN (1); CREATE TABLE n2 PARTITION OF n FOR VALUES IN (2);
                  INSERT INTO n SELECT g, 1 + g % 2 FROM generate_series(1, 1000) g; CREATE INDEX n1_i ON n1 USING bitbm25 (id); ANALYZE n; SET LOCAL enable_seqscan = off").unwrap();
        check_count("count(*)", "n", "id < 100", 0);
    }

    /// A generic plan leaves out, as it starts, the partitions its parameters rule out, and under a
    /// nested loop counts anew for each outer row.
    #[pg_test]
    fn count_over_partitions_with_parameters() {
        docs_p();
        Spi::run(
            "CREATE INDEX docs_p_idx ON docs_p USING bitbm25 (body, id); ANALYZE docs_p; SET LOCAL plan_cache_mode = force_generic_plan;
             PREPARE c(int) AS SELECT count(*) FROM docs_p WHERE body ==> 'w1 OR w2 OR w3' AND id >= $1",
        )
        .unwrap();
        let check = |from: &str, scans: usize, removed: usize| {
            let e = explain(&format!("EXECUTE c({from})"));
            assert!(counts(&e) == scans && scans + removed == 5 && (removed == 0 || e.contains(&format!("Subplans Removed: {removed}"))), "{from}: {e}");
            let want = Spi::get_one::<i64>(&format!("SELECT count(*) FROM (SELECT id FROM docs_p WHERE body ==> 'w1 OR w2 OR w3' OFFSET 0) s WHERE id >= {from}")).unwrap();
            assert_eq!(Spi::get_one::<i64>(&format!("EXECUTE c({from})")).unwrap(), want, "{from}");
        };
        check("0", 5, 0);
        check("2600", 4, 1);
        check("7600", 2, 3);
        check("NULL", 0, 5); // none is left
        let q = "SELECT string_agg(n::text, ',' ORDER BY g) FROM generate_series(0, 9000, 1500) g, LATERAL (SELECT count(*) AS n FROM docs_p WHERE body ==> 'w1 OR w2 OR w3' AND id >= g) c";
        let e = explain(q);
        assert_eq!(counts(&e), 5, "{e}");
        let want = "SELECT string_agg(n::text, ',' ORDER BY g) FROM (SELECT g, count(id) AS n FROM generate_series(0, 9000, 1500) g
                    LEFT JOIN (SELECT id FROM docs_p WHERE body ==> 'w1 OR w2 OR w3' OFFSET 0) d ON id >= g GROUP BY g) c";
        assert_eq!(Spi::get_one::<String>(q).unwrap(), Spi::get_one::<String>(want).unwrap());
        // the cached plan follows the table's partitions
        let before = Spi::get_one::<i64>("EXECUTE c(0)").unwrap().unwrap();
        let gone = Spi::get_one::<i64>("SELECT count(*) FROM docs_p3 WHERE body ==> 'w1 OR w2 OR w3'").unwrap().unwrap();
        Spi::run("ALTER TABLE docs_p DETACH PARTITION docs_p3").unwrap();
        assert_eq!(Spi::get_one::<i64>("EXECUTE c(0)").unwrap(), Some(before - gone));
        assert!(gone > 0);
    }

    /// Under the parent's row-level security a count reads what its policies let through, and
    /// EXPLAIN hides what it hides for a single table.
    #[pg_test]
    fn count_over_partitions_row_security() {
        docs_p();
        Spi::run(
            // under row-level security the planner expects 0.5% of the rows to match: enough to count
            "INSERT INTO docs_p SELECT id, tenant, body FROM docs_p, generate_series(1, 3);
             CREATE INDEX docs_p_idx ON docs_p USING bitbm25 (body, id); ANALYZE docs_p; ALTER TABLE docs_p ENABLE ROW LEVEL SECURITY;
             CREATE POLICY few ON docs_p USING (id % 2 = 0); CREATE ROLE bitbm25_pc; GRANT SELECT ON docs_p TO bitbm25_pc; GRANT USAGE ON SCHEMA bitbm25 TO bitbm25_pc;
             SET ROLE bitbm25_pc",
        )
        .unwrap();
        check_count("count(*)", "docs_p", "body ==> 'w1'", 0);
        // a policy the index could test itself is Postgres's to test all the same
        Spi::run("RESET ROLE; DROP POLICY few ON docs_p; CREATE POLICY few ON docs_p USING (id > 100); SET ROLE bitbm25_pc").unwrap();
        check_count("count(*)", "docs_p", "body ==> 'w1'", 0);
        // through the parent, a partition's own policy doesn't count
        Spi::run("RESET ROLE; ALTER TABLE docs_p2 ENABLE ROW LEVEL SECURITY; CREATE POLICY nothing ON docs_p2 USING (false)").unwrap();
        Spi::run("DROP POLICY few ON docs_p; CREATE POLICY all_rows ON docs_p USING (true); SET ROLE bitbm25_pc").unwrap();
        check_count("count(*)", "docs_p", "body ==> 'w1'", 5);
        let e = analyzed("SELECT count(*) FROM docs_p WHERE body ==> 'w1'");
        assert!(e.matches("Engine Counters: hidden (row-level security)").count() == 5 && !e.contains("Rows Scored"), "{e}");
        Spi::run("RESET ROLE").unwrap();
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

    // ---- C2: scores over partitions, bound by (tableoid, ctid) ----

    /// (id, score bits) of `sql`'s rows (an int id, then a real score), sorted by id.
    fn id_scores(sql: &str) -> Vec<(i32, u32)> {
        let mut v: Vec<(i32, u32)> = Spi::connect(|c| c.select(sql, None, &[]).unwrap().map(|r| (r.get::<i32>(1).unwrap().unwrap(), r.get::<f32>(2).unwrap().unwrap().to_bits())).collect());
        v.sort_unstable();
        v
    }

    /// `sql` (naming `from`) over each of `tables` alone, its (id, score bits) united.
    fn union_scores(sql: &str, from: &str, tables: &[&str]) -> Vec<(i32, u32)> {
        let mut v: Vec<(i32, u32)> = tables.iter().flat_map(|t| id_scores(&sql.replace(from, t))).collect();
        v.sort_unstable();
        v
    }

    fn indexed_docs_p() {
        docs_p();
        Spi::run("CREATE INDEX docs_p_idx ON docs_p USING bitbm25 (body); ANALYZE docs_p").unwrap();
    }

    fn verbose(sql: &str) -> String {
        Spi::connect(|c| c.select(&format!("EXPLAIN (VERBOSE, COSTS OFF) {sql}"), None, &[]).unwrap().map(|r| r.get::<String>(1).unwrap().unwrap()).collect::<Vec<_>>().join("\n"))
    }

    /// The top 10 by score is Merge Append over each partition's ordered scan, each stopping at
    /// the LIMIT; rows and scores are the top 10 of the union of each partition's own query.
    #[pg_test]
    fn partition_top_k_merge_append() {
        indexed_docs_p();
        let q = "SELECT id, bitbm25.score(ctid) FROM docs_p WHERE body ==> 'w1' ORDER BY bitbm25.score(ctid) DESC LIMIT 10";
        let e = explain(q);
        assert!(e.contains("Limit") && e.contains("Merge Append") && scans(&e) == 5 && e.matches("Limit Hint: 10").count() == 5, "{e}");
        let got = id_scores(q);
        let all = union_scores("SELECT id, bitbm25.score(ctid) FROM docs_p WHERE body ==> 'w1'", "docs_p", &LEAVES);
        top_k_of(&got, &all, 10);
    }

    /// The lead's condition 3 on the top-k heap (D4): each partition's ordered scan holds its k
    /// rows' heap scaled by its rows/k, and the Limit takes k/Σrows of the Merge Append's run, so
    /// the top 10 over five partitions costs one table's top 10 (k rows' heap, wherever they are)
    /// plus each partition's open and search: not five heaps, which would add four of the table's.
    #[pg_test]
    fn partition_top_k_costs_one_heap() {
        indexed_docs_p();
        Spi::run("CREATE TABLE docs_s AS SELECT * FROM docs_p; CREATE INDEX docs_s_idx ON docs_s USING bitbm25 (body); ANALYZE docs_s; SET LOCAL enable_sort = off").unwrap();
        // (startup, total) of the first node of the plan of the top 10 over `t` whose line has `node`
        let cost = |t: &str, node: &str| -> (f64, f64) {
            let sql = format!("EXPLAIN SELECT id FROM {t} WHERE body ==> 'w1' ORDER BY bitbm25.score(ctid) DESC LIMIT 10");
            let plan: Vec<String> = Spi::connect(|c| c.select(&sql, None, &[]).unwrap().map(|r| r.get::<String>(1).unwrap().unwrap()).collect());
            let l = plan.iter().find(|l| l.contains(node)).unwrap_or_else(|| panic!("no {node}: {plan:?}"));
            let c = l[l.find("cost=").unwrap() + 5..].split(' ').next().unwrap();
            let (a, b) = c.split_once("..").unwrap();
            (a.parse().unwrap(), b.parse().unwrap())
        };
        let (one, one_scan) = (cost("docs_s", "Limit").1, cost("docs_s", "Custom Scan").0);
        // the Limit's share of one scan's run: its ten rows' heap and passes
        let heap_k = one - one_scan;
        let merge = cost("docs_p", "Merge Append").0;
        let five = cost("docs_p", "Limit").1;
        assert!(heap_k > 0.0 && five - one < 2.0 * heap_k, "five partitions {five}, one table {one} (its ten rows {heap_k}; five heaps would add {})", 4.0 * heap_k);
        // M-5: the Limit's share of the Merge Append's run (past every partition's first pass) is
        // the row-weighted mean of the partitions' ten-row heaps, each on its partition's pages,
        // fewer than the table's: at most one table's ten rows (and the merge's comparisons), and
        // more than half of them (a model charging two heaps, or prorating each partition's every
        // match, fails one side)
        let share = five - merge;
        assert!(share <= 1.05 * heap_k && share > 0.5 * heap_k, "the Limit's share of the Merge Append {share}, one table's {heap_k}");
    }

    /// M-4: partitioned tables qualify for decision 25's option C (the query's one base relation
    /// is the parent): with the switch on, a generic top k plans each partition without its
    /// unordered scan, the ordered ones under a Merge Append; off, every partition's unordered scan
    /// is offered too. (At the default selectivity both plan the Merge Append, so the paths show
    /// it.)
    #[pg_test]
    fn partition_generic_order_pushdown() {
        indexed_docs_p();
        let paths = |on: bool| -> Vec<String> {
            Spi::run(&format!(
                "SET LOCAL plan_cache_mode = force_generic_plan; SET LOCAL bitbm25.enable_generic_order_pushdown = {};
                 PREPARE g(text) AS SELECT id FROM docs_p WHERE body ==> $1 ORDER BY bitbm25.score(ctid) DESC LIMIT 10",
                if on { "on" } else { "off" }
            ))
            .unwrap();
            crate::scan::plan::LAST_PATH_COSTS.with(|p| p.borrow_mut().clear());
            let e = explain("EXECUTE g('w1')");
            assert!(e.contains("Merge Append") && e.matches("Sort Keys: score DESC").count() == 5, "{e}");
            Spi::run("DEALLOCATE g").unwrap();
            crate::scan::plan::LAST_PATH_COSTS.with(|p| p.borrow().iter().map(|x| x.0.clone()).collect())
        };
        let count = |p: &[String], t: &str| p.iter().filter(|x| *x == t).count();
        let (off, on) = (paths(false), paths(true));
        assert_eq!((count(&off, "bitbm25 Row"), count(&off, "bitbm25 Row ordered")), (5, 5), "off: {off:?}");
        assert_eq!((count(&on, "bitbm25 Row"), count(&on, "bitbm25 Row ordered")), (0, 5), "on: {on:?}");
    }

    /// `got` is a top `k` of `all` by score: `k` rows, none twice, each with its own score in
    /// `all`, the same multiset of scores as `all`'s best `k`, and every row scoring above the
    /// k-th is in it (rows tied at the k-th may be any of them).
    fn top_k_of(got: &[(i32, u32)], all: &[(i32, u32)], k: usize) {
        assert_eq!(got.len(), k, "{got:?}");
        let mut seen = std::collections::BTreeSet::new();
        for r in got {
            assert!(seen.insert(r.0), "{} twice", r.0);
            assert!(all.contains(r), "{r:?} is not a row with its own score");
        }
        let mut best: Vec<f32> = all.iter().map(|r| f32::from_bits(r.1)).collect();
        best.sort_by(|a, b| b.total_cmp(a));
        let mut mine: Vec<f32> = got.iter().map(|r| f32::from_bits(r.1)).collect();
        mine.sort_by(|a, b| b.total_cmp(a));
        assert_eq!(mine, best[..k].to_vec());
        for r in all.iter().filter(|r| f32::from_bits(r.1) > best[k - 1]) {
            assert!(got.contains(r), "{r:?} scores above the k-th and is missing");
        }
    }

    /// Scores anywhere a query reads them, each row its partition's own score (bit for bit). Under
    /// C1's binding (54446c9: `c2-red18.log`, each statement also run alone) every statement here
    /// raised `bitbm25.score can't find the scan it belongs to`.
    #[pg_test]
    fn partition_scores_everywhere() {
        indexed_docs_p();
        let base = "SELECT id, bitbm25.score(ctid) FROM docs_p WHERE body ==> 'w1'";
        let all = union_scores(base, "docs_p", &LEAVES);
        assert!(all.len() > 100);
        // the select list
        assert_eq!(id_scores(base), all);
        // only in ORDER BY: the order of the union by (score desc, id)
        let order: Vec<i32> = Spi::connect(|c| c.select("SELECT id FROM docs_p WHERE body ==> 'w1' ORDER BY bitbm25.score(ctid) DESC, id", None, &[]).unwrap().map(|r| r.get::<i32>(1).unwrap().unwrap()).collect());
        let mut want = all.clone();
        want.sort_by(|a, b| f32::from_bits(b.1).total_cmp(&f32::from_bits(a.1)).then(a.0.cmp(&b.0)));
        assert_eq!(order, want.iter().map(|r| r.0).collect::<Vec<_>>());
        // a window function's order
        let ranks: Vec<(i32, i64)> = Spi::connect(|c| c.select("SELECT id, rank() OVER (ORDER BY bitbm25.score(ctid) DESC) FROM docs_p WHERE body ==> 'w1' ORDER BY id", None, &[]).unwrap().map(|r| (r.get::<i32>(1).unwrap().unwrap(), r.get::<i64>(2).unwrap().unwrap())).collect());
        for (id, rank) in ranks {
            let s = f32::from_bits(all.iter().find(|r| r.0 == id).unwrap().1);
            assert_eq!(rank, 1 + all.iter().filter(|r| f32::from_bits(r.1) > s).count() as i64, "{id}");
        }
        // an aggregate grouped by another column
        let maxes: Vec<(i32, u32)> = id_scores("SELECT tenant, max(bitbm25.score(ctid)) FROM docs_p WHERE body ==> 'w1' GROUP BY tenant");
        assert!(!maxes.is_empty());
        for (tenant, m) in maxes {
            let want = all.iter().filter(|r| r.0 % 10 == tenant).map(|r| f32::from_bits(r.1)).fold(f32::MIN, f32::max);
            assert_eq!(m, want.to_bits(), "tenant {tenant}");
        }
        // read at an outer level
        assert_eq!(id_scores("SELECT * FROM (SELECT id, bitbm25.score(ctid) s FROM docs_p WHERE body ==> 'w1') q WHERE s > 0"), all);
        // under an intermediate partitioned table
        Spi::run(
            "CREATE TABLE docs_q (id int, tenant int, body text) PARTITION BY RANGE (id);
             CREATE TABLE docs_q1 PARTITION OF docs_q FOR VALUES FROM (MINVALUE) TO (5000);
             CREATE TABLE docs_q2 PARTITION OF docs_q FOR VALUES FROM (5000) TO (MAXVALUE) PARTITION BY LIST (tenant);
             CREATE TABLE docs_q2a PARTITION OF docs_q2 FOR VALUES IN (0, 1, 2, 3, 4);
             CREATE TABLE docs_q2b PARTITION OF docs_q2 DEFAULT;
             INSERT INTO docs_q SELECT g, g % 10, 'w' || g % 100 || ' w' || g * 7 % 100 || ' w' || g * 3 % 100 FROM generate_series(0, 9999) g;
             CREATE INDEX docs_q_idx ON docs_q USING bitbm25 (body); ANALYZE docs_q",
        )
        .unwrap();
        let q = "SELECT id, bitbm25.score(ctid) FROM docs_q WHERE body ==> 'w1'";
        let want = union_scores(q, "docs_q", &["docs_q1", "docs_q2a", "docs_q2b"]);
        assert_eq!(id_scores(q), want);
        let top = id_scores(&format!("{q} ORDER BY bitbm25.score(ctid) DESC LIMIT 7"));
        top_k_of(&top, &want, 7);
    }

    /// Two partitions' rows at the same ctid, with different scores: each row gets its own.
    #[pg_test]
    fn equal_ctids_across_partitions() {
        Spi::run(
            "CREATE TABLE eq (id int, body text) PARTITION BY LIST (id);
             CREATE TABLE eq1 PARTITION OF eq FOR VALUES IN (1, 3, 4, 5); CREATE TABLE eq2 PARTITION OF eq FOR VALUES IN (2, 6, 7, 8);
             INSERT INTO eq VALUES (1, 'apple pie'), (2, 'apple tart'), (3, 'apple'), (4, 'apple crumble'), (5, 'pear'), (6, 'plum'), (7, 'fig'), (8, 'kiwi');
             CREATE INDEX eq_idx ON eq USING bitbm25 (body)",
        )
        .unwrap();
        let rows: Vec<(String, i32, f32)> = Spi::connect(|c| c.select("SELECT ctid::text, id, bitbm25.score(ctid) FROM eq WHERE body ==> 'apple'", None, &[]).unwrap().map(|r| (r.get::<String>(1).unwrap().unwrap(), r.get::<i32>(2).unwrap().unwrap(), r.get::<f32>(3).unwrap().unwrap())).collect());
        let at = |id: i32| rows.iter().find(|r| r.1 == id).unwrap_or_else(|| panic!("{id}: {rows:?}")).clone();
        let (a, b) = (at(1), at(2));
        assert_eq!((a.0.as_str(), b.0.as_str()), ("(0,1)", "(0,1)"), "{rows:?}");
        assert_ne!(a.2.to_bits(), b.2.to_bits(), "{rows:?}");
        let mut got = id_scores("SELECT id, bitbm25.score(ctid) FROM eq WHERE body ==> 'apple'");
        got.sort_unstable();
        assert_eq!(got, union_scores("SELECT id, bitbm25.score(ctid) FROM eq WHERE body ==> 'apple'", " eq ", &[" eq1 ", " eq2 "]));
    }

    /// A score with options over partitions: each partition's own variant.
    #[pg_test]
    fn variant_scores_over_partitions() {
        indexed_docs_p();
        // docs_p's bodies are three distinct words, so a one-word query scores its idf whatever
        // k1 and b are; longer rows repeating w1, in the first partition and the default one,
        // make k1 matter
        Spi::run("INSERT INTO docs_p SELECT g, 0, 'w1 w1 w2 w3 w4 w5 w6' FROM generate_series(-5, -1) g UNION ALL SELECT g, 0, 'w1 w1 w1 w9' FROM generate_series(10600, 10604) g").unwrap();
        let q = "SELECT id, bitbm25.score(ctid, dense_ratio => NULL, k1 => 2) FROM docs_p WHERE body ==> 'w1'";
        let v = verbose(q);
        assert!(v.contains("score_variant_bound_part"), "{v}");
        let got = id_scores(q);
        assert_eq!(got, union_scores(q, "docs_p", &LEAVES));
        assert_ne!(got, id_scores("SELECT id, bitbm25.score(ctid) FROM docs_p WHERE body ==> 'w1'"), "k1 => 2 changes the scores");
        // explain_score too: each row's own partition's
        let ex = |sql: &str| -> Vec<(i32, String)> {
            let mut v: Vec<(i32, String)> = Spi::connect(|c| c.select(sql, None, &[]).unwrap().map(|r| (r.get::<i32>(1).unwrap().unwrap(), r.get::<pgrx::JsonB>(2).unwrap().unwrap().0.to_string())).collect());
            v.sort();
            v
        };
        let e = "SELECT id, bitbm25.explain_score(ctid) FROM docs_p WHERE body ==> 'w1' AND id % 97 = 0";
        assert!(verbose(e).contains("explain_score_bound_part"), "{}", verbose(e));
        let mut want: Vec<(i32, String)> = LEAVES.iter().flat_map(|l| ex(&e.replace("docs_p", l))).collect();
        want.sort();
        assert!(!want.is_empty());
        assert_eq!(ex(e), want);
    }

    /// R14: max_score over a partitioned table compares scores of different collections: refused.
    #[pg_test]
    fn max_score_over_partitions_refused() {
        indexed_docs_p();
        let f = fields("SELECT id, bitbm25.max_score(ctid) FROM docs_p WHERE body ==> 'w1'");
        assert_eq!(f[0], "0A000", "{f:?}");
        assert!(f[1].contains("max_score") && f[3].ends_with("See bitbm25 error query-unsupported."), "{f:?}");
    }

    /// Functions' rule stands (its final review M4: a partitioned index is skipped): an explicit
    /// query highlights standalone; with none, highlight-no-query, never not-a-bitbm25-index.
    #[pg_test]
    fn highlight_over_partitions() {
        indexed_docs_p();
        let hl: String = Spi::get_one("SELECT bitbm25.highlight(body, query => 'w1') FROM docs_p WHERE id = 1").unwrap().unwrap();
        assert_eq!(hl, "<b>w1</b> w7 w13");
        let f = fields("SELECT bitbm25.highlight(body) FROM docs_p WHERE body ==> 'w1'");
        assert!(f[3].ends_with("See bitbm25 error highlight-no-query."), "{f:?}");
    }

    /// Children carrying a score get no partial paths (a worker's scan would score with its
    /// own DSM statistics and the leader evaluates the bound call); without one, Parallel Append
    /// over parallel children.
    #[pg_test]
    fn no_partial_paths_for_scored_children() {
        Spi::run(
            "CREATE TABLE pp (id int, body text) PARTITION BY RANGE (id);
             CREATE TABLE pp1 PARTITION OF pp FOR VALUES FROM (MINVALUE) TO (5000); CREATE TABLE pp2 PARTITION OF pp FOR VALUES FROM (5000) TO (MAXVALUE);
             INSERT INTO pp SELECT g, 'w' || g % 100 || ' w' || g * 7 % 100 FROM generate_series(0, 9999) g;
             SET maintenance_work_mem = '64MB'; CREATE INDEX pp_idx ON pp USING bitbm25 (body) WITH (target_segment_count = 4); ANALYZE pp;
             SET max_parallel_workers_per_gather = 4; SET parallel_setup_cost = 0; SET parallel_tuple_cost = 0;
             SET min_parallel_table_scan_size = 0; SET bitbm25.max_parallel_workers = 4; SET bitbm25.parallel_min_matches = 0",
        )
        .unwrap();
        assert_eq!(crate::testing::manifest_of("pp1_body_idx").segments.len(), 4);
        let plain = "SELECT id FROM pp WHERE body ==> 'w1'";
        let e = explain(plain);
        assert!(e.contains("Parallel Append") && e.contains("Parallel Custom Scan (bitbm25)"), "{e}");
        let scored = "SELECT id, bitbm25.score(ctid) FROM pp WHERE body ==> 'w1'";
        let e = explain(scored);
        assert!(!e.contains("Parallel Custom Scan") && scans(&e) == 2, "{e}");
        let got = id_scores(scored);
        assert_eq!(got, union_scores(scored, " pp ", &[" pp1 ", " pp2 "]));
        let mut ids_plain = ids(plain);
        ids_plain.sort_unstable();
        assert_eq!(ids_plain, got.iter().map(|r| r.0).collect::<Vec<_>>());
    }

    // ---- C2: the parent's row-level security governs a scan reached through it ----

    /// rp(id, body) in partitions rp1 (ids 1-20) and rp2 (21-40), one index on the parent, and
    /// role bitbm25_prl with SELECT on rp alone. Row 1 holds `common zebra fish`, row 2 `rare
    /// zebra`, rows 3-10 plain words; rows 11-40 `common zebrafish`.
    fn rls_partitions() {
        Spi::run(
            "CREATE TABLE rp (id int, body text) PARTITION BY RANGE (id);
             CREATE TABLE rp1 PARTITION OF rp FOR VALUES FROM (MINVALUE) TO (21);
             CREATE TABLE rp2 PARTITION OF rp FOR VALUES FROM (21) TO (MAXVALUE);
             INSERT INTO rp SELECT g, CASE g WHEN 1 THEN 'common zebra fish' WHEN 2 THEN 'rare zebra' ELSE 'plain words ' || g END FROM generate_series(1, 10) g;
             INSERT INTO rp SELECT g, 'common zebrafish ' || g FROM generate_series(11, 40) g;
             CREATE INDEX rp_idx ON rp USING bitbm25 (body); ANALYZE rp;
             CREATE ROLE bitbm25_prl; GRANT USAGE ON SCHEMA bitbm25 TO bitbm25_prl; GRANT SELECT ON rp TO bitbm25_prl",
        )
        .unwrap();
    }

    /// (id, score, explain_score) of `sql`'s rows.
    fn id_json(sql: &str) -> Vec<(i32, f32, serde_json::Value)> {
        Spi::connect(|c| c.select(sql, None, &[]).unwrap().map(|r| (r.get::<i32>(1).unwrap().unwrap(), r.get::<f32>(2).unwrap().unwrap(), r.get::<pgrx::JsonB>(3).unwrap().unwrap().0)).collect())
    }

    /// `EXPLAIN ANALYZE`'s lines of `sql`.
    fn analyzed(sql: &str) -> String {
        Spi::connect(|c| c.select(&format!("EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF) {sql}"), None, &[]).unwrap().map(|r| r.get::<String>(1).unwrap().unwrap()).collect::<Vec<_>>().join("\n"))
    }

    /// `e` hides the statistics of every row (R38) and keeps the row's own numbers.
    fn assert_hidden(e: &serde_json::Value) {
        assert_eq!(e["hidden"], "row-level security", "{e}");
        for leaf in e["leaves"].as_array().unwrap() {
            for t in leaf["terms"].as_array().unwrap() {
                for k in ["df", "n", "avglen", "idf"] {
                    assert!(t[k].is_null(), "{k}: {e}");
                }
                for k in ["tf", "length", "weight", "k1", "b", "contribution"] {
                    assert!(t[k].is_number(), "{k}: {e}");
                }
            }
        }
    }

    /// Row-level security on the parent alone: a role it restricts reads the partitions through
    /// the parent under the parent's policy, so `explain_score` hides the statistics of every row
    /// there, as on a plain table (R38), the `dense_ratio` policy's explanation too. Before the
    /// fix the partition's own row-level security (none) decided, and the statistics showed.
    #[pg_test]
    fn explain_score_hidden_through_parent() {
        rls_partitions();
        Spi::run("ALTER TABLE rp ENABLE ROW LEVEL SECURITY; CREATE POLICY low ON rp USING (id <= 10)").unwrap();
        let sql = "SELECT id, bitbm25.score(ctid), bitbm25.explain_score(ctid) FROM rp WHERE body ==> 'zebra OR rare' ORDER BY id";
        let dense = "SELECT id, bitbm25.score(ctid, dense_ratio => 0.5), bitbm25.explain_score(ctid) FROM rp WHERE body ==> 'common OR rare' ORDER BY id";
        // the owner, whom row-level security doesn't restrict: nothing hidden
        for (_, _, e) in id_json(sql) {
            assert!(e.get("hidden").is_none(), "{e}");
            assert!(e["leaves"][0]["terms"][0]["df"].is_number(), "{e}");
        }
        assert!(id_json(dense).iter().all(|r| r.2.get("hidden").is_none()));
        Spi::run("SET ROLE bitbm25_prl").unwrap();
        let (rows, drows) = (id_json(sql), id_json(dense));
        Spi::run("RESET ROLE").unwrap();
        assert_eq!(rows.iter().map(|r| r.0).collect::<Vec<_>>(), [1, 2]);
        assert_eq!(drows.iter().map(|r| r.0).collect::<Vec<_>>(), [1, 2]);
        for (_, s, e) in &rows {
            assert_hidden(e);
            assert_eq!((e["value"].as_f64().unwrap() as f32).to_bits(), s.to_bits(), "{e}");
        }
        for (_, _, e) in &drows {
            assert_hidden(e);
        }
    }

    /// The reverse: row-level security on a partition alone. Read through its parent, Postgres
    /// applies the parent's policies only (none here), so every row reads and nothing is hidden:
    /// neither `explain_score`'s statistics nor the engine counters. Read directly, the
    /// partition's own policy applies, and both hide. The gate hides exactly what Postgres does.
    #[pg_test]
    fn child_policy_ignored_through_parent() {
        rls_partitions();
        Spi::run("ALTER TABLE rp1 ENABLE ROW LEVEL SECURITY; CREATE POLICY low ON rp1 USING (id <= 10); GRANT SELECT ON rp1 TO bitbm25_prl").unwrap();
        let through = "SELECT id, bitbm25.score(ctid), bitbm25.explain_score(ctid) FROM rp WHERE body ==> 'zebra OR rare OR zebrafish' ORDER BY id";
        let direct = through.replace(" rp ", " rp1 ");
        Spi::run("SET ROLE bitbm25_prl").unwrap();
        let (t, d) = (id_json(through), id_json(&direct));
        let (tc, dc) = (analyzed(through), analyzed(&direct));
        Spi::run("RESET ROLE").unwrap();
        assert_eq!(t.iter().map(|r| r.0).collect::<Vec<_>>(), [1, 2].into_iter().chain(11..=40).collect::<Vec<_>>());
        for (_, _, e) in &t {
            assert!(e.get("hidden").is_none(), "{e}");
            assert!(e["leaves"][0]["terms"][0]["df"].is_number(), "{e}");
        }
        assert!(tc.contains("Rows Scored") && !tc.contains("Engine Counters"), "{tc}");
        assert_eq!(d.iter().map(|r| r.0).collect::<Vec<_>>(), [1, 2]);
        for (_, _, e) in &d {
            assert_hidden(e);
        }
        assert!(dc.contains("Engine Counters: hidden (row-level security)") && !dc.contains("Rows Scored"), "{dc}");
    }

    /// `score_inspect` (as `explain_query`, `more_like_this`, `inspect` and the synonym functions)
    /// names an index directly. A partitioned table's index holds no rows and is refused, so it
    /// names a partition's, and Postgres's rules for reading that partition directly apply:
    /// SELECT on the partition, then the partition's own policies, not its parent's.
    #[pg_test]
    fn score_inspect_names_a_partition_index() {
        rls_partitions();
        Spi::run("ALTER TABLE rp ENABLE ROW LEVEL SECURITY; CREATE POLICY low ON rp USING (id <= 10)").unwrap();
        let q = |i: &str| format!("SELECT * FROM bitbm25.score_inspect('{i}', 'common rare^2', dense_ratio => 0.5)");
        let rows = |sql: &str| -> Vec<(String, Option<f32>, Option<String>)> {
            Spi::connect(|c| c.select(sql, None, &[]).unwrap().map(|r| (r.get::<String>(1).unwrap().unwrap(), r.get::<f32>(2).unwrap(), r.get::<String>(3).unwrap())).collect())
        };
        let owner = rows(&q("rp1_body_idx"));
        Spi::run("SET ROLE bitbm25_prl").unwrap();
        let parent = fields(&q("rp_idx"));
        let child = fields(&q("rp1_body_idx"));
        Spi::run("RESET ROLE; GRANT SELECT ON rp1 TO bitbm25_prl; SET ROLE bitbm25_prl").unwrap();
        let direct = Spi::get_one::<i64>("SELECT count(*) FROM rp1").unwrap();
        let granted = rows(&q("rp1_body_idx"));
        Spi::run("RESET ROLE").unwrap();
        assert_eq!(parent[1], "\"rp_idx\" is not a bitbm25 index", "{parent:?}");
        assert_eq!(child[0], "42501", "{child:?}");
        // the role reads every row of rp1 directly, so the index's statistics hide nothing from it
        assert_eq!(direct, Some(20));
        assert_eq!(granted, owner);
        assert!(owner.iter().all(|r| r.2.is_none()), "{owner:?}");
    }

    // ---- C3: bitbm25.partition_statistics = global ----

    /// `indexed_docs_p`, and `docs_one`: the same rows in one table with one index.
    fn global_setup() {
        indexed_docs_p();
        Spi::run("CREATE TABLE docs_one AS SELECT * FROM docs_p; CREATE INDEX docs_one_idx ON docs_one USING bitbm25 (body)").unwrap();
    }

    fn gathers() -> u64 {
        crate::scale::GLOBAL_STATS_GATHERS.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Under `global` every row's score equals the one-index copy's, bit for bit, pruned or not;
    /// the top 10 is its top 10; EXPLAIN ANALYZE says so. Under `partition` the scores differ.
    #[pg_test]
    fn global_equals_one_index() {
        global_setup();
        let q = "SELECT id, bitbm25.score(ctid) FROM docs_p WHERE body ==> 'w1 OR w7'";
        let one = id_scores(&q.replace("docs_p", "docs_one"));
        assert!(one.len() > 100);
        assert_ne!(id_scores(q), one, "per partition, the scores are each partition's");
        Spi::run("SET bitbm25.partition_statistics = global").unwrap();
        assert_eq!(id_scores(q), one);
        let pruned = id_scores(&format!("{q} AND id < 2000"));
        assert!(!pruned.is_empty());
        assert_eq!(pruned, one.iter().filter(|r| r.0 < 2000).copied().collect::<Vec<_>>(), "pruned partitions count");
        let top = id_scores(&format!("{q} ORDER BY bitbm25.score(ctid) DESC LIMIT 10"));
        top_k_of(&top, &one, 10);
        let e = analyzed(&format!("{q} ORDER BY bitbm25.score(ctid) DESC LIMIT 10"));
        assert!(e.contains("Merge Append") && e.matches("Partition Statistics: global").count() == 5, "{e}");
        Spi::run("SET bitbm25.partition_statistics = partition").unwrap();
        let e = analyzed(&format!("{q} ORDER BY bitbm25.score(ctid) DESC LIMIT 10"));
        assert!(!e.contains("Partition Statistics"), "{e}");
    }

    /// A partition's index with another k1 can't share statistics: partition-statistics-mismatch,
    /// naming both indexes and the setting.
    #[pg_test]
    fn global_mismatch_error() {
        docs_p();
        Spi::run(
            "CREATE INDEX docs_p_idx ON ONLY docs_p USING bitbm25 (body);
             CREATE INDEX p1_idx ON docs_p1 USING bitbm25 (body); CREATE INDEX p2_idx ON docs_p2 USING bitbm25 (body);
             CREATE INDEX p3_idx ON docs_p3 USING bitbm25 (body); CREATE INDEX pd_idx ON docs_pd USING bitbm25 (body);
             CREATE INDEX p4_idx ON docs_p4 USING bitbm25 (body) WITH (k1 = 1.5);
             ALTER INDEX docs_p_idx ATTACH PARTITION p1_idx; ALTER INDEX docs_p_idx ATTACH PARTITION p2_idx;
             ALTER INDEX docs_p_idx ATTACH PARTITION p3_idx; ALTER INDEX docs_p_idx ATTACH PARTITION p4_idx;
             ALTER INDEX docs_p_idx ATTACH PARTITION pd_idx;
             SET bitbm25.partition_statistics = global",
        )
        .unwrap();
        let f = fields("SELECT id, bitbm25.score(ctid) FROM docs_p WHERE body ==> 'w1' AND id < 2000");
        assert_eq!(f[0], "22023", "{f:?}");
        assert!(f[2].contains("p4_idx") && f[2].contains("k1") && (f[2].contains("p1_idx") || f[2].contains("docs_p_idx")), "{f:?}");
        assert!(f[3].ends_with("See bitbm25 error partition-statistics-mismatch."), "{f:?}");
    }

    /// The setting is read when the statement runs: one generic plan scores per partition, then
    /// globally after SET.
    #[pg_test]
    fn global_follows_set() {
        global_setup();
        assert_eq!(Spi::get_one::<String>("SHOW bitbm25.partition_statistics").unwrap().unwrap(), "partition");
        assert_eq!(fields("SET bitbm25.partition_statistics = 'everywhere'")[0], "22023");
        let one = id_scores("SELECT id, bitbm25.score(ctid) FROM docs_one WHERE body ==> 'w1'");
        let per = id_scores("SELECT id, bitbm25.score(ctid) FROM docs_p WHERE body ==> 'w1'");
        assert_ne!(per, one);
        Spi::run("SET plan_cache_mode = force_generic_plan; PREPARE gs(text) AS SELECT id, bitbm25.score(ctid) FROM docs_p WHERE body ==> $1").unwrap();
        assert_eq!(id_scores("EXECUTE gs('w1')"), per);
        Spi::run("SET bitbm25.partition_statistics = global").unwrap();
        assert_eq!(id_scores("EXECUTE gs('w1')"), one);
        Spi::run("SET bitbm25.partition_statistics = partition").unwrap();
        assert_eq!(id_scores("EXECUTE gs('w1')"), per);
    }

    /// Five children, one gathering of every partition's statistics per execution.
    #[pg_test]
    fn global_once_per_execution() {
        global_setup();
        Spi::run("SET bitbm25.partition_statistics = global").unwrap();
        let before = gathers();
        let e = explain("SELECT id, bitbm25.score(ctid) FROM docs_p WHERE body ==> 'w1'");
        assert_eq!(scans(&e), 5, "{e}");
        assert!(!id_scores("SELECT id, bitbm25.score(ctid) FROM docs_p WHERE body ==> 'w1'").is_empty());
        assert_eq!(gathers() - before, 1);
    }

    /// Two searches of one table in one statement, and a LATERAL over three query texts: each
    /// search's own statistics, each score the one-index copy's.
    #[pg_test]
    fn global_two_searches_one_statement() {
        global_setup();
        Spi::run("SET bitbm25.partition_statistics = global").unwrap();
        let two = "(SELECT id, bitbm25.score(ctid) FROM docs_p WHERE body ==> 'w1' OFFSET 0) UNION ALL (SELECT id, bitbm25.score(ctid) FROM docs_p WHERE body ==> 'w2 OR w3' OFFSET 0)";
        let before = gathers();
        let got = id_scores(two);
        assert_eq!(gathers() - before, 2);
        let w1 = id_scores("SELECT id, bitbm25.score(ctid) FROM docs_one WHERE body ==> 'w1'");
        assert!(!w1.is_empty() && got.len() > w1.len(), "both arms have rows");
        assert_eq!(got, id_scores(&two.replace("docs_p", "docs_one")));
        let texts = [(1, "w1"), (2, "w2"), (3, "w3 OR w4")];
        let lat = "SELECT q.n, s.id, s.sc FROM (VALUES (1, 'w1'), (2, 'w2'), (3, 'w3 OR w4')) q(n, t) CROSS JOIN LATERAL
                   (SELECT id, bitbm25.score(ctid) sc FROM docs_p WHERE body ==> q.t ORDER BY 2 DESC LIMIT 5) s";
        let before = gathers();
        let got: Vec<(i32, i32, u32)> = Spi::connect(|c| c.select(lat, None, &[]).unwrap().map(|r| (r.get::<i32>(1).unwrap().unwrap(), r.get::<i32>(2).unwrap().unwrap(), r.get::<f32>(3).unwrap().unwrap().to_bits())).collect());
        assert_eq!(gathers() - before, 3);
        for (n, t) in texts {
            let mine: Vec<(i32, u32)> = got.iter().filter(|r| r.0 == n).map(|r| (r.1, r.2)).collect();
            top_k_of(&mine, &id_scores(&format!("SELECT id, bitbm25.score(ctid) FROM docs_one WHERE body ==> '{t}'")), 5);
        }
    }

    /// Two partitions whose indexes discovered the same jsonb paths in different orders: fields
    /// are matched by (column, path), so the global scores are the one-index copy's.
    #[pg_test]
    fn global_field_numbering() {
        Spi::run(
            "CREATE TABLE jp (id int, meta jsonb) PARTITION BY RANGE (id);
             CREATE TABLE jp1 PARTITION OF jp FOR VALUES FROM (MINVALUE) TO (1000); CREATE TABLE jp2 PARTITION OF jp FOR VALUES FROM (1000) TO (MAXVALUE);
             INSERT INTO jp VALUES (0, '{\"a\": \"w1 w2\"}'), (1000, '{\"b\": \"w1 w3\"}');
             INSERT INTO jp SELECT g, jsonb_build_object('a', 'w' || g % 10 || ' w' || g % 7, 'b', 'w' || g % 5 || ' w' || g % 3) FROM generate_series(1, 1999) g WHERE g <> 1000;
             CREATE INDEX jp_idx ON jp USING bitbm25 (meta);
             CREATE TABLE jp_one AS SELECT * FROM jp; CREATE INDEX jp_one_idx ON jp_one USING bitbm25 (meta);
             SET bitbm25.partition_statistics = global",
        )
        .unwrap();
        let first = |idx: &str| -> String { Spi::get_one(&format!("SELECT (bitbm25.index_info('{idx}'::regclass)->'json_paths'->'first'->0)::text")).unwrap().unwrap_or_default() };
        assert_ne!(first("jp1_meta_idx"), first("jp2_meta_idx"), "the two partitions' first paths differ");
        for q in ["meta->>'b' ==> 'w1'", "meta->>'a' ==> 'w1 OR w2'", "meta->>'a' ==> 'w1' AND meta->>'b' ==> 'w3'"] {
            let sql = format!("SELECT id, bitbm25.score(ctid) FROM jp WHERE {q}");
            let got = id_scores(&sql);
            assert!(!got.is_empty(), "{q}");
            assert_eq!(got, id_scores(&sql.replace("FROM jp ", "FROM jp_one ")), "{q}");
        }
    }

    /// Under `global`: an inheritance parent is refused (its children's indexes belong to no
    /// partitioned index); so is a partition whose index is its own, never attached.
    #[pg_test]
    fn global_inheritance_refused() {
        Spi::run(
            "CREATE TABLE base (id int, body text); CREATE TABLE c1 () INHERITS (base);
             INSERT INTO base SELECT g, 'w' || g % 10 FROM generate_series(1, 100) g; INSERT INTO c1 SELECT g, 'w' || g % 10 FROM generate_series(101, 200) g;
             CREATE INDEX ON base USING bitbm25 (body); CREATE INDEX ON c1 USING bitbm25 (body);
             SET bitbm25.partition_statistics = global",
        )
        .unwrap();
        let f = fields("SELECT id, bitbm25.score(ctid) FROM base WHERE body ==> 'w1'");
        assert_eq!(f[0], "0A000", "{f:?}");
        assert!(f[1].contains("inheritance") && f[3].ends_with("See bitbm25 error query-unsupported."), "{f:?}");
        // unscored, the statistics don't matter: planned as under `partition`
        assert_eq!(ids("SELECT id FROM base WHERE body ==> 'w1'").len(), 20);
        docs_p();
        Spi::run(
            "CREATE INDEX docs_p_idx ON ONLY docs_p USING bitbm25 (body);
             CREATE INDEX p1_idx ON docs_p1 USING bitbm25 (body); ALTER INDEX docs_p_idx ATTACH PARTITION p1_idx;
             CREATE INDEX p2_idx ON docs_p2 USING bitbm25 (body)",
        )
        .unwrap();
        let f = fields("SELECT id, bitbm25.score(ctid) FROM docs_p WHERE body ==> 'w1' AND id < 5000");
        assert_eq!(f[0], "0A000", "{f:?}");
        assert!(f[1].contains("docs_p2") && f[3].contains("ATTACH PARTITION"), "{f:?}");
    }

    /// Under `global` a leaf without an index attached to the partitioned index counts as rows
    /// the statistics would miss: (a) a foreign-table partition, (b) one left out after CREATE
    /// INDEX ON ONLY; pruned by the WHERE, each still raises query-unsupported naming it. Not
    /// pruned, each meets C1's operator-without-index at planning (C0's re-check, lead 9).
    #[pg_test]
    fn global_unindexed_leaf_refused() {
        docs_p();
        Spi::run(
            "CREATE FOREIGN DATA WRAPPER bitbm25_dummy; CREATE SERVER bitbm25_s FOREIGN DATA WRAPPER bitbm25_dummy;
             CREATE FOREIGN TABLE docs_pf PARTITION OF docs_p FOR VALUES FROM (10500) TO (20000) SERVER bitbm25_s;
             CREATE INDEX docs_p_idx ON docs_p USING bitbm25 (body);
             SET bitbm25.partition_statistics = global",
        )
        .unwrap();
        let f = fields("SELECT id, bitbm25.score(ctid) FROM docs_p WHERE body ==> 'w1' AND id < 2000");
        assert_eq!(f[0], "0A000", "{f:?}");
        assert!(f[1].contains("docs_pf"), "{f:?}");
        // a foreign partition Postgres plans (file_fdw: a handler-less wrapper fails in Postgres's
        // own planning) isn't indexed: operator-without-index names it
        Spi::run(
            "DROP FOREIGN TABLE docs_pf; CREATE EXTENSION file_fdw; CREATE SERVER bitbm25_f FOREIGN DATA WRAPPER file_fdw;
             CREATE FOREIGN TABLE docs_pf PARTITION OF docs_p FOR VALUES FROM (10500) TO (20000) SERVER bitbm25_f OPTIONS (filename '/dev/null', format 'csv')",
        )
        .unwrap();
        let f = fields("SELECT id, bitbm25.score(ctid) FROM docs_p WHERE body ==> 'w1'");
        assert_eq!((f[0].as_str(), f[1].as_str()), ("42704", "==> on docs_pf.body needs a bitbm25 index on that column"), "{f:?}");
        Spi::run("DROP FOREIGN TABLE docs_pf; DROP INDEX docs_p_idx").unwrap();
        Spi::run(
            "CREATE INDEX docs_p_idx ON ONLY docs_p USING bitbm25 (body);
             CREATE INDEX p1_idx ON docs_p1 USING bitbm25 (body); ALTER INDEX docs_p_idx ATTACH PARTITION p1_idx;
             CREATE INDEX p2_idx ON docs_p2 USING bitbm25 (body); ALTER INDEX docs_p_idx ATTACH PARTITION p2_idx;
             CREATE INDEX p3_idx ON docs_p3 USING bitbm25 (body); ALTER INDEX docs_p_idx ATTACH PARTITION p3_idx;
             CREATE INDEX pd_idx ON docs_pd USING bitbm25 (body); ALTER INDEX docs_p_idx ATTACH PARTITION pd_idx",
        )
        .unwrap();
        let f = fields("SELECT id, bitbm25.score(ctid) FROM docs_p WHERE body ==> 'w1' AND id < 2000");
        assert_eq!(f[0], "0A000", "{f:?}");
        assert!(f[1].contains("docs_p4"), "{f:?}");
        let f = fields("SELECT id, bitbm25.score(ctid) FROM docs_p WHERE body ==> 'w1'");
        assert_eq!((f[0].as_str(), f[1].as_str()), ("42704", "==> on docs_p4.body needs a bitbm25 index on that column"), "{f:?}");
    }

    /// Leaves on two indexes of each partition (title's and body's), in every multi-source form:
    /// each source's statistics are its own partitioned index's, summed, so the scores are the
    /// one-table copy's with the same two indexes (beyond the plan: C3's statistics reach every
    /// search a scan makes).
    #[pg_test]
    fn global_leaves_on_two_indexes() {
        Spi::run(
            "CREATE TABLE tp (id int, title text, body text) PARTITION BY RANGE (id);
             CREATE TABLE tp1 PARTITION OF tp FOR VALUES FROM (MINVALUE) TO (3000); CREATE TABLE tp2 PARTITION OF tp FOR VALUES FROM (3000) TO (MAXVALUE);
             INSERT INTO tp SELECT g, 't' || g % 13 || ' t' || g % 4, 'w' || g % 100 || ' w' || g * 7 % 100 FROM generate_series(0, 4999) g;
             CREATE INDEX tp_t ON tp USING bitbm25 (title); CREATE INDEX tp_b ON tp USING bitbm25 (body);
             CREATE TABLE tp_one AS SELECT * FROM tp; CREATE INDEX ON tp_one USING bitbm25 (title); CREATE INDEX ON tp_one USING bitbm25 (body);
             ANALYZE tp; ANALYZE tp_one",
        )
        .unwrap();
        let or = "SELECT id, bitbm25.score(ctid) FROM tp WHERE title ==> 't1' OR body ==> 'w3'";
        let and = "SELECT id, bitbm25.score(ctid) FROM tp WHERE title ==> 't1' AND body ==> 'w3 OR w21'";
        let one = |q: &str| id_scores(&q.replace("FROM tp ", "FROM tp_one "));
        let (want_or, want_and) = (one(or), one(and));
        assert!(!want_or.is_empty() && !want_and.is_empty());
        assert_ne!(id_scores(or), want_or, "per partition, the scores are each partition's");
        Spi::run("SET bitbm25.partition_statistics = global").unwrap();
        for (q, want, forms) in [(or, &want_or, ["union", "matcher"]), (and, &want_and, ["intersect", "matcher"])] {
            for form in forms {
                Spi::run(&format!("SET bitbm25.debug_multi_index = '{form}'")).unwrap();
                let e = explain(q);
                assert!(e.contains("Source: tp1_title_idx") || e.contains("Source: tp1_body_idx"), "{form}: {e}");
                assert_eq!(&id_scores(q), want, "{form}: {q}");
            }
        }
    }

    /// Scoring options rescore a row with its own partition's statistics: under `global` they
    /// are refused, never scored against the wrong collection (beyond the plan).
    #[pg_test]
    fn global_scoring_options_refused() {
        global_setup();
        Spi::run("SET bitbm25.partition_statistics = global").unwrap();
        for q in [
            "SELECT id, bitbm25.score(ctid, dense_ratio => NULL, k1 => 2) FROM docs_p WHERE body ==> 'w1'",
            "SELECT id, bitbm25.score(ctid, dense_ratio => 0.5) FROM docs_p WHERE body ==> 'w1'",
            "SELECT id, bitbm25.explain_score(ctid) FROM docs_p WHERE body ==> 'w1'",
        ] {
            let f = fields(q);
            assert_eq!(f[0], "0A000", "{q}: {f:?}");
            assert!(f[1].contains("bitbm25.partition_statistics = global") && f[3].ends_with("See bitbm25 error query-unsupported."), "{q}: {f:?}");
        }
        Spi::run("SET bitbm25.partition_statistics = partition").unwrap();
        assert!(!id_scores("SELECT id, bitbm25.score(ctid, dense_ratio => NULL, k1 => 2) FROM docs_p WHERE body ==> 'w1'").is_empty());
    }

    /// A role with SELECT on the parent alone reads every partition through it, so global
    /// statistics read every partition's index for it as for the owner: its scores are the
    /// owner's; under the parent's row-level security too, as on a plain table, where the
    /// index's statistics count every row and `explain_score` is what hides them.
    #[pg_test]
    fn global_through_parent_privileges() {
        global_setup();
        Spi::run("CREATE ROLE bitbm25_pgs; GRANT USAGE ON SCHEMA bitbm25 TO bitbm25_pgs; GRANT SELECT ON docs_p TO bitbm25_pgs; SET bitbm25.partition_statistics = global").unwrap();
        let q = "SELECT id, bitbm25.score(ctid) FROM docs_p WHERE body ==> 'w1' AND id < 2000";
        let owner = id_scores(q);
        assert_eq!(owner, id_scores(&q.replace("docs_p", "docs_one")));
        Spi::run("SET ROLE bitbm25_pgs").unwrap();
        let granted = id_scores(q);
        let direct = fields("SELECT count(*) FROM docs_p2");
        Spi::run("RESET ROLE; ALTER TABLE docs_p ENABLE ROW LEVEL SECURITY; CREATE POLICY even ON docs_p USING (id % 2 = 0); SET ROLE bitbm25_pgs").unwrap();
        let even = id_scores(q);
        Spi::run("RESET ROLE").unwrap();
        assert_eq!(direct[0], "42501", "{direct:?}");
        assert_eq!(granted, owner);
        assert_eq!(even, owner.iter().filter(|r| r.0 % 2 == 0).copied().collect::<Vec<_>>());
    }

    // ---- the parent rule's root: the topmost table ancestor (Postgres's examine_variable) ----

    /// ua(id, body) range-partitioned into ua1 (ids below 1000) and ua2, itself partitioned into
    /// ua2a; one index on ua. ub(id, body) a plain table with its own index. Every tenth row holds
    /// `rare common`, the rest `common`. Role bitbm25_pua: SELECT on ub, USAGE on bitbm25.
    fn union_over_partitions() {
        Spi::run(
            "CREATE TABLE ua (id int, body text) PARTITION BY RANGE (id);
             CREATE TABLE ua1 PARTITION OF ua FOR VALUES FROM (MINVALUE) TO (1000);
             CREATE TABLE ua2 PARTITION OF ua FOR VALUES FROM (1000) TO (MAXVALUE) PARTITION BY RANGE (id);
             CREATE TABLE ua2a PARTITION OF ua2 FOR VALUES FROM (1000) TO (MAXVALUE);
             INSERT INTO ua SELECT g, CASE WHEN g % 10 = 0 THEN 'rare common' ELSE 'common' END FROM generate_series(1, 2000) g;
             CREATE INDEX ua_idx ON ua USING bitbm25 (body); ANALYZE ua;
             CREATE TABLE ub (id int, body text);
             INSERT INTO ub SELECT g, CASE WHEN g % 10 = 0 THEN 'rare common' ELSE 'common' END FROM generate_series(1, 500) g;
             CREATE INDEX ub_idx ON ub USING bitbm25 (body); ANALYZE ub;
             CREATE ROLE bitbm25_pua; GRANT USAGE ON SCHEMA bitbm25 TO bitbm25_pua; GRANT SELECT ON ub TO bitbm25_pua",
        )
        .unwrap();
    }

    /// The flattened UNION ALL over ua and ub, filtered by `body` and the rest of a condition.
    const OVER_UA: &str = "SELECT id FROM (SELECT id, body FROM ua UNION ALL SELECT id, body FROM ub) u WHERE body";

    /// Plan Rows of `table`'s scan in `sql`'s plan, planned as the current user.
    fn scan_rows(sql: &str, table: &str) -> f64 {
        fn find(n: &serde_json::Value, t: &str) -> Option<f64> {
            if n.get("Relation Name").and_then(|r| r.as_str()) == Some(t) {
                return n.get("Plan Rows")?.as_f64();
            }
            n.get("Plans")?.as_array()?.iter().find_map(|c| find(c, t))
        }
        let plan = Spi::get_one::<pgrx::Json>(&format!("EXPLAIN (FORMAT JSON) {sql}")).unwrap().unwrap().0;
        find(&plan[0]["Plan"], table).unwrap_or_else(|| panic!("no {table} scan: {plan}"))
    }

    /// Whether `==>`'s estimate for `table`, a member of the UNION ALL (which plans, its members
    /// unanswered by an index scan, R37), used the index's statistics: a term in a tenth of the
    /// rows then estimates far above an absent one; withheld, both take the default.
    fn member_sees_stats(table: &str) -> bool {
        let (rare, absent) = (scan_rows(&format!("{OVER_UA} ==> 'rare'"), table), scan_rows(&format!("{OVER_UA} ==> 'absentterm'"), table));
        assert!(rare > 5.0 * absent || rare == absent, "{table}: {rare} vs {absent}");
        rare > 5.0 * absent
    }

    /// Partitions in a flattened UNION ALL are read through their partitioned table, whose
    /// appendrel parent is the UNION ALL's subquery: as Postgres's own statistics
    /// (examine_variable walks up while the parent is a table), the estimate follows the
    /// partitioned table's column privileges, never the partition's (an automated security
    /// finding on C2's parent rule, which took the subquery as the parent and fell back to the
    /// partition).
    #[pg_test]
    fn union_member_column_grant() {
        union_over_partitions();
        Spi::run("GRANT SELECT (id, body) ON ua TO bitbm25_pua; SET ROLE bitbm25_pua").unwrap();
        // Postgres's own: ua1's rows of body = 'common' estimated from its statistics (nine in
        // ten rows), which the column grant on ua allows
        let own = scan_rows(&format!("{OVER_UA} = 'common'"), "ua1");
        let seen: Vec<bool> = ["ua1", "ua2a", "ub"].iter().map(|t| member_sees_stats(t)).collect();
        Spi::run("RESET ROLE").unwrap();
        assert!(own > 500.0, "Postgres used ua1's statistics: {own}");
        assert_eq!(seen, [true, true, true]);
    }

    /// Row-level security on a partition alone doesn't apply to it read through its partitioned
    /// table (Postgres applies the parent's policies), in a flattened UNION ALL too: the estimate
    /// follows the partitioned table's rules (no policy here); the parent's policy does govern.
    #[pg_test]
    fn union_member_child_policy() {
        union_over_partitions();
        Spi::run("ALTER TABLE ua1 ENABLE ROW LEVEL SECURITY; CREATE POLICY nothing ON ua1 USING (false); GRANT SELECT ON ua, ua1, ua2, ua2a TO bitbm25_pua; SET ROLE bitbm25_pua").unwrap();
        let through: i64 = Spi::get_one("SELECT count(*) FROM (SELECT id, body FROM ua UNION ALL SELECT id, body FROM ub) u WHERE id = 1").unwrap().unwrap();
        let direct: i64 = Spi::get_one("SELECT count(*) FROM ua1").unwrap().unwrap();
        let seen: Vec<bool> = ["ua1", "ua2a", "ub"].iter().map(|t| member_sees_stats(t)).collect();
        Spi::run("RESET ROLE").unwrap();
        assert_eq!((through, direct), (2, 0), "ua1's policy applies only where ua1 is named");
        assert_eq!(seen, [true, true, true]);
        // the parent's policy governs every partition read through it
        Spi::run("ALTER TABLE ua ENABLE ROW LEVEL SECURITY; CREATE POLICY most ON ua USING (id % 10 <> 5); SET ROLE bitbm25_pua").unwrap();
        let seen: Vec<bool> = ["ua1", "ua2a", "ub"].iter().map(|t| member_sees_stats(t)).collect();
        Spi::run("RESET ROLE").unwrap();
        assert_eq!(seen, [false, false, true]);
    }
    /// Review M1: a `==>` whose query text comes from another relation, in a join clause the
    /// join itself evaluates over a partitioned parent (a hash or merge join, the parent outside
    /// a LEFT JOIN, a semi- or anti-join), answers row for row as over a plain copy: bound to
    /// `match_bound_part`, each row analyzed by its own partition's index. Under hash, merge and
    /// nested-loop joins alike; and under the parent's row-level security a role sees no more
    /// than the plain copy under the same policy shows it.
    #[pg_test]
    fn join_clause_over_partitions() {
        indexed_docs_p();
        Spi::run(
            "CREATE TABLE docs_one AS SELECT * FROM docs_p; CREATE INDEX ON docs_one USING bitbm25 (body);
             CREATE TABLE q (t text, n int); INSERT INTO q VALUES ('w1', 1), ('w2 OR w3', 2), ('w4', 1), ('w5 w6', 3), ('w7 AND w8', 4);
             ANALYZE",
        )
        .unwrap();
        let shapes = [
            "SELECT d.id * 10 + q.n FROM q JOIN docs_p d ON d.tenant = q.n AND d.body ==> q.t",
            "SELECT d.id * 10 + coalesce(q.n, 0) FROM docs_p d LEFT JOIN q ON d.tenant = q.n AND d.body ==> q.t WHERE d.id < 3000",
            "SELECT d.id FROM docs_p d WHERE EXISTS (SELECT 1 FROM q WHERE q.n = d.tenant AND d.body ==> q.t)",
            "SELECT d.id FROM docs_p d WHERE NOT EXISTS (SELECT 1 FROM q WHERE q.n = d.tenant AND d.body ==> q.t) AND d.id % 3 = 0",
        ];
        let joins = [
            ("hash", "SET enable_mergejoin = off; SET enable_nestloop = off"),
            ("merge", "SET enable_hashjoin = off; SET enable_nestloop = off"),
            ("nested loop", "SET enable_hashjoin = off; SET enable_mergejoin = off"),
        ];
        for (how, set) in joins {
            Spi::run(&format!("RESET ALL; {set}")).unwrap();
            let mut parent_bound = 0;
            for sql in shapes {
                let want = ids(&sql.replace("docs_p", "docs_one"));
                assert!(!want.is_empty(), "{how}: {sql}");
                assert_eq!(ids(sql), want, "{how}: {sql}\n{}", explain(sql));
                parent_bound += verbose(sql).matches("match_bound_part").count();
            }
            // a hash or merge join evaluates the clause above the Append (a nested loop may
            // pass the query text into each partition's scan instead)
            assert!(how == "nested loop" || parent_bound > 0, "{how}: the join evaluated no clause at the parent");
        }
        Spi::run("RESET ALL").unwrap();
        // the parent's row-level security: the role sees the plain copy's rows under the same policy
        Spi::run(
            "ALTER TABLE docs_p ENABLE ROW LEVEL SECURITY; CREATE POLICY few ON docs_p USING (tenant < 3);
             ALTER TABLE docs_one ENABLE ROW LEVEL SECURITY; CREATE POLICY few ON docs_one USING (tenant < 3);
             CREATE ROLE bitbm25_pjr; GRANT SELECT ON docs_p, docs_one, q TO bitbm25_pjr; GRANT USAGE ON SCHEMA bitbm25 TO bitbm25_pjr",
        )
        .unwrap();
        Spi::run("SET ROLE bitbm25_pjr; SET enable_mergejoin = off; SET enable_nestloop = off").unwrap();
        for sql in [shapes[0], shapes[1], shapes[2]] {
            let got = ids(sql);
            assert_eq!(got, ids(&sql.replace("docs_p", "docs_one")), "{sql}");
            assert!(got.iter().all(|&v| [0, 1, 2].contains(&((if sql.contains("EXISTS") { v } else { v / 10 }) % 10))), "{sql}: {got:?}");
        }
        Spi::run("RESET ROLE; RESET ALL").unwrap();
    }

    /// Review M1's edges: a table partitioned at two levels answers as a plain copy; a join over
    /// a partitioned table with no `==>` in its join clauses, or one only in WHERE, plans as
    /// before (no `tableoid` carried); an inheritance parent keeps the refusal; a foreign-table
    /// partition's row reaching the join raises query-unsupported naming it (pruned, the join
    /// answers); `match_bound_part` called directly checks its oids.
    #[pg_test]
    fn join_clause_over_partitions_edges() {
        indexed_docs_p();
        Spi::run(
            "CREATE TABLE docs_one AS SELECT * FROM docs_p; CREATE INDEX ON docs_one USING bitbm25 (body);
             CREATE TABLE q (t text, n int); INSERT INTO q VALUES ('w1', 1), ('w2 OR w3', 2), ('w4', 1);
             CREATE TABLE docs_m (id int, tenant int, body text) PARTITION BY RANGE (id);
             CREATE TABLE docs_m1 PARTITION OF docs_m FOR VALUES FROM (MINVALUE) TO (5000) PARTITION BY LIST (tenant);
             CREATE TABLE docs_m1a PARTITION OF docs_m1 FOR VALUES IN (0, 1, 2, 3, 4); CREATE TABLE docs_m1b PARTITION OF docs_m1 DEFAULT;
             CREATE TABLE docs_m2 PARTITION OF docs_m DEFAULT;
             INSERT INTO docs_m SELECT * FROM docs_one; CREATE INDEX docs_m_idx ON docs_m USING bitbm25 (body);
             ANALYZE",
        )
        .unwrap();
        Spi::run("SET enable_mergejoin = off; SET enable_nestloop = off").unwrap();
        for sql in [
            "SELECT d.id * 10 + q.n FROM q JOIN docs_m d ON d.tenant = q.n AND d.body ==> q.t",
            "SELECT d.id FROM docs_m d WHERE NOT EXISTS (SELECT 1 FROM q WHERE q.n = d.tenant AND d.body ==> q.t) AND d.id % 3 = 0",
        ] {
            assert_eq!(ids(sql), ids(&sql.replace("docs_m", "docs_one")), "{sql}");
            assert!(verbose(sql).contains("match_bound_part"), "{}", verbose(sql));
        }
        // no ==> in the join clauses: no tableoid carried, as before
        for sql in ["SELECT d.id FROM q JOIN docs_p d ON d.tenant = q.n", "SELECT d.id FROM q JOIN docs_p d ON d.tenant = q.n WHERE d.body ==> 'w1'"] {
            let plan = verbose(sql);
            assert!(!plan.contains("tableoid") && !plan.contains("match_bound"), "{plan}");
        }
        // an inheritance parent: refused (its children's indexes belong to no index of it)
        Spi::run(
            "CREATE TABLE ih (id int, tenant int, body text); CREATE TABLE ih1 () INHERITS (ih);
             INSERT INTO ih1 SELECT * FROM docs_one; CREATE INDEX ON ih USING bitbm25 (body); CREATE INDEX ON ih1 USING bitbm25 (body); ANALYZE ih, ih1",
        )
        .unwrap();
        let f = fields("SELECT d.id FROM q JOIN ih d ON d.tenant = q.n AND d.body ==> q.t");
        assert_eq!((f[0].as_str(), f[1].as_str()), ("0A000", "==> has no bitbm25 index to read its left side with"), "{f:?}");
        // a foreign-table partition (no index: partitioned indexes skip it) whose row reaches the join
        Spi::run(
            "CREATE EXTENSION file_fdw; CREATE SERVER bitbm25_jf FOREIGN DATA WRAPPER file_fdw;
             DO $$ BEGIN
               EXECUTE format('COPY (SELECT 10600, 1, %L) TO %L (FORMAT csv)', 'w1 w5', current_setting('data_directory') || '/bitbm25_jf.csv');
               EXECUTE format('CREATE FOREIGN TABLE docs_pf PARTITION OF docs_p FOR VALUES FROM (10500) TO (20000) SERVER bitbm25_jf OPTIONS (filename %L, format %L)', current_setting('data_directory') || '/bitbm25_jf.csv', 'csv');
             END $$",
        )
        .unwrap();
        let f = fields("SELECT d.id FROM q JOIN docs_p d ON d.tenant = q.n AND d.body ==> q.t");
        assert_eq!(f[0], "0A000", "{f:?}");
        assert!(f[1].contains("\"docs_pf\"") && f[1].contains("\"docs_p_idx\""), "{f:?}");
        let pruned = "SELECT d.id * 10 + q.n FROM q JOIN docs_p d ON d.tenant = q.n AND d.body ==> q.t WHERE d.id < 10500";
        assert_eq!(ids(pruned), ids(&pruned.replace("docs_p", "docs_one")));
        Spi::run("RESET ALL").unwrap();
        // called directly: each overload, a table outside the index, an oid that isn't an index
        let call = |args: &str| Spi::get_one::<bool>(&format!("SELECT bitbm25.match_bound_part({args})")).unwrap().unwrap();
        assert!(call("'w1 w2', 'w1', 'docs_p1'::regclass, 'docs_p_idx'::regclass, 1::int2"));
        assert!(!call("'w1 w2', 'w9', 'docs_p2'::regclass, 'docs_p_idx'::regclass, 1::int2"));
        assert!(call("ARRAY['w7', 'w1 w2'], 'w1', 'docs_m1a'::regclass, 'docs_m_idx'::regclass, 1::int2"));
        let f = fields("SELECT bitbm25.match_bound_part('w1', 'w1', 'q'::regclass, 'docs_p_idx'::regclass, 1::int2)");
        assert_eq!(f[0], "0A000", "{f:?}");
        assert!(f[1].contains("\"q\""), "{f:?}");
        let f = fields("SELECT bitbm25.match_bound_part('w1', 'w1', 'docs_p1'::regclass, 'q'::regclass, 1::int2)");
        assert_eq!((f[0].as_str(), f[1].as_str()), ("42809", "\"q\" is not a bitbm25 index"), "{f:?}");
    }
}
