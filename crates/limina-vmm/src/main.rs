// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! limina-vmm — the entitled VMM worker process.
//!
//! Boots a Linux guest on libkrun + Hypervisor.framework via libkrun's *internal*
//! Rust API (decision D2.1 — no C ABI). For M1 it takes a resolved spec on the CLI
//! and boots to a serial console; later the limina UI spawns it with config over an fd
//! and supervises it (decision D3 — the VMM is a dedicated child process).
//!
//! The binary MUST be codesigned with `com.apple.security.hypervisor` (see `sign.sh`)
//! or `hv_vm_create` fails with `Error::VmCreate`.

mod audio_state;
mod bracket;
mod config;
mod debug_link;
mod fido_usb;
mod krun;
mod memory_trace;
mod moc_usb;
mod pipeline_cache_key;
mod power;
mod quiesce;
mod restart;
mod scanout_copier;
mod shader_cache;
mod shutdown;
mod snapshot;
mod surface_publisher;
mod suspend;
mod tpm_ek;
mod usb_kbd;
mod video_state;
mod wake;

/// The system allocator, plus the census the `memory-trace` lever turns on (`memory_trace`).
#[global_allocator]
static ALLOC: limina_debug::alloc_census::Census = limina_debug::alloc_census::Census;

use std::net::SocketAddrV4;
use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::Parser;
use limina_input::touchpad::TouchpadGeometry;
use limina_launch::connect::ListenAt;

use crate::config::{
    BootSource, ConsoleSpec, DiskSpec, DisplaySink, DisplaySpec, FsShare, InputSpec, KernelSpec,
    NetBackend, NetSpec, NetdSpec, VirtioConsoleSpec, VmSpec, VmnetMode, VsockSpec,
};

/// Boot a Linux guest on libkrun + Hypervisor.framework.
#[derive(Parser, Debug)]
#[command(name = "limina-vmm", about, version)]
struct Cli {
    /// EFI firmware image (Cardea's efi.fd) to load into guest RAM. The stock-baseline boot
    /// path; mutually exclusive with --kernel.
    #[arg(long, conflicts_with = "kernel", required_unless_present = "kernel")]
    firmware: Option<PathBuf>,

    /// Raw aarch64 kernel Image for direct kernel boot (the fast L1 path).
    #[arg(long)]
    kernel: Option<PathBuf>,

    /// Initramfs (cpio) for direct kernel boot.
    #[arg(long, requires = "kernel")]
    initramfs: Option<PathBuf>,

    /// Kernel command line for direct kernel boot.
    #[arg(long, requires = "kernel")]
    cmdline: Option<String>,

    /// Publish an SMBIOS Type 11 "OEM String" to the guest (repeatable). **EFI boot only** —
    /// libkrun writes SMBIOS only on the firmware path, so this conflicts with `--kernel`
    /// rather than being silently dropped. Chiefly a systemd-credential channel:
    /// `io.systemd.credential:passwd.hashed-password.root=<hash>`.
    #[arg(
        long = "smbios-oem-string",
        value_name = "STRING",
        conflicts_with = "kernel"
    )]
    smbios_oem_string: Vec<String>,

    /// Host directory to serve as the guest root over virtio-fs (tag `/dev/root`).
    /// Pair with `--cmdline "... rootfstype=virtiofs rw init=/init"`. The L1 path.
    #[arg(long)]
    rootfs: Option<PathBuf>,

    /// Share a host directory into the guest over virtio-fs as `tag=path` (repeatable).
    /// The guest mounts it with `mount -t virtiofs <tag> <dir>`; tags prefixed `limina-`
    /// are auto-mounted under /media by the guest agent. Append `:ro` for read-only.
    #[arg(long = "share", value_name = "TAG=PATH[:ro]")]
    share: Vec<String>,

    /// Disk to attach as virtio-blk, `PATH[:ro]` (repeatable). Attach order is device order:
    /// the first `--disk` is `vda`, the next `vdb`, … `:ro` opens it read-only. (The `limina`
    /// supervisor validates/creates images and forwards them here; this worker just attaches
    /// each in order, assigning positional block ids — `disks[0]`=`"root"`.)
    #[arg(long, value_name = "PATH[:ro]")]
    disk: Vec<String>,

    /// Open the FIRST `--disk` read-only (back-compat alias; prefer a per-disk `:ro` suffix).
    #[arg(long)]
    read_only: bool,

    /// Number of vCPUs.
    #[arg(long, default_value_t = 4)]
    cpus: u8,

    /// Guest RAM in MiB (static; dynamic memory is a later milestone).
    #[arg(long, default_value_t = 4096)]
    ram_mib: usize,

    /// Guest vsock port for the guest agent (host listens on --vsock-socket).
    #[arg(long, requires = "vsock_socket")]
    vsock_port: Option<u32>,

    /// Host UNIX socket path the host side listens on for the guest agent.
    #[arg(long, requires = "vsock_port")]
    vsock_socket: Option<PathBuf>,

    /// Capture the guest serial console to this file.
    #[arg(long)]
    console: Option<PathBuf>,

    /// Optional FIFO/file feeding the guest serial console input.
    #[arg(long, requires = "console")]
    console_input: Option<PathBuf>,

    /// Wire the guest serial to an interactive pseudo-terminal instead of a file; the
    /// slave device path is printed at startup (attach with `screen <path>`).
    #[arg(long, conflicts_with_all = ["console", "console_input"])]
    console_pty: bool,

    /// fd of the guest's serial line, held by the supervisor across reboots (logged per boot,
    /// watched by `limina console`). Same shape as --spice-fd; --console and --console-pty
    /// wire the line themselves instead.
    #[arg(long, conflicts_with_all = ["console", "console_input", "console_pty"])]
    serial_fd: Option<i32>,

    /// Capture the guest virtio-console (`hvc0`) output to this file. Pair with
    /// `console=hvc0` on the cmdline to make hvc0 the guest's interactive `/dev/console`
    /// (the robust bidirectional path; PL011 stays the firmware/early-boot console).
    #[arg(long)]
    virtio_console: Option<PathBuf>,

    /// Optional FIFO/file feeding the guest virtio-console (`hvc0`) input.
    #[arg(long, requires = "virtio_console")]
    virtio_console_input: Option<PathBuf>,

    /// Attach a virtio-gpu display and capture presented frames to this PNG path
    /// (the headless display oracle). Mutually exclusive with --display-window.
    #[arg(long, conflicts_with = "display_window")]
    display_capture: Option<PathBuf>,

    /// Attach a virtio-gpu display and publish frames as a shared IOSurface to the
    /// supervisor window. Pair with --control-fd for the worker→supervisor channel.
    #[arg(long)]
    display_window: bool,

    /// fd of the guest's SPICE agent port (`com.redhat.spice.0`), created and brokered by
    /// the supervisor. The device is attached only when this is present, so a worker run
    /// by hand simply has no agent port.
    #[arg(long)]
    spice_fd: Option<i32>,

    /// fd of the guest's QEMU guest-agent port (`org.qemu.guest_agent.0`), created and
    /// driven by the supervisor. Same shape as --spice-fd: no flag, no port, no agent.
    #[arg(long)]
    qga_fd: Option<i32>,

    /// fd of the guest's debug port (`org.limina.debug.0`), answered by the supervisor (the
    /// host build and this launch's facts). Same shape as --spice-fd: no flag, no port.
    #[arg(long)]
    debug_port_fd: Option<i32>,

    /// fd of the worker→supervisor control channel (used with --display-window).
    #[arg(long, requires = "display_window")]
    control_fd: Option<i32>,

    /// Bootstrap name of the supervisor's surface-port receiver. When set, scanout/cursor
    /// IOSurfaces are NON-global and handed to the supervisor by Mach port (so strangers can't
    /// `IOSurfaceLookup` the guest screen). Omitted ⇒ legacy global surfaces.
    #[arg(long, requires = "display_window")]
    surface_port_name: Option<String>,

    /// Display mode as WIDTHxHEIGHT (e.g. 1280x800). Used with the display flags.
    #[arg(long, default_value = "1280x800")]
    display_size: String,

    /// How many virtio-gpu scanouts to configure (the *pool*). `num_scanouts` is device
    /// config-space state and cannot grow at runtime, so a display the user enables later
    /// has to already exist as a disconnected scanout. Slot 0 is the one that starts
    /// connected; every other slot boots disconnected and is a `display id=N connected=1`
    /// away from being a monitor. See docs/design/stable-edid-hotplug.md.
    #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u32).range(1..=16))]
    display_pool: u32,

    /// UNIX-socket path for runtime display-resize requests. The worker binds a listener
    /// here and applies newline-delimited `resize <w> <h>` commands to the live virtio-gpu
    /// (the guest re-modesets). For the test harness and other tools; the supervisor's own
    /// window uses `--display-control-fd`.
    #[arg(long, conflicts_with = "display_control_fd")]
    display_control_socket: Option<PathBuf>,

    /// The display-resize listener without a path: an inherited link the supervisor connects
    /// over (`limina_launch::connect`), so no other process can reach it.
    #[arg(long)]
    display_control_fd: Option<i32>,

    /// The supervisor's link for changing this worker's log filter while it runs (`limina debug`,
    /// the Debug menu). See `debug_link`.
    #[arg(long)]
    debug_control_fd: Option<i32>,

    /// Stage-2 translation granule for the VM (macOS 26+). Omitted keeps the host default,
    /// which is the host page size -- 16 KiB on Apple silicon. `4k` is what lets a 4 KiB-page
    /// guest map its virtio-gpu host-visible blobs at all. Creation-time only.
    #[arg(long, value_enum)]
    ipa_granule: Option<crate::config::IpaGranule>,

    /// Expose EL2 to the guest so it can run KVM (nested virtualization). Needs an M3 or
    /// later on macOS 15+; the worker refuses to start where HVF reports it unsupported.
    /// Creation-time only.
    #[arg(long)]
    nested_virt: bool,

    /// Force the software-2D-only GPU (no virglrenderer/venus). Default is the coexist
    /// device (software-2D 2D + Venus 3D). Use for the capture oracle or the local-Terminal
    /// GPU-init hang.
    #[arg(long)]
    gpu_software_2d: bool,

    /// Offer the guest limina's Metal-level GPU transport, served by a `limina-gpu-host` beside
    /// this binary: a virtio-gpu extension the guest's limina vendor drivers use, and that a
    /// guest without them never sees. `LIMINA_GPU_METAL` in the environment does the same.
    #[arg(long)]
    gpu_metal: bool,

    /// Keep the key the renderer signs the guest's pipeline-cache data with in FILE (32 bytes,
    /// mode 0600), made from the OS random source when absent. The same key on every boot keeps
    /// the guest's saved shader caches warm; without it the key lives only as long as this
    /// process, so every boot starts cold. A FILE that is not a key is left alone and the boot
    /// runs without one.
    #[arg(long, value_name = "FILE")]
    gpu_cache_key: Option<PathBuf>,

    /// Keep Mesa's disk cache — the host side of every guest shader compile — in DIR, made when
    /// absent and capped at 1 GiB. Without it Mesa uses its host-wide default, which every Mesa
    /// process shares. A DIR that cannot be made leaves the default in place.
    #[arg(long, value_name = "DIR")]
    gpu_shader_cache: Option<PathBuf>,

    /// UNIX-socket path for runtime balloon control (M6). The worker binds a listener here and
    /// applies newline-delimited `target <bytes>` commands to the live virtio-balloon (replying to
    /// `stats` with `actual=<bytes> reclaimed=<bytes>`). For the test harness and other tools; the
    /// supervisor's own policy uses `--balloon-control-fd`.
    #[arg(long, conflicts_with = "balloon_control_fd")]
    balloon_control_socket: Option<PathBuf>,

    /// The balloon-control listener without a path: an inherited link the supervisor connects
    /// over (`limina_launch::connect`).
    #[arg(long)]
    balloon_control_fd: Option<i32>,

    /// Do NOT mirror the host battery into the guest. By default a virtio-i2c SBS
    /// battery mirroring the host's is attached when the host has one (or
    /// LIMINA_BATTERY_FAKE is set); this turns the device off entirely.
    #[arg(long)]
    no_battery: bool,

    /// Do NOT attach the native virtio-snd audio device. By default a virtio-snd card
    /// (device ID 25) driving host CoreAudio is attached; the guest's stock virtio_snd
    /// driver binds it with no guest-side components. This turns the device off entirely.
    #[arg(long)]
    no_snd: bool,

    /// Advertise the mic-capture input stream on the virtio-snd device so the guest can
    /// record the host microphone. Opt-in and OFF by default for privacy (unlike audio
    /// output). No effect with `--no-snd`. First guest capture triggers the macOS mic TCC
    /// prompt (needs the app bundle's NSMicrophoneUsageDescription).
    #[arg(long)]
    mic: bool,

    /// Attach the emulated xHCI USB controller (platform `generic-xhci`). Opt-in and OFF
    /// by default; a stock guest binds it with its own xhci-plat driver and brings the
    /// root hub up with no guest-side components. Stage A is a bring-up skeleton (the
    /// controller enumerates but carries no devices yet).
    #[arg(long)]
    usb: bool,

    /// Expose the virtual cpufreq controller (`qemu,virtual-cpufreq`) to the guest. Opt-in and
    /// OFF by default. It changes nothing about how fast anything runs: it gives the guest
    /// cpufreq policies and a frequency-invariance source, which are two of the preconditions
    /// for Energy Aware Scheduling. Linux binds it with its own in-tree driver (a module in
    /// stock Fedora), so no guest components are needed.
    #[arg(long)]
    cpufreq: bool,

    /// How many vCPUs are "little": advertised to the guest with a lower `capacity-dmips-mhz`
    /// and their own perf domain, and run on the host at a macOS QoS class that lands them on
    /// an efficiency core. The last N vCPUs are the little ones; CPU0 never is. Requires
    /// `--cpufreq` — an asymmetry the guest cannot see a frequency for is not one the
    /// scheduler will act on. Default 0: a uniform machine.
    #[arg(long, default_value_t = 0)]
    little_vcpus: u32,

    /// Attach a TPM 2.0: libkrun's TIS device over MMIO (`tcg,tpm-tis-mmio`), backed by the
    /// janus engine. Opt-in and OFF by default; stock Linux binds it with its in-tree `tpm_tis`
    /// driver. Without `--tpm-state` its state lives in this process: a TPM is new at every boot.
    #[arg(long)]
    tpm: bool,

    /// Keep the TPM's state in FILE across boots (implies `--tpm`): restored from it when it
    /// exists, a new TPM written to it when not, and rewritten whenever the TPM's NV changes. A
    /// FILE that does not restore stops the boot rather than being replaced.
    #[arg(long, value_name = "FILE")]
    tpm_state: Option<PathBuf>,

    /// Keep the firmware's UEFI variables in FILE across boots: libkrun maps it into the guest
    /// as the variable store, so boot entries (and later Secure Boot keys) persist. Made, empty,
    /// when absent; the firmware formats it on first boot. **EFI boot only.** Without it the
    /// variables live in RAM and every boot starts with none.
    #[arg(long, value_name = "FILE", conflicts_with = "kernel")]
    efi_vars: Option<PathBuf>,

    /// A BMP the firmware shows as its boot logo in place of its own, handed over in libkrun's
    /// boot-logo window (at most 4 MiB). **EFI boot only.** The firmware draws the built-in logo
    /// if it cannot draw this one.
    #[arg(long, value_name = "FILE", conflicts_with = "kernel")]
    boot_logo: Option<PathBuf>,

    /// Ask the firmware to open on its console and show the loader's boot menu, this boot only.
    /// **EFI boot only.**
    #[arg(long, conflicts_with = "kernel")]
    boot_menu: bool,

    /// Describe the machine to the OS with ACPI tables instead of a device tree: libkrun writes
    /// them, and the firmware installs them and withholds the tree (docs/design/
    /// firmware-and-acpi.md). **EFI boot only**, since an arm64 OS finds ACPI only through a
    /// firmware.
    #[arg(long, conflicts_with = "kernel")]
    acpi: bool,

    /// With `--acpi`, name the serial port in an SPCR table: the OS takes it as its preferred,
    /// and only, console, so kernel and initramfs output reach the serial line but leave the
    /// display. A debugging aid. Ignored on the device-tree machine, whose `stdout-path` always
    /// names the serial port.
    #[arg(long)]
    acpi_spcr: bool,

    /// With `--acpi`, arguments the firmware adds to a Linux kernel's command line as it starts
    /// it. **EFI boot only**: a `--kernel` boot takes its command line whole.
    #[arg(long, value_name = "ARGS", conflicts_with = "kernel")]
    extra_bootargs: Option<String>,

    /// Inherited link (`limina_launch::connect`) for the stock-tier FIDO USB gadget (M14 Stage
    /// C). The worker cold-plugs a HID report-pipe gadget with the FIDO identity and shuttles
    /// CTAPHID frames over a connection on this link to the supervisor's authenticator
    /// (SEP/Touch ID lives there). Only meaningful with `--usb`; absent → no FIDO gadget.
    #[arg(long, requires = "usb")]
    fido_fd: Option<i32>,

    /// Inherited link (`limina_launch::connect`) for the stock-tier fingerprint reader gadget (M14
    /// wave 3). The worker cold-plugs a bulk-pipe gadget with the elanmoc identity and shuttles
    /// bulk packets over a connection on this link to the supervisor's protocol engine (Touch ID /
    /// template store live there). Only meaningful with `--usb`; absent → no fingerprint gadget.
    #[arg(long, requires = "usb")]
    moc_fd: Option<i32>,

    /// Advertise `VIRTIO_BALLOON_F_REPORTING` (free-page-reporting fast reclaim) to the guest.
    /// OFF by default: a stock Linux guest with page-reporting enabled crashes on suspend-to-idle
    /// (upstream `virtballoon_freeze` frees the reporting virtqueue while its non-freezable worker is
    /// still live). Enable only for enhanced-tier guests that carry the kernel fix; stock guests keep
    /// the coarser inflate-time reclaim and suspend safely.
    #[arg(long)]
    balloon_free_page_reporting: bool,

    /// Advertise `VIRTIO_BALLOON_F_DEFLATE_ON_OOM` to the guest. OFF by default: the bit makes
    /// Linux keep ballooned pages inside `MemTotal` (transparent accounting), so an inflated
    /// dynamic VM looks almost out of memory and systemd-oomd starts killing; the supervisor's
    /// PSI policy is the release path instead. Escape hatch for guests that need the in-kernel
    /// deflate-at-OOM net (see the docs/design/m6-dynamic-memory.md addendum).
    #[arg(long)]
    balloon_deflate_on_oom: bool,

    /// Build guest RAM from owned memory blocks cut as `OFFSET:BLOCK[,OFFSET:BLOCK...]`, in bytes
    /// from the start of RAM, each block size applying up to the next offset. Such RAM bills a
    /// page both this worker and the guest touch once, and gives pages back by whole block.
    /// Absent: an anonymous mapping.
    #[arg(long, value_parser = parse_guest_ram_blocks)]
    guest_ram_blocks: Option<GuestRamBlocks>,

    /// Attach a virtio-mem device over this many MiB of guest memory above RAM, a multiple of
    /// 128. The guest plugs none of it until the balloon control socket's `mem <bytes>` asks.
    #[arg(long, value_parser = parse_virtio_mem_mib)]
    virtio_mem_mib: Option<u64>,

    /// How much of the virtio-mem region to ask the guest to plug from boot, in MiB; the
    /// balloon control socket's `mem` command changes it later. Absent: none.
    #[arg(long, requires = "virtio_mem_mib")]
    virtio_mem_requested_mib: Option<u64>,

    /// Attach a NIC (`eth0`) on a vmnet interface this worker starts: `shared` (NAT),
    /// `host` (host-only) or `bridged:<interface>` (the LAN, through that host interface).
    #[arg(long, conflicts_with_all = ["net_netd", "net_auto"])]
    net_vmnet: Option<VmnetMode>,

    /// Attach a user-mode NAT NIC (`eth0`) on a `limina-netd` this worker spawns from its own
    /// directory.
    #[arg(long, conflicts_with = "net_auto")]
    net_netd: bool,

    /// Attach a NIC (`eth0`) on vmnet shared that moves to a `limina-netd` this worker spawns
    /// when vmnet cannot serve, and back: the supervisor's `--net`.
    #[arg(long)]
    net_auto: bool,

    /// A port forward on a netd or auto NIC, `HOST_IP:HOST_PORT:GUEST_PORT` (TCP): this worker
    /// binds the host side and netd carries each connection to the guest's port. Repeatable.
    #[arg(long, value_name = "HOST_IP:HOST_PORT:GUEST_PORT", value_parser = parse_forward)]
    net_forward: Vec<(SocketAddrV4, u16)>,

    /// The NIC's control link (an inherited link the supervisor connects over): newline `watch`
    /// (the guest's address, then each change) on any NIC, `forward HOST_IP:HOST_PORT
    /// GUEST_PORT` and `unforward HOST_IP:HOST_PORT` on a netd or auto NIC, and `switch
    /// vmnet|netd` on an auto NIC.
    #[arg(long)]
    net_control_fd: Option<i32>,

    /// Guest MAC for the NIC (aa:bb:cc:dd:ee:ff). Default: the well-known vfkit MAC.
    #[arg(long)]
    net_mac: Option<String>,

    /// fd of the keyboard event socket (supervisor→worker). Enables the virtio-keyboard.
    /// Requires --input-ptr-fd (the pointer comes as a pair).
    #[arg(long, requires = "input_ptr_fd")]
    input_kbd_fd: Option<i32>,

    /// fd of the pointer event socket (supervisor→worker). Enables the virtio-pointer.
    #[arg(long, requires = "input_kbd_fd")]
    input_ptr_fd: Option<i32>,

    /// fd of the relative-pointer (mouse) event socket (supervisor→worker). Enables the
    /// virtio-mouse used in pointer-capture mode (M8). Optional; requires the pointer pair.
    #[arg(long, requires = "input_ptr_fd")]
    input_rel_ptr_fd: Option<i32>,

    /// fd of the touchpad event socket (supervisor→worker). Enables the virtio multitouch
    /// touchpad the guest runs its own gestures on. Optional; requires the pointer pair.
    #[arg(long, requires = "input_ptr_fd")]
    input_touchpad_fd: Option<i32>,

    /// The touchpad's surface in 0.01 mm, `WxH` (the host trackpad's real size; libinput reads
    /// it once at probe). Defaults to the built-in 124.8 × 76.8 mm.
    #[arg(long, value_parser = parse_touchpad_size, requires = "input_touchpad_fd")]
    input_touchpad_size: Option<TouchpadGeometry>,

    /// Write a VM snapshot to this path on a SIGUSR1 suspend trigger (M9 suspend/resume). When set,
    /// the worker installs a SIGUSR1 handler; on signal it quiesces the vCPUs, serializes
    /// vCPU+GIC+RAM to the file, and exits 126 ("snapshotted"). The supervisor drives the trigger
    /// and owns the path; resuming is a separate `--restore` boot.
    #[arg(long)]
    snapshot_file: Option<PathBuf>,

    /// Resume from a VM snapshot written by an earlier `--snapshot-file` suspend (M9), instead of a
    /// cold boot. Pass the SAME machine config (kernel/cmdline/cpus/ram) as the suspended VM plus
    /// this flag; the worker rebuilds the machine and restores RAM + every vCPU + the GIC so the
    /// guest continues mid-execution. Device state is not in the snapshot (re-established on resume).
    #[arg(long)]
    restore: Option<PathBuf>,

    /// What to do with the guest when the HOST goes to sleep. `s2idle` (default): pulse the guest
    /// sleep button on `willSleep` (holding the ack while it quiesces) and wake it on `didWake` —
    /// its own thaw re-reads the host-anchored RTC, so the wall clock is correct on every tier.
    /// `ignore`: leave it running with a frozen counter across host sleep (the old behavior).
    #[arg(long, default_value = "s2idle")]
    on_host_sleep: String,
}

/// Parse a `WIDTHxHEIGHT` display mode string into `(width, height)`.
/// A listener's place from its path flag or its link flag (clap keeps them exclusive).
/// A `--net-forward`: `HOST_IP:HOST_PORT:GUEST_PORT`.
fn parse_forward(s: &str) -> Result<(SocketAddrV4, u16)> {
    let (host, guest) = s
        .rsplit_once(':')
        .ok_or_else(|| anyhow::anyhow!("a forward is HOST_IP:HOST_PORT:GUEST_PORT, got {s:?}"))?;
    let host: SocketAddrV4 = host
        .parse()
        .map_err(|e| anyhow::anyhow!("forward host side {host:?}: {e}"))?;
    let guest: u16 = guest
        .parse()
        .map_err(|e| anyhow::anyhow!("forward guest port {guest:?}: {e}"))?;
    Ok((host, guest))
}

/// A `--guest-ram-blocks` layout: `(offset, block)` spans in bytes.
#[derive(Clone, Debug)]
struct GuestRamBlocks(Vec<(u64, u64)>);

/// Linux hot-adds memory on arm64 in 128 MiB blocks; a region of any other size loses its tail.
fn parse_virtio_mem_mib(s: &str) -> Result<u64> {
    let mib: u64 = s
        .parse()
        .with_context(|| format!("{s:?} is not a number of MiB"))?;
    anyhow::ensure!(
        mib > 0 && mib.is_multiple_of(128),
        "the virtio-mem region must be a positive multiple of 128 MiB, not {mib}"
    );
    Ok(mib)
}

fn parse_guest_ram_blocks(s: &str) -> Result<GuestRamBlocks> {
    s.split(',')
        .map(|span| {
            let (offset, block) = span
                .split_once(':')
                .ok_or_else(|| anyhow::anyhow!("a span is OFFSET:BLOCK, got {span:?}"))?;
            let number = |n: &str| {
                n.parse::<u64>()
                    .map_err(|e| anyhow::anyhow!("guest RAM block span {span:?}: {e}"))
            };
            Ok((number(offset)?, number(block)?))
        })
        .collect::<Result<_>>()
        .map(GuestRamBlocks)
}

fn listen_at(path: Option<PathBuf>, link: Option<i32>) -> Option<ListenAt> {
    path.map(ListenAt::Path).or(link.map(ListenAt::Link))
}

fn parse_display_size(s: &str) -> Result<(u32, u32)> {
    let (w, h) = s
        .split_once(['x', 'X'])
        .ok_or_else(|| anyhow::anyhow!("display size must be WIDTHxHEIGHT, got {s:?}"))?;
    let width = w
        .trim()
        .parse::<u32>()
        .map_err(|e| anyhow::anyhow!("invalid display width {w:?}: {e}"))?;
    let height = h
        .trim()
        .parse::<u32>()
        .map_err(|e| anyhow::anyhow!("invalid display height {h:?}: {e}"))?;
    Ok((width, height))
}

fn parse_touchpad_size(s: &str) -> Result<TouchpadGeometry> {
    TouchpadGeometry::parse(s).ok_or_else(|| {
        anyhow::anyhow!("touchpad size must be WIDTHxHEIGHT in 0.01 mm, both nonzero, got {s:?}")
    })
}

/// Parse a `--share TAG=PATH[:ro]` spec. The `=` split is first-match so the path may
/// contain `=`; the `:ro` suffix is only treated as a flag when it is exactly `:ro`.
fn parse_share(spec: &str) -> Result<FsShare> {
    let (tag, rest) = spec
        .split_once('=')
        .ok_or_else(|| anyhow::anyhow!("--share must be TAG=PATH[:ro], got {spec:?}"))?;
    anyhow::ensure!(!tag.is_empty(), "--share has an empty tag: {spec:?}");
    let (path, read_only) = match rest.strip_suffix(":ro") {
        Some(p) => (p, true),
        None => (rest, false),
    };
    anyhow::ensure!(!path.is_empty(), "--share has an empty path: {spec:?}");
    Ok(FsShare {
        tag: tag.to_string(),
        path: PathBuf::from(path),
        read_only,
    })
}

/// Parse a `--disk PATH[:qcow2][:ro]` attach spec into the path, `ro` and `qcow2`. A suffix is a
/// flag only when it's the exact trailing token; interior colons stay in the path. (`:create` is
/// resolved by the supervisor, which always writes the two others in this order.)
fn parse_disk_attach(spec: &str) -> Result<(PathBuf, bool, bool)> {
    let (rest, read_only) = match spec.strip_suffix(":ro") {
        Some(p) => (p, true),
        None => (spec, false),
    };
    let (path, qcow2) = match rest.strip_suffix(":qcow2") {
        Some(p) => (p, true),
        None => (rest, false),
    };
    anyhow::ensure!(!path.is_empty(), "--disk has an empty path: {spec:?}");
    Ok((PathBuf::from(path), read_only, qcow2))
}

/// Take a non-blocking advisory exclusive lock (`flock(LOCK_EX)`) on each writable disk's
/// backing file and return the held fds (drop = unlock). libkrun opens its own fd to the same
/// file for I/O; this guard fd only carries the lock, so a second VM attaching the same image
/// read-write fails fast instead of silently corrupting it. Read-only disks aren't locked.
fn lock_writable_disks(disks: &[DiskSpec]) -> Result<Vec<std::fs::File>> {
    use std::os::unix::io::AsRawFd;
    let mut guards = Vec::new();
    for disk in disks {
        if disk.read_only {
            continue;
        }
        let f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&disk.path)
            .with_context(|| format!("opening disk {:?} to lock it", disk.path))?;
        // SAFETY: `f` owns a valid fd for the duration of the call.
        let rc = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            anyhow::ensure!(
                err.raw_os_error() != Some(libc::EWOULDBLOCK),
                "disk {:?} is already attached read-write to another running VM; \
                 attach it `:ro` to share it, or stop the other VM",
                disk.path
            );
            return Err(err).with_context(|| format!("flock {:?}", disk.path));
        }
        guards.push(f);
    }
    Ok(guards)
}

/// Parse `aa:bb:cc:dd:ee:ff` into MAC bytes.
fn parse_mac(s: &str) -> Result<[u8; 6]> {
    let mut mac = [0u8; 6];
    let parts: Vec<&str> = s.split(':').collect();
    anyhow::ensure!(
        parts.len() == 6,
        "--net-mac must be six colon-separated hex octets, got {s:?}"
    );
    for (b, p) in mac.iter_mut().zip(parts) {
        *b = u8::from_str_radix(p, 16)
            .map_err(|_| anyhow::anyhow!("--net-mac has a non-hex octet {p:?} in {s:?}"))?;
    }
    Ok(mac)
}

/// Raise RLIMIT_NOFILE's soft limit toward the hard cap (clamped to OPEN_MAX, which macOS
/// always accepts). The venus render server spends one fd per guest shm blob; under the
/// launchd 256-fd default a GNOME login's context burst hits EMFILE and every blob/context
/// create fails (a guest-login crash class). The supervisor raises before spawning us, but
/// raise here too so direct/dev invocations of the worker are covered. Mirrors
/// limina::raise_fd_limit — keep the two in sync.
fn raise_fd_limit() {
    const TARGET: libc::rlim_t = 10240; // OPEN_MAX
    unsafe {
        let mut lim = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) != 0 {
            return;
        }
        let want = TARGET.min(lim.rlim_max); // RLIM_INFINITY compares greater
        if lim.rlim_cur >= want {
            return;
        }
        lim.rlim_cur = want;
        let _ = libc::setrlimit(libc::RLIMIT_NOFILE, &lim);
    }
}

/// Worker logging. The default filter is the build's (`limina_debug::logger::DEFAULT_SPEC`:
/// info, or warn in a release build; per-frame GPU device chatter lives at trace/debug either
/// way); RUST_LOG overrides it — e.g.
/// RUST_LOG=debug for venus host-init, RUST_LOG=trace for the present-path DIAGs.
///
/// The sink is NON-BLOCKING by default: log writes land in a large bounded channel
/// drained by a writer thread, and when the channel is full new lines are DROPPED
/// (and counted) instead of stalling the emitter. Synchronous stderr writes from the
/// GPU worker/fence threads measurably destabilize frame pacing — RUST_LOG=trace
/// benchmarking produced ~2k blocking writes/s and a 40–60 fps ping-pong;
/// with log-heavy debugging the *logging* must not become the stall
/// under investigation. Drops are reported to stderr (directly, bypassing the
/// channel) by a watcher thread, so a lossy capture is always self-identifying.
/// `LIMINA_LOG_BLOCKING=1` restores the plain synchronous logger for the runs where
/// every line matters more than pacing.
/// The non-blocking logger's guard: dropping it drains the channel to stderr.
static LOG_GUARD: std::sync::Mutex<Option<tracing_appender::non_blocking::WorkerGuard>> =
    std::sync::Mutex::new(None);

/// The worker's exit code for a snapshot it did not restore, with the guest never run: the
/// supervisor keeps the snapshot. Mirrored by hand in limina's
/// `supervisor::WORKER_EXIT_RESTORE_REFUSED`.
pub(crate) const WORKER_EXIT_RESTORE_REFUSED: i32 = 124;

/// The worker's exit once the guest's snapshot is on disk. `limina::supervisor` has the same value.
pub(crate) const WORKER_EXIT_SNAPSHOT: i32 = 126;

/// Exit the worker with `code` once the log lines already emitted have reached stderr. A
/// plain `process::exit` right after a log line races the logger's writer thread, and the
/// line that explains the exit is the one lost (a refused restore's device difference).
pub(crate) fn exit_flushing_logs(code: i32) -> ! {
    let guard = LOG_GUARD.lock().ok().and_then(|mut g| g.take());
    drop(guard);
    std::process::exit(code)
}

/// The filter starts from `RUST_LOG` and the supervisor can change it later (`debug_link`).
fn init_worker_logging() {
    if std::env::var_os("LIMINA_LOG_BLOCKING").is_some() {
        // Microsecond timestamps: per-frame work (present, fences) is sub-millisecond —
        // second-resolution stamps make inter-event timing unreadable in trace captures.
        limina_debug::logger::init(|b| {
            b.format_timestamp_micros();
        });
        return;
    }
    let (writer, guard) = tracing_appender::non_blocking::NonBlockingBuilder::default()
        .lossy(true)
        .buffered_lines_limit(128_000)
        .finish(std::io::stderr());
    // Worker-lifetime logger. Most exits are process-terminal (PSCI teardown / exec) and may
    // drop the tail; an exit the worker decides on goes through `exit_flushing_logs`.
    if let Ok(mut slot) = LOG_GUARD.lock() {
        *slot = Some(guard);
    }
    let errors = writer.error_counter();
    let _ = std::thread::Builder::new()
        .name("log-drop-watch".into())
        .spawn(move || {
            let mut last = 0usize;
            loop {
                std::thread::sleep(std::time::Duration::from_secs(5));
                let now = errors.dropped_lines();
                if now > last {
                    // Direct stderr, NOT the logger: the report must get out exactly
                    // when the channel is the thing that's full.
                    eprintln!(
                        "worker log: {} lines dropped by the non-blocking logger \
                         (total {now}); set LIMINA_LOG_BLOCKING=1 if every line matters",
                        now - last
                    );
                    last = now;
                }
            }
        });
    limina_debug::logger::init(|b| {
        b.target(env_logger::Target::Pipe(Box::new(writer)))
            .format_timestamp_micros();
    });
}

/// Default ceiling, in MiB, on host GPU memory held on the guest's behalf.
///
/// The guest cannot see this memory. A guest that leaks `VkDeviceMemory` grows the *host*
/// worker, so its own OOM killer never fires and the guest's memory graphs stay flat;
/// what happens instead is that macOS eventually picks the worker as the largest
/// compressed process and SIGKILLs it, killing the VM with no guest backtrace, no crash
/// report, and at a moment unrelated to the allocation at fault. (2026-08-06: a Vulkan
/// compositor re-allocated a 4K backdrop texture instead of reusing it — ~51 GB/hour —
/// and the VM died at 142 GB. See `spikes/wallpaper-backdrop-leak/`.)
///
/// Capping it trades that for one guest client losing its GPU context, with the culprit
/// and its allocation histogram named in the worker log, while the VM and every other
/// client keep running. It is a context kill rather than a returned error because venus
/// submits `vkAllocateMemory` asynchronously and never reads the host's result — full
/// reasoning in the renderer's `budget.rs`.
///
/// Deliberately generous: this is a runaway backstop, not a working-set limit. A healthy
/// desktop guest holds well under its own RAM in host GPU memory, and the two-tier
/// guarantee means a stock guest must never trip this in normal use — so the number is
/// set far above any legitimate workload while staying far below the footprint that gets
/// a worker killed.
fn default_gpu_mem_budget_mib(ram_mib: usize) -> usize {
    const FLOOR_MIB: usize = 8192;
    std::cmp::max(FLOOR_MIB, ram_mib.saturating_mul(2))
}

fn main() -> Result<()> {
    raise_fd_limit();

    // Before anything else: the worker inherits the supervisor's stderr, so a Dock-launched
    // Limina.app silences the worker's panics exactly as it silences the supervisor's. Both
    // append to the same log; each record names its own binary and pid.
    limina_paniclog::install(env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));

    // Started by launchd as the worker's launcher (crates/limina-launch): not a VM, and no clap,
    // whose required flags it does not carry.
    let argv: Vec<std::ffi::OsString> = std::env::args_os().collect();
    if limina_launch::is_launcher_invocation(argv.get(1).map(|a| a.as_os_str())) {
        std::process::exit(limina_launch::launcher_main(&argv));
    }

    init_worker_logging();

    // Upstream KosmicKrisp gates its VK_EXT_custom_border_color (+ border_color_swizzle)
    // implementation behind MESA_KK_EXPERIMENTAL=custom_border, default OFF. zink-on-KK
    // needs the extension for its GL 3.2+ tier, and since the MTL4 rebase we
    // adopt upstream's implementation instead of carrying our own advertise (mechanism
    // upstream, policy here). Respect an explicit override from the environment.
    if std::env::var_os("MESA_KK_EXPERIMENTAL").is_none() {
        // SAFETY: still on main() with no thread spawned, so nothing can be in `getenv`.
        unsafe { std::env::set_var("MESA_KK_EXPERIMENTAL", "custom_border") };
    }

    let cli = Cli::parse();
    let restoring = cli.restore.is_some();
    match run(cli) {
        // Whatever stopped a restoring worker before its VM was built -- a disk another VM holds,
        // a taken port -- stopped it before the guest ran. The disk is as the suspend left it, so
        // the session is still good: refuse it rather than exit as a crash, which costs it.
        Err(e) if restoring && !krun::vm_was_built() => {
            log::error!("restore refused: the VM could not be set up: {e:#}");
            exit_flushing_logs(WORKER_EXIT_RESTORE_REFUSED)
        }
        ran => ran,
    }
}

/// Set the VM up as `cli` asks and run it.
fn run(cli: Cli) -> Result<()> {
    // Bound the host GPU memory the guest can hold (mechanism: virglrs's
    // `budget.rs`, which reads this once at its first allocation). Policy is here
    // because guest RAM is here. An explicit setting always wins; `0` keeps the ledger
    // and its diagnostics but lifts the cap.
    if std::env::var_os("LIMINA_GPU_MEM_BUDGET_MIB").is_none() {
        // SAFETY: still on main() with no thread spawned, so nothing can be in `getenv`.
        unsafe {
            std::env::set_var(
                "LIMINA_GPU_MEM_BUDGET_MIB",
                default_gpu_mem_budget_mib(cli.ram_mib).to_string(),
            )
        };
    }

    // Mesa reads these when the renderer first loads it, which is after every thread below has
    // started, so they are set here or not at all.
    if let Some(dir) = &cli.gpu_shader_cache {
        match std::fs::create_dir_all(dir) {
            Ok(()) => {
                for (k, v) in shader_cache::env(dir, |k| std::env::var_os(k).is_some()) {
                    // SAFETY: still on main() with no thread spawned, so nothing can be in `getenv`.
                    unsafe { std::env::set_var(k, v) };
                }
            }
            Err(e) => log::warn!(
                "virtio-gpu: shader cache {} unusable, Mesa keeps its default: {e}",
                dir.display()
            ),
        }
    }

    // clap guarantees exactly one of --firmware / --kernel is present.
    let boot = match cli.kernel {
        Some(image) => BootSource::Kernel(KernelSpec {
            image,
            initramfs: cli.initramfs,
            cmdline: cli.cmdline,
        }),
        None => BootSource::Firmware(cli.firmware.expect("clap requires firmware or kernel")),
    };

    // Disks attach in order: the first `--disk` is `vda` (block id "root", preserved so a
    // pre-M10 single-disk snapshot still matches), the next `vdb` ("disk1"), … `--read-only`
    // is a back-compat alias for `:ro` on the first disk.
    let disks: Vec<DiskSpec> = cli
        .disk
        .iter()
        .enumerate()
        .map(|(i, spec)| {
            let (path, mut read_only, qcow2) = parse_disk_attach(spec)?;
            if i == 0 && cli.read_only {
                read_only = true;
            }
            let id = if i == 0 {
                "root".to_string()
            } else {
                format!("disk{i}")
            };
            Ok(DiskSpec {
                id,
                path,
                read_only,
                qcow2,
            })
        })
        .collect::<Result<_>>()?;

    // Take a host-side advisory exclusive lock on every WRITABLE backing file and hold it for
    // the VM's lifetime, so the same image can't be attached read-write to two running VMs (a
    // silent corruption footgun). Read-only disks may be shared. Held in `main` scope across
    // `krun::boot` (which never returns on a clean shutdown).
    let _disk_locks = lock_writable_disks(&disks)?;

    let mut shares: Vec<FsShare> = cli
        .rootfs
        .map(|path| FsShare {
            tag: "/dev/root".to_string(),
            path,
            read_only: false,
        })
        .into_iter()
        .collect();
    for spec in &cli.share {
        shares.push(parse_share(spec)?);
    }

    let vsock = match (cli.vsock_port, cli.vsock_socket) {
        (Some(port), Some(socket_path)) => Some(VsockSpec {
            port,
            socket_path,
            bench: match std::env::var("LIMINA_VSOCK_BENCH") {
                Ok(spec) => {
                    let (port, path) = spec.split_once(':').ok_or_else(|| {
                        anyhow::anyhow!("LIMINA_VSOCK_BENCH wants <port>:<socket>")
                    })?;
                    let port = port
                        .parse()
                        .with_context(|| format!("LIMINA_VSOCK_BENCH port {port:?}"))?;
                    Some((port, PathBuf::from(path)))
                }
                Err(_) => None,
            },
        }),
        _ => None,
    };

    let display = {
        let sink = if cli.display_window {
            let control_fd = cli.control_fd.unwrap_or(-1);
            if control_fd >= 0 {
                // #8 leg 2: the GPU device reads the supervisor's "shown <id>" acks off
                // the control socketpair (same fd; the display backend only writes).
                // The fd number is process-wide — env is just the in-process rendezvous.
                // SAFETY: still on main(); the GPU and renderer threads start below.
                unsafe { std::env::set_var("LIMINA_SHOWN_ACK_FD", control_fd.to_string()) };
            }
            // The renderer mints the accelerated tiers' surfaces itself, so it gets its own way to
            // hand them to the supervisor (the sw2d ring uses the WindowConfig below). Installed
            // before any GPU/renderer init: a surface minted without it would be global.
            if let Some(name) = cli.surface_port_name.as_deref() {
                surface_publisher::install(name);
            }
            // The Metal transport's scanouts are shown as copies this process blits.
            scanout_copier::install();
            // Whether the guest is decoding video, for the supervisor's keep-the-display-awake
            // policy. Before the renderer starts, for the same reason: a codec keeps the observer
            // it was created under.
            video_state::install(control_fd);
            Some(DisplaySink::Window {
                control_fd,
                surface_port_name: cli.surface_port_name.clone(),
            })
        } else {
            cli.display_capture.map(DisplaySink::CapturePng)
        };
        match sink {
            Some(sink) => {
                let (width, height) = parse_display_size(&cli.display_size)?;
                Some(DisplaySpec {
                    width,
                    height,
                    pool: cli.display_pool,
                    sink,
                    software_2d: cli.gpu_software_2d,
                    metal: cli.gpu_metal,
                    pipeline_cache_key: cli.gpu_cache_key.clone(),
                    control_socket: listen_at(cli.display_control_socket, cli.display_control_fd),
                })
            }
            None => None,
        }
    };

    let input = match (cli.input_kbd_fd, cli.input_ptr_fd) {
        (Some(kbd_fd), Some(ptr_fd)) => Some(InputSpec {
            kbd_fd,
            ptr_fd,
            rel_ptr_fd: cli.input_rel_ptr_fd.unwrap_or(-1),
            touchpad_fd: cli.input_touchpad_fd.unwrap_or(-1),
            touchpad_geometry: cli.input_touchpad_size.unwrap_or_default(),
        }),
        _ => None,
    };

    let host_sleep_s2idle = match cli.on_host_sleep.as_str() {
        "s2idle" => true,
        "ignore" => false,
        other => anyhow::bail!("--on-host-sleep must be 's2idle' or 'ignore', got {other:?}"),
    };

    let net_mac = cli.net_mac.as_deref().map(parse_mac).transpose()?;
    anyhow::ensure!(
        cli.net_netd || cli.net_auto || cli.net_forward.is_empty(),
        "--net-forward needs --net-netd or --net-auto"
    );
    anyhow::ensure!(
        cli.net_netd || cli.net_auto || cli.net_vmnet.is_some() || cli.net_control_fd.is_none(),
        "--net-control-fd needs a NIC"
    );
    let netd_spec = NetdSpec {
        forwards: cli.net_forward,
    };
    let net_backend = match (cli.net_vmnet, cli.net_netd, cli.net_auto) {
        (Some(mode), false, false) => Some(NetBackend::Vmnet(mode)),
        (None, true, false) => Some(NetBackend::Netd(netd_spec)),
        (None, false, true) => Some(NetBackend::Auto(netd_spec)),
        (None, false, false) => None,
        _ => unreachable!("clap rejects more than one of the --net-* backends"),
    };
    let net = net_backend.map(|backend| NetSpec {
        backend,
        mac: net_mac,
        control: cli.net_control_fd.map(ListenAt::Link),
    });

    let spec = VmSpec {
        cpus: cli.cpus,
        ram_mib: cli.ram_mib,
        ipa_granule: cli.ipa_granule,
        nested_virt: cli.nested_virt,
        balloon_control_socket: listen_at(cli.balloon_control_socket, cli.balloon_control_fd),
        boot,
        disks,
        shares,
        vsock,
        console: if cli.console_pty {
            Some(ConsoleSpec::Pty)
        } else if let Some(fd) = cli.serial_fd {
            Some(ConsoleSpec::Fd(fd))
        } else {
            cli.console.map(|output| ConsoleSpec::File {
                output,
                input: cli.console_input,
            })
        },
        virtio_console: cli.virtio_console.map(|output| VirtioConsoleSpec {
            output,
            input: cli.virtio_console_input,
        }),
        spice_fd: cli.spice_fd,
        qga_fd: cli.qga_fd,
        debug_port_fd: cli.debug_port_fd,
        display,
        input,
        net,
        battery: !cli.no_battery,
        snd: !cli.no_snd,
        mic: cli.mic,
        usb: cli.usb,
        cpufreq: cli.cpufreq,
        little_vcpus: cli.little_vcpus,
        tpm: cli.tpm || cli.tpm_state.is_some(),
        tpm_state: cli.tpm_state.clone(),
        efi_vars: cli.efi_vars.clone(),
        boot_logo: cli.boot_logo.clone(),
        boot_menu: cli.boot_menu,
        acpi: cli.acpi,
        acpi_spcr: cli.acpi_spcr,
        extra_bootargs: cli.extra_bootargs.clone(),
        fido_socket: cli.fido_fd.map(ListenAt::Link),
        moc_socket: cli.moc_fd.map(ListenAt::Link),
        free_page_reporting: cli.balloon_free_page_reporting,
        deflate_on_oom: cli.balloon_deflate_on_oom,
        guest_ram_blocks: cli.guest_ram_blocks.map(|b| b.0),
        virtio_mem_mib: cli.virtio_mem_mib,
        virtio_mem_requested_mib: cli.virtio_mem_requested_mib,
        snapshot_file: cli.snapshot_file,
        restore_file: cli.restore,
        host_sleep_s2idle,
        smbios_oem_strings: cli.smbios_oem_string,
    };

    // After every `set_var` above: from here on another thread is running.
    memory_trace::start();
    if let Some(fd) = cli.debug_control_fd {
        debug_link::install(ListenAt::Link(fd))?;
    }

    krun::boot(&spec)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::io::AsRawFd;

    #[test]
    fn a_guest_ram_layout_parses_as_offset_block_spans() {
        assert_eq!(
            parse_guest_ram_blocks("0:2097152").unwrap().0,
            vec![(0, 2 << 20)]
        );
        assert_eq!(
            parse_guest_ram_blocks("0:2097152,4294967296:16384")
                .unwrap()
                .0,
            vec![(0, 2 << 20), (4 << 30, 16 << 10)]
        );
        assert!(parse_guest_ram_blocks("0").is_err());
        assert!(parse_guest_ram_blocks("0:2M").is_err());
    }

    #[test]
    fn virtio_mem_regions_are_whole_memory_blocks() {
        assert_eq!(parse_virtio_mem_mib("4096").unwrap(), 4096);
        assert!(parse_virtio_mem_mib("0").is_err());
        assert!(parse_virtio_mem_mib("100").is_err());
    }

    #[test]
    fn gpu_mem_budget_is_a_runaway_backstop_not_a_working_set_limit() {
        // Small guests get the floor, not 2x — 2 GiB of guest RAM does not mean 4 GiB is
        // a sane ceiling on host GPU memory (one 4K swapchain plus a browser's textures
        // already runs to hundreds of MiB, and headroom is what keeps a legitimate
        // workload from ever meeting the cap).
        assert_eq!(default_gpu_mem_budget_mib(2048), 8192);
        assert_eq!(default_gpu_mem_budget_mib(4096), 8192);
        // Past the floor it tracks guest RAM, so a big VM gets proportionate headroom.
        assert_eq!(default_gpu_mem_budget_mib(8192), 16384);
        assert_eq!(default_gpu_mem_budget_mib(16384), 32768);
        // The leak that motivated this reached 142 GB; every default is far below it.
        assert!(default_gpu_mem_budget_mib(65536) < 142_000);
        // Never zero — zero means "no cap" to the renderer, so the degenerate input must
        // not silently disable enforcement.
        assert!(default_gpu_mem_budget_mib(0) > 0);
    }

    #[test]
    fn parse_mac_accepts_colon_hex_and_rejects_garbage() {
        assert_eq!(
            parse_mac("5a:94:ef:e4:0c:ee").unwrap(),
            [0x5a, 0x94, 0xef, 0xe4, 0x0c, 0xee]
        );
        assert_eq!(
            parse_mac("AA:BB:CC:00:11:22").unwrap(),
            [0xaa, 0xbb, 0xcc, 0x00, 0x11, 0x22]
        );
        assert!(parse_mac("5a:94:ef:e4:0c").is_err()); // five octets
        assert!(parse_mac("zz:94:ef:e4:0c:ee").is_err()); // non-hex
        assert!(parse_mac("5a94efe40cee").is_err()); // no colons
    }

    #[test]
    fn parse_disk_attach_ro_suffix() {
        let (p, ro, _) = parse_disk_attach("/d/a.raw").unwrap();
        assert_eq!(p, PathBuf::from("/d/a.raw"));
        assert!(!ro);
        let (p, ro, qcow2) = parse_disk_attach("/d/a.raw:ro").unwrap();
        assert!(!qcow2);
        assert_eq!(p, PathBuf::from("/d/a.raw"));
        assert!(ro);
        // Interior colon is part of the path.
        let given = parse_disk_attach("/d/a.qcow2:qcow2:ro").unwrap();
        assert_eq!(given, (PathBuf::from("/d/a.qcow2"), true, true));
        // The name alone says nothing: the guest wrote what is inside it.
        assert!(!parse_disk_attach("/d/a.qcow2").unwrap().2);
        let (p, ro, _) = parse_disk_attach("/weird:dir/a.raw").unwrap();
        assert_eq!(p, PathBuf::from("/weird:dir/a.raw"));
        assert!(!ro);
        assert!(parse_disk_attach(":ro").is_err());
    }

    /// The id scheme: first disk keeps the historical "root" id (so a pre-M10 single-disk
    /// snapshot still matches), the rest are positional "disk1", "disk2", … This mirrors the
    /// id assignment in `main`.
    #[test]
    fn positional_block_ids_keep_root_first() {
        let ids: Vec<String> = (0..3)
            .map(|i| {
                if i == 0 {
                    "root".to_string()
                } else {
                    format!("disk{i}")
                }
            })
            .collect();
        assert_eq!(ids, ["root", "disk1", "disk2"]);
    }

    #[test]
    fn lock_writable_disks_blocks_a_second_rw_attach_but_allows_ro() {
        let dir = std::env::temp_dir().join(format!("limina-vmm-locktest-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("data.raw");
        std::fs::write(&path, [0u8; 4096]).unwrap();

        let rw = DiskSpec {
            id: "root".into(),
            path: path.clone(),
            read_only: false,
            qcow2: false,
        };
        let ro = DiskSpec {
            id: "root".into(),
            path: path.clone(),
            read_only: true,
            qcow2: false,
        };

        // First writable attach takes the lock.
        let guard = lock_writable_disks(std::slice::from_ref(&rw)).unwrap();
        assert_eq!(guard.len(), 1);
        // A second writable attach of the SAME file is refused.
        assert!(lock_writable_disks(std::slice::from_ref(&rw)).is_err());
        // A read-only attach is allowed (and takes no lock).
        assert!(
            lock_writable_disks(std::slice::from_ref(&ro))
                .unwrap()
                .is_empty()
        );

        // Dropping the guard releases the lock so it can be taken again.
        drop(guard);
        let again = lock_writable_disks(std::slice::from_ref(&rw)).unwrap();
        // Sanity: the lock fd is real.
        assert!(again[0].as_raw_fd() >= 0);
        drop(again);

        std::fs::remove_dir_all(&dir).ok();
    }
}
