<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# Queue stalls of 4 s with M4DX_GPU_EVENT (2026-12-25)

All numbers: M2 Pro 16-core GPU (Apple8), macOS 27.2.1. No game was run for this.

## In short

- Since 2026-12-07 a queue Wait went on a non-shared `MTLEvent` (one per fence) when it could. Legal D3D12 programs could then stand
  still for ~4 s. Metal 4 drops a Wait after that time, and the work behind it ran without it.
- Two faults, both on main with default settings:
  1. **Wrong event** (M4DX's choice). A Wait for v was put on that event as soon as the fence's owner queue had been asked for *any* value >= v.
     If the CPU or another queue gives v first, that only shows on the shared event.
  2. **Held-back completion** (Metal's behaviour). When queue A has waited on an `MTLEvent` of queue B, and B then blocks in a Wait, Metal reports A's
     commits as done only when B goes on, although A's work is finished. With `MTLSharedEvent` this never happened.
- Fix: Waits between queues use shared events only. `M4DX_GPU_EVENT_WAITS=1` brings the old way back, to measure it; not for play.

## The two smallest programs

Notation: Wait/Signal(fence, value).

1. Queue 0: `Wait(F,2) Signal(F,3)`. Queue 1: `Wait(F,1) Signal(F,2)`. Then the CPU signals F = 1.
   Queue 1's Wait for 1 went on queue 0's event, for the 3. Queue 0 signals 3 only after 2, and 2 comes from queue 1.
   The CPU's 1 reached only the shared event. The same with a third queue instead of the CPU.
2. Queue 1: `copy, Signal(F1,1), Wait(F3,1), copy`. Queue 0: `Wait(F1,1), copy, Signal(F0,1)`. The CPU waits for F0 = 1, then signals F3 = 1.
   Queue 0's copy finished, but Metal didn't report it while queue 1 sat in its Wait. M4DX sets F0 for the CPU from that report, so
   the CPU never saw F0 = 1 and never signalled F3.
   `Queue::flush_before_wait` covers the same effect inside one queue (bench/fwdhold.m), not across queues.

`bench/fbcross.m` shows the second one without M4DX: modes 5, 7, 13, 15, 21-55 are late (each stopped at its third late round, within 100), the
same modes with a shared event (69-87) 0 of 100, and in modes 21, 23, 31, 55 a shared event signalled behind the commit was there every time.

## What the 4 s limit does

It is Metal's, not M4DX's (research/gpu_wait_contention.md): the oldest Wait is skipped without an error. What the queue has behind it,
already committed by `Queue::submit_now`, then runs early. In the random test copies read memory that hadn't been written.

## Test

`src/unix/src/queue_fuzz.rs`, ignored by default. Its checker decides without M4DX whether a program must finish; it only runs those.
