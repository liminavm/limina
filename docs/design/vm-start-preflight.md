# Design — pre-flight checks for VM start

Code: `crates/limina/src/vmlib/preflight.rs`, `center/spawn.rs`, `center/model.rs`,
`limina check`. Host-side only; nothing here touches the worker, libkrun, or a guest. Builds on the
managed-VM machinery in `docs/design/vm-definitions.md`.

## 1. The problem

A start from the control center is a detached `limina start` child. Without the two layers below, a
definition that names a missing disk fails inside that child, where only `logs/supervisor.log` sees
it, and the button appears to do nothing.

## 2. Two layers

**Pre-flight** makes failures *specific and early*. It is a prediction, and predictions have
gaps.

**The reaper** makes failures *impossible to miss*. It catches whatever pre-flight did not
anticipate.

Pre-flight alone re-creates the silent class the first time something fails for an
unenumerated reason. The reaper alone leaves the user clicking a button that was never going
to work. The property we want — *no start ever fails silently* — needs both.

## 3. Layer 1 — `vmlib/preflight.rs`

A pure module beside `bundle`/`runtime`/`schema`: no AppKit, no process spawning, unit-testable
without HVF.

```rust
pub fn check(bundle: &VmBundle, cfg: &VmConfig, depth: Depth) -> Report

pub enum Depth { Cheap, Full }   // Cheap = stat-only, safe on the center's 1 s timer
pub enum Severity { Blocker, Warning }
pub struct Finding {
    code: Code,               // enum — tests assert on this, never on prose
    severity: Severity,
    subject: String,          // the RESOLVED absolute path, or the config key
    message: String,
    remedy: Option<String>,   // what to actually do about it
}
```

### Invariants

1. **Read-only.** No `create_dir_all`, no touch, no lock left held. This is load-bearing:
   `vm-definitions.md` §8.4 documents how an unconditional `create_dir_all` against an
   unmounted volume silently creates a shadow library on the boot disk. A pre-flight that
   "helpfully" repaired things would be that bug wearing a new name.
2. **Conservative bias.** A check that cannot *prove* failure emits a Warning, never a Blocker.
   Pre-flight must never be the reason a VM that would have booted does not.
3. **Advisory; the start path stays authoritative.** There is an irreducible TOCTOU gap between
   check and spawn. `run_vm` keeps every check it has today. Pre-flight front-runs them, it does
   not replace them.
4. **One implementation per check.** `validate_disk_path` and `canonical_key` live in preflight and
   `main.rs` calls them, so the pre-spawn refusal and the supervisor's own error are the same string
   rather than two that drift.

### Tier A — static, `Depth::Cheap`

Stat-only: cheap enough to run across the whole library on the center's 1 s refresh.

| Check | Severity |
|---|---|
| supported `config_version` | Blocker |
| each `[[disk]]`: exists, file or block device, readable, writable unless `ro` | Blocker |
| each `[[cdrom]]`: same predicate | Blocker |
| same image attached twice (canonicalized) across disks and cdroms | Blocker |
| `hardware.cpus` exceeds the host's logical CPUs | **Warning** |
| `hardware.cpus` is not 0 | Blocker |
| `hardware.memory` parses as a size | Blocker |
| `network[0].ssh_port` is 0 or ≥ `SSH_PORT_MIN` | Blocker |
| `ssh_port` set with no `[[network]]` | Blocker |
| more than one `[[network]]` (only the first is used) | **Warning** |
| bridged `uplink` named and present on this Mac | Blocker |
| each `[[share]]`: path is absolute, §3.5 | Blocker |
| each `[[share]]`: exists, is a directory, root is not a symlink | Blocker |
| `boot.firmware`, when configured, exists | Blocker |
| no `boot.firmware`: the VM has a window and a firmware resolves (headless needs it set) | Blocker |
| bundle on an unmounted volume / dangling symlink | Blocker |
| `run/lock` exists but is unreadable | Blocker |
| suspended session and a coarser `ipa_granule` than it was saved with | Blocker |
| suspended session and a changed disk set, §3.7 | Blocker |

### Tier B — environmental, `Depth::Full` only

Never on the timer.

| Check | Severity |
|---|---|
| bundle `run/lock` already held (`runtime::status`) | Blocker |
| a writable disk is already locked by another running VM | Blocker — §3.3 |
| bridged `uplink` is one macOS offers for bridging | Blocker |
| explicit `ssh_port` already bound on the host | **Warning** — a bind probe is racy by nature |

The disk-lock probe is Full-depth rather than Cheap: it has to open every writable image
read-write, which is not something to do to the whole library once a second, and a running VM
holds its own locks.

### 3.3 The disk-conflict check is reliable, not best-effort

The worker already takes a non-blocking `LOCK_EX` on every **writable** disk's backing file
(`limina-vmm/src/main.rs`), with the message:

> `disk {:?} is already attached read-write to another running VM; attach it :ro to share it,
> or stop the other VM`

Pre-flight performs the same probe and releases it. Because the lock lives on the file rather
than on a bundle, this catches flat `limina --disk X` runs started from a terminal as well as
managed VMs. Read-only disks are not locked and correctly need no check.

Conservatively: only a definitive `EWOULDBLOCK` reports "in use". An image that cannot be
opened at all yields nothing here, because `validate_disk_path` has already spoken about that
and a second guess would only add noise.

### 3.4 Ordering

`cmd_start` runs pre-flight **before `runtime::acquire`**, so a disk or firmware failure is reported
without the run lock, and a definition that fails to translate does not hide "already running". If
the definition changed before the lock was taken, it is checked again under it.

`runtime::status` reads an unreadable `run/lock` as `Stopped`; Tier A tells the two apart.

### 3.5 Share paths must be absolute

A `[[share]]` path is not resolved against the bundle, as disk and cdrom paths are. A relative one
would resolve against the process working directory, which varies with how limina was launched.

That is a privilege-escalation shape, not an inconsistency. A relative share path lets an
attacker who can write to any directory the user might `cd` into choose what gets mounted:

```
attacker:  ln -s ~user/very-secret /tmp/harmless
config:    path = "harmless/docs"
user:      cd /tmp && limina start …
```

`harmless` is an intermediate path component, resolved normally, symlink followed; `docs` is a
real directory beneath the target. The guest would get `very-secret/docs`.

**The rule: `[[share]] path` must be absolute, enforced in `VmConfig::validate()`** at load, so a
relative share never reaches the worker and the bundle presents as broken with the reason shown.
`--share` on the ad-hoc CLI has the same rule.

Two supporting measures, so the defense is not implicit:

- **A symlinked share root is refused, and the canonical path is what is passed on**, so the host
  check and libkrun's open refer to the same directory.
- **libkrun opens the share root with `O_NOFOLLOW`**, pinned by
  `crates/limina-test/tests/share_root_nofollow.rs`. It constrains only the final component.

Symlinks *inside* a share need no handling: the macOS passthrough backend uses `O_NOFOLLOW`
throughout lookup and open, so the guest kernel resolves them rather than the host.

### Tier C — deliberately not checked

Written down so it is not "improved" later.

- **GPU / venus availability.** Degrading to software-2D is designed behavior under the
  two-tier guarantee, not a start failure. Without the venus environment the run
  continues. A Blocker here would fight the architecture.
- **Control-plane bind failure.** Degrades by design.
- **Codesign / hypervisor entitlement.** Not usefully predictable from outside the process; the
  `hv_vm_create` call is the honest oracle. Handled by error mapping in §4 instead.
- **Free host disk space.** Images are sparse, so any threshold is a guess,
  and a wrong Blocker is worse than no check.
- **Total configured memory vs. host RAM.** Managed VMs are dynamic with a floor;
  overcommitment is the design, not an error.
- **Anything guest-side.** Pre-flight ends at the VM boundary.

### 3.6 Call sites

1. **`spawn::start_vm`** (`Depth::Full`): Blockers become `Err` before the spawn. It first gives a
   just-stopped worker a moment to release the disks. `reset_vm` goes through it.
2. **`limina start <vm>`**: the same check, on the definition **with this run's overrides applied**
   (`cfg_with_overrides`): a check that cannot prove a failure must not produce one.
3. **`model.rs::snapshot`** (`Depth::Cheap`): sets `VmRow.blocked`. The play button is disabled and
   its tooltip names the cause. `limina ls` shows `stopped (blocked)`.
4. **`limina check <vm>`** (§6).

None of these block the AppKit main thread: a `stat()` against a dead network mount can take
seconds. `model::Snapshotter` takes the library snapshots on a thread of its own, one at a time, and
Start, opening a bundle and Force Stop run through the controller's `work_on` threads.

### 3.7 A suspended machine's disk set

A start of a suspended machine is refused when a disk's size or modification time differs from what
the suspend recorded, or a disk was added, removed or had its read-only flag changed
(`Suspended::disks`). A snapshot is valid only against the disks as the suspend left them. The check
covers starts, not a resume from the still-open window, nor flat `--disk` runs.

It is refused too when a setting that decides the guest's devices is not what the session was saved
with (`vmlib/rules.rs`, `Held`), or when the record beside the snapshot is missing or cannot be read.
Every finding about the session gives way to `--discard-suspend`.

## 4. Layer 2 — the reaper

`start_vm` waits on the child from a thread. A non-zero exit within `STARTUP_GRACE` (so a guest's
own later crash is not reported as a start failure), or a refused resume whenever it comes, pushes
the reason and the log tail into the controller's error queue, which raises an alert.

**Error mapping.** Some failures are unpredictable but recognizable (`spawn.rs::known_cause`): a
refused resume, and `VmCreate`, which means a worker without `com.apple.security.hypervisor`.

## 5. Message discipline

Reliability here is mostly a property of the strings.

- Name the **resolved absolute path**, never the config-relative one.
- Distinguish **not-found / permission-denied / wrong-type**; `validate_disk_path` already does,
  and every new check follows it.
- Carry a **remedy clause**. `(pass :create=SIZE to make a new disk)` is the model.
- **One `Code` per finding**, so tests pin the code and the prose stays free to improve.

## 6. `limina check <vm>`

The `Depth::Full` report, printed, exit code by severity. It diagnoses a VM copied to another Mac,
and gives tests a stable surface to assert against.

## 7. Testing

Per-finding unit tests in `preflight.rs` (no HVF, using `ENV_LOCK` and `scratch_library`), the
center model's blocked row, `limina-test/tests/preflight_cli.rs`, and the reaper tests in
`spawn.rs`.
