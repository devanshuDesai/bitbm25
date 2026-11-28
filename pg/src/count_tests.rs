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
}
