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
}
