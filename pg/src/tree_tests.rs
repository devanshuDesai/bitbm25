//! Tests of the restriction tree and the pushdown rules (plan Task 6): planning only (EXPLAIN),
//! on indexes built over empty tables.

#[pgrx::pg_schema]
mod tests {
    use pgrx::prelude::*;

    /// The tree the planner built for `sql`'s bitbm25 scan.
    fn tree(sql: &str) -> String {
        Spi::get_one::<String>(&format!("SELECT bitbm25.test_tree({})", pgrx::spi::quote_literal(sql))).unwrap().unwrap_or_default()
    }

    /// Table d(id, title, body, price int4, at timestamptz, category text, category_c text C,
    /// note text, during tstzrange, nums int4[], flag bool, v varchar, meta jsonb) and an index
    /// covering all but note: fields title 0, body 1, v 2; columns price 0, at 1, category 2,
    /// category_c 3, during 4, nums 5, flag 6.
    fn setup() {
        Spi::run(
            r#"SELECT bitbm25.test_allow_any_shape(true);
               CREATE TABLE d (id int, title text, body text, price int4, at timestamptz, category text, category_c text COLLATE "C",
                               note text, during tstzrange, nums int4[], flag bool, v varchar(20), meta jsonb);
               CREATE INDEX d_idx ON d USING bitbm25 (title, body, price, at, category bitbm25_keyword_ops,
                               category_c bitbm25_keyword_ops, during, nums, flag, v, meta);
               SELECT bitbm25.test_allow_any_shape(false)"#,
        )
        .unwrap();
    }

    #[pg_test]
    fn nnf_keeps_everything() {
        setup();
        assert_eq!(tree("SELECT * FROM d WHERE NOT (body ==> 'a' OR price > 3)"), "And(Not(Leaf 0), Filter Cmp(Le) col 0)");
        assert_eq!(tree("SELECT * FROM d WHERE body ==> 'a' OR note = 'x'"), "And(Or(Leaf 0, Residual(UncoveredColumn)))");
        assert_eq!(tree("SELECT * FROM d WHERE body ==> 'a' AND note = 'x'"), "And(Leaf 0, Residual(UncoveredColumn))");
        assert_eq!(tree("SELECT * FROM d WHERE title ==> 'b' AND (body ==> 'a' OR note = 'x')"), "And(Leaf 0, Or(Leaf 1, Residual(UncoveredColumn)))");
    }

    #[pg_test]
    fn candidates_and_narrowing() {
        setup();
        assert_eq!(Spi::get_one::<String>("SELECT bitbm25.test_candidate('SELECT * FROM d WHERE body ==> ''a'' OR note = ''x''')").unwrap().unwrap(), "And(Or(Leaf 0, True)) admits every row");
        assert_eq!(Spi::get_one::<String>("SELECT bitbm25.test_candidate('SELECT * FROM d WHERE body ==> ''a'' AND note = ''x''')").unwrap().unwrap(), "And(Leaf 0) narrows");
        assert_eq!(
            Spi::get_one::<String>("SELECT bitbm25.test_candidate('SELECT * FROM d WHERE title ==> ''b'' AND (body ==> ''a'' OR note = ''x'')')").unwrap().unwrap(),
            "And(Leaf 0, Or(Leaf 1, True)) narrows"
        );
    }

    #[pg_test]
    fn leaf_ordinals() {
        setup();
        assert_eq!(tree("SELECT * FROM d WHERE (body ==> 'a' OR price > 3) AND (body ==> 'a' OR title ==> 'b')"), "And(Or(Leaf 0, Filter Cmp(Gt) col 0), Or(Leaf 1, Leaf 2))");
        assert_eq!(Spi::get_one::<String>("SELECT bitbm25.test_implied('SELECT * FROM d WHERE body ==> ''a'' AND price > 3')").unwrap().unwrap(), "[0]");
        assert_eq!(Spi::get_one::<String>("SELECT bitbm25.test_implied('SELECT * FROM d WHERE (body ==> ''a'' OR price > 3) AND title ==> ''b''')").unwrap().unwrap(), "[1]");
        assert_eq!(
            tree("SELECT * FROM d WHERE (body ==> 'a') IS NOT TRUE AND title ==> 'b'"),
            "And(Residual(Unrecognized), Leaf 1)",
            "the nested ==> is registered (leaf 0, out of the tree)"
        );
    }

    #[pg_test]
    fn filter_rules() {
        setup();
        let t = |w: &str| tree(&format!("SELECT * FROM d WHERE body ==> 'a' AND {w}"));
        assert_eq!(t("price > 3"), "And(Leaf 0, Filter Cmp(Gt) col 0)");
        assert_eq!(t("price = ANY('{1,2}')"), "And(Leaf 0, Filter In col 0)");
        assert_eq!(t("price > 3::int8"), "And(Leaf 0, Filter Cmp(Gt) col 0)", "integer_ops cross-type pushes");
        // (Postgres compares price::numeric: an expression the index doesn't cover)
        assert!(t("price > 3.5").contains("Residual("), "{}", t("price > 3.5"));
        assert!(t("at > '2020-01-01'::date").contains("Residual("), "a timestamptz against a date: cross-type");
        assert_eq!(t("at > now() - interval '1 year'"), "And(Leaf 0, Filter Cmp(Gt) col 1)");
        assert!(t("at > clock_timestamp()").contains("Residual(VolatileExpression"));
        assert!(t("category < 'm'").contains("Residual(KeywordOrderNeedsCCollation"));
        assert_eq!(t("category_c < 'm'"), "And(Leaf 0, Filter Cmp(Lt) col 3)");
        assert_eq!(t("category = 'x'"), "And(Leaf 0, Filter Cmp(Eq) col 2)");
        assert_eq!(t("category <> 'x'"), "And(Leaf 0, Filter Cmp(Ne) col 2)");
        assert_eq!(t("category_c LIKE 'ab%'"), "And(Leaf 0, Filter Prefix col 3)");
        assert!(t("category_c LIKE 'a_b%'").contains("Residual("));
        assert_eq!(t("during && tstzrange(now(), now() + interval '1 day')"), "And(Leaf 0, Filter Range(Overlaps) col 4)");
        assert_eq!(t("nums @> '{1}'"), "And(Leaf 0, Filter Array(Contains) col 5)");
        assert!(t("nums < '{1}'").contains("Residual(MultiValuedColumn"));
        assert_eq!(t("flag"), "And(Leaf 0, Filter Cmp(Eq) col 6)");
        assert_eq!(t("price IS NULL"), "And(Leaf 0, Filter IsNull col 0)");
        assert_eq!(t("price IS NOT NULL"), "And(Leaf 0, Not(Filter IsNull col 0))");
        assert_eq!(t("3 < price"), "And(Leaf 0, Filter Cmp(Gt) col 0)", "commuted");
    }

    #[pg_test]
    fn json_rules() {
        setup();
        Spi::run(r#"INSERT INTO d (id, meta) VALUES (1, '{"color": "red", "a": 1, "o": {"b": "x"}}')"#).unwrap();
        let t = |w: &str| tree(&format!("SELECT * FROM d WHERE {w}"));
        assert_eq!(t("meta->>'color' ==> 'red'"), "And(Leaf 0)");
        assert_eq!(t("meta->'o'->>'b' ==> 'x'"), "And(Leaf 0)", "-> chains of constant keys");
        assert_eq!(t("meta#>>'{o,b}' ==> 'x'"), "And(Leaf 0)");
        // paths in key order: a (keyword 7, int 8, float 9), color (keyword 10), o (11), o.b (12)
        assert_eq!(t("body ==> 'a' AND meta->>'color' = 'red'"), "And(Leaf 0, Filter Cmp(Eq) col 10)");
        assert_eq!(t("body ==> 'a' AND (meta->>'a')::bigint > 1"), "And(Leaf 0, Filter Cmp(Gt) col 8 json)");
        assert!(t("body ==> 'a' AND (meta->>'a')::numeric > 1").contains("Residual(NumericJsonCast"));
        assert_eq!(t("meta->>'nope' ==> 'x'"), "And(Absent 0)");
        assert_eq!(t("body ==> 'a' AND meta->>'color' IS NULL"), "And(Leaf 0, Filter IsNull col 10)");
    }

    #[pg_test]
    fn impure_candidate() {
        setup();
        Spi::run(r#"INSERT INTO d (id, meta) VALUES (1, '{"a": 1}')"#).unwrap();
        assert_eq!(
            Spi::get_one::<String>("SELECT bitbm25.test_candidate_impure('SELECT * FROM d WHERE NOT ((meta->>''a'')::bigint > 1) AND body ==> ''x''')").unwrap().unwrap(),
            "And(Leaf 0)"
        );
    }

    #[pg_test]
    fn relabel_and_expression_columns() {
        setup();
        assert_eq!(tree("SELECT * FROM d WHERE v ==> 'x'"), "And(Leaf 0)");
        Spi::run("SELECT bitbm25.test_allow_any_shape(true); CREATE TABLE e (body text, k varchar(10)); CREATE INDEX e_idx ON e USING bitbm25 (lower(body), k bitbm25_keyword_ops)").unwrap();
        assert_eq!(tree("SELECT * FROM e WHERE lower(body) ==> 'x' AND k = 'y'"), "And(Leaf 0, Filter Cmp(Eq) col 0)");
    }

    #[pg_test]
    fn security_quals_residual() {
        setup();
        Spi::run("CREATE ROLE rls_reader; GRANT SELECT ON d TO rls_reader; ALTER TABLE d ENABLE ROW LEVEL SECURITY; CREATE POLICY p ON d USING (price > 0); CREATE POLICY p2 ON d USING (flag)").unwrap();
        Spi::run("SET ROLE rls_reader").unwrap();
        let t = tree("SELECT * FROM d WHERE body ==> 'x'");
        Spi::run("RESET ROLE").unwrap();
        assert!(t.contains("Leaf 0"), "{t}");
        assert!(t.contains("Residual(SecurityQual"), "{t}");
        assert!(!t.contains("Filter"), "a policy is never pushed: {t}");
    }

    #[pg_test]
    fn node_round_trip() {
        setup();
        for q in [
            "SELECT * FROM d WHERE NOT (body ==> 'a' OR price > 3)",
            "SELECT * FROM d WHERE title ==> 'b' AND (body ==> 'a' OR note = 'x')",
            "SELECT * FROM d WHERE body ==> 'a' AND category_c LIKE 'ab%' AND during && tstzrange(now(), now())",
            // query shape: an ==> ANY leaf (array flags) and a NOT over one
            "SELECT * FROM d WHERE body ==> ANY(ARRAY['a', 'b']) AND NOT (title ==> ANY(ARRAY['c']))",
        ] {
            assert_eq!(Spi::get_one::<bool>(&format!("SELECT bitbm25.test_tree_round_trip({})", pgrx::spi::quote_literal(q))).unwrap(), Some(true), "{q}");
        }
    }
}
