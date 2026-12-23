// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! Running-state tracking: the `run/lock` flock + `run/supervisor.pid`.
//!
//! The flock is the source of truth ("is it running?") because the kernel releases
//! it on process death, however the supervisor exits (every exit path is
//! `process::exit`, and SIGKILL is always possible). The pidfile is only used to
//! find *who* to signal; a stale pidfile next to a free lock means "stopped".

use anyhow::{Context, Result};
use std::fs::File;
use std::os::fd::AsRawFd;
use std::path::PathBuf;

use super::bundle::VmBundle;

pub const LOCK_FILE: &str = "lock";
pub const PID_FILE: &str = "supervisor.pid";

/// Held (or deliberately leaked via `std::mem::forget`) by the running supervisor.
/// Dropping it closes the fd and releases the flock.
#[derive(Debug)]
pub struct RunLock {
    _file: File,
}

fn lock_path(bundle: &VmBundle) -> PathBuf {
    bundle.run_dir().join(LOCK_FILE)
}

fn pid_path(bundle: &VmBundle) -> PathBuf {
    bundle.run_dir().join(PID_FILE)
}

fn try_flock(f: &File, op: libc::c_int) -> std::io::Result<()> {
    let rc = unsafe { libc::flock(f.as_raw_fd(), op | libc::LOCK_NB) };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// Keep a stopped machine stopped while something of it is changed: a start waits for a moment and
/// is then refused, and the machine still reads as stopped. `None` when it is running.
pub fn hold_stopped(bundle: &VmBundle) -> Result<Option<RunLock>> {
    std::fs::create_dir_all(bundle.run_dir())
        .with_context(|| format!("creating {}", bundle.run_dir().display()))?;
    let path = lock_path(bundle);
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))?;
    match try_flock(&file, libc::LOCK_SH) {
        Ok(()) => Ok(Some(RunLock { _file: file })),
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => Ok(None),
        Err(e) => Err(anyhow::Error::new(e).context(format!("locking {}", path.display()))),
    }
}

/// Take the exclusive run lock, failing fast if the VM is already running.
pub fn acquire(bundle: &VmBundle) -> Result<RunLock> {
    std::fs::create_dir_all(bundle.run_dir())
        .with_context(|| format!("creating {}", bundle.run_dir().display()))?;
    let path = lock_path(bundle);
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))?;
    // A probe ([`status`]) and a save ([`hold_stopped`]) hold it for a moment too.
    let begun = std::time::Instant::now();
    let taken = loop {
        match try_flock(&file, libc::LOCK_EX) {
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    && begun.elapsed() < std::time::Duration::from_millis(250) =>
            {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            other => break other,
        }
    };
    taken.map_err(|e| {
        if e.kind() == std::io::ErrorKind::WouldBlock {
            let who = read_pid(bundle)
                .map(|p| format!(" (supervisor pid {p})"))
                .unwrap_or_default();
            anyhow::anyhow!("VM {} is already running{who}", bundle.dir_name())
        } else {
            anyhow::Error::new(e).context(format!("locking {}", path.display()))
        }
    })?;
    Ok(RunLock { _file: file })
}

/// Record this process as the VM's supervisor. Call right after `acquire`.
pub fn write_pidfile(bundle: &VmBundle) -> Result<()> {
    let path = pid_path(bundle);
    std::fs::write(&path, format!("{}\n", std::process::id()))
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

fn read_pid(bundle: &VmBundle) -> Option<i32> {
    std::fs::read_to_string(pid_path(bundle))
        .ok()?
        .trim()
        .parse()
        .ok()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VmStatus {
    Stopped,
    Running {
        /// The supervisor pid from the pidfile; 0 if the pidfile is unreadable
        /// (running is still certain — the flock says so).
        pid: i32,
    },
}

impl VmStatus {
    pub fn is_running(&self) -> bool {
        matches!(self, VmStatus::Running { .. })
    }
}

/// Ask a running supervisor to stop. One SIGTERM runs the graceful ladder (control-plane
/// SHUTDOWN → GPIO power button → the stock guest agent → wait); `force` sends a **second**
/// SIGTERM, which the supervisor treats as "kill now" — the only thing that ends a guest which
/// ignores every rung.
///
/// The second signal must be *counted*, and standard signals do not queue: two SIGTERMs sent
/// back to back while one is still pending collapse into a single delivery, leaving the
/// supervisor's counter at 1 and silently turning a `--force` into an ordinary stop. So force
/// re-delivers on a short cadence until the supervisor is gone (or we run out of patience),
/// which also covers a supervisor busy enough to still be in the first handler.
pub fn signal_stop(pid: i32, force: bool) -> Result<()> {
    anyhow::ensure!(pid > 0, "refusing to signal pid {pid}");
    let deliver = || -> Result<()> {
        let rc = unsafe { libc::kill(pid, libc::SIGTERM) };
        if rc != 0 {
            let e = std::io::Error::last_os_error();
            anyhow::bail!("signaling supervisor pid {pid}: {e}");
        }
        Ok(())
    };
    deliver()?;
    if force {
        for _ in 0..5 {
            std::thread::sleep(std::time::Duration::from_millis(200));
            // Gone already (or reaped by its parent): nothing left to force.
            if unsafe { libc::kill(pid, 0) } != 0 {
                return Ok(());
            }
            deliver()?;
        }
    }
    Ok(())
}

/// Ask a running supervisor to suspend the VM (M9.2). One `SIGTSTP` starts the suspend bracket:
/// the supervisor relays it to the worker, which pulses the guest suspend button, waits for the
/// guest to s2idle-quiesce, snapshots it, and exits 126 — after which the supervisor persists the
/// `[suspended]` state and tears down. If the guest cannot quiesce (e.g. a virtiofs mount refuses
/// s2idle) the bracket wakes it and the VM keeps running; the request is a no-op the caller detects
/// by the VM still being up (see [`wait_stopped`]).
pub fn signal_suspend(pid: i32) -> Result<()> {
    anyhow::ensure!(pid > 0, "refusing to signal pid {pid}");
    let rc = unsafe { libc::kill(pid, libc::SIGTSTP) };
    if rc != 0 {
        let e = std::io::Error::last_os_error();
        anyhow::bail!("signaling supervisor pid {pid} to suspend: {e}");
    }
    Ok(())
}

/// Suspend a running managed VM and wait until the suspend is recorded: signal its supervisor
/// ([`signal_suspend`]), then wait for a `[suspended]` record whose snapshot is newer than any
/// there before. The bracket is bounded (worker quiesce ≤45 s + the snapshot; the supervisor
/// gives up at 60 s), so 75 s covers it with margin. Blocking: never on a UI thread.
///
/// It returns once the supervisor has also settled: exited, or parked on the suspended guest.
/// The record lands while the supervisor is still winding down (a window saves its restore
/// splash first), and a caller acting on "suspended" — the control center showing it, a
/// `limina start` taking the run lock — would otherwise meet a VM that still reads as running.
/// A supervisor that does neither within [`SETTLE_GRACE`] is left to it: the suspend landed.
///
/// One already parked is suspended: there is no worker behind it to ask.
pub fn suspend_and_wait(bundle: &VmBundle, pid: i32) -> Result<()> {
    if is_parked(pid) {
        return Ok(());
    }
    // A snapshot already on disk before the request must not read as this suspend's success.
    let before = suspend_stamp(bundle);
    signal_suspend(pid)?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(75);
    let mut landed_at = None;
    loop {
        // Lock first: the record is written before the supervisor exits, so reading it second
        // cannot miss a suspend that landed just before the exit.
        let running = status(bundle).is_running();
        let landed = suspend_stamp(bundle).is_some_and(|s| Some(s) != before);
        let expired = std::time::Instant::now() >= deadline;
        let settled = landed && {
            let since = *landed_at.get_or_insert_with(std::time::Instant::now);
            !running || since.elapsed() >= SETTLE_GRACE || is_parked(pid)
        };
        match suspend_verdict(landed, running, settled, expired) {
            SuspendVerdict::Suspended => return Ok(()),
            SuspendVerdict::StoppedWithout => anyhow::bail!(
                "{} stopped without recording a snapshot (it may have powered off instead)",
                bundle.dir_name()
            ),
            SuspendVerdict::NotSuspended => anyhow::bail!(
                "{} was not suspended: no snapshot was recorded within 75s. A guest that cannot \
                 quiesce (a virtiofs share, or one ignoring the suspend button) is woken and \
                 keeps running",
                bundle.dir_name()
            ),
            SuspendVerdict::Wait => std::thread::sleep(std::time::Duration::from_millis(200)),
        }
    }
}

/// Whether the supervisor `pid` waits in its window on a suspended guest.
pub fn is_parked(pid: i32) -> bool {
    u32::try_from(pid)
        .ok()
        .and_then(|p| crate::runtime_ctl::identity(p).ok())
        .is_some_and(|i| i.parked)
}

/// How long [`suspend_and_wait`] waits, after the suspend lands, for the supervisor to exit or
/// park. A windowed one takes about 1.6 s to save its splash and go.
pub const SETTLE_GRACE: std::time::Duration = std::time::Duration::from_secs(15);

#[derive(Debug, PartialEq, Eq)]
pub enum SuspendVerdict {
    Suspended,
    StoppedWithout,
    NotSuspended,
    Wait,
}

/// What a suspend's wait concludes from one look at a VM. Pure so the order is pinned: a recorded
/// suspend wins over everything, because the supervisor may well still be running (a windowed one
/// keeps its window after a suspend) or may have exited a moment ago.
///
/// `settled`: the supervisor has exited, parked, or had its grace since the suspend landed.
pub fn suspend_verdict(
    landed: bool,
    running: bool,
    settled: bool,
    expired: bool,
) -> SuspendVerdict {
    match (landed, running, expired) {
        (true, _, _) if settled => SuspendVerdict::Suspended,
        (true, _, _) => SuspendVerdict::Wait,
        (false, false, _) => SuspendVerdict::StoppedWithout,
        (false, true, true) => SuspendVerdict::NotSuspended,
        (false, true, false) => SuspendVerdict::Wait,
    }
}

/// The modification time of the snapshot `state.toml`'s `[suspended]` record names, when both
/// the record and the file exist — the pair a resume needs.
fn suspend_stamp(bundle: &VmBundle) -> Option<std::time::SystemTime> {
    let record = super::state::load(&bundle.state_toml())?.suspended?;
    std::fs::metadata(&record.snapshot).ok()?.modified().ok()
}

/// How long [`wait_stopped`] waits, once the supervisor is gone, for its worker to let go of the
/// disks. Past it something else holds them, and whoever starts the machine next says so.
pub const DISK_RELEASE_GRACE: std::time::Duration = std::time::Duration::from_secs(15);

/// Wait until a bundle's machine stops or the timeout expires. Stopped means that it can be
/// started again: a killed worker holds the disks a little longer than the supervisor holds the
/// run lock.
pub fn wait_stopped(bundle: &VmBundle, timeout: std::time::Duration) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if !status(bundle).is_running() {
            break;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    // One that cannot be read names no disks to wait for.
    if let Ok(cfg) = bundle.load() {
        let disks = super::preflight::writable_disks(bundle, &cfg);
        wait_for_disks(&bundle.dir_name(), &disks, DISK_RELEASE_GRACE);
    }
    true
}

/// Wait up to `grace` for whoever holds one of `disks` to let go of it: a worker does so a moment
/// after its supervisor has gone. `what` names the machine for the log.
pub fn wait_for_disks(what: &str, disks: &[PathBuf], grace: std::time::Duration) {
    let begun = std::time::Instant::now();
    let mut held = false;
    while super::preflight::a_disk_is_held(disks) {
        held = true;
        if begun.elapsed() >= grace {
            log::warn!("{what}: a disk is still in use");
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    if held {
        log::info!(
            "{what}: its worker let go of the disks {:?} after the supervisor went",
            begun.elapsed()
        );
    }
}

/// Probe a bundle's run state via the flock (shared probe, immediately released).
pub fn status(bundle: &VmBundle) -> VmStatus {
    let Ok(file) = File::open(lock_path(bundle)) else {
        return VmStatus::Stopped; // no lock file → never started
    };
    match try_flock(&file, libc::LOCK_SH) {
        Ok(()) => VmStatus::Stopped, // lock free; fd close releases our probe
        Err(_) => VmStatus::Running {
            pid: read_pid(bundle).unwrap_or(0),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vmlib::bundle::tests::{basic_opts, scratch_library};
    use crate::vmlib::import::create;

    /// A supervisor may keep running after a suspend it completed (parked, or still winding
    /// down), so a held run lock says nothing about whether the suspend landed; the recorded
    /// snapshot does. Once it has, the wait lasts only until the supervisor settles.
    #[test]
    fn a_recorded_suspend_is_success_once_the_supervisor_settles() {
        use SuspendVerdict::*;
        // Landed, the supervisor still winding down: not yet.
        assert_eq!(suspend_verdict(true, true, false, false), Wait);
        assert_eq!(suspend_verdict(true, true, false, true), Wait);
        // Landed and settled (exited, parked, or its grace over).
        assert_eq!(suspend_verdict(true, true, true, false), Suspended);
        assert_eq!(suspend_verdict(true, true, true, true), Suspended);
        assert_eq!(suspend_verdict(true, false, true, false), Suspended);
        assert_eq!(suspend_verdict(false, false, false, false), StoppedWithout);
        assert_eq!(suspend_verdict(false, true, false, false), Wait);
        assert_eq!(suspend_verdict(false, true, false, true), NotSuspended);
    }

    /// The worker outlives a supervisor that was forced to stop, by as long as the kernel takes
    /// to free the guest's memory, and holds the disks until then: a start in that gap is
    /// refused. A machine has stopped once its disks are free too.
    #[test]
    fn a_machine_has_not_stopped_while_its_worker_holds_a_disk() {
        use std::time::{Duration, Instant};
        let lib = scratch_library("runtime-disk");
        let src = lib.join("seed.raw");
        std::fs::write(&src, vec![0u8; 1024]).unwrap();
        let mut opts = basic_opts("Held");
        opts.disk = Some(src);
        let bundle = create(&opts, &lib).unwrap();
        let cfg = bundle.load().unwrap();
        let disk = File::options()
            .read(true)
            .write(true)
            .open(bundle.resolve_path(&cfg.disks[0].path))
            .unwrap();
        try_flock(&disk, libc::LOCK_EX).unwrap();
        assert!(!status(&bundle).is_running());

        let begun = Instant::now();
        let worker = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(700));
            drop(disk);
        });
        assert!(wait_stopped(&bundle, Duration::from_secs(20)));
        assert!(
            begun.elapsed() >= Duration::from_millis(700),
            "said stopped after {:?}, the disk still held",
            begun.elapsed()
        );
        worker.join().unwrap();
        std::fs::remove_dir_all(&lib).ok();
    }

    /// flock conflicts even between two fds in one process, so fail-fast and the
    /// status probe are both testable without spawning children.
    #[test]
    fn acquire_is_exclusive_and_status_tracks_it() {
        let lib = scratch_library("runtime");
        let bundle = create(&basic_opts("locky"), &lib).unwrap();

        assert_eq!(status(&bundle), VmStatus::Stopped);

        let lock = acquire(&bundle).unwrap();
        write_pidfile(&bundle).unwrap();
        assert_eq!(
            status(&bundle),
            VmStatus::Running {
                pid: std::process::id() as i32
            }
        );

        // A second acquire fails fast and names the holder.
        let err = acquire(&bundle).unwrap_err().to_string();
        assert!(err.contains("already running"), "unexpected error: {err}");
        assert!(
            err.contains(&std::process::id().to_string()),
            "error should name the pid: {err}"
        );

        assert!(hold_stopped(&bundle).unwrap().is_none());

        // Releasing the lock flips status back; the stale pidfile doesn't lie.
        drop(lock);
        assert_eq!(status(&bundle), VmStatus::Stopped);

        // Held for a save, it is stopped and cannot be started; then it can.
        let held = hold_stopped(&bundle).unwrap().expect("it is stopped");
        assert_eq!(status(&bundle), VmStatus::Stopped);
        assert!(acquire(&bundle).is_err());
        drop(held);
        acquire(&bundle).unwrap();

        std::fs::remove_dir_all(&lib).ok();
    }
}
