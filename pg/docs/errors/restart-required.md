# restart-required

## Message

bitbm25 index "<index>" can't be written while backends run another build of pg_bitbm25

a parallel worker of a bitbm25 <scan or index build> runs another build of pg_bitbm25 than its leader

## SQLSTATE

55006

## Causes

New pg_bitbm25 files were installed and Postgres was not restarted. A backend keeps the build of the library that it loaded first, so sessions that started before the install still run the old build. A backend refuses to write a bitbm25 index while a live backend of another build may write one, because two builds that write the same index can damage it. A parallel worker loads the installed library when it starts, so the workers of an older session run the new build. They refuse the older session's parallel bitbm25 scans and parallel bitbm25 index builds, because the two builds may not agree on the memory they share. Other queries go on. If pg_bitbm25 is in shared_preload_libraries, workers run the build that the postmaster loaded, as their session does, and refuse nothing. docs/upgrading.md gives the upgrade procedure.

## Diagnose

For a refused write, the DETAIL names this backend's build and, for each other build, at most ten PIDs of its backends and how many more there are. List the sessions it names with SELECT pid, backend_start, application_name FROM pg_stat_activity WHERE pid IN (<pids>); To find them all, list the sessions that started before the install with SELECT pid, backend_start, application_name FROM pg_stat_activity WHERE backend_start < '<time of the install>'; For a refused parallel worker, the DETAIL names no PID: the session that ran the statement is the older one.

## Fix

Restart Postgres to finish the upgrade. Without a restart, end every session that started before the new files were installed (pg_terminate_backend), and reconnect this session if it started before them too. Writes resume once one build is left. For a refused parallel worker, reconnecting the session is enough.

## Example

```
ERROR:  bitbm25 index "t_idx" can't be written while backends run another build of pg_bitbm25
DETAIL:  This backend runs pg_bitbm25 0.1.1 (build 5c0f3a9e1b7d42c8a6e0f19b3d8c7a21); backend 4321 runs pg_bitbm25 0.1.1 (build 91d2e47b0c3a58f6b2e9d1047a6c3f88) and may write. Two builds never write a server's indexes at once.
HINT:  Restart Postgres to finish the upgrade. Without a restart, end every session that started before the new files were installed, this one included if it did. Writes resume once one build is left.  See bitbm25 error restart-required.
```
