# io-error

## Message

could not <operation> <file>

## SQLSTATE

58030 / 58P01 / 42501 / 53100

## Causes

A file the index uses outside its pages (cache files, build scratch files) could not be read or written: disk full, permissions, or removal underneath. A cache build also raises it, with SQLSTATE 58030 and the DETAIL `the pages' bytes differ from what was written`, when the index pages don't match their recorded checksum. That is corruption of the index.

## Diagnose

The DETAIL has the step that failed (`open`, `create`, `write`, `rename`, ...) and the OS error; the server log names the file. A cache file is rebuilt only when it is missing or its bytes are damaged; when its directory kept vanishing under the build (8 attempts), the DETAIL names the last error.

## Fix

For the DETAIL `the pages' bytes differ from what was written`, follow [Recover from corruption](../../../docs/operations.md#recover-from-corruption). Otherwise free disk space or fix permissions in the data directory, then rerun.

## Example

```
ERROR:  could not build bitbm25 cache file ...
DETAIL:  No space left on device (os error 28)
HINT:  Check free space and permissions in the data directory; the server log names the file.  See bitbm25 error io-error.
```
