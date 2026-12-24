//! Tests of the error fields (plan Task 1): SQLSTATE, detail, hint with the error id, the caret
//! and CONTEXT on query text.

#[cfg(test)]
mod unit {
    /// Every `Diag::new("<id>"` and every id the engine mapping produces has its docs page, with
    /// the page's sections, listed in the index.
    #[test]
    fn every_error_id_has_page() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut ids = std::collections::BTreeSet::new();
        let mut stack = vec![root.join("src")];
        while let Some(dir) = stack.pop() {
            for e in std::fs::read_dir(&dir).unwrap() {
                let p = e.unwrap().path();
                if p.is_dir() {
                    stack.push(p);
                } else if p.extension().is_some_and(|x| x == "rs") {
                    let text = std::fs::read_to_string(&p).unwrap();
                    let calls = text.match_indices("Diag::new(").chain(text.match_indices("refuse("));
                    for (i, m) in calls {
                        let rest = text[i + m.len()..].trim_start();
                        let Some(rest) = rest.strip_prefix('"') else { continue };
                        let id = &rest[..rest.find('"').unwrap()];
                        if !id.is_empty() && id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-') {
                            ids.insert(id.to_string());
                        }
                    }
                }
            }
        }
        ids.extend(crate::diag::ENGINE_IDS.iter().map(|m| m.1.to_string()));
        // an engine id reported as another (`internal`) may keep a page of its own, which the
        // engine's message leads to: it is held to the same sections and index
        ids.extend(crate::diag::ENGINE_IDS.iter().map(|m| m.0).filter(|id| root.join(format!("docs/errors/{id}.md")).exists()).map(str::to_string));
        assert!(ids.len() > 10, "found {ids:?}");
        let index = std::fs::read_to_string(root.join("docs/errors/README.md")).expect("docs/errors/README.md");
        for id in &ids {
            let page = std::fs::read_to_string(root.join(format!("docs/errors/{id}.md"))).unwrap_or_else(|_| panic!("no page for {id}"));
            for section in ["## Message", "## SQLSTATE", "## Causes", "## Diagnose", "## Fix", "## Example"] {
                assert!(page.contains(section), "{id}.md lacks {section}");
            }
            assert!(unlisted(&index, [id.as_str()]).is_empty(), "{id} is not listed in docs/errors/README.md");
        }
        // and every page is an id's, or a retired id's: a page kept so an error from an older
        // version still finds it (query shape's ruling 21), which nothing raises any more
        const RETIRED: &[&str] = &["leaves-on-several-indexes"];
        for r in RETIRED {
            assert!(!ids.contains(*r), "{r} is raised again: take it off RETIRED");
        }
        // or one of Postgres's own errors that a statement of ours can meet, which names no page
        const POSTGRES: &[&str] = &["temp-file-limit"];
        for e in std::fs::read_dir(root.join("docs/errors")).unwrap() {
            let name = e.unwrap().file_name().into_string().unwrap();
            let id = name.strip_suffix(".md").unwrap_or(&name);
            assert!(id == "README" || ids.contains(id) || RETIRED.contains(&id) || POSTGRES.contains(&id), "docs/errors/{name} is no error's page");
        }
    }

    /// The ids of `ids` the errors index (`docs/errors/README.md`'s text) doesn't list.
    fn unlisted<'a>(index: &str, ids: impl IntoIterator<Item = &'a str>) -> Vec<&'a str> {
        ids.into_iter().filter(|id| !index.contains(&format!("({id}.md)"))).collect()
    }

    /// The write path's engine ids (plan Task 1) are mapped as themselves and listed in the
    /// errors index; positive control: the index with one's row removed fails the check
    /// `every_error_id_has_page` makes.
    #[test]
    fn write_path_ids_listed() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let index = std::fs::read_to_string(root.join("docs/errors/README.md")).unwrap();
        for id in ["analyzed-row-invalid", "row-too-large", "row-positions-over-limit"] {
            assert!(crate::diag::ENGINE_IDS.iter().any(|m| m.0 == id && m.1 == id), "{id} mapped as itself");
            assert!(crate::inspect::ERROR_PAGES.iter().any(|p| p.0 == id), "{id} in ERROR_PAGES");
            assert!(unlisted(&index, [id]).is_empty(), "{id} listed");
            let cut: String = index.lines().filter(|l| !l.contains(&format!("({id}.md)"))).collect::<Vec<_>>().join("\n");
            assert_eq!(unlisted(&cut, [id]), [id], "the check catches {id}'s row removed");
        }
    }

    /// Every id the engine raises (the literal ids of its `refuse` and `refused` calls) has a
    /// mapping; an id the table doesn't know is `invalid-input`.
    #[test]
    fn engine_ids_mapped() {
        let mut ids = std::collections::BTreeSet::new();
        let mut dirs = vec![std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../src")];
        while let Some(dir) = dirs.pop() {
            for e in std::fs::read_dir(&dir).unwrap() {
                let p = e.unwrap().path();
                if p.is_dir() {
                    dirs.push(p);
                    continue;
                }
                if !p.extension().is_some_and(|x| x == "rs") {
                    continue;
                }
                let text = std::fs::read_to_string(&p).unwrap();
                let mut lits = Vec::new();
                for (i, _) in text.match_indices("refuse") {
                    let rest = &text[i + 6..];
                    // refuse(<id literal>, …) or refused(io::ErrorKind::Kind, <id literal>, …); others pass a variable
                    lits.extend(rest.strip_prefix("(\"").or_else(|| rest.strip_prefix("d(io::ErrorKind::").and_then(|r| r.split_once(", \"")).map(|(_, r)| r)));
                }
                // Refused { id: <id literal>, … } and error(<id literal>, …) (the analysis piece's)
                lits.extend(text.match_indices("Refused { id: \"").map(|(i, m)| &text[i + m.len()..]));
                lits.extend(text.match_indices("error(").filter_map(|(i, m)| text[i + m.len()..].trim_start().strip_prefix('"')));
                for lit in lits {
                    let id = &lit[..lit.find('"').unwrap()];
                    if !id.is_empty() && id.bytes().all(|b| b.is_ascii_lowercase() || b == b'-') {
                        ids.insert(id.to_string());
                    }
                }
            }
        }
        // and the ids of the TINQL parser's own helper, err("<id>", …)
        let tin = std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../src/tin.rs")).unwrap();
        for (i, m) in tin.match_indices("err(\"") {
            let rest = &tin[i + m.len()..];
            ids.insert(rest[..rest.find('"').unwrap()].to_string());
        }
        for id in ["analyzer-config-invalid", "analyzer-not-built", "synonym-rule-invalid", "synonym-argument-invalid", "synonym-too-many-alternatives", "tinql-empty", "tinql-literal-split", "analyzed-row-invalid", "row-too-large", "row-positions-over-limit"] {
            assert!(ids.contains(id), "the scanner finds {id}");
        }
        assert!(ids.len() > 20, "found {ids:?}");
        for id in &ids {
            assert!(crate::diag::ENGINE_IDS.iter().any(|m| m.0 == id), "{id} unmapped");
        }
        use pgrx::PgSqlErrorCode::*;
        for (id, ours, code) in [
            ("tinql-syntax-error", "query-syntax", ERRCODE_SYNTAX_ERROR),
            ("not-supported-yet", "not-supported-yet", ERRCODE_FEATURE_NOT_SUPPORTED),
            ("index-corrupt", "index-corrupted", ERRCODE_INDEX_CORRUPTED),
            ("interrupted", "query-canceled", ERRCODE_QUERY_CANCELED),
            ("merge-memory-budget", "merge-memory-budget", ERRCODE_OUT_OF_MEMORY),
            ("analyzer-config-invalid", "option-invalid", ERRCODE_INVALID_PARAMETER_VALUE),
            ("collection-locked", "internal", ERRCODE_INTERNAL_ERROR),
            ("tinql-empty", "tinql-empty", ERRCODE_SYNTAX_ERROR),
            ("tinql-number-out-of-range", "tinql-number-out-of-range", ERRCODE_NUMERIC_VALUE_OUT_OF_RANGE),
            ("tinql-wildcard-in-range", "tinql-wildcard-in-range", ERRCODE_SYNTAX_ERROR),
            ("tinql-bad-range-bound", "tinql-bad-range-bound", ERRCODE_SYNTAX_ERROR),
            ("tinql-bad-regex", "tinql-bad-regex", ERRCODE_INVALID_REGULAR_EXPRESSION),
            ("tinql-literal-split", "tinql-literal-split", ERRCODE_SYNTAX_ERROR),
            ("tinql-match-all-in-span", "tinql-match-all-in-span", ERRCODE_SYNTAX_ERROR),
            ("analyzer-not-built", "analyzer-not-built", ERRCODE_FEATURE_NOT_SUPPORTED),
            ("synonym-rule-invalid", "synonym-rule-invalid", ERRCODE_INVALID_PARAMETER_VALUE),
            ("synonym-argument-invalid", "synonym-argument-invalid", ERRCODE_INVALID_PARAMETER_VALUE),
            ("synonym-too-many-alternatives", "synonym-too-many-alternatives", ERRCODE_PROGRAM_LIMIT_EXCEEDED),
            ("analyzed-row-invalid", "analyzed-row-invalid", ERRCODE_PROGRAM_LIMIT_EXCEEDED),
            ("row-too-large", "row-too-large", ERRCODE_PROGRAM_LIMIT_EXCEEDED),
            ("row-positions-over-limit", "row-positions-over-limit", ERRCODE_PROGRAM_LIMIT_EXCEEDED),
        ] {
            let (c, o, _) = crate::diag::engine_mapping(id, true);
            assert_eq!((o, c as i32), (ours, code as i32), "{id}");
        }
        assert_eq!(crate::diag::engine_mapping("no-such-id", false).1, "invalid-input");
        assert_eq!(crate::diag::engine_mapping("no-such-id", true).1, "query-syntax");
    }

    fn def(columns: Vec<crate::diag::IndexColumn>, options: &[(&str, &str)]) -> crate::diag::IndexDef {
        let opts = |v: &[(&str, &str)]| v.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect();
        crate::diag::IndexDef {
            oid: 16384,
            database: "postgres".into(),
            system: 7000000000000000001,
            schema: "public".into(),
            new: "pt_idx_positions_16384".into(),
            retired: "pt_idx_retired_16384".into(),
            table: "public.pt".into(),
            columns,
            options: opts(options),
            tablespace: None,
            predicate: Some("(id > 0)".into()),
            partition_of: None,
        }
    }

    fn column(d: &str, options: &[(&str, &str)], text: bool) -> crate::diag::IndexColumn {
        crate::diag::IndexColumn { def: d.into(), options: options.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect(), text }
    }

    /// The positions HINT's switchover, from an index's definition (ruling 23).
    #[test]
    fn switchover_text() {
        use crate::diag::{switchover, LeafColumn};
        let d = def(vec![column("title x.bitbm25_text_ops", &[], true), column("body x.bitbm25_text_ops", &[("k1", "'2'"), ("positions", "'false'")], true)], &[("b", "'0.5'"), ("retired", "'false'")]);
        assert_eq!(
            switchover(&d, LeafColumn::Text(2)),
            "DO $swap$ DECLARE old_idx oid := 16384; differs text; BEGIN \
             IF pg_catalog.current_database() <> 'postgres' OR (SELECT system_identifier FROM pg_catalog.pg_control_system()) <> 7000000000000000001 THEN \
             RAISE EXCEPTION 'this HINT is for database % of cluster %, and this is database % of cluster %: nothing was done; run it there, or run the query again here for a fresh HINT from the current index', \
             'postgres', 7000000000000000001, pg_catalog.current_database(), (SELECT system_identifier FROM pg_catalog.pg_control_system()); END IF; \
             SELECT pg_catalog.concat_ws(', ', CASE WHEN NOT o.indisvalid THEN 'not valid' END, CASE WHEN coalesce((SELECT option_value::boolean FROM pg_catalog.pg_options_to_table(oc.reloptions) WHERE option_name = 'retired'), false) THEN 'retired' END) INTO differs \
             FROM pg_catalog.pg_index o JOIN pg_catalog.pg_class oc ON oc.oid = o.indexrelid WHERE o.indexrelid = old_idx; \
             IF differs IS NULL THEN RAISE EXCEPTION 'the old index (OID 16384) is gone: nothing was done; run the query again for a fresh HINT from the current index'; END IF; \
             IF differs <> '' THEN RAISE EXCEPTION 'the old index (OID 16384) is %: nothing was done; run the query again for a fresh HINT from the current index', differs; END IF; END $swap$; \
             CREATE INDEX CONCURRENTLY pt_idx_positions_16384 ON public.pt USING bitbm25 (title x.bitbm25_text_ops, body x.bitbm25_text_ops (k1 = '2', positions = 'true')) WITH (b = '0.5', retired = 'true') WHERE (id > 0); \
             DO $swap$ DECLARE old_idx oid := 16384; new_idx regclass := pg_catalog.to_regclass('public.pt_idx_positions_16384'); differs text; BEGIN \
             SELECT pg_catalog.concat_ws(', ', CASE WHEN NOT o.indisvalid THEN 'not valid' END, CASE WHEN coalesce((SELECT option_value::boolean FROM pg_catalog.pg_options_to_table(oc.reloptions) WHERE option_name = 'retired'), false) THEN 'retired' END) INTO differs \
             FROM pg_catalog.pg_index o JOIN pg_catalog.pg_class oc ON oc.oid = o.indexrelid WHERE o.indexrelid = old_idx; \
             IF differs IS NULL THEN RAISE EXCEPTION 'the old index (OID 16384) is gone: nothing was swapped; drop the new index, then run the query again for a fresh HINT from the current index'; END IF; \
             IF differs <> '' THEN RAISE EXCEPTION 'the old index (OID 16384) is %: nothing was swapped; drop the new index, then run the query again for a fresh HINT from the current index', differs; END IF; \
             SELECT pg_catalog.concat_ws(', ', CASE WHEN i.indrelid <> o.indrelid THEN 'another table' END, CASE WHEN c.relam <> oc.relam THEN 'another access method' END, \
             CASE WHEN i.indkey IS DISTINCT FROM o.indkey OR pg_catalog.pg_get_expr(i.indexprs, i.indrelid) IS DISTINCT FROM pg_catalog.pg_get_expr(o.indexprs, o.indrelid) THEN 'other key columns' END, \
             CASE WHEN pg_catalog.pg_get_expr(i.indpred, i.indrelid) IS DISTINCT FROM pg_catalog.pg_get_expr(o.indpred, o.indrelid) THEN 'another predicate' END, \
             CASE WHEN i.indclass IS DISTINCT FROM o.indclass THEN 'other operator classes' END, CASE WHEN i.indcollation IS DISTINCT FROM o.indcollation THEN 'other collations' END, \
             CASE WHEN i.indoption IS DISTINCT FROM o.indoption THEN 'other column orderings' END, \
             CASE WHEN EXISTS (SELECT FROM pg_catalog.pg_attribute a JOIN pg_catalog.pg_attribute b ON b.attrelid = old_idx AND b.attnum = a.attnum WHERE a.attrelid = new_idx \
             AND ARRAY(SELECT x FROM pg_catalog.unnest(a.attoptions) x WHERE x !~ '^(positions|retired)=' ORDER BY x) IS DISTINCT FROM ARRAY(SELECT x FROM pg_catalog.unnest(b.attoptions) x WHERE x !~ '^(positions|retired)=' ORDER BY x)) THEN 'other column options' END, \
             CASE WHEN ARRAY(SELECT x FROM pg_catalog.unnest(c.reloptions) x WHERE x !~ '^(positions|retired)=' ORDER BY x) IS DISTINCT FROM ARRAY(SELECT x FROM pg_catalog.unnest(oc.reloptions) x WHERE x !~ '^(positions|retired)=' ORDER BY x) THEN 'other options' END, \
             CASE WHEN c.reltablespace <> oc.reltablespace THEN 'another tablespace' END, CASE WHEN NOT i.indisvalid THEN 'not valid' END, \
             CASE WHEN NOT coalesce((SELECT option_value::boolean FROM pg_catalog.pg_options_to_table(c.reloptions) WHERE option_name = 'retired'), false) THEN 'not retired' END, \
             CASE WHEN (EXISTS (SELECT FROM pg_catalog.pg_attribute a WHERE a.attrelid = new_idx AND a.attnum = 2 AND 'positions=true' = ANY (a.attoptions))) IS NOT TRUE THEN 'no positions on the field' END) INTO differs \
             FROM pg_catalog.pg_index i JOIN pg_catalog.pg_class c ON c.oid = i.indexrelid, pg_catalog.pg_index o JOIN pg_catalog.pg_class oc ON oc.oid = o.indexrelid \
             WHERE i.indexrelid = new_idx AND o.indexrelid = old_idx; \
             IF differs IS NULL THEN RAISE EXCEPTION 'the new index is missing: nothing was swapped; run the query again for a fresh HINT from the current index'; END IF; \
             IF differs <> '' THEN RAISE EXCEPTION 'the new index is not the copy the HINT builds (%): nothing was swapped; drop it, then run the query again for a fresh HINT from the current index', differs; END IF; \
             EXECUTE pg_catalog.format('ALTER INDEX %s SET (retired = false)', new_idx); EXECUTE pg_catalog.format('ALTER INDEX %s SET (retired = true)', old_idx::regclass); \
             EXECUTE pg_catalog.format('ALTER INDEX %s RENAME TO %s', old_idx::regclass, 'pt_idx_retired_16384'); END $swap$; \
             DROP INDEX CONCURRENTLY IF EXISTS public.pt_idx_retired_16384; -- a copy of the index with positions on this field, built beside it and swapped in; run it as one file: env -u PGSERVICE -u PGHOSTADDR psql -X -v ON_ERROR_STOP=1 -d '<connection string of the writable primary>' -f <file>"
        );
        // a jsonb path's field takes the index-level positions; text columns that inherited false keep it
        let d = def(vec![column("title x.bitbm25_text_ops", &[], true), column("tags x.bitbm25_text_array_ops", &[("k1", "'2'")], true), column("meta x.bitbm25_json_ops", &[], false)], &[("b", "'0.5'"), ("positions", "'false'")]);
        let json = switchover(&d, LeafColumn::Json);
        assert!(json.contains("USING bitbm25 (title x.bitbm25_text_ops (positions = 'false'), tags x.bitbm25_text_array_ops (k1 = '2', positions = 'false'), meta x.bitbm25_json_ops) WITH (b = '0.5', positions = 'true', retired = 'true')"), "{json}");
        assert!(json.contains("CASE WHEN ('positions=true' = ANY (c.reloptions)) IS NOT TRUE THEN 'no positions on the field' END) INTO differs"), "{json}");
        // names that need quoting stay quoted in the regclass literals
        let mut d = def(vec![column("body x.bitbm25_text_ops", &[], true)], &[]);
        (d.new, d.retired, d.table) = ("\"q'idx_positions_1\"".into(), "\"q'idx_retired_1\"".into(), "public.\"q t\"".into());
        let q = switchover(&d, LeafColumn::Text(1));
        assert!(q.contains("new_idx regclass := pg_catalog.to_regclass('public.\"q''idx_positions_1\"');"), "{q}");
        assert!(q.contains("RENAME TO %s', old_idx::regclass, '\"q''idx_retired_1\"'); END $swap$; DROP INDEX CONCURRENTLY IF EXISTS public.\"q'idx_retired_1\";"), "{q}");
        assert!(q.contains("WITH (retired = 'true')"), "{q}");
        // a database name is a literal, and an argument of the refusal, never its format
        d.database = "it's 100%".into();
        let q = switchover(&d, LeafColumn::Text(1));
        assert!(q.contains("current_database() <> 'it''s 100%' OR") && q.contains("from the current index', 'it''s 100%', 7000000000000000001, pg_catalog.current_database()"), "{q}");
        // a backslash holds under either standard_conforming_strings
        let mut b = def(vec![column("body x.bitbm25_text_ops", &[], true)], &[]);
        b.new = "\"a\\b_positions_1\"".into();
        assert!(switchover(&b, LeafColumn::Text(1)).contains("pg_catalog.to_regclass(E'public.\"a\\\\b_positions_1\"')"), "{}", switchover(&b, LeafColumn::Text(1)));
        // the dollar tag avoids the text's own
        d.predicate = Some("(note <> '$swap$')".into());
        assert!(switchover(&d, LeafColumn::Text(1)).contains("DO $swap1$ DECLARE"));
        // a partition's index can't be swapped alone
        d.partition_of = Some("public.p_idx".into());
        assert_eq!(switchover(&d, LeafColumn::Text(1)), "This index is on a partition, so it can't be swapped alone: build the partitioned index public.p_idx again with positions = true on this field.");
    }
}

#[pgrx::pg_schema]
pub(crate) mod tests {
    use pgrx::prelude::*;

    /// Runs `sql` in a PL/pgSQL block that catches its error and returns the error's fields:
    /// SQLSTATE, message, detail, hint, context, table, constraint.
    pub(crate) fn fields(sql: &str) -> Vec<String> {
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

    #[pg_test]
    fn option_error_is_22023_with_id() {
        Spi::run("CREATE TABLE t (body text)").unwrap();
        let f = fields("CREATE INDEX t_idx ON t USING bitbm25 (body) WITH (stemmer = 'englsh')");
        assert_eq!(f[0], "22023", "{f:?}");
        assert_eq!(f[1], "invalid value for index option \"stemmer\": \"englsh\"");
        assert!(f[2].contains("en") && f[2].contains("fr"), "detail lists the codes: {f:?}");
        assert!(f[3].ends_with("See bitbm25 error option-invalid."), "{f:?}");
    }

    #[pg_test]
    fn query_syntax_has_caret_and_context() {
        Spi::run("CREATE TABLE t (body text); CREATE INDEX t_idx ON t USING bitbm25 (body); INSERT INTO t VALUES ('apple')").unwrap();
        let f = fields("SELECT * FROM t WHERE body ==> 'apple AND )'");
        assert_eq!(f[0], "42601", "{f:?}");
        assert!(f[4].contains("bitbm25 query text, character"), "{f:?}");
        assert!(f[3].contains("See bitbm25 error"), "{f:?}");
        assert_eq!((f[5].as_str(), f[6].as_str()), ("t", "t_idx"), "the index is named: {f:?}");
        // The caret (the literal's position) is checked through psql in t/013_diag.pl: the
        // caught error's cursor position isn't exposed to Rust.
    }

    #[pg_test]
    fn no_debug_dumps() {
        Spi::run("CREATE TABLE t (body text); INSERT INTO t SELECT 'apple ' || g FROM generate_series(1, 500) g; CREATE INDEX t_idx ON t USING bitbm25 (body)").unwrap();
        let first = crate::testing::manifest_of("t_idx").segments[0].chain.first;
        Spi::run(&format!("SELECT bitbm25.test_corrupt_stamp('t_idx'::regclass, {first})")).unwrap();
        let f = fields("SELECT bitbm25.verify('t_idx'::regclass)");
        assert!(f[0].starts_with("XX"), "{f:?}");
        assert!(!f[2].contains('{'), "no Debug dump in DETAIL: {f:?}");
        assert!(f[3].ends_with("See bitbm25 error index-corrupted."), "{f:?}");
    }

    /// Raises `sqlstate` from Postgres (a PL/pgSQL `RAISE` run through SPI) inside `catching`.
    fn raised_in_catching(sqlstate: &str) -> Result<(), String> {
        crate::diag::catching(|| Spi::run(&format!("DO $$ BEGIN RAISE EXCEPTION 'raised %', '{sqlstate}' USING ERRCODE = '{sqlstate}'; END $$")).unwrap())
    }

    /// `catching` re-raises, once its subtransaction is rolled back, what PL/pgSQL's `WHEN OTHERS`
    /// never catches (`exception_matches_conditions`): a cancel or a statement_timeout, 57014 ...
    /// (D3 review round 2, m1)
    #[pg_test(error = "raised 57014")]
    fn catching_reraises_a_cancel() {
        let _ = raised_in_catching("57014");
    }

    /// ... and an assertion failure, P0004.
    #[pg_test(error = "raised P0004")]
    fn catching_reraises_an_assertion_failure() {
        let _ = raised_in_catching("P0004");
    }

    /// Any other error it catches, as `WHEN OTHERS` does (`lock_timeout`'s 55P03 among them), and
    /// the statement goes on.
    #[pg_test]
    fn catching_catches_other_errors() {
        assert_eq!(raised_in_catching("P0001"), Err("raised P0001".to_string()));
        assert_eq!(raised_in_catching("55P03"), Err("raised 55P03".to_string()));
        assert_eq!(Spi::get_one::<i32>("SELECT 1"), Ok(Some(1)));
    }
}
