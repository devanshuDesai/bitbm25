"""fixes-fr8: stages item 10's part of tests/memory.rs alone (HEAD's file with per-thread
counters), leaving the worktree's later tests unstaged."""
import re, subprocess
def git(*a, **k): return subprocess.run(['git', *a], check=True, capture_output=True, text=True, **k).stdout
now = open('tests/memory.rs').read()
head = git('show', 'HEAD:tests/memory.rs')
cut = 'fn builder() -> Builder {'
top = now[:now.index(cut)]
body = head[head.index(cut):]
i = body.index('fn merge_heap_within_budget()'); j = body.index('\n}\n', i); k = body.rindex('#[test]', 0, i)
def per_thread(t):
    t = t.replace('LIVE.load(Relaxed)', 'LIVE.get()').replace('PEAK.load(Relaxed)', 'PEAK.get()').replace('ALLOCS.load(Relaxed)', 'ALLOCS.get()')
    return re.sub(r'PEAK\.store\((\w+), Relaxed\)', r'PEAK.set(\1)', t)
i2 = now.index('fn merge_heap_within_budget()'); j2 = now.index('\n}\n', i2); k2 = now.rindex('\n}\n', 0, i2) + 3
merge = now[k2:j2].lstrip('\n')
out = top + per_thread(body[:k]) + merge + per_thread(body[j:])
blob = git('hash-object', '-w', '--stdin', input=out).strip()
git('update-index', '--cacheinfo', f'100644,{blob},tests/memory.rs')
