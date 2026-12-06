// Interposes the OS random sources with a fixed byte, so a process's hash seeds repeat run to run.
#include <stddef.h>
#include <string.h>
#include <stdlib.h>
#include <unistd.h>
#include <sys/random.h>
#include <CommonCrypto/CommonRandom.h>
static int my_getentropy(void *b, size_t n) { memset(b, 0x5a, n); return 0; }
static CCRNGStatus my_ccrandom(void *b, size_t n) { memset(b, 0x5a, n); return kCCSuccess; }
static void my_arc4random_buf(void *b, size_t n) { memset(b, 0x5a, n); }
__attribute__((used)) static struct { const void *rep, *orig; } interposers[] __attribute__((section("__DATA,__interpose"))) = {
    {(const void *)my_getentropy, (const void *)getentropy},
    {(const void *)my_ccrandom, (const void *)CCRandomGenerateBytes},
    {(const void *)my_arc4random_buf, (const void *)arc4random_buf},
};
