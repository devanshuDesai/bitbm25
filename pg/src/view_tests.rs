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
        let mut d = (*crate::descriptor::read_descriptor(&idx, &crate::page::meta::read_meta(&idx))).clone();
        d.base.fields[0].analysis_version += 1;
        {
            let guard = crate::page::manifest::structure_lock(&idx, true).expect("waited for");
            crate::descriptor::publish(&idx, &guard, &d);
        }
        open_view(&idx);
    }

    /// `bitbm25.cache_bytes`: the bytes of the index's cache files, what it takes on disk beside its pages.
    #[pg_test]
    fn cache_bytes_counts_the_cache_files() {
        let idx = index(3000);
        let meta = crate::page::meta::read_meta(&idx);
        // the build wrote every segment's cache file: no first query builds one
        let paths: Vec<_> = crate::testing::manifest_of("t_idx").segments.iter().map(|e| crate::cache::segment_path(&idx, meta.incarnation, e)).collect();
        let files: u64 = paths.iter().map(|p| std::fs::metadata(p).expect("seeded by the build").len()).sum();
        assert!(files > 0);
        assert_eq!(Spi::get_one::<i64>("SELECT bitbm25.cache_bytes('t_idx'::regclass)").unwrap(), Some(files as i64));
        // a missing one is built on demand, as before
        std::fs::remove_file(&paths[0]).unwrap();
        let _ = open_view(&idx);
        assert_eq!(Spi::get_one::<i64>("SELECT bitbm25.cache_bytes('t_idx'::regclass)").unwrap(), Some(files as i64));
    }

    /// The SQL functions that take an index read its pages only if it is a bitbm25 index.
    #[pg_test(error = "\"t\" is not a bitbm25 index")]
    fn cache_bytes_refuses_a_table() {
        let _ = index(10);
        Spi::run("SELECT bitbm25.cache_bytes('t'::regclass)").unwrap();
    }

    #[pg_test(error = "\"t_btree\" is not a bitbm25 index")]
    fn verify_refuses_another_index() {
        let _ = index(10);
        Spi::run("CREATE INDEX t_btree ON t (id); SELECT bitbm25.verify('t_btree'::regclass)").unwrap();
    }

    #[pg_test(error = "permission denied for function cache_bytes")]
    fn cache_bytes_is_not_for_public() {
        let _ = index(10);
        Spi::run("CREATE ROLE bitbm25_sizer; SET ROLE bitbm25_sizer; SELECT bitbm25.cache_bytes('t_idx'::regclass)").unwrap();
    }
}
