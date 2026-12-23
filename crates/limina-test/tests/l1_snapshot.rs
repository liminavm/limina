// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! M9.1 suspend/resume acceptance tests.
//!
//! M9.1 delivers the host-side snapshot *mechanism*: a running guest is quiesced, its per-vCPU
//! architectural state + the in-kernel GICv3 + guest RAM are captured to one file, and a **fresh**
//! worker with `--restore` reloads all of it and resumes the guest **executing at the exact PC it
//! was snapshotted at**, behind the restored GIC. That is what these tests assert.
//!
//! What M9.1 deliberately does NOT do is restore **device** state (virtio-mmio queues, virtiofs,
//! the block/console backends) — that is M9.2. So a restored guest resumes its vCPUs but wedges the
//! moment it next touches a device (its virtiofs rootfs is dead). The oracle is therefore weakened
//! accordingly: we prove the resume *mechanism* (fresh worker consumes the snapshot; every vCPU
//! comes back live at its saved PC), not end-to-end heartbeat *continuity* — the latter needs M9.2
//! and gets its own test then. See `docs/design/m9-suspend-resume.md` §M9.1.

use std::time::Duration;

use limina_test::{Guest, GuestConfig};

/// Parse `(n, mono_ms)` from a `LIMINA_COUNTER n=<N> mono_ms=<T>` heartbeat line.
fn parse_counter(line: &str) -> Option<(u64, u64)> {
    let field = |key: &str| -> Option<u64> {
        line.split(key)
            .nth(1)?
            .split_whitespace()
            .next()?
            .parse()
            .ok()
    };
    Some((field("n=")?, field("mono_ms=")?))
}

/// The most recent heartbeat in `console`, if any.
fn last_counter(console: &str) -> Option<(u64, u64)> {
    console.lines().rev().find_map(parse_counter)
}

/// M9.1 **save-side** isolation guard (GREEN without restore): a SIGUSR1 suspend trigger must
/// quiesce the running guest, write the `--snapshot-file`, and exit the worker "snapshotted" (126)
/// — the supervisor reports the VM suspended and, unlike a reboot, does NOT relaunch. This proves
/// the capture + exit-disposition half in isolation; the full resume round-trip is
/// [`l1_counter_survives_snapshot_and_restore`].
#[test]
fn l1_snapshot_save_writes_file_and_exits_126() {
    if !limina_test::require_hvf_or_skip("l1_snapshot_save_writes_file_and_exits_126") {
        return;
    }

    let mut cfg = GuestConfig::l1_from_env()
        .expect("resolving L1 guest config")
        .append_cmdline("limina.counter")
        .with_supervisor_log()
        .with_snapshot()
        // This test exercises the RAW (unquiesced) seam, which is inert unless armed (#20).
        .with_env("LIMINA_RAW_SNAPSHOT_SEAM", "1");
    cfg.cpus = 2;
    // A small guest keeps the RAM snapshot (dumped + CRC'd + written) fast; the counter guest
    // needs almost nothing.
    cfg.ram_mib = 512;

    let mut guest = Guest::boot(&cfg).expect("spawning the limina supervisor");
    guest
        .wait_for("LIMINA_COUNTER_READY", Duration::from_secs(20))
        .expect("counter guest did not reach userspace");
    guest
        .wait_for("mono_ms=", Duration::from_secs(5))
        .expect("no counter heartbeat before snapshot");

    let snap = guest
        .snapshot_path()
        .expect("snapshot path configured")
        .to_path_buf();
    guest.snapshot().expect("triggering the snapshot");

    // The worker writes the snapshot then exits 126; the supervisor reports the suspend and stops
    // WITHOUT relaunching, so the supervisor process itself propagates exit 126. Wait by-ref so the
    // scratch dir (holding the snapshot file) survives for the assertions below.
    let outcome = match guest.wait_supervisor_exit(Duration::from_secs(30)) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("=== supervisor+worker log ===\n{}", guest.supervisor_log());
            panic!("supervisor did not exit after the snapshot trigger: {e}");
        }
    };
    assert_eq!(
        outcome.code,
        Some(126),
        "supervisor should propagate the worker's snapshotted exit (126); got {outcome:?}"
    );

    // The snapshot file was written and is non-trivial (per-vCPU state + GIC blob + guest RAM + CRC
    // — far more than 4 KiB even for the tiny L1 guest).
    let meta = std::fs::metadata(&snap)
        .unwrap_or_else(|e| panic!("snapshot file {snap:?} was not written: {e}"));
    assert!(
        meta.len() > 4096,
        "snapshot file {snap:?} is implausibly small ({} bytes)",
        meta.len()
    );
    // The supervisor recorded the suspend disposition (not a crash / plain stop).
    assert!(
        guest.supervisor_log().contains("suspended"),
        "supervisor log should note the VM was suspended; got:\n{}",
        guest.supervisor_log()
    );
}

/// Parse the resumed PC from a `vCPU <id> resumed from snapshot at pc=0x<hex>` worker log line.
fn parse_resumed_pc(line: &str) -> Option<u64> {
    let hex = line.split("resumed from snapshot at pc=0x").nth(1)?;
    let hex = hex.split_whitespace().next()?;
    u64::from_str_radix(hex, 16).ok()
}

/// M9.1 resume-mechanism acceptance: a snapshot taken from a live, multi-vCPU guest must be
/// reloadable by a **fresh, separate** worker that brings **every** vCPU back live at the exact
/// PC it was snapshotted at, behind the restored in-kernel GIC. This is the weakened oracle: it
/// proves the resume *mechanism* (not device-state continuity, which is M9.2 — see the module
/// doc). Multi-vCPU from day one: per-vCPU MPIDR/ICC ordering behind the GIC is exactly where the
/// single-vCPU spike stopped, so the acceptance test must exercise it.
#[test]
fn l1_guest_resumes_in_fresh_worker_from_snapshot() {
    if !limina_test::require_hvf_or_skip("l1_guest_resumes_in_fresh_worker_from_snapshot") {
        return;
    }

    // Suspend = teardown + resume-on-a-separate-start (NOT an in-process relaunch). So we boot
    // Guest 1, snapshot it (worker exits 126, supervisor stops), then boot a SECOND Guest that
    // restores from that file — modelling the real split and keeping the restore decision external
    // (the harness plays the role production's persisted Suspended{snapshot} status plays).
    let base = || {
        GuestConfig::l1_from_env()
            .expect("resolving L1 guest config")
            .append_cmdline("limina.counter")
    };
    const CPUS: u8 = 2;
    let suspend_cfg = {
        let mut c = base()
            .with_supervisor_log()
            .with_snapshot()
            // Raw (unquiesced) seam — inert unless armed (#20).
            .with_env("LIMINA_RAW_SNAPSHOT_SEAM", "1");
        c.cpus = CPUS;
        c.ram_mib = 512; // small RAM keeps the RAM dump + CRC + write fast
        c
    };

    // --- Guest 1: boot, let the counter climb, snapshot, confirm it suspended (exit 126) ---
    let mut g1 = Guest::boot(&suspend_cfg).expect("spawning the first limina supervisor");
    g1.wait_for("LIMINA_COUNTER_READY", Duration::from_secs(20))
        .expect("counter guest did not reach userspace");
    g1.wait_for("mono_ms=", Duration::from_secs(5))
        .expect("no counter heartbeat before snapshot");
    // Let it climb so the snapshot is taken from a genuinely-running guest (a non-trivial PC), not
    // one still in early boot.
    std::thread::sleep(Duration::from_secs(1));
    let (pre_n, pre_mono) =
        last_counter(&g1.console()).expect("parsing the pre-snapshot counter heartbeat");
    assert!(pre_n > 0, "counter should be climbing before the snapshot");
    eprintln!("pre-snapshot: n={pre_n} mono_ms={pre_mono}");

    g1.snapshot().expect("triggering the snapshot");
    let outcome = g1
        .wait_supervisor_exit(Duration::from_secs(30))
        .expect("supervisor did not exit after the snapshot trigger");
    assert_eq!(
        outcome.code,
        Some(126),
        "first VM should suspend (worker exit 126); got {outcome:?}"
    );

    // Copy the snapshot out of Guest 1's scratch so it survives Guest 1 being dropped, then drop it
    // (suspend teardown is complete).
    let snap_src = g1
        .snapshot_path()
        .expect("snapshot path configured")
        .to_path_buf();
    let snap = std::env::temp_dir().join(format!("limina-m9-roundtrip-{}.bin", std::process::id()));
    std::fs::copy(&snap_src, &snap).expect("copying snapshot out of the suspended VM's scratch");
    drop(g1);
    // Auto-resume consumes the snapshot by renaming it (M9.4 single-use); clean up whichever
    // name survives the test.
    let cleanup = {
        let consumed = snap.with_extension("bin.consumed");
        let snap = snap.clone();
        move || {
            let _ = std::fs::remove_file(&snap);
            let _ = std::fs::remove_file(&consumed);
        }
    };

    // --- Guest 2: a fresh, separate worker that RESTORES from the snapshot ---
    let restore_cfg = {
        let mut c = base().with_supervisor_log().restore_from(&snap);
        c.cpus = CPUS;
        c.ram_mib = 512;
        c
    };
    let mut g2 = Guest::boot(&restore_cfg).expect("spawning the restoring limina supervisor");

    // The supervisor launches the fresh worker as a resume (not a fresh boot)...
    g2.wait_for_launch_kind(1, true, Duration::from_secs(20))
        .unwrap_or_else(|e| {
            cleanup();
            panic!("the restoring supervisor did not resume the snapshot: {e:#}");
        });
    // ...and then every vCPU comes back live at its saved PC behind the restored GIC. Wait for the
    // first "resumed" line (proves ≥1 vCPU restored + the worker is alive), then confirm all CPUS
    // of them landed — the per-vCPU restore the single-vCPU spike couldn't reach.
    g2.wait_for_supervisor_log("resumed from snapshot at pc=", Duration::from_secs(30))
        .unwrap_or_else(|e| {
            cleanup();
            panic!("restored guest never resumed a vCPU: {e}");
        });
    // Both vCPUs' "resumed" lines may not be flushed at the same instant; poll briefly for all of
    // them. (The guest wedges on its dead virtio rootfs right after, so the worker stays alive.)
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let pcs = loop {
        let log = g2.supervisor_log();
        let pcs: Vec<u64> = log.lines().filter_map(parse_resumed_pc).collect();
        if pcs.len() >= CPUS as usize || std::time::Instant::now() >= deadline {
            break pcs;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    cleanup();
    eprintln!("resumed PCs: {pcs:?}");

    // Every vCPU resumed (multi-vCPU per-vCPU + GIC restore worked)...
    assert_eq!(
        pcs.len(),
        CPUS as usize,
        "expected all {CPUS} vCPUs to resume from the snapshot; got {}: {pcs:?}",
        pcs.len()
    );
    // ...at a real saved PC, not a null/zeroed fresh state (which would mean the register file
    // never loaded).
    assert!(
        pcs.iter().all(|&pc| pc != 0),
        "a vCPU resumed at pc=0 — the saved register file did not load: {pcs:?}"
    );

    // Device state is not restored (M9.1 scope), so the rootfs/virtio are dead — accept any outcome.
    let _ = g2.shutdown(Duration::from_secs(10));
}

/// M9.2 **suspend-bracket abort** guard: a guest that CANNOT s2idle-quiesce must never be
/// snapshotted, and must never be left wedged. The L1 counter guest has a **virtiofs rootfs**, whose
/// `virtio_fs_freeze` returns `-EOPNOTSUPP`, so s2idle aborts *inside the guest* — the bracket's
/// quiesce poll (`Vmm::is_quiesced`) never succeeds. This asserts the fail-safe: after the quiesce
/// timeout the bracket wakes the guest and the worker KEEPS RUNNING (never exits 126), and the guest
/// survives (its counter keeps advancing). This is the untested half of the bracket — the abort path.
/// Wait for the `n`th aborted bracket to finish: its marker, then the end of its grace (the line
/// that says the guest stayed awake), bounded by the worker's 45 s budget + 10 s grace with margin.
/// A bracket still in its grace has not re-armed yet, so firing the next one earlier would only
/// queue it.
fn wait_for_aborts(guest: &Guest, n: usize) {
    let deadline = std::time::Instant::now() + Duration::from_secs(75);
    loop {
        let log = guest.supervisor_log();
        if log.matches("bracket: ABORTED").count() >= n
            && log.matches("still awake after the").count() >= n
        {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "bracket abort #{n} (marker + grace) did not finish within 75s; log:\n{log}"
        );
        std::thread::sleep(Duration::from_millis(500));
    }
}

#[test]
fn l2_suspend_bracket_aborts_when_guest_cannot_quiesce() {
    if !limina_test::require_hvf_or_skip("l2_suspend_bracket_aborts_when_guest_cannot_quiesce") {
        return;
    }

    let mut cfg = GuestConfig::l1_from_env()
        .expect("resolving L1 guest config")
        .append_cmdline("limina.counter")
        .with_supervisor_log()
        .with_snapshot(); // arms the SIGTSTP bracket thread (and the raw SIGUSR1 path)
    cfg.cpus = 2;
    cfg.ram_mib = 512;

    let mut guest = Guest::boot(&cfg).expect("spawning the limina supervisor");
    guest
        .wait_for("LIMINA_COUNTER_READY", Duration::from_secs(20))
        .expect("counter guest did not reach userspace");
    guest
        .wait_for("mono_ms=", Duration::from_secs(5))
        .expect("no counter heartbeat before the bracket");
    let before = last_counter(&guest.console()).expect("a counter heartbeat before the bracket");

    // Fire the suspend bracket. The virtiofs rootfs makes the guest unable to s2idle-quiesce, so the
    // bracket must poll, time out (45 s in the worker), watch out its grace for a late sleep, wake
    // the guest, and keep the worker alive.
    guest
        .suspend_bracket()
        .expect("sending the SIGTSTP suspend bracket");
    wait_for_aborts(&guest, 1);

    // The worker must still be alive — an aborted suspend never exits 126.
    let worker = guest.worker_pid();
    assert!(
        worker.is_ok(),
        "worker should still be running after an aborted suspend (it must NOT exit 126): {worker:?}\n\
         === supervisor+worker log ===\n{}",
        guest.supervisor_log()
    );

    // The worker log must show the bracket aborted (guest didn't quiesce), NOT a completed snapshot.
    let log = guest.supervisor_log();
    // Key on the stable "bracket: ABORTED" marker, not on the prose around it: this
    // assertion once went red for a reworded log line while missing a real behaviour change
    // in the same function, which is the wrong way round.
    assert!(
        log.contains("bracket: ABORTED"),
        "expected the bracket to log an aborted (non-quiesced) suspend; got:\n{log}"
    );
    assert!(
        !log.contains("exiting 126 (suspended)"),
        "the bracket must NOT have snapshotted a non-quiesced guest; got:\n{log}"
    );

    // The guest survived: its counter kept advancing past the pre-bracket baseline.
    guest
        .wait_for("mono_ms=", Duration::from_secs(15))
        .expect("no counter heartbeat after the aborted suspend");
    let after = last_counter(&guest.console()).expect("a counter heartbeat after the bracket");
    assert!(
        after.0 > before.0,
        "the counter must keep advancing after an aborted suspend (before n={}, after n={})",
        before.0,
        after.0
    );

    // RE-ARM guard: an aborted suspend must not disable the bracket for the rest of the worker's
    // life (a one-shot trigger thread silently swallows every later SIGTSTP, so a VM whose first
    // suspend fails can never be suspended again). Fire the bracket a second time — it must run a
    // full second cycle, which aborts the same way since this guest still can't quiesce.
    guest
        .suspend_bracket()
        .expect("sending the second SIGTSTP suspend bracket");
    wait_for_aborts(&guest, 2);
    let log = guest.supervisor_log();
    assert_eq!(
        log.matches("bracket: ABORTED").count(),
        2,
        "expected a second bracket abort (one 'did not quiesce' per SIGTSTP) — an aborted \
         bracket must re-arm, not die; got:\n{log}"
    );
    assert!(
        guest.worker_pid().is_ok(),
        "worker should still be running after the second aborted suspend"
    );

    let _ = guest.shutdown(Duration::from_secs(10));
}

/// Task #20: the raw SIGUSR1 seam must be INERT on a production-shaped worker. The raw
/// path dumps a RUNNING (unquiesced) guest — restoring such a snapshot produces subtle
/// corruption, and mistaking this seam for the production bracket once manufactured a
/// false wedge diagnosis (spikes/restore-s2idle-wake). Without the test-only
/// `LIMINA_RAW_SNAPSHOT_SEAM` env, a stray `kill -USR1` must do nothing: no snapshot
/// file, no exit, guest keeps running.
#[test]
fn raw_sigusr1_seam_is_inert_by_default() {
    if !limina_test::require_hvf_or_skip("raw_sigusr1_seam_is_inert_by_default") {
        return;
    }

    // Production shape: suspend armed (--snapshot-file), raw seam env NOT set.
    let mut cfg = GuestConfig::l1_from_env()
        .expect("resolving L1 guest config")
        .append_cmdline("limina.counter")
        .with_supervisor_log()
        .with_snapshot();
    cfg.cpus = 2;
    cfg.ram_mib = 512;

    let mut guest = Guest::boot(&cfg).expect("spawning the limina supervisor");
    guest
        .wait_for("LIMINA_COUNTER_READY", Duration::from_secs(20))
        .expect("counter guest did not reach userspace");
    guest
        .wait_for("mono_ms=", Duration::from_secs(5))
        .expect("no counter heartbeat before the stray signal");
    let before = last_counter(&guest.console()).expect("a counter heartbeat before the signal");

    // The stray signal: exactly what the round-1 confusion sent.
    guest.snapshot().expect("sending SIGUSR1 to the worker");
    std::thread::sleep(Duration::from_secs(5));

    // Inert means: worker alive, no snapshot written, no capture logged.
    assert!(
        guest.worker_pid().is_ok(),
        "worker must survive a stray SIGUSR1 (raw seam unarmed)"
    );
    let snap = guest.snapshot_path().expect("snapshot path configured");
    assert!(
        !snap.exists(),
        "a stray SIGUSR1 must not write a snapshot ({} exists)",
        snap.display()
    );
    let log = guest.supervisor_log();
    assert!(
        !log.contains("SIGUSR1 received"),
        "the raw trigger thread must not be installed without LIMINA_RAW_SNAPSHOT_SEAM:\n{log}"
    );

    // And the guest never noticed: the counter keeps climbing.
    guest
        .wait_for("mono_ms=", Duration::from_secs(15))
        .expect("no counter heartbeat after the stray signal");
    let after = last_counter(&guest.console()).expect("a counter heartbeat after the signal");
    assert!(
        after.0 > before.0,
        "the counter must keep advancing (before n={}, after n={})",
        before.0,
        after.0
    );

    let _ = guest.shutdown(Duration::from_secs(10));
}

/// #21 (found during the #14 wedge autopsy): a suspend must complete even when some vCPUs
/// have never been onlined. `maxcpus=1` keeps the guest from ever issuing PSCI CPU_ON for
/// vCPU 1, so its VMM thread waits forever on the secondary boot channel — and that initial
/// boot wait did not service Pause/Snapshot events, so `snapshot_vcpus` blocked forever on
/// the never-arriving state reply: the suspend hung, the control plane deadlocked (the vmm
/// mutex is held while waiting), and the VM was unrecoverable. Reachable by a user hitting
/// suspend during early boot (before SMP bringup) or on any deliberately-capped guest.
#[test]
fn l1_snapshot_completes_with_a_never_onlined_vcpu() {
    if !limina_test::require_hvf_or_skip("l1_snapshot_completes_with_a_never_onlined_vcpu") {
        return;
    }

    let mut cfg = GuestConfig::l1_from_env()
        .expect("resolving L1 guest config")
        .append_cmdline("limina.counter maxcpus=1")
        .with_supervisor_log()
        .with_snapshot()
        .with_env("LIMINA_RAW_SNAPSHOT_SEAM", "1");
    cfg.cpus = 2;
    cfg.ram_mib = 512;

    let mut guest = Guest::boot(&cfg).expect("spawning the limina supervisor");
    guest
        .wait_for("LIMINA_COUNTER_READY", Duration::from_secs(20))
        .expect("counter guest did not reach userspace");

    let snap = guest
        .snapshot_path()
        .expect("snapshot path configured")
        .to_path_buf();
    guest.snapshot().expect("triggering the snapshot");

    let outcome = match guest.wait_supervisor_exit(Duration::from_secs(30)) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("=== supervisor+worker log ===\n{}", guest.supervisor_log());
            panic!("suspend with a never-onlined vCPU did not complete: {e}");
        }
    };
    assert_eq!(
        outcome.code,
        Some(126),
        "worker should exit 'snapshotted' (126)"
    );
    assert!(
        snap.exists() && snap.metadata().map(|m| m.len()).unwrap_or(0) > 0,
        "snapshot file missing or empty at {snap:?}"
    );
}

/// A snapshot resumes only into a machine with the same devices at the same slots. Slots are
/// handed out in attach order, so one device fewer moves every device after it, and the guest's
/// drivers keep talking to slots that now hold something else (a windowed snapshot resumed
/// headless flooded the log with vsock `HdrDescTooSmall`). The resume must be refused, say what
/// differs, and keep the snapshot so resuming the right way still works.
#[test]
fn l1_resume_into_different_devices_is_refused_and_keeps_the_snapshot() {
    if !limina_test::require_hvf_or_skip(
        "l1_resume_into_different_devices_is_refused_and_keeps_the_snapshot",
    ) {
        return;
    }

    let share = std::env::temp_dir().join(format!("limina-refused-share-{}", std::process::id()));
    std::fs::create_dir_all(&share).expect("creating the extra share");
    let base = || {
        let mut c = GuestConfig::l1_from_env()
            .expect("resolving L1 guest config")
            .append_cmdline("limina.counter")
            .with_supervisor_log();
        c.cpus = 2;
        c.ram_mib = 512;
        c
    };

    // --- Suspend a VM that has one virtio-fs device more than the one it resumes into ---
    let suspend_cfg = base()
        .with_share("extra", &share)
        .with_snapshot()
        .with_env("LIMINA_RAW_SNAPSHOT_SEAM", "1");
    let mut g1 = Guest::boot(&suspend_cfg).expect("spawning the first limina supervisor");
    g1.wait_for("LIMINA_COUNTER_READY", Duration::from_secs(20))
        .expect("counter guest did not reach userspace");
    g1.snapshot().expect("triggering the snapshot");
    let outcome = g1
        .wait_supervisor_exit(Duration::from_secs(30))
        .expect("supervisor did not exit after the snapshot trigger");
    assert_eq!(outcome.code, Some(126), "the first VM should suspend");
    let snap = std::env::temp_dir().join(format!("limina-refused-{}.bin", std::process::id()));
    std::fs::copy(g1.snapshot_path().expect("snapshot path configured"), &snap)
        .expect("copying the snapshot out of the suspended VM's scratch");
    drop(g1);
    let consumed = snap.with_extension("bin.consumed");

    // --- Resume it without the share ---
    let mut g2 =
        Guest::boot(&base().restore_from(&snap)).expect("spawning the resuming supervisor");
    let outcome = g2.wait_supervisor_exit(Duration::from_secs(60));
    let log = g2.supervisor_log();
    let kept = snap.exists();
    let left_consumed = consumed.exists();
    let _ = std::fs::remove_file(&snap);
    let _ = std::fs::remove_file(&consumed);
    let _ = std::fs::remove_dir_all(&share);

    let outcome = outcome.unwrap_or_else(|e| panic!("the resume was not refused: {e}\n{log}"));
    assert_eq!(
        outcome.code,
        Some(124),
        "the supervisor should exit 'restore refused' (124); got {outcome:?}\n{log}"
    );
    assert!(
        log.contains("restore refused"),
        "no refusal in the log:\n{log}"
    );
    assert!(
        log.contains("suspended with virtio-fs"),
        "the refusal must name the missing device:\n{log}"
    );
    assert!(kept, "the refused snapshot must be back at {snap:?}\n{log}");
    assert!(!left_consumed, "no .consumed copy may be left behind");
}

/// A snapshot holds the vCPUs and memory it was taken with, and libkrun cannot restore it into
/// others: the worker fails in `build_microvm` before the guest runs. That must be a refused
/// resume like a device mismatch, keeping the snapshot so resuming with the saved hardware
/// still works, not a crash that deletes the user's session (a vCPU count changed while the VM
/// was suspended once did exactly that, with nothing said).
#[test]
fn l1_resume_with_other_vcpus_is_refused_and_keeps_the_snapshot() {
    if !limina_test::require_hvf_or_skip(
        "l1_resume_with_other_vcpus_is_refused_and_keeps_the_snapshot",
    ) {
        return;
    }
    let base = |cpus| {
        let mut c = GuestConfig::l1_from_env()
            .expect("resolving L1 guest config")
            .append_cmdline("limina.counter")
            .with_supervisor_log();
        c.cpus = cpus;
        c.ram_mib = 512;
        c
    };

    let suspend_cfg = base(2)
        .with_snapshot()
        .with_env("LIMINA_RAW_SNAPSHOT_SEAM", "1");
    let mut g1 = Guest::boot(&suspend_cfg).expect("spawning the first limina supervisor");
    g1.wait_for("LIMINA_COUNTER_READY", Duration::from_secs(20))
        .expect("counter guest did not reach userspace");
    g1.snapshot().expect("triggering the snapshot");
    let outcome = g1
        .wait_supervisor_exit(Duration::from_secs(30))
        .expect("supervisor did not exit after the snapshot trigger");
    assert_eq!(outcome.code, Some(126), "the first VM should suspend");
    let snap = std::env::temp_dir().join(format!("limina-vcpus-{}.bin", std::process::id()));
    std::fs::copy(g1.snapshot_path().expect("snapshot path configured"), &snap)
        .expect("copying the snapshot out of the suspended VM's scratch");
    drop(g1);
    assert_refused_and_kept(base(3).restore_from(&snap), &snap);
}

/// A snapshot the worker cannot read at all (a damaged file) is refused the same way: the user
/// is told and decides, rather than the session vanishing with nothing said.
#[test]
fn l1_resume_from_a_damaged_snapshot_is_refused_and_keeps_it() {
    if !limina_test::require_hvf_or_skip(
        "l1_resume_from_a_damaged_snapshot_is_refused_and_keeps_it",
    ) {
        return;
    }
    let snap = std::env::temp_dir().join(format!("limina-damaged-{}.bin", std::process::id()));
    std::fs::write(
        &snap,
        (0..4096u32)
            .map(|i| i.wrapping_mul(2654435761) as u8)
            .collect::<Vec<u8>>(),
    )
    .expect("writing the damaged snapshot");
    let mut cfg = GuestConfig::l1_from_env()
        .expect("resolving L1 guest config")
        .with_supervisor_log();
    cfg.cpus = 2;
    cfg.ram_mib = 512;
    assert_refused_and_kept(cfg.restore_from(&snap), &snap);
}

/// Something the VM needs can be in use when it resumes: its disk by another VM, or its SSH
/// port. The worker fails on either before it has read the snapshot, let alone run the guest, so
/// the session is as good as it was and must be kept.
#[test]
fn l1_resume_onto_a_disk_in_use_is_refused_and_keeps_the_snapshot() {
    if !limina_test::require_hvf_or_skip(
        "l1_resume_onto_a_disk_in_use_is_refused_and_keeps_the_snapshot",
    ) {
        return;
    }
    let name = |ext| std::env::temp_dir().join(format!("limina-held-{}.{ext}", std::process::id()));
    let (snap, disk) = (name("bin"), name("raw"));
    std::fs::write(&snap, [0u8; 4096]).expect("writing the snapshot");
    let held = std::fs::File::create(&disk).expect("creating the disk");
    held.set_len(1 << 20).expect("sizing the disk");
    held.lock().expect("holding the disk as another VM does");
    let mut cfg = GuestConfig::l1_from_env()
        .expect("resolving L1 guest config")
        .with_supervisor_log()
        .with_supervisor_arg("--disk")
        .with_supervisor_arg(disk.to_str().expect("a UTF-8 temporary path"));
    cfg.cpus = 2;
    cfg.ram_mib = 512;
    let log = assert_refused_and_kept(cfg.restore_from(&snap), &snap);
    let _ = std::fs::remove_file(&disk);
    assert!(
        log.contains("already attached read-write"),
        "the premise: the disk is what stopped it:\n{log}"
    );
}

/// Resume `cfg` from `snap` and require the refusal: exit 124, the refusal in the log, the
/// snapshot back at its own name and no `.consumed` copy left. Cleans `snap` up either way, and
/// answers the log.
fn assert_refused_and_kept(cfg: GuestConfig, snap: &std::path::Path) -> String {
    let consumed = snap.with_extension("bin.consumed");
    let mut g = Guest::boot(&cfg).expect("spawning the resuming supervisor");
    let outcome = g.wait_supervisor_exit(Duration::from_secs(60));
    let log = g.supervisor_log();
    let kept = snap.exists();
    let left_consumed = consumed.exists();
    let _ = std::fs::remove_file(snap);
    let _ = std::fs::remove_file(&consumed);

    let outcome = outcome.unwrap_or_else(|e| panic!("the resume was not refused: {e}\n{log}"));
    assert_eq!(
        outcome.code,
        Some(124),
        "the supervisor should exit 'restore refused' (124); got {outcome:?}\n{log}"
    );
    assert!(
        log.contains("resume refused"),
        "no refusal in the log:\n{log}"
    );
    assert!(kept, "the refused snapshot must be back at {snap:?}\n{log}");
    assert!(!left_consumed, "no .consumed copy may be left behind");
    log
}
