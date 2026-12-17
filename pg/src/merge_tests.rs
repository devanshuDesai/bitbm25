//! Tests of write-path Task 9's pg half: R14's admission and its split between planning and
//! candidates (I37, I39), the candidates both mergers share, the prepared path's `merge_run` and
//! its refusals (R8), the merge lock's order, verified mappings (R31), an analyzed row's
//! expansion refused by kind (I11, I20, I34), and the measurements Task 10 reads (I38).

#[pgrx::pg_schema]
pub(crate) mod tests {
    use std::collections::HashSet;

    use pgrx::prelude::*;

    use crate::cache::{Build, Opened};
    use crate::diag_tests::tests::fields;
    use crate::merge::*;
    use crate::page::manifest::{MergeInput, SegmentEntry};
    use crate::test_helpers::{bulk_delete, flush_all, row_ids};
    use crate::testing::{manifest_of, meta_of, open_named};

    /// A table `m` whose index `m_idx` holds `n` flushed segments of `rows` rows each (their cache
    /// files installed by the flushes).
    fn segments(n: usize, rows: usize) {
        segments_in("m", n, rows);
    }

    fn segments_in(t: &str, n: usize, rows: usize) {
        Spi::run(&format!("CREATE TABLE {t} (id serial, body text); CREATE INDEX {t}_idx ON {t} USING bitbm25 (body) WITH (max_mutable_segment_size = 67108864)")).unwrap();
        for s in 0..n {
            Spi::run(&format!("INSERT INTO {t} (body) SELECT 'w' || (i % 7) || ' s{s} r' || i FROM generate_series(1, {rows}) i")).unwrap();
            flush_all(&format!("{t}_idx"));
        }
        assert_eq!(manifest_of(&format!("{t}_idx")).segments.len(), n);
    }

    fn count(q: &str) -> i64 {
        Spi::get_one::<i64>(&format!("SELECT count(*) FROM m WHERE body ==> '{q}'")).unwrap().unwrap()
    }

    /// The manifest's encoded bytes now.
    fn manifest_bytes() -> u64 {
        manifest_bytes_of("m_idx")
    }

    fn manifest_bytes_of(index: &str) -> u64 {
        meta_of(index).manifest.bytes
    }

    fn plan_now(budget: u64) -> (Planned, Option<Prepared>) {
        plan_of("m_idx", budget)
    }

    fn plan_of(index: &str, budget: u64) -> (Planned, Option<Prepared>) {
        let rel = open_named(index);
        let meta = meta_of(index);
        let desc = crate::descriptor::read_descriptor(&rel, &meta);
        let entries = manifest_of(index).segments;
        plan(&rel, &desc, meta.incarnation, &entries, meta.manifest.bytes, budget)
    }

    fn entry(rows: u64, excluded: u64, bytes: u64, exclusion: bool) -> SegmentEntry {
        let mut e = SegmentEntry { chain: Default::default(), rows, format_version: 6, exclusion: None, excluded, exclusion_crc: 0, header_crc: 0, pages: Default::default() };
        e.chain.bytes = bytes;
        e.chain.chain_id = rows * 1000 + bytes;
        if exclusion {
            e.exclusion = Some(Default::default());
        }
        e
    }

    /// The inserter keeps every rejected run with its reason, newest first; VACUUM's runs are its
    /// W0 loop's, untrimmed (I4, I12).
    #[pg_test]
    fn candidates_structured() {
        // oldest first: one big, then equal ones the plan merges
        let entries = vec![entry(1000, 0, 900_000, false), entry(10, 0, 1_000, false), entry(10, 0, 1_000, false), entry(10, 0, 1_000, false)];
        let all = Groups::all(entries.len());
        let ins = candidates(&entries, &all, None, 0.5, 0, Who::Inserter);
        assert!(ins.windows(2).all(|w| w[0].newest >= w[1].newest), "newest first: {ins:?}");
        assert!(ins.iter().any(|r| r.rejected.is_none() && r.members == vec![1, 2, 3]), "{ins:?}");
        // a cap that fits two small ones: a run of two and a singleton
        let capped = candidates(&entries, &all, Some(2_000), 0.5, 0, Who::Inserter);
        assert!(capped.iter().any(|r| r.rejected == Some(Reason::Singleton)), "{capped:?}");
        // a target of 3 of 4 segments: the newest two only
        let t = candidates(&entries, &all, None, 0.5, 3, Who::Inserter);
        assert!(t.iter().any(|r| r.rejected.is_none() && r.members == vec![2, 3]), "{t:?}");
        // a target of 4: under it
        let u = candidates(&entries, &all, None, 0.5, 4, Who::Inserter);
        assert!(u.iter().any(|r| r.rejected == Some(Reason::UnderTarget)), "{u:?}");
        // an exclusion: the inserter reads none
        let mut ex = entries.clone();
        ex[2] = entry(10, 1, 1_000, true);
        assert!(candidates(&ex, &all, None, 0.5, 0, Who::Inserter).iter().any(|r| r.rejected == Some(Reason::Excluded)));
        // a barrier splits the run
        let b = candidates(&entries, &Groups { members: vec![vec![0, 1, 2, 3]], barriers: vec![2] }, None, 0.5, 0, Who::Inserter);
        assert!(b.iter().any(|r| r.rejected == Some(Reason::Barrier) && r.members == vec![2]), "{b:?}");
        assert!(b.iter().all(|r| !(r.members.contains(&1) && r.members.contains(&3))), "no run crosses the barrier: {b:?}");
        // VACUUM: only runs it acts on, untrimmed
        let v = candidates(&entries, &all, None, 0.5, 3, Who::Vacuum);
        assert!(v.iter().all(|r| r.rejected.is_none()));
        assert!(v.iter().any(|r| r.members == vec![1, 2, 3]), "{v:?}");
    }

    /// I37, I39: a manifest past INSERT_MANIFEST_BYTES defers planning whatever the budget, before
    /// anything is mapped or prepared.
    #[pg_test]
    fn deferred_planning_bounded() {
        assert_eq!(planning(INSERT_MANIFEST_BYTES + 1, u64::MAX), Err(PlanningRefused::ManifestTooLarge { manifest_bytes: INSERT_MANIFEST_BYTES + 1 }));
        assert!(planning(INSERT_MANIFEST_BYTES, u64::MAX).is_ok());
    }

    /// I37: the second check (before the swap) reads the same owned admission, and refuses a
    /// manifest past INSERT_MANIFEST_BYTES even with a budget that would hold it.
    #[pg_test]
    fn admission_rechecks_manifest_bound() {
        let a = Admission::new(u64::MAX / 4, 64 << 20, 10 << 20, 1 << 20, 0, vec![MergeInput { chain_id: 1, exclusion: None }]);
        assert!(a.check(1 << 20).is_ok());
        assert!(a.check(INSERT_MANIFEST_BYTES).is_ok());
        assert_eq!(a.check(INSERT_MANIFEST_BYTES + 1), Err(Refused::ManifestTooLarge { manifest_bytes: INSERT_MANIFEST_BYTES + 1 }));
        // and the budget is the one it was admitted under
        let tight = Admission::new(FIXED_BYTES + (10 << 20) + am_bytes(1 << 20, 0, 4096, 64 << 20).unwrap(), 64 << 20, 10 << 20, 1 << 20, 0, Vec::new());
        assert!(tight.check(4096).is_ok());
        assert!(matches!(tight.check(4097), Err(Refused::OverBudget { .. })), "a larger manifest costs more");
    }

    /// I39: a budget under planning's own cost (FIXED_BYTES alone is 4 MiB) is planning's
    /// refusal: no candidate is looked at, nothing is probed, prepared or remembered.
    #[pg_test]
    fn budget_underflow() {
        segments(3, 20);
        let probes = crate::cache::PROBES.load(std::sync::atomic::Ordering::Relaxed);
        Spi::run("SET maintenance_work_mem = '1MB'").unwrap();
        let (p, prepared) = plan_now(budget());
        Spi::run("RESET maintenance_work_mem").unwrap();
        assert!(matches!(p, Planned::Deferred(PlanningRefused::OverBudget { .. })), "{p:?}");
        assert!(prepared.is_none());
        assert_eq!(crate::cache::PROBES.load(std::sync::atomic::Ordering::Relaxed), probes, "nothing probed");
        let oid = open_named("m_idx").oid();
        assert_eq!(REJECTIONS.with(|r| r.borrow().over_count(oid)), 0, "nothing remembered");
        // the boundary: planning's cost exactly admitted
        let e = manifest_bytes();
        let cost = (K_READ + K_PLAN) * e + FIXED_BYTES;
        assert!(planning(e, cost).is_ok());
        assert!(planning(e, cost - 1).is_err());
    }

    /// I39: a budget above planning's cost but under every run's estimate refuses each candidate
    /// as `OverBudget`, at the engine's lower bound (no `prepare` spent), and remembers each; the
    /// next attempt answers from memory, and a larger budget admits the run again.
    #[pg_test]
    fn rejections_remember_every_over_budget() {
        segments(3, 200);
        let e = manifest_bytes();
        let budget = (K_READ + K_PLAN) * e + FIXED_BYTES + 1024;
        let (p, _) = plan_now(budget);
        let Planned::Runs { runs, prepares, admitted } = p else { panic!("planning admitted: {p:?}") };
        let refused: Vec<&Run> = runs.iter().filter(|r| r.rejected == Some(Reason::OverBudget)).collect();
        assert!(!refused.is_empty(), "{runs:?}");
        assert!(runs.iter().all(|r| r.rejected.is_some()), "{runs:?}");
        assert_eq!((prepares, admitted.is_none()), (0, true), "refused at the bound, unprepared");
        let oid = open_named("m_idx").oid();
        assert_eq!(REJECTIONS.with(|r| r.borrow().over_count(oid)), refused.len());
        let (again, _) = plan_now(budget);
        let Planned::Runs { prepares, runs: runs2, .. } = again else { panic!() };
        assert_eq!(prepares, 0);
        assert_eq!(runs2.iter().filter(|r| r.rejected == Some(Reason::OverBudget)).count(), refused.len());
        let (big, prepared) = plan_now(1 << 40);
        let Planned::Runs { prepares, admitted, .. } = big else { panic!() };
        assert_eq!((prepares, admitted.is_some(), prepared.is_some()), (1, true, true));
    }

    /// The prepared path merges an admitted run: one segment in place of its inputs, every row
    /// found as before.
    #[pg_test]
    fn merge_run_merges() {
        segments(3, 50);
        let before = (count("w1"), count("s2"));
        let (p, prepared) = plan_now(1 << 40);
        let Planned::Runs { admitted: Some((_, admission)), .. } = p else { panic!("{p:?}") };
        let rel = open_named("m_idx");
        let desc = crate::descriptor::read_descriptor(&rel, &meta_of("m_idx"));
        let guard = merge_lock(&rel, true).unwrap();
        let o = merge_run(&rel, &desc, prepared.unwrap(), &admission, &guard);
        drop(guard);
        assert_eq!(o, Outcome::Merged);
        assert!(manifest_of("m_idx").segments.len() < 3);
        assert!(meta_of("m_idx").in_flight.is_empty());
        assert_eq!((count("w1"), count("s2")), before);
    }

    /// R8, I37: a run whose input's exclusion changed after planning is refused at the swap: the
    /// index as it was, the output's pages back, no claim left in flight. And the second
    /// admission check, at a manifest grown since, defers the same way.
    #[pg_test]
    fn merge_run_refused_cleans() {
        segments(3, 50);
        let (p, prepared) = plan_now(1 << 40);
        let Planned::Runs { admitted: Some((_, admission)), .. } = p else { panic!("{p:?}") };
        crate::test_helpers::exclusion_swap("m_idx", "m");
        let before: Vec<_> = manifest_of("m_idx").segments.iter().map(|s| (s.chain.chain_id, s.exclusion.map(|c| c.chain_id))).collect();
        let rel = open_named("m_idx");
        let desc = crate::descriptor::read_descriptor(&rel, &meta_of("m_idx"));
        let guard = merge_lock(&rel, true).unwrap();
        let o = merge_run(&rel, &desc, prepared.unwrap(), &admission, &guard);
        drop(guard);
        assert_eq!(o, Outcome::Refused);
        let after: Vec<_> = manifest_of("m_idx").segments.iter().map(|s| (s.chain.chain_id, s.exclusion.map(|c| c.chain_id))).collect();
        assert_eq!(after, before);
        assert!(meta_of("m_idx").in_flight.is_empty(), "the refused claim was published unused");

        // the second check: admitted at this manifest's size exactly, then the manifest grows
        segments_in("m2", 3, 50);
        let (p, prepared) = plan_of("m2_idx", 1 << 40);
        let Planned::Runs { admitted: Some((_, wide)), .. } = p else { panic!("{p:?}") };
        // the same inputs, the budget exactly what this manifest needs
        let e_now = manifest_bytes_of("m2_idx");
        let need = am_bytes(0, 0, e_now, wide.cap()).unwrap() + (10 << 20);
        let tight = Admission::new(need + FIXED_BYTES, wide.cap(), 10 << 20, 0, 0, wide.inputs().to_vec());
        assert!(tight.check(e_now).is_ok());
        Spi::run("INSERT INTO m2 (body) SELECT 'late ' || i FROM generate_series(1, 30) i").unwrap();
        flush_all("m2_idx");
        assert!(manifest_bytes_of("m2_idx") > e_now);
        let before: Vec<_> = manifest_of("m2_idx").segments.iter().map(|s| s.chain.chain_id).collect();
        let rel = open_named("m2_idx");
        let desc = crate::descriptor::read_descriptor(&rel, &meta_of("m2_idx"));
        let guard = merge_lock(&rel, true).unwrap();
        let o = merge_run(&rel, &desc, prepared.unwrap(), &tight, &guard);
        drop(guard);
        assert_eq!(o, Outcome::DeferredPlanning, "the manifest grew past what the admission holds");
        assert_eq!(manifest_of("m2_idx").segments.iter().map(|s| s.chain.chain_id).collect::<Vec<_>>(), before);
        assert!(meta_of("m2_idx").in_flight.is_empty());
    }

    /// R6: the merge lock asked for under the structure lock is refused (lock order).
    #[pg_test]
    fn merge_lock_after_structure_lock_refused() {
        segments(1, 5);
        let f = fields("SELECT bitbm25.test_merge_lock_order('m_idx'::regclass)");
        assert_eq!(f[0], "XX000", "{f:?}");
        assert!(f[1].contains("merge lock"), "{f:?}");
        // the other order is the rule
        let rel = open_named("m_idx");
        let m = merge_lock(&rel, true).unwrap();
        let s = crate::page::manifest::structure_lock(&rel, true).unwrap();
        drop(s);
        drop(m);
    }

    /// R31: a mapping is verified once per slot; a slot mapped again (a query's, unverified)
    /// carries a new token, and is checksummed again before maintenance uses it.
    #[pg_test]
    fn verified_open_reverifies_new_mappings() {
        segments(2, 20);
        let rel = open_named("m_idx");
        let inc = meta_of("m_idx").incarnation;
        let e = manifest_of("m_idx").segments[0].clone();
        crate::view::forget(&rel);
        let Opened::Verified(v1) = crate::view::open_verified(&rel, inc, &e, Build::WaitForBuilder, &|| false) else { panic!("not verified") };
        assert_eq!(crate::view::slot_state(&rel, inc, e.chain.chain_id), Some((true, v1.token())));
        assert_eq!(v1.segment().checksum(&|| false).unwrap(), (e.chain.bytes, e.header_crc));
        crate::view::forget(&rel);
        assert!(count("w1") > 0); // a query maps it, unverified
        let (verified, t2) = crate::view::slot_state(&rel, inc, e.chain.chain_id).expect("mapped by the query");
        assert!(!verified && t2 != v1.token(), "a new slot, a new token");
        let Opened::Verified(v2) = crate::view::open_verified(&rel, inc, &e, Build::WaitForBuilder, &|| false) else { panic!("not verified") };
        assert_eq!(v2.token(), t2);
        assert_eq!(crate::view::slot_state(&rel, inc, e.chain.chain_id), Some((true, t2)));
    }

    /// R31: a cache file whose bytes are another segment's (a header-valid file) is found by the
    /// bulk delete's verification, rebuilt from the pages, and the right rows are excluded.
    #[pg_test]
    fn bulk_delete_damaged_tid() {
        segments(2, 20);
        let rel = open_named("m_idx");
        let inc = meta_of("m_idx").incarnation;
        let m = manifest_of("m_idx");
        let (a, b) = (&m.segments[0], &m.segments[1]);
        let (pa, pb) = (crate::cache::segment_path(&rel, inc, a), crate::cache::segment_path(&rel, inc, b));
        std::fs::copy(&pb, &pa).unwrap();
        crate::view::forget(&rel);
        let dead: HashSet<u64> = row_ids("m", "id <= 5").into_iter().collect();
        let (_, _, removed) = bulk_delete("m_idx", &dead);
        assert_eq!(removed as usize, dead.len(), "the rows of the first segment, from its own bytes");
        let seg = bitbm25::Segment::open(&pa).unwrap();
        assert_eq!(seg.checksum(&|| false).unwrap(), (a.chain.bytes, a.header_crc), "the file was rebuilt");
    }

    /// A table `p` with analyzed rows in its pending list (none flushed), three text fields. Small
    /// rows reach every reservation site; each pass polls once, at its start.
    fn pending_rows() {
        Spi::run("CREATE TABLE p (id serial, a text, b text, c text); CREATE INDEX p_idx ON p USING bitbm25 (a, b, c) WITH (max_mutable_segment_size = 67108864, pending_analyzed = true, positions = true)").unwrap();
        Spi::run("INSERT INTO p (a, b, c) SELECT 'alpha ' || i, 'beta ' || (i % 3), 'gamma delta ' || i FROM generate_series(1, 40) i").unwrap();
        assert_eq!(manifest_of("p_idx").segments.len(), 0);
    }

    const PENDING_QUERY: &str = "SELECT count(*) FROM p WHERE a ==> 'alpha'";

    /// Every (pass, site) pair the pending query's builds (pass1, pass2) and `verify`'s check
    /// (check) reach, from the engine's counts of their last runs on this backend.
    fn reached() -> Vec<(&'static str, &'static str)> {
        crate::view::forget(&open_named("p_idx"));
        Spi::get_one::<i64>(PENDING_QUERY).unwrap();
        Spi::run("SELECT bitbm25.verify('p_idx'::regclass)").unwrap();
        bitbm25::oracle::reservation_counts().into_iter().filter(|c| c.2 > 0).map(|c| (c.0, c.1)).collect()
    }

    /// I11, I20, I34: a reservation refused in any pass of an analyzed row's expansion is
    /// PostgreSQL's `out of memory` (53200), not `index-corrupted`; the session goes on, and with
    /// the setting reset the statement succeeds.
    #[pg_test]
    fn pending_oom_is_53200() {
        pending_rows();
        let pairs = reached();
        for pass in ["check", "pass1", "pass2"] {
            assert!(pairs.iter().any(|p| p.0 == pass), "{pass} reached: {pairs:?}");
        }
        assert!(pairs.contains(&("pass2", "lexicon_key")), "a three-field schema's key: {pairs:?}");
        for (pass, site) in &pairs {
            Spi::run(&format!("SET bitbm25.test_fail_reservation = '{pass}:{site}:1'")).unwrap();
            crate::view::forget(&open_named("p_idx"));
            let sql = if *pass == "check" { "SELECT bitbm25.verify('p_idx'::regclass)" } else { PENDING_QUERY };
            let f = fields(sql);
            assert_eq!(f[0], "53200", "{pass}:{site}: {f:?}");
            Spi::run("RESET bitbm25.test_fail_reservation").unwrap();
            crate::view::forget(&open_named("p_idx"));
            assert_eq!(Spi::get_one::<i64>(PENDING_QUERY).unwrap(), Some(40));
        }
    }

    /// The SQLSTATE `sql` raises, a cancel included (plpgsql's OTHERS leaves query_canceled out).
    fn sqlstate_with_cancel(sql: &str) -> String {
        Spi::run(&format!(
            "CREATE OR REPLACE FUNCTION pg_temp.state() RETURNS text LANGUAGE plpgsql AS $f$
             BEGIN EXECUTE {}; RETURN 'none';
             EXCEPTION WHEN query_canceled THEN RETURN '57014'; WHEN OTHERS THEN RETURN SQLSTATE; END $f$",
            pgrx::spi::quote_literal(sql)
        ))
        .unwrap();
        Spi::get_one::<String>("SELECT pg_temp.state()").unwrap().unwrap()
    }

    /// I11, I20: a cancel at a poll of any pass (its first: a small row's passes poll once) ends
    /// the statement as a cancel (57014), not as corruption, and the session goes on.
    #[pg_test]
    fn pending_expansion_cancels() {
        pending_rows();
        for pass in ["check", "pass1", "pass2"] {
            Spi::run(&format!("SET bitbm25.test_cancel_in_expansion = '{pass}:1'")).unwrap();
            crate::view::forget(&open_named("p_idx"));
            let sql = if pass == "check" { "SELECT bitbm25.verify('p_idx'::regclass)" } else { PENDING_QUERY };
            assert_eq!(sqlstate_with_cancel(sql), "57014", "{pass}");
            Spi::run("RESET bitbm25.test_cancel_in_expansion").unwrap();
        }
        crate::view::forget(&open_named("p_idx"));
        assert_eq!(Spi::get_one::<i64>(PENDING_QUERY).unwrap(), Some(40));
    }

    /// I38: a disarmed temporary name frees its path (`std::mem::forget` leaked it).
    #[pg_test]
    fn temp_disarm_frees_path() {
        let retained = crate::cache::heap_after_disarming(1000);
        assert!(retained < 4096, "{retained} bytes retained by 1000 disarmed names");
    }

    /// I38: an attempt's peak keeps its first phase's (the manifest decode's) when the next phase
    /// starts from a lower base after pruning.
    #[pg_test]
    fn attempt_scope_keeps_first_phase() {
        let mut scope = crate::measure::AttemptScope::open();
        let big = vec![1u8; 1 << 20];
        std::hint::black_box(&big);
        drop(big);
        scope.phase();
        let small = vec![1u8; 100 << 10];
        std::hint::black_box(&small);
        drop(small);
        assert!(scope.peak() >= 1 << 20, "peak {} lost the first phase", scope.peak());
    }

    /// I38: the Rust heap a mapping retains is its header's metadata, reported apart from its
    /// mapped bytes.
    #[pg_test]
    fn mappings_report_retained_heap() {
        segments(2, 20);
        let rel = open_named("m_idx");
        crate::view::forget(&rel);
        let before = crate::measure::live_heap();
        assert!(count("w1") > 0);
        let (n, mapped, meta) = Spi::get_three::<i64, i64, i64>("SELECT * FROM bitbm25.measure_mappings('m_idx'::regclass)").unwrap();
        let (n, mapped, meta) = (n.unwrap(), mapped.unwrap(), meta.unwrap());
        assert_eq!(n, 2);
        let total: u64 = manifest_of("m_idx").segments.iter().map(|s| s.chain.bytes).sum();
        assert_eq!(mapped as u64, total);
        assert!(meta > 0, "metadata {meta}, mapped {mapped}");
        let grew = crate::measure::live_heap().saturating_sub(before);
        assert!(grew as i64 >= meta, "the mappings retain at least their metadata: {grew} < {meta}");
    }
}
