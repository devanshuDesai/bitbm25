//! Tests of the twin oracles across inserter merges (write-path Task 10, I5, I17, I26): two tables
//! given the same statements, `merge_on_insert` on one and off on its twin, answer alike, bit for
//! bit, after every merge; and the oracles can see a merge that went wrong (a negative control: one
//! live row written under an id no row holds, the statistics unchanged).
//!
//! A real transaction rollback can't run in a `#[pg_test]`, whose test is one transaction: the
//! rollback cases are TAP (t/051 (c), t/056).

#[pgrx::pg_schema]
pub(crate) mod tests {
    use pgrx::prelude::*;

    use crate::insert_merge_tests::tests::{counter, flushes};
    use crate::test_helpers::{flush_all, row_ids, twin_bits, twin_tables};
    use crate::testing::{manifest_of, open_named};

    /// A table and its bitbm25 index by name, from the first statement's pattern.
    fn oid(index: &str) -> pg_sys::Oid {
        open_named(index).oid()
    }

    /// `test_twin_rows(a, b, queries, scores)`: 'ok', or the first difference.
    fn twin_rows(a: &str, b: &str, queries: &[&str], scores: bool) -> String {
        let list = queries.iter().map(|q| pgrx::spi::quote_literal(q)).collect::<Vec<_>>().join(",");
        Spi::get_one::<String>(&format!("SELECT bitbm25.test_twin_rows({}, {}, ARRAY[{list}]::text[], {scores})", oid(a).to_u32(), oid(b).to_u32())).unwrap().unwrap()
    }

    // ---- twin_tables checks what it compares ----

    /// `twin_tables` asserts each statement's plan before comparing it: one that scans the table
    /// must use the table's bitbm25 index and scan node; a statement with no scan of the table is
    /// compared as metadata.
    #[pg_test]
    fn twin_tables_checks_each_plan() {
        for t in ["tp_a", "tp_b"] {
            Spi::run(&format!(
                "CREATE TABLE {t} (id int, body text);
                 INSERT INTO {t} SELECT g, 'w' || g % 10 FROM generate_series(1, 200) g;
                 CREATE INDEX {t}_idx ON {t} USING bitbm25 (body) WITH (tokenizer = 'whitespace')"
            ))
            .unwrap();
        }
        let ok = ["SELECT id FROM {t} WHERE body ==> 'w3' ORDER BY id", "SELECT bitbm25.index_info('{t}_idx')->'partition_by'"];
        assert_eq!(twin_tables("tp_a", "tp_b", &ok), Ok(()), "a bitbm25 scan, and metadata");
        // the same rows through a heap scan: equal, and refused for not using the index
        let e = twin_tables("tp_a", "tp_b", &["SELECT id FROM {t} WHERE id % 10 = 3 ORDER BY id"]).unwrap_err();
        assert!(e.contains("not with its bitbm25 index tp_a_idx"), "{e}");
        // a difference is named by its first row
        Spi::run("DELETE FROM tp_b WHERE id = 13").unwrap();
        let e = twin_tables("tp_a", "tp_b", &["SELECT id FROM {t} WHERE body ==> 'w3' ORDER BY id"]).unwrap_err();
        assert!(e.contains("tp_a has 20 rows and tp_b 19") && e.contains("first difference, at row 1"), "{e}");
    }

    // ---- twins across publication ----

    /// The columns and index every twin below has, and the statements a round runs.
    fn table(t: &str, on: bool) {
        Spi::run(&format!(
            "CREATE TABLE {t} (id int, grp int, doc jsonb, body text);
             CREATE INDEX {t}_idx ON {t} USING bitbm25 (body, doc, grp) WITH (positions = true, partition_by = 'grp', target_segment_count = 4, max_mutable_segment_size = 131072, pending_analyzed = false, merge_on_insert = {on})"
        ))
        .unwrap();
    }

    /// One statement on both twins: `rows` rows from `from`, a flush of its own (about 250 bytes a
    /// row, over the 128 KiB threshold), `doc` as `doc_sql` says.
    fn statement(from: i64, rows: i64, doc_sql: &str) {
        for t in ["tw_on", "tw_off"] {
            Spi::run(&format!(
                "INSERT INTO {t} SELECT g, g % 30, {doc_sql}, 'w' || g % 50 || ' w' || g * 7 % 50 || ' ' || repeat('pad' || g % 13 || ' ', 30)
                 FROM generate_series({from}, {from} + {rows} - 1) g"
            ))
            .unwrap();
        }
    }

    const QUERIES: [&str; 6] = ["w1", "w3 AND w21", "w3 OR w9", "\"w1 w7\"", "\"w2 w14\" OR \"w3 w21\"", "w4 AND NOT w28"];

    const SQL: [&str; 7] = [
        "SELECT id FROM {t} WHERE body ==> 'w1' ORDER BY id",
        "SELECT id, grp FROM {t} WHERE body ==> 'w3 OR w9' AND grp = 14 ORDER BY id",
        "SELECT id, grp, doc->'a' FROM {t} WHERE body ==> 'w7' AND (CASE WHEN jsonb_typeof(doc->'a') = 'number' THEN (doc->>'a')::bigint > 500 END) ORDER BY id",
        "SELECT id, doc->'b' FROM {t} WHERE doc->>'b' ==> 'x3' ORDER BY id",
        "SELECT id, doc->'a', doc->'b' FROM {t} WHERE body ==> '\"w1 w7\"' ORDER BY id",
        "SELECT count(*) FROM {t} WHERE body ==> 'w4 AND NOT w28'",
        "SELECT bitbm25.index_info('{t}_idx')->'partition_by'",
    ];

    /// After a statement that flushed: both indexes give every query the same rows and score bits
    /// (each opened by OID), and every typed-filter and covered-output statement the same rows,
    /// each through its own table's index.
    fn same(what: &str) {
        let r = twin_rows("tw_on_idx", "tw_off_idx", &QUERIES, true);
        assert_eq!(r, "ok", "{what}: {r}");
        if let Err(e) = twin_tables("tw_on", "tw_off", &SQL) {
            panic!("{what}: {e}");
        }
    }

    /// `merge_on_insert` on one table and off on its twin, the same statements, phrases (positions),
    /// two jsonb paths added mid-run (two descriptors across the merged segments), `partition_by` on a
    /// covered column, typed filters and covered outputs: after each merging statement, and across
    /// the pending list's ordinal wrap, the twins answer alike with the same score bits.
    #[pg_test]
    fn twins_across_publication() {
        table("tw_on", true);
        table("tw_off", false);
        let merges = || counter("merges");
        let m0 = merges();
        // paths: `a` from the start, `b` mid-run (a second descriptor, then both)
        let rounds: [(&str, &str); 6] = [
            ("round 1", "jsonb_build_object('a', g)"),
            ("round 2", "jsonb_build_object('a', g)"),
            ("round 3, with b", "jsonb_build_object('a', g, 'b', 'x' || g % 7)"),
            ("round 4", "jsonb_build_object('a', g, 'b', 'x' || g % 7)"),
            ("round 5", "jsonb_build_object('a', g, 'b', 'x' || g % 7)"),
            ("round 6", "jsonb_build_object('a', g, 'b', 'x' || g % 7)"),
        ];
        let mut from = 1;
        for (what, doc) in rounds {
            let f = flushes();
            statement(from, 700, doc);
            from += 700;
            assert!(flushes() > f, "{what}: the statements flushed");
            same(what);
        }
        assert!(merges() > m0, "the merging twin merged: {} merges", merges() - m0);
        let (on, off) = (manifest_of("tw_on_idx").segments.len(), manifest_of("tw_off_idx").segments.len());
        assert!(on < off, "the merging twin holds fewer segments: {on} against {off}");
        // across the ordinal wrap: the pending lists, empty and used, renumbered to 2^32 - 3
        for t in ["tw_on_idx", "tw_off_idx"] {
            flush_all(t);
            Spi::run(&format!("SELECT bitbm25.test_set_pending_ordinal('{t}'::regclass, {})", u32::MAX - 2)).unwrap();
        }
        let (mut last, mut wrapped) = (u32::MAX - 2, false);
        let m1 = merges();
        for round in 0..3 {
            statement(from, 700, "jsonb_build_object('a', g, 'b', 'x' || g % 7)");
            from += 700;
            let tail = crate::testing::meta_of("tw_on_idx").pending.tail.ordinal;
            wrapped |= tail < last;
            last = tail;
            same(&format!("wrap, round {round}"));
        }
        assert!(wrapped, "the list's ordinals crossed 2^32 during the rounds (last tail {last})");
        assert!(merges() > m1, "and the merging twin went on merging across it");
    }

    // ---- the negative control ----

    /// The twin oracles can see a bad merge: with `bitbm25.test_merge_relabel_tid = '<from>=<to>'` the
    /// next merge writes live row `<from>` under `<to>`, a TID no row holds, the statistics unchanged.
    /// `<from>` is the lowest-ranked of more than 10,000 rows a query matches: past the 10,000 hits
    /// `test_twin_bits` compares, so it is blind to it, and `test_twin_rows` (scores or not) and
    /// `twin_tables` (which projects each row's `ctid`) both report a difference naming `<from>`,
    /// the missing original row, not `stats-differ`. A control: it must fail the oracle.
    #[pg_test]
    fn merge_twins_detect_relabelled_row() {
        for t in ["rl_on", "rl_off"] {
            Spi::run(&format!("CREATE TABLE {t} (id int, body text); CREATE INDEX {t}_idx ON {t} USING bitbm25 (body) WITH (tokenizer = 'whitespace', max_mutable_segment_size = 67108864)")).unwrap();
        }
        // four segments of 3,000 'common' rows, then one row last: the longest document, so the
        // lowest score for 'common' and the highest ctid
        for s in 0..4 {
            for t in ["rl_on", "rl_off"] {
                Spi::run(&format!("INSERT INTO {t} SELECT {} + g, 'common w' || g % 100 FROM generate_series(1, 3000) g", s * 3000)).unwrap();
                flush_all(&format!("{t}_idx"));
            }
        }
        for t in ["rl_on", "rl_off"] {
            Spi::run(&format!("INSERT INTO {t} VALUES (99999, 'common ' || repeat('pad ', 400))")).unwrap();
            flush_all(&format!("{t}_idx"));
        }
        let from = row_ids("rl_off", "id = 99999")[0];
        assert_eq!(row_ids("rl_on", "id = 99999")[0], from, "the twins' heaps are alike");
        let to = from + 1;
        let tid = |id: u64| {
            let t = crate::ids::unpack(id);
            let (b, o) = pgrx::itemptr::item_pointer_get_both(t);
            format!("({b},{o})")
        };
        // before: more than 10,000 matches, `from` ranked past the 10,000th in the full ordering
        // of the uncorrupted twin (no cap), and the twins alike by every oracle
        let ranked = Spi::get_one::<i64>(&format!(
            "WITH s AS MATERIALIZED (SELECT ctid, bitbm25.score(ctid) AS sc FROM rl_off WHERE body ==> 'common')
             SELECT (SELECT count(*) FROM s WHERE sc > (SELECT sc FROM s WHERE ctid = '{}'::tid)) + 1",
            tid(from)
        ))
        .unwrap()
        .unwrap();
        let matches = Spi::get_one::<i64>("SELECT count(*) FROM rl_off WHERE body ==> 'common'").unwrap().unwrap();
        assert!(matches > 10_000 && ranked > 10_000, "{matches} matches, {from} ranked {ranked}");
        let sql = ["SELECT id, ctid FROM {t} WHERE body ==> 'common' ORDER BY id"];
        assert_eq!(twin_bits("rl_on_idx", "rl_off_idx", &["common"]), "ok");
        assert_eq!(twin_rows("rl_on_idx", "rl_off_idx", &["common"], true), "ok");
        assert_eq!(twin_rows("rl_on_idx", "rl_off_idx", &["common"], false), "ok");
        assert_eq!(twin_tables("rl_on", "rl_off", &sql), Ok(()));
        // the merge, relabelling `from` as `to`
        let chains_before: Vec<u64> = manifest_of("rl_on_idx").segments.iter().map(|e| e.chain.chain_id).collect();
        let holder = *chains_before.iter().max().expect("segments");
        Spi::run("ALTER INDEX rl_on_idx SET (merge_on_insert = true)").unwrap();
        Spi::run(&format!("SET bitbm25.test_merge_relabel_tid = '{from}={to}'")).unwrap();
        crate::insert_merge::attempt(&open_named("rl_on_idx"));
        Spi::run("RESET bitbm25.test_merge_relabel_tid").unwrap();
        let r = crate::insert_merge::last();
        assert_eq!(r.outcome, "merged", "{r:?}");
        let inputs: Vec<u64> = r.inputs.split(',').map(|c| c.parse().unwrap()).collect();
        assert!(inputs.contains(&holder), "`<from>` lies in the newest segment, chain {holder}, which the merge selected: {inputs:?}");
        // the capped oracle is blind to it; both new ones name the row
        assert_eq!(twin_bits("rl_on_idx", "rl_off_idx", &["common"]), "ok", "past the 10,000th hit: the capped oracle can't see it");
        for scores in [true, false] {
            let d = twin_rows("rl_on_idx", "rl_off_idx", &["common"], scores);
            assert!(d != "ok" && !d.starts_with("stats-differ") && d.contains(&from.to_string()), "scores {scores}: {d}");
        }
        let e = twin_tables("rl_on", "rl_off", &sql).unwrap_err();
        assert!(e.contains(&tid(from)), "{e}");
    }
}
