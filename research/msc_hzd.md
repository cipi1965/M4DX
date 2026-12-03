# Metal Shader Converter 4.0 beta 3 (Windows) over Horizon Zero Dawn's real shaders

Answers parts of PLAN Q3 (binding model), Q5 (shader cache / install-time conversion) and benchmark B6 (MSC conversion time).

**Machine:** Windows 11 Pro 26100, AMD Ryzen 5 5600X (6C/12T), single-threaded conversion. **Tool:** Metal Shader Converter for
Windows 4.0 beta 3 (`metalirconverter.dll`, Apple-signed installer, SHA-256
`5751b9ce99cca16809fb6d9457baa4b677642ac9ada2af66f54c8af492de1287`), `IRGPUFamilyMetal3`, default options otherwise.
Timings are x86 CPU times on the PC, not on a Mac. Expect Apple Silicon (M2 Pro / M5 Max) to be faster per core, but measure it there.

Data: `research/data/msc_hzd.csv` (one row per shader). Tools: `tools/msc_hzd/msc_batch.cpp` (harness on the MSC C API) and
`tools/msc_hzd/run_msc_hzd.py` (corpus, root-signature mapping, `dxc -dumpbin` dimensions, merge).

## Corpus
The 948 shaders bound by the PSOs of the four HZD frame captures (canyonfsr, menufsr, nightfsr, oasisfsr; HZD-silicon
`pc-shaders/perframe/shader_hashes.csv`, Steam build 8040161):

| | VS | PS | CS | total |
|---|---|---|---|---|
| DXIL (SM 6.0; one SM 6.2) | 350 | 523 | 44 | **917** |
| DXBC (SM5, need dxilconv first, not converted) | 7 | 9 | 2 | **18** |
| blob not in any local dump | | | | 13 |

DXBC blobs: vs `111eacb084d67d25 938375a83438fbd0 9975347b27d8e1b0 b5feca0d54068793 db656285d6d48128 eb6cbeb05a16807a f6cc105f6d3388f2`;
ps `048555f90dac9500 57d85d501d6a0cd2 5f9248c6c17f562e 6478f05e0a4b7f21 888bf83453cc9a66 981b089cc075d215 cfd4586f92d6efbe e0fcd9a3f0e559ac e9ffa76246943642`;
cs `e71dbad4397c23e3 f60ca3214888a1bb`. Small utility shaders (e.g. `e0fcd9a3`: 3 instructions). Q4 can treat DXBC as a minor path for this game.

**Root signatures:** the psodump d3d12 proxy records the root signature of every PSO. The real, serialized root signature
was found for 913 of 917 DXIL shaders (98 distinct root signatures; 21 shaders are used with more than one: the most frequent
one was used). The blob is deserialized with `D3D12CreateVersionedRootSignatureDeserializer` (as v1.1) and passed to MSC
unchanged; MSC's IR root-signature structs match D3D12's layout field for field (`static_assert`ed). HZD's blobs carry no embedded root signature.

## Results

**Success: 917/917 DXIL shaders convert, with the captured root signature and with the default layout, with and without
ForceTextureArray. Zero errors.**

Conversion time (wall time of create compiler → compile+link → get metallib, median of 3), captured root signature:

| stage | n | median | p90 | max | sum |
|---|---|---|---|---|---|
| VS | 348 | 2.5 ms | 8.0 ms | 30.8 ms | 1.32 s |
| PS | 521 | 4.8 ms | 12.9 ms | 42.5 ms | 3.44 s |
| CS | 44 | 2.5 ms | 10.2 ms | 15.9 ms | 0.17 s |
| **all** | 913 | | | | **4.9 s** single thread |

- The five slowest are G-buffer material pixel shaders (~52–61 KB DXIL, 37–43 ms each).
- **B6 / Q5:** the whole 4-scene shader set converts in ~5 s on one PC core (extrapolated: ~1 s on 6 cores). Converting at install time or on first
  launch is cheap. Inline conversion at PSO creation costs 2–13 ms per shader (p90 13 ms), too slow for a hitch-free draw-time path,
  so it needs a cache and async compile. That still excludes Apple's own `MTL4Compiler` metallib→pipeline step (measure on the Mac).

Output size: metallib median 10.3 KB (VS), 12.9 KB (PS), 7.4 KB (CS); 12.5 MB for all 913. Median metallib/DXIL ratio is 0.75.

**Binding layout (Q3):**

| | captured root signature | default (no root signature) |
|---|---|---|
| top-level argument buffer, median / max | **80 B / 88 B** | 144 B / 2496 B |
| entries | = root parameters (median 10; 8–11 for 83%) | = resources the shader uses (median 6) |

- With HZD's root signatures MSC lays the top-level AB out as one 8-byte entry per root parameter (descriptor-table GPU address or
  root CBV address). It contains **all** the root signature's parameters, including those this shader never reads. Root signatures declare a median 10
  resources/parameters; shaders actually use a median 6. A "per-pipeline compacted" layout would only drop ~4 × 8 B per
  draw, so the root-signature layout is already small. Prefer it: it matches D3D12's SetGraphicsRoot* model 1:1, so one top-level AB per root-signature
  version, no per-shader remapping.
- The default layout (no root signature) puts each used resource inline as a 24-byte `IRDescriptorTableEntry`. That is bigger, and
  shader-specific, so a PSO's VS and PS layouts differ. Not useful for D3D12 apps, which always supply a root signature.

**Texture2D vs Texture2DArray (ForceTextureArray, flag `0x100`):**
- Declared resources (`dxc -dumpbin`): 4531 `Texture2D` SRVs in 573 shaders, 353 `Texture2DArray` in 216, cube in 21, 3D in 112;
  UAV 2D in 15 shaders, UAV 2D-array in 5.
- With `0x100`, all 917 still convert. The metallib bytes change for exactly the 577 shaders that declare a 2D/cube texture (or UAV)
  and are identical for the other 340. There are no surprises in either direction. The size difference is negligible (median 0 B).
- So HZD binds plain `Texture2D` in most shaders. Without ForceTextureArray, a 2D-array view (or a single-slice view of an
  array resource) bound to such a slot would need a separate Metal texture view, and vice versa. D3DMetal sets 0x100 to make one
  view type serve both. For us that's a trade-off to measure on the Mac (array addressing cost in the shader vs view creation and
  caching on the CPU). Per-pipeline, both variants are available at the same conversion cost.

## License check (Windows vs macOS)
The Windows installer's `License.rtf` is "APPLE INC. SOFTWARE LICENSE AGREEMENT FOR METAL SHADER CONVERTER, For use on Microsoft Windows Systems".
**§2.B is the same grant as the macOS text** in `research/licenses.md`, extended to static libraries: "install, use, test, and distribute the
Dynamic Libraries or Static Libraries for the sole purpose of shader conversion". Differences that matter: §2.C/D, the Windows
build may not be installed or run on Apple-branded hardware. That doesn't affect us: on the Mac we use the macOS build. The Windows
build is only useful for offline work on a PC like this one (e.g. pre-converting a cache). §2.A (CLI tool and docs: internal use only) and §2.E (no reverse engineering) are unchanged.

## Not done / caveats
- The 13 missing blobs (stage unknown) were not in any local dump; they are probably shaders of PSOs that were created but not dumped by the replay.
- Validation of the generated metallibs (loading them into `MTL4Compiler` on the Mac) is not part of this PC run. The `.metallib`s
  and reflection JSONs are kept locally on the PC (`Documents\m4dx-work\msc_hzd`), not in git.
- Timings are single-process, one conversion at a time, compiler object created per conversion (as a cache-miss path would).
