import Metal
import Foundation
let dev = MTLCreateSystemDefaultDevice()!
let q = dev.makeCommandQueue()!
let W = 1536
func src(_ coh: String, _ body: String, _ type: String = "texture2d<float, access::read_write\(0)>") -> String {
  return """
  #include <metal_stdlib>
  using namespace metal;
  struct V { float4 p [[position]]; };
  vertex V vs(uint i [[vertex_id]]) { float2 c = float2((i << 1) & 2, i & 2); V v; v.p = float4(c * 2.0 - 1.0, 0, 1); return v; }
  struct Args { texture2d<float, access::read_write\(coh)> t [[id(0)]]; };
  fragment float4 fs(V in [[stage_in]], constant Args &a [[buffer(0)]]) {
    texture2d<float, access::read_write\(coh)> t = a.t;
    uint2 p = uint2(((uint(in.p.y) << 4) + uint(in.p.x)) * 6u, 0u);
    float4 r;
    \(body)
    return r;
  }
  """
}
let store = "t.write(float4(33.0), p, 0u);"
let load = "r = t.read(p, 0u);"
let bodies: [(String, String)] = [
  ("read, write", load + store),
  ("read, write, fence", load + store + "t.fence();"),
  ("read, fence, write", load + "t.fence();" + store),
  ("read, thread fence, write", load + "atomic_thread_fence(mem_flags::mem_texture, memory_order_seq_cst);" + store),
  ("read, write depends on r", load + "t.write(float4(33.0) + (all(isinf(r)) ? 1.0 : 0.0), p, 0u);"),
]
let opts = MTLCompileOptions()
for coh in ["", ", memory_coherence_device"] {
  for (name, body) in bodies {
    do {
      let lib = try dev.makeLibrary(source: src(coh, body), options: opts)
      let d = MTLRenderPipelineDescriptor()
      d.vertexFunction = lib.makeFunction(name: "vs"); let f = lib.makeFunction(name: "fs")!
      d.fragmentFunction = f; d.colorAttachments[0].pixelFormat = .rgba32Float
      let p = try dev.makeRenderPipelineState(descriptor: d)
      var bad = [Int]()
      for _ in 0..<20 {
        let td = MTLTextureDescriptor.texture2DDescriptor(pixelFormat: .rgba32Float, width: W, height: 1, mipmapped: false)
        td.usage = [.shaderRead, .shaderWrite]; td.storageMode = .shared
        let img = dev.makeTexture(descriptor: td)!
        let init0 = (0..<W * 4).map { Float($0) }
        init0.withUnsafeBytes { img.replace(region: MTLRegionMake2D(0, 0, W, 1), mipmapLevel: 0, withBytes: $0.baseAddress!, bytesPerRow: W * 16) }
        let rd = MTLTextureDescriptor.texture2DDescriptor(pixelFormat: .rgba32Float, width: 16, height: 16, mipmapped: false)
        rd.usage = [.renderTarget]; rd.storageMode = .shared
        let rt = dev.makeTexture(descriptor: rd)!
        let enc = f.makeArgumentEncoder(bufferIndex: 0)
        let ab = dev.makeBuffer(length: enc.encodedLength)!
        enc.setArgumentBuffer(ab, offset: 0); enc.setTexture(img, index: 0)
        let cb = q.makeCommandBuffer()!
        let rp = MTLRenderPassDescriptor(); rp.colorAttachments[0].texture = rt; rp.colorAttachments[0].loadAction = .clear; rp.colorAttachments[0].storeAction = .store
        let e = cb.makeRenderCommandEncoder(descriptor: rp)!
        e.setRenderPipelineState(p); e.setFragmentBuffer(ab, offset: 0, index: 0)
        e.useResource(img, usage: [.read, .write], stages: .fragment)
        e.drawPrimitives(type: .triangle, vertexStart: 0, vertexCount: 3); e.endEncoding(); cb.commit(); cb.waitUntilCompleted()
        var out = [Float](repeating: 0, count: 16 * 16 * 4)
        out.withUnsafeMutableBytes { rt.getBytes($0.baseAddress!, bytesPerRow: 256, from: MTLRegionMake2D(0, 0, 16, 16), mipmapLevel: 0) }
        bad.append((0..<256).filter { out[$0 * 4] != Float($0 * 6 * 4) }.count)
      }
      print("coherence[\(coh)] \(name): wrong per run \(bad)")
    } catch { print("coherence[\(coh)] \(name): \(error)") }
  }
}
