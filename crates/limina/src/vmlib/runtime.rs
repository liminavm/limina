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
    // A probe ([`is_up`]) and a save ([`hold_stopped`]) hold it for a moment too.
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
            anyhow::anyhow!("VM {} is already running{who}", bundle.shown_name())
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

/// What a machine is doing: the one answer to it, which the command line, the control center and
/// Settings all go by. [`state`] works it out.
///
/// `pid` is its supervisor's, from the pidfile; 0 if that is unreadable, though the machine is
/// certainly up: the flock says so.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MachineState {
    Stopped,
    /// Stopped, with a session its next start resumes.
    Suspended,
    Running {
        pid: i32,
    },
    /// Its guest is stopped where it was: the Mac has no room for what it writes to its disk.
    Paused {
        pid: i32,
    },
    /// Suspended, with its window still up: the supervisor waits there for a click to resume.
    Parked {
        pid: i32,
    },
    /// Asked to stop, and on its way: a guest takes a while to power off.
    Stopping {
        pid: i32,
    },
}

/// What a supervisor says of itself: whether it is parked, whether it was asked to stop, whether its
/// guest is paused for want of disk space, and whether a suspend is under way.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Told {
    pub parked: bool,
    pub stopping: bool,
    pub disk_full: bool,
    pub suspending: bool,
}

impl MachineState {
    /// `up` is the supervisor, if one holds the run lock, with what it says of itself; `session`
    /// whether there is one to resume.
    fn of(up: Option<(i32, Told)>, session: bool) -> MachineState {
        match up {
            Some((pid, told)) if told.stopping => MachineState::Stopping { pid },
            Some((pid, told)) if told.parked => MachineState::Parked { pid },
            Some((pid, told)) if told.disk_full => MachineState::Paused { pid },
            // A session on disk under a live supervisor is one it is writing, or has just resumed.
            Some((pid, _)) => MachineState::Running { pid },
            None if session => MachineState::Suspended,
            None => MachineState::Stopped,
        }
    }

    /// The supervisor's pid while there is one.
    pub fn pid(self) -> Option<i32> {
        match self {
            MachineState::Running { pid }
            | MachineState::Paused { pid }
            | MachineState::Parked { pid }
            | MachineState::Stopping { pid } => Some(pid),
            MachineState::Stopped | MachineState::Suspended => None,
        }
    }

    /// Its supervisor runs: it cannot be started, and its definition and disks are in use.
    pub fn is_up(self) -> bool {
        self.pid().is_some()
    }

    /// Its guest is on disk, whether or not a window waits on it.
    pub fn is_suspended(self) -> bool {
        matches!(self, MachineState::Suspended | MachineState::Parked { .. })
    }

    /// A guest runs in it.
    pub fn has_guest(self) -> bool {
        self.is_up() && !self.is_suspended()
    }
}

impl std::fmt::Display for MachineState {
    /// As `limina ls` shows it.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let word = match self {
            MachineState::Stopped => "stopped",
            MachineState::Suspended | MachineState::Parked { .. } => "suspended",
            MachineState::Running { .. } => "running",
            MachineState::Paused { .. } => "paused, disk full",
            MachineState::Stopping { .. } => "shutting down",
        };
        match self.pid() {
            Some(pid) => f.pad(&format!("{word} (pid {pid})")),
            None => f.pad(word),
        }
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
/// there before, or for the supervisor to give the suspend up ([`SuspendWait`]). Blocking: never on
/// a UI thread.
///
/// It returns once the supervisor has also settled: exited, or parked on the suspended guest.
/// The record lands while the supervisor is still winding down (a window saves its restore
/// splash first), and a caller acting on "suspended" — the control center showing it, a
/// `limina start` taking the run lock — would otherwise meet a VM that still reads as running.
/// A supervisor that does neither within [`SETTLE_GRACE`] is left to it: the suspend landed.
///
/// One already parked is suspended: there is no worker behind it to ask.
pub fn suspend_and_wait(bundle: &VmBundle, pid: i32) -> Result<()> {
    let told = ask(pid);
    // A stop is not taken back, so the supervisor would drop the request: say so now rather than
    // when the wait runs out.
    anyhow::ensure!(!told.stopping, "{} is shutting down", bundle.shown_name());
    if told.parked {
        return Ok(());
    }
    anyhow::ensure!(
        !told.disk_full,
        "{} is paused because the Mac's disk is full. Free some space first",
        bundle.shown_name()
    );
    // A snapshot already on disk before the request must not read as this suspend's success.
    let before = suspend_stamp(bundle);
    signal_suspend(pid)?;
    let mut wait = SuspendWait::new();
    let mut landed_at = None;
    loop {
        let expired = wait.expired(pid);
        // Lock first: the record is written before the supervisor exits, so reading it second
        // cannot miss a suspend that landed just before the exit.
        let running = is_up(bundle);
        let landed = suspend_stamp(bundle).is_some_and(|s| Some(s) != before);
        let settled = landed && {
            let since = *landed_at.get_or_insert_with(std::time::Instant::now);
            !running || since.elapsed() >= SETTLE_GRACE || is_parked(pid)
        };
        match suspend_verdict(landed, running, settled, expired) {
            SuspendVerdict::Suspended => return Ok(()),
            SuspendVerdict::StoppedWithout => anyhow::bail!(
                "{} stopped without recording a snapshot (it may have powered off instead)",
                bundle.shown_name()
            ),
            SuspendVerdict::NotSuspended => anyhow::bail!(
                "{} was not suspended. A guest that cannot \
                 quiesce (a virtiofs share, or one ignoring the suspend button) is woken and \
                 keeps running",
                bundle.shown_name()
            ),
            SuspendVerdict::Wait => std::thread::sleep(std::time::Duration::from_millis(200)),
        }
    }
}

/// Whether the supervisor `pid` waits in its window on a suspended guest.
pub fn is_parked(pid: i32) -> bool {
    ask(pid).parked
}

/// What the supervisor `pid` says of itself. One that does not answer, or is too old to say, is
/// simply running.
fn ask(pid: i32) -> Told {
    u32::try_from(pid)
        .ok()
        .filter(|p| *p > 0)
        .and_then(|p| crate::runtime_ctl::identity(p).ok())
        .map(|i| Told {
            parked: i.parked,
            stopping: i.stopping,
            disk_full: i.disk_full,
            suspending: i.suspending,
        })
        .unwrap_or_default()
}

/// How long the wait for a suspend goes on with nothing landed. A supervisor that says a suspend is
/// under way is waited for as long as it says so, because writing out a big guest takes what it
/// takes, and one that stops saying so has given it up.
pub struct SuspendWait {
    since: std::time::Instant,
    began: bool,
}

impl SuspendWait {
    /// For a supervisor that never says (too old, or not answering): the guest's 45 s to go quiet,
    /// the save, and a margin.
    const UNSAID: std::time::Duration = std::time::Duration::from_secs(75);

    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        SuspendWait {
            since: std::time::Instant::now(),
            began: false,
        }
    }

    /// Whether the supervisor `pid` is not going to suspend any more. To be asked BEFORE looking
    /// for the snapshot: one that landed and was resumed at once also ends the saying so.
    pub fn expired(&mut self, pid: i32) -> bool {
        self.over(ask(pid).suspending, self.since.elapsed())
    }

    fn over(&mut self, suspending: bool, waited: std::time::Duration) -> bool {
        self.began |= suspending;
        !suspending && (self.began || waited >= Self::UNSAID)
    }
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

/// When the machine's session was saved. The snapshot has its name only once its record is there
/// (`vmlib::resume`), so this is a pair that can be resumed.
fn suspend_stamp(bundle: &VmBundle) -> Option<std::time::SystemTime> {
    std::fs::metadata(bundle.snapshot_bin())
        .ok()?
        .modified()
        .ok()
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
        if !is_up(bundle) {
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
        wait_for_disks(&bundle.shown_name(), &disks, DISK_RELEASE_GRACE);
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

/// What the machine is doing. Asks its supervisor, if it has one, so it can wait on a socket: the
/// control center has the answer already, and uses [`state_told`].
pub fn state(bundle: &VmBundle) -> MachineState {
    state_told(bundle, ask)
}

/// What the machine is doing, with `told` for what its supervisor says of itself.
pub fn state_told(bundle: &VmBundle, told: impl FnOnce(i32) -> Told) -> MachineState {
    let up = supervisor(bundle).map(|pid| (pid, told(pid)));
    MachineState::of(up, bundle.session().is_some())
}

/// Whether the machine has a supervisor, by the run lock alone.
pub fn is_up(bundle: &VmBundle) -> bool {
    supervisor(bundle).is_some()
}

/// Who holds the run lock (a shared probe, immediately released); 0 when the pidfile does not say.
fn supervisor(bundle: &VmBundle) -> Option<i32> {
    // No lock file: never started.
    let file = File::open(lock_path(bundle)).ok()?;
    match try_flock(&file, libc::LOCK_SH) {
        Ok(()) => None,
        Err(_) => Some(read_pid(bundle).unwrap_or(0)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vmlib::bundle::tests::{basic_opts, scratch_library};
    use crate::vmlib::import::create;

    #[test]
    fn a_machine_is_in_one_state() {
        use MachineState::*;
        let told = |parked, stopping| {
            Some((
                7,
                Told {
                    parked,
                    stopping,
                    ..Told::default()
                },
            ))
        };
        for (up, session, want) in [
            (None, false, Stopped),
            (None, true, Suspended),
            (told(false, false), false, Running { pid: 7 }),
            // Suspending: the session is being written, and the guest is not gone yet.
            (told(false, false), true, Running { pid: 7 }),
            (told(true, false), true, Parked { pid: 7 }),
            (told(false, true), false, Stopping { pid: 7 }),
            // Its window closed while it was parked.
            (told(true, true), true, Stopping { pid: 7 }),
        ] {
            assert_eq!(MachineState::of(up, session), want, "{up:?} {session}");
        }
        assert_eq!(Parked { pid: 7 }.to_string(), "suspended (pid 7)");
        assert_eq!(Suspended.to_string(), "suspended");
        assert_eq!(Stopping { pid: 7 }.to_string(), "shutting down (pid 7)");
        assert!(Parked { pid: 7 }.is_up() && !Parked { pid: 7 }.has_guest());
        assert!(!Suspended.is_up() && Suspended.is_suspended());
    }

    #[test]
    fn a_suspend_is_waited_for_as_long_as_it_is_under_way() {
        let (soon, late) = (std::time::Duration::from_secs(1), SuspendWait::UNSAID * 4);
        let mut said = SuspendWait::new();
        assert!(!said.over(false, soon), "it may not have started yet");
        assert!(!said.over(true, soon));
        assert!(!said.over(true, late), "a slow save is not a failure");
        assert!(said.over(false, soon), "given up is known at once");
        let mut unsaid = SuspendWait::new();
        assert!(unsaid.over(false, late));
    }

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
        assert!(!is_up(&bundle));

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

        assert_eq!(state(&bundle), MachineState::Stopped);

        let lock = acquire(&bundle).unwrap();
        write_pidfile(&bundle).unwrap();
        assert_eq!(
            state(&bundle),
            MachineState::Running {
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
        assert_eq!(state(&bundle), MachineState::Stopped);

        // Held for a save, it is stopped and cannot be started; then it can.
        let held = hold_stopped(&bundle).unwrap().expect("it is stopped");
        assert_eq!(state(&bundle), MachineState::Stopped);
        assert!(acquire(&bundle).is_err());
        drop(held);
        acquire(&bundle).unwrap();

        std::fs::remove_dir_all(&lib).ok();
    }
}
