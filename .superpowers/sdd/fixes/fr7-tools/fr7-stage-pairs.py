#!/usr/bin/env python3
"""fixes-fr7: stage a file's content built from a base and exact text replacements, for a commit of
one finding where the file's changes for several findings share a hunk.
usage: fr7-stage-pairs.py FILE BASE PAIRS.json
  BASE  head (the file at HEAD) or worktree (the file as it is)
  PAIRS a JSON list of [old, new]; each old must occur exactly once in the text as it stands."""
import json, subprocess, sys

f, base, pairs = sys.argv[1], sys.argv[2], json.load(open(sys.argv[3], encoding='utf-8'))
if base == 'head':
    text = subprocess.run(['git', 'show', f'HEAD:{f}'], capture_output=True, text=True, check=True).stdout
elif base == 'worktree':
    text = open(f, encoding='utf-8').read()
else:
    sys.exit(f'unknown base {base}')
for old, new in pairs:
    n = text.count(old)
    if n != 1:
        sys.exit(f'{f}: {n} occurrences of {old[:80]!r}')
    text = text.replace(old, new)
sha = subprocess.run(['git', 'hash-object', '-w', '--stdin'], input=text, capture_output=True, text=True, check=True).stdout.strip()
mode = subprocess.run(['git', 'ls-files', '-s', '--', f], capture_output=True, text=True, check=True).stdout.split()[0]
subprocess.run(['git', 'update-index', '--cacheinfo', f'{mode},{sha},{f}'], check=True)
print(f'{f}: staged {sha[:10]} from {base} with {len(pairs)} replacements')
