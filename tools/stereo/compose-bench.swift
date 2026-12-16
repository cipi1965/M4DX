// SPDX-License-Identifier: LGPL-3.0-or-later
// Build: xcrun swiftc -O compose-bench.swift -o compose-bench; run: ./compose-bench <stereo_reproject.metal with CURSOR_BITMAP replaced>
// Microbench: sfs_compose bilinear vs cubic, 3840x1200 two-eye output from 1920x1200 eye inputs (synthetic content).
import Metal; import Foundation
let dev = MTLCreateSystemDefaultDevice()!
let src = try! String(contentsOfFile: CommandLine.arguments[1], encoding: .utf8)
let lib = try! dev.makeLibrary(source: src, options: nil)
let pd = MTLRenderPipelineDescriptor()
pd.vertexFunction = lib.makeFunction(name: "sfs_vs"); pd.fragmentFunction = lib.makeFunction(name: "sfs_compose")
pd.colorAttachments[0].pixelFormat = .bgra8Unorm
let pso = try! dev.makeRenderPipelineState(descriptor: pd)
let W = 1920, H = 1200
func tex(_ f: MTLPixelFormat, _ w: Int, _ h: Int, _ fill: (Int, Int) -> [UInt8]) -> MTLTexture {
  let d = MTLTextureDescriptor.texture2DDescriptor(pixelFormat: f, width: w, height: h, mipmapped: false); d.usage = [.shaderRead, .renderTarget]
  let t = dev.makeTexture(descriptor: d)!; var b = [UInt8](); b.reserveCapacity(w * h * 4)
  for y in 0..<h { for x in 0..<w { b += fill(x, y) } }
  t.replace(region: MTLRegionMake2D(0, 0, w, h), mipmapLevel: 0, withBytes: b, bytesPerRow: w * 4); return t }
var rng = SystemRandomNumberGenerator()
let fin = tex(.rgba8Unorm, W, H) { _, _ in [UInt8.random(in: 0...255, using: &rng), UInt8.random(in: 0...255, using: &rng), UInt8.random(in: 0...255, using: &rng), 255] }
let ui = tex(.rgba8Unorm, W, H) { x, y in (y < 80 && x < 400) ? [255, 255, 255, 255] : [0, 0, 0, 0] }
// disparity RG16F: smooth ramps plus a near "object" in the middle
func h16(_ v: Float) -> [UInt8] { let b = Float16(v).bitPattern; return [UInt8(b & 0xff), UInt8(b >> 8)] }
let disp = tex(.rg16Float, W, H) { x, y in
  let near = abs(x - W / 2) < 200 && abs(y - H / 2) < 300
  let v: Float = near ? -0.01 : 0.015 * Float(y) / Float(H); return h16(v) + h16(v) }
let od = MTLTextureDescriptor.texture2DDescriptor(pixelFormat: .bgra8Unorm, width: 2 * W, height: H, mipmapped: false); od.usage = .renderTarget
let out = dev.makeTexture(descriptor: od)!
var p = [Float](repeating: 0, count: 32)
p[0] = Float(2 * W); p[1] = Float(H); p[2] = Float(W); p[3] = Float(H)
p[4] = 0.02; p[5] = 1; p[6] = 20; p[7] = 0.5; p[8] = 1; p[9] = 2; p[10] = 16; p[11] = 2.0 / 255
p[15] = 16; p[16] = 0.15; p[19] = 3; p[22] = -1; p[23] = 1; p[24] = 1; p[26] = 0; p[27] = 1; p[28] = 1
let q = dev.makeCommandQueue()!
func run(_ cubic: Float, _ n: Int) -> Double {
  p[29] = cubic; var ts = [Double]()
  for _ in 0..<n {
    let cb = q.makeCommandBuffer()!; let rp = MTLRenderPassDescriptor()
    rp.colorAttachments[0].texture = out; rp.colorAttachments[0].loadAction = .dontCare; rp.colorAttachments[0].storeAction = .store
    let e = cb.makeRenderCommandEncoder(descriptor: rp)!; e.setRenderPipelineState(pso)
    e.setFragmentBytes(p, length: 128, index: 0)
    e.setFragmentTexture(fin, index: 0); e.setFragmentTexture(ui, index: 1); e.setFragmentTexture(fin, index: 2); e.setFragmentTexture(disp, index: 3)
    e.drawPrimitives(type: .triangle, vertexStart: 0, vertexCount: 3); e.endEncoding(); cb.commit(); cb.waitUntilCompleted()
    ts.append((cb.gpuEndTime - cb.gpuStartTime) * 1000) }
  ts.sort(); return ts[ts.count / 2] }
_ = run(0, 50); _ = run(1, 50)
var r: [String: [Double]] = ["P": [], "C": []]
for a in ["P", "C", "C", "P", "P", "C", "C", "P"] { r[a]!.append(run(a == "C" ? 1 : 0, 300)) }
for a in ["P", "C"] { let v = r[a]!.sorted(); print(a, String(format: "median %.3f ms (rounds %@)", v[v.count / 2], v.map { String(format: "%.3f", $0) }.joined(separator: " "))) }
print(dev.name, ProcessInfo.processInfo.operatingSystemVersionString)
