//! Tests of the inserter merge's trace (measure builds; write-path I7, I9, I15, I29): the lines
//! `bitbm25 insert merge:` logs for an attempt (`selected`, `claim`, `grown`, `end`) beside the
//! swap and claim lines it makes, each read back against the attempt's own record
//! (`test_last_merge`) and the index.

#[pgrx::pg_schema]
pub(crate) mod tests {
    use pgrx::prelude::*;

    use crate::insert_merge_tests::tests::{insert, table, SMALL};
    use crate::test_helpers::{field, log_lines, lsn};

    /// The pages `text` names (`first-last` runs, comma-separated).
    fn pages_in(text: &str) -> Vec<u32> {
        text.split(',')
            .filter(|r| !r.is_empty())
            .flat_map(|r| {
                let (a, b) = r.split_once('-').expect("a run");
                a.parse::<u32>().unwrap()..=b.parse::<u32>().unwrap()
            })
            .collect()
    }

    fn insert_merge_lines(lines: &[String]) -> Vec<&String> {
        lines.iter().filter(|l| l.starts_with("bitbm25 insert merge:")).collect()
    }

    fn phases(lines: &[&String]) -> Vec<String> {
        lines.iter().map(|l| field(l, "phase").to_string()).collect()
    }

    fn index_oid(name: &str) -> String {
        crate::testing::open_named(name).oid().to_u32().to_string()
    }

    /// An attempt that merges logs `selected` (its run, planning's generation and manifest size,
    /// the budget, the estimate by class and the sizing bound), then `claim` (its pages and
    /// holds), then the manifest claim and swap lines of its publication, then `end` with its
    /// outcome. Each is read back against the attempt's record.
    #[pg_test]
    fn trace_inserter_merge() {
        table("tm", &format!("{SMALL}, merge_on_insert = true"));
        let oid = index_oid("tm_idx");
        Spi::run("SET bitbm25.trace_swaps = on").unwrap();
        let lines = log_lines("bitbm25 ", || insert("tm", 0, 4000, 200));
        let r = crate::insert_merge::last();
        assert_eq!(r.outcome, "merged", "{r:?}");
        let mine = insert_merge_lines(&lines);
        assert_eq!(phases(&mine), ["selected", "claim", "end"], "{lines:#?}");
        for l in &mine {
            assert_eq!(field(l, "index"), oid, "{l}");
        }
        let (sel, claim, end) = (mine[0], mine[1], mine[2]);
        // selected: what the attempt admitted, as it recorded it
        assert_eq!(field(sel, "inputs"), r.inputs, "{sel}");
        assert_eq!(field(sel, "generation"), r.planned_generation.to_string(), "{sel}");
        assert_eq!(field(sel, "manifest"), r.manifest_bytes.to_string(), "{sel}");
        assert_eq!(field(sel, "budget"), r.budget.to_string(), "{sel}");
        assert_eq!(field(sel, "estimate"), r.estimate.unwrap().to_string(), "{sel}");
        assert_eq!(field(sel, "bound"), r.bound.unwrap().to_string(), "{sel}");
        let terms: Vec<(&str, u64)> = field(sel, "terms").split(',').map(|t| t.split_once(':').map(|(c, b)| (c, b.parse().unwrap())).expect("class:bytes")).collect();
        let classes: Vec<&str> = terms.iter().map(|t| t.0).collect();
        let want: Vec<String> = (1..=12).map(|i| format!("E{i}")).chain((1..=6).map(|i| format!("A{i}"))).collect();
        assert_eq!(classes, want.iter().map(String::as_str).collect::<Vec<_>>(), "the engine's classes E1 to E12 (E13 is the bound), then the AM's A1 to A6: {sel}");
        let sum = |p: &str| terms.iter().filter(|t| t.0.starts_with(p)).map(|t| t.1).sum::<u64>();
        assert_eq!((sum("E"), sum("A")), (r.engine.unwrap() as u64, r.am.unwrap() as u64), "{sel}");
        assert_eq!(sum("E") + sum("A"), r.estimate.unwrap() as u64, "the terms sum to the estimate: {sel}");
        // claim: its pages, holds and statistics
        assert_eq!(pages_in(field(claim, "pages")).iter().map(u32::to_string).collect::<Vec<_>>().join(","), r.claimed_pages, "{claim}");
        assert_eq!((field(claim, "holds"), field(claim, "free_scans"), field(claim, "max_hold_extended")), (r.holds.to_string().as_str(), r.free_scans.to_string().as_str(), r.max_hold_extended.to_string().as_str()), "{claim}");
        let extended = field(claim, "pre_extended").parse::<i64>().unwrap() + field(claim, "hold_extended").parse::<i64>().unwrap();
        assert_eq!(extended, r.extended, "{claim}");
        assert!(lsn(field(claim, "claim_lsn")) > 0, "{claim}");
        // the publication: the manifest's claim, then the merge's swap, which the attempt's own
        // metadata capture made the next generation, and `who` the inserter
        let swap = lines.iter().find(|l| l.starts_with("bitbm25 swap:") && field(l, "kind") == "merge").unwrap_or_else(|| panic!("a merge swap line: {lines:#?}"));
        assert_eq!((field(swap, "who"), field(swap, "op"), field(swap, "refused"), field(swap, "added")), ("inserter", "0", "0", "1"), "{swap}");
        assert_eq!(field(swap, "removed"), r.inputs.split(',').count().to_string(), "{swap}");
        assert_eq!(field(swap, "generation"), (r.planned_generation + 1).to_string(), "{swap}");
        let at = |l: &String| lines.iter().position(|x| x == l).unwrap();
        assert!(at(sel) < at(claim) && at(claim) < at(swap) && at(swap) < at(end), "selected, claim, swap, end: {lines:#?}");
        // end: how it ended, and the largest gap between its checks for an interrupt
        assert_eq!(field(end, "outcome"), "merged", "{end}");
        field(end, "max_check_gap_us").parse::<u64>().unwrap();
        // off: none of them
        Spi::run("SET bitbm25.trace_swaps = off").unwrap();
        assert!(log_lines("bitbm25 ", || insert("tm", 4000, 4000, 200)).is_empty());
    }

    /// An attempt that leaves no merge still ends with one `end` line naming its outcome (here,
    /// of an index with no segment to merge).
    #[pg_test]
    fn trace_attempt_ends() {
        table("te", "max_mutable_segment_size = 67108864");
        let oid = index_oid("te_idx");
        Spi::run("SET bitbm25.trace_swaps = on").unwrap();
        // a one-segment index has nothing to merge
        let lines = log_lines("bitbm25 ", || {
            Spi::run(&format!("SELECT bitbm25.test_insert_merge({oid}::oid)")).unwrap();
        });
        assert_eq!(phases(&insert_merge_lines(&lines)), ["end"], "{lines:#?}");
        let end = insert_merge_lines(&lines)[0];
        let r = crate::insert_merge::last();
        assert_ne!(r.outcome, "merged", "{r:?}");
        assert_eq!((field(end, "index"), field(end, "outcome")), (oid.as_str(), r.outcome), "{end}");
    }

    /// A manifest that grew past what the admission allows by the swap (under the structure lock)
    /// ends the attempt `deferred_planning` with a `grown` line, and no swap of its own.
    #[pg_test]
    fn trace_grown_at_swap() {
        use crate::merge::BEFORE_SWAP;
        fn grow(_: &pgrx::PgRelation) {
            Spi::run("SET bitbm25.test_manifest_cap = '1'").unwrap();
        }
        table("tg", &format!("{SMALL}, merge_on_insert = true"));
        let oid = index_oid("tg_idx");
        Spi::run("SET bitbm25.trace_swaps = on").unwrap();
        BEFORE_SWAP.with(|h| h.set(Some(grow)));
        let lines = log_lines("bitbm25 ", || insert("tg", 0, 4000, 200));
        Spi::run("RESET bitbm25.test_manifest_cap").unwrap();
        let r = crate::insert_merge::last();
        assert_eq!(r.outcome, "deferred_planning", "{r:?}");
        let mine = insert_merge_lines(&lines);
        assert_eq!(phases(&mine), ["selected", "claim", "grown", "end"], "{lines:#?}");
        let grown = mine[2];
        assert_eq!((field(grown, "index"), field(grown, "at"), field(grown, "budget")), (oid.as_str(), "swap", r.budget.to_string().as_str()), "{grown}");
        assert_eq!(field(grown, "manifest"), crate::testing::meta_of("tg_idx").manifest.bytes.to_string(), "the manifest the check read, which this attempt never swapped: {grown}");
        assert!(field(grown, "estimate").parse::<u64>().is_ok(), "{grown}");
        assert_eq!(field(mine[3], "outcome"), "deferred_planning");
        assert!(!lines.iter().any(|l| l.starts_with("bitbm25 swap:") && field(l, "kind") == "merge"), "no merge swap: {lines:#?}");
    }

    /// The four ways a claim ends, as the `claim` line prints them: its pages, or `full`,
    /// `grown=<bytes>` or `stopped` in their place, its statistics all the same.
    #[pg_test]
    fn trace_claim_phase_formats() {
        use crate::measure::{claim_phase, ClaimEnd};
        use crate::page::alloc::{ClaimStats, Runs};
        table("tf", "max_mutable_segment_size = 67108864");
        let rel = crate::testing::open_named("tf_idx");
        let oid = index_oid("tf_idx");
        Spi::run("SET bitbm25.trace_swaps = on").unwrap();
        let stats = ClaimStats { holds: 3, free_scans: 1, pre_extended: 64, hold_extended: 100, max_hold_extended: 64 };
        let pages = Runs::from_runs(vec![(5, 3), (9, 1)]);
        let line = |end: ClaimEnd| log_lines("bitbm25 ", || claim_phase(&rel, end, &stats, 0x1_0000_00A0)).remove(0);
        let stat = "holds=3 free_scans=1 pre_extended=64 hold_extended=100 max_hold_extended=64 claim_lsn=1/000000A0";
        assert_eq!(line(ClaimEnd::Pages(&pages)), format!("bitbm25 insert merge: index={oid} phase=claim pages=5-7,9-9 {stat}"));
        assert_eq!(line(ClaimEnd::Full), format!("bitbm25 insert merge: index={oid} phase=claim full {stat}"));
        assert_eq!(line(ClaimEnd::Grown(4_194_305)), format!("bitbm25 insert merge: index={oid} phase=claim grown=4194305 {stat}"));
        assert_eq!(line(ClaimEnd::Stopped), format!("bitbm25 insert merge: index={oid} phase=claim stopped {stat}"));
    }

    /// The gap clock: the interval between two checks for a pending interrupt, the clock starting
    /// again whenever an injection point returns (so a park inside a point is no gap), and the
    /// attempt's line reporting the largest.
    #[pg_test]
    fn trace_check_gap_clock() {
        use crate::measure::{gap_check, gap_start, gap_stop};
        let max = || {
            Spi::run("SET bitbm25.trace_swaps = on").unwrap();
            let line = log_lines("bitbm25 ", || crate::measure::attempt_end(7, "merged")).remove(0);
            field(&line, "max_check_gap_us").parse::<u64>().unwrap()
        };
        gap_start();
        std::thread::sleep(std::time::Duration::from_millis(40));
        gap_check();
        assert!(max() >= 40_000, "a check 40 ms after the start is a gap of at least that");
        // a long wait inside an injection point, then a check: only the time since it returned counts
        gap_start();
        std::thread::sleep(std::time::Duration::from_millis(60));
        crate::inject::injection_point(c"bitbm25-test-gap");
        gap_check();
        assert!(max() < 40_000, "the clock restarted when the point returned: {}", max());
        gap_stop();
        gap_check();
        assert!(max() < 40_000, "a stopped clock measures nothing");
    }
}
