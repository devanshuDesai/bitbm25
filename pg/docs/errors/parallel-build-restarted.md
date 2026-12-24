# parallel-build-restarted

## Message

bitbm25 parallel-build-restarted: <jsonb paths>

## SQLSTATE

00000 (informational, logged at LOG; the build succeeds)

## Causes

A parallel `CREATE INDEX` or `REINDEX` met jsonb paths that its pre-pass hadn't seen: rows the
pre-pass's snapshot couldn't see (`CREATE INDEX CONCURRENTLY`), or rows written since. A parallel
worker can't add paths to the index's descriptor, so the participants stopped indexing and the build
ran again serially, which adds the paths in the order of the table's rows.

## Diagnose

The message names the paths (`column #>> '{path}'`), or says they weren't recorded when too many to
pass between processes. The server log has one line per restarted build.

## Fix

Nothing to do: the index is whole. The serial build took longer than the parallel one would have.
A table whose jsonb keys keep changing under concurrent builds can set
`bitbm25.enable_parallel_build = off` for its builds.

## Example

```
LOG:  bitbm25 parallel-build-restarted: meta #>> '{k3}', meta #>> '{k0}'
DETAIL:  A participant of a parallel build met jsonb paths the pre-pass hadn't seen; the build ran again serially.
HINT:  Nothing to do: the index is whole.  See bitbm25 error parallel-build-restarted.
```
