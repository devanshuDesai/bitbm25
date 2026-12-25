# io-error

## Message

could not <operation> <file>

## SQLSTATE

58030 / 58P01 / 42501 / 53100

## Causes

A file the index uses outside its pages (cache files, build scratch files) could not be read or written: disk full, permissions, or removal underneath. A build scratch segment whose contents the engine rejects after it was opened (a damaged header) is reported here too. That includes the operating system refusing to open or map a cache file (a DETAIL that starts `map:`), which is not corruption. A flush, a merge or a build raises it too when it can't clear the path of its new segment's cache file: something is there that can't be removed, such as a file that a crash left, or the operating system won't say whether anything is. Nothing is published then. A cache build whose copy fails its checksum or the engine's checks raises [index-corrupted](index-corrupted.md) instead.

## Diagnose

The message names the operation and, for a build, its file. For a cache file, the DETAIL has the step that failed (`open`, `create`, `write`, `rename`, ...) and the OS error. For a build scratch file, the DETAIL has the OS error, or for a segment the engine rejected, the engine's reason. The server log names the file. A cache file is rebuilt only when it is missing or its bytes are damaged; when its directory kept vanishing under the build (8 attempts), the DETAIL names the last error.

## Fix

Read the path in the server log, then free disk space or fix permissions on that filesystem and rerun. For a `map:` DETAIL, also check the process's memory and address-space limits. If a build rejected a scratch segment, record its path from the message and check the storage of the index's tablespace before retrying the build. A failed build removes its scratch directory, so the file itself is normally gone; inspect it only if it remains. Cache files are in the data directory; build scratch files are in the index's tablespace.

## Example

```
ERROR:  could not build bitbm25 cache file ...
DETAIL:  No space left on device (os error 28)
HINT:  Check free space and permissions in the data directory; the server log names the file.  See bitbm25 error io-error.
```
