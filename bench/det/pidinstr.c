// pidinstr <pid>: prints the instructions the process <pid> has retired so far (proc_pid_rusage
// v4) to stdout. A process of the same user: a Postgres backend, read between its statements.
#include <libproc.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/resource.h>
int main(int argc, char **argv) {
    if (argc != 2) { fprintf(stderr, "usage: pidinstr <pid>\n"); return 2; }
    struct rusage_info_v4 ri;
    if (proc_pid_rusage(atoi(argv[1]), RUSAGE_INFO_V4, (rusage_info_t *)&ri) != 0) { perror("rusage"); return 2; }
    printf("%llu\n", ri.ri_instructions);
    return 0;
}
