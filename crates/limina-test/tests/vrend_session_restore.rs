// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! Task #19 gate: the CLASSIC (vrend) GL world must survive a snapshot restore.
//!
//! Since the GL-ladder flip the compositor and every GL client run on
//! classic vrend contexts. The M9.3 venus journal never covered them, so a restored
//! seated desktop renders into the void: the guest keeps submitting (classic virgl is
//! fire-and-forget — no client ever sees an error), while host-side every
//! `CmdSubmit3d` is rejected (`ComponentError(22)`) and scanout flips die with
//! `ErrInvalidResourceId`. Process-survival oracles all stay green through this —
//! `venus_session_preserved` explicitly defers visual fidelity — which is how the
//! regression shipped. Dossier: `spikes/restore-s2idle-wake/RESULTS.md`.
//!
//! This test suspends a seated desktop through the production bracket, restores, and
//! asserts on the HOST-side classic-health signals:
//!  1. no rejected-submit storm after the restore settles (pre-fix: thousands/sec),
//!  2. zero scanout/flush rejections (the pixel killers),
//!  3. the guest IS submitting (a quiet log must not pass as healthy — a black
//!     desktop with no traffic would satisfy (1) vacuously),
//!
//! plus the usual identity floor (same boot_id, shell alive), and — the P2 pixel
//! oracle — the desktop's color diversity must survive the restore: the content-loss
//! class (icon atlases / glyph caches / wallpaper flat gray, host-GL-only textures)
//! collapses distinct-color counts by orders of magnitude while every process and
//! submit oracle stays green.
//!
//! A replayed command that faults cannot poison the restored context: virglrs drops and
//! counts it, along with any GL error it left, and stores nothing, so it cannot refuse a later
//! live submit; the only fault that sticks during a replay is a journal it cannot parse back,
//! and `replay_upto` reports that as an error. virglrs guards that with unit tests, so this
//! gate needs no lever for it.
//!
//! The same body runs on two desktops: GNOME (mutter) on the enhanced golden, and KDE Plasma
//! (KWin) on the KDE golden. KWin keeps GL queries in flight on every frame — it blocks on a
//! render-time query after each page flip — so its world holds query objects and queries the
//! host parked until a later fence. The snapshot's fence drain must finish those parked queries
//! itself, because it holds the GPU worker thread that would otherwise answer them; a drain that
//! cannot logs `fence drain TIMED OUT` and snapshots with the fence still pending. Both runs fail
//! on that line. The gate catches a stalled drain when one happens; it cannot force a parked query
//! into the drain window, since the guest is already s2idle-quiesced by then.

use std::path::PathBuf;
use std::time::Duration;

use limina_test::{Guest, GuestConfig};

/// Post-restore settle: long enough for the shell to attempt several frames (the
/// clock redraws once a second; pre-fix the storm reaches thousands of rejections
/// within this window).
const SETTLE: Duration = Duration::from_secs(12);

/// Stale-reference tolerance: replay may drop a handful of entries whose referents
/// died around the snapshot (mirrors the venus NOTED-drop class). The pre-fix storm
/// is 3–4 orders of magnitude above this within SETTLE.
const MAX_REJECTIONS: usize = 50;

/// Sum the per-tick deltas of a `[GPUTRACE]` counter across an observation window.
/// The ticks are 2s snapshots and a desktop quiesces fast (a window-open animation
/// is over well inside SETTLE), so sampling only the LAST tick reads a healthy idle
/// desktop as `submits=+0` — the run-1 EFI false negative. Totals over the window
/// are what the oracles mean. Returns (total, ticks_seen).
fn tick_total(window: &str, name: &str) -> (i64, usize) {
    let mut total = 0i64;
    let mut ticks = 0usize;
    for line in window.lines().filter(|l| l.contains("[GPUTRACE] tick=")) {
        ticks += 1;
        if let Some(v) = line
            .split_whitespace()
            .find_map(|w| w.strip_prefix(&format!("{name}=+")))
            .and_then(|v| v.parse::<i64>().ok())
        {
            total += v;
        }
    }
    (total, ticks)
}

/// Count distinct quantized colors (4 bits/channel, every 4th pixel) in a captured
/// frame — the pixel oracle for the P2 content-loss class. A healthy seated desktop
/// (wallpaper gradient, icons, glyphs) shows thousands of distinct colors; the
/// gray-blocks failure state (every once-uploaded texture flat gray) collapses this
/// by orders of magnitude. Deliberately NOT a golden-image compare: the clock ticks,
/// windows animate — diversity is the property that survives those and dies with
/// the content.
fn color_diversity(frame: &limina_test::CapturedFrame) -> usize {
    let mut seen = std::collections::HashSet::new();
    for px in frame.rgba.as_chunks::<4>().0.iter().step_by(4) {
        let key = ((px[0] as u16 >> 4) << 8) | ((px[1] as u16 >> 4) << 4) | (px[2] as u16 >> 4);
        seen.insert(key);
    }
    seen.len()
}

/// `ssh_exec` with a few retries: a loaded host can drop a single connection right
/// after the banner poll succeeded.
fn ssh_retry(guest: &Guest, cmd: &str) -> String {
    let mut last_err = String::new();
    for _ in 0..4 {
        match guest.ssh_exec(cmd) {
            Ok(out) => return out.trim().to_string(),
            Err(e) => last_err = e.to_string(),
        }
        std::thread::sleep(Duration::from_secs(5));
    }
    panic!("ssh `{cmd}` kept failing: {last_err}");
}

/// The vrend replay's own summary lines (what it dropped and why). Printed on every run, so a
/// passing run and a failing one can be compared.
fn replay_summary(log: &str) -> Vec<&str> {
    log.lines()
        .filter(|l| {
            l.contains("vrend: ctx")
                || l.contains("replay could not use")
                || l.starts_with("[virglrs]        ")
                || l.contains("resource content restored")
        })
        .collect()
}

/// Guest-side facts for a restored desktop: what every compositor thread and every app
/// process is blocked in, the virtio-gpu fence state, and the guest journal since the last
/// suspend entry. Gathered on failure (or always with `LIMINA_VREND_RESTORE_FORENSICS=1`);
/// written next to the kept logs and returned.
fn guest_forensics(g: &Guest, desktop: &Desktop, tag: &str) -> String {
    let (shell, app, session) = (desktop.shell, desktop.app, desktop.session);
    let cmd = format!(
        "p=$(pgrep -xo {shell}); echo \"== {shell} pid=$p threads\"; \
         for t in /proc/$p/task/*; do \
           echo \"-- tid=$(basename $t) comm=$(cat $t/comm) state=$(awk '{{print $3}}' $t/stat) \
wchan=$(cat $t/wchan)\"; sudo cat $t/stack; done; \
         echo '== app processes'; ps -o pid,ppid,stat,pcpu,lstart,wchan:32,args -C {app}; \
         for k in $(pgrep -x {app}); do for t in /proc/$k/task/*; do \
           echo \"-- $k/$(basename $t) comm=$(cat $t/comm) state=$(awk '{{print $3}}' $t/stat) \
wchan=$(cat $t/wchan)\"; done; done; \
         echo '== virtio-gpu debugfs'; sudo sh -c 'for f in /sys/kernel/debug/dri/*/virtio-gpu-*; \
           do echo \"$f:\"; cat $f; done'; \
         echo '== drm state'; sudo sh -c 'for f in /sys/kernel/debug/dri/*/state; do echo \"$f:\"; \
           cat $f; done'; \
         echo '== sessions'; loginctl list-sessions --no-legend; \
         for s in $(loginctl list-sessions --no-legend | awk '{{print $1}}'); do \
           loginctl show-session $s -p Type -p State -p Active -p LockedHint -p IdleHint; done; \
         u=$(ps -o user= -p $p); uid=$(id -u $u); \
         echo '== compositor supportInformation'; \
         {session} timeout 10 busctl --user call org.kde.KWin /KWin org.kde.KWin \
           supportInformation 2>&1 | sed 's/\\\\n/\\n/g'; \
         echo '== kscreen-doctor -o'; {session} WAYLAND_DISPLAY=wayland-0 \
           QT_QPA_PLATFORM=wayland timeout 10 kscreen-doctor -o 2>&1; \
         {session} WAYLAND_DISPLAY=wayland-0 \
           QT_QPA_PLATFORM=wayland timeout 10 kscreen-doctor --dpms show 2>&1; \
         echo '== kernel log (this boot)'; sudo journalctl -k -b --no-pager -o short-precise; \
         echo '== {shell} journal (this boot)'; \
         sudo journalctl -b --no-pager -o short-precise _COMM={shell}"
    );
    let out = g
        .ssh_exec(&cmd)
        .unwrap_or_else(|e| format!("(guest forensics probe failed: {e})"));
    let path = std::env::temp_dir().join(format!(
        "limina-vrend-guest-{tag}-{}.txt",
        std::process::id()
    ));
    let _ = std::fs::write(&path, &out);
    eprintln!("guest forensics ({tag}) kept at {}", path.display());
    out
}

/// What differs between the desktops this gate runs on.
struct Desktop {
    /// The test's name, for SKIP lines.
    test: &'static str,
    config: fn() -> anyhow::Result<GuestConfig>,
    /// The compositor's process name: it must be the same process after the restore.
    shell: &'static str,
    /// A command prefix that runs what follows in the seated user's session.
    session: &'static str,
    /// The app launched as the stimulus, and a command counting its processes.
    app: &'static str,
    app_count: &'static str,
    /// `busctl` arguments that wake a display the in-guest suspend blanked.
    wake: &'static str,
    /// Proves the compositor really runs on classic vrend; panics otherwise.
    premise: fn(&Guest),
    /// A guest command whose output explains a failed restore: what the compositor is doing.
    forensics: &'static str,
}

const GNOME: Desktop = Desktop {
    test: "classic_vrend_world_survives_snapshot_restore",
    config: GuestConfig::seated_efi_fedora_from_env,
    shell: "gnome-shell",
    session: "env XDG_RUNTIME_DIR=/run/user/1000 \
              DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus",
    app: "gnome-calculator",
    app_count: "pgrep -fc gnome-calculator || true",
    wake: "org.gnome.ScreenSaver /org/gnome/ScreenSaver org.gnome.ScreenSaver \
           SimulateUserActivity",
    premise: gnome_runs_on_virgl,
    forensics: "p=$(pgrep -xo gnome-shell); ps -o pid,stat,pcpu,wchan:32 -p $p; \
                sudo cat /proc/$p/stack",
};

const KDE: Desktop = Desktop {
    test: "kde_vrend_world_survives_snapshot_restore",
    config: GuestConfig::seated_efi_kde_from_env,
    shell: "kwin_wayland",
    // The seated user is whoever owns KWin, not assumed to be the ssh user.
    session: "p=$(pgrep -xo kwin_wayland); u=$(ps -o user= -p $p); uid=$(id -u $u); \
              sudo -u $u env XDG_RUNTIME_DIR=/run/user/$uid \
              DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/$uid/bus",
    app: "konsole",
    app_count: "pgrep -xc konsole || true",
    wake: "org.freedesktop.ScreenSaver /ScreenSaver org.freedesktop.ScreenSaver \
           SimulateUserActivity",
    premise: kwin_runs_on_virgl,
    forensics: "p=$(pgrep -xo kwin_wayland); ps -o pid,stat,pcpu,wchan:32 -p $p; \
                sudo cat /proc/$p/stack; u=$(ps -o user= -p $p); uid=$(id -u $u); \
                sudo -u $u env DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/$uid/bus \
                timeout 5 busctl --user call org.kde.KWin /KWin org.kde.KWin \
                supportInformation >/dev/null 2>&1 && echo 'KWin answers D-Bus' \
                || echo 'KWin does NOT answer D-Bus'",
};

/// A session that fell back to llvmpipe ("No virgl contexts available on host") has no classic
/// world to lose and the whole test would pass vacuously forever — which is exactly how the
/// original regression stayed hidden.
fn gnome_runs_on_virgl(g: &Guest) {
    let no_virgl = ssh_retry(
        g,
        "journalctl -b --no-pager 2>/dev/null | grep -c 'No virgl contexts available' || true",
    );
    let gbm = ssh_retry(
        g,
        "journalctl -b --no-pager 2>/dev/null | grep -m1 'Created gbm renderer' || echo none",
    );
    eprintln!("pre-suspend renderer probe: no-virgl-hits={no_virgl} gbm={gbm:?}");
    assert_eq!(
        no_virgl.trim(),
        "0",
        "the seated session fell back from virgl (\"No virgl contexts available on host\" \
         in the guest journal) — there is no classic vrend world to gate; fix the L2 \
         environment before trusting this test"
    );
}

/// KWin names its compositing type and GL renderer itself. QPainter or llvmpipe would leave no
/// classic world to gate.
fn kwin_runs_on_virgl(g: &Guest) {
    let info = ssh_retry(
        g,
        &format!(
            "{} timeout 10 busctl --user call org.kde.KWin /KWin org.kde.KWin \
             supportInformation 2>&1",
            KDE.session
        ),
    );
    let renderer = info
        .split("\\n")
        .find(|l| l.starts_with("OpenGL renderer string:"))
        .unwrap_or("(no renderer line)");
    eprintln!("pre-suspend renderer probe: {renderer}");
    assert!(
        info.contains("Compositing Type: OpenGL") && renderer.contains("virgl"),
        "KWin is not compositing with OpenGL on virgl — there is no classic vrend world to \
         gate. supportInformation:\n{info}"
    );
}

#[test]
fn classic_vrend_world_survives_snapshot_restore() {
    run(&GNOME);
}

#[test]
fn kde_vrend_world_survives_snapshot_restore() {
    run(&KDE);
}

fn run(desktop: &Desktop) {
    let test = desktop.test;
    if !limina_test::require_hvf_or_skip(test) {
        return;
    }
    if limina_test::kosmickrisp_icd().is_none() {
        eprintln!(
            "SKIPPED {test}: no KosmicKrisp ICD under \
             /Volumes/mesa-cs/build-kk (mount third_party/mesa-cs.sparseimage and ninja)"
        );
        return;
    }
    // EFI boot, NOT the injected-6.12 seated path: the kernel-inject session never produces
    // classic CmdSubmit3d traffic even live (proved by this test's own baseline assert), so
    // only the firmware boot — the guest's own kernel, production reality — hosts the world
    // this gate protects.
    let base_cfg = match (desktop.config)() {
        Ok(cfg) => cfg,
        Err(e) => {
            eprintln!("SKIPPED {test}: {e}");
            return;
        }
    };

    // Same device trims + pinned MAC as venus_session_preserved (virtio_i2c/virtio_snd
    // hold out the s2idle quiesce; a fresh random MAC on the restore leg orphans the
    // guest's cached NIC identity).
    const NET_MAC: &str = "5a:94:ef:44:0f:ab";
    let devices = |cfg: GuestConfig| {
        cfg.with_supervisor_arg("--no-snd")
            .with_supervisor_arg("--no-battery")
            .with_net_mac(NET_MAC)
    };

    // GPUTRACE ticks are the positive-signal oracle (submits advancing) and the
    // bracket must not double-trigger the in-guest suspend.
    unsafe { std::env::set_var("LIMINA_GPU_TRACE", "1") };
    unsafe { std::env::set_var("LIMINA_BRACKET_NO_BUTTON", "1") };
    // The firmware→OS handover ("guest OS driver took the GPU over", first GET_EDID) logs at
    // debug in the device; the phase assertion below waits for it in the restore leg's log.
    // This is a capture-mode boot — the supervisor never parses the display control channel
    // here, so the worker-side line is the only observable for the handover.
    unsafe {
        std::env::set_var(
            "RUST_LOG",
            "info,krun_devices::virtio::gpu::virtio_gpu=debug",
        )
    };

    // --- Guest 1: seated desktop (compositor on classic vrend), snapshot-armed ---
    let cfg1 = devices(base_cfg.clone())
        .with_coexist_display(1280, 800)
        .with_net()
        .with_supervisor_log()
        .with_snapshot();
    eprintln!("booting the seated desktop (snapshot-armed)");
    let mut g1 = Guest::boot(&cfg1).expect("spawning the limina supervisor");
    let banner = g1
        .wait_for_ssh(Duration::from_secs(240))
        .expect("guest sshd never became reachable through the forward");
    eprintln!("guest SSH up: {banner}");
    let shell = desktop.shell;
    g1.ssh_poll(
        &format!("pgrep -x {shell} >/dev/null"),
        Duration::from_secs(180),
    )
    .unwrap_or_else(|e| panic!("{shell} never appeared — the seated session didn't come up: {e}"));

    // Let the shell's classic world reach steady state (objects created, state bound).
    std::thread::sleep(Duration::from_secs(10));

    // Guard the premise: this gate is only meaningful if the seated shell actually
    // RUNS on classic vrend.
    (desktop.premise)(&g1);

    // Baseline the oracle on the KNOWN-live world: the same stimulus we use
    // post-restore must produce classic submits here, or the oracle itself is
    // wrong for this environment and the post-restore reading means nothing.
    let pre_mark = g1.supervisor_log().len();
    let (session, app) = (desktop.session, desktop.app);
    ssh_retry(
        &g1,
        &format!(
            "{session} systemd-run --user --collect --unit vrend-stim-pre \
             env WAYLAND_DISPLAY=wayland-0 {app} >/dev/null 2>&1; echo stim"
        ),
    );
    std::thread::sleep(SETTLE);
    let pre_log = g1.supervisor_log();
    let pre_window = &pre_log[pre_mark.min(pre_log.len())..];
    let (pre_submits, pre_ticks) = tick_total(pre_window, "submits");
    let pre_app = ssh_retry(&g1, desktop.app_count);
    eprintln!(
        "pre-suspend baseline: app-procs={pre_app} submits=+{pre_submits} \
         over {pre_ticks} ticks"
    );
    assert!(
        pre_submits > 0,
        "the LIVE seated session produced no classic submits under the stimulus \
         (submits=+{pre_submits} over {pre_ticks} ticks, app-procs={pre_app}) — \
         the oracle does not measure this environment; fix the stimulus/oracle \
         before trusting the gate"
    );

    // Pixel baseline for the P2 content oracle: the freshest presented frame of the
    // live desktop (the app open from the stimulus above).
    let pre_frame = g1
        .read_capture()
        .expect("no pre-suspend scanout capture — display capture not flowing");
    // Keep the pre frame on disk for failure forensics (g1's scratch dies with it).
    let pre_png = std::env::temp_dir().join(format!("limina-vrend-pre-{}.png", std::process::id()));
    if let Some(p) = g1.display_capture_path() {
        let _ = std::fs::copy(p, &pre_png);
    }
    let pre_colors = color_diversity(&pre_frame);
    eprintln!("pre-suspend pixel baseline: {pre_colors} distinct quantized colors");
    assert!(
        pre_colors >= 200,
        "the live desktop capture shows only {pre_colors} distinct colors — not a real \
         seated frame; the pixel oracle can't gate on this baseline (frame: {})",
        pre_png.display()
    );

    let boot_id = ssh_retry(&g1, "cat /proc/sys/kernel/random/boot_id");
    let shell_pid = ssh_retry(&g1, &format!("pgrep -xo {shell}"));
    assert!(!shell_pid.is_empty(), "no {shell} pid before the snapshot");
    eprintln!("pre-suspend: boot_id={boot_id} {shell} pid={shell_pid}");

    // --- Suspend through the production bracket (in-guest trigger, no button) ---
    ssh_retry(
        &g1,
        "sudo systemd-run --on-active=2 systemctl suspend -i >/dev/null 2>&1; echo armed",
    );
    g1.suspend_bracket().expect("sending the suspend bracket");
    let outcome = g1
        .wait_supervisor_exit(Duration::from_secs(120))
        .expect("supervisor did not exit after the suspend bracket");
    assert_eq!(
        outcome.code,
        Some(126),
        "the seated guest should suspend (worker exit 126); got {outcome:?}\n\
         === supervisor+worker log ===\n{}",
        g1.supervisor_log()
    );

    // The snapshot's fence drain must have emptied the ledger, parked GL queries included.
    let suspend_log = g1.supervisor_log();
    // Kept until the verdict (removed on a clean pass): a restore that fails is often decided
    // here, in what the GPU did after the guest had already suspended.
    let suspend_kept =
        std::env::temp_dir().join(format!("limina-vrend-suspend-{}.log", std::process::id()));
    let _ = std::fs::write(&suspend_kept, &suspend_log);
    eprintln!("suspend-leg log kept at {}", suspend_kept.display());
    // Commands the guest queued just before it suspended are completed by the snapshot's fence
    // drain while the guest is parked; the restored guest must still learn about them.
    let late_completions = suspend_log
        .lines()
        .skip_while(|l| !l.contains("PSCI SYSTEM_SUSPEND (suspend-to-RAM)"))
        .filter(|l| l.contains("fence called: id="))
        .count();
    eprintln!("fence completions after the guest suspended: {late_completions}");
    let drained = suspend_log.lines().find(|l| {
        l.contains("gpu snapshot: fence ledger drained") || l.contains("fence drain TIMED OUT")
    });
    eprintln!("snapshot drain: {}", drained.unwrap_or("(no drain line)"));
    assert!(
        drained.is_some_and(|l| l.contains("fence ledger drained")),
        "the snapshot's fence drain did not empty the ledger — a fence was still pending when \
         the GPU state was captured, so its waiter never wakes in the restored epoch: {drained:?}"
    );

    let scratch = g1.scratch_dir().to_path_buf();
    let pid = std::process::id();
    let snap: PathBuf = std::env::temp_dir().join(format!("limina-vrend-session-{pid}.snap"));
    let disk: PathBuf = std::env::temp_dir().join(format!("limina-vrend-session-{pid}.raw"));
    std::fs::copy(g1.snapshot_path().expect("snapshot path configured"), &snap)
        .expect("preserving the snapshot file");
    limina_test::cow_clone(&scratch.join("disk.raw"), &disk)
        .expect("preserving the suspended guest's disk");
    drop(g1);

    // The restore consumes `snap` (renamed, then deleted when the worker exits), so keeping the
    // artifacts means keeping a copy that can be restored again.
    let keep = std::env::var_os("LIMINA_KEEP_ARTIFACTS").is_some();
    let snap_kept = snap.with_extension("kept.snap");
    if keep {
        limina_test::cow_clone(&snap, &snap_kept).expect("keeping a copy of the snapshot");
    }
    let snap_consumed = snap.with_extension("bin.consumed");
    let cleanup = || {
        if keep {
            eprintln!(
                "keeping artifacts: snap={} disk={}",
                snap_kept.display(),
                disk.display()
            );
            return;
        }
        let _ = std::fs::remove_file(&snap);
        let _ = std::fs::remove_file(&snap_consumed);
        let _ = std::fs::remove_file(&disk);
    };

    // --- Guest 2: fresh worker restoring against the preserved disk ---
    let mut cfg2 = devices(base_cfg.clone())
        .with_coexist_display(1280, 800)
        .with_net()
        .with_supervisor_log()
        .restore_from(&snap);
    if let limina_test::Boot::Firmware { disk: d, .. } = &mut cfg2.boot {
        *d = disk.clone();
    }
    let mut g2 = Guest::boot(&cfg2).expect("spawning the restoring supervisor");
    g2.wait_for_launch_kind(1, true, Duration::from_secs(30))
        .unwrap_or_else(|e| {
            cleanup();
            panic!("the restoring supervisor did not resume the snapshot: {e:#}");
        });
    let banner = g2
        .wait_for_ssh(Duration::from_secs(120))
        .unwrap_or_else(|e| {
            eprintln!("--- restore supervisor log tail ---");
            let slog = g2.supervisor_log();
            for line in slog.lines().rev().take(25).collect::<Vec<_>>().iter().rev() {
                eprintln!("{line}");
            }
            cleanup();
            panic!("restored guest never became reachable over SSH: {e}");
        });
    // Kernel GPU errors never reach the console (`kernel.printk`); read them from the journal.
    if let Err(e) = g2.assert_no_restore_kernel_errors() {
        cleanup();
        panic!("{e:#}");
    }
    if let Err(e) = g2.assert_restore_lost_nothing() {
        cleanup();
        panic!("{e:#}");
    }
    eprintln!("restored guest SSH up: {banner}");

    // Identity floor.
    let boot_id_after = ssh_retry(&g2, "cat /proc/sys/kernel/random/boot_id");
    assert_eq!(
        boot_id_after, boot_id,
        "boot_id changed across restore — the guest rebooted instead of resuming"
    );

    // Phase handover: a fresh worker starts with `guest_driver_seen` false and only the
    // guest's first GET_EDID reports the firmware→OS handover — the signal the supervisor's
    // display table waits for before arranging displays (the displays.rs "known gap": stuck
    // at Firmware, a restored guest is held to slot 0 until it reboots). A restored guest's
    // driver probed its connectors long ago and re-probes only if nudged, so the restore path
    // must re-elicit the handover.
    if let Err(e) =
        g2.wait_for_supervisor_log("took the GPU over from firmware", Duration::from_secs(60))
    {
        // Forensics: keep the whole restore-leg supervisor log (the scratch dir dies with the
        // guest) and count the handover chain's tracer lines so the failure names the broken
        // link — nudge queued (limina-vmm info), config-change serviced, GET_EDID reached the
        // device (krun_devices debug), handover line sent.
        let log = g2.supervisor_log();
        let keep =
            std::env::temp_dir().join(format!("limina-vrend-phase-{}.log", std::process::id()));
        let _ = std::fs::write(&keep, &log);
        eprintln!("restore-leg supervisor log kept at {}", keep.display());
        for needle in [
            "restore: injecting",
            "display update",
            "config change",
            "GetEdid",
            "took the GPU over",
            "guestdriver",
        ] {
            eprintln!("needle {needle:?}: {} hits", log.matches(needle).count());
        }
        cleanup();
        panic!(
            "restored supervisor never saw the guestdriver handover — display phase stuck at Firmware: {e}"
        );
    }
    eprintln!("restore leg: guestdriver handover re-arrived");

    // A healthy idle desktop is GPU-SILENT (submits=+0 proves nothing either way), so
    // stimulate real compositing through the restored world: launch a fresh app in the
    // seated session — its window-open animation forces the shell to draw frames using
    // the replayed framebuffers/objects, and the new client exercises fresh context
    // creation alongside them.
    let log_mark = g2.supervisor_log().len();
    // The in-guest `systemctl suspend` DPMS-blanked the display and the headless L2 has
    // no real user input to un-blank it — a blanked compositor issues no frame callbacks
    // and clients go idle (the rounds-5/6 "CRTC stays off" shape, benign here). Simulate
    // user activity first, then open the window.
    let wake = desktop.wake;
    ssh_retry(
        &g2,
        &format!(
            "{session} busctl --user call {wake} >/dev/null 2>&1; \
             {session} systemd-run --user --collect --unit vrend-stim \
             env WAYLAND_DISPLAY=wayland-0 {app} >/dev/null 2>&1; echo stim"
        ),
    );
    std::thread::sleep(SETTLE);

    // P2 pixel oracle: color diversity must survive the restore. The content-loss
    // failure (icon atlases / glyph caches / wallpaper flat gray) collapses it by
    // orders of magnitude while every process/submit oracle stays green.
    let post_frame = g2
        .read_capture()
        .expect("no post-restore scanout capture — the restored session presented no frame");
    let post_colors = color_diversity(&post_frame);
    eprintln!(
        "post-restore pixel probe: {post_colors} distinct quantized colors (pre {pre_colors}); \
         post frame {} the pre-suspend frame",
        if post_frame.rgba == pre_frame.rgba {
            "IS byte-identical to"
        } else {
            "differs from"
        }
    );

    let log = g2.supervisor_log();
    let window = &log[log_mark.min(log.len())..];

    // (2) The pixel killers must be GONE outright: a single failing scanout flip
    // means the compositor's framebuffer resource did not survive the restore.
    let scanout_rejects = window
        .matches("SetScanout) -> ErrInvalidResourceId")
        .count()
        + window
            .matches("ResourceFlush) -> ErrInvalidResourceId")
            .count();

    // (1) No rejected-submit storm.
    let submit_rejects = window.matches("CmdSubmit3d) -> ErrRutabaga").count();

    // (3) Positive signal: the guest is actually submitting — total the GPUTRACE
    // deltas across the whole settle window (the last tick alone reads an
    // already-idle healthy desktop as +0) and require submits with no
    // unknown-ctx/res. Guards against a vacuous pass from a silent guest.
    let (submits, ticks) = tick_total(window, "submits");
    let (unknown_ctx, _) = tick_total(window, "unknown_ctx");
    let (unknown_res, _) = tick_total(window, "unknown_res");
    // The RED signature on this leg was errs=+20k/settle with ZERO text-matching
    // rejections — the device error counter is the load-bearing storm oracle here.
    let (errs, _) = tick_total(window, "errs");

    let shell_pid_after = ssh_retry(&g2, &format!("pgrep -xo {shell}"));

    // The guest's own fence ledger: the virtio-gpu driver's last signalled and last emitted
    // fence ids. A guest that stopped consuming the control queue holds emitted fences that never
    // signal, and its compositor waits on them forever; a live one catches up within moments.
    let fence_line = |g: &Guest| {
        g.ssh_exec(
            "sudo sh -c 'cat /sys/kernel/debug/dri/*/virtio-gpu-irq-fence' 2>/dev/null \
             | grep -m1 '^fence'",
        )
        .unwrap_or_default()
        .trim()
        .to_string()
    };
    let parse_fences = |l: &str| -> Option<(u64, u64)> {
        let mut it = l.split_whitespace().skip(1).map(|v| v.parse::<u64>().ok());
        Some((it.next()??, it.next()??))
    };
    let mut fences = fence_line(&g2);
    for _ in 0..5 {
        if parse_fences(&fences).is_some_and(|(signalled, emitted)| signalled == emitted) {
            break;
        }
        std::thread::sleep(Duration::from_secs(1));
        fences = fence_line(&g2);
    }
    let fences_settled =
        parse_fences(&fences).is_some_and(|(signalled, emitted)| signalled == emitted);
    eprintln!("guest virtio-gpu fences (signalled emitted): {fences:?}");

    eprintln!("--- vrend replay summary ---");
    for l in replay_summary(&log) {
        eprintln!("{}", &l[..l.len().min(190)]);
    }
    let post_app = ssh_retry(&g2, desktop.app_count);
    eprintln!(
        "post-restore window: app-procs={post_app} submits=+{submits} over {ticks} ticks \
         (pre +{pre_submits})"
    );
    for l in log.lines().filter(|l| l.contains("[GPUTRACE] tick=")) {
        eprintln!("{}", &l[..l.len().min(190)]);
    }

    let verdict_ok = scanout_rejects == 0
        && submit_rejects <= MAX_REJECTIONS
        && ticks > 0
        && submits > 0
        && unknown_ctx == 0
        && unknown_res == 0
        && (0..=MAX_REJECTIONS as i64).contains(&errs)
        && shell_pid_after == shell_pid
        && fences_settled
        && post_colors * 4 >= pre_colors;
    let always_forensics = std::env::var_os("LIMINA_VREND_RESTORE_FORENSICS").is_some();
    if always_forensics || !verdict_ok {
        let kept = std::env::temp_dir().join(format!(
            "limina-vrend-restore-{}-{}.log",
            if verdict_ok { "pass" } else { "fail" },
            std::process::id()
        ));
        let _ = std::fs::write(&kept, &log);
        eprintln!(
            "restore-leg log (as of the verdict) kept at {}",
            kept.display()
        );
        let facts = guest_forensics(&g2, desktop, if verdict_ok { "pass" } else { "fail" });
        eprintln!("--- guest forensics ---\n{facts}\n--- end guest forensics ---");
        // Is the stall permanent? Stimulate once more and count submits again.
        let mark2 = g2.supervisor_log().len();
        ssh_retry(
            &g2,
            &format!(
                "{session} busctl --user call {wake} >/dev/null 2>&1; \
                 {session} systemd-run --user --collect --unit vrend-stim2 \
                 env WAYLAND_DISPLAY=wayland-0 {app} >/dev/null 2>&1; echo stim"
            ),
        );
        std::thread::sleep(SETTLE);
        let log2 = g2.supervisor_log();
        let (submits2, ticks2) = tick_total(&log2[mark2.min(log2.len())..], "submits");
        eprintln!("second stimulus: submits=+{submits2} over {ticks2} ticks");
        if !verdict_ok {
            guest_forensics(&g2, desktop, "fail-after-second-stim");
        }
    }
    if !verdict_ok {
        // Keep the two frames for forensics (the scratch copies die with the guests).
        let post_png =
            std::env::temp_dir().join(format!("limina-vrend-post-{}.png", std::process::id()));
        if let Some(p) = g2.display_capture_path() {
            let _ = std::fs::copy(p, &post_png);
        }
        eprintln!(
            "pixel forensics: pre frame at {}, post frame at {}",
            pre_png.display(),
            post_png.display()
        );
        // Guest-side display forensics before teardown: distinguishes "world dead"
        // from "display never re-lit" (both read as submits=+0 host-side). The sysfs `dpms`
        // field is the legacy DPMS property: an atomic compositor that turns its CRTC off
        // leaves it "On", so the `drm/*/state` dump in the guest forensics is the real oracle.
        let drm = g2
            .ssh_exec(&format!(
                "for f in /sys/class/drm/card*-*/dpms /sys/class/drm/card*-*/enabled; do \
                 echo \"$f: $(cat $f 2>/dev/null)\"; done; \
                 echo app-procs=$({})",
                desktop.app_count
            ))
            .unwrap_or_else(|e| format!("(drm probe failed: {e})"));
        let compositor = g2
            .ssh_exec(desktop.forensics)
            .unwrap_or_else(|e| format!("(compositor probe failed: {e})"));
        // The whole restore leg, for what the filtered lines below leave out (the per-command
        // breakdown of what the replay dropped, the worker's own lines).
        let full_log =
            std::env::temp_dir().join(format!("limina-vrend-restore-{}.log", std::process::id()));
        let _ = std::fs::write(&full_log, &log);
        eprintln!("restore-leg log kept at {}", full_log.display());
        let replay_lines: Vec<&str> = log
            .lines()
            .filter(|l| l.contains("restore:") || l.contains("replay") || l.contains("journal"))
            .collect();
        eprintln!("--- restore-leg replay/journal lines ---");
        for l in replay_lines
            .iter()
            .rev()
            .take(30)
            .collect::<Vec<_>>()
            .iter()
            .rev()
        {
            eprintln!("{}", &l[..l.len().min(190)]);
        }
        cleanup();
        panic!(
            "the classic vrend world did not survive the restore:\n\
             scanout/flush rejections: {scanout_rejects} (must be 0)\n\
             submit rejections:        {submit_rejects} (max {MAX_REJECTIONS})\n\
             window totals ({ticks} ticks): submits=+{submits} unknown_ctx=+{unknown_ctx} \
             unknown_res=+{unknown_res} errs=+{errs}\n\
             (submits must advance, zero unknowns, errs within tolerance)\n\
             pixel diversity:          {pre_colors} -> {post_colors} (post must keep >= 1/4)\n\
             guest fences:             {fences:?} (signalled must catch up with emitted)\n\
             {shell} pid:          {shell_pid} -> {shell_pid_after}\n\
             guest display state:\n{drm}\n\
             compositor:\n{compositor}"
        );
    }

    eprintln!(
        "classic world survived: scanout_rejects=0 submit_rejects={submit_rejects} \
         submits=+{submits} errs=+{errs} over {ticks} ticks, pixel diversity \
         {pre_colors} -> {post_colors}"
    );
    let _ = std::fs::remove_file(&pre_png);
    if !always_forensics {
        let _ = std::fs::remove_file(&suspend_kept);
    }
    cleanup();
}
