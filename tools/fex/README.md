# FEX and ARM64 Wine with M4DX's patches

Runs x86-64 games without Rosetta: an ARM64 build of Wine 11.23, FEX 2612 as its emulator (ARM64EC), and M4DX built as ARM64EC.

    tools/fex/build.sh all      # sources, patches, FEX, Wine

| Base | Version | Patches |
|---|---|---|
| FEX | tag FEX-2612, 76adaa0f69d5534cd4d6978983d3a165ae39242c | `patches/fex` |
| Wine | 11.23 release tarball, SHA-256 b3eeee88... (checked by build.sh) | `patches/wine` |

**FEX's upstream forbids AI-written contributions. These patches stay in M4DX and are never sent there.** The Wine patches are
LGPL-2.1-or-later like Wine, the FEX patches MIT like FEX.

## Switches (all off by default)
| Variable | Effect |
|---|---|
| `WINE_SHMSYNC=1` (set it before the first program starts: it is read by the server) | events, semaphores and mutexes in shared memory, without requests to the server |
| `WINE_SHMSYNC_SPIN=<ns>` (with `WINE_SHMSYNC=1`; at most 20000) | a thread looks at its object for this long before it sleeps; at most 2 threads at a time on the whole Mac |
| `FEX_MACOS_HWTSO=1` | the CPU's own x86 memory ordering on every thread, instead of FEX's extra instructions |
| `WINE_USER_QPC=1` | QueryPerformanceCounter without a system call |
| `FEX_ECFASTTRANSITIONS=1` | cheaper calls from ARM64EC into x86-64 code |
| `FEX_VOLATILEMETADATAFULLRANGE=1` | no memory-ordering emulation in code a module marks as not needing it |

## Measured (tools/fexbench, M2 Pro, macOS 27.2.1, 2026-12-24; ns per operation, median of 2-3 rounds)
Synchronisation, against CrossOver 26 on Rosetta with msync:

| Test | FEX, plain Wine | FEX, WINE_SHMSYNC=1 | Rosetta, msync |
|---|---|---|---|
| set and reset an event | 18044 | 119 | 789 |
| poll an event | 9966 | 65 | 119 |
| wake another thread, event | 26870 | 7654-7809 | 5677-6179 |
| wake another thread, semaphore | 26032 | 7378-7830 | 7077 |
| wake another thread, WaitForMultipleObjects | 27067 | 7976-8092 | 3148 |

Wine's own sync tests (kernel32, ntdll) pass with it: 6 runs, about 350,000 checks each in kernel32. This table is patch 0005 alone.

In Horizon Zero Dawn it made no visible difference (54.2 and 51.2 fps with it, 53.9 and 50.6 without, 2 runs each, 24 Dec).

### Patches 0006 and 0007: cheaper signals, optional spin, two lost wake-ups fixed
Same Mac, 25 Dec. All columns with `WINE_SHMSYNC=1`; ns, median +- half the range.

| Test | 0005 | 0005-0007 | with `WINE_SHMSYNC_SPIN=2000` | rounds |
|---|---|---|---|---|
| set and reset an event | 117 +- 8 | 121 +- 4 | 119 +- 6 | 7 |
| signal a semaphore, then wait for it | 138 +- 5 | 135 +- 5 | 135 +- 6 | 7 |
| signal, then WaitForMultipleObjects on 2 objects | 640 +- 3 | 152 +- 4 | 151 +- 3 | 7 |
| the same with 16 objects | 744 +- 4 | 270 +- 4 | 273 +- 4 | 7 |
| the same with 64 objects | 1069 +- 3 | 583 +- 3 | 576 +- 5 | 7 |
| ping-pong of two threads, event | 7397 | 7143 | 388 | 6 |
| ping-pong, semaphore | 7398 | 7263 | 393 | 6 |
| ping-pong, WaitForMultipleObjects | 7909 | 7811 | 445 | 6 |

The ping-pong rows are from a build without 0007. The spin helps only when the answer comes within 1-2 us; under load a few rounds with it took
15-22 us. It is off by default and has not been measured in a game.

What a game can gain from the cheaper signals is small. In Horizon Zero Dawn, sampled under plain Wine at 52 fps (19 ms per frame), all threads
together make about 130 SetEvent and 1200 ReleaseSemaphore calls per frame (derived from time spent, good to about a factor of 2). Only audio
threads wait with WaitForMultipleObjects there. At 0.49 us per signal that is at most about 0.06 ms of CPU time per frame, on threads that don't
hold up the picture. Artisan has not been sampled.

0007 fixes two ways to hang when a thread is ended with TerminateThread: a wake-up it had received but not used, and a mutex it took just before it
was ended. With the thread killed at that point on purpose, 0005 lost 18 of 18 semaphore and 24 of 24 mutex wake-ups, 0007 none of 637 and 704;
for the mutex taken last, 9 of 347 against none of 539. Not covered: a whole process killed at that point (SIGKILL) that shares the object.

Wine's sync tests with 0005-0007: kernel32 9 runs of about 348,000 checks, the only failure being a line that Wine marks as a known problem (2
runs); ntdll 12 of 12 clean on a quiet Mac. On a busy Mac a few ntdll runs failed on the order of completions, which 0005 did too (1 of 12), and one
failed once on a keyed event's timeout, unexplained. Not tested: 32-bit programs, games.

### TerminateThread: two hangs fixed (Wine 0008, FEX 0005)
M2 Pro, macOS 27.2.1, 25 Dec. Before and after ran in turn; hung runs of all runs.

| Problem | Test | before | after |
|---|---|---|---|
| Wine: a thread ended during a request to the server kept ntdll's `fd_cache_mutex` or `virtual_mutex` locked | `tests/term.cpp` for ARM64: handles, files, maps; 3 s each, with and without `WINE_SHMSYNC` | 60 of 60 | 0 of 60 |
| FEX: the block lookup table was freed before its overcommit mark was removed, so a new thread's table at the same address lost its mark | x86-64: a thread that owns a mutex is ended while 4 others wait for it; 8 s, Wine without 0008 | 13 of 25 | 0 of 25 |

The FEX hang in detail: the first access to the unmarked table is an access violation nobody handles, raised again and again until the thread's
emulator stack is full. The two FEX builds compared differ only in the order of these two calls.

Regression: Wine's kernel32 and ntdll sync tests, 3 rounds each with and without `WINE_SHMSYNC`, old and new alike (kernel32's one failure, a line
Wine marks as a known problem, came once in each). x86-64 programs with both fixes: 40 runs, no hang; one `term.exe 4 handles` run ended because
CreateThread failed with error 998, not seen again in 60 further runs with a debug build, cause unknown (perhaps the problem below).
No game has run with either fix.

Speed (fexbench, both fixes against neither, `WINE_SHMSYNC=1`; the old build ran twice as a control): VirtualAlloc, where 0008 adds work, 16 rounds
on a quiet Mac: 1 thread 4030 against 4012 ns (control 4011), 4 threads 17.5 against 18.4 us (control 18.0). No difference seen; the data would
still allow about 2.5 % with 1 thread and 9 % with 4. Events, system calls, thread start and first run of new code: 6 rounds on a busy Mac,
nothing slower beyond the noise, which was large (thread start up to +-176 %).

### Known problem
**Wine: a thread ended inside `malloc` can damage the heap of the macOS side.** Afterwards calls such as MapViewOfFile fail for the rest of the
process with STATUS_ACCESS_VIOLATION: 8 of 20 runs of `term.exe 3 maps`, where 4 threads that only map and unmap are ended about 600 times a
second (derived from the rounds). Seen in a debug build: the fault is inside the `malloc` that `get_mapping_info` calls, and no tracked mutex was held. Before 0008 the
same test hung every time, so it could not show. Probably fixable by ending the thread only when it leaves the system call; not tried.

Whole programs, time relative to plain FEX (below 1 = faster):

| Program | FEX_MACOS_HWTSO=1 | memory ordering off (unsafe, for reference) | Rosetta |
|---|---|---|---|
| zstd compress / decompress | 0.84 / 0.97 | 0.82 / 0.97 | 0.75 / 0.89 |
| lz4 compress / decompress | 0.98 / 0.63 | 0.97 / 0.63 | 0.98 / 0.74 |
| sqlite insert / query | 0.94 / 0.94 | 0.93 / 0.93 | 0.71 / 0.82 |

The Rosetta column comes from a separate series. `FEX_ECFASTTRANSITIONS=1` makes a callback 2.4 times cheaper (238 -> 101 ns) and the programs
above 0-3 % slower. `FEX_VOLATILEMETADATAFULLRANGE=1` shows no gain here (0-2 % slower).

### 26 Dec: upstream fixes, two more faults of `WINE_SHMSYNC`, clean build (Wine 0009-0015, FEX 0006-0007)
M2 Pro, macOS 27.2.1. Built from an empty folder with `build.sh` (about 9 minutes). That failed before: patch 0005 didn't list `shmsync.h` in
`include/Makefile.in`. `build.sh` now also builds FEX's macOS library `libarm64ecfex.so`, which FEX's disk cache (`FEX_DISKCACHE=1`) maps its files with, and
a fetch that was interrupted starts again instead of passing for complete.

- **Upstream Wine** (author and text kept, without the changes to Wine's tests): 066cdbd, 91c8ca4, 45d4eab, 5981c27, 42f7a51, fede0b8. Context and unwinding
  fixes for ARM64EC. They have not been tested one by one. **Upstream FEX**: 0188aff, 430bc73.
- `tests/cpus.c`: GetSystemInfo reported 11 processors on this Mac, now 10 like CPUID and the processor information (0188aff).
- **0015, a mutex taken from its new owner.** The server gives up the mutexes of a killed thread while the thread may still run; its release then freed the mutex
  for whoever had taken it since. `tests/shmsync-steal.c`, 3 s, 3 runs each: 3784 to 5089 times before, 0 after.
- **0015, a wakeup lost with a killed process.** A process killed after the kernel had woken one of its threads left the next sleeper asleep for good. Sleeping
  threads now look again after a second at the latest: in the test it goes on 0.85 s after the release; before, it slept until its own time limit of 3 s.
  Cost: one wakeup per sleeping thread and second.

Old (0001-0008) against new, in turn, 3 rounds, on the efficiency cores beside a game: ntdll's sync tests clean in all runs; kernel32's failed on the same
timing lines in 5 of 6 runs of the old and 3 of 6 of the new build; no hang in 15 runs each of the killed-thread programs. No game has run with this build yet.

The build signs `wine.app` ad hoc; Wine's configure warns that it then crashes at launch (not tried here). These runs used one with a developer signature with the entitlement `com.apple.developer.cross-architecture-support`.
