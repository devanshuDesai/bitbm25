# jsonb path discovery on insert (spec "Descriptor ancestry"): a row's new paths are published
# before its entry, under the structure lock, and the row is converted again under the descriptor
# published, so its values sit in the slots that descriptor gives them even when another session
# published other paths first.

setup
{
	SELECT bitbm25.test_allow_any_shape(true);
	CREATE TABLE j (id int, meta jsonb);
	CREATE INDEX j_idx ON j USING bitbm25 (meta);
}
teardown	{ DROP TABLE j; }

session s1
setup
{
	SELECT injection_points_set_local();
	SELECT injection_points_attach('bitbm25-discover-before-lock', 'wait');
}
step s1_p	{ INSERT INTO j VALUES (1, jsonb_build_object('p', 'one')); }
step s1_show	{ SELECT bitbm25.test_pending_json('j_idx'::regclass); }
teardown	{ SELECT injection_points_detach('bitbm25-discover-before-lock'); }

session s2
step s2_q	{ INSERT INTO j VALUES (2, jsonb_build_object('q', 'two')); }
step s2_same	{ INSERT INTO j VALUES (3, jsonb_build_object('p', 'three')); }

session s3
step s3_wake	{ SELECT injection_points_wakeup('bitbm25-discover-before-lock'); }

# different new keys: s1 converted under no path, s2 publishes q first, then s1 publishes p
permutation s1_p s2_q s3_wake s1_show
# the same new key: s2 publishes p first, and s1 finds it there
permutation s1_p s2_same s3_wake s1_show
