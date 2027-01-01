# Graphics: render, present, and the tier ladder

**Scope.** Everything between a guest draw call and a pixel on the host window: the virtio-gpu
device, the three rendering tiers (software-2D / vrend GL / venus Vulkan), KosmicKrisp, blob
mapping, IOSurface scanout and present, the host GPU-memory budget, and the pitfalls that keep
catching people. Display *identity and geometry* — EDID, hotplug, display modes, runtime resize,
cutouts, fullscreen and input policy — are a different subsystem and live in
`docs/design/{stable-edid-hotplug,display-modes,runtime-display-resize,display-cutouts,fullscreen-pointer-grab}.md`.

**Provenance.** Every claim below was re-derived from booted VMs on 2026-08-16 rather than carried
forward from older notes; the measurements and the falsified claims they replaced are in
`spikes/graphics-doc-audit/RESULTS.md`. Four guests were involved, deliberately: enhanced and stock
F44 for the tiers, the **synoik** Vulkan-compositor image for the venus present path (a GNOME guest
composites on vrend and structurally cannot reach it), and an enhanced guest forced onto
software-2D for the floor differential. Where this document and an older one disagree, this one is
right — that is why the older ones were deleted.

---

## 1. The stack in one picture

```
guest app ──GL──► mesa virgl (gallium)  ─┐
guest app ──VK──► mesa venus (libvulkan_virtio) ─┐
                                                 │  virtio-gpu (one device, coexist)
                          ┌──────────────────────┴──────────────────────┐
                          ▼                                             ▼
                 virglrenderer / vrend                        virglrenderer / vkr (venus)
                 (host-side GL decode)                        (host-side Vulkan decode)
                          │                                             │
                          └──► zink ──────────► KosmicKrisp ◄───────────┘
                                                    │
                                                  Metal
                                                    │
                                      IOSurface ──► limina supervisor ──► CAMetalLayer
```

One host device serves both paths. `libvulkan_virtio.so` in the guest is venus; the guest's GL
goes out as a virgl command stream and is decoded host-side by vrend, which runs on zink over
KosmicKrisp. So **both** tiers ultimately land on KosmicKrisp → Metal; they differ in where the
API boundary is crossed.

**KosmicKrisp (KK)** is Mesa's Vulkan-on-Metal driver and the **sole** host Vulkan backend.
MoltenVK was retired as a venus backend on 2026-06-13 (it crashed the compositor); the archived
instrumentation lives in `spikes/archive/moltenvk/`. KK currently advertises **Vulkan 1.4** (since
the MTL4 rebase, 2026-08-05).

## 2. The host device: coexist by default

The worker builds one virtio-gpu device with `GPU_COEXIST_FLAGS`
(`crates/limina-vmm/src/krun/mod.rs`):

```
VIRGLRENDERER_VENUS | USE_EGL | USE_GLES | USE_SURFACELESS
                    | THREAD_SYNC | USE_ASYNC_FENCE_CB | RENDER_SERVER      = 0x35b
```

`NO_VIRGL` is **off** — that is what "coexist" means: venus and vrend are both live on the same
device, and the guest picks per-API. This is the default and there is no reason to leave it.
`--gpu-software-2d` clears the whole set (see §3.1); it is a probe mode, not an alternative.

The worker logs the resolved mode at `info` level and defaults to `warn`, so a normal boot prints
nothing. To see it:

```sh
RUST_LOG=limina_vmm=info …    # "virtio-gpu virgl_flags = 0x35b, software_2d = false (coexist = true)"
```

### Which renderer the worker runs

virglrs, the Rust rewrite, compiled into the worker: rutabaga depends on it as a crate
(`../../virglrenderer/virglrs`, a sibling checkout of this repo). There is no `libvirglrenderer` to
load, so there is nothing to point at the wrong one — the trap this section used to describe, where
Homebrew's venus-less build was picked up and `virgl_renderer_init` returned −1 into a silent
software-2D degrade, cannot arise.

The C renderer is still useful, but only as the reference the rewrite records goldens against, and
it lives inside virglrs — `third_party/virglrs/third_party/virglrenderer`, pinned by virglrs. limina
does not pin or vendor it. Nothing the worker runs comes out of `third_party/virgl-prefix`.

A worker log that still shows `degrading to software-2D` or `ComponentError(-1)` right after
`virgl_flags` is now a real renderer-init failure, not a link mistake: read the `[virglrs]` lines
above it.

## 3. The three tiers

### 3.1 Software-2D — the compatibility floor, and the GL-less-host path

`--gpu-software-2d` gives the guest a virtio-gpu with no 3D capability at all: no venus, no vrend,
no host GL, no KosmicKrisp. Everything renders on llvmpipe in the guest. This is the two-tier
guarantee's actual floor, and it is guarded:
`crates/limina-test/tests/boot.rs::fedora_stock_image_software_2d_floor_renders_desktop` boots a
**stock** Fedora guest on this device and asserts a usable GNOME desktop paints. It is also what
the capture oracle (`--display-capture`), the EFI image-prep script, and ISO/GRUB boot work all run
on, since none of them can assume a working host GL.

**Whether an enhanced guest comes up on it is unmeasured with the vendor drivers, and it is not a
supported configuration (user's call).** The enhanced tier exists to use the 3D device; the floor
that must work on a GL-less host is the **stock** tier, and it does. If an enhanced guest fails
here with mutter's `Failed to setup: No GPUs found`, suspect a vendor driver claiming a device it
cannot serve: `guest/gpu-drivers/install.sh --uninstall` returns the guest to the distro's drivers
and is the differential.

Software-2D is never the right answer to "venus is misbehaving", and it is not removable — the
compatibility floor is tested through it.

### 3.2 vrend — accelerated GL, on any guest, with nothing installed

A bone-stock Fedora 44 guest (stock 4 KiB kernel, stock mesa, no limina components, no limina
environment) gets hardware-accelerated GL out of the box:

```
OpenGL renderer string: virgl (zink Vulkan 1.4(Apple M1 Max (MESA_KOSMICKRISP)))
```

This is the compatibility floor doing its job, and it is why **GL rides vrend on both tiers**. The
enhanced session runs the same path — guest-side zink-on-venus for GL was dropped as a supported
configuration on 2026-08-04. `gnome-shell` in an enhanced guest maps `libgallium-*.so` and no venus
ICD at all.

vrend also owns the scanout (§4), so zero-copy present is a host-side property available to *both*
tiers, not an enhanced-tier feature.

#### An imported dmabuf: how a software-decoded video frame reaches the GPU

A frame that a CPU decoder produced lives in guest memory, and GStreamer's `glupload` hands it to
GL by wrapping the memfd with `/dev/udmabuf` and PRIME-importing it into virtio-gpu. On a 16 KiB
guest that is the *default* uploader, so it is the path every software-decoded video takes;
a 4 KiB guest picks a different uploader, which is why the page size looks like the trigger.

Two things have to happen for the host to be able to sample it:

1. **The guest must say what the bytes are.** The import registers the pages as a
   `VIRTGPU_BLOB_MEM_GUEST` blob, but pages alone are not an image — format, size, stride and
   plane offsets travel separately, in `VIRGL_CCMD_PIPE_RESOURCE_SET_TYPE`. Mesa emits that only
   when `RESOURCE_INFO` reports a nonzero `blob_mem`, and only for plane 0.
2. **The host must be able to read them.** On Linux vrend imports the dmabuf and the texture
   aliases the guest pages. **macOS has no dmabuf**: `fd_type` can never be `DMABUF` here, so vrend
   copies instead — it keeps the iovecs and the plane layout and re-reads them before every command
   batch that samples the texture. Planar YUV is converted to RGBA on the way in (BT.601 limited
   range, the EGL default), and NV12/NV21/IYUV/YV12 are advertised **sampler-only** so the guest
   stops taking gallium's per-plane "lowered" path — which virgl cannot express, because a sampler
   view carries only a format and I420's two chroma planes are identical in format and size.

An untyped resource is not in the render context's resource hash, so `CREATE_SAMPLER_VIEW` on it is
rejected as an illegal resource — and `vrend_report_context_error` poisons the context
*permanently*. That is why the symptom is not a wrong-looking video but a player whose window never
paints at all: its GL context dies at the first frame. If you see `Illegal resource` followed by
`failed to dispatch CREATE_OBJECT`, look for a missing SET_TYPE, not for a rendering bug.


#### Multisampling is switched off, deliberately

vrend advertises `max_samples = 1`. A guest cannot ask for multisampling it has not been told
exists, so a WebGL context requesting `{antialias:true}` — the default for a bare
`getContext('webgl')` — comes back reporting `antialias:false` and renders aliased. Every browser
handles that; it is the specification's own degradation path.

This is a mitigation, not a design choice. Multisampled rendering on this tier loses the host
Vulkan device within a couple of frames and kills the VM, on ordinary web pages; the same page
without antialiasing runs indefinitely. The root cause is open —
`spikes/webgl-msaa/RESULTS.md` has the investigation, including what it has ruled out.

The ceiling is `VREND_MAX_SAMPLES`, set to 1 by the worker unless the environment already names a
value, so `VREND_MAX_SAMPLES=4` restores multisampling for a test. The cost is antialiasing for
every guest GL application, not only the ones that would have crashed.

### 3.3 venus — Vulkan, and the one thing that needs the enhanced guest

venus is the Vulkan side only. In an enhanced guest without the Metal transport, our venus is the
device (its driverInfo carries `(limina)`; the distro's venus is hidden behind it):

```
$ vulkaninfo --summary
GPU0: Virtio-GPU Venus (Apple M1 Max),  driverName = venus
```

**venus needs the VM's stage-2 granule to be no coarser than the guest's page size.** Every
guest-physical address, size and offset handed to `hv_vm_map` must be a multiple of that granule,
and a guest packs host-visible blobs back to back in one arena — so a 4 KiB guest's second blob
starts 4 KiB in, and a 16 KiB granule cannot name that address:

```
hv_vm_map failed: ret=0xfae94003 … guest=0x280021000 size=0x100000
                  (granule=0x4000 host%g=0 guest%g=4096 size%g=0)
ResourceMapBlob -> ErrUnspec
```

macOS pins the granule to the host page size — 16 KiB on Apple silicon — **unless asked otherwise**.
`hv_vm_config_set_ipa_granule` (macOS 26+) asks otherwise, and limina creates every VM at 4 KiB by
default (`[hardware] ipa_granule`, *Memory pages* in the Settings window). That is the whole of the
fix: measured on a stock Fedora 44 guest — stock kernel, stock Mesa, no limina components — venus
enumerates and `vkcube` runs (`spikes/hv-ipa-granule/RESULTS.md`).

So **there is no page-size tier boundary in the graphics stack any more.** 16 KiB pages remain the
enhanced tier because they are faster — the finer granule costs 4-8% on guest CPU-bound work and
nothing where the work is GPU-bound (`perf/2026-08-27-ipa-granule.md`) — and a guest whose owner
sets `ipa_granule = "16k"` gets that back. It is a speed setting now, not an entry fee.

Everything that was built to manufacture an aligned lattice from the guest side — Mesa rounding
blob sizes, the `guest/virtio-gpu-dkms` node-alignment module, the negotiated
`VIRTGPU_PARAM_BLOB_ALIGNMENT` chain — is retired unbuilt or reverted; `docs/design/16k-page-requirement.md`
keeps the analysis. Two host-side pieces survive them, both in virglrenderer: host-visible
allocations are padded to 64 KiB (a guest `PAGE_ALIGN`s its blobs, so an allocation must be at
least one guest page — removing this segfaults `vkcube` on a stock guest), and a blob larger than
its allocation is refused rather than published.

#### Open: stock-tier Vulkan is dead, not degraded

A latent violation of the two-tier guarantee: whenever venus fails, its failure does not degrade —
it takes the whole Vulkan loader down with it, so a guest that should have fallen back to llvmpipe
is left with no Vulkan at all. The granule fix removed the failure that used to trigger this on
every stock guest, which demotes it from a live defect to a trap waiting for the next venus
failure — the amplifier itself is untouched:

```
$ vulkaninfo
vkCreateInstance failed with ERROR_OUT_OF_HOST_MEMORY
```

Isolating the ICDs proves the loader is the amplifier: `VK_DRIVER_FILES=…/lvp_icd…` alone
enumerates llvmpipe perfectly; `…/virtio_icd…` alone produces the OOM.

The fix exists — "venus: degrade to the stub instance when ring setup fails post-connect", row 0003
of `docs/upstreaming/ledger/kosmickrisp-guest.md` — but it is in **our vendor drivers**, which by
definition a stock guest does not have. Closing it means getting that patch upstream so every
future distro mesa carries it; it is item 1 of the shopping list in
`docs/design/16k-page-requirement.md`.

### 3.4 Detecting tiers: additively, never as one switch

A guest may have some, all, or none of the enhanced pieces, and partial states are normal (a guest
mid-upgrade, or one that installed only part). Light up each feature when *its own* prerequisite is
present — the vendor drivers for our venus and virgl fixes, the agent for its own features — rather than
gating everything on a monolithic "enhanced" flag.

## 4. Scanout and present: IOSurface is the macOS dmabuf

There is no dma-buf on macOS. The equivalent currency is an **IOSurface**, and the whole present
path is built on it.

**vrend renders directly into the display IOSurface.** The scanout surface is wrapped as an
`EGL_IOSURFACE_LIMINA` EGLImage, so vrend's framebuffer *is* the surface — no readback, no blit.
The worker says so on every boot, on both tiers:

```
iosurface scanout: 2560x1440 PIPE_FORMAT_B8G8R8X8_UNORM EGL-backed (IOSurface id N),
                   renders land in the surface directly
```

**venus presents via `SET_SCANOUT_BLOB` + `present_surface`**, importing the guest's image as an
`MTLTexture` over the IOSurface rather than copying it.

**Worker → supervisor** hands every surface over by Mach port, not as a global IOSurface id:
the software-2D ring through `limina-display`, and the renderer's own surfaces (venus and vrend
scanouts, decode targets) through the publisher the worker installs in virglrs
(`crates/limina-vmm/src/surface_publisher.rs`). A surface is global only when there is no receiver
to hand it to (a headless boot), or with `LIMINA_GLOBAL_SCANOUT=1`, which makes it global *as well*
so the cross-process pixel oracle can find it; do not rely on that in normal operation.

Any older statement that present is "a full-frame CPU readback per flush", that `SET_SCANOUT_BLOB`
panics, or that "there is no zero-copy scanout of a GPU texture" describes the pre-KosmicKrisp
stack and is wrong.

**The guarantee a guest may build on: presenting a surface id keeps it resolvable, and a dropped id
self-heals.** The supervisor holds Mach-published surfaces in a bounded, evicting store
(`SurfaceStore`, `crates/limina/src/window/present.rs`), and a non-global surface it drops cannot be
recovered from that side — `IOSurfaceLookup` fails by design, and only the worker can mint a port
for one. Two things make that safe: an id the guest is currently presenting is **never evicted**,
and a failed resolve asks the worker to re-publish (`resurface <id>` → the registry every publish
populates), which costs one frame. virglrs keeps that registry for its own surfaces
(`metal::republish`), and libkrun asks it before the display backend. A guest therefore does **not** need to re-create swapchain
buffers on a transition to keep its scanout alive; a compositor that does so is working around a
bug that no longer exists. The cap is a memory bound on client transients, not a budget guests
share. History: `spikes/scanout-blob-freeze/RESULTS.md`.

**Zero-copy is safe only while the guest is held off the surface on glass.** A present hands the
window server a surface the guest still owns. A guest whose scanout flush carries a fence is held
on it until the frame has left glass (`GuestFlushHold` in libkrun's `virtio_gpu.rs`). The guest
kernel attaches that fence only for a dumb or imported guest-blob primary plane
(`virtgpu_prepare_fb`, `third_party/linux/drivers/gpu/drm/virtio/virtgpu_plane.c:369`, unchanged
from upstream), so a GNOME desktop scanning out through vrend is **not held on either tier**: its
compositor draws later frames into a buffer the window server is still compositing, and older
frames flash back on screen (measured 2026-09-12: about 60% of frames changed while on glass under a
heavy WebGL load). On the Metal transport, limina's DKMS module fences every primary-plane flush
(the host offers the extension, so it holds them), and a transport surface's present is parked with
nothing to wait for: the guest waited for its rendering before it flushed, and the renderer can
neither fence nor copy it. The hold is what keeps that compositor off buffers on glass
(`metal_fence_present`). The worker reports each scanout's state as it changes (`held <scanout> <0|1>`,
from libkrun's optional `scanout_held` display call), and the supervisor shows a slot that is not
held through a private copy: a Metal blit into a 3-deep ring (`crates/limina/src/window/copy.rs`),
about 1.2 ms of GPU time per frame (M1 Max, measured 2026-09-12). The main thread never waits for
it: the blit's completion wakes the main queue and the next apply puts the copy up, one blit in
flight and the newest frame waiting behind it (waiting on the main thread instead stuttered the
pointer). A held slot stays zero-copy. `LIMINA_PRESENT_COPY=1` forces the copy; `LIMINA_PRESENT_MUTATION_TRACE=1` fingerprints
each zero-copy surface as it goes up and again as it is replaced, and logs the ones that changed in
between — the direct test for this race.

**An unfenced venus scanout is copied by the renderer, in order.** The supervisor's copy reads the
guest's surface whenever its blit runs, which under load is after the guest has drawn its next
frame into it (synoik showed this as translucent surfaces dropping out for a frame). So for venus
the copy is taken by virglrs on the rendering context's queue, behind the frame's work and ahead
of what the guest submits after it (`venus/present_copy.rs`, `Renderer::resource_present_copy`),
and libkrun presents that copy and reports the scanout held (`ScanoutCopies`); the worker logs
`presents copies taken on the guest's own queue`. The ordering against later submits rests on
KosmicKrisp ending every encoder with an all-stages queue barrier, and it covers one queue only:
a context with several falls back to the supervisor's copy. It cannot order the copy ahead of
guest work the ring thread already submitted when the flush is handled late -- the flush and the
ring arrive on different host threads -- and only a guest flush fence closes that. The copies
land in a few surfaces kept **per scanout**, each owning its Vulkan import: one ring per context
made a two-monitor desktop mint a surface per present and leak them all. Every mint is logged
(`present copy: scanout N: minted surface`), so a log that keeps printing it is a ring not reusing
its surfaces. Guard: `scanout_copy_shows_presented_frame`, whose ignored twin documents the open
case and whose two-output test bounds the surfaces.

**An announcement is geometry, never a frame.** Whenever the worker gives a scanout a fresh ring —
first boot, a modeset, a newly connected display, a guest re-enabling a display it had blanked (a
stock GNOME screen wake) — it sends `surface` naming the ring's first buffer. Nothing has drawn into
that buffer: the software-2D path writes the *next* ring buffer on every flip, and a venus or vrend
guest presents its own resources. So the supervisor takes only the size from it (`deliver_line`,
`crates/limina/src/window/present.rs`), and the window keeps what is on glass until the guest's
first `frame` into the new scanout. A woken display shows its last frame until the wake's first
flip; the main window's modeset resize lands together with the new mode's first frame (a
secondary refits at the announcement and shows its old frame in the new fit until then); a window
with no frame yet — first boot, a freshly connected display — stays on its black background. A
modeset's old frame is held rather than replaced by nothing because the gap is one guest frame
and a black flash is the worse picture. The hold takes no buffer from the guest: the frame on
glass was acknowledged when it went up, and the first new flip's shown-ack waits for it to leave
window-server use like any replaced frame, bounded, with libkrun's 150 ms fallback behind it. The
suspend splash (`last_shown`) stays the last flip for the same reason.

### More than one display

The guest may have several connectors, so every line of the worker→supervisor present protocol
names the **pool slot** it belongs to: `surface <id0> <id1> <w> <h> [<scanout>]`,
`frame <id> [<scanout> [<resource>]]`, and `scanoutgone <scanout>` when a connector goes away. The
field is optional on read and absent means slot 0, so an *old* trace still parses; the worker always
writes it, so a new single-display trace carries a trailing `0` on every line. A `frame` line's
`<resource>` is the guest's virtio-gpu resource id whose flush the frame is, which libkrun names to
the display backend right before each present of a guest flush (`frame_resource`); it is absent on a
present of anything else (a restore's saved pixels) and from an older worker, and an older
supervisor ignores it.

Two structural facts follow from virtio-gpu itself and shape everything above:

- **`num_scanouts` is device-config state read once at probe**, so a display cannot be added to a
  running device. Every display a VM may ever show exists from boot as a **disconnected** scanout
  (`--display-pool`, `LIMINA_DISPLAY_POOL`), and "adding a display" is connecting one of those.
- **Connector status is one bool** (`DisplayControl { connected }`), and the EDID *is* the mode
  list. So identity, mode and presence are all pushes on a slot that already exists.

The device and both compositors were never the constraint here: an idle pool is inert, and a spare
slot connects at runtime into a real second monitor — **on the stock tier too**, with Fedora's own
kernel and no limina components. Multi-display needs no agent, no custom kernel and no venus.
Measurements: `spikes/scanout-pool/RESULTS.md`.

#### A panel owns a slot, and the pool is arranged in two phases

**The slot index IS the connector name.** The guest driver creates its outputs in index order at
probe (`third_party/linux/drivers/gpu/drm/virtio/virtgpu_display.c:284`), so scanout *i* is
`Virtual-(i+1)` for the life of the boot. mutter identifies a monitor by connector **and**
vendor/product/serial together (`meta_monitor_spec_equals`,
`third_party/mutter/src/backends/meta-monitor.c:141`), so the same panel arriving on a different
slot is a *different* monitor with its own saved arrangement — exactly as moving a real display
from DP-1 to DP-2 would be. Slots are therefore assigned per host panel, first-come lowest-free,
and persisted per VM (`display_slots` in the VM state), so the guest sees the same monitors on the
same connectors every run. The primary window follows its panel's slot; every other connected slot
gets its own window, slot 0 included — no index is permanently special.

That collides with the firmware, which can only paint head 0: Cardea's virtio-gpu driver uses scanout 0 only
(`third_party/cardea/firmware/src/virtio/gpu.rs:7-11`). So the pool is arranged in two phases, and the
boundary is **observed, not declared**: firmware never issues `VIRTIO_GPU_CMD_GET_EDID`, and every
Linux connector probe does, so the first one is an unambiguous "the OS driver has the GPU". The
device reports it to the display backend (`DisplayContext::guest_driver_ready`) and the supervisor
sees a `guestdriver` line. Before it, slot 0 is the only connector touched; after it, the whole
pool is arrangeable. This needs nothing from the guest — no agent, no custom kernel — so it holds
on the stock tier by construction. A guest reboot returns to the firmware phase (libkrun is
single-shot: the worker is torn down and the fresh one starts in firmware); an in-process resume
does not, because the restored guest's driver is already up.

**Who picks a connector's resolution.** The display mode (`host` / `dynamic` / a fixed size) is
the *window's* policy and reaches only the connector the window is on: `host` drives the guest to
that panel, `dynamic` and fixed push the window's own content size instead. Every other connector
is driven to its panel's full size regardless of mode — its window fills that panel and cannot be
resized, so nothing else would ever set it, and a sizeless connect leaves the guest advertising a
stale preferred mode with a physical size derived from it. The rule lives in
`hostdisplay::drives_size`.

**Per-monitor configuration survives the cycle**, which is what the per-panel slot assignment
exists to buy. Measured on the two-panel rig, dynamic mode: an arrangement set while fullscreen
across both panels comes back on the next fullscreen *and* across a full VM restart, mutter
matching its saved `monitors.xml` entry on connector plus the panel's real vendor/product/serial.

**Switching a display off.** A slot carries the user's standing intent (`enabled`) as well as the
guest's current state (`connected`), and the planner ANDs them — so the Displays menu's rows are
the same connector cycle as an unplug, planned in the same place. Intent is keyed on the **panel**
and persisted as `display_disabled`, because it has to outlive the assignment: an unplugged panel
has no slot to carry the decision. The menu lists every attached panel rather than every assigned
slot (a panel earns a connector only when something wants to show it). Any row can be switched
off, the window's own included; only the last display still on is checked and dead, until another
is switched on. Switching off the window's panel is intent only while windowed (the window keeps
showing it, `DisplayTable::wanted`). Fullscreen across displays moves the window to an enabled
panel instead (`DisplayTable::relocation_target`, `displays::Relocation`): leave fullscreen, wait
for AppKit's `windowDidExitFullScreen:` (the style bit flips at the start of the animation), move,
re-enter. The presentation and the secondaries' covers are held through the interlude, so only the
switched-off panel cycles.

**A window's lifetime is the TABLE's decision, never `scanoutgone`'s.** A guest disables a scanout
and reconfigures it for every ordinary modeset — simpledrm → plymouth → gdm on the way up, and
again at every session handover — and the host sees the identical `scanoutgone` either way, so the
message cannot tell "between modes" from "gone". A slot with no geometry therefore keeps its
window: it holds its panel, its style and its fullscreen. Only the slot table takes a window down
(`windows::slot_fate`, unit-tested). Closing on the dark slot instead cost a fullscreen secondary
its Space at every logout, and the re-entry meant to give it back is a `toggleFullScreen` that
does not always land.

**A dark slot shows the primary's picture, or keeps its own** (`windows::DarkSlot`, unit-tested).
The table opens a window for each panel it gives a slot, whether or not the guest drives that slot.
While the guest leaves it alone the window mirrors the primary's current frame, letterboxed, with no
ack (`SecondaryWindow::mirror`): the firmware and the early boot drive only the first display, and
the slot's own last frame would be whatever the previous boot left there, a splash's spinner
mid-turn. A guest going to sleep turns every display off too, and there each window keeps its own
frame, through the suspend, the parked window and the resume, until its slot is driven again. What
tells the two apart is that the primary is dark as well, or that a suspend is under way; a slot the
guest comes back without is mirrored after `DarkSlot::WAKE`. The slot's first present replaces
either picture.

Not done yet:

- **The cursor.** The guest's cursor commands name a scanout
  (`virtio_gpu_cursor_pos.scanout_id`) but libkrun's display C ABI drops it, so the sprite rides
  the primary window; plumbing it is a fork ABI change.
- **Keyboard reaches the guest through the primary window only.** A secondary is never made key
  — one that took key focus would swallow every keystroke while still showing pixels — so the
  keyboard has one owner. The *pointer* is per-display: each window resolves to the slot it shows
  and maps into that display's share of the absolute range through the guest's own layout
  report (`window/arrangement.rs`).
- **A covered panel outranks everything on it.** The cover window is borderless above
  `NSMainMenuWindowLevel`, so while the VM is fullscreen that panel's menu bar and Dock are
  unreachable and there is no reveal gesture for them — the primary's chrome ask serves the
  primary's panel only. macOS's own fullscreen at least reveals the menu bar on a top-edge push;
  this does not.
- **The guest's arrangement is known only when the guest reports it.** `limina-agent-session`
  reports the compositor's own logical rects (enhanced tier) and the pointer maps through them:
  measured 2026-08-18 with a BenQ at guest scale 1.25 beside a built-in at 2.0, a full sweep of
  each window covered its own display edge to edge (0..2047 of 2048, and 4..1512 of 1512) with
  no overshoot. A stock guest reports nothing and the host does not guess: each window maps onto
  the whole range, exact for one display and the documented stock floor for two
  (`docs/input-and-windows.md` §3).
- **User-defined virtual displays.** `SlotSource::Virtual` is a placeholder: the slot model
  accepts one, but nothing constructs it and it carries no `EdidSpec` yet, so there is no
  "Add virtual display…" row.
- ~~A VM resumed into a fresh supervisor process is held to one connector~~ — fixed: the
  restore path queues an empty display update after the GIC restore, whose config-change makes
  the restored guest re-read every EDID and re-fire the firmware→OS handover
  (`limina-vmm/src/krun/mod.rs`; regression-covered in `vrend_session_restore`).

### Format modifiers

KK implements `VK_EXT_image_drm_format_modifier` for real, LINEAR-only, over the
IOSurface-shareable colour formats, with truthful subresource layouts; vkr passes modifier creates
through verbatim, and upstream venus's own passthrough gate does the rest. That is what let the
guest-side modifier fiction (mesa 0010, both halves) be **retired whole** on 2026-08-04 — the
renderer now negotiates honestly instead of the guest driver being patched to compensate. The
`vk_image.h` `drm_format_mod` guard carries `DETECT_OS_APPLE` on the `limina-kk` branch.

Guest-side, the enhanced kernel advertises **no** format modifiers on the KMS side
(`DRM_CAP_ADDFB2_MODIFIERS = 0`, primary plane `XR24` only, cursor `AR24`) — that is deliberate,
post-r9, and unrelated to the Vulkan extension above.

## 4.5 Hardware video decode: VA-API over virgl, VideoToolbox on the host

A **stock** Fedora guest hardware-decodes VP9 with nothing of ours installed. The guest half
already ships: `mesa-dri-drivers` contains `/usr/lib64/dri/virtio_gpu_drv_video.so` (mesa
builds it from `src/gallium/targets/va` whenever `virgl` is in `gallium-drivers`), and libva
selects a driver by DRM driver name — `virtio_gpu`. It talks VA-API over the **virgl command
stream** (`VIRGL_CCMD_*_VIDEO`), so video rides vrend and is independent of which tier the
guest's 3D is on.

The host half is ours: upstream virglrenderer implements its codec backend only against libva;
virglrs serves the same `VIRGL_CCMD_*_VIDEO` commands against VideoToolbox
(`third_party/virglrs/src/videotoolbox.rs` + `src/vrend/video/`). Enabled by
`VIRGLRENDERER_USE_VIDEO` in the worker's virgl flags.

**Nothing gates it.** Caps are negotiated: a Mac with no silicon for a codec advertises none,
the guest's `virgl_get_video_param()` finds no matching entry, and the application falls back
to software. The driver still loads and initialises either way.

### What a stock guest can actually get

Two independent gates, and only their intersection is reachable:

- **Guest.** Fedora builds mesa with the default `-Dvideo-codecs=all_free`, enforced in the VA
  *frontend* (`src/gallium/auxiliary/vl/vl_codec.c`) and therefore driver-independent: AV1,
  VP9, MPEG-2, JPEG. H.264 and HEVC are absent whatever the host offers. RPM Fusion's
  `mesa-va-drivers-freeworld` restores them; so does limina's vendor VA driver
  (`scripts/build-gpu-drivers.sh` enables `h264dec,h265dec`), which libva loads ahead of the
  distro's through `LIBVA_DRIVERS_PATH` — for VA clients only: GLX/X11 clients under Xwayland and
  Flatpaks stay on the distro's Mesa.
- **Host.** VideoToolbox on Apple silicon has no MPEG-2 path at all, and AV1 *hardware*
  decode needs an M3 or later. Measured matrix: `spikes/videotoolbox-caps/RESULTS.md`.
- **Host, software.** dav1d, linked into the worker: a host with no AV1 silicon decodes AV1
  with it, and so does an M3+ host, where it can take over, for the super-resolution frames
  VideoToolbox decodes correctly and then hands back wrong (`docs/design/av1-decode.md`,
  `docs/radar/videotoolbox-av1-superres.md`).

So VP9 (and MJPEG) everywhere, and AV1 everywhere too: on VideoToolbox from M3 on, on the
host's dav1d below that. **Implemented today: VP9 profile 0, AV1 main, H.264 (Baseline/Main/High) and
HEVC Main** — the last two through the vendor VA driver or freeworld only, since the guest's
`all_free` gate keeps them out of a stock driver whatever the host offers
(`docs/design/h264-hevc-decode.md`).

### Traps this path is shaped around

- **The profile enum travels raw.** `virgl_video_caps.profile` and every picture descriptor
  carry the numeric value of mesa's `pipe_video_profile`, and virglrenderer's vendored copy of
  that header must match the guest's. It had drifted, putting VP9_PROFILE0 on mesa's
  JPEG_BASELINE — a host advertising VP9 made the guest publish a `vajpegdec`. Nothing fails
  to build when this goes stale.
- **VideoToolbox's decode callback is ordered-synchronous but on its own thread**, which holds
  no EGL context. GL issued from it is dropped silently and the guest reads a cleared surface.
  Park the picture; deliver it after `DecodeFrame` returns.
- **Decode into the layout the guest allocated.** ffmpeg's VA-API path allocates I420 (three
  planes) decode targets while asking for NV12 elsewhere; VideoToolbox produces either, so ask
  it for the target's own layout instead of converting.
- **Post-processing is a second, separate draw, and it is not covered by testing the decode.**
  Asking libva for the surface's own format is a plain readback; asking for any *other* format,
  or any `scale_vaapi`, routes the frame through mesa's `vl_compositor` on the host. That draw
  failed for reasons entirely unrelated to video, so a perfect decode still reached the guest
  black — which reads as a broken decoder and is why hardware VP9 looked like it was falling
  back to software. Two faults, each on its own sufficient to blacken it, **neither visible
  while the other stands** (fix one alone and the draw is still black, so each looked exonerated
  when tested singly):
  - `vl_compositor` declares a one-dimensional `DCL CONST[0..n]`, which vrend translates to a
    plain `uniform uvec4` array, then supplies the data via `SET_UNIFORM_BUFFER`, which vrend
    only ever binds as a GL uniform block. The two constant-delivery paths do not meet, nothing
    rejects the combination, and the shader's colour-space matrix read as all zeroes.
  - It samples `2D_ARRAY` while `vl_video_buffer` allocates plain 2D planes. Native drivers
    build the descriptor from the view and take only the coordinate count from the shader;
    GLSL cannot, and an incomplete sampler returns `(0,0,0,1)`.

  Both are fixed host-side, so this needs nothing installed in the guest.

  **Bridge the constants from the resource's iov, never by mapping the GL buffer.** The first
  version mapped it on the draw path. It produced correct pixels and was still wrong: a map is
  a synchronisation point, and a render thread parked in one does not answer the quiesce that
  suspend waits for, so the whole suspend bracket hangs — long after the frame it belonged to
  rendered perfectly. Right pixels are not evidence that a draw-path change is safe; the cost
  showed up in a different subsystem entirely, with every frame around it looking flawless. Exonerated on the way,
  each with the lever confirmed live: KosmicKrisp index promotion, zink triangle-fan lowering,
  GL errors and shader compile failures.

- **An RGB → YUV post-processing conversion still comes out with permuted colours**, and that
  one is guest-side: the traced matrix is a textbook BT.709 **YUV→RGB** matrix, and applying it
  by hand to RGB inputs reproduces every measured output exactly (black → `Y=0 U=77 V=0`,
  white → `255/184/255`, red → `48/255/7`). mesa binds the wrong-direction matrix for the
  encode-side pass. Geometry is exact; only the colours are wrong. Nothing we decode uses this
  direction.

- **A separate, real gap, not to be confused with either:** mesa's guest `virgl_video.c` never
  calls `virgl_resource_dirty()` on a decode target, unlike every other host-writes-here path in
  that driver. Still present in mesa main (checked 2026-08-30) and worth upstreaming, but
  patching it changes nothing observable — measured both ways against an unpatched control.
- **The host must never write into guest backing at `ATTACH_BACKING` unless it is restoring content
  the guest cannot have.** The guest kernel queues `RESOURCE_CREATE` + `ATTACH_BACKING` and returns
  the handle to userspace without waiting, so the guest may already be writing through its mapping
  while the host processes the attach. vrend's `PIPE_BIND_CUSTOM` resources (the bitstream buffers)
  carry a zero-filled host shadow, and upstream's attach copies that shadow out unconditionally —
  which erased about one keyframe in a hundred under the copy that had just filled it (whole buffer or
  from an arbitrary offset, then `-12909`). Our fork writes the shadow back only once it holds content
  the backing lacks (`ptr_valid`: set by a detach or by a transfer into an unattached resource). The
  hypervisor-side dead end, and a probe-only hazard found on the way, are in
  `spikes/hv-stage2-write-loss/RESULTS.md`.
- **The GPU error counters are blind to video.** `[GPUTRACE] errs`/`unknown_res` count what the
  submit returns, and the video command handlers return 0 whatever the codec/buffer lookup finds.
  A guest decoding into a codec the host lost (the snapshot-restore case before virglrenderer
  `2c5f6e9c`) shows zero errors and stale or green frames; the witness is the backend's own
  "decoding into nothing" log line. Never exclude a video theory on the counters.

Verification: `cargo nextest run -p limina-test -E 'test(stock_guest_hardware_decodes_vp9)'`.
VP9 is a normatively exact codec, so the test asserts the hardware decode is **byte-identical**
to a software one, plus that the frame is not uniform. It also drives the post-processing draw
twice over — a non-native download, and a scaled BGRA image with no codec in it at all. That
second one has to *scale*: a same-format, same-size `scale_vaapi` is serviced as a blit, never
reaches the compositor, and passes on a host where every real VPP draw renders black.

### AV1: what it cost

Implemented; `docs/design/av1-decode.md` is the plan of record. AV1 is the only *other* codec a
stock guest can ask for — the `all_free` gate above keeps H.264 and HEVC out of the guest driver
regardless of the host — and the host half was measured first
(`spikes/av1-vt-probe/`, M3-or-later only: no on M1 Max, yes on M4 Pro). VideoToolbox imposes no obstacle: it owns its DPB as it does for VP9, accepts a
repeated sequence header per temporal unit, and returns a picture for every frame including
the no-show ones — **but only when each frame is wrapped in its own temporal delimiter**. In
a stream's natural framing one picture comes back for a no-show/display pair, so a run that
silently drops a third of the frames reads as a clean 1:1 pass; count in the right unit.

The whole cost was the frame header. virgl hands over tile entries plus a fully
parsed `virgl_av1_picture_desc`, while VideoToolbox wants real OBUs, so the backend must
re-serialize a conformant `OBU_FRAME_HEADER` — plus a sequence header for the `av1C` box,
unlike VP9's six-scalar `vpcC`. There is no prior art: ffmpeg's own VideoToolbox AV1 hwaccel
(`libavcodec/videotoolbox_av1.c`) still holds the original packet and forwards untouched
OBUs. ffmpeg's `cbs_av1` is the one bidirectional writer, and being bidirectional buys the
oracle as much as the bit-packing — a synthesized header can be diffed field-by-field against
one parsed from a real stream, as a unit test with no VM and no GPU. The irreducible part is
a shadow DPB: `primary_ref_frame` inheritance and `global_motion_params()`'s subexp deltas
mean header synthesis needs per-slot state that VP9 let us skip entirely.

One decision to make deliberately rather than discover: **VideoToolbox applies film grain and
returns no grain-free picture** (measured bit-identical to dav1d with grain on). The protocol
carries both `target` and `film_grain_target` and expects a grain-free reference alongside.
Harmless — VT owns the DPB, so decode correctness never needs one — but the backend must fill
the grain-applied picture into whichever surface the guest *displays*, which is not
necessarily `target`. Real AV1 web content leans on grain, so getting this backwards would
present as a corruption bug.

## 4.6 Hardware video encode: the same protocol, an encoder in its own process

`display.video_encode` in a VM's `vm.toml` (off by default; `--video-encode` on a flat run) offers
its guest H.264 encoding, by the Mac's own encoder (`crates/limina-encoder/src/videotoolbox.rs`).
**One set of properties is used, and none is added in passing**: a VideoToolbox session with
`VariableBitRate` and `VBVMaxBitRate` hung the encoder hardware and then the whole Mac. Measured
2026-12-31 on an M1 Max, macOS 27.0.1, with the set that is used: three profiles, 16x16 to
3840x2160, 100 kbit/s to 100 Mbit/s, rates and key frames changed mid-stream, and twelve sessions in
a row, all decoded right; 1080p held 60 frames a second for two minutes, at 9 ms a frame, 2160p took
18 ms a frame over its 60, and a session's first frame 40 to 80 ms. `RealTime` is off: with it a
1080p frame took 25 ms from about the 180th on, since the encoder then counts on being given the
next frame before it is done with the last. From a guest with our drivers (same day, ffmpeg's
`h264_vaapi`): 1080p at 113 frames a second and 2160p at 53, GNOME's screen recorder, and an encode
suspended half way that went on after the resume with every frame there. `crates/limina-encoder/tests/real.rs` repeats it, and runs only where
`LIMINA_REAL_ENCODER` says so, since it may take the Mac down.

`LIMINA_VIDEO_ENCODE_FAKE=<succeed|fail|overflow|crash|hang>[:<first frame>]` puts a fake in the
encoder's place, for the tests; `slow:<seconds>` is one whose process takes that long to come up,
and `none` is a Mac without an encoder. **A test that turns encoding on sets it**: unset, the guest
gets the hardware.

- **virglrs is the mechanism** (`src/vrend/video/encoder.rs`): it checks `ENCODE_BITSTREAM`, copies
  the picture on the GPU, holds the fence, and writes the coded bytes and the feedback into the
  guest's pages. A frame that is not encoded fails by its feedback; it never holds the desktop.
- **`limina-encoder` is the policy, and the only process that touches an encoder.** The worker starts
  it as it makes the guest the offer, through launchd, so that stopping the VM does not end it. A VM
  with the setting off has no such process, and an idle one costs 2 MB. Frames wait 2 s for it to
  come up, counted once from its start, and fail at once after that until it is there. The protocol
  carries a size, a rate and a key-frame wish and has no field for a setting of the encoder's; the
  settings are a closed list (`policy.rs`), and sizes, rates and session starts are held to limits.
- **One session for the whole Mac**, by a lock the process holds (`lock.rs`).
- **A hung session is never closed.** Anything asked of the encoder has 3 s. Past that the process
  parks: it fails what is asked, keeps the session and the lock, and ignores its worker's end and
  every signal but `SIGKILL`. **Do not kill a parked `limina-encoder`**: that closes the session,
  which is what comes before a panic. Restart the Mac. The lock file says which process it is.
- **One restart per VM run**, and only after the process ended by itself with nothing overdue.
- **A suspended guest keeps the offer it had.** With the setting off by the resume, or no encoder
  there any more, the offer stands and every frame fails. The resume record goes by what the worker
  offered (`video offered` on the state link), not by the setting.

In the guest it is VA-API, from limina's vendor drivers only: `VIDEO_ENCODE_H264` is a bit of
virglrs's own, and a distro's Mesa does not read it. virgl then offers `EncSlice` for H.264
constrained baseline, main and high with what is served and no more: NV12, 16x16 to 3840x2160, one
slice, I and P frames, CBR and VBR. Constant QP is refused, and so are packed headers, since the
encoder writes its own parameter sets; a program that wants those before the first frame, as ffmpeg
does for Matroska, has to write another container. A failed frame is an error from `vaMapBuffer`.
`crates/limina-test/tests/l1_video_encode.rs`, and `l2_video_encode_restore.rs` across a suspend,
send the raw commands and need no driver.

## 5. Host GPU-memory budget

Host memory allocated on the guest's behalf is invisible to the guest, so a guest-side leak ends
with macOS jetsamming the worker and killing the whole VM with no guest-side evidence. The budget
ledger in `third_party/virglrs/third_party/virglrenderer/src/venus/vkr_budget.{c,h}` fixes the attribution: exact-size
per-context accounting (always on) plus an enforced cap that kills the offending context rather
than the VM. The guest is told the cap through `VK_EXT_memory_budget` — the one backpressure
channel the venus transport does not discard.

Default cap: `max(8 GiB, 2 × guest RAM)`; at 8 GiB of guest RAM the worker logs
`limina GPU budget: cap 16384 MiB`. Design, policy knobs, and how to read a refusal:
`docs/design/gpu-memory-budget.md`.

## 5.1 Delivery: how the enhanced graphics stack reaches a guest

The guest keeps its **distro's Mesa**. limina's GPU drivers are a vendor build of the
`[kosmickrisp-guest]` Mesa (`scripts/build-gpu-drivers.sh`, `-Dlimina-vendor=true`), built once
for every distro and installed under `/opt/limina/<wire>/` by `guest/gpu-drivers/install.sh`, which
links them where the system's loaders look: glvnd's EGL vendor directory, the Vulkan loader's ICD
directory (`/etc/vulkan/icd.d/limina-venus.json`) and implicit-layer directory, and libgbm's backend
directory. Nothing of the distro's is replaced, locked or shadowed. Design:
`docs/design/metal-transport-delivery.md`.

They drive **every** virtio-gpu, in place of the distro's Mesa:

- **GL**: zink on KosmicKrisp over a limina (Metal) transport, our virgl elsewhere.
- **Vulkan**: KosmicKrisp on the transport, our venus otherwise. The implicit layer hides the
  distro's venus behind ours (which marks its driverInfo `(limina)`), and every venus behind
  KosmicKrisp.
- **VA-API**: our virgl VA driver, with the H.264/HEVC decoders a distro Mesa leaves out (§4.5).
  libva has no vendor directory, so `LIBVA_DRIVERS_PATH` in `/etc/environment.d/90-limina-va.conf`
  puts ours ahead of the distro's.

Only the newest wire's tree drives virgl, venus and video; an older tree beside it serves just its
own transport's Vulkan. GLX/X11 clients under Xwayland and Flatpaks keep the distro's drivers.
venus advertises `VK_EXT_memory_budget` by default — the one backpressure channel the venus
transport does not throw away (§5) — where upstream gates it behind `VN_DEBUG=mem_budget`.

No environment file selects a driver: a client sees ours because the loaders find them first, and
a `VK_DRIVER_FILES` that leaves ours out gets the distro's. The installer, the DKMS virtio-gpu
module it builds, and the rest of the payload are in `docs/images.md` §Delivery.

An enhanced image is safe to boot even if the 16 KiB kernel is not the selected one: under the
default 4 KiB granule venus comes up on the 4 KiB kernel too, and under `--ipa-granule 16k` it
fails while GL keeps working on vrend — degraded, not broken, either way. Component versions and
the host-first ordering prerequisite are in `docs/images.md`.

## 6. Performance

**`perf/ledger.csv` is the live record.** Do not maintain a ranking table in prose — the last one
outlived its stack by months and ended up recommending a tier the session no longer ran on.

Two things a reader needs to know before touching a number:

- **The 2026-08-04 GL flip is a discontinuity in the ledger.** The workload named
  `glmark2-wayland-venus` has measured **vrend**, not zink-on-venus, since that date. Rows before
  and after the flip are not comparable; the name was not changed because renaming it would
  falsify the earlier half instead.
- **Both GL tiers hit the frame clock on the local rig.** As of the 2026-08-08 re-measure, the
  WebGL aquarium held a steady 60 fps to 20 000 fish on vrend. A benchmark that returns "60" is
  measuring vsync, not the renderer — push the load until it stops being 60, or you are recording
  the display's refresh rate.

Live analysis worth keeping: `docs/perf/overhead-inventory.md` (wakeups and exits under load — note
the venus-ring poll budget is absent from the shipped GL path, so that lever is worth only what
Vulkan clients cost) and `docs/perf/venus-cmdstream-overhead.md` (where a Vulkan command stream
spends its time crossing the venus boundary).

## 7. Pitfalls

These are the ones that have actually cost days. Most are epistemic, not technical.

**"Out of memory" in this stack is almost never about memory.** `VK_ERROR_OUT_OF_HOST_MEMORY`,
`ENOMEM`, `ResourceCreateBlob -> ComponentError(-1)` — the venus transport has exactly one error
code for "could not get a buffer": `vn_call_*` returns OOM whenever `vn_ring_get_command_reply`
comes back NULL, for any reason. Distinct causes so far: a poisoned context from a slow ring wait, a
host address-space leak (vm regions 3.5k→23.6k, RSS flat), launchd's 256-fd limit on Dock-launched
apps, the budget cap refusing deliberately, and — reported by the synoik guest session on
2026-08-16 — **a guest-side spec violation**: a destroyed `VkImage` still referenced by a recording
command buffer made *every* subsequent allocation return OOM, and the Khronos validation layer
named it in one run after hours of falsified memory-pressure theories. It is a symptom class, never
a diagnosis — and note it cuts both ways: a guest reporting OOM is not evidence of host pressure
until it has run with validation on, and a host seeing OOM should not assume the guest is at fault.
Ask **what
refused the allocation**: read the worker log at the timestamp of the guest symptom — the cause is
usually a different, earlier line there — and check the exhaustible resource that is not RAM
(vm regions, fds, mappings). Consider real memory pressure last.

**The frame can be dropped one process after the one you are instrumenting.** A guest reported
`SET_SCANOUT_BLOB` consumed and ACKed but never applied, on a display frozen while it rendered
correctly at 60 Hz. Everything either side could see was healthy, because the worker *did* apply and
ACK every flip — the **supervisor** discarded the frame afterwards, having evicted the surface from
its bounded store. Six mechanisms were proposed and died before anyone looked in the right process.
Two habits fall out. **A ruling-out is only as good as the population it counted**: "eviction is
ruled out, only 20 distinct ids exist" counted a log line that covers venus scanout imports only,
while the store receives every published surface (41 that run). And **an unlogged exit path is where
the wrong answer lives** — both ways an id could leave the store were silent, which is precisely
why the fault was invisible from the host and unreachable from the guest. The instrument that ended
it makes a failed resolve *name its own cause*.

**A guest can take the whole VM down through the renderer.** Invalid Vulkan usage from the guest
reaches vkr on the ring thread, and four incidents so far turned that into a host-side abort that
killed the VM rather than the offending context: degenerate `vkCmdClearAttachments` rects (×3),
`vkCreateBuffer` size==0, a render-pass format mismatch, and an attachment-less AGX pass with
`defaultRasterSampleCount == 0`. **Fix at the vkr trust boundary every time** — a boundary check
produces a loggable, attributable refusal. Regression tests live in
`crates/limina-test/tests/venus_bad_usage.rs`, one arm per incident.

**The same is true one tier down, through GL.** A guest's GL stream reaches zink-on-KK on a
gallium threaded-context worker, and zink asserts on state that stream drives:
`assert(!pStencilAttachment || stencilAttachmentFormat)` in `begin_rendering`
(`zink_context.c:3335`) aborted a dogfood worker mid-session. So "guest input can abort the host"
is a property of the whole Mesa stack we bundle, not of vkr.

Asserts must therefore be **compiled out of every Mesa dylib the `.app` bundles** — `-Db_ndebug=true`
on `build-kk` *and* `build-zink-kk`, keeping `buildtype=debugoptimized` so `-O2`/`-g` and crash-report
symbolication are unaffected. This is meson state on the sparse image that nothing in the repo pins,
so `scripts/build-app.sh` refuses to bundle **any** dlopen root still referencing `__assert_rtn`; the
guard covers every root because guarding one dylib of a stack says nothing about its neighbours.
Note this is not purely good news: removing the tripwire means an unchecked bad command now runs on into undefined behaviour
instead of aborting loudly, so the trust-boundary checks are no longer defence in depth — they are
the only defence.

**A scary warning is a lead, not a cause.** We nearly "fixed" two non-bugs by reasoning from a log
line. Before acting on a warning, read its emission site in the source we own and see whether it is
even fatal, then confirm by observation. The `[KK-MODIFIER]` warning is the standing example: a
zero-warning width once sheared 8 px per row, so the warning was not the oracle for the bug it
looked like it described.

**Permanent benign boot noise.** On both tiers, every boot: `context N failed to dispatch
CREATE_VIDEO_BUFFER: 22` followed by `vrend_decode_ctx_submit_cmd: context error reported N
"gst-plugin-scan" Illegal command buffer`. The victim is a throwaway probe context. It is not a
regression and does not need chasing.

**Verify premises before deep-diving.** List the assumptions a bug "obviously" rests on and prove
each one; do not inherit them. Two false premises ("the present pipe is broken", "glmark2 18/18
means GL renders") cost hours apiece.

**Pixel-verify; proxies lie.** FPS counters, "no GL error", "18/18 scenes", exit-0 — none of them
prove anything rendered. Read the real pixels: the IOSurface scanout via
`spikes/venus-draw-probe/iosdump.swift`, or the window capture (`LIMINA_WINDOW_CAPTURE`). Not
`glReadPixels`. When only a human can see the window, ask the user to look.

**Identical A/B results across many configurations mean the differential is not reaching the system
under test.** Five consecutive "exonerations" once all returned pixel-identical damage because
every arm ran the same unmitigated stack. Invariance is a smell, not a verdict — stop toggling and
re-verify the baseline.

**Verify the fix is loaded, at the path the process actually maps.** Half a day went to bisecting a
"regression" that was a half-installed fix: the library sat in `/usr/lib64/mutter-17/` while
gnome-shell loaded it from `/usr/lib64/`. A sub-oracle proving one piece is live proves nothing
about the load-bearing piece — check the artifact itself (mtime/size at the path in
`/proc/PID/maps`).

**Instrument the stack we own.** A few `fprintf`s in KK, virglrenderer, or libkrun beat any amount
of outside-in guessing; an instrumented host Vulkan driver loaded via `VK_ICD_FILENAMES` is what
turned "venus renders black" into the single fact that the vertex buffer the GPU fetched was
all-zero. Keep those oracles in the repo.

**Pin the guest display mode and scale before any graphics benchmark.** An unpinned display makes
runs incomparable. (Note the guest-side helper `~/bin/set-guest-display.py` that older docs cite is
**not** on the current enhanced image — pin by hand or ship the script.)

## 8. Verification recipes

### Boot the thing (the default, and almost always the right one)

```sh
cargo xtask run --disk <enhanced.raw>
```

EFI → GRUB → the guest's own kernel, SELinux enforcing, coexist venus, `--window --net`. This is
the configuration that ships, so it is the configuration to test. The disk boots **in place** —
clone it first (`cp -c`) to keep the original pristine. It sets all the host KK/zink environment
for you; a bare `target/debug/limina --window` with none of it aborts on GPU init
(`Couldn't open libEGL.dylib`), which is missing environment, not a coexist problem.

Fringe modes, for when they are the explicit subject and not otherwise: `--kernel` injection
(bypasses GRUB and SELinux; for deterministic test kernels and early-boot debugging) and
`--gpu-software-2d` (§3.1).

### Confirm which tier is actually live

The renderer string is what settles it:

```sh
eglinfo -B                         # → virgl, or zink on KosmicKrisp with the Metal transport
vulkaninfo --summary               # → "Virtio-GPU Venus (Apple M1 Max)", driverInfo "… (limina)";
                                   #   KosmicKrisp first with the Metal transport
vainfo                             # → the driver under /opt/limina/<wire>/, H.264/HEVC listed
```

Use `eglinfo`, not `glxinfo`: GLX clients run under Xwayland on the distro's Mesa, so `glxinfo`
reports the distro's driver whatever the session uses. Vulkan needs no session environment — the
loader reads `/etc/vulkan/icd.d/limina-venus.json` from any shell, ssh included — and a venus
without `(limina)` in its driverInfo is the distro's (a stock guest, or the vendor drivers
missing). `vainfo` is the one environment-dependent check: libva finds our driver through
`LIBVA_DRIVERS_PATH` from `/etc/environment.d/90-limina-va.conf`, so print that variable in the
shell you are using before reading an empty or distro `vainfo` as a broken driver.

Host-side, active `Mesa:` GL errors in the worker log mean the guest is rendering.

### Read the pixels

`spikes/venus-draw-probe/iosdump.swift` dumps any IOSurface by id cross-process (needs
`LIMINA_GLOBAL_SCANOUT=1`); `LIMINA_WINDOW_CAPTURE` captures the window. See
`spikes/graphics-doc-audit/RESULTS.md` for the full re-run recipe used to write this document.

`LIMINA_WINDOW_CAPTURE=<file.png>` is one frame, overwritten at most every
`LIMINA_WINDOW_CAPTURE_INTERVAL_MS` (default 1000): the latest picture, for a human or a probe that
wants "what is on screen now". Frames presented while its encoder is busy are simply not written.

**Every frame, tagged: the frame-sequence capture.** For a harness that needs each frame the guest
actually got on glass, attributed, without a human:

```sh
limina debug <vm> capture start <dir>   # any time; <dir> must not already hold a capture
limina debug <vm> capture start --mode timing <dir>   # records only, no images
limina debug <vm> capture start --mode video <dir>    # a movie per display, at the real cadence
limina debug <vm> capture stop          # waits for the frames in flight, prints the summary
LIMINA_WINDOW_CAPTURE_DIR=<dir> …        # or capture the whole run (summary written at exit)
```

`--mode` (`LIMINA_WINDOW_CAPTURE_DIR_MODE` for the whole-run form) says what each frame gets beside
its record: `images` (the default) a PNG, `timing` nothing, `video` a place in a movie. A timing
capture costs no disk and makes no GPU copy, so it can run for as long as a pacing question needs
and does not hold the frame on glass (the copy can delay a shown-ack by about 1 ms, below), which
is what a pacing measurement must not do. Its records carry every field but `file`.

A video capture writes `s<slot>-<n>.mov` instead of PNGs: one HEVC QuickTime movie per display,
and a new one (`n` counts from 000) whenever that display changes size, since a movie has one
size and scaling would hide what a human is looking for. Each frame sits in its movie at its real
present time (less the movie's first frame's, to the microsecond), so playback shows the guest's
cadence as a human saw it: hitches, 30/60 alternation, a tear. Its records carry `file` (the
movie) and `pts_ns` (the frame's time in it). It is lossy, so it complements `images` and never
replaces it: pixel-exact oracles (frame-number colours, tear detection by comparison) stay on
PNGs. It makes the same GPU copy per frame as `images`, with the same shown-ack cost, plus the
encoder's GPU time; one thread appends the frames in present order (`frame_capture/video.rs`).
A frame the encoder is still not ready for after 100 ms is `queue_full`; the wait is the video
thread's, so the main thread never feels it. Measured 2026-10-16 on the M1 Max, 20 s of
vkcube at 60 fps on a 2560x1440 display, the same stretch per mode: `video` 9.6 MB, 1198 of 1200
frames in the movie, main thread 273 µs p50 / 3.0 ms p99 / 12.8 ms max per frame; `images` 3.0 GB,
87 µs / 136 µs / 4.0 ms; `timing` 45 µs / 256 µs / 1.3 ms. All three held 59.3–59.9 presented fps.
The video mode's heavier tail lands on the main thread, so keep it away from a pacing measurement,
as the images mode. The movies are finished when the capture
stops: their bytes reach the summary only then, and a stop that cannot finish them in time (at
process exit it waits 3 s) counts them in `incomplete` and leaves them as written so far.

`<dir>` (a relative one resolves against the directory `limina debug` runs in) gets one
`s<slot>-<seq>.png` (RGB, 8 bit; `seq` zero-padded to eight digits) per captured frame and
`frames.jsonl`: one record per frame a window put on glass, in present order, a `host_state` line
at the start and wherever the host state changed, then one summary line when the capture stops. Nothing is silently lost: a frame with no image is still a record. The
types and the reader are `crates/limina-framecap`; the hook is
`crates/limina/src/window/frame_capture.rs`, in `GuestWindow::show_with_ack`, where every window's
every frame goes on glass.

**The record format.** Every line of `frames.jsonl` is one JSON object, and every one carries
`"format": 1`. A per-line version rather than a header line: each line stays self-describing under
`grep`, `tail` and `jq`, a reader needs no "the first line is special" rule, and the summary is
just another line. A change an old reader would misread bumps it; a new field an old reader can
ignore does not. `limina_framecap::parse_line` refuses any other format. A record's fields:

| field | meaning |
|---|---|
| `slot` | The guest display (the pool slot) the frame belongs to. |
| `seq` | This capture's count of frames put on glass for `slot`, from 1. Per capture: a new capture starts again at 1, and nothing else resets it. Names the image. Absent on a `not_presented` record. |
| `flip`, `epoch` | `flip` is the worker's count of `frame` lines for `slot`, i.e. the guest's page flips as the supervisor received them; `epoch` names the worker. A fresh worker (a guest reboot, a resume) bumps `epoch` and starts `flip` again at 1, so `flip` is only comparable within one `epoch`. A gap in `flip` between two guest flips on glass is flips the window never showed. |
| `guest_flip` | `true` when the record stands for a guest flip: a new one on glass, or a `not_presented` run. `false` when the window put up a frame with no new guest flip; `flip` is then the last guest flip the worker sent, and `cause` says which host path presented it. |
| `cause` | Only when `guest_flip` is `false`. `reshow`: the window put a guest flip that was already on glass up again (a display moving between windows). `scanout_configured`: a window put up the first buffer of a freshly configured scanout, which no guest flip has drawn into. The supervisor never produces it — an announcement is geometry, not a frame (§4), so across a modeset or a screen wake the record after the last flip before it is the first flip after it — and it stays in the vocabulary so a reader accepts every value format 1 allows. |
| `presented_iosurface` | The IOSurface id the worker named for the frame: the guest's scanout buffer when it is shown zero-copy, otherwise a surface of the renderer's per-scanout copy ring (an unfenced venus scanout, §4), which rotates independently of the guest's buffers. Never infer the guest's buffer from it; join on `guest_resource`. |
| `layer_iosurface` | The IOSurface id the window put on its layer, which is what the image is read from. The window's private copy when it shows one — on every frame of a guest that is not held off its scanout buffers, the stock tier's normal case — otherwise equal to `presented_iosurface`. |
| `guest_resource` | The guest's virtio-gpu resource id whose `RESOURCE_FLUSH` produced the frame: what a guest DRM client gets as `res_handle` from `DRM_IOCTL_VIRTGPU_RESOURCE_INFO` on its scanout buffer's GEM handle, so a compositor can match the buffer it flipped to the frame on glass. It is the resource the scanout had bound (`SET_SCANOUT`/`SET_SCANOUT_BLOB`) when the guest flushed, also for a frame presented later on its fence, after the guest has bound another; the same on every path — zero-copy venus blob or vrend surface, the window's private copy, readback, software 2D — because it names the guest's buffer, not the host surface. Only on a guest flip on glass: absent on `not_presented` and `cause` records, and when the worker did not name one (an older worker). |
| `width`, `height` | The layer surface's size, which is the image's. |
| `t_monotonic_raw_ns` | `CLOCK_MONOTONIC_RAW` (= `mach_continuous_time` in ns; it keeps counting across host sleep), read on the main thread as the frame went on glass. For ordering and intervals. |
| `t_realtime_ns` | `CLOCK_REALTIME`, ns since the Unix epoch, read at the same moment. The one to correlate with guest logs: the guest RTC is anchored to it. |
| `file` | The image, relative to the capture directory; on a video capture, the movie holding the frame. Absent when the frame has no image. |
| `pts_ns` | Only on a video capture: the frame's presentation time in `file`, in ns — its `t_monotonic_raw_ns` less that of the movie's first frame, in whole microseconds (the movie's time scale), moved on by 1 µs when it would not be later than the last. What a player shows as the frame's time. |
| `dropped`, `reason` | Present (and `dropped` true) only on a frame with no image. `not_presented`: guest flips the window never put on glass, replaced before it applied them; one record per run of them, with `flip_from`, `flip_to` and `count` (and `flip` = `flip_to`). The rest are frames that were on glass: `queue_full` (every capture buffer busy), `overtaken` (the next frame went up before this one's copy finished), `copy_failed`, `disk_budget`, `write_error`, and `timing_only` (a `--mode timing` capture, which writes no images by design). |

The summary line has `"summary": true` and: `presented` (frames put on glass, guest flips or not),
`captured`, `dropped` (frames on glass with no image, `timing_only` aside), `timing_only` (only on
a timing capture: frames recorded without an image as asked), `not_presented` (guest flips never on
glass, counted in flips), `by_reason` (every frame without an image, by reason), `duration_s`,
`captured_fps`, `presented_fps` (`presented / duration_s`), `bytes` (of image written: the PNGs, or the finished movies), `present_hook_us_p50/p99/max` (what the capture cost
the main thread per frame), and `incomplete` only when the stop gave up waiting for frames still in
flight, whose records are then never written (on a video capture, the unfinished movies count as
one more).

**Host state lines.** The first line of every capture, and a line at every change after it, is
the host state (`limina_framecap::HostStateRecord`): `"format": 1`, `"host_state": true`, `cause`
(`capture_start` for the first, `change` after; a capture started before the window's first
sample gets its first sample as the start's), `t_monotonic_raw_ns`/`t_realtime_ns` (when it was
written, on the frame records' clocks), and the state's fields at the top level: `windows` (per
window `slot`, `visible` — AppKit's occlusion bit — and `minimized`), `app_active`, `app_hidden`,
`throttled` (the supervisor's main thread is in the background band, effective priority ≤ 4),
`main_thread_priority`, `displays`, `displays_asleep`, `screen_locked` and `on_console` (absent
when the session dictionary is unreadable), `thermal_state`, `low_power_mode`, and `no_throttle`
(the lever's activity is held). A state holds from its line until the next one, so a frame is
attributed by its place in the file; there is no per-frame copy. A priority wobble within its band
is not a change. The same state, with counters since launch, is on the debug port as `host-state`
(`docs/design/debug-port.md`).

They did not bump `format`. The rule is that a change an old reader would *misread* bumps it: an
old `parse_line` refuses the new line (it is neither a frame nor a summary) rather than reading it
as one, and a `jq` filter on frame fields (`select(.seq)`, `.flip`) skips it. A reader that treats
every line without `"summary"` as a frame does misread it; filter on `host_state` too.

### Host state and timing honesty

Measured 2026-10-10, stock F44 guest, 4 vCPU, windowed at 2560x1440 on an M1 Max (macOS 26.6.2):
`vkcube --c 300` in GNOME timed in the guest, a guest busy loop and 1 ms sleeps alongside, a
frame capture around it, and `ps -M` thread priorities of both host processes. Each state was
held 45-60 s before measuring, 5 s of animation each.

| state | supervisor threads | guest vkcube | on glass | present interval p99 / max | guest flips never shown |
|---|---|---|---|---|---|
| frontmost, visible | 31 (47 in use) | 57.6-59.6 fps | 57-59/s | 19-32 / 21-43 ms | 0 |
| visible, another app active | 31 | 58.8 fps | 58.2/s | 28 / 35 ms | 0 |
| covered by another window | **4** | 58.2-59.2 fps | **33-52/s** | **51-315 / 63-450 ms** | **38-133** |
| hidden (Cmd-H) | **4** | 57.1-59.1 fps | **49-51/s** | **53-59 / 71-125 ms** | **39-42** |
| minimized, another app active | **4** (once napped) | 57.8 fps | **49.9/s** | **64 / 89 ms** | **42** |
| minimized, still frontmost | 31 | 59.0 fps | 58.4/s | 32 / 34 ms | 0 |
| covered, hidden or minimized, `no-throttle` on | 31 / 46 | 57.9-59.5 fps | 57.7-59.1/s | 22-32 / 28-41 ms | 0 |

- **What throttles: App Nap, on the supervisor only.** Once the app is neither frontmost nor
  visible, App Nap moves every supervisor thread from priority 31 to 4 after roughly 40 s (35-60 s
  measured; a minimized app napped by 60 s in one run and not by 45 s in another). The guest is not
  slowed: it keeps flipping at full rate, but the main thread puts fewer of those flips on glass,
  late. The `host_state` lines carry `throttled: true` (`main_thread_priority: 4`) exactly then.
- **What does not.** The worker (a launchd job with `ProcessType=Interactive`) kept its priorities
  in every state, and the guest's busy-loop rate (4.1-5.0 M iterations/s) and 1 ms sleep latency
  (p50 0.1-0.2 ms, p99 1-4 ms) did not move. Before App Nap engages, and whenever the window is
  merely covered, minimized or hidden, presents run at the full rate: occlusion does not stop them.
- **A supervisor started from a shell never naps.** It belongs to the terminal app's coalition,
  which is visible; every L2 test and the boot scripts start it that way. Only an app launched
  through LaunchServices (the Dock, `open`) naps, which is how a user runs Limina.
- **`no-throttle` fixes it.** With the lever on, no state napped after 60 s and nothing was lost;
  turning it off at runtime let App Nap back in. (One hidden run with the lever on had the guest
  itself at 39.8 fps, cause not established; the window kept up with it, one flip unshown, and a
  repeat ran at 57.9 fps.) It is not a fix for Game Mode, which clamps the
  app's whole process tree whatever it asserts (`spikes/game-mode-throttle/RESULTS.md`).
- **Not measured.** Host display sleep and the screen lock (driving them would disturb whoever is
  at the Mac and every other VM on it); they are reported, not characterised. Present-to-glass
  latency needs a guest-side flip timestamp the records do not carry.

**One frame, now: the still.** `limina debug <vm> capture still <png> [slot]` writes the frame on
glass on one display (the main window's when `slot` is omitted) to `<png>` (RGB, replaced if it
exists; a relative path resolves against the directory `limina debug` runs in, as `capture start`'s
does) immediately — however long ago that frame went up, and whether or not a sequence capture is
running — and prints one JSON line tagging it in the record vocabulary: `"format": 1`,
`"still": true`, `slot`, `flip`, `epoch`, `guest_flip`, `cause`, `presented_iosurface`,
`layer_iosurface`, `guest_resource` (as a record's, so absent when `guest_flip` is false), `width`,
`height`, `t_monotonic_raw_ns`/`t_realtime_ns` (when that frame went on
glass, as in a record), `taken_t_monotonic_raw_ns`/`taken_t_realtime_ns` (when the still was read),
and `file` (absolute). It refuses, with the reason, a display no window shows and a VM whose frames
never reach the supervisor (`limina_framecap::Still` parses the line). Every present notes the surface it put on the
layer, per window; the still blits that surface on the asking thread with the capture's own copy
and encoder, so the main thread never waits on it, and it retakes the still if the display
presented during the blit. `LIMINA_WINDOW_CAPTURE` is unaffected (`crates/limina/src/window/still.rs`).

What it costs and how it stays correct: the main thread only commits a GPU blit of the surface on
glass into a capture buffer of its own and hands each record to a writer thread; encoder threads
wait for the blit and write the PNG (fast deflate, four threads), and the writer keeps
`frames.jsonl` in present order. While a blit reads a surface it holds that surface's use count,
and the shown-ack waits for the replaced surface to leave use, so a capture can delay a guest's
flip completion by up to the blit's length (about 1 ms). A frame whose blit has not finished when the next frame on its display goes up is
dropped as `overtaken`, because from then on the guest may be handed that buffer back. At most 8
frames are in flight (memory: 8 scanout-sized buffers, kept per size so two displays of different
sizes each reuse their own), and images stop after
`LIMINA_WINDOW_CAPTURE_DIR_MAX_MB` (default 4096) with every later frame still recorded.

**Without a window: `--headless-capture`.** A run with no window shows the supervisor its frames
only when started with `--headless-capture` (or `LIMINA_HEADLESS_CAPTURE=1`, which a run naming
`--window` or `--display-capture` ignores, and a managed VM ignores too: a display added from the
environment would change the device set its snapshots depend on; a run that honours it warns). The flag attaches a display at `--display-size` and
launches the worker exactly as a windowed one — `--display-window`, a control channel, the surface
port — and a reader thread in the supervisor (`crates/limina/src/window/headless.rs`, no AppKit)
hands every `frame` line's surface to the same capture and still; `LIMINA_WINDOW_CAPTURE_DIR` works
there too. It is off by default and cannot be turned on at runtime: the worker's display sink is
chosen when it launches, so a headless run without it (no display, or `--display-capture`, whose
PNG the worker writes itself) never hands a frame over, and `capture start` and `capture still`
refuse, naming the flag. `limina debug <vm> status` says `capture unavailable` there.

What changes in the vocabulary, all within format 1. `headless` is a new field an old reader
ignores; a headless still omits `layer_iosurface`, which an older `Still::parse` required, so that
reader refuses such a still rather than misreading it — the rule format 1 allows without a bump:

- **"Presented" means the guest flip as the supervisor received it.** Nothing composites it, so
  every received flip is a record — none are coalesced, and `not_presented` appears only for a
  flip whose surface could not be resolved. The summary's `presented` counts them, and
  `present_hook_us_*` is the reader thread's cost per flip rather than the main thread's.
- Every record, still and summary carries `"headless": true`; a window's never carry the field.
- `layer_iosurface` is absent: the image is read from `presented_iosurface`, the guest's own
  buffer. A guest that is not held off its scanout (stock GNOME through vrend, §4) may draw into
  that buffer while the capture's blit reads it — the race a window avoids with its private copy.
- No `host_state` lines: they describe windows and App Nap, and there are none.
- The still's slot defaults to 0; a slot the guest has flipped nothing on is refused. That
  includes a fresh worker's (a guest reboot, `limina reset`) before its first flip, and a slot
  after `scanoutgone`: a still never shows a dead worker's or a gone scanout's frame. Epochs start
  at 0, as a window's do.

Every flip is still acknowledged to the worker (`shown <id>`), after the surface it replaced on its
slot has left use (bounded at 20 ms, a window's cap), because a worker with a control channel
holds a fenced guest flush until then and otherwise falls back after 150 ms per frame. The guest
is paced by its own compositor's frame clock, not by a host display.

What it costs (stock F44, 1280x800, `vkcube` timed in the guest, debug builds;
`spikes/headless-capture/RESULTS.md`): the supervisor's share of the gate is 1-2% of a core. The
guest runs slower under the gate (41-58 fps) than on the PNG sink (60 fps), because the worker
then presents through the window path, which a windowed run pays too (41-42 fps on the same
disk and configuration); the acks never waited. A running sequence capture took the guest to 41-45 fps and the
supervisor to ~43% of a core, nearly all PNG encoding, with 0-2 of ~600 frames dropped.

### Full validation

`cargo xtask test` (~28 min, needs `dangerouslyDisableSandbox`). Detaching hands you a **fake exit
code** — the launch shell's, not the suite's. Wait on the real pid, then read the log. Never build
or commit while it runs.

## 9. Open items

| item | where |
|---|---|
| **Multisampling is disabled on the GL tier** — a `{antialias:true}` WebGL context takes a GPU address fault and loses the host Vulkan device; mitigated by advertising `max_samples = 1`, root cause open | §3.2, `spikes/webgl-msaa/RESULTS.md` |
| **A vrend desktop is never held off its scanout, so every frame is copied** — the guest kernel fences no non-blob primary flush; a Metal blit keeps it correct at ~1.2 ms per frame, and fencing those flushes in the enhanced kernel would restore zero-copy there | §4, `docs/hardening-backlog.md` |
| **Every venus frame waits a ~215 µs host round trip for its ring fence** — the cost of ordering ring fences (the stale-frame fix): vkmark −37%, glmark2 about −10%. GPU-side ordering (retire on arrival, the present path waits on the GPU) would recover it, provided a guest reading mapped memory after the fence keeps the CPU wait | `perf/2026-10-16-venus-regression.md` |
| **A venus failure kills the whole Vulkan loader** — upstream the stub-instance patch so a stock guest keeps llvmpipe when venus goes down | §3.3, `docs/design/16k-page-requirement.md`, `docs/upstreaming/ledger/kosmickrisp-guest.md` |
| zink reads `heap.size − heapUsage` instead of `heapBudget`, so GL clients do not see our cap | `docs/design/gpu-memory-budget.md` §Known limits |
| Pure-GL guests are unbounded — the cap is only enforced at `vkAllocateMemory` | same |
| Explicit sync: only binary `SYNC_FD` external semaphores exist; timeline/`OPAQUE_FD` do not | `docs/research/venus-explicit-sync-gap.md` (and read §5–6 before chasing `OPAQUE_FD`) |
| Ship or stop citing `~/bin/set-guest-display.py` | §7 |

## 10. Related documents

- `docs/design/16k-page-requirement.md` — the page-size wall, both halves, and the ways out
- `docs/design/gpu-memory-budget.md` — the host GPU-memory ledger and cap
- `docs/design/{venus,vrend}-snapshot-replay.md` — GPU state across suspend/resume
- `docs/design/venus-ring-idle-wakeups.md` — the idle-wakeup work
- `docs/research/venus-explicit-sync-gap.md` — external semaphores and explicit sync
- `docs/images.md` — image inventory and shipped guest component versions
- `docs/design/metal-transport-delivery.md` — the guest GPU vendor drivers and how they install
- `docs/perf/`, `perf/` — analysis and the measurement ledger
- `spikes/graphics-doc-audit/RESULTS.md` — the measurements this document was written from
