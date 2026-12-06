//! Tests of the covering piece's pg half (plan addendum A): numrange columns, array shapes,
//! keyword arrays' NULL elements, jsonb discovery limits.

#[pgrx::pg_schema]
mod tests {
    use std::sync::atomic::Ordering::Relaxed;

    use bitbm25::{Decimal, RangeValue, Value};
    use pgrx::prelude::*;
    use pgrx::PgRelation;

    use crate::descriptor::{read_descriptor, Descriptor};
    use crate::row::OwnedRow;

    /// An empty table with these columns, a bitbm25 index over all of them, and the descriptor
    /// (row_tests's `setup`).
    fn setup(cols: &str, index_cols: &str) -> Descriptor {
        Spi::run(&format!("SELECT bitbm25.test_allow_any_shape(true); CREATE TABLE d ({cols}); CREATE INDEX d_idx ON d USING bitbm25 ({index_cols})")).unwrap();
        (*desc_of("d_idx")).clone()
    }

    fn desc_of(index: &str) -> std::sync::Arc<Descriptor> {
        let rel = crate::testing::open_named(index);
        read_descriptor(&rel, &crate::page::meta::read_meta(&rel))
    }

    /// The row `select` returns (one column per index column), converted under `desc`, checked to
    /// survive the byte form unchanged (row_tests's `convert`).
    fn convert(desc: &Descriptor, select: &str) -> OwnedRow {
        let rel = unsafe { PgRelation::open_with_name("d_idx").unwrap() };
        let types = crate::row::key_types(&rel);
        Spi::connect(|c| {
            let t = c.select(select, Some(1), &[]).unwrap().first();
            let n = types.len();
            let (mut values, mut nulls) = (Vec::with_capacity(n), Vec::with_capacity(n));
            for i in 1..=n {
                let d: Option<pg_sys::Datum> = t.get_datum_by_ordinal(i).unwrap();
                values.push(d.unwrap_or(pg_sys::Datum::from(0)));
                nulls.push(d.is_none());
            }
            let row = unsafe { OwnedRow::from_datums(desc, values.as_ptr(), nulls.as_ptr(), &types) };
            let mut bytes = Vec::new();
            row.encode(&mut bytes);
            let back = OwnedRow::decode(desc, &bytes).expect("decodes");
            assert_eq!(back.texts, row.texts);
            assert_eq!(format!("{:?}", back.values), format!("{:?}", row.values), "values survive the byte form");
            row
        })
    }

    /// Runs `sql` in a PL/pgSQL block that catches its error and returns the error's fields:
    /// SQLSTATE, message, detail, hint, context, table, constraint (diag_tests's `fields`).
    fn fields(sql: &str) -> Vec<String> {
        let block = format!(
            "CREATE OR REPLACE FUNCTION pg_temp.diag() RETURNS text[] LANGUAGE plpgsql AS $f$
             DECLARE s text; m text; d text; h text; c text; t text; k text;
             BEGIN
               EXECUTE {};
               RETURN NULL;
             EXCEPTION WHEN OTHERS THEN
               GET STACKED DIAGNOSTICS s = RETURNED_SQLSTATE, m = MESSAGE_TEXT, d = PG_EXCEPTION_DETAIL,
                 h = PG_EXCEPTION_HINT, c = PG_EXCEPTION_CONTEXT, t = TABLE_NAME, k = CONSTRAINT_NAME;
               RETURN ARRAY[s, m, d, h, c, t, k];
             END $f$",
            pgrx::spi::quote_literal(sql)
        );
        Spi::run(&block).unwrap();
        Spi::get_one::<Vec<Option<String>>>("SELECT pg_temp.diag()").unwrap().expect("the statement raised no error").into_iter().map(|f| f.unwrap_or_default()).collect()
    }

    fn dec(digits: i128, scale: i16) -> Value<'static> {
        Value::Numeric(Decimal::Finite { digits, scale })
    }

    fn count(sql: &str) -> i64 {
        Spi::get_one::<i64>(sql).unwrap().unwrap()
    }

    // ---- numrange ----

    #[pg_test]
    fn numrange_bounds_keep_their_scale() {
        let d = setup("body text, nr numrange", "body, nr");
        let nr = |lit: &str| -> RangeValue<'static> {
            let r = convert(&d, &format!("SELECT 'x'::text, {lit}::numrange"));
            let Value::Range(v) = &r.values[0] else { panic!("{lit}: {:?}", r.values) };
            (**v).clone()
        };
        let r = nr("'[1.50,2)'");
        assert_eq!((r.lower, r.upper), (dec(150, 2), dec(2, 0)));
        assert!(r.flags.lower_inc && !r.flags.upper_inc && !r.flags.empty && !r.flags.lower_inf && !r.flags.upper_inf);
        let r = nr("'(,1.0]'");
        assert!(r.flags.lower_inf && r.flags.upper_inc && !r.flags.upper_inf);
        assert_eq!((r.lower, r.upper), (Value::Null, dec(10, 1)));
        assert!(nr("'empty'").flags.empty);
        let r = nr("numrange('-Infinity', 'Infinity', '[]')");
        assert_eq!((r.lower, r.upper), (Value::Numeric(Decimal::NegInf), Value::Numeric(Decimal::PosInf)));
        assert!(!r.flags.lower_inf && !r.flags.upper_inf, "numeric infinities are finite bounds in range terms");
        let r = nr("'[NaN,NaN]'");
        assert_eq!((r.lower, r.upper), (Value::Numeric(Decimal::NaN), Value::Numeric(Decimal::NaN)));
        let r = nr("'[12345678901234567890123456789012345678,)'");
        assert_eq!(r.lower, dec(12345678901234567890123456789012345678, 0));
        assert!(r.flags.upper_inf);
        let r = nr(&format!("'[0.{}1,1)'", "0".repeat(37)));
        assert_eq!(r.lower, dec(1, 38), "38 digits after the point");
        let r = nr("'[-1.5,-0.000]'");
        assert_eq!((r.lower, r.upper), (dec(-15, 1), dec(0, 3)), "a zero keeps its scale");
    }

    #[pg_test]
    fn numeric_any_text() {
        use crate::row::numeric_any;
        assert_eq!(numeric_any("1.50"), Ok(Decimal::Finite { digits: 150, scale: 2 }));
        assert_eq!(numeric_any("-0.001"), Ok(Decimal::Finite { digits: -1, scale: 3 }));
        assert_eq!(numeric_any("0.000"), Ok(Decimal::Finite { digits: 0, scale: 3 }));
        assert_eq!(numeric_any("NaN"), Ok(Decimal::NaN));
        assert_eq!(numeric_any("-Infinity"), Ok(Decimal::NegInf));
        assert_eq!(numeric_any("Infinity"), Ok(Decimal::PosInf));
        assert_eq!(numeric_any(&"9".repeat(38)), Ok(Decimal::Finite { digits: 10i128.pow(38) - 1, scale: 0 }));
        assert_eq!(numeric_any(&"9".repeat(39)), Err(39));
        assert_eq!(numeric_any(&format!("1.{}", "0".repeat(38))), Err(39), "digits at the display scale");
        assert_eq!(numeric_any(&format!("-0.{}1", "0".repeat(40))), Ok(Decimal::Finite { digits: -1, scale: 41 }), "leading zeros aren't digits");
    }

    #[pg_test]
    fn numrange_too_wide_refused() {
        Spi::run("CREATE TABLE r (body text, nr numrange); CREATE INDEX r_idx ON r USING bitbm25 (body, nr); INSERT INTO r VALUES ('a', '[1,2)')").unwrap();
        let f = fields("INSERT INTO r VALUES ('x', '[123456789012345678901234567890123456789,)')");
        assert_eq!(f[0], "22003", "{f:?}");
        assert_eq!(f[1], "numrange bound 123456789012345678901234567890123456789 has 39 digits, more than the 38 a bitbm25 index stores");
        assert!(f[3].starts_with("Index an expression that rounds the bounds") && f[3].ends_with("See bitbm25 error numrange-too-wide."), "{f:?}");
        let f = fields(&format!("INSERT INTO r VALUES ('x', '[1,1{})')", "0".repeat(60)));
        assert_eq!(f[1], format!("numrange bound 1{} has 61 digits, more than the 38 a bitbm25 index stores", "0".repeat(39)), "the bound's text cut at 40 characters");
        assert_eq!(count("SELECT count(*) FROM r"), 1, "the heap rows were not inserted");
    }

    #[pg_test]
    fn numrange_build_refuses_wide() {
        Spi::run("CREATE TABLE r (body text, nr numrange); INSERT INTO r VALUES ('a', '[1,2)'), ('x', '[123456789012345678901234567890123456789,)')").unwrap();
        let f = fields("CREATE INDEX r_idx ON r USING bitbm25 (body, nr)");
        assert_eq!(f[0], "22003", "{f:?}");
        assert!(f[3].ends_with("See bitbm25 error numrange-too-wide."), "{f:?}");
    }

    /// A constant the index can't hold (a bound over 38 digits) raises nothing and is decided by
    /// Postgres: the count path never takes it.
    #[pg_test]
    fn numrange_wide_constant_counts_exactly() {
        Spi::run(
            "CREATE TABLE r (id int, body text, nr numrange); CREATE INDEX r_idx ON r USING bitbm25 (body, nr);
             INSERT INTO r SELECT g, 'apple', CASE WHEN g % 10 = 0 THEN NULL WHEN g % 7 = 0 THEN 'empty' ELSE numrange(g / 4.0, g, '[)') END FROM generate_series(1, 100) g",
        )
        .unwrap();
        for w in ["nr && '[1e50,2e50)'", "nr @> 1e50", "nr && (SELECT '[1e50,2e50)'::numrange)", "nr && '(,1e50)'", "nr @> 3.50", "nr && '[2.25,4.0]'", "nr <@ '[0,1e50)'"] {
            let direct = count(&format!("SELECT count(*) FROM r WHERE body ==> 'apple' AND {w}"));
            let fenced = count(&format!("SELECT count(*) FROM (SELECT * FROM r WHERE body ==> 'apple' AND {w} OFFSET 0) s"));
            let heap = count(&format!("SELECT count(*) FROM (SELECT * FROM r WHERE body = 'apple' AND {w} OFFSET 0) s"));
            assert_eq!((direct, fenced), (heap, heap), "where {w}");
        }
    }

    // ---- arrays ----

    #[pg_test]
    fn array_shape_refused() {
        Spi::run("CREATE TABLE a (body text, ia int4[], ta text[]); CREATE INDEX a_idx ON a USING bitbm25 (body, ia, ta bitbm25_keyword_ops)").unwrap();
        for (ia, ta, col) in [("'[0:1]={1,2}'", "NULL", 2), ("'{{1,2},{3,4}}'", "NULL", 2), ("NULL", "'[2:2]={x}'", 3)] {
            let f = fields(&format!("INSERT INTO a VALUES ('x', {ia}, {ta})"));
            assert_eq!(f[0], "22023", "{ia} {ta}: {f:?}");
            assert_eq!(f[1], format!("array value of column {col} is not one-dimensional from 1"));
            assert!(f[3].starts_with("Store a one-dimensional array starting at 1") && f[3].ends_with("See bitbm25 error array-shape-unsupported."), "{f:?}");
        }
        Spi::run("INSERT INTO a VALUES ('x', '{}', '{}'), ('y', '{1,NULL}', '{a,NULL}'), ('z', NULL, NULL), ('w', '[1:2]={1,2}', '[1:1]={b}')").unwrap();
        assert_eq!(count("SELECT count(*) FROM a"), 4);
    }

    #[pg_test]
    fn keyword_array_keeps_nulls() {
        let d = setup("body text, ta text[]", "body, ta bitbm25_keyword_ops");
        let kw = |s: &str| Value::Keyword(s.as_bytes().to_vec().into());
        let r = convert(&d, "SELECT 'x'::text, ARRAY['a', NULL, 'b']");
        assert_eq!(r.values[0], Value::Multi(vec![kw("a"), Value::Null, kw("b")].into()));
        let r = convert(&d, "SELECT 'x'::text, '{}'::text[]");
        assert_eq!(r.values[0], Value::Multi(vec![].into()));
    }

    // ---- jsonb discovery limits ----

    #[pg_test]
    fn json_path_limits() {
        // depth: a 21-deep object discovers its paths of 1..=20 keys only
        let deep = (1..=21).rev().fold("1".to_string(), |inner, i| format!("{{\"k{i}\": {inner}}}"));
        let wide = (0..1010).map(|i| format!("\"a{i:04}\": \"v\"")).collect::<Vec<_>>().join(", ");
        let d = setup("meta jsonb", "meta");
        let first = convert(&d, &format!("SELECT '{deep}'::jsonb"));
        assert_eq!(first.new_paths.iter().map(|p| p.path.len()).collect::<Vec<_>>(), (1..=20).collect::<Vec<_>>());
        // the cap: a row reports at most the paths left before it
        let d = d.with_paths(&first.new_paths);
        let second = convert(&d, &format!("SELECT '{{{wide}}}'::jsonb"));
        assert_eq!(second.new_paths.len(), 980);
        assert_eq!(second.new_paths[0].path, ["a0000"], "in the row's key order");
        let d = d.with_paths(&second.new_paths);
        assert_eq!(d.paths.len(), 1000);
        assert!(convert(&d, r#"SELECT '{"zz": "v"}'::jsonb"#).new_paths.is_empty(), "none once the descriptor holds the cap");
        let more = crate::descriptor::PathDesc { column: 1, path: vec!["zz".into()], kind: crate::descriptor::JsonKind::Other };
        assert_eq!(d.with_paths(&[more]).paths.len(), 1000, "with_paths stops at the cap");

        // the same through inserts
        Spi::run("CREATE TABLE j (meta jsonb); CREATE INDEX j_idx ON j USING bitbm25 (meta)").unwrap();
        Spi::run(&format!("INSERT INTO j VALUES ('{deep}')")).unwrap();
        assert_eq!(desc_of("j_idx").paths.iter().map(|p| p.path.len()).collect::<Vec<_>>(), (1..=20).collect::<Vec<_>>());
        Spi::run(&format!("INSERT INTO j VALUES ('{{{wide}}}')")).unwrap();
        assert_eq!(desc_of("j_idx").paths.len(), 1000);
        let published = crate::descriptor::PUBLISHES.load(Relaxed);
        Spi::run(r#"INSERT INTO j VALUES ('{"zz": "v"}')"#).unwrap();
        assert_eq!(desc_of("j_idx").paths.len(), 1000);
        assert_eq!(crate::descriptor::PUBLISHES.load(Relaxed), published);
    }

    /// B5: past the cap a build discovers nothing more, so it cuts no extra segment.
    #[pg_test]
    fn json_path_cap_at_build() {
        Spi::run("CREATE TABLE j (id int, meta jsonb); INSERT INTO j SELECT i, jsonb_build_object('k' || i, 'v') FROM generate_series(1, 2000) i").unwrap();
        crate::descriptor::PUBLISHES.store(0, Relaxed);
        crate::build::FILES.store(0, Relaxed);
        Spi::run("CREATE INDEX j_idx ON j USING bitbm25 (meta)").unwrap();
        assert_eq!(desc_of("j_idx").paths.len(), 1000);
        assert_eq!(crate::descriptor::PUBLISHES.load(Relaxed), 1, "the pre-pass's descriptor only");
        assert_eq!(crate::build::FILES.load(Relaxed), 1, "one build file");
        assert_eq!(count("SELECT bitbm25.test_segments('j_idx'::regclass)"), 1);
    }
}
