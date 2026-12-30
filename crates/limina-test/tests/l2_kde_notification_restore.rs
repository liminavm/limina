// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! A notification on a Plasma desktop reads the same after a suspend and a resume.
//!
//! Gated behind LIMINA_HVF_TESTS; run via `scripts/test-boot.sh`. `LIMINA_KEEP_FRAMES=<dir>` keeps
//! the frames it judges.

use std::path::PathBuf;
use std::time::Duration;

use limina_test::{CapturedFrame, Guest, GuestConfig};

const TEST: &str = "a_plasma_notification_keeps_its_text_across_a_restore";
const SESSION: &str = "p=$(pgrep -xo kwin_wayland); u=$(ps -o user= -p $p); uid=$(id -u $u); \
                       sudo -u $u env XDG_RUNTIME_DIR=/run/user/$uid WAYLAND_DISPLAY=wayland-0 \
                       DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/$uid/bus";

fn frame(g: &Guest, name: &str) -> CapturedFrame {
    if let (Some(dir), Some(p)) = (
        std::env::var_os("LIMINA_KEEP_FRAMES"),
        g.display_capture_path(),
    ) {
        let _ = std::fs::copy(p, PathBuf::from(dir).join(format!("{name}.png")));
    }
    g.read_capture().expect("no frame was captured")
}

fn keep_log(g: &Guest, name: &str) {
    if let Some(dir) = std::env::var_os("LIMINA_KEEP_FRAMES") {
        let _ = std::fs::write(PathBuf::from(dir).join(name), g.supervisor_log());
    }
}

fn boot(cfg: &GuestConfig) -> Guest {
    let mut g = Guest::boot(cfg).expect("spawning the limina supervisor");
    g.wait_for_ssh(Duration::from_secs(240))
        .expect("guest did not reach sshd");
    g
}

/// The bright pixels of the bottom right corner, where Plasma puts its notifications and its clock:
/// white letters on dark panels. What else is bright there is an icon or two.
fn letters(f: &CapturedFrame) -> usize {
    let lit = |x, y| f.pixel(x, y)[..3].iter().all(|&c| c > 170);
    let panels = [(912..1186, 430..702), (1150..1225, 750..790)];
    panels
        .into_iter()
        .map(|(xs, ys)| xs.flat_map(move |x| ys.clone().map(move |y| (x, y))))
        .map(|at| at.filter(|&(x, y)| lit(x, y)).count())
        .min()
        .unwrap_or(0)
}

#[test]
fn a_plasma_notification_keeps_its_text_across_a_restore() {
    if !limina_test::require_hvf_or_skip(TEST) {
        return;
    }
    if limina_test::kosmickrisp_icd().is_none() {
        eprintln!("SKIPPED {TEST}: no KosmicKrisp ICD under /Volumes/mesa-cs/build-kk");
        return;
    }
    let base = match GuestConfig::seated_efi_kde_from_env() {
        Ok(cfg) => cfg,
        Err(e) => {
            eprintln!("SKIPPED {TEST}: {e}");
            return;
        }
    };
    // SAFETY: nextest runs each test in a process of its own.
    unsafe { std::env::set_var("LIMINA_BRACKET_NO_BUTTON", "1") };
    let devices = |cfg: GuestConfig| {
        cfg.with_supervisor_arg("--no-snd")
            .with_supervisor_arg("--no-battery")
            .with_net_mac("5a:94:ef:44:0f:ac")
            .with_coexist_display(1280, 800)
            .with_net()
            .with_supervisor_log()
    };

    let mut g = boot(&devices(base.clone()).with_snapshot());
    g.ssh_poll("pgrep -x plasmashell >/dev/null", Duration::from_secs(180))
        .expect("Plasma never came up");
    std::thread::sleep(Duration::from_secs(12));
    g.ssh_exec(&format!(
        "{SESSION} systemd-run --user --collect notify-send -t 0 -u critical -A yes=Accept \
         'Quick brown title' 'The body of this one jumps over the lazy dog'"
    ))
    .expect("sending the notification");
    std::thread::sleep(Duration::from_secs(6));
    let before = frame(&g, "before");

    g.ssh_exec("sudo systemd-run --on-active=2 systemctl suspend -i")
        .expect("arming the suspend");
    g.suspend_bracket().expect("asking for the suspend");
    let outcome = g
        .wait_supervisor_exit(Duration::from_secs(120))
        .expect("the suspend never finished");
    keep_log(&g, "suspend.log");
    assert_eq!(outcome.code, Some(126), "{outcome:?}");
    let tmp = std::env::temp_dir().join(format!("limina-kde-note-{}", std::process::id()));
    std::fs::create_dir_all(&tmp).expect("making a scratch folder");
    let (snap, disk) = (tmp.join("s.snap"), tmp.join("disk.raw"));
    std::fs::copy(g.snapshot_path().expect("a snapshot path"), &snap).expect("the snapshot");
    limina_test::cow_clone(&g.scratch_dir().join("disk.raw"), &disk).expect("the disk");
    drop(g);

    let mut cfg = devices(base).restore_from(&snap);
    if let limina_test::Boot::Firmware { disk: d, .. } = &mut cfg.boot {
        *d = disk;
    }
    let g = boot(&cfg);
    std::thread::sleep(Duration::from_secs(8));
    let after = frame(&g, "after");
    keep_log(&g, "resume.log");
    drop(g);
    let _ = std::fs::remove_dir_all(&tmp);
    let (had, has) = (letters(&before), letters(&after));
    eprintln!("lit pixels where there is text: {had} before, {has} after");
    assert!(had > 100, "no text to lose: {had} lit pixels");
    // The clock may show another minute.
    assert!(
        has * 10 > had * 7,
        "the text went: {has} lit pixels of {had}"
    );
}
