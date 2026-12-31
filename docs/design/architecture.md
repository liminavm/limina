# limina Architecture

Status: living design doc. Audience: limina contributors.
Scope: a native macOS (Apple Silicon) app that runs Linux desktop guests on a libkrun we fork
and patch.

Claims about libkrun and other dependencies are cited into the research docs under
`docs/research/` (`[NN]` = `docs/research/NN-*.md`) or into `third_party/`. Where a research doc
and the source disagree, the source wins.

---

## 1. Guiding decisions (the load-bearing ones)

> **D0 — Two-tier guarantee (governs everything below).** limina must *always* boot an
> **unmodified stock distro** (Fedora's own kernel, stock Mesa, no limina guest components)
> on **upstream-shaped libkrun** as a usable—if degraded—baseline; missing limina features
> degrade gracefully and never make a stock guest fail. Our custom kernel / drivers /
> `limina-agent` + patched libkrun are an **additive enhanced tier** (full perf+features),
> never a precondition for the VM to run. We are bound to neither Fedora's stock kernel nor
> libkrun's defaults. Every decision below must preserve a stock-guest fallback path. See
> [CLAUDE.md](../../CLAUDE.md) and [00-overview §2](../research/00-overview.md). The M1 boot
> is the permanent compatibility floor; later milestones may not regress it.

| # | Decision | Why | Source |
|---|----------|-----|--------|
| D1 | **Keep libkrun's HVF backend; patch it selectively (Option B).** Do not adopt Apple Virtualization.framework; do not rewrite the VMM. | Vz withholds vCPUs, PSCI, platform devices and firmware; its macOS 27 custom virtio devices map GPU memory fine but have no working reclaim or restore and no doorbell hook (measured, `spikes/vz27-custom-virtio/`), and it is macOS-only. libkrun's HVF run loop, PSCI/SMP bringup, in-kernel `hv_gic`, vtimer, WFI-parking already work. | [02] |
| D2 | **Build our own dependencies from pinned forks under `third_party/`** (§3). | We can't ship features that need patches against a binary dylib. | [01][04] |
| D2.1 | **Consume libkrun through its internal Rust crates (the `libkrun` crate's `vmm` and `api` modules, `krun-devices`, `krun-polly`, `krun-utils`, `krun-display`, `krun-input`), NOT the C ABI.** `limina-vmm` builds a `VmResources`, calls `vmm::builder::build_microvm`, and runs its own `EventManager` loop: no `krun-sys`, no FFI. | Typed config structs instead of `u32`-over-FFI; display and input are Rust traits; full control of the run loop and device access. Cost: we own the orchestration libkrun's C entrypoint did, and track internal-API drift on rebase. | [01], `spikes/m1-boot-internal` |
| D3 | **Run the VMM in a dedicated process** (the worker), not in the Cocoa UI process. | A guest power-off runs `Vmm::stop` inside libkrun, which ends the whole process; the event loop also blocks forever. A GUI must not die when the guest powers off. | [01][02], `spikes/m1-boot-internal` |
| D4 | **The worker executable carries the `com.apple.security.hypervisor` entitlement** (ad-hoc signable). Default networking is **vmnet shared** started in the worker (`com.apple.security.virtualization`, no root), moving to a per-VM user-mode NAT (`limina-netd`) when vmnet cannot serve. No Apple-gated `com.apple.vm.networking`. | Without the entitlement `hv_vm_create` fails. The entitlement must be on the executable. | [02][07] |
| D5 | **Boot through UEFI firmware (Cardea) from a virtio-blk disk.** A direct `--kernel` boot is for tests and kernel debugging. | The distro boots its own kernel and drivers. | [01][03], `docs/design/firmware-and-acpi.md` |
| D6 | **Display: a native AppKit window showing the guest's IOSurface**, fed by the worker's implementation of libkrun's `krun_display::DisplayBackend`. No GTK/SDL. | Zero-copy on unified memory. | [03][09], `docs/graphics.md` |
| D7 | **Input: Rust backends implementing `krun_input::InputBackend`.** The UI process translates NSEvents to evdev and sends them to the worker over socketpairs. The guest owns the keyboard layout; the host owns the `kVK_*`→`KEY_*` table and the Command/Option swap. | Translation needs no libkrun patch. | [04], `docs/input-and-windows.md` |
| D8 | **One multiplexed control connection over one vsock port, the guest connecting out**, TSI off. 16-byte `FrameHeader` + CBOR (`limina-proto`). | One channel for agent and supervisor. | [05][10] |
| D9 | **Dynamic memory is ours to patch into libkrun; the policy is limina's.** The balloon and free-page reporting reclaim with `MADV_FREE_REUSABLE`; the supervisor sizes the guest from its memory pressure (`balloon_policy.rs`). | `hv_vm_map` does not pin pages, and `MADV_FREE_REUSABLE` drops `phys_footprint` on the live mapping where `MADV_DONTNEED` returns nothing. | [08], `spikes/balloon-madvise` |

---

## 2. Process & thread model

| Process | Role |
|---|---|
| control center (`limina` with no arguments, or Limina.app) | the VM library UI; starts each VM as its own `limina start` process, which outlives it |
| supervisor (`limina`, one per running VM) | owns the VM's window, input capture, control plane, host-side policy and lifecycle |
| worker (`limina-vmm`, one per VM) | the VMM: libkrun on Hypervisor.framework; holds the entitlement |
| `limina-netd` | user-mode NAT, spawned by the worker for a NIC that is not on vmnet |
| `limina-gpu-host` | owns Metal for the Metal-level GPU transport, spawned by the worker when a VM is offered it |
| `limina-encoder` | the only process that touches a video encoder, for a VM with `display.video_encode`; a launchd job of its own, so that no VM's end closes a hung session |

The worker is started by launchd (`crates/limina-launch`), not as the supervisor's child, because
macOS Game Mode clamps an app's whole process tree; its fds cross over Mach. It falls back to a
plain spawn if launchd cannot start it (`supervisor.rs`).

### 2.1 Why the worker is separate (D3)

The run loop (`event_manager.run()`) blocks forever and a guest power-off ends the process from
inside libkrun. The supervisor observes the worker's exit status and decides what it means: off,
reboot (relaunch), suspended (126) or resume refused (124).

### 2.2 Inside the worker

One thread per vCPU (`hv_vcpu_create` is called on it; scheduling policy:
`docs/design/vcpu-scheduling-band.md`), plus libkrun's device threads (GPU, input, net, block,
virtiofs, vsock and so on).

### 2.3 Inside the supervisor

AppKit owns the main thread: windows, layers and events. The control plane, the worker monitor and
the policies run on their own threads.

### 2.4 Cross-process plumbing

- **Display:** the window is the supervisor's (`crates/limina/src/window/`): a layer whose
  `contents` is the guest IOSurface. The worker sends scanout updates over a socketpair and the
  surfaces over a Mach port (`limina-surfaceport`); `shown` acks flow back.
- **Input:** NSEvents are captured in the supervisor and sent as evdev events over socketpairs to
  the worker's virtio-input backends.
- **Control plane:** supervisor and guest agent over vsock.

---

## 3. Dependencies: the fork model

Every dependency we patch is a fork under `github.com/liminavm` whose `limina` branch is the delta
(no patch series); `third_party/manifest.toml` pins the revision and `cargo xtask vendor`
materializes the trees. The rules, and the trees that are not forks, are in
[CLAUDE.md](../../CLAUDE.md) ("The core tenet").

---

## 4. Workspace crates

| Crate | What it is |
|---|---|
| `limina` | supervisor, control center, window, CLI |
| `limina-vmm` | the worker; `src/krun/` assembles the VM through libkrun |
| `limina-launch` | starts the worker through launchd |
| `limina-netd`, `limina-netd-wire`, `limina-ring` | the user-mode NAT, its channel to the worker, and the shared-memory ring under it |
| `limina-gpu-host`, `limina-gpu-wire` | the Metal GPU host, the worker's client of it, and their protocol |
| `limina-encoder` | the video encoder's process, its settings and limits, the worker's client of it, and their protocol |
| `limina-mach` | the Mach ports, messages and shared memory those processes talk over |
| `limina-display`, `limina-displayctl`, `limina-surfaceport` | worker-side display backends, runtime display commands, IOSurface hand-off |
| `limina-framecap` | frame-sequence capture encoder and record format |
| `limina-input` | evdev translation and the virtio-input backends |
| `limina-proto` | host-guest control-plane wire types |
| `limina-usbip` | host-side USB/IP exporter |
| `limina-debug`, `limina-paniclog` | runtime log filters and levers; panic log |
| `limina-test` | end-to-end harness that drives the shipped binaries |

Guest binaries are under `guest/`, a workspace of its own. `xtask/` is outside the workspace so
that it builds before `vendor` has run.

---

## 5. libkrun integration (internal Rust API, D2.1)

- `limina-vmm` depends on the vendored crates by path and calls them in Rust. There is no
  `extern "C"` seam to libkrun. limina's own code has `unsafe` where it calls macOS and libc (for
  example `open_pty` in `crates/limina-vmm/src/krun/console.rs`), as does libkrun.
- The `krun/` module of `limina-vmm` is the one place that builds `VmResources`, adds devices and
  calls `vmm::builder::build_microvm`. It does the job of libkrun's C entrypoint.
- Internal APIs carry no stability guarantee: keeping the calls in `krun/` confines a rebase's
  signature changes to one module.
- Mechanism goes in the libkrun fork, policy in limina.

---

## 6. Boot flow

1. The supervisor resolves the configuration (flags, or a definition plus flags:
   `docs/design/vm-definitions.md`).
2. At every worker spawn it looks for a pending suspend (`supervisor::take_pending_resume`).
3. It starts the worker (§2).
4. The worker builds `VmResources`, the devices and the backends, calls `build_microvm` (restoring
   the snapshot if given one) and runs the event loop.

---

## 7. VM configuration

`vm.toml`: [vm-definitions.md](vm-definitions.md) §3.

---

## 8. Where each feature is designed

Graphics: `docs/graphics.md`. Input and windows: `docs/input-and-windows.md`. Other features:
`docs/design/`.

---

## 9. Build, codesign & entitlements

`cargo xtask build` / `sign` / `app` (`docs/dev-onboarding.md`). The hypervisor entitlement goes on
`limina-vmm`, the executable that calls `hv_vm_create`
(`crates/limina-vmm/hvf-entitlements.plist`); the same file carries
`com.apple.security.virtualization` for vmnet. No root is needed for either network.

---

## 10. Milestone roadmap

[../roadmap.md](../roadmap.md).
