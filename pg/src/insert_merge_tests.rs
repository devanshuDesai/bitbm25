//! Tests of write-path Task 10: the inserter's merge (`merge_on_insert`), one attempt per index
//! per statement that flushed, and its public counters (`backend_merges`, `segment_count`).

#[pgrx::pg_schema]
pub(crate) mod tests {
    use pgrx::prelude::*;

    use crate::test_helpers::twin_bits;
    use crate::testing::manifest_of;

    /// Flushes at 128 KiB (the option's least value), so a statement of a few hundred kilobytes
    /// flushes more than once.
    pub(crate) const SMALL: &str = "max_mutable_segment_size = 131072";

    /// This backend's `backend_merges()` row, by column name.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    pub(crate) struct Merges {
        pub(crate) attempts: i64,
        pub(crate) merges: i64,
        pub(crate) no_run: i64,
        pub(crate) deferred_planning: i64,
        pub(crate) skipped_busy: i64,
        pub(crate) output_over_cap: i64,
        pub(crate) interrupted: i64,
        pub(crate) publish_busy: i64,
        pub(crate) refused: i64,
        pub(crate) errored: i64,
    }

    pub(crate) fn merges() -> Merges {
        Spi::connect(|c| {
            let r = c.select("SELECT attempts, merges, no_run, deferred_planning, skipped_busy, output_over_cap, interrupted, publish_busy, refused, errored FROM bitbm25.backend_merges()", None, &[]).unwrap().first();
            let g = |i: usize| r.get::<i64>(i).unwrap().unwrap();
            Merges { attempts: g(1), merges: g(2), no_run: g(3), deferred_planning: g(4), skipped_busy: g(5), output_over_cap: g(6), interrupted: g(7), publish_busy: g(8), refused: g(9), errored: g(10) }
        })
    }

    pub(crate) fn flushes() -> i64 {
        Spi::get_one::<i64>("SELECT bitbm25.backend_flushes()").unwrap().unwrap()
    }

    /// `rows` rows of `bytes` bytes of words that hardly repeat, from seed `from`.
    pub(crate) fn insert(table: &str, from: i64, rows: i64, bytes: i64) {
        Spi::run(&format!("INSERT INTO {table} (body) SELECT bitbm25.test_entropy_text(i, {bytes}) FROM generate_series({from}, {from} + {rows} - 1) i")).unwrap();
    }

    pub(crate) fn table(t: &str, with: &str) {
        Spi::run(&format!("CREATE TABLE {t} (id serial, body text); CREATE INDEX {t}_idx ON {t} USING bitbm25 (body) WITH ({with})")).unwrap();
    }

    /// The option is off unless set, also for an index with no reloptions at all (rd_options NULL),
    /// and it changes with no rebuild.
    #[pg_test]
    fn merge_option_default_without_reloptions() {
        Spi::run("CREATE TABLE mo (id serial, body text); CREATE INDEX mo_idx ON mo USING bitbm25 (body)").unwrap();
        let on = || crate::options::merge_on_insert(&crate::testing::open_named("mo_idx"));
        assert!(!on(), "off with no reloptions");
        Spi::run("ALTER INDEX mo_idx SET (merge_on_insert = true)").unwrap();
        assert!(on(), "set with no rebuild");
        Spi::run("ALTER INDEX mo_idx RESET (merge_on_insert)").unwrap();
        assert!(!on());
    }

    /// `segment_count` is the manifest's count.
    #[pg_test]
    fn segment_count_reads_manifest() {
        table("sc", "max_mutable_segment_size = 67108864");
        for s in 0..3 {
            insert("sc", s * 100, 100, 64);
            crate::test_helpers::flush_all("sc_idx");
            let n = Spi::get_one::<i64>("SELECT bitbm25.segment_count('sc_idx'::regclass)").unwrap().unwrap();
            assert_eq!(n as usize, manifest_of("sc_idx").segments.len());
            assert_eq!(n, s + 1);
        }
    }

    /// With the option off, a flushing statement makes no attempt, no merge claim and no cache file
    /// but its flushes' own; on, it makes one attempt.
    #[pg_test]
    fn insert_merge_off() {
        table("mf", SMALL);
        let chains = |index: &str| manifest_of(index).segments.iter().map(|e| e.chain.chain_id).collect::<std::collections::BTreeSet<u64>>();
        let (before, f, files, had) = (merges(), flushes(), seg_files("mf_idx"), chains("mf_idx"));
        let ((), holds) = crate::insert_merge_claims_tests::tests::traced(|| insert("mf", 0, 2000, 200));
        assert!(flushes() > f, "the statement flushed");
        assert_eq!(merges().attempts, before.attempts, "off: no attempt");
        assert!(!holds.is_empty() && holds.iter().all(|h| h.kind != "merge"), "off: the flushes' claims, none a merge's: {holds:?}");
        let now = chains("mf_idx");
        assert!(had.is_subset(&now), "off: no segment merged away");
        let flushed: std::collections::BTreeSet<u64> = now.difference(&had).copied().collect();
        let added: std::collections::BTreeSet<u64> = seg_files("mf_idx").difference(&files).map(|n| n.split('-').next().unwrap().parse().unwrap()).collect();
        assert!(added.is_subset(&flushed), "off: no cache file but the flushes' outputs' ({flushed:?}): {added:?}");
        Spi::run("ALTER INDEX mf_idx SET (merge_on_insert = true)").unwrap();
        let (before, f) = (merges(), flushes());
        insert("mf", 2000, 2000, 200);
        assert!(flushes() > f);
        assert_eq!(merges().attempts, before.attempts + 1, "on: one attempt");
    }

    /// A statement that doesn't flush makes no attempt; one that does makes one.
    #[pg_test]
    fn no_flush_no_merge() {
        table("nf", &format!("{SMALL}, merge_on_insert = true"));
        let (before, f) = (merges(), flushes());
        insert("nf", 0, 10, 50);
        assert_eq!(flushes(), f, "no flush");
        assert_eq!(merges(), before, "no attempt");
        insert("nf", 10, 2000, 200);
        assert!(flushes() > f);
        assert_eq!(merges().attempts, before.attempts + 1);
    }

    /// One statement that flushes several times merges once, and answers as a merge-off index
    /// on the same table does, bit for bit.
    #[pg_test]
    fn insert_merge_once_per_statement() {
        Spi::run(&format!("CREATE TABLE os (id serial, body text); CREATE INDEX os_on ON os USING bitbm25 (body) WITH ({SMALL}, merge_on_insert = true); CREATE INDEX os_off ON os USING bitbm25 (body) WITH ({SMALL})")).unwrap();
        let (before, f) = (merges(), flushes());
        insert("os", 0, 4000, 200);
        assert!(flushes() - f >= 4, "both indexes flushed at least twice: {}", flushes() - f);
        let after = merges();
        assert_eq!((after.attempts - before.attempts, after.merges - before.merges), (1, 1), "{after:?}");
        assert!(manifest_of("os_on").segments.len() < manifest_of("os_off").segments.len());
        let qs: Vec<String> = (0..20).map(|i| crate::testing::entropy_text(i * 37, 24)).collect();
        let qs: Vec<&str> = qs.iter().map(String::as_str).collect();
        assert_eq!(twin_bits("os_on", "os_off", &qs), "ok");
    }

    /// Finding 3: a claim reports each hold as it completes, an empty one included, before any
    /// point: an ERROR right after a first hold that took the chain id and recorded no pages (a
    /// claim over 64 pages from an empty free list) leaves its caller knowing the id is taken.
    #[pg_test]
    fn claim_reports_every_hold() {
        use crate::page::alloc::{try_claim, Points, Progress, TakeId};
        table("ch", "max_mutable_segment_size = 67108864");
        assert!(manifest_of("ch_idx").free.is_empty(), "no free page: the first hold records none");
        let rel = crate::testing::open_named("ch_idx");
        let next = crate::testing::meta_of("ch_idx").next_chain_id;
        let seen = std::cell::RefCell::new(Vec::new());
        Spi::run("SET bitbm25.test_error_at = 'between-holds'").unwrap();
        let r = crate::diag::catching(|| try_claim(&rel, 100, &|| false, &|_| true, Points::Generic, &|p| seen.borrow_mut().push(p), TakeId::InFirstAdmittedHold).is_ok());
        Spi::run("RESET bitbm25.test_error_at").unwrap();
        assert!(r.as_ref().is_err_and(|e| e.contains("between-holds")), "{r:?}");
        assert_eq!(seen.into_inner(), vec![Progress::Hold { chain_id: Some(next), pages: 0, extended: 0 }]);
        assert_eq!(crate::testing::meta_of("ch_idx").next_chain_id, next + 1, "the id stays taken");
    }

    /// Finding 3: each extension outside a hold is reported when it happens, and the hold that
    /// records the blocks after it.
    #[pg_test]
    fn claim_reports_extension() {
        use crate::page::alloc::{try_claim, Points, Progress, TakeId};
        table("ce", "max_mutable_segment_size = 67108864");
        let rel = crate::testing::open_named("ce_idx");
        let seen = std::cell::RefCell::new(Vec::new());
        let c = try_claim(&rel, 100, &|| false, &|_| true, Points::Generic, &|p| seen.borrow_mut().push(p), TakeId::No).unwrap();
        assert_eq!(c.claim.pages.len(), 100);
        assert_eq!((c.stats.holds, c.stats.pre_extended, c.stats.hold_extended, c.chain_id), (2, 100, 0, None), "{:?}", c.stats);
        assert_eq!(seen.into_inner(), vec![Progress::Hold { chain_id: None, pages: 0, extended: 0 }, Progress::Extended(64), Progress::Extended(36), Progress::Hold { chain_id: None, pages: 100, extended: 0 }]);
    }

    /// Finding 3: `take_chain_id` keeps the unlogged reset's pair and compares it under the lock:
    /// the init fork's incarnation is replaced once, and a concurrent caller's new one stays.
    #[pg_test]
    fn take_chain_id_keeps_locked_comparison() {
        use crate::page::meta::take_chain_id;
        let mut m = crate::page::meta::fresh();
        let (init, next) = (m.incarnation, m.next_chain_id);
        assert_eq!(take_chain_id(&mut m, Some((init, init ^ 7))), next);
        assert_eq!(m.incarnation, init ^ 7, "the init fork's incarnation is replaced");
        assert_eq!(take_chain_id(&mut m, Some((init, init ^ 9))), next + 1);
        assert_eq!(m.incarnation, init ^ 7, "a concurrent caller's new incarnation stays");
        assert_eq!(take_chain_id(&mut m, None), next + 2);
    }

    /// The chain ids of `index`'s segments, oldest first, as an SQL array.
    pub(crate) fn chain_ids(index: &str) -> String {
        let ids: Vec<String> = manifest_of(index).segments.iter().map(|e| e.chain.chain_id.to_string()).collect();
        format!("ARRAY[{}]::int8[]", ids.join(","))
    }

    /// `test_merge_run`'s row: outcome, chain ids taken, claimed pages, heap peak.
    pub(crate) fn merge_run_row(index: &str, ids: &str, budget: u64, cap: u64) -> (String, i64, i64, i64) {
        Spi::connect(|c| {
            let r = c.select(&format!("SELECT outcome, chain_ids_taken, claims, heap_peak FROM bitbm25.test_merge_run('{index}'::regclass, {ids}, false, {budget}, {cap})"), None, &[]).unwrap().first();
            (r.get::<String>(1).unwrap().unwrap(), r.get::<i64>(2).unwrap().unwrap(), r.get::<i64>(3).unwrap().unwrap(), r.get::<i64>(4).unwrap().unwrap())
        })
    }

    /// RC-I2: the copy streams, so a run's need is its estimate (engine + AM terms) and
    /// FIXED_BYTES, nothing for an output-sized buffer: refused at need − 1 with nothing taken,
    /// merged at need. A copy of nearly the cap then merges at its own need, its heap peak within
    /// the need and under the output's size. The cap there is max_merged_segment_size's (the
    /// insert cap's other bound), so a cap-sized copy is a few MiB, not 256.
    #[pg_test]
    fn streaming_admits_without_bridge() {
        const CAP: u64 = 256 << 20;
        table("sb", "max_mutable_segment_size = 67108864");
        for s in 0..2 {
            insert("sb", s * 50, 50, 256);
            crate::test_helpers::flush_all("sb_idx");
        }
        let ids = chain_ids("sb_idx");
        let need = |ids: &str| Spi::get_one::<i64>(&format!("SELECT bitbm25.test_prepare_run('sb_idx'::regclass, {ids})")).unwrap().unwrap() as u64 + crate::merge::FIXED_BYTES;
        let n = need(&ids);
        let next = crate::testing::meta_of("sb_idx").next_chain_id;
        assert_eq!(merge_run_row("sb_idx", &ids, n - 1, CAP).0, "no_run", "refused at need - 1");
        assert_eq!(crate::testing::meta_of("sb_idx").next_chain_id, next, "nothing taken");
        let (outcome, taken, claims, _) = merge_run_row("sb_idx", &ids, n, CAP);
        assert_eq!((outcome.as_str(), taken), ("merged", 1), "merged at need {n}");
        assert!(claims > 0);

        // a copy of nearly the cap: few rows of many distinct terms, so the output (a posting per
        // row and term) is large beside what assembling it holds (6,000 rows of 2,000 words drawn
        // from 20,000). A twin merged first, under a wide cap, gives the output's size, so the
        // cap can be set just above it.
        let twin = |t: &str| {
            Spi::run(&format!("CREATE TABLE {t} (id serial, body text); CREATE INDEX {t}_idx ON {t} USING bitbm25 (body) WITH (max_mutable_segment_size = 67108864); SELECT setseed(0.25)")).unwrap();
            for _ in 0..2 {
                Spi::run(&format!("INSERT INTO {t} (body) SELECT (SELECT string_agg('w' || floor(random() * 20000)::int, ' ') FROM generate_series(1, 2000) w WHERE r > 0) FROM generate_series(1, 3000) r")).unwrap();
                crate::test_helpers::flush_all(&format!("{t}_idx"));
            }
        };
        let prepare = |t: &str, ids: &str| Spi::get_one::<i64>(&format!("SELECT bitbm25.test_prepare_run('{t}_idx'::regclass, {ids})")).unwrap().unwrap() as u64 + crate::merge::FIXED_BYTES;
        twin("sc1");
        let ids = chain_ids("sc1_idx");
        assert_eq!(merge_run_row("sc1_idx", &ids, prepare("sc1", &ids), CAP).0, "merged");
        let output = manifest_of("sc1_idx").segments[0].chain.bytes;
        twin("sc2");
        let kb = output.div_ceil(1024) + 256;
        Spi::run(&format!("ALTER INDEX sc2_idx SET (max_merged_segment_size = {kb})")).unwrap();
        let cap = kb * 1024;
        let ids = chain_ids("sc2_idx");
        let n = prepare("sc2", &ids);
        let (outcome, _, _, peak) = merge_run_row("sc2_idx", &ids, n, cap);
        assert_eq!(outcome, "merged", "merged at its need {n}");
        assert_eq!(manifest_of("sc2_idx").segments[0].chain.bytes, output, "the twins merge alike");
        assert!(cap - output < 1 << 20, "the output ({output} bytes) is within 1 MiB of the cap ({cap})");
        assert!(peak as u64 <= n && (peak as u64) < output, "heap peak {peak}: within the need {n}, under the output's {output} bytes");
    }


    /// Finding 1: the attempt reads no descriptor and builds no engine schema; either cold, it is
    /// deferred, and still cold after. Both warm, it merges.
    #[pg_test]
    fn cold_descriptor_defers() {
        table("cd", "max_mutable_segment_size = 67108864");
        for s in 0..3 {
            insert("cd", s * 50, 50, 256);
            crate::test_helpers::flush_all("cd_idx");
        }
        let rel = crate::testing::open_named("cd_idx");
        let meta = || crate::testing::meta_of("cd_idx");
        let delta = |f: &dyn Fn()| {
            let before = merges();
            f();
            let after = merges();
            (after.attempts - before.attempts, after.deferred_planning - before.deferred_planning, after.merges - before.merges)
        };
        crate::descriptor::forget_cached(true);
        assert_eq!(delta(&|| crate::insert_merge::attempt(&rel)), (1, 1, 0), "a cold descriptor defers");
        assert!(crate::descriptor::cached_descriptor(&rel, &meta()).is_none(), "the attempt read no descriptor");
        let d = crate::descriptor::read_descriptor(&rel, &meta());
        crate::descriptor::forget_cached(false);
        assert_eq!(delta(&|| crate::insert_merge::attempt(&rel)), (1, 1, 0), "a cold engine schema defers");
        assert!(crate::descriptor::cached_engine_schema(&d).is_none(), "the attempt built no engine schema");
        crate::descriptor::engine_schema_of(&d);
        assert_eq!(delta(&|| crate::insert_merge::attempt(&rel)), (1, 0, 1), "both warm, it merges");
    }

    /// Finding 4: a run planning left is counted when it is left, so an attempt interrupted after
    /// it still counts it: the oldest segment, past the cap, is a run left before any file is
    /// probed (whichever reason the planner gives it), then the stop after the first probe ends
    /// the attempt `interrupted`.
    #[pg_test]
    fn rejection_counted_when_interrupted() {
        // merge_plan groups by live rows: the oldest's 20 are no more than the newer two's 20, so
        // the three are one group, which the cap splits into the large one alone and the pair
        table("ri", "max_mutable_segment_size = 67108864");
        insert("ri", 0, 20, 8192);
        crate::test_helpers::flush_all("ri_idx");
        for s in 0..2 {
            insert("ri", 1000 + s * 10, 10, 64);
            crate::test_helpers::flush_all("ri_idx");
        }
        let segs = manifest_of("ri_idx").segments;
        let small: u64 = segs[1..].iter().map(|e| e.chain.bytes).sum();
        // the cap: the option's floor (64 kB) or room for the two small ones, below the large one
        let kb = (2 * small).div_ceil(1024).max(64);
        assert!(segs[0].chain.bytes > kb * 1024, "{:?} against a {kb} kB cap", segs.iter().map(|e| e.chain.bytes).collect::<Vec<_>>());
        Spi::run(&format!("ALTER INDEX ri_idx SET (max_merged_segment_size = {kb})")).unwrap();
        crate::view::forget(&crate::testing::open_named("ri_idx"));
        let left = || Spi::get_one::<i64>("SELECT left_over_cap + left_excluded + left_barrier + left_under_target + left_singleton + left_not_cached + left_damaged + left_over_budget FROM bitbm25.backend_merges()").unwrap().unwrap();
        let probes = || Spi::get_one::<i64>("SELECT probes FROM bitbm25.backend_merges()").unwrap().unwrap();
        let (before, was, probed) = (merges(), left(), probes());
        Spi::run("SET bitbm25.test_stop_after = 'probe:1'").unwrap();
        crate::insert_merge::attempt(&crate::testing::open_named("ri_idx"));
        Spi::run("RESET bitbm25.test_stop_after").unwrap();
        let after = merges();
        assert_eq!((after.attempts - before.attempts, after.interrupted - before.interrupted), (1, 1), "{after:?}");
        assert_eq!(left() - was, 1, "the run left before the stop is counted though the attempt was interrupted");
        assert_eq!(probes() - probed, 1, "one probe, then the stop");
    }

    /// Finding 2: planning's own manifest walk takes the stop at its stride: with the flag set
    /// once the walk's first page is read, it reads at most one stride more and stops before the
    /// manifest's end, and the attempt is `interrupted` (RED: the walk's ordinary check is inert
    /// under the hold-off, so it reads the whole chain).
    #[pg_test]
    fn planner_walk_stops_at_stride() {
        table("pw", "max_mutable_segment_size = 67108864");
        // 250 one-row segments: a manifest of three pages or more
        for s in 0..250 {
            insert("pw", s, 1, 16);
            crate::test_helpers::flush_all("pw_idx");
        }
        let pages = crate::testing::meta_of("pw_idx").manifest.pages;
        assert!(pages >= 3, "a manifest of {pages} pages");
        let rel = crate::testing::open_named("pw_idx");
        let before = merges();
        Spi::run("SET bitbm25.test_walk_stride = 2; SET bitbm25.test_stop_after = 'page:1'").unwrap();
        crate::insert_merge::attempt(&rel);
        let walked = crate::mutations::ops_done(crate::mutations::Op::Page);
        Spi::run("RESET bitbm25.test_walk_stride; RESET bitbm25.test_stop_after").unwrap();
        let after = merges();
        assert_eq!((after.attempts - before.attempts, after.interrupted - before.interrupted), (1, 1), "{after:?}");
        assert!(1 < walked && walked <= 1 + 2 && u64::from(pages) > walked, "walked {walked} of the manifest's {pages} pages at a stride of 2");
    }

    /// Finding 2's pruning half (replacing ruling 655): pruning asks the stop every 1,024 entries
    /// it visits. With 4,096 misses of chains no manifest holds and the stop raised once the first
    /// entry is pruned, the attempt is interrupted inside the pass after one stride, having removed
    /// no miss past it (RED with the stride's ask removed: the pass visits every entry and the stop
    /// lands at `pruned`); the next attempt removes the rest. Codex M1: every visit counts, and the
    /// pass visits only the one at which it hears the stop past the stride (RED: the pass, a
    /// `retain`, visited every miss left after the stop).
    #[pg_test]
    fn pruning_stops_at_stride() {
        table("ps", "max_mutable_segment_size = 67108864");
        for s in 0..2 {
            insert("ps", s * 10, 10, 64);
            crate::test_helpers::flush_all("ps_idx");
        }
        let rel = crate::testing::open_named("ps_idx");
        let inc = crate::testing::meta_of("ps_idx").incarnation;
        let gone: Vec<u64> = (1u64 << 40..).take(4096).collect();
        crate::merge::REJECTIONS.with(|r| {
            let mut r = r.borrow_mut();
            for &id in &gone {
                r.miss(rel.oid(), inc, id);
            }
        });
        let left = || crate::merge::REJECTIONS.with(|r| gone.iter().filter(|&&id| r.borrow().missed(rel.oid(), inc, id)).count());
        let before = merges();
        Spi::run("SET bitbm25.test_stop_after = 'prune:1'").unwrap();
        crate::insert_merge::attempt(&rel);
        let (pruned, at) = (crate::mutations::ops_done(crate::mutations::Op::Prune), crate::mutations::stopped_at());
        Spi::run("RESET bitbm25.test_stop_after").unwrap();
        let after = merges();
        assert_eq!((after.attempts - before.attempts, after.interrupted - before.interrupted), (1, 1), "{after:?}");
        assert_eq!((pruned, at), (1025, "pruning"), "one stride visited, then the stop heard inside the pass, and nothing visited after");
        let kept = left();
        assert!(kept >= 4096 - 1024, "{kept} of the 4,096 dead misses kept: none removed past the stride");
        crate::insert_merge::attempt(&rel);
        assert_eq!(left(), 0, "the next attempt removes the rest");
    }

    /// Codex M1: pruning returns within a stride of the stop however many slots of other indexes
    /// the backend holds. SEGMENTS filled with at least 50,000 copies of a real slot under keys of no
    /// index; the stop raised once the first entry is visited: the attempt is interrupted inside
    /// SEGMENTS's pass, having visited 1,025 entries (RED: the pass, a `retain`, visited every slot
    /// after the stop), and every slot is kept.
    #[pg_test]
    fn pruning_returns_within_stride_of_large_cache() {
        table("pu", "max_mutable_segment_size = 67108864");
        for s in 0..2 {
            insert("pu", s * 10, 10, 64);
            crate::test_helpers::flush_all("pu_idx");
        }
        let rel = crate::testing::open_named("pu_idx");
        Spi::run("SELECT bitbm25.test_search('pu_idx'::regclass, 'x', 1)").unwrap();
        let (slots, _) = crate::view::fill_slots(50_000, 0);
        assert!(slots >= 50_000, "{slots} slots");
        let before = merges();
        Spi::run("SET bitbm25.test_stop_after = 'prune:1'").unwrap();
        crate::insert_merge::attempt(&rel);
        let (visited, at) = (crate::mutations::ops_done(crate::mutations::Op::Prune), crate::mutations::stopped_at());
        Spi::run("RESET bitbm25.test_stop_after").unwrap();
        let after = merges();
        assert_eq!((after.attempts - before.attempts, after.interrupted - before.interrupted), (1, 1), "{after:?}");
        assert_eq!((visited, at), (1025, "pruning"), "one stride visited, then the stop heard, and nothing visited after");
        assert_eq!(crate::view::slot_table().0, slots, "every slot kept");
    }

    /// RC-I3, I3: no part of the inserter's merge repairs or wipes the cache. A mismatched stamp,
    /// injected with the file untouched: at planning, the attempt defers with nothing probed or
    /// mapped, while the statement's own flush made its file as usual; at the draft, the merge
    /// publishes with no file for its output, which the next query builds. Every file present
    /// before stays and STAMP keeps its size and times. Off again, the next merge has its file.
    #[pg_test]
    fn stamp_mismatch_defers() {
        use std::collections::BTreeSet;
        use std::os::unix::fs::MetadataExt;
        table("sm", SMALL);
        insert("sm", 0, 2000, 200);
        Spi::run("ALTER INDEX sm_idx SET (merge_on_insert = true)").unwrap();
        let rel = crate::testing::open_named("sm_idx");
        let dir = crate::cache::index_dir(&rel, crate::testing::meta_of("sm_idx").incarnation);
        let files = || -> BTreeSet<String> { std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).filter(|n| n.ends_with(".seg")).collect() };
        let has_file = |f: &BTreeSet<String>, id: u64| f.iter().any(|n| n.starts_with(&format!("{id}-")));
        let stamp = || {
            let m = std::fs::metadata(std::path::Path::new(crate::cache::ROOT).join("STAMP")).unwrap();
            (m.len(), m.mtime(), m.mtime_nsec(), m.ctime(), m.ctime_nsec())
        };
        let ids = || -> BTreeSet<u64> { manifest_of("sm_idx").segments.iter().map(|e| e.chain.chain_id).collect() };
        let looked = || Spi::get_one::<i64>("SELECT probes + maps FROM bitbm25.backend_merges()").unwrap().unwrap();
        let st = stamp();

        let (f0, ids0, before, l0) = (files(), ids(), merges(), looked());
        Spi::run("SET bitbm25.test_stamp_mismatch = 'plan'").unwrap();
        insert("sm", 10_000, 2000, 200);
        Spi::run("RESET bitbm25.test_stamp_mismatch").unwrap();
        let after = merges();
        assert_eq!((after.attempts - before.attempts, after.deferred_planning - before.deferred_planning), (1, 1), "'plan' defers: {after:?}");
        assert_eq!(looked(), l0, "nothing probed or mapped");
        let f1 = files();
        assert!(f0.is_subset(&f1), "every file present before is still there");
        let flushed: Vec<u64> = ids().difference(&ids0).copied().collect();
        assert!(!flushed.is_empty() && flushed.iter().all(|&id| has_file(&f1, id)), "the statement's flushes made their files: {flushed:?}");
        assert_eq!(stamp(), st, "STAMP untouched");

        let before = merges();
        Spi::run("SET bitbm25.test_stamp_mismatch = 'draft'").unwrap();
        insert("sm", 20_000, 2000, 200);
        Spi::run("RESET bitbm25.test_stamp_mismatch").unwrap();
        let after = merges();
        assert_eq!((after.attempts - before.attempts, after.merges - before.merges), (1, 1), "'draft' merges: {after:?}");
        // the merge took its chain id after the statement's flushes took theirs
        let output = *ids().last().unwrap();
        let f2 = files();
        assert!(!has_file(&f2, output), "no cache file for the output {output}");
        assert!(f1.is_subset(&f2), "every file present before is still there");
        assert_eq!(stamp(), st, "STAMP untouched");
        Spi::run("SELECT bitbm25.test_search('sm_idx'::regclass, 'x', 1)").unwrap();
        assert!(has_file(&files(), output), "the next query builds the output's file");

        let before = merges();
        insert("sm", 30_000, 2000, 200);
        let after = merges();
        assert_eq!(after.merges - before.merges, 1, "off: {after:?}");
        assert!(has_file(&files(), *ids().last().unwrap()), "the merge made its output's file");
    }

    /// `n` segments of 50 short rows each in table `t` (an index that flushes only when told), so a
    /// direct attempt finds one run to merge.
    pub(crate) fn segments(t: &str, n: i64) -> pgrx::PgRelation {
        table(t, "max_mutable_segment_size = 67108864");
        for s in 0..n {
            insert(t, s * 50, 50, 256);
            crate::test_helpers::flush_all(&format!("{t}_idx"));
        }
        crate::testing::open_named(&format!("{t}_idx"))
    }

    /// One `backend_merges()` column.
    pub(crate) fn counter(col: &str) -> i64 {
        Spi::get_one::<i64>(&format!("SELECT {col} FROM bitbm25.backend_merges()")).unwrap().unwrap()
    }

    /// `f`, then the `backend_merges()` deltas of planning's four counts.
    fn plan_deltas(f: impl FnOnce()) -> [i64; 4] {
        let cols = ["probes", "maps", "prepares", "examined_bytes"];
        let before = cols.map(counter);
        f();
        let after = cols.map(counter);
        [0, 1, 2, 3].map(|i| after[i] - before[i])
    }

    fn record_counts(r: &crate::insert_merge::Record) -> [i64; 4] {
        [r.probes, r.maps, r.prepares, r.examined_bytes]
    }

    /// Task 10 fix 4 (A): `backend_merges` counts a merge's waits to publish in every build, apart
    /// from the other structure-lock waits; a lock taken at once is no wait. An uncontended merge
    /// publishes with no wait counted (t/049 (d) and (i) count the waits a held lock makes).
    #[pg_test]
    fn uncontended_publication_counts_no_wait() {
        let rel = segments("pw", 2);
        let cols = ["merges", "publication_waits", "structure_waits"];
        let before = cols.map(counter);
        let ms = || Spi::get_one::<f64>("SELECT publication_wait_ms FROM bitbm25.backend_merges()").unwrap().unwrap();
        let ms0 = ms();
        crate::insert_merge::attempt(&rel);
        assert_eq!(crate::insert_merge::last().outcome, "merged");
        assert_eq!(cols.map(counter).iter().zip(before).map(|(a, b)| a - b).collect::<Vec<_>>(), [1, 0, 0], "{cols:?}: one merge, no wait");
        assert_eq!(ms() - ms0, 0.0, "no wait, so no time waited");
    }

    /// C10, RC-I13: a budget under planning's floor defers at `planning()`: nothing probed,
    /// prepared, taken or claimed; the record (read through SQL here) shows the budget, no
    /// estimate and the floor's refusal with its need; the next chain id is the one captured; no
    /// run is left over the budget or remembered.
    #[pg_test]
    fn insert_below_planning_floor() {
        let rel = segments("pf", 3);
        let oid = rel.oid();
        let (before, over) = (merges(), counter("left_over_budget"));
        Spi::run("SET maintenance_work_mem = '1MB'").unwrap();
        crate::insert_merge::attempt(&rel);
        Spi::run("RESET maintenance_work_mem").unwrap();
        assert_eq!(merges().deferred_planning - before.deferred_planning, 1);
        let row = Spi::get_one::<String>("SELECT concat_ws('|', outcome, probes, prepares, chain_ids_taken, claimed_pages, budget, coalesce(estimate::text, 'null'), refusal, need > budget) FROM bitbm25.test_last_merge()").unwrap().unwrap();
        assert_eq!(row, "deferred_planning|0|0|0||1048576|null|planning-floor|t");
        let next = Spi::get_one::<i64>("SELECT bitbm25.test_next_chain_id('pf_idx'::regclass)").unwrap().unwrap();
        assert_eq!(next, crate::insert_merge::last().next_chain_id, "the captured next chain id, none taken since");
        assert_eq!(counter("left_over_budget"), over);
        assert_eq!(crate::merge::REJECTIONS.with(|r| r.borrow().over_count(oid)), 0);
    }

    /// Two segments under a schema of 1,000 more paths: a run whose estimate is many MiB.
    fn wide(t: &str) -> (pgrx::PgRelation, String) {
        wide_rows(t, 2000)
    }

    /// `wide` with `rows` rows in each of the two segments.
    fn wide_rows(t: &str, rows: i64) -> (pgrx::PgRelation, String) {
        Spi::run(&format!("CREATE TABLE {t} (id serial, body text, doc jsonb); CREATE INDEX {t}_idx ON {t} USING bitbm25 (body, doc) WITH (max_mutable_segment_size = 67108864)")).unwrap();
        for s in 0..2 {
            Spi::run(&format!("INSERT INTO {t} (body) SELECT 'w' || (i % 7) || ' s{s} r' || i FROM generate_series(1, {rows}) i")).unwrap();
            crate::test_helpers::flush_all(&format!("{t}_idx"));
        }
        Spi::run(&format!("SELECT bitbm25.test_widen_paths('{t}_idx'::regclass, 1000)")).unwrap();
        let rel = crate::testing::open_named(&format!("{t}_idx"));
        // the attempt takes only cached ones (finding 1): this backend reads the new descriptor
        let d = crate::descriptor::read_descriptor(&rel, &crate::page::meta::read_meta(&rel));
        crate::descriptor::engine_schema_of(&d);
        (rel, chain_ids(&format!("{t}_idx")))
    }

    pub(crate) fn set_budget(bytes: u64) {
        Spi::run(&format!("SET maintenance_work_mem = '{}kB'", bytes / 1024)).unwrap();
    }

    /// C10, finding 5: a budget above the floor and at most half the run's need (its estimate read
    /// first with `test_prepare_run`, plus FIXED_BYTES, in the same state: no flush between) leaves
    /// the run over the budget: `no_run`, counted, the refusal and a need over the budget in the
    /// record, the run remembered, nothing claimed. At twice the need the next attempt prepares it
    /// again and merges it.
    #[pg_test]
    fn insert_left_over_budget() {
        let (rel, ids) = wide("lb");
        let need = Spi::get_one::<i64>(&format!("SELECT bitbm25.test_prepare_run('lb_idx'::regclass, {ids})")).unwrap().unwrap() as u64 + crate::merge::FIXED_BYTES;
        let budget = (need / 2) & !1023;
        let manifest = crate::page::meta::read_meta(&rel).manifest.bytes;
        assert!(crate::merge::planning(manifest, budget).is_ok(), "the budget {budget} is above planning's floor (need {need})");
        let (before, over) = (merges(), counter("left_over_budget"));
        set_budget(budget);
        crate::insert_merge::attempt(&rel);
        let r = crate::insert_merge::last();
        assert_eq!((merges().no_run - before.no_run, counter("left_over_budget") - over), (1, 1), "{r:?}");
        assert_eq!((r.refusal, r.claimed_pages.as_str(), r.chain_ids_taken, r.estimate), ("over-budget", "", 0, None));
        assert!(r.need.is_some_and(|n| n as u64 > budget), "{r:?}");
        assert_eq!(crate::merge::REJECTIONS.with(|r| r.borrow().over_count(rel.oid())), 1, "the run remembered");
        set_budget(2 * need);
        let before = merges();
        crate::insert_merge::attempt(&rel);
        Spi::run("RESET maintenance_work_mem").unwrap();
        let r = crate::insert_merge::last();
        assert_eq!(merges().merges - before.merges, 1, "{r:?}");
        assert_eq!(r.prepares, 1, "prepared again: {r:?}");
        assert!(r.need.is_some_and(|n| n as u64 <= 2 * need));
    }

    /// I4/I12, finding 5: of two runs in two ranges, the newest needs at least twice what the older
    /// does (many positions and terms against 200 short rows), each need read first as `test_prepare_run` +
    /// FIXED_BYTES; at their geometric mean the newest is left over the budget, its remembered value
    /// above it, and the older merges, its need within the budget.
    #[pg_test]
    fn newest_over_budget_tries_older() {
        Spi::run(
            "CREATE TABLE no (id int, tenant int, body text);
             INSERT INTO no SELECT i, i % 64, 'w' || (i % 7) || ' t' || (i % 300) FROM generate_series(1, 6400) i;
             CREATE INDEX no_idx ON no USING bitbm25 (body, tenant) WITH (partition_by = 'tenant', max_mutable_segment_size = 67108864)",
        )
        .unwrap();
        // 64 tenants in eight ranges of eight: each flush's rows in one range, one segment each
        // (found by chain id); the newest pair's rows hold one term 400 times and 50 distinct ones
        let ids = || manifest_of("no_idx").segments.iter().map(|e| e.chain.chain_id).collect::<std::collections::BTreeSet<u64>>();
        let mut added = Vec::new();
        let wide = "repeat('z ', 400) || (SELECT string_agg(md5(i::text || '.' || g), ' ') FROM generate_series(1, 50) g)";
        for (base, from, rows, text) in [(0, 10_000, 200, "'w' || (i % 7)"), (0, 11_000, 200, "'w' || (i % 7)"), (56, 20_000, 1000, wide), (56, 30_000, 1000, wide)] {
            let before = ids();
            Spi::run(&format!("INSERT INTO no SELECT i, {base} + i % 8, {text} FROM generate_series({from}, {from} + {rows} - 1) i")).unwrap();
            crate::test_helpers::flush_all("no_idx");
            let new: Vec<u64> = ids().difference(&before).copied().collect();
            assert_eq!(new.len(), 1, "one range, one segment: {new:?}");
            added.push(new[0]);
        }
        let pair = |a: usize| format!("ARRAY[{},{}]::int8[]", added[a], added[a + 1]);
        let need = |ids: &str| Spi::get_one::<i64>(&format!("SELECT bitbm25.test_prepare_run('no_idx'::regclass, {ids})")).unwrap().unwrap() as u64 + crate::merge::FIXED_BYTES;
        let (older, newest) = (need(&pair(0)), need(&pair(2)));
        assert!(newest >= 2 * older, "the newest run's need {newest} is at least twice the older's {older}");
        let budget = (((older as f64) * (newest as f64)).sqrt() as u64) & !1023;
        let rel = crate::testing::open_named("no_idx");
        let (before, over) = (merges(), counter("left_over_budget"));
        set_budget(budget);
        crate::insert_merge::attempt(&rel);
        Spi::run("RESET maintenance_work_mem").unwrap();
        let r = crate::insert_merge::last();
        assert_eq!((merges().merges - before.merges, counter("left_over_budget") - over), (1, 1), "{r:?}");
        assert_eq!(r.inputs, format!("{},{}", added[0], added[1]), "the older run merged");
        assert!(r.need.is_some_and(|x| x as u64 <= budget), "{r:?}");
        assert_eq!(r.refusal, "over-budget");
        assert_eq!(crate::merge::REJECTIONS.with(|r| r.borrow().over_count(rel.oid())), 1, "the newest remembered over the budget");
    }

    /// R14, M22: `maintenance_work_mem = '64MB'` is a budget of 67,108,864 bytes, and a merged run's
    /// estimate with FIXED_BYTES is within it.
    #[pg_test]
    fn kb_conversion() {
        let rel = segments("kc", 3);
        Spi::run("SET maintenance_work_mem = '64MB'").unwrap();
        crate::insert_merge::attempt(&rel);
        Spi::run("RESET maintenance_work_mem").unwrap();
        let r = crate::insert_merge::last();
        assert_eq!((r.outcome, r.budget), ("merged", 67_108_864), "{r:?}");
        assert!(r.estimate.is_some_and(|e| e as u64 + crate::merge::FIXED_BYTES <= 67_108_864), "{r:?}");
    }

    /// R14's A7: what the attempt's fixed allocations can hold at once (`merge::fixed_items`, each
    /// from the constant or `size_of` its code uses: the draft's writer, the copy's chunk, the
    /// engine's `MERGE_FIXED`, the attempt's structs, GenericXLog's state, the metapage's copies)
    /// is within FIXED_BYTES, and no item is empty. Growing one of them past it fails here.
    #[pg_test]
    fn fixed_bytes_itemized() {
        let items = crate::merge::fixed_items();
        let sum: u64 = items.iter().map(|i| i.1).sum();
        assert!(items.iter().all(|i| i.1 > 0), "an item of nothing: {items:#?}");
        assert!(items.iter().any(|i| i.1 == bitbm25::MERGE_FIXED), "the engine's share is its own constant: {items:#?}");
        assert!(sum <= crate::merge::FIXED_BYTES, "the items sum to {sum} bytes, past FIXED_BYTES {}: {items:#?}", crate::merge::FIXED_BYTES);
    }

    /// C10, RC-I2, I7, M22: a wide output (1,000 new jsonb paths over two segments of 10,000 rows, at
    /// a 256 MiB cap) is left over the budget at `maintenance_work_mem = 64MB` and merged at `1GB`.
    /// Its need, the estimate and FIXED_BYTES alone (the copy streams: no bridge), is read first
    /// and lies between 128 MiB and 512 MiB, a margin of two on each side of both budgets, and the
    /// inputs' bytes are under the cap, so the run is a candidate.
    #[pg_test]
    fn wide_output_left() {
        const CAP: u64 = 256 << 20;
        let (rel, ids) = wide_rows("wo", 10_000);
        let segs = manifest_of("wo_idx").segments;
        let inputs: u64 = segs.iter().map(|e| e.chain.bytes).sum();
        assert!(segs.len() == 2 && inputs <= CAP, "{} segments of {inputs} bytes against a cap of {CAP}", segs.len());
        let need = Spi::get_one::<i64>(&format!("SELECT bitbm25.test_prepare_run('wo_idx'::regclass, {ids})")).unwrap().unwrap() as u64 + crate::merge::FIXED_BYTES;
        assert!((128 << 20) < need && need <= 512 << 20, "need {need}");
        let (before, over) = (merges(), counter("left_over_budget"));
        Spi::run("SET maintenance_work_mem = '64MB'").unwrap();
        crate::insert_merge::attempt(&rel);
        let r = crate::insert_merge::last();
        assert_eq!((merges().no_run - before.no_run, counter("left_over_budget") - over), (1, 1), "{r:?}");
        assert_eq!((r.refusal, r.chain_ids_taken, r.claimed_pages.as_str(), r.budget), ("over-budget", 0, "", 64 << 20), "{r:?}");
        assert!(r.need.is_some_and(|n| n as u64 > 64 << 20), "{r:?}");
        Spi::run("SET maintenance_work_mem = '1GB'").unwrap();
        let before = merges();
        crate::insert_merge::attempt(&rel);
        Spi::run("RESET maintenance_work_mem").unwrap();
        let r = crate::insert_merge::last();
        assert_eq!(merges().merges - before.merges, 1, "{r:?}");
        assert_eq!(r.inputs, segs.iter().map(|e| e.chain.chain_id.to_string()).collect::<Vec<_>>().join(","), "the two widened segments: {r:?}");
        assert!(r.need.is_some_and(|n| n as u64 <= 1 << 30), "{r:?}");
    }

    /// R18, I4: a COPY that flushes 64 times is one statement, so one attempt. With a target of 128
    /// segments, 64 are too few to merge: the attempt leaves its runs under the target
    /// (`left_under_target` rises), merges nothing, and the 64 segments are all there, `segment_count`
    /// the manifest's row count. Its rows are 64 "units" (32 rows of 2,000 bytes and a last of
    /// 76,000, which pass the 128 KiB flush limit only with the last: one flush each, as t/051's
    /// fixtures).
    #[pg_test]
    fn copy_64_flushes_target_128() {
        table("cp", &format!("{SMALL}, pending_analyzed = false, target_segment_count = 128, merge_on_insert = true"));
        let dir = Spi::get_one::<String>("SHOW data_directory").unwrap().unwrap();
        let file = format!("{dir}/bitbm25_copy64.csv");
        Spi::run(&format!("COPY (SELECT bitbm25.test_entropy_text(i, CASE WHEN i % 33 = 0 THEN 76000 ELSE 2000 END) FROM generate_series(1, 64 * 33) i) TO '{file}' (FORMAT csv)")).unwrap();
        let (before, f, left) = (merges(), flushes(), counter("left_under_target"));
        Spi::run(&format!("COPY cp (body) FROM '{file}' (FORMAT csv)")).unwrap();
        std::fs::remove_file(&file).unwrap();
        let after = merges();
        assert_eq!(flushes() - f, 64, "one flush a unit");
        assert_eq!((after.attempts - before.attempts, after.merges - before.merges), (1, 0), "one attempt for the statement, no merge: {after:?}");
        assert!(counter("left_under_target") > left, "runs left under the target");
        let n = Spi::get_one::<i64>("SELECT bitbm25.segment_count('cp_idx'::regclass)").unwrap().unwrap();
        assert_eq!((n, manifest_of("cp_idx").segments.len()), (64, 64), "all 64 segments, as the manifest has them");
    }

    /// I20: with the manifest bound lowered under the manifest's size, the attempt defers before
    /// reading it: no page walked, no estimate, no chain id.
    #[pg_test]
    fn manifest_cap_defers() {
        let rel = segments("mc", 3);
        let bytes = crate::page::meta::read_meta(&rel).manifest.bytes;
        Spi::run(&format!("SET bitbm25.test_manifest_cap = '{}'", bytes - 1)).unwrap();
        crate::insert_merge::attempt(&rel);
        Spi::run("RESET bitbm25.test_manifest_cap").unwrap();
        let r = crate::insert_merge::last();
        assert_eq!((r.outcome, r.walked_pages, r.estimate, r.chain_ids_taken, r.refusal), ("deferred_planning", 0, None, 0, "manifest-too-large"), "{r:?}");
        crate::insert_merge::attempt(&rel);
        assert_eq!(crate::insert_merge::last().outcome, "merged", "the bound off, it merges");
    }

    /// The `.seg` files in `index`'s cache directory (none before the directory is made).
    pub(crate) fn seg_files(index: &str) -> std::collections::BTreeSet<String> {
        let rel = crate::testing::open_named(index);
        let dir = crate::cache::index_dir(&rel, crate::testing::meta_of(index).incarnation);
        match std::fs::read_dir(&dir) {
            Ok(d) => d.map(|e| e.unwrap().file_name().into_string().unwrap()).filter(|n| n.ends_with(".seg")).collect(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Default::default(),
            Err(e) => panic!("{}: {e}", dir.display()),
        }
    }

    /// The cache's STAMP: size and times.
    pub(crate) fn stamp_state() -> (u64, i64, i64, i64, i64) {
        use std::os::unix::fs::MetadataExt;
        let m = std::fs::metadata(std::path::Path::new(crate::cache::ROOT).join("STAMP")).unwrap();
        (m.len(), m.mtime(), m.mtime_nsec(), m.ctime(), m.ctime_nsec())
    }

    /// Every in-flight record of `index`: its owner and pages.
    pub(crate) fn all_in_flight(index: &str) -> Vec<(i64, String)> {
        Spi::connect(|c| {
            c.select(&format!("SELECT owner, pages FROM bitbm25.test_in_flight('{index}'::regclass)"), None, &[]).unwrap().map(|r| (r.get::<i64>(1).unwrap().unwrap(), r.get::<String>(2).unwrap().unwrap())).collect()
        })
    }

    /// The pages `owner` holds in flight on `index`'s metapage, comma-separated ('' if none).
    pub(crate) fn in_flight(index: &str, owner: i64) -> String {
        Spi::get_one::<String>(&format!("SELECT coalesce(string_agg(pages, ','), '') FROM bitbm25.test_in_flight('{index}'::regclass) WHERE owner = {owner}")).unwrap().unwrap()
    }

    /// I2, RC-I16: a stop seen at the explicit check after `Writing::finish` ends the attempt
    /// `interrupted` there, before the structure lock: `reached` and `stopped_at` are 'finished',
    /// the generation is the one planned, and the claim's pages are released exactly (in flight
    /// under RELEASED_OWNER), then free after a recycling swap.
    #[pg_test]
    fn cancel_after_finish() {
        let rel = segments("cf", 3);
        Spi::run("SET bitbm25.test_cancel_after_bytes = -2").unwrap();
        crate::insert_merge::attempt(&rel);
        Spi::run("RESET bitbm25.test_cancel_after_bytes").unwrap();
        let r = crate::insert_merge::last();
        assert_eq!((r.outcome, r.reached, r.stopped_at), ("interrupted", "finished", "finished"), "{r:?}");
        assert_eq!(crate::page::meta::read_meta(&rel).generation as i64, r.planned_generation, "no swap");
        assert!(!r.claimed_pages.is_empty());
        assert_eq!(in_flight("cf_idx", 1), r.claimed_pages, "released exactly");
        Spi::run("SELECT bitbm25.test_recycle('cf_idx'::regclass)").unwrap();
        let free = Spi::get_one::<String>("SELECT bitbm25.test_free_pages('cf_idx'::regclass)").unwrap().unwrap();
        let free: std::collections::BTreeSet<&str> = free.split(',').collect();
        assert!(r.claimed_pages.split(',').all(|p| free.contains(p)), "free after a recycling swap");
        assert_eq!(in_flight("cf_idx", 1), "");
    }

    /// I2, RC-I5: a stop at publication's last check, after install, removes the installed file
    /// and swaps nothing: `interrupted`, the generation the planned one, the segments unchanged,
    /// the claim released.
    #[pg_test]
    fn cancel_after_install() {
        let rel = segments("cn", 3);
        let ids = chain_ids("cn_idx");
        let dir = crate::cache::index_dir(&rel, crate::page::meta::read_meta(&rel).incarnation);
        let files = || std::fs::read_dir(&dir).unwrap().filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().ends_with(".seg")).count();
        let before = files();
        Spi::run("SET bitbm25.test_cancel_after_bytes = -1").unwrap();
        crate::insert_merge::attempt(&rel);
        Spi::run("RESET bitbm25.test_cancel_after_bytes").unwrap();
        let r = crate::insert_merge::last();
        assert_eq!((r.outcome, r.reached, r.stopped_at), ("interrupted", "installed", "publish-last"), "{r:?}");
        assert_eq!(crate::page::meta::read_meta(&rel).generation as i64, r.planned_generation, "no swap");
        assert_eq!(chain_ids("cn_idx"), ids, "segments unchanged");
        assert_eq!(files(), before, "the installed file removed");
        assert_eq!(in_flight("cn_idx", 1), r.claimed_pages, "released exactly");
    }

    /// RC-I8, I6: the record's probes, maps, prepares and examined bytes are what the attempt added
    /// to `backend_merges`, on every exit: the planning floor, `no_run`, `merged`, and `interrupted`
    /// with known nonzero counts: stopped after the third probe (none follows: a stop is asked
    /// before each), after the second checksum (two chain ids checksummed), after the first
    /// prepare.
    #[pg_test]
    fn plan_stats_survive_every_exit() {
        let check = |rel: &pgrx::PgRelation, set: &str| -> crate::insert_merge::Record {
            crate::view::forget(rel);
            Spi::run(set).unwrap();
            let d = plan_deltas(|| crate::insert_merge::attempt(rel));
            Spi::run("RESET maintenance_work_mem; RESET bitbm25.test_stop_after").unwrap();
            let r = crate::insert_merge::last();
            assert_eq!(d, record_counts(&r), "{set}: {r:?}");
            r
        };
        let rel = segments("ps", 4);
        assert_eq!(check(&rel, "SET maintenance_work_mem = '1MB'").outcome, "deferred_planning");
        let r = check(&rel, "SET bitbm25.test_stop_after = 'probe:3'");
        assert_eq!((r.outcome, r.probes), ("interrupted", 3), "{r:?}");
        let r = check(&rel, "SET bitbm25.test_stop_after = 'checksum:2'");
        assert_eq!((r.outcome, r.checksummed.split(',').count()), ("interrupted", 2), "{r:?}");
        assert!(r.examined_bytes > 0);
        let r = check(&rel, "SET bitbm25.test_stop_after = 'prepare:1'");
        assert_eq!((r.outcome, r.prepares), ("interrupted", 1), "{r:?}");
        assert_eq!(check(&rel, "SELECT 1").outcome, "merged");
        let one = segments("ps1", 1);
        assert_eq!(check(&one, "SELECT 1").outcome, "no_run");
    }

    /// `k` in-flight records under distinct owners, each of `runs` runs: in each of `k` internal
    /// subtransactions, `runs` one-page claims with a page between them taken and given back,
    /// the subtransaction then released, so its record stays in flight until the transaction ends.
    fn records(rel: &pgrx::PgRelation, k: usize, runs: usize) {
        use crate::page::alloc;
        for _ in 0..k {
            // SAFETY: an internal subtransaction begun and released here, the caller's memory
            // context and resource owner restored after it (as `diag`'s subtransaction does)
            let (context, owner) = unsafe { (pg_sys::CurrentMemoryContext, pg_sys::CurrentResourceOwner) };
            unsafe {
                pg_sys::BeginInternalSubTransaction(std::ptr::null());
                pg_sys::MemoryContextSwitchTo(context);
            }
            for _ in 0..runs {
                alloc::claim(rel, 1);
                let gap = alloc::claim(rel, 1);
                alloc::release(rel, &[gap]);
            }
            // SAFETY: the subtransaction begun above.
            unsafe {
                pg_sys::ReleaseCurrentSubTransaction();
                pg_sys::MemoryContextSwitchTo(context);
                pg_sys::CurrentResourceOwner = owner;
            }
        }
    }

    /// I14, finding 11: per claim, the free set less every claim's pages is built once (its first
    /// hold), with no other `Runs::minus` in any of its holds and no manifest decoded in its later
    /// ones; per swap invocation (the preview and the locked update are counted apart), one sort of
    /// the in-flight runs and at most R + D sweep steps. With k = 1, 8 and 64 records of one and
    /// eight runs (64 of one), claims of 10 and 200 pages.
    #[pg_test]
    fn free_now_one_sweep() {
        use crate::page::alloc::{self, work};
        // 64 records of eight runs, with their gaps' runs in the released record, would fail the
        // allocator's room rule (finding 11): 1,024 runs of 8 bytes on one metapage
        for (k, runs) in [(1, 1), (8, 1), (64, 1), (1, 8), (8, 8)] {
            let t = format!("fs_{k}_{runs}");
            table(&t, "max_mutable_segment_size = 67108864");
            let rel = crate::testing::open_named(&format!("{t}_idx"));
            records(&rel, k, runs);
            for n in [10u32, 200] {
                work::take();
                let c = alloc::claim(&rel, n);
                let w = work::take();
                assert_eq!((w.effective_free, w.minus), (1, 1), "k {k}, {runs} runs, {n} pages: {w:?}");
                assert!(w.decodes <= 1, "the first hold's manifest only: {w:?}");
                // a swap publishing the claim: R in-flight runs, D its own
                let m = crate::page::meta::read_meta(&rel);
                let r: u64 = m.in_flight.iter().map(|c| c.pages.runs().len() as u64).sum();
                let released = m.in_flight.iter().filter(|r| r.owner == alloc::RELEASED_OWNER).map(|r| r.pages.runs().len() as u64).sum::<u64>();
                let d = c.pages.runs().len() as u64 + released + u64::from(m.manifest.pages) + 2;
                work::take();
                let c = crate::page::alloc::Claim { unused: c.pages.clone(), ..c };
                crate::page::manifest::swap(&rel, crate::page::manifest::Delta::ReplaceSegments { inputs: vec![], output: None, claims: vec![c] });
                let w = work::take();
                assert_eq!(w.sorts, 2, "one sort in the preview, one in the locked update: {w:?}");
                assert!(w.sweep_steps <= w.sweep_bound, "k {k}: {w:?}");
                assert!(w.sweep_bound <= 2 * (r + d + 4), "R + D twice, with the swap's own claim: R {r}, D {d}: {w:?}");
            }
        }
    }

    /// I14, finding 11: a merge swap's inputs, n = 2, 8 and 64 over 1,000 and 20,000 entries: the
    /// inputs' sort within n⌈log2 n⌉ comparisons each time it runs, the stale test and the
    /// replacement each within entries × ⌈log2(n + 1)⌉.
    #[pg_test]
    fn merge_swap_inputs_sorted() {
        use crate::page::alloc::work;
        for entries in [1_000u64, 20_000] {
            for n in [2u64, 8, 64] {
                let t = format!("ms_{entries}_{n}");
                table(&t, "max_mutable_segment_size = 67108864");
                insert(&t, 0, 50, 64);
                crate::test_helpers::flush_all(&format!("{t}_idx"));
                let rel = crate::testing::open_named(&format!("{t}_idx"));
                // entries - 1 more entries naming no pages (the swap reads none of their chains)
                let real = manifest_of(&format!("{t}_idx")).segments[0].clone();
                let fake = |i: u64| {
                    let mut e = real.clone();
                    e.chain = crate::page::chain::ChainRef { chain_id: 1_000_000 + i, pages: 0, ..real.chain };
                    e.exclusion = None;
                    e.pages = Default::default();
                    e
                };
                crate::page::manifest::swap(&rel, crate::page::manifest::Delta::AddSegments { segs: (1..entries).map(fake).collect(), flushed: None, claims: vec![] });
                let m = crate::page::meta::read_meta(&rel);
                let man = crate::page::manifest::read_manifest(&rel, &m);
                assert_eq!(man.segments.len() as u64, entries);
                let at = (entries / 2) as usize;
                let inputs: Vec<_> = man.segments[at..at + n as usize].iter().map(crate::page::manifest::MergeInput::of).collect();
                let output = Some(fake(entries));
                let log = |x: u64| u64::from(u64::BITS - (x - 1).leading_zeros());
                work::take();
                crate::page::manifest::swap(&rel, crate::page::manifest::Delta::ReplaceSegments { inputs, output, claims: vec![] });
                let w = work::take();
                // the stale test and the replacement each run twice (the preview, the update)
                assert!(w.input_sort_cmps <= 4 * n * log(n).max(1), "{entries}, {n}: sort {w:?}");
                assert!(w.stale_cmps <= 2 * entries * log(n + 1), "{entries}, {n}: stale {w:?}");
                assert!(w.replace_cmps <= 2 * (entries + 1) * log(n + 1), "{entries}, {n}: replace {w:?}");
            }
        }
    }

    /// The counters' identity: `attempts` is the sum of the nine outcomes.
    #[pg_test]
    fn counters_invariant() {
        table("ci", &format!("{SMALL}, merge_on_insert = true"));
        for s in 0..4 {
            insert("ci", s * 2000, 2000, 200);
        }
        let m = merges();
        assert!(m.attempts >= 4, "{m:?}");
        assert_eq!(m.attempts, m.merges + m.no_run + m.deferred_planning + m.skipped_busy + m.output_over_cap + m.interrupted + m.publish_busy + m.refused + m.errored, "{m:?}");
    }
}
