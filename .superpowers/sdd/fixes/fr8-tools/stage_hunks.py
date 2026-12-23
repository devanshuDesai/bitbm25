"""fixes-fr8: stages the hunks of FILE's worktree diff that hold REGEX (or, with a leading !, that
don't), so one file's edits go into the commit of the item each belongs to. usage:
stage_hunks.py FILE REGEX"""
import re, subprocess, sys
f, rx = sys.argv[1], sys.argv[2]
neg = rx.startswith('!')
rx = re.compile(rx.lstrip('!'), re.S)
d = subprocess.run(['git', 'diff', '-U1', f], check=True, capture_output=True, text=True).stdout
head, *hunks = re.split(r'(?m)^(?=@@ )', d)
keep = [h for h in hunks if bool(rx.search(h)) != neg]
print(f'{f}: {len(keep)} of {len(hunks)} hunks')
if keep:
    subprocess.run(['git', 'apply', '--cached', '--recount', '--unidiff-zero', '-'], input=head + ''.join(keep), check=True, text=True)
