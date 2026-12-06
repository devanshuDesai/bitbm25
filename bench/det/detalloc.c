// detalloc.dylib: a deterministic allocator interposed for instruction-count measurements. Size
// classes (4 per power of two) with LIFO free lists in one mmapped arena: each call costs the same
// whatever the heap's layout, unlike libmalloc's magazines. Foreign pointers go to the real calls.
#include <stddef.h>
#include <stdint.h>
#include <string.h>
#include <stdlib.h>
#include <sys/mman.h>
#include <malloc/malloc.h>
#define ARENA (64ull << 30)
#define NCLASS 256
static char *base, *top, *end;
static void *freel[NCLASS];
static volatile int lock;
static inline void lk(void) { while (__atomic_exchange_n(&lock, 1, __ATOMIC_ACQUIRE)) {} }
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
    if (!base) { base = mmap(0, ARENA, PROT_READ | PROT_WRITE, MAP_ANON | MAP_PRIVATE, -1, 0); if (base == MAP_FAILED) abort(); top = base; end = base + ARENA; }
    if (align < 16) align = 16;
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
static void *my_malloc(size_t n) { lk(); void *p = take(n, 16); ul(); return p; }
static void *my_calloc(size_t a, size_t b) { size_t n = a * b; lk(); void *p = take(n, 16); ul(); memset(p, 0, n); return p; }
static void my_free(void *p) { if (!p) return; if (!ours(p)) { free(p); return; } lk(); give(p); ul(); }
static void *my_realloc(void *p, size_t n) {
    if (!p) return my_malloc(n);
    if (!ours(p)) { size_t old = malloc_size(p); void *q = my_malloc(n); memcpy(q, p, old < n ? old : n); free(p); return q; }
    size_t r = room(p);
    if (n <= r) return p;
    void *q = my_malloc(n); memcpy(q, p, r); my_free(p); return q;
}
static int my_posix_memalign(void **out, size_t align, size_t n) { lk(); *out = take(n, align); ul(); return 0; }
static void *my_aligned_alloc(size_t align, size_t n) { lk(); void *p = take(n, align); ul(); return p; }
static size_t my_malloc_size(const void *p) { return ours(p) ? room((void *)p) : malloc_size(p); }
__attribute__((used)) static struct { const void *rep, *orig; } interposers[] __attribute__((section("__DATA,__interpose"))) = {
    {(const void *)my_malloc, (const void *)malloc},
    {(const void *)my_calloc, (const void *)calloc},
    {(const void *)my_free, (const void *)free},
    {(const void *)my_realloc, (const void *)realloc},
    {(const void *)my_posix_memalign, (const void *)posix_memalign},
    {(const void *)my_aligned_alloc, (const void *)aligned_alloc},
    {(const void *)my_malloc_size, (const void *)malloc_size},
};
