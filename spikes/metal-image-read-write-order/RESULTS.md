# A texture write can overtake an earlier read of the same texel

`main.swift` draws a 16x16 target. Each fragment reads one texel of its own in a 1536x1
`rgba32Float` texture bound `access::read_write`, writes 33 to that texel, and returns what it read.
Every fragment should return the texel's first value.

    swiftc -O main.swift -o imgorder && ./imgorder

M1 Max, macOS 27.0.1, measured 2026-12-23, 20 runs each, wrong fragments of 256:

| in the shader | wrong |
|---|---|
| read, write | 142 |
| read, write, `fence()` | 160 to 162 |
| read, `fence()`, write | 0 |
| read, `atomic_thread_fence(mem_texture)`, write | 0 |
| read, write of a value that depends on the read | 0 |

`memory_coherence_device` on the texture changes nothing. Only the fence between the two orders
them, so KosmicKrisp emits one after every read of a read-write image (KK_WORKAROUND_21).
