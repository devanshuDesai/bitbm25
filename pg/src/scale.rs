//! Execution and scale (wave 4, Part A): the switches of the scan's heap access and planning,
//! each off until the wave gate sets its default (plan ruling R3).

pub(crate) static ENABLE_READ_STREAM: pgrx::GucSetting<bool> = pgrx::GucSetting::<bool>::new(false);

/// Registers the settings, in `_PG_init`.
pub(crate) fn register_gucs() {
    pgrx::GucRegistry::define_bool_guc(
        c"bitbm25.enable_read_stream",
        c"Fetches a bitbm25 scan's heap rows through a read stream, its pages read ahead of the rows.",
        c"Off: each row is fetched on its own as it is returned.",
        &ENABLE_READ_STREAM,
        pgrx::GucContext::Userset,
        pgrx::GucFlags::default(),
    );
}
