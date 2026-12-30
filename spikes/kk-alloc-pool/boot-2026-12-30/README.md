# Worker SIGSEGV during a plain boot (2026-12-30)

The same fault as `resume-2026-12-22/`, frame for frame and offset for offset, with no snapshot
involved: a stock Fedora 45 guest was reaching its login screen, 17 s into the worker's life.

```
AGX blitCDMTextureToTexture+1144  (KERN_INVALID_ADDRESS at 0xb2296f40)
  ← AGX copyBufferToTexture+1328 ← mtl_copy_from_buffer_to_texture ← kk_CmdCopyBufferToImage2
  ← zink_copy_image_buffer ← _mesa_TexSubImage2D ← virglrs vrend transfer write (guest submit)
```

- `limina-vmm-2026-12-30-194849.ips`: the crash report, machine identifiers removed.
- Host: M1 Max, macOS 27.0.1, AGXMetalG13X UUID `00B55E63-2C95-333C-A1FB-011998810142`.
  Host Mesa `a3b19917907`, limina `f7f53172` (debug build), headless, 6 vCPUs, 8 GB. A second VM
  was running.
- **The pass-state canary was off**, as on every macOS 27.0.1 host: the driver build is not in
  `limina_ctx_known`. The encoder guard was armed and silent (7 checks, 0 bad).
- The next boot of a fresh copy of the same disk, with the same command, did not crash.
