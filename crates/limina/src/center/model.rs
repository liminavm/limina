// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! The control center's pure-Rust view model: one snapshot of the VM library.
//!
//! Kept AppKit-free so it is unit-testable; the controller diffs consecutive
//! snapshots and only rebuilds the row views when something actually changed.

use super::live;
use super::trouble::Trouble;
use crate::runtime_ctl::{GuestAddress, Info};
use crate::vmlib::{bundle, preflight, runtime, schema};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VmRow {
    pub bundle: bundle::VmBundle,
    /// The optional identity override, falling back to the bundle directory name.
    pub name: String,
    pub running: bool,
    /// Supervisor pid when running (0 = unknown-but-running).
    pub pid: i32,
    /// "8 vCPU · 4G..12G" — or, for a machine that cannot be read, why in one sentence.
    pub summary: String,
    /// "root.raw (40 GB) · data.raw (ro)" — the disks/cdroms line ("" = none).
    pub disks: String,
    /// The Mac's folders it shares, each with whether it is read only.
    pub shares: Vec<(std::path::PathBuf, bool)>,
    /// It can hear the Mac's microphone.
    pub mic: bool,
    /// The SSH command when it is knowable — through the forward ("ssh -p 4444 127.0.0.1") on
    /// NAT, at the guest's own address ("ssh 192.168.13.77") bridged — or what stands in for it
    /// until then. None = no network.
    pub ssh: Option<String>,
    /// The NIC has an SSH forward to move (NAT); a bridged one has none.
    pub forward: bool,
    /// vm.toml failed to load/validate: show the row (with the error) but offer no
    /// lifecycle actions except Delete.
    pub broken: bool,
    /// All there is to say about why, for its details page. Only a `broken` row has it.
    pub trouble: Option<Trouble>,
    /// Why Start cannot work right now — pre-flight's first blocker, already phrased for a
    /// person. `None` means nothing known is wrong. Only computed while stopped: a running
    /// VM holds its own disk locks, and "why can't it start" is not a question about it.
    pub blocked: Option<String>,
    /// Stopped with a suspended session waiting: Start resumes it. Read from the snapshot file,
    /// which IS the resume-pending record (`supervisor::take_pending_resume`); `state.toml`'s
    /// `[suspended]` is status only and can be stale.
    pub suspended: bool,
    /// Running, but its window is parked on a suspended guest (no worker until a click).
    pub parked: bool,
    /// From the definition: vCPUs, the memory ceiling (MiB; 0 = unreadable), whether it has a
    /// window, and how it is networked.
    pub cpus: u32,
    pub mem_max_mib: u64,
    pub windowed: bool,
    pub network: Network,
    /// The disks' capacity and what they actually take on this Mac (they are sparse), bytes.
    pub disk_capacity: u64,
    pub disk_used: u64,
    /// When the current state began, in Unix seconds: the supervisor's start while running, the
    /// suspend while suspended. `None` when unknown, and while stopped.
    pub since: Option<i64>,
    /// What it costs the Mac, as its supervisor last reported. `None` without a report.
    pub usage: Option<crate::runtime_ctl::Usage>,
    /// The picture its card shows: the last frame it presented, saved at suspend.
    pub thumbnail: Option<std::path::PathBuf>,
    /// Its colour, an index into [`crate::vmlib::colour::PALETTE`]: the one its definition keeps,
    /// or one no other machine has ([`crate::vmlib::colour::assign`]).
    pub colour: usize,
}

#[cfg(test)]
impl VmRow {
    /// A stopped machine with nothing wrong with it.
    pub fn for_test() -> Self {
        VmRow {
            bundle: bundle::VmBundle::new(std::path::Path::new("/lib/Fedora.liminavm")),
            name: "Fedora".into(),
            running: false,
            pid: 0,
            summary: String::new(),
            disks: "root.raw (64 GB) · iso: fedora.iso".into(),
            shares: Vec::new(),
            mic: false,
            ssh: None,
            forward: false,
            broken: false,
            trouble: None,
            blocked: None,
            suspended: false,
            parked: false,
            cpus: 4,
            mem_max_mib: 12 * 1024,
            windowed: true,
            network: Network::Shared,
            disk_capacity: 64 << 30,
            disk_used: 41 << 30,
            since: None,
            usage: None,
            thumbnail: None,
            colour: 1,
        }
    }
}

/// How a VM is networked, as its card says it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Network {
    None,
    Shared,
    Bridged(String),
}

/// Snapshot the whole library. A missing library is an empty list; an unreadable
/// bundle is a `broken` row, never an error (the center must always come up).
pub fn snapshot() -> Vec<VmRow> {
    let bundles = match bundle::list() {
        Ok(b) => b,
        Err(e) => {
            log::warn!("control center: cannot read the VM library: {e:#}");
            return Vec::new();
        }
    };
    // Each row with what its colour is worked out from: when it was made, and the colour its
    // definition keeps.
    let mut rows: Vec<(VmRow, String, Option<usize>)> = bundles
        .into_iter()
        .map(|b| {
            let (running, pid) = match runtime::status(&b) {
                runtime::VmStatus::Running { pid } => (true, pid),
                runtime::VmStatus::Stopped => (false, 0),
            };
            let live = if running { live::info(pid) } else { None };
            let suspended = !running && b.snapshot_bin().exists();
            let parked = live.as_ref().is_some_and(|i| i.parked);
            // A parked VM is suspended for the user, whatever its supervisor's age.
            let since = if parked {
                modified(&b.snapshot_bin())
            } else if running {
                process_start(pid)
            } else if suspended {
                modified(&b.snapshot_bin())
            } else {
                None
            };
            // Suspended: the frame saved with it. Running: what its window shows now.
            let thumbnail = if suspended || parked {
                Some(b.splash_png()).filter(|p| p.is_file())
            } else if running {
                live::picture(pid)
            } else {
                None
            };
            let usage = live.as_ref().and_then(|i| i.usage);
            match b.load() {
                Ok(cfg) => {
                    let created = cfg.identity.created.clone();
                    let kept = cfg
                        .identity
                        .colour
                        .as_deref()
                        .and_then(crate::vmlib::colour::index_of);
                    (
                        VmRow {
                            cpus: u32::from(cfg.hardware.cpus),
                            mem_max_mib: cfg.hardware.memory.max_mib().map_or(0, |m| m as u64),
                            windowed: cfg.display.window,
                            network: network_of(&cfg),
                            disk_capacity: disk_bytes(&b, &cfg).0,
                            disk_used: disk_bytes(&b, &cfg).1,
                            parked,
                            since,
                            usage,
                            thumbnail: thumbnail.clone(),
                            name: b.display_name(&cfg),
                            summary: summarize(&cfg),
                            disks: disks_line(&b, &cfg),
                            shares: cfg.shares.iter().map(|s| (s.path.clone(), s.ro)).collect(),
                            mic: cfg.hardware.snd && cfg.hardware.mic,
                            ssh: ssh_line(&cfg, running, live.as_ref()),
                            forward: cfg
                                .network()
                                .is_some_and(|n| n.mode == schema::NetMode::Nat),
                            blocked: (!running).then(|| blocking_reason(&b, &cfg)).flatten(),
                            running,
                            pid,
                            broken: false,
                            trouble: None,
                            suspended,
                            bundle: b,
                            colour: 0,
                        },
                        created,
                        kept,
                    )
                }
                Err(e) => {
                    let trouble = Trouble::of(&b, &e);
                    (
                        VmRow {
                            cpus: 0,
                            mem_max_mib: 0,
                            // Not the definition's to say: the run's.
                            windowed: live.as_ref().is_some_and(|i| i.windowed),
                            network: Network::None,
                            disk_capacity: 0,
                            disk_used: 0,
                            parked,
                            since,
                            usage,
                            thumbnail,
                            name: b.dir_name(),
                            summary: trouble.reason.clone(),
                            disks: String::new(),
                            shares: Vec::new(),
                            mic: false,
                            ssh: None,
                            forward: false,
                            blocked: Some(format!("{e:#}")),
                            running,
                            pid,
                            broken: true,
                            trouble: Some(trouble),
                            suspended,
                            bundle: b,
                            colour: 0,
                        },
                        String::new(),
                        None,
                    )
                }
            }
        })
        .collect();
    let keys: Vec<String> = rows.iter().map(|(r, _, _)| r.bundle.dir_name()).collect();
    let colours = crate::vmlib::colour::assign(
        &rows
            .iter()
            .zip(&keys)
            .map(|((_, created, kept), key)| crate::vmlib::colour::Machine {
                key,
                created,
                kept: *kept,
            })
            .collect::<Vec<_>>(),
    );
    for ((row, _, _), colour) in rows.iter_mut().zip(colours) {
        row.colour = colour;
    }
    let rows: Vec<VmRow> = rows.into_iter().map(|(r, _, _)| r).collect();
    let running: Vec<i32> = rows.iter().filter(|r| r.running).map(|r| r.pid).collect();
    live::retain(&running);
    rows
}

/// The machines a background operation (suspend, reset) is working on, for the card's
/// "Working…".
///
/// An operation's end is not the moment its card may change: the snapshot on screen may have
/// been taken while the operation still ran, and would show the machine as it was before (a
/// suspended machine as running, for the second until the next snapshot). So an ended operation
/// stays busy until a snapshot started after its end has landed.
#[derive(Default)]
pub struct Operations {
    /// Each machine at work, and when its operation ended (`None` while it runs).
    on: std::sync::Mutex<HashMap<PathBuf, Option<std::time::Instant>>>,
}

impl Operations {
    /// Mark `path` at work. `false`, and nothing changes, when something already is.
    pub fn start(&self, path: &Path) -> bool {
        let mut on = self.lock();
        if on.get(path).is_some_and(Option::is_none) {
            return false;
        }
        on.insert(path.to_path_buf(), None);
        true
    }

    pub fn end(&self, path: &Path) {
        self.lock()
            .insert(path.to_path_buf(), Some(std::time::Instant::now()));
    }

    pub fn is_busy(&self, path: &Path) -> bool {
        self.lock().contains_key(path)
    }

    /// A snapshot started at `taken` has landed: what ended before it, it shows.
    pub fn seen(&self, taken: std::time::Instant) {
        self.lock()
            .retain(|_, ended| ended.is_none_or(|e| e >= taken));
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<PathBuf, Option<std::time::Instant>>> {
        self.on.lock().unwrap_or_else(|p| p.into_inner())
    }
}

/// Takes [`snapshot`]s off the main thread, one at a time.
///
/// A snapshot `stat()`s every VM's disks, and a dead network mount can block one for seconds;
/// on the AppKit main thread that froze the control center. A request while one is still in
/// flight is dropped rather than queued: the next tick asks again, so a hung mount costs ticks,
/// not a growing pile of blocked threads.
#[derive(Default)]
pub struct Snapshotter {
    inner: std::sync::Arc<SnapshotSlot>,
}

#[derive(Default)]
struct SnapshotSlot {
    busy: std::sync::atomic::AtomicBool,
    /// The finished snapshot, and when it was started.
    done: std::sync::Mutex<Option<(std::time::Instant, Vec<VmRow>)>>,
}

/// Frees the slot for the next request however the snapshot thread ends, panics included.
struct Busy(std::sync::Arc<SnapshotSlot>);

impl Drop for Busy {
    fn drop(&mut self) {
        self.0
            .busy
            .store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

impl Snapshotter {
    /// Start a snapshot unless one is already running. Returns whether one started.
    pub fn request(&self) -> bool {
        self.request_with(snapshot)
    }

    fn request_with(&self, take: impl FnOnce() -> Vec<VmRow> + Send + 'static) -> bool {
        use std::sync::atomic::Ordering;
        if self.inner.busy.swap(true, Ordering::SeqCst) {
            return false;
        }
        let busy = Busy(self.inner.clone());
        std::thread::Builder::new()
            .name("center-snapshot".into())
            .spawn(move || {
                let started = std::time::Instant::now();
                let rows = take();
                *busy.0.done.lock().unwrap_or_else(|p| p.into_inner()) = Some((started, rows));
                drop(busy);
            })
            .is_ok()
    }

    /// The newest finished snapshot not yet taken, with when it was started.
    pub fn take(&self) -> Option<(std::time::Instant, Vec<VmRow>)> {
        self.inner
            .done
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
    }
}

/// Pre-flight's verdict for the row, at the depth a 1 s refresh can afford: stat-only, no
/// opening every disk read-write and no port probes (those wait for the click).
fn blocking_reason(bundle: &bundle::VmBundle, cfg: &schema::VmConfig) -> Option<String> {
    preflight::check(bundle, cfg, preflight::Depth::Cheap)
        .first_blocker()
        .map(|f| f.to_string())
}

fn network_of(cfg: &schema::VmConfig) -> Network {
    match cfg.network() {
        None => Network::None,
        Some(n) if n.mode == schema::NetMode::Bridged => {
            Network::Bridged(n.uplink.clone().unwrap_or_default())
        }
        Some(_) => Network::Shared,
    }
}

/// The disks' capacity and what they take on disk (allocated blocks: images are sparse), bytes.
/// A missing disk counts as nothing.
fn disk_bytes(bundle: &bundle::VmBundle, cfg: &schema::VmConfig) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    cfg.disks
        .iter()
        .filter_map(|d| std::fs::metadata(bundle.resolve_path(&d.path)).ok())
        .fold((0, 0), |(cap, used), m| {
            (cap + m.len(), used + m.blocks() * 512)
        })
}

/// When `path` was last written, in Unix seconds.
pub(super) fn modified(path: &std::path::Path) -> Option<i64> {
    let t = std::fs::metadata(path).ok()?.modified().ok()?;
    let secs = t.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs();
    i64::try_from(secs).ok()
}

/// When process `pid` started, in Unix seconds.
fn process_start(pid: i32) -> Option<i64> {
    if pid <= 0 {
        return None;
    }
    // SAFETY: zeroed POD that proc_pidinfo fills; the size passed is the buffer's.
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let n = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            &mut info as *mut libc::proc_bsdinfo as *mut libc::c_void,
            size,
        )
    };
    (n == size)
        .then(|| i64::try_from(info.pbi_start_tvsec).ok())
        .flatten()
}

fn summarize(cfg: &schema::VmConfig) -> String {
    let mem = cfg.hardware.memory.0.clone();
    format!("{} vCPU · {mem}", cfg.hardware.cpus)
}

/// One line describing the attached storage: in-bundle disks by file name with their
/// size, external disks by path, cdroms marked `iso:`.
fn disks_line(bundle: &bundle::VmBundle, cfg: &schema::VmConfig) -> String {
    let mut parts: Vec<String> = Vec::new();
    for d in &cfg.disks {
        let resolved = bundle.resolve_path(&d.path);
        let shown = if d.path.is_absolute() {
            d.path.display().to_string()
        } else {
            d.path
                .file_name()
                .map(|f| f.to_string_lossy().into_owned())
                .unwrap_or_else(|| d.path.display().to_string())
        };
        let size = std::fs::metadata(&resolved)
            .map(|m| format!(" ({})", human_size(m.len())))
            .unwrap_or_else(|_| " (missing)".into());
        let ro = if d.ro { " ro" } else { "" };
        parts.push(format!("{shown}{size}{ro}"));
    }
    for c in &cfg.cdroms {
        let shown = c
            .path
            .file_name()
            .map(|f| f.to_string_lossy().into_owned())
            .unwrap_or_else(|| c.path.display().to_string());
        parts.push(format!("iso: {shown}"));
    }
    parts.join(" · ")
}

/// The SSH line — the actual copyable command whenever the port is knowable.
/// For a running VM the truth is what its supervisor reports (`live`: the port
/// auto-allocates from 2222 when not pinned, and can move while it runs), falling
/// back to the pinned port until the first report. A stopped VM with a pinned port
/// shows the same command (it's what to use after Start); auto-port + stopped is
/// the one unknowable case. A bridged VM is reached at its own address, which only
/// its supervisor knows, once the LAN's DHCP server has given it one.
fn ssh_line(cfg: &schema::VmConfig, running: bool, live: Option<&Info>) -> Option<String> {
    let net = cfg.network()?;
    if net.mode == schema::NetMode::Bridged {
        let on = net.uplink.as_deref().unwrap_or("?");
        return Some(match live.map(|i| &i.address) {
            _ if !running => format!("bridged on {on}"),
            Some(GuestAddress::At(ip)) => format!("ssh {ip}"),
            Some(GuestAddress::Failed(why)) => format!("network failed: {why}"),
            _ => format!("bridged on {on}: waiting for an address"),
        });
    }
    let live_port = live.and_then(|i| i.ssh_port);
    let pinned = (net.ssh_port != 0).then_some(net.ssh_port);
    let port = if running {
        live_port.or(pinned)
    } else {
        pinned
    };
    match (port, running) {
        (Some(p), _) => Some(format!("ssh -p {p} 127.0.0.1")),
        (None, false) => Some("ssh: port assigned at start".into()),
        // Running, but its supervisor has not reported yet (or cannot: a build from
        // before the runtime socket).
        (None, true) => Some("ssh: port not yet known".into()),
    }
}

fn human_size(bytes: u64) -> String {
    const G: u64 = 1024 * 1024 * 1024;
    const M: u64 = 1024 * 1024;
    if bytes >= 10 * G {
        format!("{} GB", bytes / G)
    } else if bytes >= G {
        format!("{:.1} GB", bytes as f64 / G as f64)
    } else {
        format!("{} MB", bytes.div_ceil(M).max(1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vmlib::import::{CreateOpts, ImportMode, create};
    use crate::vmlib::schema::Memory;

    /// A snapshot that hangs (a dead mount under a disk) holds one thread, never the caller, and
    /// never a second thread: requests while it runs are dropped, and the next one after it
    /// finishes starts fresh.
    #[test]
    fn a_hung_snapshot_skips_requests_instead_of_queueing_them() {
        let s = Snapshotter::default();
        let (release, gate) = std::sync::mpsc::channel::<()>();
        assert!(s.request_with(move || {
            gate.recv().ok();
            Vec::new()
        }));
        assert!(
            !s.request_with(Vec::new),
            "a second request while one runs is dropped"
        );
        assert!(s.take().is_none(), "nothing finished yet");

        release.send(()).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let rows = loop {
            if let Some((_, r)) = s.take() {
                break r;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the snapshot never landed"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        };
        assert!(rows.is_empty());
        assert!(s.take().is_none(), "taken once");
        // The slot is free again once the thread is done with it.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !s.request_with(Vec::new) {
            assert!(std::time::Instant::now() < deadline, "the slot never freed");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// An operation that ends between a snapshot's start and its landing must not let that
    /// snapshot's stale row show: the machine stays busy until a later snapshot lands.
    #[test]
    fn an_ended_operation_stays_busy_until_a_later_snapshot_lands() {
        let ops = Operations::default();
        let vm = Path::new("/lib/a.liminavm");
        assert!(!ops.is_busy(vm));
        assert!(ops.start(vm));
        assert!(!ops.start(vm), "two at once");
        let before = std::time::Instant::now();
        ops.seen(before);
        assert!(ops.is_busy(vm), "running operations stay busy");
        std::thread::sleep(std::time::Duration::from_millis(2));
        ops.end(vm);
        assert!(ops.start(vm), "the next need not wait for the screen");
        ops.end(vm);
        ops.seen(before);
        assert!(
            ops.is_busy(vm),
            "a snapshot from before the end shows the old state"
        );
        ops.seen(std::time::Instant::now());
        assert!(
            !ops.is_busy(vm),
            "a snapshot from after the end shows the new one"
        );
    }

    #[test]
    fn snapshot_lists_vms_and_tolerates_broken_bundles() {
        let _guard = crate::vmlib::bundle::tests::env_lock();
        let lib = crate::vmlib::bundle::tests::scratch_library("model");
        unsafe { std::env::set_var("LIMINA_VM_LIBRARY", &lib) };

        let src = lib.join("img.raw");
        std::fs::write(&src, vec![0u8; 2 * 1024 * 1024]).unwrap();
        create(
            &CreateOpts {
                name: "Alpha".into(),
                disk: Some(src),
                import_mode: ImportMode::CloneIntoBundle,
                blank_size: None,
                cdrom: None,
                cpus: 2,
                memory: Memory("2G".into()),
                ssh_port: 2299,
                window: true,
            },
            &lib,
        )
        .unwrap();
        // A "bundle" whose vm.toml is garbage must surface as a broken row.
        let bad = lib.join("Trash.liminavm");
        std::fs::create_dir_all(&bad).unwrap();
        std::fs::write(bad.join("vm.toml"), "not [valid").unwrap();

        let rows = snapshot();
        assert_eq!(rows.len(), 2);
        let alpha = rows.iter().find(|r| r.name == "Alpha").unwrap();
        assert!(!alpha.broken);
        assert!(!alpha.running);
        assert_eq!(alpha.summary, "2 vCPU · 2G");
        assert_eq!(alpha.disks, "root.raw (2 MB)");
        assert_eq!(alpha.ssh.as_deref(), Some("ssh -p 2299 127.0.0.1"));
        let trash = rows.iter().find(|r| r.name == "Trash").unwrap();
        assert!(trash.broken);
        assert!(trash.trouble.is_some());

        unsafe { std::env::remove_var("LIMINA_VM_LIBRARY") };
        std::fs::remove_dir_all(&lib).ok();
    }

    /// A machine that cannot be read says why in one plain sentence: no parser diagram, no path.
    #[test]
    fn a_machine_that_cannot_be_read_says_why_in_a_sentence() {
        let _guard = crate::vmlib::bundle::tests::env_lock();
        let lib = crate::vmlib::bundle::tests::scratch_library("unreadable");
        unsafe { std::env::set_var("LIMINA_VM_LIBRARY", &lib) };
        for (name, text) in [
            ("Bad", Some("this is [not toml\n")),
            ("Gone", None),
            ("Newer", Some("config_version = 99\n")),
        ] {
            let dir = lib.join(format!("{name}.liminavm"));
            std::fs::create_dir_all(&dir).unwrap();
            if let Some(text) = text {
                std::fs::write(dir.join("vm.toml"), text).unwrap();
            }
        }
        let rows = snapshot();
        let said = |name: &str| {
            let row = rows.iter().find(|r| r.name == name).unwrap();
            assert!(row.broken, "{name}");
            crate::center::cards::config_lines(row)
        };
        assert_eq!(
            said("Bad"),
            ["Line 1 of vm.toml is not valid: key with no value.", ""]
        );
        assert_eq!(said("Gone"), ["vm.toml is missing.", ""]);
        assert_eq!(said("Newer"), ["It was made by a newer Limina.", ""]);

        unsafe { std::env::remove_var("LIMINA_VM_LIBRARY") };
        std::fs::remove_dir_all(&lib).ok();
    }

    /// The row must carry *why* Start is unavailable, not merely render "(missing)" in the
    /// disks line and leave the button live.
    #[test]
    fn a_vm_whose_disk_is_gone_reports_why_it_cannot_start() {
        let _guard = crate::vmlib::bundle::tests::env_lock();
        let lib = crate::vmlib::bundle::tests::scratch_library("blocked");
        unsafe { std::env::set_var("LIMINA_VM_LIBRARY", &lib) };

        let src = lib.join("img.raw");
        std::fs::write(&src, vec![0u8; 2 * 1024 * 1024]).unwrap();
        let mut opts = crate::vmlib::bundle::tests::basic_opts("Alpha");
        opts.disk = Some(src);
        let bundle = create(&opts, &lib).unwrap();

        // The row reports the first blocker, and whether this host has a built GOP firmware
        // is not what this test is about: satisfy it with a stand-in so the only thing that
        // can block is the definition itself.
        let firmware = lib.join("firmware.fd");
        std::fs::write(&firmware, b"").unwrap();
        let mut cfg = bundle.load().unwrap();
        cfg.boot.firmware = Some(firmware);
        bundle.save(&cfg).unwrap();

        // Healthy: nothing to report about starting.
        let row = snapshot().into_iter().find(|r| r.name == "Alpha").unwrap();
        assert_eq!(row.blocked, None, "{:?}", row.disks);

        std::fs::remove_file(bundle.resolve_path(&cfg.disks[0].path)).unwrap();

        let row = snapshot().into_iter().find(|r| r.name == "Alpha").unwrap();
        assert!(!row.broken, "a missing disk is not a broken definition");
        assert_eq!(row.disks, "root.raw (missing)");
        let why = row
            .blocked
            .expect("the row must say why Start is unavailable");
        assert!(why.contains("not found"), "{why}");

        unsafe { std::env::remove_var("LIMINA_VM_LIBRARY") };
        std::fs::remove_dir_all(&lib).ok();
    }

    /// The row offers Resume and Discard exactly while a snapshot is waiting.
    #[test]
    fn a_stopped_vm_with_a_snapshot_reads_as_suspended() {
        let _guard = crate::vmlib::bundle::tests::env_lock();
        let lib = crate::vmlib::bundle::tests::scratch_library("suspended-row");
        unsafe { std::env::set_var("LIMINA_VM_LIBRARY", &lib) };
        let bundle = create(&crate::vmlib::bundle::tests::basic_opts("Alpha"), &lib).unwrap();

        let row = snapshot().into_iter().find(|r| r.name == "Alpha").unwrap();
        assert!(!row.suspended);

        std::fs::create_dir_all(bundle.run_dir()).unwrap();
        std::fs::write(bundle.snapshot_bin(), b"snapshot").unwrap();
        let row = snapshot().into_iter().find(|r| r.name == "Alpha").unwrap();
        assert!(row.suspended);

        bundle.discard_suspend().unwrap();
        let row = snapshot().into_iter().find(|r| r.name == "Alpha").unwrap();
        assert!(!row.suspended);

        unsafe { std::env::remove_var("LIMINA_VM_LIBRARY") };
        std::fs::remove_dir_all(&lib).ok();
    }

    fn port(p: u16) -> Info {
        Info {
            ssh_port: Some(p),
            ..Info::default()
        }
    }

    #[test]
    fn a_bridged_vm_is_reached_at_the_address_its_supervisor_reports() {
        let _guard = crate::vmlib::bundle::tests::env_lock();
        let lib = crate::vmlib::bundle::tests::scratch_library("bridgedline");
        let opts = crate::vmlib::bundle::tests::basic_opts("Lan");
        let mut cfg = create(&opts, &lib).unwrap().load().unwrap();
        std::fs::remove_dir_all(&lib).ok();
        cfg.networks[0].mode = schema::NetMode::Bridged;
        cfg.networks[0].uplink = Some("en0".into());

        assert_eq!(
            ssh_line(&cfg, false, None).as_deref(),
            Some("bridged on en0")
        );
        assert_eq!(
            ssh_line(&cfg, true, None).as_deref(),
            Some("bridged on en0: waiting for an address")
        );
        let at = Info {
            address: GuestAddress::At("192.168.13.77".parse().unwrap()),
            ..Info::default()
        };
        assert_eq!(
            ssh_line(&cfg, true, Some(&at)).as_deref(),
            Some("ssh 192.168.13.77")
        );
        let failed = Info {
            address: GuestAddress::Failed("vmnet_start_interface did not answer".into()),
            ..Info::default()
        };
        assert_eq!(
            ssh_line(&cfg, true, Some(&failed)).as_deref(),
            Some("network failed: vmnet_start_interface did not answer")
        );
    }

    #[test]
    fn ssh_line_prefers_the_supervisors_port_when_running() {
        let _guard = crate::vmlib::bundle::tests::env_lock();
        let lib = crate::vmlib::bundle::tests::scratch_library("sshline");
        let mut opts = crate::vmlib::bundle::tests::basic_opts("Net");
        opts.ssh_port = 0;
        let cfg = create(&opts, &lib).unwrap().load().unwrap();

        // Stopped, auto port: no command to show yet.
        assert_eq!(
            ssh_line(&cfg, false, None).as_deref(),
            Some("ssh: port assigned at start")
        );
        // Running, before the supervisor reports.
        assert_eq!(
            ssh_line(&cfg, true, None).as_deref(),
            Some("ssh: port not yet known")
        );
        // Running: the supervisor's port wins.
        assert_eq!(
            ssh_line(&cfg, true, Some(&port(2223))).as_deref(),
            Some("ssh -p 2223 127.0.0.1")
        );

        // Pinned: shown while stopped, and until the supervisor reports a port it moved to.
        let mut pinned = cfg.clone();
        pinned.networks[0].ssh_port = 2299;
        assert_eq!(
            ssh_line(&pinned, false, None).as_deref(),
            Some("ssh -p 2299 127.0.0.1")
        );
        assert_eq!(
            ssh_line(&pinned, true, None).as_deref(),
            Some("ssh -p 2299 127.0.0.1")
        );
        assert_eq!(
            ssh_line(&pinned, true, Some(&port(2300))).as_deref(),
            Some("ssh -p 2300 127.0.0.1")
        );

        std::fs::remove_dir_all(&lib).ok();
    }

    #[test]
    fn human_sizes_read_naturally() {
        assert_eq!(human_size(40 * 1024 * 1024 * 1024), "40 GB");
        assert_eq!(human_size(3 * 1024 * 1024 * 1024 / 2), "1.5 GB");
        assert_eq!(human_size(2 * 1024 * 1024), "2 MB");
    }
}
