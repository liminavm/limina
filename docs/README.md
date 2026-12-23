# limina documentation

limina is a native macOS app that runs Linux desktop guests on Apple Silicon via
[libkrun](https://github.com/containers/libkrun) + Hypervisor.framework, aiming
to replace Parallels. Milestones M1–M7 and M10 are shipped (boot → desktop →
venus 3D → networking → clipboard/shares → dynamic memory → USB → disks), M8
polish is largely done, and the `cargo xtask` dev surface (M11) is in; M9
suspend/resume is designed. See the [roadmap](roadmap.md) for the live status.

New to the repo? Start with [**dev onboarding**](dev-onboarding.md) (clone →
build → run → test in `cargo xtask` commands). For the architecture, read the
[**overview**](research/00-overview.md) — the layered stack, key findings,
feature matrix, and cross-cutting decisions.

## Research

Source-verified, per-subsystem references (each carries `path:line` citations
into the local `third_party/` checkouts).

- [00 — Architecture overview](research/00-overview.md)
- [01 — libkrun internals & C API](research/01-libkrun-internals-and-api.md)
- [02 — macOS Hypervisor.framework (HVF)](research/02-macos-hvf.md)
- [04 — Input & keyboard](research/04-input-and-keyboard.md)
- [05 — Clipboard sharing](research/05-clipboard.md)
- [06 — USB passthrough](research/06-usb-passthrough.md)
- [07 — Networking](research/07-networking.md)
- [08 — Memory & dynamic ballooning](research/08-memory-and-dynamic.md)
- [09 — Display host integration](research/09-display-host-integration.md)
- [10 — Guest agent & vsock control plane](research/10-guest-agent-and-vsock.md)
- [11 — Audio, Rosetta & misc](research/11-audio-rosetta-misc.md)
- [GAPS & verification](research/GAPS-and-verification.md) — skeptical accuracy/completeness pass

## Design

Decision-oriented design docs — the founding one plus one per major feature
(shipped docs double as as-built records):

- [Architecture](design/architecture.md) — process model, libkrun patch strategy,
  crate/module layout, FFI boundary, feature→component mapping.
- [Graphics](graphics.md) — **the** render/present document: the tier ladder, the coexist
  device, IOSurface scanout, blob mapping, the GPU-memory budget, pitfalls and open items.
  Deep dives: [16 KiB page requirement](design/16k-page-requirement.md),
  [GPU memory budget](design/gpu-memory-budget.md),
  [venus ring idle wakeups](design/venus-ring-idle-wakeups.md).
- [Runtime display resize](design/runtime-display-resize.md) — shipped.
- [Debug port](design/debug-port.md) — a guest reads the host build and launch facts from
  `/dev/virtio-ports/org.limina.debug.0`, stock tools only; answers off by default (the
  `debug-port` lever); shipped.
- [M6 dynamic memory](design/m6-dynamic-memory.md) — shipped.
- [M7 USB passthrough](design/m7-usb-passthrough.md) — mock shipped; real-device
  capture rides the [privileged helper](design/privileged-helper.md) (deferred).
- [M9 suspend/resume + VM snapshots](design/m9-suspend-resume.md) — designed, not started.
- [M10 multiple disks](design/m10-multiple-disks.md) — shipped.
- [Firmware and ACPI](design/firmware-and-acpi.md) — Cardea, our Rust UEFI firmware, and ACPI
  for the guest (the default machine).
- [Multi-VM networking](design/multi-vm-networking.md) — vmnet shared by default, a per-VM `limina-netd` as the VPN-proof fallback, bridged onto a host interface per VM; networks as objects still to come.
- [VM definitions & persistence](design/vm-definitions.md) — the per-VM config model;
  Phase 1 + the control-center UI shipped (`.liminavm` bundles, `limina create/start/
  ls/stop/rm`, bare `limina` opens the VM library window).
- [Distribution & updates](design/distribution.md) — signing, notarization,
  updates, guest-tools delivery.
- [In-crate checkers](design/in-crate-checkers.md) — Kani, loom, Miri, cargo-fuzz and a
  sabotage sweep for what the HVF suite cannot state; phases 1–4 landed.

## Reviews and disciplines

- [Disciplines](disciplines.md) — how we fix, test and claim things, here and in virglrs, Cardea and
  janus.
- [Design reviews](reviews/README.md) — the process: three focuses, a second agent that tries to
  refute, and what the owner decides.
- [Risky patterns](reviews/risky-patterns.md) — shapes that have cost limina real bugs.
- [Deliberate exceptions](reviews/exceptions.md) — what we do differently on purpose, and what pins
  it.
- [2026-07-01 full review](reviews/2026-07-01-full-review.md) — VMM design/implementation,
  per-patch upstreamability triage of all carried series, plans/risks; feeds the
  upstreaming effort.

## Forks and upstreaming

- [Fork migration](upstreaming/fork-migration.md) — how a dependency moves onto a liminavm fork.
- [Accepting the weekly fork rebases](upstreaming/fork-rebase-acceptance.md) — review, fix,
  test and push the `[auto-rebase]` PRs.
- [Ledger](upstreaming/ledger/README.md) — per-patch upstreaming verdicts.

## Guest images & tiers

- [images.md](images.md) — the source of truth for the Fedora guest disk images we develop and
  test against: what each is, which tier it exercises, pristine-vs-modified, and how it's produced.
- [graphics.md](graphics.md) — the tier ladder as shipped (software-2D / vrend GL / venus
  Vulkan), what each tier requires of the guest, and where the stock floor currently breaks.
- [UI test plan](ui-test-plan.md) — the control center and VM lifecycle checks an agent runs
  by itself on a scratch library: driving the window, and the guest-side oracle for each check.
- [Hardening backlog](hardening-backlog.md) — "finish what's shipped" ledger.
- [Parallels migration runbook](dogfooding-parallels-migration.md).

## Roadmap

- [roadmap.md](roadmap.md) — the milestone plan (M1 boot → M17 video): what each
  milestone established and what it still owes.
