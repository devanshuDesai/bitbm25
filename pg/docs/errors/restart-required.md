# restart-required

## Message

bitbm25 index "<index>" can't be written while backends run another build of pg_bitbm25

## SQLSTATE

55006

## Causes

New pg_bitbm25 files were installed and Postgres was not restarted. A backend keeps the build of the library that it loaded first, so sessions that started before the install still run the old build. A backend refuses to write a bitbm25 index while a live backend of another build may write one, because two builds that write the same index can damage it. Reads go on. docs/upgrading.md gives the upgrade procedure.

## Diagnose

The DETAIL names this backend's build and the PIDs of the other build's backends. List those sessions with SELECT pid, backend_start, application_name FROM pg_stat_activity WHERE pid IN (<pids>);

## Fix

Restart Postgres to finish the upgrade. Without a restart, end every session that started before the new files were installed (pg_terminate_backend), and reconnect this session if it started before them too. Writes resume once one build is left.

## Example

```
ERROR:  bitbm25 index "t_idx" can't be written while backends run another build of pg_bitbm25
DETAIL:  This backend runs pg_bitbm25 0.1.1 (build 5c0f3a9e1b7d42c8a6e0f19b3d8c7a21); backend 4321 runs pg_bitbm25 0.1.1 (build 91d2e47b0c3a58f6b2e9d1047a6c3f88) and may write. Two builds never write a server's indexes at once.
HINT:  Restart Postgres to finish the upgrade. Without a restart, end every session that started before the new files were installed, this one included if it did. Writes resume once one build is left.  See bitbm25 error restart-required.
```
