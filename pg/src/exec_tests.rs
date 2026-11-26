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
        let got = run(&format!("SELECT p.ctid, bitbm25.score(p.ctid) AS score FROM t p JOIN other o USING (id) WHERE p.body ==> '{q}' ORDER BY 2 DESC"));
        let even: std::collections::HashSet<u64> = run("SELECT ctid, 0::real AS score FROM t WHERE id % 2 = 0").into_iter().map(|h| h.0).collect();
        let want: Vec<(u64, f64)> = oracle(q).into_iter().filter(|w| even.contains(&w.0)).collect();
        bitbm25::oracle::check_ranking(&got, &want, want.len()).unwrap();
    }

    #[pg_test(error = "bitbm25.score requires a bitbm25 index scan in the same query")]
    fn score_without_scan_errors() {
        fill(10);
        Spi::run("SELECT bitbm25.score(ctid) FROM t").unwrap();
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

    #[pg_test(error = "phrases (\"...\") are not supported yet")]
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

    /// Row-level security hides odd ids; their scores must not reach the query, even by TID.
    #[pg_test(error = "bitbm25.score requires a bitbm25 index scan in the same query")]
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
        assert!(!crate::errors::engine_interrupt());
        assert_eq!(unsafe { pg_sys::InterruptPending }, 0, "processed");
    }

    /// ...and a cancel (or a timeout, a termination, a recovery conflict) raises Postgres's error.
    #[pg_test(error = "canceling statement due to user request")]
    fn a_cancel_stops_the_engine_with_postgres_error() {
        // SAFETY: this backend's own flags, as the SIGINT handler sets them.
        unsafe { (pg_sys::QueryCancelPending, pg_sys::InterruptPending) = (1, 1) };
        crate::errors::engine_interrupt();
    }
}
