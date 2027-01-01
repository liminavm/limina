// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! Pre-flight: decide, before spawning anything, whether a managed VM can start.
//!
//! Implements Layer 1 of `docs/design/vm-start-preflight.md`. Pure supervisor-side policy —
//! no AppKit, no process spawning — so every check is unit-testable without HVF.
//!
//! Four invariants make the result trustworthy rather than one more thing to distrust:
//!
//! 1. **Read-only.** Nothing here creates, touches, or leaves a lock held. A pre-flight that
//!    "helpfully" repaired state would re-create the shadow-library hazard that
//!    `vm-definitions.md` §8.4 exists to prevent.
//! 2. **Conservative bias.** A check that cannot *prove* a failure emits a [`Severity::Warning`],
//!    never a [`Severity::Blocker`]. Pre-flight must never be the reason a VM that would have
//!    booted does not — so an inconclusive probe (an unopenable file, an unknown errno) yields
//!    nothing at all.
//! 3. **Advisory; the start path stays authoritative.** There is an irreducible gap between
//!    checking and spawning, so `run_vm` keeps every check it already had. This front-runs
//!    them, it does not replace them.
//! 4. **One implementation per check.** [`validate_disk_path`] and [`canonical_key`] live here
//!    and the start path calls them, so the pre-spawn refusal and the supervisor's own error
//!    are the same string rather than two that drift.
//!
//! Deliberately *not* checked, because degrading is the designed behaviour and a Blocker here
//! would fight the two-tier guarantee: GPU/venus availability, control-plane bind failures,
//! free host disk space (every image is sparse), configured memory versus host RAM, and the
//! worker's codesigning — the `hv_vm_create` call is the honest oracle for that one, so it is
//! Layer 2's job (`center::spawn`) to recognise the error rather than predict it.

use std::fmt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

use anyhow::Result;

use crate::vmlib::resume;
use crate::vmlib::rules;
use crate::vmlib::state::SavedDisk;
use crate::vmlib::{
    bundle::VmBundle,
    runtime,
    schema::{NetMode, NetworkEntry, VmConfig},
};

/// How much work a caller is willing to pay for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Depth {
    /// Stat-only. Cheap enough for the control center's 1 s refresh across the whole library.
    Cheap,
    /// Everything, including probes that open files or bind sockets. Click and CLI paths only.
    Full,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    /// The VM will start, but something worth saying is true of how.
    Warning,
    /// Starting cannot succeed; refuse before spawning.
    Blocker,
}

/// The stable identity of a finding. Tests assert on this, never on the prose, so messages
/// stay free to improve.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Code {
    BundleUnavailable,
    LockUnreadable,
    AlreadyRunning,
    DiskMissing,
    DiskUnreadable,
    DiskNotAFile,
    /// A qcow2 image whose header names another file, without the user having vouched for it.
    DiskNamesAFile,
    DiskInUse,
    CdromMissing,
    ImageAttachedTwice,
    ShareMissing,
    ShareNotADirectory,
    ShareIsSymlink,
    CpusZero,
    CpusExceedHost,
    MemoryUnparsable,
    MemoryTooLittle,
    SshPortTooLow,
    SshPortInUse,
    NetworksIgnored,
    UplinkUnnamed,
    UplinkMissing,
    UplinkNotBridgeable,
    FirmwareMissing,
    FirmwareUnresolvable,
    SuspendedGranuleCoarser,
    SuspendedDiskChanged,
    /// The file that says what the suspended session was started with is gone or unreadable.
    SuspendedRecordMissing,
    /// A setting the suspended guest has to be given again is another now.
    SuspendedSettingChanged,
}

impl Code {
    /// The suspended session cannot be resumed. Without it, the machine can start.
    pub fn is_about_the_session(self) -> bool {
        matches!(
            self,
            Code::SuspendedGranuleCoarser
                | Code::SuspendedDiskChanged
                | Code::SuspendedRecordMissing
                | Code::SuspendedSettingChanged
        )
    }
}

#[derive(Debug, Clone)]
pub struct Finding {
    pub code: Code,
    pub severity: Severity,
    /// The resolved absolute path, or the config key — never the relative spelling.
    pub subject: String,
    pub message: String,
    /// What to actually do about it.
    pub remedy: Option<String>,
}

impl Finding {
    fn blocker(code: Code, subject: impl Into<String>, message: impl Into<String>) -> Self {
        Finding {
            code,
            severity: Severity::Blocker,
            subject: subject.into(),
            message: message.into(),
            remedy: None,
        }
    }

    fn warning(code: Code, subject: impl Into<String>, message: impl Into<String>) -> Self {
        Finding {
            code,
            severity: Severity::Warning,
            subject: subject.into(),
            message: message.into(),
            remedy: None,
        }
    }

    fn with_remedy(mut self, remedy: impl Into<String>) -> Self {
        self.remedy = Some(remedy.into());
        self
    }
}

impl fmt::Display for Finding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message)?;
        if let Some(r) = &self.remedy {
            write!(f, " ({r})")?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Default)]
pub struct Report {
    pub findings: Vec<Finding>,
}

impl Report {
    pub fn blockers(&self) -> impl Iterator<Item = &Finding> {
        self.findings
            .iter()
            .filter(|f| f.severity == Severity::Blocker)
    }

    pub fn is_startable(&self) -> bool {
        self.blockers().next().is_none()
    }

    /// The first blocker, for the one-line "why is this row's play button disabled" surface.
    pub fn first_blocker(&self) -> Option<&Finding> {
        self.blockers().next()
    }

    /// Turn blockers into the error a caller returns instead of spawning. Every blocker is
    /// listed — fixing one only to be told about the next is its own kind of silence.
    pub fn ensure_startable(&self) -> Result<()> {
        let blockers: Vec<String> = self.blockers().map(|f| f.to_string()).collect();
        if blockers.is_empty() {
            return Ok(());
        }
        Err(anyhow::anyhow!(blockers.join("\n")))
    }
}

/// Validate a disk/cdrom backing path: it must exist and be a regular file or a block device.
/// Distinguishes "not found" (likely a typo, or wanted `:create`) from "permission denied".
///
/// The start path calls this too (`build_disk_args`), so the refusal the user sees before the
/// spawn and the one the supervisor would have produced are the same text.
pub fn validate_disk_path(path: &Path) -> Result<()> {
    use std::os::unix::fs::FileTypeExt;
    match std::fs::metadata(path) {
        Ok(m) => {
            anyhow::ensure!(
                m.is_file() || m.file_type().is_block_device(),
                "--disk path is not a regular file or block device: {path:?}"
            );
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(anyhow::anyhow!(
            "--disk path not found: {path:?} (pass :create=SIZE to make a new disk)"
        )),
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => Err(anyhow::anyhow!(
            "--disk path not accessible (permission denied): {path:?}"
        )),
        Err(e) => Err(e).map_err(|e| anyhow::anyhow!("stat --disk path {path:?}: {e}")),
    }
}

/// The identity of a backing image for duplicate detection: its canonical path when that
/// resolves, else the path as given. Shared with `build_disk_args` so both agree on what
/// "the same image twice" means.
pub fn canonical_key(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

/// Run the checks a caller is willing to pay for. Never fails: an inconclusive probe produces
/// no finding rather than a guess (invariant 2).
pub fn check(bundle: &VmBundle, cfg: &VmConfig, depth: Depth) -> Report {
    let mut f = Vec::new();
    check_bundle(bundle, &mut f);
    check_hardware(cfg, &mut f);
    check_images(bundle, cfg, depth, &mut f);
    check_shares(cfg, &mut f);
    check_network(cfg, depth, &mut f);
    check_firmware(bundle, cfg, &mut f);
    check_suspended(bundle, cfg, &mut f);
    if depth == Depth::Full {
        check_running(bundle, &mut f);
    }
    Report { findings: f }
}

fn check_bundle(bundle: &VmBundle, out: &mut Vec<Finding>) {
    if !bundle.path.is_dir() {
        out.push(
            Finding::blocker(
                Code::BundleUnavailable,
                bundle.path.display().to_string(),
                format!(
                    "the VM bundle is not available at {}",
                    bundle.path.display()
                ),
            )
            .with_remedy("the volume holding it may not be mounted"),
        );
        return;
    }
    // `runtime::state` reads an unopenable lock as Stopped, so a bundle we cannot read
    // presents as startable and then fails at acquire. Say so instead.
    let lock = bundle.run_dir().join("lock");
    if let Err(e) = std::fs::File::open(&lock)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        out.push(Finding::blocker(
            Code::LockUnreadable,
            lock.display().to_string(),
            format!("cannot read the VM's run lock at {}: {e}", lock.display()),
        ));
    }
}

/// The way out of every finding about a session, for the control center and the command line.
const DISCARD: &str = "boot it fresh, use Discard Suspended Session… (--discard-suspend)";

/// A suspended session can resume under the granule it was saved with or a finer one, never a
/// coarser one: the guest's layout already has 4 KiB-granular blob maps a 16 KiB stage 2 cannot
/// express, and the restore fails part-way through its replay. A record that predates the
/// granule says nothing, and a pending resume without its snapshot is not a resume.
fn check_suspended(bundle: &VmBundle, cfg: &VmConfig, out: &mut Vec<Finding>) {
    if bundle.session().is_none() {
        return;
    }
    let found = resume::find(&bundle.snapshot_bin(), &bundle.state_toml());
    if let resume::Found::Missing(why) = &found {
        out.push(
            Finding::blocker(
                Code::SuspendedRecordMissing,
                bundle.shown_name(),
                resume::refusal(why),
            )
            .with_remedy(format!("to resume, put the file back. To {DISCARD}")),
        );
    }
    let Some(record) = found.record() else {
        return;
    };
    if let Some(saved) = &record.disks {
        check_suspended_disks(bundle, cfg, saved, out);
    }
    let changed: Vec<String> = record
        .held
        .as_ref()
        .map(|was| rules::changed(was, cfg))
        .unwrap_or_default();
    if !changed.is_empty() {
        out.push(
            Finding::blocker(
                Code::SuspendedSettingChanged,
                "vm.toml",
                format!("{} changed since it was suspended", changed.join(", ")),
            )
            .with_remedy(format!(
                "to resume, set {} back in vm.toml. To {DISCARD}",
                if changed.len() == 1 { "it" } else { "them" }
            )),
        );
    }
    let Some(saved) = record.ipa_granule else {
        return;
    };
    let now = cfg.hardware.ipa_granule;
    if now.bytes() > saved.bytes() {
        out.push(
            Finding::blocker(
                Code::SuspendedGranuleCoarser,
                "hardware.ipa_granule",
                format!(
                    "it was suspended with {} memory pages and is now set to {}: a suspended \
                     guest cannot resume under coarser pages than it was saved with",
                    saved.label(),
                    now.label()
                ),
            )
            .with_remedy(format!(
                "to resume, set Memory pages back to {}. To {DISCARD}",
                saved.label()
            )),
        );
    }
}

/// A suspended guest goes on with what it knew of its disks. Resumed onto others, or onto its own
/// after something else has written to them, it destroys them.
fn check_suspended_disks(
    bundle: &VmBundle,
    cfg: &VmConfig,
    saved: &[SavedDisk],
    out: &mut Vec<Finding>,
) {
    let changed = if saved.len() != cfg.disks.len() {
        Some((
            "disk".to_string(),
            format!(
                "it was suspended with {} disk{} and now has {}",
                saved.len(),
                if saved.len() == 1 { "" } else { "s" },
                cfg.disks.len()
            ),
        ))
    } else {
        saved.iter().zip(&cfg.disks).find_map(|(was, d)| {
            let path = bundle.resolve_path(&d.path);
            // One that is not there has a finding of its own.
            let now = SavedDisk::of(&path, d.ro).ok()?;
            let how = was.change(&now)?;
            // As vm.toml has it: the way to the machine's own folder says nothing here.
            let shown = d.path.display().to_string();
            Some((
                shown.clone(),
                format!("{shown} {how} since it was suspended"),
            ))
        })
    };
    if let Some((subject, how)) = changed {
        out.push(
            Finding::blocker(
                Code::SuspendedDiskChanged,
                subject,
                format!("{how}: resuming it would damage what is on the disk"),
            )
            .with_remedy(format!(
                "to resume, put the disk back as it was. To {DISCARD}"
            )),
        );
    }
}

fn check_running(bundle: &VmBundle, out: &mut Vec<Finding>) {
    if let Some(pid) = runtime::state_told(bundle, |_| Default::default()).pid() {
        out.push(Finding::blocker(
            Code::AlreadyRunning,
            bundle.shown_name(),
            format!(
                "{} is already running (supervisor pid {pid})",
                bundle.shown_name()
            ),
        ));
    }
}

fn check_hardware(cfg: &VmConfig, out: &mut Vec<Finding>) {
    if cfg.hardware.cpus == 0 {
        out.push(Finding::blocker(
            Code::CpusZero,
            "hardware.cpus",
            "hardware.cpus is 0; a VM needs at least one vCPU",
        ));
    } else if let Ok(host) = std::thread::available_parallelism() {
        // A Warning, not a Blocker: oversubscribing is legal, merely unwise.
        if usize::from(cfg.hardware.cpus) > host.get() {
            out.push(Finding::warning(
                Code::CpusExceedHost,
                "hardware.cpus",
                format!(
                    "hardware.cpus is {} but the host has {} logical CPUs",
                    cfg.hardware.cpus,
                    host.get()
                ),
            ));
        }
    }
    let memory = &cfg.hardware.memory;
    match memory.max_mib() {
        Err(e) => out.push(Finding::blocker(
            Code::MemoryUnparsable,
            "hardware.memory",
            format!("hardware.memory is not a usable size: {e:#}"),
        )),
        Ok(mib) => {
            if let Err(e) = memory.enough(mib) {
                out.push(Finding::blocker(
                    Code::MemoryTooLittle,
                    "hardware.memory",
                    format!("hardware.memory: {e}"),
                ));
            }
        }
    }
}

fn check_images(bundle: &VmBundle, cfg: &VmConfig, depth: Depth, out: &mut Vec<Finding>) {
    let mut seen: Vec<(PathBuf, String)> = Vec::new();
    let entries = cfg
        .disks
        .iter()
        .map(|d| (bundle.resolve_path(&d.path), d.ro, true))
        .chain(
            cfg.cdroms
                .iter()
                .map(|c| (bundle.resolve_path(&c.path), true, false)),
        );

    for (path, ro, is_disk) in entries {
        let shown = path.display().to_string();
        match validate_disk_path(&path) {
            Ok(()) => {}
            Err(e) => {
                let msg = format!("{e:#}");
                let code = if msg.contains("not found") {
                    if is_disk {
                        Code::DiskMissing
                    } else {
                        Code::CdromMissing
                    }
                } else if msg.contains("permission denied") {
                    Code::DiskUnreadable
                } else {
                    Code::DiskNotAFile
                };
                out.push(Finding::blocker(
                    code,
                    shown.clone(),
                    format!(
                        "{} {shown} is not usable: {msg}",
                        if is_disk { "disk" } else { "cdrom" }
                    ),
                ));
                continue;
            }
        }

        let key = canonical_key(&path);
        if let Some((_, first)) = seen.iter().find(|(k, _)| *k == key) {
            out.push(Finding::blocker(
                Code::ImageAttachedTwice,
                shown.clone(),
                format!("{shown} is attached twice (also as {first})"),
            ));
        } else {
            seen.push((key, shown.clone()));
        }

        let vouched = |d: &super::schema::DiskEntry| {
            bundle.resolve_path(&d.path) == path && d.format.is_some()
        };
        if is_disk
            && !cfg.disks.iter().any(vouched)
            && let Some(named) = super::approval::named_file(&path)
        {
            out.push(
                Finding::blocker(
                    Code::DiskNamesAFile,
                    shown.clone(),
                    format!("{shown} is a qcow2 image that needs {named}"),
                )
                .with_remedy(
                    "if you made the image that way, add format = \"qcow2\" to its [[disk]] in \
                     vm.toml; if it was a guest's raw disk, the guest may have written that name",
                ),
            );
        }

        // Opening every image read-write on the center's refresh would be wasteful, and a
        // running VM holds its own locks — so this is a click/CLI-time check only.
        if depth == Depth::Full && is_disk && !ro && disk_is_locked_elsewhere(&path) {
            out.push(
                Finding::blocker(
                    Code::DiskInUse,
                    shown.clone(),
                    format!("{shown} is already attached read-write to another running VM"),
                )
                .with_remedy("attach it :ro to share it, or stop the other VM"),
            );
        }
    }
}

/// The disks the machine's worker locks.
pub fn writable_disks(bundle: &VmBundle, cfg: &VmConfig) -> Vec<PathBuf> {
    cfg.disks
        .iter()
        .filter(|d| !d.ro)
        .map(|d| bundle.resolve_path(&d.path))
        .collect()
}

/// Whether some process holds one of these disks: the worker of the machine they are of, or
/// another's.
pub fn a_disk_is_held(disks: &[PathBuf]) -> bool {
    disks.iter().any(|d| disk_is_locked_elsewhere(d))
}

/// Probe the same advisory lock the worker takes on every writable disk
/// (`limina-vmm`'s `lock_writable_disks`) and release it immediately. Because the lock is on
/// the backing file rather than on a bundle, this sees flat `limina --disk` runs too.
///
/// Conservative: anything other than a definitive `EWOULDBLOCK` reports "not locked", so an
/// unopenable file never becomes a spurious Blocker — `validate_disk_path` has already spoken
/// about that case.
fn disk_is_locked_elsewhere(path: &Path) -> bool {
    let Ok(f) = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
    else {
        return false;
    };
    // SAFETY: `f` owns a valid fd for the duration of the calls.
    let rc = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc == 0 {
        unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_UN) };
        return false;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EWOULDBLOCK)
}

fn check_shares(cfg: &VmConfig, out: &mut Vec<Finding>) {
    for s in &cfg.shares {
        // Absoluteness is enforced at load (`VmConfig::validate`), so anything reaching here
        // is absolute and the remaining questions are about the directory itself.
        let shown = s.path.display().to_string();
        match std::fs::symlink_metadata(&s.path) {
            Err(e) => out.push(Finding::blocker(
                Code::ShareMissing,
                shown.clone(),
                format!("share {shown} is not accessible: {e}"),
            )),
            Ok(m) if m.file_type().is_symlink() => out.push(
                Finding::blocker(
                    Code::ShareIsSymlink,
                    shown.clone(),
                    format!("share {shown} is a symlink"),
                )
                .with_remedy("point the share at the real directory"),
            ),
            Ok(m) if !m.is_dir() => out.push(Finding::blocker(
                Code::ShareNotADirectory,
                shown.clone(),
                format!("share {shown} is not a directory"),
            )),
            Ok(_) => {}
        }
    }
}

fn check_network(cfg: &VmConfig, depth: Depth, out: &mut Vec<Finding>) {
    if cfg.network_off.is_some() && !cfg.networks.is_empty() {
        out.push(
            Finding::warning(
                Code::NetworksIgnored,
                "network",
                "the network is turned off ([network_off]), so the [[network]] in vm.toml is not used",
            )
            .with_remedy("turn the network on in Settings…, or remove [network_off]"),
        );
    }
    let Some(net) = cfg.network() else {
        return;
    };
    let more = cfg.networks.len() - 1;
    if more > 0 {
        out.push(
            Finding::warning(
                Code::NetworksIgnored,
                "network",
                format!("a machine has one network interface: the first [[network]] is used, and {more} more ignored"),
            )
            .with_remedy("remove the others from vm.toml"),
        );
    }
    if net.mode == NetMode::Bridged {
        check_uplink(net, depth, out);
        return;
    }
    if net.ssh_port != 0 && net.ssh_port < crate::forward::SSH_PORT_MIN {
        out.push(Finding::blocker(
            Code::SshPortTooLow,
            "network.ssh_port",
            format!(
                "network.ssh_port {} is below {} (the privileged ports)",
                net.ssh_port,
                crate::forward::SSH_PORT_MIN
            ),
        ));
    }
    // A bind probe races anything else on the host, so it can only ever be a Warning.
    if depth == Depth::Full && net.ssh_port != 0 && !crate::forward::port_is_free(net.ssh_port) {
        out.push(Finding::warning(
            Code::SshPortInUse,
            "network.ssh_port",
            format!("host port {} is already in use", net.ssh_port),
        ));
    }
}

/// A bridged NIC's interface. Missing is a blocker even at `Cheap` (one `if_nametoindex`): vmnet
/// does not refuse an interface it does not have, its start just never answers, so the guest
/// would come up with no network and no reason given.
fn check_uplink(net: &NetworkEntry, depth: Depth, out: &mut Vec<Finding>) {
    let Some(ifname) = net.uplink.as_deref() else {
        out.push(
            Finding::blocker(
                Code::UplinkUnnamed,
                "network.uplink",
                "a bridged network needs the host interface to join",
            )
            .with_remedy("pick one in Settings…, or set network.uplink (e.g. \"en0\")"),
        );
        return;
    };
    if !crate::uplinks::exists(ifname) {
        out.push(
            Finding::blocker(
                Code::UplinkMissing,
                "network.uplink",
                format!("this Mac has no network interface {ifname} to bridge onto"),
            )
            .with_remedy("connect it, or pick another interface in Settings…"),
        );
        return;
    }
    if depth == Depth::Full
        && !crate::uplinks::bridgeable()
            .iter()
            .any(|u| u.ifname == ifname)
    {
        out.push(
            Finding::blocker(
                Code::UplinkNotBridgeable,
                "network.uplink",
                format!("macOS does not offer {ifname} for bridging"),
            )
            .with_remedy("pick another interface in Settings…"),
        );
    }
}

fn check_firmware(bundle: &VmBundle, cfg: &VmConfig, out: &mut Vec<Finding>) {
    if let Some(fw) = &cfg.boot.firmware {
        // An explicitly configured firmware bypasses resolution entirely, so nothing else
        // ever checks that it is there.
        let path = bundle.resolve_path(fw);
        if !path.is_file() {
            out.push(Finding::blocker(
                Code::FirmwareMissing,
                path.display().to_string(),
                format!("boot.firmware {} does not exist", path.display()),
            ));
        }
        return;
    }
    if !cfg.display.window {
        out.push(
            Finding::blocker(
                Code::FirmwareUnresolvable,
                "boot.firmware",
                "a headless VM needs an explicit boot.firmware",
            )
            .with_remedy("only windowed boots resolve one automatically"),
        );
        return;
    }
    if crate::resolve_windowed_firmware_for_preflight().is_none() {
        out.push(Finding::blocker(
            Code::FirmwareUnresolvable,
            "boot.firmware",
            "no EFI firmware could be found for a windowed boot",
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vmlib::bundle::tests::{basic_opts, env_lock, scratch_library};
    use crate::vmlib::import::create;
    use crate::vmlib::schema::ShareEntry;

    /// A bundle whose disk exists, so each test can remove exactly the one thing it is about.
    fn startable(tag: &str) -> (PathBuf, VmBundle, VmConfig) {
        let lib = scratch_library(tag);
        unsafe { std::env::set_var("LIMINA_VM_LIBRARY", &lib) };
        let src = lib.join("seed.raw");
        std::fs::write(&src, vec![0u8; 1024]).unwrap();
        let mut opts = basic_opts("Probe");
        opts.disk = Some(src);
        let bundle = create(&opts, &lib).unwrap();
        let cfg = bundle.load().unwrap();
        (lib, bundle, cfg)
    }

    fn codes(r: &Report) -> Vec<Code> {
        r.findings.iter().map(|f| f.code).collect()
    }

    /// Blockers that come from the definition itself. Whether this host has a built GOP
    /// firmware is not what these tests are about, and asserting on plain
    /// `is_startable()` would make them pass or fail by what happens to be installed.
    fn config_blockers(r: &Report) -> Vec<Code> {
        r.blockers()
            .map(|f| f.code)
            .filter(|c| !matches!(c, Code::FirmwareUnresolvable | Code::FirmwareMissing))
            .collect()
    }

    /// A hand edit of vm.toml can change the page size of a suspended VM. Resuming under
    /// a coarser one would fail mid-replay, so the start is refused up front; a finer one is fine,
    /// and an old record that never noted its granule refuses nothing.
    #[test]
    fn a_suspended_vm_refuses_a_coarser_granule() {
        use crate::vmlib::schema::IpaGranule;
        use crate::vmlib::state::{Suspended, set_suspended};
        let _g = env_lock();
        let (lib, bundle, mut cfg) = startable("pf-granule");
        std::fs::create_dir_all(bundle.run_dir()).unwrap();
        std::fs::write(bundle.snapshot_bin(), b"snapshot").unwrap();
        let record = |g: Option<IpaGranule>| {
            set_suspended(
                &bundle.state_toml(),
                Some(Suspended {
                    snapshot: bundle.snapshot_bin(),
                    ipa_granule: g,
                    ..Default::default()
                }),
            )
            .unwrap()
        };

        record(Some(IpaGranule::FourK));
        cfg.hardware.ipa_granule = IpaGranule::SixteenK;
        let r = check(&bundle, &cfg, Depth::Cheap);
        assert!(
            config_blockers(&r).contains(&Code::SuspendedGranuleCoarser),
            "{:?}",
            codes(&r)
        );
        let msg = r
            .findings
            .iter()
            .find(|f| f.code == Code::SuspendedGranuleCoarser)
            .unwrap()
            .to_string();
        assert!(msg.contains("4 KB") && msg.contains("16 KB"), "{msg}");
        assert!(msg.contains("Discard Suspended Session…"), "{msg}");

        // Same or finer: resumes.
        cfg.hardware.ipa_granule = IpaGranule::FourK;
        assert!(
            !codes(&check(&bundle, &cfg, Depth::Cheap)).contains(&Code::SuspendedGranuleCoarser)
        );
        record(Some(IpaGranule::SixteenK));
        assert!(
            !codes(&check(&bundle, &cfg, Depth::Cheap)).contains(&Code::SuspendedGranuleCoarser)
        );

        // A record from before the granule was kept: unknown, so not refused.
        record(None);
        cfg.hardware.ipa_granule = IpaGranule::SixteenK;
        assert!(
            !codes(&check(&bundle, &cfg, Depth::Cheap)).contains(&Code::SuspendedGranuleCoarser)
        );

        // No snapshot behind the record: nothing to resume.
        record(Some(IpaGranule::FourK));
        std::fs::remove_file(bundle.snapshot_bin()).unwrap();
        assert!(
            !codes(&check(&bundle, &cfg, Depth::Cheap)).contains(&Code::SuspendedGranuleCoarser)
        );

        unsafe { std::env::remove_var("LIMINA_VM_LIBRARY") };
        std::fs::remove_dir_all(&lib).ok();
    }

    /// A hand edit, or `start --cpus`: named here, where the worker would only say that some
    /// device differs. And whatever is wrong with a session, throwing it away has to get past it.
    #[test]
    fn a_suspended_vm_names_a_setting_that_no_longer_fits() {
        let _g = env_lock();
        let (lib, bundle, mut cfg) = startable("pf-held");
        std::fs::create_dir_all(bundle.run_dir()).unwrap();
        let snap = bundle.snapshot_bin();
        let shape = crate::vmlib::state::Suspended {
            ipa_granule: Some(cfg.hardware.ipa_granule),
            nested_virt: Some(false),
            gpu_metal: Some(false),
            machine: Some(cfg.hardware.machine),
            mem_layout: Some(crate::elastic_mem::MemLayout::Whole),
            page_reporting: Some(false),
            held: Some(rules::held(&cfg)),
            ..Default::default()
        };
        std::fs::write(resume::arriving(&snap), b"snapshot").unwrap();
        resume::land(&snap, &shape).unwrap();
        assert!(config_blockers(&check(&bundle, &cfg, Depth::Cheap)).is_empty());

        cfg.hardware.cpus += 1;
        cfg.identity.name = Some("Renamed".into());
        let r = check(&bundle, &cfg, Depth::Cheap);
        assert_eq!(config_blockers(&r), vec![Code::SuspendedSettingChanged]);
        let said = r
            .blockers()
            .find(|f| f.code == Code::SuspendedSettingChanged)
            .unwrap()
            .to_string();
        // First, where a card cuts it short.
        assert!(
            said.starts_with("the number of virtual CPUs (was "),
            "{said}"
        );

        std::fs::remove_file(resume::record_path(&snap)).unwrap();
        let r = check(&bundle, &cfg, Depth::Cheap);
        assert_eq!(config_blockers(&r), vec![Code::SuspendedRecordMissing]);
        for code in [Code::SuspendedSettingChanged, Code::SuspendedRecordMissing] {
            assert!(code.is_about_the_session(), "{code:?} would stop a discard");
        }
        unsafe { std::env::remove_var("LIMINA_VM_LIBRARY") };
        std::fs::remove_dir_all(&lib).ok();
    }

    #[test]
    fn a_healthy_bundle_reports_nothing_blocking() {
        let _g = env_lock();
        let (lib, bundle, cfg) = startable("pf-ok");
        let r = check(&bundle, &cfg, Depth::Cheap);
        assert!(config_blockers(&r).is_empty(), "{:?}", codes(&r));
        unsafe { std::env::remove_var("LIMINA_VM_LIBRARY") };
        std::fs::remove_dir_all(&lib).ok();
    }

    /// The originating bug: a bundle copied without its disk. The row must be able to say so
    /// before anything is spawned.
    #[test]
    fn a_missing_disk_blocks_and_names_the_resolved_path() {
        let _g = env_lock();
        let (lib, bundle, cfg) = startable("pf-nodisk");
        let disk = bundle.resolve_path(&cfg.disks[0].path);
        std::fs::remove_file(&disk).unwrap();

        let r = check(&bundle, &cfg, Depth::Cheap);
        assert!(!r.is_startable());
        assert!(codes(&r).contains(&Code::DiskMissing), "{:?}", codes(&r));
        let msg = format!("{:#}", r.ensure_startable().unwrap_err());
        // The absolute path, not the "disks/root.raw" the config spells.
        assert!(msg.contains(disk.to_str().unwrap()), "{msg}");
        assert!(msg.contains(":create=SIZE"), "{msg}");

        unsafe { std::env::remove_var("LIMINA_VM_LIBRARY") };
        std::fs::remove_dir_all(&lib).ok();
    }

    /// A guest can write a qcow2 header on its raw disk, naming any file on the Mac.
    #[test]
    fn a_disk_that_names_a_file_waits_for_the_users_word() {
        let _g = env_lock();
        let (lib, bundle, mut cfg) = startable("pf-named");
        let disk = bundle.resolve_path(&cfg.disks[0].path);
        let mut head = vec![0u8; 512];
        head[..4].copy_from_slice(b"QFI\xfb");
        head[4..8].copy_from_slice(&2u32.to_be_bytes());
        std::fs::write(&disk, &head).unwrap();
        let blockers = |cfg: &VmConfig| config_blockers(&check(&bundle, cfg, Depth::Cheap));
        assert!(blockers(&cfg).is_empty());

        head[8..16].copy_from_slice(&100u64.to_be_bytes());
        head[16..20].copy_from_slice(&10u32.to_be_bytes());
        head[100..110].copy_from_slice(b"/etc/hosts");
        std::fs::write(&disk, &head).unwrap();
        assert_eq!(blockers(&cfg), [Code::DiskNamesAFile]);
        let r = check(&bundle, &cfg, Depth::Cheap);
        let msg = format!("{:#}", r.ensure_startable().unwrap_err());
        assert!(msg.contains("/etc/hosts"), "{msg}");

        cfg.disks[0].format = Some(crate::vmlib::schema::DiskFormat::Qcow2);
        assert!(blockers(&cfg).is_empty());

        unsafe { std::env::remove_var("LIMINA_VM_LIBRARY") };
        std::fs::remove_dir_all(&lib).ok();
    }

    /// vmnet never refuses a missing interface, its start just hangs, so a bridged VM whose
    /// uplink is gone has to be stopped here or it comes up with no network and no reason.
    #[test]
    fn a_bridged_nic_needs_an_uplink_the_host_has() {
        let _g = env_lock();
        let (lib, bundle, mut cfg) = startable("pf-bridged");
        cfg.networks[0].mode = NetMode::Bridged;
        let blockers = |cfg: &VmConfig, depth| config_blockers(&check(&bundle, cfg, depth));

        assert_eq!(blockers(&cfg, Depth::Cheap), [Code::UplinkUnnamed]);
        cfg.networks[0].uplink = Some("en99".into());
        assert_eq!(blockers(&cfg, Depth::Cheap), [Code::UplinkMissing]);
        // An interface the host has but vmnet does not bridge onto: only the full check asks.
        cfg.networks[0].uplink = Some("lo0".into());
        assert!(blockers(&cfg, Depth::Cheap).is_empty());
        assert_eq!(blockers(&cfg, Depth::Full), [Code::UplinkNotBridgeable]);
        if let Some(u) = crate::uplinks::bridgeable().first() {
            cfg.networks[0].uplink = Some(u.ifname.clone());
            assert!(blockers(&cfg, Depth::Full).is_empty());
        }
        // The NAT port it keeps for later is no concern of a bridged NIC.
        cfg.networks[0].ssh_port = 80;
        assert!(!codes(&check(&bundle, &cfg, Depth::Cheap)).contains(&Code::SshPortTooLow));

        unsafe { std::env::remove_var("LIMINA_VM_LIBRARY") };
        std::fs::remove_dir_all(&lib).ok();
    }

    #[test]
    fn a_suspended_vm_refuses_a_disk_that_is_not_as_it_left_it() {
        use crate::vmlib::state::{Suspended, set_suspended};
        let _g = env_lock();
        let (lib, bundle, mut cfg) = startable("pf-saved-disk");
        std::fs::create_dir_all(bundle.run_dir()).unwrap();
        std::fs::write(bundle.snapshot_bin(), b"snapshot").unwrap();
        let disk = bundle.resolve_path(&cfg.disks[0].path);
        let record = |disks: Option<Vec<SavedDisk>>| {
            set_suspended(
                &bundle.state_toml(),
                Some(Suspended {
                    snapshot: bundle.snapshot_bin(),
                    disks,
                    ..Default::default()
                }),
            )
            .unwrap()
        };
        let refused = |cfg: &VmConfig| {
            codes(&check(&bundle, cfg, Depth::Cheap)).contains(&Code::SuspendedDiskChanged)
        };
        let left = SavedDisk::of(&disk, false).unwrap();
        record(Some(vec![left.clone()]));
        assert!(!refused(&cfg));
        // A machine's folder copied elsewhere: other files, the same times.
        let copy = lib.join("copy.raw");
        std::fs::copy(&disk, &copy).unwrap();
        let at = std::fs::metadata(&disk).unwrap().modified().unwrap();
        let set = |t| {
            std::fs::File::options()
                .write(true)
                .open(&copy)
                .unwrap()
                .set_modified(t)
                .unwrap()
        };
        set(at);
        cfg.disks[0].path = copy.clone();
        assert!(!refused(&cfg));
        // Written to since.
        set(at + std::time::Duration::from_secs(60));
        assert!(refused(&cfg));
        // Another disk of the same age, one more, and one made read-only.
        set(at);
        record(Some(vec![SavedDisk {
            size: left.size + 1,
            ..left.clone()
        }]));
        assert!(refused(&cfg));
        record(Some(vec![left.clone(), left.clone()]));
        assert!(refused(&cfg));
        record(Some(vec![SavedDisk { ro: true, ..left }]));
        assert!(refused(&cfg));
        // An old record says nothing, and without a session there is nothing to damage.
        record(None);
        assert!(!refused(&cfg));
        record(Some(vec![]));
        assert!(refused(&cfg));
        std::fs::remove_file(bundle.snapshot_bin()).unwrap();
        assert!(!refused(&cfg));
        unsafe { std::env::remove_var("LIMINA_VM_LIBRARY") };
        std::fs::remove_dir_all(&lib).ok();
    }

    #[test]
    fn a_second_network_is_said_to_be_ignored() {
        let _g = env_lock();
        let (lib, bundle, mut cfg) = startable("pf-networks");
        let ignored = |cfg: &VmConfig| {
            codes(&check(&bundle, cfg, Depth::Cheap)).contains(&Code::NetworksIgnored)
        };
        assert!(!ignored(&cfg));
        cfg.networks.push(cfg.networks[0].clone());
        assert!(ignored(&cfg));
        // Off is off, whatever else is listed.
        cfg.network_off = Some(cfg.networks.remove(0));
        assert!(ignored(&cfg));
        assert!(cfg.network().is_none());
        assert!(config_blockers(&check(&bundle, &cfg, Depth::Cheap)).is_empty());
        unsafe { std::env::remove_var("LIMINA_VM_LIBRARY") };
        std::fs::remove_dir_all(&lib).ok();
    }

    #[test]
    fn a_share_that_is_gone_or_symlinked_blocks() {
        let _g = env_lock();
        let (lib, bundle, mut cfg) = startable("pf-share");

        cfg.shares = vec![ShareEntry {
            name: None,
            path: lib.join("not-there"),
            ro: false,
        }];
        assert!(codes(&check(&bundle, &cfg, Depth::Cheap)).contains(&Code::ShareMissing));

        let target = lib.join("target");
        std::fs::create_dir_all(&target).unwrap();
        let link = lib.join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        cfg.shares[0].path = link;
        assert!(codes(&check(&bundle, &cfg, Depth::Cheap)).contains(&Code::ShareIsSymlink));

        cfg.shares[0].path = target;
        assert!(config_blockers(&check(&bundle, &cfg, Depth::Cheap)).is_empty());

        unsafe { std::env::remove_var("LIMINA_VM_LIBRARY") };
        std::fs::remove_dir_all(&lib).ok();
    }

    #[test]
    fn zero_cpus_blocks_but_oversubscription_only_warns() {
        let _g = env_lock();
        let (lib, bundle, mut cfg) = startable("pf-cpus");

        cfg.hardware.cpus = 0;
        assert!(codes(&check(&bundle, &cfg, Depth::Cheap)).contains(&Code::CpusZero));

        // Oversubscribing is legal, merely unwise: it must never block a start.
        cfg.hardware.cpus = 255;
        let r = check(&bundle, &cfg, Depth::Cheap);
        assert!(config_blockers(&r).is_empty(), "{:?}", codes(&r));
        assert!(codes(&r).contains(&Code::CpusExceedHost));

        unsafe { std::env::remove_var("LIMINA_VM_LIBRARY") };
        std::fs::remove_dir_all(&lib).ok();
    }

    /// A definition written by hand, or by something that did not check: the start is refused with
    /// the reason, where it used to end in a firmware panic on the serial line.
    #[test]
    fn memory_too_little_for_the_firmware_blocks() {
        let _g = env_lock();
        let (lib, bundle, mut cfg) = startable("pf-memory");

        cfg.hardware.memory = crate::vmlib::schema::Memory("4".into());
        assert!(codes(&check(&bundle, &cfg, Depth::Cheap)).contains(&Code::MemoryTooLittle));

        cfg.hardware.memory = crate::vmlib::schema::Memory("256M".into());
        let r = check(&bundle, &cfg, Depth::Cheap);
        assert!(config_blockers(&r).is_empty(), "{:?}", codes(&r));

        unsafe { std::env::remove_var("LIMINA_VM_LIBRARY") };
        std::fs::remove_dir_all(&lib).ok();
    }

    #[test]
    fn the_same_image_attached_twice_blocks() {
        let _g = env_lock();
        let (lib, bundle, mut cfg) = startable("pf-dup");
        let dup = cfg.disks[0].clone();
        cfg.disks.push(dup);
        assert!(codes(&check(&bundle, &cfg, Depth::Cheap)).contains(&Code::ImageAttachedTwice));
        unsafe { std::env::remove_var("LIMINA_VM_LIBRARY") };
        std::fs::remove_dir_all(&lib).ok();
    }

    /// A disk held read-write by another VM. The lock is the worker's own, on the backing
    /// file, so this sees flat `limina --disk` runs too -- and it is Full-depth only, since
    /// opening every image read-write on the center's 1 s refresh would be wasteful.
    #[test]
    fn a_disk_locked_by_another_vm_blocks_at_full_depth_only() {
        let _g = env_lock();
        let (lib, bundle, cfg) = startable("pf-lock");
        let disk = bundle.resolve_path(&cfg.disks[0].path);

        let held = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&disk)
            .unwrap();
        // SAFETY: `held` owns a valid fd for the duration of the call.
        assert_eq!(
            unsafe { libc::flock(held.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );

        assert!(codes(&check(&bundle, &cfg, Depth::Full)).contains(&Code::DiskInUse));
        assert!(!codes(&check(&bundle, &cfg, Depth::Cheap)).contains(&Code::DiskInUse));

        drop(held);
        assert!(!codes(&check(&bundle, &cfg, Depth::Full)).contains(&Code::DiskInUse));

        unsafe { std::env::remove_var("LIMINA_VM_LIBRARY") };
        std::fs::remove_dir_all(&lib).ok();
    }

    /// Invariant 1: pre-flight never writes. Running it against a bundle missing `run/` and
    /// `logs/` must not create them -- `vm-definitions.md` §8.4 is the cautionary tale.
    #[test]
    fn checking_creates_nothing() {
        let _g = env_lock();
        let (lib, bundle, cfg) = startable("pf-readonly");
        std::fs::remove_dir_all(bundle.run_dir()).ok();
        std::fs::remove_dir_all(bundle.logs_dir()).ok();

        check(&bundle, &cfg, Depth::Full);

        assert!(!bundle.run_dir().exists(), "pre-flight created run/");
        assert!(!bundle.logs_dir().exists(), "pre-flight created logs/");

        unsafe { std::env::remove_var("LIMINA_VM_LIBRARY") };
        std::fs::remove_dir_all(&lib).ok();
    }

    #[test]
    fn every_blocker_is_listed_not_just_the_first() {
        let _g = env_lock();
        let (lib, bundle, mut cfg) = startable("pf-many");
        std::fs::remove_file(bundle.resolve_path(&cfg.disks[0].path)).unwrap();
        cfg.hardware.cpus = 0;

        let err = format!(
            "{:#}",
            check(&bundle, &cfg, Depth::Cheap)
                .ensure_startable()
                .unwrap_err()
        );
        assert!(err.contains("vCPU"), "{err}");
        assert!(err.contains("not found"), "{err}");

        unsafe { std::env::remove_var("LIMINA_VM_LIBRARY") };
        std::fs::remove_dir_all(&lib).ok();
    }
}
