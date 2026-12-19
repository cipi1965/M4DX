// SPDX-License-Identifier: LGPL-3.0-or-later
// usage: h <shader.metal> <left.rgba> <env.f16> <out.rgba> [idx=val ...]  -> right eye (1920x1200 rgba8), prints GPU ms
import Metal; import Foundation
let a = CommandLine.arguments, dev = MTLCreateSystemDefaultDevice()!, W = 1920, H = 1200
let lib = try! dev.makeLibrary(source: try! String(contentsOfFile: a[1], encoding: .utf8), options: nil)
let pd = MTLRenderPipelineDescriptor(); pd.vertexFunction = lib.makeFunction(name: "sfs_vs"); pd.fragmentFunction = lib.makeFunction(name: "sfs_compose")
pd.colorAttachments[0].pixelFormat = .rgba8Unorm; let ps = try! dev.makeRenderPipelineState(descriptor: pd)
func tex(_ f: MTLPixelFormat, _ file: String, _ bpp: Int) -> MTLTexture {
  let d = MTLTextureDescriptor.texture2DDescriptor(pixelFormat: f, width: W, height: H, mipmapped: false)
  let t = dev.makeTexture(descriptor: d)!; let b = try! Data(contentsOf: URL(fileURLWithPath: file))
  b.withUnsafeBytes { t.replace(region: MTLRegionMake2D(0, 0, W, H), mipmapLevel: 0, withBytes: $0.baseAddress!, bytesPerRow: W * bpp) }; return t }
let left = tex(.rgba8Unorm, a[2], 4), env = tex(.rg16Float, a[3], 4)
let od = MTLTextureDescriptor.texture2DDescriptor(pixelFormat: .rgba8Unorm, width: 2 * W, height: H, mipmapped: false); od.usage = .renderTarget
let out = dev.makeTexture(descriptor: od)!
var p = [Float](repeating: 0, count: 40)
p[0] = Float(2 * W); p[1] = Float(H); p[2] = Float(W); p[3] = Float(H)
p[4] = 0.0162; p[5] = 1; p[6] = 20; p[7] = 0.5; p[8] = 1; p[10] = 12; p[11] = 2.0 / 255
p[15] = 16; p[16] = 0.15; p[19] = 3; p[22] = -1; p[23] = 1; p[26] = 0; p[27] = 1; p[28] = 1; p[29] = 1; p[30] = 3
for kv in a.dropFirst(5) { let s = kv.split(separator: "="); p[Int(s[0])!] = Float(s[1])! }
let band = dev.makeBuffer(length: 16, options: .storageModeShared)!  // floating-window state (EDGE=window: idx 32), zero here
let q = dev.makeCommandQueue()!; var ts = [Double]()
for _ in 0..<40 { let cb = q.makeCommandBuffer()!; let rp = MTLRenderPassDescriptor()
  rp.colorAttachments[0].texture = out; rp.colorAttachments[0].loadAction = .dontCare; rp.colorAttachments[0].storeAction = .store
  let e = cb.makeRenderCommandEncoder(descriptor: rp)!; e.setRenderPipelineState(ps); e.setFragmentBytes(p, length: 160, index: 0); e.setFragmentBuffer(band, offset: 0, index: 1)
  for i in 0..<3 { e.setFragmentTexture(left, index: i) }; e.setFragmentTexture(env, index: 3)
  e.drawPrimitives(type: .triangle, vertexStart: 0, vertexCount: 3); e.endEncoding(); cb.commit(); cb.waitUntilCompleted()
  ts.append((cb.gpuEndTime - cb.gpuStartTime) * 1000) }
ts.sort(); print(String(format: "%.3f ms", ts[ts.count / 2]))
var b = [UInt8](repeating: 0, count: W * H * 4); out.getBytes(&b, bytesPerRow: W * 4, from: MTLRegionMake2D(W, 0, W, H), mipmapLevel: 0)
try! Data(b).write(to: URL(fileURLWithPath: a[4]))
