"""fixes-fr8: stages FILE as the worktree has it, without the tests named (each from its doc
comment to the blank line after it). usage: stage_without.py FILE TEST..."""
import re, subprocess, sys
f, names = sys.argv[1], sys.argv[2:]
s = open(f).read()
for n in names:
    i = s.index(f'fn {n}()')
    start = s.rindex('\n\n', 0, i) + 2
    ind = re.search(r'[ ]*$', s[:i]).group()
    end = s.index(f'\n{ind}}}\n', i) + len(ind) + 3
    s = s[:start] + s[end:].lstrip('\n')
blob = subprocess.run(['git', 'hash-object', '-w', '--stdin'], input=s, check=True, capture_output=True, text=True).stdout.strip()
subprocess.run(['git', 'update-index', '--cacheinfo', f'100644,{blob},{f}'], check=True)
