#!/usr/bin/env python3
"""stage_hunks.py <file> <hunk numbers, 1-based, comma-separated>: stages only those hunks of the file's diff."""
import subprocess, sys
path, keep = sys.argv[1], {int(x) for x in sys.argv[2].split(',')}
diff = subprocess.run(['git', 'diff', '-U3', '--', path], capture_output=True, text=True, check=True).stdout
lines = diff.splitlines(keepends=True)
head, hunks, cur = [], [], None
for l in lines:
    if l.startswith('@@'):
        cur = [l]; hunks.append(cur)
    elif cur is None:
        head.append(l)
    else:
        cur.append(l)
patch = ''.join(head) + ''.join(''.join(h) for i, h in enumerate(hunks, 1) if i in keep)
subprocess.run(['git', 'apply', '--cached', '--recount', '-'], input=patch, text=True, check=True)
