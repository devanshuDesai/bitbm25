# Injection points and the isolation tester work together: a session paused at one of the
# extension's points is seen as blocked, and another session wakes it.

session s1
step s1_pause	{ SELECT bitbm25.test_pause(); }

session s2
step s2_attach	{ SELECT injection_points_attach('bitbm25-test-pause', 'wait'); }
step s2_wake	{ SELECT injection_points_wakeup('bitbm25-test-pause'); }
step s2_detach	{ SELECT injection_points_detach('bitbm25-test-pause'); }

permutation s2_attach s1_pause s2_wake s2_detach
