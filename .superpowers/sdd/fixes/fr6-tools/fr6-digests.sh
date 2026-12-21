#!/bin/sh
# digests.sh BIN PORT:NAME...: after an A/B's rounds, the cluster state the floor cases read, one
# `# digests NAME:` line per cluster: the md5 (first 12 hex digits) of the pages of ht, ht_idx, hs
# and hs_idx, read through the buffer cache (pageinspect's get_raw_page; each page from byte 11 on,
# past its LSN and checksum, which depend on WAL position and write timing), and of the planner
# statistics (the pg_statistic rows) of ht and hs. Equal digests in two clusters mean the same
# tables, indexes and statistics, so a count that differs between them comes from somewhere else.
BIN=${1:?bindir}; shift
for pn in "$@"; do
	port=${pn%%:*}; name=${pn#*:}
	out=$("$BIN/psql" -X -q -A -t -v ON_ERROR_STOP=1 -h localhost -p "$port" -d postgres 2>&1 <<'SQL' | tr '\n' ' '
SET client_min_messages = warning;
CREATE EXTENSION IF NOT EXISTS pageinspect;
SELECT string_agg(r || '=' || left(d, 12), ' ' ORDER BY r) FROM (SELECT c.relname AS r, md5(string_agg(md5(substr(get_raw_page(c.relname::text, b::int), 11)), '' ORDER BY b)) AS d FROM pg_class c, generate_series(0, pg_relation_size(c.oid) / 8192 - 1) b WHERE c.relname IN ('ht', 'ht_idx', 'hs', 'hs_idx') GROUP BY c.relname) s;
SELECT 'stats=' || left(md5(string_agg(s::text, '|' ORDER BY s.starelid, s.staattnum, s.stainherit)), 12) FROM pg_statistic s JOIN pg_class c ON c.oid = s.starelid WHERE c.relname IN ('ht', 'hs');
SQL
)
	echo "# digests $name: $out"
done
