//! Tests of write-path Task 10's choice of what an inserter merges (Step 1's `insert_merge_*`
//! names): what answers stay as a merge-off index's give, bit for bit, while it merges, the
//! equality contract after VACUUM, the insert cap, the target, and a run whose cache file is gone.
//! Each drives a flushing statement or `insert_merge::attempt` on a fixture it has just read.

#[pgrx::pg_schema]
pub(crate) mod tests {
    use std::collections::{BTreeSet, HashSet};

    use pgrx::prelude::*;

    use crate::insert_merge_tests::tests::{counter, flushes, insert, merges, seg_files, table, SMALL};
    use crate::test_helpers::{bulk_delete, cleanup, flush_all, row_ids, twin_bits};
    use crate::testing::{manifest_of, open_named};

    /// `rows` rows from seed `from`, each of 50,000 bytes after the words `common` and `w<k>`: at
    /// `SMALL`'s 128 KiB threshold three of them make one flush and leave the pending list empty.
    fn big(t: &str, from: i64, rows: i64) {
        Spi::run(&format!("INSERT INTO {t} (body) SELECT 'common w' || (i % 7) || ' ' || bitbm25.test_entropy_text(i, 50000) FROM generate_series({from}, {from} + {rows} - 1) i")).unwrap();
    }

    /// The index's manifest as `test_manifest` lists it: chain id, rows, excluded rows, bytes.
    fn listed(index: &str) -> Vec<(i64, i64, i64, i64)> {
        Spi::connect(|c| {
            c.select(&format!("SELECT chain_id, rows, excluded, bytes FROM bitbm25.test_manifest('{index}'::regclass)"), None, &[])
                .unwrap()
                .map(|r| (r.get::<i64>(1).unwrap().unwrap(), r.get::<i64>(2).unwrap().unwrap(), r.get::<i64>(3).unwrap().unwrap(), r.get::<i64>(4).unwrap().unwrap()))
                .collect()
        })
    }

    fn segment_count(index: &str) -> i64 {
        Spi::get_one::<i64>(&format!("SELECT bitbm25.segment_count('{index}'::regclass)")).unwrap().unwrap()
    }

    // ---- what answers stay as a merge-off index's give ----

    const Q: [&str; 5] = ["common", "common AND w3", "w1 OR w5", "zz3", "zy2 OR common"];

    /// §4.3: the first of two indexes on a table merges (`merge_on_insert`), the second doesn't. The
    /// table's first segment holds 16,000 rows of another vocabulary, 4,800 of them deleted and
    /// excluded in both, so an inserter that merged it, or merged a run holding it, would change
    /// the statistics (deleted rows count until VACUUM rewrites their segment) and the scores. Over
    /// flushing statements the merging index merges around that segment and leaves it, with its
    /// exclusion and `left_excluded` counting it, and `twin_bits` reports the two indexes equal
    /// after every statement, and after a `DO` block whose INSERT flushed, merged and then raised.
    /// The first statement makes one flush, so the segment's rewrite is all that could merge.
    #[pg_test]
    fn insert_merge_scores_bit_equal() {
        Spi::run(
            "CREATE TABLE be (id serial, body text);
             CREATE INDEX be_on ON be USING bitbm25 (body) WITH (max_mutable_segment_size = 67108864, merge_on_insert = true);
             CREATE INDEX be_off ON be USING bitbm25 (body) WITH (max_mutable_segment_size = 67108864)",
        )
        .unwrap();
        // 16,000 rows stay under the pending list's 16,384-row bound: one flush_all, one segment
        Spi::run("INSERT INTO be (body) SELECT 'zz' || (i % 50) || ' zy' || (i % 7) FROM generate_series(1, 16000) i").unwrap();
        for index in ["be_on", "be_off"] {
            flush_all(index);
        }
        let dead: HashSet<u64> = row_ids("be", "id % 10 < 3").into_iter().collect();
        assert_eq!(dead.len(), 4800);
        Spi::run("DELETE FROM be WHERE id % 10 < 3").unwrap();
        for index in ["be_on", "be_off"] {
            bulk_delete(index, &dead);
        }
        Spi::run("ALTER INDEX be_on SET (max_mutable_segment_size = 131072); ALTER INDEX be_off SET (max_mutable_segment_size = 131072)").unwrap();
        let s0 = manifest_of("be_on").segments[0].clone();
        assert_eq!((s0.rows, s0.excluded, s0.exclusion.is_some()), (16_000, 4_800, true), "the excluded segment");
        assert_eq!(twin_bits("be_on", "be_off", &Q), "ok", "before any statement");

        // one flush: the segment's rewrite is the only run there is
        let (m0, f0, left) = (merges(), flushes(), counter("left_excluded"));
        big("be", 100_000, 3);
        assert_eq!(flushes() - f0, 2, "one flush in each index");
        let m = merges();
        assert_eq!((m.attempts - m0.attempts, m.merges - m0.merges), (1, 0), "an attempt, and nothing to merge: {m:?} {:?}", crate::insert_merge::last());
        assert!(counter("left_excluded") > left, "the segment's rewrite was left Excluded");
        let on = manifest_of("be_on").segments;
        assert_eq!((on.len(), on[0].chain.chain_id, on[0].excluded), (2, s0.chain.chain_id, 4_800), "the segment is as it was");
        assert_eq!(twin_bits("be_on", "be_off", &Q), "ok", "after one flush");
        assert!(Spi::get_one::<i64>("SELECT count(*) FROM be WHERE body ==> 'common'").unwrap().unwrap() > 0, "the queries find rows");

        // two flushes' segments: the newest run merges, the excluded segment before it stays
        let (m0, left) = (merges(), counter("left_excluded"));
        big("be", 200_000, 3);
        let m = merges();
        assert_eq!((m.attempts - m0.attempts, m.merges - m0.merges), (1, 1), "{m:?} {:?}", crate::insert_merge::last());
        assert!(counter("left_excluded") > left, "and the segment was left again");
        let on = manifest_of("be_on").segments;
        assert_eq!((on.len(), manifest_of("be_off").segments.len(), on[0].chain.chain_id, on[0].excluded), (2, 3, s0.chain.chain_id, 4_800));
        assert_eq!(twin_bits("be_on", "be_off", &Q), "ok", "after a merge");

        // a block whose INSERT flushes twice, merges, and then raises: the merge stays published,
        // the rows are rolled back, and the indexes (which both hold the rolled-back rows) are alike
        let (m0, segments) = (merges(), manifest_of("be_on").segments.len());
        Spi::run("DO $$ BEGIN INSERT INTO be (body) SELECT 'common w' || (i % 7) || ' ' || bitbm25.test_entropy_text(i, 50000) FROM generate_series(300000, 300005) i; RAISE EXCEPTION 'after the merge'; EXCEPTION WHEN OTHERS THEN NULL; END $$").unwrap();
        let m = merges();
        assert_eq!((m.attempts - m0.attempts, m.merges - m0.merges), (1, 1), "the INSERT merged before the block raised: {m:?} {:?}", crate::insert_merge::last());
        let on = manifest_of("be_on").segments;
        assert!(on.len() < segments + 2, "two flushes' segments, one merge: {} segments after {segments}", on.len());
        assert_eq!((on[0].chain.chain_id, on[0].excluded), (s0.chain.chain_id, 4_800), "the excluded segment survived every statement");
        assert_eq!(Spi::get_one::<i64>("SELECT count(*) FROM be WHERE body ==> 'common'").unwrap().unwrap(), 6, "the block's rows are gone, the two statements' stay");
        assert_eq!(twin_bits("be_on", "be_off", &Q), "ok", "after the block");
        Spi::run("SELECT bitbm25.verify('be_on'::regclass); SELECT bitbm25.verify('be_off'::regclass)").unwrap();
    }

    /// §4.3's equality contract (C1): merge on and merge off give the same scores with the same
    /// manifest and exclusions, and stop doing so once VACUUM's cleanup rewrites a segment the other
    /// holds as a part of a bigger one. Two tables of the same statements: two 100-row segments
    /// that the first merges (the second keeps both); 30 rows of the first segment deleted and
    /// excluded in both (30% of the second's segment, past `dead_percent_threshold`, 15% of the
    /// merged one); `twin_bits` still reports them equal. After `cleanup` on both the second has
    /// rewritten its segment and dropped those rows from its statistics, the first has not, so
    /// `twin_bits` reports a difference, and each index still matches the heap-based `test_check`.
    #[pg_test]
    fn equality_contract_after_vacuum() {
        const Q: [&str; 3] = ["common", "w1", "common AND w2"];
        for (t, on) in [("eq_on", "true"), ("eq_off", "false")] {
            Spi::run(&format!("CREATE TABLE {t} (id serial, body text); CREATE INDEX {t}_idx ON {t} USING bitbm25 (body) WITH (max_mutable_segment_size = 67108864, merge_on_insert = {on}, dead_percent_threshold = 0.2)")).unwrap();
            // rows 1 to 30 are long documents, the other seventy of the first segment short ones
            for s in 0..2 {
                Spi::run(&format!("INSERT INTO {t} (body) SELECT 'common w' || (i % 5) || CASE WHEN i <= 30 THEN repeat(' pad' || (i % 3), 40) ELSE '' END FROM generate_series({}, {}) i", 1 + 100 * s, 100 + 100 * s)).unwrap();
                flush_all(&format!("{t}_idx"));
            }
        }
        assert_eq!((segment_count("eq_on_idx"), segment_count("eq_off_idx")), (2, 2));
        crate::insert_merge::attempt(&open_named("eq_on_idx"));
        let r = crate::insert_merge::last();
        assert_eq!(r.outcome, "merged", "{r:?}");
        assert_eq!((listed("eq_on_idx").len(), listed("eq_off_idx").len()), (1, 2), "the first merged its two segments");
        for t in ["eq_on", "eq_off"] {
            let dead: HashSet<u64> = row_ids(t, "id <= 30").into_iter().collect();
            Spi::run(&format!("DELETE FROM {t} WHERE id <= 30")).unwrap();
            bulk_delete(&format!("{t}_idx"), &dead);
        }
        let rows = |index: &str| listed(index).iter().map(|s| (s.1, s.2)).collect::<Vec<_>>();
        assert_eq!((rows("eq_on_idx"), rows("eq_off_idx")), (vec![(200, 30)], vec![(100, 30), (100, 0)]), "the same 30 rows excluded");
        assert_eq!(twin_bits("eq_on_idx", "eq_off_idx", &Q), "ok", "same manifest rows and exclusions, equal scores");
        cleanup("eq_on_idx");
        cleanup("eq_off_idx");
        // the second index's segment, 30% dead, was rewritten (dropping the rows from its
        // statistics); the first's, 15% dead, was not
        assert_eq!((rows("eq_on_idx"), rows("eq_off_idx")), (vec![(200, 30)], vec![(170, 0)]), "only the second rewrote");
        let d = twin_bits("eq_on_idx", "eq_off_idx", &Q);
        assert!(d != "ok" && d.contains("differs"), "the indexes' statistics differ now, so their scores do: {d}");
        for (t, index) in [("eq_on", "eq_on_idx"), ("eq_off", "eq_off_idx")] {
            for q in Q {
                let c = Spi::get_one::<String>(&format!("SELECT bitbm25.test_check('{index}'::regclass, '{q}')")).unwrap().unwrap();
                assert_eq!(c, "ok", "{t} against its heap, {q}");
            }
        }
    }

    // ---- what a run may hold ----

    /// §4.3: a segment past the insert cap (4 x `max_mutable_segment_size`, 512 KiB here) in the
    /// tail group of `merge_plan` is a run of its own and never an input: a 2 MB segment of 40
    /// rows lies before the flushes of one statement, the merge takes the newest of those (counted
    /// `left_over_cap`), the big segment is the same chain, pages and bytes after, and the output
    /// itself is within the cap.
    #[pg_test]
    fn insert_merge_respects_cap() {
        table("rc", "max_mutable_segment_size = 67108864");
        Spi::run("INSERT INTO rc (body) SELECT 'common ' || bitbm25.test_entropy_text(i, 50000) FROM generate_series(1, 40) i").unwrap();
        flush_all("rc_idx");
        let big = manifest_of("rc_idx").segments[0].clone();
        Spi::run("ALTER INDEX rc_idx SET (max_mutable_segment_size = 131072, merge_on_insert = true)").unwrap();
        let cap = crate::merge::insert_cap(131_072, None);
        assert!(big.chain.bytes > cap, "a segment of {} bytes lies past the cap of {cap}", big.chain.bytes);
        let (before, left, f) = (merges(), counter("left_over_cap"), flushes());
        insert("rc", 1_000, 2_000, 200);
        assert!(flushes() - f >= 2, "the statement made several flushes");
        let (after, r) = (merges(), crate::insert_merge::last());
        assert_eq!((after.attempts - before.attempts, after.merges - before.merges), (1, 1), "{after:?} {r:?}");
        assert!(counter("left_over_cap") > left, "the big segment was counted left over the cap: {r:?}");
        let inputs: Vec<i64> = r.inputs.split(',').map(|s| s.parse().unwrap()).collect();
        assert!(inputs.len() >= 2 && !inputs.contains(&(big.chain.chain_id as i64)), "the big segment is no input: {r:?}");
        assert!((r.output_bytes as u64) <= cap, "the output of {} bytes is within the cap {cap}", r.output_bytes);
        let now = manifest_of("rc_idx").segments;
        assert_eq!((now[0].chain.chain_id, now[0].chain.bytes, now[0].pages.pages().collect::<Vec<_>>()), (big.chain.chain_id, big.chain.bytes, big.pages.pages().collect::<Vec<_>>()), "the big segment is untouched");
    }

    /// I4/I12: ten flushed segments (50 rows each) of an index with `target_segment_count = 8`: the
    /// run is all ten, and the merge takes only its newest three members (ten, less three, plus the
    /// output, is eight): the record's inputs are exactly the three newest chain ids in
    /// `test_manifest`'s order, the output holds their rows, the seven older are unchanged, and
    /// `segment_count` is 8 after.
    #[pg_test]
    fn insert_merge_respects_target() {
        table("rt", "max_mutable_segment_size = 67108864, target_segment_count = 8");
        for s in 0..10 {
            insert("rt", s * 50, 50, 256);
            flush_all("rt_idx");
        }
        let before = listed("rt_idx");
        assert_eq!((before.len(), segment_count("rt_idx")), (10, 10));
        crate::insert_merge::attempt(&open_named("rt_idx"));
        let r = crate::insert_merge::last();
        let newest: Vec<String> = before[7..].iter().map(|s| s.0.to_string()).collect();
        assert_eq!((r.outcome, r.inputs.as_str()), ("merged", newest.join(",").as_str()), "the newest three, not the run's ten: {r:?}");
        let after = listed("rt_idx");
        assert_eq!((after.len(), segment_count("rt_idx")), (8, 8), "the target holds");
        assert_eq!(after[..7], before[..7], "the seven older are as they were");
        let rows: i64 = before[7..].iter().map(|s| s.1).sum();
        assert_eq!((after[7].1, after[7].2, after[7].3), (rows, 0, r.output_bytes), "one output of the three's rows");
    }

    // ---- a run whose cache file is gone ----

    /// I8: of two runs, the newest has an input whose cache file is gone (removed, and this
    /// backend's slots dropped, so no mapping serves it); a flushing statement counts it
    /// `left_not_cached`, probes it, and merges the older run, and the cache files it adds are
    /// exactly the statement's flushes' and the output's: nothing rebuilds the missing file. Four
    /// segments of 27 kB under a 64 kB cap make two runs of two, and the statement's own flushes
    /// are over the cap (singletons that are no candidates). The file gone is the run's first
    /// member's, so the run fails at its first look and costs the attempt's examination budget
    /// (twice the cap) nothing: a run costs twice its bytes (its checksums and the engine's
    /// reading), so a member examined first would leave too little for the older run (the first
    /// version of this test saw `deferred_planning`, limit 'examined', for that reason).
    #[pg_test]
    fn not_cached_tries_next() {
        // a segment's bytes a row under this index, to size the rest (as `missing_files_progress`)
        table("ncc", SMALL);
        insert("ncc", 0, 300, 64);
        flush_all("ncc_idx");
        let per_row = manifest_of("ncc_idx").segments[0].chain.bytes as f64 / 300.0;
        let rows = (27_000.0 / per_row) as i64;
        table("nc", SMALL);
        for s in 0..4 {
            insert("nc", 1_000_000 + s * 10_000, rows, 64);
            flush_all("nc_idx");
        }
        let ids: Vec<u64> = manifest_of("nc_idx").segments.iter().map(|e| e.chain.chain_id).collect();
        let cap = 64u64 << 10;
        for e in &manifest_of("nc_idx").segments {
            assert!(e.chain.bytes > cap / 3 && e.chain.bytes <= cap / 2, "a segment of {} bytes is half a pair of a {cap} byte cap", e.chain.bytes);
        }
        Spi::run("ALTER INDEX nc_idx SET (max_merged_segment_size = 64, merge_on_insert = true)").unwrap();
        // the newest run is the last two; its first member loses its file
        Spi::run(&format!("SELECT bitbm25.test_remove_cache_file('nc_idx'::regclass, {})", ids[2])).unwrap();
        Spi::run("SELECT bitbm25.test_forget_slots('nc_idx'::regclass)").unwrap();
        assert!(!seg_files("nc_idx").iter().any(|n| n.starts_with(&format!("{}-", ids[2]))), "the file is gone");
        let (files, known) = (seg_files("nc_idx"), manifest_of("nc_idx").segments.iter().map(|e| e.chain.chain_id).collect::<BTreeSet<u64>>());
        let (before, left, f) = (merges(), counter("left_not_cached"), flushes());
        insert("nc", 5_000_000, 2_000, 200);
        assert!(flushes() > f, "the statement flushed");
        let (after, r) = (merges(), crate::insert_merge::last());
        assert_eq!((after.attempts - before.attempts, after.merges - before.merges), (1, 1), "{after:?} {r:?}");
        assert!(counter("left_not_cached") > left, "the newest run was counted not cached");
        assert!(r.probed.split(',').any(|id| id == ids[2].to_string()), "its missing file was probed: {r:?}");
        assert_eq!(r.inputs, format!("{},{}", ids[0], ids[1]), "the older run merged: {r:?}");
        // the files added: each new chain id's (the statement's flushes and the output), no others
        let new: BTreeSet<u64> = manifest_of("nc_idx").segments.iter().map(|e| e.chain.chain_id).filter(|id| !known.contains(id)).collect();
        let now = seg_files("nc_idx");
        let added: BTreeSet<u64> = now.difference(&files).map(|n| n.split('-').next().unwrap().parse().unwrap()).collect();
        assert!(new.len() >= 2 && added == new, "the files added are the new segments' ({new:?}): {added:?}");
        assert!(!now.iter().any(|n| n.starts_with(&format!("{}-", ids[2]))), "the missing file was not rebuilt");
    }
}
