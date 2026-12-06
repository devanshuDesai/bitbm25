//! Tests of query shape (piece 3): boosts, constants and `AT LEAST` at every leaf, `==> ANY`,
//! `bitbm25.alias`, `bitbm25.disjunction_max`, query text from another relation, several indexes.

#[pgrx::pg_schema]
mod tests {
    use pgrx::prelude::*;

    fn ids(sql: &str) -> Vec<i32> {
        let mut v: Vec<i32> = Spi::connect(|c| c.select(sql, None, &[]).unwrap().map(|r| r.get::<i32>(1).unwrap().unwrap()).collect());
        v.sort_unstable();
        v
    }

    /// Pairs of ints, sorted.
    fn pairs(sql: &str) -> Vec<(i32, i32)> {
        let mut v: Vec<(i32, i32)> = Spi::connect(|c| c.select(sql, None, &[]).unwrap().map(|r| (r.get::<i32>(1).unwrap().unwrap(), r.get::<i32>(2).unwrap().unwrap())).collect());
        v.sort_unstable();
        v
    }

    /// Runs `sql` in a PL/pgSQL block that catches its error and returns the error's fields:
    /// SQLSTATE, message, detail, hint, context, table, constraint.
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
        Spi::get_one::<Vec<Option<String>>>("SELECT pg_temp.diag()").unwrap().unwrap_or_else(|| panic!("no error from {sql}")).into_iter().map(|f| f.unwrap_or_default()).collect()
    }

    fn authors_posts() {
        Spi::run(
            "CREATE TABLE authors (id int, topics text); INSERT INTO authors VALUES (1, 'apple'), (2, 'pie'), (3, NULL);
             CREATE TABLE posts (id int, author int, body text);
             INSERT INTO posts VALUES (1, 1, 'apple pie'), (2, 1, 'apple'), (3, 2, 'pie'), (4, 2, NULL), (5, 3, 'tart');
             CREATE INDEX posts_body ON posts USING bitbm25 (body)",
        )
        .unwrap();
    }

    /// Lead decision 1 (ruling 26): a `==>` outside the quals keeps raising
    /// `operator-without-index`, and its HINT gives the rewrite that works.
    #[pg_test]
    fn select_list_match_raises_with_rewrite_hint() {
        authors_posts();
        let f = fields("SELECT a.id, p.id, p.body ==> a.topics FROM authors a, posts p");
        assert_eq!(f[0], "0A000", "{f:?}");
        assert!(f[3].contains("EXISTS (SELECT 1 FROM t t2 WHERE t2.id = t.id AND t2.col ==> "), "{f:?}");
        assert!(f[3].ends_with("See bitbm25 error operator-without-index."), "{f:?}");
    }

    /// The HINT's rewrite returns the rows the select-list `==>` means: for each pair, whether the
    /// post matches its author's text as a constant query would.
    #[pg_test]
    fn select_list_rewrite_returns_the_right_rows() {
        authors_posts();
        let got = pairs("SELECT a.id, p.id FROM authors a, posts p WHERE EXISTS (SELECT 1 FROM posts p2 WHERE p2.id = p.id AND p2.body ==> a.topics) IS TRUE");
        // per author, the constant query's rows
        let mut want = Vec::new();
        for (a, q) in [(1, "apple"), (2, "pie")] {
            for p in ids(&format!("SELECT id FROM posts WHERE body ==> '{q}'")) {
                want.push((a, p));
            }
        }
        want.sort_unstable();
        assert_eq!(want, [(1, 1), (1, 2), (2, 1), (2, 3)]);
        assert_eq!(got, want);
        // as a select-list column too, every pair present once
        let all: i64 = Spi::get_one("SELECT count(*) FROM (SELECT a.id, p.id, EXISTS (SELECT 1 FROM posts p2 WHERE p2.id = p.id AND p2.body ==> a.topics) AS m FROM authors a, posts p) s WHERE m").unwrap().unwrap();
        assert_eq!(all, 4);
    }

    fn explain(sql: &str) -> String {
        Spi::connect(|c| c.select(&format!("EXPLAIN (COSTS OFF) {sql}"), None, &[]).unwrap().map(|r| r.get::<String>(1).unwrap().unwrap()).collect::<Vec<_>>().join("\n"))
    }

    /// Task 11: an alias of a column is a field of its own, with its own analysis.
    #[pg_test]
    fn alias_is_its_own_field() {
        Spi::run(
            "CREATE TABLE items (id int, description text); INSERT INTO items VALUES (1, 'shoes'), (2, 'shop'), (3, 'boots');
             CREATE INDEX items_idx ON items USING bitbm25 (description, (bitbm25.alias(description, 'grams')) bitbm25_text_ops (tokenizer = 'ngram', ngram_min = 3, ngram_max = 3))",
        )
        .unwrap();
        assert_eq!(ids("SELECT id FROM items WHERE bitbm25.alias(description, 'grams') ==> 'sho'"), [1, 2]);
        assert_eq!(ids("SELECT id FROM items WHERE description ==> 'sho'"), Vec::<i32>::new());
        let e = explain("SELECT id FROM items WHERE bitbm25.alias(description, 'grams') ==> 'sho'");
        assert!(e.contains("Custom Scan (bitbm25)") && e.contains("Predicate: Leaf 0"), "{e}");
        assert_eq!(Spi::get_one::<String>("SELECT bitbm25.alias('a'::text, 'x')").unwrap().unwrap(), "a");
        assert!(Spi::get_one::<bool>("SELECT bitbm25.alias(NULL::text, 'x') IS NULL").unwrap().unwrap());
        let def = Spi::get_one::<String>("SELECT pg_get_indexdef('items_idx'::regclass)").unwrap().unwrap();
        assert!(def.contains("bitbm25.alias(description, 'grams'::text)"), "{def}");
    }

    /// Task 11: the two settings exist before the prefix is reserved.
    #[pg_test]
    fn gucs_registered_before_reservation() {
        assert_eq!(Spi::get_one::<String>("SHOW bitbm25.enable_index_probe").unwrap().unwrap(), "on");
        assert_eq!(Spi::get_one::<String>("SHOW bitbm25.debug_multi_index").unwrap().unwrap(), "auto");
        assert_eq!(fields("SET bitbm25.debug_multi_index = 'bogus'")[0], "22023");
        assert!(!fields("SET bitbm25.enable_index_probes = off")[0].is_empty(), "a misspelt setting under the reserved prefix is an error");
        Spi::run("SET bitbm25.debug_multi_index = 'intersect'").unwrap();
        assert_eq!(Spi::get_one::<String>("SHOW bitbm25.debug_multi_index").unwrap().unwrap(), "intersect");
    }

    /// (id, score) of `sql`'s rows, by id.
    fn id_scores(sql: &str) -> Vec<(i32, f32)> {
        let mut v: Vec<(i32, f32)> = Spi::connect(|c| c.select(sql, None, &[]).unwrap().map(|r| (r.get::<i32>(1).unwrap().unwrap(), r.get::<f32>(2).unwrap().unwrap())).collect());
        v.sort_by_key(|x| x.0);
        v
    }

    fn count(sql: &str) -> i64 {
        Spi::get_one::<i64>(sql).unwrap().unwrap()
    }

    /// Task 10: `^N` and `^=c` reach every leaf: the row scan, the count path, the matcher and a
    /// per-row leaf.
    #[pg_test]
    fn boost_and_constant_scores() {
        Spi::run(
            "CREATE TABLE b (id int, body text); INSERT INTO b VALUES (1, 'apple pie'), (2, 'apple'), (3, 'pie pie');
             CREATE INDEX b_idx ON b USING bitbm25 (body) WITH (positions = true);
             CREATE FUNCTION label(int) RETURNS text LANGUAGE sql VOLATILE AS $$ SELECT 'pie^=3' $$",
        )
        .unwrap();
        let sc = |q: &str| id_scores(&format!("SELECT id, bitbm25.score(ctid) FROM b WHERE body ==> '{q}'"));
        // both weigh apple 2: bit for bit
        let (a, b) = (sc("apple^2 pie"), sc("apple apple pie"));
        assert_eq!(a.iter().map(|x| (x.0, x.1.to_bits())).collect::<Vec<_>>(), b.iter().map(|x| (x.0, x.1.to_bits())).collect::<Vec<_>>());
        assert_eq!(sc("pie^=3"), [(1, 3.0), (3, 3.0)]);
        let (neg, plain) = (sc("(apple)^-0.5"), sc("apple"));
        assert_eq!(neg.iter().map(|x| x.0).collect::<Vec<_>>(), [1, 2]);
        for (n, p) in neg.iter().zip(&plain) {
            assert!(n.1 < 0.0 && (n.1 - -0.5 * p.1).abs() <= f32::EPSILON * p.1.abs(), "{n:?} vs -0.5 x {p:?}");
        }
        assert_eq!(sc("*^=0.5"), [(1, 0.5), (2, 0.5), (3, 0.5)]);
        for (q, want) in [("pie^=3", vec![1, 3]), ("(apple)^-0.5", vec![1, 2]), ("*^=0.5", vec![1, 2, 3]), ("apple^2 pie", vec![1])] {
            let n = want.len() as i64;
            let c = format!("SELECT count(*) FROM b WHERE body ==> '{q}'");
            assert!(explain(&c).contains("bitbm25 count"), "{q}: {}", explain(&c));
            assert_eq!(count(&c), n, "{q}: count");
            let m = format!("SELECT id FROM b WHERE body ==> '{q}' OR id < 0");
            assert!(explain(&m).contains("Mode: matcher"), "{q}: {}", explain(&m));
            assert_eq!(ids(&m), want, "{q}: matcher");
        }
        // a per-row leaf whose text holds a constant: the same rows, no error
        assert_eq!(ids("SELECT id FROM b WHERE (body ==> label(id)) IS TRUE"), [1, 3]);
    }

    /// Task 10: the three new TINQL ids reach SQL with their SQLSTATEs, HINTs and carets.
    #[pg_test]
    fn tinql_shape_errors_have_ids() {
        Spi::run("CREATE TABLE e (body text); INSERT INTO e VALUES ('a b'); CREATE INDEX e_idx ON e USING bitbm25 (body) WITH (positions = true)").unwrap();
        for (q, state, id, context, detail) in [
            ("a^10001", "42601", "tinql-boost-out-of-range", Some("character 2: a^10001"), Some("factor = 10001")),
            ("a OR b^=1", "42601", "tinql-constant-not-whole-query", Some("character 6: a OR b^=1"), None),
            ("(AT LEAST 4 OF [a b c d e f g h i]) WITHIN 20", "42601", "tinql-at-least-too-wide", None, Some("combinations = 126")),
            ("a ^2", "42601", "query-syntax", None, None),
        ] {
            let f = fields(&format!("SELECT * FROM e WHERE body ==> '{q}'"));
            assert_eq!(f[0], state, "{q}: {f:?}");
            assert!(f[3].ends_with(&format!("See bitbm25 error {id}.")), "{q}: {f:?}");
            if let Some(c) = context {
                assert!(f[4].contains(&format!("bitbm25 query text, {c}")), "{q}: {f:?}");
            }
            if let Some(d) = detail {
                assert!(f[2].contains(d), "{q}: {f:?}");
            }
        }
    }

    /// Task 10: AT LEAST counts repeats; AT LEAST 0 needs a term; the count path agrees.
    #[pg_test]
    fn at_least_rows() {
        Spi::run("CREATE TABLE al (id int, body text); INSERT INTO al VALUES (1, 'beer'), (2, 'beer wine'), (3, 'wine'), (4, ''), (5, NULL); CREATE INDEX al_idx ON al USING bitbm25 (body)").unwrap();
        assert_eq!(ids("SELECT id FROM al WHERE body ==> 'AT LEAST 2 OF [beer beer wine]'"), [1, 2]);
        assert_eq!(ids("SELECT id FROM al WHERE body ==> 'AT LEAST 0 OF [t1 t2]'"), [1, 2, 3]);
        assert_eq!(ids("SELECT id FROM al WHERE body ==> 'AT LEAST 2 OF [beer wine ale]'"), [2]);
        let c = "SELECT count(*) FROM al WHERE body ==> 'AT LEAST 2 OF [beer wine ale]'";
        assert!(explain(c).contains("bitbm25 count"), "{}", explain(c));
        assert_eq!(count(c), 1);
    }

    /// A wide AT LEAST (10,000 items, min 5,000) plans and runs in bounded time: its estimate
    /// switches to the normal approximation (security review of the selectivity estimate).
    #[pg_test]
    fn wide_at_least_plans_quickly() {
        Spi::run(
            "CREATE TABLE wq (id int, body text); INSERT INTO wq SELECT g, 'w' || g % 10000 || ' w' || (g * 7) % 10000 FROM generate_series(1, 2000) g;
             CREATE INDEX wq_idx ON wq USING bitbm25 (body); SET statement_timeout = '30s'",
        )
        .unwrap();
        let list = (0..10_000).map(|i| format!("w{i}")).collect::<Vec<_>>().join(" ");
        let t0 = std::time::Instant::now();
        let plan = explain(&format!("SELECT id FROM wq WHERE body ==> 'AT LEAST 5000 OF [{list}]'"));
        assert!(t0.elapsed() < std::time::Duration::from_secs(5), "planned in {:?}", t0.elapsed());
        assert!(plan.contains("Custom Scan (bitbm25)"), "{plan}");
        // two terms a row: none holds 5,000 of them; two of them, every row
        assert_eq!(ids(&format!("SELECT id FROM wq WHERE body ==> 'AT LEAST 5000 OF [{list}]'")), Vec::<i32>::new());
        assert_eq!(count(&format!("SELECT count(*) FROM wq WHERE body ==> 'AT LEAST 2 OF [{list}]'")), 2000);
    }
}

