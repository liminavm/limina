// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! What the Settings window edits, apart from the window itself: the choices each popup offers,
//! the [`Form`] the controls read into, and [`Form::apply`], which turns it into the `vm.toml`
//! that Save writes. Kept free of AppKit so the round trip is unit-tested.

use std::path::{Path, PathBuf};

use anyhow::Context;

use crate::balloon_policy::ReclaimMode;
use crate::uplinks::Uplink;
use crate::vcpu_policy::CpuReclaim;
use crate::vmlib::bundle::VmBundle;
use crate::vmlib::disk_image::{self, Kind};
use crate::vmlib::schema::{
    self, DiskEntry, DiskFormat, DisplayResolution, EdgeHold, GpuMode, IpaGranule, Machine,
    NetMode, NetworkEntry, NotchPolicy, VmConfig,
};

/// Every value the Settings window lets someone change, as the controls hold it.
#[derive(Debug, Clone, PartialEq)]
pub struct Form {
    /// The display name; empty means the bundle's directory name.
    pub name: String,
    /// The colour chosen for it, an index into [`crate::vmlib::colour::PALETTE`]; `None` leaves
    /// it to the library, which gives it one no other machine has.
    pub colour: Option<usize>,
    pub cpus: u8,
    /// As typed: "8G", "8GiB" or a bare MiB count, checked by [`schema::Memory::parse`].
    pub memory: String,
    pub cpu_reclaim: CpuReclaim,
    pub reclaim: ReclaimMode,
    pub granule: IpaGranule,
    pub machine: Machine,
    pub nested: bool,
    pub short_steps: bool,
    pub tpm: bool,
    pub nic: NicChoice,
    /// As typed; 0 picks a free port at each start.
    pub ssh_port: String,
    pub resolution: DisplayResolution,
    pub notch: NotchPolicy,
    /// Seconds, as [`EdgeHold::seconds`] gives them.
    pub edge_hold: f64,
    pub metal: bool,
    /// The CD-ROM images, as `vm.toml` writes them (relative = inside the bundle).
    pub cdroms: Vec<PathBuf>,
    /// Each disk's size as typed, by its place in `vm.toml`; empty leaves every disk as it is.
    /// What differs from [`DiskView::size_text`] is a disk to grow ([`Form::grows`]).
    pub disk_sizes: Vec<String>,
    /// Which of the VM's disks Save takes out of `vm.toml`, by place; empty keeps them all. The
    /// image itself is left where it is.
    pub detached: Vec<bool>,
    /// Disks Save adds after the VM's own.
    pub added: Vec<NewDisk>,
    /// The order the VM tries its drives in at start: each one's path as `vm.toml` writes it
    /// ([`crate::vmlib::start_order`]). A drive left out follows those named, so empty is the
    /// usual order, in which a disk added here still comes before the CD-ROMs.
    pub order: Vec<PathBuf>,
}

/// A disk the Disks section attaches.
#[derive(Debug, Clone, PartialEq)]
pub enum NewDisk {
    /// An image that is already there, attached as it is: `path` as chosen (absolute).
    Existing {
        path: PathBuf,
        format: Option<DiskFormat>,
    },
    /// A blank raw image Save makes inside the bundle; `path` as `vm.toml` writes it.
    Blank { path: PathBuf, size: u64 },
}

impl NewDisk {
    pub fn path(&self) -> &Path {
        match self {
            NewDisk::Existing { path, .. } | NewDisk::Blank { path, .. } => path,
        }
    }

    /// Its `[[disk]]` entry.
    pub fn entry(&self) -> DiskEntry {
        DiskEntry {
            path: self.path().to_path_buf(),
            ro: false,
            format: match self {
                NewDisk::Existing { format, .. } => *format,
                NewDisk::Blank { .. } => None,
            },
        }
    }
}

/// What this Mac and the VM's state allow, which decides whether a control's value is written
/// back.
#[derive(Debug, Clone, Copy)]
pub struct Caps {
    /// The Mac can give a guest EL2 (M3 or later).
    pub nested_supported: bool,
    /// The VM is suspended: what its session was saved with is not written (`vmlib::rules`), even if
    /// it was chosen before.
    pub suspended: bool,
}

impl Caps {
    pub fn of_this_mac() -> Self {
        Caps {
            nested_supported: crate::nested_virt::host_supports(),
            suspended: false,
        }
    }
}

/// Whether the VM has a 3D device the Metal transport can extend.
pub fn metal_possible(cfg: &VmConfig) -> bool {
    cfg.display.gpu != GpuMode::Software2d
}

impl Form {
    /// The form a VM's configuration opens as. `nic_choices` is what the Network popup offers,
    /// from [`nic_choices`].
    pub fn from_config(cfg: &VmConfig, nic_choices: &[NicChoice]) -> Self {
        let nic = nic_choices
            .get(nic_index(cfg.network(), nic_choices) as usize)
            .cloned()
            .unwrap_or(NicChoice::None);
        Form {
            name: cfg.identity.name.clone().unwrap_or_default(),
            colour: cfg
                .identity
                .colour
                .as_deref()
                .and_then(crate::vmlib::colour::index_of),
            cpus: cfg.hardware.cpus,
            memory: cfg.hardware.memory.0.clone(),
            cpu_reclaim: cfg.hardware.cpu_reclaim,
            reclaim: cfg.hardware.reclaim,
            granule: cfg.hardware.ipa_granule,
            machine: cfg.hardware.machine,
            nested: cfg.hardware.nested_virt,
            short_steps: cfg.hardware.snd_short_steps,
            tpm: cfg.hardware.tpm,
            nic,
            ssh_port: cfg
                .network()
                .or(cfg.network_off.as_ref())
                .map(|n| n.ssh_port)
                .unwrap_or(0)
                .to_string(),
            resolution: cfg.display.resolution,
            notch: cfg.display.notch,
            edge_hold: cfg.display.edge_resistance,
            metal: cfg.display.metal_transport,
            cdroms: cfg.cdroms.iter().map(|c| c.path.clone()).collect(),
            disk_sizes: Vec::new(),
            detached: Vec::new(),
            added: Vec::new(),
            order: cfg.boot.order.clone(),
        }
    }

    fn is_detached(&self, i: usize) -> bool {
        self.detached.get(i).copied().unwrap_or(false)
    }

    /// The blank disks Save makes before it writes `vm.toml`, where they go on this Mac and their
    /// size. None for a suspended VM, which keeps the disks it was saved with.
    pub fn creations(&self, bundle: &VmBundle, caps: Caps) -> Vec<(PathBuf, u64)> {
        if caps.suspended {
            return Vec::new();
        }
        self.added
            .iter()
            .filter_map(|d| match d {
                NewDisk::Blank { path, size } => Some((bundle.resolve_path(path), *size)),
                NewDisk::Existing { .. } => None,
            })
            .collect()
    }

    /// The disks Save grows, and to what: every size changed from what `disks` (the VM's disks
    /// as the window opened, in order) showed. Refuses a size that is not one, one smaller than
    /// the disk, and a disk that cannot grow. A suspended VM's disks are left as they are: its
    /// session would no longer resume onto them.
    pub fn grows(&self, disks: &[DiskView], caps: Caps) -> anyhow::Result<Vec<(PathBuf, u64)>> {
        let mut out = Vec::new();
        if caps.suspended {
            return Ok(out);
        }
        for (i, (typed, disk)) in self.disk_sizes.iter().zip(disks).enumerate() {
            if self.is_detached(i) {
                continue;
            }
            let shown = disk.size_text();
            if typed.trim() == shown.trim() {
                continue;
            }
            let name = &disk.shown;
            let Some(image) = disk.image else {
                anyhow::bail!("{name} is not there, so it cannot be grown.");
            };
            if let Err(why) = disk.growable() {
                anyhow::bail!("{name} cannot be grown: {why}.");
            }
            let want = disk_image::parse_size(typed).map_err(|_| {
                anyhow::anyhow!(
                    "Size of {name}: {:?} is not a size. Use \"64G\", \"64GiB\" or \"1T\".",
                    typed.trim()
                )
            })?;
            let want = disk_image::round_up_mib(want);
            anyhow::ensure!(
                want >= image.len,
                "Size of {name}: a disk can only be made bigger, and it is {} now.",
                disk_image::size_text(image.len)
            );
            if want > image.len {
                out.push((disk.path.clone(), want));
            }
        }
        Ok(out)
    }

    /// `base` with this form's values, checked the way the CLI checks them. A setting this Mac
    /// or VM cannot use (nested VMs before M3, the Metal transport on a software-2D GPU, sound steps
    /// without a sound device) keeps
    /// the value it had, rather than being switched off by a greyed-out control.
    pub fn apply(&self, base: &VmConfig, caps: Caps) -> anyhow::Result<VmConfig> {
        let mut cfg = base.clone();
        anyhow::ensure!(self.cpus > 0, "A VM needs at least one virtual CPU.");
        crate::parse_size_mib(&self.memory).with_context(|| {
            format!(
                "Memory: {:?} is not a size. Use \"8G\", \"8GiB\" or a number of MiB.",
                self.memory.trim()
            )
        })?;
        let memory =
            schema::Memory::parse(&self.memory).map_err(|e| anyhow::anyhow!("Memory: {e}"))?;
        let ssh_port: u16 = self.ssh_port.trim().parse().map_err(|_| {
            anyhow::anyhow!(
                "SSH port: {:?} is not a port. Use a number up to 65535, or 0 for automatic.",
                self.ssh_port.trim()
            )
        })?;
        let name = self.name.trim();
        cfg.identity.name = (!name.is_empty()).then(|| name.to_string());
        // A colour someone picks is theirs, even one another machine has. An unknown name in a
        // hand-edited definition is left as it was rather than dropped.
        let kept = base.identity.colour.as_deref();
        if kept.and_then(crate::vmlib::colour::index_of) != self.colour {
            cfg.identity.colour = self
                .colour
                .and_then(|c| crate::vmlib::colour::PALETTE.get(c))
                .map(|c| c.to_string());
        }
        cfg.hardware.cpu_reclaim = self.cpu_reclaim;
        cfg.hardware.reclaim = self.reclaim;
        cfg.hardware.cpus = self.cpus;
        cfg.hardware.memory = memory;
        cfg.hardware.ipa_granule = self.granule;
        cfg.hardware.machine = self.machine;
        cfg.hardware.tpm = self.tpm;
        if caps.nested_supported {
            cfg.hardware.nested_virt = self.nested;
        }
        if base.hardware.snd {
            cfg.hardware.snd_short_steps = self.short_steps;
        }
        if metal_possible(base) {
            cfg.display.metal_transport = self.metal;
        }
        cfg.display.resolution = self.resolution;
        cfg.display.notch = self.notch;
        cfg.display.edge_resistance = self.edge_hold;
        cfg.cdroms = self
            .cdroms
            .iter()
            .map(|path| schema::CdromEntry { path: path.clone() })
            .collect();
        anyhow::ensure!(
            !self.is_detached(0),
            "The first disk is the one the VM starts from, so it cannot be detached."
        );
        cfg.disks = base
            .disks
            .iter()
            .enumerate()
            .filter(|(i, _)| !self.is_detached(*i))
            .map(|(_, d)| d.clone())
            .chain(self.added.iter().map(NewDisk::entry))
            .collect();
        crate::vmlib::start_order::set(&mut cfg, &self.order);
        apply_nic(&mut cfg, self.nic.clone(), ssh_port);
        if caps.suspended {
            return crate::vmlib::rules::keep(base, &cfg);
        }
        Ok(cfg)
    }
}

/// A configuration's identity for "has anything changed": two configurations that would write
/// the same `vm.toml` are the same.
pub fn fingerprint(cfg: &VmConfig) -> String {
    toml::to_string(cfg).unwrap_or_default()
}

/// One of the VM's disks as the Disks section shows it.
#[derive(Debug, Clone)]
pub struct DiskView {
    /// Where it is on this Mac.
    pub path: PathBuf,
    /// As `vm.toml` names it.
    pub shown: String,
    /// Its path as `vm.toml` writes it, which is what the start order knows it by.
    pub entry: PathBuf,
    pub ro: bool,
    /// `None` when it is not there (or cannot be read).
    pub image: Option<disk_image::Image>,
}

impl DiskView {
    /// The VM's disks, in `vm.toml` order.
    pub fn of(bundle: &VmBundle, cfg: &VmConfig) -> Vec<DiskView> {
        cfg.disks
            .iter()
            .map(|d| {
                let path = bundle.resolve_path(&d.path);
                DiskView {
                    image: disk_image::inspect(&path, d.format).ok(),
                    shown: d.path.display().to_string(),
                    entry: d.path.clone(),
                    ro: d.ro,
                    path,
                }
            })
            .collect()
    }

    /// What its size field opens with.
    pub fn size_text(&self) -> String {
        match self.image {
            Some(i) if i.kind != Kind::Device => disk_image::size_text(i.len),
            _ => String::new(),
        }
    }

    /// Whether Save can grow it, or why not.
    pub fn growable(&self) -> Result<(), &'static str> {
        match self.image {
            None => Err("it is not there"),
            Some(i) if i.kind == Kind::Qcow2 => Err("a qcow2 image records its size in itself"),
            Some(i) if i.kind == Kind::Device => Err("it is a device, whose size is its own"),
            Some(_) if self.ro => Err("it is attached read-only"),
            Some(_) => Ok(()),
        }
    }
}

/// Where a new blank disk goes in the bundle, as `vm.toml` writes it: `disks/data.raw`, then
/// `disks/data-2.raw` and up, past any file already there and any image in `taken`. `taken` is
/// every image the VM will have attached, written either way (inside the bundle or as it is on
/// this Mac): a disk the definition names is taken even while its file is missing.
pub fn blank_disk_path(bundle: &VmBundle, taken: &[PathBuf]) -> PathBuf {
    let key = |p: &Path| crate::vmlib::preflight::canonical_key(&bundle.resolve_path(p));
    let taken: Vec<PathBuf> = taken.iter().map(|p| key(p)).collect();
    (1..)
        .map(|n| match n {
            1 => PathBuf::from("disks/data.raw"),
            n => PathBuf::from(format!("disks/data-{n}.raw")),
        })
        .find(|p| !taken.contains(&key(p)) && !bundle.resolve_path(p).exists())
        .expect("an unbounded range has a free name")
}

/// The first image `cfg` attaches more than once, across its disks and CD-ROMs, compared as the
/// start path compares them (`build_disk_args`): as they are on this Mac, links followed. A VM
/// with one refuses to start, so Save refuses to write it.
pub fn attached_twice(bundle: &VmBundle, cfg: &VmConfig) -> Option<PathBuf> {
    let mut seen = std::collections::HashSet::new();
    cfg.disks
        .iter()
        .map(|d| &d.path)
        .chain(cfg.cdroms.iter().map(|c| &c.path))
        .find(|p| {
            !seen.insert(crate::vmlib::preflight::canonical_key(
                &bundle.resolve_path(p),
            ))
        })
        .cloned()
}

/// Refuse `cfg` when it attaches an image twice. One that `opened` (the definition as it was
/// read) already attached twice is let through: that is someone's own `vm.toml`, and refusing
/// would hold up every other setting.
pub fn attached_once(bundle: &VmBundle, opened: &VmConfig, cfg: &VmConfig) -> anyhow::Result<()> {
    match attached_twice(bundle, cfg) {
        Some(path) if attached_twice(bundle, opened).is_none() => anyhow::bail!(
            "{} is attached more than once, as a disk or a CD-ROM. A VM does not start with one \
             image attached twice: remove one of them.",
            path.display()
        ),
        _ => Ok(()),
    }
}

/// Refuse `path` when it is one of `attached` (every image the VM will have, as they are on this
/// Mac), links followed.
fn not_attached(path: &Path, attached: &[PathBuf]) -> anyhow::Result<()> {
    let key = crate::vmlib::preflight::canonical_key(path);
    anyhow::ensure!(
        !attached
            .iter()
            .any(|a| crate::vmlib::preflight::canonical_key(a) == key),
        "{} is already attached to this VM.",
        path.display()
    );
    Ok(())
}

/// `path`, chosen as a CD-ROM's image: refused when the VM already has it attached, as a disk or
/// in another drive.
pub fn cdrom_choice(path: &Path, attached: &[PathBuf]) -> anyhow::Result<()> {
    not_attached(path, attached)
}

/// What a Save that grows disks came to. Growing cannot be undone, so each failure says what
/// was grown before it.
#[derive(Debug, PartialEq, Eq)]
pub enum GrowSave {
    Done,
    /// A disk did not grow. The ones before it did; nothing else was written.
    GrowFailed {
        grown: Vec<PathBuf>,
        error: String,
    },
    /// Every disk grew, and then the definition could not be written.
    WriteFailed {
        grown: Vec<PathBuf>,
        error: String,
    },
}

impl GrowSave {
    /// What to tell the user, or `None` when it all went through.
    pub fn problem(&self) -> Option<String> {
        let names = |grown: &[PathBuf]| {
            grown
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        };
        match self {
            GrowSave::Done => None,
            GrowSave::GrowFailed { grown, error } if grown.is_empty() => Some(format!(
                "{error}\n\nNothing was changed: no disk was grown and no setting was saved."
            )),
            GrowSave::GrowFailed { grown, error } => Some(format!(
                "{error}\n\nAlready grown, which cannot be undone: {}. No other disk was grown \
                 and no setting was saved.",
                names(grown)
            )),
            GrowSave::WriteFailed { grown, error } => Some(format!(
                "The disks were grown ({}), which cannot be undone, but the settings could not \
                 be saved: {error}",
                names(grown)
            )),
        }
    }
}

/// Grow `grows` in order, stopping at the first that fails, and only then `write` the
/// definition. So a disk that cannot grow leaves the definition as it was, and nothing is
/// written that the disks do not match.
pub fn grow_then_write(
    grows: &[(PathBuf, u64)],
    mut grow: impl FnMut(&Path, u64) -> anyhow::Result<()>,
    write: impl FnOnce() -> anyhow::Result<()>,
) -> GrowSave {
    let mut grown = Vec::new();
    for (path, to) in grows {
        if let Err(e) = grow(path, *to) {
            return GrowSave::GrowFailed {
                grown,
                error: format!("{e:#}"),
            };
        }
        grown.push(path.clone());
    }
    match write() {
        Ok(()) => GrowSave::Done,
        Err(e) => GrowSave::WriteFailed {
            grown,
            error: format!("{e:#}"),
        },
    }
}

/// `path`, chosen to attach, as a [`NewDisk`]: refused when it is not an image this VM can use,
/// when it is already attached (`attached`, as they are on this Mac), or when it is a qcow2 image
/// that names another file.
///
/// Nothing attached here is vouched for as qcow2 (`format` stays unset). An image's first bytes
/// are not the user's word for what it is: a guest can write a qcow2 header on its own raw disk,
/// and `format = "qcow2"` is what lets the worker open the files a header names. Unvouched, a
/// qcow2 image that names nothing still opens as one, by those bytes; one that names a file is
/// refused here as it is at start, and takes the same deliberate line in `vm.toml`.
pub fn existing_disk(path: &Path, attached: &[PathBuf]) -> anyhow::Result<NewDisk> {
    crate::vmlib::preflight::validate_disk_path(path)
        .map_err(|e| anyhow::anyhow!("{e:#}").context("This image cannot be attached"))?;
    not_attached(path, attached)?;
    if let Some(named) = crate::vmlib::approval::named_file(path) {
        anyhow::bail!(
            "{} is a qcow2 image that needs another file, {named}. Limina opens such a file only \
             when you say the image is yours: add it to vm.toml as a [[disk]] with format = \
             \"qcow2\". Don't if it was ever a guest's raw disk, because the guest may have \
             written that name.",
            path.display()
        );
    }
    Ok(NewDisk::Existing {
        path: path.to_path_buf(),
        format: None,
    })
}

/// What a CD-ROM's image is, for the line beside it: `None` when it is there.
pub fn cdrom_problem(bundle: &VmBundle, path: &Path) -> Option<&'static str> {
    match std::fs::metadata(bundle.resolve_path(path)) {
        Ok(m) if m.is_file() => None,
        Ok(_) => Some("Not a file"),
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => Some("Not readable"),
        Err(_) => Some("Not found"),
    }
}

/// The Mac's logical CPUs, the most vCPUs the popup offers (more is legal but only slower).
pub fn host_cpus() -> u8 {
    std::thread::available_parallelism()
        .map(|n| u8::try_from(n.get()).unwrap_or(u8::MAX))
        .unwrap_or(8)
}

/// The Mac's physical memory in bytes, for the "of N GB on this Mac" note.
pub fn host_memory_bytes() -> Option<u64> {
    let mut value: u64 = 0;
    let mut len = std::mem::size_of::<u64>();
    // SAFETY: hw.memsize is a 64-bit integer; value/len describe a buffer of that size.
    let r = unsafe {
        libc::sysctlbyname(
            c"hw.memsize".as_ptr(),
            (&raw mut value).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    (r == 0 && value > 0).then_some(value)
}

/// A memory size in bytes as people read it: "32 GB", "1.5 GB".
pub fn gb(bytes: u64) -> String {
    let gb = bytes as f64 / (1u64 << 30) as f64;
    if (gb - gb.round()).abs() < 0.05 {
        format!("{} GB", gb.round() as u64)
    } else {
        format!("{gb:.1} GB")
    }
}

/// Popup titles for the reclaim mode, in a fixed order the index helpers share.
pub const RECLAIM_CHOICES: [&str; 4] = ["Disabled", "Light", "Moderate", "Aggressive"];
/// How memory reclaim works, for the control's tooltip.
pub const RECLAIM_ABOUT: &str = "Memory the guest frees always goes back to the Mac. This decides \
     how much more the balloon takes back: memory the guest still holds but is not using, mostly \
     its disk cache, paced so the guest never runs short.";
/// What each reclaim mode does, after its name in a tooltip.
pub const RECLAIM_TIPS: [&str; 4] = [
    "the balloon stays out; only memory the guest frees goes back.",
    "takes memory back only when the Mac runs short, leaving the guest a generous disk cache \
     until it runs critically short.",
    "leaves the guest a disk cache of an eighth of its memory (at least 1 GB) while the Mac is \
     fine, and less as the Mac runs short.",
    "takes back everything the guest is not using whenever it is idle, its disk cache included, \
     whether or not the Mac needs it.",
];

pub fn reclaim_index(mode: ReclaimMode) -> isize {
    match mode {
        ReclaimMode::Disabled => 0,
        ReclaimMode::Light => 1,
        ReclaimMode::Moderate => 2,
        ReclaimMode::Aggressive => 3,
    }
}

pub fn reclaim_from_index(index: isize) -> ReclaimMode {
    match index {
        0 => ReclaimMode::Disabled,
        1 => ReclaimMode::Light,
        3 => ReclaimMode::Aggressive,
        _ => ReclaimMode::Moderate,
    }
}

/// Popup titles for the vCPU reclaim mode, in a fixed order the index helpers share. "Off"
/// rather than "Disabled" because this one defaults to it, and a default reads better as a
/// plain state than as something deliberately switched off.
pub const CPU_RECLAIM_CHOICES: [&str; 4] = ["Off", "Light", "Moderate", "Aggressive"];
/// How vCPU reclaim works, for the control's tooltip.
pub const CPU_RECLAIM_ABOUT: &str = "Takes idle virtual CPUs offline in the guest with CPU \
     hotplug: one at a time, once the guest has stayed lightly busy for a while, and all of them \
     back at once as soon as its load rises. Applications that size their parallelism to the CPUs \
     available when they start may use fewer than the VM has under the stronger settings.";
/// What each vCPU reclaim mode does, after its name in a tooltip.
pub const CPU_RECLAIM_TIPS: [&str; 4] = [
    "all vCPUs are always available.",
    "keeps at least half of the vCPUs online.",
    "goes down to two vCPUs.",
    "goes down to a single vCPU.",
];

pub fn cpu_reclaim_index(mode: CpuReclaim) -> isize {
    match mode {
        CpuReclaim::Disabled => 0,
        CpuReclaim::Light => 1,
        CpuReclaim::Moderate => 2,
        CpuReclaim::Aggressive => 3,
    }
}

pub fn cpu_reclaim_from_index(index: isize) -> CpuReclaim {
    match index {
        1 => CpuReclaim::Light,
        2 => CpuReclaim::Moderate,
        3 => CpuReclaim::Aggressive,
        // Anything unexpected lands on the default, which for vCPUs is off.
        _ => CpuReclaim::Disabled,
    }
}

/// Popup titles for the stage-2 granule, in [`IpaGranule`] order. Named for the guest page size
/// each one accommodates, which is the only thing the choice depends on.
pub const GRANULE_CHOICES: [&str; 2] = ["4 KB", "16 KB"];
/// How the page size matters, for the control's tooltip.
pub const GRANULE_ABOUT: &str = "How finely the Mac maps this VM's memory. It has to suit the \
     page size of the guest's kernel.";
/// What each page size suits, after its name in a tooltip.
pub const GRANULE_TIPS: [&str; 2] = [
    "suits any guest. A stock distro, whose pages are 4 KB, needs it for hardware Vulkan; \
     OpenGL is accelerated either way.",
    "only for a guest kernel with 16 KB pages: it matches the Mac's own page size and runs a \
     few percent faster.",
];

pub fn granule_index(granule: IpaGranule) -> isize {
    match granule {
        IpaGranule::FourK => 0,
        IpaGranule::SixteenK => 1,
    }
}

pub fn granule_from_index(index: isize) -> IpaGranule {
    match index {
        1 => IpaGranule::SixteenK,
        _ => IpaGranule::FourK,
    }
}

/// Popup titles for the machine type, in [`Machine`] order.
pub const MACHINE_CHOICES: [&str; 2] = ["ACPI", "Device tree"];
/// What the machine type is, for the control's tooltip.
pub const MACHINE_ABOUT: &str = "How the VM's hardware is described to the guest.";
/// What each machine type gives the guest, after its name in a tooltip.
pub const MACHINE_TIPS: [&str; 2] = [
    "what PCs and Arm servers use; a stock guest gets its power and sleep buttons, the TPM and \
     the battery through it.",
    "the older Arm description. Keeps the guest's second clock (rtc1) and the experimental CPU \
     frequency device, which ACPI does not describe yet.",
];

pub fn machine_index(machine: Machine) -> isize {
    match machine {
        Machine::Acpi => 0,
        Machine::DeviceTree => 1,
    }
}

pub fn machine_from_index(index: isize) -> Machine {
    match index {
        1 => Machine::DeviceTree,
        _ => Machine::Acpi,
    }
}

/// Popup titles for the camera-housing policy, in `NotchPolicy` order.
pub const NOTCH_CHOICES: [&str; 2] = ["Avoid", "Use Full Screen"];
/// What the notch setting is, for the control's tooltip.
pub const NOTCH_ABOUT: &str = "What a full-screen guest does with the camera housing on a \
     MacBook's built-in display. No effect on an external display.";
/// What each notch policy does, after its name in a tooltip.
pub const NOTCH_TIPS: [&str; 2] = [
    "keeps the guest below the camera housing and leaves that strip black.",
    "gives the guest the whole panel; the housing covers part of its top edge.",
];

pub fn notch_index(policy: NotchPolicy) -> isize {
    match policy {
        NotchPolicy::Avoid => 0,
        NotchPolicy::Extend => 1,
    }
}

pub fn notch_from_index(index: isize) -> NotchPolicy {
    match index {
        1 => NotchPolicy::Extend,
        _ => NotchPolicy::Avoid,
    }
}

/// The edge-hold presets, in popup order — [`EdgeHold`] owns the durations. There is no
/// "Custom" entry: `EdgeHold::from_toml` snaps any other value onto the nearest preset, so the
/// popup can always show a real selection.
pub fn hold_titles() -> Vec<String> {
    EdgeHold::ALL
        .iter()
        .map(|p| p.title().to_string())
        .collect()
}

/// How the edge hold works, for the control's tooltip.
pub const HOLD_ABOUT: &str = "In full screen the pointer stays inside the guest, so a stray flick \
     cannot reveal the Mac's menu bar or land on the next display. Pressing against an edge and \
     holding lets it out; at the top edge this also brings back the menu bar. This sets how long \
     the press at the top must last; the sides let go sooner. Needs Accessibility permission.";

/// What each edge-hold preset does, after its name in a tooltip.
pub fn hold_tips() -> Vec<String> {
    EdgeHold::ALL
        .iter()
        .map(|p| match p {
            EdgeHold::Off => "the pointer is free in full screen, exactly as in a window.".into(),
            p => format!("hold for {:.2} s at the top edge.", p.seconds()),
        })
        .collect()
}

pub fn hold_index(current: f64) -> isize {
    let hold = EdgeHold::from_toml(current);
    EdgeHold::ALL.iter().position(|p| *p == hold).unwrap_or(0) as isize
}

/// The chosen preset's duration, or `current` if the index is somehow out of range.
pub fn hold_from_index(index: isize, current: f64) -> f64 {
    usize::try_from(index)
        .ok()
        .and_then(|i| EdgeHold::ALL.get(i).copied())
        .map_or(current, |p| p.seconds())
}

/// One item of the Network popup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NicChoice {
    None,
    Nat,
    /// Bridged onto this interface, shown with this label.
    Bridged {
        ifname: String,
        label: String,
    },
    /// Bridged, with no interface named (a hand-edited vm.toml), which pre-flight refuses.
    BridgedUnset,
}

/// What the network setting is, for the control's tooltip.
pub const NETWORK_ABOUT: &str = "How the guest reaches the network.";

impl NicChoice {
    pub fn title(&self) -> String {
        match self {
            NicChoice::None => "None".into(),
            NicChoice::Nat => "NAT".into(),
            NicChoice::Bridged { label, .. } => format!("Bridged: {label}"),
            NicChoice::BridgedUnset => "Bridged: no interface chosen".into(),
        }
    }

    /// What this choice does, after its name in a tooltip.
    pub fn tip(&self) -> String {
        match self {
            NicChoice::None => "no network device.".into(),
            NicChoice::Nat => "shares this Mac's connection; you reach the guest through the SSH \
                               port. Moves to Limina's own NAT when a VPN takes macOS's."
                .into(),
            NicChoice::Bridged { .. } => "joins this interface's network with an address from its \
                 router, like another machine there; the control center shows that address. Goes \
                 around this Mac's VPN. Over Wi-Fi, the access point must allow it."
                .into(),
            NicChoice::BridgedUnset => "the VM cannot start until an interface is chosen.".into(),
        }
    }
}

/// The Network popup's items: none, NAT, and bridged onto each interface macOS offers — plus the
/// one the VM is bridged onto now when macOS does not offer it at the moment (an unplugged
/// adapter), so opening the window never changes the choice by itself.
pub fn nic_choices(current: Option<&NetworkEntry>, uplinks: &[Uplink]) -> Vec<NicChoice> {
    let mut choices = vec![NicChoice::None, NicChoice::Nat];
    choices.extend(uplinks.iter().map(|u| NicChoice::Bridged {
        ifname: u.ifname.clone(),
        label: u.label(),
    }));
    match current {
        Some(NetworkEntry {
            mode: NetMode::Bridged,
            uplink: Some(ifname),
            ..
        }) if !uplinks.iter().any(|u| u.ifname == *ifname) => {
            choices.push(NicChoice::Bridged {
                ifname: ifname.clone(),
                label: format!("{ifname} (not available now)"),
            });
        }
        Some(NetworkEntry {
            mode: NetMode::Bridged,
            uplink: None,
            ..
        }) => choices.push(NicChoice::BridgedUnset),
        _ => {}
    }
    choices
}

/// Which of `choices` the VM's NIC is now.
pub fn nic_index(current: Option<&NetworkEntry>, choices: &[NicChoice]) -> isize {
    let index = |want: &NicChoice| choices.iter().position(|c| c == want);
    let found = match current {
        None => index(&NicChoice::None),
        Some(n) if n.mode == NetMode::Nat => index(&NicChoice::Nat),
        Some(n) => choices.iter().position(|c| match c {
            NicChoice::Bridged { ifname, .. } => Some(ifname) == n.uplink.as_ref(),
            NicChoice::BridgedUnset => n.uplink.is_none(),
            _ => false,
        }),
    };
    found.unwrap_or(1) as isize
}

/// Set the VM's NIC to `choice`. The MAC stays the VM's own, so its DHCP leases follow it; a NAT
/// SSH port is kept while bridged, for when the VM goes back to NAT, and the whole interface while
/// the network is off ([`VmConfig::network_off`]).
pub fn apply_nic(cfg: &mut VmConfig, choice: NicChoice, ssh_port: u16) {
    let (mode, uplink) = match choice {
        NicChoice::None => {
            // The first is the one there is: any other is ignored, and stays as written.
            if cfg.network().is_some() {
                cfg.network_off = Some(cfg.networks.remove(0));
            }
            return;
        }
        NicChoice::Nat => (NetMode::Nat, None),
        NicChoice::Bridged { ifname, .. } => (NetMode::Bridged, Some(ifname)),
        NicChoice::BridgedUnset => (NetMode::Bridged, None),
    };
    if let Some(net) = cfg.network_off.take() {
        cfg.networks.insert(0, net);
    } else if cfg.networks.is_empty() {
        cfg.networks.push(NetworkEntry {
            mode,
            mac: schema::mac_for_uuid(&cfg.identity.uuid),
            ssh_port: 0,
            uplink: None,
        });
    }
    let net = &mut cfg.networks[0];
    net.mode = mode;
    net.uplink = uplink;
    if mode == NetMode::Nat {
        net.ssh_port = ssh_port;
    }
}

/// Popup titles for the display mode, in a fixed order the index helpers share.
pub const DISPLAY_CHOICES: [&str; 3] = ["Match Host", "Dynamic", "Fixed Size"];
/// What the resolution mode is, for the control's tooltip.
pub const DISPLAY_ABOUT: &str = "How the guest's resolution follows the window.";
/// What each display mode does, after its name in a tooltip.
pub const DISPLAY_TIPS: [&str; 3] = [
    "the resolution of the screen the window is on, letterboxed in a window; full screen fits \
     exactly.",
    "follows the window as you resize it.",
    "one resolution, set at boot, that never changes.",
];
/// The `DISPLAY_CHOICES` index of "Fixed Size" (gates the resolution popup).
pub const DISPLAY_FIXED_INDEX: isize = 2;

pub fn display_index(resolution: DisplayResolution) -> isize {
    match resolution {
        DisplayResolution::Host => 0,
        DisplayResolution::Dynamic => 1,
        DisplayResolution::Fixed(..) => DISPLAY_FIXED_INDEX,
    }
}

/// The resolutions the Resolution popup offers: what this Mac's display offers, plus the VM's
/// own fixed size when the Mac does not offer it, so an existing choice never silently changes.
pub fn resolution_choices(current: DisplayResolution) -> Vec<(u32, u32)> {
    let mut resolutions = mac_display_points();
    if let DisplayResolution::Fixed(w, h) = current
        && !resolutions.contains(&(w, h))
    {
        resolutions.push((w, h));
        resolutions.sort_by_key(|&(w, h)| std::cmp::Reverse(u64::from(w) * u64::from(h)));
    }
    resolutions
}

/// Which of `resolutions` the popup opens on: the fixed size, or else the size the guest gets
/// today, the main screen's.
pub fn resolution_index(current: DisplayResolution, resolutions: &[(u32, u32)]) -> isize {
    let want = match current {
        DisplayResolution::Fixed(w, h) => (w, h),
        _ => main_screen_points(),
    };
    resolutions.iter().position(|&r| r == want).unwrap_or(0) as isize
}

/// The point resolutions this Mac's main display offers (the list System Settings
/// shows), deduped and sorted large→small — candidates for a Fixed Size guest.
/// Guest resolutions are point-sized just like Match Host's pushes, so the Mac's
/// own mode list is the natural menu.
fn mac_display_points() -> Vec<(u32, u32)> {
    use std::ffi::c_void;
    unsafe extern "C" {
        fn CGMainDisplayID() -> u32;
        fn CGDisplayCopyAllDisplayModes(display: u32, options: *const c_void) -> *mut c_void;
        fn CFArrayGetCount(array: *const c_void) -> isize;
        fn CFArrayGetValueAtIndex(array: *const c_void, index: isize) -> *const c_void;
        fn CGDisplayModeGetWidth(mode: *const c_void) -> usize;
        fn CGDisplayModeGetHeight(mode: *const c_void) -> usize;
        fn CGDisplayModeIsUsableForDesktopGUI(mode: *const c_void) -> bool;
        fn CFRelease(cf: *const c_void);
    }
    let mut out: Vec<(u32, u32)> = Vec::new();
    // SAFETY: CFArray of CGDisplayModeRef per CGDisplayCopyAllDisplayModes' contract;
    // the array is ours to release, its elements are borrowed from it.
    unsafe {
        let modes = CGDisplayCopyAllDisplayModes(CGMainDisplayID(), std::ptr::null());
        if !modes.is_null() {
            for i in 0..CFArrayGetCount(modes) {
                let mode = CFArrayGetValueAtIndex(modes, i);
                if mode.is_null() || !CGDisplayModeIsUsableForDesktopGUI(mode) {
                    continue;
                }
                let wh = (
                    CGDisplayModeGetWidth(mode) as u32,
                    CGDisplayModeGetHeight(mode) as u32,
                );
                if wh.0 >= 64 && wh.1 >= 64 && !out.contains(&wh) {
                    out.push(wh);
                }
            }
            CFRelease(modes);
        }
    }
    if out.is_empty() {
        // Headless or CG failure: still offer something sane.
        out = vec![(1920, 1080), (1280, 800)];
    }
    out.sort_by_key(|&(w, h)| std::cmp::Reverse(u64::from(w) * u64::from(h)));
    out
}

/// The main display's current point size (what Match Host would drive the guest to).
fn main_screen_points() -> (u32, u32) {
    unsafe extern "C" {
        fn CGMainDisplayID() -> u32;
        fn CGDisplayBounds(display: u32) -> objc2_foundation::NSRect;
    }
    // SAFETY: plain value-returning CG calls.
    let b = unsafe { CGDisplayBounds(CGMainDisplayID()) };
    (b.size.width as u32, b.size.height as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wifi() -> Vec<Uplink> {
        vec![Uplink {
            ifname: "en0".into(),
            kind: Some("Wi-Fi".into()),
        }]
    }

    fn entry(mode: NetMode, uplink: Option<&str>, ssh_port: u16) -> NetworkEntry {
        NetworkEntry {
            mode,
            mac: "5a:94:ef:00:00:01".into(),
            ssh_port,
            uplink: uplink.map(str::to_string),
        }
    }

    /// A freshly created VM's configuration.
    fn created(name: &str) -> VmConfig {
        let _guard = crate::vmlib::bundle::tests::env_lock();
        let lib = crate::vmlib::bundle::tests::scratch_library(&format!("settings-{name}"));
        let opts = crate::vmlib::bundle::tests::basic_opts(name);
        let cfg = crate::vmlib::import::create(&opts, &lib)
            .unwrap()
            .load()
            .unwrap();
        std::fs::remove_dir_all(&lib).ok();
        cfg
    }

    const BOTH: [Caps; 2] = [
        Caps {
            nested_supported: false,
            suspended: false,
        },
        Caps {
            nested_supported: true,
            suspended: false,
        },
    ];

    #[test]
    fn opening_and_saving_untouched_changes_nothing() {
        // The window decides "edited" by comparing what Save would write with what it opened
        // on, so an untouched form must write back exactly the vm.toml it was read from.
        let mut cfg = created("Untouched");
        for nic in [
            None,
            Some(entry(NetMode::Nat, None, 2299)),
            Some(entry(NetMode::Bridged, Some("en0"), 2299)),
            Some(entry(NetMode::Bridged, Some("en7"), 0)),
            Some(entry(NetMode::Bridged, None, 0)),
        ] {
            cfg.networks = nic.into_iter().collect();
            cfg.display.resolution = DisplayResolution::Fixed(1512, 982);
            cfg.hardware.nested_virt = true;
            let choices = nic_choices(cfg.network(), &wifi());
            for caps in BOTH {
                let form = Form::from_config(&cfg, &choices);
                let saved = form.apply(&cfg, caps).unwrap();
                assert_eq!(fingerprint(&saved), fingerprint(&cfg), "{:?}", cfg.networks);
            }
        }
    }

    /// Through Settings and the file, as someone turning the network off for a while does it.
    #[test]
    fn a_network_turned_off_comes_back_as_it_was() {
        let mut cfg = created("Off and on");
        cfg.networks = vec![entry(NetMode::Nat, None, 2299)];
        cfg.networks[0].mac = "5a:94:ef:00:00:42".into();
        let through = |cfg: &VmConfig, nic: NicChoice| -> VmConfig {
            let mut form = Form::from_config(cfg, &nic_choices(cfg.network(), &wifi()));
            form.nic = nic;
            toml::from_str(&fingerprint(&form.apply(cfg, BOTH[0]).unwrap())).unwrap()
        };
        let off = through(&cfg, NicChoice::None);
        assert!(off.networks.is_empty());
        // Saved again while off, for something else.
        let off = through(&off, NicChoice::None);
        let on = through(&off, NicChoice::Nat);
        assert_eq!(on.networks[0].ssh_port, 2299);
        assert_eq!(on.networks[0].mac, "5a:94:ef:00:00:42");
        assert_eq!(
            fingerprint(&on),
            fingerprint(&cfg),
            "nothing is left behind"
        );
        // A second one is ignored, not Settings' to throw away.
        cfg.networks.push(entry(NetMode::Nat, None, 2300));
        let off = through(&cfg, NicChoice::None);
        assert_eq!(off.networks.len(), 1);
        assert!(off.network().is_none(), "the spare took over");
        assert_eq!(
            fingerprint(&through(&off, NicChoice::Nat)),
            fingerprint(&cfg)
        );
        assert_eq!(
            fingerprint(&through(&cfg, NicChoice::Nat)),
            fingerprint(&cfg)
        );
    }

    #[test]
    fn a_colour_is_kept_chosen_or_left_to_the_library() {
        let cfg = created("Coloured");
        // A new machine has a colour from the start.
        let made = cfg.identity.colour.clone().expect("create picks a colour");
        let mut form = Form::from_config(&cfg, &nic_choices(None, &[]));
        assert_eq!(form.colour, crate::vmlib::colour::index_of(&made));
        form.colour = Some(3);
        let saved = form.apply(&cfg, BOTH[0]).unwrap();
        assert_eq!(
            saved.identity.colour.as_deref(),
            Some(crate::vmlib::colour::PALETTE[3])
        );
        form.colour = None;
        assert_eq!(form.apply(&cfg, BOTH[0]).unwrap().identity.colour, None);
        // A name this limina does not know is left alone while the choice is untouched.
        let mut odd = cfg.clone();
        odd.identity.colour = Some("chartreuse".into());
        let form = Form::from_config(&odd, &nic_choices(None, &[]));
        assert_eq!(form.colour, None);
        assert_eq!(
            form.apply(&odd, BOTH[0])
                .unwrap()
                .identity
                .colour
                .as_deref(),
            Some("chartreuse")
        );
    }

    #[test]
    fn the_form_writes_what_was_chosen() {
        let cfg = created("Chosen");
        let choices = nic_choices(cfg.network(), &wifi());
        let mut form = Form::from_config(&cfg, &choices);
        form.name = "  Build box ".into();
        form.cpus = 6;
        form.memory = "12G".into();
        form.reclaim = ReclaimMode::Aggressive;
        form.cpu_reclaim = CpuReclaim::Light;
        form.tpm = !cfg.hardware.tpm;
        form.nic = NicChoice::Nat;
        form.ssh_port = " 2301 ".into();
        form.resolution = DisplayResolution::Dynamic;
        let saved = form.apply(&cfg, BOTH[1]).unwrap();
        assert_eq!(saved.identity.name.as_deref(), Some("Build box"));
        assert_eq!(saved.hardware.cpus, 6);
        assert_eq!(saved.hardware.memory.0, "12G");
        assert_eq!(saved.hardware.reclaim, ReclaimMode::Aggressive);
        assert_eq!(saved.hardware.cpu_reclaim, CpuReclaim::Light);
        assert_eq!(saved.hardware.tpm, !cfg.hardware.tpm);
        assert_eq!(saved.networks[0].mode, NetMode::Nat);
        assert_eq!(saved.networks[0].ssh_port, 2301);
        assert_eq!(saved.display.resolution, DisplayResolution::Dynamic);

        form.name = "   ".into();
        let saved = form.apply(&cfg, BOTH[0]).unwrap();
        assert_eq!(
            saved.identity.name, None,
            "a blank name falls back to the bundle's"
        );
    }

    #[test]
    fn a_setting_this_mac_cannot_use_keeps_its_value() {
        let mut cfg = created("Caps");
        cfg.hardware.nested_virt = true;
        let mut form = Form::from_config(&cfg, &nic_choices(None, &[]));
        form.nested = false;
        let saved = form.apply(&cfg, BOTH[0]).unwrap();
        assert!(
            saved.hardware.nested_virt,
            "a greyed-out checkbox switches nothing off"
        );
        let saved = form.apply(&cfg, BOTH[1]).unwrap();
        assert!(!saved.hardware.nested_virt);

        cfg.display.gpu = GpuMode::Software2d;
        cfg.display.metal_transport = true;
        let mut form = Form::from_config(&cfg, &nic_choices(None, &[]));
        form.metal = false;
        assert!(form.apply(&cfg, BOTH[1]).unwrap().display.metal_transport);

        let mut form = Form::from_config(&cfg, &nic_choices(None, &[]));
        form.short_steps = false;
        let steps = |cfg: &VmConfig| form.apply(cfg, BOTH[1]).unwrap().hardware.snd_short_steps;
        assert!(!steps(&cfg));
        cfg.hardware.snd = false;
        assert!(steps(&cfg));
    }

    #[test]
    fn a_suspended_vm_keeps_the_layout_it_resumes_with() {
        // Edits made while the VM was stopped can still be pending when it is suspended; the
        // resume would fail mid-replay under a coarser page size, so Save must not write one.
        let cfg = created("Suspended");
        let mut form = Form::from_config(&cfg, &nic_choices(None, &[]));
        form.granule = match cfg.hardware.ipa_granule {
            IpaGranule::FourK => IpaGranule::SixteenK,
            IpaGranule::SixteenK => IpaGranule::FourK,
        };
        form.machine = match cfg.hardware.machine {
            Machine::Acpi => Machine::DeviceTree,
            Machine::DeviceTree => Machine::Acpi,
        };
        // The vCPU count and the memory are in the saved session too: a resume with others makes
        // the worker refuse the snapshot.
        form.cpus = cfg.hardware.cpus + 1;
        form.memory = "3G".into();
        assert_ne!(cfg.hardware.memory.0, form.memory);
        // So is the display the guest was showing.
        form.resolution = DisplayResolution::Fixed(1280, 800);
        assert_ne!(cfg.display.resolution, form.resolution);
        form.notch = match cfg.display.notch {
            NotchPolicy::Avoid => NotchPolicy::Extend,
            _ => NotchPolicy::Avoid,
        };
        form.edge_hold = cfg.display.edge_resistance + 1.0;
        form.name = "Renamed".into();
        // The TPM and the network device are the guest's as well.
        form.tpm = !cfg.hardware.tpm;
        form.nic = NicChoice::None;
        form.nested = !cfg.hardware.nested_virt;
        form.short_steps = !cfg.hardware.snd_short_steps;
        let suspended = Caps {
            suspended: true,
            ..BOTH[1]
        };
        let saved = form.apply(&cfg, suspended).unwrap();
        assert_eq!(saved.hardware.ipa_granule, cfg.hardware.ipa_granule);
        assert_eq!(saved.hardware.machine, cfg.hardware.machine);
        assert_eq!(saved.hardware.cpus, cfg.hardware.cpus);
        assert_eq!(saved.hardware.tpm, cfg.hardware.tpm);
        assert_eq!(saved.hardware.nested_virt, cfg.hardware.nested_virt);
        assert_eq!(saved.hardware.snd_short_steps, cfg.hardware.snd_short_steps);
        assert!(saved.network().is_some(), "the network device stays");
        assert_eq!(saved.hardware.memory, cfg.hardware.memory);
        assert_eq!(saved.display.resolution, cfg.display.resolution);
        assert_eq!(saved.display.notch, cfg.display.notch);
        assert_eq!(saved.display.edge_resistance, cfg.display.edge_resistance);
        assert_eq!(
            saved.identity.name.as_deref(),
            Some("Renamed"),
            "everything else still saves"
        );
        let saved = form.apply(&cfg, BOTH[0]).unwrap();
        assert_eq!(saved.hardware.ipa_granule, form.granule);
        assert_eq!(saved.hardware.machine, form.machine);
        assert_eq!(saved.hardware.cpus, form.cpus);
        assert_eq!(saved.hardware.memory.0, "3G");
        assert_eq!(saved.display.resolution, form.resolution);
        assert_eq!(saved.display.notch, form.notch);
    }

    #[test]
    fn bad_input_is_refused_with_the_setting_named() {
        let cfg = created("Bad");
        let base = Form::from_config(&cfg, &nic_choices(None, &[]));
        let err = |form: Form| format!("{:#}", form.apply(&cfg, BOTH[0]).unwrap_err());
        assert!(
            err(Form {
                memory: "lots".into(),
                ..base.clone()
            })
            .starts_with("Memory:")
        );
        let little = err(Form {
            memory: "4".into(),
            ..base.clone()
        });
        assert!(
            little.starts_with("Memory:") && little.contains("too little"),
            "{little}"
        );
        assert!(
            err(Form {
                ssh_port: "70000".into(),
                ..base.clone()
            })
            .starts_with("SSH port:")
        );
        assert!(err(Form { cpus: 0, ..base }).contains("virtual CPU"));
    }

    #[test]
    fn cdroms_attach_detach_and_are_replaced() {
        let cfg = created("Cdroms");
        assert!(cfg.cdroms.is_empty());
        let mut form = Form::from_config(&cfg, &nic_choices(None, &[]));
        form.cdroms.push("/isos/debian.iso".into());
        let attached = form.apply(&cfg, BOTH[0]).unwrap();
        assert_eq!(attached.cdroms.len(), 1);
        assert_eq!(attached.cdroms[0].path, PathBuf::from("/isos/debian.iso"));

        let mut form = Form::from_config(&attached, &nic_choices(None, &[]));
        assert_eq!(form.cdroms, [PathBuf::from("/isos/debian.iso")]);
        form.cdroms[0] = "/isos/fedora.iso".into();
        let replaced = form.apply(&attached, BOTH[0]).unwrap();
        assert_eq!(replaced.cdroms[0].path, PathBuf::from("/isos/fedora.iso"));

        form.cdroms.clear();
        let ejected = form.apply(&attached, BOTH[0]).unwrap();
        assert!(ejected.cdroms.is_empty());
        assert_eq!(
            fingerprint(&ejected),
            fingerprint(&cfg),
            "nothing is left behind"
        );
    }

    #[test]
    fn a_suspended_vm_keeps_its_cdroms() {
        // The session was saved with the CD-ROM drives it had; the worker refuses another set.
        let mut cfg = created("Suspended CD");
        cfg.cdroms = vec![schema::CdromEntry {
            path: "/isos/debian.iso".into(),
        }];
        let suspended = Caps {
            suspended: true,
            ..BOTH[0]
        };
        let mut form = Form::from_config(&cfg, &nic_choices(None, &[]));
        form.cdroms.clear();
        assert_eq!(form.apply(&cfg, suspended).unwrap().cdroms.len(), 1);
        form.cdroms = vec!["/isos/other.iso".into()];
        assert_eq!(
            form.apply(&cfg, suspended).unwrap().cdroms[0].path,
            PathBuf::from("/isos/debian.iso")
        );
    }

    fn with_disks(name: &str, paths: &[&str]) -> VmConfig {
        let mut cfg = created(name);
        cfg.disks = paths
            .iter()
            .map(|p| DiskEntry {
                path: p.into(),
                ro: false,
                format: None,
            })
            .collect();
        cfg
    }

    fn paths(cfg: &VmConfig) -> Vec<String> {
        cfg.disks
            .iter()
            .map(|d| d.path.display().to_string())
            .collect()
    }

    #[test]
    fn disks_are_attached_after_the_vms_own_and_detached_by_place() {
        let cfg = with_disks("Attach", &["disks/root.raw", "/data/old.raw"]);
        let mut form = Form::from_config(&cfg, &nic_choices(None, &[]));
        form.added = vec![
            NewDisk::Existing {
                path: "/images/base.qcow2".into(),
                format: Some(DiskFormat::Qcow2),
            },
            NewDisk::Blank {
                path: "disks/data.raw".into(),
                size: 32 << 30,
            },
        ];
        let saved = form.apply(&cfg, BOTH[0]).unwrap();
        assert_eq!(
            paths(&saved),
            [
                "disks/root.raw",
                "/data/old.raw",
                "/images/base.qcow2",
                "disks/data.raw"
            ]
        );
        assert_eq!(saved.disks[2].format, Some(DiskFormat::Qcow2));
        assert_eq!(saved.disks[3].format, None);
        assert!(!saved.disks[3].ro);

        form.added.clear();
        form.detached = vec![false, true];
        assert_eq!(
            paths(&form.apply(&cfg, BOTH[0]).unwrap()),
            ["disks/root.raw"]
        );
        form.detached = vec![true, false];
        let err = format!("{:#}", form.apply(&cfg, BOTH[0]).unwrap_err());
        assert!(err.contains("first disk"), "{err}");
    }

    #[test]
    fn a_suspended_vm_keeps_its_disks_and_makes_none() {
        // A session resumes onto the disks it was saved with: another count makes it refuse.
        let cfg = with_disks("Suspended disks", &["disks/root.raw", "/data/old.raw"]);
        let suspended = Caps {
            suspended: true,
            ..BOTH[0]
        };
        let mut form = Form::from_config(&cfg, &nic_choices(None, &[]));
        form.detached = vec![false, true];
        form.added = vec![NewDisk::Blank {
            path: "disks/data.raw".into(),
            size: 1 << 30,
        }];
        let saved = form.apply(&cfg, suspended).unwrap();
        assert_eq!(paths(&saved), ["disks/root.raw", "/data/old.raw"]);
        let bundle = VmBundle::new("/lib/Suspended.liminavm");
        assert!(form.creations(&bundle, suspended).is_empty());
        assert_eq!(
            form.creations(&bundle, BOTH[0]),
            [(
                PathBuf::from("/lib/Suspended.liminavm/disks/data.raw"),
                1 << 30
            )]
        );
    }

    #[test]
    fn a_detached_disk_is_not_grown() {
        let cfg = created("Detach grow");
        let disks = [
            disk("root.raw", Kind::Raw, 50 << 30, false),
            disk("data.raw", Kind::Raw, 8 << 30, false),
        ];
        let mut form = Form::from_config(&cfg, &nic_choices(None, &[]));
        form.disk_sizes = vec!["50G".into(), "lots".into()];
        form.detached = vec![false, true];
        assert!(form.grows(&disks, BOTH[0]).unwrap().is_empty());
    }

    #[test]
    fn a_new_disk_gets_a_name_nothing_else_has() {
        let lib = std::env::temp_dir().join(format!("limina-blank-name-{}", std::process::id()));
        let bundle = VmBundle::new(lib.join("Names.liminavm"));
        std::fs::create_dir_all(bundle.path.join("disks")).unwrap();
        assert_eq!(
            blank_disk_path(&bundle, &[]),
            PathBuf::from("disks/data.raw")
        );
        std::fs::write(bundle.path.join("disks/data.raw"), b"").unwrap();
        assert_eq!(
            blank_disk_path(&bundle, &[]),
            PathBuf::from("disks/data-2.raw")
        );
        assert_eq!(
            blank_disk_path(&bundle, &["disks/data-2.raw".into()]),
            PathBuf::from("disks/data-3.raw")
        );
        // A disk the definition already names is taken even while its file is missing, and
        // however the caller spells it.
        assert_eq!(
            blank_disk_path(
                &bundle,
                &[bundle.resolve_path(Path::new("disks/data-2.raw"))]
            ),
            PathBuf::from("disks/data-3.raw")
        );
        std::fs::remove_dir_all(&lib).ok();
    }

    #[test]
    fn an_image_is_attached_once_and_as_what_it_is() {
        let dir = std::env::temp_dir().join(format!("limina-attach-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let raw = dir.join("data.raw");
        std::fs::File::create(&raw)
            .unwrap()
            .set_len(8 << 20)
            .unwrap();
        let qcow = dir.join("base.qcow2");
        let mut bytes = vec![0u8; 4096];
        bytes[..4].copy_from_slice(b"QFI\xfb");
        std::fs::write(&qcow, &bytes).unwrap();

        assert_eq!(
            existing_disk(&raw, &[]).unwrap(),
            NewDisk::Existing {
                path: raw.clone(),
                format: None
            }
        );
        // Its first bytes are no word for what it is: a guest can write them on a raw disk. So
        // nothing chosen here is vouched for as qcow2, which is what lets an image make the
        // worker open the files its header names.
        assert_eq!(existing_disk(&qcow, &[]).unwrap().entry().format, None);
        // One that names a file is not attached at all from here.
        let naming = dir.join("naming.qcow2");
        let name = b"/Users/someone/.ssh/id_ed25519";
        let mut bytes = vec![0u8; 4096];
        bytes[..4].copy_from_slice(b"QFI\xfb");
        bytes[4..8].copy_from_slice(&2u32.to_be_bytes());
        bytes[8..16].copy_from_slice(&1024u64.to_be_bytes());
        bytes[16..20].copy_from_slice(&(name.len() as u32).to_be_bytes());
        bytes[1024..1024 + name.len()].copy_from_slice(name);
        std::fs::write(&naming, &bytes).unwrap();
        let refused = format!("{:#}", existing_disk(&naming, &[]).unwrap_err());
        assert!(refused.contains("id_ed25519"), "{refused}");
        let twice = format!(
            "{:#}",
            existing_disk(&raw, std::slice::from_ref(&raw)).unwrap_err()
        );
        assert!(twice.contains("already attached"), "{twice}");
        assert!(existing_disk(&dir.join("gone.raw"), &[]).is_err());
        assert!(
            existing_disk(&dir, &[]).is_err(),
            "a folder is not an image"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_definition_that_attaches_an_image_twice_is_not_saved() {
        let lib = std::env::temp_dir().join(format!("limina-twice-{}", std::process::id()));
        let bundle = VmBundle::new(lib.join("Twice.liminavm"));
        std::fs::create_dir_all(bundle.path.join("disks")).unwrap();
        let root = bundle.path.join("disks/root.raw");
        std::fs::write(&root, b"").unwrap();
        let iso = lib.join("install.iso");
        std::fs::write(&iso, b"").unwrap();
        let entry = |path: &str| schema::DiskEntry {
            path: path.into(),
            ro: false,
            format: None,
        };
        let mut opened = created("Twice");
        opened.disks = vec![entry("disks/root.raw")];
        assert_eq!(attached_twice(&bundle, &opened), None);

        // One image in two drives.
        let mut cfg = opened.clone();
        cfg.cdroms = vec![
            schema::CdromEntry { path: iso.clone() },
            schema::CdromEntry { path: iso.clone() },
        ];
        assert_eq!(attached_twice(&bundle, &cfg), Some(iso.clone()));
        // A disk that is also a CD-ROM, one named inside the bundle and one as it is on this Mac.
        let mut cfg = opened.clone();
        cfg.cdroms = vec![schema::CdromEntry { path: root.clone() }];
        assert_eq!(attached_twice(&bundle, &cfg), Some(root.clone()));
        let refused = format!("{:#}", attached_once(&bundle, &opened, &cfg).unwrap_err());
        assert!(refused.contains("more than once"), "{refused}");
        assert!(!refused.contains("  "), "a run of spaces in {refused:?}");
        // The same disk twice, one of them missing: the start path refuses that too.
        let mut cfg = opened.clone();
        cfg.disks = vec![
            entry("disks/root.raw"),
            entry("disks/gone.raw"),
            entry("disks/gone.raw"),
        ];
        assert_eq!(
            attached_twice(&bundle, &cfg),
            Some(PathBuf::from("disks/gone.raw"))
        );
        // A definition that came that way is someone's own: its other settings still save.
        assert!(attached_once(&bundle, &cfg, &cfg).is_ok());
        assert!(attached_once(&bundle, &opened, &opened).is_ok());
        std::fs::remove_dir_all(&lib).ok();
    }

    #[test]
    fn a_cdrom_image_the_vm_already_has_is_refused() {
        let dir = std::env::temp_dir().join(format!("limina-cd-twice-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let iso = dir.join("install.iso");
        std::fs::write(&iso, b"").unwrap();
        let link = dir.join("same.iso");
        std::os::unix::fs::symlink(&iso, &link).unwrap();
        assert!(cdrom_choice(&iso, &[]).is_ok());
        assert!(cdrom_choice(&iso, &[dir.join("other.iso")]).is_ok());
        let twice = format!(
            "{:#}",
            cdrom_choice(&iso, std::slice::from_ref(&iso)).unwrap_err()
        );
        assert!(twice.contains("already attached"), "{twice}");
        // By what it is, not how it is spelled.
        assert!(cdrom_choice(&link, std::slice::from_ref(&iso)).is_err());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_disk_that_does_not_grow_leaves_the_definition_unwritten() {
        let grows = [
            (PathBuf::from("/vm/a.raw"), 2u64),
            (PathBuf::from("/vm/b.raw"), 4),
            (PathBuf::from("/vm/c.raw"), 8),
        ];
        let mut tried = Vec::new();
        let wrote = std::cell::Cell::new(false);
        let outcome = grow_then_write(
            &grows,
            |path, _| {
                tried.push(path.to_path_buf());
                anyhow::ensure!(!path.ends_with("b.raw"), "b.raw is in use");
                Ok(())
            },
            || {
                wrote.set(true);
                Ok(())
            },
        );
        assert_eq!(
            outcome,
            GrowSave::GrowFailed {
                grown: vec!["/vm/a.raw".into()],
                error: "b.raw is in use".into()
            }
        );
        assert!(!wrote.get(), "the definition was written all the same");
        assert_eq!(tried.len(), 2, "a disk after the failure was grown");
        let told = outcome.problem().unwrap();
        assert!(
            told.contains("/vm/a.raw") && told.contains("cannot be undone"),
            "{told}"
        );

        // The first to fail changed nothing, and says so.
        let outcome = grow_then_write(&grows, |_, _| anyhow::bail!("locked"), || Ok(()));
        assert!(outcome.problem().unwrap().contains("Nothing was changed"));

        // All grown, the write failing: the disks are named, since they stay grown.
        let outcome = grow_then_write(&grows, |_, _| Ok(()), || anyhow::bail!("disk full"));
        let told = outcome.problem().unwrap();
        assert!(
            told.contains("/vm/c.raw") && told.contains("disk full"),
            "{told}"
        );

        assert_eq!(
            grow_then_write(&grows, |_, _| Ok(()), || Ok(())),
            GrowSave::Done
        );
        assert_eq!(GrowSave::Done.problem(), None);
    }

    fn disk(name: &str, kind: Kind, len: u64, ro: bool) -> DiskView {
        DiskView {
            path: PathBuf::from(format!("/vm/disks/{name}")),
            shown: format!("disks/{name}"),
            entry: format!("disks/{name}").into(),
            ro,
            image: Some(disk_image::Image {
                kind,
                len,
                allocated: 0,
            }),
        }
    }

    #[test]
    fn only_a_size_changed_upwards_grows_a_disk() {
        let cfg = created("Grow");
        let disks = [
            disk("root.raw", Kind::Raw, 50 << 30, false),
            disk("data.raw", Kind::Raw, 8 << 30, false),
        ];
        let mut form = Form::from_config(&cfg, &nic_choices(None, &[]));
        form.disk_sizes = disks.iter().map(DiskView::size_text).collect();
        assert_eq!(form.disk_sizes, ["50G", "8G"]);
        assert!(form.grows(&disks, BOTH[0]).unwrap().is_empty(), "untouched");
        form.disk_sizes = vec!["50G".into(), " 64GiB ".into()];
        assert_eq!(
            form.grows(&disks, BOTH[0]).unwrap(),
            [(PathBuf::from("/vm/disks/data.raw"), 64 << 30)]
        );
        // The same size written otherwise is no change.
        form.disk_sizes = vec!["51200M".into(), "8G".into()];
        assert!(form.grows(&disks, BOTH[0]).unwrap().is_empty());
        // A size that is not whole MiB is rounded up.
        form.disk_sizes = vec!["53687091201".into(), "8G".into()];
        assert_eq!(
            form.grows(&disks, BOTH[0]).unwrap()[0].1,
            (50 << 30) + (1 << 20)
        );
        // A suspended VM resumes onto the disks as they were.
        form.disk_sizes = vec!["64G".into(), "8G".into()];
        let suspended = Caps {
            suspended: true,
            ..BOTH[0]
        };
        assert!(form.grows(&disks, suspended).unwrap().is_empty());
    }

    #[test]
    fn a_disk_is_not_shrunk_and_one_that_cannot_grow_says_why() {
        let cfg = created("No grow");
        let mut form = Form::from_config(&cfg, &nic_choices(None, &[]));
        let err =
            |form: &Form, d: DiskView| format!("{:#}", form.grows(&[d], BOTH[0]).unwrap_err());
        form.disk_sizes = vec!["40G".into()];
        let raw = disk("root.raw", Kind::Raw, 50 << 30, false);
        assert!(err(&form, raw.clone()).contains("only be made bigger"));
        form.disk_sizes = vec!["lots".into()];
        assert!(err(&form, raw).starts_with("Size of disks/root.raw:"));
        form.disk_sizes = vec!["64G".into()];
        assert!(err(&form, disk("a.qcow2", Kind::Qcow2, 50 << 30, false)).contains("qcow2"));
        assert!(err(&form, disk("base.raw", Kind::Raw, 50 << 30, true)).contains("read-only"));
        let gone = DiskView {
            image: None,
            ..disk("gone.raw", Kind::Raw, 0, false)
        };
        assert!(err(&form, gone).contains("not there"));
    }

    #[test]
    fn memory_reads_in_gigabytes() {
        assert_eq!(gb(32 << 30), "32 GB");
        assert_eq!(gb(3 << 29), "1.5 GB");
    }

    #[test]
    fn the_network_popup_offers_none_nat_and_each_uplink() {
        let titles: Vec<String> = nic_choices(None, &wifi())
            .iter()
            .map(NicChoice::title)
            .collect();
        assert_eq!(titles, ["None", "NAT", "Bridged: Wi-Fi (en0)"]);
    }

    #[test]
    fn the_network_popup_opens_on_the_vms_nic_even_when_its_uplink_is_gone() {
        let choices = nic_choices(None, &wifi());
        assert_eq!(nic_index(None, &choices), 0);
        let nat = entry(NetMode::Nat, None, 0);
        assert_eq!(nic_index(Some(&nat), &choices), 1);
        let on_wifi = entry(NetMode::Bridged, Some("en0"), 0);
        assert_eq!(nic_index(Some(&on_wifi), &choices), 2);

        let on_dock = entry(NetMode::Bridged, Some("en7"), 0);
        let choices = nic_choices(Some(&on_dock), &wifi());
        let i = nic_index(Some(&on_dock), &choices);
        assert_eq!(
            choices[i as usize].title(),
            "Bridged: en7 (not available now)"
        );

        // Saving what the window opened on keeps it, even a bridged NIC naming no interface.
        let unset = entry(NetMode::Bridged, None, 0);
        let choices = nic_choices(Some(&unset), &wifi());
        let i = nic_index(Some(&unset), &choices);
        assert_eq!(choices[i as usize], NicChoice::BridgedUnset);
    }

    #[test]
    fn the_start_order_is_written_only_when_it_is_not_the_usual_one() {
        let mut cfg = with_disks("Order", &["disks/root.raw", "/data/old.raw"]);
        cfg.cdroms = vec![schema::CdromEntry {
            path: "/isos/f.iso".into(),
        }];
        let mut form = Form::from_config(&cfg, &nic_choices(None, &[]));
        assert!(form.order.is_empty());
        // A disk added to a VM in the usual order comes before its CD-ROM, and writes no list.
        form.added = vec![NewDisk::Blank {
            path: "disks/data.raw".into(),
            size: 1 << 30,
        }];
        assert!(form.apply(&cfg, BOTH[0]).unwrap().boot.order.is_empty());
        form.added.clear();

        // The CD first: the list names every drive, by the path its own entry has.
        form.order = vec!["/isos/f.iso".into()];
        let saved = form.apply(&cfg, BOTH[0]).unwrap();
        let order: Vec<String> = saved
            .boot
            .order
            .iter()
            .map(|p| p.display().to_string())
            .collect();
        assert_eq!(order, ["/isos/f.iso", "disks/root.raw", "/data/old.raw"]);
        // What it saved is what the next window opens on.
        assert_eq!(
            Form::from_config(&saved, &nic_choices(None, &[])).order,
            saved.boot.order
        );

        // A drive that Save takes out leaves the list with it, and what is left in the usual
        // order needs no list.
        let mut form = Form::from_config(&saved, &nic_choices(None, &[]));
        form.cdroms.clear();
        assert!(form.apply(&saved, BOTH[0]).unwrap().boot.order.is_empty());

        // A suspended VM keeps the order its session was saved with.
        let mut form = Form::from_config(&saved, &nic_choices(None, &[]));
        form.order.clear();
        let suspended = Caps {
            suspended: true,
            ..BOTH[0]
        };
        assert_eq!(
            form.apply(&saved, suspended).unwrap().boot.order,
            saved.boot.order
        );
    }

    #[test]
    fn bridging_keeps_the_mac_and_the_nat_port_for_later() {
        let mut cfg = created("Nic");
        cfg.networks = vec![entry(NetMode::Nat, None, 2299)];
        let wifi = nic_choices(None, &wifi())[2].clone();
        apply_nic(&mut cfg, wifi, 0);
        assert_eq!(cfg.networks[0].mode, NetMode::Bridged);
        assert_eq!(cfg.networks[0].uplink.as_deref(), Some("en0"));
        assert_eq!(cfg.networks[0].mac, "5a:94:ef:00:00:01");
        assert_eq!(cfg.networks[0].ssh_port, 2299);

        apply_nic(&mut cfg, NicChoice::Nat, 2300);
        assert_eq!(cfg.networks[0].mode, NetMode::Nat);
        assert_eq!(cfg.networks[0].uplink, None);
        assert_eq!(cfg.networks[0].ssh_port, 2300);

        apply_nic(&mut cfg, NicChoice::None, 0);
        assert!(cfg.networks.is_empty());
        apply_nic(&mut cfg, NicChoice::Nat, 0);
        assert_eq!(cfg.networks[0].mac, "5a:94:ef:00:00:01");

        // A VM that never had one gets the MAC it would have been created with.
        cfg.networks.clear();
        apply_nic(&mut cfg, NicChoice::Nat, 0);
        assert_eq!(
            cfg.networks[0].mac,
            schema::mac_for_uuid(&cfg.identity.uuid)
        );
    }

    #[test]
    fn notch_popup_round_trips_both_policies() {
        for policy in [NotchPolicy::Avoid, NotchPolicy::Extend] {
            assert_eq!(notch_from_index(notch_index(policy)), policy);
        }
    }

    #[test]
    fn an_unknown_notch_index_falls_back_to_avoid() {
        // Defensive: AppKit returns -1 for "no selection".
        assert_eq!(
            notch_from_index(-1),
            NotchPolicy::Avoid,
            "the safe default is the one that matches pre-notch-option behavior"
        );
    }

    #[test]
    fn the_hold_popup_round_trips_every_preset() {
        for preset in EdgeHold::ALL {
            let secs = preset.seconds();
            assert_eq!(hold_from_index(hold_index(secs), secs), secs, "{preset:?}");
        }
        assert_eq!(hold_titles().len(), EdgeHold::ALL.len());
    }

    #[test]
    fn a_pre_migration_points_value_opens_on_its_migrated_preset() {
        // A vm.toml still carrying the old points encoding must show the preset it maps to, not
        // fall back to Off — silently disabling a feature someone configured is the worse
        // failure, and Off is index 0, which is where an unrecognised value would otherwise land.
        assert_eq!(hold_index(100.0), 2, "old Standard (100 pt) is Standard");
        assert_eq!(hold_index(50.0), 1);
        assert_eq!(hold_index(200.0), 3);
        assert_eq!(
            hold_index(137.0),
            2,
            "an unrecognised old value lands on Standard"
        );
        // And saving writes the duration, retiring the points value for good.
        assert_eq!(
            hold_from_index(hold_index(137.0), 137.0),
            EdgeHold::Standard.seconds()
        );
    }

    #[test]
    fn picking_off_turns_the_grab_off() {
        assert_eq!(hold_from_index(0, 0.30), 0.0);
    }

    #[test]
    fn every_edge_hold_preset_has_a_tip() {
        assert_eq!(hold_tips().len(), EdgeHold::ALL.len());
        assert!(hold_tips()[2].contains("0.30 s"));
    }
}
