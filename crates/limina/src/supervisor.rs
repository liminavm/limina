// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! Child-process supervision for the limina-vmm worker (decision D3).
//!
//! `krun_start_enter`'s equivalent (our event loop) blocks forever and the guest
//! power-off path calls `libc::exit` inside `krun-vmm`, tearing the worker down. So
//! the worker is a disposable child and this supervisor — which becomes the limina UI's
//! process — must survive it, drive shutdown, and report the outcome.
//!
//! Lifecycle:
//! - spawn the worker in its **own process group** so a terminal Ctrl-C (SIGINT to
//!   the foreground group) hits only us, not the worker; we forward shutdown explicitly.
//! - on SIGINT/SIGTERM, or SIGHUP when the terminal it runs in is closed: ask the guest to power
//!   off (SIGTERM → worker → shutdown eventfd).
//! - if the guest doesn't power off within the grace period, say so and keep waiting: an
//!   ordinary stop never SIGKILLs a running guest. Only an explicit force does (a second stop
//!   signal — double Ctrl-C, `limina stop --force` — or Force Stop in the window's menu).
//! - map the worker's exit to a VM-stopped outcome and report it.
//!
//! Reboot: libkrun is single-shot — a guest reboot (PSCI `SYSTEM_RESET`) tears the worker
//! process down just like a power-off. Our libkrun patch makes it exit with a *distinct* code
//! ([`WORKER_EXIT_REBOOT`]) so [`run`] can tell the two apart and **relaunch the worker** (a
//! fresh boot) on reboot, while the supervisor — and the resources it owns (the SSH
//! forward's port, the control plane) — survive. A boot-loop guard stops endless relaunches.

use std::ffi::{OsStr, OsString};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::PathBuf;
use std::process::{Command, ExitStatus};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use limina_launch::connect::Connector;
use std::os::unix::process::{CommandExt, ExitStatusExt};

use crate::vmlib::resume;
use crate::vmlib::schema::Machine;
use crate::vmlib::state::Suspended;

/// Worker process exit code meaning "the guest rebooted" (PSCI `SYSTEM_RESET`) — mirrors
/// libkrun's `FC_EXIT_CODE_REBOOT` (a clean power-off exits 0). Kept in sync by hand: limina
/// spawns the worker as a subprocess and reads only its exit status, so it can't import the
/// constant from `krun-vmm`.
pub const WORKER_EXIT_REBOOT: i32 = 125;

/// Worker process exit code meaning "the guest was snapshotted" (M9 suspend/resume): the worker
/// wrote its VM snapshot to `--snapshot-file` on a SIGUSR1 trigger and tore itself down. Unlike a
/// reboot this does **not** relaunch — suspend is teardown + resume-on-next-start, and the decision
/// to resume is durable per-VM policy (a persisted `Suspended{snapshot}` status read at start),
/// never an in-memory supervisor relaunch. So [`should_relaunch`](RebootGuard::should_relaunch)
/// leaves it alone (it only ever relaunches [`WORKER_EXIT_REBOOT`]); we just report it distinctly.
pub const WORKER_EXIT_SNAPSHOT: i32 = 126;

/// Worker process exit code meaning "the snapshot was not restored and the guest has not run".
/// Either the machine it was taken on differs from this one, and restoring would leave the guest's
/// drivers bound to slots that now hold other devices, or the VM could not be set up at all: a disk
/// or a port it needs is in use. Mirrors limina-vmm's constant by hand, like the two above. The supervisor puts the snapshot back ([`keep_refused_snapshot`]).
pub const WORKER_EXIT_RESTORE_REFUSED: i32 = 124;

/// Logged with the reason when a session is kept because no worker could be started for it. The
/// control center reads the reason back (`center::spawn`).
pub const NOT_RESUMED: &str = "the session was not resumed: ";

/// Begins the log line of a forced stop: how the control center tells one from a start that failed.
pub const FORCED: &str = "force stop requested";

/// What a refused resume tells the user, in the log, the window and the control center alike.
pub const RESTORE_REFUSED_ADVICE: &str = "This VM's suspended session could not be resumed, and \
    the session is kept. A disk or the SSH port it needs may be in use by another VM: stop that \
    one and resume again. Otherwise the session does not fit the VM it would resume into, usually \
    because the VM was suspended with other hardware than it has now: another number of virtual CPUs or amount of \
    memory, a window where it now has none, input devices ([hardware] input, start --input) it no \
    longer has or the other way round, or a limina build older than the one resuming it (a new \
    device moves the others, or a device now offers the guest something else). The session file \
    can also be damaged; the VM's log says which. Start the VM the way it was suspended to resume \
    it, or throw the suspended session away and boot fresh: Discard Suspended Session… in the \
    control center, or --discard-suspend on the command line.";

/// Put a snapshot the worker refused back where the next start looks for it, undoing what
/// [`take_pending_resume`] did at spawn: the rename to `.consumed`, and its record. A refusal must
/// never cost the user their suspended session.
pub fn keep_refused_snapshot(snapshot: &std::path::Path, state_file: Option<&std::path::Path>) {
    let consumed = snapshot.with_extension("bin.consumed");
    if consumed.exists()
        && let Err(e) = std::fs::rename(&consumed, snapshot)
    {
        log::error!(
            "could not put the refused snapshot back at {}: {e}",
            snapshot.display()
        );
        return;
    }
    // The record exactly as it was. If there was none, none is made up: one that says nothing would
    // be believed.
    if let Some(state) = state_file
        && let Some(found) = lock_run().taken.take()
        && let Err(e) = resume::put_back(snapshot, state, &found)
    {
        log::error!("putting back what the suspended session was started with failed: {e}");
    }
}

/// A worker that exits with [`WORKER_EXIT_REBOOT`] after running less than this is treated as a
/// boot loop, not a healthy reboot.
const MIN_HEALTHY_UPTIME: Duration = Duration::from_secs(5);
/// Give up relaunching after this many back-to-back rapid reboots (boot-loop backstop).
const MAX_RAPID_REBOOTS: u32 = 5;

/// How long the worker has to say what becomes of a suspend (pulse the suspend button, then wait
/// ≤45 s for the guest to s2idle-quiesce and 10 s more for one that does it late). It says so
/// either way ([`Bracket`]); this is for a worker that cannot. The save itself has no bound: it
/// takes as long as the guest's memory and the Mac's disk make it.
const SUSPEND_BRACKET_TIMEOUT: Duration = Duration::from_secs(60);

/// [`SUSPEND_BRACKET_TIMEOUT`], or what a test asks for instead.
fn suspend_bracket_timeout() -> Duration {
    std::env::var("LIMINA_TEST_SUSPEND_BRACKET_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .map_or(SUSPEND_BRACKET_TIMEOUT, Duration::from_secs)
}

/// Where the worker is with the suspend it was asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Bracket {
    /// Waiting for the guest to go quiet.
    Deciding,
    /// Writing the snapshot. It ends with the worker, or with [`Bracket::Over`].
    Saving,
    /// It is not going to happen; the guest runs on.
    Over,
}

static BRACKET: std::sync::Mutex<Bracket> = std::sync::Mutex::new(Bracket::Deciding);

fn bracket() -> std::sync::MutexGuard<'static, Bracket> {
    BRACKET.lock().unwrap_or_else(|e| e.into_inner())
}

/// Why a suspend the worker was asked for `ago` is over with the VM still running, if it is.
fn suspend_given_up(at: Bracket, ago: Duration, timeout: Duration) -> Option<&'static str> {
    match at {
        Bracket::Over => Some("the guest could not get ready for it, or its state not be saved"),
        Bracket::Deciding if ago >= timeout => Some("the worker did not say what became of it"),
        Bracket::Deciding | Bracket::Saving => None,
    }
}

/// Read what this worker says of the VM's state (`limina-vmm`'s `state_link`) until it is gone.
fn follow_state(link: OwnedFd) {
    let spawned = std::thread::Builder::new()
        .name("worker-state".into())
        .spawn(move || {
            use std::io::BufRead;
            for line in std::io::BufReader::new(std::fs::File::from(link)).lines() {
                let Ok(line) = line else { return };
                log::info!("worker: {line}");
                note_state(&line);
            }
        });
    if let Err(e) = spawned {
        log::error!("no thread to follow the worker's state with: {e}");
    }
}

fn note_state(line: &str) {
    use crate::runtime_ctl::{DiskFull, set_disk_full};
    match line.split_once(' ').unwrap_or((line, "")) {
        ("diskfull", words) => set_disk_full(DiskFull::parse(words)),
        ("diskroom", _) => set_disk_full(None),
        ("suspend", "saving") => *bracket() = Bracket::Saving,
        ("suspend", "over") => *bracket() = Bracket::Over,
        ("video", "offered") => note_video_offered(),
        _ => log::warn!("the worker said something unknown of the VM's state: {line:?}"),
    }
}

/// How long the suspend bracket waits for the guest to confirm every vCPU is back online before
/// snapshotting anyway. A handful of sysfs writes at ~1 report/s, so this is generous; it is
/// bounded at all only because the snapshot must never be held hostage to a vCPU count.
const VCPU_RESTORE_BEFORE_SNAPSHOT: Duration = Duration::from_secs(5);

/// Decides whether a worker exit should relaunch the VM (a guest reboot) or end it, capping
/// runaway boot loops. Shared by the headless [`run`] loop and the windowed relaunch loop so
/// the reboot policy lives in one place.
#[derive(Default)]
pub struct RebootGuard {
    rapid_reboots: u32,
}

impl RebootGuard {
    pub fn new() -> Self {
        Self::default()
    }

    /// Given a finished worker's exit `code` and how long it ran (`uptime`), return whether to
    /// relaunch. True only for a guest reboot that isn't a stop-in-progress and hasn't degenerated
    /// into a boot loop (too many reboots each under [`MIN_HEALTHY_UPTIME`]).
    pub fn should_relaunch(&mut self, code: i32, uptime: Duration) -> bool {
        if code != WORKER_EXIT_REBOOT || stop_requested() {
            return false;
        }
        if uptime < MIN_HEALTHY_UPTIME {
            self.rapid_reboots += 1;
            if self.rapid_reboots >= MAX_RAPID_REBOOTS {
                log::error!(
                    "guest rebooted {} times in under {MIN_HEALTHY_UPTIME:?} each — stopping the \
                     VM (boot loop?)",
                    self.rapid_reboots
                );
                return false;
            }
        } else {
            self.rapid_reboots = 0;
        }
        true
    }
}

/// Set by the SIGINT/SIGTERM handler; observed by the monitor loop.
static STOP: AtomicBool = AtomicBool::new(false);
/// Counts stop signals: the FIRST asks for the graceful ladder, a SECOND means
/// "skip the remaining grace, kill now" (`limina stop --force`, an impatient
/// double Ctrl-C). Only ever incremented from the handler.
static SIG_COUNT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

extern "C" fn on_signal(_sig: libc::c_int) {
    SIG_COUNT.fetch_add(1, Ordering::SeqCst);
    STOP.store(true, Ordering::SeqCst);
}

/// What a hang-up puts in the terminal's place, and which of our stdio were that terminal (bits
/// 0 to 2). Settled when the handler goes in, so the handler has nothing to find out.
static NULL_FD: AtomicI32 = AtomicI32::new(-1);
static ON_TERMINAL: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// The terminal this run was started from was closed: a request to stop, as Ctrl-C there is. It is
/// not counted with the stop signals, because a shell passes the hang-up on and two would force the
/// stop. Nothing can be written to that terminal any more, and `eprintln!` panics on a failed
/// write, so what goes to it goes nowhere from here on.
extern "C" fn on_hangup(_sig: libc::c_int) {
    let null = NULL_FD.load(Ordering::SeqCst);
    let mask = ON_TERMINAL.load(Ordering::SeqCst);
    for fd in 0..3 {
        if null >= 0 && mask & (1 << fd) != 0 {
            // SAFETY: async-signal-safe, onto this process's own stdio.
            unsafe { libc::dup2(null, fd) };
        }
    }
    STOP.store(true, Ordering::SeqCst);
}

/// Set by the SIGTSTP handler (a `limina suspend` request relayed to the supervisor pid); observed
/// by the monitor loop, which relays it to the worker as the M9.2 suspend bracket. Distinct from
/// [`STOP`] — suspend is snapshot-and-teardown-to-resume, not power-off.
static SUSPEND: AtomicBool = AtomicBool::new(false);
/// The pending suspend came from a signal (`limina suspend`), not from this process's own UI.
/// The window parks after a suspend it was asked for, but a CLI caller has no window to click,
/// so a supervisor whose suspend came from outside exits once the snapshot is down.
static SUSPEND_FROM_SIGNAL: AtomicBool = AtomicBool::new(false);

extern "C" fn on_suspend(_sig: libc::c_int) {
    SUSPEND_FROM_SIGNAL.store(true, Ordering::SeqCst);
    SUSPEND.store(true, Ordering::SeqCst);
}

/// Ask for the same graceful stop a SIGTERM triggers — used by the windowed
/// session's quit-Apple-event handler (osascript "quit", logout), which must never
/// exit the supervisor abruptly and orphan the worker.
pub fn request_stop() {
    STOP.store(true, Ordering::SeqCst);
}

/// Ask for the M9.2 suspend bracket exactly as `limina suspend`'s SIGTSTP does — used by the
/// windowed session's close-to-suspend policy (M9.4). Observed by the monitor loop, which
/// relays SIGTSTP to the worker; on success the worker exits [`WORKER_EXIT_SNAPSHOT`].
///
/// Not while the guest is paused for want of disk space: it cannot get itself ready, and there is
/// no room for the snapshot either.
pub fn request_suspend() {
    if crate::runtime_ctl::disk_full().is_some() {
        log::warn!("not suspending: the guest is paused until the Mac has room for its disk");
        return;
    }
    SUSPEND.store(true, Ordering::SeqCst);
}

/// Is a suspend request pending (bracket running or about to)? The window polls this to
/// show the suspend overlay for CLI-triggered (`limina suspend`) suspends too, not just
/// close-triggered ones. Cleared by the monitor when a bracket times out.
pub fn suspend_requested() -> bool {
    SUSPEND.load(Ordering::SeqCst)
}

/// Clear a satisfied suspend request. A successful bracket leaves the flag set (the worker
/// exits before the monitor loop clears anything); the parked window (task #18) must clear
/// it before resuming, or `monitor()` would SIGTSTP the freshly-respawned worker straight
/// back into a suspend.
pub fn clear_suspend_request() {
    SUSPEND.store(false, Ordering::SeqCst);
    SUSPEND_FROM_SIGNAL.store(false, Ordering::SeqCst);
}

/// Did the pending (or just-finished) suspend come from `limina suspend` rather than the window?
pub fn suspend_requested_externally() -> bool {
    SUSPEND_FROM_SIGNAL.load(Ordering::SeqCst)
}

/// The next worker that runs the firmware asks it for the boot menu (`--boot-menu`). One boot
/// only: the first spawn takes it whether or not that boot gets far, so a reboot, a reset or a
/// failed start never inherits it, and a resume, which runs no firmware, drops it.
pub static BOOT_MENU: AtomicBool = AtomicBool::new(false);

/// Set by [`request_reset`]; observed by [`monitor`], which kills the worker and reports the exit
/// as a guest reboot, so the relaunch loop that already handles a guest's own `reboot` (the
/// headless [`run`] and the windowed session alike) cold-boots a fresh worker behind the same
/// supervisor, window and SSH port.
static RESET: AtomicBool = AtomicBool::new(false);
/// The last worker exit was a reset, not the guest's own reboot (for the relaunch's log line).
static RESET_RELAUNCH: AtomicBool = AtomicBool::new(false);
/// The exit status the reset's kill gave the worker: what the supervisor exits with when a stop
/// lands between the kill and the relaunch, instead of the reboot code the kill was reported as.
static RESET_KILL_CODE: AtomicI32 = AtomicI32::new(0);
/// The pending reset was dropped because a suspend or a stop got there first.
static RESET_SKIPPED: AtomicBool = AtomicBool::new(false);

/// Did [`monitor`] drop the last requested reset (a suspend or stop took precedence)?
pub fn reset_skipped() -> bool {
    RESET_SKIPPED.load(Ordering::SeqCst)
}

/// Was the exit just reported as a reboot a reset ([`request_reset`])? Clears the mark.
pub fn take_reset_relaunch() -> bool {
    RESET_RELAUNCH.swap(false, Ordering::SeqCst)
}

/// Ask for a hard reset: the running worker is SIGKILLed and a fresh one cold-boots in its
/// place, as a power-cycle would. Returns the pid of the worker being replaced, so the caller
/// can tell when its successor is up ([`worker_pid`]). Refused when there is no worker to kill
/// (a parked window, or between a worker's exit and its relaunch) and while a stop or a suspend
/// is under way, which a reset would otherwise race.
///
/// There is no orderly variant. The orderly reset of a guest is its own `reboot`, which already
/// relaunches through this same path; a reset exists for the guest that can no longer be asked.
pub fn request_reset() -> Result<i32, String> {
    if stop_requested() {
        return Err("the VM is stopping".into());
    }
    if SUSPEND.load(Ordering::SeqCst) {
        return Err("a suspend is in progress".into());
    }
    let pid = worker_pid();
    if pid <= 0 {
        return Err("there is no worker running to reset".into());
    }
    RESET_SKIPPED.store(false, Ordering::SeqCst);
    RESET.store(true, Ordering::SeqCst);
    Ok(pid)
}

/// The running worker's pid, or 0 when there is none.
pub fn worker_pid() -> i32 {
    WORKER_PID.load(Ordering::Acquire)
}

/// Ask for an IMMEDIATE forceful stop (SIGKILL, no grace) — the window menu's Force Stop.
/// Equivalent to a stop request plus the impatient second signal, which every ladder site
/// already honors via [`force_stop_requested`].
pub fn request_force_stop() {
    SIG_COUNT.fetch_add(2, Ordering::SeqCst);
    STOP.store(true, Ordering::SeqCst);
}

fn install_signal_handlers() -> Result<()> {
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = on_signal as *const () as usize;
        libc::sigemptyset(&mut sa.sa_mask);
        sa.sa_flags = libc::SA_RESTART;
        if libc::sigaction(libc::SIGINT, &sa, std::ptr::null_mut()) != 0
            || libc::sigaction(libc::SIGTERM, &sa, std::ptr::null_mut()) != 0
        {
            anyhow::bail!(
                "installing signal handlers: {}",
                std::io::Error::last_os_error()
            );
        }

        // SIGHUP → stop, unless whoever started us has it ignored (`nohup`).
        let mut was: libc::sigaction = std::mem::zeroed();
        if libc::sigaction(libc::SIGHUP, std::ptr::null(), &mut was) == 0
            && was.sa_sigaction != libc::SIG_IGN
        {
            if NULL_FD.load(Ordering::SeqCst) < 0 {
                let mask = (0..3).filter(|&fd| libc::isatty(fd) == 1);
                ON_TERMINAL.store(mask.fold(0, |m, fd| m | 1 << fd), Ordering::SeqCst);
                let null = libc::open(c"/dev/null".as_ptr(), libc::O_RDWR | libc::O_CLOEXEC);
                NULL_FD.store(null, Ordering::SeqCst);
            }
            let mut hup: libc::sigaction = std::mem::zeroed();
            hup.sa_sigaction = on_hangup as *const () as usize;
            libc::sigemptyset(&mut hup.sa_mask);
            hup.sa_flags = libc::SA_RESTART;
            if libc::sigaction(libc::SIGHUP, &hup, std::ptr::null_mut()) != 0 {
                anyhow::bail!(
                    "installing SIGHUP handler: {}",
                    std::io::Error::last_os_error()
                );
            }
        }

        // SIGTSTP → suspend request (M9.2). Its default disposition is *stop the process* (job
        // control); a handler overrides that. The supervisor runs in its own process group with no
        // controlling terminal, so SIGTSTP only ever arrives from `limina suspend` relaying it.
        let mut sus: libc::sigaction = std::mem::zeroed();
        sus.sa_sigaction = on_suspend as *const () as usize;
        libc::sigemptyset(&mut sus.sa_mask);
        sus.sa_flags = libc::SA_RESTART;
        if libc::sigaction(libc::SIGTSTP, &sus, std::ptr::null_mut()) != 0 {
            anyhow::bail!(
                "installing SIGTSTP handler: {}",
                std::io::Error::last_os_error()
            );
        }
    }
    Ok(())
}

/// What to launch and how patiently to shut it down.
pub struct WorkerSpec {
    /// Path to the (codesigned) limina-vmm binary.
    pub vmm_bin: PathBuf,
    /// Arguments forwarded to the worker. NEVER contains `--restore`: resume is decided
    /// per-spawn by [`take_pending_resume`] inside [`spawn_worker`], precisely so a reboot
    /// relaunch (which reuses these args) can't re-apply a consumed snapshot.
    pub args: Vec<String>,
    /// How long to wait for an orderly guest power-off before reporting that the guest is
    /// still running. Not a kill deadline — see [`monitor`].
    pub shutdown_grace: Duration,
    /// Armed suspend snapshot path (mirrors the worker's `--snapshot-file`). Consulted at
    /// every spawn: a snapshot present here IS a pending resume. `None` = suspend not armed.
    pub snapshot_file: Option<PathBuf>,
    /// Managed-VM `state.toml` whose `[suspended]` record is cleared when a pending resume
    /// is consumed (the record is UI status; the snapshot file is the source of truth).
    pub suspend_state_file: Option<PathBuf>,
    /// Give a cold-booted guest EL2 (`--nested-virt`). Like `--restore`, decided per spawn and
    /// never carried in [`Self::args`]: a resume follows what the snapshot was saved with
    /// ([`nested_virt_for_spawn`]).
    pub nested_virt: bool,
    /// Offer a cold-booted guest the Metal-level GPU transport (`--gpu-metal`). Decided per spawn
    /// like [`Self::nested_virt`] ([`gpu_metal_for_spawn`]).
    pub gpu_metal: bool,
    /// Offer the guest hardware video encoding (`--video-encode`). Decided per spawn
    /// ([`video_encode_for_spawn`]).
    pub video_encode: bool,
    /// Offer free page reporting whatever the guest has taught (`--balloon-free-page-reporting`).
    /// Otherwise a cold boot follows what was learned and a resume its record
    /// (`crate::page_reporting`).
    pub page_reporting: bool,
    /// The machine a cold-booted guest is described with (`--acpi` for ACPI). Decided per spawn
    /// like [`Self::nested_virt`] ([`machine_for_spawn`]).
    pub machine: Machine,
    /// The guest's memory, whose layout is decided per spawn like [`Self::nested_virt`]: a
    /// resume takes the one it was suspended with (`crate::elastic_mem`).
    pub mem: crate::elastic_mem::MemSpec,
    /// Worker listeners reached over a link instead of a path (`limina_launch::connect`), as
    /// `(worker flag, connector)`. Every spawn arms a fresh link for each and passes its end as
    /// `<flag> <fd>`, so a relaunched worker is reachable through the same connector.
    pub links: Vec<(&'static str, Connector)>,
}

/// Borrowed view of the suspend/auto-resume paths, for handing a spawn site both halves of
/// [`WorkerSpec`]'s resume state in one argument.
#[derive(Clone, Copy)]
pub struct ResumePaths<'a> {
    /// See [`WorkerSpec::snapshot_file`].
    pub snapshot_file: Option<&'a std::path::Path>,
    /// See [`WorkerSpec::suspend_state_file`].
    pub suspend_state_file: Option<&'a std::path::Path>,
}

/// What this supervisor knows of its run that a suspend records and a refused resume puts back.
#[derive(Default)]
struct Run {
    /// The disks, with whether each is read-only.
    disks: Vec<(PathBuf, bool)>,
    ipa_granule: crate::vmlib::schema::IpaGranule,
    /// The settings of a managed machine that its guest has to be given again.
    held: std::collections::BTreeMap<String, String>,
    /// What the worker last spawned was started with.
    spawned: Suspended,
    /// The snapshot `spawned` is recorded beside, for a managed machine.
    recorded: Option<PathBuf>,
    /// What the session it resumed had recorded.
    taken: Option<resume::Found>,
}

static RUN: std::sync::Mutex<Option<Run>> = std::sync::Mutex::new(None);

/// The run, for as long as the guard is held.
struct RunGuard(std::sync::MutexGuard<'static, Option<Run>>);

fn lock_run() -> RunGuard {
    let mut guard = RUN.lock().unwrap_or_else(|p| p.into_inner());
    guard.get_or_insert_default();
    RunGuard(guard)
}

impl std::ops::Deref for RunGuard {
    type Target = Run;
    fn deref(&self) -> &Run {
        self.0.as_ref().expect("made by lock_run")
    }
}

impl std::ops::DerefMut for RunGuard {
    fn deref_mut(&mut self) -> &mut Run {
        self.0.as_mut().expect("made by lock_run")
    }
}

/// Say what disks and which granule this run has, before its first worker.
pub fn set_run(disks: Vec<(PathBuf, bool)>, ipa_granule: crate::vmlib::schema::IpaGranule) {
    let mut run = lock_run();
    run.disks = disks;
    run.ipa_granule = ipa_granule;
}

/// Say which definition a managed run is of, as its start options leave it.
pub fn set_held(cfg: &crate::vmlib::schema::VmConfig) {
    lock_run().held = crate::vmlib::rules::held(cfg);
}

/// Make the snapshot a worker has just exited over the machine's session, with what that worker was
/// started with and its disks as it left them. After the worker has gone, so that nothing writes to
/// them any more. A flat run's snapshot already has its own name, and no record.
pub fn land_suspend(snapshot: &std::path::Path, managed: bool) {
    use crate::vmlib::state::SavedDisk;
    if managed {
        let run = lock_run();
        let shape = Suspended {
            disks: run
                .disks
                .iter()
                .map(|(path, ro)| SavedDisk::of(path, *ro))
                .collect::<std::io::Result<_>>()
                .inspect_err(|e| log::warn!("suspend: the disks are not recorded: {e}"))
                .ok(),
            ..run.spawned.clone()
        };
        if let Err(e) = resume::land(snapshot, &shape) {
            log::error!("recording the suspended session failed: {e}");
        }
    }
    log::info!("VM suspended; snapshot at {}", snapshot.display());
}

/// The machine this spawn describes. As with EL2 ([`nested_virt_for_spawn`]), a resume takes what
/// the snapshot was saved with: the guest's kernel chose ACPI or the device tree when it booted
/// and keeps that choice. A managed record that does not say predates the setting, when every
/// managed VM ran on a device tree; a flat run has no record and resumes with what it was
/// started with.
fn machine_for_spawn(configured: Machine, resumed: bool, record: Option<&Suspended>) -> Machine {
    match (resumed, record) {
        (false, _) => configured,
        (true, Some(rec)) => rec.machine.unwrap_or(Machine::DeviceTree),
        (true, None) => configured,
    }
}

/// Whether this spawn offers the Metal transport. As with EL2 ([`nested_virt_for_spawn`]), a
/// resume takes what the snapshot was saved with: the transport's contexts and arenas are part of
/// the saved virtio-gpu, and a device without the extension cannot take them, nor one with it
/// make them up. A record that does not say predates the setting, when no managed VM offered it.
fn gpu_metal_for_spawn(configured: bool, resumed: bool, record: Option<&Suspended>) -> bool {
    match (resumed, record) {
        (false, _) => configured,
        (true, Some(rec)) => rec.gpu_metal.unwrap_or(false),
        (true, None) => configured,
    }
}

/// What this spawn says of video encoding, as the worker's `--video-encode` takes it; `None` says
/// nothing. A guest keeps what it was told when it booted, so a resume neither offers it to one that
/// was not told, nor takes the offer back from one that was. Turning the setting off counts at once
/// all the same: the offer stands and nothing is encoded.
fn video_encode_for_spawn(
    configured: bool,
    resumed: bool,
    record: Option<&Suspended>,
) -> Option<&'static str> {
    let told = match (resumed, record) {
        (true, Some(rec)) => rec.video_encode.unwrap_or(false),
        _ => configured,
    };
    told.then_some(if configured { "on" } else { "refuse" })
}

/// What is known of the guest's having been told of an encoder as its worker is started: a resumed one
/// was. Whether a booting one will be is the worker's to find out and say ([`note_video_offered`]).
fn video_encode_known(asked: Option<&'static str>, resumed: bool) -> Option<bool> {
    asked.filter(|_| resumed).map(|_| true)
}

/// The worker's guest is being told of an encoder. The record says so from here on, on disk too: it is
/// what a session is resumed by if this process is gone when it is saved.
fn note_video_offered() {
    let mut run = lock_run();
    if run.spawned.video_encode == Some(true) {
        return;
    }
    run.spawned.video_encode = Some(true);
    if let Some(snap) = &run.recorded
        && let Err(e) = resume::begin(snap, &run.spawned)
    {
        log::warn!("that the guest was told of a video encoder is not recorded: {e}");
    }
}

/// Whether this spawn gives the guest EL2. A cold boot takes what the VM is configured with. A
/// resume takes what the snapshot was saved with, because the guest's hypervisor state lives in
/// EL2 registers a VM without EL2 does not have, and a guest that booted without EL2 cannot be
/// handed it mid-run (the worker refuses either mismatch and keeps the snapshot). A managed
/// record that does not say predates the setting, when no managed VM ran nested; a flat run has
/// no record and resumes with what it was started with.
fn nested_virt_for_spawn(configured: bool, resumed: bool, record: Option<&Suspended>) -> bool {
    match (resumed, record) {
        (false, _) => configured,
        (true, Some(rec)) => rec.nested_virt.unwrap_or(false),
        (true, None) => configured,
    }
}

/// M9.4 auto-resume: the armed snapshot path IS the resume-pending record. If `snapshot`
/// exists, the VM was suspended and this boot MUST restore from it (cold-booting would leave a
/// stale snapshot behind that a later start would apply over an advanced disk); if it doesn't,
/// the boot MUST be cold (there is nothing valid to restore). There is deliberately **no other
/// way** to request a restore — no `--restore` flag on `limina` — because every mismatch
/// between "a suspend exists" and "we are restoring" destroys data in one direction or the
/// other.
///
/// Called at EVERY worker spawn — first boot and reboot relaunch alike — and CONSUMES the
/// snapshot when found: rename to `.consumed` + clear the `[suspended]` record, so the next
/// spawn in the same session (a guest reboot) finds nothing and cold-boots. This
/// one-shot-by-construction shape replaced a `--restore` argv flag after that argv rode a
/// reboot relaunch and re-applied the stale snapshot over the advanced disk (btrfs "parent
/// transid verify failed" — destroyed a dogfood guest's filesystem).
///
/// Returns the path the worker must restore from (normally the `.consumed` name; the
/// canonical name only if the rename failed and we degrade to restoring in place). An error is a
/// session whose record is gone (`vmlib::resume`): it is left as it is, and nothing is started.
pub fn take_pending_resume(
    snapshot: &std::path::Path,
    state_file: Option<&std::path::Path>,
) -> Result<Option<PathBuf>> {
    if state_file.is_some() {
        resume::adopt(snapshot);
    }
    lock_run().taken = None;
    if !snapshot.exists() {
        // An older limina's record of a session that is no longer there.
        if let Some(state) = state_file
            && let Err(e) = crate::vmlib::state::set_suspended(state, None)
        {
            log::warn!("clearing a stale suspended record failed: {e}");
        }
        return Ok(None);
    }
    if let Some(state) = state_file {
        let found = resume::find(snapshot, state);
        if let resume::Found::Missing(why) = &found {
            anyhow::bail!("{}", resume::refusal(why));
        }
        lock_run().taken = Some(found);
        if let Err(e) = crate::vmlib::state::set_suspended(state, None) {
            log::warn!("clearing the suspended state failed: {e}; continuing");
        }
    }
    log::info!("resume pending: restoring from {}", snapshot.display());
    // SINGLE-USE enforcement (M9.4-1b): rename the snapshot out of its canonical name before
    // the worker reads it. A snapshot is only valid against the disk EXACTLY as the suspend
    // left it — the resumed guest immediately advances the disk, and a second restore of the
    // same snapshot writes stale fs metadata over it. After the rename, nothing — a stale
    // state.toml copy, a reboot relaunch, a re-run — can find the consumed snapshot at its
    // canonical path. The next suspend writes the canonical name fresh.
    let consumed = snapshot.with_extension("bin.consumed");
    Ok(match std::fs::rename(snapshot, &consumed) {
        Ok(()) => Some(consumed),
        Err(e) => {
            // Degrade: restore from the canonical path (worse invalidation, still a cleared
            // state record) rather than failing the resume.
            log::warn!("marking the snapshot consumed failed: {e}; restoring in place");
            Some(snapshot.to_path_buf())
        }
    })
}

/// Create a socketpair of the given type; set CLOEXEC on the supervisor end (fd.0) so the
/// worker doesn't inherit it. Returns `(supervisor_end, worker_end)` as **owned** fds, so
/// every path that drops them (notably an error return before the spawn completes) closes
/// them instead of leaking.
pub fn socketpair(sock_type: libc::c_int) -> Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0 as libc::c_int; 2];
    if unsafe { libc::socketpair(libc::AF_UNIX, sock_type, 0, fds.as_mut_ptr()) } != 0 {
        anyhow::bail!("socketpair: {}", std::io::Error::last_os_error());
    }
    // SAFETY: on success the kernel handed us two fresh, open fds; we take sole ownership.
    let (sup_fd, worker_fd) =
        unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    unsafe {
        let f = libc::fcntl(sup_fd.as_raw_fd(), libc::F_GETFD);
        libc::fcntl(sup_fd.as_raw_fd(), libc::F_SETFD, f | libc::FD_CLOEXEC);
        // Writing to a socket whose peer (the worker) has exited must fail with an error,
        // not raise SIGPIPE and kill the supervisor (macOS has no MSG_NOSIGNAL).
        let on: libc::c_int = 1;
        libc::setsockopt(
            sup_fd.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_NOSIGPIPE,
            &on as *const _ as *const libc::c_void,
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
    }
    Ok((sup_fd, worker_fd))
}

/// The vCPU scheduling policy the worker runs under unless the environment says otherwise.
///
/// Mechanism is libkrun's (`macos/vcpu_sched.rs`); which policy to run is ours. `rt+dyn` puts a
/// vCPU thread into a real-time band only while that thread is mostly idle — the state where a
/// punctual timer wake is what a guest needs, and the state where the reservation costs the host
/// nothing. Without it an idle guest's frame clock slips a whole refresh at a time
/// (docs/design/vcpu-scheduling-band.md).
///
/// `#1` limits it to vCPU 0, and that suffix is doing safety work, not tuning. The band is a
/// reservation: enough banded threads promise the machine away, and on 2026-09-21 that panicked
/// a host — `watchdog timeout: no checkins from watchdogd in 94 seconds`, four vCPU threads at
/// priority 97, only the efficiency cluster online. A single banded vCPU cannot own a multicore
/// host whatever the guest does, and it is also the only configuration measured clean under a
/// saturated guest (`spikes/macos-timer-wakeup/`, `rt#1`: 59.9 FPS saturated, 52.1 idle against
/// 43.6 unbanded). Banding every vCPU buys the last ~6 FPS of idle smoothness and is what makes
/// the failure reachable, so it is not the default. libkrun caps the count independently; this
/// keeps the default well under that cap rather than relying on it.
const DEFAULT_VCPU_SCHED: &str = "rt+dyn#1";

/// What to set `LIMINA_VCPU_SCHED` to for the worker, given what the environment already carries.
///
/// Anything explicit wins, including an empty value — that is how a run turns the band off — and
/// the older `LIMINA_VCPU_RT` spelling counts as explicit too, or setting it would silently gain a
/// dynamic policy it never asked for.
fn worker_vcpu_sched(sched: Option<&OsStr>, legacy_rt: Option<&OsStr>) -> Option<&'static str> {
    if sched.is_some() || legacy_rt.is_some() {
        None
    } else {
        Some(DEFAULT_VCPU_SCHED)
    }
}

/// The latency-QoS tier every vCPU thread runs in unless the environment says otherwise.
///
/// A parked vCPU's timer wakes late by a share of how long it slept, and tier 0 shrinks that share
/// from about a third to a fifth (libkrun's `set_latency_qos`). That took a stock 8-vCPU guest from
/// ~43 fps to ~58 where the band, on vCPU 0 only, did nothing, at no measurable idle power
/// (`spikes/guest-vcpu-qos/`). It reserves nothing, so unlike the band it is safe on every vCPU;
/// the two stack, the band overriding the tier on vCPU 0 while armed.
const DEFAULT_VCPU_LATENCY_QOS: &str = "0";

/// What to set `LIMINA_VCPU_LATENCY_QOS` to for the worker: the default unless the environment
/// names a value, an empty one included — that is how a run turns the tier off.
fn worker_vcpu_latency_qos(tier: Option<&OsStr>) -> Option<&'static str> {
    tier.is_none().then_some(DEFAULT_VCPU_LATENCY_QOS)
}

/// The running worker, however it was started: through launchd (the default, outside the app's
/// process tree so Game Mode does not clamp it) or posix_spawned as our own child.
pub enum WorkerHandle {
    Launched(limina_launch::Launched),
    Spawned(std::process::Child),
}

impl WorkerHandle {
    /// The worker's pid, the leader of its own process group.
    pub fn id(&self) -> u32 {
        match self {
            WorkerHandle::Launched(l) => l.id(),
            WorkerHandle::Spawned(c) => c.id(),
        }
    }

    pub fn try_wait(&mut self) -> std::io::Result<Option<ExitStatus>> {
        match self {
            WorkerHandle::Launched(l) => l.try_wait(),
            WorkerHandle::Spawned(c) => c.try_wait(),
        }
    }

    pub fn wait(&mut self) -> std::io::Result<ExitStatus> {
        match self {
            WorkerHandle::Launched(l) => l.wait(),
            WorkerHandle::Spawned(c) => c.wait(),
        }
    }

    pub fn kill(&mut self) -> std::io::Result<()> {
        match self {
            WorkerHandle::Launched(l) => l.kill(),
            WorkerHandle::Spawned(c) => c.kill(),
        }
    }
}

/// How long to wait for launchd's launcher to report the worker. The first exec of a freshly
/// built or installed binary can spend a minute and more in the system's scan before `main`.
const LAUNCH_START_TIMEOUT: Duration = Duration::from_secs(240);

/// Should this spawn go through launchd? `LIMINA_WORKER_LAUNCH=spawn` keeps the worker our own
/// child; anything else (or nothing) takes the launchd path.
fn launch_through_launchd(setting: Option<&OsStr>) -> bool {
    setting != Some(OsStr::new("spawn"))
}

/// A spawned worker, plus the host ends of the channels this function created for it.
pub struct Spawned {
    pub child: WorkerHandle,
    /// Host end of the guest's `com.redhat.spice.0` port — hand it to
    /// [`crate::control::ControlPlane::attach_vdagent`] to get a clipboard.
    pub spice_host: OwnedFd,
    /// Host end of the guest's `org.qemu.guest_agent.0` port — hand it to
    /// [`crate::control::ControlPlane::attach_qga`] to reach a stock guest's
    /// `qemu-guest-agent`.
    pub qga_host: OwnedFd,
}

/// Point the worker's SSH forward (`--net-forward`) at `port`: a forward moved while the VM ran
/// stays moved for the worker that replaces it on a reboot, reset or resume.
fn forward_on(args: &mut [OsString], port: u16) {
    if let Some(i) = args.iter().position(|a| a == "--net-forward")
        && let Some(value) = args.get_mut(i + 1)
    {
        *value = format!("127.0.0.1:{port}:22").into();
    }
}

/// Spawn the worker in its own process group. `inherit_fds` are extra file descriptors
/// the child should keep open across exec (the windowed control channel) — Rust sets
/// `O_CLOEXEC` on fds it doesn't know about, so we clear it via `pre_exec`.
///
/// The two stock-agent ports (SPICE's `com.redhat.spice.0`, QEMU's
/// `org.qemu.guest_agent.0`) and the debug port (`org.limina.debug.0`) are created **here**,
/// for every spawn, rather than at each call site. Two reasons: the guest's device topology must not depend on how the VM was
/// started (a headless run and a windowed run that differ in device count would restore
/// each other's snapshots wrong), and "one port per spawn" is what makes the broker's
/// announce-once-per-open rule fall out for free on reboot and resume.
pub fn spawn_worker(spec: &WorkerSpec, inherit_fds: &[i32]) -> Result<Spawned> {
    // A fresh worker satisfies any reset still pending: one asked as the last worker exited on
    // its own must not kill this one.
    RESET.store(false, Ordering::SeqCst);
    install_signal_handlers()?;
    install_panic_kill_hook();
    let mut args: Vec<OsString> = spec.args.iter().map(OsString::from).collect();
    if let Some(port) = crate::runtime_ctl::forward_port_for_spawn() {
        forward_on(&mut args, port);
    }
    // What the worker's environment adds to ours; applied the same way on either path.
    let mut env: Vec<(OsString, OsString)> = Vec::new();

    if let Some(sched) = worker_vcpu_sched(
        std::env::var_os("LIMINA_VCPU_SCHED").as_deref(),
        std::env::var_os("LIMINA_VCPU_RT").as_deref(),
    ) {
        env.push(("LIMINA_VCPU_SCHED".into(), sched.into()));
    }
    if let Some(tier) =
        worker_vcpu_latency_qos(std::env::var_os("LIMINA_VCPU_LATENCY_QOS").as_deref())
    {
        env.push(("LIMINA_VCPU_LATENCY_QOS".into(), tier.into()));
    }
    // A filter changed at runtime outlives the worker it was set on: a reboot or a resume must
    // not quietly put the log back to what the supervisor started with.
    if let Some(filter) = crate::debug_ctl::worker_rust_log() {
        env.push(("RUST_LOG".into(), filter.into()));
    }
    // Likewise the memory trace: a lever flipped at runtime holds across a reboot or a resume.
    env.push((
        "LIMINA_MEMORY_TRACE".into(),
        crate::debug_ctl::worker_memory_trace().into(),
    ));
    // Malloc stack logging is read at exec, so it can only ever reach a worker spawned after the
    // lever was set — this one, when it is on.
    if let Some((k, v)) = crate::debug_ctl::worker_malloc_stacks() {
        log::warn!(
            "memory: this worker records every allocation's stack ({k}={v}); read them with \
             `malloc_history <worker pid> -allByCount`"
        );
        env.push((k.into(), v.into()));
    }

    let (spice_host, spice_worker) = socketpair(libc::SOCK_STREAM)?;
    args.push("--spice-fd".into());
    args.push(spice_worker.as_raw_fd().to_string().into());
    let (qga_host, qga_worker) = socketpair(libc::SOCK_STREAM)?;
    args.push("--qga-fd".into());
    args.push(qga_worker.as_raw_fd().to_string().into());
    let (state_host, state_worker) = socketpair(libc::SOCK_STREAM)?;
    args.push("--state-fd".into());
    args.push(state_worker.as_raw_fd().to_string().into());
    // The debug port (`org.limina.debug.0`). Unlike the two agent ports, nobody but this
    // function needs its host end: the responder is started right here, so no spawn path can
    // forget it (`crate::debug_port`).
    let (debug_host, debug_worker) = socketpair(libc::SOCK_STREAM)?;
    args.push("--debug-port-fd".into());
    args.push(debug_worker.as_raw_fd().to_string().into());
    // The guest's serial line, unless the command line wired it itself (`--console`,
    // `--console-pty`): held here across every worker, logged per boot, and watched by
    // `limina console` (`crate::serial_console`).
    let serial = if args
        .iter()
        .any(|a| a.to_str().is_some_and(|a| a.starts_with("--console")))
    {
        None
    } else {
        let (host, worker) = socketpair(libc::SOCK_STREAM)?;
        args.push("--serial-fd".into());
        args.push(worker.as_raw_fd().to_string().into());
        Some((host, worker))
    };
    let mut link_ends = Vec::with_capacity(spec.links.len());
    for (flag, connector) in &spec.links {
        let end = connector
            .arm()
            .with_context(|| format!("making the worker's {flag} link"))?;
        args.push((*flag).into());
        args.push(end.as_raw_fd().to_string().into());
        link_ends.push(end);
    }
    // Auto-resume (M9.4): decided HERE, per spawn, never via spec.args — see
    // `take_pending_resume` for why (a reboot relaunch must cold-boot, not re-restore).
    let mut resumed = false;
    if let Some(snap) = &spec.snapshot_file
        && let Some(pending) = take_pending_resume(snap, spec.suspend_state_file.as_deref())?
    {
        args.push("--restore".into());
        args.push(pending.into_os_string());
        resumed = true;
        // A resume in place (the parked window) is the start a malloc-stacks lever armed; this
        // worker takes it, so a later start does not.
        if crate::debug_ctl::worker_malloc_stacks().is_some() {
            crate::debug_ctl::disarm_next_start();
        }
    }
    if BOOT_MENU.swap(false, Ordering::SeqCst) {
        if resumed {
            log::info!("no boot menu: this start resumes a suspended guest, so no firmware runs");
        } else {
            args.push("--boot-menu".into());
        }
    }
    let record = lock_run().taken.as_ref().and_then(|f| f.record().cloned());
    let nested_virt = nested_virt_for_spawn(spec.nested_virt, resumed, record.as_ref());
    if nested_virt != spec.nested_virt {
        log::info!(
            "resuming with nested virtualization {}, as the guest was suspended",
            if nested_virt { "on" } else { "off" }
        );
    }
    if nested_virt {
        args.push("--nested-virt".into());
    }
    let machine = machine_for_spawn(spec.machine, resumed, record.as_ref());
    if machine != spec.machine {
        log::info!(
            "resuming on the {} machine, as the guest was suspended",
            machine.label()
        );
    }
    if machine == Machine::Acpi {
        args.push("--acpi".into());
    }
    let gpu_metal = gpu_metal_for_spawn(spec.gpu_metal, resumed, record.as_ref());
    if gpu_metal != spec.gpu_metal {
        log::info!(
            "resuming with the Metal GPU transport {}, as the guest was suspended",
            if gpu_metal { "on" } else { "off" }
        );
    }
    if gpu_metal {
        args.push("--gpu-metal".into());
    }
    let video_encode = video_encode_for_spawn(spec.video_encode, resumed, record.as_ref());
    if let Some(how) = video_encode {
        args.extend(["--video-encode".into(), how.into()]);
    }
    let page_reporting = crate::page_reporting::for_spawn(
        spec.page_reporting,
        crate::page_reporting::learned(spec.suspend_state_file.as_deref()),
        resumed,
        record.as_ref(),
    );
    if page_reporting {
        args.push("--balloon-free-page-reporting".into());
    }
    crate::page_reporting::note_spawn(spec.suspend_state_file.as_deref());
    let mem_layout = spec
        .mem
        .layout(resumed.then(|| record.as_ref().and_then(|r| r.mem_layout)));
    args.extend(
        spec.mem
            .worker_args(mem_layout, resumed)
            .into_iter()
            .map(Into::into),
    );
    crate::elastic_mem::note_spawn(&spec.mem, mem_layout, resumed);
    {
        let mut run = lock_run();
        run.spawned = Suspended {
            ipa_granule: Some(run.ipa_granule),
            nested_virt: Some(nested_virt),
            gpu_metal: Some(gpu_metal),
            video_encode: video_encode_known(video_encode, resumed),
            machine: Some(machine),
            mem_layout: Some(mem_layout),
            page_reporting: Some(page_reporting),
            held: Some(run.held.clone()),
            ..Default::default()
        };
        let managed = spec.suspend_state_file.is_some();
        run.recorded = spec.snapshot_file.clone().filter(|_| managed);
        if let Some(snap) = &run.recorded
            && let Err(e) = resume::begin(snap, &run.spawned)
        {
            log::warn!("what this start gives the guest is not recorded: {e}");
        }
    }

    // When running from an assembled limina.app, hand the worker the bundle-relative venus
    // env (KK ICD + zink-on-KK Mesa selectors). In a dev/cargo run no bundle is present, so
    // this is a no-op and the inherited env (boot-seated-kk.sh) stands.
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
        && let Some(envs) = crate::venus_env::bundle_venus_env(dir, |p| p.exists())
    {
        log::info!(
            "limina.app: using bundled venus stack ({} vars)",
            envs.len()
        );
        for (k, v) in envs {
            env.push((k.into(), v.into()));
        }
    }
    // KosmicKrisp's allocator-pool snapshot. The driver writes its current state to this path
    // every few encoder closes, truncating each time, so a worker that dies leaves the pool's
    // shape behind — the stderr report can be thousands of closes stale when a rare fault lands.
    // Policy lives here rather than in the driver: managed VMs get it in their own logs dir, and
    // an explicit LIMINA_KK_POOL_SNAPSHOT always wins.
    if std::env::var_os("LIMINA_KK_POOL_SNAPSHOT").is_none() {
        let logs = spec
            .suspend_state_file
            .as_deref()
            .and_then(|st| st.parent())
            .map(|bundle| bundle.join("logs"))
            .filter(|logs| logs.is_dir());
        if let Some(logs) = logs {
            env.push((
                "LIMINA_KK_POOL_SNAPSHOT".into(),
                logs.join("kk-pool.txt").into_os_string(),
            ));
        }
    }

    let mut fds = inherit_fds.to_vec();
    fds.push(spice_worker.as_raw_fd());
    fds.push(qga_worker.as_raw_fd());
    fds.push(state_worker.as_raw_fd());
    fds.push(debug_worker.as_raw_fd());
    if let Some((_, worker)) = &serial {
        fds.push(worker.as_raw_fd());
    }
    fds.extend(link_ends.iter().map(|end| end.as_raw_fd()));

    // For when no worker ran: the session this start took is untouched, so put it back.
    let keep_session = || {
        if resumed && let Some(snap) = &spec.snapshot_file {
            keep_refused_snapshot(snap, spec.suspend_state_file.as_deref());
        }
    };
    let mut launched = None;
    if launch_through_launchd(std::env::var_os("LIMINA_WORKER_LAUNCH").as_deref()) {
        match launch_worker(spec, &args, &env, &fds) {
            Ok(l) => launched = Some(l),
            Err(limina_launch::LaunchError::Unavailable(e)) => log::warn!(
                "could not start the worker through launchd ({e}); spawning it as our child, \
                 where macOS Game Mode will clamp it with this app"
            ),
            Err(limina_launch::LaunchError::NotStarted(e)) => {
                keep_session();
                return Err(e)
                    .with_context(|| format!("starting the VM worker {:?}", spec.vmm_bin));
            }
            // No word from the launcher: a worker may exist, and may be running the guest, so its
            // session is not put back.
            Err(e @ limina_launch::LaunchError::Failed(_)) => {
                return Err(anyhow::anyhow!(e)).context("starting the VM worker");
            }
        }
    }
    let child = match launched {
        Some(l) => {
            log::info!(
                "VM worker started through launchd (pid {}, job {}); Ctrl-C to power off",
                l.id(),
                l.label()
            );
            WorkerHandle::Launched(l)
        }
        None => {
            let mut cmd = Command::new(&spec.vmm_bin);
            cmd.args(&args).envs(env).process_group(0);
            // SAFETY: only async-signal-safe fcntl calls between fork and exec.
            unsafe {
                cmd.pre_exec(move || {
                    for &fd in &fds {
                        let flags = libc::fcntl(fd, libc::F_GETFD);
                        if flags < 0
                            || libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0
                        {
                            return Err(std::io::Error::last_os_error());
                        }
                    }
                    Ok(())
                });
            }
            let child = match cmd.spawn() {
                Ok(child) => child,
                Err(e) => {
                    keep_session();
                    return Err(e).with_context(|| format!("spawning worker {:?}", spec.vmm_bin));
                }
            };
            log::info!(
                "VM worker started (pid {}); Ctrl-C to power off",
                child.id()
            );
            WorkerHandle::Spawned(child)
        }
    };
    // The worker holds its own copy now; dropping ours means the broker's reader sees EOF
    // when the worker exits, which is how a reboot relaunch unblocks the old reader thread.
    drop(spice_worker);
    drop(qga_worker);
    drop(state_worker);
    drop(debug_worker);
    drop(link_ends);
    if let Some((host, worker)) = serial {
        drop(worker);
        let log = spec
            .suspend_state_file
            .as_deref()
            .and_then(|st| st.parent())
            .map(|bundle| bundle.join("logs"))
            .filter(|logs| logs.is_dir())
            .map(|logs| logs.join("console.log"));
        if let Some(path) = &log {
            crate::vmlib::logrot::rotate(path, crate::vmlib::logrot::GENERATIONS);
        }
        crate::serial_console::serve(host, log);
    }
    WORKER_PID.store(child.id() as i32, Ordering::Release);
    // What the last worker was waiting for went with it.
    crate::runtime_ctl::set_disk_full(None);
    follow_state(state_host);
    crate::debug_port::serve(
        debug_host,
        crate::debug_port::Identity::for_launch(crate::debug_port::Launch::new(
            resumed,
            child.id(),
        )),
    );
    Ok(Spawned {
        child,
        spice_host,
        qga_host,
    })
}

/// Start the worker through launchd with what a posix_spawn would have given it: our environment
/// with `overrides` applied, our cwd, our stdio, and `fds` at their own numbers.
fn launch_worker(
    spec: &WorkerSpec,
    args: &[OsString],
    overrides: &[(OsString, OsString)],
    fds: &[i32],
) -> std::result::Result<limina_launch::Launched, limina_launch::LaunchError> {
    let mut env: Vec<(OsString, OsString)> = std::env::vars_os()
        .filter(|(k, _)| !overrides.iter().any(|(o, _)| o == k))
        .collect();
    env.extend(overrides.iter().cloned());
    // A closed stdio slot stays closed in the worker, as it would across posix_spawn.
    // SAFETY: F_GETFD only reads the descriptor's flags.
    let open = |fd: i32| unsafe { libc::fcntl(fd, libc::F_GETFD) } >= 0;
    let pass = (0..=2)
        .filter(|&fd| open(fd))
        .chain(fds.iter().copied())
        .map(|fd| (fd, fd))
        .collect();
    limina_launch::launch(limina_launch::LaunchSpec {
        program: &spec.vmm_bin,
        args: args.to_vec(),
        env,
        cwd: std::env::current_dir().unwrap_or_else(|_| "/".into()),
        fds: pass,
        // One directory for every run: each plist is uniquely named and gone once loaded.
        plist_dir: &std::env::temp_dir().join("limina-launch"),
        start_timeout: LAUNCH_START_TIMEOUT,
    })
}

/// The live worker's pid — the leader of its own process group — for the panic hook. Zero
/// when no worker is running; cleared by [`monitor`] the moment the child is reaped, so a
/// recycled pid can never be mistaken for ours.
static WORKER_PID: AtomicI32 = AtomicI32::new(0);
static PANIC_HOOK_INSTALLED: AtomicBool = AtomicBool::new(false);

/// Make a supervisor panic take the VM down with it. The worker runs in its own process group
/// (so it survives a supervisor *relaunch*), which means a supervisor that merely panics
/// leaves a headless, orphaned guest running. The pointer stack asserts its invariants with
/// `assert!` on purpose — a crash is the loud, early signal wanted there — so a crash has to
/// mean the whole VM, not a ghost. Runs the default hook first (message + backtrace, and — since
/// `main` installs [`crate::panic_log`] before this one — the append to the panic log, which is
/// the only copy a Dock-launched app keeps), then SIGKILLs the worker's process group, then
/// aborts: a panicking non-main thread must not leave the window limping on without the
/// invariant that just failed.
fn install_panic_kill_hook() {
    if PANIC_HOOK_INSTALLED.swap(true, Ordering::AcqRel) {
        return;
    }
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        default(info);
        let pid = WORKER_PID.swap(0, Ordering::AcqRel);
        if pid > 0 {
            // SAFETY: plain signal send to the process group we spawned and still own.
            unsafe { libc::kill(-pid, libc::SIGKILL) };
            // Not `eprintln!`, which panics when the terminal is gone.
            use std::io::Write;
            let _ = writeln!(
                std::io::stderr(),
                "limina: supervisor panic — killed the VM worker (process group {pid})"
            );
        }
        std::process::abort();
    }));
}

/// How long the guest gets to answer the GPIO power button before the stock guest agent is
/// asked instead. Sized against the default 20 s grace: agent 0–5 s, button 5–10 s, guest agent
/// from 10 s.
pub const BUTTON_GRACE: Duration = Duration::from_secs(5);

/// How much longer the guest gets once its stock agent has **accepted** a `guest-shutdown`.
///
/// The operator's grace is about a guest that will not answer; a guest that just took a real
/// shutdown request is answering, and SIGKILLing it mid-`systemd-shutdown` is how filesystems
/// get hurt. Measured on a seated F44 desktop, 2026-08-26: `shutdown -P +0` needs ~28 s from
/// request to the VM being gone (session teardown, unmounts, btrfs commit).
pub const QGA_GRACE: Duration = Duration::from_secs(45);

/// Is it time for the guest-agent rung? `elapsed` is measured from the shutdown request, and
/// `grace` is when the supervisor gives up *reporting* progress (it no longer kills).
///
/// Pure so the ordering is testable: the rung comes **after** the power button has had
/// [`BUTTON_GRACE`], and only when at least [`crate::control::AGENT_GRACE`] of the grace is
/// left — a rung asked in the last moment of a deliberately tight grace (the test harness uses
/// 3 s) is theatre.
fn qga_rung_due(elapsed: Duration, grace: Duration) -> bool {
    let due = crate::control::AGENT_GRACE + BUTTON_GRACE;
    elapsed >= due && due + crate::control::AGENT_GRACE <= grace
}

/// Monitor an already-spawned worker until it exits, honoring the stop signal and grace
/// period. Returns the process exit code (or `128 + signal`).
///
/// Shutdown ladder on SIGINT/SIGTERM, every rung a *request*: ask the guest **agent** over the
/// control plane (orderly, the guest runs its own shutdown path) → after
/// [`crate::control::AGENT_GRACE`] fall back to SIGTERM → worker → shutdown eventfd → GPIO power
/// button → after [`BUTTON_GRACE`] ask the stock `qemu-guest-agent` ([`QGA_GRACE`] more if it
/// takes it) → and then **wait**, saying once that the guest is still running.
///
/// Nothing here SIGKILLs a guest that simply refuses to power off. The kill is reserved for an
/// explicit force ([`force_stop_requested`]): a second stop signal, `limina stop --force`, or
/// Force Stop in the window's menu. A stop that killed on a timer would cost the user unsaved
/// work they never agreed to risk.
pub fn monitor(
    mut child: WorkerHandle,
    grace: Duration,
    control: Option<&crate::control::ControlPlane>,
) -> Result<i32> {
    let pid = child.id() as libc::pid_t;
    // The vCPU policy's host-side load signal is this process's CPU time; it can only start
    // reading once the worker exists.
    if let Some(c) = control {
        c.watch_worker(pid);
        c.hold_vcpus(false);
    }
    let mut shutdown_at: Option<Instant> = None;
    let mut sigterm_sent = false;
    let mut qga_asked = false;
    let mut overrun_warned = false;
    // Extra time granted because the stock guest agent accepted a power-off.
    let mut agent_extra = Duration::ZERO;
    let mut suspend_at: Option<Instant> = None;
    loop {
        if let Some(status) = child.try_wait().context("polling worker")? {
            return Ok(report_exit(status));
        }

        // A hard reset (`limina reset`): kill the worker and report a guest reboot, which every
        // caller's relaunch loop turns into a cold boot of a fresh worker. `request_reset` refuses
        // during a stop or a suspend, but either can land between its check and here; then the
        // reset is dropped — a suspend bracket would otherwise SIGTSTP a fresh worker still in
        // firmware, and a stop must end the VM, not relaunch it.
        if RESET.swap(false, Ordering::SeqCst) {
            if stop_requested()
                || shutdown_at.is_some()
                || SUSPEND.load(Ordering::SeqCst)
                || suspend_at.is_some()
            {
                log::warn!("reset dropped: a stop or suspend of this VM is already under way");
                RESET_SKIPPED.store(true, Ordering::SeqCst);
            } else {
                log::warn!(
                    "reset requested → killing the worker (pid {pid}) to cold-boot a fresh one"
                );
                let _ = child.kill();
                let status = child
                    .wait()
                    .context("waiting on the worker after the reset kill")?;
                let code = report_exit(status);
                // A stop that arrived during the kill ends the VM with the kill's own status.
                if stop_requested() {
                    return Ok(code);
                }
                RESET_KILL_CODE.store(code, Ordering::SeqCst);
                RESET_RELAUNCH.store(true, Ordering::SeqCst);
                return Ok(WORKER_EXIT_REBOOT);
            }
        }

        // M9.2 suspend bracket: relay a `limina suspend` (SIGTSTP to us) to the worker, which
        // pulses the guest suspend button, waits for the guest to s2idle-quiesce, snapshots it, and
        // exits 126 (caught by `try_wait` above → we return 126, the caller persists `[suspended]`).
        // If the guest can't quiesce (e.g. a virtiofs mount refuses s2idle) the worker wakes it,
        // says so and keeps running — never exiting 126 — and we clear the request so a later
        // suspend can retry.
        if SUSPEND.load(Ordering::SeqCst)
            && suspend_at.is_none()
            && crate::runtime_ctl::disk_full().is_some()
        {
            log::warn!("suspend dropped: the guest is paused until the Mac has room for its disk");
            clear_suspend_request();
        }
        if SUSPEND.load(Ordering::SeqCst) && suspend_at.is_none() && shutdown_at.is_none() {
            // Undo any dynamic vCPU offlining FIRST, so the snapshot about to be taken holds a
            // fully-online machine (task #41 — the guest-visible online set is not in the
            // snapshot format, so a snapshot taken while a vCPU is offline restores it as online
            // and the two sides' bookkeeping disagrees). Bounded and advisory: an unconfirmed
            // restore still gets its snapshot.
            // And hold them there until the bracket is over: a shrink answered while the worker
            // saves would be in the snapshot.
            if let Some(c) = control {
                c.hold_vcpus(true);
                c.restore_all_vcpus(VCPU_RESTORE_BEFORE_SNAPSHOT);
            }
            *bracket() = Bracket::Deciding;
            log::info!("suspend requested → running the suspend bracket (SIGTSTP → worker)");
            unsafe {
                libc::kill(pid, libc::SIGTSTP);
            }
            suspend_at = Some(Instant::now());
        }
        if let Some(t) = suspend_at
            && let Some(why) = suspend_given_up(*bracket(), t.elapsed(), suspend_bracket_timeout())
        {
            log::warn!("not suspended: {why}; the VM keeps running");
            clear_suspend_request();
            suspend_at = None;
            if let Some(c) = control {
                c.hold_vcpus(false);
            }
        }

        if STOP.load(Ordering::SeqCst) && shutdown_at.is_none() {
            let orderly = control
                .map(|c| c.request_shutdown(crate::control::AGENT_GRACE))
                .unwrap_or(false);
            if orderly {
                log::info!("shutdown requested → asking the guest agent to power off");
            } else {
                log::info!("shutdown requested → asking guest to power off");
                unsafe {
                    libc::kill(pid, libc::SIGTERM);
                }
                sigterm_sent = true;
            }
            shutdown_at = Some(Instant::now());
        }

        if let Some(t) = shutdown_at {
            if !sigterm_sent && t.elapsed() >= crate::control::AGENT_GRACE {
                log::warn!(
                    "agent did not power the guest off within {:?}; falling back to the power button",
                    crate::control::AGENT_GRACE
                );
                unsafe {
                    libc::kill(pid, libc::SIGTERM);
                }
                sigterm_sent = true;
            }
            // The last rung we have: a guest that ignored the power button may
            // still take `guest-shutdown` from its own stock agent, which runs `shutdown -P` as
            // root and so is not subject to the logind inhibitors a seated desktop holds. Only
            // when an agent has already answered — probing here would eat the remaining grace
            // on a guest that has none.
            if !qga_asked && sigterm_sent && qga_rung_due(t.elapsed(), grace) {
                qga_asked = true;
                if control.map(|c| c.request_qga_shutdown()).unwrap_or(false) {
                    // It accepted, so it is shutting down — hold the "still running" report
                    // until it has had time to finish.
                    agent_extra = QGA_GRACE;
                    log::warn!(
                        "the power button did not take within {:?}; asked the stock guest agent \
                         to power off instead (giving it {:?} more)",
                        BUTTON_GRACE,
                        QGA_GRACE
                    );
                }
            }

            // A guest that will not power off is NOT killed by an ordinary stop. Every rung
            // above is a request; if the guest ignores them all, the VM keeps running and says
            // so, and ending it stays an explicit human act (a second stop signal — double
            // Ctrl-C, `limina stop --force` — or Force Stop in the window's menu). Killing a
            // running guest because a timer expired is data loss the user never asked for.
            if !force_stop_requested() && t.elapsed() >= grace + agent_extra && !overrun_warned {
                overrun_warned = true;
                log::warn!(
                    "the guest has not powered off within {:?} and is still running. A stop \
                     never kills a VM on its own — stop again (double Ctrl-C, `limina stop \
                     --force`, or Force Stop in the menu) to SIGKILL it.",
                    grace + agent_extra
                );
            }

            if force_stop_requested() {
                log::warn!("{FORCED} (second signal); SIGKILL");
                let _ = child.kill();
                let status = child.wait().context("waiting on worker after SIGKILL")?;
                return Ok(report_exit(status));
            }
        }

        std::thread::sleep(Duration::from_millis(100));
    }
}

/// True once a SIGINT/SIGTERM has asked us to stop (observed by the window loop).
pub fn stop_requested() -> bool {
    STOP.load(Ordering::SeqCst)
}

/// True once a SECOND stop signal has arrived: skip whatever grace remains and
/// kill immediately. Observed by both the headless monitor ladder and the
/// windowed quit check.
pub fn force_stop_requested() -> bool {
    SIG_COUNT.load(Ordering::SeqCst) >= 2
}

/// Spawn and supervise the worker until the VM stops (headless/non-windowed path).
///
/// A guest **power-off** (or signal-driven stop) returns the worker's exit code. A guest
/// **reboot** ([`WORKER_EXIT_REBOOT`]) instead **relaunches** the worker — a fresh boot of the
/// same VM — so the supervisor and its control-plane resources survive a guest reboot
/// the way real hardware would. A runaway boot loop (repeated reboots each under
/// [`MIN_HEALTHY_UPTIME`]) is capped at [`MAX_RAPID_REBOOTS`] so we don't spin forever.
///
/// `input` wires the virtio keyboard, pointer, mouse and touchpad as a windowed session does,
/// fresh for every spawn, and publishes them for `limina input` (`crate::inject`). `display`
/// (`--headless-capture`) gives every spawn a control channel its frames arrive on.
pub fn run(
    spec: &WorkerSpec,
    control: Option<&crate::control::ControlPlane>,
    input: bool,
    display: Option<&crate::window::headless::HeadlessDisplay>,
) -> Result<i32> {
    let mut guard = RebootGuard::new();
    loop {
        let started = Instant::now();
        let mut args = spec.args.clone();
        let mut inherit = Vec::new();
        let pipes = if input {
            let pipes = crate::inject::WorkerPipes::new()?;
            args.extend(pipes.args());
            inherit.extend(pipes.worker_fds());
            Some(pipes)
        } else {
            None
        };
        let frames = match display {
            Some(d) => {
                let (frames, frame_args) = d.prepare()?;
                args.extend(frame_args);
                inherit.push(frames.worker_fd.as_raw_fd());
                Some(frames)
            }
            None => None,
        };
        let this_spawn = WorkerSpec {
            vmm_bin: spec.vmm_bin.clone(),
            args,
            shutdown_grace: spec.shutdown_grace,
            snapshot_file: spec.snapshot_file.clone(),
            suspend_state_file: spec.suspend_state_file.clone(),
            links: spec.links.clone(),
            nested_virt: spec.nested_virt,
            gpu_metal: spec.gpu_metal,
            video_encode: spec.video_encode,
            page_reporting: spec.page_reporting,
            machine: spec.machine,
            mem: spec.mem.clone(),
        };
        let spawned = spawn_worker(&this_spawn, &inherit)?;
        if let Some(pipes) = pipes {
            crate::inject::publish(pipes.into_io(spawned.child.id() as i32));
        }
        if let (Some(d), Some(frames)) = (display, frames)
            && let Err(e) = d.attach(frames)
        {
            log::error!("headless capture: not reading this worker's frames: {e:#}");
        }
        // Clipboard for a stock guest: hand the fresh port to the broker. A relaunch
        // (reboot) replaces the previous one — the guest that owned it is gone.
        if let Some(cp) = control {
            if let Err(e) = cp.attach_vdagent(spawned.spice_host) {
                log::warn!("clipboard: no SPICE agent transport: {e:#}");
            }
            if let Err(e) = cp.attach_qga(spawned.qga_host) {
                log::warn!("qga: no guest-agent transport: {e:#}");
            }
        }
        let code = monitor(spawned.child, spec.shutdown_grace, control)?;

        // Relaunch only on a guest reboot (not power-off / error / stop / boot loop).
        if !guard.should_relaunch(code, started.elapsed()) {
            // A reset's kill reported as a reboot that is not relaunched (a stop came in after
            // it) exits with the kill's status, not the reboot code.
            if code == WORKER_EXIT_REBOOT && take_reset_relaunch() {
                return Ok(RESET_KILL_CODE.load(Ordering::SeqCst));
            }
            return Ok(code);
        }

        if take_reset_relaunch() {
            log::info!("reset → cold-booting a fresh VM worker");
        } else {
            log::info!("guest rebooted (PSCI SYSTEM_RESET) → relaunching the VM worker");
        }
    }
}

fn report_exit(status: ExitStatus) -> i32 {
    // The child is reaped: its pid may be recycled, so the panic hook must forget it.
    WORKER_PID.store(0, Ordering::Release);
    if let Some(code) = status.code() {
        if code == 0 {
            log::info!("VM powered off cleanly (worker exit 0)");
        } else if code == WORKER_EXIT_REBOOT {
            log::info!("guest rebooted (worker exit {WORKER_EXIT_REBOOT})");
        } else if code == WORKER_EXIT_SNAPSHOT {
            log::info!("guest snapshotted (worker exit {WORKER_EXIT_SNAPSHOT}); VM suspended");
        } else if code == WORKER_EXIT_RESTORE_REFUSED {
            log::error!("resume refused: {RESTORE_REFUSED_ADVICE}");
        } else {
            log::warn!("VM stopped — worker exited with code {code}");
        }
        code
    } else {
        let sig = status.signal().unwrap_or(0);
        log::warn!("VM stopped — worker terminated by signal {sig}");
        128 + sig
    }
}

#[cfg(test)]
mod tests {

    use super::*;

    /// Giving up on a suspend while its snapshot is written tells the user the VM runs on, and
    /// then it is gone.
    #[test]
    fn a_suspend_is_not_given_up_while_it_is_saved() {
        let (bound, long) = (Duration::from_secs(60), Duration::from_secs(600));
        assert_eq!(suspend_given_up(Bracket::Saving, long, bound), None);
        assert_eq!(suspend_given_up(Bracket::Deciding, bound / 2, bound), None);
        assert!(suspend_given_up(Bracket::Deciding, long, bound).is_some());
        assert!(suspend_given_up(Bracket::Over, Duration::ZERO, bound).is_some());
    }

    #[test]
    fn a_fresh_worker_binds_the_forward_where_it_is_now() {
        let mut args: Vec<OsString> = ["--net-netd", "--net-forward", "127.0.0.1:2222:22", "-v"]
            .map(OsString::from)
            .into();
        forward_on(&mut args, 4022);
        assert_eq!(
            args,
            ["--net-netd", "--net-forward", "127.0.0.1:4022:22", "-v"].map(OsString::from)
        );
        let mut none: Vec<OsString> = vec!["--net-vmnet".into(), "shared".into()];
        forward_on(&mut none, 4022);
        assert_eq!(none, ["--net-vmnet", "shared"].map(OsString::from));
    }

    /// A resume must give the guest the EL2 it was saved with, or the worker refuses it: a
    /// VM that was suspended before the setting existed resumes without, one saved nested
    /// resumes nested even after the setting is turned off, and only a cold boot takes the
    /// configured value. A flat run keeps no record and resumes as it was started.
    /// The Metal transport follows the snapshot on a resume, as EL2 does.
    #[test]
    fn a_resume_offers_the_metal_transport_the_snapshot_was_saved_with() {
        let rec = |gpu_metal| Suspended {
            snapshot: PathBuf::from("/b/run/snapshot.bin"),
            gpu_metal,
            ..Default::default()
        };
        assert!(gpu_metal_for_spawn(true, false, Some(&rec(Some(false)))));
        assert!(!gpu_metal_for_spawn(true, true, Some(&rec(None))));
        assert!(!gpu_metal_for_spawn(true, true, Some(&rec(Some(false)))));
        assert!(gpu_metal_for_spawn(false, true, Some(&rec(Some(true)))));
        assert!(gpu_metal_for_spawn(true, true, None));
    }

    /// A guest is offered video encoding when it boots or not at all, and one whose VM has it off
    /// has nothing encoded, whatever it was told.
    #[test]
    fn video_encoding_is_offered_as_it_was_and_done_only_while_it_is_on() {
        let rec = |video_encode| Suspended {
            video_encode,
            ..Default::default()
        };
        let (told, untold) = (rec(Some(true)), rec(None));
        assert_eq!(video_encode_for_spawn(false, false, None), None);
        assert_eq!(video_encode_for_spawn(true, false, None), Some("on"));
        assert_eq!(video_encode_for_spawn(true, true, None), Some("on"));
        // A cold boot does not ask what an earlier session was told.
        assert_eq!(video_encode_for_spawn(false, false, Some(&told)), None);
        assert_eq!(video_encode_for_spawn(true, true, Some(&told)), Some("on"));
        assert_eq!(
            video_encode_for_spawn(false, true, Some(&told)),
            Some("refuse")
        );
        assert_eq!(video_encode_for_spawn(true, true, Some(&untold)), None);
    }

    /// The setting is no proof of an offer: the worker may have found no encoder. A session recorded
    /// as told of one it never saw would be made an offer in the middle of its run.
    #[test]
    fn the_record_has_an_encoder_once_the_worker_says_the_guest_was_told_of_one() {
        let _serial = resume_tests();
        assert_eq!(video_encode_known(Some("on"), false), None);
        assert_eq!(video_encode_known(None, true), None);
        for how in ["on", "refuse"] {
            assert_eq!(video_encode_known(Some(how), true), Some(true));
        }

        let dir = scratch("video-offered");
        let snap = dir.join("snapshot.bin");
        let shape = Suspended {
            ipa_granule: Some(Default::default()),
            nested_virt: Some(false),
            gpu_metal: Some(false),
            machine: Some(Machine::Acpi),
            mem_layout: Some(crate::elastic_mem::MemLayout::Probe),
            page_reporting: Some(true),
            held: Some(Default::default()),
            ..Default::default()
        };
        resume::begin(&snap, &shape).unwrap();
        {
            let mut run = lock_run();
            run.spawned = shape;
            run.recorded = Some(snap.clone());
        }
        note_state("video offered");
        let run = std::mem::take(&mut *lock_run());
        assert_eq!(
            run.spawned.video_encode,
            Some(true),
            "for this process to save"
        );
        let text = std::fs::read_to_string(resume::record_path(&snap)).unwrap();
        assert!(
            text.contains("video_encode = true"),
            "and for the next: {text}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_resume_follows_the_snapshot_and_a_cold_boot_the_setting() {
        let rec = |nested_virt| Suspended {
            snapshot: PathBuf::from("/b/run/snapshot.bin"),
            nested_virt,
            ..Default::default()
        };
        assert!(nested_virt_for_spawn(true, false, None));
        assert!(!nested_virt_for_spawn(false, false, Some(&rec(Some(true)))));
        assert!(!nested_virt_for_spawn(true, true, Some(&rec(None))));
        assert!(!nested_virt_for_spawn(true, true, Some(&rec(Some(false)))));
        assert!(nested_virt_for_spawn(false, true, Some(&rec(Some(true)))));
        assert!(nested_virt_for_spawn(true, true, None));
        assert!(!nested_virt_for_spawn(false, true, None));
    }

    /// A cold boot takes the configured machine; a resume takes the one it was saved on, and a
    /// record from before the machine was kept means a device tree.
    #[test]
    fn a_resume_keeps_the_machine_it_was_saved_on() {
        use Machine::{Acpi, DeviceTree};
        let rec = |machine| Suspended {
            snapshot: "/vm/run/snapshot.bin".into(),
            machine,
            ..Default::default()
        };
        assert_eq!(machine_for_spawn(Acpi, false, None), Acpi);
        assert_eq!(
            machine_for_spawn(Acpi, false, Some(&rec(Some(DeviceTree)))),
            Acpi
        );
        assert_eq!(machine_for_spawn(Acpi, true, Some(&rec(None))), DeviceTree);
        assert_eq!(
            machine_for_spawn(Acpi, true, Some(&rec(Some(DeviceTree)))),
            DeviceTree
        );
        assert_eq!(
            machine_for_spawn(DeviceTree, true, Some(&rec(Some(Acpi)))),
            Acpi
        );
        assert_eq!(machine_for_spawn(Acpi, true, None), Acpi);
        assert_eq!(machine_for_spawn(DeviceTree, true, None), DeviceTree);
    }

    /// The stop ladder's rungs must stay in order: agent, then power button, then the stock
    /// guest agent. Each of the first two needs room to work, so the guest-agent rung only
    /// comes up when the grace can still hold it *and* leave the button its own chance.
    #[test]
    fn the_guest_agent_rung_comes_up_after_the_power_button_has_had_its_turn() {
        let grace = Duration::from_secs(20);
        // Before the button has had its own grace: too early — the button is still the
        // guest's to answer.
        assert!(!qga_rung_due(Duration::from_secs(0), grace));
        assert!(!qga_rung_due(crate::control::AGENT_GRACE, grace));
        assert!(!qga_rung_due(
            crate::control::AGENT_GRACE + BUTTON_GRACE - Duration::from_millis(1),
            grace
        ));
        // Then it is due, with time left for `shutdown -P` to run before the supervisor
        // reports the guest as still running.
        assert!(qga_rung_due(
            crate::control::AGENT_GRACE + BUTTON_GRACE,
            grace
        ));
    }

    #[test]
    fn the_default_grace_leaves_the_rung_half_the_ladder() {
        // The default `--shutdown-grace-secs 20`: the rung must actually come up there, with
        // room for `shutdown -P` to get going. A constant sized past the grace would make this
        // whole rung dead code in production.
        let default_grace = Duration::from_secs(20);
        let due = crate::control::AGENT_GRACE + BUTTON_GRACE;
        assert!(qga_rung_due(due, default_grace));
        assert!(default_grace - due >= Duration::from_secs(10));
    }

    #[test]
    fn a_grace_too_short_to_hold_the_rung_skips_it_entirely() {
        // `limina stop` with a tight grace, or a test harness that wants a fast teardown:
        // asking an agent in the last moment of the grace is theatre, so the ladder behaves
        // exactly as it did before this rung existed.
        let tight = crate::control::AGENT_GRACE + BUTTON_GRACE;
        assert!(!qga_rung_due(tight, tight));
        assert!(!qga_rung_due(tight * 4, tight));
    }

    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("limina-resume-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn pending_resume_consumes_snapshot_and_record() {
        let _serial = resume_tests();
        let dir = scratch("consume");
        let snap = dir.join("snapshot.bin");
        let state = dir.join("state.toml");
        std::fs::write(&snap, b"fake-snapshot").unwrap();
        crate::vmlib::state::set_suspended(
            &state,
            Some(Suspended {
                snapshot: snap.clone(),
                ..Default::default()
            }),
        )
        .unwrap();

        let got = take_pending_resume(&snap, Some(&state))
            .unwrap()
            .expect("a pending resume");
        assert_eq!(got, dir.join("snapshot.bin.consumed"));
        assert!(!snap.exists(), "snapshot must leave its canonical name");
        assert!(got.exists(), "consumed snapshot must hold the payload");
        assert!(
            crate::vmlib::state::load(&state)
                .and_then(|s| s.suspended)
                .is_none(),
            "[suspended] record must be cleared at consume"
        );

        // The SAME check again (what a reboot relaunch does) must find nothing: one-shot.
        assert_eq!(take_pending_resume(&snap, Some(&state)).unwrap(), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A resume the worker refused must leave the VM exactly as suspended as it was: the snapshot
    /// back at its canonical name, and no record made up for one that had none, since a record that
    /// says nothing would send the next resume to the wrong machine.
    #[test]
    fn a_refused_resume_keeps_the_suspended_session() {
        let _serial = resume_tests();
        let dir = scratch("refused");
        let snap = dir.join("snapshot.bin");
        let state = dir.join("state.toml");
        std::fs::write(&snap, b"fake-snapshot").unwrap();
        take_pending_resume(&snap, Some(&state))
            .unwrap()
            .expect("a pending resume");

        keep_refused_snapshot(&snap, Some(&state));

        assert_eq!(std::fs::read(&snap).unwrap(), b"fake-snapshot");
        assert!(!dir.join("snapshot.bin.consumed").exists());
        assert_eq!(resume::find(&snap, &state), resume::Found::Unrecorded);
        // And the next start finds it again.
        assert!(take_pending_resume(&snap, Some(&state)).unwrap().is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The spawn that is refused has written its own record over the session's by then.
    #[test]
    fn a_refused_resume_puts_the_whole_record_back() {
        let _serial = resume_tests();
        let dir = scratch("refused-record");
        let snap = dir.join("snapshot.bin");
        let state = dir.join("state.toml");
        let shape = Suspended {
            ipa_granule: Some(Default::default()),
            nested_virt: Some(false),
            gpu_metal: Some(true),
            machine: Some(Machine::Acpi),
            mem_layout: Some(crate::elastic_mem::MemLayout::Probe),
            page_reporting: Some(true),
            held: Some(Default::default()),
            disks: Some(Vec::new()),
            ..Default::default()
        };
        std::fs::write(resume::arriving(&snap), b"fake-snapshot").unwrap();
        resume::land(&snap, &shape).unwrap();
        take_pending_resume(&snap, Some(&state))
            .unwrap()
            .expect("a pending resume");
        resume::begin(&snap, &shape).unwrap();

        keep_refused_snapshot(&snap, Some(&state));
        assert_eq!(resume::find(&snap, &state), resume::Found::Recorded(shape));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A session whose record is gone is neither resumed on a guess nor passed over by a cold boot.
    #[test]
    fn a_session_without_its_record_stops_the_start() {
        let _serial = resume_tests();
        let dir = scratch("no-record");
        let snap = dir.join("snapshot.bin");
        let state = dir.join("state.toml");
        std::fs::write(resume::arriving(&snap), b"fake-snapshot").unwrap();
        resume::adopt(&snap);
        let why = format!(
            "{:#}",
            take_pending_resume(&snap, Some(&state)).unwrap_err()
        );
        assert!(why.contains("resume.toml is missing"), "{why}");
        assert!(snap.exists(), "the session is kept");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The consumed record is process-global (see [`RUN`]), so these take turns.
    fn resume_tests() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        LOCK.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// A refused resume restores the record it consumed as it was, granule included: the
    /// refusing run cannot know what the guest was saved under.
    #[test]
    fn a_refused_resume_puts_the_recorded_granule_back() {
        let _serial = resume_tests();
        let dir = scratch("refused-granule");
        let snap = dir.join("snapshot.bin");
        let state = dir.join("state.toml");
        std::fs::write(&snap, b"fake-snapshot").unwrap();
        let rec = Suspended {
            snapshot: snap.clone(),
            ipa_granule: Some(crate::vmlib::schema::IpaGranule::FourK),
            ..Default::default()
        };
        crate::vmlib::state::set_suspended(&state, Some(rec.clone())).unwrap();
        take_pending_resume(&snap, Some(&state))
            .unwrap()
            .expect("a pending resume");
        keep_refused_snapshot(&snap, Some(&state));
        assert_eq!(
            crate::vmlib::state::load(&state).and_then(|s| s.suspended),
            Some(rec)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn no_snapshot_means_cold_boot_and_clears_stale_record() {
        let _serial = resume_tests();
        let dir = scratch("stale");
        let snap = dir.join("snapshot.bin");
        let state = dir.join("state.toml");
        crate::vmlib::state::set_suspended(
            &state,
            Some(Suspended {
                snapshot: snap.clone(),
                ..Default::default()
            }),
        )
        .unwrap();

        assert_eq!(take_pending_resume(&snap, Some(&state)).unwrap(), None);
        assert!(
            crate::vmlib::state::load(&state)
                .and_then(|s| s.suspended)
                .is_none(),
            "a record with no snapshot behind it must be reconciled away"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_explicit_vcpu_policy_always_beats_the_default() {
        // The default exists to make an idle guest punctual; a run that names a policy — including
        // an empty one, which is how the band gets turned off for an A/B — must get exactly that.
        assert_eq!(worker_vcpu_sched(None, None), Some("rt+dyn#1"));
        assert_eq!(worker_vcpu_sched(Some(OsStr::new("rt")), None), None);
        assert_eq!(worker_vcpu_sched(Some(OsStr::new("")), None), None);
        // The older spelling is explicit too: it means the static band, and silently upgrading it
        // to a dynamic one would change what a run measures without saying so.
        assert_eq!(worker_vcpu_sched(None, Some(OsStr::new("1"))), None);
    }

    #[test]
    fn an_explicit_latency_tier_always_beats_the_default() {
        assert_eq!(worker_vcpu_latency_qos(None), Some("0"));
        assert_eq!(worker_vcpu_latency_qos(Some(OsStr::new("3"))), None);
        // Empty turns it off for an A/B: libkrun reads no tier from it.
        assert_eq!(worker_vcpu_latency_qos(Some(OsStr::new(""))), None);
    }
}
