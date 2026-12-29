// Linux/glibc only. Count successful allocation requests, not resident memory.
// Bench processes opt in with a private 16-byte counter file. No timing here.
#include <fcntl.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdlib.h>
#include <sys/mman.h>
#include <unistd.h>

extern void *__libc_malloc(size_t);
extern void *__libc_calloc(size_t, size_t);
extern void *__libc_realloc(void *, size_t);
static _Atomic uint64_t *totals;

__attribute__((constructor)) static void start(void) {
    const char *path = getenv("BENCH_COUNTER");
    if (!path) return;
    int fd = open(path, O_RDWR | O_CLOEXEC);
    if (fd < 0) _exit(111);
    void *p = mmap(NULL, 16, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    close(fd);
    if (p == MAP_FAILED) _exit(112);
    totals = p;
}

static void *note(void *p, size_t n) {
    if (p && totals) {
        atomic_fetch_add_explicit(totals, n, memory_order_relaxed);
        atomic_fetch_add_explicit(totals + 1, 1, memory_order_relaxed);
    }
    return p;
}

void *malloc(size_t n) { return note(__libc_malloc(n), n); }
void *calloc(size_t n, size_t s) { return note(__libc_calloc(n, s), n * s); }
void *realloc(void *p, size_t n) { return note(__libc_realloc(p, n), n); }
