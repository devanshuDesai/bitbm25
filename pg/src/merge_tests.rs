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
        plan(&rel, &desc, &meta, budget, never)
    }

    fn never() -> bool {
        false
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
        // two partition groups whose newest members interleave in the manifest: the inserter's
        // runs are ordered by their newest member across groups, not group by group (I4, F3)
        let six: Vec<SegmentEntry> = (0..6).map(|i| entry(10, 0, 1_000 + i, false)).collect();
        let g = Groups { members: vec![vec![0, 2, 4], vec![1, 3, 5]], barriers: Vec::new() };
        let both: Vec<Run> = candidates(&six, &g, None, 0.5, 0, Who::Inserter).into_iter().filter(|r| r.rejected.is_none()).collect();
        assert!(both.len() >= 2, "a run per group: {both:?}");
        assert_eq!((both[0].group, both[0].newest, both[1].group, both[1].newest), (1, 5, 0, 4), "newest member first, across groups: {both:?}");
        assert!(both.windows(2).all(|w| w[0].newest > w[1].newest), "{both:?}");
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
        // (the bridge's buffer, the cap, charged with it: F2)
        let tight = Admission::new(FIXED_BYTES + (10 << 20) + (64 << 20) + am_bytes(1 << 20, 0, 4096, 64 << 20).unwrap(), 64 << 20, 10 << 20, 1 << 20, 0, Vec::new());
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
        // past planning's cost and the inputs' headers (A3), short of every run's bound
        let budget = (K_READ + K_PLAN) * e + FIXED_BYTES + headers("m_idx") + 1024;
        let (p, _) = plan_now(budget);
        let Planned::Runs { runs, prepares, admitted, .. } = p else { panic!("planning admitted: {p:?}") };
        let refused: Vec<&Run> = runs.iter().filter(|r| r.rejected == Some(Reason::OverBudget)).collect();
        assert!(!refused.is_empty(), "{runs:?}");
        assert!(runs.iter().all(|r| r.rejected.is_some()), "{runs:?}");
        assert_eq!((prepares, admitted.is_none()), (0, true), "refused at the bound, unprepared");
        let oid = open_named("m_idx").oid();
        assert_eq!(REJECTIONS.with(|r| r.borrow().over_count(oid)), refused.len());
        let probes = crate::cache::PROBES.load(std::sync::atomic::Ordering::Relaxed);
        let (again, _) = plan_now(budget);
        let Planned::Runs { prepares, runs: runs2, .. } = again else { panic!() };
        assert_eq!(prepares, 0);
        assert_eq!(crate::cache::PROBES.load(std::sync::atomic::Ordering::Relaxed), probes, "a remembered refusal is answered before any file is opened again");
        assert_eq!(runs2.iter().filter(|r| r.rejected == Some(Reason::OverBudget)).count(), refused.len());
        let (big, prepared) = plan_now(1 << 40);
        let Planned::Runs { prepares, admitted, .. } = big else { panic!() };
        assert_eq!((prepares, admitted.is_some(), prepared.is_some()), (1, true, true));
    }

    /// G5 (A1, Codex I5): a chain read past its first mebibyte holds at most its chain's bytes,
    /// and while it grows under twice them, as K_READ charges its words.
    #[pg_test]
    fn chain_read_holds_its_bytes() {
        Spi::run("CREATE TABLE cr (id serial, body text); CREATE INDEX cr_idx ON cr USING bitbm25 (body) WITH (max_mutable_segment_size = 67108864)").unwrap();
        Spi::run("INSERT INTO cr (body) SELECT bitbm25.test_entropy_text(i, 1024) FROM generate_series(1, 2600) i").unwrap();
        flush_all("cr_idx");
        let rel = open_named("cr_idx");
        let meta = meta_of("cr_idx");
        let chain = manifest_of("cr_idx").segments[0].chain;
        assert!(chain.bytes > 2 << 20 && chain.bytes < 7 << 19, "a chain between 2 and 3.5 MiB: {}", chain.bytes);
        crate::page::chain::READ_PEAK.store(0, std::sync::atomic::Ordering::Relaxed);
        let scope = crate::measure::AttemptScope::open();
        let bytes = crate::page::chain::read_chain(&rel, &chain, crate::page::stamp::Kind::Segment, meta.blocks).unwrap();
        let peak = scope.peak() as u64;
        drop(bytes);
        let held = crate::page::chain::READ_PEAK.load(std::sync::atomic::Ordering::Relaxed) as u64;
        assert!(held <= chain.bytes.next_multiple_of(8), "the read held {held} for a chain of {}", chain.bytes);
        assert!(peak <= 2 * chain.bytes, "the read peaked at {peak} for a chain of {}", chain.bytes);
    }

    /// G5 (A4, A6, Codex I5): combining two run sets holds their boundaries (two a run) and an
    /// output of at most as many runs as both, as K_CLAIM and K_SWAP charge them, nothing more.
    #[pg_test]
    fn run_sets_reserve_exactly() {
        use crate::page::alloc::Runs;
        let n = 1100u32;
        let a = Runs::from_pages((0..n).map(|k| 10 + 4 * k));
        let b = Runs::from_pages((0..n).map(|k| 12 + 4 * k));
        assert_eq!((a.runs().len(), b.runs().len()), (n as usize, n as usize));
        let charge = 3 * crate::page::manifest::RUN_BYTES as u64 * 2 * n as u64;
        for (name, f) in [("union", Runs::union as fn(&Runs, &Runs) -> Runs), ("minus", Runs::minus), ("both", Runs::both)] {
            let scope = crate::measure::AttemptScope::open();
            let out = f(&a, &b);
            let peak = scope.peak() as u64;
            drop(out);
            assert!(peak <= charge, "{name} peaked at {peak}, charged {charge}");
        }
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
        let (o, _) = merge_run(&rel, &desc, prepared.unwrap(), &admission, &guard);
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
        let (o, taken) = merge_run(&rel, &desc, prepared.unwrap(), &admission, &guard);
        drop(guard);
        assert_eq!(o, Outcome::Refused);
        let after: Vec<_> = manifest_of("m_idx").segments.iter().map(|s| (s.chain.chain_id, s.exclusion.map(|c| c.chain_id))).collect();
        assert_eq!(after, before);
        assert!(meta_of("m_idx").in_flight.is_empty(), "the refused claim was published unused");
        let free = manifest_of("m_idx").free;
        assert!(!taken.pages.is_empty() && taken.pages.pages().all(|b| free.contains(b)), "each refused page is free: {:?} not all in {free:?}", taken.pages);

        // the second check: admitted at this manifest's size exactly, then the manifest grows
        segments_in("m2", 3, 50);
        let (p, prepared) = plan_of("m2_idx", 1 << 40);
        let Planned::Runs { admitted: Some((_, wide)), .. } = p else { panic!("{p:?}") };
        // the same inputs, the budget exactly what this manifest needs
        let e_now = manifest_bytes_of("m2_idx");
        let need = am_bytes(0, 0, e_now, wide.cap()).unwrap() + (10 << 20) + wide.cap();
        let tight = Admission::new(need + FIXED_BYTES, wide.cap(), 10 << 20, 0, 0, wide.inputs().to_vec());
        assert!(tight.check(e_now).is_ok());
        Spi::run("INSERT INTO m2 (body) SELECT 'late ' || i FROM generate_series(1, 30) i").unwrap();
        flush_all("m2_idx");
        assert!(manifest_bytes_of("m2_idx") > e_now);
        let before: Vec<_> = manifest_of("m2_idx").segments.iter().map(|s| s.chain.chain_id).collect();
        let (gen, next) = (meta_of("m2_idx").generation, meta_of("m2_idx").next_chain_id);
        let rel = open_named("m2_idx");
        let desc = crate::descriptor::read_descriptor(&rel, &meta_of("m2_idx"));
        let guard = merge_lock(&rel, true).unwrap();
        let (o, taken) = merge_run(&rel, &desc, prepared.unwrap(), &tight, &guard);
        drop(guard);
        assert_eq!(o, Outcome::DeferredPlanning, "the manifest grew past what the admission holds");
        // the plan's refusal before the claim: no chain id, no claim, the manifest as it was
        assert_eq!(taken, Taken::default());
        assert_eq!((meta_of("m2_idx").generation, meta_of("m2_idx").next_chain_id), (gen, next));
        assert_eq!(manifest_of("m2_idx").segments.iter().map(|s| s.chain.chain_id).collect::<Vec<_>>(), before);
        assert!(meta_of("m2_idx").in_flight.is_empty());

        // the swap's check (I37, C16): admitted at the manifest's size when the output was
        // written, the manifest grown before the structure lock. The plan's refusal there: a chain
        // id and a claim taken, the claim left to `ReclaimInFlight` (Task 10: under
        // RELEASED_OWNER), no manifest written, the generation unchanged
        segments_in("m3", 3, 50);
        let (p, prepared) = plan_of("m3_idx", 1 << 40);
        let Planned::Runs { admitted: Some((_, wide)), .. } = p else { panic!("{p:?}") };
        let e_now = manifest_bytes_of("m3_idx");
        let engine = 10 << 20;
        let at = |e: u64| am_bytes(0, 0, e, wide.cap()).unwrap() + engine + wide.cap();
        let tight = Admission::new(at(e_now) + FIXED_BYTES, wide.cap(), engine, 0, 0, wide.inputs().to_vec());
        assert!(tight.check(e_now).is_ok());
        fn grow(rel: &pgrx::PgRelation) {
            let _ = rel;
            Spi::run("INSERT INTO m3 (body) SELECT 'late ' || i FROM generate_series(1, 30) i").unwrap();
            flush_all("m3_idx");
        }
        BEFORE_SWAP.with(|h| h.set(Some(grow)));
        let rel = open_named("m3_idx");
        let desc = crate::descriptor::read_descriptor(&rel, &meta_of("m3_idx"));
        let (gen, next) = (meta_of("m3_idx").generation, meta_of("m3_idx").next_chain_id);
        let guard = merge_lock(&rel, true).unwrap();
        let (o, taken) = merge_run(&rel, &desc, prepared.unwrap(), &tight, &guard);
        drop(guard);
        assert_eq!(o, Outcome::DeferredPlanning);
        let m = meta_of("m3_idx");
        assert!(manifest_bytes_of("m3_idx") > e_now);
        assert_eq!(m.generation, gen + 1, "the flush's swap alone");
        assert_eq!(taken.chain_ids, 1, "the merge's chain id");
        assert!(m.next_chain_id > next + 1, "the merge's chain id and the flush's: {next} then {}", m.next_chain_id);
        let mine: Vec<_> = m.in_flight.iter().filter(|c| taken.pages.pages().all(|b| c.pages.contains(b))).collect();
        assert_eq!(mine.len(), 1, "the claim stays in flight: {:?}", m.in_flight);
        assert!(taken.pages.pages().all(|b| !manifest_of("m3_idx").free.contains(b)), "not freed by a manifest write");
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
        scope.pruned(0);
        let small = vec![1u8; 100 << 10];
        std::hint::black_box(&small);
        drop(small);
        assert!(scope.peak() >= 1 << 20, "peak {} lost the first phase", scope.peak());
    }

    /// I38 (F18): the Rust heap a mapping retains is its header's metadata, reported apart from
    /// its mapped bytes, and the bound is tight: two segments whose 200 fields carry 1.5 KiB
    /// analyzer texts each retain what `metadata_bytes` says, within 16 KiB for both slots' own
    /// bookkeeping.
    #[pg_test]
    fn mappings_report_retained_heap() {
        wide_index("mr", 200, 2, 20);
        let rel = open_named("mr_idx");
        crate::view::forget(&rel);
        let before = crate::measure::live_heap();
        assert!(Spi::get_one::<i64>("SELECT count(*) FROM mr WHERE body ==> 'w1'").unwrap().unwrap() > 0);
        let (n, mapped, meta) = Spi::get_three::<i64, i64, i64>("SELECT slots, mapped_bytes, metadata_bytes FROM bitbm25.measure_mappings('mr_idx'::regclass)").unwrap();
        let (n, mapped, meta) = (n.unwrap(), mapped.unwrap(), meta.unwrap());
        assert_eq!(n, 2);
        let total: u64 = manifest_of("mr_idx").segments.iter().map(|s| s.chain.bytes).sum();
        assert_eq!(mapped as u64, total);
        assert!(meta > 256 << 10, "wide headers: metadata {meta}");
        let grew = crate::measure::live_heap().saturating_sub(before) as i64;
        assert!(grew >= meta && grew <= meta + (16 << 10), "the mappings retain their metadata: grew {grew}, metadata {meta}");
    }

    // ---- fix round 1 ----

    /// The metadata every segment's header of `index` opens to (A3), from its cache file.
    fn headers(index: &str) -> u64 {
        let rel = open_named(index);
        let inc = meta_of(index).incarnation;
        manifest_of(index).segments.iter().map(|e| bitbm25::Segment::metadata_bytes(&std::fs::read(crate::cache::segment_path(&rel, inc, e)).unwrap()).unwrap()).sum()
    }

    fn probes() -> u64 {
        crate::cache::PROBES.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn checksummed() -> u64 {
        crate::cache::CHECKSUMMED.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Planning's own cost at the manifest's size now, and FIXED_BYTES.
    fn planning_floor(index: &str) -> u64 {
        (K_READ + K_PLAN) * manifest_bytes_of(index) + FIXED_BYTES
    }

    /// The admitted run of `index` under `budget`, merged through `merge_run` (the merge lock held).
    fn merge_admitted(index: &str, budget: u64) -> Option<Outcome> {
        let (p, prepared) = plan_of(index, budget);
        let Planned::Runs { admitted: Some((_, admission)), .. } = p else { return None };
        let rel = open_named(index);
        let desc = crate::descriptor::read_descriptor(&rel, &meta_of(index));
        let guard = merge_lock(&rel, true).unwrap();
        let (o, _) = merge_run(&rel, &desc, prepared.unwrap(), &admission, &guard);
        drop(guard);
        Some(o)
    }

    /// 190 stop words of 8 encoded bytes: an analyzer text of 1.5 KiB, the most one index
    /// option clause holds (1,536 bytes).
    fn long_stoplist() -> String {
        (0..190).map(|k| format!("w{k:04}")).collect::<Vec<_>>().join(" ")
    }

    /// A table `t` whose index has `paths` jsonb number paths (a field and three columns each),
    /// every field's analyzer text 1.5 KiB, and `n` segments of `rows` rows flushed after them.
    fn wide_index(t: &str, paths: i32, n: usize, rows: usize) {
        Spi::run(&format!("CREATE TABLE {t} (id serial, body text, doc jsonb); CREATE INDEX {t}_idx ON {t} USING bitbm25 (body, doc) WITH (max_mutable_segment_size = 67108864, stopword_list = '{}')", long_stoplist())).unwrap();
        Spi::run(&format!("SELECT bitbm25.test_widen_paths('{t}_idx'::regclass, {paths})")).unwrap();
        for s in 0..n {
            Spi::run(&format!("INSERT INTO {t} (body) SELECT 'w' || (i % 7) || ' s{s} r' || i FROM generate_series(1, {rows}) i")).unwrap();
            flush_all(&format!("{t}_idx"));
        }
    }

    /// F1 (A3): an input's header is admitted from its bytes before anything is built from them.
    /// Two segments whose 1,000 fields each carry 1.5 KiB analyzer texts, under a budget past
    /// planning's cost but short of one header: planning probes a file, builds nothing from it,
    /// and admits nothing.
    #[pg_test]
    fn header_admitted_before_open() {
        wide_index("h", 1000, 2, 20);
        let rel = open_named("h_idx");
        crate::view::forget(&rel);
        let e = manifest_of("h_idx").segments[1].clone();
        let path = crate::cache::segment_path(&rel, meta_of("h_idx").incarnation, &e);
        let header = bitbm25::Segment::metadata_bytes(&std::fs::read(&path).unwrap()).unwrap();
        assert!(header > 2 << 20, "a wide header: {header} bytes");
        let budget = planning_floor("h_idx") + header / 2;
        let before = probes();
        let scope = crate::measure::AttemptScope::open();
        let (p, prepared) = plan_of("h_idx", budget);
        let peak = scope.peak() as u64;
        assert!(prepared.is_none(), "{p:?}");
        assert!(peak < header, "nothing built before its header was admitted: peak {peak}, header {header}");
        assert!(probes() > before, "the header was read from a probe");
    }

    /// F1: a mapping a query left in this backend's slot is the inserter's too: no file opened.
    #[pg_test]
    fn planning_reuses_slots() {
        segments(3, 50);
        crate::view::forget(&open_named("m_idx"));
        assert!(count("w1") > 0); // the query maps every segment
        let before = probes();
        let (p, prepared) = plan_now(1 << 40);
        assert!(matches!(p, Planned::Runs { admitted: Some(_), .. }) && prepared.is_some(), "{p:?}");
        assert_eq!(probes(), before, "the slots' mappings, reused");
    }

    /// F1 (A1, A2): the manifest's decode and the candidates over it, measured, within planning's
    /// charge at 200 entries.
    #[pg_test]
    fn planning_cost_covers_decode() {
        many_segments("d", 200);
        let rel = open_named("d_idx");
        let meta = meta_of("d_idx");
        let scope = crate::measure::AttemptScope::open();
        let entries = crate::page::manifest::read_manifest(&rel, &meta).segments;
        let runs = candidates(&entries, &Groups::all(entries.len()), Some(1 << 30), 0.5, 0, Who::Inserter);
        let peak = scope.peak() as u64;
        std::hint::black_box((&entries, &runs));
        let charge = (K_READ + K_PLAN) * meta.manifest.bytes;
        assert!(peak <= charge, "decode and candidates peaked at {peak}, charged {charge} ({} entries, {} bytes)", entries.len(), meta.manifest.bytes);
    }

    /// A table `t` whose index holds `n` one-row segments.
    fn many_segments(t: &str, n: usize) {
        Spi::run(&format!("CREATE TABLE {t} (id serial, body text); CREATE INDEX {t}_idx ON {t} USING bitbm25 (body) WITH (max_mutable_segment_size = 67108864)")).unwrap();
        for s in 0..n {
            Spi::run(&format!("INSERT INTO {t} (body) VALUES ('w s{s}')")).unwrap();
            flush_all(&format!("{t}_idx"));
        }
    }

    /// F1 (A1, A2): the encoded manifest is admitted before it is decoded: under a budget one
    /// byte short of planning's cost at 200 entries, planning decodes nothing (its heap peak far
    /// under the decode's own).
    #[pg_test]
    fn manifest_admitted_before_decode() {
        many_segments("md", 200);
        let rel = open_named("md_idx");
        let meta = meta_of("md_idx");
        let desc = crate::descriptor::read_descriptor(&rel, &meta);
        let scope = crate::measure::AttemptScope::open();
        let m = crate::page::manifest::read_manifest(&rel, &meta);
        let decode = scope.peak();
        drop(m);
        drop(scope);
        let budget = (K_READ + K_PLAN) * meta.manifest.bytes + FIXED_BYTES - 1;
        let scope = crate::measure::AttemptScope::open();
        let (p, _) = plan(&rel, &desc, &meta, budget, never);
        let peak = scope.peak();
        assert!(matches!(p, Planned::Deferred(PlanningRefused::OverBudget { .. })), "{p:?}");
        assert!(peak < decode / 4, "planning's peak {peak} against the decode's {decode}: decoded before it was admitted");
    }

    /// The range each segment of `index` lies in (None: it spans ranges), from verified parts.
    fn ranges_of(index: &str) -> Vec<Option<u16>> {
        let rel = open_named(index);
        let v = crate::view::open_view(&rel);
        let r = v.desc.ranges.clone().expect("ranges");
        let cols = v.desc.key_columns();
        v.parts.iter().map(|p| r.place(&cols.iter().map(|&c| p.segment.column_bounds(c as u16)).collect::<Vec<_>>())).collect()
    }

    /// A partitioned table `t`: 6,400 rows over 64 tenants, four ranges, then `rounds` flushes
    /// alternating between the first range's tenants and the last's.
    fn interleaved(t: &str, rounds: usize) {
        Spi::run(&format!(
            "CREATE TABLE {t} (id int, tenant int, body text);
             INSERT INTO {t} SELECT i, i % 64, 'w' || (i % 7) || ' t' || (i % 300) FROM generate_series(1, 6400) i;
             CREATE INDEX {t}_idx ON {t} USING bitbm25 (body, tenant) WITH (partition_by = 'tenant', max_mutable_segment_size = 67108864)"
        ))
        .unwrap();
        for k in 0..rounds {
            let base = if k % 2 == 0 { 0 } else { 48 };
            let from = 10_000 + k * 100;
            Spi::run(&format!("INSERT INTO {t} SELECT i, {base} + i % 16, 'w' || (i % 7) || ' n' || i FROM generate_series({from}, {from} + 49) i")).unwrap();
            flush_all(&format!("{t}_idx"));
        }
    }

    /// F3: under partition_by the inserter groups by verified bounds, as VACUUM does: no run it
    /// would merge spans two ranges.
    #[pg_test]
    fn grouping_uses_verified_bounds() {
        interleaved("pi", 6);
        let placed = ranges_of("pi_idx");
        assert!(placed.iter().all(Option::is_some), "each flushed segment within one range: {placed:?}");
        let (p, _) = plan_of("pi_idx", 1 << 40);
        let Planned::Runs { runs, admitted, .. } = p else { panic!("{p:?}") };
        let open: Vec<&Run> = runs.iter().filter(|r| r.rejected.is_none()).collect();
        assert!(!open.is_empty() && admitted.is_some(), "{runs:?}");
        for r in open {
            let first = placed[r.members[0]];
            assert!(r.members.iter().all(|&i| placed[i] == first), "run {:?} spans ranges: {:?}", r.members, r.members.iter().map(|&i| placed[i]).collect::<Vec<_>>());
        }
        // VACUUM's grouping, over a file whose bytes are another range's segment: rebuilt first,
        // so its merges stay within ranges too
        let rel = open_named("pi_idx");
        let m = manifest_of("pi_idx");
        let n = m.segments.len();
        let inc = meta_of("pi_idx").incarnation;
        std::fs::copy(crate::cache::segment_path(&rel, inc, &m.segments[n - 2]), crate::cache::segment_path(&rel, inc, &m.segments[n - 1])).unwrap();
        crate::view::forget(&rel);
        crate::test_helpers::cleanup("pi_idx");
        let after = ranges_of("pi_idx");
        assert!(after.iter().all(Option::is_some), "every segment within one range after VACUUM: {after:?}");
    }

    /// F4: the inserter's cap is min(4 × flush_bytes, max_merged_segment_size × 1024): two 3 MiB
    /// segments at a 1 MiB flush threshold are not one run.
    #[pg_test]
    fn insert_cap_splits() {
        Spi::run("CREATE TABLE c3 (id serial, body text); CREATE INDEX c3_idx ON c3 USING bitbm25 (body) WITH (max_mutable_segment_size = 67108864)").unwrap();
        for s in 0..2u64 {
            Spi::run(&format!("INSERT INTO c3 (body) SELECT bitbm25.test_entropy_text({s} * 100000 + i, 1024) FROM generate_series(1, 3000) i")).unwrap();
            flush_all("c3_idx");
        }
        let m = manifest_of("c3_idx");
        assert!(m.segments.iter().all(|e| e.chain.bytes > 2 << 20), "{:?}", m.segments.iter().map(|e| e.chain.bytes).collect::<Vec<_>>());
        Spi::run("ALTER INDEX c3_idx SET (max_mutable_segment_size = 1048576)").unwrap();
        let (p, prepared) = plan_of("c3_idx", 1 << 40);
        let Planned::Runs { runs, admitted, .. } = p else { panic!("{p:?}") };
        assert!(runs.iter().all(|r| r.members.len() < 2), "no run of both, refused or not: past 4 MiB: {runs:?}");
        assert!(admitted.is_none() && prepared.is_none());
    }

    /// F4: with no max_merged_segment_size the output's limit is the insert cap, never twice the
    /// inputs: two small segments merged under 1,000 new paths (a far wider output) merge.
    #[pg_test]
    fn run_not_refused_for_twice_inputs() {
        Spi::run("CREATE TABLE tw (id serial, body text, doc jsonb); CREATE INDEX tw_idx ON tw USING bitbm25 (body, doc) WITH (max_mutable_segment_size = 67108864)").unwrap();
        for s in 0..2 {
            Spi::run(&format!("INSERT INTO tw (body) SELECT 'w s{s} r' || i FROM generate_series(1, 3) i")).unwrap();
            flush_all("tw_idx");
        }
        Spi::run("SELECT bitbm25.test_widen_paths('tw_idx'::regclass, 1000)").unwrap();
        assert_eq!(merge_admitted("tw_idx", 1 << 40), Some(Outcome::Merged));
        assert_eq!(manifest_of("tw_idx").segments.len(), 1);
    }

    /// F5: `over` keeps only runs whose inputs are all still current: many flushes, each refused
    /// at its bound, leave no more remembered runs than the manifest has candidates.
    #[pg_test]
    fn rejections_bounded_after_flushes() {
        segments(2, 200);
        let oid = open_named("m_idx").oid();
        let mut refused = 0;
        for k in 0..12 {
            Spi::run(&format!("INSERT INTO m (body) SELECT 'w' || (i % 7) || ' k{k} r' || i FROM generate_series(1, 200) i")).unwrap();
            flush_all("m_idx");
            let (p, _) = plan_now(planning_floor("m_idx") + headers("m_idx") + 1024);
            let Planned::Runs { runs, .. } = p else { panic!("{p:?}") };
            refused = runs.iter().filter(|r| r.rejected == Some(Reason::OverBudget)).count();
        }
        assert!(refused > 0);
        let kept = REJECTIONS.with(|r| r.borrow().over_count(oid));
        assert!(kept <= refused, "{kept} remembered over {refused} current refusals");
    }

    /// F5: an affordable older pair behind 32 remembered over-budget pairs is reached: remembered
    /// refusals are answered before any file is opened, so the map limit isn't spent on them.
    #[pg_test]
    fn older_pair_reached() {
        Spi::run("CREATE TABLE op (id serial, body text); CREATE INDEX op_idx ON op USING bitbm25 (body) WITH (max_mutable_segment_size = 67108864)").unwrap();
        for s in 0..66 {
            Spi::run(&format!("INSERT INTO op (body) SELECT 'w' || (i % 7) || ' s{s} r' || i || ' ' || md5(i::text) FROM generate_series(1, 600) i")).unwrap();
            flush_all("op_idx");
        }
        let m = manifest_of("op_idx");
        let avg = m.segments.iter().map(|e| e.chain.bytes).sum::<u64>() / 66;
        let kb = (avg * 5 / 2).div_ceil(1024).max(64);
        assert!(avg * 3 > kb * 1024 && avg * 2 < kb * 1024, "segments of {avg} bytes, cap {kb} kB: pairs");
        Spi::run(&format!("ALTER INDEX op_idx SET (max_mutable_segment_size = 67108864, max_merged_segment_size = {kb})")).unwrap();
        let rel = open_named("op_idx");
        let meta = meta_of("op_idx");
        let desc = crate::descriptor::read_descriptor(&rel, &meta);
        let runs = candidates(&m.segments, &Groups::all(66), Some(kb * 1024), 0.5, 0, Who::Inserter);
        let open: Vec<&Run> = runs.iter().filter(|r| r.rejected.is_none()).collect();
        assert_eq!(open.len(), 33, "{runs:?}");
        assert!(open.iter().all(|r| r.members.len() == 2));
        // a previous attempt refused the newest 32
        REJECTIONS.with(|r| {
            let mut r = r.borrow_mut();
            r.planned(rel.oid());
            for run in &open[..32] {
                r.over(RejectionKey::of(rel.oid(), meta.incarnation, &m.segments, run, desc.id()), u64::MAX / 4, 0);
            }
        });
        crate::view::forget(&rel);
        let (p, prepared) = plan_of("op_idx", 1 << 40);
        let Planned::Runs { runs, admitted: Some((k, _)), .. } = p else { panic!("the older pair was not reached: {p:?}") };
        assert_eq!(runs[k].members, open[32].members);
        assert!(prepared.is_some());
    }

    /// F6 (Codex I1): a header-valid cache file of another segment, under an entry with an
    /// exclusion, is verified, rebuilt and used by VACUUM's paths, never refused as the wrong
    /// segment's exclusion.
    #[pg_test]
    fn foreign_file_under_exclusion_rebuilt() {
        segments(2, 20);
        let dead: HashSet<u64> = row_ids("m", "id <= 3").into_iter().collect();
        bulk_delete("m_idx", &dead);
        let m = manifest_of("m_idx");
        assert!(m.segments[0].exclusion.is_some());
        let rel = open_named("m_idx");
        let inc = meta_of("m_idx").incarnation;
        let (pa, pb) = (crate::cache::segment_path(&rel, inc, &m.segments[0]), crate::cache::segment_path(&rel, inc, &m.segments[1]));
        std::fs::copy(&pb, &pa).unwrap();
        crate::view::forget(&rel);
        let more: HashSet<u64> = row_ids("m", "id between 4 and 5").into_iter().collect();
        let (_, _, removed) = bulk_delete("m_idx", &more);
        assert_eq!(removed as usize, more.len());
        let seg = bitbm25::Segment::open(&pa).unwrap();
        assert_eq!(seg.checksum(&|| false).unwrap(), (m.segments[0].chain.bytes, m.segments[0].header_crc), "rebuilt from its pages");
        crate::view::forget(&rel);
        crate::test_helpers::cleanup("m_idx");
    }

    /// F6: VACUUM verifies only what it uses: a cleanup with nothing to merge checksums nothing,
    /// and a file a VACUUM builds is verified by its own build, never read again.
    #[pg_test]
    fn vacuum_verification_scoped() {
        segments(3, 20);
        crate::test_helpers::cleanup("m_idx");
        assert_eq!(manifest_of("m_idx").segments.len(), 1, "merged");
        let rel = open_named("m_idx");
        crate::view::forget(&rel);
        let before = checksummed();
        crate::test_helpers::cleanup("m_idx");
        assert_eq!(checksummed(), before, "nothing to merge: nothing read");
        // the file gone: the bulk delete builds it and uses that build's mapping, verified
        let e = manifest_of("m_idx").segments[0].clone();
        let inc = meta_of("m_idx").incarnation;
        std::fs::remove_file(crate::cache::segment_path(&rel, inc, &e)).unwrap();
        crate::view::forget(&rel);
        let dead: HashSet<u64> = row_ids("m", "id <= 2").into_iter().collect();
        let before = checksummed();
        bulk_delete("m_idx", &dead);
        assert_eq!(checksummed(), before, "a file VACUUM built is not read again");
        assert_eq!(crate::view::slot_state(&rel, inc, e.chain.chain_id).map(|s| s.0), Some(true), "and its slot is verified");
        // a fresh backend's bulk delete reads each segment's file once, and nothing else
        crate::view::forget(&rel);
        let total: u64 = manifest_of("m_idx").segments.iter().map(|s| s.chain.bytes).sum();
        let dead: HashSet<u64> = row_ids("m", "id <= 4").into_iter().collect();
        let before = checksummed();
        bulk_delete("m_idx", &dead);
        assert_eq!(checksummed() - before, total, "the bulk delete reads every segment once");
    }

    /// F12 (C4): an engine OutOfMemory without a payload is PostgreSQL's `out of memory`, and a
    /// full disk is `disk full`.
    #[pg_test]
    fn engine_kinds_mapped() {
        assert_eq!(fields("SELECT bitbm25.test_raise_engine('out_of_memory')")[0], "53200");
        assert_eq!(fields("SELECT bitbm25.test_raise_engine('storage_full')")[0], "53100");
    }

    /// F14 (Codex M1): an attempt's scope never resets the outer heap scope's peak.
    #[pg_test]
    fn attempt_scope_keeps_outer_peak() {
        Spi::run("SELECT bitbm25.measure_heap_scope(true)").unwrap();
        let live = crate::measure::live_heap() as i64;
        let big = vec![1u8; 4 << 20];
        std::hint::black_box(&big);
        drop(big);
        let _scope = crate::measure::AttemptScope::open();
        let peak = Spi::get_one::<i64>("SELECT peak FROM bitbm25.measure_heap_scope(false)").unwrap().unwrap();
        assert!(peak >= live + (4 << 20), "the outer peak {peak} lost what it saw (live {live})");
    }

    /// F13 (I6): VACUUM still merges (positive control).
    #[pg_test]
    fn merge_all_still_merges() {
        segments(3, 20);
        crate::test_helpers::cleanup("m_idx");
        assert!(manifest_of("m_idx").segments.len() < 3);
        assert_eq!(count("w1"), Spi::get_one::<i64>("SELECT count(*) FROM m WHERE body LIKE 'w1 %'").unwrap().unwrap());
    }

    fn rows_of(index: &str) -> Vec<(u64, u64)> {
        manifest_of(index).segments.iter().map(|e| (e.rows, e.excluded)).collect()
    }

    /// F13 (I6): VACUUM's dynamic count, an all-dead run and a skipped run give W0's merges and
    /// final manifest (vacuum.rs at 344dcb8, worked through by hand below).
    #[pg_test]
    fn merge_all_dynamic_kept() {
        // target_segment_count 4 over six equal segments: W0 merges the newest three (6 + 1 − 4),
        // then the four left form one plan run that trimming leaves under two members: done
        Spi::run("CREATE TABLE dk (id serial, body text); CREATE INDEX dk_idx ON dk USING bitbm25 (body) WITH (max_mutable_segment_size = 67108864, target_segment_count = 4)").unwrap();
        for s in 0..6 {
            Spi::run(&format!("INSERT INTO dk (body) SELECT 'w s{s} r' || i FROM generate_series(1, 20) i")).unwrap();
            flush_all("dk_idx");
        }
        crate::test_helpers::cleanup("dk_idx");
        assert_eq!(rows_of("dk_idx"), vec![(20, 0), (20, 0), (20, 0), (60, 0)]);
        // an all-dead run: the newest two's rows all deleted; W0 drops that run, merging nothing
        segments_in("ad", 3, 20);
        let dead: HashSet<u64> = row_ids("ad", "id > 20").into_iter().collect();
        bulk_delete("ad_idx", &dead);
        crate::test_helpers::cleanup("ad_idx");
        let left = rows_of("ad_idx");
        assert_eq!(left.iter().map(|r| r.0 - r.1).sum::<u64>(), 20, "{left:?}");
        assert!(left.iter().all(|r| r.0 > r.1), "no all-dead segment left: {left:?}");
        // a skipped run: W0's admission (memory_needed over maintenance_work_mem) leaves it, and
        // the loop ends with the manifest as it was
        segments_in("sk", 3, 200);
        let before = rows_of("sk_idx");
        Spi::run("SET maintenance_work_mem = '64kB'").unwrap();
        crate::test_helpers::cleanup("sk_idx");
        Spi::run("RESET maintenance_work_mem").unwrap();
        assert_eq!(rows_of("sk_idx"), before);
    }

    /// F13 (I6, owner item 5): on the wide case at 64 MB, VACUUM merges exactly what W0's
    /// unprepared admission merges, while the inserter's admission refuses it; prints the
    /// allocator's measured peak.
    #[pg_test]
    fn vacuum_admission_unchanged() {
        Spi::run("CREATE TABLE wv (id serial, body text, doc jsonb); CREATE INDEX wv_idx ON wv USING bitbm25 (body, doc) WITH (max_mutable_segment_size = 67108864)").unwrap();
        for s in 0..2 {
            Spi::run(&format!("INSERT INTO wv (body) SELECT 'w' || (i % 7) || ' s{s} r' || i FROM generate_series(1, 10000) i")).unwrap();
            flush_all("wv_idx");
        }
        Spi::run("SELECT bitbm25.test_widen_paths('wv_idx'::regclass, 1000)").unwrap();
        Spi::run("SET maintenance_work_mem = '64MB'").unwrap();
        let rel = open_named("wv_idx");
        let v = crate::view::open_view(&rel);
        let w0 = bitbm25::Merge::in_schema(std::sync::Arc::new(v.desc.engine_schema()), v.parts.clone()).unwrap().memory_needed() as u64;
        let w0_merges = w0 <= 64 << 20;
        let (p, _) = plan_of("wv_idx", budget());
        assert!(matches!(&p, Planned::Deferred(_)) || matches!(&p, Planned::Runs { admitted: None, .. }), "the inserter refuses it: {p:?}");
        drop(v);
        Spi::run("SELECT bitbm25.measure_heap_scope(true)").unwrap();
        crate::test_helpers::cleanup("wv_idx");
        let peak = Spi::get_one::<i64>("SELECT peak - live FROM bitbm25.measure_heap_scope(false)").unwrap().unwrap();
        Spi::run("RESET maintenance_work_mem").unwrap();
        pgrx::log!("vacuum_admission_unchanged: W0 memory_needed {w0}, merges {w0_merges}, VACUUM's measured peak above live {peak}");
        assert_eq!(manifest_of("wv_idx").segments.len(), if w0_merges { 1 } else { 2 }, "VACUUM merges what W0 merges");
    }

    /// F13 (C13): a slot's verified mapping outlives its file's replacement; once evicted, the
    /// replacement (one payload byte changed, header intact) is mapped again, checksummed and
    /// found damaged: the inserter's open returns Damaged and the file is removed.
    #[pg_test]
    fn verified_open_finds_damaged_payload() {
        segments(2, 20);
        let rel = open_named("m_idx");
        let inc = meta_of("m_idx").incarnation;
        let e = manifest_of("m_idx").segments[0].clone();
        crate::view::forget(&rel);
        let Opened::Verified(v1) = crate::view::open_verified(&rel, inc, &e, Build::WaitForBuilder, &|| false) else { panic!("not verified") };
        Spi::run(&format!("SELECT bitbm25.test_replace_cache_file('m_idx'::regclass, {}, {}, NULL, NULL)", e.chain.chain_id, e.chain.bytes - 64)).unwrap();
        let Opened::Verified(again) = crate::view::open_verified(&rel, inc, &e, Build::WaitForBuilder, &|| false) else { panic!("the slot's mapping") };
        assert_eq!(again.token(), v1.token(), "the old verified mapping still serves");
        crate::view::forget(&rel);
        assert!(matches!(crate::view::open_verified(&rel, inc, &e, Build::WaitForBuilder, &|| false), Opened::Damaged), "the replacement is damaged");
        assert!(!crate::cache::segment_path(&rel, inc, &e).exists(), "and removed");
    }

    /// F13 (C15): one row's stored id rewritten to another row's: the bulk delete's verification
    /// finds it, rebuilds the file, and excludes exactly the deleted row; the rewritten row is
    /// still found by its terms.
    #[pg_test]
    fn bulk_delete_rewritten_id() {
        segments(1, 1000);
        let row = |id: i32| row_ids("m", &format!("id = {id}"))[0];
        let (r17, r900) = (row(17), row(900));
        let e = manifest_of("m_idx").segments[0].clone();
        Spi::run(&format!("SELECT bitbm25.test_replace_cache_file('m_idx'::regclass, {}, 0, {r17}, {r900})", e.chain.chain_id)).unwrap();
        crate::view::forget(&open_named("m_idx"));
        Spi::run("DELETE FROM m WHERE id = 900").unwrap();
        let dead: HashSet<u64> = [r900].into_iter().collect();
        let (_, _, removed) = bulk_delete("m_idx", &dead);
        assert_eq!(removed, 1.0);
        assert_eq!(count("r17"), 1, "row 17 is found by its terms");
        assert_eq!(count("r900"), 0);
        let ex = manifest_of("m_idx").segments[0].excluded;
        assert_eq!(ex, 1);
    }

    /// A table `pf` like `p` at the smallest flush threshold: `FLUSHING_INSERT` crosses it, so
    /// the INSERT itself flushes analyzed rows (`add_pending` at flush time).
    fn flushing_rows() {
        Spi::run("CREATE TABLE pf (id serial, a text, b text, c text); CREATE INDEX pf_idx ON pf USING bitbm25 (a, b, c) WITH (max_mutable_segment_size = 131072, pending_analyzed = true, positions = true)").unwrap();
    }

    const FLUSHING_INSERT: &str = "INSERT INTO pf (a, b, c) SELECT 'alpha ' || i, 'beta ' || (i % 3), 'gamma delta ' || i FROM generate_series(1, 4000) i";

    /// The (pass, site) pairs a flushing INSERT reaches, from the engine's counts of its runs.
    fn flush_reached() -> Vec<(&'static str, &'static str)> {
        let before = manifest_of("pf_idx").segments.len();
        Spi::run(FLUSHING_INSERT).unwrap();
        assert!(manifest_of("pf_idx").segments.len() > before, "the INSERT flushed");
        bitbm25::oracle::reservation_counts().into_iter().filter(|c| c.2 > 0).map(|c| (c.0, c.1)).collect()
    }

    /// F16 (I11, I20, M4): a reservation refused in any pass a flushing INSERT reaches is
    /// PostgreSQL's `out of memory` (53200) for the INSERT, and with the setting reset it succeeds.
    #[pg_test]
    fn pending_flush_oom_is_53200() {
        flushing_rows();
        let pairs = flush_reached();
        assert!(pairs.iter().any(|p| p.0 == "pass1") && pairs.iter().any(|p| p.0 == "pass2"), "{pairs:?}");
        for (pass, site) in &pairs {
            Spi::run(&format!("SET bitbm25.test_fail_reservation = '{pass}:{site}:1'")).unwrap();
            let f = fields(FLUSHING_INSERT);
            assert_eq!(f[0], "53200", "{pass}:{site}: {f:?}");
            Spi::run("RESET bitbm25.test_fail_reservation").unwrap();
        }
        Spi::run(FLUSHING_INSERT).unwrap();
    }

    /// F16 (I11, I20, M4): a cancel at a poll of any pass a flushing INSERT reaches ends the
    /// INSERT as a cancel (57014), not as corruption.
    #[pg_test]
    fn pending_flush_cancels() {
        flushing_rows();
        let pairs = flush_reached();
        let passes: HashSet<&str> = pairs.iter().map(|p| p.0).collect();
        for pass in ["check", "pass1", "pass2"].into_iter().filter(|p| passes.contains(p)) {
            Spi::run(&format!("SET bitbm25.test_cancel_in_expansion = '{pass}:1'")).unwrap();
            assert_eq!(sqlstate_with_cancel(FLUSHING_INSERT), "57014", "{pass}");
            Spi::run("RESET bitbm25.test_cancel_in_expansion").unwrap();
        }
        Spi::run(FLUSHING_INSERT).unwrap();
    }

    /// The 66-segment index `op` of `older_pair_reached`, capped at about 2.5 segments.
    fn pairs_index(t: &str) -> u64 {
        Spi::run(&format!("CREATE TABLE {t} (id serial, body text); CREATE INDEX {t}_idx ON {t} USING bitbm25 (body) WITH (max_mutable_segment_size = 67108864)")).unwrap();
        for s in 0..66 {
            Spi::run(&format!("INSERT INTO {t} (body) SELECT 'w' || (i % 7) || ' s{s} r' || i || ' ' || md5(i::text) FROM generate_series(1, 600) i")).unwrap();
            flush_all(&format!("{t}_idx"));
        }
        let m = manifest_of(&format!("{t}_idx"));
        let avg = m.segments.iter().map(|e| e.chain.bytes).sum::<u64>() / 66;
        let kb = (avg * 5 / 2).div_ceil(1024).max(64);
        Spi::run(&format!("ALTER INDEX {t}_idx SET (max_merged_segment_size = {kb})")).unwrap();
        kb * 1024
    }

    /// F5: an attempt that reaches a limit (here twice the cap examined, each pair refused at its
    /// bound) is deferred, the limit named, not `no_run`; and its misses stay for the next.
    #[pg_test]
    fn limit_defers() {
        let cap = pairs_index("ld");
        let (p, prepared) = plan_of("ld_idx", planning_floor("ld_idx") + (1 << 20));
        let Planned::Runs { runs, admitted: None, limit, .. } = p else { panic!("{p:?}") };
        assert!(prepared.is_none());
        assert_eq!(limit, Some(Limit::Examined), "{runs:?}");
        let looked = runs.iter().filter(|r| r.rejected == Some(Reason::OverBudget)).count();
        assert!(looked > 0 && looked < runs.len(), "stopped within the candidates: {looked} of {}", runs.len());
        assert!(looked as u64 * 2 <= examine_budget(cap) / (cap / 3), "each refusal paid its examination");
    }

    /// F2: the bridge's output buffer is charged: on the wide case (1,000 new paths over two small
    /// segments) `test_merge_run`'s measured heap peak stays within its estimate and FIXED_BYTES.
    #[pg_test]
    fn wide_schema_over_budget() {
        Spi::run("CREATE TABLE ws (id serial, body text, doc jsonb); CREATE INDEX ws_idx ON ws USING bitbm25 (body, doc) WITH (max_mutable_segment_size = 67108864)").unwrap();
        for s in 0..2 {
            Spi::run(&format!("INSERT INTO ws (body) SELECT 'w' || (i % 7) || ' s{s} r' || i FROM generate_series(1, 2000) i")).unwrap();
            flush_all("ws_idx");
        }
        Spi::run("SELECT bitbm25.test_widen_paths('ws_idx'::regclass, 1000)").unwrap();
        let ids: Vec<String> = manifest_of("ws_idx").segments.iter().map(|e| e.chain.chain_id.to_string()).collect();
        // the output limit: this index's insert cap, 4 × its 64 MiB flush threshold
        let cap: u64 = 256 << 20;
        let run = |budget: u64| {
            let r = Spi::get_three::<String, i64, i64>(&format!("SELECT outcome, chain_ids_taken, estimate FROM bitbm25.test_merge_run('ws_idx'::regclass, ARRAY[{}]::int8[], false, {budget}, {cap})", ids.join(","))).unwrap();
            (r.0.unwrap(), r.1.unwrap(), r.2.unwrap() as u64)
        };
        let (o, taken, estimate) = run(1);
        assert_eq!((o.as_str(), taken), ("no_run", 0));
        assert!(estimate > cap, "the bridge's buffer (the cap) is in it: {estimate}");
        assert_eq!(run(estimate + FIXED_BYTES - 1).0, "no_run");
        let r = Spi::get_three::<String, i64, i64>(&format!("SELECT outcome, estimate, heap_peak FROM bitbm25.test_merge_run('ws_idx'::regclass, ARRAY[{}]::int8[], false, {}, {cap})", ids.join(","), estimate + FIXED_BYTES)).unwrap();
        let (outcome, admitted, peak) = (r.0.unwrap(), r.1.unwrap() as u64, r.2.unwrap() as u64);
        assert_eq!((outcome.as_str(), admitted), ("merged", estimate));
        assert!(peak <= estimate + FIXED_BYTES, "heap peak {peak} past the estimate {estimate} + FIXED_BYTES");
    }

    /// F7: a checksum the stop cut short is never taken for verified: planning returns
    /// Interrupted, and leaves the slot unverified.
    #[pg_test]
    fn stopped_checksum_not_verified() {
        segments(2, 20);
        let rel = open_named("m_idx");
        crate::view::forget(&rel);
        fn always() -> bool {
            true
        }
        let meta = meta_of("m_idx");
        let desc = crate::descriptor::read_descriptor(&rel, &meta);
        let (p, prepared) = plan(&rel, &desc, &meta, 1 << 40, always);
        assert!(matches!(p, Planned::Interrupted), "{p:?}");
        assert!(prepared.is_none());
        for e in manifest_of("m_idx").segments {
            assert_ne!(crate::view::slot_state(&rel, meta.incarnation, e.chain.chain_id).map(|s| s.0), Some(true), "nothing verified");
        }
    }

    /// F11: planning polls its stop every 64 manifest entries and every 64 candidates, before
    /// any probe: over 100 entries (every one a remembered miss, so a barrier and a candidate of
    /// its own), a stop that says stop at its second call is asked once in grouping (entry 63)
    /// and once in the candidates (run 63), and ends the plan as Interrupted with no file opened.
    #[pg_test]
    fn planning_polls_entries() {
        many_segments("pp", 100);
        thread_local! { static CALLS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) }; }
        fn second() -> bool {
            CALLS.with(|c| c.set(c.get() + 1));
            CALLS.with(|c| c.get()) >= 2
        }
        let rel = open_named("pp_idx");
        let meta = meta_of("pp_idx");
        let desc = crate::descriptor::read_descriptor(&rel, &meta);
        REJECTIONS.with(|r| {
            let mut r = r.borrow_mut();
            for e in manifest_of("pp_idx").segments {
                r.miss(rel.oid(), meta.incarnation, e.chain.chain_id);
            }
        });
        let before = probes();
        let (p, _) = plan(&rel, &desc, &meta, 1 << 40, second);
        assert!(matches!(p, Planned::Interrupted), "{p:?}");
        assert_eq!(CALLS.with(|c| c.get()), 2);
        assert_eq!(probes(), before);
    }

    /// F12: the output past its limit is `output_over_cap` by its refusal id; a run whose output
    /// fits merges under the same limit.
    #[pg_test]
    fn scratch_limit_by_id() {
        segments(2, 2000);
        let ids: Vec<String> = manifest_of("m_idx").segments.iter().map(|e| e.chain.chain_id.to_string()).collect();
        let arr = format!("ARRAY[{}]::int8[]", ids.join(","));
        let over = Spi::get_one::<String>(&format!("SELECT outcome FROM bitbm25.test_merge_run('m_idx'::regclass, {arr}, false, 1::int8 << 40, 4096)")).unwrap().unwrap();
        assert_eq!(over, "output_over_cap");
        assert_eq!(manifest_of("m_idx").segments.len(), 2);
        assert!(meta_of("m_idx").in_flight.is_empty(), "nothing claimed");
        let ok = Spi::get_one::<String>(&format!("SELECT outcome FROM bitbm25.test_merge_run('m_idx'::regclass, {arr}, false, 1::int8 << 40, 1::int8 << 30)")).unwrap().unwrap();
        assert_eq!(ok, "merged");
    }

    /// F12: an assembly error that is not the limit (a real full disk) is raised as a disk error,
    /// never `output_over_cap`.
    #[pg_test]
    fn storage_full_is_disk_error() {
        let e = std::io::Error::new(std::io::ErrorKind::StorageFull, "No space left on device");
        assert_eq!(assemble_failure(&e), AssembleFailure::Raise);
    }

    /// F14 (Codex M1): pruning lowers the attempt's base by the bytes it freed of what was live
    /// before the attempt, and freed caches never credit the attempt; an allocation the attempt
    /// made before pruning and still holds after it stays counted in the next phase (a base reset
    /// to the live heap at pruning would drop it).
    #[pg_test]
    fn attempt_scope_prunes_base() {
        let held = vec![1u8; 2 << 20];
        std::hint::black_box(&held);
        let mut scope = crate::measure::AttemptScope::open();
        let kept = vec![1u8; 4 << 20]; // the attempt's own, live across pruning
        std::hint::black_box(&kept);
        drop(held); // a cache freed by pruning
        scope.pruned(2 << 20);
        let mine = vec![1u8; 3 << 20];
        std::hint::black_box(&mine);
        assert!(scope.peak() >= 7 << 20, "the attempt's 4 MiB kept across pruning and 3 MiB after: peak {}", scope.peak());
        drop((mine, kept));
    }

    /// F14 (I18): a slot whose file was replaced at its path is counted unlinked, with its bytes.
    #[pg_test]
    fn mappings_count_unlinked() {
        segments(2, 20);
        let rel = open_named("m_idx");
        crate::view::forget(&rel);
        assert!(count("w1") > 0);
        let e = manifest_of("m_idx").segments[0].clone();
        Spi::run(&format!("SELECT bitbm25.test_replace_cache_file('m_idx'::regclass, {}, 0, NULL, NULL)", e.chain.chain_id)).unwrap();
        let row = Spi::get_two::<i64, i64>("SELECT unlinked, unlinked_bytes FROM bitbm25.measure_mappings('m_idx'::regclass)").unwrap();
        assert_eq!((row.0.unwrap(), row.1.unwrap() as u64), (1, e.chain.bytes));
    }

    // ---- fix round 2 ----

    fn unlinked(index: &str) -> (i64, u64) {
        let row = Spi::get_two::<i64, i64>(&format!("SELECT unlinked, unlinked_bytes FROM bitbm25.measure_mappings('{index}'::regclass)")).unwrap();
        (row.0.unwrap(), row.1.unwrap() as u64)
    }

    /// Codex N7 (I18): a slot's file identity is the mapped file's, taken from the open file it
    /// was mapped from: a file replaced at its path, or removed, between the mapping and the
    /// slot's recording still counts as unlinked.
    #[pg_test]
    fn slot_identity_from_mapped_file() {
        segments(2, 20);
        let rel = open_named("m_idx");
        let total: u64 = manifest_of("m_idx").segments.iter().map(|e| e.chain.bytes).sum();
        fn replace(path: &std::path::Path) {
            let tmp = path.with_extension("swap");
            std::fs::copy(path, &tmp).unwrap();
            std::fs::rename(&tmp, path).unwrap();
        }
        fn remove(path: &std::path::Path) {
            std::fs::remove_file(path).unwrap();
        }
        for (hook, what) in [(replace as fn(&std::path::Path), "replaced"), (remove, "removed")] {
            crate::view::forget(&rel);
            crate::view::BEFORE_PUT_SLOT.with(|h| h.set(Some(hook)));
            assert!(count("w1") > 0);
            crate::view::BEFORE_PUT_SLOT.with(|h| h.set(None));
            assert_eq!(unlinked("m_idx"), (2, total), "{what} between mapping and recording");
        }
    }

    /// Codex N8: `CHECKSUMMED` counts the bytes a checksum read: a stop at its first chunk adds
    /// nothing, a stop after one chunk adds that chunk, and a whole checksum the mapping's length.
    #[pg_test]
    fn checksummed_counts_bytes_read() {
        // 100,000 distinct 32-byte terms: a first segment of two chunks (1.26 MB)
        Spi::run("CREATE TABLE ck (id serial, body text); CREATE INDEX ck_idx ON ck USING bitbm25 (body) WITH (max_mutable_segment_size = 67108864, tokenizer = 'whitespace')").unwrap();
        Spi::run("INSERT INTO ck (body) SELECT md5(i::text) || ' ' || md5((-i)::text) FROM generate_series(1, 50000) i").unwrap();
        flush_all("ck_idx");
        let rel = open_named("ck_idx");
        let meta = meta_of("ck_idx");
        let e = manifest_of("ck_idx").segments[0].clone();
        assert!(e.chain.bytes > 1 << 20, "two chunks at least: {} bytes", e.chain.bytes);
        let seg = crate::cache::ensure(&rel, meta.incarnation, meta.blocks, false, &e, Build::WaitForBuilder);
        let read = |stop: &dyn Fn() -> bool| {
            let before = checksummed();
            let r = crate::cache::checksum_matches(&seg, &e, stop);
            (r, checksummed() - before)
        };
        assert_eq!(read(&|| true), (None, 0), "stopped before its first chunk");
        let calls = std::cell::Cell::new(0);
        let second = || {
            calls.set(calls.get() + 1);
            calls.get() > 1
        };
        assert_eq!(read(&second), (None, 1 << 20), "stopped after its first chunk");
        assert_eq!(read(&|| false), (Some(true), e.chain.bytes), "read whole");
    }

    /// Codex M1: a shrinking realloc that moves holds both blocks at once, and the peak counts
    /// them: System reallocates a 64-byte-aligned block by alloc, copy and free, so shrinking one
    /// from 8 MiB to 4 MiB holds 12 MiB.
    #[pg_test]
    fn moving_shrink_counts_overlap() {
        let scope = crate::measure::AttemptScope::open();
        let (big, small) = (std::alloc::Layout::from_size_align(8 << 20, 64).unwrap(), std::alloc::Layout::from_size_align(4 << 20, 64).unwrap());
        // SAFETY: a block of `big` reallocated to `small`'s size and freed with `small`.
        let (p, q) = unsafe {
            let p = std::alloc::alloc(big);
            assert!(!p.is_null());
            let q = std::alloc::realloc(p, big, small.size());
            assert!(!q.is_null());
            std::alloc::dealloc(q, small);
            (p as usize, q as usize)
        };
        assert_ne!(p, q, "the block moved");
        assert!(scope.peak() >= 12 << 20, "8 MiB and 4 MiB held at once: peak {}", scope.peak());
    }

    /// Codex N9: `test_widen_paths` numbers its paths after the highest it finds: with `p1`
    /// published by a row, widening by one publishes `p2`, two paths in all; asked for more
    /// than the descriptor holds, it refuses.
    #[pg_test]
    fn widen_paths_numbers_after_highest() {
        Spi::run("CREATE TABLE wp (id serial, body text, doc jsonb); CREATE INDEX wp_idx ON wp USING bitbm25 (body, doc)").unwrap();
        Spi::run(r#"INSERT INTO wp (body, doc) VALUES ('a', '{"p1": 1}')"#).unwrap();
        let paths = || {
            let rel = open_named("wp_idx");
            crate::descriptor::read_descriptor(&rel, &meta_of("wp_idx")).paths.iter().map(|p| p.path.join(".")).collect::<Vec<_>>()
        };
        assert_eq!(paths(), ["p1"]);
        Spi::run("SELECT bitbm25.test_widen_paths('wp_idx'::regclass, 1)").unwrap();
        assert_eq!(paths(), ["p1", "p2"]);
        let f = fields(&format!("SELECT bitbm25.test_widen_paths('wp_idx'::regclass, {})", crate::row::MAX_JSON_PATHS - 1));
        assert!(f[1].contains("test_widen_paths"), "{f:?}");
    }

    /// A table `t` whose index has two int columns (`id`, `n`), 8 bytes a row each, and `n`
    /// segments of `rows` rows (about 42 bytes a row).
    fn columns_index(t: &str, n: usize, rows: usize) {
        Spi::run(&format!("CREATE TABLE {t} (id serial, body text, n int8); CREATE INDEX {t}_idx ON {t} USING bitbm25 (body, id, n) WITH (max_mutable_segment_size = 67108864)")).unwrap();
        for s in 0..n {
            Spi::run(&format!("INSERT INTO {t} (body, n) SELECT 'w' || (i % 7) || ' s{s}', hashtext(i::text)::int8 * 1000003 FROM generate_series(1, {rows}) i")).unwrap();
            flush_all(&format!("{t}_idx"));
        }
    }

    /// The most scratch bytes held at once while `f` runs, above what was held when it began (the
    /// engine's meter).
    fn scratch_peak_after(f: impl FnOnce()) -> u64 {
        bitbm25::take_scratch_peak();
        let base = bitbm25::take_scratch_peak();
        f();
        bitbm25::take_scratch_peak() - base
    }

    /// Codex I6 (F12): the scratch limit, twice the cap, bounds a refused run's scratch apart from
    /// the output limit: the column files (two int columns of 40,000 rows, over 1 MB) are written
    /// before any output byte, so at a 16 KiB cap the scratch limit refuses the run within 32 KiB
    /// of scratch, where the output limit alone lets every column file be written first.
    #[pg_test]
    fn scratch_limit_bounds_refused_run() {
        columns_index("sc", 2, 20000);
        let ids: Vec<String> = manifest_of("sc_idx").segments.iter().map(|e| e.chain.chain_id.to_string()).collect();
        let cap: u64 = 16 << 10;
        let mut outcome = String::new();
        let peak = scratch_peak_after(|| {
            outcome = Spi::get_one::<String>(&format!("SELECT outcome FROM bitbm25.test_merge_run('sc_idx'::regclass, ARRAY[{}]::int8[], false, 1::int8 << 40, {cap})", ids.join(","))).unwrap().unwrap();
        });
        assert_eq!(outcome, "output_over_cap");
        assert!(peak <= scratch_limit(cap), "scratch peaked at {peak} bytes, past twice the cap ({})", scratch_limit(cap));
    }
}
