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

Wine's own sync tests (kernel32, ntdll) pass with it: 6 runs, about 350,000 checks each in kernel32. Not yet tried in a game.

Whole programs, time relative to plain FEX (below 1 = faster):

| Program | FEX_MACOS_HWTSO=1 | memory ordering off (unsafe, for reference) | Rosetta |
|---|---|---|---|
| zstd compress / decompress | 0.84 / 0.97 | 0.82 / 0.97 | 0.75 / 0.89 |
| lz4 compress / decompress | 0.98 / 0.63 | 0.97 / 0.63 | 0.98 / 0.74 |
| sqlite insert / query | 0.94 / 0.94 | 0.93 / 0.93 | 0.71 / 0.82 |

The Rosetta column comes from a separate series. `FEX_ECFASTTRANSITIONS=1` makes a callback 2.4 times cheaper (238 -> 101 ns) and the programs
above 0-3 % slower. `FEX_VOLATILEMETADATAFULLRANGE=1` shows no gain here (0-2 % slower).
