# A read of a typed UAV can return what the same shader writes later (`M4DX_UAV_ORDER`, opt-in)

**The fault.** A shader reads a texel of a typed UAV (`RWBuffer<T>`, `RWTexture2D<T>`) and then overwrites it. Now and then the read returns the
new value. D3D12 runs the operations of one thread in order. Metal doesn't keep a read of a `read_write` texture ahead of a later write by the same
thread without a fence on the texture between them. Metal Shader Converter (MSC) 4.0 beta 3 puts a fence before every such read and none before a write.

Found through vkd3d's `test_large_texel_buffer_view`, which fails now and then.

## Without M4DX

`bench/uavorder.m`, M5 Max 40-core GPU, macOS 27.2.1, one thread per dispatch, 42 s in all:

| Between read and write | dispatches | read the new value |
|---|---|---|
| texture buffer, no fence at all | 174,464 | 201 |
| texture buffer, fence only before the read (as MSC emits it) | 172,864 | 207 |
| texture buffer, fence between too | 196,608 | 0 |
| texture buffer, `atomic_thread_fence` + `simdgroup_barrier` between (MSC's `DeviceMemoryBarrier`) | 188,992 | 0 |
| device pointer instead of a texture | 185,984 | 0 |
| 2D texture, fence only before the read | 137,344 | 201 |
| 2D texture, fence between too | 154,496 | 0 |

Every dispatch ran exactly once. Not measured on another GPU.

## The change

With `M4DX_UAV_ORDER=1` the DXIL pass `uavOrder()` (`tools/dxilconv/dxilconv-unix.patch`) adds a read nobody uses, at the same texel, right before
each write that a read of the same UAV can precede: in the same block, in an earlier one, or round a loop. MSC puts its fence before that read. MSC
keeps the read, but declares it `readonly`, so Metal's compiler can drop it. Not checked in the compiled GPU code.
`DeviceMemoryBarrier` would also order the two, but MSC adds a simdgroup barrier to it, which doesn't belong in a branch.

The switch is part of the converter's cache key. Shaders without such a write stay byte for byte the same.

**Not covered:** the same memory through two UAV ranges or two heap indices; atomics after a read; raw and structured buffers (device pointers, no
fault seen); library (ray tracing) shaders.

## Checked

M5 Max, macOS 27.2.1, main 08a2377:
- `test_large_texel_buffer_view`, 3 at a time, off and on in turn: 21 wrong reads and 2 timeouts of 900 with the switch off, none of 900 with it on.
- Unit test `uav_order_only_after_a_read`: eight shaders, among them write only, write then read, another UAV and a raw buffer, which must not change.
- vkd3d: 565 pass, 27 fail, 4 crash, 3 timeout of 599, the same with the switch off and on. 118 of 118 selected own tests, off and on.
- Cost of a fence in plain Metal: a read and overwrite of every pixel of a 3840x2160 RGBA16F texture, median of 40: 0.099 ms with one fence,
  0.097 ms with two, 0.098 ms with two and an unused read, 0.190 ms with a second read that is used.

**Missing before it can be a default:** the cost in games, pictures, and an HZD popcheck. No game is known to hit the fault.
