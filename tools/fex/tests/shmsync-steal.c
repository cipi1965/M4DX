// SPDX-License-Identifier: LGPL-3.0-or-later
// A mutex must not be taken from its new owner when the server abandons the mutexes of a thread that still runs (being killed).
// Thread A takes and releases, the main thread abandons A's mutex at any moment, thread B takes it and checks that it keeps it.
#include <stdio.h>
#include <stdlib.h>
#include <pthread.h>
#include <sys/mman.h>
#include "wine/shmsync.h"
static struct shmsync_memory *m; static _Atomic int stop; static long takes, stolen, stuck;
#define OWNER STATE_VALUE( atomic_load( &m->objects[1].state ) )
static void *a( void *x ) { while (!stop) if (shmsync_wait_one( m, 1, 100, 1, 0 ) != ETIMEDOUT) shmsync_release_mutex( m, 1, 100, 0, NULL ); return x; }
static void *b( void *x )
{
    while (!stop)
    {
        if (shmsync_wait_one( m, 1, 200, 1, 0 ) == ETIMEDOUT) continue;
        takes++;
        for (int i = 0; i < 40; i++) if (OWNER != 200) { stolen++; break; }
        shmsync_release_mutex( m, 1, 200, 0, NULL );
        if (OWNER == 200) { stuck++; m->objects[1].count = 1; shmsync_release_mutex( m, 1, 200, 0, NULL ); }
    }
    return x;
}
int main( int c, char **v )
{
    pthread_t t, u; m = mmap( 0, sizeof *m, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANON, -1, 0 );
    m->objects[1].kind = SHMSYNC_MUTEX;
    pthread_create( &t, 0, a, 0 ); pthread_create( &u, 0, b, 0 );
    uint64_t end = clock_gettime_nsec_np( CLOCK_MONOTONIC ) + (c > 1 ? atoi( v[1] ) : 3) * 1000000000ull;
    long n = 0; while (clock_gettime_nsec_np( CLOCK_MONOTONIC ) < end) { shmsync_abandon_mutex( m, 1, 100 ); n++; }
    stop = 1; pthread_join( t, 0 ); pthread_join( u, 0 );
    printf( "%ld takes by B, %ld abandon calls: taken from B %ld, left owned after B's release %ld\n", takes, n, stolen, stuck );
    return stolen || stuck;
}
