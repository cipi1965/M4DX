<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# Queue Waits: 4 s stalls and overlapping work (2026-12-25)

All numbers: M2 Pro 16-core GPU (Apple8), macOS 27.2.1. No game was run for this.

## In short

- Since 2026-12-07 a queue Wait went on a non-shared `MTLEvent` (one per fence) when it could. Legal D3D12 programs could then stand
  still for ~4 s. Metal 4 drops a Wait after that time, and the work behind it ran without it.
- Three faults, all in main's code with default settings (1 and 2 stall unfixed main in 10 of 10 runs each, 0 of 10 for 2 with M4DX_GPU_EVENT=0; 3 stalled only in runs with the fix for 1 and 2):
  1. **Wrong event** (M4DX's choice). A Wait for v was put on that event as soon as the fence's owner queue had been asked for *any* value >= v.
     If the CPU or another queue gives v first, that only shows on the shared event.
  2. **Held-back completion** (Metal's behaviour). When queue A has waited on an `MTLEvent` of queue B, and B then blocks in a Wait, Metal reports A's
     commits as done only when B goes on, although A's work is finished. With `MTLSharedEvent` this never happened.
  3. **Forgotten flush** (M4DX). Before a Wait, fence values still to be forwarded are signalled on the GPU, because Metal holds the
     feedback back. That step was left out when the timeline looked finished. But a shared-event signal of the same commit also moves the
     timeline, so a second fence of that commit stayed unsignalled.
- Separately, **a queue barrier doesn't reach across a Wait** (Metal's behaviour): see "Overlapping work" below. No stall, wrong data.
- Fix for 1 and 2: Waits between queues use shared events only. `M4DX_GPU_EVENT_WAITS=1` brings the old way back, to measure it; not for play.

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

## Overlapping work

One queue: `copy a to b; Signal; Wait(F,1); copy b to c`, F signalled later. Both commits start with a queue barrier, and still the second copy
sometimes read b before the first had written it. That contradicts Apple's header: MTL4CommandEncoder.h promises that a queue barrier waits for
all earlier work of the queue and names no exception for waits. `bench/sigvis.m`, no M4DX, copies that came too early:

| Between two dependent commits of one queue, both with a barrier | too early |
|---|---|
| no wait (mode 4) | 0 of 83,820 |
| signal, wait for an event that already had its value (516) | 0 of 77,820 |
| signal, wait for an event the CPU signals later (260) | 82 of 64,359; second run 54 of 31,684 |
| signal, wait for an event another queue signals later (1028) | 255 of 72,954; second run 52 of 36,564 |
| the same two without any signal in the chain (65796, 66564) | 5 of 32,600 and 13 of 37,672 |
| the same two, signal on a non-shared event (131332, 132100) | 4 of 32,536 and 13 of 37,943 |
| 1028 plus an MTLFence (33796) | 114 of 55,076 |
| 1028 plus a wait for the queue's own shared event (5124) | 0 of 47,580 |

So the open wait is what it takes; a shared-event signal behind the first commit makes it several times more frequent. Without it every fault was at the
fourth copy of a chain; why is not known. `waitordertest` (plain D3D12) saw it only with Signals: 176 of 400 chains wrong on main, 0 of 400 without Signals.
The counts are first faults: a chain of 60 copies ends counting at its first wrong one.

Fix: `Queue::order_across_wait`. The first commit after a Wait that is still open also waits for the queue's own timeline, unless the CPU already knows
that the earlier work is done. This uses only documented behaviour of events. It also covers the swapchain's and the new-texture waits; no test covers those.
A Wait on a value the fence already has isn't encoded at all, so it costs nothing and can't break the order (two queues ordered only by the CPU's look at the
event: 0 of 39,540 too early, modes 262145 and 262161).

In the test's copy chain unfixed main was wrong in 76 of 1200 rounds; it doesn't depend on M4DX_GPU_EVENT or M4DX_ECL_IDLE, and M4DX_COPY_TAIL,
INPASS_SPLIT, PASS_WAR and ECL_WIDE don't cure it.

## The present queue keeps its MTLEvents

`ready` and `shown` (swapchain.rs) are still plain MTLEvents between two queues, so Metal can report a commit late there too. Fence values
signalled before an open app Wait are on the GPU already; others may come late, as before.

A circle is possible with the present thread. By reading only: never seen in a run, and the same before these fixes. The app's queue waits for `shown`, which the
present thread signals after it has drawn. That thread first waits on the CPU until the app queue's timeline reaches the frame (`present_job`), which it
learns from commit feedback, and the app queue's own wait for `shown` can hold that feedback back. Metal would drop the wait after ~4 s. Not
always: once a GPU signal of the timeline was reported (`Timeline::gpu_signalled`), the thread reads the event instead.

## Rewinds and Signals still queued

A fence set back by the CPU gets a new event, and the old one is let go once every Signal called before has landed. A Signal called but not yet encoded by the
queue's thread wasn't counted, so another queue's Wait for it could go before its work. Now the epoch of the call counts, from the call until the Signal has landed
(`FenceState::asked`; unit tests `a_replaced_event_waits_for_a_queued_signal`, `equal_queued_signals_let_the_replaced_event_go_with_the_last`).
Still not as in D3D12: a Wait that is open while no Signal is under way is let go at the rewind.

## What the 4 s limit does

It is Metal's, not M4DX's (research/gpu_wait_contention.md): the oldest Wait is skipped without an error. What the queue has behind it,
already committed by `Queue::submit_now`, then runs early. In the random test copies read memory that hadn't been written.

## Cost

`bench/waitcost.m`, per commit in a queue that is never empty, 8 MB / 512 KB of copies behind each: a hand-over between two queues takes 41 / 25 us
longer on a shared event than on an `MTLEvent`; a wait for the queue's own signal, with that signal, adds 26 / 17 us. Not measured in a game.
The counter `own_waits` (M4DX_STATS) says how often a commit waited for its own queue.

## Test

`src/unix/src/queue_fuzz.rs`, ignored by default. Its checker decides without M4DX whether the fence calls let a program finish; it only runs those. (Its copies aren't strictly legal D3D12, see the
file's header.) `tests/sync/waitorder.cpp` (`waitordertest`, in run-tests) shows faults 1, 2 and the overlap in plain, legal D3D12. `reduced_programs` runs the small programs from above.
With all fixes: 3100 random rounds from one thread and 3100 with a thread per queue, no stall and no wrong copy. The modes of M4DX_WAIT_GATE were
not tested again.
