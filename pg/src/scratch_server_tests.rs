//! Tests of the server-wide scratch meter on W0m (write-path Task 10 review M4, finding 8's W0m
//! half; the same tests as head's pg/src/scratch_server_tests.rs, with VACUUM's merge where head
//! has the inserter's): one process's side (`Meter`) and the segment's (`Shared`) on memory of a
//! test's own, so what other tests' merges do to the server's real segment can't move an exact
//! count, and the real entry points and engine against a segment the test points the backend at.
//!
//! The control across sessions (a writer still connected, a third session reading) is TAP
//! (t/049_scratch_server.pl): a `#[pg_test]` is one session.

#[pgrx::pg_schema]
pub(crate) mod tests {
    use std::sync::atomic::Ordering::Relaxed;

    use pgrx::prelude::*;

    use crate::scale_build_tests::{cleanup, flush};
    use crate::scratch_server::{Meter, Shared, METER};
    use crate::testing::open_named;

    fn segment() -> &'static Shared {
        Box::leak(Box::new(Shared::new()))
    }

    fn fields(s: &Shared) -> (i64, i64, u64) {
        (s.live.load(Relaxed), s.peak.load(Relaxed), s.missed.load(Relaxed))
    }

    /// The backend's meter pointed at a segment of the test's own while it lives; the meter's
    /// counting restored when it drops.
    struct Private {
        seg: &'static Shared,
        was: Option<&'static Shared>,
    }

    impl Private {
        fn enter() -> Private {
            let seg = segment();
            Private { seg, was: METER.swap_segment(Some(seg)) }
        }
    }

    impl Drop for Private {
        fn drop(&mut self) {
            METER.swap_segment(self.was);
            METER.skipping(false);
        }
    }

    /// Table `t (id int, body text)` and its index `t_idx` with `n` segments, one flush each.
    fn segments(t: &str, n: usize) -> String {
        Spi::run(&format!("CREATE TABLE {t} (id int, body text); CREATE INDEX {t}_idx ON {t} USING bitbm25 (body)")).unwrap();
        for k in 0..n {
            let docs = bitbm25::oracle::corpus(400, 50 + k as u64, 40);
            let values: Vec<String> = docs.iter().enumerate().map(|(i, d)| format!("({}, '{d}')", k * 1000 + i)).collect();
            Spi::run(&format!("INSERT INTO {t} VALUES {}", values.join(","))).unwrap();
            flush(&format!("{t}_idx"));
        }
        let idx = format!("{t}_idx");
        assert_eq!(count(&idx), n as i64, "the fixture's segments");
        idx
    }

    fn info(idx: &str, field: &str) -> i64 {
        Spi::get_one::<i64>(&format!("SELECT (bitbm25.index_info('{idx}'::regclass)->'segments'->>'{field}')::bigint")).unwrap().unwrap()
    }

    fn count(idx: &str) -> i64 {
        info(idx, "count")
    }

    #[pg_guard]
    unsafe extern "C-unwind" fn nothing_dead(_tid: pg_sys::ItemPointer, _state: *mut std::ffi::c_void) -> bool {
        false
    }

    /// `ambulkdelete` on `idx` as VACUUM calls it, with no row dead.
    fn bulk_delete(idx: &str) {
        let rel = open_named(idx);
        let mut info = pg_sys::IndexVacuumInfo { index: rel.as_ptr(), ..Default::default() };
        // SAFETY: the arguments VACUUM passes: the open index, no earlier result, a callback.
        unsafe { crate::vacuum::bulk_delete(&mut info, std::ptr::null_mut(), Some(nothing_dead), std::ptr::null_mut()) };
    }

    // ---- one process's side ----

    /// A process counts what it adds, the peak is the most `live` was, and it takes back no more
    /// than it gave: a release of bytes another process gave, or none, takes nothing.
    #[pg_test]
    fn meter_counts_and_takes_back() {
        let (m, s) = (Meter::new(), segment());
        m.attach_to(s);
        m.observe(100);
        assert_eq!(fields(s), (100, 100, 0));
        m.observe(50);
        m.observe(-100);
        assert_eq!(fields(s), (50, 150, 0), "live is what is held; peak, the most it was");
        let other = Meter::new();
        other.attach_to(s);
        other.observe(30);
        m.observe(-60);
        assert_eq!(fields(s), (30, 150, 0), "m held 50: it takes back 50, not the other's 30");
        assert_eq!(m.mine(), 0);
        m.observe(-5);
        assert_eq!(fields(s), (30, 150, 0), "a process that holds nothing takes back nothing");
        other.observe(-30);
        assert_eq!(s.read(), Ok((0, 150)));
    }

    /// Growth that is not counted is `missed` in the segment at once, never in `live`; a read
    /// refuses while it is nonzero (never a short count), and a reset clears it only when nothing
    /// counted is held: with `live` above 0 the reset starts its interval and still refuses.
    #[pg_test]
    fn uncounted_growth_is_missed_at_once() {
        let (m, s) = (Meter::new(), segment());
        m.attach_to(s);
        m.skipping(true);
        m.observe(70);
        assert_eq!(fields(s), (0, 0, 70), "in the segment while the writer is alive, uncounted");
        assert_eq!(s.read(), Err(70), "a read of that raises: it is never a short count");
        m.observe(-70);
        assert_eq!(fields(s), (0, 0, 70), "its release takes nothing from live");
        m.skipping(false);
        m.observe(10);
        assert_eq!(s.reset(), Err(70), "live is 10: nothing is cleared, and the reset says so");
        assert_eq!(fields(s), (10, 10, 70), "but its interval began: peak = live");
        m.observe(-10);
        assert_eq!(s.reset(), Ok((0, 0)), "with nothing held, the reset clears what was missed");
        assert_eq!(fields(s), (0, 0, 0));
        assert_eq!(s.read(), Ok((0, 0)));
    }

    /// A process that has no segment yet reports what it grew when it has one, at its attach (the
    /// window the load-time attach closes; a preloaded library's backend has it until its first
    /// entry point), and a process that leaves gives back what it still holds.
    #[pg_test]
    fn a_process_without_the_segment_reports_when_it_has_it() {
        let (m, s) = (Meter::new(), segment());
        m.observe(40);
        assert!(!m.attached());
        assert_eq!(m.unreported(), 40);
        assert_eq!(s.read(), Ok((0, 0)), "the segment can't know yet");
        m.attach_to(s);
        assert_eq!(s.read(), Err(40), "reported at the attach");
        assert_eq!(m.unreported(), 0);
        let held = Meter::new();
        held.attach_to(s);
        held.observe(25);
        assert_eq!(fields(s).0, 25);
        held.leave();
        assert_eq!(fields(s).0, 0, "an exit gives back what the process still held");
        // an exit with growth still unreported reports it too
        let late = Meter::new();
        late.observe(9);
        late.attach_to(s);
        late.leave();
        assert_eq!(fields(s).2, 49);
    }

    /// Reset is `store` then `fetch_max` with `live` read again, so a writer that grew between its
    /// first read and its store leaves `peak >= live`; one that grew and released there is before
    /// the reset (the reset is defined against a quiescent state or a synchronized interval).
    #[pg_test]
    fn reset_keeps_peak_at_least_live() {
        let (m, s) = (Meter::new(), segment());
        m.attach_to(s);
        assert_eq!(s.reset_with(|| m.observe(100)), Ok((100, 100)));
        assert!(s.peak.load(Relaxed) >= s.live.load(Relaxed), "peak >= live after a reset a writer grew in");
        let (m, s) = (Meter::new(), segment());
        m.attach_to(s);
        assert_eq!(s.reset_with(|| {
            m.observe(100);
            m.observe(-100);
        }), Ok((0, 0)), "grown and released before the store: before the reset");
        // and after it, a writer's growth is in the new interval
        m.observe(60);
        assert_eq!(s.read(), Ok((60, 60)));
    }

    // ---- the entry points and the engine ----

    /// VACUUM's merge (amvacuumcleanup) counts the scratch it writes into the segment: exactly the
    /// engine's own count of this process's scratch at its peak, which holds the assembled segment
    /// (W0's engine builds the whole output in scratch), and all of it released when the merge is
    /// over; nothing is missed.
    #[pg_test]
    fn vacuum_merge_counts_scratch() {
        let p = Private::enter();
        let idx = segments("sv1", 3);
        ::bitbm25::take_scratch_peak(); // the engine's peak from here
        cleanup(&idx);
        assert_eq!(count(&idx), 1, "VACUUM's cleanup merged the three segments");
        let engine = ::bitbm25::take_scratch_peak() as i64;
        let (live, peak, missed) = fields(p.seg);
        assert_eq!((live, missed), (0, 0), "every scratch byte released, none missed");
        assert_eq!(peak, engine, "the segment's peak is the engine's own count of this process's scratch");
        let merged = info(&idx, "bytes");
        assert!(merged > 0 && peak >= merged, "peak {peak} holds the assembled segment ({merged} bytes)");
        assert_eq!(METER.mine(), 0, "the process holds nothing");
        assert_eq!(p.seg.read(), Ok((0, peak)));
    }

    /// The control (I10): with `bitbm25.test_skip_scratch_attach` on, the merge's scratch is not
    /// counted and the segment says so at once: a read raises `scratch-meter-incomplete`, naming
    /// the function a harness calls, and keeps raising until a reset with nothing held clears it.
    #[pg_test]
    fn skipped_attach_is_seen_at_once() {
        let p = Private::enter();
        let idx = segments("sv2", 3);
        Spi::run("SET bitbm25.test_skip_scratch_attach = on").unwrap();
        cleanup(&idx);
        Spi::run("RESET bitbm25.test_skip_scratch_attach").unwrap();
        assert_eq!(count(&idx), 1, "VACUUM's cleanup merged the three segments");
        let (live, peak, missed) = fields(p.seg);
        assert_eq!((live, peak), (0, 0), "nothing was counted");
        let merged = info(&idx, "bytes");
        assert!(missed >= merged as u64, "the segment's own bytes were missed: {missed} of {merged}");
        let err = crate::diag::catching(|| Spi::get_two::<i64, i64>("SELECT live, peak FROM bitbm25.measure_scratch_server(false)")).expect_err("a read of an incomplete meter raises");
        assert!(err.starts_with("scratch-meter-incomplete"), "{err}");
        let err = crate::diag::catching(|| Spi::get_two::<i64, i64>("SELECT live, peak FROM bitbm25.measure_scratch_server(false)")).expect_err("and keeps raising");
        assert!(err.starts_with("scratch-meter-incomplete"), "{err}");
        let cleared = Spi::get_two::<i64, i64>("SELECT live, peak FROM bitbm25.measure_scratch_server(true)").unwrap();
        assert_eq!(cleared, (Some(0), Some(0)), "a reset with nothing held clears it");
        assert_eq!(fields(p.seg).2, 0);
        // and with the attach back, the same merge is counted again
        let idx = segments("sv3", 3);
        cleanup(&idx);
        let (live, peak, missed) = fields(p.seg);
        assert_eq!((live, missed), (0, 0));
        assert!(peak > 0, "counted again");
    }

    /// Every entry point that may write scratch attaches: with the control on, each leaves this
    /// process not counting. (A parallel build's worker is another process, and attaches in
    /// `bitbm25_parallel_build_main`, as on head.)
    #[pg_test]
    fn every_entry_point_attaches() {
        let _p = Private::enter();
        let idx = segments("sv4", 3);
        Spi::run("SET bitbm25.test_skip_scratch_attach = on").unwrap();
        let entries: [(&str, &dyn Fn()); 3] = [
            ("amvacuumcleanup", &|| cleanup(&idx)),
            ("ambulkdelete", &|| bulk_delete(&idx)),
            ("ambuild", &|| Spi::run("CREATE INDEX sv4_built ON sv4 USING bitbm25 (body)").unwrap()),
        ];
        for (name, entry) in entries {
            METER.skipping(false);
            entry();
            assert!(METER.is_skipping(), "{name} didn't call scratch_server_attach");
        }
        Spi::run("RESET bitbm25.test_skip_scratch_attach").unwrap();
    }

    /// `bitbm25.measure_scratch_server`, against the server's own segment: one row, the segment
    /// mapped (`GetNamedDSMSegment`), `peak >= live >= 0`.
    #[pg_test]
    fn measure_scratch_server_reads_the_segment() {
        assert!(METER.attached(), "attached when the library loaded (before any entry point or read)");
        let (live, peak) = Spi::get_two::<i64, i64>("SELECT live, peak FROM bitbm25.measure_scratch_server(false)").unwrap();
        let (live, peak) = (live.unwrap(), peak.unwrap());
        assert!(live >= 0 && peak >= live, "live {live}, peak {peak}");
    }
}
