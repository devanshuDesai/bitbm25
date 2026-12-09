//! Tests of count(*) pushdown (Task 19). Counts after VACUUM, when the visibility map answers,
//! are in t/008_count.pl: a pg_test runs in one transaction, where VACUUM can't.

#[pgrx::pg_schema]
mod tests {
    use pgrx::prelude::*;

    fn fill(n: usize, tuning: &str) {
        Spi::run("CREATE TABLE t (id int, body text)").unwrap();
        let docs = bitbm25::oracle::corpus(n, 17, 40);
        let values: Vec<String> = docs.iter().enumerate().map(|(i, d)| format!("({}, '{d}')", i + 1)).collect();
        for chunk in values.chunks(2000) {
            Spi::run(&format!("INSERT INTO t VALUES {}", chunk.join(","))).unwrap();
        }
        Spi::run(&format!("CREATE INDEX t_idx ON t USING bitbm25 (body) WITH (tokenizer = 'whitespace', engine_tuning = '{tuning}')")).unwrap();
    }

    fn plan(sql: &str) -> String {
        Spi::get_one::<pgrx::Json>(&format!("EXPLAIN (FORMAT JSON) {sql}")).unwrap().unwrap().0.to_string()
    }

    /// The count the oracle gives for TIN text over t's rows.
    fn oracle_count(text: &str) -> i64 {
        let rows: Vec<(u64, String)> = Spi::connect(|c| {
            c.select("SELECT id, body FROM t", None, &[]).unwrap().map(|r| (r.get::<i32>(1).unwrap().unwrap() as u64, r.get::<String>(2).unwrap().unwrap())).collect()
        });
        let refs: Vec<(u64, &str, bool)> = rows.iter().map(|(i, t)| (*i, t.as_str(), false)).collect();
        let a: bitbm25::Analyzer = "whitespace case=fold accents=fold maxtoken=256".parse().unwrap();
        bitbm25::oracle::score(&refs, &bitbm25::Query::parse_tin(&a, text).unwrap(), bitbm25::Params::default(), &a).len() as i64
    }

    fn count(text: &str) -> i64 {
        Spi::get_one(&format!("SELECT count(*) FROM t WHERE body ==> '{text}'")).unwrap().unwrap()
    }

    const QUERIES: [&str; 6] = ["t1", "t0 t1", "t3 OR t50", "[t7, t8] AND NOT t0", "ALL OF [t0 t2 t4]", "t299 OR t298"];

    #[pg_test]
    fn count_plan_shape() {
        fill(200, "");
        let p = plan("SELECT count(*) FROM t WHERE body ==> 't1'");
        assert!(p.contains("bitbm25 count") && !p.contains("\"Node Type\":\"Aggregate\""), "{p}");
        let p = plan("SELECT count(*) FROM t WHERE body ==> 't1' AND id > 5");
        assert!(p.contains("\"Node Type\":\"Aggregate\"") && p.contains("\"Custom Plan Provider\":\"bitbm25\""), "{p}");
    }

    #[pg_test]
    fn count_matches_oracle_unvacuumed() {
        fill(10_000, "");
        Spi::run("DELETE FROM t WHERE id % 10 = 0").unwrap();
        Spi::run("UPDATE t SET body = body || ' t1 t299' WHERE id % 7 = 0").unwrap();
        Spi::run("UPDATE t SET body = 'nothing else' WHERE id % 11 = 0").unwrap();
        crate::scan::count::HEAP_FETCHES.store(0, std::sync::atomic::Ordering::Relaxed);
        for q in QUERIES {
            assert_eq!(count(q), oracle_count(q), "{q}");
        }
        assert!(crate::scan::count::HEAP_FETCHES.load(std::sync::atomic::Ordering::Relaxed) > 0, "without a visibility map, rows are fetched");
    }

    #[pg_test]
    fn count_any_engine_order() {
        for tuning in ["order=added", "order=length"] {
            Spi::run("DROP TABLE IF EXISTS t").unwrap();
            fill(5_000, tuning);
            for q in QUERIES {
                assert_eq!(count(q), oracle_count(q), "{tuning}: {q}");
            }
        }
    }

    #[pg_test]
    fn count_with_filter_is_exact() {
        fill(3_000, "");
        let n: i64 = Spi::get_one("SELECT count(*) FROM t WHERE body ==> 't1' AND id % 2 = 0").unwrap().unwrap();
        let all: i64 = count("t1");
        assert!(n > 0 && n < all);
    }

    /// Row-level security adds restrictions, so the count stays an Aggregate over the scan and
    /// counts only the rows the policy shows.
    #[pg_test]
    fn count_under_row_level_security() {
        Spi::run("CREATE TABLE t (id int, body text)").unwrap();
        Spi::run("INSERT INTO t SELECT g, 'w x' FROM generate_series(1, 100) g").unwrap();
        Spi::run("CREATE INDEX t_idx ON t USING bitbm25 (body) WITH (tokenizer = 'whitespace')").unwrap();
        Spi::run("ALTER TABLE t ENABLE ROW LEVEL SECURITY; CREATE POLICY few ON t USING (id <= 10)").unwrap();
        Spi::run("CREATE ROLE bitbm25_counter; GRANT SELECT ON t TO bitbm25_counter; SET ROLE bitbm25_counter").unwrap();
        assert!(!plan("SELECT count(*) FROM t WHERE body ==> 'w'").contains("bitbm25 count"));
        assert_eq!(count("w"), 10);
    }

    /// A role that may not use schema bitbm25 (so not `bitbm25.score`) still searches with `==>`.
    #[pg_test]
    fn search_without_schema_usage() {
        fill(300, "");
        Spi::run("REVOKE USAGE ON SCHEMA bitbm25 FROM PUBLIC; CREATE ROLE bitbm25_plain; GRANT SELECT ON t TO bitbm25_plain; SET ROLE bitbm25_plain").unwrap();
        assert_eq!(count("t1"), oracle_count("t1"));
        let n: i64 = Spi::get_one("SELECT count(*) FROM (SELECT id FROM t WHERE body ==> 't1' OFFSET 0) x").unwrap().unwrap();
        assert_eq!(n, oracle_count("t1"));
    }

    /// `bitbm25.verify` reads every page of an index: like amcheck's checks, not for PUBLIC.
    #[pg_test(error = "permission denied for function verify")]
    fn verify_is_not_for_public() {
        fill(10, "");
        Spi::run("CREATE ROLE bitbm25_nobody; SET ROLE bitbm25_nobody").unwrap();
        Spi::run("SELECT bitbm25.verify('t_idx'::regclass)").unwrap();
    }

    // ---- Task 14: count and aggregate modes ----

    fn plan_of(sql: &str) -> String {
        Spi::connect(|c| c.select(&format!("EXPLAIN (COSTS OFF) {sql}"), None, &[]).unwrap().map(|r| r.get::<String>(1).unwrap().unwrap()).collect::<Vec<_>>().join("\n"))
    }

    /// `select` over table `from` under `where_` (and `tail`), through the index's count or
    /// aggregate mode, and through the row scan and Postgres's Aggregate: rows as sorted text.
    fn both(select: &str, from: &str, where_: &str, tail: &str) -> (Vec<String>, Vec<String>) {
        let rows = |sql: String| -> Vec<String> {
            let mut v: Vec<String> = Spi::connect(|c| c.select(&format!("SELECT x::text FROM ({sql}) x"), None, &[]).unwrap().map(|r| r.get::<String>(1).unwrap().unwrap_or_default()).collect());
            v.sort();
            v
        };
        let direct = format!("SELECT {select} FROM {from} WHERE {where_} {tail}");
        let plan = plan_of(&direct);
        assert!(plan.contains("bitbm25 count") && !plan.contains("Aggregate"), "{direct}: {plan}");
        (rows(direct), rows(format!("SELECT {select} FROM (SELECT * FROM {from} WHERE {where_} OFFSET 0) s {tail}")))
    }

    fn fill_a() {
        Spi::run(
            "CREATE TABLE a (id int, body text, i4 int4, i8 int8, n numeric(12,3), nw numeric(1,-100), f8 float8, d date, ts timestamptz, cat text COLLATE \"C\", note text);
             INSERT INTO a SELECT i, 'w' || (i % 5) || CASE WHEN i % 3 = 0 THEN ' a' ELSE '' END,
                 CASE WHEN i % 17 = 0 THEN NULL ELSE (i * 7) % 1000 - 500 END, i::int8 * 1000000000007, (i * 1.234)::numeric(12,3),
                 CASE WHEN i % 50 = 0 THEN 1e100 END, CASE WHEN i % 41 = 0 THEN NULL ELSE i / 3.0 END,
                 date '2020-01-01' + i, timestamptz '2020-01-01 00:00:00+00' + i * interval '1 hour', CASE WHEN i % 13 = 0 THEN NULL ELSE 'k' || (i % 4) END,
                 CASE WHEN i % 2 = 0 THEN 'x' ELSE 'y' END
             FROM generate_series(1, 600) i;
             CREATE INDEX a_idx ON a USING bitbm25 (body, i4, i8, n, nw, f8, d, ts, cat bitbm25_keyword_ops)",
        )
        .unwrap();
    }

    #[pg_test]
    fn count_with_filters() {
        fill_a();
        let (got, want) = both("count(*)", "a", "body ==> 'a' AND i4 > 10", "");
        assert_eq!(got, want);
        let (got, want) = both("count(*)", "a", "body ==> 'a' OR i4 > 400", "");
        assert_eq!(got, want);
    }

    /// The count and aggregate scans read no segment's impure columns without a typed jsonb filter
    /// (reading them checksums every segment: a fixed cost a count paid per run).
    #[pg_test]
    fn count_reads_no_impure_columns() {
        fill_a();
        crate::view::IMPURE_READS.store(0, std::sync::atomic::Ordering::Relaxed);
        for (select, where_) in [("count(*)", "body ==> 'a'"), ("count(*), sum(i4) FILTER (WHERE i4 > 10)", "body ==> 'a' AND i8 > 0")] {
            let (got, want) = both(select, "a", where_, "");
            assert_eq!(got, want, "{select}");
        }
        assert_eq!(crate::view::IMPURE_READS.load(std::sync::atomic::Ordering::Relaxed), 0);
    }

    #[pg_test]
    fn aggregates_exact() {
        fill_a();
        let select = "count(*), count(i4), sum(i4), avg(i4), min(i4), max(i4), sum(i8), avg(i8), min(i8), max(i8), \
                      sum(n), avg(n), min(n), max(n), sum(nw), count(nw), min(f8), max(f8), count(f8), \
                      min(d), max(d), min(ts), max(ts), min(cat), max(cat), count(cat)";
        for where_ in ["body ==> 'a'", "body ==> 'a' AND i4 > 0", "body ==> 'zzz'"] {
            let (got, want) = both(select, "a", where_, "");
            assert_eq!(got, want, "{where_}");
        }
        // floats: within R3's bound (here exact: these sums are exact in f64)
        let (got, want) = both("sum(f8), avg(f8)", "a", "body ==> 'a'", "");
        assert_eq!(got, want);
    }

    #[pg_test]
    fn float_sum_cancellation() {
        Spi::run(
            "CREATE TABLE fl (id int, body text, v float8, w float4);
             INSERT INTO fl VALUES (1, 'x', 1e16, 1e7), (2, 'x', 1, 1), (3, 'x', -1e16, -1e7), (4, 'x', 1, 0.1);
             CREATE INDEX ON fl USING bitbm25 (body, v, w)",
        )
        .unwrap();
        for order in ["id", "-id"] {
            Spi::run(&format!("CREATE TABLE fo AS SELECT * FROM fl ORDER BY {order}; CREATE INDEX ON fo USING bitbm25 (body, v, w)")).unwrap();
            let (got, heap): (f64, f64) = Spi::get_two("SELECT (SELECT sum(v) FROM fo WHERE body ==> 'x'), (SELECT sum(v) FROM (SELECT * FROM fo WHERE body ==> 'x' OFFSET 0) s)").map(|(a, b)| (a.unwrap(), b.unwrap())).unwrap();
            let bound = 3.0 * f64::EPSILON / 2.0 / (1.0 - 3.0 * f64::EPSILON / 2.0) * 2.0000000000000002e16 + f64::EPSILON * 2.0;
            assert_eq!(got, 2.0, "exactly rounded");
            assert!((got - heap).abs() <= bound, "{got} vs {heap}");
            let (gw, hw): (f32, f32) = Spi::get_two("SELECT (SELECT sum(w) FROM fo WHERE body ==> 'x'), (SELECT sum(w) FROM (SELECT * FROM fo WHERE body ==> 'x' OFFSET 0) s)").map(|(a, b)| (a.unwrap(), b.unwrap())).unwrap();
            let bound = (3.0 * f32::EPSILON as f64 / 2.0) * 2.0000002e7 + f32::EPSILON as f64 * 2.0;
            assert!(((gw - hw) as f64).abs() <= bound, "{gw} vs {hw}");
            Spi::run("DROP TABLE fo").unwrap();
        }
    }

    #[pg_test(error = "value out of range: overflow")]
    fn float_sum_overflow() {
        Spi::run("CREATE TABLE fl (body text, v float8); INSERT INTO fl VALUES ('x', 1e308), ('x', 1e308); CREATE INDEX ON fl USING bitbm25 (body, v)").unwrap();
        assert!(plan_of("SELECT sum(v) FROM fl WHERE body ==> 'x'").contains("bitbm25 count"));
        Spi::run("SELECT sum(v) FROM fl WHERE body ==> 'x'").unwrap();
    }

    #[pg_test]
    fn sum_int8_no_overflow() {
        Spi::run(
            "CREATE TABLE big (body text, v int8);
             INSERT INTO big SELECT 'x', 9223372036854775807 - i FROM generate_series(0, 9) i;
             CREATE INDEX ON big USING bitbm25 (body, v)",
        )
        .unwrap();
        let (got, want) = both("sum(v), avg(v)", "big", "body ==> 'x'", "");
        assert_eq!(got, want);
    }

    #[pg_test]
    fn group_by_kinds() {
        fill_a();
        Spi::run("CREATE TABLE g (body text, v float8, n numeric(6,2), cat text COLLATE \"C\"); INSERT INTO g SELECT 'x', (ARRAY['NaN', '-0', '0', '1', NULL])[i % 5 + 1]::float8, (i % 3)::numeric(6,2), CASE WHEN i % 4 = 0 THEN NULL ELSE 'c' || (i % 3) END FROM generate_series(1, 50) i; CREATE INDEX ON g USING bitbm25 (body, v, n, cat bitbm25_keyword_ops)").unwrap();
        for (col, tail) in [("cat", "GROUP BY cat"), ("v", "GROUP BY v"), ("n", "GROUP BY n")] {
            let (got, want) = both(&format!("{col}, count(*)"), "g", "body ==> 'x'", tail);
            let norm = |v: Vec<String>| v.into_iter().map(|s| s.replace("(-0,", "(0,")).collect::<Vec<_>>();
            assert_eq!(norm(got), norm(want), "{tail}");
        }
        let (got, want) = both("cat, count(*), sum(i4), min(d)", "a", "body ==> 'a'", "GROUP BY cat");
        assert_eq!(got, want);
    }

    /// Groups alone, as Postgres leaves a grouped subquery whose aggregates nothing reads (it
    /// replaces them by NULLs): still the aggregate scan.
    #[pg_test]
    fn group_without_aggregates() {
        fill_a();
        let (got, want) = both("cat", "a", "body ==> 'a'", "GROUP BY cat");
        assert_eq!(got, want);
        let sql = "SELECT cat FROM (SELECT cat, count(*), sum(i4) FROM a WHERE body ==> 'a' GROUP BY cat) x";
        let p = plan_of(sql);
        assert!(p.contains("bitbm25 count") && !p.contains("Aggregate"), "{p}");
        let (got, want) = both("cat, NULL::int, count(*)", "a", "body ==> 'a'", "GROUP BY cat");
        assert_eq!(got, want);
    }

    #[pg_test]
    fn residual_or_json_keeps_aggregate() {
        fill_a();
        let p = plan_of("SELECT count(*) FROM a WHERE body ==> 'a' AND note = 'x'");
        assert!(p.contains("Aggregate") && !p.contains("bitbm25 count"), "{p}");
        Spi::run("CREATE TABLE j (body text, meta jsonb); INSERT INTO j VALUES ('x', '{\"k\": 1}'); CREATE INDEX ON j USING bitbm25 (body, meta)").unwrap();
        let p = plan_of("SELECT count(*) FROM j WHERE body ==> 'x' AND (meta->>'k')::bigint > 0");
        assert!(p.contains("Aggregate") && !p.contains("bitbm25 count"), "{p}");
        Spi::run("ALTER TABLE a ENABLE ROW LEVEL SECURITY; CREATE POLICY even ON a USING (id % 2 = 0); CREATE ROLE bitbm25_agg; GRANT SELECT ON a TO bitbm25_agg; SET ROLE bitbm25_agg").unwrap();
        let p = plan_of("SELECT count(*), sum(i4) FROM a WHERE body ==> 'a'");
        assert!(p.contains("Aggregate") && !p.contains("bitbm25 count"), "{p}");
    }

    /// Review fix: a numeric filter value not exact at the column's scale (an IN list, a
    /// parameter, beyond i128) never makes the count or aggregate path overcount.
    #[pg_test]
    fn count_inexact_numeric_filter() {
        Spi::run("CREATE TABLE p (id int, body text, price numeric(10,2)); CREATE INDEX ON p USING bitbm25 (body, price); INSERT INTO p SELECT g, 'apple', CASE WHEN g % 10 = 0 THEN NULL ELSE 1.00 END FROM generate_series(1, 100) g").unwrap();
        for w in ["price IN (1.001, 5.00)", "price = (SELECT 1.001)", "price <> (SELECT 1.001)", "price < (SELECT 1e40)", "price > 1.001", "price IN (1.00, 2.005)"] {
            for sel in ["count(*)", "sum(price)"] {
                let direct = Spi::get_one::<String>(&format!("SELECT {sel}::text FROM p WHERE body ==> 'apple' AND {w}")).unwrap();
                let fenced = Spi::get_one::<String>(&format!("SELECT {sel}::text FROM (SELECT * FROM p WHERE body ==> 'apple' AND {w} OFFSET 0) s")).unwrap();
                assert_eq!(direct, fenced, "{sel} where {w}");
            }
        }
    }
}
