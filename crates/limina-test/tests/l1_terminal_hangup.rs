// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! L1: closing the terminal a machine was started from stops the machine, and never leaves its
//! worker behind.
//!
//! The supervisor used to die of the hang-up. The launcher, which ends the worker of a supervisor
//! that is gone, first wrote a line about it to the same terminal, and `eprintln!` panics when a
//! write fails: the worker ran on, with the disk locked and nothing to stop it by.
//!
//! Gated behind LIMINA_HVF_TESTS.

use std::time::{Duration, Instant};

use limina_test::{Guest, GuestConfig};

fn gone(pid: libc::pid_t, within: Duration) -> bool {
    let t = Instant::now();
    while t.elapsed() < within {
        // SAFETY: signal 0 only asks whether the process is there.
        if unsafe { libc::kill(pid, 0) } != 0 {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    false
}

/// Ends the worker with the test, pass or fail: a failure here is a worker nothing else ends.
struct Worker(libc::pid_t);

impl Drop for Worker {
    fn drop(&mut self) {
        // SAFETY: the pid of the worker this test started, checked to be there just before.
        if !gone(self.0, Duration::from_millis(1)) {
            unsafe { libc::kill(self.0, libc::SIGKILL) };
        }
    }
}

#[test]
fn l1_closing_the_terminal_powers_the_guest_off() {
    if !limina_test::require_hvf_or_skip("l1_closing_the_terminal_powers_the_guest_off") {
        return;
    }
    let cfg = GuestConfig::l1_from_env()
        .expect("resolving L1 guest config")
        .with_control_agent()
        .with_terminal();
    let mut guest = Guest::boot(&cfg).expect("spawning the limina supervisor");
    guest
        .wait_for_supervisor_log(
            "guest agent connected: limina-init/",
            Duration::from_secs(15),
        )
        .expect("supervisor never logged the agent handshake");
    let worker = Worker(guest.worker_pid().expect("finding the worker"));

    guest.close_terminal();
    let outcome = guest
        .wait_supervisor_exit(Duration::from_secs(15))
        .expect("the supervisor went on without its terminal");
    assert!(
        gone(worker.0, Duration::from_secs(5)),
        "worker {} outlived the terminal: it holds the disk and nothing can stop it",
        worker.0
    );
    assert_eq!(
        outcome.code,
        Some(0),
        "the guest was not powered off in order: {outcome:?}"
    );
}

#[test]
fn l1_a_killed_supervisor_takes_the_worker_after_its_terminal_closed() {
    if !limina_test::require_hvf_or_skip(
        "l1_a_killed_supervisor_takes_the_worker_after_its_terminal_closed",
    ) {
        return;
    }
    // This guest answers no request to stop, so the supervisor runs on without its terminal.
    let cfg = GuestConfig::l1_from_env()
        .expect("resolving L1 guest config")
        .with_cmdline_token("limina.hold")
        .with_terminal();
    let mut guest = Guest::boot(&cfg).expect("spawning the limina supervisor");
    guest
        .wait_for("hold:", Duration::from_secs(30))
        .expect("guest never parked in limina.hold");
    let supervisor = guest.supervisor_pid();
    let worker = Worker(guest.worker_pid().expect("finding the worker"));

    guest.close_terminal();
    assert!(
        guest.wait_supervisor_exit(Duration::from_secs(8)).is_err(),
        "the supervisor left a guest that had not powered off"
    );
    assert!(
        !gone(worker.0, Duration::from_millis(1)),
        "a guest that ignores the request to stop was killed"
    );

    // SAFETY: the supervisor this test started, not reaped yet.
    unsafe { libc::kill(supervisor, libc::SIGKILL) };
    assert!(
        gone(worker.0, Duration::from_secs(10)),
        "worker {} outlived its killed supervisor",
        worker.0
    );
}
