//! Tests of write-path Task 10's ERRORs (findings 7 and 9 of the revision 13 re-check): each
//! boundary one can fall on, and each phase of an attempt. Each drives `bitbm25.test_insert_merge`
//! (`insert_merge::attempt`) on a fixture it has just read, in a `DO` block with an `EXCEPTION`
//! clause, so the ERROR unwinds as a statement's does: through `errfinish`, which resets the
//! hold-off count the attempt raised (a catch in Rust would leave it raised).

#[pgrx::pg_schema]
pub(crate) mod tests {
    use std::collections::BTreeSet;

    use pgrx::prelude::*;

    use crate::insert_merge::{Counters, Record};
    use crate::insert_merge_claims_tests::tests::{effective_free, pages_of, traced, Hold};
    use crate::insert_merge_tests::tests::{all_in_flight, chain_ids, flushes, insert, merges, seg_files, table, SMALL};
    use crate::page::CAPACITY;
    use crate::test_helpers::flush_all;
    use crate::testing::{manifest_of, meta_of};

    // ---- each boundary an ERROR can fall on ----

    /// Everything an ending left that `errors_at_each_boundary` reads.
    struct Left {
        err: Option<String>,
        r: Record,
        delta: [i64; 4],
        files_added: BTreeSet<String>,
        new_owners: Vec<(i64, String)>,
        ids_before: String,
        ids_after: String,
        generation: (u64, u64),
    }

    fn counter_delta(a: &Counters, b: &Counters) -> [i64; 4] {
        [b.attempts as i64 - a.attempts as i64, b.merges as i64 - a.merges as i64, b.errored as i64 - a.errored as i64, b.release_deferred as i64 - a.release_deferred as i64]
    }

    /// `test_insert_merge` on `index` in a `DO` block with an `EXCEPTION` clause: the ERROR it
    /// raised, if any, as the block caught it (through the statement's own error path: a block
    /// caught in Rust would skip `errfinish`, which resets the attempt's hold-off count).
    fn caught(index: &str) -> Option<String> {
        Spi::run("SELECT set_config('t10.err', '', false)").unwrap();
        Spi::run(&format!("DO $$ BEGIN PERFORM bitbm25.test_insert_merge('{index}'::regclass); EXCEPTION WHEN OTHERS THEN PERFORM set_config('t10.err', SQLERRM, false); END $$")).unwrap();
        Spi::get_one::<String>("SELECT current_setting('t10.err')").unwrap().filter(|e| !e.is_empty())
    }

    /// An attempt on `index` with `test_error_at = point`, caught.
    fn failing(index: &str, point: &str) -> Left {
        let (files, owners, ids, was, g0) = (seg_files(index), all_in_flight(index), chain_ids(index), crate::insert_merge::counters(), meta_of(index).generation);
        Spi::run(&format!("SET bitbm25.test_error_at = '{point}'")).unwrap();
        let err = caught(index);
        Spi::run("RESET bitbm25.test_error_at").unwrap();
        let now = crate::insert_merge::counters();
        let m = merges();
        assert_eq!(m.attempts, m.merges + m.no_run + m.deferred_planning + m.skipped_busy + m.output_over_cap + m.interrupted + m.publish_busy + m.refused + m.errored, "attempts are the sum of the nine outcomes: {m:?}");
        Left {
            err,
            r: crate::insert_merge::last(),
            delta: counter_delta(&was, &now),
            files_added: seg_files(index).difference(&files).cloned().collect(),
            new_owners: all_in_flight(index).into_iter().filter(|o| !owners.contains(o)).collect(),
            ids_before: ids,
            ids_after: chain_ids(index),
            generation: (g0, meta_of(index).generation),
        }
    }

    /// An ERROR at `point` before the swap: counted `errored`, the output's file gone, the merge
    /// unpublished, and the claim's pages still in flight under the aborted subtransaction's owner
    /// (a swap or `ReclaimInFlight` frees them once it is known dead), counted `release_deferred`.
    /// `with_manifest`: the point is inside the swap, whose own claim for its new manifest chain's
    /// pages is in the same record.
    fn before_swap(what: &str, l: &Left, with_manifest: bool) {
        assert!(l.err.as_ref().is_some_and(|e| e.contains("test_error_at")), "{what}: {:?}", l.err);
        assert_eq!(l.delta, [1, 0, 1, 1], "{what}: attempts, merges, errored, release_deferred");
        assert_eq!(l.r.outcome, "errored", "{what}: {:?}", l.r);
        assert!(!l.r.claimed_pages.is_empty() && l.r.chain_ids_taken == 1, "{what}: {:?}", l.r);
        assert_eq!(l.files_added, BTreeSet::new(), "{what}: no output cache file");
        assert_eq!(l.new_owners.len(), 1, "{what}: one new claim in flight: {:?}", l.new_owners);
        if with_manifest {
            let (owned, claimed) = (pages_of(&l.new_owners[0].1), pages_of(&l.r.claimed_pages));
            assert!(claimed.iter().all(|p| owned.contains(p)) && owned.len() > claimed.len(), "{what}: the merge's claim and the swap's own are under the aborted subtransaction: {owned:?} for {claimed:?}");
        } else {
            assert_eq!(l.new_owners[0].1, l.r.claimed_pages, "{what}: the claims taken are listed under the aborted subtransaction");
        }
        assert_eq!((l.ids_after.as_str(), l.generation.1), (l.ids_before.as_str(), l.generation.0), "{what}: unpublished");
    }

    /// I2, I13: an ERROR at each point of the merge, each in an internal subtransaction as a `DO`
    /// block with `EXCEPTION` runs one. Before the swap (`after-claim` for a one-hold and a
    /// two-hold output, `finish`, `installed`, `before-meta`): `errored` 1, no output cache file,
    /// the claims listed in flight under the aborted subtransaction. `after-meta` (after
    /// `on_commit`): the merge is published, its output file present, its pages live, nothing in
    /// flight, `merges` 1 and `errored` 0. `refusal`, by `test_merge_run` with stale exclusions: the
    /// refused swap publishes (generation + 1) with the claims' pages free, no output file,
    /// `refused` 1 and `errored` 0. After each, `attempts` is the sum of the nine outcomes.
    #[pg_test]
    fn errors_at_each_boundary() {
        for point in ["after-claim", "finish", "installed", "before-meta"] {
            let t = format!("eb_{}", point.replace('-', "_"));
            crate::insert_merge_tests::tests::segments(&t, 3);
            before_swap(point, &failing(&format!("{t}_idx"), point), point == "before-meta");
        }
        // a two-hold output: its second hold done before the point
        table("eb_two", "max_mutable_segment_size = 1048576");
        for s in 0..2 {
            insert("eb_two", s * 6_000, 6_000, 64);
            flush_all("eb_two_idx");
        }
        assert!(effective_free("eb_two_idx").len() < 64);
        let l = failing("eb_two_idx", "after-claim");
        before_swap("after-claim, two holds", &l, false);
        assert!(l.r.output_bytes > 64 * CAPACITY as i64 && l.r.holds == 2, "{:?}", l.r);

        // after-meta: published, then the ERROR
        crate::insert_merge_tests::tests::segments("eb_am", 3);
        let before_segments = manifest_of("eb_am_idx").segments.len();
        let l = failing("eb_am_idx", "after-meta");
        assert!(l.err.as_ref().is_some_and(|e| e.contains("test_error_at")), "{:?}", l.err);
        assert_eq!(l.delta, [1, 1, 0, 0], "{:?}", l.r);
        assert_eq!(l.r.outcome, "merged");
        let m = manifest_of("eb_am_idx");
        assert_eq!((before_segments, m.segments.len()), (3, 1), "the merge is published");
        assert_eq!(l.files_added.len(), 1, "the output's cache file is present: {:?}", l.files_added);
        assert_eq!(l.new_owners, vec![], "nothing in flight");
        let live: Vec<u32> = m.segments[0].pages.pages().collect();
        assert!(pages_of(&l.r.claimed_pages).iter().all(|p| live.contains(p)), "the claim's pages are live");

        // refusal: the adapter, whose inputs name exclusions that aren't theirs
        crate::insert_merge_tests::tests::segments("eb_rf", 3);
        let index = "eb_rf_idx";
        let (ids, g0, files, segs) = (chain_ids(index), meta_of(index).generation, seg_files(index), manifest_of(index).segments.iter().map(|e| e.chain.chain_id).collect::<Vec<u64>>());
        let was = crate::insert_merge::counters();
        Spi::run("SET bitbm25.test_error_at = 'refusal'; SELECT set_config('t10.err', '', false)").unwrap();
        Spi::run(&format!("DO $$ BEGIN PERFORM * FROM bitbm25.test_merge_run('{index}'::regclass, {ids}, true, 1::int8 << 40, 1::int8 << 30); EXCEPTION WHEN OTHERS THEN PERFORM set_config('t10.err', SQLERRM, false); END $$")).unwrap();
        Spi::run("RESET bitbm25.test_error_at").unwrap();
        assert!(Spi::get_one::<String>("SELECT current_setting('t10.err')").unwrap().unwrap().contains("refusal"), "the ERROR was the refusal point's");
        let now = crate::insert_merge::counters();
        let (r, m) = (crate::insert_merge::last(), merges());
        assert_eq!((now.attempts - was.attempts, now.refused - was.refused, now.errored - was.errored, now.merges - was.merges), (1, 1, 0, 0), "{r:?}");
        assert_eq!(r.outcome, "refused");
        assert_eq!(m.attempts, m.merges + m.no_run + m.deferred_planning + m.skipped_busy + m.output_over_cap + m.interrupted + m.publish_busy + m.refused + m.errored);
        assert_eq!(meta_of(index).generation, g0 + 1, "the refused swap publishes");
        assert_eq!(manifest_of(index).segments.iter().map(|e| e.chain.chain_id).collect::<Vec<u64>>(), segs, "the segments are the same");
        assert_eq!(seg_files(index), files, "no output cache file");
        assert!(!r.claimed_pages.is_empty());
        let free = pages_of(&Spi::get_one::<String>(&format!("SELECT bitbm25.test_free_pages('{index}'::regclass)")).unwrap().unwrap());
        assert!(pages_of(&r.claimed_pages).iter().all(|p| free.contains(p)), "the claims' pages are free");
        assert_eq!(all_in_flight(index).iter().map(|(_, p)| p.clone()).collect::<String>(), "", "none in flight");
    }

    // ---- attempts that end in an ERROR, by phase ----

    /// A statement that flushes `table`'s indexes, as a `DO` block with `EXCEPTION` runs it.
    fn failing_statement(table: &str) {
        Spi::run(&format!("DO $$ BEGIN INSERT INTO {table} (body) SELECT bitbm25.test_entropy_text(i, 200) FROM generate_series(1, 2000) i; EXCEPTION WHEN OTHERS THEN NULL; END $$")).unwrap();
    }

    /// RC-I8, I6, finding 9: an ERROR in each phase of an attempt, counted as it is.
    /// - At cleanup's entry (`test_error_in_cleanup`, right after `arm`), in a flushing statement:
    ///   `attempts` 1, `errored` 1, nothing deferred, the statement's rows rolled back; after an
    ///   earlier index's merge in the same statement, that merge is counted too.
    /// - Between a two-hold claim's holds (`between-holds`), the first hold seeded with exactly 10
    ///   free one-page runs (seen in `test_claim_holds()`): `errored` 1, `release_deferred` 1,
    ///   the chain id taken; over an empty free list (the first hold records nothing): `errored` 1,
    ///   `release_deferred` 0, the chain id still taken (the admitted hold took it, I5).
    /// - After the swap (`after-meta`): merged, not errored, and planning's counts added once.
    #[pg_test]
    fn attempt_errors_by_phase() {
        // cleanup's entry
        table("ae", &format!("{SMALL}, merge_on_insert = true"));
        let (rows, f, was) = (Spi::get_one::<i64>("SELECT count(*) FROM ae").unwrap().unwrap(), flushes(), crate::insert_merge::counters());
        Spi::run("SET bitbm25.test_error_in_cleanup = 'ae_idx'").unwrap();
        failing_statement("ae");
        Spi::run("RESET bitbm25.test_error_in_cleanup").unwrap();
        assert!(flushes() > f, "the statement flushed before its cleanup");
        assert_eq!(counter_delta(&was, &crate::insert_merge::counters()), [1, 0, 1, 0]);
        assert_eq!(Spi::get_one::<i64>("SELECT count(*) FROM ae").unwrap().unwrap(), rows, "the statement's rows rolled back");
        assert_eq!(crate::insert_merge::last().outcome, "errored");

        // after an earlier index's merge
        Spi::run(&format!("CREATE TABLE ae2 (id serial, body text); CREATE INDEX ae2_a ON ae2 USING bitbm25 (body) WITH ({SMALL}, merge_on_insert = true); CREATE INDEX ae2_b ON ae2 USING bitbm25 (body) WITH ({SMALL}, merge_on_insert = true)")).unwrap();
        let was = crate::insert_merge::counters();
        Spi::run("SET bitbm25.test_error_in_cleanup = 'ae2_b'").unwrap();
        failing_statement("ae2");
        Spi::run("RESET bitbm25.test_error_in_cleanup").unwrap();
        assert_eq!(counter_delta(&was, &crate::insert_merge::counters()), [2, 1, 1, 0], "the first index merged, the second errored");

        // between holds
        table("ab", "max_mutable_segment_size = 1048576");
        for s in 0..2 {
            insert("ab", s * 6_000, 6_000, 64);
            flush_all("ab_idx");
        }
        let seeded = Spi::get_one::<String>("SELECT bitbm25.test_fragment_free('ab_idx'::regclass, 10)").unwrap().unwrap();
        assert_eq!(effective_free("ab_idx"), pages_of(&seeded), "ten free one-page runs");
        let was = crate::insert_merge::counters();
        Spi::run("SET bitbm25.test_error_at = 'between-holds'").unwrap();
        let (err, h) = traced(|| caught("ab_idx"));
        let r = crate::insert_merge::last();
        assert!(err.is_some_and(|e| e.contains("between-holds")));
        assert_eq!(counter_delta(&was, &crate::insert_merge::counters()), [1, 0, 1, 1], "errored, the first hold's pages outstanding: {r:?}");
        assert_eq!(r.chain_ids_taken, 1);
        let h: Vec<Hold> = h.into_iter().filter(|h| h.kind == "merge").collect();
        assert_eq!(h.iter().map(|h| (h.hold, h.recorded.clone())).collect::<Vec<_>>(), vec![(1, pages_of(&seeded))], "hold 1 recorded exactly the ten pages, and no second hold came");
        // the same over an empty free list: the ten are in flight now
        assert_eq!(effective_free("ab_idx"), Vec::<u32>::new());
        let was = crate::insert_merge::counters();
        let (err, h) = traced(|| caught("ab_idx"));
        let r = crate::insert_merge::last();
        Spi::run("RESET bitbm25.test_error_at").unwrap();
        assert!(err.is_some_and(|e| e.contains("between-holds")));
        assert_eq!(counter_delta(&was, &crate::insert_merge::counters()), [1, 0, 1, 0], "errored, nothing recorded so nothing outstanding: {r:?}");
        assert_eq!(r.chain_ids_taken, 1, "the admitted hold took the chain id though it recorded no page");
        let h: Vec<Hold> = h.into_iter().filter(|h| h.kind == "merge").collect();
        assert_eq!(h.iter().map(|h| (h.hold, h.recorded.len())).collect::<Vec<_>>(), vec![(1, 0)], "hold 1 recorded nothing: {h:?}");

        // after the swap
        crate::insert_merge_tests::tests::segments("aa", 4);
        let was = crate::insert_merge::counters();
        Spi::run("SET bitbm25.test_error_at = 'after-meta'").unwrap();
        let err = caught("aa_idx");
        Spi::run("RESET bitbm25.test_error_at").unwrap();
        let (now, r) = (crate::insert_merge::counters(), crate::insert_merge::last());
        assert!(err.is_some_and(|e| e.contains("after-meta")));
        assert_eq!(counter_delta(&was, &now), [1, 1, 0, 0], "merged, not errored: {r:?}");
        assert_eq!((now.probes - was.probes, now.maps - was.maps, now.prepares - was.prepares, now.examined_bytes - was.examined_bytes), (r.probes as u64, r.maps as u64, r.prepares as u64, r.examined_bytes as u64), "planning's counts added once: {r:?}");
        assert!(r.prepares == 1 && now.plan_us > was.plan_us, "{r:?}");
    }

    // ---- the hold-off and the engine's refusals ----

    fn holdoff() -> i32 {
        Spi::get_one::<i32>("SELECT bitbm25.test_holdoff_count()").unwrap().unwrap()
    }

    /// I3: the interrupts an attempt holds off are balanced on every ending, so the count between
    /// statements is Postgres's own, 0: after `merged`, `interrupted`, `deferred_planning` and
    /// `no_run`, after `refused` returned, and, in `DO` blocks with `EXCEPTION`, after `errored` and
    /// after `refused` followed by an ERROR (`publish_busy` needs a second session: t/049 (i)). An
    /// ERROR resets the count where it is raised, so a guard that lowered it again as the error
    /// unwinds would wrap it below zero.
    #[pg_test]
    fn held_balanced() {
        use crate::insert_merge_tests::tests::segments;
        assert_eq!(holdoff(), 0, "outside any attempt");
        let end = |what: &str, want: &str| {
            let r = crate::insert_merge::last();
            assert_eq!(r.outcome, want, "{what}: {r:?}");
            assert_eq!(holdoff(), 0, "{what}: the hold-off count after an attempt that ended {want}");
        };
        let rel = segments("hb_m", 3);
        crate::insert_merge::attempt(&rel);
        end("merged", "merged");
        // the stop after the first probe, from cold slots
        let rel = segments("hb_i", 4);
        crate::view::forget(&rel);
        Spi::run("SET bitbm25.test_stop_after = 'probe:1'").unwrap();
        crate::insert_merge::attempt(&rel);
        Spi::run("RESET bitbm25.test_stop_after").unwrap();
        end("interrupted", "interrupted");
        // a budget under planning's floor
        let rel = segments("hb_d", 3);
        Spi::run("SET maintenance_work_mem = '1MB'").unwrap();
        crate::insert_merge::attempt(&rel);
        Spi::run("RESET maintenance_work_mem").unwrap();
        end("deferred_planning", "deferred_planning");
        let rel = segments("hb_n", 1);
        crate::insert_merge::attempt(&rel);
        end("no_run", "no_run");
        // a refusal, returned: stale exclusions through the adapter
        segments("hb_r", 3);
        let ids = chain_ids("hb_r_idx");
        Spi::run(&format!("SELECT outcome FROM bitbm25.test_merge_run('hb_r_idx'::regclass, {ids}, true, 1::int8 << 40, 1::int8 << 30)")).unwrap();
        end("refused", "refused");
        // an ERROR in the attempt, caught by a block's EXCEPTION clause
        segments("hb_e", 3);
        let l = failing("hb_e_idx", "after-claim");
        assert!(l.err.is_some(), "{:?}", l.r);
        end("errored", "errored");
        // an ERROR of Postgres's own inside the held region (a refused allocation): errfinish has
        // reset the count before the frames unwind, so the guard must leave it alone
        segments("hb_p", 3);
        let l = failing("hb_p_idx", "native:after-claim");
        assert!(l.err.as_ref().is_some_and(|e| e.contains("invalid memory alloc request")), "{:?}", l.err);
        end("errored by Postgres", "errored");
        // a refusal, then an ERROR after on_commit
        segments("hb_x", 3);
        let ids = chain_ids("hb_x_idx");
        Spi::run("SET bitbm25.test_error_at = 'refusal'").unwrap();
        Spi::run(&format!("DO $$ BEGIN PERFORM * FROM bitbm25.test_merge_run('hb_x_idx'::regclass, {ids}, true, 1::int8 << 40, 1::int8 << 30); EXCEPTION WHEN OTHERS THEN NULL; END $$")).unwrap();
        Spi::run("RESET bitbm25.test_error_at").unwrap();
        end("refused, then raised", "refused");
    }

    /// I13, RC-I16: the engine's `merge-batch-bound` refusal, a batch that encoded past what its
    /// sizing reserved (a bug, never a limit of the run), is raised by the attempt as XX000 and
    /// counted `errored`: not `deferred_planning`, not `output_over_cap`, and nothing taken, claimed
    /// or left behind (the engine's hook sizes one batch of the merge a word short). With the hook
    /// off, the same merge publishes. The copy's own stops are told apart by kind: the engine's
    /// `Interrupted` and the writer's `Cancelled` end the attempt `interrupted`, any other error
    /// is raised (by its kind: `engine_kinds_mapped`); an interrupt in `assemble` is t/051 (a)'s
    /// `-assembly` case.
    #[pg_test]
    fn batch_bound_is_errored() {
        use std::io::{Error, ErrorKind};

        use crate::insert_merge::{copy_failure, Cancelled, CopyFailure};
        // terms of many postings (w0 to w6 in every row of three), which a batch reserved no room
        // for cannot be encoded
        table("bb", "max_mutable_segment_size = 67108864");
        for s in 0..3 {
            Spi::run(&format!("INSERT INTO bb (body) SELECT 'w' || (i % 7) || ' s{s} r' || i FROM generate_series(1, 200) i")).unwrap();
            flush_all("bb_idx");
        }
        let (was, counters) = (merges(), crate::insert_merge::counters());
        Spi::run("SELECT set_config('t10.state', '', false)").unwrap();
        bitbm25::oracle::set_overrun_batch(Some(0));
        Spi::run("DO $$ BEGIN PERFORM bitbm25.test_insert_merge('bb_idx'::regclass); EXCEPTION WHEN OTHERS THEN PERFORM set_config('t10.state', SQLSTATE, false); END $$").unwrap();
        bitbm25::oracle::set_overrun_batch(None);
        assert_eq!(Spi::get_one::<String>("SELECT current_setting('t10.state')").unwrap().unwrap(), "XX000", "raised as an internal error: {:?}", crate::insert_merge::last());
        let now = merges();
        let r = crate::insert_merge::last();
        assert_eq!(
            (now.attempts - was.attempts, now.errored - was.errored, now.deferred_planning - was.deferred_planning, now.output_over_cap - was.output_over_cap, now.merges - was.merges),
            (1, 1, 0, 0, 0),
            "{r:?}"
        );
        assert_eq!((r.outcome, r.chain_ids_taken, r.claimed_pages.as_str()), ("errored", 0, ""), "refused in assembly, before any chain id or claim: {r:?}");
        assert_eq!(crate::insert_merge::counters().release_deferred, counters.release_deferred, "nothing outstanding");
        assert_eq!(crate::insert_merge_limits_tests::tests::scratch_dirs(), Vec::<String>::new(), "scratch empty");
        // the hook off, the attempt merges
        crate::insert_merge::attempt(&crate::testing::open_named("bb_idx"));
        assert_eq!(crate::insert_merge::last().outcome, "merged");
        // the copy's stops
        assert_eq!(copy_failure(&Error::from(ErrorKind::Interrupted)), CopyFailure::Interrupted, "the engine's stop");
        assert_eq!(copy_failure(&Error::other(Cancelled)), CopyFailure::Interrupted, "the writer's cancel");
        assert_eq!(copy_failure(&Error::from(ErrorKind::StorageFull)), CopyFailure::Raise, "a full disk is raised");
        assert_eq!(copy_failure(&Error::other("a bug")), CopyFailure::Raise);
    }
}
