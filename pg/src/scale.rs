//! Execution and scale (piece 5): its settings.

/// `bitbm25.build_summary_min_duration` (ms): a build that takes at least this long ends with a
/// NOTICE of its rows, segments, bytes, workers and seconds; -1 never.
pub(crate) static BUILD_SUMMARY_MIN_DURATION: pgrx::GucSetting<i32> = pgrx::GucSetting::<i32>::new(60_000);

/// `bitbm25.enable_parallel_build`: on, a build uses the workers Postgres plans for it
/// (`max_parallel_maintenance_workers`); off, it builds serially whatever was planned.
pub(crate) static ENABLE_PARALLEL_BUILD: pgrx::GucSetting<bool> = pgrx::GucSetting::<bool>::new(true);

pub(crate) fn register_gucs() {
    pgrx::GucRegistry::define_int_guc(
        c"bitbm25.build_summary_min_duration",
        c"Reports a bitbm25 index build that takes at least this long with a NOTICE.",
        c"The NOTICE gives the rows, segments, bytes, workers and seconds of the build; -1 never reports.",
        &BUILD_SUMMARY_MIN_DURATION,
        -1,
        i32::MAX,
        pgrx::GucContext::Userset,
        pgrx::GucFlags::UNIT_MS,
    );
    pgrx::GucRegistry::define_bool_guc(
        c"bitbm25.enable_parallel_build",
        c"Lets a bitbm25 index build use the parallel workers Postgres plans for it.",
        c"Off: every build is serial, whatever max_parallel_maintenance_workers allows.",
        &ENABLE_PARALLEL_BUILD,
        pgrx::GucContext::Userset,
        pgrx::GucFlags::default(),
    );
}
