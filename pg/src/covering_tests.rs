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

    // ---- Task 12: array and range predicates in the tree ----

    fn plan_of(sql: &str) -> String {
        Spi::connect(|c| c.select(&format!("EXPLAIN (COSTS OFF) {sql}"), None, &[]).unwrap().map(|r| r.get::<String>(1).unwrap().unwrap()).collect::<Vec<_>>().join("\n"))
    }

    fn tree(sql: &str) -> String {
        Spi::get_one::<String>(&format!("SELECT bitbm25.test_tree({})", pgrx::spi::quote_literal(sql))).unwrap().unwrap_or_default()
    }

    fn ids(sql: &str) -> Vec<i32> {
        let mut v: Vec<i32> = Spi::connect(|c| c.select(sql, None, &[]).unwrap().map(|r| r.get::<i32>(1).unwrap().unwrap()).collect());
        v.sort();
        v
    }

    /// Table `ar` (revision A2's B9): arrays and ranges of every covered kind, each column cycling
    /// through NULL, empty values, NULL elements, NaN and signed zeros, unbounded, exclusive and
    /// empty ranges, numrange bounds at several scales and of 38 digits; half the rows before the
    /// index (the build), half after (the pending list). Engine columns: id 0, ia 1, na 2, ta 3,
    /// tn 4, fa 5, ir 6, i8r 7, dr 8, tr 9, tzr 10, nr 11.
    fn fill_ar() {
        const COLS: &[(&str, &[&str])] = &[
            ("int4[]", &["NULL", "{}", "{NULL}", "{1,NULL}", "{1,2}", "{2,2,3}", "{3}", "{5,1}", "{1}", "{4,NULL,6}", "{2,1}"]),
            ("numeric(10,2)[]", &["NULL", "{}", "{1.00}", "{1.5,NULL}", "{2.25,1}", "{NULL}"]),
            ("text[]", &["NULL", "{}", "{NULL}", "{a,NULL}", "{a,b}", "{b}", "{c,a}", "{\"\",a}", "{B}", "{a,a}", "{b,a}", "{a}"]),
            ("text[]", &["NULL", "{}", "{a}", "{A,b}", "{NULL,b}", "{b,a}", "{ä}"]),
            ("float8[]", &["NULL", "{}", "{NaN}", "{-0}", "{0}", "{0,NULL}", "{1.5,NaN}", "{-Infinity,2}", "{NULL}", "{-0,1}"]),
            ("int4range", &["NULL", "empty", "(,)", "[1,5)", "[5,6)", "(,3)", "[3,)", "[2,4]", "[6,8)", "[1,2)", "[0,1)", "(,5)", "[4,5)"]),
            ("int8range", &["NULL", "empty", "[-9223372036854775808,0)", "[0,9223372036854775807)", "(,)", "[5,10)", "[10,)", "(,5)"]),
            ("daterange", &["NULL", "empty", "[2020-01-01,2020-02-01)", "(,2020-01-15)", "[2020-01-15,)", "[2020-02-01,2020-03-01)", "(,)", "[2019-12-31,2020-01-01]", "[2020-03-01,infinity)"]),
            ("tsrange", &["NULL", "empty", "[2020-01-01 00:00,2020-01-02 00:00)", "(2020-01-01,2020-01-03]", "(,2020-01-02)", "[2020-01-02,)", "[2020-01-01,2020-01-01]", "(,)", "[2020-01-03,2020-01-04)"]),
            ("tstzrange", &["NULL", "empty", "[2020-01-01 00:00+00,2020-01-02 00:00+00)", "(2020-01-01 12:00+00,2020-01-03 00:00+00]", "(,2020-01-02 00:00+00)", "[2020-01-02 00:00+00,)", "[-infinity,infinity]", "[2020-01-01 00:00+00,2020-01-01 00:00+00]"]),
            ("numrange", &["NULL", "empty", "[1.0,2)", "[1.00,2.0)", "[1.5,3]", "[NaN,NaN]", "(-Infinity,Infinity)", "[-Infinity,1.5)", "(,1.0]", "[12345678901234567890123456789012345678,)", "[0.00000000000000000000000000000000000001,1)", "[2.00,3)", "[3,4)", "(1,NaN)", "[1.5,1.5]", "(2,3)"]),
        ];
        let lit = |s: &&str| if *s == "NULL" { "NULL".to_string() } else { pgrx::spi::quote_literal(s) };
        let values: Vec<String> = COLS.iter().map(|(ty, vs)| format!("(ARRAY[{}]::text[])[1 + g % {}]::{ty}", vs.iter().map(lit).collect::<Vec<_>>().join(", "), vs.len())).collect();
        let insert = |from: i32, to: i32| format!("INSERT INTO ar SELECT g, CASE WHEN g % 9 = 0 THEN 'y' ELSE 'x' END, {} FROM generate_series({from}, {to}) g", values.join(", "));
        Spi::run(&format!(
            "CREATE TABLE ar (id int, body text, ia int4[], na numeric(10,2)[], ta text[] COLLATE \"C\", tn text[], fa float8[],
                              ir int4range, i8r int8range, dr daterange, tr tsrange, tzr tstzrange, nr numrange);
             {};
             CREATE INDEX ar_idx ON ar USING bitbm25 (body, id, ia, na, ta bitbm25_keyword_ops, tn bitbm25_keyword_ops, fa, ir, i8r, dr, tr, tzr, nr);
             {}",
            insert(1, 130),
            insert(131, 260)
        ))
        .unwrap();
    }

    /// `p` and `NOT (p)` over `ar` through the index (the count scan, which has no heap recheck,
    /// and the row scan) equal Postgres's evaluation over a fenced row scan.
    fn equal_fenced(p: &str) {
        for w in [p.to_string(), format!("NOT ({p})")] {
            let direct = format!("SELECT count(*) FROM ar WHERE body ==> 'x' AND {w}");
            let plan = plan_of(&direct);
            assert!(plan.contains("bitbm25 count") && !plan.contains("Aggregate"), "where {w}: not pushed whole: {plan}");
            let fenced = format!("FROM (SELECT * FROM ar WHERE body ==> 'x' OFFSET 0) s WHERE {w}");
            assert_eq!(count(&direct), count(&format!("SELECT count(*) {fenced}")), "count where {w}");
            assert_eq!(ids(&format!("SELECT id FROM ar WHERE body ==> 'x' AND {w}")), ids(&format!("SELECT id {fenced}")), "ids where {w}");
        }
    }

    /// The same for a predicate the index can't hold exactly: never the count scan, and the row
    /// scan (Postgres deciding it from the heap) still equal.
    fn equal_fenced_not_counted(p: &str) {
        for w in [p.to_string(), format!("NOT ({p})")] {
            let direct = format!("SELECT count(*) FROM ar WHERE body ==> 'x' AND {w}");
            let plan = plan_of(&direct);
            assert!(!plan.contains("bitbm25 count"), "where {w}: the count scan: {plan}");
            let fenced = format!("FROM (SELECT * FROM ar WHERE body ==> 'x' OFFSET 0) s WHERE {w}");
            assert_eq!(count(&direct), count(&format!("SELECT count(*) {fenced}")), "count where {w}");
            assert_eq!(ids(&format!("SELECT id FROM ar WHERE body ==> 'x' AND {w}")), ids(&format!("SELECT id {fenced}")), "ids where {w}");
        }
    }

    #[pg_test]
    fn array_and_range_trees() {
        fill_ar();
        let t = |w: &str| tree(&format!("SELECT id FROM ar WHERE body ==> 'x' AND {w}"));
        for (w, want) in [
            ("3 < ANY(ia)", "Filter Cmp(Gt) col 1"),
            ("3::int8 >= ANY(ia)", "Filter Cmp(Le) col 1"),
            ("3 < ALL(ia)", "Filter All(Gt) col 1"),
            ("NULL::int = ALL(ia)", "Filter All(Eq) col 1"),
            ("ia && '{1,5}'", "Filter Range(Overlaps) col 1"),
            ("'{1,5}' && ia", "Filter Range(Overlaps) col 1"),
            ("ia @> '{1}'", "Filter Array(Contains) col 1"),
            ("'{1}' <@ ia", "Filter Array(Contains) col 1"),
            ("ia <@ '{1,2,3}'", "Filter Array(ContainedBy) col 1"),
            ("'{1,2,3}' @> ia", "Filter Array(ContainedBy) col 1"),
            ("ia = '{1,2}'", "Filter Array(Equals) col 1"),
            ("'{1,NULL}' = ia", "Filter Array(Equals) col 1"),
            ("ia <> '{1,2}'", "Not(Filter Array(Equals) col 1)"),
            ("NOT (ia <> '{1,2}')", "Filter Array(Equals) col 1"),
            ("ia IS NULL", "Filter IsNull col 1"),
            ("1.5 = ANY(na)", "Filter Cmp(Eq) col 2"),
            ("'b' > ANY(ta)", "Filter Cmp(Lt) col 3"),
            ("ta = '{a,NULL}'", "Filter Array(Equals) col 3"),
            ("'a' = ALL(tn)", "Filter All(Eq) col 4"),
            ("tn && '{a}'", "Filter Range(Overlaps) col 4"),
            ("fa = '{-0}'", "Filter Array(Equals) col 5"),
            ("ir << '[5,6)'", "Filter Range(Left) col 6"),
            ("'[5,6)' >> ir", "Filter Range(Left) col 6"),
            ("ir >> '[5,6)'", "Filter Range(Right) col 6"),
            ("ir &< '[5,6)'", "Filter Range(NotRight) col 6"),
            ("ir &> '[5,6)'", "Filter Range(NotLeft) col 6"),
            ("ir -|- '[5,6)'", "Filter Range(Adjacent) col 6"),
            ("'[5,6)' -|- ir", "Filter Range(Adjacent) col 6"),
            ("ir < '[3,4)'", "Filter Cmp(Lt) col 6"),
            ("ir <> '[3,4)'", "Filter Cmp(Ne) col 6"),
            ("'[3,4)' >= ir", "Filter Cmp(Le) col 6"),
            ("lower(ir) < 3", "Filter Bound { upper: false, op: Lt } col 6"),
            ("3 > upper(ir)", "Filter Bound { upper: true, op: Lt } col 6"),
            ("upper(i8r) >= 5", "Filter Bound { upper: true, op: Ge } col 7"),
            ("isempty(ir)", "Filter Test(IsEmpty) col 6"),
            ("NOT lower_inf(ir)", "Not(Filter Test(LowerInf) col 6)"),
            ("upper_inf(tzr)", "Filter Test(UpperInf) col 10"),
            ("lower(dr) >= '2020-01-15'", "Filter Bound { upper: false, op: Ge } col 8"),
            ("nr @> 1.50", "Filter Range(Contains) col 11"),
            ("lower(nr) >= 1.0", "Filter Bound { upper: false, op: Ge } col 11"),
            ("nr = '[1.00,2)'", "Filter Cmp(Eq) col 11"),
        ] {
            assert_eq!(t(w), format!("And(Leaf 0, {want})"), "{w}");
        }
        for (w, rule) in [
            ("'[5,6)' &< ir", "NonDefaultOperator"),
            ("ia::text = '{1}'", "UncoveredColumn"),
            ("ia < '{1,2}'", "MultiValuedColumn"),
            ("'b' > ANY(tn)", "KeywordOrderNeedsCCollation"),
            ("lower(ir) IS NULL", "Unrecognized"),
            ("isempty(ir * '[1,2)')", "Unrecognized"),
            ("id = ANY(ia)", "UncoveredColumn"),
        ] {
            assert_eq!(t(w), format!("And(Leaf 0, Residual({rule}))"), "{w}");
        }
        let round_trip = |w: &str| Spi::get_one::<bool>(&format!("SELECT bitbm25.test_tree_round_trip({})", pgrx::spi::quote_literal(&format!("SELECT id FROM ar WHERE body ==> 'x' AND {w}")))).unwrap().unwrap();
        for w in ["3 < ALL(ia)", "ia <> '{1}'", "ia <@ '{1}'", "ir -|- '[1,2)'", "ir &> '[1,2)'", "upper(ir) >= 3", "lower(ir) <> 3", "NOT upper_inf(ir)", "isempty(nr)"] {
            assert!(round_trip(w), "{w}");
        }
        // a nondeterministic collation keeps every equality form of a keyword array to Postgres
        if Spi::get_one::<bool>("SELECT EXISTS (SELECT FROM pg_collation WHERE collprovider = 'i')").unwrap().unwrap() {
            Spi::run("CREATE COLLATION nd (provider = icu, locale = 'und', deterministic = false)").unwrap();
            for w in ["tn && ('{a}'::text[] COLLATE nd)", "'a' = ANY(tn COLLATE nd)", "tn @> ('{a}'::text[] COLLATE nd)", "tn = ('{a}'::text[] COLLATE nd)"] {
                assert_eq!(t(w), "And(Leaf 0, Residual(NondeterministicCollation))", "{w}");
            }
        }
    }

    #[pg_test]
    fn array_filters_equal_postgres() {
        fill_ar();
        for p in [
            // ANY and ALL, mirrored; NULL constants (a value only at execution included)
            "3 < ANY(ia)", "3 > ANY(ia)", "1 = ANY(ia)", "1 <> ANY(ia)", "2 <= ANY(ia)", "2 >= ANY(ia)", "3::int8 < ANY(ia)",
            "3 < ALL(ia)", "1 = ALL(ia)", "1 <> ALL(ia)", "2 >= ALL(ia)", "NULL::int < ANY(ia)", "NULL::int = ALL(ia)", "(SELECT NULL::int) < ANY(ia)",
            // && @> <@ = <>, NULL elements and NULL, empty and other-shaped constants
            "ia && '{1,5}'", "ia && '{NULL}'", "ia && '{}'", "'{1,5}' && ia", "ia && (SELECT NULL::int[])",
            "ia @> '{1}'", "ia @> '{1,NULL}'", "ia @> '{}'", "'{1}' <@ ia", "ia @> (SELECT NULL::int[])", "ia @> '{{1}}'", "ia @> '[0:0]={1}'", "ARRAY[1,2] @> ia",
            "ia <@ '{1,2,3}'", "ia <@ '{}'", "'{1,2,3}' @> ia", "ia <@ '{1,2,NULL}'",
            "ia = '{1,2}'", "ia = '{}'", "ia = '{NULL}'", "ia = '{1,NULL}'", "'{1,NULL}' = ia", "ia = '[0:1]={1,2}'", "ia = '{{1,2}}'", "ia <> '{1,2}'", "ia <> '[0:1]={1,2}'", "ia = (SELECT NULL::int[])",
            "ia IS NULL",
            // numeric elements at the column's scale
            "1 = ANY(na)", "1.5 = ANY(na)", "na @> '{1.00}'", "na && '{2.25}'", "na = '{2.25,1}'", "2 < ALL(na)",
            // keyword arrays with NULL elements: C for order, any deterministic collation for equality
            "ta && '{a}'", "ta @> '{a,NULL}'", "ta @> '{a}'", "ta = '{a,NULL}'", "ta <@ '{a,b,\"\"}'", "'b' > ANY(ta)", "'a' = ALL(ta)", "'a' <> ANY(ta)", "'B' < ALL(ta)", "'' = ANY(ta)",
            "tn && '{a}'", "'a' = ANY(tn)", "tn = '{NULL,b}'", "tn <@ '{a,b}'",
            // floats: NaN equals NaN, -0 equals 0
            "fa @> '{NaN}'", "fa @> '{0}'", "fa = '{-0}'", "fa = '{0}'", "fa && '{-0}'", "'NaN' = ANY(fa)", "0 = ANY(fa)", "'NaN'::float8 > ALL(fa)", "fa <@ '{0,1,NaN}'", "-0.0::float8 = ALL(fa)", "'-Infinity' < ANY(fa)",
        ] {
            equal_fenced(p);
        }
    }

    #[pg_test]
    fn range_filters_equal_postgres() {
        fill_ar();
        for p in [
            "ir && '[2,3)'", "ir @> 3", "ir @> '[2,3)'", "ir <@ '[0,10)'", "ir << '[5,6)'", "'[5,6)' >> ir", "ir >> '[1,2)'", "ir &< '[1,4)'", "ir &> '[2,4)'",
            "ir -|- '[5,6)'", "'[5,6)' -|- ir", "ir = '[1,5)'", "ir <> '[1,5)'", "ir < '[3,4)'", "ir <= '[3,4)'", "ir > '[3,4)'", "ir >= 'empty'", "ir = 'empty'", "'[3,4)' > ir",
            "lower(ir) < 3", "3 > upper(ir)", "upper(ir) >= 5", "lower(ir) = 1", "upper(ir) <> 5", "lower(ir) < 3::int8", "lower(ir) < 5",
            "isempty(ir)", "lower_inf(ir)", "upper_inf(ir)",
            "ir << (SELECT NULL::int4range)", "lower(ir) < (SELECT NULL::int)", "ir = (SELECT NULL::int4range)", "ir -|- 'empty'",
            "i8r << '[0,1)'", "i8r &> '[0,1)'", "i8r -|- '[0,5)'", "lower(i8r) < 0", "upper(i8r) > 9223372036854775806", "i8r > '[0,1)'", "isempty(i8r)", "upper_inf(i8r)", "i8r @> 9223372036854775806",
            "dr << '[2020-02-01,2020-03-01)'", "dr -|- '[2020-02-01,2020-03-01)'", "lower(dr) >= '2020-01-15'", "upper(dr) < '2020-02-01'::date", "dr &< '[2020-01-01,2020-02-01)'",
            "dr >= '[2020-01-15,)'", "lower_inf(dr)", "upper(dr) = 'infinity'", "dr @> '2020-01-20'::date",
            "tr >> '[2020-01-01,2020-01-02)'", "tr -|- '[2020-01-03,2020-01-05)'", "tr -|- '(2020-01-02,2020-01-05)'", "tr &> '(2020-01-01,2020-01-02)'", "lower(tr) > '2020-01-01'",
            "upper(tr) <= '2020-01-02 00:00'::timestamp", "tr = '[2020-01-01,2020-01-01]'", "tr < '(2020-01-01,2020-01-03]'", "upper_inf(tr)",
            "tzr << '[2020-01-02 00:00+00,)'", "tzr -|- '[2020-01-02 00:00+00,2020-01-05 00:00+00)'", "lower(tzr) < '2020-01-01 06:00+00'", "upper_inf(tzr)", "tzr <> '(,)'", "upper(tzr) = 'infinity'",
            "nr @> 1.50", "nr @> 1.5", "nr @> 'NaN'::numeric", "lower(nr) >= 1.0", "lower(nr) = 1.000", "upper(nr) < 'Infinity'", "nr = '[1.00,2)'", "nr = '[1.0,2.0)'",
            "nr -|- '[2.00,3)'", "nr << '[2,3)'", "nr >> '[1.0,1.5)'", "nr &< '[0,2.0)'", "nr &> '[1.5,2)'", "nr < '[1.5,2)'", "nr >= '[NaN,NaN]'",
            "isempty(nr)", "lower_inf(nr)", "upper_inf(nr)", "nr <@ '(-Infinity,Infinity)'", "lower(nr) > 12345678901234567890123456789012345677", "upper(nr) = 'NaN'",
        ] {
            equal_fenced(p);
        }
        // a range column as a sort key (ruling A8), first or second, either direction
        for (order, col, keys) in [
            ("ir, id", "ir", "ir, id"),
            ("ir DESC, id", "ir", "ir DESC, id"),
            ("nr DESC NULLS LAST, id", "nr", "nr DESC, id"),
            ("nr NULLS FIRST, id", "nr", "nr, id"),
            ("tr, id", "tr", "tr, id"),
            ("tzr DESC, id", "tzr", "tzr DESC, id"),
            ("dr, id", "dr", "dr, id"),
            ("i8r DESC NULLS LAST, id", "i8r", "i8r DESC, id"),
        ] {
            for limit in [7, 40] {
                let direct = format!("SELECT id, {col}::text AS shown FROM ar WHERE body ==> 'x' ORDER BY {order} LIMIT {limit}");
                let plan = plan_of(&direct);
                assert!(plan.contains(&format!("Sort Keys: {keys}")), "{order}: {plan}");
                let rows = |sql: &str| -> Vec<(i32, Option<String>)> { Spi::connect(|c| c.select(sql, None, &[]).unwrap().map(|r| (r.get::<i32>(1).unwrap().unwrap(), r.get::<String>(2).unwrap())).collect()) };
                assert_eq!(rows(&direct), rows(&format!("SELECT id, {col}::text AS shown FROM (SELECT * FROM ar WHERE body ==> 'x' OFFSET 0) s ORDER BY {order} LIMIT {limit}")), "{order} LIMIT {limit}");
            }
        }
    }

    #[pg_test]
    fn numrange_wide_constant_residual() {
        fill_ar();
        let w = "nr @> 1234567890123456789012345678901234567890::numeric";
        assert_eq!(tree(&format!("SELECT id FROM ar WHERE body ==> 'x' AND {w}")), "And(Leaf 0, Residual(NumericConstantNotAtScale))");
        let p = plan_of(&format!("SELECT id FROM ar WHERE body ==> 'x' AND {w}"));
        assert!(p.contains("numeric constant not representable in the index (not at the column's scale, or over 38 digits)"), "{p}");
        equal_fenced_not_counted(w);
    }

    #[pg_test]
    fn count_path_refuses_inexact_array_and_range_constants() {
        fill_ar();
        for p in [
            "1.005 = ANY(na)", "na @> '{1.005}'", "na && (SELECT '{1.005}'::numeric[])", "(SELECT 1.005) = ANY(na)", "2.001 < ALL(na)", "(SELECT 1.00) = ANY(na)",
            "nr @> 1e50", "lower(nr) < (SELECT 1e50)", "nr && (SELECT '[1e50,2e50)'::numrange)", "nr = '[1e50,2e50)'", "nr -|- '[0,1e40)'", "lower(nr) < (SELECT NULL::numeric)",
        ] {
            equal_fenced_not_counted(p);
        }
    }

    /// Revision A2's B5 (A5) and A3's m6: `==>` on a jsonb path past the discovery limits raises
    /// at planning, and at execution for a plan made before the cap filled; a filter there stays
    /// residual.
    #[pg_test]
    fn json_path_limit_rules() {
        Spi::run("CREATE TABLE j (id int, note text, meta jsonb); CREATE INDEX j_idx ON j USING bitbm25 (meta); INSERT INTO j VALUES (1, 'n', '{\"a\": \"v\"}')").unwrap();
        let not_indexed = |f: &[String], path: &str| {
            assert_eq!(f[0], "54000", "{f:?}");
            assert_eq!(f[1], format!("jsonb path {path} is past the index's discovery limits (depth 20, 1,000 paths)"));
            assert_eq!(f[3], "Index the expression ((meta->>'k')) as its own column.  See bitbm25 error json-path-not-indexed.", "{f:?}");
        };
        // deeper than 20 keys: never indexed
        let keys: Vec<String> = (1..=21).map(|i| format!("k{i}")).collect();
        let deep = format!("meta #>> '{{{}}}'", keys.join(","));
        let deep_path = format!("{{{}}}", keys.join(","));
        not_indexed(&fields(&format!("SELECT id FROM j WHERE {deep} ==> 'x'")), &deep_path);
        not_indexed(&fields(&format!("EXPLAIN SELECT id FROM j WHERE {deep} ==> 'x' OR note = 'x'")), &deep_path);
        let w = format!("SELECT id FROM j WHERE meta->>'a' ==> 'v' AND {deep} = 'x'");
        assert_eq!(tree(&w), "And(Leaf 0, Residual(JsonPathNotIndexed))");
        assert!(plan_of(&w).contains("(jsonb path past the discovery limits (depth 20, 1,000 paths))"), "{}", plan_of(&w));
        // a plan made while 'zz' could still be discovered, run after the cap filled
        Spi::run("SET plan_cache_mode = force_generic_plan; PREPARE late(text) AS SELECT id FROM j WHERE meta->>'zz' ==> $1").unwrap();
        assert_eq!(ids("EXECUTE late('x')"), Vec::<i32>::new());
        let wide = (0..1000).map(|i| format!("\"a{i:04}\": \"v\"")).collect::<Vec<_>>().join(", ");
        Spi::run(&format!("INSERT INTO j VALUES (2, 'n', '{{{wide}}}'), (3, 'x', '{{\"zz\": \"x\", \"a\": \"v\"}}')")).unwrap();
        assert_eq!(desc_of("j_idx").paths.len(), 1000);
        not_indexed(&fields("EXECUTE late('x')"), "{zz}");
        Spi::run("DEALLOCATE late; RESET plan_cache_mode").unwrap();
        // at planning: in the tree, under OR, and nested in a residual
        not_indexed(&fields("SELECT id FROM j WHERE meta->>'zz' ==> 'x'"), "{zz}");
        not_indexed(&fields("SELECT id FROM j WHERE meta->>'zz' ==> 'x' OR note = 'x'"), "{zz}");
        not_indexed(&fields("SELECT id FROM j WHERE meta->>'a' ==> 'v' AND ((meta->>'zz' ==> 'x') OR note = 'x') IS NOT FALSE"), "{zz}");
        // a filter on it: residual, Postgres decides it
        let w = "meta->>'a' ==> 'v' AND meta->>'zz' = 'x'";
        assert_eq!(tree(&format!("SELECT id FROM j WHERE {w}")), "And(Leaf 0, Residual(JsonPathNotIndexed))");
        assert_eq!(ids(&format!("SELECT id FROM j WHERE {w}")), vec![3]);
        assert_eq!(ids("SELECT id FROM (SELECT * FROM j WHERE meta->>'a' ==> 'v' OFFSET 0) s WHERE meta->>'zz' = 'x'"), vec![3]);
        // an indexed path still searches
        assert_eq!(ids("SELECT id FROM j WHERE meta->>'a0000' ==> 'v'"), vec![2]);
    }

    // ---- Task 15: a jsonb-only index keeps its rows from before any path; JSON-path IS NULL ----

    fn flush(index: &str) {
        let rel = crate::testing::open_named(index);
        let guard = crate::page::manifest::structure_lock(&rel, true).expect("waited for");
        crate::pending::flush_all(&rel, &guard);
    }

    /// `w` over `t`'s rows where `base` holds, through the index (the count scan when `counted`,
    /// else never; the bitbm25 row scan with nothing left unpushed), equals Postgres's evaluation
    /// over a fenced row scan.
    fn json_fenced(t: &str, base: &str, w: &str, counted: bool) {
        let direct = format!("SELECT count(*) FROM {t} WHERE {base} AND {w}");
        let plan = plan_of(&direct);
        assert_eq!(plan.contains("bitbm25 count") && !plan.contains("Aggregate"), counted, "{direct}: {plan}");
        let fenced = format!("FROM (SELECT * FROM {t} WHERE {base} OFFSET 0) s WHERE {w}");
        assert_eq!(count(&direct), count(&format!("SELECT count(*) {fenced}")), "{direct}");
        let rows = format!("SELECT id FROM {t} WHERE {base} AND {w}");
        let plan = plan_of(&rows);
        assert!(plan.contains("Custom Scan (bitbm25)") && !plan.contains("Not Pushed Down"), "{rows}: {plan}");
        assert_eq!(ids(&rows), ids(&format!("SELECT id {fenced}")), "{rows}");
    }

    /// Rows inserted before a jsonb-only index has any path are held (ids only), so `IS NULL` on a
    /// path found later counts them, through the flush (pending list) and the build.
    #[pg_test]
    fn jsonb_only_rows_before_discovery_kept() {
        Spi::run("SET LOCAL enable_seqscan = off; CREATE TABLE j (id int, meta jsonb); CREATE INDEX j_idx ON j USING bitbm25 (meta) WITH (positions = true)").unwrap();
        let before = r#"INSERT INTO j VALUES (1, NULL), (2, '{}'), (3, '[1]'), (4, '"s"')"#;
        let after = r#"INSERT INTO j VALUES (5, '{"k": "a"}'), (6, '{"k": null}')"#;
        let check = |rows: i64| {
            assert_eq!(count("SELECT bitbm25.test_indexed_rows('j_idx'::regclass)"), rows);
            assert_eq!(count("SELECT count(*) FROM j WHERE meta->>'k' IS NULL"), 5);
            for w in ["meta->>'k' IS NULL", "meta->>'k' IS NOT NULL", "meta->>'k' = 'a'"] {
                json_fenced("j", "true", w, true);
            }
        };
        Spi::run(before).unwrap();
        assert_eq!(ids("SELECT id FROM j WHERE meta->>'k' ==> 'a'"), Vec::<i32>::new(), "no path yet: the pending rows read");
        flush("j_idx");
        assert_eq!(count("SELECT bitbm25.test_segments('j_idx'::regclass)"), 1, "a segment of ids only");
        Spi::run(after).unwrap();
        check(6);
        // the build: rows without paths, then an insert with one
        Spi::run(&format!("TRUNCATE j; {before}; REINDEX INDEX j_idx; {after}")).unwrap();
        assert_eq!(count("SELECT bitbm25.test_segments('j_idx'::regclass)"), 1);
        check(6);
        // VACUUM's flush and merge: the ids-only segment and one with the path become one (once
        // the newer rows are as many as its)
        Spi::run(r#"INSERT INTO j VALUES (7, '{"k": "b"}'), (8, '{"k": "c"}')"#).unwrap();
        let index = crate::testing::open_named("j_idx");
        let mut info = pg_sys::IndexVacuumInfo { index: index.as_ptr(), ..Default::default() };
        // SAFETY: the arguments VACUUM passes: the open index and no earlier result.
        unsafe { crate::vacuum::cleanup(&mut info, std::ptr::null_mut()) };
        assert_eq!(count("SELECT bitbm25.test_segments('j_idx'::regclass)"), 1, "merged");
        check(8);
    }

    /// `IS NULL` on a jsonb path is pushed: a keyword sub-column's exactly (the count scan too), a
    /// typed one's as a json filter (impure rows: True and rechecked, never the count scan).
    #[pg_test]
    fn json_is_null_pushed() {
        Spi::run(
            r#"CREATE TABLE jn (id int, body text, meta jsonb);
               INSERT INTO jn VALUES (1, 'x', NULL), (2, 'x', '{}');
               CREATE INDEX jn_idx ON jn USING bitbm25 (body, meta);
               INSERT INTO jn VALUES (3, 'x', '{"k": "a", "n": 1}'), (4, 'x', '{"k": null, "n": null}'), (5, 'x', '[1]'), (6, 'y', '{"n": 3}')"#,
        )
        .unwrap();
        flush("jn_idx");
        Spi::run(r#"INSERT INTO jn VALUES (7, 'x', '{"k": {"z": 1}, "n": 1e3}'), (8, 'x', '"s"'), (9, 'x', '{"k": ""}')"#).unwrap();
        let q = |w: &str| format!("SELECT id FROM jn WHERE body ==> 'x' AND {w}");
        // paths in discovery order: k (keyword 0), n (keyword 1, int 2, float 3), k.z (4, 5, 6)
        assert_eq!(tree(&q("meta->>'k' IS NULL")), "And(Leaf 0, Filter IsNull col 0)");
        assert_eq!(tree(&q("(meta->>'n')::bigint IS NULL")), "And(Leaf 0, Filter IsNull col 2 json)");
        assert_eq!(tree(&q("(meta->>'n')::bigint IS NOT NULL")), "And(Leaf 0, Not(Filter IsNull col 2 json))");
        for w in ["meta->>'k' IS NULL", "meta->>'k' IS NOT NULL", "NOT (meta->>'k' IS NULL)", "meta #>> '{k,z}' IS NULL", "meta->'k'->>'z' IS NOT NULL"] {
            json_fenced("jn", "body ==> 'x'", w, true);
        }
        for w in ["(meta->>'n')::bigint IS NULL", "(meta->>'n')::bigint IS NOT NULL", "(meta->>'n')::float8 IS NULL"] {
            json_fenced("jn", "body ==> 'x'", w, false);
        }
        // a value the typed sub-column can't hold: Postgres's cast raises for it, through the index
        // (the impure filter is True, the heap qual rechecks) as over the fenced scan
        Spi::run(r#"INSERT INTO jn VALUES (10, 'x', '{"n": "abc"}')"#).unwrap();
        for w in ["(meta->>'n')::bigint IS NULL", "(meta->>'n')::bigint IS NOT NULL"] {
            let direct = fields(&q(w));
            assert_eq!(direct[0], "22P02", "{w}: {direct:?}");
            assert_eq!(direct[..2], fields(&format!("SELECT id FROM (SELECT * FROM jn WHERE body ==> 'x' OFFSET 0) s WHERE {w}"))[..2], "{w}");
            assert!(!plan_of(&format!("SELECT count(*) FROM jn WHERE body ==> 'x' AND {w}")).contains("bitbm25 count"), "{w}");
        }
    }
}
