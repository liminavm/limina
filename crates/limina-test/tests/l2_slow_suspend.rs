// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! L2: a suspend whose snapshot takes long to write is a suspend all the same.
//!
//! The supervisor gave a suspend 60 s, the time for the guest to go quiet included. A guest that
//! took most of that, or one with much memory on a slow disk, was reported as not suspended and
//! running on, and then the worker finished the snapshot and exited. The bound is on the guest
//! going quiet now, and the worker says when it starts to save.
//!
//! Gated behind LIMINA_HVF_TESTS; run via `scripts/test-boot.sh`.

use std::time::{Duration, Instant};

use limina_test::{Guest, GuestConfig};

#[test]
fn a_slow_save_is_waited_for() {
    if !limina_test::require_hvf_or_skip("a_slow_save_is_waited_for") {
        return;
    }
    let bound = Duration::from_secs(40);
    let save = bound + Duration::from_secs(5);
    let cfg = GuestConfig::fedora_from_env()
        .expect("resolving guest config")
        .with_net()
        .with_snapshot()
        .with_supervisor_log()
        .with_env(
            "LIMINA_TEST_SUSPEND_BRACKET_SECS",
            &bound.as_secs().to_string(),
        )
        .with_env("LIMINA_TEST_SLOW_SAVE_SECS", &save.as_secs().to_string());
    let mut guest = Guest::boot(&cfg).expect("spawning the limina supervisor");
    guest
        .wait_for_ssh(Duration::from_secs(180))
        .expect("guest did not reach sshd");
    // A suspend asked for in the first seconds after boot can fail by itself (backlog).
    std::thread::sleep(Duration::from_secs(20));

    let asked = Instant::now();
    // SAFETY: the supervisor this test started. What `limina suspend` sends.
    unsafe { libc::kill(guest.supervisor_pid(), libc::SIGTSTP) };
    guest
        .wait_for_supervisor_log("worker: suspend saving", bound)
        .expect("the guest never went quiet");
    let outcome = guest
        .wait_supervisor_exit(save + Duration::from_secs(60))
        .expect("the suspend never finished");
    assert!(
        asked.elapsed() > bound,
        "the save was not slow, so this shows nothing"
    );
    assert_eq!(outcome.code, Some(126), "{outcome:?}");
    let log = guest.supervisor_log();
    assert!(
        !log.contains("not suspended:"),
        "the suspend was given up while it was being saved:\n{log}"
    );
}
