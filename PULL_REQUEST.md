# Fuzz test for the synchronisation; five opt-in switches for lost waits

Builds on #356 (`copy-tail`), merge that first. Everything is off by default: main's encoding doesn't change.

**What it adds**
- `sync_fuzz_order`: 3000 random valid D3D12 programs, encoded without running them. The recorded Metal barriers must order every two commands that touch
  the same memory. About 1 s, part of `cargo test`: with the switches on 0 may fail, with the shipped defaults exactly the 353 known ones. Two more sets have vertex shaders that write
  UAVs, and constant buffers.
- `sync_fuzz_gpu`, `sync_fuzz_in_pass`, `ecl_barrier_on_the_gpu`, `pass_war_on_the_gpu` (`--ignored`): checks by contents, on the GPU.
- `bench/relaybarrier.m` (Metal only) and `tools/replay/order_census.py` (missing orders in a pass log).

**What it found** (M2 Pro 16-core, macOS 27.2.1; all on main 6aa486a)

| lost wait | wrong on the GPU without / with the fix | fix |
|---|---|---|
| after M4DX's own copy at the end of a list | see #356 | `M4DX_COPY_TAIL=1` |
| a draw writes a UAV, a later draw of the pass reads it | 300 of 300 / 0 of 300 | `M4DX_INPASS_SPLIT=1` (was there) |
| a draw reads, a later draw of the continued pass writes it as UAV | 50 of 50 for four programs / 0 | `M4DX_PASS_WAR=1` |
| two transitions with no work between them | not seen wrong; Apple documents no guarantee | `M4DX_SYNC_CHAIN=1` |
| a pixel shader writes, the next ExecuteCommandLists call's vertex shader reads | 40 of 40 / 0 of 40 | `M4DX_ECL_WIDE=1` |

Programs of 3000 with a missing order: main 353, with #356 101, with the first four switches 0 (also 0 of 400,000 others with the final code). The fifth is outside what that test sees.

`M4DX_PASS_WAR` also covers a buffer that goes to COMMON and is then written (implicit promotion), and a UAV barrier recorded while another transition is pending in the pass
(test `sync_fuzz_order_in_pass`). Main gets both wrong in 40 of 40 GPU runs, with the switch 0 of 40.

**Do games hit them?** Not in what was recorded: six captures (HZD, Hellblade, Artisan, three of Satisfactory; 10 frames each) and part of a Returnal pass log have no such missing
order. No link to Returnal's GPU faults. No game was run with the switches.

**Cost** (frame replay, M2 Pro, 95 % intervals): no difference in GPU work above the noise (+- 0.1 to 0.4 %) for each switch alone, except `M4DX_SYNC_CHAIN`
in Artisan, +0.44 +- 0.20 %. All five together: 0.0 to +0.6 % GPU, +0.4 to +1.1 % CPU instructions, Hellblade +2.0 %
(CPU cycles there +2.2 +- 2.0 %). Pictures equal, render passes unchanged.

**Suggested defaults**, after one run of each game: `INPASS_SPLIT`, `PASS_WAR`, `ECL_WIDE` and `COPY_TAIL` on; `SYNC_CHAIN` stays opt-in.

**Known limits**: `sync_fuzz_gpu` reports a few programs as unstable that vary even one command at a time (multisampled draws that read, change and write a UAV), so
it can end as failed without a lost wait.

Quotes from the D3D12 and Metal documentation, incidence per game, limits: research/lost_waits.md. The test itself: research/sync_fuzz.md.
