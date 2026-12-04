# io-error

## Message

could not <operation> <file>

## SQLSTATE

58030 / 58P01 / 42501 / 53100

## Causes

A file the index uses outside its pages (cache files, build scratch files) could not be read or written: disk full, permissions, or removal underneath.

## Diagnose

The DETAIL has the OS error; the server log names the file.

## Fix

Free disk space or fix permissions in the data directory, then rerun.

## Example

```
ERROR:  could not build bitbm25 cache file ...
DETAIL:  No space left on device (os error 28)
HINT:  Check free space and permissions in the data directory; the server log names the file.  See bitbm25 error io-error.
```
