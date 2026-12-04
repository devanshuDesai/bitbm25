//! Index shapes refused until the code that reads them lands.
/// Until the tasks that read them land, every index shape but one text-like key column is refused
/// before any datum is read (security fix after Task 2: the opclasses accept these types).
#[pgrx::pg_schema]
mod tests {
    use pgrx::prelude::*;

    #[pg_test(error = "bitbm25 indexes don't cover column \"meta\" of type jsonb yet")]
    fn jsonb_refused() {
        Spi::run("CREATE TABLE d (meta jsonb); INSERT INTO d VALUES ('{\"a\": 1}'); CREATE INDEX ON d USING bitbm25 (meta)").unwrap();
    }

    #[pg_test(error = "bitbm25 indexes don't cover column \"tags\" of type text[] yet")]
    fn text_array_refused() {
        Spi::run("CREATE TABLE d (tags text[]); INSERT INTO d VALUES ('{a,b}'); CREATE INDEX ON d USING bitbm25 (tags)").unwrap();
    }

    #[pg_test(error = "bitbm25 indexes don't cover column \"n\" of type integer yet")]
    fn int_refused() {
        Spi::run("CREATE TABLE d (n int); INSERT INTO d VALUES (1); CREATE INDEX ON d USING bitbm25 (n)").unwrap();
    }

    #[pg_test(error = "bitbm25 indexes on more than one column are not supported yet")]
    fn two_columns_refused() {
        Spi::run("CREATE TABLE d (title text, body text); INSERT INTO d VALUES ('a', 'b'); CREATE INDEX ON d USING bitbm25 (title, body)").unwrap();
    }

    #[pg_test]
    fn varchar_and_citext_like_text_accepted() {
        Spi::run("CREATE TABLE d (v varchar(20)); INSERT INTO d VALUES ('apple'); CREATE INDEX ON d USING bitbm25 (v)").unwrap();
        Spi::run("INSERT INTO d VALUES ('pear')").unwrap();
    }

    /// An index of a refused shape that exists anyway (made by a build that allowed it) takes
    /// inserts (they convert every shape since Task 5) but refuses scans before reading a datum.
    #[pg_test(error = "bitbm25 indexes on more than one column are not supported yet")]
    fn scan_of_refused_shape() {
        Spi::run("CREATE TABLE d (title text, body text)").unwrap();
        Spi::run("SELECT bitbm25.test_allow_any_shape(true)").unwrap();
        Spi::run("CREATE INDEX ON d USING bitbm25 (title, body)").unwrap();
        Spi::run("SELECT bitbm25.test_allow_any_shape(false)").unwrap();
        Spi::run("INSERT INTO d VALUES ('apple', 'pie')").unwrap();
        Spi::run("SELECT * FROM d WHERE title ==> 'apple'").unwrap();
    }
}
