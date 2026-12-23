#!/usr/bin/env python3
"""fixes-fr7: before logs are committed, rewrite in place what points outside the bitbm25 folders:
the drive's XDG folder (toolchain, registry, pgrx installs) as <xdg>/, any other drive folder that is
not a bitbm25 one as <drive>/NAME, the home folder as <home>, and the user's name (initdb's notice) as
<user>. Then print every line that still matches PATTERN (the brief's privacy grep, passed by the
caller) and fail if one does. usage: fr7-redact.py PATTERN FILE..."""
import getpass, os, re, sys

bad = re.compile(sys.argv[1], re.I)
user, home = getpass.getuser(), os.path.expanduser('~')
other = re.compile(r'/Volumes/ExternalData/(?!exp/bitbm25|XDG/)([A-Za-z0-9_.-]+)')
left = 0
for path in sys.argv[2:]:
    text = open(path, encoding='utf-8', errors='surrogateescape').read()
    new = text.replace('/Volumes/ExternalData/XDG/', '<xdg>/').replace(home, '<home>')
    new = other.sub(lambda m: f'<drive>/{m.group(1)}', new)
    new = re.sub(rf'\b{re.escape(user)}\b', '<user>', new)
    if new != text:
        open(path, 'w', encoding='utf-8', errors='surrogateescape').write(new)
    for n, line in enumerate(new.splitlines(), 1):
        if bad.search(line):
            print(f'{path}:{n}: {line[:160]}')
            left += 1
sys.exit(1 if left else 0)
