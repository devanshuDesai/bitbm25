//! Tests of cache files and the per-backend view (Task 16).

#[pgrx::pg_schema]
mod tests {
    use pgrx::prelude::*;
    use pgrx::PgRelation;

    use crate::testing::parts_of;
    use crate::view::open_view;

    fn index(rows: usize) -> PgRelation {
        Spi::run("CREATE TABLE t (id int, body text)").unwrap();
        let docs = bitbm25::oracle::corpus(rows, 11, 30);
        let values: Vec<String> = docs.iter().enumerate().map(|(i, d)| format!("({i}, '{d}')")).collect();
        Spi::run(&format!("INSERT INTO t VALUES {}", values.join(","))).unwrap();
        Spi::run("CREATE INDEX t_idx ON t USING bitbm25 (body) WITH (tokenizer = 'whitespace')").unwrap();
        unsafe { PgRelation::open_with_name_and_share_lock("t_idx").unwrap() }
    }

    fn hits(parts: Vec<bitbm25::Part>, word: &str) -> Vec<(u64, f32)> {
        bitbm25::Search::new(parts, bitbm25::Query::Term(word.into())).unwrap().top_k(50).unwrap()
    }

    #[pg_test]
    fn view_equals_pages() {
        let idx = index(3000);
        let v = open_view(&idx);
        for w in ["t0", "t1", "t17", "t250"] {
            assert_eq!(hits(v.all_parts(), w), hits(parts_of("t_idx"), w), "{w}");
        }
        assert_eq!(open_view(&idx).generation, v.generation);
    }

    #[pg_test]
    fn truncate_same_transaction() {
        Spi::run("CREATE TABLE t (id int, body text)").unwrap();
        Spi::run("INSERT INTO t SELECT g, 'old words ' || g FROM generate_series(1, 500) g").unwrap();
        Spi::run("CREATE INDEX t_idx ON t USING bitbm25 (body) WITH (tokenizer = 'whitespace')").unwrap();
        let idx = || unsafe { PgRelation::open_with_name_and_share_lock("t_idx").unwrap() };
        assert_eq!(hits(open_view(&idx()).all_parts(), "old").len(), 50);
        Spi::run("TRUNCATE t").unwrap();
        Spi::run("INSERT INTO t SELECT g, 'new words ' || g FROM generate_series(1, 300) g").unwrap();
        Spi::run("REINDEX INDEX t_idx").unwrap();
        let v = open_view(&idx());
        assert!(hits(v.all_parts(), "old").is_empty(), "no old segment is served");
        assert_eq!(hits(v.all_parts(), "new").len(), 50);
    }

    #[pg_test(error = "the index was built by another version of pg_bitbm25; run REINDEX")]
    fn reindex_needed_on_version_change() {
        let idx = index(100);
        crate::page::meta::update_meta(&idx, |m| m.analysis_version += 1);
        open_view(&idx);
    }
}
