//! Tests of CREATE INDEX and verify (Task 15).

#[pgrx::pg_schema]
mod tests {
    use pgrx::prelude::*;

    use crate::testing::{assert_matches_oracle, manifest_of, parts_of};

    /// `q` with each phrase made the AND of its words: the index has no positions this round.
    fn no_phrases(q: bitbm25::Query) -> bitbm25::Query {
        use bitbm25::Query::*;
        match q {
            Phrase(ts) => And(ts.into_iter().map(Term).collect()),
            And(qs) => And(qs.into_iter().map(no_phrases).collect()),
            Or(qs) => Or(qs.into_iter().map(no_phrases).collect()),
            Not(q) => Not(Box::new(no_phrases(*q))),
            q => q,
        }
    }

    fn random(seed: u64, depth: u32) -> bitbm25::Query {
        no_phrases(bitbm25::oracle::random_query(seed, depth))
    }

    /// `n` rows of the oracle's corpus in table `t`, ids 1..=n.
    fn fill(n: usize, seed: u64) {
        Spi::run("CREATE TABLE t (id int, body text)").unwrap();
        let docs = bitbm25::oracle::corpus(n, seed, 40);
        for chunk in docs.chunks(1000).enumerate() {
            let values: Vec<String> = chunk.1.iter().enumerate().map(|(i, d)| format!("({}, '{d}')", chunk.0 * 1000 + i + 1)).collect();
            Spi::run(&format!("INSERT INTO t VALUES {}", values.join(","))).unwrap();
        }
    }

    #[pg_test]
    fn build_matches_oracle() {
        fill(20_000, 3);
        Spi::run("CREATE INDEX t_idx ON t USING bitbm25 (body) WITH (tokenizer = 'whitespace')").unwrap();
        for seed in 0..50 {
            assert_matches_oracle("t", "body", "t_idx", &random(seed, 3), 10);
        }
        for text in ["t1 t2", "t3 OR t40", "[t5, t6] AND NOT t1", "ALL OF [t0 t1 t2]"] {
            let q = bitbm25::Query::parse_tin(&"whitespace case=fold accents=fold maxtoken=256".parse().unwrap(), text).unwrap();
            assert_matches_oracle("t", "body", "t_idx", &q, 100);
        }
        Spi::run("SELECT bitbm25.verify('t_idx'::regclass)").unwrap();
    }

    #[pg_test]
    fn build_cuts_segments_at_memory() {
        fill(50_000, 5);
        Spi::run("SET maintenance_work_mem = '1MB'").unwrap();
        crate::build::CUTS.store(0, std::sync::atomic::Ordering::Relaxed);
        Spi::run("CREATE INDEX t_idx ON t USING bitbm25 (body) WITH (tokenizer = 'whitespace')").unwrap();
        assert!(crate::build::CUTS.load(std::sync::atomic::Ordering::Relaxed) > 1, "the build cut more than one segment");
        let m = manifest_of("t_idx");
        let stats: Vec<_> = m.segments.iter().map(|s| s.stats()).collect();
        assert!(bitbm25::merge_plan(&stats, 0.2).is_empty(), "the segments are as merge_plan leaves them");
        assert_eq!(m.segments.iter().map(|s| s.rows).sum::<u64>(), 50_000);
        assert_matches_oracle("t", "body", "t_idx", &bitbm25::Query::Term("t1".into()), 50);
    }

    #[pg_test]
    fn rows_added_in_any_order() {
        // ids inserted shuffled: heap order (ctids) is not id order, and no row version is dead
        Spi::run("CREATE TABLE t (id int, body text)").unwrap();
        let docs = bitbm25::oracle::corpus(5_000, 7, 40);
        let mut order: Vec<usize> = (0..docs.len()).collect();
        order.sort_by_key(|&i| (i as u64).wrapping_mul(0x9E3779B97F4A7C15));
        for chunk in order.chunks(1000) {
            let values: Vec<String> = chunk.iter().map(|&i| format!("({}, '{}')", i + 1, docs[i])).collect();
            Spi::run(&format!("INSERT INTO t VALUES {}", values.join(","))).unwrap();
        }
        Spi::run("CREATE INDEX t_idx ON t USING bitbm25 (body) WITH (tokenizer = 'whitespace', engine_tuning = 'order=added')").unwrap();
        for seed in 100..120 {
            assert_matches_oracle("t", "body", "t_idx", &random(seed, 2), 20);
        }
    }

    #[pg_test]
    fn broken_hot_chain() {
        Spi::run("CREATE TABLE t (id int, body text) WITH (fillfactor = 50)").unwrap();
        Spi::run("INSERT INTO t SELECT g, 'apple ' || g FROM generate_series(1, 200) g").unwrap();
        Spi::run("UPDATE t SET body = 'pear' WHERE id = 7").unwrap(); // HOT: no index on body yet
        Spi::run("CREATE INDEX t_idx ON t USING bitbm25 (body) WITH (tokenizer = 'whitespace')").unwrap();
        // The broken HOT chain is indexed once, at its root TID, with its newest values (an index
        // fetch follows the chain from there), so ctids from the heap can't be compared directly.
        let hits = |w: &str| bitbm25::Search::new(parts_of("t_idx"), bitbm25::Query::Term(w.into())).unwrap().count(&mut bitbm25::AllVisible).unwrap();
        assert_eq!((hits("pear"), hits("apple")), (1, 199));
        let check: bool = Spi::get_one("SELECT indcheckxmin FROM pg_index WHERE indexrelid = 't_idx'::regclass").unwrap().unwrap();
        assert!(check, "Postgres marked the index for indcheckxmin");
    }

    #[pg_test]
    fn empty_and_null_rows() {
        Spi::run("CREATE TABLE t (id int, body text)").unwrap();
        Spi::run("INSERT INTO t VALUES (1, ''), (2, '!!!'), (3, NULL), (4, 'apple pie'), (5, 'apple')").unwrap();
        Spi::run("CREATE INDEX t_idx ON t USING bitbm25 (body)").unwrap();
        let rows: u64 = manifest_of("t_idx").segments.iter().map(|s| s.rows).sum();
        assert_eq!(rows, 4, "NULL is not indexed; empty texts are, and count toward N");
        assert_matches_oracle("t", "body", "t_idx", &bitbm25::Query::Term("apple".into()), 10);
    }

    #[pg_test]
    fn unicode_round_trip() {
        Spi::run("CREATE TABLE t (id int, body text)").unwrap();
        Spi::run("INSERT INTO t VALUES (1, 'Café'), (2, '東京タワー'), (3, 'I ❤️ pizza'), (4, 'MiXeD')").unwrap();
        Spi::run("CREATE INDEX t_idx ON t USING bitbm25 (body)").unwrap();
        let a: bitbm25::Analyzer = "standard case=fold accents=fold maxtoken=256".parse().unwrap();
        // (`東京` is two terms, which TIN reads as a phrase: refused this round; `タワー` is one)
        for (text, want) in [("cafe", 1), ("CAFÉ", 1), ("タワー", 2), ("❤️", 3), ("mixed", 4)] {
            let q = bitbm25::Query::parse_tin(&a, text).unwrap_or_else(|e| panic!("{text}: {e}"));
            let s = bitbm25::Search::new(parts_of("t_idx"), q).unwrap();
            let ids: Vec<u64> = s.top_k(10).unwrap().into_iter().map(|h| h.0).collect();
            let id: i32 = Spi::get_one(&format!("SELECT id FROM t WHERE ctid = '{}'", crate::testing::ctid_text(ids[0]))).unwrap().unwrap();
            assert_eq!((ids.len(), id), (1, want), "{text}");
        }
    }

    #[pg_test]
    fn huge_row_in_build() {
        Spi::run("CREATE TABLE t (id int, body text)").unwrap();
        Spi::run("INSERT INTO t SELECT g, 'common word ' || g FROM generate_series(1, 1000) g").unwrap();
        Spi::run("INSERT INTO t VALUES (0, repeat('filler ', 7000000) || ' needle')").unwrap();
        Spi::run("SET maintenance_work_mem = '64MB'").unwrap();
        Spi::run("CREATE INDEX t_idx ON t USING bitbm25 (body) WITH (tokenizer = 'whitespace')").unwrap();
        let s = bitbm25::Search::new(parts_of("t_idx"), bitbm25::Query::Term("needle".into())).unwrap();
        assert_eq!(s.top_k(10).unwrap().len(), 1);
    }

    #[pg_test(error = "bitbm25 index t_idx: segment chain 3 is corrupt")]
    fn verify_detects_corruption() {
        fill(2_000, 9);
        Spi::run("CREATE INDEX t_idx ON t USING bitbm25 (body) WITH (tokenizer = 'whitespace')").unwrap();
        let first = manifest_of("t_idx").segments[0].chain.first;
        Spi::run(&format!("SELECT bitbm25.test_corrupt('t_idx'::regclass, {first})")).unwrap();
        Spi::run("SELECT bitbm25.verify('t_idx'::regclass)").unwrap();
    }

    /// The scan, the count and VACUUM read the table as heap pages (as amcheck does): a table of
    /// another access method, even one that is the heap's code under another name, is refused.
    #[pg_test(error = "bitbm25 indexes are only supported on tables that use the heap access method")]
    fn refuses_other_table_access_methods() {
        Spi::run("CREATE ACCESS METHOD heap_too TYPE TABLE HANDLER heap_tableam_handler").unwrap();
        Spi::run("CREATE TABLE t (id int, body text) USING heap_too").unwrap();
        Spi::run("CREATE INDEX t_idx ON t USING bitbm25 (body)").unwrap();
    }

    #[pg_test]
    fn unlogged_index_init_fork() {
        Spi::run("CREATE UNLOGGED TABLE t (body text); CREATE INDEX t_idx ON t USING bitbm25 (body)").unwrap();
        let forks: i64 = Spi::get_one("SELECT pg_relation_size('t_idx', 'init')").unwrap().unwrap();
        assert_eq!(forks, 16384, "the init fork holds a metapage and the schema descriptor's chain");
    }
}

