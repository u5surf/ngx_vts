/*
 * Moves the clocks of nginx, for the tests of what takes an hour and of a clock
 * that is set back. Preloaded into nginx by the test; nothing of this is in the
 * module.
 *
 * The file that CLOCK_OFFSET_FILE names holds the offsets as int64_t, both in
 * seconds: of the monotonic clock, and then of the time of day, which may be
 * left out. The master maps it when it starts and the workers inherit the
 * mapping, so what the test writes there takes effect in all of them at once.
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


enum { MONOTONIC, TIME_OF_DAY, OFFSETS };

/* what is beyond the end of the file, but on its last page, reads as 0 */
static volatile int64_t  *offset;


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

    p = mmap(NULL, OFFSETS * sizeof(int64_t), PROT_READ, MAP_SHARED, fd, 0);
    if (p == MAP_FAILED) {
        _exit(126);
    }

    close(fd);
    offset = p;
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

    if (rc == 0 && offset != NULL && id != CLOCK_REALTIME) {
        ts->tv_sec += offset[MONOTONIC];
    }

    return rc;
}


static int
clock_offset_gettimeofday(struct timeval *tv, void *tz)
{
    int  rc;

#ifdef __APPLE__
    rc = gettimeofday(tv, tz);
#else
    rc = syscall(SYS_gettimeofday, tv, tz);
#endif

    if (rc == 0 && tv != NULL && offset != NULL) {
        tv->tv_sec += offset[TIME_OF_DAY];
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
