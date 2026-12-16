//! Tests of pending entry format 2 and multi-column inserts (plan Task 5).

#[pgrx::pg_schema]
mod tests {
    use bitbm25::Value;
    use pgrx::prelude::*;
    use pgrx::PgRelation;

    use crate::descriptor::read_descriptor;
    use crate::page::meta::read_meta;

    fn rel(name: &str) -> PgRelation {
        unsafe { PgRelation::open_with_name(name).unwrap() }
    }

    /// The pending rows of `index`, as the list holds them.
    fn pending(index: &str) -> Vec<(u64, bitbm25::SchemaId, crate::row::OwnedRow)> {
        crate::pending::pending_rows(&rel(index))
            .into_iter()
            .map(|r| match r.body {
                crate::pending::PendingBody::Raw(row) => (r.tid, r.schema, row),
                crate::pending::PendingBody::Analyzed { .. } => panic!("the fixtures are pinned raw"),
            })
            .collect()
    }

    /// A table `d` and a covering index over (title, body, n, price, flag, tags, meta), created on
    /// the empty table: its build reads no row (multi-column builds come with Task 9).
    fn wide() {
        Spi::run(
            "SELECT bitbm25.test_allow_any_shape(true);
             CREATE TABLE d (id int, title text, body text, n int4, price numeric(10,2), flag bool, tags text[], meta jsonb);
             CREATE INDEX d_idx ON d USING bitbm25 (title, body, n, price, flag, tags, meta) WITH (pending_analyzed = false);
             SELECT bitbm25.test_allow_any_shape(false)",
        )
        .unwrap();
    }

    #[pg_test]
    fn entry2_round_trip() {
        wide();
        Spi::run(
            r#"INSERT INTO d VALUES
               (1, 'a title', 'a body', 7, 12.30, true, '{x,y}', '{"k": "v", "n": 3}'),
               (2, NULL, 'b', NULL, 'NaN', NULL, NULL, NULL)"#,
        )
        .unwrap();
        let rows = pending("d_idx");
        assert_eq!(rows.len(), 2);
        let r = rel("d_idx");
        let desc = read_descriptor(&r, &read_meta(&r));
        assert_eq!(rows[0].1, desc.id(), "an entry records the identity it was written under");
        let first = &rows[0].2;
        assert_eq!(first.texts[0].as_ref().unwrap().items, vec!["a title"]);
        assert_eq!(first.values[0], Value::Int(7));
        assert_eq!(first.values[1], Value::Numeric(bitbm25::Decimal::Finite { digits: 1230, scale: 2 }));
        assert_eq!(first.texts[2].as_ref().unwrap().items, vec!["x", "y"]);
        let at = desc.paths.iter().position(|p| p.path == ["k"]).unwrap();
        assert_eq!(first.texts[desc.path_field(at) as usize].as_ref().unwrap().items, vec!["v"]);
        assert_eq!(rows[1].2.texts[0], None);
        assert_eq!(rows[1].2.values[1], Value::Numeric(bitbm25::Decimal::NaN));
    }

    #[pg_test]
    fn wide_row_overflows_into_one_chain() {
        wide();
        Spi::run("INSERT INTO d (id, title, body, n) VALUES (1, repeat('t ', 3000), repeat('b ', 1500), 1)").unwrap();
        let rows = pending("d_idx");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].2.texts[0].as_ref().unwrap().items[0].len(), 6000);
        assert_eq!(rows[0].2.texts[1].as_ref().unwrap().items[0].len(), 3000);
        Spi::run("SELECT bitbm25.verify('d_idx'::regclass)").unwrap();
    }

    #[pg_test(error = "bitbm25 index d_idx: the pending list is corrupt")]
    fn overflow_crc_checked() {
        wide();
        Spi::run("INSERT INTO d (id, title) VALUES (1, repeat('t ', 6000))").unwrap();
        let p = read_meta(&rel("d_idx")).pending;
        let chain = crate::pending::overflow_chains(&rel("d_idx"), &p)[0];
        Spi::run(&format!("SELECT bitbm25.test_corrupt('d_idx'::regclass, {})", chain.first)).unwrap();
        pending("d_idx");
    }

    #[pg_test]
    fn many_paths_fit_one_page() {
        wide();
        let keys: Vec<String> = (0..3000).map(|i| format!("\"k{i}\": {i}")).collect();
        Spi::run(&format!("INSERT INTO d (id, meta) VALUES (1, '{{{}}}')", keys.join(","))).unwrap();
        let rows = pending("d_idx");
        assert_eq!(rows.len(), 1);
        let r = rel("d_idx");
        let desc = read_descriptor(&r, &read_meta(&r));
        assert_eq!(desc.paths.len(), crate::row::MAX_JSON_PATHS, "discovery stops at the cap");
        let at = desc.paths.len() - 1;
        let k: i64 = desc.paths[at].path[0][1..].parse().unwrap();
        assert_eq!(rows[0].2.values[desc.path_column(at, &bitbm25::ColumnKind::Int).unwrap() as usize], Value::Int(k));
    }

    #[pg_test]
    fn null_only_rows_appended() {
        wide();
        Spi::run("INSERT INTO d (id) VALUES (1)").unwrap();
        assert_eq!(pending("d_idx").len(), 1, "an index with covered columns holds every row");
        Spi::run("CREATE TABLE t (title text, body text); CREATE INDEX t_idx ON t USING bitbm25 (body) WITH (pending_analyzed = false)").unwrap();
        Spi::run("INSERT INTO t VALUES ('x', NULL)").unwrap();
        assert_eq!(pending("t_idx").len(), 0, "a text-only index skips rows with every text NULL");
    }

    #[pg_test]
    fn insert_discovers_path() {
        wide();
        Spi::run(r#"INSERT INTO d (id, meta) VALUES (1, '{"a": 1}')"#).unwrap();
        let g = read_meta(&rel("d_idx")).generation;
        Spi::run(r#"INSERT INTO d (id, meta) VALUES (2, '{"a": 2, "z": "v"}')"#).unwrap();
        let r = rel("d_idx");
        let meta = read_meta(&r);
        assert!(meta.generation > g, "publishing the new path is a swap");
        let desc = read_descriptor(&r, &meta);
        assert_eq!(desc.paths.iter().map(|p| p.path.join(".")).collect::<Vec<_>>(), vec!["a", "z"]);
        let rows = pending("d_idx");
        assert_eq!(rows[0].1.paths, 1, "the first entry was written under one path");
        assert_eq!(rows[1].1.paths, 2);
        assert_eq!(rows[0].2.texts[desc.path_field(1) as usize], None, "a later path reads NULL in an older entry");
    }

    #[pg_test]
    fn pending_segment_answers_multi_column() {
        wide();
        Spi::run(r#"INSERT INTO d (id, title, body, meta) VALUES (1, 'apple', 'pie', '{"k": "v"}'), (2, 'pear', NULL, NULL)"#).unwrap();
        let r = rel("d_idx");
        let v = crate::view::open_view(&r);
        let seg = v.pending.into_iter().next().expect("a pending segment").segment;
        assert_eq!(seg.info().rows, 2);
        assert_eq!(seg.info().fields as usize, read_descriptor(&r, &read_meta(&r)).field_count());
    }
}
