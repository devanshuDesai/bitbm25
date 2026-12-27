-- pg_bitbm25 0.1.0 -> 0.1.1: the inserter's merge (the merge_on_insert index option).
-- The option itself, and the index method's aminsertcleanup, come with the library; these are
-- the version's new functions, and the planner support that `==>` and the bound calls have since, as
-- CREATE EXTENSION at 0.1.1 defines them (t/059 compares the two).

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
	"publication_waits" bigint  /* i64 */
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

-- (Some builds that called themselves 0.1.0 had this one already.)
CREATE OR REPLACE FUNCTION bitbm25."backend_flushes"() RETURNS bigint /* i64 */
STRICT VOLATILE PARALLEL RESTRICTED
LANGUAGE c /* Rust */
AS 'MODULE_PATHNAME', 'backend_flushes_wrapper';

-- `==>` on a document that no scan of its query level returns: the planner asks its support function.
CREATE FUNCTION bitbm25.match_support(internal) RETURNS internal IMMUTABLE STRICT PARALLEL SAFE LANGUAGE c AS 'MODULE_PATHNAME', 'bitbm25_match_support';
ALTER FUNCTION bitbm25_match(text, text) SUPPORT bitbm25.match_support;
ALTER FUNCTION bitbm25_match_array(text[], text) SUPPORT bitbm25.match_support;

-- `==> ANY (array)` on each row, outside WHERE and ON.
CREATE FUNCTION bitbm25."match_bound"(
	"document" TEXT, /* Option < & str > */
	"queries" TEXT[], /* Option < pgrx :: Array < & str > > */
	"index" oid, /* Option < pg_sys :: Oid > */
	"column" smallint /* Option < i16 > */
) RETURNS bool /* Option < bool > */
STABLE PARALLEL SAFE
LANGUAGE c /* Rust */
AS 'MODULE_PATHNAME', 'match_bound_any_wrapper';

CREATE FUNCTION bitbm25."match_bound"(
	"document" TEXT[], /* Option < pgrx :: Array < & str > > */
	"queries" TEXT[], /* Option < pgrx :: Array < & str > > */
	"index" oid, /* Option < pg_sys :: Oid > */
	"column" smallint /* Option < i16 > */
) RETURNS bool /* Option < bool > */
STABLE PARALLEL SAFE
LANGUAGE c /* Rust */
AS 'MODULE_PATHNAME', 'match_bound_array_any_wrapper';

CREATE FUNCTION bitbm25."match_bound_part"(
	"document" TEXT, /* Option < & str > */
	"queries" TEXT[], /* Option < pgrx :: Array < & str > > */
	"tableoid" oid, /* Option < pg_sys :: Oid > */
	"index" oid, /* Option < pg_sys :: Oid > */
	"column" smallint /* Option < i16 > */
) RETURNS bool /* Option < bool > */
STABLE PARALLEL SAFE
LANGUAGE c /* Rust */
AS 'MODULE_PATHNAME', 'match_bound_part_any_wrapper';

CREATE FUNCTION bitbm25."match_bound_part"(
	"document" TEXT[], /* Option < pgrx :: Array < & str > > */
	"queries" TEXT[], /* Option < pgrx :: Array < & str > > */
	"tableoid" oid, /* Option < pg_sys :: Oid > */
	"index" oid, /* Option < pg_sys :: Oid > */
	"column" smallint /* Option < i16 > */
) RETURNS bool /* Option < bool > */
STABLE PARALLEL SAFE
LANGUAGE c /* Rust */
AS 'MODULE_PATHNAME', 'match_bound_part_array_any_wrapper';

ALTER FUNCTION bitbm25.match_bound(text, text[], oid, int2) SUPPORT bitbm25.match_bound_support;
ALTER FUNCTION bitbm25.match_bound(text[], text[], oid, int2) SUPPORT bitbm25.match_bound_support;
ALTER FUNCTION bitbm25.match_bound_part(text, text[], oid, oid, int2) SUPPORT bitbm25.match_bound_support;
ALTER FUNCTION bitbm25.match_bound_part(text[], text[], oid, oid, int2) SUPPORT bitbm25.match_bound_support;

-- A highlight or snippet call that the planner bound to an index is bound again by the query it is in.
DO $$ DECLARE f regprocedure; BEGIN
  FOR f IN SELECT p.oid::regprocedure FROM pg_proc p
           WHERE p.pronamespace = 'bitbm25'::regnamespace
             AND p.proname IN ('highlight_bound', 'highlight_ansi_bound', 'highlight_info_bound', 'snippet_bound', 'snippets_bound', 'snippet_positions_bound')
  LOOP EXECUTE format('ALTER FUNCTION %s SUPPORT bitbm25_highlight_support', f); END LOOP;
END $$;

-- The rule docs/upgrading.md gives, where the operator runs the update (review M5, item D): 0.1.0
-- has no build check, so 0.1.1 can't refuse a write while a session that started before the install
-- still runs 0.1.0, and only a restart ends those sessions. A WARNING, since an extension script
-- runs with client_min_messages at least WARNING.
DO $$
BEGIN
	RAISE WARNING 'pg_bitbm25 0.1.1: restart Postgres before any bitbm25 index is written, unless it was restarted after the new library was installed'
		USING DETAIL = 'Sessions that started before the install still run 0.1.0, which has no build check, so 0.1.1 can''t refuse their writes. Two builds that write one index can list a merge''s rows twice until REINDEX, or lose pages.',
			HINT = 'See docs/upgrading.md in pg_bitbm25.';
END
$$;
