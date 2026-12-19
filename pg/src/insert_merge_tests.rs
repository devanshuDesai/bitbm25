//! Tests of write-path Task 10: the inserter's merge (`merge_on_insert`), one attempt per index
//! per statement that flushed, and its public counters (`backend_merges`, `segment_count`).

#[pgrx::pg_schema]
pub(crate) mod tests {
    use pgrx::prelude::*;

    use crate::test_helpers::twin_bits;
    use crate::testing::manifest_of;

    /// Flushes at 128 KiB (the option's least value), so a statement of a few hundred kilobytes
    /// flushes more than once.
    const SMALL: &str = "max_mutable_segment_size = 131072";

    /// This backend's `backend_merges()` row, by column name.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    struct Merges {
        attempts: i64,
        merges: i64,
        no_run: i64,
        deferred_planning: i64,
        skipped_busy: i64,
        output_over_cap: i64,
        interrupted: i64,
        publish_busy: i64,
        refused: i64,
        errored: i64,
    }

    fn merges() -> Merges {
        Spi::connect(|c| {
            let r = c.select("SELECT attempts, merges, no_run, deferred_planning, skipped_busy, output_over_cap, interrupted, publish_busy, refused, errored FROM bitbm25.backend_merges()", None, &[]).unwrap().first();
            let g = |i: usize| r.get::<i64>(i).unwrap().unwrap();
            Merges { attempts: g(1), merges: g(2), no_run: g(3), deferred_planning: g(4), skipped_busy: g(5), output_over_cap: g(6), interrupted: g(7), publish_busy: g(8), refused: g(9), errored: g(10) }
        })
    }

    fn flushes() -> i64 {
        Spi::get_one::<i64>("SELECT bitbm25.backend_flushes()").unwrap().unwrap()
    }

    /// `rows` rows of `bytes` bytes of words that hardly repeat, from seed `from`.
    fn insert(table: &str, from: i64, rows: i64, bytes: i64) {
        Spi::run(&format!("INSERT INTO {table} (body) SELECT bitbm25.test_entropy_text(i, {bytes}) FROM generate_series({from}, {from} + {rows} - 1) i")).unwrap();
    }

    fn table(t: &str, with: &str) {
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

    /// With the option off, a flushing statement makes no attempt; on, it makes one.
    #[pg_test]
    fn insert_merge_off() {
        table("mf", SMALL);
        let (before, f) = (merges(), flushes());
        insert("mf", 0, 2000, 200);
        assert!(flushes() > f, "the statement flushed");
        assert_eq!(merges().attempts, before.attempts, "off: no attempt");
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
    fn chain_ids(index: &str) -> String {
        let ids: Vec<String> = manifest_of(index).segments.iter().map(|e| e.chain.chain_id.to_string()).collect();
        format!("ARRAY[{}]::int8[]", ids.join(","))
    }

    /// `test_merge_run`'s row: outcome, chain ids taken, claimed pages, heap peak.
    fn merge_run_row(index: &str, ids: &str, budget: u64, cap: u64) -> (String, i64, i64, i64) {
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
