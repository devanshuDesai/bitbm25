// measure <path> [args...] (Linux): runs the program at <path> without ASLR (personality
// ADDR_NO_RANDOMIZE, in the environment it is given) and prints the user-space instructions it
// and its threads executed to stderr, as "<n> instructions retired (<counter>)".
//
// Counters, chosen by DET_COUNTER (default: perf where a hardware counter opens, else callgrind):
//   perf       perf_event_open, PERF_COUNT_HW_INSTRUCTIONS, user space only (exclude_kernel), the
//              child and the threads and processes it starts (inherit), enabled at its exec.
//   callgrind  valgrind --tool=callgrind: instructions executed under valgrind's JIT, user space
//              only. For machines with no PMU (most cloud VMs). DET_VALGRIND names the valgrind
//              binary (default: valgrind on PATH). The child gets DET_CALLGRIND_OUT, the dump
//              file's name, so it can read its own counts (bench_v2's in-process counter).
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <glob.h>
#include <linux/perf_event.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/personality.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

static int perf_open(pid_t pid) {
    struct perf_event_attr a;
    memset(&a, 0, sizeof a);
    a.size = sizeof a;
    a.type = PERF_TYPE_HARDWARE;
    a.config = PERF_COUNT_HW_INSTRUCTIONS;
    a.disabled = 1;
    a.enable_on_exec = 1;
    a.inherit = 1;
    a.exclude_kernel = 1;
    a.exclude_hv = 1;
    a.read_format = PERF_FORMAT_TOTAL_TIME_ENABLED | PERF_FORMAT_TOTAL_TIME_RUNNING;
    return (int)syscall(SYS_perf_event_open, &a, pid, -1, -1, PERF_FLAG_FD_CLOEXEC);
}

// The child: no ASLR, waits for the parent's go (the pipe closing), then execs.
static pid_t start(char **argv, int *go) {
    int p[2];
    if (pipe2(p, O_CLOEXEC) != 0) { perror("pipe"); exit(2); }
    pid_t pid = fork();
    if (pid < 0) { perror("fork"); exit(2); }
    if (pid == 0) {
        close(p[1]);
        if (personality(ADDR_NO_RANDOMIZE | personality(0xffffffff)) == -1) { perror("personality"); _exit(2); }
        char c;
        while (read(p[0], &c, 1) < 0 && errno == EINTR) {}
        execv(argv[0], argv);
        perror("exec");
        _exit(127);
    }
    close(p[0]);
    *go = p[1];
    return pid;
}

static int finish(pid_t pid) {
    int st;
    while (waitpid(pid, &st, 0) < 0) {
        if (errno != EINTR) { perror("waitpid"); return 2; }
    }
    return WIFEXITED(st) ? WEXITSTATUS(st) : 1;
}

static int run_perf(char **argv) {
    int go;
    pid_t pid = start(argv, &go);
    int fd = perf_open(pid);
    if (fd < 0) { perror("perf_event_open"); kill(pid, SIGKILL); finish(pid); return 2; }
    close(go);
    int rc = finish(pid);
    uint64_t v[3];
    if (read(fd, v, sizeof v) != sizeof v) { perror("read counter"); return 2; }
    if (v[2] < v[1]) fprintf(stderr, "measure: counter ran %llu of %llu ns (multiplexed)\n", (unsigned long long)v[2], (unsigned long long)v[1]);
    fprintf(stderr, "%llu instructions retired (perf, user)\n", (unsigned long long)v[0]);
    return rc;
}

// callgrind's "summary:" (or, failing that, "totals:") line of every dump file of the run: one
// file without client-requested dumps, <out>.1, <out>.2, ... with them.
static int sum_dumps(const char *out, unsigned long long *total) {
    char pat[4200];
    snprintf(pat, sizeof pat, "%s*", out);
    glob_t g;
    if (glob(pat, 0, NULL, &g) != 0) return -1;
    int found = 0;
    *total = 0;
    for (size_t i = 0; i < g.gl_pathc; i++) {
        FILE *f = fopen(g.gl_pathv[i], "r");
        if (!f) continue;
        char line[512];
        unsigned long long summary = 0, totals = 0;
        int has_s = 0, has_t = 0;
        while (fgets(line, sizeof line, f)) {
            if (!strncmp(line, "summary:", 8)) { summary = strtoull(line + 8, NULL, 10); has_s = 1; }
            else if (!strncmp(line, "totals:", 7)) { totals = strtoull(line + 7, NULL, 10); has_t = 1; }
        }
        fclose(f);
        if (has_s || has_t) { *total += has_s ? summary : totals; found = 1; }
        unlink(g.gl_pathv[i]);
    }
    globfree(&g);
    return found ? 0 : -1;
}

static int run_callgrind(int argc, char **argv) {
    const char *vg = getenv("DET_VALGRIND");
    if (!vg) vg = "valgrind";
    char vgpath[4096];
    if (!strchr(vg, '/')) { // execv wants a path: look valgrind up on PATH
        const char *path = getenv("PATH");
        char *dirs = strdup(path ? path : "/usr/bin:/bin"), *save = NULL;
        vgpath[0] = 0;
        for (char *d = strtok_r(dirs, ":", &save); d; d = strtok_r(NULL, ":", &save)) {
            snprintf(vgpath, sizeof vgpath, "%s/%s", d, vg);
            if (access(vgpath, X_OK) == 0) break;
            vgpath[0] = 0;
        }
        free(dirs);
        if (!vgpath[0]) { fprintf(stderr, "measure: no %s on PATH (DET_COUNTER=callgrind)\n", vg); return 2; }
        vg = vgpath;
    }
    const char *tmp = getenv("TMPDIR");
    char out[4096];
    snprintf(out, sizeof out, "%s/measure-cg.XXXXXX", tmp && *tmp ? tmp : "/tmp");
    int tfd = mkstemp(out);
    if (tfd < 0) { perror("mkstemp"); return 2; }
    close(tfd);
    unlink(out);
    char outarg[4200];
    snprintf(outarg, sizeof outarg, "--callgrind-out-file=%s", out);
    setenv("DET_CALLGRIND_OUT", out, 1);
    char **args = calloc((size_t)argc + 8, sizeof *args);
    int n = 0;
    args[n++] = (char *)vg;
    args[n++] = "--tool=callgrind";
    args[n++] = "-q";
    args[n++] = outarg;
    for (int i = 1; i < argc; i++) args[n++] = argv[i];
    args[n] = NULL;
    int go;
    pid_t pid = start(args, &go);
    close(go);
    int rc = finish(pid);
    unsigned long long total;
    if (sum_dumps(out, &total) != 0) { fprintf(stderr, "measure: no callgrind counts in %s*\n", out); return rc ? rc : 2; }
    fprintf(stderr, "%llu instructions retired (callgrind, user)\n", total);
    return rc;
}

int main(int argc, char **argv) {
    if (argc < 2) { fprintf(stderr, "usage: measure <path> [args...]\n"); return 2; }
    const char *c = getenv("DET_COUNTER");
    if (c && !strcmp(c, "callgrind")) return run_callgrind(argc, argv);
    if (c && strcmp(c, "perf")) { fprintf(stderr, "measure: DET_COUNTER is perf or callgrind\n"); return 2; }
    if (!c) { // perf where a hardware counter opens for us, else callgrind
        int fd = perf_open(0);
        if (fd < 0) return run_callgrind(argc, argv);
        close(fd);
    }
    return run_perf(argv + 1);
}
