# limina — project guide

This is the project guide for everyone working in this tree, human or coding agent.
It cites only files in this repository. Conventions that
are specific to one agent harness live outside it: Claude Code's are in
`docs/claude-code.md`.

## What this is

limina is a native macOS app (Apple Silicon) that runs **Linux** desktop guests on
**libkrun + Hypervisor.framework**, built in Rust, aiming to **replace Parallels**.
First milestone: boot a local stock Fedora image to a usable desktop (current family, for the
test images and the dogfood guest: **F45**; canonical image inventory in `docs/images.md`).

Target features (most deferrable; all must be considered in the design from the
start): great 3D acceleration, first-class fullscreen, mouse capture, macOS
key-combo capture, customizable keybindings + keyboard-layout remap (swap
Command/Option), clipboard sharing, USB passthrough, NAT + bridged networking,
low host+guest memory overhead, and **dynamic memory** (give the VM a `min..max`
range; it takes/returns RAM via ballooning).

## The core tenet: we own and may patch the entire stack

This is the most important thing to internalize. **limina is not a thin wrapper over
fixed dependencies.** We are willing to fork, patch, and rebuild *any* layer to get
the behavior we want, and the design should reach for that lever whenever it's the
right tool — not treat upstream as immutable:

- **libkrun** — **fork model**: `third_party/libkrun` is a clone
  of `github.com/liminavm/libkrun` (`limina` branch; upstream moved to
  `github.com/libkrun/libkrun`), pinned by `third_party/manifest.toml`. **The branch IS the
  delta — `patches/libkrun/` is a tombstone and `scripts/apply-libkrun-patches.sh` is gone.**
  We add devices, APIs, and behavior it lacks (e.g. software 2D scanout for GL-less hosts
  [shipped], balloon target/inflate control, runtime display resize, zero-copy scanout,
  snapshot/restore machinery, an emulated xHCI controller + USB gadgets). To change libkrun:
  commit on the fork's `limina` branch, push, update the manifest rev; tag before every
  branch rewrite. Audit status: `docs/upstreaming/ledger/libkrun.md`. The weekly
  `[auto-rebase]` PRs in the forks are accepted by the procedure in
  `docs/upstreaming/fork-rebase-acceptance.md`.
  - **`cargo xtask vendor`** is the one-command bootstrap: it recreates every gitignored
    `third_party/` source tree. **Every dep is on the fork model**: clone our fork under github.com/liminavm and check out the
    rev pinned in the committed `third_party/manifest.toml` — the fork's `limina` branch IS the
    delta, no patch series; `main`/`master` tracks upstream; tag-before-rebase keeps every
    pinned rev reachable. The `patches/**` dirs are tombstones (`patches/mesa/` is
    reference-only queue material). A dep marked `heavy = true` (the kernel — multi-GB, never
    built on this host) is **skipped unless `--heavy`**. Run it once after a fresh clone,
    before `cargo build` / `scripts/test-boot.sh`.
  - **Pins can lead pushes.** Commit the rev a fork *will* be at; until it is pushed,
    `third_party/manifest.local.toml` (never committed) points builds at local trees —
    `source = <path>` fetches the pin from a local repo, `checkout = <path>` builds a tree as it
    stands. The pre-push hook (`cargo xtask pins --check`) refuses to publish a limina commit
    whose pins no remote carries; `cargo xtask pins` prints the fork pushes, in order. Read pins
    only through `scripts/lib/manifest.sh` / `xtask/src/manifest.rs`, never a fresh awk.
    Recipe: `docs/dev-onboarding.md` §1.
  - **Worktrees: `cargo xtask worktree new <name>`** (`init` inside one made by hand, `rm` to
    remove). Forks become worktrees of main's clones detached at the pin, so unpushed commits are
    visible; images, trace fixtures, venv and the Mesa image are shared; `target/` is per
    worktree. **Act on its closing `MISSING` lines at once** (main usually has no `target/` to
    clone the firmware and test guest from) — not when `cargo xtask app` or the suite trips on them.
- **Cardea (the guest's UEFI firmware)** — ours outright: a Rust UEFI implementation
  (`github.com/liminavm/cardea`, MIT), pinned by `[cardea]` in `third_party/manifest.toml` and
  vendored at `third_party/cardea`. `scripts/build-firmware.sh` (`cargo xtask firmware`) builds it
  natively into `target/firmware/efi.fd` with limina's logo (`assets/firmware/logo.bmp`);
  `DEBUG=1` writes `efi.debug.fd`, which logs on the serial line. That one image is what EFI boots,
  the app and the suite use (`LIMINA_FIRMWARE` overrides; there is no fallback firmware), and its
  `efi.fd.rev` must match the pin or `test-boot.sh` and `build-app.sh` refuse it. Cardea carries its
  own working rules in its `CLAUDE.md` (the hostile loader, the sabotage sweep, fallible
  allocation). The plan behind it: `docs/design/firmware-and-acpi.md`.
- **imago** (libkrun's virtio-blk storage backend, a crates.io dep) — **fork model** (the pilot):
  `third_party/imago` is a clone of `github.com/liminavm/imago` (`limina` branch, default; upstream
  is gitlab.com/hreitz/imago), pinned by `third_party/manifest.toml` and overridden via
  `[patch.crates-io]` in the **root `Cargo.toml`** (the workspace root builds the graph). Our delta:
  a tail-reaching discard punch-holes instead of truncating the backing file (the truncate shrank a
  fixed-capacity virtio-blk device across a reboot — see `spikes/m10-disk-durability/`), plus a
  vm-memory pin to the stack's ^0.17. To change imago: commit on the fork's `limina` branch, push,
  update the manifest rev. Audit status: `docs/upstreaming/ledger/imago.md`.
- **virglrs** — **THE host GPU renderer**, for both accelerated tiers: venus (Vulkan→KosmicKrisp)
  and vrend (GL via zink-on-KK). `github.com/liminavm/virglrs`, ours outright rather than a fork,
  pinned by `third_party/manifest.toml` and consumed by rutabaga as a **Rust crate** — see the
  compiled-in bullet under *Working conventions*. It pins its own dependencies, including the C
  virglrenderer it generates format tables from and records goldens against, so limina pins
  virglrs and nothing underneath it.
- **virglrenderer (the C)** — no longer limina's concern. `github.com/liminavm/virglrenderer`'s
  `limina` branch still carries our macOS/venus enablement, IOSurface scanout, the snapshot
  journal and the vrend/vkr fixes, and is where upstreaming work happens; it is pinned and
  vendored by virglrs, not here. Audit status: `docs/upstreaming/ledger/virglrenderer.md`.
  **rutabaga** — the Apple blob `get_map_ptr` delta lives in libkrun's rutabaga against upstream's
  resource_map API.
- **Mesa — two builds, one fork.** `github.com/liminavm/mesa` (upstream:
  `gitlab.freedesktop.org/mesa/mesa`) holds both, on separate branches:
  - **`limina-kk`** — the **host** KosmicKrisp + zink-on-KK build (`patches/kosmickrisp/` is a
    tombstone). Lives at `/Volumes/mesa-cs/mesa` on a case-sensitive sparse
    image (Mesa won't build on a case-insensitive FS), so it is **not** vendored by
    `cargo xtask vendor` — `third_party/manifest.toml` records which rev the checkout should be on,
    and `scripts/ensure-mesa-cs.sh` only mounts the image.
  - **`metal-native-context`** (`[kosmickrisp-guest]`) — the **guest** GPU drivers: the host KK
    branch plus guest-only commits (venus, virgl, zink, EGL, video), at
    `/Volumes/mesa-cs/mesa-metal-guest`. The guest keeps its distro's Mesa; this branch is built
    once for every distro as limina's **vendor drivers** (`scripts/build-gpu-drivers.sh`,
    `-Dlimina-vendor=true`), packaged with the DKMS virtio-gpu module by
    `scripts/package-gpu-drivers.sh` and installed under `/opt/limina/<wire>/` by
    `guest/gpu-drivers/install.sh`. They drive **every** virtio-gpu: GL is zink on KosmicKrisp over
    a limina (Metal) transport, our virgl elsewhere; Vulkan is KosmicKrisp on the transport, our
    venus otherwise; VA-API is our virgl driver with H.264/HEVC. GLX clients under Xwayland and
    Flatpaks stay on the distro's Mesa. Design: `docs/design/metal-transport-delivery.md`; audit
    status: `docs/upstreaming/ledger/kosmickrisp-guest.md`.

  Always check *which branch* a mesa change targets — host `limina-kk` vs guest
  `metal-native-context`.
- **The guest Linux kernel** — **fork model**: `github.com/liminavm/linux` (a fork of
  `gregkh/linux`, the stable-tree mirror — stable point releases don't exist in `torvalds/linux`),
  branch `limina`, pinned by `third_party/manifest.toml`. Our changes ARE the commits on that
  branch; there is no `patches/linux/` any more. The enhanced kernel RPM builds the pinned rev
  directly (`scripts/provision/fedora/build-kernel-rpm.sh`); the *test* kernels, built at other
  upstream tags, consume a derived series from `scripts/export-linux-patches.sh`. The one patch
  that left the series lives with its only consumer, `guest/virtio-gpu-dkms/` (stock-4k venus —
  read that README before resurrecting it). We control this tier: we can change
  its config (page size, drivers), carry kernel patches, or **build entirely new
  kernel features** when that's the cleanest fix (e.g. host-page-aware free-page
  reporting for the 16 KiB-host / 4 KiB-guest mismatch). Both boot paths
  (libkrunfw's bundled `linux-6.12.x`, and Fedora's own kernel on the EFI path) are
  fair game — but the stock-distro kernel must always still **boot** (degraded is
  OK; see the two-tier guarantee below). A custom kernel is an upgrade, not a
  requirement.
- **Custom guest drivers and a guest agent** (`limina-agent`) — ours to write.

"The sky is the limit; we have the sources and can try things out." When a problem
looks like a wall, check whether owning the source turns it into a menu. Prefer the
*smallest* change that works (host-side > guest-config > guest-patch > new device),
but don't rule out the deep fix — and keep patches minimal and **upstreamable**
(mechanism in the dependency, policy in limina) so we can carry them cheaply and give
them back.

### Two-tier guarantee: stock-compatible baseline + enhanced custom tier

This is a hard design constraint, not a preference. limina must always support **two
tiers**, and nothing in our design may collapse them into one:

1. **Stock baseline (compatibility floor).** limina must *always* be able to boot an
   **unmodified stock distro** (Fedora's own kernel, stock Mesa, no limina guest
   components) on **upstream-shaped libkrun**. This is allowed to be **degraded** —
   lower 3D perf, no dynamic memory, no USB, no clipboard, software fallbacks —
   but it must **boot and be usable**. We never make a stock guest *fail to run*;
   missing limina enhancements degrade gracefully, they don't break the VM.
2. **Enhanced tier (full experience).** Installing our **custom kernel / drivers /
   guest agent** (and running our patched libkrun) **restores/unlocks** full
   performance and features — 16 KiB pages, host-page-aware ballooning, accelerated
   3D, USB, clipboard, dynamic display, etc. Enhancements are *additive*: they layer
   on top of the baseline, they are not a precondition for it.

Concretely: **we are bound to neither Fedora's stock kernel nor libkrun's defaults**
— krun config/defaults are just configuration management for our work, ours to set.
But every feature should be designed with a stock-guest fallback path, and a guest
that hasn't installed our components must still come up. Custom kernel/drivers/agent
are the *upgrade*, never the *entry fee*. (Example: dynamic memory uses
`MADV_FREE_REUSABLE` + host-side coalescing so it does *something* on a stock 4 KiB
Fedora kernel; a 16 KiB / host-page-aware-reporting custom kernel makes it optimal.)

Two refinements that are easy to forget:

- **Detect capabilities granularly and additively, not as one tier switch.** A guest may
  have *some*, *all*, or *none* of the enhanced pieces (16k kernel, GPU drivers, limina-agent,
  virtiofs, clipboard backend, …), and **partial states are normal** (a guest mid-upgrade,
  or one that only installed part). Take advantage of whatever is present — light up each
  feature when *its own* prerequisite is there — rather than gating everything on a monolithic
  "enhanced vs stock" flag. The host/control-plane must tolerate any mix.
- **The basic tier is the bootstrap substrate — required, not merely valid.** A fresh install
  *starts* as a basic guest, and the enhanced components are delivered *into* it from there. So
  "basic must just work" is the prerequisite the whole upgrade path stands on: the installer /
  delivery mechanism runs **in the basic guest, before any enhanced components exist**, and so
  **must not depend on the very things it installs** (it can't require the 16k kernel, venus, or
  a custom driver to deliver them). There is a minimal bootstrap floor — enough to *receive and
  apply* enhancements (plain networking or virtiofs + a way to run the installer) — that lives in,
  or is trivially installable onto, the stock tier; everything richer layers on per-feature, in
  whatever order the components land.

## High-level architecture decisions (the load-bearing ones)

- **Raw HVF via libkrun, NOT Apple Virtualization.framework.** Vz is a black box
  and forbids the custom devices/USB/ballooning/agents that are limina's whole point.
- **The VMM runs in a dedicated process, started by launchd.** `krun_start_enter` loops
  forever and the guest's PSCI SYSTEM_OFF tears the *whole process* down; the AppKit UI
  process must survive and supervise it (over vsock + the shutdown eventfd). It is *not* the
  UI's child: macOS Game Mode clamps an app's whole process tree, so the supervisor has a
  launchd job start it and hands its fds over Mach (`crates/limina-launch`).
- **Native AppKit/Metal front-end** (NSWindow + CAMetalLayer, NSEvent → evdev),
  not the GTK/SDL example backends (those are milestone crutches only).
- **Mechanism in libkrun, policy in limina.** Keep our libkrun patches small and
  upstreamable; behavior (keymap, balloon/PSI policy, etc.) lives in the app.
- **A single multiplexed vsock control plane + a `limina-agent`** in the guest is the
  channel for clipboard, dynamic display resize, memory-pressure reporting,
  time sync, and lifecycle.

See `docs/research/00-overview.md` for the full picture, `docs/graphics.md` for the whole
render/present stack (tier ladder, scanout, pitfalls, open items), **`docs/input-and-windows.md`
for the whole windows/pointer/keyboard stack** (windows vs slots, the five coordinate spaces,
captured vs uncaptured pointer, the fullscreen grab, the notch — read it before touching
`crates/limina/src/window/`), and `docs/roadmap.md` for the milestone plan (M1 boot → M17
video). `docs/research/GAPS-and-verification.md` tracks claims still needing verification.

## Working conventions (learned the hard way)

- **Verify against real source, not memory or summaries.** Every non-obvious claim
  about libkrun/deps in the docs carries a `path:line` citation into `third_party/`.
  Keep doing that. The research clones are in `third_party/` (gitignored).
- **`cargo xtask <cmd>` is the one-command surface** (M11, `xtask/src/main.rs`; `cargo xtask
  --help` lists everything): `setup` (fresh-clone bootstrap = vendor + git hooks), `vendor`
  (materialize `third_party/`), `build`/`sign` (make a runnable, codesigned worker + venus
  link-check), `test` (the full HVF boot suite — see below), `run --disk <enhanced.raw>` (boot
  EFI+venus in a window), `app`/`bundle` (package — **`app` also parks its `.dmg` with every
  dependency hash in `~/Projects/LiminaParkingLot`; that `INDEX.md` is what answers "which build
  is this?"**). Each just shells out to the tested `scripts/`,
  which stay the source of truth — reach for the command, fall back to the script it wraps only
  when you need a flag it doesn't expose. New onboarding lives in `docs/dev-onboarding.md`.
- **Full validation = `cargo xtask test` (= `scripts/test-boot.sh`, sets `LIMINA_HVF_TESTS=1`).**
  This is the go-to "did I break anything" command: it builds, codesigns the worker, and runs the
  real boot tests against HVF (`limina` → `limina-vmm` → guest). A plain `cargo test`
  deliberately **skips** the HVF tests (no codesign / sandbox) — green there means
  almost nothing for boot behavior, so always run the full suite before
  declaring something works. It touches `hv_vm_*`, so it runs only outside any tool sandbox
  (`docs/claude-code.md`) and with a codesigned worker. The harness runs the pre-built binaries in
  `target/debug/`, which `cargo test -p limina-test` does not rebuild: an A/B of shipped behaviour
  must rebuild and re-codesign between arms.
  - **It takes ~38 min. THE one way to run or wait on it is `scripts/run-suite.sh`** — run
    `scripts/run-suite.sh <log>` as a *backgrounded task* (its completion IS the suite's, with
    the suite's real exit code, and it ends by printing the verdict lines), or attach to a run
    already live with `scripts/run-suite.sh --wait <log> [pid]`. Never `nohup cargo xtask test &`
    and never hand-roll a kill-0/grep wait: the nohup launch returns **exit 0 seconds after
    launch** (the backgrounding shell's status, not the suite's) and reads exactly like a green
    suite (a false green nearly shipped that way). The verdict is the log's
    `Summary`/`FAILED` lines, which the script prints; a log with no Summary line is a failure,
    not a pass. The script also refuses to start while another run is live.
    **The suite runs detached by default** (its own session, orphaned to init), so the thing you
    backgrounded is only a *waiter*: an agent harness that reaps it does not kill the run
    (one reaped a run as "low on memory" with ~10 GB free, 29 minutes in). The launch banner names the suite's pid up front; re-attach with
    `scripts/run-suite.sh --wait <log> <pid>` rather than starting over. Both halves are needed
    and neither substitutes for the other: setsid defeats a process-group kill, the double fork
    defeats a walk of the child tree. `--attached` restores the old in-process behaviour.
  - **Bundle, then let the user poke, and only then start the suite.** Cut the app first
    (`cargo xtask app`) whenever the change is one the user will want to try — do it as a matter
    of course, not only when asked. Hand a human `app`'s output, never `xtask bundle`'s: that one
    is a launch-path smoke test, debug and ad-hoc signed, and lives at `target/Limina-smoke.app`.
    Then wait for their hands-on verdict before starting the run: poking finds what the suite
    cannot (it is the only oracle for how a real browser or desktop behaves), and what it finds
    usually means another commit, which would invalidate the run
    anyway. A suite started too early spends 38 minutes proving a tree we are about to change.
    Bisecting a regression later is cheap; a wasted run is not.
  - **Every change also runs the UI test plan, `docs/ui-test-plan.md`** — big or small, it is part
    of "did I break anything", beside the suite. Run it **before** the suite, alongside the user's
    poke: what it finds means another commit, like a poke's, and it boots VMs and builds, which
    must not overlap a suite run. Report its Undecided checks to the user rather than passing them.
  - **Every `cargo xtask app` parks its image, with provenance, in `~/Projects/LiminaParkingLot`.**
    `scripts/park-bundle.sh` (called by `build-app.sh`) copies the `.dmg` there as
    `Limina-<YYYY-MM-DD>-<n>.dmg`, `n` from 0 per day, and appends the revisions it was built
    from to `INDEX.md`. **The bundle knows only its parked name**: the name is reserved before
    signing and stamped in, and a running bundle reports it as `limina_bundle` (plus its
    `limina_cdhash`) in its identity — so "which build is this?" is answered by looking that
    name up in `INDEX.md`, a week later, which is exactly when it gets asked. Hashes come from each
    checkout's `HEAD`, **never from `third_party/manifest.toml`**: the manifest says what a tree
    *should* be on, and the two disagreed three times in two days. Both mesa trees live on
    `/Volumes/mesa-cs`, outside `third_party/`, and are recorded too. It annotates rather than
    refuses — a dirty-tree bundle is a normal thing to hand someone, and blocking it would mean
    the interesting builds are the ones missing from the index.
  - **Never `cargo build` (or `git commit` — the pre-commit hook runs clippy) while the suite is
    running**; a concurrent build relinks the binaries under the running tests. Hold commits until
    it finishes, or use `--no-verify` deliberately for a docs-only change. (A `--release` bundle
    build does not touch the debug binaries the suite drives, so it is survivable — but the lock
    contention and the risk of getting the profile wrong make it not worth doing anyway.)
  - **Do not kill stray `limina-vmm` processes without confirming they are yours.** Other sessions
    run VMs on this host. Match on something unique to your own run (the disk path), and confirm
    with a full, untruncated `ps -o pid,lstart,command -p <pid>` *before* the kill — a truncated
    listing hid `--cpus 8 --ram-mib 12288` once and killed the shared build VM.
- **The renderer is compiled in, not loaded.** rutabaga depends on the `virglrs` crate at
  `third_party/virglrs`, materialized by `cargo xtask vendor`, so there is no `libvirglrenderer`
  to load and no prefix to point at: `LIMINA_VIRGL_PREFIX`, `check-virgl-link.sh` and the
  pkg-config steering in `crates/limina-vmm/build.rs` are all gone. A path dependency and not a
  git one, because virglrs generates code from a C tree its own `scripts/vendor.sh` fetches, and
  a cargo git checkout has no step that could run it.
  To debug venus host init, run with `RUST_LOG=debug` (the long-lived processes default to `info`,
  `warn` in a release build marked `LIMINA_RELEASE_BUILD=1`, and honor `RUST_LOG` — `RUST_LOG=limina_vmm=debug` for just the worker, `RUST_LOG=trace` adds
  the per-frame GPU present DIAGs `[FLUSH2]`/`[FENCEPRESENT]`).
- **fmt + clippy stay clean.** A pre-commit hook (`.githooks/pre-commit`, enabled via
  `scripts/setup-hooks.sh` → `core.hooksPath`) runs `cargo fmt --check` on every workspace
  we own and `cargo clippy --workspace -- -D warnings` on the shipped code (+ the guest at
  its `aarch64-unknown-linux-musl` target). It never touches `third_party/`. Run
  `scripts/setup-hooks.sh` once per clone; bypass a commit with `--no-verify` only in a
  pinch.
  - **Every crate we own is edition 2024, matching libkrun's — but format each tree from
    inside it.** rustfmt's style follows the *package's* edition, so a 2021/2024 split across
    trees silently produced two different formattings of the same code. `cargo fmt` at the
    limina root does not reach `third_party/`: format libkrun by running `cargo fmt` inside
    `third_party/libkrun`, which pins `style_edition` in its own `rustfmt.toml` and carries its
    own pre-commit hook (`.githooks/libkrun/`, wired into the clone by `cargo xtask vendor`).
    Never format a `third_party/` file with a bare `rustfmt <file>` — that defaults to the 2015
    style and is how the drift got in.
- **Fix bugs RED-first.** Every bug fix starts with a failing test that reproduces it,
  then the fix turns it green. Tests drive the *shipped binaries* (`limina` → `limina-vmm`),
  not libkrun internals — the harness is `crates/limina-test`. See the testing section in
  `docs/roadmap.md` for the L0/L1/L2 layers.
- **How we fix, test and claim things is in `docs/disciplines.md`**, shared with virglrs, Cardea and
  janus. A milestone or large piece of work ends with a design review (`docs/reviews/README.md`);
  read `docs/reviews/risky-patterns.md` before a change that touches the guest boundary, a
  snapshot, fences or shared buffers, and record a deliberate difference in
  `docs/reviews/exceptions.md`.
- **Spikes prove the risky assumptions.** Standalone experiments live in `spikes/`
  with a `RESULTS.md` (source kept, build artifacts gitignored). When a finding
  drives an architecture decision, measure it before committing to it. **Read the
  numbers before writing the conclusion** — we have inverted a finding by writing
  from expectation; don't repeat it.
- **Re-confirm OS-specific behavior** on the shipping macOS version; HVF/`madvise`
  semantics vary by release.
- **Commit early and often for bisectability**, but only meaningful commits — the
  user has authorized committing without asking. End commit messages with the
  `Co-Authored-By` trailer.
- **Stage files individually. NEVER `git add -A` / `git add .` / `git add -u` at the repo
  root.** The working tree routinely holds multi-gigabyte untracked disk images and their
  `.bak` snapshots, half-built spike binaries, and scratch notes — a blanket add sweeps them
  in (it once stalled commits for minutes staging ~27 GB of image backups), and the next
  not-yet-ignored artifact is always invisible to `.gitignore`. Name the paths you actually changed:
  `git add crates/limina/src/window/mod.rs docs/design/foo.md`. Run `git status --short`
  first and `git diff --cached --stat` before committing — if the file count or the diff
  size surprises you, something got swept in. A scoped `git add -A <dir>` is acceptable only
  when you have just looked at `git status` for that directory and every entry belongs.
- **When guest components change, refresh the deliverables AND the enhanced images.** Any
  rebuild of a guest-side component (16k kernel, GPU drivers, limina-agent,
  limina-agent-session; guest Mesa and mutter are stock) must flow into
  (a) the guest-tools payload (`scripts/package-enhanced.sh <rNN>`; recipe in `docs/images.md`
  §Delivery) and (b) an
  `install-enhanced.sh` pass over the enhanced-tier images (`enhanced.raw` /
  `enhanced.test.raw` / `enhanced.synoik.raw` / `enhanced.kde.raw`) — `scripts/provision/deliver-payload.sh
  <payload> <image>...` does that pass (backup, boot, install, verify, poweroff) — then update
  `docs/images.md` §Component versions. A stale image makes every "identical" local repro of a
  dogfood crash silently run a guest deliveries behind the deployed one.
- **Never modify the user's dogfood Mac (dogfood-mac) or its dogfood-guest guest without an
  explicit request.** The dogfood-guest VM is the user's main Linux dev environment,
  so guest mutations (RPM installs, service/session restarts, config
  edits, reboots) count too, not just host-side changes. Read-only ssh diagnostics on
  both are fine; installing/replacing the .app, starting/stopping/rebooting the VM, or
  editing config is theirs to do unless they ask for that specific action. Mutating
  repro work belongs on local clones on the dev Mac instead.
- **Keepable artifacts go in the repo, NOT `/tmp`.** Debug scripts, probes, oracles, and
  notes we'll want again belong under `spikes/` (or the relevant crate), committed. `/tmp`
  is only for genuinely throwaway scratch and transient runtime deploy dirs — it gets wiped
  and the work is lost. When the source we instrument lives in gitignored `third_party/`,
  save the change as a `*.patch` in the repo (e.g. `spikes/archive/moltenvk/mvk-instrument.patch`).

### Debugging discipline: verify premises, verify pixels, instrument what we own

The fixes that mattered came not from cleverness but from refusing to trust anything we hadn't
directly observed.

- **Enumerate and verify premises before you deep-dive.** List the assumptions a bug "obviously"
  rests on, then prove each one empirically — don't inherit them. We twice built on false premises
  ("the present pipe is broken", "glmark2 18/18 means GL renders") and burned hours; the cheap check
  up front would have saved them. When you catch yourself reasoning *from* a premise, stop and test it.
- **A scary warning is a LEAD, not a cause.** We nearly "fixed" two non-bugs by reasoning from a log
  line (`depth_clip_enable`, then `primitive restart`). Before acting on a warning, read its emission
  site in the (owned) source to see whether it's even fatal — then confirm by observation. Never
  conclude from the message text alone.
- **"Out of memory" in the graphics stack is almost never about memory.** `VK_ERROR_OUT_OF_HOST_MEMORY`,
  `ENOMEM`, and `ResourceCreateBlob -> ComponentError(-1)` are the *one* error code the venus transport
  has for "could not get a buffer" — `vn_call_*` returns OOM whenever `vn_ring_get_command_reply` is
  NULL, whatever the reason. Three incidents, three unrelated causes, no RAM shortage in any:
  a poisoned context from a slow ring wait, a host address-space leak (vm regions
  3.5k→23.6k, RSS flat), and launchd's 256-fd limit on Dock-launched apps. Note the last two shared
  an identical downstream signature, so it is a *symptom class*, never a diagnosis. Ask **what refused
  the allocation** — read the host worker log at the timestamp of the guest symptom (the cause is
  usually an earlier, different line there) and check the exhaustible resource that isn't RAM
  (vm regions, fds, mappings). Consider real memory pressure last.
- **Pixel-verify; proxies lie.** FPS counters, "no GL error", "18/18 scenes", exit-0 — none prove
  anything actually rendered. Read the real pixels: the IOSurface scanout via
  `spikes/venus-draw-probe/iosdump.swift` (cross-process, any global IOSurface id), or the window
  capture (`LIMINA_WINDOW_CAPTURE`). NOT `glReadPixels` (it reads back black). When only a human can see
  the window, ask the user to eyeball — and allow that they're human and may be slow to look.
- **Instrument the stack you own.** When behavior is opaque, a few `fprintf`s in the dependency
  (the host Vulkan driver / virglrenderer / libkrun) beat any amount of outside-in guessing. The
  instrumented host Vulkan driver, loaded into the worker via `VK_ICD_FILENAMES`, is what turned
  "venus renders black" from open theories into one fact: the vertex buffer the GPU fetches is
  all-zero. (That oracle was an instrumented MoltenVK, archived under `spikes/archive/moltenvk/`;
  **KosmicKrisp is the one supported backend** — instrument KK the same way.) Keep such oracles in the repo; they pay off repeatedly.
- **Isolate with a minimal vehicle, then reason to rule out the innocent explanation.** `tri.c` (a
  textureless, self-contained draw) had no confounders, so its result was decisive. And when an
  observation has a benign alternative ("the buffer's zero only because a copy hasn't run yet"), kill
  it with logic (the render is black ⟹ the GPU read zeros *at execution*) rather than assuming.
- **Verify the fix is actually LOADED before judging it — at the path the process maps.** A
  half-installed fix once read as a regression: the load-bearing library sat inert at a path the
  process never mapped, while a *different* piece of the fix kept logging and made the install look
  alive. A sub-oracle proving one piece is loaded proves nothing about the load-bearing piece: check
  the artifact itself (mtime/size at the path in `/proc/PID/maps`).
- **Identical A/B results across many configs mean the differential isn't reaching the system under
  test — stop toggling and re-verify the baseline.** Five "exonerations" in a row (private API, D24S8
  emu, sampler fix, clipped redraws, stock-vs-fixed mutter) all returned pixel-identical damage
  because every one of them ran the same unmitigated stack. Invariance is a smell, not a verdict.
- **The user's episodic memory and the session transcripts are oracles.** "I could not reproduce it
  at any point" falsified a comfortable no-regression theory, and grepping the transcript for the
  verified moment recovered the exact working install commands. Reconstructing ground truth from
  records beats re-deriving it with boot cycles.

### Environment quirks

- Host: Apple M1 Max, 32 GB, arm64, **16 KiB host pages**. Measured 2026-09-22: macOS 26.6.2,
  Xcode 27.0 / clang 21, Rust 1.98 — check `sw_vers`/`rustc --version` rather than trusting this. Homebrew already has the whole VM stack
  (libkrun, krunkit, libkrunfw, virglrenderer, molten-vk, vulkan-loader,
  libusb, qemu, cmake/meson/ninja).
- Anything touching `hv_vm_*` must be codesigned with `com.apple.security.hypervisor` (see
  `spikes/balloon-madvise/hv.entitlements`). Agent harnesses that sandbox shell commands
  (no network, no writes outside the repo) must lift the sandbox for `git`, network, spike
  builds, and every HVF run; how to do that in Claude Code is in `docs/claude-code.md`.
- The big disk images (`*.raw`, `*.raw.xz`) and `third_party/` are gitignored.
- **DEFAULT way to boot/validate an image (windowed venus desktop): EFI + venus.**
  **`cargo xtask run --disk <enhanced.raw>`** is the one-command form — it builds+signs the worker,
  mounts `/Volumes/mesa-cs`, then hands off to `spikes/venus-draw-probe/boot-enhanced-efi-kk.sh`
  (`LIMINA_DISK=<enhanced.raw> …` directly is the same thing). It boots the guest's
  **own installed kernel** through our firmware → GRUB → BLS entry, **enforcing** (never stamps
  `/.autorelabel`), coexist venus (3D + software-2D) on KosmicKrisp, `--window --net`. This tests the
  image exactly as it really runs. venus and EFI boot have worked for a long time — **reach for this
  first.** `--no-net`/`--cpus`/`--ram-mib` and trailing `-- <extra limina flags>` map to the script's
  `LIMINA_NET`/`LIMINA_CPUS`/`LIMINA_RAM_MIB`/`LIMINA_EXTRA_ARGS`; the disk boots **in place**, so
  clone it first to keep it pristine — `cp -c` makes that free (APFS CoW, instant, no space).
  **A VM already running (dogfood included) can open them without a restart**: `limina debug <vm>`
  or the window's Debug menu (`docs/dev-onboarding.md` §3). **Always boot a poke VM with the
  debug channels already open**:
  `RUST_LOG=warn,limina=info,krun::vmm=info,krun_devices=info`, `LIMINA_POINTER_WIRE_TRACE=1`, and
  `LIMINA_WINDOW_CAPTURE=<file>.png` (add the subsystem's own trace, e.g. `LIMINA_DISPLAY_TRACE`)
  so an incident caught in passing is already recorded. **Keep the bare leading `warn`.** A
  directive list with no bare level filters every unlisted crate to *off*, not to its default — so
  the once-standard `RUST_LOG=limina=info` silences `krun_devices` (the whole virtio-gpu device:
  `[SUBMIT3D]`, `[CMDSTREAM]`, `LIMINA_GPU_TRACE`, and all ~14 `gpu restore:` replay-failure sites)
  **even at `error!`**. That is how a snapshot-restore run read as "the host rejects the guest's 3D
  submissions silently" when the host was in fact naming the reason and being muted.
  `LIMINA_WINDOW_CAPTURE` is a **single PNG file path, not a directory** — the presented scanout is
  written there at most once a second and overwritten (`LIMINA_WINDOW_CAPTURE_INTERVAL_MS`), so a
  session always ends holding a recent frame,
  and it needs no Screen Recording permission. Point it somewhere durable — a visual symptom is the
  one kind that cannot be reconstructed from a log afterwards. Most of what we chase is intermittent
  and shows up while doing something else; a boot without the channels turns a sighting into a
  re-run, and some sightings do not come back. Development and dogfood builds already log `info`;
  a release build (`LIMINA_RELEASE_BUILD=1`) defaults to `warn`, where the lines that explain a
  symptom (`display: the guest reports its monitors as …`) are absent unless asked for. Both
  streams land in the worker log the boot vehicle names.
  The script sets all the host KK/zink env (VK_ICD_FILENAMES →
  KosmicKrisp + the zink-on-KK DYLD/Mesa selectors); a *bare* `target/debug/limina --window` with
  NONE of that env **aborts on GPU init** (`Couldn't open libEGL.dylib` → SIGABRT) — that's the
  missing env, **not** a coexist problem, and **not** a reason to fall back to software-2D.
  - **Verifying which driver is live.** Vulkan needs no session env: the loader reads our ICD
    (`/etc/vulkan/icd.d/limina-venus.json`) from any shell, ssh included, so `vulkaninfo --summary`
    names the device anywhere — our venus marks its driverInfo `(limina)`, and with the Metal
    transport KosmicKrisp is the first device; a venus *without* `(limina)` is the distro's (a stock
    guest, or the vendor drivers missing). GL: `eglinfo -B` shows virgl, or zink on KosmicKrisp with
    the transport. VA-API is the one env-dependent piece (`LIBVA_DRIVERS_PATH` from
    `/etc/environment.d/90-limina-va.conf`): an empty or distro `vainfo` over ssh means "check
    `$LIBVA_DRIVERS_PATH`", not "the driver is broken". The host-side tell: active `Mesa:` GL errors
    in the worker log mean the guest **is** rendering. Full picture: `docs/graphics.md`.
  - **FRINGE — `--kernel` injection** (`spikes/venus-draw-probe/boot-seated-kk.sh`,
    `scripts/run-venus-window.sh`): direct-boots an *external* `Image-16k` with `selinux=0`, bypassing
    the guest's GRUB and SELinux. Use **only** when you need a deterministic test kernel (only the
    `enhanced_fedora_from_env` L2 tests still do, for the 16k-kernel-on-stock-userspace mix) or are
    debugging kernel/early-boot itself — NOT for normal image validation, and not "because venus
    needs it" (EFI+venus works). Don't reach for it by habit.
  - **FRINGE — `--gpu-software-2d`**: ONLY when software-2D is the explicit subject (the capture oracle
    / a GPU-less host), per the coexist-by-default rule (`docs/graphics.md` §2). Never a workaround to
    "avoid" venus — coexist venus works.
  Driving the window: osascript UI scripting works for
  key+modifier combos (e.g. Cmd-Ctrl-F), but synthetic *lone-modifier* keystrokes may not reach the
  guest — the human is the oracle for those. **When you need the user to act or perceive (interact
  with the window, eyeball the screen, plug in hardware, run a host command), make it an explicit,
  blocking question, not a line of prose** — they may not be watching the streaming text and will
  miss a buried request (each harness has its own way to ask; Claude Code's is in
  `docs/claude-code.md`). For a *time-sensitive* test (e.g. catching the ~5s GRUB countdown in a windowed boot), ask **before**
  launching the run, not after — so they're positioned and reading the instruction when the brief
  window arrives.
- **Run a VM with networking + SSH:** `limina --net` puts the guest on vmnet shared (no root), and
  the worker moves it to a per-VM `limina-netd` user-mode NAT and back when vmnet cannot serve (a VPN
  takes its route, or it will not start) — every move is a `network: …` line with its reason
  (`docs/design/multi-vm-networking.md` §3.5). The supervisor logs the exact SSH command — `guest
  SSH forward ready: ssh -p N <user>@127.0.0.1`. A bridged VM (`--net-vmnet bridged:<if>`, or
  `vm.toml`) has no forward: `limina address <vm>` names the address the LAN leased it. The host port **auto-allocates from 2222 up** (so 2+
  VMs run concurrently without colliding); pin it with `--ssh-port <1024-65535>`. Read N from the log
  — don't assume 2222; the line lands in the WORKER log the boot vehicle names
  (`/tmp/limina-worker-<disk>.log`), not the boot script's stdout.
  **THE one way to wait for a networked boot — for ANY purpose — is
  `port=$(scripts/wait-guest-ssh.sh <worker-log> [timeout] [boot-pid])`.** This applies whether you framed
  the wait as "waiting for ssh", "waiting for the window", or "is it booted yet": a guest that
  **accepts a real ssh session** is the readiness oracle for all of them, the script blocks until
  that actually happens and prints the port (nonzero + log tail on timeout). **The banner alone is
  NOT that oracle** — sshd sends it the moment it listens, while `pam_nologin` still refuses every
  login until `systemd-user-sessions.service` removes `/run/nologin`, and nothing orders sshd after
  that. Measured on the F44 test image: the banner lands at ~3.2 s and the gap behind it is 0 s on
  five boots in eight and ~1.0–1.14 s on the other three (`spikes/ssh-staging-race/`). Both waiters
  — this script and `Guest::wait_for_ssh` — therefore wait for the banner and then for a login;
  don't write a new one that stops at the banner. Never hand-roll a
  grep/sleep-until loop over the logs — that re-invents this script badly (it has been done and
  called out; don't repeat it). Full recipe + the test images' credentials: `docs/images.md`
  §SSH access; design in `docs/research/07-networking.md`, `docs/design/multi-vm-networking.md`
  and `crates/limina/src/gateway.rs`.
