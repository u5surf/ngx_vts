/*
 * Moves the clocks of nginx, for the tests of what takes an hour and of a clock
 * that is set back. Preloaded into nginx by the test; nothing of this is in the
 * module.
 *
 * The file that CLOCK_OFFSET_FILE names holds two int64_t: the seconds to add to
 * the monotonic clock, and the time of day in milliseconds, at which that clock
 * then stands still. The second may be left out or 0 for the real time. The
 * master maps the file when it starts and the workers inherit the mapping, so
 * what the test writes there takes effect in all of them at once.
 */

#define _GNU_SOURCE

#include <fcntl.h>
#include <stdint.h>
#include <stdlib.h>
#include <sys/mman.h>
#include <sys/time.h>
#include <time.h>
#include <unistd.h>

#ifndef __APPLE__
#include <sys/syscall.h>
#endif


enum { MONOTONIC_OFFSET, TIME_OF_DAY, VALUES };

/* what is beyond the end of the file, but on its last page, reads as 0 */
static volatile int64_t  *clocks;


__attribute__((constructor))
static void
clock_offset_init(void)
{
    int          fd;
    void        *p;
    const char  *name;

    name = getenv("CLOCK_OFFSET_FILE");
    if (name == NULL) {
        return;
    }

    fd = open(name, O_RDONLY);
    if (fd == -1) {
        _exit(126);
    }

    p = mmap(NULL, VALUES * sizeof(int64_t), PROT_READ, MAP_SHARED, fd, 0);
    if (p == MAP_FAILED) {
        _exit(126);
    }

    close(fd);
    clocks = p;
}


static int
clock_offset_gettime(clockid_t id, struct timespec *ts)
{
    int  rc;

#ifdef __APPLE__
    /* dyld does not apply the interposition to the library that defines it */
    rc = clock_gettime(id, ts);
#else
    rc = syscall(SYS_clock_gettime, id, ts);
#endif

    if (rc == 0 && clocks != NULL && id != CLOCK_REALTIME) {
        ts->tv_sec += clocks[MONOTONIC_OFFSET];
    }

    return rc;
}


static int
clock_offset_gettimeofday(struct timeval *tv, void *tz)
{
    int      rc;
    int64_t  ms;

#ifdef __APPLE__
    rc = gettimeofday(tv, tz);
#else
    rc = syscall(SYS_gettimeofday, tv, tz);
#endif

    ms = clocks != NULL ? clocks[TIME_OF_DAY] : 0;

    if (rc == 0 && tv != NULL && ms != 0) {
        tv->tv_sec = ms / 1000;
        tv->tv_usec = ms % 1000 * 1000;
    }

    return rc;
}


#ifdef __APPLE__

__attribute__((used, section("__DATA,__interpose")))
static const struct {
    const void  *replacement;
    const void  *replacee;
} clock_offset_interpose[] = {
    { (const void *) clock_offset_gettime, (const void *) clock_gettime },
    { (const void *) clock_offset_gettimeofday, (const void *) gettimeofday }
};

#else

int
clock_gettime(clockid_t id, struct timespec *ts)
{
    return clock_offset_gettime(id, ts);
}


int
gettimeofday(struct timeval *restrict tv, void *restrict tz)
{
    return clock_offset_gettimeofday(tv, tz);
}

#endif
