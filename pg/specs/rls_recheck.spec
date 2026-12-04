# EvalPlanQual's recheck runs no user code on a row before its row-level security quals pass: a
# ==> whose query calls a leaky function is evaluated only when the quals reach it, so a version
# that RLS hides is never shown to the function.

setup
{
	CREATE TABLE r (id int, n int DEFAULT 0, hide bool DEFAULT false, body text);
	INSERT INTO r (id, body) VALUES (1, 'w public'), (2, 'w other');
	CREATE INDEX r_idx ON r USING bitbm25 (body);
	ALTER TABLE r ENABLE ROW LEVEL SECURITY;
	CREATE POLICY shown ON r USING (NOT hide);
	CREATE FUNCTION bitbm25_leak(t text) RETURNS text LANGUAGE plpgsql AS $$ BEGIN RAISE NOTICE 'saw %', t; RETURN t; END $$;
	CREATE ROLE bitbm25_rls_reader;
	GRANT SELECT, UPDATE ON r TO bitbm25_rls_reader;
}
teardown
{
	DROP TABLE r;
	DROP FUNCTION bitbm25_leak(text);
	DROP ROLE bitbm25_rls_reader;
}

session s1
setup	{ SET ROLE bitbm25_rls_reader; }
step s1_update	{ UPDATE r SET n = n + 1 WHERE body ==> 'w' AND coalesce(body ==> bitbm25_leak(body), false); }

session s2
step s2_begin	{ BEGIN; }
step s2_hide	{ UPDATE r SET hide = true, body = 'w secret' WHERE id = 1; }
step s2_commit	{ COMMIT; }
step s2_show	{ SELECT id, n, hide, body FROM r ORDER BY id; }

# the hidden version's body never reaches bitbm25_leak
permutation s2_begin s2_hide s1_update s2_commit s2_show
