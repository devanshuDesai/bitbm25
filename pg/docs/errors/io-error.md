# io-error

## Message

could not <operation> <file>

## SQLSTATE

58030 / 58P01 / 42501 / 53100

## Causes

A file the index uses outside its pages (cache files, build scratch files) could not be read or written: disk full, permissions, or removal underneath. A cache build also raises it, with SQLSTATE 58030 and a DETAIL that starts `map:` or `verify:`, when the engine's checks find the copy's header, section, layout or padding corrupt. That is possible corruption of the index. A page checksum mismatch in the same build raises [index-corrupted](index-corrupted.md).

## Diagnose

The DETAIL has the step that failed (`open`, `create`, `write`, `rename`, ...) and the OS error; the server log names the file. A cache file is rebuilt only when it is missing or its bytes are damaged; when its directory kept vanishing under the build (8 attempts), the DETAIL names the last error.

## Fix

For a DETAIL that starts `map:` or `verify:`, stop the queries that use the index and follow [Recover from corruption](../../../docs/operations.md#recover-from-corruption). Otherwise read the path in the server log, then free disk space or fix permissions on that filesystem and rerun. Cache files are in the data directory; build scratch files are in the index's tablespace.

## Example

```
ERROR:  could not build bitbm25 cache file ...
DETAIL:  No space left on device (os error 28)
HINT:  Check free space and permissions in the data directory; the server log names the file.  See bitbm25 error io-error.
```
