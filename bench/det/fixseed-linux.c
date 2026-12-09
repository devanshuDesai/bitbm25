// fixseed.so (Linux, LD_PRELOAD): the libc random sources return a fixed byte, so a process's hash
// seeds repeat run to run. Rust's std reaches getrandom through libc where libc has it (a weak
// lookup, so LD_PRELOAD wins); a raw getrandom syscall or a read of /dev/urandom is not caught.
#define _GNU_SOURCE
#include <errno.h>
#include <stdint.h>
#include <string.h>
#include <sys/types.h>

ssize_t getrandom(void *b, size_t n, unsigned int flags) { (void)flags; memset(b, 0x5a, n); return (ssize_t)n; }
int getentropy(void *b, size_t n) {
    if (n > 256) { errno = EIO; return -1; }
    memset(b, 0x5a, n);
    return 0;
}
void arc4random_buf(void *b, size_t n) { memset(b, 0x5a, n); }
uint32_t arc4random(void) { return 0x5a5a5a5au; }
uint32_t arc4random_uniform(uint32_t upper) { return upper ? 0x5a5a5a5au % upper : 0; }
