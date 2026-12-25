# io-error

## Message

could not <operation> <file>

## SQLSTATE

58030 / 58P01 / 42501 / 53100

## Causes

A file the index uses outside its pages (cache files, build scratch files) could not be read or written: disk full, permissions, or removal underneath. A build's temporary file whose bytes differ from what the build wrote is reported here too. That includes the operating system refusing to open or map a cache file (a DETAIL that starts `map:`), which is not corruption. A flush, a merge or a build raises it too when it can't clear the path of its new segment's cache file: something is there that can't be removed, such as a file that a crash left, or the operating system won't say whether anything is. Nothing is published then. A cache build whose copy fails its checksum or the engine's checks raises [index-corrupted](index-corrupted.md) instead.

A build compares its temporary files with checksums of what it wrote. It checks each file that becomes a segment of the index by the bytes that it copies, before that segment is in the index. It checks the files that it merges once, when it first reads them, and reads them through a memory map. So damage that is there by then fails the build. Damage that comes later, to a page that the system has dropped from memory and reads again, can go unseen into the merged file. A disk that can't read a mapped page at all ends the backend with a SIGBUS, after which Postgres restarts every session.

An aggregate that writes Postgres's temporary files can meet a full disk too. That error is Postgres's own (`could not write to file "base/pgsql_tmp/...": No space left on device`, 53100) and names no page here.

## Diagnose

The DETAIL has the step that failed (`open`, `create`, `write`, `rename`, ...) and the OS error; the server log names the file. A cache file is rebuilt only when it is missing or its bytes are damaged; when its directory kept vanishing under the build (8 attempts), the DETAIL names the last error. If the bytes of a build's temporary file changed, the message or the DETAIL names the file.

## Fix

Read the path in the server log, then free disk space or fix permissions on that filesystem and rerun. For a `map:` DETAIL, also check the process's memory and address-space limits. If the HINT says that a file's bytes changed after they were written, the storage did that: look at the disk's health and the system's log before you run the statement again. Cache files are in the data directory; a build's temporary files are in `temp_tablespaces`, or in the index's tablespace where that is empty; the scratch files of other merges are in the index's tablespace.

## Example

```
ERROR:  could not build bitbm25 cache file ...
DETAIL:  No space left on device (os error 28)
HINT:  Check free space and permissions in the data directory; the server log names the file.  See bitbm25 error io-error.
```
