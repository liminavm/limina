# Deliberate exceptions

Places where limina does something its own rules, a specification or a reader would not expect, on
purpose. A [design review](README.md) checks that each entry is still true and asks which are missing.

An entry says what we do, why, and what pins it. **No test** is an honest answer, and a standing
question for the next review. What is merely unfinished belongs in `docs/hardening-backlog.md`.

## Process and lifecycle

- **A restore cannot be asked for.** `limina` has no `--restore`: a snapshot at the armed path is
  consumed by the next worker, once. A restore that does not match the disk destroys it.
  *Pinned by* `managed_vm_suspends_and_resumes`.
- **The running-VM lock is on `run/lock`, not on `vm.toml`.** A save renames a new file over
  `vm.toml`, and a lock would stay on the old one. A save shares the lock, so that nothing starts
  while it writes. *Pinned by* `acquire_is_exclusive_and_status_tracks_it`.
- **Worker exit codes are written in several crates.** 125 (reboot) and 126 (suspended) are libkrun's
  own numbers, and 124 (restore refused) is a constant in both `limina` and `limina-vmm`: values that
  must agree. The
  supervisor has no libkrun dependency and shares no crate with the worker for them. *Pinned* from
  the outside: `managed_vm_suspends_and_resumes` reboots, and
  `l1_resume_with_other_vcpus_is_refused_and_keeps_the_snapshot` is refused.
- **`limina-vmm` builds the VM itself** where libkrun's `VmmBuilder` could, in one module
  (`src/krun/`; `docs/design/architecture.md`, D2.1). A few helpers beside it (wake, quiesce, power, and
  the sources of USB and audio devices) use libkrun's device types and `Vmm`. *Pinned* by every
  boot test.

## Panics

- **A pointer aimed at the wrong display stops the VM.** Where we aim is ours to know, and a silent
  mistake would be a pointer on the wrong screen. Where the pointer is read back is only logged,
  since other processes move it. *Pinned by* `a_miss_is_told_apart_by_the_display_it_lands_on` and
  `a_pointer_someone_else_moved_away_does_not_end_the_vm` for the readback; *no test* of the assertion on the aim.
- **Two policies for a panic.** `limina-gpu-host` aborts on a panic in any thread, and the worker
  catches one inside virglrs and goes on without 3D. The first process holds only GPU contexts; the
  second holds the guest's disks and network. *Pinned by* `a_panic_on_any_gpu_host_thread_ends_it`
  and `a_panic_under_the_lock_ends_the_renderer_and_not_the_caller`.

## Graphics

- **A guest over its GPU memory cap loses that client's context**, although Vulkan would let us
  answer "out of memory" for ever. *Pinned by*
  `runaway_guest_allocation_kills_the_client_not_the_vm`.
- **vrend advertises no multisampling** (`VREND_MAX_SAMPLES=1`). It is a mitigation for a device loss
  whose cause is open (`docs/graphics.md`). *No test.*

## Devices and files

- **A silent FIDO pre-flight is answered with a placeholder signature.** A real one would raise the
  Touch ID sheet that the pre-flight exists to avoid, and the placeholder fails every check a relying
  party makes. *Pinned by* `a_silent_preflight_answers_without_a_touch_id`.
- **The xHCI controller accepts two commands the specification refuses**: one on a slot that is not
  enabled (except Address Device), and one in the wrong slot state. A guest must be able to tear down
  a slot that a restore dropped. *Pinned by* `every_slot_command_sequence_matches_the_model`.
- **An unknown key in `vm.toml` is ignored**, so that an older limina opens a newer machine. It is
  logged, and a save keeps it. A change it must not miss raises `config_version`, which is refused.
  *Pinned by* `unknown_keys_are_tolerated_but_newer_versions_are_rejected` and
  `a_change_leaves_everything_else_as_written`.

## Tests

- **The test guest has an agent of its own** (`guest/limina-init/src/agent.rs`) that repeats part of
  `limina-agent`, so that product changes do not move what the harness stands on. *Pinned* for the
  product's agent by `l1_real_agent_binary_handshakes_and_powers_off`.
