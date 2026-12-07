# EvalPlanQual's recheck runs no user code on a row before its row-level security quals pass: a
# ==> whose query calls a leaky function is evaluated only when the quals reach it, so a version
# that RLS hides is never shown to the function. Nor is a ==> over an index expression with such a
# function (cleanup-1 item 9): under row-level security that leaf stays in the quals too.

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
	CREATE TABLE x (id int, hide bool DEFAULT false, body text);
	INSERT INTO x (id, body) VALUES (1, 'w public'), (2, 'w other');
	CREATE FUNCTION bitbm25_leak_i(t text) RETURNS text IMMUTABLE LANGUAGE plpgsql AS $$ BEGIN IF t LIKE '%secret%' THEN RAISE NOTICE 'indexed %', t; END IF; RETURN t; END $$;
	CREATE INDEX x_idx ON x USING bitbm25 ((bitbm25_leak_i(body)));
	ALTER TABLE x ENABLE ROW LEVEL SECURITY;
	CREATE POLICY shown ON x USING (NOT hide);
	GRANT SELECT, UPDATE ON x TO bitbm25_rls_reader;
}
teardown
{
	DROP TABLE r;
	DROP FUNCTION bitbm25_leak(text);
	DROP TABLE x;
	DROP FUNCTION bitbm25_leak_i(text);
	DROP ROLE bitbm25_rls_reader;
}

session s1
setup	{ SET ROLE bitbm25_rls_reader; }
step s1_update	{ UPDATE r SET n = n + 1 WHERE body ==> 'w' AND coalesce(body ==> bitbm25_leak(body), false); }
step s1_update_x	{ UPDATE x SET id = id WHERE bitbm25_leak_i(body) ==> 'w'; }

session s2
step s2_begin	{ BEGIN; }
step s2_hide	{ UPDATE r SET hide = true, body = 'w secret' WHERE id = 1; }
step s2_commit	{ COMMIT; }
step s2_show	{ SELECT id, n, hide, body FROM r ORDER BY id; }
step s2_hide_x	{ UPDATE x SET hide = true, body = 'w secret' WHERE id = 1; }
step s2_show_x	{ SELECT id, hide, body FROM x ORDER BY id; }

# the hidden version's body never reaches bitbm25_leak
permutation s2_begin s2_hide s1_update s2_commit s2_show

# the hidden version's index expression is never evaluated in s1 (its NOTICE is s2's own insert)
permutation s2_begin s2_hide_x s1_update_x s2_commit s2_show_x
