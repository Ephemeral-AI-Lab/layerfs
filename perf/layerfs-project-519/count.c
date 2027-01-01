// Linux/glibc only. Counts successful malloc/calloc/realloc requests (not live
// RSS). realloc counts full requested size. CompressionWorkspace::new uses
// std::alloc::alloc_zeroed -> calloc(1, 16 MiB). Opt-in via BENCH_COUNTER.
#include <fcntl.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdlib.h>
#include <sys/mman.h>
#include <unistd.h>

extern void *__libc_malloc(size_t);
extern void *__libc_calloc(size_t, size_t);
extern void *__libc_realloc(void *, size_t);

// Slots: [0]=total_bytes, [1]=total_count, [2]=ge16_bytes, [3]=ge16_count,
//        [4]=exact16_bytes, [5]=exact16_count, [6]=exact16_calloc_count,
//        [7]=exact16_malloc_or_realloc_count
static _Atomic(_Atomic uint64_t *) totals = NULL;
static const size_t SIXTEEN_MIB = 16UL * 1024UL * 1024UL;

__attribute__((constructor)) static void start(void) {
    const char *path = getenv("BENCH_COUNTER");
    if (!path) return;
    int fd = open(path, O_RDWR | O_CLOEXEC);
    if (fd < 0) _exit(111);
    void *p = mmap(NULL, 64, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    close(fd);
    if (p == MAP_FAILED) _exit(112);
    atomic_store_explicit(&totals, (_Atomic uint64_t *)p, memory_order_release);
}

static void *note(void *p, size_t n, int is_calloc) {
    _Atomic uint64_t *t = atomic_load_explicit(&totals, memory_order_acquire);
    if (p && t) {
        atomic_fetch_add_explicit(t + 0, n, memory_order_relaxed);
        atomic_fetch_add_explicit(t + 1, 1, memory_order_relaxed);
        if (n >= SIXTEEN_MIB) {
            atomic_fetch_add_explicit(t + 2, n, memory_order_relaxed);
            atomic_fetch_add_explicit(t + 3, 1, memory_order_relaxed);
        }
        if (n == SIXTEEN_MIB) {
            atomic_fetch_add_explicit(t + 4, n, memory_order_relaxed);
            atomic_fetch_add_explicit(t + 5, 1, memory_order_relaxed);
            atomic_fetch_add_explicit(t + (is_calloc ? 6 : 7), 1, memory_order_relaxed);
        }
    }
    return p;
}

void *malloc(size_t n) { return note(__libc_malloc(n), n, 0); }
void *calloc(size_t n, size_t s) { return note(__libc_calloc(n, s), n * s, 1); }
void *realloc(void *p, size_t n) { return note(__libc_realloc(p, n), n, 0); }
