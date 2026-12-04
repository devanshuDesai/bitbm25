# tinql-bad-regex

## Message

MATCHES re: the regex crate's message

## SQLSTATE

2201B

## Causes

The regex after `MATCHES` doesn't compile in the `regex` crate's syntax (Rust's), or a wildcard pattern compiles past the 10 MiB program limit.

## Diagnose

The message is the regex crate's, with the position inside the regex; the caret shows the regex in the query.

## Fix

Fix the regex at the position the message gives (`regex` crate syntax: no backreferences or look-around). A regex matches whole terms, unfolded: write it in the index's case.

## Example

```
ERROR:  MATCHES (: regex parse error: unclosed group
HINT:  Fix the regex at the position the message gives.  See bitbm25 error tinql-bad-regex.
```
