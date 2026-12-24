# M9 — Suspend / resume + full VM snapshots (host-side) — design

Suspend writes the whole machine to a host file and ends the worker process (host RAM and the GPU
objects are freed); the next start restores it: same apps, windows, clock and accelerated display.
Named snapshots on the same machinery are not built (§8).

Companions: `m9-freeze-trigger.md` (how the guest is quiesced), `m9.2-quiesced-snapshot.md` (the
bracket), `venus-snapshot-replay.md` (GPU state), `host-sleep-s2idle.md` (host sleep).

---

## 1. The rules

**Snapshot.** `limina suspend`, the window's Suspend, and closing the window (`[display]
on_window_close`, default suspend) all run one bracket. The supervisor brings every vCPU online and
signals the worker; the worker presses the guest's suspend button, waits for the guest's s2idle,
writes the snapshot and exits 126; the supervisor completes the record in `run/resume.toml` and gives the snapshot its name. A guest
that does not quiesce in time is woken and keeps running (the worker allows 45 s, the supervisor
`SUSPEND_BRACKET_TIMEOUT`). A guest that is not quiesced is never snapshotted: it would restore
into subtle corruption. The raw `SIGUSR1` snapshot is a test seam, armed only by
`LIMINA_RAW_SNAPSHOT_SEAM`.

The snapshot is written to a `.tmp` sibling and renamed into place, so the canonical path never
holds a partial file. It is owner-only: it holds guest RAM and the TPM's seeds.

**Single use.** A snapshot is valid only against the disks as the suspend left them. There is no
`--restore` option on `limina`: at every worker spawn, reboot relaunches included,
`supervisor::take_pending_resume` looks for the snapshot, renames it to `.consumed` and clears the
record. A file at the canonical path means "resume"; nothing can restore twice.

**Park or exit.** After the snapshot the supervisor exits, except for a suspend from the window's own
button or menu, which parks: the last frame stays under a scrim with a play button, and a click
resumes in the same window. A `limina suspend` (the control center's too), closing the window and a
stop all exit (`should_park_on_suspend`): a parked supervisor keeps the run lock and the SSH port,
and a command-line caller has no window to click.

**Refusal keeps the snapshot.** A worker that cannot restore exits 124 and the supervisor puts the
snapshot and record back: the devices differ from those saved (`RestoreRefused`), the VM cannot be
built from the snapshot, or setup fails before the VM is built (a disk or port in use). Once the VM
is built the guest may write its disk, so the snapshot is spent.

**Disk set.** A start of a suspended machine is refused by pre-flight when a disk's size or
modification time differs from what the suspend recorded, or a disk was added, removed or had its
read-only flag changed (`Suspended::disks`). This covers starts, not a resume from the still-open
window, nor flat `--disk` runs.

**What the resume follows.** The record beside the snapshot, `run/resume.toml` (`vmlib/resume.rs`), holds the choices baked into the guest
(`Suspended` in `vmlib/state.rs`); the resume uses them, whatever `vm.toml` says now.

**Restore streams frames.** The worker reads and validates the head, then reads RAM frames on a
thread of its own and a pool decompresses them into guest memory; the whole file is never held.
Restore is always into a fresh worker.

A flat `--disk` run keeps its snapshot beside the disk; the next run of that disk resumes it
(`--discard-suspend` cold-boots).

---

## 2. The decision

**Host-side VMM snapshot** (pause vCPUs, serialize vCPU, device, GIC and RAM state, end the worker),
not guest-side S4 hibernation:

- One file with one owner. S4 depends on disk swap, `resume=`, SELinux labeling, PSCI and in-place
  virtio freeze/restore, each able to rot across a distro update
  (`spikes/s4-hibernate/RESULTS.md`).
- It can grow into named snapshots; S4 gives resume-once.
- It does not depend on what the guest is, beyond s2idle on a button press, which a stock guest does.

HVF has no dirty-page log, so the RAM dump is stop-the-world. Write-protect faults
(`hv_vm_protect`) could build one if live snapshots ever need pre-copy.

---

## 3. The hard parts

| Part | Handling |
|---|---|
| GPU host state | recorded and replayed (§4) |
| In-flight GPU fences | drained before the capture and the RAM dump |
| Device threads | held off guest RAM during the dump (`DumpGate`); the ungated ones are in `docs/hardening-backlog.md` |
| vCPU and GIC state | HVF register and `hv_gic` state APIs |
| Device identity | vCPU count, memory layout, device slots and what each device offers are recorded; a mismatch is refused |
| Monotonic clock | continuous, through the vtimer offset; it must never step backwards |
| Wall clock | the PL031 is anchored to host `CLOCK_REALTIME`, the firmware's `GetTime` reads it, and the guest's s2idle thaw steps its clock. Stock F44 guest: +0.058 s guest-host after a 122 s gap (measured 2026-07-20). `managed_vm_suspends_and_resumes` asserts it |
| Networking | the new worker brings the NIC up and rebinds the SSH forward; in-flight connections are lost |
| RAM | chunked frames: zero chunks are holes, the rest lz4, each with a CRC. The GPU/fs shared-memory window is excluded |

### What HVF round-trips

Measured in `spikes/m9-hvf-state-roundtrip/RESULTS.md`: EL1 system registers and the in-kernel
GICv3 blob restore into a fresh VM. The ICC CPU-interface registers are not in the blob;
`ICC_RPR_EL1` cannot be set, so no interrupt may be in service at capture. Restore order: VM, GIC,
RAM, vCPU, MPIDR first, GIC state, ICC, system registers, GP/SIMD, vtimer offset, pending lines.

---

## 4. The GPU

The host GPU world dies with the worker, and the guest's drivers still hold every handle. Guest
drivers cannot rebuild it: the kernel knows nothing of Vulkan objects or of virgl's sub-objects, and
stock virtio-gpu has no s2idle PM ops. So the host does: the snapshot carries what is needed to
re-create it (the rutabaga journal, the renderers' own journals, resource contents, the Metal
transport's state) and the new worker replays it before the guest runs. The guest keeps its
contexts and does not notice. Design: `venus-snapshot-replay.md`.

- virtio-gpu stays `DRIVER_OK` across s2idle and is excepted from the quiesce oracle
  (`is_quiesce_holdout`); its transport is re-armed on thaw.
- A journal adopted by a restore must be re-stamped into the new journal's sequence as it is
  replayed, or the next suspend merges two epochs: test a second suspend/resume generation.
- Process-survival oracles stay green while the picture is wrong. Gates:
  `venus_session_preserved`, `vrend_session_restore`, `l2_metal_transport_restore`, and the
  desktop landmark tests.

---

## 5. Two-tier mapping

A stock guest suspends and resumes: the button, logind's s2idle and the host-side replay need no
limina component. A guest that ignores the button, or cannot enter s2idle (a virtiofs mount
refuses it), is not suspended and keeps running. Enhanced components add to this; they are not
required.

---

## 6. Machinery it rests on

- The reboot relaunch loop (`supervisor.rs`): suspended (126) and refused (124) are further worker
  exit dispositions.
- The window outlives the worker: a parked resume swaps a fresh worker's channels into it.
- At suspend the window saves its last frame as a splash (`run/splash.png`), shown until the resumed
  guest presents.
- The control plane reconnects; the guest agent sends `HELLO` again.

---

## 7. Milestones

- **M9.1** pause, RAM and vCPU snapshot. Guard: `l1_snapshot.rs` (raw seam).
- **M9.2** quiesced snapshot through the s2idle bracket, device state, GIC
  (`m9.2-quiesced-snapshot.md`). It is the only production path.
- **M9.3** GPU state across restore (§4).
- **M9.4** suspend/resume UX is built; named snapshots are not (§8).

### Speed

Lived-in 8 GiB guest, 2.5 GiB snapshot, felt end to end (measured 2026-07-20):

| build | suspend | resume |
|---|---|---|
| debug, lz4_flex safe codec | 27.2 s | 14.0 s |
| release, lz4_flex fast codec | 3.4 s | 3.7 s |

So: `lz4_flex` with `default-features = false`, and measure release builds only.

A blocking balloon inflation before suspend is rejected: it needs live guest cooperation and can
take tens of seconds under writeback, and zero-chunk holes already drop reclaimed pages for free.

---

## 8. Open

- **Named snapshots:** save, restore, clone, roll back, delete. They need the disk *contents* at the
  pause point (an APFS `clonefile` of each disk) bound to the snapshot, since a VM that keeps
  running diverges its disk from the frozen RAM; they must fail closed on a different disk set
  (`--disk`/`--cdrom` renumber the devices, `m10-multiple-disks.md`); and a clone needs a VMGenID
  reseed notification.
- Suspend/restore defects and limits: `docs/hardening-backlog.md` §Suspend/restore.
