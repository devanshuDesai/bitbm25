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

    /// The manifests this backend decoded, and the pages of page chains it read, while `f` ran.
    fn manifest_reads(f: impl FnOnce()) -> (u64, u64) {
        use crate::mutations::{ops_done, Op};
        crate::page::alloc::work::take();
        let pages = ops_done(Op::Page);
        f();
        (crate::page::alloc::work::take().decodes, ops_done(Op::Page) - pages)
    }

    fn count(word: &str) -> i64 {
        Spi::get_one::<i64>(&format!("SELECT count(*) FROM t WHERE body ==> '{word}'")).unwrap().unwrap()
    }

    /// Queries that read the index each their own way: a count, a ranking, a plain scan, and
    /// (planned with a query text the estimate hasn't seen) the planner's own reading.
    fn queries(k: i32) {
        Spi::run(&format!(
            "SELECT count(*) FROM t WHERE body ==> 't1 OR k{k}';
             SELECT id FROM t WHERE body ==> 't1 OR k{k}' ORDER BY bitbm25.score(ctid) DESC LIMIT 5;
             SELECT id FROM t WHERE body ==> 't1 OR k{k}'"
        ))
        .unwrap();
    }

    /// A backend that has read an index's manifest for a query reads no page of it for the next,
    /// while no swap publishes another: the segment list is kept. A swap (a flush here) is seen by
    /// the query after it, which reads the manifest once and keeps that one.
    #[pg_test]
    fn warm_queries_read_no_manifest_page() {
        let idx = index(3000);
        crate::view::forget(&idx);
        assert!(manifest_reads(|| queries(0)).0 >= 1, "the first query reads the manifest");
        assert_eq!(manifest_reads(|| queries(1)), (0, 0), "warm queries read no manifest page");
        let before = count("t1");
        Spi::run("INSERT INTO t VALUES (90001, 't1 fresh')").unwrap();
        assert_eq!(manifest_reads(|| assert_eq!(count("t1"), before + 1)), (0, 0), "a pending row changes no manifest");
        crate::test_helpers::flush_all("t_idx");
        let r = manifest_reads(|| assert_eq!((count("t1"), count("fresh")), (before + 1, 1)));
        assert!(r.0 >= 1, "the query after a flush reads the new manifest");
        assert_eq!(manifest_reads(|| queries(2)), (0, 0), "and keeps it");
        assert_eq!(crate::testing::manifest_of("t_idx").segments.len(), open_view(&idx).entries.len());
    }

    /// An index rebuilt under the same name, whose generation is what it was: a new relfilenode
    /// (REINDEX, DROP and CREATE) or the same one with a new incarnation (TRUNCATE of a table made in
    /// this transaction, which empties its storage in place). The next query reads the new index's
    /// manifest.
    #[pg_test]
    fn a_rebuilt_index_is_read_anew() {
        let fill = |word: &str| Spi::run(&format!("INSERT INTO t SELECT g, '{word} t1' FROM generate_series(1, 100) g")).unwrap();
        let state = || {
            let m = crate::testing::meta_of("t_idx");
            let l = unsafe { (*crate::testing::open_named("t_idx").as_ptr()).rd_locator.relNumber };
            (l, m.incarnation, m.generation)
        };
        Spi::run("CREATE TABLE t (id int, body text)").unwrap();
        fill("old");
        let create = "CREATE INDEX t_idx ON t USING bitbm25 (body) WITH (tokenizer = 'whitespace')";
        Spi::run(create).unwrap();
        assert_eq!((count("old"), count("new")), (100, 0));
        let a = state();
        Spi::run("DELETE FROM t").unwrap();
        fill("new");
        Spi::run("REINDEX INDEX t_idx").unwrap();
        let b = state();
        assert!(b.0 != a.0 && b.2 == a.2, "another relfilenode, the same generation: {a:?} {b:?}");
        assert_eq!((count("old"), count("new")), (0, 100), "REINDEX");
        Spi::run("DROP INDEX t_idx; DELETE FROM t").unwrap();
        fill("old");
        Spi::run(create).unwrap();
        assert_eq!((count("old"), count("new")), (100, 0), "DROP and CREATE");
        let c = state();
        Spi::run("TRUNCATE t").unwrap();
        assert_eq!((count("old"), count("new")), (0, 0), "TRUNCATE");
        fill("new");
        crate::test_helpers::flush_all("t_idx");
        let d = state();
        assert!(d.0 == c.0 && d.1 != c.1, "the same relfilenode, another incarnation: {c:?} {d:?}");
        assert_eq!((count("old"), count("new")), (0, 100), "TRUNCATE and a flush");
        assert_eq!(d.2, c.2, "the same generation");
    }

    /// Only queries take the kept list. With a page of the manifest damaged after this backend's
    /// query read it, `verify`, a VACUUM's cleanup, a flush and the inspection functions read the
    /// page and refuse it, and so does a query of a backend that hasn't read it.
    #[pg_test]
    fn everything_but_a_warm_query_reads_the_manifest() {
        use crate::page::stamp::{write_stamp_for_test, Kind, Stamp};
        let idx = index(3000);
        let want = count("t1");
        Spi::run("INSERT INTO t VALUES (90001, 'unflushed')").unwrap();
        let chain = crate::testing::meta_of("t_idx").manifest;
        // (written here: `test_corrupt_chain_link` forgets what this backend read)
        let other = Stamp::new(Kind::Manifest, chain.chain_id + 1_000_000, 0, pg_sys::InvalidBlockNumber);
        write_stamp_for_test(&idx, chain.first, other);
        assert_eq!(count("t1"), want, "a warm query needs no manifest page");
        let refused = |what: &str, f: &dyn Fn()| {
            let e = crate::diag::catching(f).expect_err(what);
            assert!(e.contains("corrupt"), "{what}: {e}");
        };
        refused("verify", &|| Spi::run("SELECT bitbm25.verify('t_idx'::regclass)").unwrap());
        refused("a flush", &|| crate::test_helpers::flush_all("t_idx"));
        refused("VACUUM's cleanup", &|| crate::test_helpers::cleanup("t_idx"));
        refused("VACUUM's bulk delete", &|| drop(crate::test_helpers::bulk_delete("t_idx", &Default::default())));
        refused("segment_count", &|| Spi::run("SELECT bitbm25.segment_count('t_idx'::regclass)").unwrap());
        refused("index_info", &|| Spi::run("SELECT bitbm25.index_info('t_idx'::regclass)").unwrap());
        crate::view::forget(&idx);
        refused("a cold query", &|| drop(count("t1")));
    }

    /// A VACUUM's merge charges nothing for what the backend's caches hold of the index, so it lets go
    /// of the kept list with the slots (A3), as an inserter's planning does with those it prunes.
    #[pg_test]
    fn pruning_drops_the_segment_list() {
        let idx = index(3000);
        queries(0);
        assert_eq!(manifest_reads(|| queries(1)).0, 0, "kept");
        let v = open_view(&idx);
        crate::view::prune_slots_at(&idx, v.incarnation, &[]);
        assert!(manifest_reads(|| queries(2)).0 >= 1, "read again after the slots went");
        assert_eq!(manifest_reads(|| queries(3)).0, 0, "kept again");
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
