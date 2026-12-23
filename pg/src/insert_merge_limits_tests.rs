//! Tests of write-path Task 10's planning limits and selection (findings 6 and 7 of the
//! revision 13 re-check): each limit reached on its own, the fifth run reached, files missing
//! across statements, an output past its limit. Each drives `insert_merge::attempt` on a fixture
//! it has just read (finding 5), so the run planned is the run measured, or real statements where
//! the statements' own flushes are the subject.

#[pgrx::pg_schema]
pub(crate) mod tests {
    use std::collections::BTreeSet;
    use std::sync::Arc;

    use pgrx::prelude::*;

    use crate::descriptor::Descriptor;
    use crate::insert_merge_tests::tests::{chain_ids, flushes, merge_run_row, merges, seg_files, set_budget, stamp_state, table};
    use crate::merge::{admits, am_bytes, examine_budget, insert_cap, PlanStats, Planned, RejectionKey, Run, FIXED_BYTES, K_PLAN, K_READ, REJECTIONS};
    use crate::page::manifest::SegmentEntry;
    use crate::test_helpers::{flush_all, row_ids};
    use crate::testing::{manifest_of, meta_of, open_named};

    fn never() -> bool {
        false
    }

    /// `t`(id, tenant, body): 6,400 rows over 64 tenants at build, indexed on (body, tenant),
    /// partitioned into `ranges` key ranges, flushing at `flush_bytes` of pending rows.
    fn ranged(t: &str, ranges: u32, flush_bytes: u64, with: &str) {
        Spi::run(&format!(
            "CREATE TABLE {t} (id int, tenant int, body text);
             INSERT INTO {t} SELECT i, i % 64, 'w' || (i % 7) || ' t' || (i % 300) FROM generate_series(1, 6400) i;
             CREATE INDEX {t}_idx ON {t} USING bitbm25 (body, tenant) WITH (partition_by = 'tenant', target_segment_count = {ranges}, max_mutable_segment_size = {flush_bytes}{with})"
        ))
        .unwrap();
    }

    /// One flush: `rows` rows of tenant `tenant`, ids from `from`, body the SQL `text` of `i`.
    fn flush_rows(t: &str, tenant: i32, from: i64, rows: i64, text: &str) {
        Spi::run(&format!("INSERT INTO {t} SELECT i, {tenant}, {text} FROM generate_series({from}, {from} + {rows} - 1) i")).unwrap();
        flush_all(&format!("{t}_idx"));
    }

    /// The range each segment of `index` lies in (None: it spans ranges), from verified parts.
    fn ranges_of(index: &str) -> Vec<Option<u16>> {
        let rel = open_named(index);
        let v = crate::view::open_view(&rel);
        let r = v.desc.ranges.clone().expect("ranges");
        let cols = v.desc.key_columns();
        v.parts.iter().map(|p| r.place(&cols.iter().map(|&c| p.segment.column_bounds(c as u16)).collect::<Vec<_>>())).collect()
    }

    // ---- the map limit ----

    /// I20, I8, finding 6: eight ranges of twelve flushes each (and the build's eight segments),
    /// the newest 80 each with an exclusion, so every run among them is `Excluded` and none could
    /// merge before the limit. Cold, the attempt maps the 64 newest and the 65th mapping is asked
    /// and refused: `probed` is those 64, newest first, `maps` 64, `limit` 'maps', the attempt
    /// ends `deferred_planning` with nothing taken or claimed. It drives `attempt` on the fixture
    /// as it stands, so the cache directory and STAMP are the same before and after (a statement's
    /// own flush would add a file and a segment to group). Twelve flushes a range stand for the
    /// plan's 200: the limit counts mappings, not segments, and 96 entries pass 64.
    #[pg_test]
    fn insert_map_limit_reached() {
        ranged("ml", 8, 67_108_864, "");
        let built = manifest_of("ml_idx").segments.len();
        // 96 flushes, twelve in each of the eight ranges (eight tenants a range), four rows each
        for k in 0..96i64 {
            flush_rows("ml", ((k % 8) * 8 + (k / 8) % 8) as i32, 100_000 + 10 * k, 4, "'x' || i");
        }
        let segs = manifest_of("ml_idx").segments;
        assert_eq!(segs.len(), built + 96);
        // the newest 80 each lose one row of theirs
        for (k, e) in segs.iter().enumerate().skip(built + 16) {
            let list = row_ids("ml", &format!("id = {}", 100_000 + 10 * (k - built) as i64)).iter().map(u64::to_string).collect::<Vec<_>>().join(",");
            Spi::run(&format!("SELECT bitbm25.test_exclusion_swap('ml_idx'::regclass, {}, ARRAY[{list}]::int8[])", e.chain.chain_id)).unwrap();
        }
        let segs = manifest_of("ml_idx").segments;
        assert!(segs[segs.len() - 80..].iter().all(|e| e.exclusion.is_some()) && segs[segs.len() - 81].exclusion.is_none(), "exactly the newest 80 carry an exclusion");
        let newest: Vec<String> = segs.iter().rev().take(64).map(|e| e.chain.chain_id.to_string()).collect();
        let rel = open_named("ml_idx");
        crate::view::forget(&rel);
        let (files, stamp, meta, was) = (seg_files("ml_idx"), stamp_state(), meta_of("ml_idx"), crate::insert_merge::counters());
        crate::insert_merge::attempt(&rel);
        let r = crate::insert_merge::last();
        let now = crate::insert_merge::counters();
        assert_eq!(r.outcome, "deferred_planning", "{r:?}");
        assert_eq!(r.probed, newest.join(","), "the 64 newest, newest first: {r:?}");
        assert_eq!((r.probes, r.maps, r.limit, r.prepares), (64, 64, "maps", 0), "{r:?}");
        assert_eq!((r.chain_ids_taken, r.claimed_pages.as_str()), (0, ""), "{r:?}");
        assert!(now.left_excluded > was.left_excluded, "runs among the mapped were left Excluded");
        assert_eq!(now.left_over_budget, was.left_over_budget);
        let after = meta_of("ml_idx");
        assert_eq!((after.next_chain_id, after.in_flight, after.generation), (meta.next_chain_id, meta.in_flight, meta.generation), "nothing taken, claimed or published");
        assert_eq!(seg_files("ml_idx"), files, "no cache file built or removed");
        assert_eq!(stamp_state(), stamp, "STAMP untouched");
    }

    /// Codex M2: every file mapped counts toward the map limit, one whose header then fails its
    /// check included. Eight ranges, 72 flushes (80 entries with the build's), every cache file's
    /// header corrupted in one byte its checksum covers (its length kept): cold, each probe maps a
    /// file and finds its header bad, and the 65th mapping is refused: `probes` and `maps` 64,
    /// `limit` 'maps', and `PROBES` (`map_raw`'s own count; each probe here maps a file) 64 too,
    /// with nothing taken or claimed (RED: a bad header returned before its mapping was counted, so
    /// the attempt mapped every entry).
    #[pg_test]
    fn insert_map_limit_counts_bad_headers() {
        use std::sync::atomic::Ordering::Relaxed;
        ranged("mb", 8, 67_108_864, "");
        for k in 0..72i64 {
            flush_rows("mb", ((k % 8) * 8 + (k / 8) % 8) as i32, 100_000 + 10 * k, 4, "'x' || i");
        }
        let rel = open_named("mb_idx");
        crate::view::forget(&rel);
        let meta = meta_of("mb_idx");
        let segs = manifest_of("mb_idx").segments;
        assert!(segs.len() > 64 + 8, "{} entries", segs.len());
        for e in &segs {
            let path = crate::cache::segment_path(&rel, meta.incarnation, e);
            let mut bytes = std::fs::read(&path).unwrap_or_else(|err| panic!("{}: {err}", path.display()));
            assert_eq!(bytes.len() as u64, e.chain.bytes, "{}: as long as its entry says", path.display());
            // inside the header's checksummed bytes, past the fields checked before the checksum
            bytes[24] ^= 0xff;
            std::fs::write(&path, &bytes).unwrap();
        }
        let header = std::fs::read(crate::cache::segment_path(&rel, meta.incarnation, &segs[0])).unwrap();
        assert!(bitbm25::Segment::metadata_bytes(&header).is_err(), "the fixture's headers fail their check");
        let (stamp, probed) = (stamp_state(), crate::cache::PROBES.load(Relaxed));
        crate::insert_merge::attempt(&rel);
        let r = crate::insert_merge::last();
        assert_eq!(r.outcome, "deferred_planning", "{r:?}");
        assert_eq!((r.probes, r.maps, r.limit, r.prepares), (64, 64, "maps", 0), "{r:?}");
        assert_eq!(crate::cache::PROBES.load(Relaxed) - probed, 64, "64 files mapped, each counted: {r:?}");
        assert_eq!((r.chain_ids_taken, r.claimed_pages.as_str()), (0, ""), "{r:?}");
        let after = meta_of("mb_idx");
        assert_eq!((after.next_chain_id, after.in_flight, after.generation), (meta.next_chain_id, meta.in_flight, meta.generation), "nothing taken, claimed or published");
        assert_eq!(stamp_state(), stamp, "STAMP untouched");
    }

    // ---- the examination limit ----

    /// I20, I8, finding 6: warm (every entry mapped by a query, none verified) and partitioned, so
    /// grouping checksums each entry for its bounds, newest first, and the checksums reach the
    /// examination budget (twice the cap) after a few segments, before any probe or mapping (the
    /// slots serve them): `limit` 'examined', and since the newest entries lie in distinct ranges
    /// and the ones past the limit are barriers, no run is admitted, so prepares 0, nothing taken or
    /// claimed, `deferred_planning`. I8: the charge refuses before it passes the budget: the bytes
    /// examined are within it, and with the refused entry's bytes past it.
    #[pg_test]
    fn insert_examined_limit_reached() {
        // eight ranges, a 128 KiB flush (a cap of 512 KiB, so an examination budget of 1 MiB), and
        // flushes of about 150 kB each, one in each range in turn
        ranged("ex", 8, 131_072, "");
        let built = manifest_of("ex_idx").segments.len();
        let text = "bitbm25.test_entropy_text(i, 200)";
        let size = || manifest_of("ex_idx").segments.last().unwrap().chain.bytes;
        flush_rows("ex", 0, 100_000, 100, text);
        let rows = (150_000 * 100 / size()).clamp(20, 500) as i64;
        let rel = open_named("ex_idx");
        let cap = insert_cap(crate::options::flush_bytes(&rel), crate::options::from_relation(&rel).max_merged_segment_kb);
        let budget = examine_budget(cap);
        assert_eq!(budget, 1 << 20, "twice the cap of {cap}");
        let (mut k, mut total) = (1i64, size());
        while total < 2 * budget {
            flush_rows("ex", ((k % 8) * 8) as i32, 100_000 + 1_000 * k, rows, text);
            total += size();
            k += 1;
            assert!(k < 80, "{total} bytes of flushes after {k}");
        }
        let segs = manifest_of("ex_idx").segments;
        let sizes: Vec<u64> = segs[built + 1..].iter().map(|e| e.chain.bytes).collect();
        assert!(sizes.iter().all(|&b| b > 40_000 && b <= cap / 2), "each flush a segment of 40 kB to half the cap: {sizes:?}");
        // warm: every segment mapped by a query, none verified
        crate::view::forget(&rel);
        Spi::run("SELECT bitbm25.test_search('ex_idx'::regclass, 'x', 1)").unwrap();
        for e in &segs {
            let state = Spi::get_one::<String>(&format!("SELECT state FROM bitbm25.test_mapping_state('ex_idx'::regclass, {})", e.chain.chain_id)).unwrap().unwrap();
            assert_eq!(state, "unverified", "segment {}", e.chain.chain_id);
        }
        let (before, meta) = (merges(), meta_of("ex_idx"));
        crate::insert_merge::attempt(&rel);
        let r = crate::insert_merge::last();
        let after = merges();
        assert_eq!((r.outcome, r.limit, r.probes, r.maps, r.prepares), ("deferred_planning", "examined", 0, 0, 0), "{r:?}");
        assert_eq!(after.deferred_planning - before.deferred_planning, 1);
        assert!(r.checksummed.split(',').count() >= 2, "several entries were examined first: {r:?}");
        assert!(r.examined_bytes as u64 <= budget && budget < (r.examined_bytes + r.limit_charge) as u64, "examined {} within {budget}, and {} more past it", r.examined_bytes, r.limit_charge);
        assert_eq!((r.chain_ids_taken, r.claimed_pages.as_str()), (0, ""), "{r:?}");
        let now = meta_of("ex_idx");
        assert_eq!((now.next_chain_id, now.in_flight, now.generation), (meta.next_chain_id, meta.in_flight, meta.generation), "nothing taken, claimed or published");
    }

    // ---- the output's limit ----

    /// An older segment of one document of 70,000 terms and two short rows (lengths past u16),
    /// then a newer of 20,000 short rows, whose lengths a merge widens: the output is wider than
    /// the two inputs together.
    fn widened(t: &str) {
        table(t, "max_mutable_segment_size = 67108864");
        Spi::run(&format!("INSERT INTO {t} (body) SELECT string_agg('d' || (k % 3000), ' ') FROM generate_series(1, 70000) k")).unwrap();
        Spi::run(&format!("INSERT INTO {t} (body) VALUES ('d1 d2'), ('d3')")).unwrap();
        flush_all(&format!("{t}_idx"));
        crate::pending::as_a_new_transaction(); // (past 16,384 rows the INSERT flushes too)
        Spi::run(&format!("INSERT INTO {t} (body) SELECT 'a' || i FROM generate_series(1, 20000) i")).unwrap();
        flush_all(&format!("{t}_idx"));
    }

    /// This process's scratch directories now (`pgsql_tmp<pid>.bitbm25.<n>`).
    pub(crate) fn scratch_dirs() -> Vec<String> {
        let probe = crate::build::scratch_dir(pg_sys::InvalidOid);
        let base = probe.0.parent().unwrap().to_path_buf();
        let own = probe.0.file_name().unwrap().to_owned();
        let prefix = format!("pgsql_tmp{}.bitbm25.", std::process::id());
        std::fs::read_dir(base).unwrap().filter_map(Result::ok).map(|e| e.file_name()).filter(|n| *n != own).filter_map(|n| n.into_string().ok()).filter(|n| n.starts_with(&prefix)).collect()
    }

    /// C10, I8, finding 6: an output whose assembly passes the cap. The two segments fit the cap
    /// together (the run is a candidate, admitted: `prepares` 1, `refusal` ''), but the merge
    /// widens every length, so its output passes the cap: `output_over_cap`, no chain id, no claim,
    /// no scratch left, the manifest as it was. The record keeps the engine's refusal text, which
    /// names the limit that refused the write: the output's, never the scratch's aggregate.
    #[pg_test]
    fn scratch_limit_left() {
        // a twin merged under a wide cap gives the output's size
        widened("sl1");
        let twin = chain_ids("sl1_idx");
        assert_eq!(merge_run_row("sl1_idx", &twin, 1 << 40, 256 << 20).0, "merged");
        let output = manifest_of("sl1_idx").segments[0].chain.bytes;
        widened("sl2");
        let segs = manifest_of("sl2_idx").segments;
        // (a flush makes a segment of at most 16,384 rows, so three here, one run)
        assert_eq!(segs.len(), 3, "{:?}", segs.iter().map(|e| (e.rows, e.chain.bytes)).collect::<Vec<_>>());
        let inputs: u64 = segs.iter().map(|e| e.chain.bytes).sum();
        assert!(output > inputs + 4096, "the output ({output} bytes) is wider than the inputs together ({inputs})");
        let kb = inputs.div_ceil(1024);
        assert!(kb >= 64 && kb * 1024 < output, "a cap of {kb} kB holds the inputs ({inputs}) and not the output ({output})");
        Spi::run(&format!("ALTER INDEX sl2_idx SET (max_merged_segment_size = {kb})")).unwrap();
        let rel = open_named("sl2_idx");
        let (before, meta, ids) = (merges(), meta_of("sl2_idx"), chain_ids("sl2_idx"));
        crate::insert_merge::attempt(&rel);
        let r = crate::insert_merge::last();
        assert_eq!(r.outcome, "output_over_cap", "{r:?}");
        assert_eq!(r.inputs, list(&segs.iter().map(|e| e.chain.chain_id).collect::<Vec<_>>()), "the fixture's segments");
        assert_eq!((r.prepares, r.refusal, r.chain_ids_taken, r.claimed_pages.as_str()), (1, "", 0, ""), "admitted, then refused by assembly: {r:?}");
        assert!(r.over_cap.contains("merge's output"), "the output's limit refused the write, not the scratch's: {}", r.over_cap);
        assert_eq!(merges().output_over_cap - before.output_over_cap, 1);
        assert_eq!(scratch_dirs(), Vec::<String>::new(), "scratch empty");
        let after = meta_of("sl2_idx");
        assert_eq!((after.next_chain_id, after.in_flight, after.generation), (meta.next_chain_id, meta.in_flight, meta.generation), "nothing taken, claimed or published");
        assert_eq!(chain_ids("sl2_idx"), ids);
    }

    // ---- the fifth run ----

    /// The planner's candidate runs of `index` as it stands (newest first), by chain id, with the
    /// entries they index: planned under a budget nothing exceeds, so the first is admitted and
    /// every other left a candidate. Leaves this backend's mappings and rejections as it found them.
    struct Candidates {
        entries: Vec<SegmentEntry>,
        runs: Vec<Run>,
        desc: Arc<Descriptor>,
        incarnation: u64,
    }

    impl Candidates {
        fn of(index: &str) -> Candidates {
            let rel = open_named(index);
            let meta = meta_of(index);
            let desc = crate::descriptor::read_descriptor(&rel, &meta);
            let entries = crate::page::manifest::read_manifest(&rel, &meta).segments;
            let mut stats = PlanStats::default();
            let (planned, _prepared) = crate::merge::plan(&rel, &desc, &meta, 1 << 40, never, &mut stats, &mut |_| {});
            let Planned::Runs { runs, .. } = planned else { panic!("{planned:?}") };
            let runs = runs.into_iter().filter(|r| r.rejected.is_none()).collect();
            crate::view::forget(&rel);
            REJECTIONS.with(|r| *r.borrow_mut() = Default::default());
            Candidates { entries, runs, desc, incarnation: meta.incarnation }
        }

        fn ids(&self, run: &Run) -> Vec<u64> {
            run.members.iter().map(|&i| self.entries[i].chain.chain_id).collect()
        }

        fn bytes(&self, ids: &[u64]) -> u64 {
            self.entries.iter().filter(|e| ids.contains(&e.chain.chain_id)).map(|e| e.chain.bytes).sum()
        }

        fn key(&self, index: &pgrx::PgRelation, run: &Run) -> RejectionKey {
            RejectionKey::of(index.oid(), self.incarnation, &self.entries, run, self.desc.id())
        }
    }

    fn list(ids: &[u64]) -> String {
        ids.iter().map(u64::to_string).collect::<Vec<_>>().join(",")
    }

    /// A table of five key ranges (`with`: more index options): the five newest-first runs are the
    /// range of the two oldest flushes (`short` rows each, text from `light`) and four more of two
    /// flushes each (`rows` rows each, text from `heavy`). Each flush's chain id and its first
    /// row's id, oldest first.
    fn five_runs(t: &str, short: i64, light: &str, rows: i64, heavy: &str, with: &str) -> Vec<(u64, i64)> {
        ranged(t, 5, 1_048_576, with);
        let built = manifest_of(&format!("{t}_idx")).segments.len();
        let mut firsts = Vec::new();
        for s in 0..2 {
            firsts.push(10_000 + 1000 * s);
            flush_rows(t, 0, firsts[firsts.len() - 1], short, light);
        }
        for (r, tenant) in [16, 32, 45, 58].into_iter().enumerate() {
            for s in 0..2 {
                firsts.push(100_000 * (r as i64 + 1) + 50_000 * s);
                flush_rows(t, tenant, firsts[firsts.len() - 1], rows, heavy);
            }
        }
        let segs = manifest_of(&format!("{t}_idx")).segments;
        assert_eq!(segs.len(), built + 10);
        let placed = ranges_of(&format!("{t}_idx"));
        let mine: BTreeSet<Option<u16>> = placed[built..].iter().cloned().collect();
        assert_eq!(mine.len(), 5, "five ranges: {placed:?}");
        segs[built..].iter().map(|e| e.chain.chain_id).zip(firsts).collect()
    }

    /// The need of a run (its estimate with the AM terms, and FIXED_BYTES) read the way a
    /// planner's first look at it would: from `test_prepare_run`.
    fn need(index: &str, ids: &[u64]) -> u64 {
        Spi::get_one::<i64>(&format!("SELECT bitbm25.test_prepare_run('{index}'::regclass, ARRAY[{}]::int8[])", list(ids))).unwrap().unwrap() as u64 + FIXED_BYTES
    }

    /// I20, I31, RC-I14, finding 6: five runs, the four newest each over the budget at their
    /// estimate, the fifth within it. The fixture is feasible at every size: ten flushes after the
    /// build, a 4 MiB cap, the four newest runs of 12,000-row segments (their estimates scale with
    /// rows) and the oldest of two 100-row ones; the budget is the middle of the fifth's need and
    /// the four's least, read in the state the attempt then plans (cold mappings). Attempt 1 prepares
    /// four and ends `deferred_planning` at `limit` 'prepares', its examination charges exactly
    /// what planning's walk makes of them; attempt 2 answers the four from their remembered
    /// estimates (warm: none probed) and merges the fifth; a run whose exclusion then changes is
    /// left `Excluded` before any preparation, its old rejection gone and the other three kept.
    #[pg_test]
    fn planning_reaches_fifth() {
        let made = five_runs("pa", 100, "'w' || (i % 7) || ' f' || i", 12_000, "'w' || (i % 7) || ' g' || (i % 50)", "");
        let flushed: Vec<u64> = made.iter().map(|f| f.0).collect();
        let rel = open_named("pa_idx");
        let c = Candidates::of("pa_idx");
        assert_eq!(c.runs.len(), 5, "five candidate runs: {:?}", c.runs);
        let runs: Vec<Vec<u64>> = c.runs.iter().map(|r| c.ids(r)).collect();
        assert_eq!(runs[4], vec![flushed[0], flushed[1]], "the oldest flushes are the fifth run: {runs:?}");
        assert!(runs[..4].iter().all(|r| r.iter().any(|id| flushed[2..].contains(id))), "the four newest runs hold the heavy flushes: {runs:?}");
        let needs: Vec<u64> = runs.iter().map(|r| need("pa_idx", r)).collect();
        let (small, big) = (needs[4], *needs[..4].iter().min().unwrap());
        assert!(big > small + (512 << 10), "the fifth run's need ({small}) is well under the four's (least {big}): {needs:?}");
        let budget = ((small + big) / 2) & !1023;
        let manifest_bytes = meta_of("pa_idx").manifest.bytes;
        assert!(crate::merge::planning(manifest_bytes, budget).is_ok(), "the budget {budget} is above planning's floor");
        let cap = insert_cap(crate::options::flush_bytes(&rel), crate::options::from_relation(&rel).max_merged_segment_kb);

        // attempt 1, cold
        crate::view::forget(&rel);
        set_budget(budget);
        let was = crate::insert_merge::counters();
        crate::insert_merge::attempt(&rel);
        let r = crate::insert_merge::last();
        let now = crate::insert_merge::counters();
        assert_eq!((r.outcome, r.limit, r.prepares), ("deferred_planning", "prepares", 4), "{r:?}");
        let prepared: Vec<String> = runs[..4].iter().map(|r| format!("{{{}}}", list(r))).collect();
        assert_eq!(r.prepared, prepared.join(","), "the four newest runs, newest first: {r:?}");
        assert_eq!(now.left_over_budget - was.left_over_budget, 4);
        // each refused run was remembered at its estimate, which with the AM terms is over the budget
        for run in &c.runs[..4] {
            let (value, metadata) = REJECTIONS.with(|m| m.borrow().remembered(&c.key(&rel, run))).expect("the refused run is remembered");
            let am = am_bytes(metadata, 0, manifest_bytes, cap).unwrap();
            assert!(!admits(value + am, budget), "remembered {value} + {am} is over the budget {budget}");
        }
        // the grouping examined every entry once, then each run's bytes were charged to size it
        let all: u64 = c.entries.iter().map(|e| e.chain.bytes).sum();
        let sized: u64 = runs.iter().map(|r| c.bytes(r)).sum();
        assert_eq!(r.examined_bytes as u64, all + sized, "examined: every entry once, then each of the five runs sized: {r:?}");
        assert_eq!((r.probes, r.maps), (c.entries.len() as i64, c.entries.len() as i64), "{r:?}");

        // attempt 2, warm: the four are answered from memory, the fifth merges
        let was = crate::insert_merge::counters();
        crate::insert_merge::attempt(&rel);
        let r = crate::insert_merge::last();
        let now = crate::insert_merge::counters();
        assert_eq!(r.outcome, "merged", "{r:?}");
        assert_eq!(r.inputs, list(&runs[4]), "the fifth run");
        assert_eq!(r.prepared, format!("{{{}}}", list(&runs[4])), "only the fifth prepared: {r:?}");
        assert_eq!((r.probes, r.prepares), (0, 1), "{r:?}");
        assert_eq!(now.left_over_budget - was.left_over_budget, 4, "the four left over the budget again, by their remembered estimates");
        assert_eq!(REJECTIONS.with(|m| m.borrow().over_count(rel.oid())), 4);

        // an exclusion on a member of the newest run: that run is Excluded, its old key goes, the other three stay
        let target = runs[0][runs[0].len() - 1];
        let first_id = made.iter().find(|f| f.0 == target).expect("the newest run's newest member is a flush").1;
        let ids = row_ids("pa", &format!("id = {first_id}"));
        assert_eq!(ids.len(), 1);
        Spi::run(&format!("SELECT bitbm25.test_exclusion_swap('pa_idx'::regclass, {target}, ARRAY[{}]::int8[])", list(&ids))).unwrap();
        let was = crate::insert_merge::counters();
        crate::insert_merge::attempt(&rel);
        let r = crate::insert_merge::last();
        let now = crate::insert_merge::counters();
        assert_eq!(r.outcome, "no_run", "{r:?}");
        assert_eq!((now.left_excluded - was.left_excluded, now.left_over_budget - was.left_over_budget), (1, 3), "{r:?}");
        assert_eq!(r.prepared, "", "none prepared: the excluded run never reaches preparation");
        assert_eq!(REJECTIONS.with(|m| m.borrow().over_count(rel.oid())), 3, "the changed run's old key gone, three kept");
        Spi::run("RESET maintenance_work_mem").unwrap();
    }

    /// Finding 4 (M3): a dynamic rejection made first is counted when it is made. planning_reaches_
    /// fifth's five runs at its budget: none is left statically, the newest is prepared and left
    /// over the budget at its estimate, and the stop after that first preparation ends the attempt
    /// `interrupted` in the next run's. Its one rejection is already counted, and nothing else.
    #[pg_test]
    fn dynamic_rejection_counted_first() {
        five_runs("pd", 100, "'w' || (i % 7) || ' f' || i", 12_000, "'w' || (i % 7) || ' g' || (i % 50)", "");
        let rel = open_named("pd_idx");
        let c = Candidates::of("pd_idx");
        assert!(c.runs.len() == 5 && c.runs.iter().all(|r| r.rejected.is_none()), "five candidates, none left statically: {:?}", c.runs);
        let needs: Vec<u64> = c.runs.iter().map(|r| need("pd_idx", &c.ids(r))).collect();
        let budget = ((needs[4] + *needs[..4].iter().min().unwrap()) / 2) & !1023;
        crate::view::forget(&rel);
        set_budget(budget);
        let was = crate::insert_merge::counters();
        Spi::run("SET bitbm25.test_stop_after = 'prepare:1'").unwrap();
        crate::insert_merge::attempt(&rel);
        Spi::run("RESET bitbm25.test_stop_after; RESET maintenance_work_mem").unwrap();
        let r = crate::insert_merge::last();
        let now = crate::insert_merge::counters();
        assert_eq!((now.attempts - was.attempts, now.interrupted - was.interrupted), (1, 1), "{r:?}");
        let left = |c: &crate::insert_merge::Counters| [c.left_over_cap, c.left_excluded, c.left_barrier, c.left_under_target, c.left_singleton, c.left_not_cached, c.left_damaged, c.left_over_budget];
        let delta: Vec<u64> = left(&now).iter().zip(left(&was)).map(|(n, w)| n - w).collect();
        assert_eq!(delta, [0, 0, 0, 0, 0, 0, 0, 1], "only the newest run, left over the budget, is counted: {r:?}");
        assert!(r.prepared.starts_with(&format!("{{{}}}", list(&c.ids(&c.runs[0])))), "the newest run was the one prepared first: {r:?}");
    }

    /// I20, RC-I14, finding 6: a refusal at the engine's lower bound uses no prepare slot. At a
    /// budget above planning's cost and the headers (A3) and short of every run's bound, all five
    /// runs are refused: more than the four a prepare may spend, none prepared, `limit` unset
    /// (the attempt looked at every candidate: `no_run`), each remembered at its bound. The next
    /// attempt answers them from memory with nothing probed; raised, the budget prepares and
    /// merges the newest run. (The plan's four-refused-then-one-merged case needs a bound over the
    /// fifth run's estimate, which the engine can't make: E12 alone is 2 MiB (src/prepared.rs
    /// `2 * SECTION_WRITER_BYTES`), and a key may be 2,692 bytes at most (options.rs
    /// `max_token_bytes`), so a lexicon group bounds a key at 43 KB and E13 at about half a
    /// megabyte with two inputs.)
    #[pg_test]
    fn planning_bounds_take_no_prepare() {
        // every flush holds 100 distinct keys of 2,560 bytes (the option's most is 2,692): the engine's
        // bound on a run's inputs reads its lexicon groups' bytes, so it is large for every run
        let long = "repeat(md5(i::text), 80)";
        let flushed: Vec<u64> = five_runs("pb", 60, long, 60, long, ", max_token_bytes = 2692").iter().map(|f| f.0).collect();
        let rel = open_named("pb_idx");
        let c = Candidates::of("pb_idx");
        assert_eq!(c.runs.len(), 5, "{:?}", c.runs);
        let runs: Vec<Vec<u64>> = c.runs.iter().map(|r| c.ids(r)).collect();
        assert_eq!(runs[4], vec![flushed[0], flushed[1]]);
        let manifest_bytes = meta_of("pb_idx").manifest.bytes;
        let headers: u64 = c.entries.iter().map(|e| bitbm25::Segment::metadata_bytes(&std::fs::read(crate::cache::segment_path(&rel, c.incarnation, e)).unwrap()).unwrap()).sum();
        crate::view::forget(&rel);
        // and the slot tables' growth (A3, Codex I2), and the five refusals' memory (Task 10 fix 4)
        let room = crate::view::Room::of(rel.oid(), crate::merge::INSERT_MAP_LIMIT).bytes();
        let budget = (K_READ + K_PLAN) * manifest_bytes + FIXED_BYTES + room + headers + REJECTIONS.with(|m| m.borrow().over_growth(5)) + 1024;
        set_budget(budget);
        let was = crate::insert_merge::counters();
        crate::insert_merge::attempt(&rel);
        let r = crate::insert_merge::last();
        let now = crate::insert_merge::counters();
        assert_eq!((r.outcome, r.limit, r.prepares, r.prepared.as_str()), ("no_run", "", 0, ""), "{r:?}");
        assert_eq!(now.left_over_budget - was.left_over_budget, 5, "five runs over the budget at their bound, one more than a prepare may spend: {r:?}");
        let cap = insert_cap(crate::options::flush_bytes(&rel), crate::options::from_relation(&rel).max_merged_segment_kb);
        for (run, ids) in c.runs.iter().zip(&runs) {
            let (bound, metadata) = crate::merge::bound_of(&rel, ids);
            let (value, held) = REJECTIONS.with(|m| m.borrow().remembered(&c.key(&rel, run))).expect("remembered");
            assert_eq!((value, held), (bound, metadata), "remembered at its lower bound, never at an estimate");
            assert!(!admits(bound + am_bytes(metadata, 0, manifest_bytes, cap).unwrap(), budget));
        }
        // warm, the next attempt answers from memory: nothing probed or prepared
        let was = crate::insert_merge::counters();
        crate::insert_merge::attempt(&rel);
        let r = crate::insert_merge::last();
        let now = crate::insert_merge::counters();
        assert_eq!((r.outcome, r.probes, r.prepares), ("no_run", 0, 0), "{r:?}");
        assert_eq!(now.left_over_budget - was.left_over_budget, 5);
        // a budget past every need prepares the newest run and merges it
        set_budget(1 << 30);
        crate::insert_merge::attempt(&rel);
        let r = crate::insert_merge::last();
        assert_eq!((r.outcome, r.prepares), ("merged", 1), "{r:?}");
        assert_eq!(r.prepared, format!("{{{}}}", list(&runs[0])), "the newest run");
        Spi::run("RESET maintenance_work_mem").unwrap();
    }

    // ---- files missing across statements ----

    /// I4, finding 6: real flushing statements, one attempt each, every one moving the
    /// generation. In front of an older eligible run (cached files) lie `missing` entries whose
    /// cache files are removed, each a run of two (a segment of 22 to 32 kB, a 64 kB cap), and
    /// every statement's own flush lands as an above-cap segment, so `OverCap`, a free reason, is
    /// all else in the way. This backend's mappings are evicted after the files go, so a removed
    /// file really is a probe. A miss splits a pair and leaves a segment with no partner, which
    /// needs no probe, so the exact counts depend on the runs each attempt leaves; the test asserts
    /// what holds whichever they are: every attempt's probes within 256 and as listed; no chain id
    /// probed twice before the wrap; every probed id a removed file's or one the older run's; the
    /// older run merged within ⌈M / 256⌉ + 1 attempts (M the removed files probed through it); the
    /// attempt after it finding only remembered misses and free reasons (`no_run`, no removed file
    /// probed) and wrapping; the one after probing removed files again.
    fn missing_progress(t: &str, missing: i64, partitioned: bool) {
        let idx = format!("{t}_idx");
        let make = |t: &str| {
            if partitioned {
                ranged(t, 8, 131_072, "");
            } else {
                Spi::run(&format!("CREATE TABLE {t} (id int, tenant int, body text); CREATE INDEX {t}_idx ON {t} USING bitbm25 (body) WITH (max_mutable_segment_size = 131072)")).unwrap();
            }
        };
        let flush = |t: &str, from: i64, rows: i64, tenant: i64| {
            Spi::run(&format!("INSERT INTO {t} SELECT i, {tenant}, bitbm25.test_entropy_text(i, 64) FROM generate_series({from}, {from} + {rows} - 1) i")).unwrap();
            flush_all(&format!("{t}_idx"));
        };
        // a segment's bytes a row under this index, to size the rest (22 to 32 kB: three never fit a
        // 64 kB cap, two always)
        make("mpc");
        let before = manifest_of("mpc_idx").segments.len();
        flush("mpc", 0, 300, 0);
        let per_row = manifest_of("mpc_idx").segments[before].chain.bytes as f64 / 300.0;
        let rows = (27_000.0 / per_row) as i64;
        make(t);
        let built = manifest_of(&idx).segments.len();
        // the older eligible run (two cached files), then the entries whose files go, two to a
        // range in turn so each pair is one run
        for s in 0..2 + missing {
            flush(t, 1_000_000 + s * 10_000, rows, (s / 2) % 8 * 8);
        }
        let segs = manifest_of(&idx).segments;
        assert_eq!(segs.len() as i64, built as i64 + 2 + missing);
        let ids: Vec<u64> = segs[built..].iter().map(|e| e.chain.chain_id).collect();
        let (older, gone) = (ids[..2].to_vec(), ids[2..].to_vec());
        let cap = 64u64 << 10;
        for e in &segs[built..] {
            assert!(e.chain.bytes > cap / 3 && e.chain.bytes <= cap / 2, "a segment of {} bytes is a pair's half of a {cap} byte cap", e.chain.bytes);
        }
        {
            let rel = open_named(&idx);
            let incarnation = meta_of(&idx).incarnation;
            for e in &segs[built + 2..] {
                std::fs::remove_file(crate::cache::segment_path(&rel, incarnation, e)).unwrap();
            }
            crate::view::forget(&rel);
        }
        Spi::run(&format!("ALTER INDEX {idx} SET (max_merged_segment_size = 64, merge_on_insert = true)")).unwrap();

        let removed: BTreeSet<u64> = gone.iter().copied().collect();
        let mut steps = Vec::new();
        for s in 0..8i64 {
            let (f, was, known) = (flushes(), merges().attempts, manifest_of(&idx).segments.iter().map(|e| e.chain.chain_id).collect::<BTreeSet<u64>>());
            Spi::run(&format!("INSERT INTO {t} SELECT i, 0, bitbm25.test_entropy_text(i, 200) FROM generate_series({}, {} + 1999) i", 5_000_000 + s * 10_000, 5_000_000 + s * 10_000)).unwrap();
            assert!(flushes() > f, "statement {s} flushed");
            assert_eq!(merges().attempts - was, 1, "one attempt a statement");
            // what the statement added: its flushes, above the cap, and the merge's output if it merged
            let added: Vec<u64> = manifest_of(&idx).segments.iter().filter(|e| !known.contains(&e.chain.chain_id)).map(|e| e.chain.bytes).collect();
            assert!(added.iter().filter(|&&b| b > cap).count() >= 1 && added.iter().filter(|&&b| b <= cap).count() <= 1, "the statement's own flushes are above the cap {cap}: {added:?}");
            steps.push(crate::insert_merge::last());
            if steps.iter().position(|r| r.outcome == "merged").is_some_and(|m| steps.len() >= m + 3) {
                break;
            }
        }
        let probed: Vec<Vec<u64>> = steps.iter().map(|r| r.probed.split(',').filter(|s| !s.is_empty()).map(|s| s.parse().unwrap()).collect()).collect();
        let merged = steps.iter().position(|r| r.outcome == "merged").unwrap_or_else(|| panic!("the older run never merged: {steps:#?}"));
        assert!(steps.len() >= merged + 3, "attempts after the merge: {steps:#?}");
        for (r, p) in steps.iter().zip(&probed) {
            assert!(r.probes <= 256 && r.probes as usize == p.len(), "probes {} of {}: {r:?}", r.probes, p.len());
        }
        let mut seen = BTreeSet::new();
        for p in &probed[..=merged] {
            for id in p {
                assert!(seen.insert(*id), "chain {id} probed twice before the wrap: {probed:?}");
            }
        }
        let misses = seen.iter().filter(|id| removed.contains(*id)).count() as i64;
        assert!(merged as i64 + 1 <= (misses + 255) / 256 + 1, "merged at attempt {} after {misses} misses probed", merged + 1);
        if !partitioned {
            assert!(seen.iter().all(|id| removed.contains(id) || older.contains(id)), "every probed id a removed file's or the older run's: {probed:?}");
            assert_eq!(steps[merged].inputs, list(&older), "the older run's two chain ids");
        } else {
            let inputs: Vec<u64> = steps[merged].inputs.split(',').map(|s| s.parse().unwrap()).collect();
            assert!(inputs.len() >= 2 && inputs.iter().all(|id| !removed.contains(id)), "a run of cached files merged: {:?}", steps[merged]);
        }
        let after = &steps[merged + 1];
        // under `partition_by` the merge's output, a new entry whose bounds grouping reads, is the one
        // probe: a file that exists, never a removed one
        assert_eq!((after.outcome, after.probes <= partitioned as i64), ("no_run", true), "only remembered misses and free reasons: {after:?}");
        assert!(probed[merged + 1].iter().all(|id| !removed.contains(id)), "no removed file probed: {after:?}");
        let again = &steps[merged + 2];
        assert!(probed[merged + 2].iter().any(|id| removed.contains(id)), "after the wrap the removed files are probed again: {again:?}");
    }

    #[pg_test]
    fn missing_files_progress() {
        missing_progress("mu", 600, false);
    }

    /// Under `partition_by`, grouping probes every entry for its bounds, one probe per missing
    /// entry: 300 of them pass 256, and the same invariants hold, grouping consulting the misses
    /// first (I12).
    #[pg_test]
    fn missing_files_progress_partitioned() {
        missing_progress("mp", 300, true);
    }
}
