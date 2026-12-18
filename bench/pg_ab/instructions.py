"""Prints process PID's retired instructions (rusage_info_v4's ri_instructions), as
bench/engine_ab/main.rs reads its own: for a Postgres backend, from psql's \\! (bench/pg_ab)."""
import ctypes
import sys

buf = (ctypes.c_uint64 * 64)()
libproc = ctypes.CDLL("/usr/lib/libproc.dylib")
if libproc.proc_pid_rusage(int(sys.argv[1]), 4, buf) != 0:
    sys.exit("proc_pid_rusage failed")
print(buf[2 + 29])
