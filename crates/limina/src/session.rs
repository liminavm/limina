// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! Windowed VM session lifecycle: spawn the worker in `--display-window` mode, wire its
//! scanout/input/ack channels to the native window, and relaunch it across guest reboots
//! while the same NSWindow stays open.
//!
//! Split out of `main.rs`: this spawn/relaunch
//! machinery is exactly what the future M9 `--restore` path must reuse — a session that can
//! (re)spawn a worker and retarget the live window's connection onto it.

use std::os::fd::{AsRawFd, OwnedFd};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};

use limina_launch::connect::{Connector, Endpoint};

use crate::supervisor::{self, WorkerSpec};
use crate::window;
use crate::{control, forward};

/// Everything a windowed session needs to boot and supervise its worker: the worker binary and
/// its base args (*without* the windowed fd flags — those are added per spawn, with fresh fd
/// numbers), the display geometry, and the supervisor-owned resources the session drives (SSH
/// forward, control plane, resize socket, keymap policy). Groups what used to be
/// `run_windowed`'s nine positional arguments.
pub struct SessionConfig {
    pub vmm_bin: PathBuf,
    pub base_args: Vec<String>,
    /// The guest's memory; each spawn takes its layout from it (`crate::elastic_mem`).
    pub mem: crate::elastic_mem::MemSpec,
    /// The worker listeners reached over a link, re-armed at every spawn (see
    /// [`WorkerSpec::links`]).
    pub links: Vec<(&'static str, Connector)>,
    pub grace: Duration,
    pub width: u32,
    pub height: u32,
    /// The guest's SSH forward, whichever NIC holds it.
    pub ssh: Option<forward::SshForward>,
    pub control: Option<control::ControlPlane>,
    pub resize_socket: Option<Endpoint>,
    pub remap: limina_input::keymap::KeyRemap,
    /// Soft keyboard grab policy (window::WindowOptions::soft_kbd_grab).
    pub soft_kbd_grab: bool,
    /// Window title — the managed VM's name, or "Limina" for ephemeral flat-CLI VMs.
    pub title: String,
    /// Display mode policy: host (match the window's screen), dynamic (guest follows the
    /// window — the original behavior), or a fixed resolution. See `vmlib::schema`.
    pub mode: crate::vmlib::schema::DisplayResolution,
    /// Drive the guest at device pixels rather than points (`[display] hidpi`, default on).
    pub hidpi: bool,
    /// Fullscreen policy for the camera housing on a notched built-in display
    /// (`[display] notch`, default `avoid`).
    pub notch: crate::vmlib::schema::NotchPolicy,
    /// Points of push needed to take the pointer out of a fullscreen guest
    /// (`[display] edge-resistance`; 0 disables).
    pub edge_resistance: f64,
    /// Scanouts the worker was given (`--display-pool`): the ceiling on how many host panels
    /// this VM can show. Fixed at boot — see [`window::WindowOptions::display_pool`].
    pub display_pool: u32,
    /// Where to persist window state (the bundle's state.toml); None = no persistence.
    pub state_path: Option<PathBuf>,
    /// Remembered NSWindow frame to restore (screen points, Cocoa bottom-left origin).
    pub restore_frame: Option<[f64; 4]>,
    /// Identity key of the panel the VM was fullscreen on (`state.toml`'s
    /// `window.fullscreen_display`). Outranks `restore_frame` when that panel is still attached.
    pub fullscreen_display: Option<u64>,
    /// Enter fullscreen as soon as the window is on screen: the VM was fullscreen when it last
    /// stopped or was suspended (`state.toml`'s `window.fullscreen`).
    pub start_fullscreen: bool,
    /// First-appearance window content size (used when `restore_frame` is absent).
    pub default_content: (u32, u32),
    /// Where to persist `[suspended]` when the worker exits with a snapshot (the bundle's
    /// state.toml); None = flat-CLI VM, nothing to persist.
    pub suspend_state_file: Option<PathBuf>,
    /// The snapshot file the worker writes on suspend (the bundle's `run/snapshot.bin`).
    pub snapshot_file: Option<PathBuf>,
    /// The stage-2 granule the worker runs under, recorded with a suspend.
    pub ipa_granule: crate::vmlib::schema::IpaGranule,
    /// Whether a cold boot gives the guest EL2 ([`supervisor::WorkerSpec::nested_virt`]).
    pub nested_virt: bool,
    /// Whether a cold boot offers the Metal transport ([`supervisor::WorkerSpec::gpu_metal`]).
    pub gpu_metal: bool,
    /// See [`supervisor::WorkerSpec::page_reporting`].
    pub page_reporting: bool,
    /// The machine a cold boot describes ([`supervisor::WorkerSpec::machine`]).
    pub machine: crate::vmlib::schema::Machine,
    /// Window-close policy (M9.4). Only meaningful when suspend is armed (both paths above
    /// set); resolved to Shutdown otherwise — see [`WindowedSession::start`].
    pub on_window_close: crate::vmlib::schema::WindowCloseAction,
    /// Where the window saves the last-presented frame on a suspend exit (the restore
    /// splash; the snapshot's sibling). None = no splash.
    pub splash_save_path: Option<PathBuf>,
    /// Splash to show until the first presented frame (set when this boot restores and the
    /// file exists).
    /// This boot consumes an armed snapshot: the guest's driver is already up when the window
    /// opens, so the display path must not treat its first handover as a cold plug.
    pub restoring: bool,
    pub restore_splash: Option<PathBuf>,
    /// The VM's own boot logo, checked; `None` is the firmware's built-in one.
    pub boot_logo: Option<Vec<u8>>,
    /// This start opens on the firmware's console (`--boot-menu`), so no logo is pre-painted.
    pub boot_menu: bool,
}

/// Pack/unpack a `(width, height)` for the [`AtomicU64`] the window and the reboot-relaunch
/// monitor share: the window records every resolution it drives the guest to, so a worker
/// relaunched across a guest reboot boots at the *current* size, not the original one. (In
/// host/fixed mode the window no longer follows the guest, so a stale relaunch size would
/// sit letterboxed forever instead of being rescued by `setContentSize`.)
pub fn pack_size(width: u32, height: u32) -> u64 {
    (u64::from(width) << 32) | u64::from(height)
}

pub fn unpack_size(packed: u64) -> (u32, u32) {
    ((packed >> 32) as u32, packed as u32)
}

/// One windowed worker plus the supervisor-side fds wiring the window to it. Re-created on a
/// guest reboot ([`spawn_windowed_worker`]); the new [`window::WorkerIo`] set is swapped into
/// the window's [`window::WorkerConn`] so the same NSWindow keeps showing whichever worker is
/// current.
struct WindowedWorker {
    child: supervisor::WorkerHandle,
    /// Worker→supervisor scanout control channel; handed to `spawn_reader`, which owns it and
    /// closes it on EOF.
    sup: OwnedFd,
    /// pid + supervisor→worker evdev input ends (the window writes here) + the shown-ack fd
    /// (a dup of `sup`): the owned, swappable per-worker set. Its fds close when the last
    /// snapshot of the set drops ([`window::WorkerConn::swap`]) — no manual close on relaunch,
    /// and no leak on an error path.
    io: window::WorkerIo,
    /// Host end of this worker's SPICE agent port (created by `spawn_worker`), handed to
    /// the control plane so a stock guest gets a clipboard.
    spice_host: OwnedFd,
    /// Host end of this worker's QEMU guest-agent port, handed to the control plane so a
    /// stock guest's clock can be corrected without any limina component installed.
    qga_host: OwnedFd,
}

/// What every spawn of a session's worker shares: the binary, its args *without* the windowed
/// fd flags (added per spawn, with the new fd numbers), and the listener links to re-arm.
struct WorkerBase {
    vmm_bin: PathBuf,
    args: Vec<String>,
    links: Vec<(&'static str, Connector)>,
    /// See [`supervisor::WorkerSpec::nested_virt`].
    nested_virt: bool,
    /// See [`supervisor::WorkerSpec::gpu_metal`].
    gpu_metal: bool,
    /// See [`supervisor::WorkerSpec::page_reporting`].
    page_reporting: bool,
    /// See [`supervisor::WorkerSpec::machine`].
    machine: crate::vmlib::schema::Machine,
    /// See [`supervisor::WorkerSpec::mem`].
    mem: crate::elastic_mem::MemSpec,
}

/// Spawn a worker in `--display-window` mode and wire fresh scanout/input/ack socketpairs to
/// it. Called again to relaunch after a guest reboot.
fn spawn_windowed_worker(
    base: &WorkerBase,
    grace: Duration,
    width: u32,
    height: u32,
    surface_port_name: Option<&str>,
    resume: supervisor::ResumePaths<'_>,
) -> Result<WindowedWorker> {
    // Control channel (worker→supervisor scanout): sup stays here (CLOEXEC so the worker
    // can't inherit it); worker_fd is inherited and referenced by --control-fd. Stream type
    // since it carries newline-delimited text. All ends are OwnedFd from creation, so any
    // error path out of this function (including a failed spawn below) closes every end on
    // drop — the old raw-int version leaked all eight if `spawn_worker` failed.
    let (sup, worker_fd) = supervisor::socketpair(libc::SOCK_STREAM)?;
    // Input channels (supervisor→worker evdev events): one datagram per event, so SOCK_DGRAM
    // preserves the 8-byte record boundaries the worker's backends rely on.
    let (kbd_sup, kbd_worker_fd) = supervisor::socketpair(libc::SOCK_DGRAM)?;
    let (ptr_sup, ptr_worker_fd) = supervisor::socketpair(libc::SOCK_DGRAM)?;
    // The relative-pointer (mouse) device — same datagram model. Captured motion drives the
    // absolute tablet (native feel); this device carries only the edge-clamped overflow as
    // pressure (mutter barriers / GNOME hot corner), and seeds a future explicit mouselook mode.
    let (rel_ptr_sup, rel_ptr_worker_fd) = supervisor::socketpair(libc::SOCK_DGRAM)?;
    // The multitouch touchpad the guest runs its own gestures on (two- and three-finger
    // sequences; `docs/design/trackpad-gestures.md`) — same datagram model.
    let (touchpad_sup, touchpad_worker_fd) = supervisor::socketpair(libc::SOCK_DGRAM)?;
    // Input events are tiny (8 bytes) but bursty (a key chord, a fast drag). Give the
    // datagram pipes a deep buffer (~32k events) so a momentary worker lag never drops
    // input, and make the supervisor *send* ends non-blocking so a pathological full
    // socket (a stalled/dead worker input thread) can never block the AppKit main thread
    // and freeze the whole UI — send() returns EAGAIN and we drop instead (see input.rs).
    for fd in [
        &kbd_sup,
        &kbd_worker_fd,
        &ptr_sup,
        &ptr_worker_fd,
        &rel_ptr_sup,
        &rel_ptr_worker_fd,
        &touchpad_sup,
        &touchpad_worker_fd,
    ] {
        set_socket_buffer(fd.as_raw_fd(), 256 * 1024);
    }
    set_nonblocking(kbd_sup.as_raw_fd());
    set_nonblocking(ptr_sup.as_raw_fd());
    set_nonblocking(rel_ptr_sup.as_raw_fd());
    set_nonblocking(touchpad_sup.as_raw_fd());

    let mut args = base.args.clone();
    args.push("--display-window".into());
    args.push("--control-fd".into());
    args.push(worker_fd.as_raw_fd().to_string());
    args.push("--display-size".into());
    args.push(format!("{width}x{height}"));
    args.push("--input-kbd-fd".into());
    args.push(kbd_worker_fd.as_raw_fd().to_string());
    args.push("--input-ptr-fd".into());
    args.push(ptr_worker_fd.as_raw_fd().to_string());
    args.push("--input-rel-ptr-fd".into());
    args.push(rel_ptr_worker_fd.as_raw_fd().to_string());
    args.push("--input-touchpad-fd".into());
    args.push(touchpad_worker_fd.as_raw_fd().to_string());
    args.push("--input-touchpad-size".into());
    args.push(crate::hosttrackpad::geometry().to_arg());
    if let Some(name) = surface_port_name {
        // Scoped scanouts: the worker hands its (non-global) IOSurfaces to our surface-port
        // receiver by Mach port instead of making them globally lookup-able.
        args.push("--surface-port-name".into());
        args.push(name.to_string());
    }

    let spec = WorkerSpec {
        vmm_bin: base.vmm_bin.clone(),
        args,
        shutdown_grace: grace,
        // Auto-resume is decided inside spawn_worker per spawn (M9.4): the first spawn of a
        // suspended VM consumes the snapshot and restores; a reboot relaunch finds nothing
        // and cold-boots.
        snapshot_file: resume.snapshot_file.map(|p| p.to_path_buf()),
        suspend_state_file: resume.suspend_state_file.map(|p| p.to_path_buf()),
        links: base.links.clone(),
        nested_virt: base.nested_virt,
        gpu_metal: base.gpu_metal,
        page_reporting: base.page_reporting,
        machine: base.machine,
        mem: base.mem.clone(),
    };
    let spawned = supervisor::spawn_worker(
        &spec,
        &[
            worker_fd.as_raw_fd(),
            kbd_worker_fd.as_raw_fd(),
            ptr_worker_fd.as_raw_fd(),
            rel_ptr_worker_fd.as_raw_fd(),
            touchpad_worker_fd.as_raw_fd(),
        ],
    )?;
    let child = spawned.child;
    let pid = child.id() as i32;
    // The worker holds its own copies now; drop ours so it sees EOF / owns the read ends
    // (OwnedFd drop closes them).
    drop(worker_fd);
    drop(kbd_worker_fd);
    drop(ptr_worker_fd);
    drop(rel_ptr_worker_fd);
    drop(touchpad_worker_fd);
    // Shown-ack write half (#8 leg 2): a dup of the control socketpair end. NOTE: a dup
    // shares the open file description — setting O_NONBLOCK here would make the reader
    // thread's blocking reads on `sup` fail too. The ack writes use MSG_DONTWAIT per send.
    // (`try_clone` also sets FD_CLOEXEC, so a *relaunched* worker no longer inherits the
    // previous worker's ack fd, which the raw `libc::dup` used to leak into it.)
    let ack = sup.try_clone().context("dup'ing the shown-ack fd")?;
    Ok(WindowedWorker {
        child,
        sup,
        io: window::WorkerIo::new(pid, kbd_sup, ptr_sup, rel_ptr_sup, touchpad_sup, ack),
        spice_host: spawned.spice_host,
        qga_host: spawned.qga_host,
    })
}

/// A live windowed VM session: the swappable connection to the current worker, the shared
/// present state, and the surface-port rendezvous — everything `run_windowed`'s locals used
/// to hold. [`WindowedSession::start`] spawns the first worker and the monitor thread that
/// relaunches it across guest reboots; [`WindowedSession::run`] hands the session to the
/// AppKit window on the main thread.
pub struct WindowedSession {
    conn: Arc<window::WorkerConn>,
    shared: Arc<Mutex<window::Shared>>,
    surface_map: window::SurfaceMap,
    control: Option<control::ControlPlane>,
    resize_socket: Option<Endpoint>,
    remap: limina_input::keymap::KeyRemap,
    soft_kbd_grab: bool,
    title: String,
    mode: crate::vmlib::schema::DisplayResolution,
    hidpi: bool,
    notch: crate::vmlib::schema::NotchPolicy,
    edge_resistance: f64,
    display_pool: u32,
    /// The most RAM the guest can have, for the window's subtitle.
    mem_max_mib: u64,
    state_path: Option<PathBuf>,
    restore_frame: Option<[f64; 4]>,
    fullscreen_display: Option<u64>,
    start_fullscreen: bool,
    initial_size: (u32, u32),
    default_content: (u32, u32),
    desired_size: Arc<AtomicU64>,
    on_window_close: crate::vmlib::schema::WindowCloseAction,
    splash_save_path: Option<PathBuf>,
    restoring: bool,
    restore_splash: Option<PathBuf>,
    boot_logo: Option<Vec<u8>>,
    boot_menu: bool,
    resume_worker: std::sync::mpsc::Sender<()>,
    menu_ctx: window::MenuCtx,
}

impl WindowedSession {
    /// Spawn the first worker, wire its scanout/input/ack channels into a swappable conn, and
    /// start the background monitor that relaunches the worker across guest reboots.
    pub fn start(config: SessionConfig) -> Result<Self> {
        let SessionConfig {
            vmm_bin,
            base_args,
            mem,
            links,
            grace,
            width,
            height,
            ssh,
            control,
            resize_socket,
            remap,
            soft_kbd_grab,
            title,
            mode,
            state_path,
            restore_frame,
            fullscreen_display,
            start_fullscreen,
            default_content,
            suspend_state_file,
            snapshot_file,
            ipa_granule,
            nested_virt,
            gpu_metal,
            page_reporting,
            machine,
            on_window_close,
            splash_save_path,
            restoring,
            restore_splash,
            boot_logo,
            boot_menu,
            hidpi,
            notch,
            edge_resistance,
            display_pool,
        } = config;
        let base = WorkerBase {
            vmm_bin,
            args: base_args,
            links,
            nested_virt,
            gpu_metal,
            page_reporting,
            machine,
            mem,
        };
        let mem_max_mib = base.mem.ram_mib;

        // Close-to-suspend needs somewhere to persist the suspend and a snapshot path for the
        // worker; without both (flat-CLI runs) the policy degrades to the power-off ladder.
        let suspend_armed = suspend_state_file.is_some() && snapshot_file.is_some();
        let on_window_close = if suspend_armed {
            on_window_close
        } else {
            crate::vmlib::schema::WindowCloseAction::Shutdown
        };

        // The VM menu's per-VM context (M9.4): Suspend gating, the bundle for Show in
        // Finder (the state.toml's parent — bundle-rooted for managed VMs), and the SSH
        // forward for Copy SSH Command.
        let menu_ctx = window::MenuCtx {
            suspend_armed,
            bundle_dir: suspend_state_file
                .as_ref()
                .and_then(|p| p.parent())
                .map(|p| p.to_path_buf()),
            ssh,
        };

        // The resolution the guest is currently driven to — written by the window on every
        // resize push, read at each reboot relaunch so the fresh worker boots at it.
        let desired_size = Arc::new(AtomicU64::new(pack_size(width, height)));

        // Capability-scope the scanout IOSurfaces: register a Mach surface-port receiver the
        // worker hands its NON-global scanouts to (so strangers can't IOSurfaceLookup the guest
        // screen). On failure, fall back to global surfaces (worker detects no receiver) so the
        // VM still runs.
        let (surface_port_name, surface_map) = match window::surface_rendezvous() {
            Ok((name, map)) => (Some(name), map),
            Err(e) => {
                log::error!(
                    "surface-port rendezvous failed ({e}); scanout IOSurfaces will be GLOBAL"
                );
                (None, window::empty_surface_map())
            }
        };

        // Spawn the first worker and wire its scanout/input/ack channels into a swappable conn.
        let WindowedWorker {
            child,
            sup,
            io,
            spice_host,
            qga_host,
        } = spawn_windowed_worker(
            &base,
            grace,
            width,
            height,
            surface_port_name.as_deref(),
            supervisor::ResumePaths {
                snapshot_file: snapshot_file.as_deref(),
                suspend_state_file: suspend_state_file.as_deref(),
            },
        )?;
        attach_vdagent(control.as_ref(), spice_host);
        attach_qga(control.as_ref(), qga_host);
        let conn = window::WorkerConn::new(io);
        // `limina input` writes to the same endpoints, and follows every relaunch swap below.
        crate::inject::attach(conn.clone());
        let shared = window::Shared::new();
        window::spawn_reader(sup, shared.clone(), surface_map.clone());

        // The parked-window resume channel (task #18): the play click (window main thread)
        // sends; the monitor thread below, parked in recv() after a suspend exit, respawns.
        let (resume_tx, resume_rx) = std::sync::mpsc::channel::<()>();

        // Monitor the worker on a background thread. A guest *reboot* (distinct exit code)
        // relaunches the worker — spawn a fresh worker, swap its fds into
        // `conn`, start a new reader — keeping the SAME NSWindow open. A *suspend* exit
        // parks: the thread waits for the window's play click and respawns the same way
        // (the pending snapshot makes the spawn a restore). Any other exit (power-off,
        // error, Ctrl-C, or a boot loop) marks the worker gone so the window loop quits.
        let monitor_shared = shared.clone();
        let monitor_conn = conn.clone();
        let monitor_control = control.clone();
        let monitor_port_name = surface_port_name.clone();
        let monitor_desired = desired_size.clone();
        let monitor_surface_map = surface_map.clone();
        std::thread::spawn(move || {
            let mut child = child;
            let mut guard = supervisor::RebootGuard::new();
            loop {
                let started = std::time::Instant::now();
                let code = supervisor::monitor(child, grace, monitor_control.as_ref()).unwrap_or(0);
                let mut resuming = false;
                if !guard.should_relaunch(code, started.elapsed()) {
                    // The suspend bracket snapshotted the guest and the worker tore down:
                    // persist `[suspended]` (UI status; the snapshot file itself is what the
                    // next start's auto-resume detects and consumes). Must
                    // happen BEFORE mark_worker_exited — the window's final state save (a
                    // merge) runs on the next timer tick and the record has to exist by then.
                    // The headless twin of this lives in main.rs::run_vm.
                    if code == supervisor::WORKER_EXIT_SNAPSHOT {
                        // Before mark_worker_exited, so the window's exit path sees both
                        // flags together and saves the restore splash (M9.4).
                        window::mark_worker_suspended(&monitor_shared);
                        if let (Some(state_file), Some(snapshot)) =
                            (&suspend_state_file, &snapshot_file)
                        {
                            let sus = crate::vmlib::state::Suspended {
                                snapshot: snapshot.clone(),
                                ipa_granule: Some(ipa_granule),
                                nested_virt: Some(crate::supervisor::spawned_nested_virt()),
                                gpu_metal: Some(crate::supervisor::spawned_gpu_metal()),
                                machine: Some(crate::supervisor::spawned_machine()),
                                mem_layout: Some(crate::elastic_mem::spawned()),
                                page_reporting: Some(crate::page_reporting::spawned()),
                            };
                            match crate::vmlib::state::set_suspended(state_file, Some(sus)) {
                                Ok(()) => {
                                    log::info!("VM suspended; snapshot at {}", snapshot.display())
                                }
                                Err(e) => {
                                    log::error!("persisting the suspended state failed: {e}")
                                }
                            }
                        }
                    }
                    if code == supervisor::WORKER_EXIT_RESTORE_REFUSED
                        && let Some(snapshot) = &snapshot_file
                    {
                        supervisor::keep_refused_snapshot(snapshot, suspend_state_file.as_deref());
                        window::mark_restore_refused(&monitor_shared);
                    }
                    // A consumed snapshot (this run restored from it) has no further use once
                    // the worker is gone — free the ~half-GB. Missing file is the normal case.
                    if let Some(snapshot) = &snapshot_file {
                        let _ = std::fs::remove_file(snapshot.with_extension("bin.consumed"));
                    }
                    window::mark_worker_exited(&monitor_shared);
                    if code == supervisor::WORKER_EXIT_SNAPSHOT {
                        // Park (task #18): the window decides what this suspend means. A
                        // close/stop-triggered suspend exits the process (killing this
                        // blocked thread with it); a menu/CLI suspend leaves the window up
                        // with the play glyph, and its click lands here as a resume. The
                        // respawn below consumes the pending snapshot (take_pending_resume
                        // inside spawn_worker) — i.e. it IS a restore, one-shot by
                        // construction.
                        if resume_rx.recv().is_err() {
                            // Window gone without exiting the process — not an expected
                            // path, but nothing to do beyond staying exited.
                            break;
                        }
                        log::info!("play clicked → resuming the suspended VM in place");
                        supervisor::clear_suspend_request();
                        resuming = true;
                    } else {
                        break;
                    }
                }
                // Boot the fresh worker at the resolution the window is CURRENTLY driving,
                // not the original one (see `pack_size`).
                let (width, height) = unpack_size(monitor_desired.load(Ordering::Relaxed));
                let next = match spawn_windowed_worker(
                    &base,
                    grace,
                    width,
                    height,
                    monitor_port_name.as_deref(),
                    // The spawn decides cold-boot vs restore from the snapshot's presence —
                    // by construction, not by trusting argv (the bug that destroyed a
                    // dogfood disk). A reboot relaunch finds none (a suspend parks instead
                    // of relaunching) and cold-boots; a play-click resume finds the one the
                    // bracket just wrote and restores.
                    supervisor::ResumePaths {
                        snapshot_file: snapshot_file.as_deref(),
                        suspend_state_file: suspend_state_file.as_deref(),
                    },
                ) {
                    Ok(n) => n,
                    Err(e) => {
                        log::error!("relaunch after guest reboot failed: {e:#}; stopping");
                        // The spawn puts back a session it took and could not start.
                        let kept = snapshot_file.as_deref().is_some_and(|s| s.exists());
                        if resuming && kept {
                            window::mark_restore_refused(&monitor_shared);
                        }
                        window::mark_worker_exited(&monitor_shared);
                        if resuming && !kept {
                            window::mark_resume_dead(&monitor_shared);
                        }
                        break;
                    }
                };
                // Publish the new worker's whole endpoint set atomically; this retires the old
                // WorkerIo, whose OwnedFds close when the last snapshot of it drops. A concurrent
                // input send on the main thread holds such a snapshot, which keeps the old fds
                // open (and their numbers un-reusable) for the send's duration — so the swap can
                // never race a send onto a closed or recycled fd, and there is no manual close
                // loop. (The scanout `sup` fd is separate: its reader thread owns it and closes
                // it on EOF.)
                let pid = next.io.pid();
                // Let go of the dead worker's scanouts. Nothing else will: the release protocol
                // needs a live worker to send it, so a worker that exits leaves whatever it had
                // published pinned here — whole framebuffers, and no longer even attributable,
                // since an IOSurface bills to the task that created it. The fresh worker
                // republishes everything it needs before its first frame, and the window's
                // current contents are held by the layer, not by this map, so a parked window
                // keeps showing its frame across the resume.
                monitor_surface_map.lock().unwrap().clear_for_new_worker();
                monitor_conn.swap(next.io);
                // The fresh worker owns a fresh SPICE port; the old broker's reader is
                // already unblocking on the dead worker's closed end.
                attach_vdagent(monitor_control.as_ref(), next.spice_host);
                attach_qga(monitor_control.as_ref(), next.qga_host);
                // Before the reader starts, so the fresh worker's first lines survive it.
                window::mark_worker_swapped(&monitor_shared, resuming);
                window::spawn_reader(
                    next.sup,
                    monitor_shared.clone(),
                    monitor_surface_map.clone(),
                );
                if resuming {
                    // The exit flags described the suspended (dead) worker; clear them AFTER
                    // the swap so the window never sees "running" with a stale conn.
                    window::mark_worker_running(&monitor_shared);
                    log::info!("resumed the suspended VM in place (worker pid {pid})");
                } else if supervisor::take_reset_relaunch() {
                    log::info!("reset → cold-booted a fresh windowed VM worker (pid {pid})");
                } else {
                    log::info!("guest rebooted → relaunched the windowed VM worker (pid {pid})");
                }
                child = next.child;
            }
        });

        Ok(Self {
            hidpi,
            notch,
            edge_resistance,
            display_pool,
            mem_max_mib,
            conn,
            shared,
            surface_map,
            control,
            resize_socket,
            remap,
            soft_kbd_grab,
            title,
            mode,
            state_path,
            restore_frame,
            fullscreen_display,
            start_fullscreen,
            initial_size: (width, height),
            default_content,
            desired_size,
            on_window_close,
            splash_save_path,
            restoring,
            restore_splash,
            boot_logo,
            boot_menu,
            resume_worker: resume_tx,
            menu_ctx,
        })
    }

    /// Runs the AppKit window on this (main) thread; never returns — on quit it asks the guest
    /// agent to power off (orderly), falling back to killing the current worker's process group
    /// (`conn.pid()`). The window captures NSEvents and writes evdev events to the current
    /// worker's input fds (read from `conn`). `resize_socket` lets the resize gesture push the
    /// new window size to the worker (which forwards it to the live virtio-gpu).
    pub fn run(self, mtm: objc2::MainThreadMarker) -> ! {
        window::run(
            self.shared,
            mtm,
            self.conn,
            self.control,
            self.surface_map,
            window::WindowOptions {
                hidpi: self.hidpi,
                notch: self.notch,
                edge_resistance: self.edge_resistance,
                display_pool: self.display_pool,
                mem_max_mib: self.mem_max_mib,
                resize_socket: self.resize_socket,
                remap: self.remap,
                soft_kbd_grab: self.soft_kbd_grab,
                title: self.title,
                mode: self.mode,
                initial_size: self.initial_size,
                default_content: self.default_content,
                restore_frame: self.restore_frame,
                fullscreen_display: self.fullscreen_display,
                start_fullscreen: self.start_fullscreen,
                state_path: self.state_path,
                desired_size: self.desired_size,
                on_window_close: self.on_window_close,
                splash_save_path: self.splash_save_path,
                restoring: self.restoring,
                restore_splash: self.restore_splash,
                boot_logo: self.boot_logo,
                boot_menu: self.boot_menu,
                resume_worker: Some(self.resume_worker),
                menu_ctx: self.menu_ctx,
            },
        );
    }
}

/// Windowed run: socketpair control channel, spawn the worker in `--display-window` mode
/// (inheriting the worker end), then run the AppKit window on the main thread while a
/// background thread monitors the worker. Never returns (exits with the worker's code).
pub fn run_windowed(config: SessionConfig) -> Result<()> {
    use objc2::MainThreadMarker;

    let mtm = MainThreadMarker::new().context("the window must run on the main thread")?;
    let session = WindowedSession::start(config)?;
    session.run(mtm)
}

/// Hand a freshly-spawned worker's SPICE port to the control plane's clipboard broker.
///
/// Best-effort by design: without a control plane there is no pasteboard owner to feed, and
/// a broker that fails to start costs the stock-tier clipboard and nothing else. Dropping
/// the fd here closes the host end, which the guest simply sees as a port nobody is on.
fn attach_vdagent(control: Option<&control::ControlPlane>, spice_host: OwnedFd) {
    let Some(cp) = control else { return };
    if let Err(e) = cp.attach_vdagent(spice_host) {
        log::warn!("clipboard: no SPICE agent transport: {e:#}");
    }
}

/// Hand a freshly-spawned worker's QEMU guest-agent port to the control plane.
///
/// Best-effort for the same reason as the SPICE one above: a guest with no
/// `qemu-guest-agent` installed simply never answers, and losing the port costs only the
/// stock-tier features that ride it.
fn attach_qga(control: Option<&control::ControlPlane>, qga_host: OwnedFd) {
    let Some(cp) = control else { return };
    if let Err(e) = cp.attach_qga(qga_host) {
        log::warn!("qga: no guest-agent transport: {e:#}");
    }
}

/// Mark `fd` non-blocking so a write to a full socket fails fast (EAGAIN) instead of
/// blocking the caller. Best-effort: a failure here only forfeits the non-blocking property.
pub(crate) fn set_nonblocking(fd: libc::c_int) {
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags >= 0 {
            libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
    }
}

/// Request `bytes` of send and receive buffer on `fd` (best-effort; the kernel may clamp).
pub(crate) fn set_socket_buffer(fd: libc::c_int, bytes: libc::c_int) {
    for opt in [libc::SO_SNDBUF, libc::SO_RCVBUF] {
        unsafe {
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                opt,
                &bytes as *const _ as *const libc::c_void,
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
        }
    }
}
