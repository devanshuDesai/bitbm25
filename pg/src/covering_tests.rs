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
            let back = OwnedRow::decode(desc, desc.paths.len(), &bytes).expect("decodes");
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

    /// An unconstrained numeric's text at its own display scale (`Value::numeric_from_text(t, None)`):
    /// narrow where an i128 holds its digits there, wide past it (Task 17).
    #[pg_test]
    fn numeric_any_text() {
        let any = |t: &str| Value::numeric_from_text(t, None);
        assert_eq!(any("1.50"), Some(dec(150, 2)));
        assert_eq!(any("-0.001"), Some(dec(-1, 3)));
        assert_eq!(any("0.000"), Some(dec(0, 3)));
        assert_eq!(any("NaN"), Some(Value::Numeric(Decimal::NaN)));
        assert_eq!(any("-Infinity"), Some(Value::Numeric(Decimal::NegInf)));
        assert_eq!(any("Infinity"), Some(Value::Numeric(Decimal::PosInf)));
        assert_eq!(any(&"9".repeat(38)), Some(dec(10i128.pow(38) - 1, 0)));
        assert_eq!(any(&format!("1.{}", "0".repeat(38))), Some(dec(10i128.pow(38), 38)), "39 digits an i128 holds");
        for t in ["9".repeat(39), format!("1.{}", "0".repeat(39))] {
            let v = any(&t).unwrap();
            assert!(matches!(v, Value::WideNumeric(_)), "{t}: digits at the display scale");
            assert_eq!(v.numeric_text().unwrap(), t);
        }
        assert_eq!(any(&format!("-0.{}1", "0".repeat(40))), Some(dec(-1, 41)), "leading zeros aren't digits");
    }

    /// A wide constant is exact in the index (Task 17): the count path takes it, as Postgres
    /// counts.
    #[pg_test]
    fn numrange_wide_constant_counts_exactly() {
        Spi::run(
            "CREATE TABLE r (id int, body text, nr numrange); CREATE INDEX r_idx ON r USING bitbm25 (body, nr);
             INSERT INTO r SELECT g, 'apple', CASE WHEN g % 10 = 0 THEN NULL WHEN g % 7 = 0 THEN 'empty' ELSE numrange(g / 4.0, g, '[)') END FROM generate_series(1, 100) g",
        )
        .unwrap();
        for w in ["nr && '[1e50,2e50)'", "nr @> 1e50", "nr && (SELECT '[1e50,2e50)'::numrange)", "nr && '(,1e50)'", "nr @> 3.50", "nr && '[2.25,4.0]'", "nr <@ '[0,1e50)'"] {
            let sql = format!("SELECT count(*) FROM r WHERE body ==> 'apple' AND {w}");
            assert!(plan_of(&sql).contains("bitbm25 count"), "where {w}: {}", plan_of(&sql));
            let direct = count(&sql);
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
        // (1,000 path columns of 2,000 values each are about 64 MB, counted since cleanup-1 item 3:
        // room for them, so a cut here would be the discovery's)
        Spi::run("SET LOCAL maintenance_work_mem = '256MB'; CREATE INDEX j_idx ON j USING bitbm25 (meta)").unwrap();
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
        fenced("ar", p, true)
    }

    /// The same for a predicate the index can't hold exactly: never the count scan, and the row
    /// scan (Postgres deciding it from the heap) still equal.
    fn equal_fenced_not_counted(p: &str) {
        fenced("ar", p, false)
    }

    /// `p` and `NOT (p)` over table `t`'s rows matching `body ==> 'x'`: `fenced_where`.
    fn fenced(t: &str, p: &str, counted: bool) {
        for w in [p.to_string(), format!("NOT ({p})")] {
            fenced_where(t, &w, counted);
        }
    }

    /// `w` over table `t`'s rows matching `body ==> 'x'`, through the count scan (`counted`; else
    /// never it) and the row scan, equals Postgres over a fenced row scan.
    fn fenced_where(t: &str, w: &str, counted: bool) {
        let direct = format!("SELECT count(*) FROM {t} WHERE body ==> 'x' AND {w}");
        let plan = plan_of(&direct);
        if counted {
            assert!(plan.contains("bitbm25 count") && !plan.contains("Aggregate"), "where {w}: not pushed whole: {plan}");
        } else {
            assert!(!plan.contains("bitbm25 count"), "where {w}: the count scan: {plan}");
        }
        let fenced = format!("FROM (SELECT * FROM {t} WHERE body ==> 'x' OFFSET 0) s WHERE {w}");
        assert_eq!(count(&direct), count(&format!("SELECT count(*) {fenced}")), "count where {w}");
        assert_eq!(ids(&format!("SELECT id FROM {t} WHERE body ==> 'x' AND {w}")), ids(&format!("SELECT id {fenced}")), "ids where {w}");
    }

    /// `ORDER BY order LIMIT` (both limits) over table `t` through the scan's sort (EXPLAIN's `Sort
    /// Keys: keys`) equals the fenced sort: ids and `col`'s text.
    fn sorted_fenced(t: &str, order: &str, col: &str, keys: &str) {
        // the shape, not the price: `wv`'s LIMIT 40 is past its matches (30 estimated), where a Sort
        // over the row scan reads what the scan's sort reads, every match, and is priced below it
        // (as in `ordered_top_k`; it runs 0.031 against 0.025 ms); its LIMIT 7, and `ar`'s both,
        // take the scan's sort unpinned
        Spi::run("SET LOCAL enable_sort = off").unwrap();
        for limit in [7, 40] {
            let direct = format!("SELECT id, {col}::text AS shown FROM {t} WHERE body ==> 'x' ORDER BY {order} LIMIT {limit}");
            let plan = plan_of(&direct);
            assert!(plan.contains(&format!("Sort Keys: {keys}")), "{order}: {plan}");
            let rows = |sql: &str| -> Vec<(i32, Option<String>)> { Spi::connect(|c| c.select(sql, None, &[]).unwrap().map(|r| (r.get::<i32>(1).unwrap().unwrap(), r.get::<String>(2).unwrap())).collect()) };
            assert_eq!(rows(&direct), rows(&format!("SELECT id, {col}::text AS shown FROM (SELECT * FROM {t} WHERE body ==> 'x' OFFSET 0) s ORDER BY {order} LIMIT {limit}")), "{order} LIMIT {limit}");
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
            sorted_fenced("ar", order, col, keys);
        }
    }

    /// A numrange constant of any precision is in the tree, not residual (Task 17).
    #[pg_test]
    fn numrange_wide_constant_pushed() {
        fill_ar();
        let w = "nr @> 1234567890123456789012345678901234567890::numeric";
        assert!(!tree(&format!("SELECT id FROM ar WHERE body ==> 'x' AND {w}")).contains("Residual"), "{}", tree(&format!("SELECT id FROM ar WHERE body ==> 'x' AND {w}")));
        equal_fenced(w);
    }

    /// A numeric array's constant not at the column's scale keeps the count path away; a numrange
    /// value always converts (its bounds at their own scale, of any precision: Task 17), a
    /// parameter's too.
    #[pg_test]
    fn count_path_refuses_inexact_array_and_range_constants() {
        fill_ar();
        for p in ["1.005 = ANY(na)", "na @> '{1.005}'", "na && (SELECT '{1.005}'::numeric[])", "(SELECT 1.005) = ANY(na)", "2.001 < ALL(na)", "(SELECT 1.00) = ANY(na)"] {
            equal_fenced_not_counted(p);
        }
        for p in ["nr @> 1e50", "lower(nr) < (SELECT 1e50)", "nr && (SELECT '[1e50,2e50)'::numrange)", "nr = '[1e50,2e50)'", "nr -|- '[0,1e40)'", "lower(nr) < (SELECT NULL::numeric)"] {
            equal_fenced(p);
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

    // ---- Task 13 (part A): the aggregate scan: keys, key expressions, DISTINCT and bools ----

    /// `select` over table `from` under `where_` (and `tail`), through the index's aggregate scan
    /// (asserted: no Aggregate node), and through the row scan and Postgres's Aggregate over a
    /// fenced subquery: rows as sorted text (count_tests's `both`).
    fn both(select: &str, from: &str, where_: &str, tail: &str) -> (Vec<String>, Vec<String>) {
        let direct = format!("SELECT {select} FROM {from} WHERE {where_} {tail}");
        let plan = plan_of(&direct);
        assert!(plan.contains("bitbm25 count") && !plan.contains("Aggregate"), "{direct}: {plan}");
        (rows(&direct), rows(&format!("SELECT {select} FROM (SELECT * FROM {from} WHERE {where_} OFFSET 0) s {tail}")))
    }

    /// The rows of `sql` as sorted text.
    fn rows(sql: &str) -> Vec<String> {
        let mut v: Vec<String> = Spi::connect(|c| c.select(&format!("SELECT x::text FROM ({sql}) x"), None, &[]).unwrap().map(|r| r.get::<String>(1).unwrap().unwrap_or_default()).collect());
        v.sort();
        v
    }

    /// A float field's zero sign is a display exception (the group's representative row; a
    /// percentile's pick among equal values, M3), in a row and in an array.
    fn zero_sign(v: Vec<String>) -> Vec<String> {
        let norm = |s: String| {
            let mut s = s;
            for (from, to) in [("(-0,", "(0,"), (",-0,", ",0,"), (",-0)", ",0)"), ("{-0,", "{0,"), (",-0}", ",0}"), ("{-0}", "{0}")] {
                while s.contains(from) {
                    s = s.replace(from, to);
                }
            }
            s
        };
        v.into_iter().map(norm).collect()
    }

    /// Table `ag`: every covered kind, with NULLs, NaN, signed zeros, infinities, numeric NaN,
    /// timestamps around century and millennium boundaries and BC, arrays and ranges; half the
    /// rows before the index (the build), half after (the pending list).
    fn fill_ag() {
        let insert = |from: i32, to: i32| {
            format!(
                "INSERT INTO ag SELECT g,
                   CASE g % 3 WHEN 0 THEN 'a b' WHEN 1 THEN 'a' ELSE 'b' END,
                   CASE WHEN g % 19 = 0 THEN NULL ELSE (g * 37 % 200 - 100) END::int2,
                   CASE WHEN g % 17 = 0 THEN NULL ELSE (g * 7) % 1000 - 500 END,
                   CASE WHEN g % 23 = 0 THEN NULL ELSE g::int8 * 1000000007 - 300000000000 END,
                   CASE WHEN g % 29 = 0 THEN 'NaN'::numeric WHEN g % 31 = 0 THEN NULL ELSE (g % 50) * 1.25 END::numeric(12,3),
                   CASE g % 20 WHEN 0 THEN 'NaN'::float8 WHEN 1 THEN '-0'::float8 WHEN 2 THEN '0'::float8 WHEN 3 THEN 'Infinity'::float8
                        WHEN 4 THEN '-Infinity'::float8 WHEN 5 THEN NULL ELSE ((g % 40) / 4.0 - 3)::float8 END,
                   CASE WHEN g % 13 = 0 THEN NULL ELSE (g % 9) * 0.5 END::float4,
                   CASE WHEN g % 37 = 0 THEN NULL ELSE date '2020-01-01' + (g % 40) END,
                   CASE g % 47 WHEN 0 THEN 'infinity'::timestamp WHEN 1 THEN '-infinity'::timestamp WHEN 2 THEN NULL
                        WHEN 3 THEN '0044-03-15 12:00 BC'::timestamp WHEN 4 THEN '2000-06-01'::timestamp WHEN 5 THEN '2001-01-01'::timestamp
                        WHEN 6 THEN '1900-12-31 23:59:59.999999'::timestamp WHEN 7 THEN '0001-01-01 BC'::timestamp
                        ELSE timestamp '2020-01-01' + g * interval '7 hours 13 minutes 17.123456 seconds' END,
                   CASE g % 43 WHEN 0 THEN 'infinity'::timestamptz WHEN 1 THEN NULL
                        ELSE timestamptz '2020-01-01 00:00+00' + g * interval '5 hours 1 minute' END,
                   CASE WHEN g % 5 = 0 THEN NULL ELSE g % 2 = 0 END,
                   CASE WHEN g % 11 = 0 THEN NULL ELSE md5((g % 30)::text)::uuid END,
                   CASE WHEN g % 13 = 0 THEN NULL ELSE 'k' || (g % 4) END,
                   CASE WHEN g % 7 = 0 THEN NULL ELSE 'v' || (g % 6) END,
                   (ARRAY['{{}}', '{{1}}', '{{1,2}}', '{{NULL}}', '{{2,1}}', '{{1,NULL}}', NULL, '{{1}}'])[g % 8 + 1]::int4[],
                   (ARRAY['{{}}', '{{a}}', '{{a,b}}', '{{NULL}}', NULL, '{{b,a}}', '{{a}}'])[g % 7 + 1]::text[],
                   (ARRAY['empty', '[1,5)', '(,3)', '[3,)', NULL, '[1,4]', '(,)'])[g % 7 + 1]::int4range,
                   (ARRAY['[1.0,2)', '[1.00,2.0)', 'empty', NULL, '(,1.5]', '[NaN,NaN]', '[-Infinity,0)', '[1,2)'])[g % 8 + 1]::numrange
                 FROM generate_series({from}, {to}) g"
            )
        };
        Spi::run(&format!(
            "CREATE TABLE ag (id int, body text, s int2, i int4, b int8, n numeric(12,3), f float8, f4 float4, d date, ts timestamp,
                              tz timestamptz, ok bool, u uuid, cat text COLLATE \"C\", k text, ia int4[], ta text[] COLLATE \"C\",
                              ir int4range, nr numrange);
             {};
             CREATE INDEX ag_idx ON ag USING bitbm25 (body, id, s, i, b, n, f, f4, d, ts, tz, ok, u, cat bitbm25_keyword_ops,
                                                      k bitbm25_keyword_ops, ia, ta bitbm25_keyword_ops, ir, nr);
             {}",
            insert(1, 300),
            insert(301, 600)
        ))
        .unwrap();
    }

    /// Every key form of the plan's table, alone and three at a time: the aggregate scan, equal to
    /// Postgres's grouping (a float key's zero sign excepted; numrange keys by range `=`).
    #[pg_test]
    fn group_keys_equal_postgres() {
        fill_ag();
        let units = ["microseconds", "milliseconds", "second", "minute", "hour", "day", "week", "month", "quarter", "year", "decade", "century", "MILLENNIUM", "weeks"];
        let mut keys: Vec<String> = units.iter().map(|u| format!("date_trunc('{u}', ts)")).collect();
        keys.extend(
            [
                "date_bin('1 hour 30 minutes', ts, '2031-01-01 00:07:00')",
                "date_bin('2 days 3 hours', tz, '2031-01-01 00:00+00')",
                "date_bin('15 minutes', ts, '2000-01-01')",
                "ts::date",
                "date(ts)",
                "floor((f - 3) / 7) * 7 + 3",
                "floor((f - 3) / 7)",
                "floor(f / 7)",
                "floor(f / 7) * 7",
                "floor((i::float8 - 3) / 7) * 7 + 3",
                "floor(i::float8 / 7)",
                "floor(f4::float8 / 0.5)",
                "i / 7",
                "(b - 3) / 5",
                "s / 2",
                "(s - 1::int2) / 3::int2",
                "(i - 3::int8) / 5",
                "coalesce(cat, 'none')",
                "coalesce(date_trunc('month', ts), '2000-01-01')",
                "coalesce(i / 7, -1)",
                "ia",
                "ta",
                "ir",
                "s",
                "b",
                "n",
                "f",
                "f4",
                "d",
                "tz",
                "ok",
                "u",
                "k",
            ]
            .map(String::from),
        );
        for key in &keys {
            let (got, want) = both(&format!("{key}, count(*), sum(i)"), "ag", "body ==> 'a'", "GROUP BY 1");
            assert_eq!(zero_sign(got), zero_sign(want), "GROUP BY {key}");
        }
        // width_bucket raises on a NaN operand (Postgres too): those rows left out
        for key in ["width_bucket(f, 0, 10, 4)", "width_bucket(f, 10, -3, 7)", "width_bucket(i::float8, -500, 500, 10)", "width_bucket(f4, 0, 5, 3)", "width_bucket(s, -50, 50, 4)"] {
            let (got, want) = both(&format!("{key}, count(*)"), "ag", "body ==> 'a' AND f <> 'NaN'", "GROUP BY 1");
            assert_eq!(got, want, "GROUP BY {key}");
        }
        // several keys at once, a key not among the targets, a target reordered (B2)
        for (select, tail) in [
            ("cat, ok, i / 100, count(*), sum(i)", "GROUP BY 1, 2, 3"),
            ("ia, ir, cat, count(*)", "GROUP BY 1, 2, 3"),
            ("date_trunc('day', ts), coalesce(cat, 'none'), floor(f / 7), count(*)", "GROUP BY 1, 2, 3"),
            ("count(*), sum(i)", "GROUP BY date_trunc('day', ts), cat"),
            ("count(i), cat", "GROUP BY cat"),
        ] {
            let (got, want) = both(select, "ag", "body ==> 'a' AND i > 0", tail);
            assert_eq!(zero_sign(got), zero_sign(want), "{select} {tail}");
        }
        // numrange keys: equal by range `=` (1.0 and 1.00 group together; the display scale is the
        // group's representative's), so compared through trim_scale, computed above the scan
        let (got, want) = both("trim_scale(lower(nr)), trim_scale(upper(nr)), lower_inc(nr), upper_inc(nr), isempty(nr), count(*)", "ag", "body ==> 'a'", "GROUP BY nr");
        assert_eq!(got, want, "GROUP BY nr");
    }

    /// HAVING is the scan's filter and any expression over keys and aggregates is computed above
    /// it (ruling A1).
    #[pg_test]
    fn having_and_expressions_over_aggregates() {
        fill_ag();
        let select = "cat, sum(i) + 1, count(*) * 2, upper(cat) || count(i), (array_agg(id ORDER BY id))[1:3], (array_agg(i ORDER BY i DESC, id))[1:2]";
        let tail = "GROUP BY cat HAVING count(*) > 2 AND max(i) < 900";
        let plan = plan_of(&format!("SELECT {select} FROM ag WHERE body ==> 'a' {tail}"));
        assert!(plan.contains("Filter:") && plan.contains("bitbm25 count"), "{plan}");
        let (got, want) = both(select, "ag", "body ==> 'a'", tail);
        assert_eq!(got, want);
        let (got, want) = both(select, "ag", "body ==> 'a'", &format!("{tail} ORDER BY 2 DESC, 1 LIMIT 3"));
        assert_eq!(got, want);
        let (got, want) = both("count(*), sum(i)", "ag", "body ==> 'a'", "HAVING sum(i) > 0");
        assert_eq!(got, want);
        let (got, want) = both("count(*)", "ag", "body ==> 'a'", "HAVING sum(i) > 1000000");
        assert_eq!((got.len(), &got), (0, &want));
        let (got, want) = both("date_trunc('day', ts) + interval '1 hour', count(*) * 0 + count(i)", "ag", "body ==> 'a'", "GROUP BY date_trunc('day', ts) HAVING min(f) < 1");
        assert_eq!(got, want);
        // a slice taken of an aggregate also used whole (no limit), and in HAVING
        for (select, tail) in [
            ("cat, (array_agg(id ORDER BY id))[1:3], array_agg(id ORDER BY id)", "GROUP BY cat"),
            ("cat, (array_agg(id ORDER BY id))[1:3]", "GROUP BY cat HAVING (array_agg(id ORDER BY id))[1:1] <> '{1}'"),
            ("cat, (array_agg(id ORDER BY id))[1:3], (array_agg(id ORDER BY id))[1:5]", "GROUP BY cat"),
            ("(array_agg(n ORDER BY n DESC NULLS LAST, id))[1:4], (array_agg(ts ORDER BY ts, id))[1:2]", ""),
        ] {
            let (got, want) = both(select, "ag", "body ==> 'a'", tail);
            assert_eq!(got, want, "{select} {tail}");
        }
        // the top hits by score (bitbm25.score bound to the scan, descending; ties by heap order)
        let direct = "SELECT cat, (array_agg(id ORDER BY bitbm25.score(ctid) DESC))[1:3], count(*) FROM ag WHERE body ==> 'a' AND i > 0 GROUP BY cat";
        let plan = plan_of(direct);
        assert!(plan.contains("bitbm25 count") && !plan.contains("Aggregate"), "{plan}");
        let fenced = "SELECT cat, (array_agg(id ORDER BY sc DESC, c))[1:3], count(*) FROM (SELECT *, ctid AS c, bitbm25.score(ctid) AS sc FROM ag WHERE body ==> 'a' AND i > 0 OFFSET 0) s GROUP BY cat";
        assert_eq!(rows(direct), rows(fenced));
    }

    /// The plan's table of aggregates over `ag`, 127 of them.
    fn every_aggregate() -> String {
        let part_a = "count(*), count(i), count(f), count(ia), count(ta), count(ir), count(nr), count(u), \
                    count(DISTINCT i), count(DISTINCT s), count(DISTINCT b), count(DISTINCT n), count(DISTINCT f), count(DISTINCT f4), \
                    count(DISTINCT d), count(DISTINCT ts), count(DISTINCT tz), count(DISTINCT ok), count(DISTINCT u), count(DISTINCT cat), count(DISTINCT k), \
                    sum(DISTINCT s), sum(DISTINCT i), sum(DISTINCT b), sum(DISTINCT n), sum(DISTINCT f), sum(DISTINCT f4), \
                    avg(DISTINCT s), avg(DISTINCT i), avg(DISTINCT b), avg(DISTINCT n), avg(DISTINCT f), avg(DISTINCT f4), \
                    bool_and(ok), bool_or(ok), every(ok), sum(i), avg(n), min(cat), max(ts), min(f), max(d)";
        let moments = ["stddev", "stddev_samp", "stddev_pop", "variance", "var_samp", "var_pop"].iter().flat_map(|f| ["s", "i", "b", "n"].map(|c| format!("{f}({c})"))).collect::<Vec<_>>().join(", ");
        let percentiles = "percentile_cont(0.5) WITHIN GROUP (ORDER BY f), percentile_cont(0) WITHIN GROUP (ORDER BY i), \
                    percentile_cont(1) WITHIN GROUP (ORDER BY n), percentile_cont(0.25) WITHIN GROUP (ORDER BY f4), \
                    percentile_cont(0.3) WITHIN GROUP (ORDER BY b), percentile_cont(ARRAY[0, 0.25, NULL, 1]) WITHIN GROUP (ORDER BY s), \
                    percentile_cont(NULL) WITHIN GROUP (ORDER BY s), percentile_cont(NULL::float8[]) WITHIN GROUP (ORDER BY f), \
                    percentile_disc(0.5) WITHIN GROUP (ORDER BY cat), percentile_disc(ARRAY[0.25, NULL, 1, 0]) WITHIN GROUP (ORDER BY ts), \
                    percentile_disc(0.75) WITHIN GROUP (ORDER BY n), percentile_disc(0) WITHIN GROUP (ORDER BY u), \
                    percentile_disc(1) WITHIN GROUP (ORDER BY f), percentile_disc(0.5) WITHIN GROUP (ORDER BY f), \
                    percentile_disc('{}'::float8[]) WITHIN GROUP (ORDER BY i), percentile_disc(ARRAY[NULL]::float8[]) WITHIN GROUP (ORDER BY i), \
                    percentile_disc(0.3) WITHIN GROUP (ORDER BY ir), percentile_disc(0.6) WITHIN GROUP (ORDER BY ok)";
        let collects = "array_agg(id ORDER BY id), array_agg(cat ORDER BY cat DESC NULLS FIRST, id), array_agg(f ORDER BY f, id), \
                    array_agg(n ORDER BY id DESC), array_agg(ts ORDER BY ts NULLS FIRST, id), array_agg(u ORDER BY id), array_agg(ir ORDER BY id), \
                    array_agg(nr ORDER BY id), array_agg(ok ORDER BY ok DESC, id), array_agg(i ORDER BY s DESC NULLS LAST, id), \
                    array_agg(k ORDER BY d, id), string_agg(cat, ',' ORDER BY id), string_agg(k, ' | ' ORDER BY cat, id DESC)";
        let filters = "count(*) FILTER (WHERE i > 0), sum(i) FILTER (WHERE f > 0), avg(f) FILTER (WHERE i > 0), sum(f) FILTER (WHERE ok), \
                    var_samp(i) FILTER (WHERE ok), array_agg(id ORDER BY id) FILTER (WHERE cat = 'k1'), \
                    percentile_cont(0.5) WITHIN GROUP (ORDER BY f) FILTER (WHERE s > 0), count(DISTINCT cat) FILTER (WHERE NOT ok), \
                    min(f) FILTER (WHERE ia @> '{1}'), string_agg(cat, ',' ORDER BY id) FILTER (WHERE i IS NULL), \
                    max(n) FILTER (WHERE n IS NOT NULL AND i < 0), bool_or(ok) FILTER (WHERE ir && '[2,3)'), \
                    count(*) FILTER (WHERE cat IN ('k1', 'k2') OR i > 400), array_agg(f ORDER BY id) FILTER (WHERE f > 100)";
        format!("{part_a}, {moments}, {percentiles}, {collects}, {filters}")
    }

    /// Every aggregate of the plan's table (part A's counts, DISTINCT forms and bools; part B's
    /// moments, percentiles, array_agg and string_agg, FILTER) under no, one, three keys and one
    /// key of one-row groups, with and without a filter beside the search, and with no match.
    #[pg_test]
    fn aggregates_equal_postgres() {
        fill_ag();
        let aggs = every_aggregate();
        // (400 one-row groups of 127 aggregates: the plan's estimate, 64 bytes an aggregate a
        // group, is under the engine's accumulators by more than the run's 4 × work_mem)
        Spi::run("SET LOCAL work_mem = '16MB'").unwrap();
        for (keys, tail) in [("", ""), ("cat, ", "GROUP BY cat"), ("cat, ok, i / 100, ", "GROUP BY 1, 2, 3"), ("id, ", "GROUP BY id")] {
            for where_ in ["body ==> 'a'", "body ==> 'a' AND i > 0", "body ==> 'zzz'"] {
                let (got, want) = both(&format!("{keys}{aggs}"), "ag", where_, tail);
                assert_eq!(zero_sign(got), zero_sign(want), "{tail} where {where_}");
            }
        }
        // a FILTER with ==>, against an `id IN (SELECT ...)` reference (m4)
        let direct = "SELECT cat, count(*) FILTER (WHERE body ==> 'b'), sum(i) FILTER (WHERE body ==> 'b' AND i > 0), \
                      array_agg(id ORDER BY id) FILTER (WHERE NOT body ==> 'b'), count(*) FROM ag WHERE body ==> 'a' GROUP BY cat";
        let plan = plan_of(direct);
        assert!(plan.contains("bitbm25 count") && !plan.contains("Aggregate"), "{plan}");
        let reference = direct.replace("FILTER (WHERE body ==> 'b'", "FILTER (WHERE id IN (SELECT id FROM ag WHERE body ==> 'b')").replace("FILTER (WHERE NOT body ==> 'b'", "FILTER (WHERE NOT id IN (SELECT id FROM ag WHERE body ==> 'b')");
        assert_ne!(direct, reference);
        assert_eq!(rows(direct), rows(&reference));
    }

    /// A pushed key expression raises Postgres's own SQLSTATE and message for the row Postgres
    /// raises on, with the id's HINT.
    #[pg_test]
    fn pushed_expression_errors_match_postgres() {
        Spi::run(
            "CREATE TABLE er (id int, body text, f float8, s int2, i int4, b int8, ts timestamp);
             INSERT INTO er VALUES (1, 'x', 1.5, -5, 5, 1, '2020-01-01 10:00'), (2, 'x', 1e10, 7, 0, 2, '2020-01-02 11:00'),
                                   (3, 'nan', 'NaN', 1, 1, 1, '2020-01-01'), (4, 'big', 1.5, 1, 1, -9223372036854775808, '2020-01-01');
             CREATE INDEX er_idx ON er USING bitbm25 (body, f, s, i, b, ts)",
        )
        .unwrap();
        for (search, key, state) in [
            ("x", "width_bucket(f, 0, 0, 3)", "2201G"),
            ("x", "width_bucket(f, 0, 1, 0)", "2201G"),
            ("nan", "width_bucket(f, 0, 1, 3)", "2201G"),
            ("x", "width_bucket(f, 0, 'Infinity', 3)", "2201G"),
            ("x", "width_bucket(f, 0, 1, 2147483647)", "22003"),
            ("x", "floor(f / 0.0)", "22012"),
            ("x", "floor(f / 1e-300) * 1e-300", "22003"),
            ("x", "i / 0", "22012"),
            ("x", "(s - 32767::int2) / 1::int2", "22003"),
            ("big", "(b - 1) / 1", "22003"),
            ("x", "date_bin('-1 hour', ts, '2020-01-01')", "22008"),
            ("x", "date_bin('1 hour', ts, 'infinity')", "22008"),
        ] {
            let direct = format!("SELECT {key}, count(*) FROM er WHERE body ==> '{search}' GROUP BY 1");
            let plan = plan_of(&direct);
            assert!(plan.contains("bitbm25 count") && !plan.contains("Aggregate"), "{key}: {plan}");
            let pushed = fields(&direct);
            let fenced = fields(&format!("SELECT {key}, count(*) FROM (SELECT * FROM er WHERE body ==> '{search}' OFFSET 0) s GROUP BY 1"));
            assert_eq!(pushed[..2], fenced[..2], "{key}");
            assert_eq!(pushed[0], state, "{key}");
            assert!(pushed[3].ends_with("See bitbm25 error pushed-expression-error."), "{key}: {pushed:?}");
        }
        // percentiles: one fraction out of range raises whenever the output has a row (Postgres
        // checks it before the group's inputs); an array only for a group with inputs
        for (select, search, tail, raises) in [
            ("percentile_cont(1.5) WITHIN GROUP (ORDER BY f)", "x", "", Some("percentile value 1.5 is not between 0 and 1")),
            ("percentile_cont(1.5) WITHIN GROUP (ORDER BY f)", "zzz", "", Some("percentile value 1.5 is not between 0 and 1")),
            ("s, percentile_cont(1.5) WITHIN GROUP (ORDER BY f)", "zzz", "GROUP BY s", None),
            ("s, percentile_disc(-2) WITHIN GROUP (ORDER BY i) FILTER (WHERE i > 100)", "x", "GROUP BY s", Some("percentile value -2 is not between 0 and 1")),
            ("percentile_disc('NaN') WITHIN GROUP (ORDER BY i)", "x", "", Some("percentile value NaN is not between 0 and 1")),
            ("percentile_cont(ARRAY[0.5, 2]) WITHIN GROUP (ORDER BY f)", "x", "", Some("percentile value 2 is not between 0 and 1")),
            ("percentile_disc(ARRAY[0.5, -1e-5, 3]) WITHIN GROUP (ORDER BY s)", "x", "", Some("percentile value -1e-05 is not between 0 and 1")),
            ("percentile_cont(ARRAY[1e20]) WITHIN GROUP (ORDER BY f)", "x", "", Some("percentile value 1e+20 is not between 0 and 1")),
            ("percentile_cont(ARRAY[0.5, 2]) WITHIN GROUP (ORDER BY f)", "zzz", "", None),
            ("s, percentile_cont(ARRAY[0.5, 2]) WITHIN GROUP (ORDER BY f) FILTER (WHERE i > 100)", "x", "GROUP BY s", None),
        ] {
            let direct = format!("SELECT {select} FROM er WHERE body ==> '{search}' {tail}");
            let plan = plan_of(&direct);
            assert!(plan.contains("bitbm25 count") && !plan.contains("Aggregate"), "{select}: {plan}");
            let fenced = format!("SELECT {select} FROM (SELECT * FROM er WHERE body ==> '{search}' OFFSET 0) s {tail}");
            match raises {
                Some(message) => {
                    let (pushed, want) = (fields(&direct), fields(&fenced));
                    assert_eq!(pushed[..2], want[..2], "{select}");
                    assert_eq!(pushed[..2], ["22003", message], "{select}");
                    assert!(pushed[3].ends_with("See bitbm25 error pushed-expression-error."), "{select}: {pushed:?}");
                }
                None => assert_eq!(rows(&direct), rows(&fenced), "{select}"),
            }
        }
        // the [0.5] stand-in for a fraction the final function raises on (or NULL) is a numeric
        // operand's, whose cast can raise first; an int or float operand's percentile is a count
        for (select, raises) in [
            ("percentile_cont(1.5) WITHIN GROUP (ORDER BY f)", true),
            ("percentile_cont(ARRAY[0.5, 2]) WITHIN GROUP (ORDER BY s)", true),
            ("percentile_cont(NULL) WITHIN GROUP (ORDER BY i)", false),
            ("percentile_cont(NULL::float8[]) WITHIN GROUP (ORDER BY b)", false),
        ] {
            let direct = format!("SELECT {select} FROM er WHERE body ==> 'x'");
            assert!(aggs_of(&direct).starts_with("[Count(Some("), "{select}: {}", aggs_of(&direct));
            let fenced = format!("SELECT {select} FROM (SELECT * FROM er WHERE body ==> 'x' OFFSET 0) s");
            match raises {
                true => assert_eq!(fields(&direct)[..2], fields(&fenced)[..2], "{select}"),
                false => assert_eq!(rows(&direct), rows(&fenced), "{select}"),
            }
        }
    }

    /// The engine aggregates `sql`'s aggregate scan is planned with.
    fn aggs_of(sql: &str) -> String {
        Spi::get_one::<String>(&format!("SELECT bitbm25.test_aggs({})", pgrx::spi::quote_literal(sql))).unwrap().unwrap_or_default()
    }

    /// Moments are Postgres's digits (A9): the state serialized as its deserializer reads it and
    /// finalized by its own final functions. int8 near i64::MAX, numeric NaN, a one-row group (the
    /// samples NULL), an all-NULL group, a group of NaN alone (N = 0), zero variance.
    #[pg_test]
    fn moments_are_postgres_digits() {
        Spi::run(
            "CREATE TABLE mo (id int, body text, g int, s int2, i int4, b int8, n numeric(12,3));
             INSERT INTO mo VALUES
               (1, 'x', 1, 32767, 2147483647, 9223372036854775807, 123456789.123),
               (2, 'x', 1, -32768, -2147483648, 9223372036854775806, -0.001),
               (3, 'x', 1, 1, 1, 9223372036854775000, 0),
               (4, 'x', 2, 7, 7, 7, 'NaN'), (5, 'x', 2, 9, 9, -9223372036854775808, 1.5),
               (6, 'x', 3, 5, 5, 5, 2.25),
               (7, 'x', 4, NULL, NULL, NULL, NULL), (8, 'x', 4, NULL, NULL, NULL, NULL),
               (9, 'x', 5, 0, 0, 0, 0), (10, 'x', 5, 0, 0, 0, 0),
               (11, 'x', 6, NULL, NULL, NULL, 'NaN');
             CREATE INDEX mo_idx ON mo USING bitbm25 (body, g, s, i, b, n);
             INSERT INTO mo SELECT 100 + g, 'x', 7, g % 300 - 150, g * 1000 - 7, g::int8 * 3037000499, g * 1.001 - 77.5 FROM generate_series(1, 300) g",
        )
        .unwrap();
        let moments = ["var_samp", "var_pop", "stddev_samp", "stddev_pop", "variance", "stddev"].iter().flat_map(|f| ["s", "i", "b", "n"].map(|c| format!("{f}({c})"))).collect::<Vec<_>>().join(", ");
        for (select, where_, tail) in [
            (format!("g, {moments}"), "body ==> 'x'", "GROUP BY g"),
            (moments.clone(), "body ==> 'x'", ""),
            (moments.clone(), "body ==> 'x' AND g = 3", ""),
            (moments.clone(), "body ==> 'x' AND g = 7", ""),
            (moments.clone(), "body ==> 'zzz'", ""),
        ] {
            let (got, want) = both(&select, "mo", where_, tail);
            assert_eq!(got, want, "{where_} {tail}");
        }
    }

    /// A FILTER passes the scan tree's guards (B3): no residual, no typed jsonb filter, numeric
    /// values constants that convert; otherwise the aggregate stays with Postgres, with the rule.
    #[pg_test]
    fn filter_guards() {
        fill_ag();
        for (select, rule) in [
            ("count(*) FILTER (WHERE n = 1.0005), count(*)", "numeric constant not representable in the index"),
            ("count(*) FILTER (WHERE lower(k) = 'v1')", "column not covered by the index"),
        ] {
            let direct = format!("SELECT {select} FROM ag WHERE body ==> 'a'");
            let plan = plan_of(&direct);
            assert!(plan.contains("Aggregate") && !plan.contains("bitbm25 count"), "{select}: {plan}");
            assert!(plan.contains("Aggregate Not Pushed Down: ") && plan.contains(rule), "{select}: {plan}");
            assert_eq!(rows(&direct), rows(&format!("SELECT {select} FROM (SELECT * FROM ag WHERE body ==> 'a' OFFSET 0) s")), "{select}");
        }
        // a parameter in a generic plan is no constant (A3)
        Spi::run("PREPARE fp(numeric) AS SELECT count(*) FILTER (WHERE n = $1), count(*) FROM ag WHERE body ==> 'a'; SET LOCAL plan_cache_mode = force_generic_plan").unwrap();
        let plan = plan_of("EXECUTE fp(1.25)");
        assert!(plan.contains("Aggregate") && !plan.contains("bitbm25 count"), "{plan}");
        let got = Spi::get_two::<i64, i64>("EXECUTE fp(1.25)").unwrap();
        let want = Spi::get_two::<i64, i64>("SELECT count(*) FILTER (WHERE n = 1.25), count(*) FROM (SELECT * FROM ag WHERE body ==> 'a' OFFSET 0) s").unwrap();
        assert_eq!(got, want);
        assert!(want.0.unwrap() > 0, "{want:?}");
        Spi::run("DEALLOCATE fp; SET LOCAL plan_cache_mode = auto").unwrap();
        // the same FILTER with a constant at the column's scale is pushed
        let (got, want) = both("count(*) FILTER (WHERE n = 1.25), count(*)", "ag", "body ==> 'a'", "");
        assert_eq!(got, want);
    }

    /// A deleted row the index still holds never reaches a key expression (B6): its NaN raises
    /// nowhere.
    #[pg_test]
    fn dead_rows_never_raise() {
        Spi::run(
            "CREATE TABLE dr (id int, body text, f float8);
             INSERT INTO dr VALUES (1, 'x', 1.5), (2, 'x', 'NaN'), (3, 'x', 7);
             CREATE INDEX dr_idx ON dr USING bitbm25 (body, f);
             INSERT INTO dr VALUES (4, 'x', 'NaN'), (5, 'x', 9.5);
             DELETE FROM dr WHERE id IN (2, 4)",
        )
        .unwrap();
        let (got, want) = both("width_bucket(f, 0, 10, 5), count(*)", "dr", "body ==> 'x'", "GROUP BY 1");
        assert_eq!(got, want);
        assert_eq!(got.len(), 3);
    }

    /// The estimate keeps a state over work_mem to Postgres (with the rule in EXPLAIN), but for a
    /// `==>` in a FILTER; past four times work_mem the aggregate writes temporary files.
    #[pg_test]
    fn agg_memory_budget() {
        Spi::run(
            "CREATE TABLE mb (id int, body text); INSERT INTO mb SELECT g, 'x' FROM generate_series(1, 20000) g;
             CREATE INDEX mb_idx ON mb USING bitbm25 (body, id); ANALYZE mb; SET LOCAL work_mem = '64kB'",
        )
        .unwrap();
        // a collect of every row is over the estimate; its top three slice holds three rows (the
        // estimate holds the rows' visibility, 24 bytes each on these pages not all-visible, but
        // not every id beside it)
        Spi::run("SET LOCAL work_mem = '1MB'").unwrap();
        let plan = plan_of("SELECT array_agg(id) FROM mb WHERE body ==> 'x'");
        assert!(plan.contains("Aggregate Not Pushed Down: estimated state of "), "{plan}");
        let top = "SELECT (array_agg(id ORDER BY id DESC))[1:3] FROM mb WHERE body ==> 'x'";
        assert!(plan_of(top).contains("bitbm25 count"), "{}", plan_of(top));
        assert_eq!(Spi::get_one::<Vec<i32>>(top).unwrap().unwrap(), [20000, 19999, 19998]);
        Spi::run("SET LOCAL work_mem = '64kB'").unwrap();
        let sql = "SELECT count(DISTINCT id) FROM mb WHERE body ==> 'x'";
        let plan = plan_of(sql);
        assert!(plan.contains("Aggregate") && !plan.contains("bitbm25 count"), "{plan}");
        assert!(plan.contains("Aggregate Not Pushed Down: estimated state of ") && plan.contains(" bytes exceeds work_mem (aggregate not computed in the index)"), "{plan}");
        // statistics that lie: one distinct id, every page all-visible (the map's bits lost since)
        Spi::run("ALTER TABLE mb ALTER id SET (n_distinct = 1); ANALYZE mb; UPDATE pg_class SET relallvisible = relpages WHERE oid = 'mb'::regclass").unwrap();
        let plan = plan_of(sql);
        assert!(plan.contains("bitbm25 count") && !plan.contains("Aggregate"), "{plan}");
        assert_eq!(count(sql), 20_000);
        assert!(spill(sql).expect("it wrote").batches > 1);
        // `==>` in a FILTER is answered in the index alone: whatever the estimate says, it is
        Spi::run("ALTER TABLE mb ALTER id RESET (n_distinct); ANALYZE mb").unwrap();
        for parallel in ["", "SET LOCAL parallel_setup_cost = 0; SET LOCAL parallel_tuple_cost = 0; SET LOCAL min_parallel_table_scan_size = 0; SET LOCAL max_parallel_workers_per_gather = 4; "] {
            Spi::run(&format!("{parallel}SET LOCAL work_mem = '64kB'")).unwrap();
            let own = "SELECT id, count(*) FILTER (WHERE body ==> 'x'), count(*) FILTER (WHERE NOT body ==> 'x' OR id < 9) FROM mb WHERE body ==> 'x' GROUP BY id";
            let without = "SELECT id, count(*) FILTER (WHERE id > 0), count(*) FILTER (WHERE id < 9) FROM mb WHERE body ==> 'x' GROUP BY id";
            assert!(plan_of(without).contains("exceeds work_mem"), "{}", plan_of(without));
            let plan = plan_of(own);
            assert!(plan.contains("bitbm25 count") && !plan.contains("Aggregate"), "{plan}");
            assert_eq!(digest(own), digest("SELECT id, 1::int8, (id < 9)::int::int8 FROM mb"));
            assert!(spill(own).expect("it wrote").batches > 1);
        }
    }

    /// `Batches` and what comes with it in `EXPLAIN (ANALYZE)` of `sql`'s aggregate scan, None where
    /// it shows none of it.
    struct Spilled {
        batches: u64,
        memory: u64, // kB
        disk: u64,   // kB
    }

    fn spill(sql: &str) -> Option<Spilled> {
        let plan: pgrx::Json = Spi::get_one(&format!("EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, FORMAT JSON) {sql}")).unwrap().unwrap();
        fn node(v: &serde_json::Value) -> Option<&serde_json::Value> {
            if v["Custom Plan Provider"] == "bitbm25 count" {
                return Some(v);
            }
            v["Plans"].as_array().into_iter().flatten().chain(v.get("Plan")).find_map(node)
        }
        let scan = node(&plan.0[0]).unwrap_or_else(|| panic!("no aggregate scan: {}", plan.0));
        let of = |k: &str| scan.get(k).map(|v| v.as_u64().unwrap());
        let got = (of("Batches"), of("Peak Memory Usage"), of("Disk Usage"));
        match got {
            (Some(batches), Some(memory), Some(disk)) => Some(Spilled { batches, memory, disk }),
            (None, None, None) => None,
            _ => panic!("{}", plan.0),
        }
    }

    /// The number of `sql`'s rows, and the sum of their hashes.
    fn digest(sql: &str) -> String {
        Spi::get_one(&format!("SELECT count(*) || ' ' || coalesce(sum(hashtextextended(x::text, 0)), 0) FROM ({sql}) x")).unwrap().unwrap()
    }

    /// Every aggregate, past a budget that nothing fits: the rows are Postgres's, whatever the keys.
    #[pg_test]
    fn spilled_aggregates_equal_postgres() {
        fill_ag();
        Spi::run("SET LOCAL work_mem = '64MB'; SET LOCAL bitbm25.test_agg_budget = 1").unwrap();
        let aggs = every_aggregate();
        for (keys, tail) in [("", ""), ("cat, ", "GROUP BY cat"), ("cat, ok, i / 100, ", "GROUP BY 1, 2, 3"), ("id, ", "GROUP BY id")] {
            for where_ in ["body ==> 'a'", "body ==> 'a' AND i > 0", "body ==> 'zzz'"] {
                let (got, want) = both(&format!("{keys}{aggs}"), "ag", where_, tail);
                assert_eq!(zero_sign(got), zero_sign(want), "{tail} where {where_}");
                let spilled = spill(&format!("SELECT {keys}{aggs} FROM ag WHERE {where_} {tail}"));
                match where_ {
                    "body ==> 'zzz'" => assert!(spilled.is_none(), "{tail}: no row, and it wrote"),
                    _ => assert!(spilled.expect("it wrote").batches > 1, "{tail} where {where_}"),
                }
            }
        }
        // hits by score and a FILTER that searches, against the same in memory
        let direct = "SELECT cat, (array_agg(id ORDER BY bitbm25.score(ctid) DESC))[1:3], count(*) FILTER (WHERE body ==> 'b'), count(*) FROM ag WHERE body ==> 'a' AND i > 0 GROUP BY cat";
        let got = rows(direct);
        // (its five groups can come to one part: the hash has a seed of its own each run)
        assert!(spill(direct).is_some(), "it fitted");
        Spi::run("SET LOCAL bitbm25.test_agg_budget = 0").unwrap();
        assert_eq!(got, rows(direct));
        assert!(spill(direct).is_none(), "it fits, and EXPLAIN shows temporary files");
    }

    /// Groups by text, alone and beside other keys, with the counts, sums and extremes that are held in
    /// words: over built and flushed segments, pending rows, updated and deleted ones, with NULL, '' and
    /// texts of more than a kilobyte that differ at their end, NaN, infinities and sums past 38 digits. In
    /// memory and from temporary files the rows are Postgres's.
    #[pg_test]
    fn groups_by_text_equal_postgres() {
        let insert = |from: i32, to: i32, word: &str| {
            format!(
                "INSERT INTO gt SELECT g, CASE WHEN g % 3 = 0 THEN 'a b' ELSE 'a' END,
                   CASE WHEN g % 31 = 0 THEN NULL WHEN g % 37 = 0 THEN '' WHEN g % 41 = 0 THEN repeat('l', 1500) || g % 3 ELSE '{word} ' || g * 7919 % 2003 END,
                   CASE WHEN g % 43 = 0 THEN NULL ELSE '{word}' || g % 12 END, g % 7, g * 37 % 1000 - 500,
                   CASE WHEN g % 97 = 0 THEN 'NaN' WHEN g % 19 = 0 THEN NULL ELSE (g * 37 % 100000 - 50000) / 100.0 END,
                   CASE g % 89 WHEN 0 THEN 'NaN' WHEN 1 THEN 'Infinity' WHEN 2 THEN '-Infinity' WHEN 3 THEN 1e60 + 0.25 WHEN 4 THEN 99999999999999999999999999999999999999 WHEN 5 THEN NULL ELSE round(g / 8.0, g % 5) END,
                   CASE WHEN g % 79 = 0 THEN 'Infinity' WHEN g % 23 = 0 THEN NULL ELSE g % 1000 / 4.0 - 100 END
                 FROM generate_series({from}, {to}) g"
            )
        };
        Spi::run(&format!(
            "CREATE TABLE gt (id int, body text, t text COLLATE \"C\", w text COLLATE \"C\", k int, v int8, m numeric(12, 2), n numeric, f float8);
             {}; CREATE INDEX gt_idx ON gt USING bitbm25 (body, id, t bitbm25_keyword_ops, w bitbm25_keyword_ops, k, v, m, n, f) WITH (max_mutable_segment_size = 131072);
             {}; {}; UPDATE gt SET w = 'after', m = m + 1 WHERE id % 59 = 0; DELETE FROM gt WHERE id % 53 = 0; {};
             ANALYZE gt; SET LOCAL work_mem = '64MB'",
            insert(1, 5000, "name"),
            insert(5001, 8000, "early"),
            insert(8001, 10000, "name"),
            insert(10001, 10040, "late"),
        ))
        .unwrap();
        let aggs = "count(*), count(t), count(n), sum(v), avg(v), sum(m), avg(m), sum(n), avg(n), sum(f), avg(f), min(t), max(w), min(m), max(m), min(n), max(n), min(f), max(f), min(v), sum(m) FILTER (WHERE k > 3), max(t) FILTER (WHERE v < 0)";
        for budget in [0, 1, 60_000] {
            Spi::run(&format!("SET LOCAL bitbm25.test_agg_budget = {budget}")).unwrap();
            for (keys, tail) in [("t", "GROUP BY t"), ("w", "GROUP BY w"), ("t, k", "GROUP BY t, k"), ("k, w, t", "GROUP BY k, w, t"), ("k", "GROUP BY k")] {
                for where_ in ["body ==> 'a'", "body ==> 'b' AND v > 0"] {
                    let (got, want) = both(&format!("{keys}, {aggs}"), "gt", where_, tail);
                    assert!(got == want, "{tail} where {where_}, {budget} bytes: {:?}", got.iter().zip(&want).find(|(a, b)| a != b));
                }
                let wrote = spill(&format!("SELECT {keys}, {aggs} FROM gt WHERE body ==> 'a' {tail}")).is_some();
                assert!(if budget == 0 { !wrote } else { wrote || !keys.contains('t') }, "{tail}, {budget} bytes: temporary files {wrote}");
            }
        }
        // in memory they come in their keys' order
        Spi::run("SET LOCAL bitbm25.test_agg_budget = 0").unwrap();
        let sorted: Option<bool> = Spi::get_one("SELECT array_agg(t) = array_agg(t ORDER BY t) FROM (SELECT t FROM gt WHERE body ==> 'a' GROUP BY t) s").unwrap();
        assert_eq!(sorted, Some(true));
    }

    /// A jsonb path that only later rows bring: the segments from before it lack its column, whose rows are
    /// of NULL's group. Grouped by it, and by the paths that came before and after, in memory and past a
    /// small `work_mem`, the rows are Postgres's.
    #[pg_test]
    fn groups_by_a_later_path_spill() {
        let insert = |from: i32, to: i32, doc: &str| format!("INSERT INTO jp SELECT g, CASE WHEN g % 3 = 0 THEN 'a b' ELSE 'a' END, g % 5, {doc} FROM generate_series({from}, {to}) g");
        Spi::run(&format!(
            "CREATE TABLE jp (id int, body text, k int, doc jsonb); {}; CREATE INDEX jp_idx ON jp USING bitbm25 (body, id, k, doc)",
            insert(1, 3000, "jsonb_build_object('first', 'f' || g % 700)")
        ))
        .unwrap();
        for (from, to, doc) in [(3001, 9000, "jsonb_build_object('path', 'p' || g * 7919 % 4001, 'first', 'f' || g % 700)"), (9001, 12000, "jsonb_build_object('path', 'p' || g % 4001, 'last', repeat('l', 300) || g % 900)")] {
            Spi::run(&insert(from, to, doc)).unwrap();
            flush("jp_idx");
        }
        Spi::run(&format!("{}; ANALYZE jp; SET LOCAL work_mem = '64kB'", insert(12001, 12050, "jsonb_build_object('path', 'new' || g % 7)"))).unwrap();
        // (`==>` in a FILTER is computed in the index whatever its estimate says)
        let aggs = "count(*), count(*) FILTER (WHERE body ==> 'b'), sum(id), avg(k), count(doc->>'path'), min(id)";
        for budget in [0, 1, 1 << 24] {
            Spi::run(&format!("SET LOCAL bitbm25.test_agg_budget = {budget}")).unwrap();
            for (keys, by) in [("doc->>'path'", "1"), ("doc->>'path', k", "1, 2"), ("k, doc->>'path'", "1, 2"), ("doc->>'last'", "1"), ("doc->>'first', doc->>'path'", "1, 2")] {
                let direct = format!("SELECT {keys}, {aggs} FROM jp WHERE body ==> 'a' GROUP BY {by}");
                let plan = plan_of(&direct);
                assert!(plan.contains("bitbm25 count") && !plan.contains("Aggregate"), "{direct}: {plan}");
                let want = format!("SELECT {keys}, {} FROM jp GROUP BY {by}", aggs.replace("body ==> 'b'", "id % 3 = 0"));
                assert_eq!(digest(&direct), digest(&want), "{keys}, {budget} bytes");
                assert_eq!(spill(&direct).is_some(), budget < 1 << 24, "{keys}, {budget} bytes");
            }
        }
    }

    /// Errors that a row's key or value raises are Postgres's in a spilled aggregate too: a key's while
    /// rows are written, a percentile's cast while its group is made.
    #[pg_test]
    fn spilled_errors_equal_postgres() {
        Spi::run(
            "CREATE TABLE se (id int, body text, f float8, n numeric);
             INSERT INTO se SELECT g, 'x', g, g FROM generate_series(1, 3000) g;
             INSERT INTO se VALUES (3001, 'x nan', 'NaN', 1), (3002, 'x big', 1, ('1' || repeat('0', 400))::numeric);
             CREATE INDEX se_idx ON se USING bitbm25 (body, id, f, n);
             SET LOCAL work_mem = '64MB'; SET LOCAL bitbm25.test_agg_budget = 20000",
        )
        .unwrap();
        for (select, tail, state) in [
            ("width_bucket(f, 0, 4000, 3), count(DISTINCT id)", "GROUP BY 1", "2201G"),
            ("percentile_cont(0.5) WITHIN GROUP (ORDER BY n), count(DISTINCT id)", "", "22003"),
        ] {
            let direct = format!("SELECT {select} FROM se WHERE body ==> 'x' {tail}");
            assert!(plan_of(&direct).contains("bitbm25 count"), "{}", plan_of(&direct));
            let (got, want) = (fields(&direct), fields(&format!("SELECT {select} FROM (SELECT * FROM se WHERE body ==> 'x' OFFSET 0) s {tail}")));
            assert_eq!(got[..2], want[..2], "{select}");
            assert_eq!(got[0], state, "{select}");
        }
    }

    /// One group with nearly every row, whose states pass the budget one by one: no GROUP BY, then
    /// one key's 99%. Postgres's answers, facets' with and without a top included.
    #[pg_test]
    fn one_huge_group_spills() {
        Spi::run(
            "CREATE TABLE hg (id int, body text, k int, i int, f float8, n numeric, t text COLLATE \"C\", tags text[] COLLATE \"C\");
             INSERT INTO hg SELECT g, 'x', CASE WHEN g % 100 = 0 THEN g % 7 ELSE 100 END, g * 7919 % 40009, ((g * 31) % 30011) / 7.0,
                                   CASE WHEN g % 11 = 0 THEN NULL ELSE g * 1.25 END, 't' || g * 7 % 20011, ARRAY['a' || g % 9001, 'b' || g % 17, 'b' || g % 17]
                              FROM generate_series(1, 40000) g;
             CREATE INDEX hg_idx ON hg USING bitbm25 (body, id, k, i, f, n, t bitbm25_keyword_ops, tags bitbm25_keyword_ops);
             SET LOCAL work_mem = '256MB'; SET LOCAL bitbm25.test_agg_budget = 262144",
        )
        .unwrap();
        for agg in [
            "count(DISTINCT i), sum(DISTINCT n), avg(DISTINCT i), count(DISTINCT f)",
            "percentile_cont(ARRAY[0, 0.5, 0.99]) WITHIN GROUP (ORDER BY f), percentile_disc(0.3) WITHIN GROUP (ORDER BY t)",
            "md5(array_agg(id ORDER BY f, id)::text), (array_agg(t ORDER BY i DESC, id))[1:5]",
            "string_agg(t, ',' ORDER BY id)",
            "bitbm25.facet(t), bitbm25.facet(t, 5), bitbm25.facet(tags, 3), bitbm25.facet(k, 0)",
            "count(*), sum(i), stddev(n), max(t), min(f), count(DISTINCT t) FILTER (WHERE i < 20000)",
        ] {
            for (keys, tail) in [("", ""), ("k, ", "GROUP BY k")] {
                let (got, want) = both(&format!("{keys}{agg}"), "hg", "body ==> 'x'", tail);
                assert!(got == want, "{agg} {tail}:\n got {:.900?}\nwant {:.900?}", got, want);
                let s = spill(&format!("SELECT {keys}{agg} FROM hg WHERE body ==> 'x' {tail}")).unwrap_or_else(|| panic!("{agg} {tail}: it fitted"));
                assert!(s.batches > 1 && s.disk > 0, "{agg} {tail}");
            }
        }
    }

    /// Half a million groups of one or two rows: Postgres's rows; within the budget but for the
    /// output row at hand; and a LIMIT reads the first of the temporary tapes and leaves the others.
    #[pg_test]
    fn many_tiny_groups_spill() {
        Spi::run(
            "CREATE TABLE tg (id int, body text, k int, n numeric(10, 2));
             INSERT INTO tg SELECT g, 'x', (g::int8 * 7919 % 500009)::int, g % 1000 / 8.0 FROM generate_series(1, 700000) g;
             CREATE INDEX tg_idx ON tg USING bitbm25 (body, id, k, n);
             SET LOCAL work_mem = '1GB'; SET LOCAL max_parallel_workers_per_gather = 0; SET LOCAL bitbm25.test_agg_budget = 16777216",
        )
        .unwrap();
        // (a key that no scan gives in order, which is what Postgres would take under a LIMIT)
        let sql = "SELECT coalesce(k, -1), count(*), sum(n), min(id), max(id) FROM tg WHERE body ==> 'x' GROUP BY 1";
        assert!(plan_of(sql).contains("bitbm25 count"), "{}", plan_of(sql));
        let got = digest(sql);
        assert!(got.starts_with("500009 "), "{got}");
        assert_eq!(got, digest("SELECT k, count(*), sum(n), min(id), max(id) FROM (SELECT * FROM tg WHERE body ==> 'x' OFFSET 0) s GROUP BY k"));
        let all = spill(sql).expect("it wrote");
        assert!(all.batches > 8 && all.memory <= 16384 && all.disk >= 700000 * 8 / 1024, "{} batches, {} kB, {} kB on disk", all.batches, all.memory, all.disk);
        let some = spill(&format!("{sql} LIMIT 10")).expect("it wrote");
        assert!(some.batches <= 2, "{} of {} read", some.batches, all.batches);
    }

    /// `==>` in a FILTER is answered in the index alone, whatever Postgres's own plan would cost: under a
    /// LIMIT, over a key that an index of its own gives in order, and in a window.
    #[pg_test]
    fn filters_that_search_leave_no_choice() {
        Spi::run(
            "CREATE TABLE fl (id int, body text, k int); INSERT INTO fl SELECT g, CASE WHEN g % 3 = 0 THEN 'x y' ELSE 'x' END, g * 7919 % 50021 FROM generate_series(1, 100000) g;
             CREATE INDEX fl_idx ON fl USING bitbm25 (body, id, k); CREATE INDEX fl_k ON fl (k) INCLUDE (body, id); ANALYZE fl;
             UPDATE pg_class SET relallvisible = relpages WHERE oid = 'fl'::regclass; SET LOCAL work_mem = '64MB'",
        )
        .unwrap();
        for (sql, rows) in [
            ("SELECT k, count(*) FILTER (WHERE body ==> 'y') FROM fl WHERE body ==> 'x' GROUP BY k LIMIT 10", 10),
            ("SELECT k, count(*) FILTER (WHERE body ==> 'y') FROM fl WHERE body ==> 'x' GROUP BY k ORDER BY k LIMIT 10", 10),
            ("SELECT k FROM fl WHERE body ==> 'x' GROUP BY k HAVING count(*) FILTER (WHERE body ==> 'y') > 0 LIMIT 1", 1),
            ("SELECT id, count(*) FILTER (WHERE body ==> 'y') OVER () FROM fl WHERE body ==> 'x' ORDER BY bitbm25.score(ctid) DESC LIMIT 90000", 90000),
        ] {
            let plan = plan_of(sql);
            assert!(plan.contains("bitbm25 count") && !plan.contains("Aggregate") && !plan.contains("WindowAgg"), "{sql}: {plan}");
            assert_eq!(count(&format!("SELECT count(*) FROM ({sql}) s")), rows, "{sql}");
        }
    }

    /// An aggregate that fits its budget by estimate costs nothing more. One that doesn't costs each row's
    /// writing and reading once a level, and has as many levels as its batches need.
    #[pg_test]
    fn spill_costs_its_files() {
        let (mb, blocks) = (1048576.0, |rows: f64| rows * 8.0 / 8192.0);
        assert_eq!(crate::scan::cost::spill(1e6, 8.0, 16.0 * mb, 16.0 * mb), (0.0, 0.0));
        // (random_page_cost 4, seq_page_cost 1, cpu_tuple_cost 0.01)
        assert_eq!(crate::scan::cost::spill(1e6, 8.0, 17.0 * mb, 16.0 * mb), (2.0 * blocks(1e6) * 4.0 + 2.0 * 1e6 * 0.01, 2.0 * blocks(1e6)));
        let (one, two) = (crate::scan::cost::spill(1e6, 8.0, mb, mb / 4.0), crate::scan::cost::spill(1e6, 8.0, 4.1 * mb, mb / 4.0)); // 5 parts a level: 4 batches, then 17
        assert!((two.0 / one.0 - 2.0).abs() < 1e-9 && (two.1 / one.1 - 2.0).abs() < 1e-9, "{one:?} {two:?}");
    }

    /// `Disk Usage` has the FILTERs' files, which are gone before the rows' are written: where one row of
    /// a block matches, 30 FILTERs take 256 bytes for it, beside the 248 of the file they are written from.
    #[pg_test]
    fn disk_usage_has_the_filters_files() {
        Spi::run(
            "CREATE TABLE du (id int, body text); INSERT INTO du SELECT g, CASE WHEN g % 64 = 0 THEN 'x' ELSE 'z' END FROM generate_series(1, 200000) g;
             CREATE INDEX du_idx ON du USING bitbm25 (body, id); SET LOCAL work_mem = '64MB'; SET LOCAL bitbm25.test_agg_budget = 262144",
        )
        .unwrap();
        let filters = (1..=30).map(|i| format!("count(*) FILTER (WHERE id > {i})")).collect::<Vec<_>>().join(", ");
        let sql = format!("SELECT id, {filters} FROM du WHERE body ==> 'x' GROUP BY id");
        let blocks = count("SELECT count(*) FROM du WHERE body ==> 'x'");
        let disk = spill(&sql).expect("it wrote").disk as i64;
        assert!(blocks == 3125 && disk >= blocks * (248 + 256) / 1024 - 16, "{disk} kB");
    }

    /// What the tapes hold beside their buffers stays a small share of the least budget (work_mem = 64kB),
    /// however deep the splits go: 30 levels, a tape of each split again and the others waiting. Each tape
    /// gives back its own bytes.
    #[pg_test]
    fn deep_splits_hold_little() {
        use bitbm25::Tapes;
        let budget = 256 << 10;
        // SAFETY: the test's own memory.
        let mut tapes = crate::scan::spill::LogTapes::new(unsafe { pg_sys::CurrentMemoryContext }, budget);
        let bytes = |level: usize, i: usize| [level as u8, i as u8].repeat(6000);
        let (mut waiting, mut most) = (Vec::new(), 0);
        for level in 0..30 {
            most = most.max(tapes.held());
            // (a split reads the last tape beside those it writes)
            let split = waiting.pop();
            if let Some((t, l, i)) = split {
                let mut buf = vec![0; 12000];
                assert_eq!(tapes.read(t, &mut buf).unwrap(), 12000);
                assert!(buf == bytes(l, i), "level {l}, tape {i}");
            }
            let made: Vec<_> = (0..5).map(|i| (tapes.create().unwrap(), level, i)).collect();
            made.iter().for_each(|&(t, l, i)| tapes.write(t, &bytes(l, i)).unwrap());
            split.iter().for_each(|x| tapes.close(x.0));
            made.iter().for_each(|x| tapes.rewind(x.0, true).unwrap());
            waiting.extend(made);
        }
        assert!(most <= budget / 3, "{most} bytes");
        while let Some((t, l, i)) = waiting.pop() {
            let mut buf = vec![0; 12001];
            assert_eq!(tapes.read(t, &mut buf).unwrap(), 12000);
            assert!(buf[..12000] == bytes(l, i), "level {l}, tape {i}");
            tapes.close(t);
        }
        assert_eq!(Spi::get_one::<i64>("SELECT count(*) FROM pg_ls_tmpdir() WHERE name LIKE 'pgsql_tmp' || pg_backend_pid() || '.%'").unwrap(), Some(0));
        assert!(tapes.disk() >= 30 * 5 * 12000, "{}", tapes.disk());
        tapes.close_all();
    }

    /// Window aggregates beside a top k: a facet of 20,000 values, each row with the whole answer.
    #[pg_test]
    fn window_aggregates_spill() {
        Spi::run(
            "CREATE TABLE wg (id int, body text, i int); INSERT INTO wg SELECT g, 'x' || repeat(' y', g % 5), g * 7919 % 20011 FROM generate_series(1, 30000) g;
             CREATE INDEX wg_idx ON wg USING bitbm25 (body, id, i); SET LOCAL work_mem = '64MB'; SET LOCAL enable_sort = off; SET LOCAL bitbm25.test_agg_budget = 262144",
        )
        .unwrap();
        let sql = "SELECT id, count(*) OVER (), md5((bitbm25.facet(i) OVER ())::text), bitbm25.facet(i, 3) OVER (), sum(i) OVER () FROM wg WHERE body ==> 'y' ORDER BY id LIMIT 10";
        let plan = plan_of(sql);
        assert!(plan.contains("bitbm25 count") && !plan.contains("WindowAgg"), "{plan}");
        let got = ordered_rows(sql);
        assert!(spill(sql).expect("it wrote").batches > 1);
        Spi::run("SET LOCAL bitbm25.enable_aggregate_scan = off").unwrap();
        assert!(plan_of(sql).contains("WindowAgg"));
        assert_eq!(got, ordered_rows(sql));
        assert_eq!(got.len(), 10);
    }

    /// What `EXPLAIN (ANALYZE)` says of a spilled aggregate is in HashAggregate's words, and an
    /// aggregate that fits says nothing of it.
    #[pg_test]
    fn explain_shows_temporary_files() {
        Spi::run("CREATE TABLE ex (id int, body text); INSERT INTO ex SELECT g, 'x' FROM generate_series(1, 20000) g; CREATE INDEX ex_idx ON ex USING bitbm25 (body, id); SET LOCAL work_mem = '64MB'").unwrap();
        let text = || Spi::connect(|c| c.select("EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF) SELECT id, count(*) FROM ex WHERE body ==> 'x' GROUP BY id", None, &[]).unwrap().map(|r| r.get::<String>(1).unwrap().unwrap()).collect::<Vec<_>>());
        let fits = text();
        assert!(!fits.iter().any(|l| l.contains("Batches") || l.contains("Memory Usage") || l.contains("Disk Usage")), "{fits:?}");
        Spi::run("SET LOCAL bitbm25.test_agg_budget = 262144").unwrap();
        let spilled = text();
        let line = spilled.iter().find(|l| l.contains("Batches")).unwrap_or_else(|| panic!("{spilled:?}"));
        let words: Vec<&str> = line.trim().split_whitespace().collect();
        let ["Batches:", batches, "Memory", "Usage:", memory, "Disk", "Usage:", disk] = words[..] else { panic!("{line}") };
        let kb = |s: &str| s.strip_suffix("kB").and_then(|n| n.parse::<u64>().ok()).unwrap_or_else(|| panic!("{line}"));
        assert!(batches.parse::<u64>().unwrap() > 1 && kb(memory) <= 256 && kb(disk) >= 20000 * 8 / 1024, "{line}");
    }

    /// Whatever stays with Postgres names the part of the statement and the rule, in EXPLAIN on
    /// the bitbm25 scan below the Aggregate, and as a NOTICE under planner_warnings.
    #[pg_test]
    fn not_pushed_names_the_rule() {
        fill_ag();
        let mut cases = vec![
            ("SELECT stddev(f) FROM ag WHERE body ==> 'a'", "stddev(f) (aggregate not computed in the index)"),
            ("SELECT mode() WITHIN GROUP (ORDER BY i) FROM ag WHERE body ==> 'a'", "mode() WITHIN GROUP (ORDER BY i) (aggregate not computed in the index)"),
            ("SELECT date_trunc('day', tz), count(*) FROM ag WHERE body ==> 'a' GROUP BY 1", "date_trunc('day'::text, tz) (GROUP BY key not computed in the index)"),
            ("SELECT i + 1, count(*) FROM ag WHERE body ==> 'a' GROUP BY 1", "(i + 1) (GROUP BY key not computed in the index)"),
            ("SELECT count(DISTINCT ia) FROM ag WHERE body ==> 'a'", "count(DISTINCT ia) (aggregate not computed in the index)"),
            // array_agg of an array column (M13), an order Postgres's own, a keyword order not under C
            ("SELECT array_agg(ia) FROM ag WHERE body ==> 'a'", "array_agg(ia) (aggregate not computed in the index)"),
            ("SELECT percentile_disc(0.5) WITHIN GROUP (ORDER BY i DESC) FROM ag WHERE body ==> 'a'", "percentile_disc('0.5'::double precision) WITHIN GROUP (ORDER BY i DESC) (aggregate not computed in the index)"),
            ("SELECT string_agg(cat, ',' ORDER BY k) FROM ag WHERE body ==> 'a'", "string_agg(cat, ','::text ORDER BY k) (keyword order needs the C or POSIX collation)"),
            ("SELECT array_agg(DISTINCT i) FROM ag WHERE body ==> 'a'", "array_agg(DISTINCT i) (aggregate not computed in the index)"),
            // a pulled-up subquery leaves the table at range table index 2
            ("SELECT stddev(f) FROM (SELECT * FROM ag WHERE body ==> 'a') s", "stddev(f) (aggregate not computed in the index)"),
        ];
        if Spi::get_one::<bool>("SELECT EXISTS (SELECT FROM pg_collation WHERE collprovider = 'i')").unwrap().unwrap() {
            Spi::run(
                "CREATE COLLATION nd (provider = icu, locale = 'und-u-ks-level2', deterministic = false);
                 CREATE TABLE kn (id int, body text, k text COLLATE nd); INSERT INTO kn VALUES (1, 'a', 'x'), (2, 'a', 'X');
                 CREATE INDEX ON kn USING bitbm25 (body, k bitbm25_keyword_ops)",
            )
            .unwrap();
            cases.push(("SELECT count(DISTINCT k) FROM kn WHERE body ==> 'a'", "count(DISTINCT k) (nondeterministic collation)"));
            cases.push(("SELECT k, count(*) FROM kn WHERE body ==> 'a' GROUP BY k", "k (nondeterministic collation)"));
        }
        Spi::run("SET LOCAL bitbm25.planner_warnings = on").unwrap();
        for (sql, note) in cases {
            let before = crate::scan::plan::NOTICES.load(Relaxed);
            let plan = plan_of(sql);
            assert!(plan.contains("Aggregate") && plan.contains("Custom Scan (bitbm25)") && !plan.contains("bitbm25 count"), "{sql}: {plan}");
            assert!(plan.contains(&format!("Aggregate Not Pushed Down: {note}")), "{sql}: {plan}");
            assert!(crate::scan::plan::NOTICES.load(Relaxed) > before, "{sql}: no NOTICE");
        }
    }

    /// Keyword jsonb sub-columns are keys and arguments (B7), rows from before the path existed
    /// included; typed sub-columns stay with Postgres.
    #[pg_test]
    fn jsonb_keys_and_arguments() {
        Spi::run(
            r#"CREATE TABLE jm (id int, body text, meta jsonb);
               INSERT INTO jm VALUES (1, 'x', NULL), (2, 'x', '{}'), (3, 'x', '{"n": 1}');
               CREATE INDEX jm_idx ON jm USING bitbm25 (body, meta);
               INSERT INTO jm SELECT g, 'x', jsonb_build_object('color', (ARRAY['red', 'blue', NULL])[g % 3 + 1], 'a', jsonb_build_object('b', 'v' || (g % 2)), 'n', g)
                 FROM generate_series(4, 20) g"#,
        )
        .unwrap();
        flush("jm_idx");
        Spi::run(r#"INSERT INTO jm SELECT g, 'x', jsonb_build_object('color', (ARRAY['red', 'green'])[g % 2 + 1]) FROM generate_series(21, 30) g"#).unwrap();
        for (select, tail) in [
            ("meta->>'color', count(*)", "GROUP BY 1"),
            ("count(DISTINCT meta->>'color'), count(meta->>'color'), count(*)", ""),
            ("meta #>> '{a,b}', count(*)", "GROUP BY 1"),
            ("meta -> 'a' ->> 'b', meta->>'color', count(DISTINCT meta->>'color'), count(*)", "GROUP BY 1, 2"),
            ("coalesce(meta->>'color', 'none'), count(*)", "GROUP BY 1"),
            ("bitbm25.facet(meta->>'color'), count(*)", ""),
        ] {
            let (got, want) = both(select, "jm", "body ==> 'x'", tail);
            assert_eq!(got, want, "{select} {tail}");
        }
        for (sql, note) in [
            ("SELECT (meta->>'n')::bigint, count(*) FROM jm WHERE body ==> 'x' GROUP BY 1", "typed jsonb sub-column (GROUP BY key not computed in the index)"),
            ("SELECT sum((meta->>'n')::bigint) FROM jm WHERE body ==> 'x'", "typed jsonb sub-column (aggregate not computed in the index)"),
        ] {
            let plan = plan_of(sql);
            assert!(plan.contains(&format!("Aggregate Not Pushed Down: {note}")), "{sql}: {plan}");
            let fenced = sql.replace("FROM jm WHERE body ==> 'x'", "FROM (SELECT * FROM jm WHERE body ==> 'x' OFFSET 0) s");
            let rows = |q: &str| -> Vec<String> {
                let mut v: Vec<String> = Spi::connect(|c| c.select(&format!("SELECT x::text FROM ({q}) x"), None, &[]).unwrap().map(|r| r.get::<String>(1).unwrap().unwrap_or_default()).collect());
                v.sort();
                v
            };
            assert_eq!(rows(sql), rows(&fenced), "{sql}");
        }
    }

    // ---- Task 14: bitbm25.facet, enable_aggregate_scan, facets beside a top-k ----

    /// `sql`'s one value equals `want` as jsonb (compared as jsonb's text).
    fn facet_is(sql: &str, want: &str) {
        let got = Spi::get_one::<String>(&format!("SELECT ({sql})::text")).unwrap().unwrap_or_default();
        let want = Spi::get_one::<String>(&format!("SELECT {}::jsonb::text", pgrx::spi::quote_literal(want))).unwrap().unwrap();
        assert_eq!(got, want, "{sql}");
    }

    /// The SQL aggregate, without an index: buckets by count then key (the type's order, text by
    /// bytes), `top` and "other", "null", arrays by distinct element, the kinds it counts, errors.
    #[pg_test]
    fn facet_aggregate_table() {
        Spi::run("SET LOCAL TimeZone = 'UTC'").unwrap();
        let v = "FROM (VALUES ('b'), ('a'), ('a'), (NULL)) v(x)";
        facet_is(&format!("SELECT bitbm25.facet(x) {v}"), r#"{"buckets": [{"key": "a", "count": 2}, {"key": "b", "count": 1}], "other": 0, "null": 1}"#);
        facet_is(&format!("SELECT bitbm25.facet(x, 1) {v}"), r#"{"buckets": [{"key": "a", "count": 2}], "other": 1, "null": 1}"#);
        facet_is(&format!("SELECT bitbm25.facet(x, 0) {v}"), r#"{"buckets": [], "other": 3, "null": 1}"#);
        facet_is(&format!("SELECT bitbm25.facet(x, NULL) {v}"), r#"{"buckets": [{"key": "a", "count": 2}, {"key": "b", "count": 1}], "other": 0, "null": 1}"#);
        facet_is(&format!("SELECT bitbm25.facet(x, 9) {v}"), r#"{"buckets": [{"key": "a", "count": 2}, {"key": "b", "count": 1}], "other": 0, "null": 1}"#);
        // no row at all, and a group of NULL rows
        facet_is(&format!("SELECT bitbm25.facet(x) {v} WHERE false"), r#"{"buckets": [], "other": 0, "null": 0}"#);
        facet_is(&format!("SELECT bitbm25.facet(x) {v} WHERE x IS NULL"), r#"{"buckets": [], "other": 0, "null": 1}"#);
        // arrays: each distinct non-NULL element once per row; '{}' and '{NULL}' add nothing; a
        // multi-dimensional array or one not based at 1 counts every element
        facet_is("SELECT bitbm25.facet(x) FROM (VALUES ('{a,a,b}'::text[]), ('{a}'), (NULL), ('{}'), ('{NULL}')) v(x)", r#"{"buckets": [{"key": "a", "count": 2}, {"key": "b", "count": 1}], "other": 0, "null": 1}"#);
        facet_is("SELECT bitbm25.facet(x) FROM (VALUES ('{{a,b},{a,c}}'::text[]), ('[0:1]={c,d}')) v(x)", r#"{"buckets": [{"key": "c", "count": 2}, {"key": "a", "count": 1}, {"key": "b", "count": 1}, {"key": "d", "count": 1}], "other": 0, "null": 0}"#);
        // each kind in its own order, keys as its output text
        for (values, want) in [
            ("(10), (9), (10), (9), (100)", r#"[{"key": "9", "count": 2}, {"key": "10", "count": 2}, {"key": "100", "count": 1}]"#),
            ("(2::int2), (-3::int2)", r#"[{"key": "-3", "count": 1}, {"key": "2", "count": 1}]"#),
            ("(9223372036854775807::int8), ('-9223372036854775808'::int8)", r#"[{"key": "-9223372036854775808", "count": 1}, {"key": "9223372036854775807", "count": 1}]"#),
            ("(true), (false), (true)", r#"[{"key": "t", "count": 2}, {"key": "f", "count": 1}]"#),
            ("('2020-01-02'::date), ('infinity'), ('2020-01-01'), ('-infinity')", r#"[{"key": "-infinity", "count": 1}, {"key": "2020-01-01", "count": 1}, {"key": "2020-01-02", "count": 1}, {"key": "infinity", "count": 1}]"#),
            ("('2020-01-01 10:00'::timestamp), ('2019-12-31 23:00')", r#"[{"key": "2019-12-31 23:00:00", "count": 1}, {"key": "2020-01-01 10:00:00", "count": 1}]"#),
            ("('2020-01-01 10:00+02'::timestamptz), ('2020-01-01 09:00+00')", r#"[{"key": "2020-01-01 08:00:00+00", "count": 1}, {"key": "2020-01-01 09:00:00+00", "count": 1}]"#),
            ("('b0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11'::uuid), ('a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11')", r#"[{"key": "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11", "count": 1}, {"key": "b0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11", "count": 1}]"#),
            ("('x'::varchar), ('y'), ('x')", r#"[{"key": "x", "count": 2}, {"key": "y", "count": 1}]"#),
            // text by bytes whatever the collation; a key's quotes and backslashes escaped
            ("('a'::text COLLATE \"en-x-icu\"), ('B'), ('b')", r#"[{"key": "B", "count": 1}, {"key": "a", "count": 1}, {"key": "b", "count": 1}]"#),
            (r#"('say "hi"\'), ('x')"#, r#"[{"key": "say \"hi\"\\", "count": 1}, {"key": "x", "count": 1}]"#),
            ("('{1,2}'::int8[]), ('{2}')", r#"[{"key": "2", "count": 2}, {"key": "1", "count": 1}]"#),
        ] {
            let values = if values.contains("en-x-icu") && !Spi::get_one::<bool>("SELECT EXISTS (SELECT FROM pg_collation WHERE collname = 'en-x-icu')").unwrap().unwrap() { values.replace(" COLLATE \"en-x-icu\"", "") } else { values.to_string() };
            facet_is(&format!("SELECT bitbm25.facet(x) FROM (VALUES {values}) v(x)"), &format!(r#"{{"buckets": {want}, "other": 0, "null": 0}}"#));
        }
        // under Postgres's grouping and windows
        assert_eq!(
            rows("SELECT g, bitbm25.facet(x) FROM (VALUES (1, 'a'), (1, 'b'), (2, 'a'), (2, NULL)) v(g, x) GROUP BY g"),
            [r#"(1,"{""null"": 0, ""other"": 0, ""buckets"": [{""key"": ""a"", ""count"": 1}, {""key"": ""b"", ""count"": 1}]}")"#, r#"(2,"{""null"": 1, ""other"": 0, ""buckets"": [{""key"": ""a"", ""count"": 1}]}")"#]
        );
        assert_eq!(
            rows("SELECT g, bitbm25.facet(x, 1) OVER () FROM (VALUES (1, 'a'), (2, 'b'), (3, 'a')) v(g, x)"),
            (1..=3).map(|g| format!(r#"({g},"{{""null"": 0, ""other"": 1, ""buckets"": [{{""key"": ""a"", ""count"": 2}}]}}")"#)).collect::<Vec<_>>()
        );
        // a negative top raises once a row is aggregated; a top that changes raises
        for sql in ["SELECT bitbm25.facet(x, -1) FROM (VALUES (1)) v(x)", "SELECT bitbm25.facet(x, -1) FROM (VALUES (NULL::int)) v(x)", "SELECT bitbm25.facet(x, t) FROM (VALUES (1, 2), (2, 3)) v(x, t)", "SELECT bitbm25.facet(x, t) FROM (VALUES (1, 2), (2, NULL)) v(x, t)"] {
            let f = fields(sql);
            assert_eq!(f[0], "22023", "{sql}: {f:?}");
            assert!(f[1].starts_with("bitbm25.facet's top must be ") && f[3].ends_with("See bitbm25 error facet-top-invalid."), "{sql}: {f:?}");
        }
        facet_is("SELECT bitbm25.facet(x, -1) FROM (VALUES (1)) v(x) WHERE false", r#"{"buckets": [], "other": 0, "null": 0}"#);
        // another type
        for ty in ["float8", "numeric", "int4range", "float8[]", "jsonb"] {
            let f = fields(&format!("SELECT bitbm25.facet(x) FROM (VALUES (NULL::{ty})) v(x)"));
            assert_eq!(f[0], "0A000", "{ty}: {f:?}");
            assert!(f[3] == "bitbm25.facet counts keyword, integer, bool, date, timestamp, timestamptz and uuid values and arrays of them.  See bitbm25 error facet-type-unsupported.", "{ty}: {f:?}");
        }
    }

    /// The facet computed in the index equals the SQL aggregate over the heap, for every kind,
    /// with keys, a FILTER, `top`, and no match; a negative `top` raises for a group with rows.
    #[pg_test]
    fn facet_in_index_equals_aggregate() {
        fill_ag();
        for (select, tail) in [
            ("cat, bitbm25.facet(k), bitbm25.facet(ta, 3)", "GROUP BY cat"),
            (
                "bitbm25.facet(cat), bitbm25.facet(s), bitbm25.facet(i, 5), bitbm25.facet(b, 2), bitbm25.facet(ok), bitbm25.facet(d, 4), \
                 bitbm25.facet(ts, 3), bitbm25.facet(tz, 3), bitbm25.facet(u, 3), bitbm25.facet(ia), bitbm25.facet(ta, 0), bitbm25.facet(k, NULL), count(*)",
                "",
            ),
            ("ok, bitbm25.facet(cat) FILTER (WHERE i > 0), bitbm25.facet(ia, 1), bitbm25.facet(cat, 2) FILTER (WHERE ia @> '{1}')", "GROUP BY ok"),
            ("i / 100, bitbm25.facet(cat, 1), count(*)", "GROUP BY 1"),
            ("cat, bitbm25.facet(cat)", "GROUP BY cat"),
        ] {
            for where_ in ["body ==> 'a'", "body ==> 'a' AND i > 0", "body ==> 'zzz'"] {
                let (got, want) = both(select, "ag", where_, tail);
                assert_eq!(got, want, "{select} {tail} where {where_}");
            }
        }
        // a negative top: an error for a group with rows (in both), none without
        for (where_, tail) in [("body ==> 'a'", ""), ("body ==> 'a'", "GROUP BY cat"), ("body ==> 'zzz'", ""), ("body ==> 'a' AND i > 10000", "")] {
            let direct = format!("SELECT bitbm25.facet(cat, -2) FROM ag WHERE {where_} {tail}");
            assert!(plan_of(&direct).contains("bitbm25 count"), "{}", plan_of(&direct));
            let fenced = format!("SELECT bitbm25.facet(cat, -2) FROM (SELECT * FROM ag WHERE {where_} OFFSET 0) s {tail}");
            if where_ == "body ==> 'a'" {
                let (got, want) = (fields(&direct), fields(&fenced));
                assert_eq!(got[..2], want[..2], "{where_} {tail}");
                assert!(got[3].ends_with("See bitbm25 error facet-top-invalid."), "{got:?}");
            } else {
                assert_eq!(rows(&direct), rows(&fenced), "{where_} {tail}");
            }
        }
        // a top that isn't a constant, a type the SQL aggregate refuses: Postgres's aggregate
        for (sql, note) in [
            ("SELECT bitbm25.facet(cat, i) FROM ag WHERE body ==> 'a' AND i = 3", "bitbm25.facet(cat, i) (aggregate not computed in the index)"),
            ("SELECT bitbm25.facet(f) FROM ag WHERE body ==> 'a'", "bitbm25.facet(f) (aggregate not computed in the index)"),
        ] {
            let plan = plan_of(sql);
            assert!(plan.contains(&format!("Aggregate Not Pushed Down: {note}")), "{sql}: {plan}");
        }
    }

    /// Rows of `sql` as text, in its order.
    fn ordered_rows(sql: &str) -> Vec<String> {
        Spi::connect(|c| c.select(&format!("SELECT x::text FROM ({sql}) x"), None, &[]).unwrap().map(|r| r.get::<String>(1).unwrap().unwrap_or_default()).collect())
    }

    /// `OVER ()` aggregates beside an ordered LIMIT: the count node computes them once over every
    /// match while its child, the ordered scan, stops at LIMIT + OFFSET; the rows equal Postgres's
    /// WindowAgg's. Not offered with a partition, without a LIMIT, with a residual or GROUP BY.
    #[pg_test]
    fn facets_beside_top_k() {
        fill_ag();
        // the shape, not the price: on this table of 600 rows the count beside the window scan's
        // top 10 searches again, which prices the pair above a Sort over WindowAgg over every match
        // (48.1 against 32.3) though it runs twice as fast (0.047 against 0.092 ms): an open loss
        Spi::run("SET LOCAL enable_sort = off").unwrap();
        let same_off = |sql: &str| {
            let on = ordered_rows(sql);
            Spi::run("SET LOCAL bitbm25.enable_aggregate_scan = off").unwrap();
            let plan = plan_of(sql);
            assert!(plan.contains("WindowAgg"), "{sql}: {plan}");
            let off = ordered_rows(sql);
            Spi::run("SET LOCAL bitbm25.enable_aggregate_scan = on").unwrap();
            assert_eq!(on, off, "{sql}");
            on
        };
        let sql = "SELECT id, count(*) OVER () AS total, bitbm25.facet(cat) OVER () AS f FROM ag WHERE body ==> 'a' AND i > 0 ORDER BY bitbm25.score(ctid) DESC, id LIMIT 10";
        let plan = plan_of(sql);
        assert!(plan.starts_with("Limit") && plan.contains("Custom Scan (bitbm25 count)") && plan.contains("Custom Scan (bitbm25) on ag") && plan.contains("Limit Hint: 10"), "{plan}");
        assert!(!plan.contains("WindowAgg") && !plan.contains("Sort Key:") && !plan.contains("Incremental Sort"), "{plan}");
        let verbose = Spi::connect(|c| c.select(&format!("EXPLAIN (VERBOSE, COSTS OFF) {sql}"), None, &[]).unwrap().map(|r| r.get::<String>(1).unwrap().unwrap()).collect::<Vec<_>>().join("\n"));
        assert!(verbose.contains("bitbm25.window_value(") && !verbose.contains("WindowAgg"), "{verbose}");
        let got = same_off(sql);
        assert_eq!(got.len(), 10);
        let total = count("SELECT count(*) FROM (SELECT * FROM ag WHERE body ==> 'a' AND i > 0 OFFSET 0) s");
        assert!(got.iter().all(|r| r.contains(&format!(",{total},"))), "{got:?}");
        // more aggregates, an expression over one, OFFSET, a named window, a column order, no match
        for (sql, hint) in [
            ("SELECT id, sum(i) OVER (), avg(n) OVER (), min(cat) OVER (), max(ts) OVER (), count(*) FILTER (WHERE ok) OVER (), count(*) OVER () + 1, bitbm25.facet(ia, 2) OVER () FROM ag WHERE body ==> 'a' ORDER BY id LIMIT 7", 7),
            ("SELECT id, count(i) OVER w, bitbm25.facet(k, 2) OVER w, bool_or(ok) OVER w FROM ag WHERE body ==> 'b' WINDOW w AS () ORDER BY bitbm25.score(ctid) DESC, id LIMIT 5 OFFSET 3", 8),
            ("SELECT id, count(*) OVER (), bitbm25.facet(cat) OVER () FROM ag WHERE body ==> 'a' AND i > 100000 ORDER BY bitbm25.score(ctid) DESC, id LIMIT 5", 5),
            // count(*) alone: the node's count mode
            ("SELECT id, count(*) OVER () FROM ag WHERE body ==> 'b' ORDER BY id LIMIT 4", 4),
        ] {
            let plan = plan_of(sql);
            assert!(plan.contains("Custom Scan (bitbm25 count)") && plan.contains(&format!("Limit Hint: {hint}")) && !plan.contains("WindowAgg"), "{sql}: {plan}");
            same_off(sql);
        }
        // not offered: WindowAgg stays
        for sql in [
            "SELECT id, count(*) OVER (PARTITION BY cat) FROM ag WHERE body ==> 'a' ORDER BY bitbm25.score(ctid) DESC, id LIMIT 10",
            "SELECT id, count(*) OVER () FROM ag WHERE body ==> 'a' ORDER BY bitbm25.score(ctid) DESC, id",
            "SELECT id, count(*) OVER () FROM ag WHERE body ==> 'a' AND lower(k) = 'v1' ORDER BY bitbm25.score(ctid) DESC, id LIMIT 10",
            "SELECT cat, count(*) OVER () FROM ag WHERE body ==> 'a' GROUP BY cat ORDER BY cat LIMIT 3",
            "SELECT id, count(*) OVER (ORDER BY id) FROM ag WHERE body ==> 'a' ORDER BY id LIMIT 10",
            "SELECT id, array_agg(id) OVER () FROM ag WHERE body ==> 'a' ORDER BY id LIMIT 3",
            "SELECT id, count(*) OVER () FROM ag WHERE body ==> 'a' ORDER BY id FETCH FIRST 3 ROWS WITH TIES",
        ] {
            let plan = plan_of(sql);
            assert!(plan.contains("WindowAgg"), "{sql}: {plan}");
            let on = ordered_rows(sql);
            Spi::run("SET LOCAL bitbm25.enable_aggregate_scan = off").unwrap();
            let off = ordered_rows(sql);
            Spi::run("SET LOCAL bitbm25.enable_aggregate_scan = on").unwrap();
            assert_eq!(on, off, "{sql}");
        }
    }

    /// With the setting off every aggregate and facet runs in Postgres, and EXPLAIN says why.
    #[pg_test]
    fn enable_aggregate_scan_off() {
        fill_ag();
        assert_eq!(Spi::get_one::<String>("SHOW bitbm25.enable_aggregate_scan").unwrap().unwrap(), "on");
        Spi::run("SET LOCAL bitbm25.enable_aggregate_scan = off").unwrap();
        for sql in [
            "SELECT cat, count(*), sum(i) FROM ag WHERE body ==> 'a' GROUP BY cat",
            "SELECT count(*) FROM ag WHERE body ==> 'a'",
            "SELECT bitbm25.facet(cat) FROM ag WHERE body ==> 'a' AND i > 0",
        ] {
            let plan = plan_of(sql);
            assert!(plan.contains("Aggregate") && plan.contains("Custom Scan (bitbm25)") && !plan.contains("bitbm25 count"), "{sql}: {plan}");
            assert!(plan.contains("Aggregate Not Pushed Down: bitbm25.enable_aggregate_scan is off"), "{sql}: {plan}");
            let off = rows(sql);
            Spi::run("SET LOCAL bitbm25.enable_aggregate_scan = on").unwrap();
            assert!(plan_of(sql).contains("bitbm25 count"), "{sql}");
            assert_eq!(rows(sql), off, "{sql}");
            Spi::run("SET LOCAL bitbm25.enable_aggregate_scan = off").unwrap();
        }
    }

    /// avg(float8) raises 22003 where Postgres's transition (`float8_accum`) does: 1e200 and
    /// -1e200 average to 0, but their running Σ(x−x̄)² passes f64::MAX; 1e150 and -1e150 don't
    /// (cleanup-1 item 7).
    #[pg_test]
    fn float_avg_overflow_as_postgres() {
        Spi::run("CREATE TABLE fa (body text, v float8); INSERT INTO fa VALUES ('x', 1e200), ('x', -1e200), ('y', 1e150), ('y', -1e150); CREATE INDEX ON fa USING bitbm25 (body, v)").unwrap();
        for agg in ["avg(v)", "avg(DISTINCT v)"] {
            let sql = format!("SELECT {agg} FROM fa WHERE body ==> 'x'");
            assert!(plan_of(&sql).contains("bitbm25 count"), "{sql}");
            let on = fields(&sql);
            Spi::run("SET LOCAL bitbm25.enable_aggregate_scan = off").unwrap();
            let off = fields(&sql);
            Spi::run("SET LOCAL bitbm25.enable_aggregate_scan = on").unwrap();
            assert_eq!(off[..2], ["22003", "value out of range: overflow"], "{sql}");
            assert_eq!(on[..2], off[..2], "{sql}");
            let sql = format!("SELECT {agg}::text FROM fa WHERE body ==> 'y'");
            assert_eq!(Spi::get_one::<String>(&sql).unwrap().as_deref(), Some("0"), "{sql}");
        }
        // a float sum past f64::MAX from finite inputs overflows in every order (float8pl)
        Spi::run("INSERT INTO fa VALUES ('z', 1e308), ('z', 1e308)").unwrap();
        let sql = "SELECT sum(v) FROM fa WHERE body ==> 'z'";
        assert!(plan_of(sql).contains("bitbm25 count"), "{sql}");
        assert_eq!(fields(sql)[..2], ["22003", "value out of range: overflow"], "{sql}");
    }

    /// The sum and the average of one float are the float, as Postgres's are, from the least to the largest:
    /// without GROUP BY and by a key. So is what is left where larger ones cancel.
    #[pg_test]
    fn sums_of_one_float_at_every_magnitude() {
        Spi::run(
            "CREATE TABLE fm (id int, body text, f float8);
             INSERT INTO fm SELECT g, 'every w' || (g + 323), ((CASE g % 2 WHEN 0 THEN '1.7e' ELSE '-1.7e' END) || g)::float8 FROM generate_series(-323, 308, 3) g;
             INSERT INTO fm VALUES (400, 'last', 1e300), (400, 'last', -1e300), (400, 'last', 1e-300);
             CREATE INDEX fm_idx ON fm USING bitbm25 (body, id, f); ANALYZE fm",
        )
        .unwrap();
        for w in (0..=631).step_by(3) {
            let (got, want) = both("sum(f), avg(f)", "fm", &format!("body ==> 'w{w}'"), "");
            assert_eq!(got, want, "1.7e{}", w - 323);
        }
        for (select, word, tail) in [("id, sum(f), avg(f)", "every", "GROUP BY id"), ("sum(f)", "last", ""), ("id, sum(f)", "last", "GROUP BY id")] {
            let (got, want) = both(select, "fm", &format!("body ==> '{word}'"), tail);
            assert_eq!(got, want, "{select} of {word}");
        }
    }

    // ---- review fixes ----

    /// `coalesce` over a numeric array key (C1): a constant whose elements are at the column's
    /// scale is pushed; one written at another scale stays with Postgres, which shows it as
    /// written (the CoalesceExpr has no typmod).
    #[pg_test]
    fn coalesce_numeric_array_constant() {
        fill_ar();
        for (c, pushed) in [("'{1.5}'", false), ("'{1.50}'", true), ("'{NaN,NULL,-2.00}'", true), ("'{2.25,1}'", false)] {
            let select = format!("coalesce(na, {c}), count(*)");
            let direct = format!("SELECT {select} FROM ar WHERE body ==> 'x' GROUP BY 1");
            let want = rows(&format!("SELECT {select} FROM (SELECT * FROM ar WHERE body ==> 'x' OFFSET 0) s GROUP BY 1"));
            assert_eq!(rows(&direct), want, "{c}");
            let plan = plan_of(&direct);
            assert_eq!(plan.contains("bitbm25 count"), pushed, "{c}: {plan}");
            assert!(pushed || plan.contains("(GROUP BY key not computed in the index)"), "{c}: {plan}");
        }
    }

    /// The state estimate counts what the engine charges beside the groups (I1): 24 bytes a row
    /// on pages not all-visible, so an unvacuumed table's aggregate stays with Postgres under a
    /// small work_mem rather than passing the run's budget (pushed once VACUUM has made the pages
    /// all-visible: t/008_count.pl); a small one is still pushed.
    #[pg_test]
    fn estimate_counts_visibility() {
        Spi::run(
            "CREATE TABLE ev (id int, body text, cat text COLLATE \"C\"); INSERT INTO ev SELECT g, 'x', 'c' || (g % 5) FROM generate_series(1, 50000) g;
             CREATE INDEX ev_idx ON ev USING bitbm25 (body, id, cat bitbm25_keyword_ops); ANALYZE ev;
             CREATE TABLE es (LIKE ev); INSERT INTO es SELECT * FROM ev WHERE id <= 1000;
             CREATE INDEX es_idx ON es USING bitbm25 (body, id, cat bitbm25_keyword_ops); ANALYZE es;
             SET LOCAL work_mem = '64kB'",
        )
        .unwrap();
        let sql = "SELECT cat, count(*), sum(id) FROM ev WHERE body ==> 'x' GROUP BY cat";
        assert_eq!(rows(sql), rows("SELECT cat, count(*), sum(id) FROM (SELECT * FROM ev WHERE body ==> 'x' OFFSET 0) s GROUP BY cat"));
        let plan = plan_of(sql);
        assert!(plan.contains("Aggregate Not Pushed Down: estimated state of ") && !plan.contains("bitbm25 count"), "{plan}");
        let (got, want) = both("cat, count(*), sum(id)", "es", "body ==> 'x'", "GROUP BY cat");
        assert_eq!(got, want);
    }

    /// Groups that the engine holds in words are taken for what it says that they need: 10,000 by an
    /// integer or a text fit a work_mem where the estimate for any aggregate said that they don't, which
    /// is still the one for those that words don't hold.
    #[pg_test]
    fn estimate_knows_groups_in_words() {
        Spi::run(
            "CREATE TABLE ew (id int, body text, k int, t text COLLATE \"C\", v int); INSERT INTO ew SELECT g, 'x', g, 'key ' || g, g % 7 FROM generate_series(1, 10000) g;
             CREATE INDEX ew_idx ON ew USING bitbm25 (body, id, k, t bitbm25_keyword_ops, v); ANALYZE ew",
        )
        .unwrap();
        for (work_mem, key, aggs) in [("1MB", "k", "count(*)"), ("2MB", "t", "count(*), sum(v)")] {
            Spi::run(&format!("SET LOCAL work_mem = '{work_mem}'")).unwrap();
            let (got, want) = both(&format!("{key}, {aggs}"), "ew", "body ==> 'x'", &format!("GROUP BY {key}"));
            assert_eq!(got, want, "{aggs} by {key}");
            let plan = plan_of(&format!("SELECT {key}, {aggs}, count(DISTINCT v) FROM ew WHERE body ==> 'x' GROUP BY {key}"));
            assert!(plan.contains("Aggregate Not Pushed Down: estimated state of ") && !plan.contains("bitbm25 count"), "{plan}");
        }
    }

    /// No aggregate leaves the index for what the engine says that its groups take: where that is more than
    /// the estimate for any aggregate, which fits work_mem here, the lesser counts. Just past a doubling
    /// of the groups, many names or float sums take more. (The pages are said to be all visible, as after
    /// a VACUUM.)
    #[pg_test]
    fn estimate_takes_no_plan_away() {
        let text = |g: &str| format!("'k' || lpad({g}::text, 8, '0')");
        let texts = |n: usize| (1..=n).map(|i| format!("t{i}")).collect::<Vec<_>>().join(", ");
        let floats = (1..=6).map(|i| format!("avg(f{i})")).collect::<Vec<_>>().join(", ");
        let mut left = Vec::new();
        for (groups, key, aggs) in [(19_200, texts(3), "count(*)"), (30_300, texts(2), ""), (16_800, texts(2), "count(*), sum(v)"), (12_800, texts(8), "count(*)"), (8_430, "k".to_string(), &floats)] {
            let columns = |of: &dyn Fn(usize) -> String, n| (1..=n).map(of).collect::<Vec<_>>().join(", ");
            Spi::run(&format!(
                "DROP TABLE IF EXISTS ep; CREATE TABLE ep (body text, k int, v int, {}, {});
                 INSERT INTO ep SELECT 'x', g, g % 7, {}, {} FROM generate_series(1, {groups}) g;
                 CREATE INDEX ep_idx ON ep USING bitbm25 (body, k, v, {}, {}); ANALYZE ep;
                 UPDATE pg_class SET relallvisible = relpages WHERE oid = 'ep'::regclass; SET LOCAL work_mem = '4MB'",
                columns(&|i| format!("t{i} text COLLATE \"C\""), 8),
                columns(&|i| format!("f{i} float8"), 6),
                columns(&|_| text("g"), 8),
                columns(&|i| format!("g / {i}.0"), 6),
                columns(&|i| format!("t{i} bitbm25_keyword_ops"), 8),
                columns(&|i| format!("f{i}"), 6),
            ))
            .unwrap();
            let select = if aggs.is_empty() { key.clone() } else { format!("{key}, {aggs}") };
            let sql = format!("SELECT {select} FROM ep WHERE body ==> 'x' GROUP BY {key}");
            let plan = plan_of(&sql);
            if !plan.contains("bitbm25 count") {
                left.push(format!("{groups} groups of {aggs} by {key}: {plan}"));
            } else {
                assert_eq!(Spi::get_one::<i64>(&format!("SELECT count(*) FROM ({sql}) s")).unwrap(), Some(groups));
            }
        }
        assert!(left.is_empty(), "{}", left.join("\n"));
    }

    /// Without statistics estimate_num_groups guesses (200 groups): the memory check takes the
    /// input rows for the groups instead (I2), so 100,000 distinct ids stay with Postgres (whose
    /// HashAggregate spills) rather than passing the run's budget; a small table never analyzed is
    /// still pushed.
    #[pg_test]
    fn no_statistics_groups() {
        Spi::run(
            "CREATE TABLE ns (id int, body text); INSERT INTO ns SELECT g, 'x' FROM generate_series(1, 100000) g;
             CREATE INDEX ns_idx ON ns USING bitbm25 (body, id);
             CREATE TABLE nt (id int, body text); INSERT INTO nt SELECT g, 'x' FROM generate_series(1, 100) g;
             CREATE INDEX nt_idx ON nt USING bitbm25 (body, id);
             SET LOCAL work_mem = '4MB'",
        )
        .unwrap();
        let sql = "SELECT id, count(*) FROM ns WHERE body ==> 'x' GROUP BY id";
        assert_eq!(rows(sql), rows("SELECT id, count(*) FROM (SELECT * FROM ns WHERE body ==> 'x' OFFSET 0) s GROUP BY id"));
        let plan = plan_of(sql);
        assert!(plan.contains("Aggregate Not Pushed Down: estimated state of ") && !plan.contains("bitbm25 count"), "{plan}");
        let (got, want) = both("id, count(*)", "nt", "body ==> 'x'", "GROUP BY id");
        assert_eq!(got, want);
    }

    /// The percentile probe reads the server read-only (I3): it assigns no transaction id, so it
    /// runs on a standby (t/020_replica.pl) and in parallel mode. (A pg_test's backend is new: the
    /// probe runs here.)
    #[pg_test]
    fn percentile_probe_assigns_no_xid() {
        let xid = || Spi::connect(|c| c.select("SELECT pg_current_xact_id_if_assigned()::text", None, &[]).unwrap().first().get_one::<String>().unwrap());
        assert_eq!(xid(), None);
        crate::scan::agg::round_percentiles_as_server();
        assert_eq!(xid(), None, "the probe assigned a transaction id");
    }

    /// Each output row is finalized in the scan's per-tuple memory (I4): a cursor over 51,000
    /// groups, each with moments' results and a facet, keeps its executor's memory flat.
    #[pg_test]
    fn finalization_memory_is_per_row() {
        Spi::run(
            "CREATE TABLE pm (id int, body text, i int, cat text COLLATE \"C\");
             INSERT INTO pm SELECT g, 'x', g % 100, 'c' || (g % 7) FROM generate_series(1, 51000) g;
             CREATE INDEX pm_idx ON pm USING bitbm25 (body, id, i, cat bitbm25_keyword_ops); ANALYZE pm;
             SET LOCAL work_mem = '64MB'; SET LOCAL cursor_tuple_fraction = 1",
        )
        .unwrap();
        let sql = "SELECT id, stddev(i), var_pop(i), bitbm25.facet(cat) FROM pm WHERE body ==> 'x' GROUP BY id";
        // (one statement a call: the cursor registers the snapshot SPI would advance between them)
        Spi::run(&format!("DECLARE pc CURSOR FOR {sql}")).unwrap();
        Spi::run("FETCH 1000 FROM pc").unwrap();
        // SAFETY: the open cursor's portal, its plan and its executor state.
        let query = || unsafe { *(*pg_sys::GetPortalByName(c"pc".as_ptr())).queryDesc };
        // SAFETY: as above.
        assert_eq!(unsafe { (*(*query().plannedstmt).planTree).type_ }, pg_sys::NodeTag::T_CustomScan, "the cursor runs the aggregate scan");
        // SAFETY: as above.
        let held = || unsafe { pg_sys::MemoryContextMemAllocated((*query().estate).es_query_cxt, true) };
        let before = held();
        Spi::run("MOVE 50000 IN pc").unwrap();
        let grown = held().saturating_sub(before);
        assert!(grown < 2 << 20, "the executor's memory grew by {grown} bytes over 50,000 rows");
        assert_eq!(Spi::connect(|c| c.select("FETCH 10 FROM pc", None, &[]).unwrap().len()), 0, "every row was read");
    }

    /// The window node scanned again (test gap): correlated subqueries whose ==> takes the outer
    /// row's word, run per outer row, equal to WindowAgg's; and a grouped one, equal to Aggregate's.
    #[pg_test]
    fn window_rescanned_per_outer_row() {
        fill_ag();
        // the shape, not the price: under a correlated parameter the estimate is the default
        // selectivity's three rows, which a Sort over WindowAgg reads for less than the count's
        // search beside the window scan's; the count node runs 3-5x faster (0.12 and 0.19 against
        // 0.37 and 0.94 ms for these four outer rows): an open loss
        Spi::run("SET LOCAL enable_sort = off").unwrap();
        for sql in [
            "SELECT w, (SELECT count(*) OVER () FROM ag WHERE body ==> w ORDER BY bitbm25.score(ctid) DESC, id LIMIT 1) FROM (VALUES ('a'), ('b'), ('zzz'), ('a')) v(w)",
            "SELECT w, (SELECT (count(*) OVER ())::text || bitbm25.facet(cat, 2) OVER () FROM ag WHERE body ==> w ORDER BY bitbm25.score(ctid) DESC, id LIMIT 1) FROM (VALUES ('a'), ('b'), ('zzz'), ('a')) v(w)",
        ] {
            let plan = plan_of(sql);
            assert!(plan.contains("bitbm25 count") && !plan.contains("WindowAgg"), "{sql}: {plan}");
            let on = ordered_rows(sql);
            Spi::run("SET LOCAL bitbm25.enable_aggregate_scan = off").unwrap();
            assert!(plan_of(sql).contains("WindowAgg"), "{sql}");
            let off = ordered_rows(sql);
            Spi::run("SET LOCAL bitbm25.enable_aggregate_scan = on").unwrap();
            assert_eq!(on, off, "{sql}");
            assert_eq!(on.len(), 4, "{on:?}");
        }
        // a grouped aggregate per outer row: each run's memory is reset at the next rescan, the
        // moments' calls are the scan's
        let sql = "SELECT w, (SELECT max(cat) || ' ' || sum(i) || ' ' || stddev(i) FROM ag WHERE body ==> w) FROM (VALUES ('a'), ('b'), ('zzz'), ('a')) v(w)";
        assert!(plan_of(sql).contains("bitbm25 count"), "{}", plan_of(sql));
        let on = ordered_rows(sql);
        Spi::run("SET LOCAL bitbm25.enable_aggregate_scan = off").unwrap();
        assert_eq!(on, ordered_rows(sql));
        Spi::run("SET LOCAL bitbm25.enable_aggregate_scan = on").unwrap();
    }

    /// A negative facet top raises only for a group that aggregated a row (test gap): over `id`,
    /// which has no NULL, a FILTER that passes no row of any group raises nothing; one that passes
    /// one group's rows raises Postgres's error.
    #[pg_test]
    fn negative_facet_top_only_for_groups_with_rows() {
        fill_ag();
        for (filter, raises) in [("id < 0", false), ("cat = 'k2'", true)] {
            let select = format!("cat, bitbm25.facet(id, -1) FILTER (WHERE {filter})");
            let direct = format!("SELECT {select} FROM ag WHERE body ==> 'a' GROUP BY cat");
            assert!(plan_of(&direct).contains("bitbm25 count"), "{}", plan_of(&direct));
            let fenced = format!("SELECT {select} FROM (SELECT * FROM ag WHERE body ==> 'a' OFFSET 0) s GROUP BY cat");
            if raises {
                let (got, want) = (fields(&direct), fields(&fenced));
                assert_eq!(got[..2], want[..2], "{filter}");
                assert!(got[3].ends_with("See bitbm25 error facet-top-invalid."), "{got:?}");
            } else {
                assert_eq!(rows(&direct), rows(&fenced), "{filter}");
            }
        }
    }

    // ---- Task 17: numerics of any precision ----

    // i128's bounds and the values just past them (A5 minor 8)
    const I128_MAX: &str = "170141183460469231731687303715884105727";
    const P127: &str = "170141183460469231731687303715884105728";
    const I128_MIN: &str = "-170141183460469231731687303715884105728";
    const M127: &str = "-170141183460469231731687303715884105729";

    fn thousand_digits() -> String {
        "1234567890".repeat(100)
    }

    /// Table `wv`: an unconstrained numeric `un` in groups `g` (running scales; values equal at
    /// several display scales; i128's bounds either side; 1e400, 1e-400, a 1,000-digit value; NaN,
    /// ±Infinity, NULL), numeric(60,5) `w` and numeric(50,-5) `wn` either side of i128 at their
    /// scales, numeric[] `ua` and numrange `nr` with wide values. The rows before the index (the
    /// build, groups 1 to 9) come again after it (the pending list, groups 11 to 19).
    fn fill_wv() {
        let un = [
            (1, "1.5"), (1, "2.25"), (1, "3"),
            (2, "1.0"), (2, "1.00"), (2, "1"), (2, "ONE39"), (2, "2"),
            (3, "I128_MAX"), (3, "P127"), (3, "I128_MIN"), (3, "M127"),
            (4, "1e400"), (4, "1e-400"), (4, "-1e-400"), (4, "THOUSAND"), (4, "0.5"),
            (5, "NaN"), (5, "Infinity"), (5, "1.5"),
            (6, "Infinity"), (6, "2.5"),
            (7, "-Infinity"), (7, "-Infinity"),
            (8, "NULL"), (8, "NULL"),
            (9, "12345678901234567890123456789012345678901234567890.123"), (9, "-0.000"), (9, "0"), (9, "7.77"),
        ];
        let w = ["NULL", "1.5", "-2.25", "NaN", "0", "1701411834604692317316873037158841.05727", "1701411834604692317316873037158841.05728",
                 "-1701411834604692317316873037158841.05728", "-1701411834604692317316873037158841.05729", "1234567890123456789012345678901234567890123456789012345.12345", "1.50000"];
        let wn = ["NULL", "100000", "-1200000", "NaN", "0", "17014118346046923173168730371588410572700000", "17014118346046923173168730371588410572800000",
                  "-17014118346046923173168730371588410572800000", "-17014118346046923173168730371588410572900000", "12345678901234567890123456789012345678901234500000"];
        let ua = ["NULL", "{}", "{NULL}", "{1.0,2}", "{1.00,NaN}", "{P127}", "{M127,1.5}", "{1e400,Infinity}", "{-Infinity,0.000}", "{I128_MAX}"];
        let nr = ["NULL", "empty", "[1.0,2)", "[1.00,2.0)", "[I128_MAX,P127)", "[M127,I128_MIN]", "[1e-400,1)", "(1e400,)", "[NaN,NaN]", "(,1e400]", "[1.5,1e40)", "[0,THOUSAND)"];
        let (thousand, one39) = (thousand_digits(), format!("1.{}", "0".repeat(39)));
        let lit = |s: &str| match s {
            "NULL" => "NULL".to_string(),
            s => pgrx::spi::quote_literal(&s.replace("I128_MAX", I128_MAX).replace("I128_MIN", I128_MIN).replace("P127", P127).replace("M127", M127).replace("THOUSAND", &thousand).replace("ONE39", &one39)),
        };
        let values = |id: i32, g: i32| -> String {
            let at = |l: &[&str], i: usize| lit(l[i % l.len()]);
            un.iter().enumerate().map(|(i, (gi, v))| format!("({}, 'x', {}, {}, {}, {}, {}, {})", id + i as i32, g + gi, lit(v), at(&w, i), at(&wn, i), at(&ua, i), at(&nr, i))).collect::<Vec<_>>().join(", ")
        };
        Spi::run(&format!(
            "CREATE TABLE wv (id int, body text, g int, un numeric, w numeric(60,5), wn numeric(50,-5), ua numeric[], nr numrange);
             INSERT INTO wv VALUES {};
             CREATE INDEX wv_idx ON wv USING bitbm25 (body, id, g, un, w, wn, ua, nr);
             INSERT INTO wv VALUES {}",
            values(1, 0),
            values(101, 10)
        ))
        .unwrap();
    }

    /// Each value converts to its column's kind, narrow wherever an i128 holds its digits at its
    /// scale, shows Postgres's own text, and survives the pending entry's byte form (`convert`; A5's
    /// B2: a wide value decodes at its column's scale, numeric(50,-5)'s too). Then through the build,
    /// the pending list and a flush, the values the index hands back are the heap's exactly.
    #[pg_test]
    fn wide_numerics_round_trip() {
        let d = setup("body text, un numeric, w numeric(60,5), wn numeric(50,-5), ua numeric[], nr numrange", "body, un, w, wn, ua, nr");
        let (thousand, one39) = (thousand_digits(), format!("1.{}", "0".repeat(39)));
        let (e400, em400) = (format!("1{}", "0".repeat(400)), format!("0.{}1", "0".repeat(399)));
        let w55 = "1234567890123456789012345678901234567890123456789012345.12345";
        let cases: Vec<(usize, &str, &str, bool)> = vec![
            (0, "numeric", I128_MAX, false), (0, "numeric", P127, true), (0, "numeric", I128_MIN, false), (0, "numeric", M127, true),
            (0, "numeric", "1e400", true), (0, "numeric", "-1e-400", false), (0, "numeric", thousand.as_str(), true), (0, "numeric", one39.as_str(), true),
            (0, "numeric", "1.50", false), (0, "numeric", "-0.000", false), (0, "numeric", "NaN", false), (0, "numeric", "-Infinity", false),
            (1, "numeric(60,5)", "1701411834604692317316873037158841.05727", false), (1, "numeric(60,5)", "1701411834604692317316873037158841.05728", true),
            (1, "numeric(60,5)", "-1701411834604692317316873037158841.05728", false), (1, "numeric(60,5)", "-1701411834604692317316873037158841.05729", true),
            (1, "numeric(60,5)", "1.5", false), (1, "numeric(60,5)", "NaN", false), (1, "numeric(60,5)", w55, true),
            (2, "numeric(50,-5)", "17014118346046923173168730371588410572700000", false), (2, "numeric(50,-5)", "17014118346046923173168730371588410572800000", true),
            (2, "numeric(50,-5)", "-17014118346046923173168730371588410572800000", false), (2, "numeric(50,-5)", "-17014118346046923173168730371588410572900000", true),
            (2, "numeric(50,-5)", "1200000", false), (2, "numeric(50,-5)", "12345678901234567890123456789012345678901234500000", true),
        ];
        for (col, ty, v, wide) in cases {
            let value = format!("{}::{ty}", pgrx::spi::quote_literal(v));
            let mut cols = ["NULL::numeric".to_string(), "NULL::numeric(60,5)".into(), "NULL::numeric(50,-5)".into()];
            cols[col] = value.clone();
            let r = convert(&d, &format!("SELECT 'x'::text, {}, NULL::numeric[], NULL::numrange", cols.join(", ")));
            assert_eq!(matches!(r.values[col], Value::WideNumeric(_)), wide, "{value:.60}: {:.80?}", r.values[col]);
            let shown = Spi::get_one::<String>(&format!("SELECT ({value})::text")).unwrap().unwrap();
            assert_eq!(r.values[col].numeric_text().as_deref(), Some(shown.as_str()), "{value:.60}");
        }
        let r = convert(&d, &format!("SELECT 'x'::text, NULL::numeric, NULL::numeric(60,5), NULL::numeric(50,-5), ARRAY['1.0', '{P127}', NULL, '1e400', 'NaN']::numeric[], '[{M127},1e400)'::numrange"));
        let Value::Multi(a) = &r.values[3] else { panic!("{:?}", r.values[3]) };
        assert_eq!(a.iter().map(Value::numeric_text).collect::<Vec<_>>(), [Some("1.0".to_string()), Some(P127.to_string()), None, Some(e400.clone()), Some("NaN".to_string())]);
        assert!(matches!((&a[0], &a[1], &a[3]), (Value::Numeric(_), Value::WideNumeric(_), Value::WideNumeric(_))), "{a:.80?}");
        let Value::Range(b) = &r.values[4] else { panic!("{:?}", r.values[4]) };
        assert_eq!((b.lower.numeric_text(), b.upper.numeric_text()), (Some(M127.into()), Some(e400)));
        let r = convert(&d, &format!("SELECT 'x'::text, NULL::numeric, NULL::numeric(60,5), NULL::numeric(50,-5), NULL::numeric[], numrange('1e-400', '{thousand}')"));
        let Value::Range(b) = &r.values[4] else { panic!("{:?}", r.values[4]) };
        assert_eq!((b.lower.numeric_text(), b.upper.numeric_text()), (Some(em400), Some(thousand)));

        // through the index: the build (rows before it) and the pending list, then a flush
        fill_wv();
        for stage in ["build and pending list", "flushed"] {
            let (got, want) = both("array_agg(un ORDER BY id), array_agg(w ORDER BY id), array_agg(wn ORDER BY id), array_agg(nr ORDER BY id), count(ua)", "wv", "body ==> 'x'", "");
            assert_eq!(got, want, "{stage}");
            let (got, want) = both("ua, count(*)", "wv", "body ==> 'x'", "GROUP BY ua");
            assert_eq!(got, want, "{stage}");
            flush("wv_idx");
        }
        Spi::run("SELECT bitbm25.verify('wv_idx'::regclass)").unwrap();
    }

    /// Filters with narrow and wide constants (and parameters) on every numeric shape, and their
    /// NOTs, equal Postgres's; a constant not at a fixed scale stays residual. Sorts too.
    #[pg_test]
    fn wide_numeric_filters_and_sorts() {
        fill_wv();
        let (thousand, one39) = (thousand_digits(), format!("1.{}", "0".repeat(39)));
        let counted = [
            "un = 1".to_string(), "un = 1.00".into(), "un <> 1.0".into(), format!("un > {I128_MAX}"), format!("un >= {P127}"), format!("un < {I128_MIN}"), format!("un <= {M127}"),
            "un = 1e400".into(), "un > 1e-400".into(), "un < 1e-400".into(), "un = -1e-400".into(), "un > 'Infinity'".into(),
            "un = 'NaN'".into(), "un BETWEEN 1 AND 1e400".into(), format!("un > {thousand}"), format!("un >= {thousand}"), format!("un = {one39}"), "un = (SELECT 1e400)".into(),
            "un < (SELECT -1e-400)".into(), "un > 12345678901234567890123456789012345678901234567890.1229".into(), "un IS NULL".into(),
            "w = 1.5".into(), "w > 1701411834604692317316873037158841.05727".into(), "w = 1701411834604692317316873037158841.05728".into(),
            "w < -1701411834604692317316873037158841.05728".into(), "w <= -1701411834604692317316873037158841.05729".into(),
            "w > 1e50".into(), "w < 1e54".into(),
            "wn = 17014118346046923173168730371588410572800000".into(), "wn > 1e43".into(), "wn < -1e43".into(), "wn = 100000".into(), "wn <= 0".into(),
            format!("ua @> '{{{P127}}}'"), "1.0 = ANY(ua)".into(), "1e400 = ANY(ua)".into(), "ua && '{1.00,1e400}'".into(), "ua = '{1.0,2}'".into(), "ua = '{1.00,2.0}'".into(),
            format!("ua <@ '{{1,2,NaN,1.5,{M127}}}'"), "'NaN' = ANY(ua)".into(), format!("{M127} < ALL(ua)"), "1e400 > ALL(ua)".into(),
            "nr @> 1e300".into(), format!("nr @> {I128_MAX}.5"), "nr && '[1e399,1e401)'".into(), format!("lower(nr) > {I128_MAX}"), "upper(nr) <= 1e400".into(),
            "nr = '[1.0,2)'".into(), "nr = '[1.00,2.0)'".into(), "nr << '[1e400,)'".into(), "nr -|- '[2,3)'".into(), "nr <@ '(-1e400,1e400)'".into(),
            "nr >> '[-1e400,-1e399)'".into(), "nr @> 1e-400".into(), "nr @> (SELECT 1e50)".into(), "lower(nr) < (SELECT 1e50)".into(),
        ];
        for p in &counted {
            fenced("wv", p, true);
        }
        // IN lists (their NOT is Postgres's `<> ALL`, which the scan leaves to it, of any kind)
        for p in [format!("un IN (1.0, {P127}, 1e400, 'NaN')"), "w IN (1.5, 1701411834604692317316873037158841.05728, 'NaN')".into(), "wn IN (100000, 17014118346046923173168730371588410572700000)".into()] {
            fenced_where("wv", &p, true);
            fenced_where("wv", &format!("NOT ({p})"), false);
        }
        // not at the column's scale, or a parameter of a fixed-scale column: never the count path
        for p in ["w = 1.000001", "w IN (1.5, 0.000001)", "wn = 123456", "w = (SELECT 1.50000)", "wn = (SELECT 1e43)"] {
            fenced("wv", p, false);
        }
        for (order, col, keys) in [
            ("un, id", "un", "un, id"),
            ("un DESC NULLS LAST, id", "un", "un DESC, id"),
            ("w, id", "w", "w, id"),
            ("wn DESC, id", "wn", "wn DESC, id"),
            ("nr, id", "nr", "nr, id"),
        ] {
            sorted_fenced("wv", order, col, keys);
        }
    }

    /// Every aggregate over numerics of any precision equals Postgres's (`both`). Display scale
    /// among equal unconstrained values is unspecified (A5 minor 4: Postgres's pick depends on row
    /// order, the engine keeps the lowest id's or the first visited), so where such ties can meet
    /// (min, max, the DISTINCT sums, percentile_disc, a group's key) values compare by trim_scale;
    /// fixed-scale columns compare exactly.
    #[pg_test]
    fn wide_numeric_aggregates() {
        fill_wv();
        // a running scale: the largest display scale among the inputs
        let (got, want) = both("sum(un), avg(un)", "wv", "body ==> 'x' AND g = 1", "");
        assert_eq!(got, want);
        assert_eq!(got, ["(6.75,2.2500000000000000)"]);
        let un = "count(un), count(DISTINCT un), sum(un), avg(un), trim_scale(sum(DISTINCT un)), trim_scale(avg(DISTINCT un)), trim_scale(min(un)), trim_scale(max(un)), \
                  stddev(un), stddev_pop(un), variance(un), var_pop(un), trim_scale(percentile_disc(0.5) WITHIN GROUP (ORDER BY un)), array_agg(un ORDER BY id), \
                  count(*) FILTER (WHERE un > 1e300), sum(w) FILTER (WHERE un < 1e-400)";
        let fixed = |c: &str| {
            format!(
                "sum({c}), avg({c}), min({c}), max({c}), count(DISTINCT {c}), sum(DISTINCT {c}), avg(DISTINCT {c}), stddev_samp({c}), var_samp({c}), \
                 percentile_cont(0.5) WITHIN GROUP (ORDER BY {c}), percentile_cont(ARRAY[0, 0.3, 1]) WITHIN GROUP (ORDER BY {c}), \
                 percentile_disc(0.5) WITHIN GROUP (ORDER BY {c}), array_agg({c} ORDER BY id)"
            )
        };
        for (keys, tail) in [("", ""), ("g, ", "GROUP BY g")] {
            for select in [un.to_string(), fixed("w"), fixed("wn")] {
                let (got, want) = both(&format!("{keys}{select}"), "wv", "body ==> 'x'", tail);
                assert_eq!(got, want, "{select} {tail}");
            }
        }
        // percentile_cont where every value casts to float8
        let (got, want) = both("g, percentile_cont(0.5) WITHIN GROUP (ORDER BY un), percentile_cont(ARRAY[0, 0.25, 1]) WITHIN GROUP (ORDER BY un)", "wv", "body ==> 'x' AND g <> 4 AND g <> 14", "GROUP BY g");
        assert_eq!(got, want);
        // grouped by each column (an unconstrained key shows its group's representative: by value)
        for (select, tail) in [
            ("trim_scale(un), count(*), count(w)", "GROUP BY un"),
            ("w, count(*), count(un)", "GROUP BY w"),
            ("wn, count(*), count(un)", "GROUP BY wn"),
            ("trim_scale(lower(nr)), trim_scale(upper(nr)), lower_inc(nr), upper_inc(nr), isempty(nr), count(*)", "GROUP BY nr"),
            ("trim_scale(coalesce(un, 1e400)), count(*)", "GROUP BY coalesce(un, 1e400)"),
            ("coalesce(w, 100000000000000000000000000000000000000000000000000.00000), count(*)", "GROUP BY 1"),
            ("coalesce(wn, 12345678901234567890123456789012345678901234500000), count(*)", "GROUP BY 1"),
        ] {
            let (got, want) = both(select, "wv", "body ==> 'x'", tail);
            assert_eq!(got, want, "{select} {tail}");
        }
        // a value past float8 raises Postgres's own 22003 for percentile_cont's cast (A5's B1),
        // before any fraction check (its fraction is the final function's)
        let thousand = thousand_digits();
        for (value, text) in [("1e400", format!("1{}", "0".repeat(400))), ("1e-400", format!("0.{}1", "0".repeat(399))), (thousand.as_str(), thousand.clone())] {
            for (select, tail) in [
                ("percentile_cont(0.5) WITHIN GROUP (ORDER BY un)", ""),
                ("g, percentile_cont(ARRAY[0.25, 1]) WITHIN GROUP (ORDER BY un)", "GROUP BY g"),
                ("percentile_cont(1.5) WITHIN GROUP (ORDER BY un)", ""),
                ("percentile_cont(NULL) WITHIN GROUP (ORDER BY un)", ""),
                ("percentile_cont(ARRAY[0.5, 2]) WITHIN GROUP (ORDER BY un)", ""),
            ] {
                let direct = format!("SELECT {select} FROM wv WHERE body ==> 'x' AND un = {value} {tail}");
                let plan = plan_of(&direct);
                assert!(plan.contains("bitbm25 count") && !plan.contains("Aggregate"), "{select}: {plan}");
                assert!(aggs_of(&direct).contains("Percentile {"), "{select}: {}", aggs_of(&direct));
                let (pushed, want) = (fields(&direct), fields(&format!("SELECT {select} FROM (SELECT * FROM wv WHERE body ==> 'x' AND un = {value} OFFSET 0) s {tail}")));
                assert_eq!(pushed[..2], want[..2], "{select} over {value:.20}");
                assert_eq!(pushed[..2], ["22003".to_string(), format!("\"{text}\" is out of range for type double precision")], "{select}");
                assert!(pushed[3].ends_with("See bitbm25 error pushed-expression-error."), "{pushed:.300?}");
            }
        }
    }

    /// percentile_cont holds each input as the double it casts to: 2,000 unconstrained values of
    /// 200 digits under work_mem 64kB are pushed and equal Postgres's, where their bytes would pass
    /// the run's budget (the estimate takes 24 bytes a row).
    #[pg_test]
    fn percentile_cont_holds_doubles() {
        Spi::run(
            "CREATE TABLE pc (id int, body text, un numeric); INSERT INTO pc SELECT g, 'x', (g::text || repeat('7', 199))::numeric FROM generate_series(1, 2000) g;
             CREATE INDEX pc_idx ON pc USING bitbm25 (body, un); ANALYZE pc; UPDATE pg_class SET relallvisible = relpages WHERE oid = 'pc'::regclass;
             SET LOCAL work_mem = '64kB'",
        )
        .unwrap();
        let (got, want) = both("percentile_cont(0.5) WITHIN GROUP (ORDER BY un)", "pc", "body ==> 'x'", "");
        assert_eq!(got, want);
    }

    /// Unconstrained numeric and numeric(p > 38, s) columns index, and a numrange bound of any
    /// precision inserts (Task 17 retired numeric-needs-typmod, numeric-too-wide and
    /// numrange-too-wide).
    #[pg_test]
    fn numeric_refusals_gone() {
        Spi::run(&format!(
            "CREATE TABLE nf (id int, body text, un numeric, p numeric(50,2), nr numrange);
             INSERT INTO nf VALUES (1, 'x', 1e400, 123456789012345678901234567890123456789012345678.12, '[123456789012345678901234567890123456789,)');
             CREATE INDEX nf_idx ON nf USING bitbm25 (body, un, p, nr);
             INSERT INTO nf VALUES (2, 'x', 1.5, 1.25, '[1,1{})'), (3, 'x', NULL, NULL, '[123456789012345678901234567890123456789,)')",
            "0".repeat(60)
        ))
        .unwrap();
        assert_eq!(count("SELECT count(*) FROM nf"), 3);
        assert_eq!(ids("SELECT id FROM nf WHERE body ==> 'x' AND nr @> 123456789012345678901234567890123456790"), [1, 2, 3]);
        assert_eq!(ids("SELECT id FROM nf WHERE body ==> 'x' AND (un > 1e399 OR p > 1e40)"), [1]);
    }

    /// A column's new collation builds its index again. Postgres does that, and the check of an index
    /// against its definition counts on it: it compares no collation's OID (`as_built`).
    #[pg_test]
    fn a_new_collation_rebuilds_the_index() {
        Spi::run(
            "CREATE COLLATION own FROM \"C\"; CREATE COLLATION other FROM \"C\";
             CREATE TABLE cl (id int, body text, k text COLLATE own); INSERT INTO cl SELECT g, 'w' || g % 5, 'k' || g % 3 FROM generate_series(1, 300) g;
             CREATE INDEX cl_idx ON cl USING bitbm25 (body, k bitbm25_keyword_ops)",
        )
        .unwrap();
        let file = || Spi::get_one::<pg_sys::Oid>("SELECT pg_relation_filenode('cl_idx')::oid").unwrap().unwrap();
        let count = || Spi::get_one::<i64>("SELECT count(*) FROM cl WHERE body ==> 'w1' AND k = 'k2'").unwrap().unwrap();
        let (was, n) = (file(), count());
        assert_eq!(n, 20);
        Spi::run("ALTER TABLE cl ALTER k TYPE text COLLATE other").unwrap();
        assert_ne!(file(), was, "another file");
        assert_eq!(count(), n);
    }

    /// A covered column made wider keeps its index: Postgres rewrites neither for a longer varchar, more
    /// digits before a numeric's point or a finer timestamp, and the index holds the values themselves.
    /// Another scale is another kind of column, which asks for a REINDEX.
    #[pg_test]
    fn a_wider_column_keeps_its_index() {
        Spi::run(
            "CREATE TABLE wd (id int, body text, v varchar(10), c varchar(10) COLLATE \"C\", n numeric(10,2), ts timestamp(3));
             INSERT INTO wd SELECT g, 'w' || g % 5, 'v' || g % 7, 'v' || g % 7, g + 0.25, '2026-01-01'::timestamp + g * interval '1 day' FROM generate_series(1, 200) g;
             CREATE INDEX wd_idx ON wd USING bitbm25 (body, v bitbm25_keyword_ops, c bitbm25_keyword_ops, n, ts)",
        )
        .unwrap();
        let file = || Spi::get_one::<pg_sys::Oid>("SELECT pg_relation_filenode('wd_idx')::oid").unwrap().unwrap();
        Spi::run(
            "CREATE FUNCTION pg_temp.refusal(sql text) RETURNS text LANGUAGE plpgsql AS $f$
             DECLARE d text;
             BEGIN EXECUTE sql; RETURN 'answered';
             EXCEPTION WHEN object_not_in_prerequisite_state THEN GET STACKED DIAGNOSTICS d = PG_EXCEPTION_DETAIL; RETURN d; END $f$",
        )
        .unwrap();
        let count = |w: &str| Spi::get_one::<i64>(&format!("SELECT count(*) FROM wd WHERE body ==> 'w1' AND {w}")).unwrap().unwrap();
        let was = file();
        for (column, wider, value, found) in [
            ("v", "varchar(20)", "'v2345678901234'", "v = 'v2345678901234'"),
            ("v", "varchar", "'v234567890123456789012'", "v = 'v234567890123456789012'"),
            // (TYPE without a COLLATE takes the type's own, and that builds the index again)
            ("c", "varchar(20) COLLATE \"C\"", "'v2345678901234'", "c > 'v2' AND c < 'v3'"),
            ("n", "numeric(14,2)", "123456789012.75", "n > 1000"),
            ("ts", "timestamp", "'2030-01-01 00:00:00.123456'", "ts > '2030-01-01 00:00:00.123455'"),
        ] {
            let before = count("id > 0");
            Spi::run(&format!("ALTER TABLE wd ALTER {column} TYPE {wider}")).unwrap();
            assert_eq!(file(), was, "{column} {wider}: the index's file is kept");
            assert_eq!(count("id > 0"), before, "{column} {wider}");
            Spi::run(&format!("INSERT INTO wd (id, body, {column}) VALUES (1000, 'w1', {value})")).unwrap();
            assert_eq!(count(found), 1, "{column} {wider}: {found}");
        }
        Spi::run("ALTER TABLE wd ALTER n TYPE numeric").unwrap();
        assert_eq!(file(), was);
        // (a numeric without a scale isn't held as one with two digits)
        let detail = Spi::get_one::<String>("SELECT pg_temp.refusal('SELECT count(*) FROM wd WHERE body ==> ''w1'' AND n > 1000')").unwrap().unwrap();
        assert_eq!(detail, "Index column 4 was built from numeric(10,2); the table's column is numeric now.");
        // a number that the index can't hold as it was built: the row is refused, with what to do
        let detail = Spi::get_one::<String>("SELECT pg_temp.refusal('INSERT INTO wd (id, body, n) VALUES (1001, ''w1'', 1.234)')").unwrap().unwrap();
        assert_eq!(detail, "The index holds this column with 2 digits after the point, as the column's type was when it was built.");
    }

    /// A query that filters and holds no `==>` passes over an index whose column has another type now: its
    /// other plans answer. An option that no filter reads leaves the index to it.
    #[pg_test]
    fn a_filter_passes_over_an_index_of_another_type() {
        Spi::run(
            "CREATE TABLE fo (id int, body text, n numeric(10,2)); INSERT INTO fo SELECT g, 'w' || g % 5, g FROM generate_series(1, 20000) g;
             CREATE INDEX fo_idx ON fo USING bitbm25 (body, n); ANALYZE fo; SET LOCAL enable_seqscan = off",
        )
        .unwrap();
        let sum = "SELECT sum(n)::text FROM fo WHERE n > 19999";
        let answer = || Spi::get_one::<String>(sum).unwrap().unwrap();
        assert!(plan_of(sum).contains("fo_idx"), "{}", plan_of(sum));
        assert_eq!(answer(), "20000.00");
        Spi::run("ALTER INDEX fo_idx SET (k1 = 2)").unwrap();
        assert!(plan_of(sum).contains("fo_idx"), "k1 is nothing to a filter: {}", plan_of(sum));
        Spi::run("ALTER TABLE fo ALTER n TYPE numeric(14,2)").unwrap();
        assert!(plan_of(sum).contains("fo_idx"), "a wider column's values are held as they are: {}", plan_of(sum));
        Spi::run("ALTER TABLE fo ALTER n TYPE numeric; INSERT INTO fo VALUES (0, 'w1', 5000000.5); DELETE FROM fo WHERE id = 20000").unwrap();
        assert_eq!(answer(), "5000000.5", "the digits that were inserted: {}", plan_of(sum));
        assert!(!plan_of(sum).contains("fo_idx"), "{}", plan_of(sum));
        Spi::run("REINDEX INDEX fo_idx").unwrap();
        assert!(plan_of(sum).contains("fo_idx"), "built again: {}", plan_of(sum));
        assert_eq!(answer(), "5000000.5");
    }

    /// The same of an array's numbers: Postgres keeps the index as `numeric(10,2)[]` becomes `numeric[]`.
    #[pg_test]
    fn an_array_without_its_scale_asks_for_a_rebuild() {
        Spi::run(
            "CREATE TABLE fa (id int, body text, n numeric(10,2)[]); INSERT INTO fa SELECT g, 'w' || g % 5, ARRAY[g, g + 0.5] FROM generate_series(1, 20000) g;
             CREATE INDEX fa_idx ON fa USING bitbm25 (body, n); ANALYZE fa; SET LOCAL enable_seqscan = off;
             CREATE FUNCTION pg_temp.refused(sql text) RETURNS text LANGUAGE plpgsql AS $f$
             DECLARE d text;
             BEGIN EXECUTE sql; RETURN 'answered';
             EXCEPTION WHEN object_not_in_prerequisite_state THEN GET STACKED DIAGNOSTICS d = PG_EXCEPTION_DETAIL; RETURN d; END $f$",
        )
        .unwrap();
        let file = || Spi::get_one::<pg_sys::Oid>("SELECT pg_relation_filenode('fa_idx')::oid").unwrap().unwrap();
        let refused = |sql: &str| Spi::get_one::<String>(&format!("SELECT pg_temp.refused($q${sql}$q$)")).unwrap().unwrap();
        let (filter, matched) = ("SELECT string_agg(id::text, ',') FROM fa WHERE n @> '{7.5}'", "SELECT count(*) FROM fa WHERE body ==> 'w2' AND n @> '{7.5}'");
        let ids = || Spi::get_one::<String>(filter).unwrap().unwrap();
        assert!(plan_of(filter).contains("fa_idx"), "{}", plan_of(filter));
        assert_eq!((ids().as_str(), refused(matched).as_str()), ("7", "answered"));
        let was = file();
        Spi::run("ALTER TABLE fa ALTER n TYPE numeric[]").unwrap();
        assert_eq!(file(), was, "the index as it was");
        assert!(!plan_of(filter).contains("fa_idx"), "{}", plan_of(filter));
        assert_eq!(ids(), "7");
        assert_eq!(refused(matched), "Index column 2 was built from numeric(10,2)[]; the table's column is numeric[] now.");
        assert_eq!(refused("INSERT INTO fa VALUES (0, 'w1', '{1.234}')"), "The index holds this column with 2 digits after the point, as the column's type was when it was built.");
        Spi::run("REINDEX INDEX fa_idx; INSERT INTO fa VALUES (0, 'w2', '{7.5, 1.234}')").unwrap();
        assert!(plan_of(filter).contains("fa_idx"), "built again: {}", plan_of(filter));
        assert_eq!(refused(matched), "answered");
        assert_eq!(Spi::get_one::<i64>(matched).unwrap(), Some(2));
    }
}
