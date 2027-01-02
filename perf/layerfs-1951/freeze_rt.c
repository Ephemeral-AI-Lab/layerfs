#define _GNU_SOURCE
#include <time.h>
#include <sys/time.h>
#include <sys/syscall.h>
#include <unistd.h>

// Fixed wall-clock instant: 2027-01-01 00:00:00 UTC (1798761600 s)
static const time_t FIXED_SEC = 1798761600;

int clock_gettime(clockid_t clk, struct timespec *tp) {
    if (clk == CLOCK_REALTIME) {
        tp->tv_sec = FIXED_SEC;
        tp->tv_nsec = 0;
        return 0;
    }
    return (int)syscall(SYS_clock_gettime, clk, tp);
}

int gettimeofday(struct timeval *tv, void *tz) {
    if (tv) { tv->tv_sec = FIXED_SEC; tv->tv_usec = 0; }
    (void)tz;
    return 0;
}
