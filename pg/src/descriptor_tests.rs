//! Tests of the schema descriptor and metapage layout 2 (plan Task 3).

#[pgrx::pg_schema]
mod tests {
    use bitbm25::ColumnKind;
    use pgrx::prelude::*;
    use pgrx::PgRelation;

    use crate::descriptor::{read_descriptor, BaseDescriptor, Descriptor, JsonKind, PathDesc};
    use crate::page::meta::read_meta;

    fn index(name: &str) -> PgRelation {
        unsafe { PgRelation::open_with_name(name).unwrap() }
    }

    fn stored(name: &str) -> std::sync::Arc<Descriptor> {
        let rel = index(name);
        read_descriptor(&rel, &read_meta(&rel))
    }

    const WIDE: &str = "SELECT bitbm25.test_allow_any_shape(true); CREATE TABLE d (title text, body text, tags text[], category text, price numeric(10,2), at timestamptz, flag bool, id uuid, during tstzrange, nums int4[], meta jsonb);
        CREATE INDEX d_idx ON d USING bitbm25 (title, body bitbm25_text_ops (stemmer = 'en'), tags, category bitbm25_keyword_ops, price, at, flag, id, during, nums, meta)";

    #[pg_test]
    fn schema_round_trip() {
        Spi::run(WIDE).unwrap();
        let d = stored("d_idx");
        assert_eq!(Descriptor::decode(&d.encode()), *d);
        assert_eq!(d.base.fields.iter().map(|f| f.column).collect::<Vec<_>>(), vec![1, 2, 3]);
        assert!(d.base.fields[1].analyzer.contains("stem=english"));
        let kinds: Vec<(i16, ColumnKind, bool)> = d.base.columns.iter().map(|c| (c.column, c.kind.clone(), c.multi)).collect();
        assert_eq!(
            kinds,
            vec![
                (4, ColumnKind::Keyword, false),
                (5, ColumnKind::Numeric { scale: 2 }, false),
                (6, ColumnKind::TimestampTz, false),
                (7, ColumnKind::Bool, false),
                (8, ColumnKind::Uuid, false),
                (9, ColumnKind::Range(Box::new(ColumnKind::TimestampTz)), false),
                (10, ColumnKind::Int, true),
            ]
        );
        assert_eq!(d.base.json_columns, vec![11]);
        assert!(d.base.indexes_every_row);
        assert_eq!(d.order_field, Some(0), "no option: the first text field until the build chooses (Task 9)");
    }

    #[pg_test]
    fn fingerprint_stable_and_path_free() {
        Spi::run(WIDE).unwrap();
        let d = stored("d_idx");
        assert_eq!(BaseDescriptor::from_catalog(&index("d_idx")).fingerprint(), d.base.fingerprint(), "recomputed from the catalog");
        let more = d.with_paths(&[PathDesc { column: 11, path: vec!["a".into()], kind: JsonKind::Number }]);
        assert_eq!(more.id().base, d.id().base);
        assert_eq!(more.id().paths, d.id().paths + 1);
        let mut other_order = (*d).clone();
        other_order.order_field = Some(1);
        assert_eq!(other_order.id(), d.id(), "the resolved order field is outside the fingerprint");
        Spi::run("CREATE INDEX d2 ON d USING bitbm25 (title, body bitbm25_text_ops (stemmer = 'en'), tags, category bitbm25_keyword_ops, price, at, flag, id, during, nums, meta)").unwrap();
        assert_eq!(stored("d2").id(), d.id(), "the same definition, the same identity");
    }

    #[pg_test(error = "column \"price\" is unconstrained numeric")]
    fn refuses_unconstrained_numeric() {
        Spi::run("SELECT bitbm25.test_allow_any_shape(true); CREATE TABLE d (price numeric); CREATE INDEX ON d USING bitbm25 (price)").unwrap();
    }

    #[pg_test(error = "column \"price\" is numeric(40,2), wider than 38 digits")]
    fn refuses_wide_numeric() {
        Spi::run("SELECT bitbm25.test_allow_any_shape(true); CREATE TABLE d (price numeric(40,2)); CREATE INDEX ON d USING bitbm25 (price)").unwrap();
    }

    #[pg_test(error = "column \"r\" is a numrange, which bitbm25 indexes don't cover yet")]
    fn refuses_numrange() {
        Spi::run("SELECT bitbm25.test_allow_any_shape(true); CREATE TABLE d (r numrange); CREATE INDEX ON d USING bitbm25 (r)").unwrap();
    }

    #[pg_test(error = "bitbm25 can't cover column \"v\" of type character varying[]")]
    fn refuses_varchar_array() {
        Spi::run("SELECT bitbm25.test_allow_any_shape(true); CREATE TABLE d (v varchar[]); CREATE INDEX ON d USING bitbm25 (v)").unwrap();
    }

    #[pg_test(error = "bitbm25 can't cover column \"p\" of type point")]
    fn refuses_point() {
        Spi::run("SELECT bitbm25.test_allow_any_shape(true); CREATE TABLE d (p point); CREATE INDEX ON d USING bitbm25 (p)").unwrap();
    }

    #[pg_test(error = "the index was built by another version of pg_bitbm25; run REINDEX")]
    fn old_layout_refused() {
        Spi::run("CREATE TABLE t (body text); CREATE INDEX t_idx ON t USING bitbm25 (body)").unwrap();
        Spi::run("SELECT bitbm25.test_write_layout1_meta('t_idx'::regclass)").unwrap();
        Spi::run("SELECT * FROM t WHERE body ==> 'x'").unwrap();
    }

    #[pg_test(error = "run REINDEX after changing k1, b or analysis options")]
    fn option_change_needs_reindex() {
        Spi::run("CREATE TABLE t (body text); CREATE INDEX t_idx ON t USING bitbm25 (body)").unwrap();
        Spi::run("ALTER INDEX t_idx SET (k1 = 2)").unwrap();
        Spi::run("SELECT * FROM t WHERE body ==> 'x'").unwrap();
    }

    #[pg_test]
    fn retired_change_needs_no_reindex() {
        Spi::run("CREATE TABLE t (body text); CREATE INDEX t_idx ON t USING bitbm25 (body); CREATE INDEX t_idx2 ON t USING bitbm25 (body)").unwrap();
        Spi::run("ALTER INDEX t_idx SET (retired = true, max_mutable_segment_size = 200000, dead_percent_threshold = 0.5)").unwrap();
        assert_eq!(BaseDescriptor::from_catalog(&index("t_idx")).fingerprint(), stored("t_idx").base.fingerprint());
    }

    #[pg_test]
    fn schema_publication_owns_pages() {
        Spi::run("CREATE TABLE t (body text); CREATE INDEX t_idx ON t USING bitbm25 (body)").unwrap();
        let rel = index("t_idx");
        let first = read_meta(&rel).schema;
        Spi::run("SELECT bitbm25.test_republish('t_idx'::regclass)").unwrap();
        Spi::run("SELECT bitbm25.test_republish('t_idx'::regclass)").unwrap();
        let (meta, m) = (read_meta(&rel), crate::testing::manifest_of("t_idx"));
        assert_ne!(meta.schema.chain_id, first.chain_id);
        let live = crate::page::manifest::chain_pages(&rel, &meta.schema, crate::page::stamp::Kind::Schema);
        for p in &live {
            assert!(!m.free.contains(*p), "a live schema page is free");
            assert!(!meta.in_flight.iter().any(|c| c.pages.contains(*p)), "a live schema page is still claimed");
        }
        assert!(m.retired.iter().any(|r| r.pages.contains(first.first)), "the first schema chain is retired");
        assert_eq!(*stored("t_idx"), *stored("t_idx"));
    }

    #[pg_test]
    fn verify_checks_schema_chain() {
        Spi::run("CREATE TABLE t (body text); CREATE INDEX t_idx ON t USING bitbm25 (body)").unwrap();
        Spi::run("SELECT bitbm25.verify('t_idx'::regclass)").unwrap();
        let first = read_meta(&index("t_idx")).schema.first;
        Spi::run(&format!("SELECT bitbm25.test_corrupt_stamp('t_idx'::regclass, {first})")).unwrap();
        let r = PgTryBuilder::new(|| Spi::run("SELECT bitbm25.verify('t_idx'::regclass)").is_ok()).catch_others(|_| false).execute();
        assert!(!r, "verify reads the schema chain");
    }
}
