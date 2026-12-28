// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! limina's own resolved VM spec — the typed input to the [`crate::krun`] facade.
//!
//! This is deliberately *limina's* vocabulary, not libkrun's. For M1 it's built from
//! CLI args; later it comes from the serde VM-config schema resolved by the limina UI
//! and handed to this worker. Keeping it separate from `VmResources` is what lets the
//! facade absorb libkrun-internal API churn in one place (decision D2.1).

use std::net::SocketAddrV4;
use std::path::PathBuf;

use limina_input::touchpad::TouchpadGeometry;
use limina_launch::connect::ListenAt;

/// A disk to attach to the guest. Presented as virtio-blk (`vdaN`, in order).
#[derive(Debug, Clone)]
pub struct DiskSpec {
    /// Stable identifier for the block device.
    pub id: String,
    /// Host path to the raw disk image.
    pub path: PathBuf,
    /// Open the image read-only (protects it from guest writes).
    pub read_only: bool,
    /// The user says this is a qcow2 image, so the files its header names may be opened. Without
    /// that the header may be the guest's own writing, and only the image itself is opened.
    pub qcow2: bool,
}

/// Where the guest's serial console is wired.
#[derive(Debug, Clone)]
pub enum ConsoleSpec {
    /// Capture guest console output to a file. Output-only is fine (the facade passes
    /// `input_fd = -1`); provide `input` — a FIFO — for a (non-interactive) input source.
    File {
        /// File to capture guest console output into.
        output: PathBuf,
        /// Optional source of guest console input.
        input: Option<PathBuf>,
    },
    /// Allocate a pseudo-terminal and wire the guest serial to it, for an interactive
    /// console. The slave device path is printed at startup (attach with `screen <path>`).
    Pty,
    /// A socket the supervisor holds the other end of, both directions: the guest's serial
    /// line as `limina console` and the per-boot console log see it.
    Fd(i32),
}

/// A virtio-console (`hvc0`) wired bidirectionally — a robust interactive data console.
///
/// This is the higher-throughput, queue-based channel for bulk console data. The PL011
/// serial (`ttyAMA0`) is *also* a working bidirectional tty now (via [`ConsoleSpec::File`],
/// the `arm,primecell` FDT node, and the HVF halfword-MMIO fix); it stays the
/// firmware/EFI/early-boot console and a serial debug shell, while hvc0 is the post-boot
/// data path. With `console=hvc0` on the cmdline this device becomes the guest's
/// `/dev/console`, carrying both kernel log and an interactive shell.
#[derive(Debug, Clone)]
pub struct VirtioConsoleSpec {
    /// File to capture guest hvc0 output into.
    pub output: PathBuf,
    /// Optional FIFO feeding guest hvc0 input (`None` = output-only).
    pub input: Option<PathBuf>,
}

/// Direct kernel boot: a raw aarch64 kernel `Image` loaded straight into guest RAM,
/// with our own initramfs and command line. No bootloader, no ESP. This is the L1 test
/// path (and the basis for our enhanced/custom-kernel tier).
#[derive(Debug, Clone)]
pub struct KernelSpec {
    /// Raw aarch64 kernel `Image` (libkrun `KernelFormat::Raw`).
    pub image: PathBuf,
    /// Optional initramfs (cpio) loaded alongside the kernel.
    pub initramfs: Option<PathBuf>,
    /// Optional kernel command line (e.g. `console=ttyAMA0`); a default is used if None.
    pub cmdline: Option<String>,
}

/// A host directory shared into the guest over virtio-fs.
///
/// The tag is the virtiofs mount tag. The special tag `/dev/root` makes this share the
/// guest's **root filesystem** (with `rootfstype=virtiofs` on the cmdline) — which is
/// how the L1 guest boots: no disk image, the rootfs is just a host directory.
#[derive(Debug, Clone)]
pub struct FsShare {
    /// virtiofs tag; `/dev/root` = root filesystem.
    pub tag: String,
    /// Host directory to share.
    pub path: PathBuf,
    /// Share read-only.
    pub read_only: bool,
}

/// A vsock channel between host and guest.
///
/// libkrun bridges the guest vsock port to a host UNIX socket. With our wiring the
/// **host listens** on `socket_path` and the **guest connects** to `CID_HOST(2):port`
/// — used by the L1 guest agent for structured, in-guest test assertions.
#[derive(Debug, Clone)]
pub struct VsockSpec {
    /// Guest vsock port the agent connects to (on CID_HOST).
    pub port: u32,
    /// Host UNIX socket path the host side listens on.
    pub socket_path: PathBuf,
    /// A second guest port bridged the same way to its own host socket, so the vsock path
    /// can be benchmarked without touching the control plane. Set only from
    /// `LIMINA_VSOCK_BENCH=<port>:<socket>`.
    pub bench: Option<(u32, PathBuf)>,
}

/// A virtio-gpu display attached to the guest. `width`/`height` set the advertised mode
/// (EDID). The host sink is one of: PNG capture (the headless oracle) or a shared
/// IOSurface published to the supervisor window over a control fd. Tier-1 (software 2D)
/// today; the Tier-2 zero-copy path slots in behind the same device.
#[derive(Debug, Clone)]
pub struct DisplaySpec {
    /// Advertised display width in pixels.
    pub width: u32,
    /// Advertised display height in pixels.
    pub height: u32,
    /// How many scanouts to configure. `num_scanouts` is virtio-gpu config-space state and
    /// cannot grow once the device is built, so every display the guest may *ever* be given
    /// has to exist from boot. Slot 0 boots connected at `width`x`height`; the rest boot
    /// disconnected, waiting for a `DisplayControl` to give them an identity and connect them.
    /// 1 is today's single-display device, byte for byte.
    pub pool: u32,
    /// The host sink for presented frames.
    pub sink: DisplaySink,
    /// Force the software-2D-only GPU (no virglrenderer/venus init). Default is the
    /// coexist device (software-2D 2D + Venus 3D, degrading to software-2D if venus init
    /// fails). Set this for the headless 2D capture oracle and to dodge the local-Terminal
    /// GPU-init hang. `LIMINA_VIRGL_FLAGS` overrides both (forces a specific renderer flag set).
    pub software_2d: bool,
    /// Offer the Metal-level transport (`--gpu-metal`). Ignored with `software_2d`.
    pub metal: bool,
    /// The file the renderer's pipeline-cache key lives in; `None` makes one per process. See
    /// `--gpu-cache-key`.
    pub pipeline_cache_key: Option<PathBuf>,
    /// Optional UNIX-socket path for runtime display-resize requests. When set, the worker
    /// binds a listener there and applies `resize <w> <h>` lines (newline-delimited) to the
    /// live virtio-gpu via the libkrun [`DisplayResizeHandle`] — the guest then re-modesets.
    /// The supervisor's window-resize gesture and the test harness both connect here. This is
    /// decoupled from the present/ack channel on purpose. See docs/design/runtime-display-resize.md.
    pub control_socket: Option<ListenAt>,
}

/// Where the host sends presented guest frames.
#[derive(Debug, Clone)]
pub enum DisplaySink {
    /// Capture each frame to a PNG (latest wins) — the headless test oracle.
    CapturePng(PathBuf),
    /// Publish frames into a shared IOSurface and report it to the supervisor over this
    /// control fd (the window present path). `-1` = create the surface but send nothing.
    Window {
        control_fd: i32,
        /// Bootstrap name of the supervisor's surface-port receiver. When set, scanout/cursor
        /// IOSurfaces are NON-global and handed over by Mach port (so strangers can't
        /// `IOSurfaceLookup` the guest screen). `None` ⇒ legacy global surfaces.
        surface_port_name: Option<String>,
    },
}

/// The guest's network interface, presented as `eth0`.
#[derive(Debug, Clone)]
pub struct NetSpec {
    pub backend: NetBackend,
    /// Guest MAC for the NIC. `None` = the well-known vfkit MAC; the supervisor names one for
    /// every NIC that can reach vmnet.
    pub mac: Option<[u8; 6]>,
    /// Where the supervisor connects to watch the guest's address and, on netd or auto, to add
    /// and remove forwards and move the NIC while the VM runs.
    pub control: Option<ListenAt>,
}

#[derive(Debug, Clone)]
pub enum NetBackend {
    /// A vmnet interface the worker starts itself, through libkrun's vmnet backend
    /// (`docs/design/multi-vm-networking.md` §3.3). Needs the worker's
    /// `com.apple.security.virtualization` entitlement.
    Vmnet(VmnetMode),
    /// User-mode NAT through a `limina-netd` the worker spawns and talks to over shared rings
    /// (`docs/design/multi-vm-networking.md` §3.2). Needs no entitlement.
    Netd(NetdSpec),
    /// vmnet shared, moving to netd when vmnet cannot serve and back when it can
    /// (`docs/design/multi-vm-networking.md` §3.5): the default NIC. The forwards are netd's on
    /// either side.
    Auto(NetdSpec),
}

impl NetBackend {
    /// Whether the guest reaches others through a NAT of this worker's, which ends with it. A
    /// bridged guest is on the network itself.
    pub fn nats(&self) -> bool {
        !matches!(self, NetBackend::Vmnet(VmnetMode::Bridged(_)))
    }
}

/// What a NIC on netd is set up with.
#[derive(Debug, Clone, Default)]
pub struct NetdSpec {
    /// Port forwards from the start: host address → guest TCP port.
    pub forwards: Vec<(SocketAddrV4, u16)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VmnetMode {
    Shared,
    Host,
    /// Bridged onto this host interface.
    Bridged(String),
}

impl std::str::FromStr for VmnetMode {
    type Err = anyhow::Error;

    /// `shared`, `host`, or `bridged:<interface>`.
    fn from_str(s: &str) -> anyhow::Result<Self> {
        match s.split_once(':') {
            None if s == "shared" => Ok(Self::Shared),
            None if s == "host" => Ok(Self::Host),
            Some(("bridged", ifname)) if !ifname.is_empty() => {
                Ok(Self::Bridged(ifname.to_string()))
            }
            _ => anyhow::bail!("expected shared, host or bridged:<interface>, got {s:?}"),
        }
    }
}

/// virtio-input devices attached to the guest (M2). A keyboard, an absolute pointer, and —
/// optionally — a relative pointer (mouse) for capture mode (M8). Each is fed from an inherited
/// socket the supervisor writes evdev events to. The supervisor sets these up; the worker just
/// registers the backends on the given fds.
#[derive(Debug, Clone)]
pub struct InputSpec {
    /// Read end of the keyboard event socket (worker inherits it).
    pub kbd_fd: i32,
    /// Read end of the absolute-pointer event socket (worker inherits it).
    pub ptr_fd: i32,
    /// Read end of the relative-pointer (mouse) event socket, or `-1` if no relative device is
    /// attached (e.g. headless display-capture runs). Captured motion drives the absolute
    /// tablet; this device carries the edge-clamped overflow as pressure (mutter barriers /
    /// GNOME hot corner) and seeds a future explicit mouselook mode.
    pub rel_ptr_fd: i32,
    /// Read end of the multitouch touchpad event socket, or `-1` if no touchpad is attached.
    pub touchpad_fd: i32,
    /// The touchpad's surface, as the guest is told it at probe.
    pub touchpad_geometry: TouchpadGeometry,
}

/// How the guest boots.
#[derive(Debug, Clone)]
pub enum BootSource {
    /// EFI firmware image (Cardea's `efi.fd`) loaded into guest RAM; the guest's own
    /// bootloader/kernel then boots off a disk's ESP. The stock-baseline path.
    Firmware(PathBuf),
    /// Direct kernel boot — the fast L1 path and the custom-kernel tier.
    Kernel(KernelSpec),
}

/// Which stage-2 granule to ask HVF for. Named for the guest page size it accommodates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum IpaGranule {
    #[value(name = "4k")]
    FourK,
    #[value(name = "16k")]
    SixteenK,
}

/// A fully-resolved VM specification.
#[derive(Debug, Clone)]
pub struct VmSpec {
    /// Number of vCPUs.
    pub cpus: u8,
    /// Stage-2 translation granule to create the VM with. `None` keeps the host default
    /// (16 KiB on Apple silicon). A 4 KiB-page guest needs `FourK` for its host-visible
    /// virtio-gpu blobs to be mappable at all — see `spikes/hv-ipa-granule/RESULTS.md`.
    /// Creation-time only, so this is fixed for the life of the worker process.
    pub ipa_granule: Option<IpaGranule>,
    /// Boot the guest at EL2 so it can run its own hypervisor (KVM). Creation-time only.
    pub nested_virt: bool,
    /// Guest RAM in MiB. With dynamic memory (M6) this is the **max** — what libkrun allocates and
    /// the guest sees; the supervisor's balloon policy shrinks effective RAM toward its min via the
    /// control socket (the worker is mechanism-only and doesn't know the min).
    pub ram_mib: usize,
    /// Where the worker listens for balloon control (newline `target <bytes>` / `stats`), driven by
    /// the supervisor's dynamic-memory policy (M6). `None` = no runtime balloon control.
    pub balloon_control_socket: Option<ListenAt>,
    /// Where to listen for media changes: the supervisor swaps the image of a read-only disk (a
    /// CD-ROM drive) while the guest runs. None = media stay what they were at boot.
    pub media_control_socket: Option<PathBuf>,
    /// How the guest boots (EFI firmware or a direct kernel).
    pub boot: BootSource,
    /// Disks to attach, in order.
    pub disks: Vec<DiskSpec>,
    /// virtio-fs shares (a `/dev/root`-tagged share becomes the root filesystem).
    pub shares: Vec<FsShare>,
    /// Optional vsock channel (host<->guest agent).
    pub vsock: Option<VsockSpec>,
    /// Optional serial console wiring.
    pub console: Option<ConsoleSpec>,
    /// Optional virtio-console (`hvc0`) for a robust interactive bidirectional console.
    pub virtio_console: Option<VirtioConsoleSpec>,
    /// fd of the host end of the SPICE agent port (`com.redhat.spice.0`), inherited from
    /// the supervisor, which speaks the vdagent protocol on the other side. None = no port
    /// (an old supervisor, or a direct worker invocation).
    pub spice_fd: Option<std::os::fd::RawFd>,
    /// fd of the host end of the QEMU guest-agent port (`org.qemu.guest_agent.0`),
    /// inherited from the supervisor, which speaks the agent's JSON protocol on the other
    /// side. None = no port (an old supervisor, or a direct worker invocation).
    pub qga_fd: Option<std::os::fd::RawFd>,
    /// fd of the host end of the debug port (`org.limina.debug.0`), inherited from the
    /// supervisor, which answers the guest's requests on the other side. None = no port.
    pub debug_port_fd: Option<std::os::fd::RawFd>,
    /// Optional virtio-gpu display (M2). None = headless (no GPU device).
    pub display: Option<DisplaySpec>,
    /// Optional virtio-input devices (M2). None = no keyboard/pointer.
    pub input: Option<InputSpec>,
    /// Optional user-mode NAT NIC (M3). None = no network.
    pub net: Option<NetSpec>,
    /// Mirror the host battery into the guest (virtio-i2c SBS battery). Even when
    /// true the device only attaches if the host actually has a battery (or
    /// `LIMINA_BATTERY_FAKE` is set) — desktops correctly show none.
    pub battery: bool,
    /// Attach the native virtio-snd audio device (device ID 25) driving host audio.
    /// On by default; the guest's stock virtio_snd driver binds it (no guest components).
    pub snd: bool,
    /// Advertise the mic-capture input stream on the virtio-snd device. Opt-in and
    /// default-off for privacy (unlike playback); only meaningful when `snd` is also on.
    pub mic: bool,
    /// Attach the emulated xHCI USB controller (platform `generic-xhci`). Opt-in and
    /// default-off; a stock guest binds it with its own xhci-plat driver (no guest
    /// components). The controller is a stub data path today (Stage A bring-up).
    pub usb: bool,
    /// Expose the virtual cpufreq controller (`qemu,virtual-cpufreq`). See the worker's
    /// `--cpufreq` flag: it is a scheduling-signal channel, not a performance control.
    pub cpufreq: bool,

    /// How many of the vCPUs are "little" (the last N). See the worker's `--little-vcpus`.
    /// Ignored unless `cpufreq` is on.
    pub little_vcpus: u32,
    /// Attach a TPM 2.0 (TIS over MMIO). See the worker's `--tpm` flag.
    pub tpm: bool,
    /// Where the TPM's state lives across boots; `None` keeps it in memory. See `--tpm-state`.
    pub tpm_state: Option<PathBuf>,
    /// The file the firmware's UEFI variables live in; `None` keeps them in RAM. See `--efi-vars`.
    pub efi_vars: Option<PathBuf>,
    /// A BMP the firmware shows as its boot logo in place of its own (firmware boots only).
    pub boot_logo: Option<PathBuf>,
    /// Ask the firmware for its console and the loader's boot menu (firmware boots only).
    pub boot_menu: bool,
    /// Ask the firmware to try its read-only disks' loaders first (firmware boots only).
    pub boot_disc: bool,
    /// Describe the machine to the OS with ACPI instead of a device tree. See `--acpi`.
    pub acpi: bool,
    /// Name the serial port in an ACPI SPCR, making it the OS's only console. See `--acpi-spcr`.
    pub acpi_spcr: bool,
    /// What the firmware adds to a Linux kernel's command line. See `--extra-bootargs`.
    pub extra_bootargs: Option<String>,
    /// Where the stock-tier FIDO USB gadget (M14 Stage C) takes the supervisor's connection. When
    /// set (and `usb` is true) the worker cold-plugs a HID report-pipe gadget with the FIDO
    /// identity and bridges its CTAPHID frames to the supervisor's authenticator over it.
    /// `None` = no FIDO gadget (the controller still comes up).
    pub fido_socket: Option<ListenAt>,
    /// Where the stock-tier fingerprint reader gadget (M14 wave 3) takes the supervisor's
    /// connection. When set (and `usb` is true) the worker cold-plugs a bulk-pipe gadget with the
    /// elanmoc identity and bridges its bulk packets to the supervisor's protocol engine over it.
    /// `None` = no reader.
    pub moc_socket: Option<ListenAt>,
    /// Advertise `VIRTIO_BALLOON_F_REPORTING` (FRQ fast-reclaim) to the guest. **Default false**: a
    /// stock Linux guest with page-reporting enabled crashes on suspend-to-idle (upstream
    /// `virtballoon_freeze` frees the reporting vq while its worker is still live). Enable only for
    /// enhanced-tier guests carrying the kernel fix. Stock keeps the coarser inflate-time reclaim and
    /// s2idles safely. See `devices::virtio::Balloon::new`.
    pub free_page_reporting: bool,
    /// Advertise `VIRTIO_BALLOON_F_DEFLATE_ON_OOM` to the guest. **Default false** (M6
    /// addendum): with the bit set, Linux stops subtracting ballooned pages from `MemTotal`
    /// ("transparent accounting"), so a dynamic VM inflated toward `min` reads as nearly
    /// out-of-memory to the guest and its userspace killers (systemd-oomd) fire long before the
    /// kernel's balloon-deflate OOM notifier could help. Without the bit, inflated pages leave
    /// `MemTotal`, accounting stays truthful, and the supervisor's PSI policy owns the release
    /// path. Escape hatch only — for a guest whose workload provably needs the in-kernel net.
    pub deflate_on_oom: bool,
    /// Build guest RAM from owned memory blocks (libkrun `hvf::guest_ram`), cut as `(offset,
    /// block)` spans in bytes from the start of RAM. Such RAM bills a page the worker and the
    /// guest both touch once, where an anonymous mapping bills it per mapping, and gives pages
    /// back by whole block. `None` keeps the anonymous mapping. The supervisor picks the layout.
    pub guest_ram_blocks: Option<Vec<(u64, u64)>>,
    /// Attach a virtio-mem device over this many MiB of guest memory above RAM, which the guest
    /// plugs as the balloon control socket's `mem` command asks. `None`: no device.
    pub virtio_mem_mib: Option<u64>,
    /// How much of the virtio-mem region the guest is asked to plug from boot, in MiB.
    pub virtio_mem_requested_mib: Option<u64>,
    /// Where to write the VM snapshot on a SIGUSR1 suspend trigger (M9 suspend/resume). When set,
    /// the worker installs the SIGUSR1 handler and a trigger thread; on signal it quiesces the
    /// vCPUs, serializes vCPU+GIC+RAM here, and exits [`WORKER_EXIT_SNAPSHOT`](126). `None` = no
    /// snapshot capability (the default). Mechanism only — the supervisor owns the trigger and the
    /// path; resuming from the file is a separate `restore` boot.
    pub snapshot_file: Option<PathBuf>,
    /// Resume from this VM snapshot instead of a cold boot (M9 suspend/resume). When set, the
    /// worker still builds the machine from the same config (same kernel/RAM/cpus — the snapshot
    /// carries no device topology), then, inside `build_microvm`, overwrites guest RAM and restores
    /// every vCPU + the in-kernel GIC from the file so the guest continues mid-execution. `None` =
    /// cold boot. The decision to pass this is limina policy (durable per-VM Suspended status).
    pub restore_file: Option<PathBuf>,
    /// s2idle the guest around HOST sleep (M9 follow-on, `--on-host-sleep`). When true the
    /// worker registers for IOKit sleep/wake notifications: on host `willSleep` it pulses the
    /// guest sleep button and holds the ack until the guest quiesces (so its clock/timers ride
    /// the host sleep via its own suspend), and on `didWake` it wakes a guest it put to sleep.
    /// False = leave the guest running with a frozen counter across host sleep (old behavior).
    pub host_sleep_s2idle: bool,
    /// SMBIOS Type 11 "OEM Strings" to publish to the guest. Empty = no Type 11 structure at
    /// all (libkrun's `write_type_11_table` returns early on `None`, so a stock guest sees
    /// exactly the SMBIOS it saw before this existed).
    ///
    /// **EFI boot only.** libkrun writes SMBIOS only when guest RAM starts at the EFI base
    /// (`arch/src/aarch64/mod.rs`: `ram_start_addr < SMBIOS_START`); a direct kernel boot starts
    /// RAM at 0x8000_0000 and gets no table, so these strings are silently invisible there.
    /// The worker rejects that combination rather than dropping them (see `main.rs`).
    ///
    /// The motivating consumer is systemd credentials: a string of the form
    /// `io.systemd.credential:passwd.hashed-password.root=<hash>` is picked up by the guest's
    /// systemd from `/sys/firmware/dmi/entries`. That makes a credential **per-VM and
    /// host-controlled**, where baking it into a UKI's `.cmdline` would be per-*image* and
    /// world-readable from `/proc/cmdline` inside the guest. Mechanism only — limina sets
    /// what it's told to set and interprets nothing.
    pub smbios_oem_strings: Vec<String>,
}
