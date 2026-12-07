//! Query-time synonyms in SQL (the analysis spec's "Synonyms"): `bitbm25.expand_synonyms` turns
//! words and Solr-format rules into TINQL for `==>`, matched with the field's search analyzer as
//! the index stored it; `bitbm25.check_synonym_rule` checks one rule, for a `CHECK` constraint.

use pgrx::prelude::*;
use pgrx::PgRelation;

use crate::descriptor::Descriptor;
use crate::diag::{raise_engine, Diag, EngineAt};

/// The name of each text field of `d` as `expand_synonyms` takes it, in engine field order: the
/// index column's name (`body`, `expr` for an expression), then each jsonb path as
/// `<column> #>> '{k1,k2}'`.
pub(crate) fn field_names(index: &PgRelation, d: &Descriptor) -> Vec<String> {
    // SAFETY: an open index's tuple descriptor.
    let att = unsafe { pgrx::PgTupleDesc::from_pg_unchecked((*index.as_ptr()).rd_att) };
    let column = |c: i16| att.get(c as usize - 1).map_or_else(String::new, |a| a.name().to_string());
    let mut names: Vec<String> = d.base.fields.iter().map(|f| column(f.column)).collect();
    names.extend(d.paths.iter().map(|p| format!("{} #>> '{}'", column(p.column), path_literal(&p.path).replace('\'', "''"))));
    names
}

/// `path` as a Postgres text[] literal: `{a,b}`, an element quoted when Postgres would need it.
fn path_literal(path: &[String]) -> String {
    let element = |k: &String| {
        let plain = !k.is_empty() && !k.eq_ignore_ascii_case("NULL") && !k.chars().any(|c| c.is_ascii_whitespace() || "\x0b{}\",\\".contains(c));
        if plain { k.clone() } else { format!("\"{}\"", k.replace('\\', "\\\\").replace('"', "\\\"")) }
    };
    format!("{{{}}}", path.iter().map(element).collect::<Vec<_>>().join(","))
}

fn argument(message: String) -> Diag {
    Diag::new("synonym-argument-invalid", PgSqlErrorCode::ERRCODE_INVALID_PARAMETER_VALUE, message)
}

/// The engine's refusal `e` as the SQL error, with the HINT for its cause; `call` is the start of
/// the call that would work (`bitbm25.expand_synonyms('<index>', <field>`).
fn raise(e: std::io::Error, call: &str) -> ! {
    let Some(::bitbm25::Diagnostic::Refused { id, construct, values, .. }) = ::bitbm25::diagnostic(&e) else { raise_engine(e, EngineAt::Other) };
    let get = |k: &str| values.iter().find(|v| v.0 == k).map(|v| v.1.as_str());
    let detail = values.iter().map(|(k, v)| format!("{k} = {v}")).collect::<Vec<_>>().join(", ");
    let (code, hint) = match *id {
        "synonym-rule-invalid" => {
            let rule = get("rule").unwrap_or("?");
            let hint = match (get("offset"), get("word")) {
                (Some(at), _) => format!("Fix rule {rule} at byte {at}: write a, b, c or x, y => p, q r, with \\, for a comma in a term."),
                (None, Some(w)) => format!("Rule {rule} can't use {w:?}, as the message says: change that term, or use a field whose search analyzer keeps its words."),
                _ => "Fix the rule the detail names.".to_string(),
            };
            (PgSqlErrorCode::ERRCODE_INVALID_PARAMETER_VALUE, hint)
        }
        "synonym-argument-invalid" => {
            let hint = if get("analyzer").is_some() {
                "Recreate the index with a search analyzer that doesn't stack: search_tokenizer = 'unicode' for an n-gram field, search_jieba_search_mode = false for Jieba; or use another field."
            } else if get("alternative").is_some() {
                "Index the field with positions (WITH (positions = true), or the field's opclass parameter positions = true) and rebuild the index."
            } else {
                "Pass max_alternatives from 1 to 4096."
            };
            (PgSqlErrorCode::ERRCODE_INVALID_PARAMETER_VALUE, hint.to_string())
        }
        "synonym-too-many-alternatives" => {
            let hint = match get("needed") {
                Some(n) if n.starts_with("more") => "No max_alternatives takes more than 4096 alternatives: split the rules.".to_string(),
                Some(n) => format!("Call it again with max_alternatives => {n}: {call}, ..., max_alternatives => {n})."),
                None => "Call it again with a larger max_alternatives.".to_string(),
            };
            (PgSqlErrorCode::ERRCODE_PROGRAM_LIMIT_EXCEEDED, hint)
        }
        _ => raise_engine(e, EngineAt::Other),
    };
    Diag::new(id, code, construct.clone()).detail(detail).hint(hint).raise()
}

/// Raises Postgres's own `permission denied` unless the caller may read the index's jsonb
/// columns (whose keys name fields): `SELECT` on the table, or on each such column; and refuses
/// when row-level security hides rows from the caller, since the paths come from every row (as
/// `pg_stats` hides a table under row-level security).
fn check_select(index: &PgRelation, d: &Descriptor) {
    if d.base.json_columns.is_empty() {
        return;
    }
    // SAFETY: an open index's pg_index row; catalog lookups for the current user.
    unsafe {
        let ix = (*index.as_ptr()).rd_index;
        let heap = (*ix).indrelid;
        let user = pg_sys::GetUserId();
        let table_ok = pg_sys::pg_class_aclcheck(heap, user, pg_sys::ACL_SELECT as pg_sys::AclMode) == pg_sys::AclResult::ACLCHECK_OK;
        let keys = std::slice::from_raw_parts((*ix).indkey.values.as_ptr(), (*ix).indnkeyatts as usize);
        let columns_ok = table_ok || d.base.json_columns.iter().all(|&c| {
            let attnum = keys[c as usize - 1];
            attnum != 0 && pg_sys::pg_attribute_aclcheck(heap, attnum, user, pg_sys::ACL_SELECT as pg_sys::AclMode) == pg_sys::AclResult::ACLCHECK_OK
        });
        if !columns_ok {
            pg_sys::aclcheck_error(pg_sys::AclResult::ACLCHECK_NO_PRIV, pg_sys::ObjectType::OBJECT_TABLE, pg_sys::get_rel_name(heap));
        }
    }
    // SAFETY: as above.
    unsafe {
        let heap = (*(*index.as_ptr()).rd_index).indrelid;
        if pg_sys::check_enable_rls(heap, pg_sys::InvalidOid, true) == pg_sys::CheckEnableRlsResult::RLS_ENABLED as i32 {
            let table = std::ffi::CStr::from_ptr(pg_sys::get_rel_name(heap)).to_string_lossy();
            Diag::new("synonym-argument-invalid", PgSqlErrorCode::ERRCODE_INSUFFICIENT_PRIVILEGE, format!("row-level security hides rows of table \"{table}\" from you, and index \"{}\" names jsonb fields from every row", index.name()))
                .hint("Call it as a role row-level security doesn't restrict, or use an index without jsonb columns.")
                .raise()
        }
    }
}

pub(crate) fn expand(index: Option<PgRelation>, field: Option<&str>, words: Option<&str>, rules: Option<pgrx::Array<&str>>, mode: Option<&str>, max_alternatives: Option<i32>) -> Option<String> {
    // NULL index, words, mode or max_alternatives: NULL, as a STRICT function would give
    let (index, words, mode, max) = (index?, words?, mode?, max_alternatives?);
    let rel = crate::am::open_bitbm25_index(index.oid());
    let d = crate::descriptor::read_descriptor(&rel, &crate::page::meta::read_meta(&rel));
    check_select(&rel, &d);
    let names = field_names(&rel, &d);
    let listed = format!("The index's fields are {}.", names.join(", "));
    let f = match field {
        _ if names.is_empty() => argument(format!("index \"{}\" has no text field", rel.name())).hint("Pass an index with a text field.").raise(),
        None if names.len() == 1 => 0,
        None => argument(format!("index \"{}\" has several text fields: name one", rel.name()))
            .detail(listed)
            .hint(format!("Name one of the fields the detail lists: bitbm25.expand_synonyms('{}', '{}', ...).", rel.name(), names[0].replace('\'', "''")))
            .raise(),
        Some(name) => names.iter().position(|n| n == name).unwrap_or_else(|| {
            argument(format!("field \"{name}\" is not a text field of index \"{}\"", rel.name()))
                .detail(listed.clone())
                .hint(format!("Name one of the fields the detail lists: bitbm25.expand_synonyms('{}', '{}', ...).", rel.name(), names[0].replace('\'', "''")))
                .raise()
        }),
    };
    let mode = match mode.to_ascii_lowercase().as_str() {
        "all" => ::bitbm25::SynonymMode::All,
        "any" => ::bitbm25::SynonymMode::Any,
        _ => argument(format!("mode is \"{mode}\"; it must be all or any")).hint("Pass mode => 'all' or mode => 'any'.").raise(),
    };
    let max = usize::try_from(max).ok().filter(|&m| m >= 1).unwrap_or_else(|| argument(format!("max_alternatives is {max}; it must be 1 to 4096")).hint("Pass max_alternatives from 1 to 4096.").raise());
    let schema = crate::descriptor::engine_schema_of(&d);
    let spec = &schema.fields[f];
    let analyzer = crate::tinql::search_analyzer(spec);
    let rules: Vec<Option<&str>> = rules.as_ref().map(|a| a.iter().collect()).unwrap_or_default();
    let call = format!("bitbm25.expand_synonyms('{}', {}", rel.name(), field.map_or("NULL".to_string(), |n| format!("'{}'", n.replace('\'', "''"))));
    Some(::bitbm25::expand_synonyms(analyzer, spec.positions, words, &rules, mode, max, &crate::diag::engine_interrupt).unwrap_or_else(|e| raise(e, &call)))
}

#[pg_schema]
mod bitbm25 {
    use pgrx::prelude::*;
    use pgrx::PgRelation;

    /// TINQL for `words` with the synonym `rules` (Solr's format) applied, matched with `field`'s
    /// search analyzer: each matched run becomes `[alternative ...]`, for `field ==> ...`.
    #[pg_extern(stable, parallel_safe)]
    fn expand_synonyms(
        index: Option<PgRelation>,
        field: Option<&str>,
        words: Option<&str>,
        rules: Option<pgrx::Array<&str>>,
        mode: default!(Option<&str>, "'all'"),
        max_alternatives: default!(Option<i32>, 32),
    ) -> Option<String> {
        super::expand(index, field, words, rules, mode, max_alternatives)
    }

    /// True when `rule` is a synonym rule in Solr's format; otherwise `synonym-rule-invalid`,
    /// saying where (for a `CHECK` constraint on a rules table).
    #[pg_extern(immutable, parallel_safe, strict)]
    fn check_synonym_rule(rule: &str) -> bool {
        ::bitbm25::check_synonym_rule(rule).unwrap_or_else(|e| super::raise(e, ""));
        true
    }
}

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    use pgrx::prelude::*;

    use crate::diag_tests::tests::fields;

    /// `d (id int PRIMARY KEY, body text)` with `d_idx` on `body` as `opts` says.
    fn d(opts: &str) {
        Spi::run(&format!("CREATE TABLE d (id int PRIMARY KEY, body text); CREATE INDEX d_idx ON d USING bitbm25 (body bitbm25_text_ops ({opts}))")).unwrap();
    }

    fn ex(sql_args: &str) -> Option<String> {
        Spi::get_one(&format!("SELECT bitbm25.expand_synonyms({sql_args})")).unwrap()
    }

    #[pg_test]
    fn expand_spec_example() {
        d("positions = true");
        assert_eq!(ex("'d_idx', 'body', 'sofa bed', ARRAY['sofa, couch, settee chair']").unwrap(), r#"["couch" "settee chair" "sofa"] "bed""#);
    }

    #[pg_test]
    fn expand_mode_any() {
        d("positions = true");
        assert_eq!(ex("'d_idx', 'body', 'sofa bed', ARRAY['sofa, couch'], mode => 'any'").unwrap(), r#"[["couch" "sofa"] "bed"]"#);
    }

    #[pg_test]
    fn expand_search_analyzer() {
        d("stemmer = 'en', positions = true");
        assert_eq!(ex("'d_idx', 'body', 'couch', ARRAY['couches, sofas']").unwrap(), r#"["couch" "sofas"]"#);
    }

    #[pg_test]
    fn expand_rule_forms() {
        d("positions = true");
        // a directed rule's longer left side wins, and the typed words drop
        assert_eq!(ex("'d_idx', 'body', 'sofa bed', ARRAY['sofa bed => futon', 'sofa, couch']").unwrap(), r#"["futon"]"#);
        // only the typed words: a no-op, so the shorter match
        assert_eq!(ex("'d_idx', 'body', 'sofa bed', ARRAY['sofa bed => sofa bed', 'sofa, couch']").unwrap(), r#"["couch" "sofa"] "bed""#);
        // an escaped comma keeps one term (two words: a phrase on this positions field)
        assert_eq!(ex(r"'d_idx', 'body', 'c', ARRAY['a\,b, c']").unwrap(), r#"["a,b" "c"]"#);
        // comments and blank lines inside one element
        assert_eq!(ex("'d_idx', 'body', 'sofa', ARRAY[E'# a comment\\n\\nsofa, couch']").unwrap(), r#"["couch" "sofa"]"#);
        // TINQL's specials quoted
        assert_eq!(ex("'d_idx', 'body', 'a_b', NULL").unwrap(), r#""a\_b""#);
        // an autocomplete field: its search analyzer (unicode) is the one used
        Spi::run(
            "CREATE TABLE ac (title text); CREATE INDEX ac_idx ON ac USING bitbm25 (title bitbm25_text_ops \
             (tokenizer = 'edge_ngram', ngram_min = 2, ngram_max = 10, search_tokenizer = 'unicode'))",
        )
        .unwrap();
        assert_eq!(ex("'ac_idx', 'title', 'sofa', ARRAY['sofa, couch']").unwrap(), r#"["couch" "sofa"]"#);
    }

    #[pg_test]
    fn expand_nulls() {
        d("positions = true");
        assert_eq!(ex("'d_idx', 'body', NULL, ARRAY['sofa, couch']"), None);
        assert_eq!(ex("NULL, 'body', 'sofa', ARRAY['sofa, couch']"), None);
        assert_eq!(ex("'d_idx', 'body', 'sofa', ARRAY['sofa, couch'], mode => NULL"), None);
        assert_eq!(ex("'d_idx', 'body', 'sofa', ARRAY['sofa, couch'], max_alternatives => NULL"), None);
        assert_eq!(ex("'d_idx', 'body', 'sofa bed', NULL").unwrap(), r#""sofa" "bed""#);
        assert_eq!(ex("'d_idx', 'body', 'sofa bed', ARRAY[NULL, 'sofa, couch']").unwrap(), r#"["couch" "sofa"] "bed""#);
        assert_eq!(ex("'d_idx', NULL, 'sofa bed', ARRAY['sofa, couch']").unwrap(), r#"["couch" "sofa"] "bed""#);
    }

    #[pg_test]
    fn expand_any_empty() {
        d("stopwords = 'en'");
        for words in ["the", ""] {
            for mode in ["all", "any"] {
                assert_eq!(ex(&format!("'d_idx', 'body', '{words}', ARRAY['sofa, couch'], mode => '{mode}'")).unwrap(), "", "{words:?} {mode}");
            }
        }
    }

    #[pg_test]
    fn expand_field_names() {
        Spi::run(
            r#"CREATE TABLE e (id int, title text, body text, meta jsonb); INSERT INTO e VALUES (1, 'x', 'y', '{"a": {"b": "x"}, "c d": "y"}');
               CREATE INDEX e_idx ON e USING bitbm25 (title, body, meta)"#,
        )
        .unwrap();
        let f = fields("SELECT bitbm25.expand_synonyms('e_idx', 'titel', 'x', NULL)");
        assert_eq!(f[0], "22023", "{f:?}");
        assert_eq!(f[1], r#"field "titel" is not a text field of index "e_idx""#);
        assert_eq!(f[2], r#"The index's fields are title, body, meta #>> '{a}', meta #>> '{a,b}', meta #>> '{"c d"}'."#);
        assert!(f[3].ends_with("See bitbm25 error synonym-argument-invalid."), "{f:?}");
        assert_eq!(ex("'e_idx', 'meta #>> ''{a,b}''', 'x', NULL").unwrap(), r#""x""#);
        assert_eq!(ex(r#"'e_idx', 'meta #>> ''{"c d"}''', 'x', NULL"#).unwrap(), r#""x""#);
        let f = fields("SELECT bitbm25.expand_synonyms('e_idx', NULL, 'x', NULL)");
        assert_eq!((f[0].as_str(), f[1].as_str()), ("22023", r#"index "e_idx" has several text fields: name one"#));
        Spi::run("CREATE INDEX e_expr ON e USING bitbm25 ((body || ''))").unwrap();
        assert_eq!(ex("'e_expr', 'expr', 'x', NULL").unwrap(), r#""x""#);
    }

    #[pg_test]
    fn expand_needs_select() {
        Spi::run(
            r#"CREATE TABLE e (id int, meta jsonb); INSERT INTO e VALUES (1, '{"secret_key": "y"}');
               CREATE INDEX e_idx ON e USING bitbm25 (meta); CREATE ROLE syn_reader"#,
        )
        .unwrap();
        Spi::run("SET ROLE syn_reader").unwrap();
        let f = fields("SELECT bitbm25.expand_synonyms('e_idx', 'x', 'x', NULL)");
        Spi::run("RESET ROLE").unwrap();
        assert_eq!((f[0].as_str(), f[1].as_str()), ("42501", "permission denied for table e"), "{f:?}");
        Spi::run("GRANT SELECT (meta) ON e TO syn_reader; SET ROLE syn_reader").unwrap();
        let got = ex(r#"'e_idx', 'meta #>> ''{secret_key}''', 'x', NULL"#);
        Spi::run("RESET ROLE").unwrap();
        assert_eq!(got.unwrap(), r#""x""#);
    }

    /// Row-level security hides rows, and the jsonb fields come from every row: refused.
    #[pg_test]
    fn expand_refused_under_row_security() {
        Spi::run(
            r#"CREATE TABLE e (id int, meta jsonb); INSERT INTO e VALUES (1, '{"mine": "y"}'), (2, '{"ssn": "z"}');
               CREATE INDEX e_idx ON e USING bitbm25 (meta); CREATE ROLE syn_rls;
               GRANT SELECT ON e TO syn_rls; ALTER TABLE e ENABLE ROW LEVEL SECURITY;
               CREATE POLICY own ON e FOR SELECT USING (id = 1)"#,
        )
        .unwrap();
        Spi::run("SET ROLE syn_rls").unwrap();
        let f = fields("SELECT bitbm25.expand_synonyms('e_idx', 'meta #>> ''{ssn}''', 'x', NULL)");
        let g = fields("SELECT bitbm25.expand_synonyms('e_idx', 'nope', 'x', NULL)");
        Spi::run("RESET ROLE").unwrap();
        for f in [f, g] {
            assert_eq!(f[0], "42501", "{f:?}");
            assert!(!f[2].contains("ssn") && !f[1].contains("ssn"), "no hidden key shown: {f:?}");
            assert!(f[3].ends_with("See bitbm25 error synonym-argument-invalid."), "{f:?}");
        }
    }

    #[pg_test]
    fn expand_no_text_field() {
        Spi::run("CREATE TABLE n (v int4); CREATE INDEX n_idx ON n USING bitbm25 (v)").unwrap();
        let f = fields("SELECT bitbm25.expand_synonyms('n_idx', NULL, 'x', NULL)");
        assert_eq!((f[0].as_str(), f[1].as_str()), ("22023", r#"index "n_idx" has no text field"#), "{f:?}");
    }

    macro_rules! refused {
        ($name:ident, $opts:literal, $args:literal, $msg:literal) => {
            #[pg_test(error = $msg)]
            fn $name() {
                d($opts);
                ex($args);
            }
        };
    }
    refused!(expand_mode_invalid, "positions = true", "'d_idx', 'body', 'x', NULL, mode => 'some'", r#"mode is "some"; it must be all or any"#);
    refused!(expand_max_range, "positions = true", "'d_idx', 'body', 'x', NULL, max_alternatives => 0", "max_alternatives is 0; it must be 1 to 4096");
    refused!(expand_not_bitbm25, "positions = true", "'d_pkey', 'body', 'x', NULL", r#""d_pkey" is not a bitbm25 index"#);
    refused!(
        expand_stacked,
        "tokenizer = 'edge_ngram', ngram_min = 2, ngram_max = 4",
        "'d_idx', 'body', 'x', NULL",
        "the field's search analyzer (edge_ngram ngram=2,4 case=fold accents=fold maxtoken=256) puts several tokens at one position, where synonym runs are undefined: use a field whose search analyzer doesn't (for an autocomplete field, set search_tokenizer)"
    );
    refused!(
        expand_needs_positions,
        "positions = false",
        "'d_idx', 'body', 'sofa', ARRAY['sofa, settee chair']",
        r#"the synonym alternative "settee chair" has several words, and the field has no positions to match it as a phrase: index the field with positions"#
    );
    refused!(
        expand_rule_invalid,
        "positions = true",
        "'d_idx', 'body', 'x', ARRAY['a =>']",
        "synonym rule 1 doesn't parse at byte 4: an empty term; expected `a, b, c` or `x, y => p, q r` (`\\,` for a comma in a term)"
    );
    refused!(
        expand_dropped_word,
        "stopwords = 'en'",
        "'d_idx', 'body', 'x', ARRAY['the, a']",
        r#"synonym rule 1 uses "the", but the field's search analyzer drops a word of it (a stopword): remove that word from the rule, or use a field whose search analyzer keeps it"#
    );
    refused!(
        expand_no_word,
        "positions = true",
        "'d_idx', 'body', 'x', ARRAY['!!, x']",
        r#"synonym rule 1 uses "!!", but it has no word the analyzer keeps: remove that word from the rule, or use a field whose search analyzer keeps it"#
    );

    /// 33 alternatives for `w` (itself and w0..w31), one more than the default.
    const MANY: &str = "ARRAY['w, w0, w1, w2, w3, w4, w5, w6, w7, w8, w9, w10, w11, w12, w13, w14, w15, w16, w17, w18, w19, w20, w21, w22, w23, w24, w25, w26, w27, w28, w29, w30, w31']";

    #[pg_test]
    fn expand_too_many() {
        d("positions = true");
        let f = fields(&format!("SELECT bitbm25.expand_synonyms('d_idx', 'body', 'w', {MANY})"));
        assert_eq!(f[0], "54000", "{f:?}");
        assert_eq!(f[1], r#""w" has 33 synonym alternatives, more than max_alternatives (32): call again with max_alternatives => 33"#);
        assert_eq!(f[2], "run = w, needed = 33, max_alternatives = 32");
        assert_eq!(f[3], "Call it again with max_alternatives => 33: bitbm25.expand_synonyms('d_idx', 'body', ..., max_alternatives => 33).  See bitbm25 error synonym-too-many-alternatives.");
        assert!(ex(&format!("'d_idx', 'body', 'w', {MANY}, max_alternatives => 33")).unwrap().starts_with(r#"["w" "w0" "w1" "w10""#));
    }

    #[pg_test]
    fn error_fields() {
        d("positions = true");
        let f = fields("SELECT bitbm25.expand_synonyms('d_idx', 'body', 'x', ARRAY['a =>'])");
        assert_eq!((f[0].as_str(), f[2].as_str()), ("22023", "rule = 1, offset = 4"), "{f:?}");
        assert_eq!(f[3], "Fix rule 1 at byte 4: write a, b, c or x, y => p, q r, with \\, for a comma in a term.  See bitbm25 error synonym-rule-invalid.");
    }

    #[pg_test]
    fn check_rule() {
        assert_eq!(Spi::get_one::<bool>("SELECT bitbm25.check_synonym_rule('a, b')").unwrap(), Some(true));
        assert_eq!(Spi::get_one::<bool>("SELECT bitbm25.check_synonym_rule(NULL)").unwrap(), None);
        Spi::run("CREATE TABLE syn (rule text CHECK (bitbm25.check_synonym_rule(rule))); INSERT INTO syn VALUES ('a, b => c')").unwrap();
        let f = fields("INSERT INTO syn VALUES ('a =>')");
        assert_eq!(f[0], "22023", "{f:?}");
        assert!(f[1].starts_with("synonym rule 1 doesn't parse at byte 4"), "{f:?}");
    }

    #[pg_test]
    fn function_properties() {
        let props = |f: &str| -> String {
            Spi::get_one(&format!("SELECT provolatile::text || proparallel::text || proisstrict::int::text FROM pg_proc WHERE proname = '{f}'")).unwrap().unwrap()
        };
        assert_eq!(props("expand_synonyms"), "ss0", "stable, parallel safe, not strict");
        assert_eq!(props("check_synonym_rule"), "is1", "immutable, parallel safe, strict");
    }

    /// `==>` over the function's output (Task 12 ruling 12, at the merge with piece 1+2): its
    /// quoted alternatives are TINQL phrases, so a multi-word one matches where its words stand
    /// together, in order. On a field without positions one-word alternatives search, and a
    /// multi-word one is the function's own refusal (`synonym-argument-invalid`), raised from
    /// the scan's query before TINQL sees it.
    #[pg_test]
    fn synonyms_search() {
        let ids = |sql: &str| -> Vec<i32> {
            let mut v: Vec<i32> = Spi::connect(|c| c.select(sql, None, &[]).unwrap().map(|r| r.get::<i32>(1).unwrap().unwrap()).collect());
            v.sort_unstable();
            v
        };
        let rows = "VALUES (1, 'a couch'), (2, 'a sofa'), (3, 'a bed'), (4, 'a settee chair'), (5, 'a chair settee')";
        d("positions = true");
        Spi::run(&format!("INSERT INTO d {rows}")).unwrap();
        let search = |t: &str, words: &str, rules: &str, more: &str| {
            ids(&format!("SELECT id FROM {t} WHERE body ==> bitbm25.expand_synonyms('{t}_idx', 'body', '{words}', ARRAY[{rules}]{more})"))
        };
        assert_eq!(search("d", "sofa", "'sofa, couch, settee chair'", ""), [1, 2, 4]);
        assert_eq!(search("d", "couch bed", "'sofa, couch, settee chair'", ", mode => 'any'"), [1, 2, 3, 4]);
        assert_eq!(search("d", "couch bed", "'sofa, couch, settee chair'", ""), Vec::<i32>::new());
        Spi::run(&format!("CREATE TABLE n (id int PRIMARY KEY, body text); INSERT INTO n {rows}; CREATE INDEX n_idx ON n USING bitbm25 (body)")).unwrap();
        assert_eq!(search("n", "sofa", "'sofa, couch'", ""), [1, 2]);
        let f = fields("SELECT id FROM n WHERE body ==> bitbm25.expand_synonyms('n_idx', 'body', 'sofa', ARRAY['sofa, settee chair'])");
        assert_eq!(f[0], "22023", "{f:?}");
        assert_eq!(f[1], r#"the synonym alternative "settee chair" has several words, and the field has no positions to match it as a phrase: index the field with positions"#);
        assert!(f[3].ends_with("See bitbm25 error synonym-argument-invalid."), "{f:?}");
    }
}
