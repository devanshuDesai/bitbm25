# Security policy

## Supported versions

<!-- owner to set: how long a released line receives security fixes once releases exist, for
example the latest minor version only. -->

| Version | Supported |
|---|---|
| `main`, unreleased | Yes |
| 0.1.0, the engine at commit 39367f4, never tagged | No |

pg_bitbm25 has no release yet. Security fixes land on `main`. Once releases exist, this table
lists the release lines that receive fixes.

## Reporting a vulnerability

This repository has no private reporting channel yet: GitHub's private vulnerability reporting is
not turned on. Don't put the details of a vulnerability in a public issue, pull request or
discussion.

<!-- owner to set: private vulnerability reporting was still off on 2026-12-18 (the GitHub API
returned "enabled": false). Turn it on under Settings, Code security, check that the Security tab
shows Report a vulnerability, and then replace the paragraph above with: "Report a vulnerability
privately through GitHub. On the repository page, open the Security tab and choose Report a
vulnerability." Or name another private channel there. -->

A useful report includes these details:

- The commit or version, the Postgres major version, and the platform and architecture.
- Whether the build carries the large-data tokenizers: a release package, or a source build and
  its cargo features.
- The SQL or the steps that reproduce the problem, starting from `CREATE EXTENSION pg_bitbm25`.
- What an attacker gains, and which privileges they need first.

## What to expect

<!-- owner to set: the time to acknowledge a report, the time to a first assessment, and the
target time to a fix. This file promises no days or hours until the owner sets them. -->

Once private reporting is on, a report goes through these steps:

1. You receive an acknowledgement in the private advisory.
2. The maintainers confirm the problem, or explain why they don't treat it as a vulnerability.
3. A fix lands on `main`.
4. The maintainers publish a GitHub security advisory that describes the problem, the affected
   versions and the fix.

Keep the details private until the advisory is published.

## Scope

Reports like these are in scope:

- A backend crash or memory corruption that a role without superuser rights can cause with SQL.
- A way to read rows, column values or index contents that the role's privileges or row-level
  security policies don't allow.
- A way to call `bitbm25.verify`, `bitbm25.cache_bytes` or `bitbm25.prewarm` without a grant.
  The extension revokes `EXECUTE` on these three from `PUBLIC`.
- A damaged index page or cache file that leads to memory unsafety rather than an error.

These are documented behaviour, not vulnerabilities:

- BM25 statistics count the indexed, non-NULL field values of every row the index holds,
  including rows that a row-level security policy hides from the caller, and deleted rows until
  VACUUM merges them away. `bitbm25.score(ctid)` and `==>` ranking reflect those statistics, as
  other Postgres search indexes do. Under row-level security, `bitbm25.index_info` hides the
  discovered `jsonb` path names and the `partition_by` range bounds, and still reports counts. See
  [Limits this round](pg/README.md#limits-this-round).
- A cache file whose sections are damaged can give wrong results until the index is rebuilt.
  `bitbm25.verify` checks the files on disk but doesn't repair them or check the maps that backends
  already hold. [docs/operations.md](docs/operations.md#recover-from-corruption) gives the
  recovery.
- Only a superuser can install the extension. Its control file sets `superuser = true` and
  `trusted = false`.
