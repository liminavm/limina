# Design review, 2026-12-23

Range: `f61b0550..93c40ed0` in limina and `dc455612..7bca67a3` in the libkrun fork.

Process: limina's `docs/reviews/README.md`. The reviewers and verifiers read code and ran nothing, so each finding is a hypothesis until it is reproduced.

| | Finding | Kind | Severity | Verdict | Outcome |
|---|---|---|---|---|---|
| O1 | A resume that fails before the VM is built deletes the suspended session; a taken SSH port is enough | bug | high | confirmed | fixed in c9ee02c2 |
| O2 | Machine state has no single owner: VmStatus knows two states, and callers disagree about a parked machine | design-change | medium | confirmed | agreed: one MachineState that every command, the control center and Settings use |
| O3 | On a parked machine, limina suspend waits 75 s and reports the wrong thing, and the center's Reset resumes it | bug | medium | confirmed | fixed in 4fb846fb |
| O4 | What a suspended session pins is kept in several hand-written lists, extended one fix at a time | design-change | medium | partly | the disk check in c95d7be2; the rest agreed, with A1 and A2: what a resume depends on is saved beside the snapshot |
| O5 | Flat runs kept the waits that 77695909 and 5aac0333 fixed for managed machines | bug | low | confirmed | fixed in 4fb846fb |
| O6 | The founding design documents contradict the code in places a reader relies on | mismatch | low | confirmed | fixed in d9bc684b |
| A1 | What a suspended guest needs to resume lives in state.toml, a file marked safe to delete and written without a lock | design-change | medium | confirmed | agreed: the resume shape goes beside the snapshot, and one that is missing is refused by name; state.toml keeps only what can be lost, behind a lock |
| A2 | A setting that shapes the machine is hand-carried through about twenty places, and its suspend lock through four | design-change | medium | confirmed | agreed: one table with a rule per setting, and a test that fails for a setting without one |
| A3 | Opening a .liminavm from Finder starts it at once, with whatever host access its vm.toml asks for, and the app never shows shares or microphone | design-change | medium | confirmed | agreed: a machine from elsewhere asks before its first start, and the Overview shows shared folders and the microphone |
| A4 | Saving Settings deletes every vm.toml key this build does not know, and overwrites edits made since the window opened | bug | medium | confirmed | fixed in b40ca8cc |
| A5 | The control center's page is implied by two booleans and which views happen to exist; Resources needs a page type and a home for its history | design-change | low | confirmed | agreed: the Resources page is built, with a Page type and a usage history each supervisor writes to its bundle |
| A6 | vm.toml takes a list of networks, but only the first is used, and switching the network off drops the rest | mismatch | low | confirmed | fixed in 4fb846fb |
| A7 | Saving settings and starting a VM do not exclude each other | bug | low | confirmed | fixed in b40ca8cc |
| T1 | A running machine whose vm.toml becomes unreadable cannot be stopped from the control center | bug | medium | confirmed | fixed in 4fb846fb |
| T2 | Start and Force Stop still block the control center's main thread | bug | medium | confirmed | fixed in 4fb846fb |
| T3 | Saving settings in an older limina deletes what a newer one wrote in vm.toml | bug | low | confirmed | fixed in b40ca8cc |
| T4 | The sabotage sweep refuses to run: 6 of its 99 targets are gone, and the range added no entry | bug | medium | confirmed | fixed in f94beb39 |
| T5 | Three recorded exceptions are wrong or incomplete | mismatch | low | partly | fixed in b40ca8cc and with this file |
| T6 | Design documents used as references contradict the code, CLAUDE.md or themselves | mismatch | medium | confirmed | fixed in d9bc684b |
| T7 | The guest's reported memory use is kept twice, each copy with its own expiry | cleanup | low | confirmed | fixed in c95d7be2 |
| T8 | New code was inserted between doc comments and the items they describe | cleanup | low | confirmed | fixed in c95d7be2 |

## Overall

I read both commit ranges, the fix commits' messages, and the state code in center, vmlib, supervisor, session and window at head. Nothing was run.

**The overall design does not need to change.** The process split, the flock as liveness, one-shot resume inside `spawn_worker`, and merge-saves of state.toml all hold up. Two rules in the lifecycle layer do need one owner. "What state is this machine in" is still decided separately by each caller. "What happens to a consumed snapshot" destroys it by default.

**Defects fixed in the range, by cause:**
1. **Machine state derived by each caller, or "done" said too early.** Commits: 77695909, 5aac0333, 3895b107, 7e606809. Patterns: "One fact, held twice" and "'Done', said too early". The types still allow it, because `VmStatus` has only Stopped and Running (findings 2, 3, 5).
2. **A resume that fails and costs the session.** Commits: f6f4230b, 9a50d80d. Patterns: "A failure that leaves things half done" and "An error that has lost its reason". Still open, because only exit 124 keeps the snapshot (finding 1).
3. **Settings that no longer fit a suspended session.** Commits: 7e606809, 9a50d80d, 32619e09, 967005ef, each adding fields to a hand-kept list. Patterns: "A suspend that leaves something out" and "One fact, held twice". The shape is still there (finding 4).
4. **Several displays and what AppKit reports.** Commits: dc34df44, facea72e, 459de275, 4565d252, 580811cf. Patterns: "One, where there can be several" and "Another actor's doing, taken for ours". Each fix observes or keys by slot. I found no remaining instance in the code I read, but I did not audit the window code.
5. **Layout and AppKit focus slips in the center.** Commits: f9e611f7, f9f01638, 77fbaec5, 1ce769f1, 02032a35. These belong to no listed pattern apart from e0c31c29, which is already listed, and share no structural cause.
6. **Tests that sampled before the state they wanted.** Commits: 18fad3a5, 3faa700b, 337b5ea7, f3b49212, 251f2376, 8c6fc4c7. No listed pattern covers test oracles; "An answer that outlives what it was true of" is the nearest.

**libkrun 7bca67a3 (suspend within the VM's own memory):**
- A zero frame is skipped on restore only where `mincore` says no page is held, so a boot payload already in RAM is still overwritten.
- Frame sizes are bounded before they are used.
- The snapshot is published by rename after the write.
- The production path matches the code's own reasoning; I found nothing to report there.

**Not covered.** - **Not read in depth:** virtio/gpu `ext.rs`, `virtio_gpu.rs`, `worker.rs` and `gpu_snapshot.rs` beyond the commit description; the rest of the center's views; the display and input trait port in limina-vmm; most of `crates/limina/src/window` outside the park, resume and close paths; `docs/graphics.md` and `docs/input-and-windows.md` against the code.
- **mincore claim:** that compressed and swapped pages are reported as held rests on the comment and the spike it cites. I did not check it.
- **Finding 1 needs a run to confirm the ending.** Start A with an automatic port, suspend it from its window, start B with an automatic port, then click Resume in A. A cheaper L1 version is `restore_from` a good snapshot while another process holds the disk's flock.
- **Finding 3 is a race.** How often it loses was not measured.
- **Test-only complexity:** I found no public knob that production never varies in the lifecycle code read. `SnapshotFile::ram_off` and `Src::Mem` are `cfg(test)`. This was not a systematic sweep.

### O1. A resume that fails before the VM is built deletes the suspended session; a taken SSH port is enough

Reviewer: bug, high. Verifier: **confirmed**, bug, high.

**Evidence.** `crates/limina/src/supervisor.rs:473-520`: `take_pending_resume` renames the snapshot to `.consumed` and clears the record before the worker starts.
`crates/limina-vmm/src/krun/mod.rs:918-951`: only failures of `build_microvm` become exit 124 (refused).
Two steps before that return plain errors, so the worker exits 1:
- `boot` calls `build_resources(spec)?` first. That reaches `net_device` (mod.rs:251), then `netd_forwards`, commented "each bound now so a taken port fails before the boot", then `TcpListener::bind` (`netd.rs:67-75`).
- `crates/limina-vmm/src/main.rs:858`: `lock_writable_disks(&disks)?` runs before `krun::boot`.
`crates/limina/src/session.rs:498-508` and `crates/limina/src/main.rs:2679-2688`: any code other than 124 removes `.consumed`.
`session.rs:550`: an error from the spawn itself also never calls `keep_refused_snapshot`.
The port really is free while a VM is parked: the worker binds it (`forward.rs:6-13`), the worker is gone, and `allocate_ssh_port` probes by binding (`forward.rs:117-139`). An in-place resume runs no pre-flight and reuses the old port (`supervisor.rs:681`).
The three refusal tests in `l1_snapshot.rs` (505-640) cover a device mismatch, other vCPUs and a damaged file, not these paths.

**Scenario.** VM A runs with an automatic SSH port, 2222, and is suspended from its window, so it parks. VM B is started with an automatic port. 2222 is free, so B takes it. The user clicks Resume in A's window. A's new worker cannot bind 2222 and exits 1 before any guest code runs. `session.rs` deletes `.consumed`, and the window says the worker crashed and that the next start will boot fresh. A's session is lost although its snapshot and disk were both good. A disk lock held for a moment by another run ends the same way.

**Recommendation.** Invert the default: a consumed snapshot is deleted only once the guest is known to have run.
- **Worker:** report "restored, vCPUs released" to the supervisor (a line on the control link, or a marker file). Until then, any exit or spawn failure puts the snapshot back through `keep_refused_snapshot`.
- **Ownership:** hold the consumed snapshot in one value returned by `take_pending_resume`, with explicit `commit` and `put_back`, so `session.rs` and `main.rs` stop deciding separately.
- **Port:** separately, let an in-place resume choose a new automatic port, or hold the port while parked.
- **Order of work:** write the L1 test with a held disk lock first and see it fail.

**Verifier.** Traced end to end at 93c40ed0; I could not refute it. take_pending_resume renames the snapshot to .consumed and clears the record before the worker runs (crates/limina/src/supervisor.rs:473-520). In the worker, lock_writable_disks(&disks)? (crates/limina-vmm/src/main.rs:858) runs before krun::boot. build_resources(spec)? is the first line of boot (crates/limina-vmm/src/krun/mod.rs:883) and reaches net_device, then netd_forwards (mod.rs:840-848), then TcpListener::bind (netd.rs). This also holds for the default --net (NetBackend::Auto), not only netd. Both are plain errors; only build_microvm failures become exit 124 (mod.rs:920-951). session.rs:498-508 keeps the snapshot only on 124 and otherwise removes .consumed; main.rs:2679-2688 does the same.

The port scenario is real. The worker owns the listener, so a parked VM's port is free, and allocate_ssh_port picks it for the next VM (forward.rs:131-139). An in-place resume calls no allocator and no pre-flight: spawn_worker reuses the port the run already had. The window then says the worker crashed and the next start 'will boot fresh' (window/mod.rs:3759-3776). A fresh `limina start` is mostly protected, because the port and disks are checked before the spawn, so the in-place resume is the main exposure. session.rs:550 (spawn error) also never puts the snapshot back.

The refusal tests in l1_snapshot.rs cover a device mismatch, other vCPUs and a damaged file only. No document or exception accepts this loss; supervisor.rs:71-72 says a refusal must never cost the session.

**Verifier's recommendation.** The direction is right, but the proposed signal is unsafe as worded. If the worker reports AFTER the vCPUs are released, a worker that dies between the release and the report has already let the guest write its disk. Putting the snapshot back then applies stale state over an advanced disk, which is the corruption that single-use consumption exists to prevent. The commit must be durable BEFORE the first vCPU is released, and an unknown outcome must count as committed.

Smallest safe fix first: with restore_file set, every worker failure before build_microvm (disk lock, build_resources, handler installs) exits 124, and the supervisor calls keep_refused_snapshot when the spawn itself fails before any worker started. Then make the in-place resume pick a new port when the automatic one is taken. Write the RED L1 test with a held disk lock, plus one with a held forward port.

### O2. Machine state has no single owner: VmStatus knows two states, and callers disagree about a parked machine

Reviewer: design-change, medium. Verifier: **confirmed**, design-change, medium.

**Evidence.** `crates/limina/src/vmlib/runtime.rs:85-98`: `VmStatus` is Stopped or Running. Each caller adds the rest itself:
- `center/model.rs:94-99`: snapshot file plus the live `parked` report, turned into `Phase` in `center/cards.rs:12-48`.
- `center/settings_window.rs:868-869`: lock plus snapshot file.
- `vmlib/preflight.rs:252-258`: snapshot file plus record.
- `runtime.rs:227-230`: record plus the file it names.
- `main.rs:1191-1210` (`limina ls`): lock only, so a suspended machine reads "stopped". `docs/ui-test-plan.md:84` records that, while `vmlib/state.rs:21-22` says the record is what `limina ls` shows.
- `main.rs:1398-1430`: the flat path has its own `AllParked` answer, which the managed path lacks.
- `runtime_ctl.rs:591`: `limina reset` refuses a parked guest, while the center's Reset accepts one.
`docs/hardening-backlog.md:420-426` already asks for one shared helper. Its claim that the center shows a parked VM as running is out of date, since `model.rs:99` now reads `parked`.

**Scenario.** Two wrong results come from this today: the managed `limina suspend` and the center's Reset both mishandle a parked machine (next finding). Any new command starts from Running or Stopped and has to remember parked, suspended and winding-down again. 77695909 and 5aac0333 were each fixed in one caller's wait rather than in the state itself.

**Recommendation.** Give vmlib one `MachineState` enum: Stopped, Suspended, Running, Parked, and SettlingAfterExit while the disks are still held. One function computes it from the lock, the snapshot file and the runtime socket. Commands, center, Settings and pre-flight all match on it, so the compiler names every place that forgets parked. Keep the center's Busy and Stopping as an overlay on top. Let it cover flat runs too, by taking the disk and snapshot path rather than a bundle. The owner should decide, since it touches the CLI's output.

**Verifier.** VmStatus has only Stopped and Running (crates/limina/src/vmlib/runtime.rs:85-93), and callers add the rest in different ways. center/model.rs uses the lock, the snapshot file and the live parked report, and cards.rs:12-41 turns that into Phase. settings_window.rs save() uses the lock plus the snapshot file. preflight::check_suspended uses the snapshot file plus the record. suspend_stamp uses the record plus the file it names. cmd_ls uses the lock only (main.rs:1204-1222), although state.rs says the record is what `limina ls` shows. The flat path has AllParked (main.rs:1398-1430); the managed cmd_suspend has no equivalent.

The need is already recorded: docs/hardening-backlog.md:420-426 asks for one shared helper. What is new is that the center half of that entry is out of date (the model now reads `parked`) and that finding 3 shows two wrong results from it. One example is weaker than stated: `limina reset` and the center's Reset are different operations (a worker relaunch behind a debug lever, against stop plus start), so their different answers are not by themselves a disagreement about state.

### O3. On a parked machine, limina suspend waits 75 s and reports the wrong thing, and the center's Reset resumes it

Reviewer: bug, medium. Verifier: **confirmed**, bug, medium.

**Evidence.** **Suspend.** `crates/limina/src/main.rs:1328-1335` passes any Running VM to `suspend_and_wait`. There, `before` is the stamp of the snapshot the parked machine already has (`runtime.rs:161-172`). No new one is written, because no worker is being monitored (`session.rs:510-518` is blocked in `recv`). `landed` stays false until 75 s, when the verdict is `NotSuspended`: "no snapshot was recorded … is woken and keeps running".
**Reset.** `center/controller.rs:1086-1093` allows Reset for `live`, which includes `Phase::Parked`. `center/spawn.rs:165-179`: `reset_vm` stops, waits, then calls `start_vm`. A parked window that is told to stop exits and leaves the snapshot pending (`window/mod.rs:4028-4037`), so `start_vm` resumes it. The alert says it "restarts at once, like pressing a reset button: anything not saved in it is lost" (`controller.rs:2285-2296`). `docs/ui-test-plan.md:242` requires a cold boot from Reset, and line 133 lists Reset for a machine suspended from its window.

**Scenario.** The user suspends a machine from its window, then runs `limina suspend <name>` from a script. It hangs for 75 s and fails, although the machine is already suspended. Or the user picks Reset… on that machine's card because the guest is stuck, and confirms. The same stuck session comes back.

**Recommendation.** - **Suspend:** answer "already suspended" at once when the supervisor reports `parked`, as the flat path does.
- **Reset on a parked machine:** either do not offer it, matching `limina reset`, or discard the suspended session between the stop and the start. The second matches the alert's words.
- **Tests:** add a parked case to the vmdef tests and to B10 of the UI plan. Both fixes fall out of the state enum if that is accepted.

**Verifier.** Suspend: cmd_suspend sends any Running VM to suspend_and_wait (main.rs:1328-1335). A parked supervisor holds the run lock. `before` is the stamp of the existing snapshot, and no worker is monitored because session.rs is blocked in resume_rx.recv(). So landed stays false, running stays true, and suspend_verdict gives NotSuspended only at 75 s (runtime.rs:161-222). The parked check inside that loop is reached only once `landed` is true, so it does not help.

Reset: `live` includes Phase::Parked and enables resetClicked (center/controller.rs, allowed()). reset_vm does stop_vm(force), wait_stopped, start_vm (center/spawn.rs:165-179). A stop on a parked window exits and deliberately leaves the snapshot pending (window/mod.rs, 'Parked (task #18)' branch). start_vm runs plain `limina start`, whose spawn consumes that snapshot, so the old session resumes. That contradicts the alert text, and B10's cold boot, which docs/ui-test-plan.md writes for a running machine. Line 133 of the plan does list Reset as enabled for a parked machine. vmdef.rs has no parked case. No data is lost by either fault, so medium is the ceiling.

### O4. What a suspended session pins is kept in several hand-written lists, extended one fix at a time

Reviewer: design-change, medium. Verifier: **partly**, design-change, medium.

**Evidence.** The same fact, which settings a saved session fixes, is held in these places:
- `vmlib/state.rs:97-146`: `Suspended` keeps granule, nested, metal, machine, memory layout and page reporting.
- `supervisor.rs`: one `*_for_spawn` function for most of those fields, each with its own `SPAWNED_*` static.
- `session.rs:476-487` and `main.rs:2655-2664`: two copies that build the record.
- `center/settings.rs:139-159`: `apply` guards vCPUs, memory, granule, machine and display under `caps.suspended`, but writes `cfg.hardware.tpm` and `apply_nic` unconditionally.
- `center/settings_window.rs:319-357` resets the controls, including network and TPM, and lines 745-775 disable them.
In this range the lists grew in 7e606809, 9a50d80d (a lost session), 32619e09 (network, TPM) and 967005ef (display).
`Suspended` does not record vCPUs, memory size, disks, network or TPM. The worker compares device slots and offered features, and by its own comment leaves out a disk's capacity (`snapshot.rs:187-203`). `docs/design/vm-definitions.md:146` says a snapshot records the disk set and fails closed on a mismatch. I found no such check: `git grep 'disk set|st_ino|disk.*identity'` over vmlib, supervisor.rs and limina-vmm returned only two unrelated identity comments.

**Scenario.** A new hardware setting is added to `vm.toml` and Settings. Nothing makes its author touch the guard in `apply`, the reset of the control, its enabling or the record. The result is a session the worker refuses, which is what vCPUs, network, TPM and display each needed a fix for. Separately, someone edits the disk path in `vm.toml`, or replaces `root.raw`, while the machine is suspended. The device slots match, the resume is accepted, and the guest writes its old filesystem state over a different disk.

**Recommendation.** Save the resolved machine with the snapshot: one serialized struct holding the hardware, devices and the disk set (id, path, size, and an identity such as inode plus modification time). A resume starts from it instead of from `vm.toml`. Settings then asks one function which fields differ or are pinned. The per-field `_for_spawn` functions and statics collapse into it. Do the disk check first: it is small, it is what the design document promises, and it guards against the worst outcome.

**Verifier.** Holds: the pinned facts are spread over Suspended (vmlib/state.rs:97-146), the per-spawn functions, two copies that build the record (session.rs:476-487, main.rs:2655-2664), Form::apply, and the Settings reset and enable lists. Disks are not checked either. Suspended has no disk field. DeviceFingerprint leaves out disk capacity by design (libkrun src/libkrun/src/vmm/snapshot.rs:187-203), and only console and gpu implement snapshot_topology, so block adds nothing. docs/design/vm-definitions.md:146 states a fail-closed disk-set check that does not exist. That part is a real mismatch, and it could corrupt a disk swapped or replaced while suspended.

Overstated:
(a) apply() writing TPM and network unconditionally is not a live bug: save() calls set_state first, which resets those controls to the saved values when suspended (settings_window.rs:319-357, 860-875).
(b) 'A session the worker refuses, which is what vCPUs, network, TPM and display each needed a fix for' is not what the commits say. 9a50d80d fixed a lost session for vCPUs and memory. 32619e09 and 967005ef record owner decisions from the UI test run, and a display mode is explicitly not compared on restore.
(c) The missing disk check is partly known: m9-suspend-resume.md:857-865 files it as owed, for named multi-disk snapshots, and exceptions.md says a restore that does not match the disk destroys it.

**Verifier's recommendation.** Do the disk check first, as its own small bug or mismatch fix. Do not key it on the inode: bundles are meant to be copied (state.toml 'travels with a Finder-copied bundle', state.rs:6-8), and a copy or restored backup gets new inodes, so a valid session would be refused. Compare the ordered disk list, read-only flag, size and modification time as left at the suspend, with a refusal that keeps the snapshot. For the larger change, save only what the guest is pinned to; host-side settings (reclaim modes, SSH port, name, colour) must keep following vm.toml on a resume.

### O5. Flat runs kept the waits that 77695909 and 5aac0333 fixed for managed machines

Reviewer: bug, low. Verifier: **confirmed**, bug, low.

**Evidence.** `crates/limina/src/main.rs:1345-1385`: `cmd_suspend_flat` returns success as soon as the snapshot file exists. The worker publishes it by rename inside `save_snapshot` (`src/libkrun/src/vmm/mod.rs:971`) and exits only afterwards, still holding its disk locks (`limina-vmm/src/main.rs:858`), with the supervisor still up.
`crates/limina/src/lifecycle.rs` `stop_pid`: returns when the supervisor has exited and never looks at the disks.
The managed equivalents wait for both: `vmlib/runtime.rs:174-183` for the supervisor to settle and `runtime.rs:239-270` for the disks.

**Scenario.** A script runs `limina suspend disk.raw && limina --disk disk.raw --ssh-port 4444`. If the old supervisor or worker is still winding down, the second command can fail on the port or on "already attached read-write". If the second worker is the one that hits the disk lock, finding 1 applies and the session is deleted. `limina stop --force disk.raw` followed by a start has the same 15 to 50 ms gap that 5aac0333 measured. The race is narrow; how often it is lost needs a loop of flat suspend and restart.

**Recommendation.** Use one wait for both kinds of run: the supervisor has exited (or parked) and the writable disks are free. `a_disk_is_held` needs only disk paths, so it can take them instead of a bundle. Then have `cmd_suspend_flat` and `stop_pid` call it.

**Verifier.** cmd_suspend_flat returns as soon as snap.exists() (main.rs:1345-1385). The worker publishes the file by rename inside save_snapshot (libkrun src/libkrun/src/vmm/mod.rs, after write_streaming) and only then calls stop(126) (crates/limina-vmm/src/krun/mod.rs:1154-1157), so at that moment it still holds the disk locks and its forward port, and the supervisor is still up. lifecycle::stop_pid (lifecycle.rs:236-254) waits only for the supervisor to exit. The managed paths wait for the supervisor to settle (runtime.rs:174-183) and for the disks (runtime.rs:239-270).

The code comment justifies using the snapshot rather than process death because of zombies, but lifecycle::exited already treats a zombie as exited, so that reason does not block the fix. A second start that fails on the supervisor's own port check does so before consuming anything; only a second worker that meets the disk lock loses the session through finding 1. The window is short and the second start has its own launch delay. How often it is lost needs a run: a loop of `limina suspend <disk>` followed at once by `limina --disk <disk>`, headless and windowed.

### O6. The founding design documents contradict the code in places a reader relies on

Reviewer: mismatch, low. Verifier: **confirmed**, mismatch, low.

**Evidence.** **`docs/design/architecture.md`**
- Line 46 says limina is "two processes"; the control center, `limina-gpu-host` and `limina-netd` are processes of their own, and the worker is started by launchd (`supervisor.rs` `launch_worker`).
- Lines 174-207 prescribe a patch series with `UPSTREAM_REV` and "not a long-lived fork branch"; `CLAUDE.md` and `third_party/manifest.toml` use exactly such a branch.
- Line 124 names `window.rs`, now `window/`.
- This range edited the file (20 insertions, 22 deletions) without touching those parts, and `exceptions.md` cites it.

**`docs/design/m9-suspend-resume.md`**
- Line 3 says "DESIGNED … not yet started", above sections marked SHIPPED.
- Lines 757-760 say a "menu/CLI" suspend parks the window and the title gains "— Suspended". A CLI suspend exits (`window/mod.rs:1381-1388`), and 2ef31cc4 replaced the title with a header bar.

**`docs/design/vm-definitions.md`**
- Line 143 still says the lock is on `vm.toml`, corrected only in the preamble.

**Scenario.** Someone changing the suspend path reads that a `limina suspend` parks the window, and writes a wait for `parked` that never comes. Someone changing libkrun follows §3.3 and starts a patch series. A design review held against these files reports the code as wrong when the text is.

**Recommendation.** Rewrite each as what is true now, as `CLAUDE.md`'s rule on durable documents asks:
- **architecture.md:** a current process list and the fork model, keeping the decisions table and dropping §3.3 and the founding layout tree.
- **m9-suspend-resume.md:** the shipped snapshot, consume, park and refuse rules first, with the investigation notes removed.
- **vm-definitions.md:** fold the preamble's corrections into the body, and say plainly that the disk set is not checked until it is.

**Verifier.** Each cited passage reads as claimed at head. architecture.md:46 says 'two processes'. Its section 3.3 (from line 174) prescribes a quilt or format-patch series with UPSTREAM_REV, 'not a long-lived fork branch', against the fork model in CLAUDE.md. Line 124 names crates/limina/src/window.rs, now a directory. The range changed that file by 20 insertions and 22 deletions, on the display and input traits and build flags only, and exceptions.md cites it for D2.1.

m9-suspend-resume.md:3 says 'DESIGNED ... not yet started' above sections marked SHIPPED. Its park paragraph (about lines 757-760) says a 'menu/CLI suspend' parks and the title gains '— Suspended'. should_park_on_suspend returns false for an external suspend (window/mod.rs:1381-1388), and the header bar shows the state as a subtitle and pill (headerbar.rs). vm-definitions.md:143 still puts the flock on vm.toml; only the preamble corrects it.

One mitigation: architecture.md section 4 already carries an 'As-built deltas' note telling readers to trust the workspace over the founding layout tree, so that part is flagged. Section 2 and section 3.3 have no such note.

## Ahead

The base is sound for the next pages. The pure and AppKit halves of the control center are split. Library snapshots run off the main thread, one at a time. Phase is one enum with mostly exhaustive matches. The runtime socket tolerates lines it does not know, so new report lines are cheap. Pre-flight has one implementation per check. A newer config_version, an unparsable vm.toml and a uuid used as a path are all handled.

Four things should change before Networks, USB and distribution land:
- What a suspended guest needs in order to resume is kept in state.toml, a file documented as disposable.
- A setting that shapes the machine is hand-carried through about twenty places.
- vm.toml is treated as trusted, and it is rewritten whole from what this build understands.
- The schema's list of networks is read as one entry.

The page state (finding 5) is a smaller job, best done together with the Resources page.

On hot paths, I read the added lines of limina-display and searched the added lines of libkrun's virtio-gpu for locks, clones, formatting and allocations. I saw nothing new per frame or per command that calls for a design change. The only waste I noticed is in the control center: each snapshot stats every machine's disks several times (`disk_bytes` runs twice per row, plus `disks_line` and pre-flight). It is off the main thread, so I did not raise it.

Everything was checked by reading code at 93c40ed0 and 7bca67a3. Nothing was run.

**Not covered.** - Not read: the window and input code, the guest agents and limina-proto, limina-netd, the xHCI device, and most of limina-vmm's argument parsing.
- libkrun: only the added lines of the virtio-gpu diff were searched, plus the snapshot layout check. The snapshot rewrite and the ffier port were not reviewed for correctness.
- Roadmap and hardening backlog: read by headings and by the sections on networking, USB, suspend and the control center, not in full.
- m9-suspend-resume.md, input-and-windows.md, graphics.md and ui-test-plan.md were not read in full. The 2026-07-01 review was only searched for these topics.
- Needs a run, finding 1: suspend a managed VM that has learned the Split layout, delete state.toml, start it. The same run without the deletion is the control.
- Needs a run, finding 3: open a bundle that has a share, from the packaged app, to see which macOS prompts appear.
- How likely the state.toml write race is was not measured.

### A1. What a suspended guest needs to resume lives in state.toml, a file marked safe to delete and written without a lock

Reviewer: design-change, medium. Verifier: **confirmed**, design-change, medium.

**Evidence.** crates/limina/src/vmlib/state.rs:7-9 calls the file "Deliberately disposable", :19 calls [suspended] "STATUS ONLY", and :307 writes "safe to delete" at its top. The record has since become an input to the resume: nested_virt, gpu_metal, machine, mem_layout and page_reporting (state.rs:138-172) decide the worker's arguments in supervisor.rs:772-831. With no record, elastic_mem.rs:187-189 takes `saved.unwrap_or(MemLayout::Whole)`. libkrun refuses a different RAM layout or virtio-mem region (third_party/libkrun/src/libkrun/src/vmm/builder.rs:1796-1815). After a refusal, keep_refused_snapshot writes a record whose fields are all None (supervisor.rs:86-96), so the next try is refused too. Every setter is an unlocked load, modify and save over one shared state.toml.tmp (state.rs:185-313). It is called from the monitor thread (session.rs:488), throwaway window-save threads (window/mod.rs:4003-4005) and the learner threads (elastic_mem.rs:365, page_reporting.rs:150). A search for lock/LOCK in state.rs finds nothing, while the same search finds the mutexes in runtime_ctl.rs. load() returns None on any parse error (state.rs:177-180), and the next setter then starts from the default (state.rs:186).

**Scenario.** A managed VM has learned the Split layout and is suspended. The user deletes state.toml, as its first line allows. The resume builds the Whole layout, the worker refuses it, and the replacement record says nothing, so every later resume is refused. The only way on is to discard the session. The same loss follows if a window-save thread loads the file just before the monitor writes [suspended] and saves just after. It also follows if an older limina cannot parse a value written by a newer one and then saves the window position.

**Recommendation.** Make one type for the resume shape. Have spawn_worker return it, and store it with the snapshot: in the snapshot's own head, or in run/ beside it, written before the snapshot takes its final name. A missing or unreadable shape should be refused by name, not guessed. That also removes the SPAWNED_* statics and the three places that build the record (session.rs:479, main.rs:2655, supervisor.rs:88). Keep state.toml for what really is disposable, and put a lock around its load-modify-save. Do this before networks and passed-through USB devices add more to the shape.

**Verifier.** Read at 93c40ed0; paths under crates/limina/src unless stated. state.rs:7-9 calls the file disposable and says deleting it only forgets the window placement. :19 says "STATUS ONLY" and :307 writes "safe to delete"; docs/design/vm-definitions.md:43-44 repeats it. But supervisor.rs:495 loads the record, and :772-831 derives --nested-virt, --acpi, --gpu-metal, page reporting and the memory layout from it.

Deleted-file path: take_pending_resume still resumes, because the snapshot file alone decides (:477-515). The record is None, so elastic_mem.rs:187-189 picks Whole. For a Split guest libkrun rejects the RAM layout (builder.rs:1796-1808); for a Probe guest it rejects the virtio-mem region (:1811-1822). limina-vmm/src/krun/mod.rs:937-948 turns both into exit 124. keep_refused_snapshot then writes a record of Nones (supervisor.rs:86-96). That is worse than no record: machine_for_spawn reads a None machine as DeviceTree (:417), so an ACPI VM now also resumes on the wrong machine.

No test covers a missing record: a_refused_resume_keeps_the_suspended_session (supervisor.rs:1535) checks only that the snapshot path survives. The setters are unlocked load-modify-save over one shared toml.tmp (state.rs:185-315), and window/mod.rs:4003 does run one on a throwaway thread.

Two limits. The race is real by reading but very narrow, since the window save must straddle the worker's exit. The snapshot itself is kept, so a hand-written record would still recover the session.

**Verifier's recommendation.** As proposed, with two additions. Flat runs legitimately have no record, and old records legitimately lack fields, so "missing shape" must be refused only for a managed VM whose snapshot was written with the new format. keep_refused_snapshot should not invent a record of Nones when it consumed none. The smallest first step is to correct the "safe to delete" and "STATUS ONLY" texts and add the lock. Keeping the shape beside the snapshot in run/ avoids putting limina policy in libkrun's snapshot head.

### A2. A setting that shapes the machine is hand-carried through about twenty places, and its suspend lock through four

Reviewer: design-change, medium. Verifier: **confirmed**, design-change, medium.

**Evidence.** `metal_transport` as the example. Schema: schema.rs:392 and :405. Flat flag: main.rs:410. Definition to Cli: main.rs:1801. SessionConfig and WorkerSpec: main.rs:2577 and :2636, session.rs:87, :154, :246, :351 and :370, supervisor.rs:337 and :1285. Spawn decision: a static, a getter and a function at supervisor.rs:383-437, applied at :802-812. Suspend record: state.rs:157, session.rs:483, main.rs:2659, supervisor.rs:92. Worker: limina-vmm main.rs:240 and :931, config.rs:132. Settings: settings.rs:42, :104 and :151, settings_window.rs:95, :347, :712, :769 and :1145. "Locked while suspended" is stated separately in Form::apply (settings.rs:138-157), set_state (settings_window.rs:319-353), the setEnabled calls (:756-777) and the lock notes (:800-806). One-run overrides are also applied by two functions, cfg_with_overrides (main.rs:1105) and cli_from_definition (main.rs:1659). Three commits in this range each added locks for settings the previous one had missed: 7e606809 (page size, machine, TPM reset), 9a50d80d (vCPUs and memory, whose message says the session was lost), 967005ef (display).

**Scenario.** Host USB passthrough adds a per-VM device list. It is added to the schema, the Cli and the worker, but not to Form::apply's suspended branch or to the record. The user edits it on a suspended VM. The resume offers a different device set, and the worker refuses the session, which is what 9a50d80d fixed for vCPUs.

**Recommendation.** State one rule per setting in one table beside the schema: free while suspended, held by the session, or taken from the snapshot. Derive Form::apply, the enabled state, the reverted value and the lock note from it, with a test that fails when a VmConfig field has no entry. Separately, group the machine's shape into one struct that main, session and supervisor pass whole, so that a new field touches the schema, the worker and the table. Apply StartOverrides to VmConfig once, and have cli_from_definition read only the result.

**Verifier.** A grep for metal_transport and gpu_metal finds the listed production sites: schema.rs:392/405, main.rs:410/1801/2577/2636/2659, session.rs:87/154/246/351/370/483, supervisor.rs:92/337/388/426/802-812/1285, state.rs:157, settings.rs:104/151, settings_window.rs:348, and limina-vmm main.rs:240/931 with config.rs:132.

The suspend lock is stated separately in Form::apply (settings.rs:138-157), set_state (settings_window.rs:319-353), the setEnabled calls and the lock notes. The copies already differ: Form::apply writes tpm (:144) and the NIC (:157) without checking caps.suspended, so those two rely only on the window reverting and disabling its controls. The three cited commits each extend the locks, and 9a50d80d's message says the session was lost.

The USB scenario is hypothetical. Its cost is now lower than in 9a50d80d, because any failed restoring build exits 124 and the snapshot is kept (limina-vmm/src/krun/mod.rs:940-948). Three follow-up fixes in one range still justify medium.

### A3. Opening a .liminavm from Finder starts it at once, with whatever host access its vm.toml asks for, and the app never shows shares or microphone

Reviewer: design-change, medium. Verifier: **confirmed**, design-change, medium.

**Evidence.** scripts/build-app.sh:395-408 registers .liminavm as a document type. application:openURLs: checks only that vm.toml exists and that the VM is not running, then calls spawn::start_vm (crates/limina/src/center/controller.rs:249-274). VmConfig::validate requires a share path to be absolute and nothing more (vmlib/schema.rs:60-74). check_shares checks that it exists, is not a symlink and is a directory (vmlib/preflight.rs:426-452). [[share]] defaults to read-write (ShareEntry.ro, schema.rs), [[disk]] accepts any absolute path, and hardware.mic can be true. A search for "share" and "mic" in crates/limina/src/center finds no display of either; the only [[share]] hits are in tests in trouble.rs. The control is that the same search finds "shared network" in cards.rs. docs/design/distribution.md does not mention bundles from other people.

**Scenario.** Once limina is distributed, someone downloads a ready-made VM whose vm.toml has `[[share]] path = "/Users/<name>"`, or a [[disk]] with the absolute path of another VM's image. A double click boots the stranger's guest with that directory or disk writable. The card and the details page show no share, so the user cannot see what was given.

**Recommendation.** Decide the trust model before the first public build. A simple one: a bundle that this Mac did not create, or that carries the quarantine attribute, opens on its details page rather than starting. That page lists what it reaches outside its own directory (shares, external disks, microphone, bridged network) and asks once. Keep the approval outside the bundle, keyed to those grants, so that editing them asks again. List shares and microphone on the Overview in any case. Host USB devices and privileged-helper requests should go through the same approval, since docs/design/privileged-helper.md relies on the user having chosen the device.

**Verifier.** controller.rs:249-274 checks only that vm.toml exists and that the VM is not running, then calls spawn::start_vm. start_vm runs the pre-flight and spawns `limina start` with no question (center/spawn.rs:55-77). VmConfig::validate checks the version and that share paths are absolute (schema.rs:53-74). check_shares only requires a real directory (preflight.rs:426-452). resolve_path accepts any absolute disk path.

A word search for share, mic and microphone in center/ finds no display of either; the [[share]] hits are tests in trouble.rs. No document on bundles from other people was found: the quarantine and untrusted hits in docs concern the app itself or the guest.

Corrections. External disks are shown by path in disks_line (center/model.rs:380-384), but only for a VM in the library. bundle::list reads only the library directory (vmlib/bundle.rs:377-394), so a bundle opened from Downloads gets no card or details page at all. Limits on the harm: the microphone still needs macOS's own prompt (comment in scripts/build-app.sh), and a disk held by a running VM is refused by its lock. The app has no public build yet.

**Verifier's recommendation.** As proposed, but "open on its details page" does not work for a bundle outside the library, which has no row. Opening one should show its own confirmation sheet listing shares, external disks, microphone and bridged network, or import it into the library first. Showing shares and the microphone on the Overview is worth doing now, independently of the trust model.

### A4. Saving Settings deletes every vm.toml key this build does not know, and overwrites edits made since the window opened

Reviewer: bug, medium. Verifier: **confirmed**, bug, medium.

**Evidence.** VmBundle::load parses straight into VmConfig, and VmBundle::save serializes that struct over the file (crates/limina/src/vmlib/bundle.rs:146-166). A search for flatten, serde_ignored and toml_edit in the crate finds nothing that keeps unknown vm.toml keys; the control search for toml::from_str finds the loaders. Save applies the form to `o.cfg`, read when the window opened, and does not read the file again (settings_window.rs:718-722 and :860-889). docs/reviews/exceptions.md says unknown keys are ignored "so that an older limina opens a newer machine". docs/design/vm-definitions.md section 2 says an unknown key is a warning, but schema.rs:52 says "tolerated silently" and nothing logs one. The test cited there (schema.rs:1243) covers loading only.

**Scenario.** A newer limina adds a key to [[network]] naming the network the VM belongs to. The user opens the library with an older build, or bisects with a parked one, changes the VM's colour and saves. The key is gone, and the newer build then puts the VM on the default network without a word. On a single version, a [[share]] added in an editor while Settings is open disappears on Save, as do all comments.

**Recommendation.** Save by editing the document: read the current file with a format-preserving TOML editor and change only the keys the form changed. If the file differs from what the window opened, reload or ask. Log unknown keys once on load, as the design document says. Test it by saving a file that has an unknown key and a comment, and checking that both survive. Do this before any new key ships, because only builds released after the fix will preserve it.

**Verifier.** VmBundle::load parses into VmConfig and save serializes that struct over the file (vmlib/bundle.rs:146-166). VmConfig has no catch-all field, and a search for serde(flatten), serde_ignored and toml_edit finds nothing that keeps or reports unknown vm.toml keys. So any saved change drops unknown keys and comments.

The window's save re-probes only the running and suspended state, then applies the form to the o.cfg read when the window opened (settings_window.rs:718-723, :860-890). set_state reloads only when that state changes and nothing is edited (:303-359). An external edit made while the window is open is therefore overwritten.

The exception entry covers ignoring unknown keys on load, not deleting them, and the test at schema.rs:1243 only loads. vm-definitions.md section 2 says an unknown key is a warning, while schema.rs:52 says "tolerated silently". A save with nothing edited writes nothing, so merely opening Settings is harmless.

### A5. The control center's page is implied by two booleans and which views happen to exist; Resources needs a page type and a home for its history

Reviewer: design-change, low. Verifier: **confirmed**, design-change, low.

**Evidence.** What is on screen is decided from `details`, `list` and `selected` (crates/limina/src/center/controller.rs:1143-1151, :1543-1590). rebuild hides the Machines view's parts one by one when details are open (:1636-1657). update_memory decides by whether `overview` exists (:2133). The sidebar marks Machines whenever details are closed (:1197-1201). Resources is a greyed label promising "Memory and CPU over the last day: not built yet" (:1254-1258). No history exists: the supervisor keeps only the last sample (runtime_ctl.rs, USAGE and sample_usage), and the center keeps only the latest report per pid (center/live.rs, Link::Up).

**Scenario.** Resources is added as a third boolean. Each of these sites must then learn it. One that does not leaves the memory bar or the "No machines match" note on the new page, or marks Machines in the sidebar while Resources is shown. The chart itself is empty for any time the control center was closed, although the VMs ran on.

**Recommendation.** With the Resources page, introduce `enum Page { Machines, Details(path), Resources }`, with the card or list choice as a property of Machines, one container view per page, and title, sidebar mark and Escape taken from the page. Decide first who keeps the day of usage. The supervisor already samples every two seconds and outlives the center, so a bounded, coarser series kept per VM by the supervisor fits best.

**Verifier.** The page is derived from `details`, `list` and `selected`: show_details (controller.rs:1143-1151), columns and detail_path (:1544-1590), and the sidebar mark (:1196-1203). rebuild hides the Machines parts one by one (:1636-1657), and update_memory returns early if `overview` exists (:2133). Resources is a greyed label that says it is not built (:1254-1258). The supervisor keeps only the last sample (runtime_ctl.rs:124, :540-542), taken every 2 s (:103), and the center keeps only the latest report (center/live.rs:27-35).

Nothing misbehaves today. This is preparation for an unbuilt page, and the reviewer rates it low accordingly. No design document already settles it.

**Verifier's recommendation.** The Page enum is right, introduced with the Resources page and not before. For the history, the supervisor's memory is not enough: it ends when the VM stops, so a chart of the last day would lose every earlier run. The supervisor should append a bounded, coarse series to a file in the VM's bundle, which the center reads for stopped VMs too.

### A6. vm.toml takes a list of networks, but only the first is used, and switching the network off drops the rest

Reviewer: mismatch, low. Verifier: **confirmed**, mismatch, low.

**Evidence.** The schema has `networks: Vec<NetworkEntry>` (crates/limina/src/vmlib/schema.rs:31-32). Every reader takes the first: main.rs:1122, :1225, :1692 and :1817, vmlib/preflight.rs:456, center/model.rs:144, :325 and :419, center/settings.rs:75. Nothing warns about a second entry: check_network returns after the first, and VmConfig::validate checks only shares. apply_nic with NicChoice::None runs `cfg.networks.drain(..).next()` (settings.rs:485-489), which keeps one entry in network_off and discards the others. docs/design/multi-vm-networking.md section 6 Phase 6 makes networks into objects.

**Scenario.** Someone writes two [[network]] tables, NAT and bridged, as the schema invites. The VM starts with one NIC and nothing says why. They later choose None in Settings and save, then choose NAT again: the second entry, with its MAC, is gone.

**Recommendation.** Until several NICs work, say so: a pre-flight warning naming the ignored entries, and an apply_nic that touches only the first. For Phase 6, settle whether a VM can have several NICs before adding the network name. If not, make the type a single optional entry with a mode that names a network. If so, replace the `.first()` calls with one accessor each for the primary NIC and for all of them.

**Verifier.** The schema takes a Vec (schema.rs:31-32), and vm-definitions.md:102 shows [[network]] as an array table. Every production reader uses the first entry: main.rs:1122, 1225, 1692 and 1817, preflight.rs:456, center/model.rs:144, 325 and 419, and center/settings.rs:75.

No warning about a second entry exists: check_network looks only at the first, and validate checks only the version and share paths. A search of docs and crates/limina/src for one, single, second or multiple NICs finds no statement of the limit. apply_nic(None) runs `cfg.networks.drain(..).next()` (settings.rs:485-489), which empties the whole list and keeps one entry in network_off.

Only a hand-edited file can reach this, so low is right.

### A7. Saving settings and starting a VM do not exclude each other

Reviewer: bug, low. Verifier: **confirmed**, bug, low.

**Evidence.** cmd_start loads vm.toml, runs the full pre-flight, builds the Cli and only then takes the run lock (crates/limina/src/main.rs:1137-1166). The Settings window's save probes the status and then writes, taking no lock (settings_window.rs:867-887). runtime::status releases its probe at once (vmlib/runtime.rs:273-285). docs/reviews/exceptions.md records that the lock is on run/lock and that a save under a running VM has no test.

**Scenario.** The user clicks Start and, before the supervisor has taken the lock, saves a new vCPU count in the open Settings window. The save finds the VM stopped and writes. The VM boots with the old count. It is later suspended, Settings now locks the count at the new value, and the worker refuses the resume because the vCPU counts differ. The window is short, so this will be rare.

**Recommendation.** Hold the run lock across the save's check and write, and report "the VM is running" if it cannot be taken. In cmd_start, take the lock first and then load, or load again under the lock. Test it by holding the lock and checking that a save is refused.

**Verifier.** cmd_start loads vm.toml, runs the Full pre-flight, builds the Cli and only then calls runtime::acquire (main.rs:1137-1167). The Settings save probes the status and then writes with no lock held (settings_window.rs:867-890), and status releases its probe at once (vmlib/runtime.rs:273-285). A center start also runs its own pre-flight and a process launch first (center/spawn.rs:55-77), so the window covers that time too.

The consequence holds: the vCPU count is not in the Suspended record (state.rs:138-172), so a later resume uses the new count from vm.toml, and libkrun refuses it (builder.rs:1787-1790).

The harm is limited. The refused session is kept, and `limina start --cpus <old>` or editing vm.toml resumes it. exceptions.md records only a missing test for a save under a running VM, not this race.

**Verifier's recommendation.** Reload under the lock rather than taking the lock first. docs/design/vm-start-preflight.md section 3.4 deliberately runs the pre-flight before runtime::acquire, so that a failure is reported without the lock held. After acquire, load vm.toml again, and if it differs from what was checked, repeat the pre-flight and rebuild the Cli. On the save side, hold the run lock across check and write for as short a time as possible: while it is held, the center's status probe reads the VM as running and a concurrent start fails with "already running".

## Tenets

I read the code and documents at 93c40ed0 (limina) and 7bca67a3 (libkrun). Nothing was built, tested or booted.

**What holds up**
- All ten tests named in exceptions.md exist. I read nine of their bodies, plus the runtime half of `managed_vm_suspends_and_resumes` only up to its suspend step. Most entries are still true.
- The pointer readback is no longer fatal, while the assertion on the aim stays, as recorded.
- A refused restore keeps its snapshot, for both a wrong vCPU count and a damaged file. Both have HVF tests.
- Library snapshots run off the main thread and drop overlapping requests.
- `Operations` and `suspend_and_wait` close the early "done" bug, each with a unit test.
- The new parsing of snapshot RAM frames checks region, chunk, offset and stored size before use.
- I found nothing in the range that breaks the two-tier guarantee.

**What does not hold up**
- A running machine whose vm.toml becomes unreadable loses every way to stop it from the control center. The table of allowed actions has only a manual check.
- Start and Force Stop still do blocking work on the main thread.
- An older limina that saves settings deletes the keys a newer one wrote.
- The sabotage sweep cannot run at head: 6 of its 99 targets no longer match.
- Three exception entries are wrong or incomplete, and several design documents contradict the code or CLAUDE.md.

**How absence was checked**
- Sweep targets: I matched all 99 against the files at head and, for the misses, at base. The other 93 matched, which is the control.
- Tests of the action table: I counted `cfg(test)` per file in `center/`. `controller.rs`, `menus.rs`, `mod.rs` and `settings_window.rs` have none; the other eight files have one.
- Preserved unknown keys: I searched for `flatten` and `toml_edit` under `crates/limina`. There were no hits in vmlib's schema or save path; the same search finds a serde `flatten` in `window/trackpad.rs`.

**Not covered.** **Not read in full**
- `center/view.rs`, `overview.rs`, `trouble.rs`, `menus.rs`, `headerbar.rs`, and most of `settings_window.rs`.
- docs/graphics.md and docs/input-and-windows.md. I checked only headings and a few passages, not every claim.
- Most of the libkrun range: the `MapBuf` implementation, the GPU `SharedBytes` path, `device_builders.rs`, `edid.rs`, and the end of `apply_ram`.
- The dependency bumps, the perf evidence and the guest agents' zbus move.

**Unsafe code:** I did not audit every `unsafe` block added in the range for a stated reason.

**Needs a run**
- How long the control center freezes on a dead mount or a Force Stop: sample its main thread during both.
- The running and unreadable machine: check D2 of the UI plan, done on a running machine.
- Whether the sweep's entries are still caught once their targets are repaired: `cargo xtask check sabotage`.

### T1. A running machine whose vm.toml becomes unreadable cannot be stopped from the control center

Reviewer: bug, medium. Verifier: **confirmed**, bug, medium.

**Evidence.** crates/limina/src/center/cards.rs:24-26: `Phase::of` returns `Broken` before it looks at `row.running`. crates/limina/src/center/model.rs, the `Err(e)` arm of `snapshot()`, keeps the real `running` and `pid` on a broken row, so the fact is known and then dropped. crates/limina/src/center/controller.rs:1078-1112 (`allowed`) requires Running, Parked or Stopping for Show Window, Suspend, Shut Down, Force Stop and Reset, and allows `deleteClicked:` for Broken. controller.rs:2043 makes the main button Details, and controller.rs:903-907 lists the machine under Stopped in the menu-bar icon. `run_delete_flow` (controller.rs:2338) does refuse a running row. docs/ui-test-plan.md A6 is the only check of this table, and its 'Cannot be read' row does not consider a running machine. controller.rs has no `cfg(test)` module, while cards.rs, model.rs and overview.rs do.

**Scenario.** With a VM running, the user edits its vm.toml by hand and saves a typo. Within a second the card reads 'Cannot be read'. Show Window, Suspend, Shut Down and Force Stop are gone, the menu-bar icon lists the machine under Stopped, and Move to Trash is offered. The guest is still running, and only its own window or the command line can stop it.

**Recommendation.** Treat 'unreadable' and 'running' as two facts. A running machine with a bad definition should keep Show Window, Shut Down and Force Stop, show the error beside its state, and not offer Move to Trash. Move the decision out of the controller into a pure function of the row and phase in cards.rs, returning an action enum. Test table A6 there, with a row for running and unreadable. The manual check then only has to confirm that the menus are wired to it.

**Verifier.** Traced at head. center/cards.rs Phase::of tests row.broken first. The Err(e) arm of model.rs snapshot() keeps the real running/pid and sets broken: true, windowed: false. controller.rs allowed(): live and at_rest are both false for Broken, so Show Window, Suspend, Shut Down, Force Stop and Reset are refused, and deleteClicked is allowed. main_button gives Details, and fill_status_menu puts Broken in the Stopped group. run_delete_flow does refuse a running row, so nothing is lost. The stop itself would work: spawn::stop_vm uses only the run lock and pid, never vm.toml. The 'Cannot be read' row in docs/ui-test-plan.md lists only Show Details, Show in Finder and Move to Trash, and says nothing about a running machine. The VM's own window and the command line remain as ways out.

**Verifier's recommendation.** As proposed, with one addition. A broken row has windowed: false because the definition could not be read, so keeping Show Window needs that fact from somewhere else: the supervisor's own report, or the last good row. Shut Down and Force Stop need only the pid.

### T2. Start and Force Stop still block the control center's main thread

Reviewer: bug, medium. Verifier: **confirmed**, bug, medium.

**Evidence.** controller.rs:1164-1169 (`start`) and :258-270 (`application:openURLs:`) call `spawn::start_vm` directly on the main thread. crates/limina/src/center/spawn.rs:55-63 loads the definition and runs `preflight::check(.., Depth::Full)`. That stats every disk, opens each writable one read-write and takes its lock (vmlib/preflight.rs, `check_images` and `disk_is_locked_elsewhere`). For a bridged VM it also asks vmnet for its interfaces (`check_uplink`, uplinks.rs:100). model.rs's comment on `Snapshotter` says a dead network mount can block such a stat for seconds, and that this froze the control center. controller.rs:354-359 (`forceStopClicked:`) calls `stop_vm(.., true)`, and vmlib/runtime.rs:122-131 then sleeps 200 ms up to five times. Reset, Suspend and Move SSH do use a background thread. The main-thread calls predate the range (the same calls are in f61b0550's controller.rs). What is new is that the snapshot was moved off this thread for the same reason, and docs/reviews/risky-patterns.md ('Waiting in the wrong place') now states the rule.

**Scenario.** A machine's disk is on a network volume that has gone away. The card still offers Start, because the background snapshot is hung and the last rows stay on screen. Clicking Start stats the same path on the main thread and the whole control center freezes, which is the failure the snapshot thread was written to prevent. Separately, each Force Stop freezes the window for at least 200 ms and up to a second while the supervisor goes away.

**Recommendation.** Run both through the path Reset already uses: mark the machine busy, do the work on a thread, and report through the shared error queue. `start_vm` already takes that queue. On Start, also wait for the disks as `reset_vm` does through `wait_stopped`. That closes the open item 'A Start right after a Force Stop can be refused' in docs/hardening-backlog.md.

**Verifier.** controller.rs start() and application:openURLs: call spawn::start_vm on the main thread. It loads the definition and runs preflight::check(Depth::Full), which stats each disk and opens and flocks the writable ones (preflight.rs check_images, disk_is_locked_elsewhere). For a bridged NIC it also queries uplinks::bridgeable(). forceStopClicked: calls stop_vm(.., true) on the main thread, and runtime.rs signal_stop sleeps 200 ms up to five times. The Snapshotter comment in model.rs records that such a stat can block for seconds and froze the center. A hung snapshot is never delivered, so the old rows, with Start enabled, stay on screen. The calls predate the range (f61b0550 controller.rs:158, 172, 207), as the finding says. docs/hardening-backlog.md:296 covers only a Start being refused after a Force Stop, not the blocking. How long a real dead mount blocks was not measured; the Force Stop delay follows from the code.

### T3. Saving settings in an older limina deletes what a newer one wrote in vm.toml

Reviewer: bug, medium. Verifier: **confirmed**, bug, low.

**Evidence.** crates/limina/src/vmlib/bundle.rs:158-166: `save` writes `toml::to_string_pretty(cfg)` over the file. `VmConfig` (vmlib/schema.rs:20) has no catch-all field, so an unknown key is gone once the file is loaded and saved. center/settings.rs (`Form::apply`) clones that struct and settings_window.rs:887 saves it. docs/reviews/exceptions.md says an unknown key is ignored 'so that an older limina opens a newer machine'. The test it names, `unknown_keys_are_tolerated_but_newer_versions_are_rejected` (schema.rs:1243), only parses such a file and never saves it. docs/design/vm-definitions.md:60-61 says an unknown key is a warning, while schema.rs:51 says it is tolerated silently. This range added two keys that an older build would drop: `[network_off]` and `identity.colour`.

**Scenario.** A user turns a VM's network off in this version. The NIC moves to `[network_off]` so that its MAC address, SSH port and uplink come back later. They open the machine in the previous release, change its memory and save. `[network_off]` is deleted with no message. Turning the network on again in the new version can no longer restore the pinned port or uplink. Comments in a hand-edited vm.toml are lost the same way in any version.

**Recommendation.** Edit the existing document rather than replacing it, for example with `toml_edit`, or keep unknown keys in a flattened table and write them back. Extend the pinning test to load, save and compare a file with an unknown scalar, an unknown table and an unknown key inside a known table. Then make the exceptions entry and vm-definitions.md agree on whether an unknown key is reported.

**Verifier.** bundle.rs save() writes toml::to_string_pretty(cfg) over vm.toml. VmConfig (schema.rs:20) has no flattened catch-all, and the settings window saves a VmConfig it parsed, so unknown keys and comments are lost. toml_edit is not a dependency of any limina crate. network_off and identity.colour are absent from schema.rs at f61b0550, so the previous release would drop both. The pinning test (schema.rs, unknown_keys_are_tolerated_but_newer_versions_are_rejected) only parses. vm-definitions.md says an unknown key is a warning, while schema.rs says it is tolerated silently. Low rather than medium: it takes going back to an older build and saving there. What is lost is a turned-off NIC's MAC, SSH port and uplink, plus a colour that is given out again. The save path itself is not new.

**Verifier's recommendation.** As proposed. It protects only builds that carry the fix; releases already out will still drop the keys. Until then, the exceptions entry should say that an older limina opens a newer machine but drops what it does not know when it saves.

### T4. The sabotage sweep refuses to run: 6 of its 99 targets are gone, and the range added no entry

Reviewer: bug, medium. Verifier: **confirmed**, bug, medium.

**Evidence.** scripts/sabotage-sweep.py `main()` checks every entry's target, not only the chosen ones, and exits if any is missing. Comparing each target with its file at head, six do not match. Three were broken by this range. Line 593, 'the dwell retakes the pointer under an open menu': 459de275 put `&& !s.title_bar_out` between the two lines it replaces (window/grab_policy.rs:880-882). Lines 427 and 435, the snapshot chunk size and the wrapping region: 7bca67a3 moved both checks into `read_frames` with other indentation (libkrun snapshot.rs:1194 and 1199). Three were already stale at base: line 106 (balloon_policy.rs) and lines 359 and 367 (released_ram.rs). `git log f61b0550..93c40ed0 -- scripts/sabotage-sweep.py` is empty. The new grab input is also left out of the exhaustive walk: grab_policy.rs:2400 passes `title_bar_out: false` for every sequence, so only one unit test covers it. docs/design/in-crate-checkers.md says the sweep runs before a change to the code it covers lands.

**Scenario.** Someone changes the snapshot reader or the grab policy and runs `cargo xtask check sabotage grab`. It exits with a list of stale targets before testing anything, whatever pattern was given. The two snapshot checks that stop a damaged file from sizing buffers or wrapping an address have no working sabotage entry. A later edit that lets another grab path ignore a title bar that is out would pass the walk, because the walk never puts one out.

**Recommendation.** Repair or retire the six entries, then run the whole sweep. Add the title bar as an operation in the free-pointer walk and to its model, with a sabotage entry that removes the `title_bar_out` condition. Because the target check only reads files, run it on its own in the pre-commit hook or CI, so that a refactor finds a stale entry at once. Add entries for the invariants this range introduced, for example `Operations::seen`, `suspend_verdict` and `space_change::settled`.

**Verifier.** I parsed SABOTAGES and compared every target with its file at head. There are 99 entries and 6 are missing: scripts/sabotage-sweep.py lines 106, 359, 367, 427, 435 and 593. Against the base commits, 427, 435 and 593 matched and 106, 359 and 367 did not, exactly as claimed. main() (line 1038) checks all of SABOTAGES, not the chosen ones, and exits. The range has no commit to the script. grab_policy.rs:2400 fixes title_bar_out: false in the walk; only the_regrab_waits_for_the_title_bar_to_go_away covers it. A mitigation: the snapshot checks still have ordinary tests (a_chunk_past_the_writers_is_refused_before_it_sizes_a_frame, a_region_past_the_top_of_the_address_space_is_refused). What is lost is the sabotage tool, not all coverage. Nothing in .github or .githooks runs the sweep.

**Verifier's recommendation.** Repair the six entries, run the sweep, and add the title bar to the walk and its model. For the standalone target check, note that docs/design/in-crate-checkers.md (Cadence) says none of these checkers join the pre-commit hook, so allowing a text-only check there means amending that line. It must also cope with a checkout that has no third_party/libkrun. A `--check-targets` flag run in CI after vendoring would avoid both.

### T5. Three recorded exceptions are wrong or incomplete

Reviewer: mismatch, medium. Verifier: **partly**, mismatch, low.

**Evidence.** (1) 'Worker exit codes' says the supervisor 'shares no crate with the worker for them' and names only 125 and 124. Both Cargo.toml files depend on limina-launch, limina-debug, limina-paniclog, limina-displayctl, limina-input and limina-surfaceport. The code for a completed suspend, 126, is missing from the entry: it is a constant in crates/limina/src/supervisor.rs:51 and a bare literal at crates/limina-vmm/src/krun/mod.rs:1037 and :1157. (2) '`limina-vmm` builds the VM itself' gives as its reason that 'every use of libkrun's internal API is in one module'. Outside `src/krun/`, libkrun types are used in wake.rs:22, quiesce.rs:27, power.rs:45-46, audio_state.rs:21, fido_usb.rs:27, moc_usb.rs:28 and usb_kbd.rs:19. (3) The pointer entry says the readback is only logged, pinned by `a_miss_is_told_apart_by_the_display_it_lands_on`. That test (window/warp.rs:728) checks only how a miss is classified. The test that a miss is not fatal is `a_pointer_someone_else_moved_away_does_not_end_the_vm` (warp.rs:759), which is not named.

**Scenario.** A reviewer accepts the exit-code entry because no shared crate exists, although several do, so three hand-kept pairs stay. If someone changes one of the 126 literals, a completed suspend is reported as a crash, and the list never named that pair. If someone makes a stray readback fatal again, the test named in the list still passes.

**Recommendation.** Put the three exit codes in a crate both processes already use, such as limina-launch, with an assertion in limina-vmm that the reboot code equals libkrun's `FC_EXIT_CODE_REBOOT`, and delete the exception. Restate the second entry as what is true: the VM is assembled in one module, and listed helpers use device types and `Vmm`. Name the warp.rs:759 test in the pointer entry.

**Verifier.** The parts hold to different degrees. (1) The missing 126 is real: supervisor.rs:51 has a constant, and krun/mod.rs:1037 and :1157 have bare literals. The quoted sentence is weaker evidence than claimed: 'shares no crate with the worker for them' can be read as no shared crate holding these codes, which is true. Still, both crates depend on limina-launch, limina-debug and others, so the reason given for the exception does not stand. The scenario is overstated: a changed 126 would fail managed_vm_suspends_and_resumes, which the entry already names. (2) Holds: wake.rs:22, quiesce.rs:27 and power.rs:45-46 use krun_lib::vmm, and audio_state.rs:21, fido_usb.rs:27, moc_usb.rs:28 and usb_kbd.rs:19 use devices::, all outside src/krun/. (3) Holds: a_miss_is_told_apart_by_the_display_it_lands_on only checks landing(). The test that a stray readback is not fatal is a_pointer_someone_else_moved_away_does_not_end_the_vm (warp.rs:759), which is not named. Low: these are errors in a list, with the behaviour tested.

**Verifier's recommendation.** Fix the three entries. Moving the exit codes into a small crate both sides use is reasonable, with an assertion in limina-vmm against libkrun's FC_EXIT_CODE_REBOOT. At the least, add 126 to the entry and replace the two literals with a named constant.

### T6. Design documents used as references contradict the code, CLAUDE.md or themselves

Reviewer: mismatch, medium. Verifier: **confirmed**, mismatch, medium.

**Evidence.** docs/design/m9-suspend-resume.md:3 says 'DESIGNED, not yet started', while the same file records shipped suspend, resume and parking, and :716 says a restore reads the whole file before applying it, which 7bca67a3 no longer does. docs/design/vm-definitions.md:143 says the running VM is locked by `flock` on vm.toml; its own header (:8), exceptions.md and vmlib/runtime.rs say `run/lock`. Its schema section has neither `network_off` nor `identity.colour`, and its header still describes the control center's configure step. docs/design/vm-start-preflight.md:216 lists the refresh on the main thread as open; `Snapshotter` in center/model.rs moved it. docs/design/architecture.md:176 says to keep a quilt-style patch series and not a long-lived fork branch, while CLAUDE.md says the fork branch is the delta. architecture.md:346 says the only `unsafe` is inside libkrun, while limina-vmm has its own, for example krun/console.rs `open_pty` and krun/mod.rs:543. The last review already reported drift in architecture.md section 2.4 and the crate layout; the items here are different ones, and the range edited architecture.md without fixing them.

**Scenario.** docs/reviews/README.md tells a reviewer that these documents say what is true now. Someone changing the run lock from vm-definitions.md section 4 would lock vm.toml, and the next settings save would replace the file under the lock. Someone preparing a libkrun change from architecture.md section 3.3 would write patch files that no build reads.

**Recommendation.** Rewrite m9-suspend-resume.md and vm-definitions.md as descriptions of what exists, dropping the dated 'SHIPPED' passages and the proposal header. Add the two new keys to the schema. Replace architecture.md section 3.3 with a pointer to CLAUDE.md and the manifest, and correct section 5 on `unsafe`. Close the open item in vm-start-preflight.md.

**Verifier.** Each item was read at head. m9-suspend-resume.md:3 says 'DESIGNED ... not yet started' while :674, :742, :757 and :773 say SHIPPED. Its text at about :716 says the restore still reads the whole file with fs::read, but libkrun snapshot.rs now streams frames through read_frames, and fs::read appears there only in tests. vm-definitions.md:143 says flock on vm.toml, against its own header and exceptions.md; the only mention of network_off under docs/ is in ui-test-plan.md. vm-start-preflight.md:216 calls the main-thread refresh open, although Snapshotter moved it. architecture.md section 3.3 prescribes a quilt series and not a long-lived fork branch, against CLAUDE.md. architecture.md:346 says the only unsafe is inside libkrun, while krun/console.rs:235-303 and krun/mod.rs:543 have their own. The range edited architecture.md, including the paragraph beside :346, and left these. The July review's drift items (section 2.4, crate layout) are different ones. The lock scenario is softened by the correct statement in the document's header and in bundle.rs's comment on save().

### T7. The guest's reported memory use is kept twice, each copy with its own expiry

Reviewer: cleanup, low. Verifier: **confirmed**, cleanup, low.

**Evidence.** crates/limina/src/control.rs:745-748 (`note_mem_in_use`) stores one reading in `Inner::guest_mem_in_use` and passes the same value to `runtime_ctl::note_guest_mem_in_use`, which stores it in the new process-wide `static GUEST_MEM` (runtime_ctl.rs:127). Each file has its own `GUEST_MEM_FRESH` of 30 s (control.rs:65, runtime_ctl.rs:106). The window's subtitle reads the first copy (window/mod.rs:3506) and the card's figure the second (runtime_ctl.rs:526). A search for these names across `crates/` shows no other reader.

**Scenario.** Someone clears the reading when the guest reboots, or shortens its life, in control.rs only. The window then shows no figure while the control center goes on showing the previous guest's memory for up to 30 s, for the same VM. This is the 'One fact, held twice' shape that docs/reviews/risky-patterns.md opens with.

**Recommendation.** Keep one owner with one expiry and have the other reader ask it. The usage sampler can take a handle to the control plane when it starts, or the window can read `runtime_ctl`'s value. Clear it where the worker is replaced.

**Verifier.** control.rs note_mem_in_use writes Inner::guest_mem_in_use and also calls runtime_ctl::note_guest_mem_in_use, which writes the static GUEST_MEM. Each file has its own 30 s GUEST_MEM_FRESH (control.rs:65, runtime_ctl.rs:106). A search of crates/ finds one reader for each: window/mod.rs:3506 and runtime_ctl.rs:526. Both copies are set together from one value and neither is ever cleared, so they agree today. The divergence is only what a later edit could cause.

**Verifier's recommendation.** The smaller change is to drop the Inner field and have the window read a getter in runtime_ctl, which lives in the same process. Clearing the value when the worker is replaced would be a small behaviour change of its own.

### T8. New code was inserted between doc comments and the items they describe

Reviewer: cleanup, low. Verifier: **confirmed**, cleanup, low.

**Evidence.** Four places, all from this range. crates/limina/src/vmlib/runtime.rs:199-204: the description of `SuspendVerdict` is now attached to `SETTLE_GRACE`. crates/limina/src/control.rs:63-65: 'The supervisor's handle to the control plane' now documents `GUEST_MEM_FRESH`, and `ControlPlane` has no description. control.rs:496-503: the description of `watch_worker` now opens the one for `guest_mem_in_use_kib`. crates/limina/src/runtime_ctl.rs:470-473: the description of `sample_usage` is attached to `child_pids`.

**Scenario.** A reader hovering over `guest_mem_in_use_kib` is told that it tells the vCPU policy which process to read CPU time from, and `watch_worker`, which does that, has no description. In `runtime.rs` the reason a recorded suspend outranks a running supervisor, which the verdict's order depends on, no longer sits on the type it explains.

**Recommendation.** Move each inserted item above the comment it split, and give each comment back to its owner. No behaviour changes.

**Verifier.** All four places read at head. In vmlib/runtime.rs the SuspendVerdict description runs straight into the one for SETTLE_GRACE, and the enum has none. In control.rs:63-65 'The supervisor's handle to the control plane' sits on GUEST_MEM_FRESH, and ControlPlane has none. In control.rs the watch_worker description opens the one for guest_mem_in_use_kib, and watch_worker has none. In runtime_ctl.rs the sample_usage description sits on child_pids, and sample_usage has none. At f61b0550 the two control.rs comments were still on ControlPlane and watch_worker, so the range split those; I did not check the base for the other two.
