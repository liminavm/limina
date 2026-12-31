// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! Video encoding from a guest, with the fake encoder: what the guest is told, that its frames
//! reach the encoder's process and come back, and what is left when the encoder fails, dies or
//! hangs. No encoder of the Mac's is used.
//!
//! Vehicle: the L1 tiny guest with the coexist GPU. `limina.video_encode_probe` in limina-init
//! issues the virgl commands Mesa would, and prints a line per frame; the fake writes in plain
//! text what it was given to encode, so the line shows whether the right picture went in.
//!
//! Needs vrend's host GL (zink-on-KosmicKrisp), so it SKIPs without it, like l1_blob_map.rs.
//! Gated behind LIMINA_HVF_TESTS; run via `scripts/test-boot.sh`.

use std::time::{Duration, Instant};

use limina_test::{Guest, GuestConfig};

/// Boot the probe with `fake` for an encoder, or `None` for a VM that has encoding off.
fn boot(test: &str, fake: Option<&str>) -> Option<Guest> {
    if !limina_test::require_hvf_or_skip(test) {
        return None;
    }
    if limina_test::kosmickrisp_icd().is_none() || limina_test::zink_kk_mesa_prefix().is_none() {
        eprintln!("SKIPPED {test}: no KosmicKrisp ICD or zink-on-KK Mesa prefix");
        return None;
    }
    let mut cfg = GuestConfig::l1_from_env()
        .expect("resolving L1 guest config")
        .with_coexist_display(1024, 768)
        .with_cmdline_token("limina.video_encode_probe")
        .with_supervisor_log()
        // There whether or not encoding is on: by itself it must do nothing.
        .with_env("LIMINA_VIDEO_ENCODE_FAKE", fake.unwrap_or("succeed"));
    if fake.is_some() {
        cfg = cfg.with_supervisor_arg("--video-encode");
    }
    let mut guest = Guest::boot(&cfg).expect("spawning the limina supervisor");
    guest
        .wait_for("RESULT: venc_context OK", Duration::from_secs(40))
        .expect("the guest has no virgl context to ask in");
    Some(guest)
}

/// The last thing `console` has the probe saying of frame `n`, once all of the line is there: the
/// console arrives in pieces.
fn said_of(console: &str, n: u32) -> Option<&str> {
    let from = console.rfind(&format!("venc: frame {n} "))?;
    let (line, _) = console[from..].split_once('\n')?;
    Some(line.trim_end())
}

/// How long the guest waited for the frame a line is of.
fn ms_of(said: &str) -> u64 {
    let ms = said.split_once(" ms=").and_then(|(_, rest)| {
        let (ms, _) = rest.split_once(' ')?;
        ms.parse().ok()
    });
    ms.unwrap_or_else(|| panic!("no time in {said:?}"))
}

/// How long the guest was held up, all told, by frames that failed while the encoder's process was
/// coming up. The probe asks for its first frame until it is encoded.
fn held_up_starting(console: &str) -> u64 {
    console
        .split_inclusive('\n')
        .filter(|line| line.ends_with('\n'))
        .filter(|line| line.contains("venc: frame 1 ") && !line.contains(" status=2 "))
        .map(ms_of)
        .sum()
}

/// The worker waits 2 s for a process to start, once: a wait for each frame would add up.
const HELD_UP_MS: u64 = 3500;

#[test]
fn what_a_guest_waited_for_is_added_up() {
    let line = |n, status, ms| {
        format!("venc: frame {n} ran=true waited=true status={status} size=0 ms={ms} coded=<>\r\n")
    };
    let console = [
        line(1, 3, 2004),
        line(1, 3, 2001),
        line(1, 2, 70),
        line(2, 3, 900),
    ];
    assert_eq!(held_up_starting(&console.concat()), 4005);
    assert!(held_up_starting(&console.concat()) > HELD_UP_MS);
    assert_eq!(ms_of(&console[3]), 900);
    assert_eq!(
        held_up_starting("venc: frame 1 ran=true waited=true sta"),
        0
    );
}

#[test]
fn a_line_that_is_still_arriving_is_not_read() {
    let first = "venc: frame 1 status=2 coded=<a>\r\n";
    assert_eq!(said_of(first, 1), Some("venc: frame 1 status=2 coded=<a>"));
    assert_eq!(said_of(first, 2), None);
    assert_eq!(said_of(&format!("{first}venc: frame 2 sta"), 2), None);
}

/// What the probe said of frame `n`, waiting for it.
fn frame(guest: &mut Guest, n: u32, within: Duration) -> String {
    let at = format!("venc: frame {n} ");
    guest
        .wait_for(&at, within)
        .unwrap_or_else(|e| panic!("frame {n} was never answered: {e}"));
    let deadline = Instant::now() + Duration::from_secs(5);
    let said = loop {
        if let Some(said) = said_of(&guest.console(), n) {
            break said.to_string();
        }
        assert!(Instant::now() < deadline, "the rest of frame {n}'s line");
        std::thread::sleep(Duration::from_millis(20));
    };
    eprintln!("{said}");
    // Why a frame failed is the host's to know.
    let log = guest.supervisor_log();
    log.lines()
        .filter(|l| l.contains("video enco"))
        .for_each(|l| eprintln!("    {l}"));
    said
}

/// The encoder's processes and their launchd jobs, as the worker named them when they started.
fn encoders(guest: &Guest) -> Vec<(libc::pid_t, String)> {
    let log = guest.supervisor_log();
    log.lines()
        .filter_map(|l| {
            let (_, said) = l.split_once("video encoder: process ")?;
            let (pid, label) = said.split_once(" started (")?;
            let label = label.split_once(')')?.0.to_string();
            Some((pid.parse().expect("a pid"), label))
        })
        .collect()
}

fn alive(pid: libc::pid_t) -> bool {
    // SAFETY: signal 0 sends nothing.
    unsafe { libc::kill(pid, 0) == 0 }
}

/// Hung processes, which nothing but this ends: the next test wants their lock.
struct Parked(Vec<(libc::pid_t, String)>);

impl Drop for Parked {
    fn drop(&mut self) {
        // SAFETY: getuid has no preconditions.
        let uid = unsafe { libc::getuid() };
        for (pid, label) in &self.0 {
            // SAFETY: a process of this test's own, with nothing but the fake encoder in it.
            unsafe { libc::kill(*pid, libc::SIGKILL) };
            // launchd keeps the job of a process that was killed.
            let job = format!("gui/{uid}/{label}");
            let _ = std::process::Command::new("/bin/launchctl")
                .args(["bootout", &job])
                .output();
        }
    }
}

/// The guest powers itself off after the probe, whatever the encoder did.
fn ends_well(mut guest: Guest) {
    guest
        .wait_for("venc: done", Duration::from_secs(30))
        .expect("the probe did not finish");
    let held_up = held_up_starting(&guest.console());
    assert!(
        held_up < HELD_UP_MS,
        "{held_up} ms while the encoder started"
    );
    let outcome = guest
        .shutdown(Duration::from_secs(15))
        .expect("supervisor did not stop");
    assert!(!outcome.forced && outcome.code == Some(0), "{outcome:?}");
}

#[test]
fn a_vm_with_video_encoding_off_is_told_of_no_encoder() {
    let Some(mut guest) = boot("a_vm_with_video_encoding_off_is_told_of_no_encoder", None) else {
        return;
    };
    guest
        .wait_for("venc: offered=false", Duration::from_secs(20))
        .expect("an encoder was offered to a VM that did not ask for one");
    let log = guest.supervisor_log();
    assert!(!log.contains("video enco"), "nothing is to be said of it");
    ends_well(guest);
}

#[test]
fn a_guests_frames_are_encoded_in_another_process() {
    let Some(mut guest) = boot(
        "a_guests_frames_are_encoded_in_another_process",
        Some("succeed"),
    ) else {
        return;
    };
    guest
        .wait_for("venc: offered=true", Duration::from_secs(20))
        .expect("no encoder was offered");
    for (n, luma) in [(2, "42"), (3, "43")] {
        let said = frame(&mut guest, n, Duration::from_secs(130));
        assert!(said.contains("status=2"), "{said}");
        let picture = format!("frame={n} size=64x32 luma={luma} chroma=90 bitrate=4000000");
        assert!(said.contains(&picture), "{said}");
    }
    let [(pid, _)] = encoders(&guest)[..] else {
        panic!("one process: {:?}", encoders(&guest));
    };
    ends_well(guest);
    std::thread::sleep(Duration::from_secs(2));
    assert!(!alive(pid), "the encoder outlived its VM");
}

/// A binary macOS has yet to scan takes a minute and more to start. The guest goes on meanwhile, and
/// has its encoder in the end.
#[test]
fn an_encoder_that_is_slow_to_start_does_not_hold_the_guest_up() {
    let Some(mut guest) = boot(
        "an_encoder_that_is_slow_to_start_does_not_hold_the_guest_up",
        Some("slow:30"),
    ) else {
        return;
    };
    let said = frame(&mut guest, 2, Duration::from_secs(60));
    assert!(said.contains("status=2"), "{said}");
    let refused = guest.console().matches("venc: frame 1 ").count() - 1;
    assert!(refused > 2, "the premise: {refused} frames were refused");
    ends_well(guest);
}

#[test]
fn an_encoder_that_dies_costs_a_frame() {
    let Some(mut guest) = boot("an_encoder_that_dies_costs_a_frame", Some("crash:2")) else {
        return;
    };
    let said = frame(&mut guest, 2, Duration::from_secs(130));
    assert!(said.contains("status=3 size=0"), "{said}");
    let said = frame(&mut guest, 3, Duration::from_secs(20));
    assert!(
        said.contains("status=2") && said.contains("luma=43"),
        "{said}"
    );
    assert_eq!(encoders(&guest).len(), 2, "another was started");
    ends_well(guest);
}

/// The guest is not held for longer than the encoder is given, and the VM's end leaves the hung
/// session as it is.
#[test]
fn a_hung_encoder_costs_the_guest_seconds_and_outlives_the_vm() {
    let Some(mut guest) = boot(
        "a_hung_encoder_costs_the_guest_seconds_and_outlives_the_vm",
        Some("hang:2"),
    ) else {
        return;
    };
    let said = frame(&mut guest, 2, Duration::from_secs(130));
    assert!(said.contains("waited=true status=3 size=0"), "{said}");
    // The process gives its encoder 3 s, and is itself given 5.
    assert!((2900..4900).contains(&ms_of(&said)), "{said}");
    let parked = Parked(encoders(&guest));
    assert_eq!(parked.0.len(), 1);
    let said = frame(&mut guest, 3, Duration::from_secs(10));
    assert!(said.contains("status=3 size=0"), "{said}");
    assert!(ms_of(&said) < 1000, "nothing is waited for twice: {said}");
    assert_eq!(parked.0, encoders(&guest), "none was started after it");
    ends_well(guest);
    std::thread::sleep(Duration::from_secs(2));
    assert!(alive(parked.0[0].0), "the VM's end closed a hung session");
}
