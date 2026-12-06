// measure <path> [args...]: runs the program at <path> without ASLR (in the environment it is given)
// and prints its instructions retired (proc_pid_rusage v4, read before the child is reaped) to stderr.
#include <spawn.h>
#include <stdio.h>
#include <sys/wait.h>
#include <libproc.h>
#include <sys/resource.h>
extern char **environ;
#ifndef _POSIX_SPAWN_DISABLE_ASLR
#define _POSIX_SPAWN_DISABLE_ASLR 0x0100
#endif
int main(int argc, char **argv) {
    if (argc < 2) { fprintf(stderr, "usage: measure <path> [args...]\n"); return 2; }
    posix_spawnattr_t a; posix_spawnattr_init(&a);
    posix_spawnattr_setflags(&a, _POSIX_SPAWN_DISABLE_ASLR);
    pid_t pid;
    if (posix_spawn(&pid, argv[1], NULL, &a, argv + 1, environ) != 0) { perror("spawn"); return 2; }
    siginfo_t si; waitid(P_PID, pid, &si, WEXITED | WNOWAIT);
    struct rusage_info_v4 ri;
    if (proc_pid_rusage(pid, RUSAGE_INFO_V4, (rusage_info_t *)&ri) != 0) { perror("rusage"); return 2; }
    int st; waitpid(pid, &st, 0);
    fprintf(stderr, "%llu instructions retired\n", ri.ri_instructions);
    return WIFEXITED(st) ? WEXITSTATUS(st) : 1;
}
