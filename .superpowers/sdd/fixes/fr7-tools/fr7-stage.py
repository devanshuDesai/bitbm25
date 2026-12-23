#!/usr/bin/env python3
"""fixes-fr7: stage chosen hunks of one file's working-tree diff (git diff -U0 FILE), by their
1-based numbers, for a commit of one finding where a file holds several findings' changes.
usage: fr7-stage.py FILE N [N...]   (no N: list the hunks)"""
import subprocess, sys

f, picks = sys.argv[1], {int(n) for n in sys.argv[2:]}
d = subprocess.run(["git", "diff", "-U0", "--", f], capture_output=True, text=True, check=True).stdout
head, hunks, cur = [], [], None
for line in d.splitlines(keepends=True):
    if line.startswith("@@"):
        cur = [line]
        hunks.append(cur)
    elif cur is None:
        head.append(line)
    else:
        cur.append(line)
if not picks:
    for i, h in enumerate(hunks, 1):
        body = [l for l in h[1:] if l[:1] in "+-"]
        print(f"{i}: {h[0].strip()} {len(body)} lines; first: {body[0][:100].rstrip() if body else ''}")
    sys.exit(0)
patch = "".join(head) + "".join("".join(h) for i, h in enumerate(hunks, 1) if i in picks)
subprocess.run(["git", "apply", "--cached", "--unidiff-zero", "-"], input=patch, text=True, check=True)
