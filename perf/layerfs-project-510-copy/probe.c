// Linux/glibc PIE binaries only. Capture exact full-payload memcpy calls.
// The mapping and stack walks perturb memory and time. Never benchmark either here.
#define _GNU_SOURCE
#include <dlfcn.h>
#include <execinfo.h>
#include <fcntl.h>
#include <link.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <unistd.h>

static void *(*next_copy)(void *, const void *, size_t);
static const void *fixture;
static size_t bytes;
static int logfd;
static uintptr_t base;
static _Thread_local int busy;

static int executable(struct dl_phdr_info *info, size_t n, void *data) {
    (void)n;
    (void)data;
    if (*info->dlpi_name) return 0;
    base = info->dlpi_addr;
    return 1;
}

static void capture(size_t n) {
    void *stack[64];
    int depth = backtrace(stack, 64);
    char line[2048];
    int pos = snprintf(line, sizeof line, "%zu", n);
    for (int i = 0; i < depth; i++) {
        Dl_info info;
        if (!dladdr(stack[i], &info) || (uintptr_t)info.dli_fbase != base) continue;
        // A return address points just after the call.
        pos += snprintf(line + pos, sizeof line - pos, " %lx", (uintptr_t)stack[i] - base - 1);
    }
    line[pos++] = '\n';
    if (write(logfd, line, pos) != pos) _exit(114);
}

void *memcpy(void *dst, const void *src, size_t n) {
    if (!next_copy) return memmove(dst, src, n);
    void *p = next_copy(dst, src, n);
    if (n && n == bytes && !busy && dst != src && !memcmp(dst, fixture, n)) {
        busy = 1;
        capture(n);
        busy = 0;
    }
    return p;
}

__attribute__((constructor)) static void start(void) {
    next_copy = dlsym(RTLD_NEXT, "memcpy");
    const char *path = getenv("COPY_INPUT");
    if (!path) return;
    dl_iterate_phdr(executable, NULL);
    int fd = open(path, O_RDONLY | O_CLOEXEC);
    logfd = open(getenv("COPY_LOG"), O_WRONLY | O_APPEND | O_CLOEXEC);
    struct stat st;
    if (!base || !next_copy || logfd < 0 || fstat(fd, &st) || st.st_size <= 0) _exit(111);
    fixture = mmap(NULL, st.st_size, PROT_READ, MAP_PRIVATE, fd, 0);
    close(fd);
    if (fixture == MAP_FAILED) _exit(112);
    bytes = st.st_size;
    // Positive control before main. No executable frames in this first line.
    void *test = malloc(bytes);
    if (!test) _exit(113);
    memcpy(test, fixture, bytes);
    free(test);
}
