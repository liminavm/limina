// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! Child-process control for the center: start/stop/reset/delete a managed VM.
//!
//! Pure Rust (no AppKit) and deliberately handle-less: a started VM is a detached
//! `limina start <bundle>` child that survives the center, and stop/reset work off
//! the bundle's flock+pidfile — so a center relaunch (or a VM started from a
//! terminal) is controlled identically.
//!
//! Starting is two-layered (`docs/design/vm-start-preflight.md`). [`vmlib::preflight`]
//! refuses a start that cannot work *before* anything is spawned, so the failure is specific
//! and reaches the caller as an ordinary `Err`. Whatever pre-flight did not anticipate is
//! caught behind it by the reaper, which reports a supervisor that dies in its first seconds
//! instead of discarding its exit status. Neither layer is sufficient alone: without the
//! reaper the first unenumerated failure is silent again, and without pre-flight the user
//! clicks a button that was never going to work.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use std::os::unix::process::CommandExt;

use crate::vmlib::{
    approval,
    bundle::VmBundle,
    logrot,
    preflight::{self, Depth},
    runtime,
};

/// How long a start waits for the supervisor to take the machine's run lock, which is what makes
/// it read as running.
const TAKES_ITS_LOCK: Duration = Duration::from_secs(10);

/// Errors raised by background work, drained into an alert on the center's next refresh.
pub type ErrorSink = Arc<Mutex<Vec<String>>>;

/// A supervisor that exits non-zero within this window failed to *start*. Later than this and
/// it is a guest that ran and then died, which is not this reporter's story to tell.
const STARTUP_GRACE: Duration = Duration::from_secs(5);

/// How much of the supervisor log to quote when a start dies early.
const LOG_TAIL_LINES: usize = 12;

/// How long a start waits for a disk someone holds before it says so. A worker that was killed
/// takes some tens of milliseconds; another machine's disk is not coming free.
const JUST_STOPPED: Duration = Duration::from_secs(2);

/// Spawn `limina start <bundle>` as a detached child. Its own process group so a
/// terminal Ctrl-C on the center never reaches it; stdout/stderr to the bundle's
/// `logs/supervisor.log` (rotated per run, `logrot::GENERATIONS` deep — the boot worth
/// reading is the one that just died); a reaper thread waits it (children
/// are NEVER killed on drop — VMs outlive the center by design).
///
/// Refuses before spawning when pre-flight finds a blocker, so "the disk is missing" is an
/// error the caller can show rather than a line in a log nobody opens.
///
/// Refuses with [`approval::Unasked`] when the machine has something to ask the user first.
///
/// Its window comes up in front of every application's: someone just asked for it here, perhaps
/// from the menu-bar icon with another application in front.
///
/// Returns once the machine reads as up, or its supervisor has gone.
///
/// Blocking (it looks at every disk, and one on a volume that has gone away can take seconds to
/// answer): never on the AppKit main thread.
pub fn start_vm(bundle: &VmBundle, errors: &ErrorSink) -> Result<()> {
    let exe = std::env::current_exe().context("locating the limina binary")?;
    start_with(&exe, bundle, errors)
}

fn start_with(exe: &Path, bundle: &VmBundle, errors: &ErrorSink) -> Result<()> {
    let cfg = bundle
        .load()
        .with_context(|| format!("reading {}'s definition", bundle.shown_name()))?;
    let name = bundle.display_name(&cfg);
    // A machine forced to stop a moment ago holds its disks a little longer than it seems to run.
    let disks = preflight::writable_disks(bundle, &cfg);
    runtime::wait_for_disks(&name, &disks, JUST_STOPPED);
    preflight::check(bundle, &cfg, Depth::Full)
        .ensure_startable()
        .with_context(|| format!("{name} cannot start"))?;
    approval::ensure_agreed(bundle, &cfg)?;

    std::fs::create_dir_all(bundle.logs_dir())
        .with_context(|| format!("creating {}", bundle.logs_dir().display()))?;
    let (log_path, log) = open_run_log(bundle)?;
    let mut child = Command::new(exe)
        .arg("start")
        .arg(&bundle.path)
        .env(crate::window::IN_FRONT_ENV, "1")
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(log.try_clone().context("duplicating the log fd")?)
        .stderr(log)
        .spawn()
        .context("spawning limina start")?;
    log::info!(
        "control center: started {} (supervisor pid {})",
        bundle.shown_name(),
        child.id()
    );
    until_up(bundle, &mut child);
    let errors = errors.clone();
    std::thread::spawn(move || {
        let mut child = child;
        let started = Instant::now();
        let Ok(status) = child.wait() else { return };
        // A refused resume can take longer than the grace to read a large snapshot, and it is
        // always a failure to start, never a guest that ran and died.
        let refused = status.code() == Some(crate::supervisor::WORKER_EXIT_RESTORE_REFUSED);
        if status.success() || (started.elapsed() > STARTUP_GRACE && !refused) {
            return;
        }
        if was_asked_to_stop(
            status,
            &std::fs::read_to_string(&log_path).unwrap_or_default(),
        ) {
            return;
        }
        let detail = explain_early_exit(&log_path);
        log::warn!("control center: {name} failed to start: {detail}");
        if let Ok(mut q) = errors.lock() {
            q.push(format!("{name} failed to start.\n\n{detail}"));
        }
    });
    Ok(())
}

/// Whether a run that ended with `status` and left `log` was stopped by someone, here or anywhere:
/// forced to, or signalled before it was far enough to take a stop in order.
fn was_asked_to_stop(status: std::process::ExitStatus, log: &str) -> bool {
    use std::os::unix::process::ExitStatusExt;
    matches!(status.signal(), Some(libc::SIGTERM | libc::SIGINT))
        || log.contains(crate::supervisor::FORCED)
}

/// Wait until the machine reads as up, or `child`, its supervisor, will not have it so: a start
/// that ended sooner would have its card say "Stopped" on the way to "Running".
fn until_up(bundle: &VmBundle, child: &mut Child) {
    let begun = Instant::now();
    while !runtime::is_up(bundle) {
        if !matches!(child.try_wait(), Ok(None)) {
            return;
        }
        if begun.elapsed() >= TAKES_ITS_LOCK {
            log::warn!(
                "control center: {} is not up {TAKES_ITS_LOCK:?} after it was started",
                bundle.shown_name()
            );
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Open `logs/supervisor.log` for the run about to start, keeping the previous boots.
///
/// The boot worth reading is almost always the one that just died, and this used to truncate
/// it: on 2026-08-31 a dogfood SIGSEGV was diagnosable only because the user saved a copy by
/// hand before restarting. Called after pre-flight, so a refused start rotates nothing.
fn open_run_log(bundle: &VmBundle) -> Result<(PathBuf, std::fs::File)> {
    let path = bundle.logs_dir().join("supervisor.log");
    logrot::rotate(&path, logrot::GENERATIONS);
    // Append mode is what lets the supervisor keep the file bounded while it runs
    // (`logrot::bound_stderr_for_this_run`). Rotation moved the last run away; a file still
    // here is one the rename could not move, and this run starts it over.
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .with_context(|| format!("creating {}", path.display()))?;
    file.set_len(0)
        .with_context(|| format!("emptying {}", path.display()))?;
    Ok((path, file))
}

/// What to tell the user about a supervisor that died in its first seconds: a cause we know, in
/// words, or else the tail of its log.
fn explain_early_exit(log_path: &std::path::Path) -> String {
    let text = std::fs::read_to_string(log_path).unwrap_or_default();
    let tail: Vec<&str> = text
        .lines()
        .filter(|l| !l.trim().is_empty())
        .rev()
        .take(LOG_TAIL_LINES)
        .collect();
    let tail: String = tail.into_iter().rev().collect::<Vec<_>>().join("\n");
    if let Some(hint) = known_cause(&text) {
        let stop = if hint.ends_with('.') { "" } else { "." };
        return format!("{hint}{stop}\n\nThe log is {}.", log_path.display());
    }
    if tail.is_empty() {
        return "the supervisor exited immediately and logged nothing.".into();
    }
    tail
}

/// Failures we cannot predict from outside the process but can recognise once they happen.
/// Pre-flight deliberately does not guess at these (`vmlib::preflight`'s "not checked" list);
/// recognising them here is the other half of that bargain.
fn known_cause(log: &str) -> Option<&str> {
    let said = log
        .lines()
        .rev()
        .find_map(|l| l.split_once(crate::supervisor::NOT_RESUMED));
    if let Some((_, why)) = said {
        return Some(why);
    }
    if log.contains("restore refused") {
        return Some(crate::supervisor::RESTORE_REFUSED_ADVICE);
    }
    if log.contains("VmCreate") {
        return Some(
            "The VM worker could not create a hypervisor VM. It is most likely not codesigned \
             with com.apple.security.hypervisor — run limina from a signed app bundle.",
        );
    }
    None
}

/// Ask a running VM to stop (the graceful ladder); `force` skips the grace, and blocks for up to a
/// second while it does: never on the AppKit main thread.
pub fn stop_vm(bundle: &VmBundle, force: bool) -> Result<()> {
    match runtime::state_told(bundle, |_| Default::default()).pid() {
        Some(pid) => runtime::signal_stop(pid, force),
        None => Ok(()), // already what the user wanted
    }
}

/// Reset = force stop, wait for the flock to release, start fresh: a session suspended in the
/// machine's window goes too, or the start would bring back what the reset was to be rid of.
/// Blocking (up to ~30 s if the supervisor is wedged) — call from a background thread, not the
/// AppKit main thread.
pub fn reset_vm(bundle: &VmBundle, errors: &ErrorSink) -> Result<()> {
    stop_for_good(bundle)?;
    start_vm(bundle, errors)
}

/// Force the machine to stop, and leave no session of it to resume.
fn stop_for_good(bundle: &VmBundle) -> Result<()> {
    stop_vm(bundle, true)?;
    anyhow::ensure!(
        runtime::wait_stopped(bundle, Duration::from_secs(30)),
        "{} did not stop within 30s; not restarting",
        bundle.shown_name()
    );
    bundle.discard_suspend()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_start_that_was_stopped_did_not_fail() {
        use std::os::unix::process::ExitStatusExt;
        let exited = |code: i32| std::process::ExitStatus::from_raw(code << 8);
        let forced = format!("[t WARN x] {} (second signal)\n", crate::supervisor::FORCED);
        assert!(was_asked_to_stop(exited(137), &forced));
        let signalled = std::process::ExitStatus::from_raw(libc::SIGTERM);
        assert!(was_asked_to_stop(signalled, ""));
        assert!(!was_asked_to_stop(exited(1), "[t ERROR x] VmCreate\n"));
        let crashed = std::process::ExitStatus::from_raw(libc::SIGSEGV);
        assert!(!was_asked_to_stop(crashed, ""));
    }

    /// The window has said it, and the center says the same rather than the end of a log.
    #[test]
    fn a_session_that_could_not_be_resumed_is_reported_with_its_reason() {
        let log = format!(
            "[t WARN x] other\n[t ERROR limina::session] {}run/resume.toml is missing: it\n[WIRE] y\n",
            crate::supervisor::NOT_RESUMED
        );
        assert_eq!(known_cause(&log), Some("run/resume.toml is missing: it"));
    }
    use crate::vmlib::bundle::tests::{basic_opts, env_lock, scratch_library};
    use crate::vmlib::import::create;

    /// The originating bug, at the layer that had it: a bundle whose disk is gone must fail
    /// *before* anything is spawned, so the caller has an error to show instead of a child
    /// that dies into a truncated log.
    #[test]
    fn a_blocked_vm_is_refused_without_spawning() {
        let _g = env_lock();
        let lib = scratch_library("spawn-blocked");
        unsafe { std::env::set_var("LIMINA_VM_LIBRARY", &lib) };
        let src = lib.join("seed.raw");
        std::fs::write(&src, vec![0u8; 1024]).unwrap();
        let mut opts = basic_opts("Blocked");
        opts.disk = Some(src);
        let bundle = create(&opts, &lib).unwrap();
        let cfg = bundle.load().unwrap();
        std::fs::remove_file(bundle.resolve_path(&cfg.disks[0].path)).unwrap();
        // A previous run's log, so "did we spawn?" is answered by whether it was truncated.
        std::fs::create_dir_all(bundle.logs_dir()).unwrap();
        let log = bundle.logs_dir().join("supervisor.log");
        std::fs::write(&log, "from an earlier run\n").unwrap();

        let errors: ErrorSink = Arc::new(Mutex::new(Vec::new()));
        let err = start_vm(&bundle, &errors).expect_err("a missing disk must refuse the start");
        let msg = format!("{err:#}");
        assert!(msg.contains("cannot start"), "{msg}");
        assert!(msg.contains("not found"), "{msg}");

        // Nothing ran: the log is untouched and no run lock was taken.
        assert_eq!(
            std::fs::read_to_string(&log).unwrap(),
            "from an earlier run\n"
        );
        assert!(!runtime::is_up(&bundle));

        unsafe { std::env::remove_var("LIMINA_VM_LIBRARY") };
        std::fs::remove_dir_all(&lib).ok();
    }

    /// A rename keeps the bundle's directory, so the directory's name is not the machine's.
    #[test]
    fn a_refused_start_names_the_machine_as_its_owner_does() {
        let _g = env_lock();
        let lib = scratch_library("spawn-renamed");
        let mut opts = basic_opts("Old Name");
        let src = lib.join("seed.raw");
        std::fs::write(&src, vec![0u8; 1024]).unwrap();
        opts.disk = Some(src);
        let bundle = create(&opts, &lib).unwrap();
        let mut cfg = bundle.load().unwrap();
        cfg.identity.name = Some("New Name".into());
        bundle.save(&cfg).unwrap();
        std::fs::remove_file(bundle.resolve_path(&cfg.disks[0].path)).unwrap();

        let errors: ErrorSink = Arc::new(Mutex::new(Vec::new()));
        let err = start_vm(&bundle, &errors).expect_err("a missing disk must refuse the start");
        let msg = format!("{err:#}");
        assert!(msg.starts_with("New Name cannot start"), "{msg}");
        std::fs::remove_dir_all(&lib).ok();
    }

    /// The crashed boot's log is the one worth reading, and opening the next run's used to
    /// truncate it — on 2026-08-31 a dogfood SIGSEGV was diagnosable only because the user
    /// saved a copy by hand before restarting.
    #[test]
    fn opening_a_run_log_keeps_the_previous_boot() {
        let _g = env_lock();
        let lib = scratch_library("spawn-rotate");
        unsafe { std::env::set_var("LIMINA_VM_LIBRARY", &lib) };
        let bundle = create(&basic_opts("Rotate"), &lib).unwrap();
        std::fs::create_dir_all(bundle.logs_dir()).unwrap();
        std::fs::write(
            bundle.logs_dir().join("supervisor.log"),
            "the boot that crashed\n",
        )
        .unwrap();

        let (path, _log) = open_run_log(&bundle).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "",
            "the new run starts empty"
        );
        assert_eq!(
            std::fs::read_to_string(bundle.logs_dir().join("supervisor.1.log")).unwrap(),
            "the boot that crashed\n",
            "the previous run must survive the start that follows it"
        );

        unsafe { std::env::remove_var("LIMINA_VM_LIBRARY") };
        std::fs::remove_dir_all(&lib).ok();
    }

    /// A machine's state is read from its run lock, which the supervisor takes a moment after it is
    /// spawned: a start that was over before that had the card say "Stopped" on its way from
    /// "Working…" to "Running".
    #[test]
    fn a_start_is_over_once_the_machine_reads_as_up() {
        use std::os::unix::fs::PermissionsExt;
        let _g = env_lock();
        let lib = scratch_library("spawn-up");
        let mut opts = basic_opts("Up");
        let src = lib.join("seed.raw");
        std::fs::write(&src, vec![0u8; 1024]).unwrap();
        opts.disk = Some(src);
        let bundle = create(&opts, &lib).unwrap();
        let firmware = lib.join("efi.fd");
        std::fs::write(&firmware, vec![0u8; 1024]).unwrap();
        let mut cfg = bundle.load().unwrap();
        cfg.boot.firmware = Some(firmware);
        bundle.save(&cfg).unwrap();
        approval::made_here(&bundle, &cfg).unwrap();
        std::fs::create_dir_all(bundle.run_dir()).unwrap();
        let supervisor = |name: &str, script: &str| {
            let exe = lib.join(name);
            std::fs::write(&exe, script).unwrap();
            std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
            exe
        };
        let errors: ErrorSink = Arc::new(Mutex::new(Vec::new()));

        // One that dies before it takes the lock is not waited for.
        let dies = supervisor("dies", "#!/bin/sh\nexit 0\n");
        let begun = Instant::now();
        start_with(&dies, &bundle, &errors).unwrap();
        assert!(begun.elapsed() < TAKES_ITS_LOCK, "{:?}", begun.elapsed());
        assert!(!runtime::is_up(&bundle));

        let slow = supervisor(
            "slow",
            "#!/bin/sh\nsleep 0.5\nexec /usr/bin/perl -e 'use Fcntl \":flock\"; \
             open F, \">>\", \"$ARGV[0]/run/lock\" or die; flock F, LOCK_EX or die; sleep 3' \"$2\"\n",
        );
        start_with(&slow, &bundle, &errors).unwrap();
        assert!(runtime::is_up(&bundle), "the start ended before it was up");
        std::fs::remove_dir_all(&lib).ok();
    }

    #[test]
    fn an_early_exit_is_explained_from_the_log_tail() {
        let dir = std::env::temp_dir().join(format!("limina-reaper-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("supervisor.log");

        std::fs::write(&log, "noise\n\nError: something specific went wrong\n").unwrap();
        let out = explain_early_exit(&log);
        assert!(out.contains("something specific went wrong"), "{out}");

        // A known cause is said in words, with where the rest is rather than the lines themselves.
        std::fs::write(&log, "noise\nERROR restore refused: bad magic\n").unwrap();
        let out = explain_early_exit(&log);
        assert!(out.contains("--discard-suspend"), "{out}");
        assert!(!out.contains("noise"), "{out}");
        assert!(out.contains("supervisor.log"), "{out}");

        // A supervisor that died before writing anything still gets a sentence.
        std::fs::write(&log, "").unwrap();
        assert!(explain_early_exit(&log).contains("logged nothing"));

        std::fs::remove_dir_all(&dir).ok();
    }

    /// The entitlement failure cannot be predicted from outside the process, so pre-flight
    /// deliberately does not try; recognising it here is the other half of that bargain.
    #[test]
    fn a_hypervisor_entitlement_failure_is_translated() {
        let hint = known_cause("worker: Error: VmCreate\n").expect("VmCreate must be recognised");
        assert!(hint.contains("com.apple.security.hypervisor"), "{hint}");
        assert!(known_cause("some unrelated failure").is_none());
    }

    #[test]
    fn a_refused_resume_is_translated() {
        let log = "ERROR krun::vmm::builder] restore refused: this VM's devices differ from the \
                   ones it was suspended with (suspended with virtio-input @0xa009000 irq 48)\n";
        let hint = known_cause(log).expect("a refused resume must be recognised");
        assert!(hint.contains("--discard-suspend"), "{hint}");
    }

    /// A reset starts the guest over. A session suspended in the machine's window is on disk, and
    /// the start after the stop would resume it.
    #[test]
    fn a_reset_leaves_no_session_to_resume() {
        let lib = scratch_library("spawn-reset");
        let bundle = create(&basic_opts("Parked"), &lib).unwrap();
        std::fs::create_dir_all(bundle.run_dir()).unwrap();
        std::fs::write(bundle.snapshot_bin(), b"a session").unwrap();
        stop_for_good(&bundle).unwrap();
        assert!(!bundle.snapshot_bin().exists());
        std::fs::remove_dir_all(&lib).ok();
    }

    /// Force Stop, then Start: the worker of the run that ended holds the disk for as long as the
    /// kernel takes to free the guest's memory.
    #[test]
    fn a_start_waits_for_the_disk_of_the_run_that_just_ended() {
        use std::os::fd::AsRawFd;
        let _g = env_lock();
        let lib = scratch_library("spawn-held");
        unsafe { std::env::set_var("LIMINA_VM_LIBRARY", &lib) };
        let src = lib.join("seed.raw");
        std::fs::write(&src, vec![0u8; 1024]).unwrap();
        let mut opts = basic_opts("Held");
        opts.disk = Some(src);
        let bundle = create(&opts, &lib).unwrap();
        let mut cfg = bundle.load().unwrap();
        // What refuses the start once the disk is free, so that nothing is spawned.
        cfg.boot.firmware = Some(lib.join("missing.fd"));
        bundle.save(&cfg).unwrap();
        let disk = std::fs::File::options()
            .read(true)
            .write(true)
            .open(bundle.resolve_path(&cfg.disks[0].path))
            .unwrap();
        // SAFETY: a valid fd for the call.
        assert_eq!(unsafe { libc::flock(disk.as_raw_fd(), libc::LOCK_EX) }, 0);
        let worker = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(400));
            drop(disk);
        });
        let errors = ErrorSink::default();
        let why = format!("{:#}", start_vm(&bundle, &errors).unwrap_err());
        assert!(why.contains("missing.fd"), "{why}");
        assert!(!why.contains("another running VM"), "{why}");
        worker.join().unwrap();
        unsafe { std::env::remove_var("LIMINA_VM_LIBRARY") };
        std::fs::remove_dir_all(&lib).ok();
    }
}
