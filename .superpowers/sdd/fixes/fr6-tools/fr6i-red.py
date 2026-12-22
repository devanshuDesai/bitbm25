# fr6i-red.py: fixes-fr6 phase 2i, the test commit's edits (run from the worktree root): a test-build
# counter of the metapage read's RecoveryInProgress() calls, and the planner test that fails while
# every metapage read makes one.
def edit(p, old, new):
    s = open(p).read()
    assert s.count(old) == 1, f"{p}: anchor not found once"
    open(p, 'w').write(s.replace(old, new, 1))

edit('pg/src/testing.rs', "/// Engine schemas this backend built from descriptors", '''/// Calls this backend made to Postgres's `RecoveryInProgress()` for a metapage read
/// (`page::meta::recovery_in_progress`).
static RECOVERY_READS: AtomicU64 = AtomicU64::new(0);

pub(crate) fn count_recovery_read() {
    RECOVERY_READS.fetch_add(1, Relaxed);
}

pub(crate) fn recovery_reads() -> u64 {
    RECOVERY_READS.load(Relaxed)
}

/// Engine schemas this backend built from descriptors''')

edit('pg/src/page/meta.rs', '''    // SAFETY: a plain read of the recovery state.
    unsafe { pg_sys::RecoveryInProgress() }
}''', '''    #[cfg(any(test, feature = "pg_test"))]
    crate::testing::count_recovery_read();
    // SAFETY: a plain read of the recovery state.
    unsafe { pg_sys::RecoveryInProgress() }
}''')

p = 'pg/src/plan_tests.rs'
s = open(p).read()
assert s.endswith("    }\n}\n"), p
s = s[:-len("}\n")] + '''
    /// Planning a query again asks Postgres for the recovery state no more once recovery is
    /// over (fixes-fr6 phase 2i: each metapage read made a guarded `RecoveryInProgress()` call,
    /// about 160 instructions, and a plan of case 17's WHERE reads the metapage about twelve times).
    #[pg_test]
    fn planning_again_reads_no_recovery_state() {
        Spi::run(
            "CREATE TABLE r AS SELECT g AS id, 't' || (g % 7) AS title, 'apple w' || g AS body, 'k' || (g % 5) AS tag FROM generate_series(1, 50) g;
             CREATE INDEX r_idx ON r USING bitbm25 (title, body, tag bitbm25_keyword_ops)",
        )
        .unwrap();
        let q = "EXPLAIN (COSTS OFF) SELECT id FROM r WHERE title ==> 't3' AND body ==> 'apple' AND tag = 'k2'";
        Spi::run(q).unwrap();
        let before = crate::testing::recovery_reads();
        for _ in 0..10 {
            Spi::run(q).unwrap();
        }
        assert_eq!(crate::testing::recovery_reads() - before, 0, "ten plans after the first asked for the recovery state");
    }
}
'''
open(p, 'w').write(s)
