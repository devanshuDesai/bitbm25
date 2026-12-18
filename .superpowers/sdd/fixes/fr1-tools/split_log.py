#!/usr/bin/env python3
"""split_log.py <combined log> <out log> <test name>...: one item's part of a combined cargo test log:
its header, each named test's result line and panic block, and the run's summary and rc."""
import re, sys
src, out, names = sys.argv[1], sys.argv[2], sys.argv[3:]
lines = open(src, errors='replace').read().splitlines(keepends=True)
keep = [f"# extracted from {src.rsplit('/', 1)[-1]} for: {' '.join(names)}\n"] + [l for l in lines[:2] if l.startswith('#')]
for n in names:
    keep += [l for l in lines if l.startswith('test ') and l.rstrip().endswith(('ok', 'FAILED')) and n in l]
for n in names:
    on = False
    for l in lines:
        if l.startswith('thread '):
            on = n in l and 'panicked' in l
        elif l.startswith(('failures:', 'test result')):
            on = False
        if on:
            keep.append(l)
keep += [l for l in lines if l.startswith(('test result', 'rc='))]
open(out, 'w').write(''.join(keep))
