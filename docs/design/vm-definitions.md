# Design — VM definitions & persistence

A managed VM is a `.liminavm` bundle holding its definition (`vm.toml`) and what it owns. Code:
`crates/limina/src/vmlib/` and `src/center/`; guard: `crates/limina-test/tests/vmdef.rs`.

## 1. The problem

A flags-only invocation is one anonymous VM: right for a dev harness, wrong for the product. A
user's "Fedora" is a thing they start, stop, suspend and reconfigure, and its identity (UUID, MAC,
SSH port) must survive restarts.

## 2. The bundle

```
Fedora.liminavm/
├─ vm.toml              # the definition (§3)
├─ state.toml           # machine-written: window placement, menu choices, what guests have taught
├─ disks/               # default home for images (the definition may reference absolute paths)
├─ run/                 # lock, supervisor.pid, the suspend snapshot, its record and its splash
│                         and `usage`, the last day's memory and CPU (vmlib/usage.rs)
├─ efi.vars             # UEFI variables
├─ tpm.state            # the TPM, when hardware.tpm is on
├─ pipeline-cache.key
└─ logs/
```

`state.toml` is kept out of `vm.toml` so that dragging a window never rewrites user config. It can be
deleted at any time: nothing in it is needed to start or resume the machine. Every save reads, changes
and writes it under a lock, and a file this build cannot read is set aside, not overwritten.

A suspended session is two files in `run/` (`vmlib/resume.rs`): `snapshot.bin`, the guest, and
`resume.toml`, what it was started with and must be given again. The worker saves the snapshot as
`snapshot.bin.new`; it takes its name once the record is complete. The guest's open
connections lie beside them in `snapshot.connections`, which a resume does without if it is missing
(`docs/design/multi-vm-networking.md` §3.6). A session without a readable record
is refused by name and kept. One that an older limina suspended has its record in `state.toml`, and
resumes from it.

`vmlib/rules.rs` has a rule for every key of `vm.toml`: what a suspended session holds of it. Settings
leaves the held ones alone, a suspend records those the worker insists on, and a start refuses the
session by naming the one that changed, whether by a hand edit or a start option.

- The library is a directory of bundles (§8). A bundle is self-contained and Finder-copyable;
  commands take a library name or a path.
- `config_version = 1`. Another version is refused. Unknown keys are ignored and logged, once each.
- The CLI keeps working flag-only. Flags override the definition for one run
  (`limina start fedora --window --memory 8G`).

## 3. `vm.toml`

`vmlib/schema.rs` is the reference for every key and default.

```toml
config_version = 1

[identity]
# name  = "Fedora Workstation" # display override; defaults to the bundle name
uuid    = "3f2c1e9a-…"          # allocated at create, never changes
created = "2026-07-01T12:00:00Z"
# colour = "…"                  # the machine's colour in the control center (vmlib/colour.rs)

[hardware]
cpus    = 4
memory  = "8G"                  # the maximum; managed VMs boot dynamic with a 1 GiB floor
                                # a bare number is MiB; less than 256 is refused
reclaim = "moderate"            # disabled|light|moderate|aggressive
# cpu_reclaim, battery, snd, snd_short_steps, mic, usb, fingerprint, fido, tpm, input,
# balloon_deflate_on_oom, ipa_granule, nested_virt
machine = "acpi"                # acpi|device-tree (firmware-and-acpi.md)
serial_console = "off"          # ACPI machine: off|both|only

[[disk]]                        # ordered: attach order is device order
path = "disks/root.raw"         # relative = inside the bundle
# format = "qcow2"              # only to vouch for an image that names other files (a backing file)
[[disk]]
path = "/Volumes/Big/scratch.raw"
ro   = false

[[cdrom]]
path = "installer.iso"

[[network]]                     # only the first is used
mode     = "nat"                # nat (vmnet shared, limina-netd fallback) | bridged
# uplink = "en0"                # bridged: the host interface it joins (no SSH forward)
mac      = "5a:94:ef:e4:0c:ee"  # derived from the uuid at create; stable across runs
ssh_port = 0                    # 0 = auto-allocate from 2222

# [network_off]                 # the interface of a VM whose network is off, same keys: kept so
                                # that turning it on brings back its MAC, port and uplink.
                                # While it is here, no [[network]] is used

[[share]]
name = "Projects"
path = "/absolute/path"         # must be absolute (vm-start-preflight.md §3.5)
ro   = false

[boot]
# firmware = "…"                # unset: a windowed start uses the bundled one; headless needs it
# logo = "logo.bmp"
# order = ["/isos/installer.iso", "disks/root.raw"]   # the drives in the order to start them,
                               # by path; absent = the disks as listed, then the CD-ROMs

[display]
window     = true
gpu        = "auto"             # auto | software-2d
resolution = "host"             # host | dynamic | WxH (display-modes.md)
on_window_close = "suspend"     # suspend | shutdown | ask
# hidpi, notch, edge-resistance, metal_transport, video_encode

[input]
normalize_modifiers = true

[power]
on_host_sleep = "s2idle"        # s2idle | ignore
```

A `[guest]` section caching the guest-tools version (`distribution.md`) is not built.

A definition is turned into the same spec the flags produce: the definition layer is supervisor-side
policy.

## 4. Identity, locking, saving

- **UUID** is the durable key; the bundle directory name is what the CLI looks up, and
  `identity.name` is only a label.
- **MAC** is derived from the uuid at create and stored.
- **Run lock:** an `flock` on `run/lock`, not on `vm.toml`, which a save replaces by rename. The
  supervisor holds it exclusively; a save holds it shared (`vmlib::runtime::hold_stopped`), so a
  start waits briefly and is then refused. The worker also locks each writable disk, since a
  definition may reference a disk another VM holds.
- **Saving edits the file as it is now** (`vmlib/edit.rs`): only what the editor changed is written,
  so comments, unknown keys and edits made outside survive. A list entry or section that comes or
  goes must be as it was when the editor opened, or the save is refused. The write is tmp + rename.
- **A suspended machine's disks:** a start is refused by pre-flight when a disk's size or
  modification time differs from what the suspend recorded, or a disk was added, removed or had
  its read-only flag changed (`Suspended::disks`). This covers starts, not a resume from the
  still-open window, nor flat `--disk` runs. A block device is not compared: its node's size and
  time say nothing about what is on it.

### 4.1 Machines from elsewhere

A bundle can come from anyone, and its `vm.toml` can ask for any folder, any disk image and the
microphone. So a machine that was not made on this Mac asks before its first start
(`crates/limina/src/vmlib/approval.rs`), listing what it reaches outside its bundle:

- shared folders, with whether it may write;
- disks and CD images, by where they really are: a link or a `..` that leads out counts, and so do
  the files a qcow2 image is based on;
- a firmware or a logo;
- the microphone, and a bridged network.

It asks again only when it reaches something that was not agreed to. Creating a machine in limina,
and saving it in Settings, agree to it; an edit made to `vm.toml` elsewhere does not. The machines in
the library when the record was first made count as agreed to.

`limina start` holds every start to this, before and after it takes the run lock. In a terminal it
asks; without one it refuses, and `--approve` agrees. The control center asks in a window, where
Cancel is the default. The record is `approvals.toml` beside `config.toml` (`.approvals.toml` in the
library when `LIMINA_VM_LIBRARY` names one), keyed by uuid: a bundle cannot carry its own approval,
and a record that cannot be read asks.

## 5. CLI surface

`limina create`, `start`, `ls`, `check`, `stop`, `reset`, `suspend` (the next `start` resumes) and
`rm`; `limina --help` lists the rest. The control center enumerates the same directory: there is no
second store. Named snapshots are not built (`m9-suspend-resume.md` §8).

## 6. What this is not

- Not a daemon or registry: files in a directory, no background state.
- Not a guest-config channel: nothing in `vm.toml` is guest-side truth.
- Not a second spec language: it is the CLI, persisted.

## 7. Open questions

- Definition-level `[policy]` knobs (autoballoon aggressiveness, capture sensitivity): deferred
  until a second user of each exists.

## 8. Library location & per-VM placement

For hosts with a small system disk: the library can be moved, and individual VMs placed outside it.
Nothing here changes the bundle format. §8.1 and the creation guard of §8.4 are built; the picker,
symlink registration and dangling-link rows are not (`docs/hardening-backlog.md`).

### 8.0 The baseline

- All consumers (`ls`, resolve, the control center) go through `vmlib::bundle::library_dir()`.
- `limina create --dir <path>` creates a bundle anywhere, and `resolve()` accepts an explicit path
  (anything with a `/` or a `.liminavm` suffix), so out-of-library VMs run; they do not enumerate.
- `list()` follows symlinks, so a `Name.liminavm` symlink inside the library enumerates and resolves
  like a real bundle. Symlinking the whole `VMs/` dir works too.
- `vm.toml` disk paths may be absolute, and `--in-place` references a disk where it lies.
- The external volume should be APFS. Import relies on `clonefile(2)` with a plain-copy fallback and
  raw images rely on sparse files; exFAT gets slow full-size copies and fully-allocated images.

### 8.1 Persisted library path (host config)

A host-level config file at `~/Library/Application Support/Limina/config.toml`, outside the `VMs/`
dir it points at, so it survives the library moving:

```toml
# host-side app settings; nothing here reaches a guest
[library]
path = "/Volumes/Ext/Limina VMs"   # absent = the built-in default
```

Precedence in `library_dir()`: **`$LIMINA_VM_LIBRARY` > config.toml > default**
(`~/Library/Application Support/Limina/VMs`). The env var is on top so that tests are isolated. The
file is re-read on every call, because the control center is long-running. A malformed file or a
relative path is a warning and the default, never a hard error. `$LIMINA_CONFIG` overrides the
file's location, for tests.

### 8.2 UI: change the library location

A "Change VM Library Location…" item driving a directory picker, which writes `[library] path` and
refreshes the list.

**Repoint, don't migrate.** Bundles are Finder-copyable (§2), so "move my VMs" is: stop VMs, drag
bundles in Finder, repoint. An in-app migrator (large copies with progress, lock guards, rollback)
is deferred until asked for. The picker should offer to reveal a non-empty old library in Finder.

### 8.3 Per-VM placement: symlink-as-registration

For one VM on another disk: a `Name.liminavm` **symlink in the library** pointing at the real
bundle. The UI grows:

- **"Add existing VM…"**: pick a `.liminavm` anywhere and symlink it in (name collisions checked).
- **Create-at**: an optional location on the create/import sheet; outside the library, create there
  and symlink it in.

A `paths = […]` registry in config.toml is rejected: the library would no longer be self-describing
(§6). The symlink is the registration; removing a linked VM must remove the link, not the target.

### 8.4 The unmounted-volume failure modes

- **Dangling bundle symlink**: `path.is_dir()` is false, so the VM silently vanishes from `ls` and
  the center. Plan: list it as unavailable, with every action disabled except removing the link.
- **Library volume absent + creation**: creating into an unmounted `/Volumes/<name>` would make a
  real directory on the boot volume, which the next mount shadows: two divergent libraries.
  Create and import therefore **refuse** (`vmlib::bundle::ensure_volume_mounted`). Enumeration
  degrades to an empty library; the center should show a "volume not mounted" banner rather than
  the "create your first VM" state.

### 8.5 Increments

1. `config.toml` + precedence in `library_dir()` + the creation guard: built.
2. Location picker writing the config (§8.2).
3. Symlink registration: "Add existing VM…", create-at, dangling-link rows (§8.3, §8.4).
