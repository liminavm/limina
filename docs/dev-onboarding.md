# Dev onboarding

The short path from a fresh clone to a running, tested limina. Everything below is one
`cargo xtask` command; each wraps a tested script under `scripts/` (the source of truth),
so when you need a knob a command doesn't expose, reach for the script it wraps. Run
`cargo xtask --help` for the full list.

## 0. Prerequisites

- macOS on Apple Silicon (developed on macOS 26.5, M1 Max, 16 KiB host pages).
- Rust (stable), full Xcode + command-line tools (codesign, otool).
- The firmware's Rust target and the `llvm-objcopy` Cardea's build finds in the toolchain:
  `rustup target add aarch64-unknown-none && rustup component add llvm-tools`. Without them
  `cargo xtask firmware` fails with "can't find crate for `core`", then with `: command not
  found` from `third_party/cardea/scripts/build.sh`.
- Homebrew: `molten-vk vulkan-loader libusb cmake meson ninja pkgconf llvm
  spirv-llvm-translator spirv-tools bison`. `pkgconf` is easy to miss on a fresh Mac: without
  it `cargo xtask mesa` stops at "no libclc.pc on PKG_CONFIG_PATH" even though the file is
  there, because Mesa finds libclc only through `pkg-config`. The keg-only ones (`llvm`, `bison`, and `expat`
  where it exists) are what the host Mesa build needs on `PATH` / `PKG_CONFIG_PATH`;
  `scripts/build-host-mesa.sh` puts them there for you but cannot install them.
  **Not `libclc`** — it is version-coupled to the Mesa rev and pinned in
  `third_party/manifest.toml` instead, fetched and digest-checked by the build (step 1.5).
- **The `libkrun/krun` Homebrew tap**, for `libkrunfw` — it is not in homebrew-core, and current
  Homebrew **refuses to load a tap until you trust it**:

  ```sh
  brew tap libkrun/krun && brew trust libkrun/krun && brew install libkrunfw
  ```

  `libkrunfw` is how
  `scripts/build-test-guest.sh` gets an L1 kernel when no custom one exists, but that kernel has
  no xHCI or EDID, so `scripts/test-boot.sh` refuses to run on it unless
  `LIMINA_TEST_STOCK_KERNEL=1`.
- The **test kernels**, `scripts/build-test-kernel.sh` (or `cp -c` the `Image*` files from
  another checkout's `target/test-guest/kernel/`). The suite needs `Image`; the L2 venus and
  multi-display tests also want the `Image-16k` / `Image-16k-71` siblings and silently SKIP
  without them. The suite likewise refuses a `target/firmware/efi.fd` that
  `scripts/build-firmware.sh` did not record as built at the `[cardea]` pin. Note the fork's patch series is
  based on `v7.1.8`, so it cannot apply to the script's default `KVER=v6.12` — build those
  two with `PATCHES_OPTIONAL=1` (they are plain vehicles that do not need it) and the
  `Image-16k-71` one at `KVER=v7.1.8`, where it applies cleanly:

  ```sh
  PATCHES_OPTIONAL=1 scripts/build-test-kernel.sh                      # Image      (4k, L1)
  PAGESIZE=16k PATCHES_OPTIONAL=1 scripts/build-test-kernel.sh          # Image-16k  (L2 venus)
  KVER=v7.1.8 PAGESIZE=16k KIMAGE_NAME=Image-16k-71 scripts/build-test-kernel.sh
  ```
- The **L2 guest images** — `Fedora-Workstation-<REL>.stock.test.raw` and
  `.enhanced.test.raw` in the repo root (`LIMINA_FEDORA_REL`, default 44). Gitignored and
  multi-GB; `docs/images.md` says how they are produced. Tests that need one SKIP without it.
  (`qemu` for `qemu-img`, `glslang` for `scripts/gen-vkstill-spv.sh`, and `cargo-nextest` for
  a parallel suite are each used by one script and optional until you run it.
  `libkrun`/`krunkit`/`virglrenderer` are **not** needed — we build our own libkrun fork and
  our own firmware, and the C virglrenderer is no longer loaded at runtime at all.)
- **`python3`** — virglrs's build script generates the venus wire and the vrend format
  tables at compile time through a bare `python3`, so this is a *build* dependency of the
  workspace, not just of Mesa. The modules it imports (mako, pyyaml) come from
  `third_party/venv-mesa`, which `cargo xtask vendor` creates and `cargo xtask build`
  puts on the child's `PATH` — nothing is installed into the host's Python.
- The host **KosmicKrisp / zink-on-KK Mesa builds** live on `third_party/mesa-cs.sparseimage`
  (mounted at `/Volumes/mesa-cs`), not in the repo, because Mesa will not check out on a
  case-insensitive filesystem. **`cargo xtask build` links `libEGL` out of that prefix**, so
  this is required to build at all, not only to run venus — see step 1.5.
- Apple **`container`** (`brew install container`, then
  `container system start --enable-kernel-install`) — for every Linux build: the firmware, the
  test kernels, the enhanced-tier kernel RPM and the guest GPU drivers. The boot suite's default firmware is one of
  its outputs, so the suite needs this. See step 6.
- A guest disk image (`*.raw`, gitignored). Inventory + how they're built:
  `docs/images.md`.

## 1. Bootstrap

```sh
cargo xtask setup
```

`setup` = `vendor` + enable the in-repo git hooks (`fmt` + `clippy` pre-commit).
`vendor` clones the fork-model deps (libkrun, virglrs, imago) from github.com/liminavm at
the rev `third_party/manifest.toml` pins — the fork's branch **is** the delta, so there is
no patch series to apply — lets virglrs vendor its own dependencies (the C virglrenderer
it generates tables from, and the venus-protocol), and creates `third_party/venv-mesa`.
Idempotent; safe to re-run, and the way to repair a `third_party/` tree you deleted.

> The native deps (the host **KK/zink Mesa**, the guest **16 KiB kernel** RPM, the guest **GPU
> drivers**) are heavier, container/`meson`-driven builds that stay as their own scripts, and the
> firmware is `cargo xtask firmware` — `vendor` only materializes source trees. See
> `docs/codebases.md` for which script builds what.

### Local overrides: pins before pushes

A limina commit records the rev a fork *will* be at; the fork does not have to be pushed
first. Until it is, `third_party/manifest.local.toml` (never committed; one per checkout)
tells every build where the local trees are:

```toml
[libkrun]
source = "~/src/libkrun-feature"      # fetch the PINNED rev from this repo, not the network

[virglrs]
checkout = "~/src/virglrs"            # build this tree as it stands, whatever its HEAD
```

`source` never changes what is built, only where it is fetched from — the container builds
(firmware, kernel) mount the repository read-only for it. `checkout` builds a tree as it
stands; for a `third_party/` dependency `vendor` makes it a symlink, and refuses to replace a
real tree. **"As it stands" differs by build:** the cargo path deps and the host Mesa compile
the working tree, uncommitted edits included, and so does the firmware build (whose `efi.fd.rev`
then says `(modified)`), but the kernel container fetches the tree's HEAD *commit* — commit a
kernel change before building it, or it does not ship.
A misspelt dependency or key is an error, not a silent no-op.

`cargo xtask pins` shows each pin, the tree standing in for it, and whether its remote has
it, then prints the fork pushes that would publish it — in order, by SHA. The pre-push hook
runs `cargo xtask pins --check` on every commit being pushed that touched the manifest, so a
limina commit naming revs nobody can fetch is refused rather than published. "Pushed" means on
the fork's manifest `branch`: a rev reachable only through a backup tag or a side branch is
refused too, because the branch is where our work is meant to live.

### Worktrees

```sh
cargo xtask worktree new <name> [--base <rev>]   # .claude/worktrees/<name>, branch <name>
cargo xtask worktree init                         # inside one made by plain `git worktree add`
cargo xtask worktree rm <name>                    # forks, symlinks and target/ go with it
```

In a worktree the forks are **worktrees of the main checkout's clones**, detached at the pin:
objects are shared, so unpushed commits are already there, and each has its own HEAD. The
test images, the trace fixtures, the Python venv and the Mesa sparse image are shared as
symlinks (the harness clones images before booting them); `target/test-guest`,
`target/firmware` and the trap probe are APFS clones **of main's copies, when main has them**.
Work happens in worktrees, so main's `target/` is usually absent: `new` then ends with a
`MISSING <output> — <what needs it>: <how to make it>` line per gap. **Read those lines before
you need the output** — the firmware is what `cargo xtask app` and the suite fail on. The quick
fix is `cargo xtask firmware`, a native build that takes seconds. `target/` is the worktree's own — the first build is a full one, and `rm` reaps
it. The suite stays one-at-a-time per host whichever worktree starts it.

## 1.5. Host Mesa (once per machine)

```sh
cargo xtask mesa                 # KosmicKrisp + zink-on-KK; both halves
cargo xtask mesa kk              # just the ICD, e.g. after a KK-only change
```

`mesa` (= `scripts/build-host-mesa.sh`) creates the case-sensitive sparse image, mounts it,
clones `liminavm/mesa` at the `[kosmickrisp]` pin and builds **both** halves, because two
different consumers need one each:

| Output | Who opens it |
|---|---|
| `/Volumes/mesa-cs/build-kk/src/kosmickrisp/vulkan/` (dylib + devenv ICD json) | `VK_ICD_FILENAMES` for every boot script; `build-app.sh`'s `KK_DRIVER` |
| `/Volumes/mesa-cs/zink-kk-prefix/lib/` (`libEGL` + `libgallium`) | virglrs's `build.rs` links `libEGL`; `build-app.sh` bundles both |

It is a long build the first time and incremental after that. Skip it only if you already
have the volume, or if you point `EGL_LIB_DIR` at a Mesa prefix of your own — `cargo xtask
build` checks for the prefix up front and says so rather than failing deep in a build
script. Asserts are compiled out by default (`-Db_ndebug=true`): a Mesa assert reached from
the guest `SIGABRT`s the worker and takes the VM down, so `BUILDTYPE=debug` is for active
Mesa debugging and never for a bundle. Background + toolchain traps:
`docs/drivers/kosmickrisp.rst`.

## 2. Inner loop

```sh
cargo xtask build          # cargo build limina + limina-vmm, then codesign the worker
cargo xtask sign           # just re-codesign the worker (after a plain `cargo build`)
```

`build` produces a runnable, codesigned worker. The traps it guards for you:

- **The worker needs the `com.apple.security.hypervisor` entitlement** (for `hv_vm_*`) —
  `build`/`sign` codesign it (`crates/limina-vmm/sign.sh`). Anything that relinks the
  worker strips it again, so a plain `cargo build` is always followed by `sign`.
- **The host Mesa prefix and the Python venv** have to be there before `cargo` starts —
  `build` checks the first (and remounts the volume macOS drops on reboot) and puts the
  second on the child's `PATH`. Without them the failure would otherwise surface as a
  panic inside virglrs's build script, hundreds of crates in.

## 3. Run it

```sh
cargo xtask run --disk <enhanced.raw>              # seated venus desktop in a window
cargo xtask run --disk <enhanced.raw> --no-net --cpus 4 --ram-mib 4096
cargo xtask run --disk <enhanced.raw> -- --no-normalize-modifiers  # trailing flags go to `limina`
```

This is the **default boot: EFI + venus** — the guest's own installed kernel via our GOP
firmware → GRUB → BLS entry, enforcing SELinux, coexist venus (3D + software-2D) on
KosmicKrisp, windowed, with user-mode NAT. It tests the image exactly as it really runs.
`run` builds+signs the worker and mounts `/Volumes/mesa-cs` first, then hands off to
`spikes/venus-draw-probe/boot-enhanced-efi-kk.sh`.

- The disk boots **in place** — clone it (`cp -c src.raw work.raw`, instant CoW) if you
  want to keep it pristine.
- Fringe boot modes stay as their own scripts: `--kernel-inject` (deterministic external
  test kernel) and `--gpu-software-2d` (software-2D subject only). Don't reach for them by
  habit — EFI+venus is the default. See `CLAUDE.md`.
- Networking: the SSH port auto-allocates — don't assume 2222. `limina ssh-port <vm>` asks the
  running supervisor; the worker log also carries it (`guest SSH forward ready: ssh -p N …`,
  the last one wins). Creds + recipe: `docs/images.md` §SSH access.
- **Verify venus in the seated GNOME session, not over ssh:** `vulkaninfo` in the desktop
  shows `Virtio-GPU Venus`; over a non-login ssh shell it enumerates nothing (a false
  negative — the venus ICD is selected via `/etc/environment.d`).

### Debug a running VM without restarting it

The log filter and the supervisor's traces can change while the VM runs — the way to catch
an intermittent fault on a VM (dogfood included) that was started quietly. `RUST_LOG` and the
levers' variables (`LIMINA_*_TRACE`, `LIMINA_INPUT_INJECT`, `LIMINA_DEBUG_PORT`,
`LIMINA_NO_THROTTLE`) still set the
starting values; nothing set at runtime outlives the run except `malloc-stacks` (below).

```sh
limina debug <vm> status                         # both filters, every lever
limina debug <vm> log 'warn,limina::window=debug'  # both processes (--supervisor/--worker for one)
limina debug <vm> log default                    # back to what it started with
limina debug <vm> lever edge-trace on
limina debug <vm> lever input-inject on          # allow `limina input` (off by default)
limina debug <vm> lever debug-port on            # let the guest read the debug port (off by default)
limina debug <vm> lever lifecycle-control on     # allow `limina reset` (off by default)
limina debug <vm> lever no-throttle on           # keep App Nap off the supervisor (off by default)
limina debug <vm> lever memory-trace on          # the worker's memory, and which Rust sites keep it
limina debug <vm> lever malloc-stacks on         # next worker records every allocation's stack
limina debug <vm> capture start <dir>            # every presented frame, tagged (docs/graphics.md §8)
limina debug <vm> capture start --mode video <dir>  # the same frames as one movie per display
limina debug <vm> capture stop
limina debug <vm> capture still <png> [slot]     # the frame on glass now
```

`<vm>` is a managed VM's name or bundle, a flat run's boot-disk path, or the supervisor's pid.
In an app bundle the binary is `Limina.app/Contents/MacOS/limina`. The window's **Debug** menu
carries the common presets, every lever, and *Copy Debug Command*. The worker's filter and every
lever hold for the supervisor's life, across guest reboots and a resume from the parked window; a
fresh `limina start` (a resume from `limina suspend` included) starts from the variables again. Four levers are harness access rather than traces, and
are off unless turned on here, in the menu's *Harness Access* section, or by their variable at
start: `input-inject` (`LIMINA_INPUT_INJECT`, `limina input`; `docs/input-and-windows.md` §9),
`debug-port` (`LIMINA_DEBUG_PORT`, `docs/design/debug-port.md`), `lifecycle-control`
(`LIMINA_LIFECYCLE_CONTROL`, `limina reset`; *Run unattended* below) and `no-throttle`
(`LIMINA_NO_THROTTLE`). `no-throttle` holds an `NSProcessInfo` activity
(`UserInitiatedAllowingIdleSystemSleep | LatencyCritical`) in the supervisor for as long as it is
on, which keeps App Nap from slowing what goes on glass while the window is hidden or covered
(`docs/graphics.md` §8, *Host state and timing honesty*). It does not keep the display or the Mac
awake, does not reach the worker (which App Nap does not touch), and does nothing against Game
Mode. Traces inside libkrun (`LIMINA_GPU_TRACE`, `LIMINA_SND_TRACE`, …) are still
environment-only.

`malloc-stacks` (`LIMINA_MALLOC_STACKS`) is the one lever that reaches past the run, because it
cannot reach the running worker: libmalloc reads `MallocStackLogging` at exec. Turning it on starts
every later worker of the run with `MallocStackLogging=lite`, and arms the VM's next start (a
marker beside the suspend snapshot) — so *on, suspend, resume* gives a worker that records the
stack of every allocation it keeps, C and framework code included, which the memory trace's census
(Rust only) cannot name. That start disarms it, and so does a resume from the parked window, which
keeps the supervisor (and the lever, for its reboots). Read the stacks with
`malloc_history <worker pid> -allByCount`; like `vmmap`, it suspends the worker while it reads.
The GPU host does not inherit the variable.

The SSH forward can move the same way, without touching the guest's network:
`limina ssh-port <vm> <port>` (or Move SSH… in a running machine's menu in the control center). The move
lasts until the VM stops; `ssh_port` in its definition is what the next start uses.

### Run unattended (scripts, a remote harness over ssh)

```sh
limina --firmware <fd> --disk <img> --net --detach   # returns at once
# limina: detached pid=<supervisor pid> log=<img>.limina.log
limina ssh-port <img>                                 # the guest's SSH forward
limina reset <img>                                    # power-cycle (needs the lifecycle-control lever)
limina stop <img> [--timeout SECS]                    # ask the guest to power off, wait, report
limina stop --force <img>                             # kill it, wedged guest or not
```

To see what such a run scans out, start it with `--headless-capture` (and `--display-size WxH`,
default 1280x800): it has no window, but `limina debug <vm> capture still|start|stop` work as on a
windowed run, with records marked `headless` (`docs/graphics.md` §8). It is off by default and is
chosen at launch; a run started without it refuses every capture and says so.

A flat run in the foreground holds its terminal: every process of the run — the supervisor, the
worker, whose stdio the supervisor hands launchd, and the worker's limina-netd — inherits the
launching shell's stdout and stderr, so `ssh host 'limina --disk …'` stays open for the VM's whole
life (sshd ends a session only once every holder of its output pipes has closed them).
`nohup` does not help there, as it redirects only a terminal; under `ssh -t`, a `nohup limina …
&` was killed with the session instead (measured 2026-10-10). `--detach` starts the run as a session leader with only
its log on stdio, waits until it answers on its runtime socket, prints the one line above and
exits. The log defaults to `<disk>.limina.log` beside the boot disk, where its suspend snapshot
also lives, and earlier runs' logs are kept as `<disk>.limina.1.log` and up; a run without
`--disk` must name `--log <file>`. It is the supervisor's log, so `scripts/wait-guest-ssh.sh
<log>` waits on it as on any other. A disk that is already running is refused before its log is
touched. The launcher exits 0 once the run answers; if it has not answered after 30 s it still
prints the line but exits 3, as the run may yet come up but `ssh-port` and `reset` cannot reach it.

Every verb finds the run by its boot-disk path, a managed VM's name, or the supervisor's pid. A
disk is matched against the boot disk each running supervisor reports on its runtime socket, both
canonicalized, so any spelling of the same file finds the run and nothing else does; a pid counts
only if a supervisor answers there. `stop` is the stop ladder of a SIGTERM to the supervisor (guest agent, power
button, stock guest agent); it never kills, and reports a guest still running after `--timeout`
(default 60 s) with a non-zero exit. `stop --force` is the second signal: the supervisor SIGKILLs
the worker, which takes its limina-netd with it, and exits, without writing a suspend snapshot.
`reset` SIGKILLs the worker and cold-boots a fresh one through the path a guest's own `reboot`
takes, so the supervisor, its window and the SSH port all stay (the forward where it was last moved); it answers once
the fresh worker runs. There is no orderly reset: the orderly one is the guest's own `reboot`
(`ssh … sudo reboot`), which relaunches the same way, and `reset` is for the guest that cannot be
asked. A reset is dropped (and says so) when a stop or a suspend is already under way. Back-to-back
resets under 5 s each count toward the boot-loop guard that stops a VM after five rapid reboots,
and a guest `reboot` that lands in the same instant as a reset is logged as the reset.

Which of these need a lever follows from what they grant. `reset` is a new capability, a
power-cycle on request, so it is refused until `lifecycle-control` is on, and the refusal says
how to turn it on. `stop` and `stop --force` grant nothing: they only send the supervisor the
SIGTERMs that any process of the same user can already send it with `kill`, so gating them would
gate nothing. `--detach` changes how a run is started, not what can be done to it once running.

## 4. Linux-side builds (firmware + the enhanced tier)

Everything that has to be built *on Linux* runs in one container image —
`limina-build:fc<FEDORA_REL>`, Fedora 45 by default (`scripts/build-image.sh`, built on first
use) — except the guest GPU drivers, which build on the oldest glibc we support
(`guest/gpu-drivers/Containerfile`) so one build serves every distro:

```sh
cargo xtask firmware               # target/firmware/efi.fd — the suite's default firmware
cargo xtask enhanced               # the 16k kernel RPM + -devel -> target/enhanced-rpms/kernel
scripts/build-gpu-drivers.sh       # the vendor drivers, from the [kosmickrisp-guest] checkout
scripts/package-gpu-drivers.sh     # + the DKMS virtio-gpu module -> target/gpu-drivers/
NOTE="..." scripts/package-enhanced.sh rNN   # payload/limina-guest-tools-f45-rNN.tar.zst
```

`enhanced` (= `scripts/build-enhanced-kernel.sh`) runs `scripts/provision/fedora/build-kernel-rpm.sh`
— **the same script a booted guest runs**, not a second implementation. It needs a Fedora aarch64
system of the target release, which is what the image is; run it in a guest instead when you want the dogfood signal of
a guest building its own kernel (`scripts/provision/fedora/README.md`). `package-enhanced.sh`
assembles the payload on the host from the kernel, the GPU drivers and the musl agents;
`scripts/provision/deliver-payload.sh` installs it into images (`docs/images.md`). Moving the
whole toolchain to a new Fedora is `FEDORA_REL=45 FORCE=1 scripts/build-image.sh`.

## 5. Validate

```sh
cargo xtask test                       # the whole HVF-gated boot suite
cargo xtask test -- --test venus       # one binary (forwarded to the test run)
```

`test` (= `scripts/test-boot.sh`, `LIMINA_HVF_TESTS=1`) builds, codesigns, link-checks,
builds the L1 guest + trap probe, and runs the boot tests against real HVF. Its default
firmware is step 4's `target/firmware/efi.fd` (`LIMINA_FIRMWARE` overrides). **This is the
"did I break boot" command** — a plain `cargo test` deliberately *skips* the HVF tests
(no codesign/sandbox), so green there means almost nothing for boot behavior. It needs
sandbox-disabled execution (it hits `hv_vm_*`).

## 6. Package

```sh
cargo xtask app        # full self-contained target/Limina.app (the shipping deliverable)
cargo xtask bundle     # minimal Limina-smoke.app that boots the L1 guest (launch-path smoke test)
```

`app` (= `scripts/build-app.sh`) vendors the whole host venus/GL dylib closure into the
bundle, relocated to `@rpath`, and signs with the Apple-Development identity when one is in
the keychain (keeps TCC grants stable across redeploys). The dogfood deliverable is
`target/Limina.app` copied to the *other* Mac — never installed into `/Applications` on the
dev Mac.

`bundle` writes a **different** path on purpose. It is debug-by-default and ad-hoc signed, so
it cannot carry TCC grants (Accessibility is pinned to a CDHash); at `target/Limina.app` it
would be indistinguishable from the deliverable. Anything a human is meant to run — poking a
change, a dogfood drop — comes from `app`.

## Where things are

`docs/roadmap.md` (milestone status) · `docs/codebases.md` (the source-tree map: host vs
guest, which script builds what) · `docs/images.md` (disk-image inventory + component
versions) · `docs/graphics.md` (the GPU tier ladder, present path, pitfalls) · `CLAUDE.md` (project tenets,
working conventions, environment quirks).
