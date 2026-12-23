#!/usr/bin/env python3
"""fixes-fr7: the round's A/B harnesses for Linux x86 (fr7-ab-linux.md), written from the repo's own
files so they track them. Every edit must apply exactly once, or nothing is written.
usage: make-linux.py REPO OUTDIR

Writes, into OUTDIR:
  analysis_ab.sh       bench/analysis_ab/ab.sh with HERE set to the repo's harness, main.rs read
                       from AB_MAIN, the stemmer vocabulary from AB_VOC, the bench crate's bitbm25
                       given AB_FEATURES, `date -r` for BSD's `stat -f`, and AB_COUNTER=callgrind
                       counting each phase under valgrind
  analysis_main.rs     bench/analysis_ab/main.rs counting its own instructions with perf_event_open
                       (Linux's counter for macOS's proc_pid_rusage), its counted passes in
                       `ab_phase` for callgrind's --toggle-collect
  pg_ab.sh             bench/pg_ab/ab.sh with HERE set to the repo's harness, instructions.py read
                       from AB_INSTRUCTIONS and given the run's own directory (AB_PERF_DIR),
                       `cargo pgrx package` given AB_PGRX_FEATURES, a portable `sed` for BSD's
                       `sed -i ''` and `date -r` for `stat -f`
  instructions.py      bench/pg_ab/instructions.py reading a backend's instructions with `perf stat`
                       (started at `before`, stopped at `after`) for proc_pid_rusage, its two files
                       in AB_PERF_DIR
  corpora.py           fr6-tools/fr6-corpora.py reading the registry from CARGO_HOME, without the
                       Lindera corpora (jalong, kolong: their lexicons come from Lindera's
                       dictionary downloads)
  cjk-setup.sql, cjk-cases.txt, cjk-engine-cases.txt
                       the CJK setup and cases without their Lindera tables and cases
"""
import os, re, sys

repo, out = sys.argv[1:3]
fixes = f'{repo}/.superpowers/sdd/fixes'
done = {}


def edit(text, old, new, what, count=1):
    n = text.count(old)
    if n != count:
        sys.exit(f'{what}: expected {count} of {old[:60]!r}, found {n}')
    return text.replace(old, new)


def read(path):
    return open(path, encoding='utf-8').read()


# analysis_ab.sh
s = read(f'{repo}/bench/analysis_ab/ab.sh')
s = edit(s, 'HERE=$(cd "$(dirname "$0")" && pwd)', 'HERE=${AB_HARNESS:?set AB_HARNESS to bench/analysis_ab in the repo}', 'analysis HERE')
s = edit(s, 'VOC=${CARGO_HOME:?}/registry/src/index.crates.io-1949cf8c6b5b557f/rust-stemmers-1.2.0/test_data',
         'VOC=${AB_VOC:-${CARGO_HOME:?}/registry/src/index.crates.io-1949cf8c6b5b557f/rust-stemmers-1.2.0/test_data}', 'analysis VOC')
s = edit(s, 'bitbm25 = { path = "../$name", default-features = false }',
         'bitbm25 = { path = "../$name", default-features = false, features = [${AB_FEATURES:-}] }', 'analysis features')
s = edit(s, 'cp "$HERE/main.rs" "$bench/src/main.rs"', 'cp "${AB_MAIN:-$HERE/main.rs}" "$bench/src/main.rs"', 'analysis main.rs')
s = edit(s, "binary $(stat -f '%Sm' \"$bin\")", 'binary $(date -r "$bin")', 'analysis stat')
s = edit(s, 'r=$("$RUN/$v.bin"', 'r=$(run_bin "$RUN/$v.bin"', 'analysis run', count=2)
s = edit(s, 'echo "# load at start: $(uptime)" >>"$OUT"\n', '''# fixes-fr7 (Linux): BIN ARGS...: the program's output; under AB_COUNTER=callgrind its phase
# instructions are callgrind's count of ab_phase (the counted passes), not its own counter's
run_bin() {
	if [ "${AB_COUNTER:-}" = callgrind ]; then
		rm -f "$RUN/cg.out"
		cg_out=$(valgrind --tool=callgrind --collect-atstart=no --toggle-collect=ab_phase --callgrind-out-file="$RUN/cg.out" "$@" 2>"$RUN/cg.err") || { cat "$RUN/cg.err" >&2; return 1; }
		cg_n=$(awk '/^summary:/ { print $2 }' "$RUN/cg.out")
		[ -n "$cg_n" ] || { echo "callgrind wrote no summary" >&2; return 1; }
		printf '%s\\n' "$cg_out" | awk -F'\\t' -v n="$cg_n" 'BEGIN { OFS = "\\t" } /_seconds/ { $NF = n } { print }'
	else
		"$@"
	fi
}
echo "# counter: ${AB_COUNTER:-perf_event_open}" >>"$OUT"
echo "# load at start: $(uptime)" >>"$OUT"
''', 'analysis run_bin')
done['analysis_ab.sh'] = s

# analysis_main.rs
s = read(f'{repo}/bench/analysis_ab/main.rs')
s = edit(s, '''extern "C" {
    fn proc_pid_rusage(pid: i32, flavor: i32, buffer: *mut u64) -> i32;
    fn getpid() -> i32;
}

/// This process's retired instructions (rusage_info_v4's ri_instructions, as bench/engine_ab's).
fn instructions() -> u64 {
    let mut b = [0u64; 64];
    // SAFETY: a buffer larger than rusage_info_v4; flavor 4 is RUSAGE_INFO_V4
    let r = unsafe { proc_pid_rusage(getpid(), 4, b.as_mut_ptr()) };
    assert_eq!(r, 0, "proc_pid_rusage");
    b[2 + 29]
}
''', '''extern "C" {
    fn syscall(n: std::ffi::c_long, ...) -> std::ffi::c_long;
    fn read(fd: std::ffi::c_int, buf: *mut std::ffi::c_void, count: usize) -> isize;
}

/// perf_event_open's number (fixes-fr7's Linux copy of this file).
#[cfg(target_arch = "x86_64")]
const PERF_EVENT_OPEN: std::ffi::c_long = 298;
#[cfg(target_arch = "aarch64")]
const PERF_EVENT_OPEN: std::ffi::c_long = 241;

thread_local! {
    /// A counter of this thread's user-space instructions, opened at first use (perf_event_attr:
    /// PERF_TYPE_HARDWARE, PERF_COUNT_HW_INSTRUCTIONS, exclude_kernel and exclude_hv, size 136).
    /// None under AB_COUNTER=callgrind, which counts `ab_phase` instead.
    static COUNTER: Option<i32> = if std::env::var("AB_COUNTER").as_deref() == Ok("callgrind") {
        None
    } else {
        let mut attr = [0u64; 17];
        attr[0] = 136 << 32; // type 0 (hardware), size 136
        attr[1] = 1; // instructions
        attr[5] = (1 << 5) | (1 << 6); // exclude_kernel, exclude_hv
        // SAFETY: attr is a perf_event_attr of the size it names; this thread, any CPU, no group
        let fd = unsafe { syscall(PERF_EVENT_OPEN, attr.as_ptr(), 0 as std::ffi::c_long, -1 as std::ffi::c_long, -1 as std::ffi::c_long, 0 as std::ffi::c_long) };
        assert!(fd >= 0, "perf_event_open failed: allow it (CAP_PERFMON, perf_event_paranoid <= 2) or set AB_COUNTER=callgrind");
        Some(fd as i32)
    };
}

/// This thread's retired user-space instructions (perf_event_open), or 0 under callgrind.
fn instructions() -> u64 {
    COUNTER.with(|c| {
        let Some(fd) = *c else { return 0 };
        let mut n = 0u64;
        // SAFETY: reads the counter's u64 into n
        let r = unsafe { read(fd, &mut n as *mut u64 as *mut std::ffi::c_void, 8) };
        assert_eq!(r, 8, "reading the instruction counter");
        n
    })
}

/// The counted passes, a function of their own so callgrind can count them alone
/// (`--toggle-collect=ab_phase`).
#[no_mangle]
#[inline(never)]
fn ab_phase(run: &mut dyn FnMut()) {
    run()
}
''', 'main counter')
s = edit(s, '''    let mut out = 0;
    for _ in 0..3 {
        out = std::hint::black_box(pass());
    }
''', '''    let mut out = 0;
    ab_phase(&mut || {
        for _ in 0..3 {
            out = std::hint::black_box(pass());
        }
    });
''', 'main phase')
done['analysis_main.rs'] = s

# pg_ab.sh
s = read(f'{repo}/bench/pg_ab/ab.sh')
s = edit(s, 'HERE=$(cd "$(dirname "$0")" && pwd)', 'HERE=${AB_HARNESS:?set AB_HARNESS to bench/pg_ab in the repo}', 'pg HERE')
s = edit(s, 'run="cargo pgrx package --pg-config $PG_CONFIG --out-dir $pkg"',
         'run="cargo pgrx package --pg-config $PG_CONFIG ${AB_PGRX_FEATURES:+--features $AB_PGRX_FEATURES} --out-dir $pkg"', 'pg features')
s = edit(s, '''sed -i '' "s|^module_pathname = .*|module_pathname = '${lib%.*}'|" "$control"''',
         '''sed "s|^module_pathname = .*|module_pathname = '${lib%.*}'|" "$control" >"$control.new" && mv "$control.new" "$control"''', 'pg sed')
s = edit(s, "library $lib $(stat -f '%Sm' \"$lib\")", 'library $lib $(date -r "$lib")', 'pg stat')
s = edit(s, 'python3 $HERE/instructions.py', 'python3 ${AB_INSTRUCTIONS:-$HERE/instructions.py}', 'pg instructions', count=2)
s = edit(s, 'OUT=$AB_LOGS/ab-$LABEL-${RUN##*/run-}.log\n', '''# instructions.py's files: in the run's own directory, which mktemp makes 0700
export AB_PERF_DIR="$RUN"
OUT=$AB_LOGS/ab-$LABEL-${RUN##*/run-}.log
''', 'pg perf directory')
done['pg_ab.sh'] = s

# instructions.py
s = read(f'{repo}/bench/pg_ab/instructions.py')
tail = s[s.index('buf = (ctypes.c_uint64 * 64)()'):]
s = edit(s, tail, '''# fixes-fr7 (Linux): `perf stat` counts the backend's user-space instructions from `before` to
# `after` (Linux has no cumulative per-process count to read twice): `before` starts it on PID and
# prints 0, `after` stops it with SIGINT and prints what it counted. perf_event_open must be
# allowed (CAP_PERFMON in a container, kernel.perf_event_paranoid <= 2). perf's output and its pid,
# which `after` signals, are kept in AB_PERF_DIR, the run's own directory, where no one else can
# put a file or a link in their place (fixes-fr8).
import os, signal, subprocess, time

pid, label = sys.argv[1], sys.argv[2]
base = os.path.join(os.environ["AB_PERF_DIR"], f"ab-perf-{pid}")
if label == "before":
    for f in (base + ".csv", base + ".pid"):
        if os.path.exists(f):
            os.remove(f)
    p = subprocess.Popen(["perf", "stat", "-x", ",", "-e", "instructions:u", "-p", pid, "-o", base + ".csv"],
                         stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, start_new_session=True)
    with os.fdopen(os.open(base + ".pid", os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600), "w") as f:
        f.write(str(p.pid))
    time.sleep(float(os.environ.get("AB_PERF_ATTACH", "0.5")))
    if p.poll() is not None:
        sys.exit(f"perf stat exited at once (status {p.returncode}): is perf_event_open allowed?")
    print("ab-counter before 0")
    sys.exit(0)
with open(base + ".pid") as f:
    os.kill(int(f.read()), signal.SIGINT)
for _ in range(400):
    lines = open(base + ".csv").read().splitlines() if os.path.exists(base + ".csv") else []
    rows = [l.split(",") for l in lines if "instructions" in l]
    if rows:
        break
    time.sleep(0.05)
else:
    sys.exit("perf stat wrote no count")
if not rows[0][0].isdigit():
    sys.exit(f"perf stat counted nothing: {rows[0]}")
print(f"ab-counter after {rows[0][0]}")
''', 'instructions tail')
s = edit(s, 'rusage_info_v4\'s ri_instructions, as bench/engine_ab/main.rs reads its own)',
         'counted by `perf stat` on Linux: see the end of this file)', 'instructions doc')
done['instructions.py'] = s

# corpora.py
s = read(f'{fixes}/fr6-tools/fr6-corpora.py')
s = edit(s, "R = '/Volumes/ExternalData/XDG/cargo/registry/src/index.crates.io-1949cf8c6b5b557f'",
         "R = os.environ.get('AB_REGISTRY') or os.path.join(os.environ['CARGO_HOME'], 'registry/src/index.crates.io-1949cf8c6b5b557f')", 'corpora R')
s = edit(s, "'zh': zh_text, 'zhlong': zhlong, 'jalong': jalong, 'kolong': kolong,", "'zh': zh_text, 'zhlong': zhlong,", 'corpora list')
done['corpora.py'] = s

# CJK setup and cases, without Lindera
s = read(f'{fixes}/fr6-ab-cjk-setup.sql')
kept = [l for l in s.splitlines(True) if not re.search(r'\bhl[jkz]\b|hl[jkz]_idx', l)]
s = ''.join(kept)
s = edit(s, '-- ko-dic\'s words, Chinese from the Zuo zhuan, each in an index of its Lindera tokenizer (the cases\n-- rebuild them)\n', '', 'setup comment')
if re.search(r"tokenizer = 'lindera|corpus-(ja|ko)long", s):
    sys.exit('cjk-setup.sql: a Lindera table is left')
done['cjk-setup.sql'] = '-- fixes-fr7 (Linux): fr6-ab-cjk-setup.sql without its Lindera tables (hlj, hlk, hlz)\n' + s
cases = [l for l in read(f'{fixes}/fr6-ab-cjk-cases.txt').splitlines(True) if 'lindera' not in l]
if len(cases) != 4:
    sys.exit(f'cjk-cases.txt: {len(cases)} cases, expected 4')
done['cjk-cases.txt'] = ''.join(cases)
cases = [l for l in read(f'{fixes}/fr6-ab-cjk-engine-cases.txt').splitlines(True) if 'lindera' not in l and not l.startswith('#')]
if len(cases) != 3:
    sys.exit(f'cjk-engine-cases.txt: {len(cases)} cases, expected 3')
done['cjk-engine-cases.txt'] = '# fixes-fr7 (Linux): fr6-ab-cjk-engine-cases.txt without its Lindera cases\n' + ''.join(cases)

os.makedirs(out, exist_ok=True)
for name, text in done.items():
    with open(os.path.join(out, name), 'w', encoding='utf-8') as f:
        f.write(text)
    print(f'{out}/{name}')
