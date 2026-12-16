//! Tests of rows as engine values (plan Task 4): each covered type converted from a real row's
//! Datums, then through the pending list's byte form and back.

#[pgrx::pg_schema]
mod tests {
    use bitbm25::{Decimal, Value};
    use pgrx::prelude::*;
    use pgrx::PgRelation;

    use crate::descriptor::{read_descriptor, Descriptor, JsonKind};
    use crate::row::OwnedRow;

    /// An empty table with these columns, a bitbm25 index over all of them (the descriptor alone
    /// is read: no row goes through the index), and the descriptor.
    fn setup(cols: &str, index_cols: &str) -> Descriptor {
        Spi::run(&format!("SELECT bitbm25.test_allow_any_shape(true); CREATE TABLE d ({cols}); CREATE INDEX d_idx ON d USING bitbm25 ({index_cols})")).unwrap();
        let rel = unsafe { PgRelation::open_with_name("d_idx").unwrap() };
        (*read_descriptor(&rel, &crate::page::meta::read_meta(&rel))).clone()
    }

    /// The row `select` returns (one column per index column), converted under `desc`, checked to
    /// survive the byte form unchanged.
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
            assert_eq!(back.impure, row.impure);
            assert_eq!(format!("{:?}", back.values), format!("{:?}", row.values), "values survive the byte form (NaN compared by its bits)");
            row
        })
    }

    #[pg_test]
    fn floats_nan_negzero() {
        let d = setup("a float8, b float8, c float4", "a, b, c");
        let r = convert(&d, "SELECT 'NaN'::float8, '-0'::float8, 'Infinity'::float4");
        let Value::Float(nan) = r.values[0] else { panic!() };
        assert!(nan.is_nan() && nan.to_bits() == f64::NAN.to_bits(), "one NaN");
        let Value::Float(z) = r.values[1] else { panic!() };
        assert!(z == 0.0 && z.is_sign_negative(), "-0.0 kept");
        assert_eq!(r.values[2], Value::Float(f64::INFINITY));
    }

    #[pg_test]
    fn numeric_scales() {
        let d = setup("a numeric(1,-100), b numeric(2,5), c numeric(10,2), e numeric(10,2), f numeric(10,2)", "a, b, c, e, f");
        let r = convert(&d, "SELECT 1e100::numeric(1,-100), 0.00012::numeric(2,5), 'NaN'::numeric(10,2), 0::numeric(10,2), -12.3::numeric(10,2)");
        assert_eq!(r.values[0], Value::Numeric(Decimal::Finite { digits: 1, scale: -100 }));
        assert_eq!(r.values[1], Value::Numeric(Decimal::Finite { digits: 12, scale: 5 }));
        assert_eq!(r.values[2], Value::Numeric(Decimal::NaN));
        // (a constrained numeric holds no infinity: Postgres refuses it, so covered columns never do)
        assert_eq!(r.values[3], Value::Numeric(Decimal::Finite { digits: 0, scale: 2 }));
        assert_eq!(r.values[4], Value::Numeric(Decimal::Finite { digits: -1230, scale: 2 }));
    }

    #[pg_test]
    fn dates_and_times_infinite() {
        let d = setup("a date, b timestamptz, c timestamptz, e timestamp", "a, b, c, e");
        let r = convert(&d, "SELECT 'infinity'::date, '-infinity'::timestamptz, '2000-01-01 00:00:01+00'::timestamptz, '2000-01-02'::timestamp");
        assert_eq!(r.values[0], Value::Date(i32::MAX));
        assert_eq!(r.values[1], Value::Time(i64::MIN));
        assert_eq!(r.values[2], Value::Time(1_000_000));
        assert_eq!(r.values[3], Value::Time(86_400_000_000));
    }

    #[pg_test]
    fn ranges_and_arrays() {
        let d = setup("a int4range, b int8range, c int4[], t text[], k text[]", "a, b, c, t, k bitbm25_keyword_ops");
        let r = convert(&d, "SELECT 'empty'::int4range, '(,5]'::int8range, '{1,NULL,3}'::int4[], '{a,NULL,b}'::text[], '{x,y}'::text[]");
        let Value::Range(e) = &r.values[0] else { panic!("{:?}", r.values[0]) };
        assert!(e.flags.empty);
        let Value::Range(h) = &r.values[1] else { panic!() };
        assert!(h.flags.lower_inf && !h.flags.upper_inf && h.lower == Value::Null);
        // int8range canonicalizes (,5] to (,6)
        assert_eq!((h.upper.clone(), h.flags.upper_inc), (Value::Int(6), false));
        assert_eq!(r.values[2], Value::Multi(vec![Value::Int(1), Value::Null, Value::Int(3)].into()));
        let t = r.texts[0].as_ref().unwrap();
        assert!(t.many);
        assert_eq!(t.items, vec!["a", "b"]);
        assert_eq!(r.values[3], Value::Multi(vec![Value::Keyword(b"x".to_vec().into()), Value::Keyword(b"y".to_vec().into())].into()));
    }

    #[pg_test]
    fn scalars_and_keyword() {
        let d = setup("a int2, b int8, c bool, u uuid, k varchar(10), body text", "a, b, c, u, k bitbm25_keyword_ops, body");
        let r = convert(&d, "SELECT -3::int2, 9000000000::int8, true, 'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11'::uuid, 'Kw', 'hello world'");
        assert_eq!(r.values[0], Value::Int(-3));
        assert_eq!(r.values[1], Value::Int(9_000_000_000));
        assert_eq!(r.values[2], Value::Bool(true));
        let Value::Uuid(u) = r.values[3] else { panic!() };
        assert_eq!(u[0], 0xa0);
        assert_eq!(r.values[4], Value::Keyword(b"Kw".to_vec().into()));
        assert_eq!(r.texts[0].as_ref().unwrap().items, vec!["hello world"]);
    }

    #[pg_test]
    fn jsonb_paths_and_purity() {
        let d = setup("meta jsonb", "meta");
        let doc = r#"SELECT '{"a":1,"b":{"c":"x"},"d":1.5,"e":true,"f":[1,2],"g":null}'::jsonb"#;
        let first = convert(&d, doc);
        let mut found: Vec<String> = first.new_paths.iter().map(|p| p.path.join(".")).collect();
        found.sort();
        assert_eq!(found, vec!["a", "b", "b.c", "d", "e", "f", "g"]);
        assert_eq!(first.new_paths.iter().find(|p| p.path == ["a"]).unwrap().kind, JsonKind::Number);
        assert_eq!(first.new_paths.iter().find(|p| p.path == ["e"]).unwrap().kind, JsonKind::Bool);
        let d = d.with_paths(&first.new_paths);
        let r = convert(&d, doc);
        assert!(r.new_paths.is_empty());
        let at = |p: &str| d.paths.iter().position(|q| q.path.join(".") == p).unwrap();
        let text = |p: &str| r.texts[d.path_field(at(p)) as usize].as_ref().map(|t| t.items[0].clone());
        assert_eq!(text("b.c").as_deref(), Some("x"));
        assert_eq!(text("f").as_deref(), Some("[1, 2]"));
        assert_eq!(text("g"), None);
        assert_eq!(text("d").as_deref(), Some("1.5"));
        let col = |p: &str, k: bitbm25::ColumnKind| d.path_column(at(p), &k).unwrap();
        assert_eq!(r.values[col("a", bitbm25::ColumnKind::Int) as usize], Value::Int(1));
        assert_eq!(r.values[col("d", bitbm25::ColumnKind::Float) as usize], Value::Float(1.5));
        assert!(r.impure.contains(&col("d", bitbm25::ColumnKind::Int)), "1.5 isn't a bigint");
        assert_eq!(r.values[col("e", bitbm25::ColumnKind::Bool) as usize], Value::Bool(true));
        assert_eq!(r.values[col("b.c", bitbm25::ColumnKind::Keyword) as usize], Value::Keyword(b"x".to_vec().into()));
    }

    #[pg_test]
    fn text_only_skips_all_null() {
        let d = setup("title text, body text", "title, body");
        assert!(!convert(&d, "SELECT NULL::text, NULL::text").is_indexed(&d));
        Spi::run("DROP TABLE d").unwrap();
        let d = setup("title text, n int", "title, n");
        assert!(convert(&d, "SELECT NULL::text, NULL::int").is_indexed(&d), "an index with a typed column holds every row");
    }

    #[pg_test]
    fn sparse_encoding_size() {
        let d = setup("meta jsonb", "meta");
        let keys: Vec<String> = (0..700).map(|i| format!("\"k{i}\": \"s\"")).collect();
        let doc = format!("SELECT '{{{}}}'::jsonb", keys.join(","));
        let d = d.with_paths(&convert(&d, &doc).new_paths);
        assert!(d.field_count() + d.column_count() >= 1400);
        let r = convert(&d, r#"SELECT '{"k1": "s", "k2": "t", "k3": "u"}'::jsonb"#);
        let mut bytes = Vec::new();
        r.encode(&mut bytes);
        assert!(bytes.len() < 64, "NULL slots cost nothing: {} bytes", bytes.len());
    }
}
