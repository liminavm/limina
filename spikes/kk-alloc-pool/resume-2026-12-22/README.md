# Worker SIGSEGV restoring GL textures on resume (2026-12-22)

The same fault as the dogfood crashes, on another machine and at another moment: the first texture
uploads of a snapshot restore, seconds into the worker's life, instead of hours into a session.

```
AGX blitCDMTextureToTexture+1144  (KERN_INVALID_ADDRESS at 0xc1e9e463)
  ← AGX copyBufferToTexture ← mtl_copy_from_buffer_to_texture ← kk_CmdCopyBufferToImage2
  ← zink_copy_image_buffer ← _mesa_TexSubImage2D ← virglrs vrend_content_restore
```

- `limina-vmm-2026-12-22-114355.ips`: the crash report, machine identifiers removed.
- Host: M1 Max, macOS 27.0.1, AGXMetalG13X UUID `00B55E63-2C95-333C-A1FB-011998810142`.
  Host Mesa `16d422f93e7`, limina `f3b49212` with that Mesa and imago `b493b295`.
- **The pass-state canary was off**: this driver build is not in `limina_ctx_known`, so the
  `context:` counters read zero without having looked. The encoder guard was armed and silent
  (30 checks, 0 bad).
- Rate, measured 2026-12-22: 1 of 17 resumes in the run that hit it. Resuming one saved desktop
  session 40 times each on Mesa `d847212e97b` and on `544c0464829` crashed neither.
