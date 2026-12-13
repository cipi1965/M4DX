# HDR output (`M4DX_HDR`)

Status: implemented on branch `x-hdr` (2026-12-12), **opt-in, off by default**. Without `M4DX_HDR=1` dxgi.dll makes
none of the new calls: outputs, swapchains, layers and the present path are as before. Default on/off is Matteo's call
(section 6). Needs a live check on the M2 Pro with Returnal (section 7).

## 1. Why

M4DX's DXGI was SDR-only: `IDXGIOutput6::GetDesc1` reported `DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709`, 8 bits and
270 nits; `IDXGISwapChain3::CheckColorSpaceSupport` and `SetColorSpace1` accepted only `G22_NONE_P709`;
`SetHDRMetaData` was ignored. Games that look for an HDR display in the output description (UE4: an output whose
`ColorSpace` is `G2084_NONE_P2020`) therefore never offer HDR, or fall back to SDR silently with
`bUseHDRDisplayOutput=True` (Returnal). D3DMetal (GPTK 4) is reported to present HDR in Returnal (section 5).

## 2. Design: DXGI <-> Metal

macOS has no "HDR mode" to switch on: a CAMetalLayer with `wantsExtendedDynamicRangeContent = YES` and an HDR
`colorspace` may hold values above SDR white ("EDR" > 1.0) on any screen with headroom, and Core Animation maps them to
the screen. So:

| DXGI | Metal / Core Animation |
|---|---|
| `IDXGIOutput6::GetDesc1` on a screen with EDR headroom | `NSScreen.maximumPotentialExtendedDynamicRangeColorComponentValue > 1` |
| `ColorSpace = G2084_NONE_P2020`, `BitsPerColor = 10` | (fixed) |
| `MaxLuminance` | potential headroom x 100 nits (EDR 1.0 = 100 nits, see `opticalOutputScale` below); 16 -> 1600 nits on a MacBook Pro XDR display |
| `MaxFullFrameLuminance` | the same, or `maximumReferenceExtendedDynamicRangeColorComponentValue` x 100 when a reference preset is active (lower) |
| `MinLuminance` | 0.005 nits (macOS gives no black level) |
| `Red/Green/BluePrimary`, `WhitePoint` | the screen's ICC profile (`NSScreen.colorSpace` -> `CGColorSpaceCopyICCData`; rXYZ/gXYZ/bXYZ un-adapted with the inverse `chad`), Display P3 if none |
| swapchain `R10G10B10A2_UNORM` + `G2084_NONE_P2020` (HDR10) | drawable `MTLPixelFormatRGB10A2Unorm`, `colorspace = kCGColorSpaceITUR_2100_PQ`, EDR on |
| swapchain `R16G16B16A16_FLOAT` + `G10_NONE_P709` (scRGB) | drawable `MTLPixelFormatRGBA16Float`, `colorspace = kCGColorSpaceExtendedLinearSRGB`, EDR on |
| any format + `G22_NONE_P709` | EDR off, no EDR metadata, colorspace = what CAMetalLayer picks for the format itself (section 4) |
| `SetHDRMetaData(HDR10)` | `layer.EDRMetadata = +[CAEDRMetadata HDR10MetadataWithDisplayInfo:contentInfo:opticalOutputScale:100]` (SEI mastering display colour volume + content light level, built from the DXGI struct), used while the colour space is HDR10; `NONE` clears it |
| `SetHDRMetaData(HDR10PLUS)` | accepted, not used |

The drawable format already was the back buffer's (`formats::drawable_format`: R10G10B10A2 -> RGB10A2Unorm,
R16G16B16A16_FLOAT -> RGBA16Float), and the present pass samples the back buffer 1:1 into the drawable (same size,
linear filter at texel centres, same format), so the code values reach Core Animation unchanged: no conversion pass, no
format change on `SetColorSpace1`. `hdrtest` checks this by reading the presented back buffer's bars back exactly.

Support matrix (M4DX_HDR=1): `CheckColorSpaceSupport` returns `PRESENT` for `G22_NONE_P709` on every format,
`G2084_NONE_P2020` on R10G10B10A2 and `G10_NONE_P709` on R16G16B16A16_FLOAT, whatever the screen (macOS tone-maps HDR
content to an SDR screen; games decide on HDR from `GetDesc1`). `SetColorSpace1` accepts the same and returns
`E_INVALIDARG` otherwise.

`ResizeBuffers` to a format the current colour space can't use (8-bit, or between RGB10A2 and RGBA16F) puts the swapchain
back to `G22_NONE_P709` on both sides; resizing back keeps SDR until the next `SetColorSpace1`.

### Plumbing (wire v33)

- `M4DX_CALL_OUTPUT_HDR` (`m4dx_output_hdr_params`): monitor rect in, the matching NSScreen's EDR values and primaries
  out (`src/unix/src/hdr.rs::screen_info`). The NSScreen is the one whose frame, in Wine's virtual-screen coordinates
  (primary screen top-left at 0,0; points or, in high-resolution mode, pixels), equals the monitor rect; else the main
  screen. AppKit is read on the main thread (dispatch to the main queue; the first query waits up to 300 ms, then reads
  from the calling thread, since a Wine thread the main thread waits for would deadlock); results are cached and
  refreshed every 2 s without waiting.
- `M4DX_CALL_SWAPCHAIN_COLORSPACE` (`m4dx_swapchain_colorspace_params`): op `SET` (colour space), `HDR10` (metadata),
  `QUERY` (nothing; the test hook). Every op reads the layer back (pixelFormat, colorspace, wantsEDR, EDRMetadata).
  Runs under the swapchain's present lock, so it falls between two presents; with `M4DX_PRESENT_ASYNC=1` a present
  queued before the call is shown with the new colour space (one frame).
- Layer changes happen on a Wine thread, so they are wrapped in an explicit `CATransaction` (a thread without a run loop
  never commits the implicit one).
- Neither call is recorded by frame capture (replays are offscreen); `m4dx-replay` takes v32 captures unchanged.
- dxgi.dll's swapchain exposes `IM4DXUnixObject` (its unix handle) with M4DX_HDR=1 only, for `hdrtest`.

### Knobs

- `M4DX_HDR=1`: the feature. `M4DX_HDR_LOG=1`: logs the output description (on change), each colour-space call and the
  layer as read back after it (unix side, `m4dx: hdr: layer ...`).
- `M4DX_HDR_MAX_NITS=<n>`: overrides `MaxLuminance`/`MaxFullFrameLuminance` (e.g. 1000 to match a game's mastering).

## 3. Measured on this machine

Apple M5 Max (40-core GPU), macOS 27.2.1 (26B131), built-in Liquid Retina XDR display (3456x2234, Wine sees 1728x1117),
AC power, CrossOver 26.3, own scratch prefix:

- `NSScreen`: potential headroom 16.0, reference 0 (no reference preset), current 1.2 (no EDR content on screen at the
  time). ICC primaries R 0.6820,0.3194 G 0.2845,0.6746 B 0.1559,0.0661 W 0.3127,0.3290 (the panel's measured P3).
- `GetDesc1` with M4DX_HDR=1: G2084_NONE_P2020, 10 bits, 0.005..1600 nits, full frame 1600.
- Layer after `SetColorSpace1(G2084)` + `SetHDRMetaData(1000 nits)`: RGB10A2Unorm, ITUR_2100_PQ, wantsEDR, EDRMetadata
  set; scRGB: RGBA16Float, ExtendedLinearSRGB, wantsEDR, no metadata. Presents return S_OK, the back buffer holds the bars
  bit-exactly (PQ 100/400/1000/1600 nits = 520/668/769/822 of 1023; scRGB 1.25/5/12.5/20).
- No visual inspection was made: the bars were presented for ~1 s per format in the test window, but not looked at or
  captured. A live look on the M2 Pro (Returnal) is the real check.

## 4. CAMetalLayer's own colorspace (finding)

A CAMetalLayer whose `colorspace` was never set gets one from `setPixelFormat:` (macOS 27.2.1, native probe):
`BGRA8Unorm`, `BGRA8Unorm_sRGB`, `RGB10A2Unorm` -> `kCGColorSpaceSRGB`; `RGBA16Float` -> `kCGColorSpaceExtendedLinearSRGB`
(a fresh layer has nil until the first `setPixelFormat:`). Setting it to nil is undone by the next `setPixelFormat:`;
an explicit non-nil colorspace is kept across format changes. Consequences:

- Without M4DX_HDR, M4DX's RGBA16F swapchains already present as linear extended sRGB, clamped to SDR (no EDR): an
  scRGB game shows its SDR range correctly today, highlights clipped.
- "SDR" in `hdr.rs::apply` is therefore not nil but the colorspace a scratch layer gets for the format (asked at run
  time, not hard-coded), and after a colour-space call `ResizeBuffers` sets it again for the new format, since the
  explicit one would otherwise stick (e.g. PQ on a BGRA8 drawable).

## 5. What D3DMetal does (public behaviour only)

Not observed here: no D3DMetal run was made for this note, and D3DMetal/GPTK files were not opened. The only data point is
the report that started this work: Returnal (UE4, `bUseHDRDisplayOutput=True`) presents HDR under D3DMetal/GPTK 4,
and falls back to SDR under M4DX. That implies D3DMetal reports an HDR10 output in `GetDesc1` and accepts
`SetColorSpace1(G2084_NONE_P2020)` on an R10G10B10A2 swapchain. Worth recording in the live check, at the public API
boundary only: whether the game's HDR menu is enabled under each layer, the peak the game offers or picks (it follows
`MaxLuminance`), and, if a Metal/Core Animation capture of the game's layer is possible with public tools, its
pixelFormat/colorspace/EDR flag.

## 6. Open questions

1. **Default on vs off (Matteo).** On changes what games see: an EDR screen makes every output report HDR10, so games
   with HDR on "auto" switch to HDR output. Off keeps today's behaviour. Proposed: off until the Returnal live check.
2. **PQ vs scRGB per game.** UE4 picks with `r.HDR.Display.OutputDevice` (3/4: ST 2084 1000/2000 nits on R10G10B10A2,
   5/6: scRGB on FP16). Both work here; PQ is the cheaper drawable (below) and carries HDR10 metadata, so macOS can tone
   map it. Nothing in M4DX forces one.
3. **Reference white.** PQ: EDR 1.0 = 100 nits (`opticalOutputScale` 100, matching `MaxLuminance` = headroom x 100). scRGB:
   Windows defines 1.0 = 80 nits, macOS shows 1.0 at SDR white (which follows the brightness slider), so scRGB content
   shows 25 % brighter relative to PQ. A x0.8 in the present pass would align them but makes the copy non-1:1; left out.
   SDR white itself is not 100 nits on a Mac display: games' "paper white" sliders will look different from Windows.
4. **Tone mapping when the headroom is below the content.** `MaxLuminance` comes from the *potential* headroom (16 ->
   1600 nits); the headroom available at a given moment is lower at high brightness (and 1.0 until EDR content is on
   screen; this machine reported 1.2 at test time). With HDR10 metadata, macOS tone-maps the mastering range into the
   current headroom; without metadata (a game that never calls `SetHDRMetaData`) PQ values above the headroom clip. Open:
   a default metadata (0.005..MaxLuminance) when the game sends none, and whether to report the current rather than the
   potential headroom (it changes with brightness, games read it once).
5. **Performance.** RGB10A2 is 4 bytes/pixel like BGRA8: same present-pass and compositor bandwidth as SDR. RGBA16F is
   8 bytes/pixel: at 1814x1178, 8.5 -> 17.1 MB per frame written by the present pass and read by the compositor
   (~0.7 -> 1.4 GB/s at 80 fps, under 1 % of the M2 Pro's bandwidth). Unknown: whether an EDR layer keeps the full-screen
   window on the compositor's direct path (needs the M2 Pro: fps and GPU ms, HDR vs SDR, same scene).
6. **FP16 swapchains without `SetColorSpace1`.** Windows composites FP16 back buffers as scRGB; here they are linear sRGB
   clamped to SDR (section 4) unless the game calls `SetColorSpace1(G10)`. Turning EDR on for them by default is possible
   but changes SDR games that use FP16 swapchains.
7. Smaller: `MinLuminance` fixed at 0.005 and `MaxFullFrameLuminance` = peak (macOS gives neither); HDR10+ ignored;
   screens matched by frame (a window moving to another screen keeps its layer setup; `GetDesc1` follows the output).

## 7. Live check wanted (M2 Pro, Returnal)

Install this build, Returnal's `GameUserSettings.ini` with `bUseHDRDisplayOutput=True` (and its HDR output device as
shipped). Arms: M4DX with `M4DX_HDR=1 M4DX_HDR_LOG=1` vs D3DMetal 3.0; also M4DX without the flag (expected: SDR as
today). Record: the `m4dx: hdr:` log lines (output description, the game's `SetColorSpace1`/`SetHDRMetaData` and the
layer read back), whether the game's HDR options are enabled and which peak it picks, how the image looks next to
D3DMetal (highlights, paper white, banding), and fps / GPU ms in the same scene HDR on vs off. The M2 Pro's screen must
have EDR headroom (a MacBook Pro XDR display or an HDR external display); with an SDR display the output stays SDR.
