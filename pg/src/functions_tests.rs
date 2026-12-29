//! Piece 4, part A (`docs/superpowers/specs/2026-12-04-functions-design.md`): the SQL functions'
//! surface: tokenize and maybe_quote, highlights (standalone and bound), snippets, inspection.

#[cfg(test)]
mod unit {
    /// `explain_error`'s pages are exactly the files of `docs/errors` (README aside), each with
    /// the file's text.
    #[test]
    fn explain_error_pages() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("docs/errors");
        let mut files: Vec<(String, String)> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|x| x == "md") && p.file_name().unwrap() != "README.md")
            .map(|p| (p.file_stem().unwrap().to_string_lossy().into_owned(), std::fs::read_to_string(&p).unwrap()))
            .collect();
        files.sort();
        let mut pages: Vec<(String, String)> = crate::inspect::ERROR_PAGES.iter().map(|(i, t)| (i.to_string(), t.to_string())).collect();
        pages.sort();
        assert_eq!(pages.iter().map(|p| &p.0).collect::<Vec<_>>(), files.iter().map(|f| &f.0).collect::<Vec<_>>());
        assert_eq!(pages, files);
    }
}

#[pgrx::pg_schema]
mod tests {
    use pgrx::prelude::*;

    use crate::diag_tests::tests::fields;

    /// `fields` as the current role, through a function of its own (`fields`' is the first
    /// caller's, which another role can't replace).
    fn fields_as(role: &str, sql: &str) -> Vec<String> {
        let block = format!(
            "CREATE OR REPLACE FUNCTION pg_temp.diag_{role}() RETURNS text[] LANGUAGE plpgsql AS $f$
             DECLARE s text; m text; d text; h text;
             BEGIN
               EXECUTE {};
               RETURN NULL;
             EXCEPTION WHEN OTHERS THEN
               GET STACKED DIAGNOSTICS s = RETURNED_SQLSTATE, m = MESSAGE_TEXT, d = PG_EXCEPTION_DETAIL, h = PG_EXCEPTION_HINT;
               RETURN ARRAY[s, m, d, h];
             END $f$",
            pgrx::spi::quote_literal(sql)
        );
        Spi::run(&block).unwrap();
        Spi::get_one::<Vec<Option<String>>>(&format!("SELECT pg_temp.diag_{role}()")).unwrap().expect("the statement raised no error").into_iter().map(|f| f.unwrap_or_default()).collect()
    }

    /// `(token, position, start_byte, end_byte)` rows of a `tokenize` call.
    fn tokens(sql: &str) -> Vec<(String, i32, i32, i32)> {
        Spi::connect(|c| {
            c.select(sql, None, &[])
                .unwrap()
                .map(|r| (r.get::<String>(1).unwrap().unwrap(), r.get::<i32>(2).unwrap().unwrap(), r.get::<i32>(3).unwrap().unwrap(), r.get::<i32>(4).unwrap().unwrap()))
                .collect()
        })
    }

    fn t(token: &str, p: i32, s: i32, e: i32) -> (String, i32, i32, i32) {
        (token.to_string(), p, s, e)
    }

    fn text(sql: &str) -> Option<String> {
        Spi::get_one::<String>(sql).unwrap()
    }

    /// The error id at the end of a HINT (`See bitbm25 error <id>.`).
    fn id_of(f: &[String]) -> &str {
        f[3].rsplit("See bitbm25 error ").next().unwrap_or("").trim_end_matches('.')
    }

    // ---- Task A7: tokenize, maybe_quote, field resolution ----

    #[pg_test]
    fn tokenize_defaults() {
        assert_eq!(tokens("SELECT * FROM bitbm25.tokenize('Hello, World')"), [t("hello", 0, 0, 5), t("world", 1, 7, 12)]);
    }

    #[pg_test]
    fn tokenize_preserved_gaps() {
        let got = tokens("SELECT * FROM bitbm25.tokenize('the cat of hat', stopwords => 'en', position_gaps => 'preserve')");
        assert_eq!(got, [t("cat", 1, 4, 7), t("hat", 3, 11, 14)]);
    }

    #[pg_test]
    fn tokenize_stacked_positions() {
        let got = tokens("SELECT * FROM bitbm25.tokenize('abc', tokenizer => 'ngram', ngram_min => 1, ngram_max => 2)");
        assert!(got.len() >= 5, "{got:?}");
        let mut stacked = 0;
        for w in got.windows(2) {
            if w[1].1 == w[0].1 {
                stacked += 1;
                assert!(w[1].2 < w[0].3 && w[0].2 < w[1].3, "stacked tokens overlap: {got:?}");
            }
        }
        assert!(stacked >= 2, "{got:?}");
    }

    fn two_fields() {
        Spi::run("CREATE TABLE t (title text, body text); CREATE INDEX i ON t USING bitbm25 (title, body bitbm25_text_ops (stemmer = 'en'))").unwrap();
    }

    #[pg_test]
    fn tokenize_index_field() {
        two_fields();
        assert_eq!(tokens("SELECT * FROM bitbm25.tokenize('running', 'i', 'body')"), [t("run", 0, 0, 7)]);
        let f = fields("SELECT * FROM bitbm25.tokenize('running', 'i')");
        assert_eq!((f[0].as_str(), id_of(&f)), ("42702", "field-ambiguous"), "{f:?}");
        assert!(f[2].contains("title, body"), "{f:?}");
        let f = fields("SELECT * FROM bitbm25.tokenize('running', 'i', field => 'nope')");
        assert_eq!((f[0].as_str(), id_of(&f)), ("42703", "field-unknown"), "{f:?}");
        assert!(f[3].contains("title") && f[3].contains("body"), "the HINT lists the fields: {f:?}");
    }

    #[pg_test]
    fn tokenize_options_with_index() {
        two_fields();
        let f = fields("SELECT * FROM bitbm25.tokenize('x', 'i', 'body', stemmer => 'en')");
        assert_eq!((f[0].as_str(), id_of(&f)), ("22023", "tokenize-options-with-index"), "{f:?}");
    }

    #[pg_test]
    fn tokenize_not_bitbm25() {
        Spi::run("CREATE TABLE b (x text); CREATE INDEX b_idx ON b (x)").unwrap();
        let f = fields("SELECT * FROM bitbm25.tokenize('x', 'b_idx')");
        assert_eq!(id_of(&f), "not-a-bitbm25-index", "{f:?}");
    }

    #[pg_test]
    fn maybe_quote_values() {
        for (w, q) in [("AND", "\"AND\""), ("apple", "apple"), ("", ""), ("a b", "\"a b\"")] {
            assert_eq!(text(&format!("SELECT bitbm25.maybe_quote({})", pgrx::spi::quote_literal(w))).as_deref(), Some(q), "{w:?}");
        }
        assert_eq!(text("SELECT bitbm25.maybe_quote(NULL)"), None);
    }

    #[pg_test]
    fn permission_denied_without_select() {
        two_fields();
        Spi::run("CREATE ROLE fn_reader; GRANT USAGE ON SCHEMA public TO fn_reader; SET ROLE fn_reader").unwrap();
        let f = fields("SELECT * FROM bitbm25.tokenize('x', 'i', 'body')");
        assert_eq!((f[0].as_str(), id_of(&f)), ("42501", "permission-denied"), "{f:?}");
        assert!(f[3].contains("GRANT SELECT ON"), "{f:?}");
        Spi::run("RESET ROLE; GRANT SELECT (body) ON t TO fn_reader; SET ROLE fn_reader").unwrap();
        assert_eq!(tokens("SELECT * FROM bitbm25.tokenize('x', 'i', 'body')"), [t("x", 0, 0, 1)]);
        Spi::run("RESET ROLE").unwrap();
    }

    /// A table with a jsonb column whose row with key `secret` row-level security hides from
    /// `fn_rls` (ruling R38).
    fn rls_table() {
        Spi::run(
            "CREATE TABLE r (id int, body text, meta jsonb);
             INSERT INTO r VALUES (1, 'open', '{\"public\": \"apple\"}'), (2, 'hidden', '{\"secret\": \"apple\"}');
             CREATE INDEX ri ON r USING bitbm25 (body, meta) WITH (positions = true);
             ALTER TABLE r ENABLE ROW LEVEL SECURITY;
             CREATE POLICY r_open ON r FOR SELECT USING (id = 1);
             CREATE ROLE fn_rls; GRANT USAGE ON SCHEMA public TO fn_rls; GRANT SELECT ON r TO fn_rls",
        )
        .unwrap();
    }

    #[pg_test]
    fn rls_hides_paths_and_terms() {
        rls_table();
        // the owner sees the paths
        let f = fields("SELECT * FROM bitbm25.tokenize('x', 'ri')");
        assert!(f[2].contains("secret"), "{f:?}");
        Spi::run("SET ROLE fn_rls").unwrap();
        let f = fields_as("fn_rls", "SELECT * FROM bitbm25.tokenize('x', 'ri', path => '{secret}')");
        assert_eq!((f[0].as_str(), id_of(&f)), ("42501", "permission-denied"), "{f:?}");
        let f = fields_as("fn_rls", "SELECT * FROM bitbm25.tokenize('x', 'ri')");
        assert_eq!(id_of(&f), "field-ambiguous", "{f:?}");
        assert!(!f[2].contains("secret") && !f[2].contains("public") && f[2].contains("hidden: row-level security"), "{f:?}");
        Spi::run("RESET ROLE").unwrap();
    }

    /// A role with SELECT on the text column only learns no jsonb path from a field error
    /// (security review: the field list is built after the privilege check).
    #[pg_test]
    fn field_errors_hide_paths_without_select() {
        rls_table();
        Spi::run("ALTER TABLE r DISABLE ROW LEVEL SECURITY; CREATE ROLE fn_body; GRANT USAGE ON SCHEMA public TO fn_body; GRANT SELECT (body) ON r TO fn_body; SET ROLE fn_body").unwrap();
        let f = fields_as("fn_body", "SELECT * FROM bitbm25.tokenize('x', 'ri', field => 'nope')");
        assert_eq!(id_of(&f), "field-unknown", "{f:?}");
        assert!(!f[3].contains("secret") && !f[3].contains("public") && f[3].contains("hidden"), "{f:?}");
        let f = fields_as("fn_body", "SELECT * FROM bitbm25.tokenize('x', 'ri')");
        assert_eq!(id_of(&f), "field-ambiguous", "{f:?}");
        assert!(!f[2].contains("secret") && !f[2].contains("public"), "{f:?}");
        let f = fields_as("fn_body", "SELECT * FROM bitbm25.tokenize('x', 'ri', path => '{nothere}')");
        assert_eq!(id_of(&f), "permission-denied", "naming a path needs SELECT on its column before any lookup: {f:?}");
        assert_eq!(tokens("SELECT * FROM bitbm25.tokenize('x', 'ri', 'body')"), [t("x", 0, 0, 1)]);
        Spi::run("RESET ROLE").unwrap();
    }

    /// A stacking analyzer tokenizes at most the prefix highlights read (security review: no
    /// unbounded result).
    #[pg_test]
    fn tokenize_stacked_is_capped() {
        Spi::run("SET client_min_messages = warning").unwrap();
        let sql = "SELECT count(*), max(end_byte) FROM bitbm25.tokenize(repeat('x', 400000) || ' needle', tokenizer => 'ngram', ngram_min => 1, ngram_max => 3)";
        let (n, end) = Spi::get_two::<i64, i32>(sql).unwrap();
        assert!(n.unwrap() <= 1 << 20, "{n:?} tokens");
        assert_eq!(end.unwrap(), 349_525, "the prefix ends at the cap");
        let n = Spi::get_one::<i64>("SELECT count(*) FROM bitbm25.tokenize(repeat('x ', 300000) || 'needle', tokenizer => 'whitespace') WHERE token = 'needle'").unwrap();
        assert_eq!(n, Some(1), "a non-stacking analyzer reads everything");
    }

    // ---- Task A8: standalone highlights, the truncation NOTICE ----

    #[pg_test]
    fn highlight_tin_examples() {
        assert_eq!(text("SELECT bitbm25.highlight('run runs running runner', query => 'runs', stemmer => 'en')").unwrap(), "<b>run</b> <b>runs</b> <b>running</b> runner");
        assert_eq!(text("SELECT bitbm25.highlight('send email now', '<b title=\"$QUERY_PART\">', '</b>', 'email*')").unwrap(), "send <b title=\"MATCHES email.*\">email</b> now");
        assert_eq!(text("SELECT bitbm25.highlight('b a b', query => 'a BEFORE b')").unwrap(), "b <b>a</b> <b>b</b>");
        assert_eq!(text("SELECT bitbm25.highlight('a x b', query => '\"a _ b\"')").unwrap(), "<b>a x b</b>");
        assert_eq!(text("SELECT bitbm25.highlight('t0 t1', query => 't0 OR (t1 AND t9)', tokenizer => 'whitespace')").unwrap(), "<b>t0</b> <b>t1</b>");
    }

    /// A word over `max_token_bytes` is indexed in pieces, and a match on any of them marks the word: in
    /// tags, arrays, JSON, ANSI and snippets, once however many match. What cuts or drops such a word
    /// instead leaves no later piece to match.
    #[pg_test]
    fn highlight_long_words() {
        let marked = |doc: &str, query: &str, options: &str| text(&format!("SELECT bitbm25.highlight('{doc}', query => '{query}', max_token_bytes => 4{options})")).unwrap();
        for (doc, query, want) in [
            ("abcdefghij x", "ij", "<b>abcdefghij</b> x"),
            ("abcdefghij x", "abcd", "<b>abcdefghij</b> x"),
            ("abcdefghij x", "i*", "<b>abcdefghij</b> x"),
            ("abcdefghij x", "ik~1", "<b>abcdefghij</b> x"),
            ("aaaaaaaaa a aa", "a*", "<b>aaaaaaaaa</b> <b>a</b> <b>aa</b>"),
            ("abcdefghij x", "\"ij x\"", "<b>abcdefghij x</b>"),
            ("x abcdefghij y", "\"x abcd efgh\"", "<b>x abcdefghij</b> y"),
            ("abcdefghij", "\"efgh ij\"", "<b>abcdefghij</b>"),
            ("abcdij efghij, ij abcdik", "ij", "<b>abcdij</b> <b>efghij</b>, <b>ij</b> abcdik"),
            ("abcdefghij x", "ij AND NOT x", "abcdefghij x"),
        ] {
            assert_eq!(marked(doc, query, ""), want, "{query} in {doc}");
            let none = marked(doc, "ij", ", long_tokens => 'discard'");
            assert_eq!(none, doc.replace(" ij ", " <b>ij</b> "), "{doc}, discarded");
        }
        assert_eq!(marked("abcdefghij ij", "ij", ", long_tokens => 'truncate'"), "abcdefghij <b>ij</b>");
        assert_eq!(marked("abcdefghij ij", "abc*", ", long_tokens => 'truncate'"), "<b>abcdefghij</b> ij");
        let got = text("SELECT bitbm25.highlight(ARRAY['x', 'abcdef ef'], query => 'ef', max_token_bytes => 4)::text");
        assert_eq!(got.unwrap(), "{x,\"<b>abcdef</b> <b>ef</b>\"}");
        let got = Spi::get_one::<pgrx::JsonB>("SELECT bitbm25.highlight_info('x abcdefghij', query => 'e* OR ij', max_token_bytes => 4)").unwrap().unwrap().0;
        assert_eq!(got["marks"], serde_json::json!([[2, 12, ["MATCHES e.*", "ij"]]]));
        assert_eq!(text("SELECT bitbm25.highlight_ansi('abcdef', query => 'ef', max_token_bytes => 4)").unwrap(), "\x1b[1mabcdef\x1b[22m");

        // the default, 256 bytes, on an index's field
        Spi::run("CREATE TABLE lw (id int, body text); INSERT INTO lw VALUES (1, repeat('x', 257) || ' y'), (2, 'y y y ' || repeat('x', 600) || ' ' || repeat('x', 257) || ' y y y x'); CREATE INDEX ON lw USING bitbm25 (body)").unwrap();
        let long = |n: usize| format!("<b>{}</b>", "x".repeat(n));
        assert_eq!(runs("SELECT bitbm25.highlight(body) FROM lw WHERE body ==> 'x' AND id = 1"), format!("{} y", long(257)));
        assert_eq!(runs("SELECT bitbm25.highlight(body) FROM lw WHERE body ==> 'x' AND id = 2"), format!("y y y {} {} y y y <b>x</b>", "x".repeat(600), long(257)));
        // (a fragment opens at a word too long for it, and holds it whole)
        assert_eq!(runs("SELECT bitbm25.snippet(body, max_num_chars => 5) FROM lw WHERE body ==> 'x' AND id = 1"), long(257));
        assert_eq!(runs("SELECT bitbm25.snippet_positions(body)::text FROM lw WHERE body ==> 'x' AND id = 2"), "{{607,864},{871,872}}");
        let both = |query: &str| runs(&format!("SELECT bitbm25.snippets(body, max_num_chars => 5, sort_by => 'position')::text FROM lw WHERE body ==> '{query}' AND id = 2"));
        assert_eq!(both("x"), format!("{{{},<b>x</b>}}", long(257)));
        assert_eq!(both("x*"), format!("{{{},{},<b>x</b>}}", long(600), long(257)));
    }

    /// A long word marked by its later piece and by a span that matched none of its tokens, through every
    /// function that reads marks, a snippet's scores among them.
    #[pg_test]
    fn long_word_beside_an_empty_span() {
        Spi::run("CREATE TABLE le (body text); INSERT INTO le VALUES (repeat('x', 257)); CREATE INDEX ON le USING bitbm25 (body) WITH (positions = true)").unwrap();
        let long = "x".repeat(257);
        for q in ["x OR ([(* NOT ENCLOSES zz) qq] IN FIRST 9 WORDS)", "([(* NOT ENCLOSES zz) qq] IN FIRST 9 WORDS) OR x*"] {
            for (call, want) in [("highlight", format!("<b>{long}</b>")), ("snippet", format!("<b>{long}</b>")), ("snippets", format!("{{<b>{long}</b>}}")), ("snippet_positions", "{{0,257}}".to_string())] {
                assert_eq!(runs(&format!("SELECT bitbm25.{call}(repeat('x', 257), query => '{q}')::text")), want, "{call}: {q}");
                assert_eq!(runs(&format!("SELECT bitbm25.{call}(body)::text FROM le WHERE body ==> '{q}'")), want, "{call}, bound: {q}");
            }
            let marks = Spi::get_one::<pgrx::JsonB>(&format!("SELECT bitbm25.highlight_info(repeat('x', 257), query => '{q}')->'marks'")).unwrap().unwrap().0;
            assert_eq!((marks.as_array().unwrap().len(), &marks[0][0], &marks[0][1]), (1, &serde_json::json!(0), &serde_json::json!(257)), "{q}");
        }
    }

    /// What fills `$QUERY_PART` and `$QUERY_LABEL`, on our side alone: Lead writes a part in its internal
    /// notation there (`SPAN(BEFORE(a, b))`), so t/033 compares highlights under the default tags.
    #[pg_test]
    fn highlight_parts_and_labels() {
        for (doc, query, label, part) in [
            ("t1", "T1", "t1", "t1"),
            ("t1 t2", "\"t1 t2\"", "t1-t2", "&quot;t1 t2&quot;"),
            ("email", "email*", "matches-email", "MATCHES email.*"),
            ("t1", "t2~1", "t2-1", "t2~1"),
            ("t1", "t0 TO t2", "t0-to-t2", "t0 TO t2"),
            ("b", "b AFTER a", "b-after-a", "b AFTER a"),
            ("fuji apple", "apple OR \"fuji apple\"", "apple fuji-apple", "apple; &quot;fuji apple&quot;"),
            ("été", "été", "ete", "ete"),
            ("東", "東", "", "東"),
        ] {
            let doc = if query.contains("AFTER") { format!("a {doc}") } else { doc.to_string() };
            let got = text(&format!("SELECT bitbm25.highlight('{doc}', '<b class=\"$QUERY_LABEL\" title=\"$QUERY_PART\">', '</b>', '{query}')")).unwrap();
            let tag = format!("<b class=\"{label}\" title=\"{part}\">");
            assert!(got.contains(&tag), "{query} in {doc}: {got}, not {tag}");
        }
    }

    #[pg_test]
    fn highlight_not_excluded() {
        assert_eq!(text("SELECT bitbm25.highlight('a b c', query => 'a OR (b AND NOT c)', tokenizer => 'whitespace')").unwrap(), "<b>a</b> <b>b</b> c");
    }

    #[pg_test]
    fn highlight_one_position_phrase() {
        let got = text("SELECT bitbm25.highlight('abcd', query => '\"abc\"', tokenizer => 'edge_ngram', ngram_min => 1, ngram_max => 3)");
        assert_eq!(got.unwrap(), "<b>abc</b>d");
    }

    #[pg_test]
    fn highlight_stacked_phrase() {
        let got = text("SELECT bitbm25.highlight('xabcx', query => '\"abc\"', tokenizer => 'ngram', ngram_min => 1, ngram_max => 3)");
        assert_eq!(got.unwrap(), "x<b>abc</b>x");
    }

    #[pg_test]
    fn highlight_array() {
        let got = text("SELECT bitbm25.highlight(ARRAY['a b', NULL, 'c a'], query => 'a', tokenizer => 'whitespace')::text");
        assert_eq!(got.unwrap(), "{\"<b>a</b> b\",NULL,\"c <b>a</b>\"}");
    }

    #[pg_test]
    fn highlight_null_inputs() {
        for sql in [
            "SELECT bitbm25.highlight(NULL::text, query => 'a')",
            "SELECT bitbm25.highlight('a', NULL, '</b>', 'a')",
            "SELECT bitbm25.highlight('a', '<b>', NULL, 'a')",
            "SELECT bitbm25.highlight_ansi(NULL, query => 'a')",
            "SELECT bitbm25.highlight_info(NULL, query => 'a')::text",
            "SELECT bitbm25.highlight(NULL::text[], query => 'a')::text",
        ] {
            assert_eq!(text(sql), None, "{sql}");
        }
    }

    #[pg_test]
    fn highlight_no_query() {
        let f = fields("SELECT bitbm25.highlight('a')");
        assert_eq!((f[0].as_str(), id_of(&f)), ("42601", "highlight-no-query"), "{f:?}");
    }

    #[pg_test]
    fn highlight_ansi_bold() {
        assert_eq!(text("SELECT bitbm25.highlight_ansi('a b', query => 'b', tokenizer => 'whitespace')").unwrap(), "a \x1b[1mb\x1b[22m");
        assert_eq!(text("SELECT bitbm25.highlight_ansi('aa bb cc', wrap_to => 3, query => 'bb')").unwrap(), "aa\n\x1b[1mbb\x1b[22m\ncc");
    }

    /// F5: the wrap looked over every mark for one joining two words, word by word (O(words x
    /// marks)), with no interrupt check: 20,000 marked words took seconds and ignored a cancel.
    /// It merges in one pass now, so wrapping costs about what highlighting does.
    #[pg_test]
    fn highlight_ansi_wrap_is_linear() {
        let doc = (0..40_000).map(|i| if i % 2 == 0 { "apple" } else { "pear" }).collect::<Vec<_>>().join(" ");
        let run = |wrap: i32| {
            let t = std::time::Instant::now();
            let out: String = Spi::get_one_with_args("SELECT bitbm25.highlight_ansi($1, $2, query => 'apple')", &[doc.as_str().into(), wrap.into()]).unwrap().unwrap();
            assert_eq!(out.matches("\x1b[1m").count(), 20_000);
            t.elapsed()
        };
        let (plain, wrapped) = (0..3).fold((std::time::Duration::MAX, std::time::Duration::MAX), |(p, w), _| (p.min(run(0)), w.min(run(80))));
        assert!(wrapped < plain * 3 + std::time::Duration::from_millis(500), "wrapping took {wrapped:?}, highlighting {plain:?}");
    }

    /// I2 (fixes-fr1): `merge_touching` counted every term of the mark grown so far for each mark
    /// it joined, so N adjacent distinct tokens took N² steps before the first interrupt check
    /// (8,000 took 747 ms under a 50 ms timeout). highlight_ansi merges the ranges alone, in one
    /// pass: marks that touch cost what marks apart do.
    #[pg_test]
    fn highlight_ansi_touching_marks_are_linear() {
        let words: Vec<String> = (0..20_000).map(|i| (10_000 + i).to_string()).collect();
        let run = |doc: &str, marks: usize| {
            let t = std::time::Instant::now();
            let out: String = Spi::get_one_with_args("SELECT bitbm25.highlight_ansi($1, 80, query => 'MATCHES .*', tokenizer => 'regex', regex_pattern => '[0-9]{5}')", &[doc.into()]).unwrap().unwrap();
            assert_eq!(out.matches("\x1b[1m").count(), marks);
            t.elapsed()
        };
        let (touching, apart) = (words.concat(), words.join(" "));
        let (t, a) = (0..3).fold((std::time::Duration::MAX, std::time::Duration::MAX), |(t, a), _| (t.min(run(&touching, 1)), a.min(run(&apart, words.len()))));
        assert!(t < a * 3 + std::time::Duration::from_millis(200), "20,000 touching marks took {t:?}, apart {a:?}");
    }

    /// Finding 2 (fixes-fr2): a highlight's heap had no bound, so a document large enough for its
    /// marks to outgrow memory aborted the backend (an infallible allocation) or met the OOM
    /// killer (an allocation overcommitted). A call whose heap bound passes
    /// `bitbm25.highlight_memory_limit` is refused before it allocates: 53400, naming the setting.
    /// Each highlight function alike, standalone and bound to a `==>`; under the default the same
    /// calls give their whole results, and give them again once the setting is reset.
    #[pg_test]
    fn highlight_refused_past_its_memory_limit() {
        let doc = "a b ".repeat(50_000);
        Spi::run(&format!("CREATE TABLE hb (body text); INSERT INTO hb VALUES ('{doc}'); CREATE INDEX hb_idx ON hb USING bitbm25 (body)")).unwrap();
        let calls = [
            ("highlight", "SELECT length(bitbm25.highlight(body, query => 'a'))::text FROM hb"),
            ("highlight of an array", "SELECT array_length(bitbm25.highlight(ARRAY[body, body], query => 'a'), 1)::text FROM hb"),
            ("highlight_ansi", "SELECT length(bitbm25.highlight_ansi(body, 80, query => 'a'))::text FROM hb"),
            ("highlight_info", "SELECT jsonb_array_length(bitbm25.highlight_info(body, query => 'a')->'marks')::text FROM hb"),
            ("snippet", "SELECT length(bitbm25.snippet(body, query => 'a'))::text FROM hb"),
            ("bound highlight", "SELECT length(bitbm25.highlight(body))::text FROM hb WHERE body ==> 'a'"),
        ];
        let mut wrong = Vec::new();
        for (what, sql) in calls {
            let whole = outcome(sql);
            if whole.starts_with("ERROR") || whole == "(null)" {
                wrong.push(format!("{what} under the default: {whole}"));
            }
            match Spi::run("SET bitbm25.highlight_memory_limit = '1MB'") {
                Err(e) => wrong.push(format!("{what}: SET bitbm25.highlight_memory_limit: {e}")),
                Ok(()) => {
                    let refused = outcome(sql);
                    Spi::run("RESET bitbm25.highlight_memory_limit").unwrap();
                    if !(refused.starts_with("ERROR 53400: ") && refused.contains("bitbm25.highlight_memory_limit")) {
                        wrong.push(format!("{what} under 1MB: got {refused:?}, want ERROR 53400 naming bitbm25.highlight_memory_limit"));
                    }
                }
            }
            let again = outcome(sql);
            if again != whole {
                wrong.push(format!("{what} after the reset: {again:?}, before {whole:?}"));
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    /// Fix round 3, Important 1: an English document of a few megabytes, which 98eb1cb highlighted
    /// with about 14 bytes of heap per byte, is served under the default
    /// `bitbm25.highlight_memory_limit` by each highlight function (before: refused, its analyzer's
    /// worst case of a token per byte past the limit). A document whose real tokens pass a limit is
    /// still refused under it: the same document under 64MB.
    #[pg_test]
    fn highlight_serves_documents_of_a_few_megabytes() {
        let para = "The river runs past the old mill and under the stone bridge, where children stop to watch the boats go by. \
                    In the spring the water rises over the banks, and the farmers move their sheep to the higher fields until it falls again. \
                    Nobody remembers who built the bridge, but every winter someone climbs down to clear the ice from its arches before the river freezes. ";
        let n = 3_500_000 / para.len() + 1;
        Spi::run(&format!("CREATE TABLE hm (id int, body text); INSERT INTO hm VALUES (1, repeat('{para}', {n})); CREATE INDEX hm_idx ON hm USING bitbm25 (body)")).unwrap();
        // 'river' twice a paragraph; marks merged in highlight_info and ANSI are as many
        let rivers = 2 * n;
        let calls = [
            ("highlight", "SELECT (length(bitbm25.highlight(body, query => 'river')) - length(body)) / length('<b></b>') FROM hm", rivers.to_string()),
            ("highlight_ansi", "SELECT (length(bitbm25.highlight_ansi(body, 0, query => 'river')) - length(body)) / 9 FROM hm", rivers.to_string()),
            ("highlight_info", "SELECT jsonb_array_length(bitbm25.highlight_info(body, query => 'river')->'marks') FROM hm", rivers.to_string()),
            ("snippet", "SELECT bitbm25.snippet(body, query => 'river') LIKE '%<b>river</b>%' FROM hm", "true".to_string()),
            ("bound highlight", "SELECT (length(bitbm25.highlight(body)) - length(body)) / length('<b></b>') FROM hm WHERE body ==> 'river'", rivers.to_string()),
        ];
        let mut wrong = Vec::new();
        for (what, sql, want) in &calls {
            let got = outcome(&format!("SELECT ({sql})::text"));
            if got != *want {
                wrong.push(format!("{what} of {} bytes under the default limit: {got}, want {want}", n * para.len()));
            }
        }
        Spi::run("SET bitbm25.highlight_memory_limit = '64MB'").unwrap();
        for (what, sql, _) in &calls {
            let refused = outcome(&format!("SELECT ({sql})::text"));
            if !(refused.starts_with("ERROR 53400: ") && refused.contains("bitbm25.highlight_memory_limit")) {
                wrong.push(format!("{what} under 64MB: got {refused:?}, want ERROR 53400 naming bitbm25.highlight_memory_limit"));
            }
        }
        Spi::run("RESET bitbm25.highlight_memory_limit").unwrap();
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    /// The last highlight call's heap as its budget counted it (`functions::LAST_HEAP`).
    #[pg_extern]
    fn test_last_highlight_heap() -> i64 {
        crate::functions::LAST_HEAP.with(|h| h.get()) as i64
    }

    /// Finding 2 (fixes-fr2): what each output allocates, measured (`measure_heap_scope`: the
    /// backend's Rust heap; Postgres's own memory errors cleanly), stays within what its budget
    /// counted for the call (the engine's bound and charges with the output's costs, and a
    /// snippet's HTML) on documents built to reach it: one-letter tokens marked by a term, a
    /// pattern, a phrase and a proximity, tags filling each mark's parts, wrapped ANSI, JSON,
    /// every fragment of the snippets, positions, and an array of many elements.
    #[pg_test]
    fn highlight_heap_within_what_its_budget_counts() {
        let letters: String = (0..60_000).map(|i| ["a ", "b ", "c "][i % 3]).collect();
        Spi::run(&format!("CREATE TABLE hp (body text, parts text[]); INSERT INTO hp VALUES ('{letters}', (SELECT array_agg('a b c ' || g) FROM generate_series(1, 5000) g))")).unwrap();
        let q = "query => 'a OR b* OR \"a b\" OR a NEAR/3 c', tokenizer => 'whitespace'";
        let calls = [
            ("tags", format!("SELECT length(bitbm25.highlight(body, '<b title=\"$QUERY_PART $QUERY_LABEL\">', '</b>', {q}))::text FROM hp")),
            ("array", format!("SELECT array_length(bitbm25.highlight(parts, '<b title=\"$QUERY_PART\">', '</b>', {q}), 1)::text FROM hp")),
            ("ansi", format!("SELECT length(bitbm25.highlight_ansi(body, 40, {q}))::text FROM hp")),
            ("info", format!("SELECT length(bitbm25.highlight_info(body, {q})::text)::text FROM hp")),
            ("snippets", "SELECT array_length(bitbm25.snippets(body, max_num_chars => 10, \"limit\" => 0, query => 'a OR b* OR \"a b\"'), 1)::text FROM hp".to_string()),
            ("positions", format!("SELECT array_length(bitbm25.snippet_positions(body, query => 'a OR b*'), 1)::text FROM hp")),
        ];
        let (mut wrong, mut seen) = (Vec::new(), Vec::new());
        for (what, sql) in &calls {
            let base = Spi::get_one::<i64>("SELECT live FROM bitbm25.measure_heap_scope(true)").unwrap().unwrap();
            let got = outcome(sql);
            let peak = Spi::get_one::<i64>("SELECT peak FROM bitbm25.measure_heap_scope(false)").unwrap().unwrap();
            let counted = Spi::get_one::<i64>("SELECT tests.test_last_highlight_heap()").unwrap().unwrap();
            let used = peak - base;
            seen.push(format!("{what}: {got}, used {used}, counted {counted} ({:.1}x)", counted as f64 / used.max(1) as f64));
            if got.starts_with("ERROR") || used > counted {
                wrong.push(format!("{what}: {got}, used {used} past the {counted} its budget counted"));
            }
        }
        assert!(wrong.is_empty(), "{}\nevery call: {}", wrong.join("\n"), seen.join("\n"));
    }

    /// fixes-fr6 M1: a closing tag's placeholders were charged as if filled, but only the opening
    /// tag is filled (`render_tags`): at 64kB, twelve marks with a closing tag of 100 literal
    /// `$QUERY_PART`s were refused. Served now, the closing tag as written; an opening tag's
    /// placeholders are still filled.
    #[pg_test]
    fn literal_closing_tag_charged_as_written() {
        let end = "$QUERY_PART".repeat(100);
        Spi::run("SET bitbm25.highlight_memory_limit = '64kB'").unwrap();
        let closing = outcome("SELECT bitbm25.highlight(repeat('a ', 12), '<b>', repeat('$QUERY_PART', 100), query => 'a')");
        let opening = outcome("SELECT bitbm25.highlight('a b', repeat('$QUERY_PART', 2), '</b>', query => 'a')");
        let both = outcome("SELECT bitbm25.highlight('a b', '<b title=\"$QUERY_PART\">', '$QUERY_PART</b>', query => 'a')");
        Spi::run("RESET bitbm25.highlight_memory_limit").unwrap();
        let want = format!("<b>a{end} ").repeat(12);
        assert_eq!(closing, want, "a literal closing tag under 64kB");
        assert!(!opening.starts_with("ERROR") && !opening.contains("$QUERY_PART"), "an opening tag's placeholders filled: {opening}");
        // the same placeholder in both: the opening tag's filled, the closing tag's as written
        assert!(both.starts_with("<b title=\"") && !both.starts_with("<b title=\"$") && both.matches("$QUERY_PART").count() == 1 && both.contains("a$QUERY_PART</b>"), "the same placeholder in both tags: {both}");
    }

    /// fixes-fr6 I1: an array's preparation reserved a slice for every element, NULL or not, and
    /// another for every element again, before the limit was consulted, and held both through the
    /// highlight uncharged: at 64kB, an array of 10,000 NULLs reserved 320,000 bytes before its
    /// refusal. Both entry points, standalone and bound, at 64kB: 10,000 NULLs, with and without
    /// one present element, are refused 53400 (their 24-byte output slots alone pass it), and
    /// 100 NULLs with one present element are served; the call's Rust heap peak (measured, not
    /// only its SQLSTATE) stays within the limit every time. fixes-fr7 I1: 4,096 empty strings,
    /// whose slices take the 64kB exactly, passed the check of the slices alone and held them
    /// while the refusal (their output slots pass the limit) built its diagnostic: they are
    /// refused before the slices are held.
    #[pg_test]
    fn array_preparation_within_its_limit() {
        Spi::run("CREATE TABLE hn (body text); INSERT INTO hn VALUES ('a b'); CREATE INDEX hn_idx ON hn USING bitbm25 (body)").unwrap();
        let nulls = ["NULL"; 23].join(", ");
        let arrays = [
            ("10,000 NULLs", "array_fill(NULL::text, ARRAY[10000])", None),
            ("10,000 NULLs and one present", "array_fill(NULL::text, ARRAY[10000]) || ARRAY['a b']", None),
            ("100 NULLs and one present", "array_fill(NULL::text, ARRAY[100]) || ARRAY['a b']", Some("1")),
            ("4,096 empty strings", "array_fill(''::text, ARRAY[4096])", None),
        ];
        let mut wrong = Vec::new();
        for (what, array, served) in arrays {
            let calls = [
                ("highlight", format!("SELECT coalesce(array_length(array_remove(bitbm25.highlight({array}, '<b>', '</b>', query => 'a'), NULL), 1), 0)::text")),
                ("highlight_bound", format!("SELECT coalesce(array_length(array_remove(bitbm25.highlight_bound({array}, '<b>', '</b>', ARRAY['a'], 'hn_idx'::regclass, 1::int2, NULL, {nulls}), NULL), 1), 0)::text")),
            ];
            for (entry, sql) in &calls {
                Spi::run("SET bitbm25.highlight_memory_limit = '64kB'").unwrap();
                let base = Spi::get_one::<i64>("SELECT live FROM bitbm25.measure_heap_scope(true)").unwrap().unwrap();
                let got = outcome(sql);
                let peak = Spi::get_one::<i64>("SELECT peak FROM bitbm25.measure_heap_scope(false)").unwrap().unwrap();
                Spi::run("RESET bitbm25.highlight_memory_limit").unwrap();
                let used = peak - base;
                let ok = match served {
                    Some(want) => got == want,
                    None => got.starts_with("ERROR 53400: ") && got.contains("bitbm25.highlight_memory_limit"),
                };
                if !ok || used > 64 << 10 {
                    wrong.push(format!("{entry} of {what} at 64kB: {got}, its heap peaked {used} bytes past its start"));
                }
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    /// fixes-fr9: `MATCHES foo.*bar` over a few words is served at 1MB, standalone and bound, where a
    /// regular expression counted 24 MB whatever it was and a call was refused under any smaller
    /// limit; and one of 500 capture groups, over one word of 50 Thai letters, is served under the
    /// default limit and marks the word.
    #[pg_test]
    fn regular_expressions_fit_the_limit() {
        Spi::run("CREATE TABLE hr (body text); INSERT INTO hr VALUES ('a foobar and foo7bar'); CREATE INDEX hr_idx ON hr USING bitbm25 (body)").unwrap();
        Spi::run("SET bitbm25.highlight_memory_limit = '1MB'").unwrap();
        let standalone = outcome("SELECT bitbm25.highlight('a foobar and foo7bar', query => 'MATCHES foo.*bar')");
        let bound = outcome("SELECT bitbm25.highlight(body) FROM hr WHERE body ==> 'MATCHES foo.*bar'");
        Spi::run("RESET bitbm25.highlight_memory_limit").unwrap();
        let want = "a <b>foobar</b> and <b>foo7bar</b>";
        assert_eq!((standalone.as_str(), bound.as_str()), (want, want));
        let groups = outcome(&format!("SELECT bitbm25.highlight('{}', query => 'MATCHES {}|\\b\\w{{50}}\\b', tokenizer => 'whitespace')", "ก".repeat(50), "(a)".repeat(500)));
        assert_eq!(groups, format!("<b>{}</b>", "ก".repeat(50)));
    }

    /// fixes-fr8 item 6 (I1 of the fifth re-check): what a highlight's output counts for a list
    /// is what its reservation takes, for one to three elements too, where a growing vector's
    /// least capacity of four took 64 bytes for a slice charged 16.
    #[pg_test]
    fn reservations_take_what_they_count() {
        for n in 0..=5 {
            let (mut slices, mut slots): (Vec<&str>, Vec<Option<String>>) = (Vec::new(), Vec::new());
            crate::functions::reserve(&mut slices, n, 0);
            crate::functions::reserve(&mut slots, n, 0);
            assert_eq!((slices.capacity(), slots.capacity()), (n, n), "room for {n}");
        }
    }

    /// Finding 4 (fixes-fr2): the engine's merge of touching marks, behind highlight with tags
    /// and highlight_info, polled no interrupt, so a cancel waited for the whole merge. It polls
    /// every 4,096 marks: a cancel at its second poll (`bitbm25.test_cancel_in_expansion`, the
    /// highlight pass) ends the statement as a user's cancel does (57014), and one past its last
    /// poll lets it finish with the whole result.
    #[pg_test]
    fn highlight_merge_polls_for_interrupts() {
        let doc: String = (0..20_000).map(|i| (10_000 + i).to_string()).collect();
        Spi::run(&format!("CREATE TABLE hm (body text); INSERT INTO hm VALUES ('{doc}')")).unwrap();
        let args = "query => 'MATCHES .*', tokenizer => 'regex', regex_pattern => '[0-9]{5}'";
        let calls = [
            ("highlight", format!("SELECT length(bitbm25.highlight(body, {args}))::text FROM hm")),
            ("highlight_info", format!("SELECT jsonb_array_length(bitbm25.highlight_info(body, {args})->'marks')::text FROM hm")),
        ];
        let mut wrong = Vec::new();
        for (what, sql) in &calls {
            for (at, want) in [("highlight:2", "ERROR 57014: canceling statement due to user request"), ("highlight:1000", "")] {
                Spi::run(&format!("SET bitbm25.test_cancel_in_expansion = '{at}'")).unwrap();
                let got = outcome(sql);
                Spi::run("RESET bitbm25.test_cancel_in_expansion").unwrap();
                let ok = if want.is_empty() { got.parse::<u64>().is_ok() } else { got == want };
                if !ok {
                    wrong.push(format!("{what} cancelled at {at}: got {got:?}, want {}", if want.is_empty() { "the whole result" } else { want }));
                }
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    /// I3 (fixes-fr1): a mark that ends or starts inside the whitespace a line break replaces (a
    /// regex or n-gram token can hold whitespace) came after the break in the render, which had
    /// already passed its bytes: "byte range starts at 4 but ends at 2". A break replaces only the
    /// whitespace outside marks: a mark is never split.
    #[pg_test]
    fn highlight_ansi_breaks_beside_marks_holding_whitespace() {
        let ansi = |args: &str| {
            let sql = format!("SELECT bitbm25.highlight_ansi('a   b', 1, {args})");
            Spi::run(&format!(
                "CREATE OR REPLACE FUNCTION pg_temp.ansi_or_error() RETURNS text LANGUAGE plpgsql AS $f$
                 DECLARE r text; BEGIN EXECUTE {} INTO r; RETURN r; EXCEPTION WHEN OTHERS THEN RETURN 'ERROR: ' || SQLERRM; END $f$",
                pgrx::spi::quote_literal(&sql)
            ))
            .unwrap();
            text("SELECT pg_temp.ansi_or_error()").unwrap()
        };
        let got = [
            ansi("query => 'MATCHES a.*', tokenizer => 'regex', regex_pattern => '[a-z] ?'"),
            ansi("query => 'MATCHES .*b', tokenizer => 'regex', regex_pattern => ' ?[a-z]'"),
            ansi("query => 'MATCHES a.*', tokenizer => 'ngram', ngram_min => 2, ngram_max => 2"),
        ];
        assert_eq!(got, ["\x1b[1ma \x1b[22m\nb", "a\n\x1b[1m b\x1b[22m", "\x1b[1ma \x1b[22m\nb"]);
    }

    /// Finding 7 (fixes-fr2): the wrap counted a broken run as gone, but the break keeps the
    /// whitespace a mark holds (I3), so `a   b c` at width 3 with ` b` marked put ` b c`, four
    /// characters, on one line, and a mark's whitespace after a word could push that line past
    /// the width. No line is wider than the width unless it is one word a break can't split (no
    /// whitespace outside a mark), and the marks are the unwrapped render's, whole: marks holding
    /// whitespace before a word, after one, and both (n-grams), at widths 1 to 8.
    #[pg_test]
    fn highlight_ansi_lines_fit_beside_marks_holding_whitespace() {
        let ansi = |doc: &str, width: i32, args: &str| -> String { Spi::get_one_with_args(&format!("SELECT bitbm25.highlight_ansi($1, $2, {args})"), &[doc.into(), width.into()]).unwrap().unwrap() };
        let mut wrong = Vec::new();
        // Codex's case, and the mark's whitespace after a word
        for (doc, width, args, want) in [
            ("a   b c", 3, "query => 'MATCHES .*b', tokenizer => 'regex', regex_pattern => ' ?[a-z]'", "a\n\x1b[1m b\x1b[22m\nc"),
            ("aa b   c", 4, "query => 'MATCHES b.*', tokenizer => 'regex', regex_pattern => '[a-z]+ ?'", "aa\n\x1b[1mb \x1b[22m\nc"),
        ] {
            let got = ansi(doc, width, args);
            if got != want {
                wrong.push(format!("{doc:?} at width {width}: got {got:?}, want {want:?}"));
            }
        }
        // each line of a render as (character, marked), and its marks' texts
        let read = |out: &str| {
            let (mut lines, mut marks, mut on) = (vec![Vec::new()], Vec::<String>::new(), false);
            let mut rest = out;
            while !rest.is_empty() {
                if let Some(r) = rest.strip_prefix("\x1b[1m") {
                    (on, rest) = (true, r);
                    marks.push(String::new());
                } else if let Some(r) = rest.strip_prefix("\x1b[22m") {
                    (on, rest) = (false, r);
                } else {
                    let c = rest.chars().next().unwrap();
                    rest = &rest[c.len_utf8()..];
                    if on {
                        marks.last_mut().unwrap().push(c);
                    }
                    if c == '\n' {
                        lines.push(Vec::new());
                    } else {
                        lines.last_mut().unwrap().push((c, on));
                    }
                }
            }
            (lines, marks)
        };
        // words of a, b and c, one to three spaces apart
        let mut s = 0x2545F4914F6CDD1Du64;
        let mut next = |n: u64| {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            (s % n) as usize
        };
        let mut docs = Vec::new();
        for _ in 0..40 {
            let mut doc = String::new();
            for k in 0..3 + next(5) {
                if k > 0 {
                    doc.push_str(&" ".repeat(1 + next(3)));
                }
                for _ in 0..1 + next(3) {
                    doc.push((b'a' + next(3) as u8) as char);
                }
            }
            docs.push(doc);
        }
        let marks_a = "query => 'MATCHES .*a.*', tokenizer =>";
        let analyzers = [
            ("before", format!("{marks_a} 'regex', regex_pattern => ' ?[a-z]+'")),
            ("after", format!("{marks_a} 'regex', regex_pattern => '[a-z]+ ?'")),
            ("n-gram", format!("{marks_a} 'ngram', ngram_min => 2, ngram_max => 2")),
        ];
        let mut held = 0;
        for doc in &docs {
            for (name, args) in &analyzers {
                let (_, whole) = read(&ansi(doc, 0, args));
                held += whole.iter().filter(|m| m.contains(' ')).count();
                for width in 1..=8 {
                    let out = ansi(doc, width, args);
                    let (lines, marks) = read(&out);
                    for l in lines.iter().filter(|l| l.len() > width as usize && l.iter().any(|&(c, on)| c == ' ' && !on)) {
                        wrong.push(format!("{name}, width {width}, {doc:?}: a line of {} in {out:?}", l.len()));
                    }
                    if marks != whole {
                        wrong.push(format!("{name}, width {width}, {doc:?}: marks {marks:?}, unwrapped {whole:?}"));
                    }
                }
            }
        }
        assert!(held > 100, "{held} marks holding whitespace: a weak test");
        assert!(wrong.is_empty(), "{} wrong ({} renders, {held} marks holding whitespace):\n{}", wrong.len(), 2 + docs.len() * analyzers.len() * 8, wrong.join("\n"));
    }

    /// F6: a highlight whose reservation fails raises ERROR 53200 naming the highlight and its
    /// bytes, never an abort, and the session goes on: the statement succeeds once the engine's
    /// hook (`bitbm25.test_fail_reservation`) is off. One statement per highlight site.
    #[pg_test]
    fn highlight_out_of_memory_is_an_error() {
        let doc = "an apple a day, the apple grower";
        let hl = format!("SELECT bitbm25.highlight('{doc}', query => 'apple OR \"apple grower\"')");
        let snippet = format!("SELECT bitbm25.snippet('{doc}', query => 'apple')");
        for (site, sql) in [("placed", &hl), ("terms", &hl), ("rows", &hl), ("marks", &hl), ("slots", &hl), ("render", &hl), ("tokens", &snippet)] {
            let want = Spi::get_one::<String>(sql).unwrap();
            Spi::run(&format!("SET bitbm25.test_fail_reservation = 'highlight:{site}:1'")).unwrap();
            let f = fields(sql);
            Spi::run("RESET bitbm25.test_fail_reservation").unwrap();
            assert_eq!((f[0].as_str(), f[1].as_str()), ("53200", "out of memory"), "{site}: {f:?}");
            assert!(f[2].starts_with(&format!("bitbm25 highlight of a document of {} bytes", doc.len())), "{site}: {f:?}");
            assert_eq!(Spi::get_one::<String>(sql).unwrap(), want, "{site}: after");
        }
    }


    #[pg_test]
    fn highlight_info_keys() {
        let got = Spi::get_one::<pgrx::JsonB>("SELECT bitbm25.highlight_info('fuji apple', query => 'apple OR \"fuji apple\"')").unwrap().unwrap().0;
        let want = serde_json::json!({"marks": [[0, 10, ["apple", "\"fuji apple\""]]], "parts": ["apple", "\"fuji apple\""], "truncated": false, "read_bytes": 10, "document_bytes": 10});
        assert_eq!(got, want);
    }

    #[pg_test]
    fn no_hooks_until_truncation() {
        assert_eq!(text("SELECT bitbm25.highlight('a b', query => 'a')").unwrap(), "<b>a</b> b");
        assert!(!Spi::get_one::<bool>("SELECT tests.test_fn_hooks_installed()").unwrap().unwrap(), "a highlight that doesn't truncate installs nothing");
        Spi::run("SET client_min_messages = warning").unwrap();
        Spi::run("SELECT bitbm25.highlight(repeat('x', 400000) || ' needle', query => 'nee', tokenizer => 'ngram', ngram_min => 1, ngram_max => 3)").unwrap();
        assert!(Spi::get_one::<bool>("SELECT tests.test_fn_hooks_installed()").unwrap().unwrap(), "a truncation installs the hooks");
    }

    /// Whether the truncation NOTICE's hooks are installed in this backend (ruling R10).
    #[pg_extern]
    fn test_fn_hooks_installed() -> bool {
        crate::functions::hooks_installed()
    }

    // ---- Task A9: binding the statement's query ----

    /// `docs` (body stemmed, tags, meta; positions on), `authors` and `src`, one row each.
    fn bound_tables() {
        Spi::run(
            "CREATE TABLE docs (id int PRIMARY KEY, body text, tags text[], meta jsonb);
             INSERT INTO docs VALUES (1, 'apple pie', '{\"red car\",blue}', '{\"title\": \"Apple pie\"}');
             CREATE INDEX docs_idx ON docs USING bitbm25 (body bitbm25_text_ops (stemmer = 'en'), tags, meta) WITH (positions = true);
             CREATE TABLE authors (id int, bio text);
             INSERT INTO authors VALUES (1, 'apple grower');
             CREATE INDEX authors_idx ON authors USING bitbm25 (bio);
             CREATE TABLE src (id int);
             INSERT INTO src VALUES (1)",
        )
        .unwrap();
    }

    /// The binding decision of the statement's highlight calls (ruling R29): `unbound`, or
    /// `<queries>|<index>|<attno>|<path>`; one decision, however often planning asked.
    fn decision(sql: &str) -> String {
        decision_typed(sql, "{}")
    }

    fn decision_typed(sql: &str, types: &str) -> String {
        let q = format!("SELECT tests.test_fn_bindings({}, {})::text", pgrx::spi::quote_literal(sql), pgrx::spi::quote_literal(types));
        let v: serde_json::Value = serde_json::from_str(&Spi::get_one::<String>(&q).unwrap().unwrap()).unwrap();
        let mut seen: Vec<String> = v["decisions"].as_array().unwrap().iter().map(|d| match d.as_str() {
            Some(s) => s.to_string(),
            None => format!("{}|{}|{}|{}", d["queries"].as_array().unwrap().iter().map(|q| q.as_str().unwrap().to_string()).collect::<Vec<_>>().join(","), d["index"].as_str().unwrap(), d["attno"], d["path"]),
        }).collect();
        seen.dedup();
        assert_eq!(seen.len(), 1, "one decision for {sql}: {seen:?} (error {:?})", v["error"]);
        seen.pop().unwrap()
    }

    const BOUND: &str = "apple|docs_idx|1|null";

    fn runs(sql: &str) -> String {
        text(sql).unwrap_or_else(|| panic!("no row from {sql}"))
    }

    #[pg_test]
    fn bound_search_places() {
        bound_tables();
        let hl = "bitbm25.highlight";
        let plain = format!("SELECT {hl}(body) FROM docs WHERE body ==> 'apple'");
        assert_eq!(decision(&plain), BOUND);
        assert_eq!(runs(&plain), "<b>apple</b> pie");
        let grouped = format!("SELECT {hl}(body) FROM docs WHERE body ==> 'apple' GROUP BY body");
        assert_eq!(decision(&grouped), BOUND);
        assert_eq!(runs(&grouped), "<b>apple</b> pie");
        let having = format!("SELECT {hl}(body) FROM docs GROUP BY body HAVING body ==> 'apple'");
        assert_eq!(decision(&having), BOUND);
        assert_eq!(runs(&having), "<b>apple</b> pie");
        let inner = format!("SELECT {hl}(docs.body) FROM docs JOIN authors a ON a.id = docs.id AND docs.body ==> 'apple'");
        assert_eq!(decision(&inner), BOUND);
        assert_eq!(runs(&inner), "<b>apple</b> pie");
        let nullable = format!("SELECT {hl}(a.bio) FROM docs d LEFT JOIN authors a ON a.id = d.id AND a.bio ==> 'apple'");
        assert_eq!(decision(&nullable), "apple|authors_idx|1|null");
        assert_eq!(runs(&nullable), "<b>apple</b> grower");
        assert_eq!(decision(&format!("SELECT {hl}(d.body) FROM docs d LEFT JOIN authors a ON a.id = d.id AND d.body ==> 'apple'")), "unbound", "the preserved side");
        assert_eq!(decision(&format!("SELECT {hl}(d.body) FROM docs d FULL JOIN authors a ON a.id = d.id AND d.body ==> 'apple'")), "unbound");
        assert_eq!(decision(&format!("SELECT {hl}(a.bio) FROM docs d FULL JOIN authors a ON a.id = d.id AND a.bio ==> 'apple'")), "unbound");
        let sub = format!("SELECT {hl}(c.body) FROM (SELECT * FROM docs WHERE body ==> 'apple' OFFSET 0) c");
        assert_eq!(decision(&sub), BOUND);
        assert_eq!(runs(&sub), "<b>apple</b> pie");
        let cte = format!("WITH c AS MATERIALIZED (SELECT * FROM docs WHERE body ==> 'apple') SELECT {hl}(c.body) FROM c");
        assert_eq!(decision(&cte), BOUND);
        assert_eq!(runs(&cte), "<b>apple</b> pie");
        assert_eq!(decision(&format!("WITH c AS MATERIALIZED (SELECT * FROM docs) SELECT {hl}(c1.body) FROM c c1, c c2 WHERE c2.body ==> 'apple'")), "unbound", "two aliases of one CTE");
        assert_eq!(decision(&format!("WITH c AS MATERIALIZED (SELECT * FROM docs) SELECT {hl}(c2.body) FROM c c1, c c2 WHERE c2.body ==> 'apple'")), BOUND);
        let aliases = format!("SELECT {hl}(d1.body) FROM docs d1, docs d2 WHERE d2.body ==> 'apple'");
        assert_eq!(decision(&aliases), "unbound");
        assert_eq!(id_of(&fields(&aliases)), "highlight-no-query");
        assert_eq!(decision(&format!("SELECT {hl}(body) FROM docs JOIN authors USING (id) JOIN docs d2 USING (body) WHERE body ==> 'apple'")), BOUND, "a USING column");
        let update = format!("UPDATE docs SET id = id WHERE body ==> 'apple' RETURNING {hl}(body)");
        assert_eq!(decision(&update), BOUND);
        assert_eq!(runs(&update), "<b>apple</b> pie");
        assert_eq!(decision(&format!("MERGE INTO docs USING src ON docs.id = src.id AND docs.body ==> 'apple' WHEN MATCHED THEN UPDATE SET id = docs.id RETURNING {hl}(docs.body)")), BOUND);
        assert_eq!(decision(&format!("MERGE INTO docs USING src ON docs.id = src.id AND docs.body ==> 'apple' WHEN MATCHED THEN UPDATE SET id = docs.id WHEN NOT MATCHED BY SOURCE THEN DELETE RETURNING {hl}(docs.body)")), BOUND);
        assert_eq!(decision(&format!("MERGE INTO docs USING src ON docs.id = src.id WHEN MATCHED AND docs.body ==> 'apple' THEN UPDATE SET id = docs.id RETURNING {hl}(docs.body)")), BOUND);
        assert_eq!(decision(&format!("INSERT INTO docs VALUES (1, 'x') ON CONFLICT (id) DO UPDATE SET id = excluded.id WHERE docs.body ==> 'apple' RETURNING {hl}(docs.body)")), BOUND);
        let exists = format!("SELECT {hl}(body) FROM docs WHERE EXISTS (SELECT 1 FROM authors a WHERE a.id = docs.id AND docs.body ==> 'apple')");
        assert_eq!(decision(&exists), BOUND);
        assert_eq!(runs(&exists), "<b>apple</b> pie");
        assert_eq!(decision(&format!("SELECT {hl}(body) FROM docs WHERE id IN (SELECT a.id FROM authors a WHERE docs.body ==> 'apple')")), BOUND);
        assert_eq!(decision(&format!("SELECT {hl}(body) FROM docs WHERE EXISTS (SELECT 1 FROM authors a WHERE a.id = docs.id AND docs.body ==> 'apple' OFFSET 0)")), BOUND);
        assert_eq!(decision(&format!("SELECT {hl}(body) FROM docs WHERE (SELECT docs.body ==> 'apple')")), "unbound");
    }

    /// Every row a scan returns has its match marked (spec "Exactness": the highlight's Matcher
    /// is the recheck's).
    #[pg_test]
    fn scan_rows_always_marked() {
        Spi::run("CREATE TABLE sr (id int, body text); INSERT INTO sr SELECT g, (SELECT string_agg('t' || ((g * 7 + k * 13) % 11), ' ') FROM generate_series(1, 8) k) FROM generate_series(1, 300) g; CREATE INDEX sr_idx ON sr USING bitbm25 (body) WITH (positions = true)").unwrap();
        let mut s = 0x9E3779B97F4A7C15u64;
        let mut next = |n: u64| {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s % n
        };
        let (mut rows, mut queries) = (0, 0);
        for _ in 0..200 {
            let t = |next: &mut dyn FnMut(u64) -> u64| format!("t{}", next(11));
            let q = match next(6) {
                0 => format!("\"{} {}\"", t(&mut next), t(&mut next)),
                1 => format!("t{}*", next(2)),
                2 => format!("{} OR {}", t(&mut next), t(&mut next)),
                3 => format!("{} AND {}", t(&mut next), t(&mut next)),
                4 => format!("{} NEAR/2 {}", t(&mut next), t(&mut next)),
                _ => t(&mut next),
            };
            let sql = format!("SELECT count(*) FILTER (WHERE bitbm25.highlight(body) = body), count(*) FROM sr WHERE body ==> {}", pgrx::spi::quote_literal(&q));
            let (unmarked, n) = Spi::get_two::<i64, i64>(&sql).unwrap();
            assert_eq!(unmarked, Some(0), "{q}: a returned row unmarked");
            rows += n.unwrap();
            queries += 1;
        }
        assert!(rows > 1_000 && queries == 200, "{rows} rows: a weak test");
    }

    #[pg_test]
    fn bound_not_excluded() {
        bound_tables();
        assert_eq!(decision("SELECT bitbm25.highlight(body) FROM docs WHERE NOT (body ==> 'pie') AND body ==> 'apple'"), BOUND);
        assert_eq!(decision("SELECT bitbm25.highlight(body) FROM docs WHERE (body ==> 'apple') IS FALSE"), "unbound");
        assert_eq!(decision("SELECT bitbm25.highlight(body) FROM docs WHERE NOT EXISTS (SELECT 1 FROM authors a WHERE a.id = docs.id AND docs.body ==> 'apple')"), "unbound");
    }

    #[pg_test]
    fn bound_several_or() {
        bound_tables();
        assert_eq!(runs("SELECT bitbm25.highlight(body) FROM docs WHERE body ==> 'apple' AND body ==> 'pie'"), "<b>apple</b> <b>pie</b>");
    }

    #[pg_test]
    fn bound_array_and_jsonb() {
        bound_tables();
        assert_eq!(runs("SELECT bitbm25.highlight(tags)::text FROM docs WHERE tags ==> 'red'"), "{\"<b>red</b> car\",blue}");
        let j = "SELECT bitbm25.highlight(meta->>'title') FROM docs WHERE meta->>'title' ==> 'apple'";
        assert_eq!(decision(j), "apple|docs_idx|3|[\"title\"]");
        assert_eq!(runs(j), "<b>Apple</b> pie");
    }

    #[pg_test]
    fn bound_explicit_query_takes_field_analysis() {
        bound_tables();
        Spi::run("INSERT INTO docs VALUES (2, 'run')").unwrap();
        assert_eq!(runs("SELECT bitbm25.highlight(body, query => 'running') FROM docs WHERE id = 2"), "<b>run</b>");
        assert_eq!(runs("SELECT bitbm25.highlight('run', query => 'running')"), "run");
    }

    #[pg_test]
    fn bound_options_conflict() {
        bound_tables();
        let f = fields("SELECT bitbm25.highlight(body, stemmer => 'fr') FROM docs WHERE body ==> 'apple'");
        assert_eq!((f[0].as_str(), id_of(&f)), ("22023", "highlight-options-conflict"), "{f:?}");
        assert_eq!(runs("SELECT bitbm25.highlight(body, stemmer => 'en') FROM docs WHERE body ==> 'apple'"), "<b>apple</b> pie");
    }

    /// F3: a jsonb sub-field document matched a jsonb column's index only, never an expression
    /// index on the sub-field itself: unbound, the call raised highlight-no-query. It binds to
    /// that index as its text field.
    #[pg_test]
    fn bound_jsonb_subfield_expression_index() {
        Spi::run("CREATE TABLE jx (id int, meta jsonb); INSERT INTO jx VALUES (1, '{\"title\": \"Apple pie\"}'); CREATE INDEX jx_idx ON jx USING bitbm25 ((meta->>'title'))").unwrap();
        let sql = "SELECT bitbm25.highlight(meta->>'title') FROM jx WHERE meta->>'title' ==> 'apple'";
        assert_eq!(decision(sql), "apple|jx_idx|1|null");
        assert_eq!(runs(sql), "<b>Apple</b> pie");
    }

    /// C1 (fixes-fr1): a column or expression key matched the document whatever its opclass, so
    /// a keyword key's four bytes of options were read as a text field's, and the backend died
    /// (SIGBUS). Only a text field holds a document: a keyword key is passed over, for the jsonb
    /// column beside it, or for the text key on the same column (planning binds it; the scan then
    /// refuses the `==>` there, as it does without a highlight).
    #[pg_test]
    fn bound_passes_over_keys_that_are_not_text_fields() {
        Spi::run(
            "CREATE TABLE jk (meta jsonb);
             INSERT INTO jk VALUES ('{\"title\": \"running fast\"}');
             CREATE INDEX jk_json ON jk USING bitbm25 ((meta->>'title') bitbm25_keyword_ops, meta);
             CREATE TABLE jc (body text);
             INSERT INTO jc VALUES ('running fast');
             CREATE INDEX jc_two ON jc USING bitbm25 (body bitbm25_keyword_ops, body)",
        )
        .unwrap();
        let json = "SELECT bitbm25.highlight(meta->>'title') FROM jk WHERE meta->>'title' ==> 'running'";
        assert_eq!(runs(json), "<b>running</b> fast");
        assert_eq!(decision(json), "running|jk_json|2|[\"title\"]");
        let column = "SELECT bitbm25.highlight(body) FROM jc WHERE body ==> 'running'";
        assert_eq!(decision(column), "running|jc_two|2|null");
        assert_eq!(Spi::get_one::<i32>("SELECT 1").unwrap(), Some(1), "the backend that planned them lives on");
    }

    /// C3 (fixes-fr1): with a jsonb column and an expression on its sub-field in one index, the
    /// highlight took whichever key came first, while the scan answers from the expression (an
    /// exact text field before a jsonb path, `target_of`). Both orders highlight with the
    /// expression's stemmer.
    #[pg_test]
    fn bound_jsonb_subfield_prefers_the_expression_key() {
        Spi::run(
            "CREATE TABLE ja (meta jsonb); INSERT INTO ja VALUES ('{\"title\": \"running fast\"}');
             CREATE INDEX ja_idx ON ja USING bitbm25 (meta, (meta->>'title') bitbm25_text_ops (stemmer = 'en'));
             CREATE TABLE jb (meta jsonb); INSERT INTO jb VALUES ('{\"title\": \"running fast\"}');
             CREATE INDEX jb_idx ON jb USING bitbm25 ((meta->>'title') bitbm25_text_ops (stemmer = 'en'), meta)",
        )
        .unwrap();
        for (table, attno) in [("ja", 2), ("jb", 1)] {
            let sql = format!("SELECT bitbm25.highlight(meta->>'title') FROM {table} WHERE meta->>'title' ==> 'run'");
            assert_eq!(runs(&sql), "<b>running</b> fast", "{table}");
            assert_eq!(decision(&sql), format!("run|{table}_idx|{attno}|null"), "{table}");
        }
    }

    /// The value of the one-row, one-column `sql`, `(null)` for no row or a NULL, or
    /// `ERROR <state>: <message>`, so each case of a test reports whichever fails first.
    fn outcome(sql: &str) -> String {
        Spi::run(&format!(
            "CREATE OR REPLACE FUNCTION pg_temp.outcome() RETURNS text LANGUAGE plpgsql AS $f$
             DECLARE r text; s text; m text;
             BEGIN
               EXECUTE {} INTO r;
               RETURN coalesce(r, '(null)');
             EXCEPTION
               WHEN query_canceled THEN
                 GET STACKED DIAGNOSTICS s = RETURNED_SQLSTATE, m = MESSAGE_TEXT;
                 RETURN 'ERROR ' || s || ': ' || m;
               WHEN OTHERS THEN
                 GET STACKED DIAGNOSTICS s = RETURNED_SQLSTATE, m = MESSAGE_TEXT;
                 RETURN 'ERROR ' || s || ': ' || m;
             END $f$",
            pgrx::spi::quote_literal(sql)
        ))
        .unwrap();
        Spi::get_one::<String>("SELECT pg_temp.outcome()").unwrap().unwrap()
    }

    /// Finding 1 (fixes-fr2): the scan, its settings check, join binding and costing took the
    /// first key holding the document whatever its opclass, and when that was a keyword key fell
    /// back to the jsonb column (or, on a plain column, found no field), while the highlight took
    /// the first text key: a keyword key before the text key on one document made them use
    /// different analyzers. One rule binds them all: the first text key holding the document,
    /// else a jsonb key holding it as a path. Every key order answers alike: 20 of 200 rows
    /// match `run` under the text key's English stemmer, the highlight marks `running`, a join
    /// finds the same 20, a second index holding the text key alone agrees on its settings, and
    /// the planner estimates the same rows.
    #[pg_test]
    fn one_binding_rule_in_every_key_order() {
        let (sub, kw, en) = ("(meta->>'title')", "bitbm25_keyword_ops", "bitbm25_text_ops (stemmer = 'en')");
        // (table, its document, its keys, the text key's attno)
        let cases = [
            ("o1", "meta->>'title'", format!("{sub} {kw}, {sub} {en}, meta"), 2),
            ("o2", "meta->>'title'", format!("{sub} {en}, {sub} {kw}, meta"), 1),
            ("o3", "meta->>'title'", format!("meta, {sub} {kw}, {sub} {en}"), 3),
            ("o4", "body", format!("body {kw}, body {en}"), 2),
            ("o5", "body", format!("body {en}, body {kw}"), 1),
        ];
        Spi::run("CREATE TABLE q (w text); INSERT INTO q VALUES ('run')").unwrap();
        let rows = "SELECT CASE WHEN g % 10 = 0 THEN 'running fast' ELSE 'walking slow' END AS body FROM generate_series(1, 200) g";
        for (t, doc, keys, _) in &cases {
            let (col, value) = if doc.starts_with("meta") { ("meta jsonb", "jsonb_build_object('title', body)") } else { ("body text", "body") };
            Spi::run(&format!("CREATE TABLE {t} ({col}); INSERT INTO {t} SELECT {value} FROM ({rows}) r; CREATE INDEX {t}_idx ON {t} USING bitbm25 ({keys}); ANALYZE {t}")).unwrap();
        }
        let estimate = |t: &str, doc: &str| {
            let plan = Spi::get_one::<pgrx::Json>(&format!("EXPLAIN (FORMAT JSON) SELECT 1 FROM {t} WHERE {doc} ==> 'run'")).unwrap().unwrap().0;
            plan[0]["Plan"]["Plan Rows"].as_f64().unwrap()
        };
        let reference = estimate("o5", "body");
        let mut wrong = Vec::new();
        let mut check = |what: String, got: String, want: &str| {
            if got != want {
                wrong.push(format!("{what}: got {got:?}, want {want:?}"));
            }
        };
        for (t, doc, _, attno) in &cases {
            check(format!("{t} scan"), outcome(&format!("SELECT count(*)::text FROM {t} WHERE {doc} ==> 'run'")), "20");
            check(format!("{t} highlight"), outcome(&format!("SELECT bitbm25.highlight({doc}) FROM {t} WHERE {doc} ==> 'run' LIMIT 1")), "<b>running</b> fast");
            check(format!("{t} highlight binding"), decision(&format!("SELECT bitbm25.highlight({doc}) FROM {t} WHERE {doc} ==> 'run'")), &format!("run|{t}_idx|{attno}|null"));
            check(format!("{t} join"), outcome(&format!("SELECT count(*)::text FROM q JOIN {t} ON {doc} ==> q.w")), "20");
            check(format!("{t} estimate"), estimate(t, doc).to_string(), &reference.to_string());
        }
        // the settings check: a second index holding the text key alone has the same settings
        Spi::run(&format!("CREATE INDEX o1_alone ON o1 USING bitbm25 ({sub} {en}); CREATE INDEX o4_alone ON o4 USING bitbm25 (body {en})")).unwrap();
        for (t, doc) in [("o1", "meta->>'title'"), ("o4", "body")] {
            check(format!("{t} beside a second index"), outcome(&format!("SELECT count(*)::text FROM {t} WHERE {doc} ==> 'run'")), "20");
        }
        assert!(wrong.is_empty(), "{} case(s) bind another key:\n{}", wrong.len(), wrong.join("\n"));
    }

    /// C2 (fixes-fr1): F1 checked R17 for a right side's Var at every level, so a correlated
    /// reference to a level above the call, which Postgres evaluates there for the call as for
    /// the `==>`, was dropped where that level groups or outer-joins it: `apple pie` highlighted
    /// as `apple <b>pie</b>`, or with nothing else bound raised highlight-no-query. Such a
    /// reference binds; a Var moved to the call from another place of its own level (a SubLink,
    /// the WHERE of a level above the call) is still checked there.
    ///
    /// Finding 5 (fixes-fr2): on Postgres 18 a call below a grouped level names that level's
    /// columns through its grouping, which no `==>` names: the document bound nothing (with no
    /// other query, highlight-no-query), and the outer column was named as the grouping's. Each
    /// is the expression its level groups by, so both versions bind and mark alike.
    #[pg_test]
    fn bound_correlated_outer_columns() {
        bound_tables();
        Spi::run("INSERT INTO authors VALUES (2, 'apple')").unwrap();
        let mut wrong = Vec::new();
        let mut check = |what: String, got: String, want: &str| {
            if got != want {
                wrong.push(format!("{what}: got {got:?}, want {want:?}"));
            }
        };
        let sub = |extra: &str| format!("(SELECT bitbm25.highlight(d.body) FROM docs d WHERE d.body ==> a.bio{extra} LIMIT 1)");
        for (from, why) in [("FROM authors a WHERE a.id = 2 GROUP BY a.bio", "grouped"), ("FROM src s LEFT JOIN authors a ON a.id = s.id + 1", "outer-joined")] {
            let both = format!("SELECT {} {from}", sub(" AND d.body ==> 'pie'"));
            check(format!("{why}: {both}"), outcome(&both), "<b>apple</b> <b>pie</b>");
            // the outer column, a level up (`^1`)
            check(format!("{why}, decision: {both}"), decision(&both), "a.bio^1,pie|docs_idx|1|null");
            let alone = format!("SELECT {} {from}", sub(""));
            check(format!("{why}: {alone}"), outcome(&alone), "<b>apple</b> pie");
        }
        // moved across levels: from a level's WHERE to the call in its target list, one level
        // below or two, the column grouped away or on an outer join's nullable side there (R17
        // (b), (c)): only `pie` binds; grouped by the level, the column binds too
        let (from, both) = ("FROM docs d JOIN authors a ON a.id = d.id + 1", "WHERE d.body ==> a.bio AND d.body ==> 'pie'");
        let pie = ("pie|docs_idx|1|null", "apple <b>pie</b>");
        for (sql, why, (decided, marked)) in [
            (format!("SELECT (SELECT bitbm25.highlight(d.body)) {from} {both} GROUP BY d.body"), "R17 (c)", pie),
            (format!("SELECT (SELECT (SELECT bitbm25.highlight(d.body))) {from} {both} GROUP BY d.body"), "R17 (c), two levels below", pie),
            (format!("SELECT (SELECT bitbm25.highlight(d.body)) {from} {both} GROUP BY d.body, a.bio"), "grouped by both", ("a.bio^1,pie|docs_idx|1|null", "<b>apple</b> <b>pie</b>")),
            (format!("SELECT (SELECT bitbm25.highlight(d.body)) FROM docs d LEFT JOIN authors a ON a.id = d.id + 1 {both}"), "R17 (b)", pie),
        ] {
            check(format!("{why}, decision: {sql}"), decision(&sql), decided);
            check(format!("{why}: {sql}"), outcome(&sql), marked);
        }
        assert!(wrong.is_empty(), "{} case(s) wrong:\n{}", wrong.len(), wrong.join("\n"));
    }

    /// F4: candidate indexes were compared without position_gaps, so of two on one column that
    /// differ only there the first by oid bound, whichever the scan used, and a returned row
    /// could go unmarked. They conflict, as indexes differing in other settings do.
    #[pg_test]
    fn bound_options_conflict_on_position_gaps() {
        Spi::run(
            "CREATE TABLE gp (body text); INSERT INTO gp VALUES ('apple pie');
             CREATE INDEX gp_a ON gp USING bitbm25 (body) WITH (positions = true);
             CREATE INDEX gp_b ON gp USING bitbm25 (body) WITH (positions = true, position_gaps = 'preserve')",
        )
        .unwrap();
        let f = fields("SELECT bitbm25.highlight(body) FROM gp WHERE body ==> 'apple'");
        assert_eq!((f[0].as_str(), id_of(&f)), ("42P08", "index-settings-conflict"), "{f:?}");
    }

    #[pg_test]
    fn bound_right_side_levels() {
        bound_tables();
        Spi::run("SET plan_cache_mode = force_generic_plan; PREPARE p(text) AS SELECT bitbm25.highlight(body) FROM docs WHERE body ==> $1").unwrap();
        assert_eq!(decision_typed("SELECT bitbm25.highlight(body) FROM docs WHERE body ==> $1", "{text}"), "$1|docs_idx|1|null");
        assert_eq!(runs("EXECUTE p('apple')"), "<b>apple</b> pie");
        Spi::run("INSERT INTO authors VALUES (2, 'apple')").unwrap();
        let outer = "SELECT (SELECT bitbm25.highlight(d.body) FROM docs d WHERE d.body ==> a.bio LIMIT 1) FROM authors a WHERE a.id = 2";
        assert_eq!(decision(outer), "a.bio^1|docs_idx|1|null");
        assert_eq!(runs(outer), "<b>apple</b> pie");
        assert_eq!(decision("SELECT (SELECT bitbm25.highlight(d.body)) FROM docs d, authors a WHERE d.body ==> a.bio"), "a.bio^1|docs_idx|1|null", "lifted one level");
        assert_eq!(decision("SELECT bitbm25.highlight(d.body) FROM docs d WHERE EXISTS (SELECT 1 FROM authors a WHERE d.body ==> a.bio)"), "unbound", "R17 (a)");
        assert_eq!(decision("SELECT bitbm25.highlight(d.body) FROM docs d JOIN authors a ON d.body ==> a.bio GROUP BY d.body"), "unbound", "R17 (c)");
        assert_eq!(decision("SELECT bitbm25.highlight(d.body) FROM docs d JOIN authors a ON d.body ==> a.bio GROUP BY d.body, a.bio"), "a.bio|docs_idx|1|null");
        assert_eq!(decision("SELECT bitbm25.highlight(d.body) FROM src s LEFT JOIN (docs d JOIN authors a ON d.body ==> a.bio) ON s.id = d.id"), "unbound", "R17 (b)");
    }

    /// `ex_o`, whose index doesn't stem, `ex_b`, whose does (with an array), and the plain `ex_a` and `ex_m`,
    /// for highlights in an EXISTS that Postgres tries as a hashed `= ANY`: it simplifies the EXISTS's WHERE
    /// as if it stood in the query around it, by whose tables a call there was bound.
    fn exists_tables() {
        Spi::run(
            "CREATE TABLE ex_o (id int, body text); CREATE TABLE ex_a (id int); CREATE TABLE ex_b (id int, body text, tags text[]); CREATE TABLE ex_m (m text);
             INSERT INTO ex_o SELECT g, 'Running' FROM generate_series(1, 50) g; INSERT INTO ex_a SELECT generate_series(1, 50);
             INSERT INTO ex_b SELECT g, 'Running fast', '{Running}' FROM generate_series(1, 50) g; INSERT INTO ex_m VALUES ('<b>Running</b> fast');
             CREATE INDEX ex_o_idx ON ex_o USING bitbm25 (body); CREATE INDEX ex_b_idx ON ex_b USING bitbm25 (body, tags) WITH (stemmer = 'en');
             CREATE FUNCTION ex_marked(t text) RETURNS text LANGUAGE sql STABLE RETURN bitbm25.highlight(t, query => 'run');
             CREATE FUNCTION ex_row(d ex_b) RETURNS text LANGUAGE sql STABLE RETURN bitbm25.highlight(d.body, query => 'run');
             CREATE FUNCTION ex_hit(t text, q text) RETURNS text LANGUAGE sql STABLE RETURN bitbm25.highlight(t, query => q);
             CREATE OPERATOR ~> (LEFTARG = text, RIGHTARG = text, FUNCTION = ex_hit);
             ANALYZE ex_o, ex_a, ex_b, ex_m",
        )
        .unwrap();
    }

    fn count(sql: &str) -> i64 {
        Spi::get_one::<i64>(sql).unwrap().unwrap()
    }

    /// The rows of `outer` (its first table `o`) with an EXISTS of `exists`, by the hashed plan, which must
    /// be the plan's; and by the EXISTS as it is (`OFFSET 0`), which must agree.
    fn hashed(outer: &str, exists: &str) -> i64 {
        let of = |end: &str| format!("SELECT count(*) FROM {outer} WHERE o.id < 0 OR EXISTS (SELECT 1 FROM {exists}{end})");
        assert!(plan_of(&of("")).contains("hashed SubPlan"), "{}", plan_of(&of("")));
        let n = count(&of(""));
        assert_eq!(n, count(&of(" OFFSET 0")), "{exists}");
        n
    }

    #[pg_test]
    fn a_highlight_in_an_exists_reads_its_own_table() {
        exists_tables();
        // every function that is bound, over a table with the same number as the outer one
        for test in [
            "bitbm25.highlight(b.body, query => 'run') LIKE '%<b>%'",
            "array_to_string(bitbm25.highlight(b.tags, query => 'run'), ' ') LIKE '%<b>%'",
            "length(bitbm25.highlight_ansi(b.body, query => 'run')) > length(b.body)",
            "bitbm25.highlight_info(b.body, query => 'run') -> 'marks' <> '[]'",
            "bitbm25.snippet(b.body, query => 'run') LIKE '%<b>%'",
            "(bitbm25.snippets(b.body, query => 'run'))[1] LIKE '%<b>%'",
            "bitbm25.snippet_positions(b.body, query => 'run') <> '{}'",
            "b.body ==> 'run' AND bitbm25.highlight(b.body) LIKE '%<b>%'",
            "ex_marked(b.body) LIKE '%<b>%'",
            "ex_row(b) LIKE '%<b>%'",
            "(b.body ~> 'run') LIKE '%<b>%'",
        ] {
            assert_eq!(hashed("ex_o o", &format!("ex_b b WHERE b.id = o.id AND {test}")), 50, "{test}");
        }
        // one that has no index, though the outer table of its number does: read as text is without one
        assert_eq!(hashed("ex_b o", "(SELECT id, body || '' AS body FROM ex_b OFFSET 0) b WHERE b.id = o.id AND bitbm25.highlight(b.body, query => 'run') LIKE '%<b>%'"), 0);
        // numbers that the outer query lacks: past its tables, and past the columns of its join
        let mark = "bitbm25.highlight(b.body, query => 'run') LIKE '%<b>%'";
        assert_eq!(hashed("ex_o o", &format!("ex_a a, ex_b b WHERE a.id = b.id AND a.id = o.id AND {mark}")), 50);
        assert_eq!(hashed("ex_o o", &format!("ex_a a, ex_a a2, ex_a a3, ex_a a4, ex_a a5, ex_a a6, ex_b b WHERE a.id = b.id AND a2.id = a.id AND a3.id = a.id AND a4.id = a.id AND a5.id = a.id AND a6.id = a.id AND a.id = o.id AND {mark}")), 50);
        assert_eq!(hashed("(ex_a o JOIN ex_a o2 USING (id))", &format!("ex_a a, ex_a a2, ex_b b WHERE a.id = b.id AND a2.id = a.id AND a.id = o.id AND {mark}")), 50);
        // the same in a subquery of the text, which no index is asked for
        assert_eq!(hashed("ex_o o", "ex_a a, ex_b b WHERE a.id = b.id AND a.id = o.id AND bitbm25.highlight((SELECT b.body), query => 'fast') LIKE '%<b>%'"), 50);
        // a column of a view's join that was dropped since
        Spi::run(&format!("CREATE TABLE ex_j (id int, extra text); INSERT INTO ex_j SELECT generate_series(1, 50); CREATE VIEW ex_n AS SELECT count(*) FROM ex_j j JOIN ex_a k ON k.id = j.id WHERE j.id < 0 OR EXISTS (SELECT 1 FROM ex_a a, ex_a a2, ex_b b WHERE a.id = b.id AND a2.id = a.id AND a.id = j.id AND {mark}); ALTER TABLE ex_j DROP COLUMN extra")).unwrap();
        assert_eq!(count("SELECT * FROM ex_n"), 50);
        // in an arm of a UNION ALL
        assert_eq!(count(&format!("SELECT count(*) FROM (SELECT EXISTS (SELECT 1 FROM ex_b b WHERE b.id = o.id AND {mark}) AS e, o.body FROM ex_o o UNION ALL SELECT false, '' OFFSET 0) x WHERE e")), 50);
        // planned by itself, with no query around it
        Spi::run("CREATE TYPE ex_pair AS (id int, body text); CREATE FUNCTION ex_text(ex_pair) RETURNS text LANGUAGE sql STABLE AS 'SELECT bitbm25.highlight(($1).body, query => ''running'')'; CREATE CAST (ex_pair AS text) WITH FUNCTION ex_text(ex_pair) AS ASSIGNMENT; CREATE TABLE ex_cast (t text); DO $$ DECLARE p ex_pair := (1, 'Running'); t text := p; BEGIN INSERT INTO ex_cast VALUES (t); END $$").unwrap();
        assert_eq!(runs("SELECT t FROM ex_cast"), "<b>Running</b>");
        // in an EXISTS of an EXISTS
        assert_eq!(hashed("ex_o o", &format!("ex_a a WHERE a.id = o.id AND (a.id < 0 OR EXISTS (SELECT 1 FROM ex_b b WHERE b.id = a.id AND {mark}))")), 50);
        // beside an outer `==>` whose query is a column, which the EXISTS has no such table for; and in a view
        Spi::run("CREATE TABLE ex_q (q text); INSERT INTO ex_q VALUES ('running'); ANALYZE ex_q").unwrap();
        let column = "SELECT count(*) FROM ex_o o, ex_a a1, ex_a a2, ex_q q WHERE a1.id = 1 AND a2.id = 1 AND o.body ==> q.q AND (o.id < 0 OR EXISTS (SELECT 1 FROM ex_b b JOIN ex_a x ON x.id = b.id WHERE b.id = o.id AND b.body ==> 'run' AND bitbm25.highlight(b.body) LIKE '%<b>%'))";
        assert!(plan_of(column).contains("hashed SubPlan"), "{}", plan_of(column));
        assert_eq!(count(column), 50);
        Spi::run(&format!("CREATE VIEW ex_col AS {column}")).unwrap();
        assert_eq!(count("SELECT * FROM ex_col"), 50);
        // the outer table's indexes may disagree: they aren't asked
        Spi::run("CREATE INDEX ex_o_fr ON ex_o USING bitbm25 (body) WITH (stemmer = 'fr')").unwrap();
        assert_eq!(hashed("ex_o o", &format!("ex_b b WHERE b.id = o.id AND {mark}")), 50);
    }

    /// A call that its own query simplifies twice, the second time with outer columns as parameters, keeps
    /// the index it was bound to; and one in a subquery's function is bound where the subquery goes.
    #[pg_test]
    fn a_highlight_simplified_twice_stays_bound() {
        exists_tables();
        assert_eq!(count("SELECT count(*) FROM ex_b o WHERE (SELECT a.id FROM ex_a a WHERE a.id = o.id GROUP BY a.id HAVING bitbm25.highlight(o.body, query => 'run') LIKE '%<b>%') IS NOT NULL"), 50, "HAVING that moves to WHERE");
        assert_eq!(count("SELECT count(*) FROM (SELECT (SELECT string_agg(x, '') FROM ex_a a, LATERAL unnest(bitbm25.snippets(o.body)) x WHERE a.id = o.id) AS s FROM ex_b o WHERE o.body ==> 'run' OFFSET 0) t WHERE s LIKE '%<b>%'"), 50, "a function in FROM");
        assert_eq!(count("SELECT count(*) FROM ex_o p, LATERAL (SELECT s.x FROM ex_b d, LATERAL (SELECT x FROM unnest(ARRAY[bitbm25.highlight(d.body, query => 'run')]) x) s OFFSET 0) q WHERE q.x LIKE '%<b>%'"), 2500, "one in a subquery that is pulled up");
        // subqueries of an expression, and a clause pushed down into a subquery in FROM
        assert_eq!(count("WITH c AS MATERIALIZED (SELECT bitbm25.highlight(body) AS h FROM ex_b WHERE body ==> 'run') SELECT count(*) FROM c WHERE h LIKE '%<b>%'"), 50);
        assert_eq!(count("SELECT count(*) FROM (SELECT (SELECT bitbm25.highlight(b.body) FROM ex_b b WHERE b.body ==> 'run' AND b.id = o.id) AS h FROM ex_o o OFFSET 0) x WHERE h LIKE '%<b>%'"), 50);
        assert_eq!(count("SELECT (SELECT count(*) FROM (SELECT DISTINCT id, body FROM ex_b) x WHERE bitbm25.highlight(x.body, query => 'run') LIKE '%<b>%')"), 50);
        // the functions that this needs a planner support function of
        assert_eq!(count("SELECT count(*) FROM pg_proc WHERE pronamespace = 'bitbm25'::regnamespace AND proname ~ '^(highlight|snippet).*_bound$' AND prosupport = 'bitbm25_highlight_support'::regproc"), 7);
    }

    /// The outer query's own highlights keep their table's index beside such an EXISTS, whose table has
    /// the same number and column; and the outer table's in the EXISTS, computed outside it, get theirs.
    #[pg_test]
    fn a_highlight_beside_an_exists_reads_its_own_table() {
        exists_tables();
        let exists = "EXISTS (SELECT 1 FROM ex_o b WHERE b.id = o.id AND bitbm25.highlight(b.body, query => 'run') LIKE '%<b>%')";
        let marked = "<b>Running</b> fast";
        for own in ["bitbm25.highlight(o.body, query => 'run')", "ex_row(o)", "ex_marked(o.body)", "(o.body ~> 'run')"] {
            let cte = format!("WITH c AS MATERIALIZED (SELECT 7 AS id) SELECT {own} AS h FROM ex_b o, c WHERE o.id = c.id AND (o.id = 7 OR {exists})");
            let listed = format!("SELECT {exists}::text || {own} AS h FROM ex_b o WHERE o.id = 7 AND ({own} LIKE '%<b>%' OR {exists})");
            assert_eq!(runs(&cte), marked, "{own}");
            assert_eq!(runs(&listed), format!("false{marked}"), "{own}");
            Spi::run(&format!("CREATE OR REPLACE VIEW ex_c AS {cte}; CREATE OR REPLACE VIEW ex_l AS {listed}")).unwrap();
            assert_eq!((runs("SELECT * FROM ex_c"), runs("SELECT * FROM ex_l")), (marked.to_string(), format!("false{marked}")), "{own}, in a view");
        }
        // with a `==>` whose query is a column, in a view too
        Spi::run("CREATE TABLE ex_q (q text); INSERT INTO ex_q VALUES ('run')").unwrap();
        let own = format!("SELECT bitbm25.highlight(o.body) AS h, {exists} AS e FROM ex_b o, ex_q q WHERE o.id = 7 AND o.body ==> q.q");
        assert_eq!(runs(&own), marked);
        Spi::run(&format!("CREATE VIEW ex_own AS {own}")).unwrap();
        assert_eq!(runs("SELECT h FROM ex_own"), marked);
        // the same after a subquery was planned, beside an EXISTS that searches and highlights nothing
        Spi::run("CREATE VIEW ex_late AS WITH c AS MATERIALIZED (SELECT 7 AS id) SELECT bitbm25.highlight(o.body) AS h FROM ex_b o, c, ex_q q WHERE o.id = c.id AND o.body ==> q.q AND (o.id = 7 OR EXISTS (SELECT 1 FROM ex_o b WHERE b.id = o.id AND b.body ==> 'running'))").unwrap();
        assert_eq!(runs("SELECT h FROM ex_late"), marked);
        // an EXISTS with no highlight, over a join column that has no plain form
        assert_eq!(count("SELECT count(h) FROM (SELECT bitbm25.highlight(o.body, query => 'run') AS h, EXISTS (SELECT 1 FROM ex_a x WHERE x.id = j.id) FROM ex_b o LEFT JOIN ((SELECT id + 1 AS id FROM ex_a) s LEFT JOIN (SELECT 1::bigint AS id) b USING (id)) j ON j.id = o.id OFFSET 0) x WHERE h LIKE '%<b>%'"), 50);
        // the outer table's, outside: with its query, with the `==>` around it, and a level down
        assert_eq!(hashed("ex_b o", "ex_m m WHERE m.m = bitbm25.highlight(o.body, query => 'run')"), 50);
        let around = "SELECT count(*) FROM ex_b o WHERE o.body ==> 'run' AND (o.id < 0 OR EXISTS (SELECT 1 FROM ex_m m WHERE m.m = bitbm25.highlight(o.body)))";
        assert!(plan_of(around).contains("hashed SubPlan"), "{}", plan_of(around));
        assert_eq!(count(around), 50);
        assert_eq!(count(&format!("SELECT ({around}) FROM ex_o p WHERE p.body ==> 'running' LIMIT 1")), 50);
    }

    /// F1: R17 was checked only for Vars of the `==>`'s own level, so a SubLink's right side
    /// naming an outer level's column was lifted to the call where that column isn't available
    /// (an outer join's nullable side, a column the level doesn't group by) and bound. Each is
    /// unbound now, planning without error, and an available column still binds (the positive
    /// control). (`OFFSET 0` keeps the EXISTS a SubLink Postgres doesn't simplify; run, such a
    /// `==>` raises operator-without-index, so only planning is asked here.)
    #[pg_test]
    fn bound_sublink_outer_columns_available() {
        bound_tables();
        let planned = |sql: &str| {
            let q = format!("SELECT tests.test_fn_bindings({})::text", pgrx::spi::quote_literal(sql));
            let v: serde_json::Value = serde_json::from_str(&Spi::get_one::<String>(&q).unwrap().unwrap()).unwrap();
            (decision(sql), v["error"].as_str().map(str::to_string))
        };
        let sub = "EXISTS (SELECT 1 WHERE d.body ==> a.bio OFFSET 0)";
        for (sql, why) in [
            (format!("SELECT bitbm25.highlight(d.body) FROM docs d LEFT JOIN authors a ON a.id = d.id WHERE {sub}"), "R17 (b)"),
            (format!("SELECT bitbm25.highlight(d.body) FROM docs d JOIN authors a ON a.id = d.id WHERE {sub} GROUP BY d.body"), "R17 (c)"),
        ] {
            assert_eq!(planned(&sql), ("unbound".to_string(), None), "{why}: {sql}");
        }
        let available = format!("SELECT bitbm25.highlight(d.body) FROM docs d JOIN authors a ON a.id = d.id WHERE {sub}");
        assert_eq!(planned(&available), ("a.bio|docs_idx|1|null".to_string(), None));
    }

    #[pg_test]
    fn bound_partial_index() {
        Spi::run("CREATE TABLE pd (id int, body text); INSERT INTO pd VALUES (6, 'apple'); CREATE INDEX pd_idx ON pd USING bitbm25 (body) WHERE id > 0").unwrap();
        assert_eq!(decision("SELECT bitbm25.highlight(body) FROM pd WHERE body ==> 'apple' AND id > 5"), "apple|pd_idx|1|null");
        assert_eq!(decision("SELECT bitbm25.highlight(body) FROM pd WHERE body ==> 'apple'"), "unbound");
    }

    #[pg_test]
    fn bound_retired_skipped() {
        Spi::run("CREATE TABLE rt (body text); CREATE INDEX rt_idx ON rt USING bitbm25 (body); ALTER INDEX rt_idx SET (retired = true)").unwrap();
        assert_eq!(decision("SELECT bitbm25.highlight(body) FROM rt WHERE body ==> 'apple'"), "unbound");
    }

    #[pg_test]
    fn bound_null_right_side() {
        bound_tables();
        let nulls = ["NULL"; 23].join(", ");
        let sql = format!("SELECT bitbm25.highlight_bound('apple pie', '<b>', '</b>', ARRAY[NULL::text], 'docs_idx'::regclass, 1::int2, NULL, {nulls})");
        assert_eq!(runs(&sql), "apple pie");
    }

    // ---- Task A10: snippets ----

    #[pg_test]
    fn snippet_window_and_escape() {
        let got = text("SELECT bitbm25.snippet('a < b ' || repeat('x ', 100) || 'apple', max_num_chars => 20, query => 'apple')");
        assert_eq!(got.unwrap(), "x x x <b>apple</b>");
        assert_eq!(text("SELECT bitbm25.snippet('<i>apple</i>', query => 'apple')").unwrap(), "&lt;i&gt;<b>apple</b>&lt;/i");
    }

    #[pg_test]
    fn snippet_null_when_unmatched() {
        assert_eq!(text("SELECT bitbm25.snippet('pear', query => 'apple')"), None);
        assert_eq!(text("SELECT bitbm25.snippet_positions('pear', query => 'apple')::text"), None);
        assert_eq!(text("SELECT bitbm25.snippets('pear', query => 'apple')::text").unwrap(), "{}");
    }

    #[pg_test]
    fn snippets_limit_offset_sort() {
        // 600 bytes: apple at 0, 200 and 400 (`apple apple` there)
        let doc = "'apple ' || repeat('y', 193) || ' apple ' || repeat('z', 192) || ' apple apple ' || repeat('w', 186)";
        let all: Vec<Option<String>> = Spi::get_one(&format!("SELECT bitbm25.snippets({doc}, max_num_chars => 50, query => 'apple')")).unwrap().unwrap();
        assert_eq!(all.len(), 3, "{all:?}");
        assert_eq!(all[0].as_deref(), Some("<b>apple</b> <b>apple</b>"), "the best (two marks) first: {all:?}");
        let by_pos: Vec<Option<String>> = Spi::get_one(&format!("SELECT bitbm25.snippets({doc}, max_num_chars => 50, sort_by => 'position', query => 'apple')")).unwrap().unwrap();
        assert_eq!(by_pos[2], all[0], "text order: {by_pos:?}");
        let second: Vec<Option<String>> = Spi::get_one(&format!("SELECT bitbm25.snippets({doc}, max_num_chars => 50, \"offset\" => 1, \"limit\" => 1, query => 'apple')")).unwrap().unwrap();
        assert_eq!(second, all[1..2], "the second best only");
    }

    #[pg_test]
    fn snippet_positions_values() {
        assert_eq!(text("SELECT bitbm25.snippet_positions('I like apples and apple pie', query => 'apple')::text").unwrap(), "{{18,23}}");
        bound_tables();
        Spi::run("INSERT INTO docs VALUES (3, 'I like apples and apple pie')").unwrap();
        assert_eq!(runs("SELECT bitbm25.snippet_positions(body)::text FROM docs WHERE body ==> 'apple' AND id = 3"), "{{7,13},{18,23}}");
        assert_eq!(runs("SELECT bitbm25.snippet_positions(body, \"offset\" => 1)::text FROM docs WHERE body ==> 'apple' AND id = 3"), "{{18,23}}");
    }

    #[pg_test]
    fn snippet_bound_uses_df() {
        Spi::run("CREATE TABLE sd (id int, body text); INSERT INTO sd SELECT g, 'common filler' FROM generate_series(1, 99) g; INSERT INTO sd VALUES (100, 'common xxxxxxxxxx yyyyyyyyyy rare'); CREATE INDEX sd_idx ON sd USING bitbm25 (body)").unwrap();
        assert_eq!(runs("SELECT bitbm25.snippet(body, max_num_chars => 10) FROM sd WHERE body ==> 'rare OR common' AND id = 100"), "<b>rare</b>");
        assert_eq!(runs("SELECT bitbm25.snippet('common xxxxxxxxxx yyyyyyyyyy rare', max_num_chars => 10, query => 'rare OR common')"), "<b>common</b>", "standalone: equal scores, the first");
    }

    /// fixes-fr6 I2: a bound snippet missing a term's df opened the index with its
    /// pending rows, and a backend holding none of them built the whole pending list into a
    /// segment for it, outside `bitbm25.highlight_memory_limit`: the call's heap grew with the
    /// list. Behind one tiny document, with 0, 1,000 and 10,000 filler rows pending, raw and
    /// analyzed, a call from a backend holding nothing of the index (`view::forget`) uses within
    /// 64 KiB of the Rust heap (`measure_heap_scope`) it uses over the shortest list; and its
    /// fragments rank by the df the rows give, 1/(1 + df) each: with no pending rows, cold, warmed
    /// by a scan, and with rows appended since that scan.
    #[pg_test]
    fn snippet_df_holds_no_pending_list() {
        let doc = "kiwi xxxxxxxxxx plum yyyyyyyyyy fig";
        let call = format!("SELECT bitbm25.snippets_bound('{doc}', '<b>', '</b>', 10, 0, 0, 'score', ARRAY['kiwi OR plum OR fig'], 'sp_idx'::regclass, 1::int2, NULL)::text");
        // each term its own fragment, the fewest rows first
        let ranked = |kiwi: u32, plum: u32, fig: u32| {
            let mut by = [(kiwi, "kiwi"), (plum, "plum"), (fig, "fig")];
            by.sort();
            format!("{{{}}}", by.map(|(_, t)| format!("<b>{t}</b>")).join(","))
        };
        let (mut wrong, mut seen) = (Vec::new(), Vec::new());
        // the warming scan reads the index in this backend
        Spi::run("SET LOCAL enable_seqscan = off; SET LOCAL max_parallel_workers_per_gather = 0").unwrap();
        for analyzed in [false, true] {
            let mut shortest = None;
            for filler in [0, 1_000, 10_000] {
                let what = format!("pending_analyzed = {analyzed}, {filler} filler rows");
                // the segment: kiwi in 6 rows, plum in 1, fig in 3 (the document's own row among them)
                Spi::run(&format!(
                    "DROP TABLE IF EXISTS sp; CREATE TABLE sp (id int, body text);
                     INSERT INTO sp VALUES (1, '{doc}'), (2, 'kiwi'), (3, 'kiwi'), (4, 'kiwi kiwi'), (5, 'kiwi'), (6, 'kiwi fig'), (7, 'fig');
                     CREATE INDEX sp_idx ON sp USING bitbm25 (body) WITH (max_mutable_segment_size = 67108864, pending_analyzed = {analyzed})"
                ))
                .unwrap();
                let (got, want) = (outcome(&call), ranked(6, 1, 3));
                if got != want {
                    wrong.push(format!("{what}, none pending yet: {got}, want {want}"));
                }
                // pending: plum in 4 rows (twice in each: its df counts rows), fig in 1, the filler
                // between them
                Spi::run(&format!(
                    "INSERT INTO sp VALUES (8, 'plum plum'), (9, 'plum plum');
                     INSERT INTO sp SELECT 100 + g, 'filler ' || g || ' lorem ipsum dolor sit amet ' || md5(g::text) FROM generate_series(1, {filler}) g;
                     INSERT INTO sp VALUES (10, 'plum plum'), (11, 'plum plum'), (12, 'fig')"
                ))
                .unwrap();
                crate::view::forget(&crate::testing::open_named("sp_idx"));
                let base = Spi::get_one::<i64>("SELECT live FROM bitbm25.measure_heap_scope(true)").unwrap().unwrap();
                let cold = outcome(&call);
                let peak = Spi::get_one::<i64>("SELECT peak FROM bitbm25.measure_heap_scope(false)").unwrap().unwrap();
                let used = peak - base;
                let least = *shortest.get_or_insert(used);
                seen.push(format!("{what}: {used} bytes"));
                if used > least + (64 << 10) {
                    wrong.push(format!("{what}: a cold call used {used} bytes of heap, {} past the shortest list's", used - least));
                }
                let want = ranked(6, 5, 4);
                if cold != want {
                    wrong.push(format!("{what}, cold: {cold}, want {want}"));
                }
                Spi::run("SELECT id FROM sp WHERE body ==> 'kiwi OR plum OR fig'").unwrap();
                if crate::view::cached_parts(&crate::testing::open_named("sp_idx")).is_empty() {
                    wrong.push(format!("{what}: the scan left no pending parts, so no call below reads them"));
                }
                let warm = outcome(&call);
                if warm != want {
                    wrong.push(format!("{what}, warm: {warm}, want {want}"));
                }
                // three fig rows past the parts the scan built
                Spi::run("INSERT INTO sp VALUES (13, 'fig'), (14, 'fig'), (15, 'fig')").unwrap();
                let (appended, want) = (outcome(&call), ranked(6, 5, 7));
                if appended != want {
                    wrong.push(format!("{what}, three rows appended since the scan: {appended}, want {want}"));
                }
            }
        }
        assert!(wrong.is_empty(), "{}\nevery cold call: {}", wrong.join("\n"), seen.join("\n"));
    }

    /// fixes-fr8 item 2 (the fifth re-check): at 128 kB, a query `z`, an empty opening tag and a
    /// closing tag of 30,000 bytes, over 65 copies of `c` and then `z` at one call site: their
    /// lengths share a remembered bound's slot, so the site built its table of short values' slots
    /// (114,688 bytes), counted it in the call's heap, and refused the `z` its HTML's 90,000
    /// bytes, which a fresh site serves. Each value gets the same answer at the used site as at
    /// its own, and again after the table is built.
    #[pg_test]
    fn snippet_refuses_nothing_for_a_sites_cache() {
        Spi::run("CREATE TABLE sc (id int, body text); INSERT INTO sc VALUES (1, repeat('c', 65)), (2, 'z'), (3, repeat('c', 65)), (4, 'z'), (5, 'z')").unwrap();
        Spi::run("SET bitbm25.highlight_memory_limit = '128kB'").unwrap();
        let call = "bitbm25.snippet(body, '', repeat('x', 30000), query => 'z')";
        let fresh: Vec<String> = (1..=5).map(|id| outcome(&format!("SELECT coalesce(length({call}), -1)::text FROM sc WHERE id = {id}"))).collect();
        let used = outcome(&format!("SELECT string_agg(coalesce(length(s), -1)::text, ',' ORDER BY id) FROM (SELECT id, {call} AS s FROM sc ORDER BY id) q"));
        Spi::run("RESET bitbm25.highlight_memory_limit").unwrap();
        assert_eq!(fresh, ["-1", "30001", "-1", "30001", "30001"], "each value at its own call site");
        assert_eq!(used, fresh.join(","), "the same values at one call site");
    }

    /// fixes-fr8 item 3 (I2 of the fifth re-check): a bound snippet's call site keeps the df of
    /// each term it has looked up, and nothing charged that table: a prefix query meeting a new
    /// term a row grew it past the limit (at 897 terms, 33,808 bytes and 67,600 more as it
    /// moved). Over 1,500 rows, each a term every row has and then one only it has, at 64 kB, the
    /// statement's heap peaks within the limit of the same statement's over the first 100 rows
    /// (it has no `==>`, whose scan expands the prefix in more heap than the table takes);
    /// and each row's snippet is the one the default limit gives, its own term's fragment, which
    /// the shared term's df decides (looked up again wherever the table was let go: without it the
    /// two terms tie, and the first wins).
    #[pg_test]
    fn snippet_df_kept_within_the_limit() {
        Spi::run(
            "CREATE TABLE sk (id int, body text);
             INSERT INTO sk SELECT g, 'wall xxxxxxxxxx w' || lpad(g::text, 5, '0') FROM generate_series(1, 1500) g;
             CREATE INDEX sk_idx ON sk USING bitbm25 (body);
             SET LOCAL max_parallel_workers_per_gather = 0",
        )
        .unwrap();
        let sql = |rows: u32| format!("SELECT count(*) || ' ' || count(*) FILTER (WHERE s = '<b>w' || lpad(id::text, 5, '0') || '</b>') || ' ' || md5(string_agg(s, ',' ORDER BY id)) FROM (SELECT id, bitbm25.snippet(body, max_num_chars => 10, query => 'w*') AS s FROM sk WHERE id <= {rows}) q");
        let want = outcome(&sql(1500));
        assert!(want.starts_with("1500 1500 "), "under the default limit: {want}");
        Spi::run("SET bitbm25.highlight_memory_limit = '64kB'").unwrap();
        let measured = |rows: u32| {
            let base = Spi::get_one::<i64>("SELECT live FROM bitbm25.measure_heap_scope(true)").unwrap().unwrap();
            let got = outcome(&sql(rows));
            (got, Spi::get_one::<i64>("SELECT peak FROM bitbm25.measure_heap_scope(false)").unwrap().unwrap() - base)
        };
        let (_, few) = measured(100);
        let (got, many) = measured(1500);
        Spi::run("RESET bitbm25.highlight_memory_limit").unwrap();
        assert_eq!(got, want, "the same snippets at 64 kB");
        assert!(many <= few + (64 << 10), "1,500 terms' df at 64 kB: a heap peak of {many} bytes, {} past 100 terms'", many - few);
    }

    /// fixes-fr10: a snippet's call site looks each term up once over large documents too. A
    /// document whose worst case passes the limit is held to it, with a bound that fills it, so it
    /// never fitted beside the site's df table: every such row let the table go and looked its terms
    /// up again. Five documents of 39 kB, each with the same 30 terms the query marks, at 6 MB (their
    /// worst case is past it, what they need well within): 30 terms looked up, and the snippets the
    /// default limit gives.
    #[pg_test]
    fn snippet_df_looked_up_once_over_large_documents() {
        Spi::run(
            "CREATE TABLE sl (id int, body text);
             INSERT INTO sl SELECT g, (SELECT string_agg('w' || lpad(i::text, 2, '0'), ' ' ORDER BY i) FROM generate_series(0, 29) i) || ' ' || repeat('lorem ipsum dolor sit amet consectetur ', 1000) || g FROM generate_series(1, 5) g;
             CREATE INDEX sl_idx ON sl USING bitbm25 (body);
             SET LOCAL max_parallel_workers_per_gather = 0",
        )
        .unwrap();
        let looked_up = || {
            let before = crate::functions::DF_LOOKUPS.with(|n| n.get());
            let got = outcome("SELECT string_agg(s, ',' ORDER BY id) FROM (SELECT id, bitbm25.snippet(body, query => 'w*') AS s FROM sl) q");
            (got, crate::functions::DF_LOOKUPS.with(|n| n.get()) - before)
        };
        let want = looked_up();
        assert!(want.0.contains("<b>w00</b>") && want.1 == 30, "under the default limit: {want:?}");
        Spi::run("SET bitbm25.highlight_memory_limit = '6MB'").unwrap();
        let got = looked_up();
        Spi::run("RESET bitbm25.highlight_memory_limit").unwrap();
        assert_eq!(got, want, "at 6 MB");
    }

    /// Under row-level security a bound snippet scores as a standalone one (`df = 1` per term):
    /// the index's df counts rows the caller can't see (security review, the dispatcher's
    /// ruling).
    #[pg_test]
    fn snippet_rls_scores_without_df() {
        Spi::run(
            "CREATE TABLE sh (id int, body text);
             INSERT INTO sh SELECT g, 'common filler' FROM generate_series(1, 99) g;
             INSERT INTO sh VALUES (100, 'common xxxxxxxxxx yyyyyyyyyy rare');
             CREATE INDEX sh_idx ON sh USING bitbm25 (body);
             ALTER TABLE sh ENABLE ROW LEVEL SECURITY;
             CREATE POLICY sh_one ON sh FOR SELECT USING (id = 100);
             CREATE ROLE fn_sh; GRANT USAGE ON SCHEMA public TO fn_sh; GRANT SELECT ON sh TO fn_sh",
        )
        .unwrap();
        let bound = "SELECT bitbm25.snippet(body, max_num_chars => 10) FROM sh WHERE body ==> 'rare OR common' AND id = 100";
        let positions = "SELECT bitbm25.snippet_positions(body)::text FROM sh WHERE body ==> 'rare OR common' AND id = 100";
        assert_eq!(runs(bound), "<b>rare</b>", "the owner scores with df");
        Spi::run("SET ROLE fn_sh").unwrap();
        let standalone = runs("SELECT bitbm25.snippet(body, max_num_chars => 10, query => 'rare OR common') FROM sh WHERE id = 100");
        assert_eq!(standalone, "<b>common</b>");
        assert_eq!(runs(bound), standalone, "hidden rows' df choose nothing");
        let standalone_pos = runs("SELECT bitbm25.snippet_positions(body, query => 'rare OR common')::text FROM sh WHERE id = 100");
        assert_eq!(runs(positions), standalone_pos);
        Spi::run("RESET ROLE").unwrap();
    }

    #[pg_test]
    fn snippet_option_invalid() {
        for sql in [
            "SELECT bitbm25.snippet('apple', max_num_chars => 0, query => 'apple')",
            "SELECT bitbm25.snippets('apple', \"limit\" => -1, query => 'apple')",
            "SELECT bitbm25.snippets('apple', sort_by => 'x', query => 'apple')",
        ] {
            let f = fields(sql);
            assert_eq!((f[0].as_str(), id_of(&f)), ("22023", "snippet-option-invalid"), "{sql}: {f:?}");
            assert!(!f[2].is_empty(), "the DETAIL names the valid values: {f:?}");
        }
    }

    #[pg_test]
    fn snippet_fuzzy_marked() {
        assert_eq!(text("SELECT bitbm25.snippet('apple', query => 'aple~1')").unwrap(), "<b>apple</b>");
    }

    // ---- Task A11: explain_query, explain_error ----

    fn jsonb(sql: &str) -> serde_json::Value {
        Spi::get_one::<pgrx::JsonB>(sql).unwrap().unwrap().0
    }

    /// Every `kind` in an explain_query tree.
    fn kinds(n: &serde_json::Value, out: &mut Vec<String>) {
        out.push(n["kind"].as_str().unwrap().to_string());
        for k in n["kids"].as_array().unwrap() {
            kinds(k, out);
        }
    }

    #[pg_test]
    fn explain_query_keys() {
        bound_tables();
        Spi::run("INSERT INTO docs VALUES (2, 'applesauce'), (3, 'apply now and apples'), (4, 'banana')").unwrap();
        let e = jsonb("SELECT bitbm25.explain_query('docs_idx', 'apple OR appl*', 'body')");
        let rel = crate::testing::open_named("docs_idx");
        let d = crate::descriptor::read_descriptor(&rel, &crate::page::meta::read_meta(&rel));
        assert_eq!(e["analysis"]["index_analyzer"], serde_json::json!(d.base.fields[0].analyzer), "{e}");
        assert_eq!(e["tree"]["kind"], "or", "{e}");
        let x = e["expansions"].as_array().unwrap();
        assert_eq!(x.len(), 1, "{e}");
        let want = Spi::get_one::<i64>("SELECT count(DISTINCT token) FROM docs, bitbm25.tokenize(body, 'docs_idx', 'body') WHERE token LIKE 'appl%'").unwrap().unwrap();
        assert_eq!(x[0]["count"], serde_json::json!(want), "{e}");
        let df = Spi::get_one::<i64>("SELECT count(*) FROM docs WHERE body ==> 'apple'").unwrap().unwrap();
        assert_eq!(e["terms"][0]["df"], serde_json::json!(df), "{e}");
        for k in ["index", "field", "query", "stats"] {
            assert!(!e[k].is_null(), "{k}: {e}");
        }
    }

    #[pg_test]
    fn explain_query_every_node_kind() {
        bound_tables();
        for (q, want) in [
            ("apple", &["term"][..]),
            ("\"fuji apple\"", &["phrase"]),
            ("apple~1", &["fuzzy"]),
            ("inter*", &["unscored", "prefix"]),
            ("*tion", &["unscored", "regex"]),
            ("MATCHES ap.*", &["unscored", "regex"]),
            ("[a TO c]", &["unscored", "range"]),
            ("*", &["unscored", "any_term"]),
            ("a NEAR/3 b", &["span", "gaps", "unordered"]),
            ("a THEN/3 b", &["span", "gaps", "ordered"]),
            ("(a THEN/1 b) WITHIN 5", &["span", "max_width"]),
            ("a BEFORE b", &["span", "before"]),
            ("a AFTER b", &["span", "after"]),
            ("a ENCLOSES b", &["span", "containing"]),
            ("a ENCLOSED BY b", &["span", "contained_by"]),
            ("a OVERLAPPING b", &["span", "overlapping"]),
            ("a NOT ENCLOSES b", &["span", "not_containing"]),
            ("a NOT ENCLOSED BY b", &["span", "not_contained_by"]),
            ("a NOT OVERLAPPING b", &["span", "non_overlapping"]),
            ("a IN FIRST 3 WORDS", &["span", "window"]),
            ("AT LEAST 2 OF [apple pie tart]", &["at_least", "term"]),
            ("apple^2", &["boost", "term"]),
        ] {
            let e = jsonb(&format!("SELECT bitbm25.explain_query('docs_idx', {}, 'body')", pgrx::spi::quote_literal(q)));
            let mut got = Vec::new();
            kinds(&e["tree"], &mut got);
            for k in want {
                assert!(got.iter().any(|g| g == k), "{q}: no {k} in {got:?}");
            }
        }
    }

    /// `(q)^=c` (Query shape's constant score) shows as `constant`; a plain query has none.
    #[pg_test]
    fn explain_query_reports_a_constant_score() {
        bound_tables();
        let e = jsonb("SELECT bitbm25.explain_query('docs_idx', '(apple OR pie)^=2.5', 'body')");
        assert_eq!(e["constant"], serde_json::json!(2.5), "{e}");
        assert_eq!(e["tree"]["kind"], "or", "{e}");
        let e = jsonb("SELECT bitbm25.explain_query('docs_idx', 'apple', 'body')");
        assert!(e.get("constant").is_none(), "{e}");
    }

    #[pg_test]
    fn explain_query_syntax_error_is_data() {
        bound_tables();
        let e = jsonb("SELECT bitbm25.explain_query('docs_idx', 'apple AND )', 'body')");
        let b = crate::functions::resolve_field(Spi::get_one::<pg_sys::Oid>("SELECT 'docs_idx'::regclass::oid").unwrap().unwrap(), Some("body"), None);
        let err = crate::tinql::parse(&b.spec, "apple AND )").unwrap_err();
        let Some(bitbm25::Diagnostic::Refused { span: Some(span), .. }) = bitbm25::diagnostic(&err) else { panic!("{err}") };
        assert_eq!(e["error"]["id"], "query-syntax", "{e}");
        assert_eq!(e["error"]["span"], serde_json::json!([span.start, span.end]), "{e}");
        assert!(e["error"]["message"].is_string() && e["error"]["hint"].is_string(), "{e}");
    }

    #[pg_test]
    fn explain_query_text_twin() {
        bound_tables();
        let (a, b) = Spi::get_two::<String, String>("SELECT bitbm25.explain_query_text('docs_idx', 'apple', 'body'), jsonb_pretty(bitbm25.explain_query('docs_idx', 'apple', 'body'))").unwrap();
        assert_eq!(a, b);
    }

    #[pg_test]
    fn explain_error_values() {
        let page = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/docs/errors/highlight-no-query.md")).unwrap();
        assert_eq!(text("SELECT bitbm25.explain_error('highlight-no-query')").unwrap(), page);
        let list = text("SELECT bitbm25.explain_error('nope')").unwrap();
        let ids: Vec<&str> = list.lines().collect();
        let mut sorted = ids.clone();
        sorted.sort();
        assert_eq!(ids, sorted);
        assert!(ids.contains(&"highlight-no-query") && ids.contains(&"query-syntax"), "{list}");
    }

    #[pg_test]
    fn rls_hides_explain_query_statistics() {
        rls_table();
        Spi::run("SET ROLE fn_rls").unwrap();
        let e = jsonb("SELECT bitbm25.explain_query('ri', 'sec* OR open', 'body')");
        assert_eq!(e["hidden"], "row-level security", "{e}");
        assert!(e["expansions"][0]["first"].is_null() && e["terms"][0]["df"].is_null() && e["stats"].is_null(), "{e}");
        assert!(e["expansions"][0]["count"].is_null(), "I4: the count says which hidden terms exist: {e}");
        Spi::run("RESET ROLE").unwrap();
        let e = jsonb("SELECT bitbm25.explain_query('ri', 'sec* OR open', 'body')");
        assert!(e["hidden"].is_null() && e["expansions"][0]["first"].is_array(), "the owner sees them: {e}");
    }

    // ---- Task A12: index_info, verify and cache_bytes on regclass ----

    fn one(sql: &str) -> i64 {
        Spi::get_one::<i64>(sql).unwrap().unwrap()
    }

    #[pg_test]
    fn index_info_matches_counters() {
        Spi::run(
            "CREATE TABLE ic (id int, body text);
             CREATE INDEX ic_idx ON ic USING bitbm25 (body) WITH (max_mutable_segment_size = 131072, pending_analyzed = false);
             INSERT INTO ic SELECT g, repeat('w' || (g % 500) || ' ', 100) FROM generate_series(1, 400) g",
        )
        .unwrap();
        // VACUUM's index side (a pg_test runs in one transaction, where VACUUM can't): rows with
        // id % 7 = 0 dead
        let dead: std::collections::HashSet<u64> = Spi::connect(|c| {
            c.select("SELECT (ctid::text::point)[0]::bigint, (ctid::text::point)[1]::bigint FROM ic WHERE id % 7 = 0", None, &[])
                .unwrap()
                .map(|r| ((r.get::<i64>(1).unwrap().unwrap() as u64) << 16) | r.get::<i64>(2).unwrap().unwrap() as u64)
                .collect()
        });
        #[pg_guard]
        unsafe extern "C-unwind" fn callback(tid: pg_sys::ItemPointer, state: *mut std::ffi::c_void) -> bool {
            // SAFETY: the TID bulk_delete passes and the test's set.
            unsafe { (*state.cast::<std::collections::HashSet<u64>>()).contains(&crate::ids::pack(*tid)) }
        }
        let index = crate::testing::open_named("ic_idx");
        let mut info = pg_sys::IndexVacuumInfo { index: index.as_ptr(), ..Default::default() };
        // SAFETY: the arguments VACUUM passes: the open index, no earlier result, a callback.
        unsafe { crate::vacuum::bulk_delete(&mut info, std::ptr::null_mut(), Some(callback), (&raw const dead).cast_mut().cast()) };
        Spi::run("INSERT INTO ic VALUES (1000, 'late row')").unwrap();
        let i = jsonb("SELECT bitbm25.index_info('ic_idx')");
        let oid = "'ic_idx'::regclass::oid";
        assert_eq!(i["generation"], serde_json::json!(one(&format!("SELECT bitbm25.test_generation({oid})"))), "{i}");
        assert_eq!(i["pending"]["rows"], serde_json::json!(one(&format!("SELECT bitbm25.test_pending_rows({oid})"))), "{i}");
        assert_eq!(i["segments"]["count"], serde_json::json!(one(&format!("SELECT bitbm25.test_segments({oid})"))), "{i}");
        assert_eq!(i["segments"]["excluded"], serde_json::json!(one(&format!("SELECT bitbm25.test_excluded({oid})"))), "{i}");
        assert!(i["segments"]["count"].as_u64().unwrap() >= 2 && i["segments"]["excluded"].as_u64().unwrap() > 0, "a weak setup: {i}");
        for k in ["index", "table", "extension_version", "formats", "retired", "options", "fields", "columns", "order_field", "json_paths", "merge_debt", "metapage", "cache"] {
            assert!(i.get(k).is_some(), "{k}: {i}");
        }
    }

    /// Harness finding 16: `index_info`'s `metapage.blocks` is the metapage's `blocks`, the file's
    /// length as the index accounts for it (a claim may have extended the file past it), so a
    /// reader can judge growth against it rather than against the file. Finding 17:
    /// `metapage.free_runs` is the free list's run count, its fragmentation (release builds have
    /// no other window on it).
    #[pg_test]
    fn index_info_reports_blocks() {
        Spi::run(
            "CREATE TABLE ib (id int, body text);
             CREATE INDEX ib_idx ON ib USING bitbm25 (body) WITH (max_mutable_segment_size = 131072);
             INSERT INTO ib SELECT g, bitbm25.test_entropy_text(g, 2000) FROM generate_series(1, 200) g",
        )
        .unwrap();
        let blocks = || jsonb("SELECT bitbm25.index_info('ib_idx')")["metapage"]["blocks"].clone();
        let meta = crate::testing::meta_of("ib_idx").blocks;
        assert!(meta > 1, "a weak setup: meta.blocks {meta}");
        assert_eq!(blocks(), serde_json::json!(meta));
        assert!(meta as i64 <= one("SELECT pg_relation_size('ib_idx') / 8192"), "within the file");
        Spi::run("INSERT INTO ib SELECT g, bitbm25.test_entropy_text(g, 2000) FROM generate_series(201, 400) g").unwrap();
        let grown = crate::testing::meta_of("ib_idx").blocks;
        assert!(grown > meta, "the flushes grew it: {meta} to {grown}");
        assert_eq!(blocks(), serde_json::json!(grown), "and index_info follows");
        let free_runs = || jsonb("SELECT bitbm25.index_info('ib_idx')")["metapage"]["free_runs"].clone();
        assert_eq!(free_runs(), serde_json::json!(crate::testing::manifest_of("ib_idx").free.runs().len()), "the free list's runs");
        Spi::run("SELECT bitbm25.test_fragment_free('ib_idx'::regclass, 7)").unwrap();
        assert_eq!(crate::testing::manifest_of("ib_idx").free.runs().len(), 7, "a weak setup: the free list fragmented");
        assert_eq!(free_runs(), serde_json::json!(7), "seven one-page runs free");
    }

    /// Task 10 fix 4 (B): index_info's metapage counts its claims by owner as VACUUM's reclaim
    /// tells them apart: the pending list's, released by a cancelled writer, a writer still running
    /// (this transaction), and ended writers' (a dead writer's, and a dead VACUUM's), which the
    /// reclaim frees. Each kind made (the pending list's by a long text, whose pages it holds until
    /// a flush), then a reclaim: exactly the ended ones go with the pending and released records
    /// any swap publishes, and the running writer's stays.
    #[pg_test]
    fn index_info_counts_claims_by_owner() {
        use crate::page::alloc::{extend, Claim, Runs, VACUUM_OWNER};
        Spi::run(
            "CREATE TABLE io (id int, body text);
             CREATE INDEX io_idx ON io USING bitbm25 (body) WITH (max_mutable_segment_size = 67108864, pending_analyzed = false);
             INSERT INTO io VALUES (1, repeat('long ', 4000))",
        )
        .unwrap();
        let kinds = || {
            let m = jsonb("SELECT bitbm25.index_info('io_idx')")["metapage"].clone();
            let by = &m["claims_by_owner"];
            let k = ["pending", "released", "live", "ended"].map(|k| by[k].as_i64().unwrap_or(-1));
            assert_eq!(m["claims"].as_i64(), Some(k.iter().sum::<i64>()), "every claim has one kind: {m}");
            k
        };
        let pending = kinds()[0];
        assert!(pending >= 1, "a weak setup: the long text's pages are not the pending list's claim ({pending})");
        Spi::run("SELECT * FROM bitbm25.test_write_claimed('io_idx'::regclass, 9000)").unwrap();
        Spi::run("SELECT bitbm25.test_claim_private('io_idx'::regclass, 2)").unwrap();
        let rel = crate::testing::open_named("io_idx");
        {
            let _lock = crate::page::manifest::structure_lock(&rel, true).expect("waited for");
            crate::page::meta::update_meta(&rel, |m| {
                let pages = extend(&rel, m, 2, 2).0;
                for (owner, page) in [(pg_sys::TransactionId::from(3u32), pages[0]), (VACUUM_OWNER, pages[1])] {
                    m.in_flight.push(Claim { owner, pages: Runs::from_pages([page]), unused: Default::default() });
                }
            });
        }
        assert_eq!(kinds(), [pending, 1, 1, 2], "pending, released, live, ended");
        Spi::run("SELECT bitbm25.test_reclaim_in_flight('io_idx'::regclass)").unwrap();
        assert_eq!(kinds(), [0, 0, 1, 0], "the reclaim freed the ended writers' claims; the running writer's stays");
    }

    #[pg_test]
    fn index_info_lists_fields_and_columns() {
        bound_tables();
        let i = jsonb("SELECT bitbm25.index_info('docs_idx')");
        let names: Vec<&str> = i["fields"].as_array().unwrap().iter().map(|f| f["name"].as_str().unwrap()).collect();
        assert!(names.contains(&"body") && names.contains(&"tags") && names.contains(&"meta #>> '{title}'"), "{i}");
        assert!(i["fields"][0]["analyzer"].as_str().unwrap().contains("stem=english"), "{i}");
        assert_eq!(i["columns"], serde_json::json!([]), "{i}");
        assert_eq!(i["json_paths"]["count"], 1, "{i}");
    }

    #[pg_test]
    fn index_info_caps_segments() {
        Spi::run(
            "CREATE TABLE sg (id int, body text);
             CREATE INDEX sg_idx ON sg USING bitbm25 (body) WITH (max_mutable_segment_size = 131072, pending_analyzed = false);
             INSERT INTO sg SELECT g, repeat('w' || (g % 997) || ' ', 120) FROM generate_series(1, 16000) g",
        )
        .unwrap();
        let n = one("SELECT bitbm25.test_segments('sg_idx'::regclass::oid)");
        assert!(n > 64, "{n} segments: a weak setup");
        let i = jsonb("SELECT bitbm25.index_info('sg_idx')");
        let s = &i["segments"];
        assert_eq!(s["count"], serde_json::json!(n));
        assert_eq!(s["first"].as_array().unwrap().len(), 64);
        let m = crate::testing::manifest_of("sg_idx");
        assert_eq!(s["rows"], serde_json::json!(m.segments.iter().map(|e| e.rows).sum::<u64>()), "rows over every segment");
        assert_eq!(s["bytes"], serde_json::json!(m.segments.iter().map(|e| e.chain.bytes).sum::<u64>()), "bytes over every segment");
    }

    /// (After Covering: deferred from A12.) jsonb discovery stops at `row::MAX_JSON_PATHS`, so
    /// index_info's path list never exceeds it; covered numeric and range columns list their kinds.
    #[pg_test]
    fn index_info_caps_json_paths_and_lists_kinds() {
        Spi::run(
            "CREATE TABLE jp (id int, meta jsonb, price numeric(10,2), span int4range);
             INSERT INTO jp SELECT g, jsonb_build_object('k' || g, 'v'), g, int4range(g, g + 1) FROM generate_series(1, 1100) g;
             CREATE INDEX jp_idx ON jp USING bitbm25 (meta, price, span)",
        )
        .unwrap();
        let i = jsonb("SELECT bitbm25.index_info('jp_idx')");
        assert_eq!(i["json_paths"]["count"], serde_json::json!(crate::row::MAX_JSON_PATHS), "{}", i["json_paths"]["count"]);
        assert_eq!(i["json_paths"]["first"].as_array().unwrap().len(), crate::row::MAX_JSON_PATHS);
        let kinds: Vec<String> = i["columns"].as_array().unwrap().iter().map(|c| c["kind"].as_str().unwrap().to_string()).collect();
        assert!(kinds.iter().any(|k| k.starts_with("Numeric")) && kinds.iter().any(|k| k.starts_with("Range")), "{kinds:?}");
    }

    #[pg_test]
    fn verify_regclass() {
        bound_tables();
        Spi::run("SELECT count(*) FROM docs WHERE body ==> 'apple'; SELECT bitbm25.verify('docs_idx'); SELECT bitbm25.verify('docs_idx', deep => false)").unwrap();
        let rel = crate::testing::open_named("docs_idx");
        // the segment's own cache file (the directory may hold files of an earlier index with the
        // same relfilenode, from a rolled-back test)
        let meta = crate::page::meta::read_meta(&rel);
        let m = crate::page::manifest::read_manifest(&rel, &meta);
        let file = crate::cache::segment_path(&rel, meta.incarnation, &m.segments[0]);
        let mut bytes = std::fs::read(&file).unwrap();
        let at = bytes.len() / 2;
        bytes[at] ^= 0x55;
        std::fs::write(&file, &bytes).unwrap();
        for sql in ["SELECT bitbm25.verify('docs_idx')", "SELECT bitbm25.verify('docs_idx', deep => false)"] {
            assert_eq!(id_of(&fields(sql)), "index-corrupted", "{sql}");
        }
        bytes[at] ^= 0x55;
        std::fs::write(&file, &bytes).unwrap();
    }

    /// A page whose bytes differ from what its segment recorded, found while a query builds the
    /// segment's cache file from the pages, is the index's corruption (index-corrupted, REINDEX),
    /// not a file error of the data directory (io-error).
    #[pg_test]
    fn cache_build_page_checksum_is_corruption() {
        Spi::run("CREATE TABLE cb (id int, body text); INSERT INTO cb SELECT g, 'apple ' || g FROM generate_series(1, 500) g; CREATE INDEX cb_idx ON cb USING bitbm25 (body)").unwrap();
        let rel = crate::testing::open_named("cb_idx");
        let meta = crate::page::meta::read_meta(&rel);
        let m = crate::page::manifest::read_manifest(&rel, &meta);
        Spi::run(&format!("SELECT bitbm25.test_corrupt('cb_idx'::regclass, {})", m.segments[0].chain.first)).unwrap();
        // no cache file and no mapping of it in this backend, so the query builds it from the pages
        crate::view::forget(&rel);
        let _ = std::fs::remove_file(crate::cache::segment_path(&rel, meta.incarnation, &m.segments[0]));
        let f = fields("SELECT count(*) FROM cb WHERE body ==> 'apple'");
        assert_eq!((f[0].get(..2), id_of(&f)), (Some("XX"), "index-corrupted"), "{f:?}");
        assert!(f[3].starts_with("Run REINDEX INDEX on the index."), "{f:?}");
    }

    /// Bytes that match what their segment recorded (CRC) but fail the engine's own checks of a
    /// segment (not a segment at all, refused on open; a section's checksum, refused by verify),
    /// met while a query builds the segment's cache file, are the index's corruption
    /// (index-corrupted, REINDEX), not a file error of the data directory (io-error); the
    /// temporary file goes as the error unwinds. The OS refusing the temporary file is still a
    /// file error.
    #[pg_test]
    fn cache_build_content_checks_are_corruption() {
        Spi::run("CREATE TABLE cc (id int, body text); INSERT INTO cc SELECT g, 'apple ' || g FROM generate_series(1, 500) g; CREATE INDEX cc_idx ON cc USING bitbm25 (body); SELECT count(*) FROM cc WHERE body ==> 'apple'").unwrap();
        let rel = crate::testing::open_named("cc_idx");
        let meta = crate::page::meta::read_meta(&rel);
        let file = || crate::cache::segment_path(&rel, meta.incarnation, &crate::page::manifest::read_manifest(&rel, &meta).segments[0]);
        let good = std::fs::read(file()).unwrap();
        let dir = file().parent().unwrap().to_path_buf();
        // `bytes` as the index's segment, then a query that builds its cache file: the error's
        // SQLSTATE, id, whether its HINT is REINDEX, and the temporary files left beside the file
        let build = |bytes: &[u8]| {
            let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
            Spi::run(&format!("SELECT bitbm25.test_replace_segment('cc_idx'::regclass, '\\x{hex}'::bytea)")).unwrap();
            crate::view::forget(&rel);
            let f = fields("SELECT count(*) FROM cc WHERE body ==> 'apple'");
            let tmp = format!("{}.tmp.", file().file_name().unwrap().to_string_lossy());
            let left: Vec<String> = std::fs::read_dir(&dir).unwrap().map(|d| d.unwrap().file_name().to_string_lossy().into_owned()).filter(|n| n.starts_with(&tmp)).collect();
            (f[0].clone(), id_of(&f).to_string(), f[3].starts_with("Run REINDEX INDEX on the index."), left, f[2].clone())
        };
        let mut section = good.clone();
        let at = section.len() / 2;
        section[at] ^= 0x55;
        let mut got = vec![("not a segment", build(&[7; 20_000])), ("a section's checksum", build(&section))];
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&dir).unwrap().permissions();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        got.push(("a directory the OS won't write in", build(&good)));
        std::fs::set_permissions(&dir, mode).unwrap();
        // the DETAIL is printed, not compared
        let outcomes: Vec<_> = got.iter().map(|(what, (code, id, reindex, left, _))| (*what, code.as_str(), id.as_str(), *reindex, left.len())).collect();
        assert_eq!(
            outcomes,
            [("not a segment", "XX001", "index-corrupted", true, 0), ("a section's checksum", "XX001", "index-corrupted", true, 0), ("a directory the OS won't write in", "42501", "io-error", false, 0)],
            "{got:?}"
        );
    }

    /// An index whose manifest records a segment of another format (left from another version of
    /// the extension, not REINDEXed) is not damaged, it is old: `bitbm25.verify`, `prewarm` and
    /// `index_info` say reindex-required, as a query does, not index-corrupted.
    #[pg_test]
    fn other_format_is_reindex_required_at_every_entry_point() {
        Spi::run("CREATE TABLE fm (id int, body text); INSERT INTO fm SELECT g, 'apple ' || g FROM generate_series(1, 500) g; CREATE INDEX fm_idx ON fm USING bitbm25 (body)").unwrap();
        let old = ::bitbm25::SEGMENT_FORMATS.start() - 1;
        Spi::run(&format!("SELECT bitbm25.test_replace_segment_format('fm_idx'::regclass, {old})")).unwrap();
        crate::view::forget(&crate::testing::open_named("fm_idx"));
        let got: Vec<_> = ["SELECT bitbm25.verify('fm_idx')", "SELECT bitbm25.prewarm('fm_idx')", "SELECT bitbm25.index_info('fm_idx')", "SELECT count(*) FROM fm WHERE body ==> 'apple'"]
            .iter()
            .map(|sql| {
                let f = fields(sql);
                (id_of(&f).to_string(), f[3].starts_with("Run REINDEX INDEX on the index"))
            })
            .collect();
        assert_eq!(got, vec![("reindex-required".to_string(), true); 4], "{got:?}");
    }

    /// `bitbm25.verify` says what a query says of an index left from another version, before any
    /// checksum: reindex-required, not index-corrupted. Each index is old in one way: its
    /// descriptor records another analysis version; its segment's exclusion, another exclusion
    /// format; its manifest, a segment of another format whose cache file is one from before
    /// (its CRC not the segment's).
    #[pg_test]
    fn verify_says_reindex_required_for_every_old_format() {
        let make = |t: &str| {
            Spi::run(&format!("CREATE TABLE {t} (id int, body text); INSERT INTO {t} SELECT g, 'apple ' || g FROM generate_series(1, 500) g; CREATE INDEX {t}_idx ON {t} USING bitbm25 (body)")).unwrap();
            crate::testing::open_named(&format!("{t}_idx"))
        };
        let rel = make("oa");
        let mut d = (*crate::descriptor::read_descriptor(&rel, &crate::page::meta::read_meta(&rel))).clone();
        d.base.fields[0].analysis_version += 1;
        {
            let guard = crate::page::manifest::structure_lock(&rel, true).expect("waited for");
            crate::descriptor::publish(&rel, &guard, &d);
        }
        make("ox");
        Spi::run(&format!("SELECT bitbm25.test_replace_exclusion_format('ox_idx'::regclass, {})", ::bitbm25::EXCLUSION_FORMATS.start() - 1)).unwrap();
        let rel = make("os");
        Spi::run(&format!("SELECT bitbm25.test_replace_segment_format('os_idx'::regclass, {})", ::bitbm25::SEGMENT_FORMATS.start() - 1)).unwrap();
        let meta = crate::page::meta::read_meta(&rel);
        std::fs::write(crate::cache::segment_path(&rel, meta.incarnation, &crate::page::manifest::read_manifest(&rel, &meta).segments[0]), [9u8; 64]).unwrap();
        // each table's verify and query errors, as (SQLSTATE, message, DETAIL, HINT)
        let raised: Vec<_> = ["oa", "ox", "os"]
            .iter()
            .map(|t| {
                crate::view::forget(&crate::testing::open_named(&format!("{t}_idx")));
                (*t, fields(&format!("SELECT bitbm25.verify('{t}_idx')")), fields(&format!("SELECT count(*) FROM {t} WHERE body ==> 'apple'")))
            })
            .collect();
        let got: Vec<_> = raised.iter().map(|(t, verify, query)| (*t, id_of(verify), id_of(query))).collect();
        assert_eq!(got, [("oa", "reindex-required", "reindex-required"), ("ox", "reindex-required", "reindex-required"), ("os", "reindex-required", "reindex-required")], "{raised:?}");
    }

    #[pg_test]
    fn verify_oid_form_gone() {
        assert_eq!(text("SELECT to_regprocedure('bitbm25.verify(oid)')::text"), None);
        assert_eq!(text("SELECT to_regprocedure('bitbm25.cache_bytes(oid)')::text"), None);
    }

    #[pg_test]
    fn cache_bytes_regclass() {
        bound_tables();
        Spi::run("SELECT count(*) FROM docs WHERE body ==> 'apple'").unwrap();
        assert!(one("SELECT bitbm25.cache_bytes('docs_idx')") > 0);
    }

    #[pg_test]
    fn index_info_needs_select() {
        bound_tables();
        Spi::run("CREATE ROLE fn_ii; GRANT USAGE ON SCHEMA public TO fn_ii; SET ROLE fn_ii").unwrap();
        let f = fields_as("fn_ii", "SELECT bitbm25.index_info('docs_idx')");
        assert_eq!(id_of(&f), "permission-denied", "{f:?}");
        Spi::run("RESET ROLE").unwrap();
    }

    #[pg_test]
    fn index_info_hides_paths_under_rls() {
        rls_table();
        Spi::run("SET ROLE fn_rls").unwrap();
        let i = jsonb("SELECT bitbm25.index_info('ri')");
        assert!(i["json_paths"]["first"].is_null() && i["json_paths"]["hidden"] == "row-level security", "{i}");
        assert!(!i.to_string().contains("secret"), "{i}");
        Spi::run("RESET ROLE").unwrap();
    }

    // ---- Task A13: docs for agents ----

    /// Every function of schema `bitbm25` has its page (internal ones named on `internal.md`)
    /// and a line in `llms.txt`; every page and README section is listed there.
    #[pg_test]
    fn every_function_has_page() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let llms = std::fs::read_to_string(root.join("docs/llms.txt")).unwrap();
        let internal = std::fs::read_to_string(root.join("docs/functions/internal.md")).unwrap();
        let names: Vec<String> = Spi::connect(|c| c.select("SELECT DISTINCT proname::text FROM pg_proc WHERE pronamespace = 'bitbm25'::regnamespace ORDER BY 1", None, &[]).unwrap().map(|r| r.get::<String>(1).unwrap().unwrap()).collect());
        assert!(names.len() > 20, "{names:?}");
        for n in &names {
            let is_internal = n.ends_with("_bound") || n == "leaf" || n.starts_with("test_") || internal.contains(&format!("`bitbm25.{n}`"));
            if is_internal {
                assert!(internal.contains(n.as_str()) || (n.starts_with("test_") && internal.contains("test_*")), "internal.md doesn't name {n}");
                continue;
            }
            assert!(root.join(format!("docs/functions/{n}.md")).exists(), "no page for bitbm25.{n}");
            assert!(llms.contains(&format!("(functions/{n}.md)")), "llms.txt doesn't list {n}");
        }
        for dir in ["docs/functions", "docs/errors"] {
            for e in std::fs::read_dir(root.join(dir)).unwrap() {
                let f = e.unwrap().file_name().to_string_lossy().into_owned();
                if f != "README.md" && f.ends_with(".md") {
                    let link = format!("({}/{f})", dir.trim_start_matches("docs/"));
                    assert!(llms.contains(&link), "llms.txt doesn't list {dir}/{f}");
                }
            }
        }
        let readme = std::fs::read_to_string(root.join("README.md")).unwrap();
        for sec in readme.lines().filter_map(|l| l.strip_prefix("## ")) {
            assert!(llms.contains(&format!("[{sec}]")), "llms.txt doesn't list the README's {sec}");
        }
        for page in std::fs::read_dir(root.join("docs/functions")).unwrap() {
            let t = std::fs::read_to_string(page.unwrap().path()).unwrap();
            for section in ["## Signature", "## Arguments", "## Returns", "## Example", "## Errors"] {
                assert!(t.contains(section), "a page lacks {section}: {}", &t[..40.min(t.len())]);
            }
        }
        let skill = std::fs::read_to_string(root.join("docs/agent-skill/SKILL.md")).unwrap();
        assert!(skill.contains("when results look wrong, run `explain_query`; when a query is slow, run `EXPLAIN (ANALYZE)` and `index_info`") || skill.contains("When results look wrong, run `explain_query`; when a query is slow, run `EXPLAIN (ANALYZE)` and `index_info`"));
    }

    // ---- final review fixes ----

    /// C1: a right side behind an implicit cast (`name` to text) keeps its cast; the bound array
    /// holds text.
    #[pg_test]
    fn review_bound_right_side_keeps_casts() {
        bound_tables();
        Spi::run("INSERT INTO docs VALUES (5, 'postgres pie')").unwrap();
        assert_eq!(runs("SELECT bitbm25.highlight(body) FROM docs WHERE body ==> 'postgres'::name AND id = 5"), "<b>postgres</b> pie");
    }

    /// C2: a set operation's or a data-modifying CTE's output is not a plain target list: unbound.
    #[pg_test]
    fn review_setops_and_dml_ctes_unbound() {
        bound_tables();
        assert_eq!(decision("SELECT bitbm25.highlight(u.t) FROM (SELECT bio t FROM authors WHERE bio ==> 'apple' UNION ALL SELECT body FROM docs WHERE body ==> 'pie') u"), "unbound");
        assert_eq!(decision("WITH u AS (UPDATE docs SET body = body WHERE body ==> 'apple' RETURNING id, tags) SELECT bitbm25.highlight(u.tags) FROM u"), "unbound");
    }

    /// I1: a CTE reached from a subquery that isn't pulled up, and a chain of CTEs.
    #[pg_test]
    fn review_cte_levels() {
        bound_tables();
        let sub = "WITH c AS MATERIALIZED (SELECT * FROM docs WHERE body ==> 'apple') SELECT (SELECT bitbm25.highlight(c.body) FROM c LIMIT 1)";
        assert_eq!(decision(sub), BOUND);
        assert_eq!(runs(sub), "<b>apple</b> pie");
        let chain = "WITH z AS MATERIALIZED (SELECT * FROM docs WHERE body ==> 'apple'), a AS MATERIALIZED (SELECT * FROM z), b AS MATERIALIZED (SELECT * FROM a) SELECT bitbm25.highlight(b.body) FROM b";
        assert_eq!(decision(chain), BOUND);
        assert_eq!(runs(chain), "<b>apple</b> pie");
    }

    /// I3: a role reading through a view gets bound highlights and snippets (the executor checks
    /// the view's table as the view's owner).
    #[pg_test]
    fn review_bound_through_view() {
        bound_tables();
        // (no WHERE: 0b's planner fails a covered filter on a view's table with "bogus varno",
        // its own deparse context naming one relation; reported, not this piece's)
        Spi::run("CREATE VIEW dv AS SELECT * FROM docs; CREATE ROLE fn_view; GRANT USAGE ON SCHEMA public TO fn_view; GRANT SELECT ON dv TO fn_view; SET ROLE fn_view").unwrap();
        assert_eq!(runs("SELECT bitbm25.highlight(body, query => 'apple') FROM dv"), "<b>apple</b> pie");
        assert_eq!(runs("SELECT bitbm25.snippet(body, query => 'apple') FROM dv"), "<b>apple</b> pie");
        Spi::run("RESET ROLE").unwrap();
    }

    /// M4 (re-graded Important): a partitioned table's index is not a bitbm25 index a call can
    /// read: an explicit query stays standalone instead of failing.
    #[pg_test]
    fn review_partitioned_index_skipped() {
        Spi::run("CREATE TABLE pt (id int, body text) PARTITION BY RANGE (id); CREATE TABLE pt1 PARTITION OF pt FOR VALUES FROM (0) TO (100); INSERT INTO pt VALUES (1, 'apple pie'); CREATE INDEX pt_idx ON pt USING bitbm25 (body)").unwrap();
        assert_eq!(runs("SELECT bitbm25.highlight(body, query => 'apple') FROM pt"), "<b>apple</b> pie");
    }

    /// The `_bound` twins are callable by anyone with any index: a caller who couldn't read the
    /// rows (no SELECT, or row-level security) gets the standalone scoring, never the index's df
    /// (security review 3, the dispatcher's ruling); through a view the marks stay right.
    #[pg_test]
    fn bound_twins_without_select_score_standalone() {
        Spi::run(
            "CREATE TABLE sd (id int, body text); INSERT INTO sd SELECT g, 'common filler' FROM generate_series(1, 99) g;
             INSERT INTO sd VALUES (100, 'common xxxxxxxxxx yyyyyyyyyy rare'); CREATE INDEX sd_idx ON sd USING bitbm25 (body);
             CREATE VIEW sdv AS SELECT * FROM sd;
             CREATE ROLE fn_twin; GRANT USAGE ON SCHEMA public TO fn_twin; GRANT SELECT ON sdv TO fn_twin",
        )
        .unwrap();
        let doc = "'common xxxxxxxxxx yyyyyyyyyy rare'";
        let twin = format!("SELECT bitbm25.snippet_bound({doc}, '<b>', '</b>', 10, ARRAY['rare OR common'], 'sd_idx'::regclass, 1::int2, NULL)");
        let standalone = format!("SELECT bitbm25.snippet({doc}, max_num_chars => 10, query => 'rare OR common')");
        let nulls = ["NULL"; 23].join(", ");
        let hl_twin = format!("SELECT bitbm25.highlight_bound({doc}, '<b>', '</b>', ARRAY['rare OR common'], 'sd_idx'::regclass, 1::int2, NULL, {nulls})");
        let hl_standalone = format!("SELECT bitbm25.highlight({doc}, query => 'rare OR common')");
        let via_view = "SELECT bitbm25.snippet(body, max_num_chars => 10, query => 'rare OR common') FROM sdv ORDER BY id DESC LIMIT 1";
        assert_eq!(runs(&twin), "<b>rare</b>", "the owner scores with df");
        assert_eq!(runs(via_view), "<b>rare</b>");
        Spi::run("SET ROLE fn_twin").unwrap();
        assert_eq!(runs(&twin), runs(&standalone), "no SELECT on sd: the twin scores as the standalone function");
        assert_eq!(runs(&standalone), "<b>common</b>");
        assert_eq!(runs(&hl_twin), runs(&hl_standalone));
        assert_eq!(runs(via_view), "<b>common</b>", "through the view: right marks, standalone scoring");
        Spi::run("RESET ROLE").unwrap();
    }

    /// A plain statement's plan is what it was before this piece (the binding key masked).
    #[pg_test]
    fn plain_plan_unchanged() {
        bound_tables();
        let got: String = Spi::connect(|c| c.select("EXPLAIN (VERBOSE, COSTS OFF) SELECT id FROM docs WHERE body ==> 'apple' ORDER BY bitbm25.score(ctid) DESC LIMIT 10", None, &[]).unwrap().map(|r| r.get::<String>(1).unwrap().unwrap()).collect::<Vec<_>>().join("\n"));
        // the binding key is a per-backend counter: `'<n>'::bigint`
        let masked = got.split("score_bound(ctid, '").map(|p| p.trim_start_matches(|c: char| c.is_ascii_digit()).trim_start_matches("'::bigint").to_string()).collect::<Vec<_>>().join("score_bound(ctid, <K>");
        assert_eq!(masked, PLAIN_PLAN, "{got}");
    }

    /// The plan at W2 (6dd8b3c): part A edits nothing on this path.
    const PLAIN_PLAN: &str = "Limit\n  Output: id, (bitbm25.score_bound(ctid, <K>))\n  ->  Result\n        Output: id, bitbm25.score_bound(ctid, <K>)\n        ->  Custom Scan (bitbm25) on public.docs\n              Output: id, ctid\n              Index: docs_idx\n              Predicate: Leaf 0\n              Sort Keys: score DESC\n              Limit Hint: 10";

    // ---- Part B, Task B0: part A's cases that need Query shape's surface ----

    #[pg_test]
    fn highlight_join_query_text() {
        Spi::run(
            "CREATE TABLE posts (id int, body text); INSERT INTO posts VALUES (1, 'apple pie and cream'), (2, 'banana bread');
             CREATE INDEX posts_idx ON posts USING bitbm25 (body);
             CREATE TABLE writers (id int, topics text); INSERT INTO writers VALUES (1, 'cream OR banana')",
        )
        .unwrap();
        let got: Vec<String> = Spi::connect(|c| c.select("SELECT bitbm25.highlight(p.body) FROM posts p JOIN writers a ON p.body ==> a.topics ORDER BY p.id", None, &[]).unwrap().map(|r| r.get::<String>(1).unwrap().unwrap()).collect());
        assert_eq!(got, ["apple pie and <b>cream</b>", "<b>banana</b> bread"]);
    }

    #[pg_test]
    fn highlight_any_array() {
        bound_tables();
        let sql = "SELECT bitbm25.highlight(body) FROM docs WHERE body ==> ANY (ARRAY['apple', 'pie'])";
        assert_eq!(decision(sql), "apple,pie|docs_idx|1|null");
        assert_eq!(runs(sql), "<b>apple</b> <b>pie</b>");
    }

    #[pg_test]
    fn highlight_alias_field() {
        Spi::run(
            "CREATE TABLE al (id int, body text); INSERT INTO al VALUES (1, 'running runs');
             CREATE INDEX al_idx ON al USING bitbm25 (body bitbm25_text_ops (stemmer = 'en'), (bitbm25.alias(body, 'plain')))",
        )
        .unwrap();
        assert_eq!(runs("SELECT bitbm25.highlight(body) FROM al WHERE body ==> 'running'"), "<b>running</b> <b>runs</b>");
        assert_eq!(runs("SELECT bitbm25.highlight(bitbm25.alias(body, 'plain')) FROM al WHERE bitbm25.alias(body, 'plain') ==> 'running'"), "<b>running</b> runs");
        assert_eq!(tokens("SELECT * FROM bitbm25.tokenize('running', 'al_idx', field => 'plain')"), [t("running", 0, 0, 7)]);
        assert_eq!(tokens("SELECT * FROM bitbm25.tokenize('running', 'al_idx', field => 'body')"), [t("run", 0, 0, 7)]);
        let f = fields("SELECT * FROM bitbm25.tokenize('running', 'al_idx')");
        assert_eq!(id_of(&f), "field-ambiguous", "{f:?}");
        assert!(f[2].contains("body, plain"), "the alias is listed by its name: {f:?}");
    }

    #[pg_test]
    fn highlight_constant_score_text() {
        bound_tables();
        assert_eq!(runs("SELECT bitbm25.highlight(body) FROM docs WHERE body ==> '(apple pie)^=1'"), "<b>apple</b> <b>pie</b>");
    }

    #[pg_test]
    fn highlight_at_least() {
        Spi::run("CREATE TABLE atl (id int, body text); INSERT INTO atl VALUES (1, 'a b'), (2, 'a x'); CREATE INDEX atl_idx ON atl USING bitbm25 (body)").unwrap();
        let got: Vec<String> = Spi::connect(|c| c.select("SELECT bitbm25.highlight(body) FROM atl WHERE body ==> 'AT LEAST 2 OF [a, b, c]'", None, &[]).unwrap().map(|r| r.get::<String>(1).unwrap().unwrap()).collect());
        assert_eq!(got, ["<b>a</b> <b>b</b>"]);
    }

    #[pg_test]
    fn explain_query_at_least() {
        bound_tables();
        let e = jsonb("SELECT bitbm25.explain_query('docs_idx', 'AT LEAST 2 OF [apple, pie, tart]', 'body')");
        assert_eq!(e["tree"]["kind"], "at_least", "{e}");
        assert_eq!(e["tree"]["kids"].as_array().map(Vec::len), Some(3), "{e}");
    }

    // ---- Part B, Task B3: score_stop_words (catalog only) ----

    /// 30 rows: every row holding `cat` holds `zebra`; `zebra dog` rows hold no `cat`. (`the`, the
    /// plan's word, is a stop word of the default analyzer: never indexed.)
    fn stop_words_table() {
        Spi::run(
            "CREATE TABLE sw (id int, body text);
             INSERT INTO sw SELECT i, CASE i % 3 WHEN 0 THEN 'zebra cat sat' WHEN 1 THEN 'zebra dog' ELSE 'yak cat and zebra hat' END FROM generate_series(1, 30) i;
             CREATE INDEX sw_idx ON sw USING bitbm25 (body) WITH (score_stop_words = 'zebra,yak')",
        )
        .unwrap();
    }

    fn floats(sql: &str) -> Vec<f32> {
        Spi::connect(|c| c.select(sql, None, &[]).unwrap().map(|r| r.get::<f32>(1).unwrap().unwrap()).collect())
    }

    #[pg_test]
    fn score_stop_words_parsed() {
        stop_words_table();
        let words = || crate::options::score_stop_words(&crate::testing::open_named("sw_idx"));
        assert_eq!(words(), ["zebra", "yak"]);
        Spi::run("ALTER INDEX sw_idx SET (score_stop_words = ' zebra ')").unwrap();
        assert_eq!(runs("SELECT count(*)::text FROM sw WHERE body ==> 'cat'"), "20", "no reindex-required");
        assert_eq!(words(), ["zebra"]);
        Spi::run("ALTER INDEX sw_idx RESET (score_stop_words)").unwrap();
        assert!(words().is_empty());
    }

    #[pg_test]
    fn score_stop_words_plain_score_unaffected() {
        stop_words_table();
        let q = |t: &str| floats(&format!("SELECT bitbm25.score(ctid) FROM {t} WHERE body ==> 'zebra cat' ORDER BY id"));
        let with = q("sw");
        assert_eq!(with.len(), 20, "the default operator is AND");
        Spi::run("ALTER INDEX sw_idx RESET (score_stop_words)").unwrap();
        assert_eq!(q("sw"), with);
        Spi::run("CREATE TABLE sw2 AS SELECT * FROM sw; CREATE INDEX sw2_idx ON sw2 USING bitbm25 (body)").unwrap();
        assert_eq!(q("sw2"), with, "the same as an index without the option");
    }

    #[pg_test]
    fn score_stop_words_alter_without_reindex() {
        stop_words_table();
        Spi::run("ALTER INDEX sw_idx SET (score_stop_words = 'zebra')").unwrap();
        let the_cat = floats("SELECT bitbm25.score(ctid, dense_ratio => 2) FROM sw WHERE body ==> 'zebra cat' ORDER BY id");
        let cat = floats("SELECT bitbm25.score(ctid) FROM sw WHERE body ==> 'cat' ORDER BY id");
        assert_eq!(the_cat.len(), 20);
        assert_eq!(the_cat, cat);
    }

    // ---- Part B, Task B4: declarations ----

    #[pg_test]
    fn score_signature() {
        let has = |sig: &str| runs(&format!("SELECT (to_regprocedure('{sig}') IS NOT NULL)::text")) == "true";
        // two forms that never share an arity (Lead decision 2): the options form needs dense_ratio
        assert!(has("bitbm25.score(tid,real,real,real,text[],text[])"));
        assert!(has("bitbm25.score(tid)"));
        let required = runs("SELECT pronargdefaults::text FROM pg_proc WHERE oid = 'bitbm25.score(tid,real,real,real,text[],text[])'::regprocedure");
        assert_eq!(required, "4", "dense_ratio has no default");
        for sig in [
            "bitbm25.score_bound(tid,bigint)",
            "bitbm25.score_variant_bound(tid,bigint,integer)",
            "bitbm25.max_score(tid)",
            "bitbm25.max_score_bound(tid,bigint)",
            "bitbm25.explain_score(tid)",
            "bitbm25.explain_score_bound(tid,bigint,integer)",
            "bitbm25.score_inspect(regclass,text,real,text[],text[],text,text[])",
            "bitbm25.more_like_this(regclass,text,text,text[],integer,integer,integer,integer,integer,integer,real,text[])",
            "bitbm25.more_like_this(regclass,jsonb,text,text[],integer,integer,integer,integer,integer,integer,real,text[])",
        ] {
            assert!(has(sig), "{sig}");
        }
        // a plain call is the one-argument form, bound as score_bound(ctid, K)
        bound_tables();
        let plan: String = Spi::connect(|c| c.select("EXPLAIN (VERBOSE, COSTS OFF) SELECT bitbm25.score(ctid) FROM docs WHERE body ==> 'apple'", None, &[]).unwrap().map(|r| r.get::<String>(1).unwrap().unwrap()).collect::<Vec<_>>().join("\n"));
        assert!(plan.contains("bitbm25.score_bound(ctid, '") && plan.contains("'::bigint)"), "{plan}");
        assert_eq!(floats("SELECT bitbm25.score(ctid) FROM docs WHERE body ==> 'apple'").len(), 1);
    }

    // ---- Part B, Task B5: binding ----

    /// A fixed xorshift stream, for the golden table and queries.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
        /// A word, skewed toward low numbers (a few dense terms, many rare).
        fn word(&mut self) -> String {
            let a = self.below(200);
            format!("w{}", a * self.below(200) / 200)
        }
    }

    /// The golden table (5,000 rows) as SQL, and 200 TINQL queries: both fixed.
    fn golden_inputs() -> (String, Vec<String>) {
        let mut r = Rng(0x9e37_79b9_7f4a_7c15);
        let rows: Vec<String> = (1..=5000)
            .map(|id| {
                let n = 3 + r.below(28);
                let body: Vec<String> = (0..n).map(|_| r.word()).collect();
                format!("({id}, '{}')", body.join(" "))
            })
            .collect();
        let setup = format!(
            "CREATE TABLE gold (id int, body text);\nINSERT INTO gold VALUES {};\nCREATE INDEX gold_idx ON gold USING bitbm25 (body) WITH (positions = true);\n",
            rows.join(",\n")
        );
        let mut queries = Vec::new();
        for _ in 0..200 {
            let (a, b, c) = (r.word(), r.word(), r.word());
            queries.push(match r.below(9) {
                0 => a,
                1 => format!("{a} {b}"),
                2 => format!("{a} OR {b}"),
                3 => format!("{a} OR {b} OR {c}"),
                4 => format!("{a} AND NOT {b}"),
                5 => format!("\"{a} {b}\""),
                6 => format!("{a}^2 OR {b}^0.5"),
                7 => format!("({a} OR {b}) {c}"),
                _ => format!("{a} OR ({b} AND NOT {c})"),
            });
        }
        (setup, queries)
    }

    /// One query's top 10 as `q<TAB>id<TAB>score bits` lines (the same SQL pinned the golden file
    /// at W3a through psql).
    fn golden_sql(i: usize, q: &str) -> String {
        format!("SELECT {i}, id, encode(float4send(bitbm25.score(ctid)), 'hex') FROM gold WHERE body ==> '{q}' ORDER BY bitbm25.score(ctid) DESC LIMIT 10;")
    }

    /// The default score of 200 queries' top 10 is W3a's, bit for bit (anti-goal 1). With
    /// `BITBM25_PIN=<dir>` the test writes the SQL that pinned it (`gold-setup.sql`,
    /// `gold-queries.sql`), run at W3a with `psql -At -F '\t'` into `pg/src/golden/default_scores.tsv`.
    #[pg_test]
    fn default_score_unchanged() {
        let (setup, queries) = golden_inputs();
        if let Ok(dir) = std::env::var("BITBM25_PIN") {
            std::fs::write(format!("{dir}/gold-setup.sql"), &setup).unwrap();
            let all: Vec<String> = queries.iter().enumerate().map(|(i, q)| golden_sql(i, q)).collect();
            std::fs::write(format!("{dir}/gold-queries.sql"), all.join("\n") + "\n").unwrap();
        }
        Spi::run(&setup).unwrap();
        // the scan's top k, as pinned: a Sort over the row scan, priced in heap order (Query
        // shape's ruling 23), competes with it on this unvacuumed table and orders ties its own way
        Spi::run("SET LOCAL enable_sort = off").unwrap();
        let mut got = Vec::new();
        for (i, q) in queries.iter().enumerate() {
            Spi::connect(|c| {
                for r in c.select(&golden_sql(i, q), None, &[]).unwrap() {
                    got.push(format!("{}\t{}\t{}", r.get::<i32>(1).unwrap().unwrap(), r.get::<i32>(2).unwrap().unwrap(), r.get::<String>(3).unwrap().unwrap()));
                }
            });
        }
        let want: Vec<&str> = include_str!("golden/default_scores.tsv").lines().collect();
        assert!(want.len() > 1000, "{} golden rows", want.len());
        assert_eq!(got.len(), want.len());
        for (g, w) in got.iter().zip(&want) {
            assert_eq!(g, w);
        }
    }

    fn plan_of(sql: &str) -> String {
        Spi::connect(|c| c.select(&format!("EXPLAIN (VERBOSE, COSTS OFF) {sql}"), None, &[]).unwrap().map(|r| r.get::<String>(1).unwrap().unwrap()).collect::<Vec<_>>().join("\n"))
    }

    /// A score without elision is BM25's: for every row that a query of terms finds, the formula
    /// computed in SQL from `tokenize`'s tokens, within 1e-6 (a `real` has 6e-8). t/033 can't ask this of
    /// Lead, whose `tin.full_score` rounds what it computes from.
    #[pg_test]
    fn score_is_the_bm25_formula() {
        Spi::run("CREATE TABLE fs (id int, body text); INSERT INTO fs SELECT n, t FROM bitbm25.test_corpus(3000, 41, 40) WITH ORDINALITY AS c(t, n); INSERT INTO fs VALUES (3001, NULL), (3002, ''), (3003, 'running runs run t1 t1 t1'), (3004, repeat('t7 ', 500))").unwrap();
        let mut rows = 0;
        for (index, options) in [("positions = true", ""), ("stemmer = 'en', tokenizer = 'whitespace'", ", stemmer => 'en', tokenizer => 'whitespace'")] {
            Spi::run(&format!(
                "DROP INDEX IF EXISTS fs_idx; CREATE INDEX fs_idx ON fs USING bitbm25 (body) WITH ({index});
                 DROP TABLE IF EXISTS tf; CREATE TABLE tf AS SELECT id, token, count(*)::float8 AS tf FROM fs, bitbm25.tokenize(body{options}) GROUP BY 1, 2"
            ))
            .unwrap();
            for (query, terms) in [("t1", "t1"), ("t0 OR t7 OR t150", "t0,t7,t150"), ("t1 AND t3", "t1,t3"), ("running OR t1", if options.is_empty() { "running,t1" } else { "run,t1" }), ("t290 OR nosuchterm", "t290")] {
                for (k1, b) in [(1.2, 0.75), (0.9, 0.4), (2.0, 0.0), (0.0, 1.0)] {
                    let (worst, n, apart) = Spi::get_three::<f64, i64, i64>(&format!(
                        "WITH f AS (SELECT count(body)::float8 AS n, (SELECT sum(tf) FROM tf) / count(body) AS avgdl FROM fs),
                              dl AS (SELECT id, sum(tf) AS dl FROM tf GROUP BY id),
                              df AS (SELECT token, count(*)::float8 AS df FROM tf WHERE token = ANY ('{{{terms}}}') GROUP BY token),
                              want AS (SELECT id, sum(ln(1 + (n - df + 0.5) / (df + 0.5)) * tf * ({k1} + 1) / (tf + {k1} * (1 - {b} + {b} * dl / avgdl))) AS score
                                       FROM tf JOIN df USING (token) JOIN dl USING (id), f GROUP BY id),
                              got AS (SELECT id, bitbm25.score(ctid, dense_ratio => NULL, k1 => {k1}, b => {b})::float8 AS score FROM fs WHERE body ==> '{query}')
                         SELECT max(abs(got.score / want.score - 1)), count(got.id), count(*) FILTER (WHERE want.id IS NULL) FROM got LEFT JOIN want USING (id)"
                    ))
                    .unwrap();
                    assert!(worst.unwrap() < 1e-6 && apart == Some(0), "{query} with k1 {k1}, b {b} ({index}): {worst:?} apart, {apart:?} rows without a term");
                    rows += n.unwrap();
                }
            }
        }
        assert!(rows > 20_000, "only {rows} scores compared");
    }

    #[pg_test]
    fn own_k1_binds_plain_score() {
        bound_tables();
        // an options call whose options are all NULL, or the fields' own k1 and b, is the plain score
        for opts in ["", ", k1 => 1.2", ", b => 0.75", ", k1 => 1.2, b => 0.75"] {
            let p = plan_of(&format!("SELECT bitbm25.score(ctid, dense_ratio => NULL{opts}) FROM docs WHERE body ==> 'apple'"));
            assert!(p.contains("bitbm25.score_bound(ctid, '") && !p.contains("variant"), "{opts}: {p}");
        }
        let p = plan_of("SELECT bitbm25.score(ctid, dense_ratio => NULL, k1 => 2) FROM docs WHERE body ==> 'apple'");
        assert!(p.contains("bitbm25.score_variant_bound(ctid, '") && p.contains("'::bigint, 0)"), "{p}");
        // the same options are one variant; others another
        let p = plan_of("SELECT bitbm25.score(ctid, dense_ratio => NULL, k1 => 2), bitbm25.score(ctid, dense_ratio => NULL, k1 => 2), bitbm25.score(ctid, dense_ratio => NULL, k1 => 3, b => 0.5) FROM docs WHERE body ==> 'apple'");
        assert_eq!(p.matches("'::bigint, 0)").count(), 2, "{p}");
        assert_eq!(p.matches("'::bigint, 1)").count(), 1, "{p}");
    }

    #[pg_test]
    fn bind_max_and_explain() {
        bound_tables();
        let p = plan_of("SELECT bitbm25.max_score(ctid), bitbm25.explain_score(ctid) FROM docs WHERE body ==> 'apple'");
        assert!(p.contains("bitbm25.max_score_bound(ctid, '") && p.contains("bitbm25.explain_score_bound(ctid, '") && p.contains("'::bigint, '-1'::integer)"), "{p}");
        // under a policy, explain_score is its variant
        let p = plan_of("SELECT bitbm25.score(ctid, dense_ratio => 0.5), bitbm25.explain_score(ctid) FROM docs WHERE body ==> 'apple'");
        assert!(p.contains("bitbm25.score_bound(ctid, '") && p.contains("bitbm25.explain_score_bound(ctid, '") && p.contains("'::bigint, 0)"), "{p}");
    }

    #[pg_test]
    fn score_options_differ() {
        bound_tables();
        let f = fields("SELECT bitbm25.score(ctid, dense_ratio => 0.1), bitbm25.score(ctid, dense_ratio => 0.2) FROM docs WHERE body ==> 'apple'");
        assert_eq!((f[0].as_str(), id_of(&f)), ("42601", "score-options-differ"), "{f:?}");
        assert!(f[2].contains("dense_ratio => 0.1") && f[2].contains("dense_ratio => 0.2"), "{f:?}");
        let f = fields("SELECT bitbm25.score(ctid), bitbm25.score(ctid, dense_ratio => NULL, term_add => ARRAY['pie']) FROM docs WHERE body ==> 'apple'");
        assert_eq!(id_of(&f), "score-options-differ", "{f:?}");
        // k1 and b may differ
        plan_of("SELECT bitbm25.score(ctid, dense_ratio => NULL, k1 => 2), bitbm25.score(ctid, dense_ratio => NULL, k1 => 3), bitbm25.score(ctid) FROM docs WHERE body ==> 'apple'");
    }

    #[pg_test]
    fn score_option_not_constant() {
        bound_tables();
        let f = fields("SELECT bitbm25.score(ctid, dense_ratio => NULL, k1 => random()::real) FROM docs WHERE body ==> 'apple'");
        assert_eq!((f[0].as_str(), id_of(&f)), ("42601", "score-option-not-constant"), "{f:?}");
        assert!(f[1].contains("k1"), "{f:?}");
        let f = fields("SELECT bitbm25.score(ctid, dense_ratio => NULL, term_add => ARRAY[body]) FROM docs WHERE body ==> 'apple'");
        assert_eq!(id_of(&f), "score-option-not-constant", "{f:?}");
    }

    #[pg_test]
    fn score_option_out_of_range() {
        bound_tables();
        for (opt, domain) in [("dense_ratio => NULL, k1 => 10001", "between 0 and 10000"), ("dense_ratio => NULL, b => 1.5", "between 0 and 1"), ("dense_ratio => -1", "at least 0"), ("dense_ratio => 'NaN'", "finite")] {
            let f = fields(&format!("SELECT bitbm25.score(ctid, {opt}) FROM docs WHERE body ==> 'apple'"));
            assert_eq!((f[0].as_str(), id_of(&f)), ("22023", "score-option-out-of-range"), "{opt}: {f:?}");
            assert!(f[2].contains(domain), "{opt}: {f:?}");
        }
        plan_of("SELECT bitbm25.score(ctid, dense_ratio => 0, k1 => 10000, b => 0) FROM docs WHERE body ==> 'apple'");
    }

    #[pg_test]
    fn score_option_conflict() {
        bound_tables();
        let f = fields("SELECT bitbm25.score(ctid, dense_ratio => NULL, term_add => ARRAY['a'], term_replace => ARRAY['b']) FROM docs WHERE body ==> 'apple'");
        assert_eq!((f[0].as_str(), id_of(&f)), ("22023", "score-option-conflict"), "{f:?}");
        let f = fields("SELECT bitbm25.score(ctid, dense_ratio => NULL, term_add => ARRAY['a']) FROM docs WHERE bitbm25.disjunction_max(ARRAY[body ==> 'apple', body ==> 'pie'])");
        assert_eq!((f[0].as_str(), id_of(&f)), ("22023", "score-option-conflict"), "{f:?}");
        assert!(f[1].contains("dis-max"), "{f:?}");
        // dense_ratio, k1 and b are fine beside a dis-max
        plan_of("SELECT bitbm25.score(ctid, dense_ratio => 0.5, k1 => 2) FROM docs WHERE bitbm25.disjunction_max(ARRAY[body ==> 'apple', body ==> 'pie'])");
    }

    #[pg_test]
    fn policy_drives_scan() {
        bound_tables();
        let p = plan_of("SELECT id FROM docs WHERE body ==> 'apple' ORDER BY bitbm25.score(ctid, dense_ratio => 0.1) DESC LIMIT 10");
        assert!(p.contains("Sort Keys: score DESC") && !p.contains("->  Sort"), "{p}");
        let p = plan_of("SELECT id FROM docs WHERE body ==> 'apple' ORDER BY bitbm25.score(ctid, dense_ratio => NULL, k1 => 2) DESC LIMIT 10");
        assert!(p.contains("->  Sort") && !p.contains("Sort Keys: score DESC"), "{p}");
    }

    // ---- Part B, Task B6: execution ----

    /// 400 rows whose terms run from dense (t0, t1) to rare, and their index.
    fn variant_table() {
        let docs = bitbm25::oracle::corpus(400, 23, 12);
        let rows: Vec<String> = docs.iter().enumerate().map(|(i, d)| format!("({}, '{d}')", i + 1)).collect();
        Spi::run(&format!("CREATE TABLE vr (id int, body text); INSERT INTO vr VALUES {}; CREATE INDEX vr_idx ON vr USING bitbm25 (body)", rows.join(","))).unwrap();
    }

    const VQ: &str = "t0 OR t7 OR t31";

    fn id_scores(sql: &str) -> Vec<(i32, f32)> {
        Spi::connect(|c| c.select(sql, None, &[]).unwrap().map(|r| (r.get::<i32>(1).unwrap().unwrap(), r.get::<f32>(2).unwrap().unwrap())).collect())
    }

    /// `(id, score, f64 sum, mass)` of every row of vr matching `query`, by `Rescore` over vr_idx's
    /// parts as a scan builds it; `mass` sums the contributions' magnitudes.
    fn rescored(query: &str, policy: &bitbm25::Policy, k1: Option<f64>, b: Option<f64>) -> Vec<(i32, f32, f64, f64)> {
        rescored_on("vr", query, policy, k1, b)
    }

    /// `rescored` over table `t` (`id`, `body`) and its index `<t>_idx`.
    fn rescored_on(t: &str, query: &str, policy: &bitbm25::Policy, k1: Option<f64>, b: Option<f64>) -> Vec<(i32, f32, f64, f64)> {
        let rel = crate::testing::open_named(&format!("{t}_idx"));
        let view = crate::view::open_view(&rel);
        let schema = crate::descriptor::engine_schema_of(&view.desc);
        let (q, w) = crate::tinql::parse(&schema.fields[0], query).unwrap();
        let pinned: Vec<std::collections::HashSet<String>> = vec![q.pinned_terms().into_iter().map(str::to_string).collect()];
        let search = bitbm25::Search::new(view.all_parts(), bitbm25::Pred::Leaf { field: 0, query: q, weight: w }).unwrap();
        let r = bitbm25::Rescore::new(&search, &schema, policy, &pinned).unwrap();
        let rows: Vec<(i32, String)> = Spi::connect(|c| c.select(&format!("SELECT id, body FROM {t} WHERE body ==> '{query}' ORDER BY id"), None, &[]).unwrap().map(|r| (r.get(1).unwrap().unwrap(), r.get(2).unwrap().unwrap())).collect());
        rows.iter()
            .map(|(id, body)| {
                let text = |f: u16| (f == 0).then_some(bitbm25::TextValue::One(body));
                let e = r.explain(&[bitbm25::Truth::True], &text, k1, b).unwrap();
                let mass = e.leaves.iter().flat_map(|l| &l.terms).map(|t| t.contribution.abs()).sum();
                (*id, r.score(&[bitbm25::Truth::True], &text, k1, b).unwrap(), e.sum, mass)
            })
            .collect()
    }

    fn policy(dense_ratio: Option<f32>, edit: Option<bitbm25::TermEdit>) -> bitbm25::Policy {
        bitbm25::Policy { dense_ratio: dense_ratio.map(f64::from), stop_words: Vec::new(), edit }
    }

    fn strings(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    fn assert_same_bits(got: &[(i32, f32)], want: &[(i32, f32, f64, f64)], what: &str) {
        assert_eq!(got.len(), want.len(), "{what}");
        assert!(!got.is_empty(), "{what}");
        for (g, w) in got.iter().zip(want) {
            assert_eq!((g.0, g.1.to_bits()), (w.0, w.1.to_bits()), "{what}: {} against {}", g.1, w.1);
        }
    }

    #[pg_test]
    fn variant_scores_equal_rescore() {
        use bitbm25::TermEdit::{Add, Replace};
        variant_table();
        for (opts, policy, k1, b) in [
            ("dense_ratio => NULL, k1 => 2", policy(None, None), Some(2.0), None),
            ("dense_ratio => NULL, b => 0.3", policy(None, None), None, Some(f64::from(0.3f32))),
            ("dense_ratio => 0.1, k1 => 0.5", policy(Some(0.1), None), Some(0.5), None),
            ("dense_ratio => NULL, term_add => ARRAY['t2', 't7']", policy(None, Some(Add(strings(&["t2", "t7"])))), None, None),
            ("dense_ratio => NULL, term_replace => ARRAY['t2']", policy(None, Some(Replace(strings(&["t2"])))), None, None),
            ("dense_ratio => 0.1, k1 => 3, b => 0.5, term_add => ARRAY['t3']", policy(Some(0.1), Some(Add(strings(&["t3"])))), Some(3.0), Some(0.5)),
        ] {
            let got = id_scores(&format!("SELECT id, bitbm25.score(ctid, {opts}) FROM vr WHERE body ==> '{VQ}' ORDER BY id"));
            assert_same_bits(&got, &rescored(VQ, &policy, k1, b), opts);
        }
    }

    #[pg_test]
    fn two_k1_variants_one_statement() {
        variant_table();
        let rows: Vec<(i32, f32, f32)> = Spi::connect(|c| {
            c.select(&format!("SELECT id, bitbm25.score(ctid, dense_ratio => NULL, k1 => 2), bitbm25.score(ctid, dense_ratio => NULL, k1 => 3) FROM vr WHERE body ==> '{VQ}' ORDER BY id"), None, &[])
                .unwrap()
                .map(|r| (r.get(1).unwrap().unwrap(), r.get(2).unwrap().unwrap(), r.get(3).unwrap().unwrap()))
                .collect()
        });
        let two: Vec<(i32, f32)> = rows.iter().map(|r| (r.0, r.1)).collect();
        let three: Vec<(i32, f32)> = rows.iter().map(|r| (r.0, r.2)).collect();
        assert_same_bits(&two, &rescored(VQ, &policy(None, None), Some(2.0), None), "k1 => 2");
        assert_same_bits(&three, &rescored(VQ, &policy(None, None), Some(3.0), None), "k1 => 3");
    }

    #[pg_test]
    fn variant_above_sort_and_limit() {
        variant_table();
        let want = rescored(VQ, &policy(None, None), Some(2.0), None);
        let call = "bitbm25.score(ctid, dense_ratio => NULL, k1 => 2)";
        // read above the Sort and the Limit (Postgres postpones a costly target past them)
        let sql = format!("SELECT id, {call} FROM vr WHERE body ==> '{VQ}' ORDER BY id DESC LIMIT 5");
        let p = plan_of(&sql);
        let output_of = |node: &str| p.lines().skip_while(|l| !l.contains(node)).nth(1).unwrap_or("").to_string();
        assert!(output_of("Limit").contains("score_variant_bound") && !output_of("Custom Scan").contains("score_variant_bound"), "{p}");
        let got = id_scores(&sql);
        let mut w: Vec<_> = want.iter().rev().take(5).cloned().collect();
        w.sort_by_key(|x| std::cmp::Reverse(x.0));
        assert_same_bits(&got, &w, "ordered by id");
        // ordered by the variant itself: the sort runs above the scan
        let got = id_scores(&format!("SELECT id, {call} FROM vr WHERE body ==> '{VQ}' ORDER BY {call} DESC, id LIMIT 5"));
        let mut w = want.clone();
        w.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        w.truncate(5);
        assert_same_bits(&got, &w, "ordered by the variant");
    }

    #[pg_test]
    fn driving_policy_equals_rescore() {
        variant_table();
        let sql = format!("SELECT id, bitbm25.score(ctid, dense_ratio => 0.1) FROM vr WHERE body ==> '{VQ}' ORDER BY bitbm25.score(ctid, dense_ratio => 0.1) DESC LIMIT 10");
        let p = plan_of(&sql);
        assert!(p.contains("Sort Keys: score DESC") && !p.contains("->  Sort"), "pruned: {p}");
        let got: Vec<(u64, f32)> = id_scores(&sql).into_iter().map(|(id, s)| (id as u64, s)).collect();
        let mut want: Vec<(u64, f64, f64)> = rescored(VQ, &policy(Some(0.1), None), None, None).into_iter().map(|(id, _, sum, mass)| (id as u64, sum, mass)).collect();
        want.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        bitbm25::oracle::check_ranking_mass(&got, &want, 10).unwrap();
        // the policy elides something here: some row's score differs from the plain one
        let plain = id_scores(&format!("SELECT id, bitbm25.score(ctid) FROM vr WHERE body ==> '{VQ}' ORDER BY id"));
        let elided = id_scores(&format!("SELECT id, bitbm25.score(ctid, dense_ratio => 0.1) FROM vr WHERE body ==> '{VQ}' ORDER BY id"));
        assert!(plain.iter().zip(&elided).any(|(a, b)| a.1 != b.1), "nothing was dense");
    }

    #[pg_test]
    fn max_score_is_max() {
        variant_table();
        let one = |sql: &str| Spi::get_one::<f32>(sql).unwrap().unwrap();
        // the default policy: the scan's own score
        let max = one(&format!("SELECT max(bitbm25.score(ctid)) FROM vr WHERE body ==> '{VQ}'"));
        assert_eq!(one(&format!("SELECT bitbm25.max_score(ctid) FROM vr WHERE body ==> '{VQ}' LIMIT 1")).to_bits(), max.to_bits());
        // an elided policy, and a term-edit policy (every candidate rescored)
        for opts in ["dense_ratio => 0.1", "dense_ratio => NULL, term_add => ARRAY['t2']"] {
            let rows: Vec<(f32, f32)> = Spi::connect(|c| {
                c.select(&format!("SELECT bitbm25.score(ctid, {opts}), bitbm25.max_score(ctid) FROM vr WHERE body ==> '{VQ}'"), None, &[]).unwrap().map(|r| (r.get(1).unwrap().unwrap(), r.get(2).unwrap().unwrap())).collect()
            });
            let max = rows.iter().map(|r| r.0).fold(f32::MIN, f32::max);
            assert!(rows.iter().all(|r| r.1.to_bits() == max.to_bits()), "{opts}: {max} against {:?}", rows.first());
        }
        // a row the snapshot doesn't see isn't a candidate
        let top = Spi::get_one::<i32>(&format!("SELECT id FROM vr WHERE body ==> '{VQ}' ORDER BY bitbm25.score(ctid) DESC LIMIT 1")).unwrap().unwrap();
        Spi::run(&format!("DELETE FROM vr WHERE id = {top}")).unwrap();
        let max = one(&format!("SELECT max(bitbm25.score(ctid)) FROM vr WHERE body ==> '{VQ}'"));
        assert_eq!(one(&format!("SELECT bitbm25.max_score(ctid) FROM vr WHERE body ==> '{VQ}' LIMIT 1")).to_bits(), max.to_bits());
        // leaves on several indexes: every candidate scored
        Spi::run(
            "CREATE TABLE mm (id int, title text, body text);
             INSERT INTO mm SELECT g, 'w' || g % 7 || ' w' || (g * 3) % 11, 'w' || g % 5 || ' w' || (g * 7) % 13 FROM generate_series(1, 500) g;
             CREATE INDEX mm_t ON mm USING bitbm25 (title); CREATE INDEX mm_b ON mm USING bitbm25 (body); ANALYZE mm",
        )
        .unwrap();
        let w = "title ==> 'w1 OR w3' OR body ==> 'w2'";
        assert!(plan_of(&format!("SELECT id FROM mm WHERE {w}")).contains("Source: mm_t"));
        // max_score over several indexes runs on the matcher (no streamed form: the merge's guard)
        let p = plan_of(&format!("SELECT bitbm25.max_score(ctid) FROM mm WHERE {w} LIMIT 1"));
        assert!(p.contains("Source: mm_t") && !p.contains("Combine:"), "{p}");
        let max = one(&format!("SELECT max(bitbm25.score(ctid)) FROM mm WHERE {w}"));
        assert_eq!(one(&format!("SELECT bitbm25.max_score(ctid) FROM mm WHERE {w} LIMIT 1")).to_bits(), max.to_bits());
    }

    /// The merge with Query shape's streamed forms (its rounds 2-3): part B's scoring runs on 0b's
    /// paths and the matcher only. Beside one index a bitmap source's intersect is the plain
    /// query's plan here, but a policy, a variant, max_score and explain_score keep 0b's plan, and
    /// the policy's scores (a multi plan would score the default silently).
    #[pg_test]
    fn scoring_keeps_off_multi_plans() {
        Spi::run(
            "CREATE TABLE ms (id int, body text, author_id int, pad text);
             INSERT INTO ms SELECT g, CASE WHEN g % 10 = 0 THEN 'x y' WHEN g % 3 = 0 THEN 'x x x z' ELSE 'y z' END,
               CASE WHEN g % 1000 = 0 THEN 42 ELSE 100 + g % 1000 END, repeat('p', 1000)
             FROM generate_series(1, 20000) g;
             CREATE INDEX ON ms (author_id); CREATE INDEX ms_b ON ms USING bitbm25 (body);
             ANALYZE ms; SET bitbm25.enable_index_probe = on",
        )
        .unwrap();
        let w = "body ==> 'x OR y' AND author_id = 42";
        for q in [format!("SELECT id FROM ms WHERE {w}"), format!("SELECT id, bitbm25.score(ctid) FROM ms WHERE {w}")] {
            let p = plan_of(&q);
            assert!(p.contains("Combine: intersect"), "{q}: {p}");
        }
        for call in ["bitbm25.score(ctid, dense_ratio => 0.5)", "bitbm25.score(ctid, dense_ratio => NULL, k1 => 2)", "bitbm25.max_score(ctid)", "bitbm25.explain_score(ctid)"] {
            let p = plan_of(&format!("SELECT id, {call} FROM ms WHERE {w}"));
            assert!(!p.contains("Combine:"), "{call}: {p}");
        }
        // the policy's scores: those of the same rows where no bitmap source can form
        let got = id_scores(&format!("SELECT id, bitbm25.score(ctid, dense_ratio => 0.5) FROM ms WHERE {w} ORDER BY id"));
        let want = id_scores("SELECT id, bitbm25.score(ctid, dense_ratio => 0.5) FROM ms WHERE body ==> 'x OR y' AND author_id + 0 = 42 ORDER BY id");
        assert_eq!(got.len(), 20);
        assert_eq!(got.iter().map(|x| (x.0, x.1.to_bits())).collect::<Vec<_>>(), want.iter().map(|x| (x.0, x.1.to_bits())).collect::<Vec<_>>());
        let plain = id_scores(&format!("SELECT id, bitbm25.score(ctid) FROM ms WHERE {w} ORDER BY id"));
        assert!(plain.iter().zip(&got).all(|(a, b)| a.1 != b.1), "y (in 70% of rows) is elided: {plain:?} {got:?}");
    }

    // ---- Final review ----

    /// C1: an option's parameter is checked against the option's type, as ExecEvalParamExtern
    /// checks one (a PL/pgSQL record field's type changes between runs of a generic plan).
    #[pg_test]
    fn option_parameter_type_checked() {
        bound_tables();
        Spi::run("SET LOCAL plan_cache_mode = force_generic_plan").unwrap();
        for (opt, good, bad, typ) in [("k1", "1.5::real", "'abc'::text", "(real)"), ("term_add", "ARRAY['pie']", "'pie'::text", "(text[])")] {
            let f = fields(&format!(
                "DO $d$ DECLARE r record; BEGIN FOR i IN 1..2 LOOP
                   IF i = 1 THEN SELECT {good} AS k INTO r; ELSE SELECT {bad} AS k INTO r; END IF;
                   PERFORM bitbm25.score(ctid, dense_ratio => NULL, {opt} => r.k) FROM docs WHERE body ==> 'apple';
                 END LOOP; END $d$"
            ));
            assert_eq!(f[0], "42804", "{opt}: {f:?}");
            assert!(f[1].starts_with("type of parameter ") && f[1].ends_with(&format!("(text) does not match that when preparing the plan {typ}")), "{opt}: {f:?}");
        }
    }

    /// I2: an aggregate ordered by a score under a policy is the row scan's (the aggregate scan
    /// computes the default score).
    #[pg_test]
    fn aggregate_order_by_policy_score() {
        variant_table();
        Spi::run("CREATE TABLE va AS SELECT * FROM vr; CREATE INDEX va_idx ON va USING bitbm25 (body, id)").unwrap();
        let agg = |score: &str| format!("SELECT array_agg(id ORDER BY {score} DESC, id)::text FROM va WHERE body ==> '{VQ}'");
        let policy = agg("bitbm25.score(ctid, dense_ratio => 0.1)");
        let got = Spi::get_one::<String>(&policy).unwrap();
        Spi::run("SET LOCAL bitbm25.enable_aggregate_scan = off").unwrap();
        let want = Spi::get_one::<String>(&policy).unwrap();
        assert_eq!(got, want);
        assert_ne!(Spi::get_one::<String>(&agg("bitbm25.score(ctid)")).unwrap(), want, "the policy reorders");
    }

    /// I3: a `k1` equal to the relation's own leaves' stays when a join-bound `==>` (on a field
    /// of another `k1`) joins the parameterized scan's tree: the scores are the inlined query's.
    #[pg_test]
    fn own_k1_with_a_join_leaf() {
        Spi::run(
            "CREATE TABLE pk (id int, title text, body text);
             INSERT INTO pk SELECT g, CASE WHEN g % 2 = 0 THEN 'x y' ELSE 'x' END, 'apple' || repeat(' pie', g % 5) || CASE WHEN g % 3 = 0 THEN ' apple' ELSE '' END FROM generate_series(1, 60) g;
             CREATE INDEX pk_idx ON pk USING bitbm25 (title, body bitbm25_text_ops (k1 = 2.0));
             CREATE TABLE wq (q text); INSERT INTO wq VALUES ('apple'); ANALYZE pk; ANALYZE wq;
             SET LOCAL enable_hashjoin = off; SET LOCAL enable_mergejoin = off",
        )
        .unwrap();
        let bits = |v: Vec<(i32, f32)>| v.into_iter().map(|(i, s)| (i, s.to_bits())).collect::<Vec<_>>();
        let joined = id_scores("SELECT p.id, bitbm25.score(p.ctid, dense_ratio => NULL, k1 => 1.2) FROM wq JOIN pk p ON p.body ==> wq.q WHERE p.title ==> 'x' ORDER BY p.id");
        let inlined = id_scores("SELECT p.id, bitbm25.score(p.ctid, dense_ratio => NULL, k1 => 1.2) FROM pk p WHERE p.body ==> 'apple' AND p.title ==> 'x' ORDER BY p.id");
        assert_eq!(inlined.len(), 60);
        assert_eq!(bits(joined), bits(inlined));
    }

    /// Minor 5 (ruling B4): a NULL tid returns NULL, as the STRICT one-argument score does.
    #[pg_test]
    fn score_options_null_tid() {
        assert_eq!(Spi::get_one::<bool>("SELECT bitbm25.score(NULL::tid, dense_ratio => 0.1) IS NULL").unwrap(), Some(true));
    }

    // ---- functions-b2 ----

    /// b2-1: an option over a parameter under an implicit cast (int for k1, varchar[] for
    /// term_add) or in an expression runs in the generic plan too: evaluated once when the scan
    /// starts, as Postgres evaluates an index scan's runtime keys. The plan cache turns generic
    /// at the sixth EXECUTE under `auto`.
    #[pg_test]
    fn option_expressions_in_generic_plans() {
        variant_table();
        let sql = |opts: &str| format!("SELECT id, bitbm25.score(ctid, dense_ratio => NULL, {opts}) FROM vr WHERE body ==> '{VQ}' ORDER BY id");
        Spi::run(&format!(
            "PREPARE b2_k1(int) AS {}; PREPARE b2_ta(varchar[]) AS {}; PREPARE b2_x(real) AS {}",
            sql("k1 => $1"),
            sql("term_add => $1"),
            sql("k1 => $1 * 2::real, b => least($1, 0.4::real)")
        ))
        .unwrap();
        let bits = |v: Vec<(i32, f32)>| v.into_iter().map(|(i, s)| (i, s.to_bits())).collect::<Vec<_>>();
        let k1 = bits(id_scores(&sql("k1 => 2")));
        let ta = bits(id_scores(&sql("term_add => ARRAY['t5']")));
        let x = bits(id_scores(&sql("k1 => 1.5, b => 0.4")));
        assert_ne!(k1, bits(id_scores(&sql("k1 => 1.2"))), "k1 changes the scores");
        for mode in ["auto", "force_generic_plan"] {
            Spi::run(&format!("SET LOCAL plan_cache_mode = {mode}")).unwrap();
            for run in 0..7 {
                assert_eq!(bits(id_scores("EXECUTE b2_k1(2)")), k1, "{mode} run {run}");
                assert_eq!(bits(id_scores("EXECUTE b2_ta(ARRAY['t5'])")), ta, "{mode} run {run}");
                assert_eq!(bits(id_scores("EXECUTE b2_x(0.75)")), x, "{mode} run {run}");
            }
        }
        // an initplan's value and an outer query's (PARAM_EXEC) are fixed for an execution too;
        // the outer one changes per outer row, and the scan, rescanned, takes it
        Spi::run("SET LOCAL plan_cache_mode = auto").unwrap();
        assert_eq!(bits(id_scores(&sql("k1 => (SELECT 2::real)"))), k1);
        let per = |k: &str| Spi::get_one::<String>(&format!("SELECT array_agg(bitbm25.score(ctid, dense_ratio => NULL, k1 => {k}) ORDER BY id)::text FROM vr WHERE body ==> '{VQ}'")).unwrap().unwrap();
        let outer: Vec<String> = Spi::connect(|c| {
            c.select(&format!("SELECT (SELECT array_agg(bitbm25.score(ctid, dense_ratio => NULL, k1 => o.k) ORDER BY id)::text FROM vr WHERE body ==> '{VQ}') FROM (VALUES (2::real), (3::real)) o(k) ORDER BY o.k"), None, &[])
                .unwrap()
                .map(|r| r.get::<String>(1).unwrap().unwrap())
                .collect()
        });
        assert_eq!(outer, vec![per("2"), per("3")]);
        assert_ne!(per("2"), per("3"));
        // volatile stays refused
        let f = fields("SELECT bitbm25.score(ctid, dense_ratio => NULL, k1 => (random() + 1)::real) FROM vr WHERE body ==> 't0'");
        assert_eq!(id_of(&f), "score-option-not-constant", "{f:?}");
    }

    /// b2-2: over the 200 golden queries, a variant's scores (each row's tf and length read from
    /// the index) equal `Rescore` over each row's text, bit for bit; a term edit's too.
    #[pg_test]
    fn variant_scores_equal_text_rescore_golden() {
        use bitbm25::TermEdit::Add;
        let (setup, queries) = golden_inputs();
        Spi::run(&setup).unwrap();
        let text_rescores = || crate::scan::exec::TEXT_RESCORES.load(std::sync::atomic::Ordering::Relaxed);
        let mut rows = 0;
        for (i, q) in queries.iter().enumerate() {
            let before = text_rescores();
            let (opts, policy, k1, b) = match i % 4 {
                0 => ("dense_ratio => NULL, k1 => 2", policy(None, None), Some(2.0), None),
                1 => ("dense_ratio => NULL, k1 => 0.5, b => 0.25", policy(None, None), Some(0.5), Some(0.25)),
                2 => ("dense_ratio => NULL, b => 1", policy(None, None), None, Some(1.0)),
                _ => ("dense_ratio => NULL, k1 => 3, term_add => ARRAY['w3', 'w17']", policy(None, Some(Add(strings(&["w3", "w17"])))), Some(3.0), None),
            };
            let got = id_scores(&format!("SELECT id, bitbm25.score(ctid, {opts}) FROM gold WHERE body ==> '{q}' ORDER BY id"));
            let want = rescored_on("gold", q, &policy, k1, b);
            assert_eq!(got.len(), want.len(), "query {i} {q}");
            for (g, w) in got.iter().zip(&want) {
                assert_eq!((g.0, g.1.to_bits()), (w.0, w.1.to_bits()), "query {i} {q} ({opts}): {} against {}", g.1, w.1);
            }
            // the variant was read from the index (`rescore_with` over the text only for want)
            assert_eq!(text_rescores(), before, "query {i} {q}: a row rescored from its text");
            rows += got.len();
        }
        assert!(rows > 5000, "{rows} rows");
    }

    /// An ordered scan takes its rows from the cursor a batch at a time once its fetches read
    /// pages from storage (qs-pricing), the cursor past the batch's last row by the time each
    /// returns: a variant still reads each row where the cursor found that row, from the index,
    /// bit for bit its text's rescore.
    #[pg_test]
    fn ordered_batch_variant_reads_its_own_row() {
        let (setup, queries) = golden_inputs();
        Spi::run(&setup).unwrap();
        Spi::run("CREATE EXTENSION IF NOT EXISTS pg_buffercache; SET enable_sort = off").unwrap();
        let text_rescores = || crate::scan::exec::TEXT_RESCORES.load(std::sync::atomic::Ordering::Relaxed);
        let (mut batched, mut rows) = (false, 0);
        for q in queries.iter().take(40) {
            let want: std::collections::HashMap<i32, f32> = rescored_on("gold", q, &policy(None, None), Some(2.0), None).into_iter().map(|w| (w.0, w.1)).collect();
            // the heap's pages out of shared buffers: the scan's fetches read them from storage
            Spi::run(
                "SELECT count(pg_buffercache_evict(bufferid)) FROM pg_buffercache
                 WHERE relfilenode = pg_relation_filenode('gold') AND reldatabase = (SELECT oid FROM pg_database WHERE datname = current_database())",
            )
            .unwrap();
            crate::scan::exec::take_fetch_log();
            let before = text_rescores();
            let got = id_scores(&format!("SELECT id, bitbm25.score(ctid, dense_ratio => NULL, k1 => 2) FROM gold WHERE body ==> '{q}' ORDER BY bitbm25.score(ctid) DESC LIMIT 60"));
            batched |= crate::scan::exec::take_fetch_log().iter().any(|b| b.len() > 1);
            assert_eq!(got.len(), want.len().min(60), "{q}");
            for (id, score) in &got {
                assert_eq!(score.to_bits(), want[id].to_bits(), "{q}, row {id}: {score} against {}", want[id]);
            }
            assert_eq!(text_rescores(), before, "{q}: a row rescored from its text");
            rows += got.len();
        }
        assert!(batched && rows > 1000, "batched {batched}, {rows} rows");
    }

    /// b2-3: a NULL index or query is NULL (no rows), as a STRICT function's.
    #[pg_test]
    fn inspect_and_mlt_null_arguments() {
        bound_tables();
        assert_eq!(Spi::get_one::<i64>("SELECT count(*) FROM bitbm25.score_inspect(NULL::regclass, 'apple')").unwrap(), Some(0));
        assert_eq!(Spi::get_one::<i64>("SELECT count(*) FROM bitbm25.score_inspect('docs_idx', NULL)").unwrap(), Some(0));
        assert_eq!(Spi::get_one::<bool>("SELECT bitbm25.more_like_this(NULL::regclass, 'apple pie') IS NULL").unwrap(), Some(true));
        assert_eq!(Spi::get_one::<bool>("SELECT bitbm25.more_like_this(NULL::regclass, '{\"body\": \"apple\"}'::jsonb) IS NULL").unwrap(), Some(true));
    }

    /// b2-4: explain_score names a `bitbm25.alias` column by its alias, as the other functions do.
    #[pg_test]
    fn explain_score_names_alias() {
        Spi::run(
            "CREATE TABLE al (id int, body text); INSERT INTO al VALUES (1, 'running runs');
             CREATE INDEX al_idx ON al USING bitbm25 (body bitbm25_text_ops (stemmer = 'en'), (bitbm25.alias(body, 'plain')))",
        )
        .unwrap();
        let e = Spi::get_one::<pgrx::JsonB>("SELECT bitbm25.explain_score(ctid) FROM al WHERE bitbm25.alias(body, 'plain') ==> 'running'").unwrap().unwrap().0;
        assert_eq!(e["leaves"][0]["field"], "plain", "{e}");
        let e = Spi::get_one::<pgrx::JsonB>("SELECT bitbm25.explain_score(ctid) FROM al WHERE body ==> 'running'").unwrap().unwrap().0;
        assert_eq!(e["leaves"][0]["field"], "body", "{e}");
    }

    // ---- functions-b3 ----

    /// b3: a scoring call on a table with no `==>` raises one id per situation, whatever plan
    /// scans the table: an order by it is refused at planning (`score-unbound`, cleanup-1's id);
    /// anywhere else it raises `score-without-search` where the query searches nothing, and
    /// `score-unbound` where it searches another table (here on the matcher scan).
    #[pg_test]
    fn scoring_without_search_one_id_per_plan() {
        Spi::run(
            "CREATE TABLE nw (id int, body text); CREATE TABLE nf (id int, body text); CREATE TABLE nm (id int, body text);
             INSERT INTO nw SELECT g, 'apple pie ' || g FROM generate_series(1, 20) g;
             INSERT INTO nf SELECT * FROM nw; INSERT INTO nm SELECT * FROM nw;
             CREATE INDEX nw_idx ON nw USING bitbm25 (body); CREATE INDEX nw_id ON nw (id);
             CREATE INDEX nf_idx ON nf USING bitbm25 (body, id); CREATE INDEX nm_idx ON nm USING bitbm25 (body);
             ANALYZE nw; ANALYZE nf; ANALYZE nm",
        )
        .unwrap();
        let calls = [
            "bitbm25.score(ctid)",
            "bitbm25.score(ctid, dense_ratio => 0.1)",
            "bitbm25.score(ctid, dense_ratio => NULL)",
            "bitbm25.score(ctid, dense_ratio => NULL, k1 => (SELECT 2::real))",
            "bitbm25.score(ctid, dense_ratio => NULL, k1 => 2) * 2",
            "bitbm25.max_score(ctid)",
            "bitbm25.explain_score(ctid)",
        ];
        // (table, enable_seqscan, enable_indexscan, the table's scan)
        let mut wrong = Vec::new();
        let plans = [("nw", "on", "off", "Seq Scan on public.nw"), ("nw", "off", "on", "Index Scan using nw_id on public.nw"), ("nf", "off", "on", "Custom Scan (bitbm25) on public.nf")];
        for (t, seq, idx, node) in plans {
            Spi::run(&format!("SET LOCAL enable_seqscan = {seq}; SET LOCAL enable_indexscan = {idx}; SET LOCAL enable_bitmapscan = off")).unwrap();
            // (the query's other tables and conditions, the id outside an order by)
            for (from, and, want) in [("", "", "score-without-search"), (", nm", " AND (nm.body ==> 'apple' OR nm.id > 1000)", "score-unbound")] {
                let wh = format!("{t}.id > 3{and}");
                let p = plan_of(&format!("SELECT {t}.ctid FROM {t}{from} WHERE {wh}"));
                assert!(p.contains(node) && (from.is_empty() || p.contains("Mode: matcher")), "{node}{from}: {p}");
                for c in calls {
                    let c = c.replace("ctid", &format!("{t}.ctid"));
                    for (sql, want) in [(format!("SELECT {c} FROM {t}{from} WHERE {wh}"), want), (format!("SELECT {t}.id FROM {t}{from} WHERE {wh} ORDER BY {c} DESC"), "score-unbound")] {
                        let f = fields(&sql);
                        if (f[0].as_str(), id_of(&f)) != ("0A000", want) {
                            wrong.push(format!("{node}: {sql}: want {want}, got {} {}", f[0], id_of(&f)));
                        }
                    }
                }
            }
        }
        assert!(wrong.is_empty(), "{} of {}:\n{}", wrong.len(), 3 * 2 * 2 * calls.len(), wrong.join("\n"));
    }

    // ---- Security review: max_score counts exactly the rows the query could return ----

    /// sec(id, body): row 1 holds the best `apple` score; with `rls`, a policy hides it from role
    /// fn_sec (the session's role from then on).
    fn hidden_best_table(rls: bool) {
        Spi::run(
            "CREATE TABLE sec (id int, body text);
             INSERT INTO sec VALUES (1, 'apple apple apple'), (2, 'apple pie and more words here'), (3, 'apple tart with other words'), (4, 'pear');
             INSERT INTO sec SELECT g, 'filler words ' || g FROM generate_series(5, 60) g;
             CREATE INDEX sec_idx ON sec USING bitbm25 (body)",
        )
        .unwrap();
        if rls {
            Spi::run(
                "ALTER TABLE sec ENABLE ROW LEVEL SECURITY; CREATE POLICY not_one ON sec USING (id <> 1);
                 CREATE ROLE fn_sec; GRANT SELECT ON sec TO fn_sec; GRANT USAGE ON SCHEMA bitbm25 TO fn_sec; SET ROLE fn_sec",
            )
            .unwrap();
        }
    }

    /// Every row's `(score, max_score)` for `wh` on sec; asserts max_score is the returned rows' best.
    fn assert_max_of_returned(score: &str, wh: &str, n: usize) {
        let sql = format!("SELECT id, {score}, bitbm25.max_score(ctid) FROM sec WHERE {wh}");
        let rows: Vec<(i32, f32, f32)> = Spi::connect(|c| c.select(&sql, None, &[]).unwrap().map(|r| (r.get(1).unwrap().unwrap(), r.get(2).unwrap().unwrap(), r.get(3).unwrap().unwrap())).collect());
        assert_eq!(rows.len(), n, "{sql}: {rows:?}");
        assert!(rows.iter().all(|r| r.0 != 1), "{sql}: {rows:?}");
        let max = rows.iter().map(|r| r.1).fold(f32::MIN, f32::max);
        assert!(rows.iter().all(|r| r.2.to_bits() == max.to_bits()), "{sql}: max_score {} against the returned rows' {max}", rows[0].2);
    }

    #[pg_test]
    fn max_score_skips_hidden_rows() {
        hidden_best_table(true);
        let scores = ["bitbm25.score(ctid)", "bitbm25.score(ctid, dense_ratio => 0.9)", "bitbm25.score(ctid, dense_ratio => NULL, term_add => ARRAY['pie'])"];
        for score in scores {
            assert_max_of_returned(score, "body ==> 'apple'", 2);
        }
        // the matcher scan (the index can't narrow an OR with a residual)
        assert!(plan_of("SELECT id FROM sec WHERE body ==> 'apple' OR id > 1000").contains("Mode: matcher"));
        for score in scores {
            assert_max_of_returned(score, "body ==> 'apple' OR id > 1000", 2);
        }
    }

    #[pg_test]
    fn max_score_respects_residuals() {
        hidden_best_table(false);
        let scores = ["bitbm25.score(ctid)", "bitbm25.score(ctid, dense_ratio => NULL, term_add => ARRAY['pie'])"];
        for score in scores {
            assert_max_of_returned(score, "(body ==> 'apple' AND id <> 1) OR body ==> 'zzz'", 2);
        }
        assert!(plan_of("SELECT id FROM sec WHERE (body ==> 'apple' AND id <> 1) OR id > 1000").contains("Mode: matcher"));
        for score in scores {
            assert_max_of_returned(score, "(body ==> 'apple' AND id <> 1) OR id > 1000", 2);
        }
        // a qual reading max_score itself is the one qual max_score doesn't apply
        let n = Spi::get_one::<i64>("SELECT count(*) FROM sec WHERE body ==> 'apple' AND bitbm25.score(ctid) >= bitbm25.max_score(ctid)").unwrap().unwrap();
        assert_eq!(n, 1);
    }

    #[pg_test]
    fn max_score_rescoring_reads_no_hidden_row() {
        Spi::run(
            "CREATE FUNCTION fn_seen(t text) RETURNS text LANGUAGE plpgsql IMMUTABLE AS $$
               BEGIN PERFORM set_config('fntest.seen', coalesce(current_setting('fntest.seen', true), '') || '|' || t, false); RETURN t; END $$;
             CREATE TABLE sx (id int, body text);
             INSERT INTO sx VALUES (1, 'apple secret'), (2, 'apple pie'), (3, 'apple tart');
             INSERT INTO sx SELECT g, 'filler ' || g FROM generate_series(4, 40) g;
             CREATE INDEX sx_idx ON sx USING bitbm25 ((fn_seen(body)));
             ALTER TABLE sx ENABLE ROW LEVEL SECURITY; CREATE POLICY not_one ON sx USING (id <> 1);
             CREATE ROLE fn_sx; GRANT SELECT ON sx TO fn_sx; GRANT USAGE ON SCHEMA bitbm25 TO fn_sx;
             SELECT set_config('fntest.seen', '', false); SET ROLE fn_sx",
        )
        .unwrap();
        let n = Spi::connect(|c| c.select("SELECT bitbm25.score(ctid, dense_ratio => NULL, term_add => ARRAY['pie']), bitbm25.max_score(ctid) FROM sx WHERE fn_seen(body) ==> 'apple'", None, &[]).unwrap().len());
        assert_eq!(n, 2);
        let seen = Spi::get_one::<String>("SELECT current_setting('fntest.seen')").unwrap().unwrap();
        assert!(!seen.contains("secret"), "the index expression ran on the hidden row: {seen}");
    }

    #[pg_test]
    fn max_score_null_without_candidate() {
        variant_table();
        // max_score is called for a returned row, a visible candidate, so it is NULL only where
        // nothing is returned
        assert_eq!(runs("SELECT count(*)::text FROM vr WHERE body ==> 'nope'"), "0");
        assert_eq!(runs("SELECT (max(m) IS NULL)::text FROM (SELECT bitbm25.max_score(ctid) m FROM vr WHERE body ==> 'nope') s"), "true");
    }

    #[pg_test]
    fn no_scored_term_scores_zero() {
        variant_table();
        for opts in ["dense_ratio => NULL, term_replace => ARRAY['nope']", "dense_ratio => 0"] {
            let got = floats(&format!("SELECT bitbm25.score(ctid, {opts}) FROM vr WHERE body ==> '{VQ}'"));
            assert!(!got.is_empty() && got.iter().all(|s| s.to_bits() == 0), "{opts}: {:?}", &got[..got.len().min(5)]);
        }
    }

    #[pg_test]
    fn new_functions_unbound() {
        bound_tables();
        for call in ["bitbm25.max_score(d.ctid)", "bitbm25.explain_score(d.ctid)::text", "bitbm25.score(d.ctid, dense_ratio => NULL, k1 => 2)"] {
            let f = fields(&format!("SELECT (SELECT {call} FROM src) FROM docs d WHERE body ==> 'apple'"));
            assert_eq!(id_of(&f), "score-unbound", "{call}: {f:?}");
        }
    }

    #[pg_test]
    fn param_option_out_of_range() {
        bound_tables();
        Spi::run("SET plan_cache_mode = force_generic_plan; PREPARE p(real) AS SELECT bitbm25.score(ctid, dense_ratio => NULL, k1 => $1) FROM docs WHERE body ==> 'apple'").unwrap();
        let f = fields("EXECUTE p(20000)");
        assert_eq!((f[0].as_str(), id_of(&f)), ("22023", "score-option-out-of-range"), "{f:?}");
        assert!(f[2].contains("between 0 and 10000"), "{f:?}");
        Spi::run("EXECUTE p(2)").unwrap();
    }

    #[pg_test]
    fn param_options_differ() {
        bound_tables();
        Spi::run("SET plan_cache_mode = force_generic_plan; PREPARE q(real, real) AS SELECT bitbm25.score(ctid, dense_ratio => $1), bitbm25.score(ctid, dense_ratio => $2) FROM docs WHERE body ==> 'apple'").unwrap();
        let f = fields("EXECUTE q(0.1, 0.2)");
        assert_eq!((f[0].as_str(), id_of(&f)), ("42601", "score-options-differ"), "{f:?}");
        assert!(f[2].contains("0.1") && f[2].contains("0.2"), "{f:?}");
        Spi::run("EXECUTE q(0.1, 0.1)").unwrap();
    }

    #[pg_test]
    fn dense_ratio_above_one() {
        variant_table();
        // no stop words: elision off, the plain score bit for bit
        let plain = id_scores(&format!("SELECT id, bitbm25.score(ctid) FROM vr WHERE body ==> '{VQ}' ORDER BY id"));
        let two = id_scores(&format!("SELECT id, bitbm25.score(ctid, dense_ratio => 2) FROM vr WHERE body ==> '{VQ}' ORDER BY id"));
        assert_eq!(plain.iter().map(|x| (x.0, x.1.to_bits())).collect::<Vec<_>>(), two.iter().map(|x| (x.0, x.1.to_bits())).collect::<Vec<_>>());
        // stop words kept: zebra's contribution is gone ('the' is the default analyzer's stop word)
        stop_words_table();
        let q = |opts: &str| floats(&format!("SELECT bitbm25.score(ctid{opts}) FROM sw WHERE body ==> 'zebra cat' ORDER BY id"));
        let (plain, two) = (q(""), q(", dense_ratio => 2"));
        assert_eq!(plain.len(), two.len());
        assert!(plain.iter().zip(&two).all(|(p, t)| t < p), "{plain:?} {two:?}");
    }

    // ---- Part B, Task B7: explain_score, score_inspect, explain_query's syntax and pinning ----

    fn id_json(sql: &str) -> Vec<(i32, f32, serde_json::Value)> {
        Spi::connect(|c| c.select(sql, None, &[]).unwrap().map(|r| (r.get::<i32>(1).unwrap().unwrap(), r.get::<f32>(2).unwrap().unwrap(), r.get::<pgrx::JsonB>(3).unwrap().unwrap().0)).collect())
    }

    /// The spec's keys; `sum` is `value` before rounding; the leaves taken add up to `sum`.
    fn assert_explained(score: f32, e: &serde_json::Value) {
        assert_eq!(e["arithmetic"], "f64 reference", "{e}");
        let (value, sum) = (e["value"].as_f64().unwrap() as f32, e["sum"].as_f64().unwrap());
        assert_eq!(value.to_bits(), score.to_bits(), "{e}");
        assert!((sum - value as f64).abs() <= 4.0 * f64::from(f32::EPSILON) * sum.abs(), "sum {sum} against value {value}: {e}");
        let leaves = e["leaves"].as_array().unwrap();
        assert!(!leaves.is_empty(), "{e}");
        let mut total = 0.0;
        for l in leaves {
            for k in ["field", "truth", "terms", "sum"] {
                assert!(l.get(k).is_some(), "{k} in {l}");
            }
            if l.get("pseudo").is_none() {
                assert!(l.get("query").is_some() && l.get("weighting").is_some(), "{l}");
            }
            for t in l["terms"].as_array().unwrap() {
                for k in ["term", "weight", "tf", "length", "avglen", "n", "df", "idf", "k1", "b", "contribution"] {
                    assert!(t.get(k).is_some(), "{k} in {t}");
                }
            }
            if l["truth"] == true && l.get("taken") != Some(&serde_json::json!(false)) {
                total += l["sum"].as_f64().unwrap();
            }
        }
        assert!((total - sum).abs() <= 1e-9 * sum.abs().max(1.0), "{total} against {sum}: {e}");
    }

    #[pg_test]
    fn explain_score_keys() {
        variant_table();
        // in the scan's projection, and above a Sort and a Limit (read back by TID)
        for sql in [
            format!("SELECT id, bitbm25.score(ctid), bitbm25.explain_score(ctid) FROM vr WHERE body ==> '{VQ}' ORDER BY id"),
            format!("SELECT id, bitbm25.score(ctid), bitbm25.explain_score(ctid) FROM vr WHERE body ==> '{VQ}' ORDER BY 2 DESC, id LIMIT 5"),
        ] {
            let rows = id_json(&sql);
            assert!(!rows.is_empty(), "{sql}");
            for (_, s, e) in &rows {
                assert_explained(*s, e);
                assert_eq!(e["leaves"][0]["query"], VQ, "{e}");
                assert_eq!(e["leaves"][0]["field"], "body", "{e}");
            }
        }
        // a policy's: dense terms contribute nothing, and the value is that score
        for (_, s, e) in id_json(&format!("SELECT id, bitbm25.score(ctid, dense_ratio => 0.3), bitbm25.explain_score(ctid) FROM vr WHERE body ==> '{VQ}' ORDER BY id")) {
            assert_explained(s, &e);
        }
        // dis-max children: each marked taken or not
        let rows = id_json("SELECT id, bitbm25.score(ctid), bitbm25.explain_score(ctid) FROM vr WHERE bitbm25.disjunction_max(ARRAY[body ==> 't0', body ==> 't7']) ORDER BY id");
        assert!(rows.iter().any(|(_, _, e)| e["leaves"].as_array().unwrap().iter().any(|l| l["taken"] == false)), "a child not taken");
        for (_, s, e) in &rows {
            assert_explained(*s, e);
            assert!(e["leaves"].as_array().unwrap().iter().filter(|l| l["truth"] == true).all(|l| l["taken"].is_boolean()), "{e}");
        }
        // a term edit's pseudo-leaf, listed as a leaf of its own
        let rows = id_json(&format!("SELECT id, bitbm25.score(ctid, dense_ratio => NULL, term_add => ARRAY['t5']), bitbm25.explain_score(ctid) FROM vr WHERE body ==> '{VQ}' ORDER BY id"));
        for (_, s, e) in &rows {
            assert_explained(*s, e);
            let pseudo: Vec<&serde_json::Value> = e["leaves"].as_array().unwrap().iter().filter(|l| l["pseudo"] == true).collect();
            assert_eq!(pseudo.len(), 1, "{e}");
            assert_eq!(pseudo[0]["field"], "body", "{e}");
            assert_eq!(pseudo[0]["terms"][0]["term"], "t5", "{e}");
        }
        assert!(rows.iter().any(|(_, _, e)| e["leaves"].as_array().unwrap().iter().any(|l| l["pseudo"] == true && l["sum"].as_f64().unwrap() > 0.0)), "t5 scores somewhere");
    }

    fn inspect(sql: &str) -> Vec<(String, f32)> {
        Spi::connect(|c| c.select(sql, None, &[]).unwrap().map(|r| (r.get::<String>(1).unwrap().unwrap(), r.get::<f32>(2).unwrap().unwrap())).collect())
    }

    #[pg_test]
    fn score_inspect_policies() {
        variant_table();
        let q = "t0 t7^2 t31 t7";
        let rel = crate::testing::open_named("vr_idx");
        let schema = crate::descriptor::engine_schema_of(&crate::view::open_view(&rel).desc);
        let (parsed, _) = crate::tinql::parse(&schema.fields[0], q).unwrap();
        let want: Vec<(String, f32)> = parsed.positive_weighted().into_iter().map(|(t, w)| (t.to_string(), w as f32)).collect();
        assert_eq!(want.iter().map(|w| w.0.as_str()).collect::<Vec<_>>(), ["t0", "t7", "t31"]);
        assert_eq!(inspect(&format!("SELECT * FROM bitbm25.score_inspect('vr_idx', '{q}')")), want);
        // dense terms gone (t0 is in most rows), the pinned t7^2 kept
        let dense = inspect(&format!("SELECT * FROM bitbm25.score_inspect('vr_idx', '{q}', dense_ratio => 0.3)"));
        assert_eq!(dense.iter().map(|w| w.0.as_str()).collect::<Vec<_>>(), ["t7", "t31"], "{dense:?}");
        // the added term at weight 1, after the query's
        let add = inspect(&format!("SELECT * FROM bitbm25.score_inspect('vr_idx', '{q}', term_add => ARRAY['t5'])"));
        assert_eq!(add.last(), Some(&("t5".to_string(), 1.0)), "{add:?}");
        assert_eq!(add[..add.len() - 1], want[..]);
        // only the replacements
        let rep = inspect(&format!("SELECT * FROM bitbm25.score_inspect('vr_idx', '{q}', term_replace => ARRAY['t5', 't9'])"));
        assert_eq!(rep, [("t5".to_string(), 1.0), ("t9".to_string(), 1.0)]);
        // stop words only with dense_ratio, and never re-added
        stop_words_table();
        let sw = |opts: &str| inspect(&format!("SELECT * FROM bitbm25.score_inspect('sw_idx', 'zebra cat'{opts})")).into_iter().map(|w| w.0).collect::<Vec<_>>();
        assert_eq!(sw(""), ["zebra", "cat"]);
        assert_eq!(sw(", dense_ratio => 2"), ["cat"]);
        assert_eq!(sw(", dense_ratio => 2, term_add => ARRAY['zebra', 'dog']"), ["cat", "dog"]);
        let e = fields("SELECT * FROM bitbm25.score_inspect('vr_idx', 't0', dense_ratio => -1)");
        assert_eq!(id_of(&e), "score-option-out-of-range", "{e:?}");
    }

    #[pg_test]
    fn explain_query_part_b() {
        Spi::run("CREATE TABLE eq (body text); INSERT INTO eq VALUES ('apple pie'), ('fuji pie'); CREATE INDEX eq_idx ON eq USING bitbm25 (body bitbm25_text_ops (stopwords = 'en')) WITH (positions = true)").unwrap();
        let e = jsonb("SELECT bitbm25.explain_query('eq_idx', 'apple^1.0 the \"fuji pie\"', 'body')");
        assert_eq!(e["syntax"]["kind"], "and", "{e}");
        assert_eq!(e["syntax"]["span"], serde_json::json!([0, 24]), "{e}");
        let kids: Vec<&str> = e["syntax"]["kids"].as_array().unwrap().iter().map(|k| k["kind"].as_str().unwrap()).collect();
        assert_eq!(kids, ["boost", "word", "phrase"], "{e}");
        let words: Vec<(&str, &str)> = e["words"].as_array().unwrap().iter().map(|w| (w["text"].as_str().unwrap(), w["became"].as_str().unwrap())).collect();
        assert_eq!(words, [("apple", "term"), ("the", "dropped"), ("fuji", "phrase"), ("pie", "phrase")], "{e}");
        // (the terms as analyzed: apple, fuji, pie; `the` drops out)
        let pinned: Vec<bool> = e["terms"].as_array().unwrap().iter().map(|t| t["pinned"].as_bool().unwrap()).collect();
        assert_eq!(pinned, [true, false, false], "{e}");
    }

    // ---- Security review 5: score_inspect and explain_score under row-level security (R38) ----

    /// `name`(id, body): rows 1-10 visible to role fn_rl (`common zebra fish` in row 1, `rare zebra`
    /// in row 2); rows 11-40 hidden, each holding `common` and `zebrafish` when `loaded`.
    fn rls_split_table(name: &str, loaded: bool) {
        Spi::run(&format!(
            "CREATE TABLE {name} (id int, body text);
             INSERT INTO {name} SELECT g, CASE g WHEN 1 THEN 'common zebra fish' WHEN 2 THEN 'rare zebra' ELSE 'plain words ' || g END FROM generate_series(1, 10) g;
             INSERT INTO {name} SELECT g, {} FROM generate_series(11, 40) g;
             CREATE INDEX {name}_idx ON {name} USING bitbm25 (body);
             ALTER TABLE {name} ENABLE ROW LEVEL SECURITY; CREATE POLICY low ON {name} USING (id <= 10);
             GRANT SELECT ON {name} TO fn_rl",
            if loaded { "'common zebrafish ' || g" } else { "'other stuff ' || g" }
        ))
        .unwrap();
    }

    fn rls_role() {
        Spi::run("CREATE ROLE fn_rl; GRANT USAGE ON SCHEMA bitbm25 TO fn_rl").unwrap();
    }

    fn inspect_rows(sql: &str) -> Vec<(String, Option<f32>, Option<String>)> {
        Spi::connect(|c| c.select(sql, None, &[]).unwrap().map(|r| (r.get::<String>(1).unwrap().unwrap(), r.get::<f32>(2).unwrap(), r.get::<String>(3).unwrap())).collect())
    }

    #[pg_test]
    fn score_inspect_hides_expansions_under_rls() {
        rls_role();
        rls_split_table("rl", true);
        // a TINQL pattern matches but scores nothing (it lowers into `Unscored`), so even the
        // owner sees no expansion; the literal terms keep their weights
        let want = |q: &str| match q {
            "zebra*" => vec![],
            _ => vec![("rare".to_string(), Some(2.0), None)],
        };
        for q in ["zebra*", "rare^2 zebra*", "rare^2 zebra~1 zebraf?sh"] {
            let sql = format!("SELECT * FROM bitbm25.score_inspect('rl_idx', '{q}')");
            let mut owner = want(q);
            if q.contains('~') {
                owner.push(("zebra".to_string(), Some(1.0), None)); // the fuzzy literal itself
            }
            assert_eq!(inspect_rows(&sql), owner, "{q}");
            Spi::run("SET ROLE fn_rl").unwrap();
            let rows = inspect_rows(&sql);
            Spi::run("RESET ROLE").unwrap();
            assert!(!rows.iter().any(|r| r.0.starts_with("zebraf")), "{q}: {rows:?}");
            assert_eq!(rows, owner, "{q}");
        }
    }

    #[pg_test]
    fn score_inspect_dense_reveals_nothing_under_rls() {
        rls_role();
        rls_split_table("ra", true);
        rls_split_table("rb", false);
        let q = |t: &str| format!("SELECT * FROM bitbm25.score_inspect('{t}_idx', 'common rare^2', dense_ratio => 0.5)");
        // the owner: common is dense in ra (31 of 40 rows), not in rb
        let terms = |rows: Vec<(String, Option<f32>, Option<String>)>| rows.into_iter().map(|r| r.0).collect::<Vec<_>>();
        assert_eq!(terms(inspect_rows(&q("ra"))), ["rare"]);
        assert_eq!(terms(inspect_rows(&q("rb"))), ["common", "rare"]);
        Spi::run("SET ROLE fn_rl").unwrap();
        let (a, b) = (inspect_rows(&q("ra")), inspect_rows(&q("rb")));
        assert_eq!(a, b, "the hidden rows change nothing");
        assert_eq!(a, [("common".to_string(), None, Some("row-level security".to_string())), ("rare".to_string(), Some(2.0), None)]);
    }

    #[pg_test]
    fn explain_score_hides_statistics_under_rls() {
        rls_role();
        rls_split_table("rc", true);
        let sql = "SELECT id, bitbm25.score(ctid), bitbm25.explain_score(ctid) FROM rc WHERE body ==> 'zebra OR rare' ORDER BY id";
        for (_, _, e) in id_json(sql) {
            assert!(e.get("hidden").is_none(), "{e}");
            assert!(e["leaves"][0]["terms"][0]["df"].is_number(), "{e}");
        }
        Spi::run("SET ROLE fn_rl").unwrap();
        let rows = id_json(sql);
        assert_eq!(rows.len(), 2);
        for (_, s, e) in &rows {
            assert_eq!(e["hidden"], "row-level security", "{e}");
            assert_eq!((e["value"].as_f64().unwrap() as f32).to_bits(), s.to_bits(), "{e}");
            for t in e["leaves"][0]["terms"].as_array().unwrap() {
                for k in ["df", "n", "avglen", "idf"] {
                    assert!(t[k].is_null(), "{k}: {e}");
                }
                for k in ["tf", "length", "weight", "k1", "b", "contribution"] {
                    assert!(t[k].is_number(), "{k}: {e}");
                }
            }
        }
    }

    // ---- Part B, Task B8: more_like_this ----

    /// The terms and boosts `more_like_this` should write for vr's row `id` (vr_idx's analyzer
    /// keeps `tN` as is): tf × BM25 idf over vr, the best `n` (ties by bytes), boosted × `bf` / best.
    fn mlt_expected(id: i32, n: usize, bf: f32) -> Vec<(String, f32)> {
        let body = Spi::get_one::<String>(&format!("SELECT body FROM vr WHERE id = {id}")).unwrap().unwrap();
        let mut tf: std::collections::BTreeMap<&str, u32> = std::collections::BTreeMap::new();
        for w in body.split_whitespace() {
            *tf.entry(w).or_default() += 1;
        }
        let rows = 400.0f64;
        let mut scored: Vec<(f32, String)> = tf
            .iter()
            .map(|(t, f)| {
                let df = Spi::get_one::<i64>(&format!("SELECT count(*) FROM vr WHERE body ==> '{t}'")).unwrap().unwrap() as f64;
                (*f as f32 * (1.0 + (rows - df + 0.5) / (df + 0.5)).ln() as f32, t.to_string())
            })
            .collect();
        scored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        scored.truncate(n);
        let best = scored[0].0;
        scored.into_iter().map(|(s, t)| (t, s / best * bf)).collect()
    }

    /// `explain_query`'s scored terms and weights of `query` on vr_idx.
    fn reparsed(query: &str) -> Vec<(String, f32)> {
        let e = jsonb(&format!("SELECT bitbm25.explain_query('vr_idx', {})", pgrx::spi::quote_literal(query)));
        e["terms"].as_array().unwrap_or_else(|| panic!("{e}")).iter().map(|t| (t["term"].as_str().unwrap().to_string(), t["weight"].as_f64().unwrap() as f32)).collect()
    }

    #[pg_test]
    fn mlt_reparses() {
        variant_table();
        for (id, n, bf) in [(3, 25, 1.0f32), (17, 5, 2.5)] {
            let m = runs(&format!("SELECT bitbm25.more_like_this('vr_idx', (SELECT body FROM vr WHERE id = {id}), max_query_terms => {n}, boost_factor => {bf})"));
            assert!(m.starts_with('[') && m.ends_with(']'), "{m}");
            let got = reparsed(&m);
            assert_eq!(got, mlt_expected(id, n, bf), "{m}");
            assert_eq!(got[0].1, bf, "{m}");
        }
    }

    #[pg_test]
    fn mlt_ties_by_bytes() {
        Spi::run(
            "CREATE TABLE tie (id int, body text);
             INSERT INTO tie VALUES (1, 'b a c'), (2, 'c b a'), (3, 'x y'), (4, 'y z');
             CREATE INDEX tie_idx ON tie USING bitbm25 (body)",
        )
        .unwrap();
        assert_eq!(runs("SELECT bitbm25.more_like_this('tie_idx', 'c b a', max_query_terms => 2, boost_factor => NULL)"), "[a b]");
        assert_eq!(runs("SELECT bitbm25.more_like_this('tie_idx', 'c b a', max_query_terms => 3)"), "[a^1 b^1 c^1]");
    }

    #[pg_test]
    fn mlt_no_boosts() {
        variant_table();
        let m = runs("SELECT bitbm25.more_like_this('vr_idx', (SELECT body FROM vr WHERE id = 3), boost_factor => NULL)");
        assert!(m.len() > 2 && !m.contains('^'), "{m}");
        assert_eq!(reparsed(&m).into_iter().map(|t| t.0).collect::<Vec<_>>(), mlt_expected(3, 25, 1.0).into_iter().map(|t| t.0).collect::<Vec<_>>());
        // no term written: '', which matches nothing
        assert_eq!(runs("SELECT bitbm25.more_like_this('vr_idx', 'nothing here')"), "");
        assert_eq!(runs("SELECT count(*)::text FROM vr WHERE body ==> bitbm25.more_like_this('vr_idx', 'nothing here')"), "0");
    }

    #[pg_test]
    fn mlt_drops_unwritable() {
        Spi::run(
            "CREATE TABLE dr (id int, body text);
             INSERT INTO dr VALUES (1, 'running fast'), (2, 'running dogs'), (3, 'fast cars'), (4, 'slow boats'), (5, 'red cars');
             CREATE INDEX dr_idx ON dr USING bitbm25 (body bitbm25_text_ops (search_stemmer = 'en'))",
        )
        .unwrap();
        // indexed unstemmed, searched stemmed: running -> run and cars -> car can't be written
        let before = crate::functions::MLT_NOTICES.load(std::sync::atomic::Ordering::Relaxed);
        assert_eq!(runs("SELECT bitbm25.more_like_this('dr_idx', 'running fast cars', boost_factor => 3)"), "[fast^3]");
        assert_eq!(crate::functions::MLT_NOTICES.load(std::sync::atomic::Ordering::Relaxed) - before, 1, "one NOTICE");
        assert_eq!(crate::functions::MLT_LAST_DETAIL.with(|d| d.borrow().clone()), "2 of 3 selected terms have no word in the document that the field's search analyzer turns back into that term.");
    }

    #[pg_test]
    fn mlt_jsonb_joint() {
        Spi::run(
            "CREATE TABLE two (id int, title text, body text);
             INSERT INTO two SELECT g, 'common title', CASE WHEN g = 1 THEN 'rare1 rare2 common' ELSE 'common body ' || g END FROM generate_series(1, 30) g;
             CREATE INDEX two_idx ON two USING bitbm25 (title, body)",
        )
        .unwrap();
        // the two rare body terms beat every title term: only body kept a term
        let m = jsonb("SELECT bitbm25.more_like_this('two_idx', '{\"title\": \"common title\", \"body\": \"rare1 rare2 common\"}'::jsonb, max_query_terms => 2)");
        assert_eq!(m, serde_json::json!({"body": "[rare1^1 rare2^1]"}), "{m}");
        // with more terms, title keeps one too, boosted by the one best (a rare body term's)
        let m = jsonb("SELECT bitbm25.more_like_this('two_idx', '{\"title\": \"title zzz\", \"body\": \"rare1\"}'::jsonb)");
        let obj = m.as_object().unwrap();
        assert_eq!(obj.keys().collect::<Vec<_>>(), ["body", "title"], "{m}");
        assert_eq!(obj["body"], "[rare1^1]", "{m}");
        let t = obj["title"].as_str().unwrap();
        assert!(t.starts_with("[title^") && !t.contains("title^1]"), "{m}");
        // the rows of the fields' ==>s
        let n = Spi::get_one::<i64>("SELECT count(*) FROM two, LATERAL (SELECT bitbm25.more_like_this('two_idx', '{\"body\": \"rare1\"}'::jsonb) m) s WHERE body ==> (m->>'body')").unwrap().unwrap();
        assert_eq!(n, 1);
    }

    #[pg_test]
    fn mlt_option_invalid() {
        variant_table();
        for opts in ["min_doc_frequency => 5, max_doc_frequency => 2", "max_query_terms => -1", "min_term_frequency => -3", "min_word_length => 4, max_word_length => 2", "boost_factor => -1", "boost_factor => 'NaN'", "boost_factor => 10001"] {
            let f = fields(&format!("SELECT bitbm25.more_like_this('vr_idx', 't1 t2', {opts})"));
            assert_eq!(f[0], "22023", "{opts}: {f:?}");
            assert_eq!(id_of(&f), "mlt-option-invalid", "{opts}: {f:?}");
        }
        // the jsonb form: its keys name the fields, each value is text
        for doc in ["'{\"body\": \"t1\"}'::jsonb, field => 'body'", "'{\"body\": 3}'::jsonb", "'[\"t1\"]'::jsonb"] {
            let f = fields(&format!("SELECT bitbm25.more_like_this('vr_idx', {doc})"));
            assert_eq!(id_of(&f), "mlt-option-invalid", "{doc}: {f:?}");
        }
        assert_eq!(text("SELECT bitbm25.more_like_this('vr_idx', NULL::text)"), None);
        assert_eq!(text("SELECT bitbm25.more_like_this('vr_idx', NULL::jsonb)::text"), None);
    }

    #[pg_test]
    fn mlt_refused_under_rls() {
        rls_role();
        rls_split_table("rm", true);
        // the owner: `common` and `zebra` are selected by frequencies over every row
        assert!(runs("SELECT bitbm25.more_like_this('rm_idx', 'common zebra fish')").contains("zebra"));
        Spi::run("SET ROLE fn_rl").unwrap();
        let f = fields("SELECT bitbm25.more_like_this('rm_idx', 'common zebra fish')");
        assert_eq!((f[0].as_str(), id_of(&f)), ("42501", "permission-denied"), "{f:?}");
    }

    #[pg_test]
    fn mlt_rows_match_terms() {
        variant_table();
        let m = runs("SELECT bitbm25.more_like_this('vr_idx', (SELECT body FROM vr WHERE id = 3), max_query_terms => 6)");
        let terms: Vec<String> = reparsed(&m).into_iter().map(|t| t.0).collect();
        let ids = |sql: &str| Spi::connect(|c| c.select(sql, None, &[]).unwrap().map(|r| r.get::<i32>(1).unwrap().unwrap()).collect::<Vec<_>>());
        let got = ids(&format!("SELECT id FROM vr WHERE body ==> {} ORDER BY id", pgrx::spi::quote_literal(&m)));
        let want = ids(&format!("SELECT id FROM vr WHERE body ==> ANY (ARRAY[{}]) ORDER BY id", terms.iter().map(|t| pgrx::spi::quote_literal(t)).collect::<Vec<_>>().join(",")));
        assert!(!got.is_empty());
        assert_eq!(got, want);
    }

    #[pg_test]
    fn mlt_field_ambiguous() {
        Spi::run("CREATE TABLE two (id int, title text, body text); CREATE INDEX two_idx ON two USING bitbm25 (title, body)").unwrap();
        let f = fields("SELECT bitbm25.more_like_this('two_idx', 'a b')");
        assert_eq!(id_of(&f), "field-ambiguous", "{f:?}");
        assert_eq!(runs("SELECT bitbm25.more_like_this('two_idx', 'a b', field => 'body')"), "");
    }

    /// Plans `sql` (its `$n` typed by `types`, type names) in an internal subtransaction and
    /// returns the highlight binding decisions planning recorded, and the error if one stopped it
    /// (ruling R29).
    #[pg_extern]
    fn test_fn_bindings(sql: &str, types: default!(Vec<String>, "'{}'")) -> pgrx::JsonB {
        let oids: Vec<pg_sys::Oid> = types.iter().map(|t| Spi::get_one::<pg_sys::Oid>(&format!("SELECT {}::regtype::oid", pgrx::spi::quote_literal(t))).unwrap().unwrap()).collect();
        let (decisions, error) = crate::functions::plan_recording(sql, &oids);
        pgrx::JsonB(serde_json::json!({"decisions": decisions, "error": error}))
    }
}
