// detalloc.so (Linux, LD_PRELOAD): the deterministic allocator of detalloc.c for glibc. Size
// classes (4 per power of two) with LIFO free lists in one mmapped arena, so each call costs the same
// whatever the heap's layout. glibc lets a preloaded library replace malloc and its family; a
// pointer from outside the arena (ld.so's start-up allocations) goes to the real calls. The lock
// yields when taken (valgrind runs one thread at a time, so a spinning waiter would count
// instructions until its time slice ends). DETALLOC_ARENA_GB sets the arena's size (default 32).
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <sched.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <unistd.h>
#define NCLASS 256
static char *base, *top, *end;
static void *freel[NCLASS];
static volatile int lock;
static inline void lk(void) { while (__atomic_exchange_n(&lock, 1, __ATOMIC_ACQUIRE)) sched_yield(); }
static inline void ul(void) { __atomic_store_n(&lock, 0, __ATOMIC_RELEASE); }
static int cls(size_t n) { // 16..: 4 classes per power of two
    if (n <= 64) return (int)((n + 15) >> 4); // 1..4 -> 16,32,48,64
    int e = 63 - __builtin_clzll(n - 1); // n-1 >= 64: e >= 6
    size_t q = ((n - 1) >> (e - 2)) & 3;  // quarter within [2^e, 2^(e+1))
    return 4 + (e - 6) * 4 + (int)q + 1;
}
static size_t csize(int c) {
    if (c <= 4) return (size_t)c << 4;
    int e = (c - 5) / 4 + 6, q = (c - 5) % 4;
    return ((size_t)1 << e) + ((size_t)(q + 1) << (e - 2));
}
static int ours(const void *p) { return base && (const char *)p >= base && (const char *)p < end; }
static void *take(size_t n, size_t align) {
    if (!base) {
        const char *gb = getenv("DETALLOC_ARENA_GB");
        size_t arena = (size_t)(gb && atoi(gb) > 0 ? atoi(gb) : 32) << 30;
        base = mmap(0, arena, PROT_READ | PROT_WRITE, MAP_ANONYMOUS | MAP_PRIVATE | MAP_NORESERVE, -1, 0);
        if (base == MAP_FAILED) abort();
        top = base;
        end = base + arena;
    }
    if (align < 16) align = 16;
    if (n > ((size_t)1 << 46)) { errno = ENOMEM; return NULL; }
    int c = cls(n + align); // room for the header and alignment
    char *blk;
    if (freel[c]) { blk = freel[c]; freel[c] = *(void **)blk; }
    else { blk = top; top += csize(c); if (top > end) abort(); }
    char *p = (char *)(((uintptr_t)blk + 16 + align - 1) & ~(uintptr_t)(align - 1));
    ((uint64_t *)p)[-1] = (uint64_t)c | ((uint64_t)(p - blk) << 8);
    return p;
}
static void give(void *p) {
    uint64_t h = ((uint64_t *)p)[-1];
    char *blk = (char *)p - (h >> 8);
    int c = (int)(h & 255);
    *(void **)blk = freel[c]; freel[c] = blk;
}
static size_t room(void *p) { uint64_t h = ((uint64_t *)p)[-1]; return csize((int)(h & 255)) - (h >> 8); }

// The real calls, for pointers that are not ours (looked up the first time one comes).
static void (*real_free)(void *);
static void *(*real_realloc)(void *, size_t);
static size_t (*real_usable)(void *);
static void foreign(void) {
    if (!real_free) {
        real_realloc = (void *(*)(void *, size_t))dlsym(RTLD_NEXT, "realloc");
        real_usable = (size_t (*)(void *))dlsym(RTLD_NEXT, "malloc_usable_size");
        real_free = (void (*)(void *))dlsym(RTLD_NEXT, "free");
    }
}

void *malloc(size_t n) { lk(); void *p = take(n, 16); ul(); return p; }
void *calloc(size_t a, size_t b) {
    size_t n;
    if (__builtin_mul_overflow(a, b, &n)) { errno = ENOMEM; return NULL; }
    lk(); void *p = take(n, 16); ul();
    if (p) memset(p, 0, n);
    return p;
}
void free(void *p) {
    if (!p) return;
    if (!ours(p)) { foreign(); if (real_free) real_free(p); return; }
    lk(); give(p); ul();
}
void *realloc(void *p, size_t n) {
    if (!p) return malloc(n);
    if (!ours(p)) {
        foreign();
        size_t old = real_usable ? real_usable(p) : 0;
        void *q = malloc(n);
        if (q) memcpy(q, p, old < n ? old : n);
        if (real_free) real_free(p);
        return q;
    }
    size_t r = room(p);
    if (n <= r) return p;
    void *q = malloc(n);
    if (!q) return NULL;
    memcpy(q, p, r);
    free(p);
    return q;
}
void *reallocarray(void *p, size_t a, size_t b) {
    size_t n;
    if (__builtin_mul_overflow(a, b, &n)) { errno = ENOMEM; return NULL; }
    return realloc(p, n);
}
int posix_memalign(void **out, size_t align, size_t n) {
    if (align < sizeof(void *) || (align & (align - 1))) return EINVAL;
    lk(); void *p = take(n, align); ul();
    if (!p) return ENOMEM;
    *out = p;
    return 0;
}
void *aligned_alloc(size_t align, size_t n) { lk(); void *p = take(n, align); ul(); return p; }
void *memalign(size_t align, size_t n) { return aligned_alloc(align, n); }
void *valloc(size_t n) { return aligned_alloc((size_t)sysconf(_SC_PAGESIZE), n); }
void *pvalloc(size_t n) {
    size_t pg = (size_t)sysconf(_SC_PAGESIZE);
    return aligned_alloc(pg, (n + pg - 1) & ~(pg - 1));
}
size_t malloc_usable_size(void *p) {
    if (!p) return 0;
    if (ours(p)) return room(p);
    foreign();
    return real_usable ? real_usable(p) : 0;
}
