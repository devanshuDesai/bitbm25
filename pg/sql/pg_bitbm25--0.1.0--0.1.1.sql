-- pg_bitbm25 0.1.0 -> 0.1.1: the inserter's merge (the merge_on_insert index option).
-- The option itself, and the index method's aminsertcleanup, come with the library; these are
-- the version's two new functions, as CREATE EXTENSION at 0.1.1 defines them.

\echo Use "ALTER EXTENSION pg_bitbm25 UPDATE TO '0.1.1'" to load this file. \quit

CREATE FUNCTION bitbm25."backend_merges"() RETURNS TABLE (
	"attempts" bigint,  /* i64 */
	"merges" bigint,  /* i64 */
	"no_run" bigint,  /* i64 */
	"deferred_planning" bigint,  /* i64 */
	"skipped_busy" bigint,  /* i64 */
	"output_over_cap" bigint,  /* i64 */
	"interrupted" bigint,  /* i64 */
	"publish_busy" bigint,  /* i64 */
	"refused" bigint,  /* i64 */
	"errored" bigint,  /* i64 */
	"left_over_cap" bigint,  /* i64 */
	"left_excluded" bigint,  /* i64 */
	"left_barrier" bigint,  /* i64 */
	"left_under_target" bigint,  /* i64 */
	"left_singleton" bigint,  /* i64 */
	"left_not_cached" bigint,  /* i64 */
	"left_damaged" bigint,  /* i64 */
	"left_over_budget" bigint,  /* i64 */
	"release_deferred" bigint,  /* i64 */
	"probes" bigint,  /* i64 */
	"maps" bigint,  /* i64 */
	"prepares" bigint,  /* i64 */
	"examined_bytes" bigint,  /* i64 */
	"extended_blocks" bigint,  /* i64 */
	"publish_wait_ms" double precision,  /* f64 */
	"plan_ms" double precision,  /* f64 */
	"merge_lock_wait_ms" double precision,  /* f64 */
	"flushed_segments" bigint,  /* i64 */
	"flushed_bytes" bigint,  /* i64 */
	"structure_waits" bigint,  /* i64 */
	"structure_wait_ms" double precision,  /* f64 */
	"publication_waits" bigint,  /* i64 */
	"publication_wait_ms" double precision  /* f64 */
)
STRICT VOLATILE PARALLEL RESTRICTED
LANGUAGE c /* Rust */
AS 'MODULE_PATHNAME', 'backend_merges_wrapper';

CREATE FUNCTION bitbm25."segment_count"(
	"index" regclass /* pgrx :: PgRelation */
) RETURNS bigint /* i64 */
STRICT STABLE PARALLEL SAFE
LANGUAGE c /* Rust */
AS 'MODULE_PATHNAME', 'segment_count_wrapper';

-- The rule README's "Upgrading" gives, where the operator runs the update (review M5): the older
-- library publishes a VACUUM merge without checking that its inputs are still listed, so a session
-- that started before the install can publish again a merge another session's inserter made. A
-- WARNING, since an extension script runs with client_min_messages at least WARNING.
DO $$
BEGIN
	RAISE WARNING 'pg_bitbm25 0.1.1: reconnect every session that started before the new library was installed before you set merge_on_insert on any index'
		USING DETAIL = 'Such a session still runs the older library, whose VACUUM can publish a merge of segments another session has already merged, which lists their rows twice until REINDEX.',
			HINT = 'See "Upgrading" in the pg_bitbm25 README.';
END
$$;
