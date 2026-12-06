//! Query shape's SQL forms (piece 3): `bitbm25.alias` for several analyses of one column, and the
//! settings of multi-source plans.

use pgrx::prelude::*;

/// Which multi-source form a query is forced to (`bitbm25.debug_multi_index`), where it applies.
#[derive(Clone, Copy, Debug, PartialEq, Eq, pgrx::PostgresGucEnum)]
pub(crate) enum MultiForm {
    #[name = c"auto"]
    Auto,
    #[name = c"intersect"]
    Intersect,
    #[name = c"union"]
    Union,
    #[name = c"matcher"]
    Matcher,
}

/// `bitbm25.enable_index_probe`: residual atoms other Postgres indexes answer become bitmap
/// sources of a multi-source scan (TIN's index probe). Off: they stay filters.
pub(crate) static ENABLE_INDEX_PROBE: pgrx::GucSetting<bool> = pgrx::GucSetting::<bool>::new(true);
/// `bitbm25.debug_multi_index`: forces a multi-source form where it applies (tests, comparisons).
pub(crate) static DEBUG_MULTI_INDEX: pgrx::GucSetting<MultiForm> = pgrx::GucSetting::<MultiForm>::new(MultiForm::Auto);

/// Registers query shape's settings, in `_PG_init` (before the prefix is reserved).
pub(crate) fn register_gucs() {
    pgrx::GucRegistry::define_bool_guc(
        c"bitbm25.enable_index_probe",
        c"Lets other Postgres indexes (btree and the like) narrow a bitbm25 scan as bitmap sources.",
        c"Off: a restriction another index answers stays a filter on the bitbm25 scan's rows.",
        &ENABLE_INDEX_PROBE,
        pgrx::GucContext::Userset,
        pgrx::GucFlags::default(),
    );
    pgrx::GucRegistry::define_enum_guc(
        c"bitbm25.debug_multi_index",
        c"Forces how a query with leaves on several indexes combines them: auto, intersect, union or matcher.",
        c"A form that does not apply to the query is ignored with a NOTICE.",
        &DEBUG_MULTI_INDEX,
        pgrx::GucContext::Userset,
        pgrx::GucFlags::default(),
    );
}

#[pg_schema]
mod bitbm25 {
    use pgrx::prelude::*;

    /// `value` itself: in an index definition and a query alike, `bitbm25.alias(col, 'name')` is an
    /// index column of its own (its own analysis, statistics and positions) over `col`'s value.
    /// A C function, not SQL: Postgres would inline a SQL one back to `col` (query-shape ruling 5).
    #[pg_extern(immutable, strict, parallel_safe)]
    fn alias(value: pgrx::AnyElement, name: &str) -> pgrx::AnyElement {
        let _ = name; // the alias's name tells two analyses of one column apart; it changes nothing
        value
    }
}
