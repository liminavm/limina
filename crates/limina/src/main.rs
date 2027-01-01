// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! limina — the front-end / supervisor (decision D3).
//!
//! For M1 this is a CLI that resolves a VM config, spawns the entitled `limina-vmm`
//! worker as a dedicated child process, and supervises its lifecycle (graceful
//! power-off on Ctrl-C, force-kill on timeout, report when the VM stops). The
//! AppKit UI grows on top of this supervisor later.

// What this build is: version, date, and the revision of every dependency it carries
// (the About menu).
mod about;
mod balloon_policy;
// Which bundle this is: its parking-lot name and CDHash (the identity's `limina_bundle`).
mod bundle_id;
mod center;
mod clipboard;
mod control;
mod debug_ctl;
mod debug_port;
mod elastic_mem;
mod fido;
mod forward;
mod guest_sound;
mod host_state;
// macOS's own Modifier Keys configuration, which positional normalization must read past.
mod hostmods;
mod hosttrackpad;
mod inject;
mod lifecycle;
mod moc;
mod nested_virt;
mod no_throttle;
mod page_reporting;
mod power_profile;
mod qga;
mod runtime_ctl;
mod sep;
mod serial_console;
mod session;
mod supervisor;
mod uplinks;
mod vcpu_policy;
mod vdagent;
mod venus_env;
mod vmlib;
mod window;

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use clap::Parser;
use limina_launch::connect::{Connector, Endpoint};

use crate::supervisor::WorkerSpec;

/// Run a Linux guest on limina (supervises the limina-vmm worker).
#[derive(Parser, Debug)]
#[command(name = "limina", about, version)]
struct Cli {
    /// Managed-VM verbs (create/start/ls/stop/rm/center). Without a subcommand the
    /// flat flags below describe one ephemeral VM, exactly as before.
    #[command(subcommand)]
    cmd: Option<Cmd>,

    /// EFI firmware image to load into guest RAM. The stock-baseline boot path; mutually
    /// exclusive with --kernel. Optional under --window: windowed boots default to the bundled
    /// or built firmware, Cardea's `efi.fd` (see `resolve_windowed_firmware`). A headless boot
    /// still needs --firmware or --kernel.
    #[arg(long, conflicts_with = "kernel")]
    firmware: Option<PathBuf>,

    /// A BMP the firmware shows as its boot logo in place of its own, and the window shows
    /// before the firmware's first frame: uncompressed, 8 (palettised), 24 or 32 bits per pixel,
    /// at most 4 MiB. A managed VM takes it from `boot.logo`.
    #[arg(long, value_name = "FILE", conflicts_with = "kernel")]
    boot_logo: Option<PathBuf>,

    /// Open on the firmware's console and show the loader's boot menu, for this boot only: a
    /// reboot goes back to the quiet boot. Nothing is shown if the start resumes a suspended
    /// guest.
    #[arg(long, conflicts_with = "kernel")]
    boot_menu: bool,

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
    /// libkrun writes the SMBIOS table on the firmware path alone, so this conflicts with
    /// `--kernel` rather than being accepted and silently ignored.
    ///
    /// The guest reads these from `/sys/firmware/dmi/entries`; systemd consumes any string of
    /// the form `io.systemd.credential:<name>=<value>` as a credential. That makes a secret
    /// **per-VM and host-set** — unlike a UKI `.cmdline`, which is per-image and readable by
    /// every process in the guest via `/proc/cmdline`.
    #[arg(
        long = "smbios-oem-string",
        value_name = "STRING",
        conflicts_with = "kernel"
    )]
    smbios_oem_string: Vec<String>,

    /// Host directory to serve as the guest root over virtio-fs (tag `/dev/root`).
    #[arg(long)]
    rootfs: Option<PathBuf>,

    /// Attach a disk to the guest as virtio-blk (repeatable): `PATH[:qcow2][:ro][:create=SIZE]`. The
    /// first `--disk` is the boot disk (`vda`), the next `vdb`, and so on — attach order is
    /// device order. `:ro` opens it read-only; `:create=SIZE` (e.g. `50G`, `512M`) creates a
    /// blank sparse raw image at PATH if it doesn't already exist, then attaches it. Optional
    /// for a direct kernel boot.
    #[arg(long, value_name = "PATH[:qcow2][:ro][:create=SIZE]")]
    disk: Vec<String>,

    /// Open the FIRST `--disk` read-only (back-compat alias; prefer a per-disk `:ro` suffix).
    #[arg(long)]
    read_only: bool,

    /// Attach a read-only ISO / CD-ROM image (repeatable). Sugar for `--disk PATH:ro`, appended
    /// after the data disks; the guest sees a read-only `/dev/vdX` (mount it with `mount -o ro`).
    #[arg(long, value_name = "PATH")]
    cdrom: Vec<PathBuf>,

    /// The order the worker gets the drives in, which is the order the firmware finds them in
    /// (`vmlib::start_order`). Empty is the disks, then the CD-ROMs. Only a managed VM has one.
    #[arg(skip)]
    drive_order: Vec<vmlib::start_order::Drive>,

    /// Share a host directory into the guest (repeatable): `[NAME=]PATH[:ro]`. NAME
    /// defaults to the directory's basename; the share is tagged `limina-NAME` over
    /// virtio-fs and the guest agent auto-mounts it at /media/NAME (a guest without
    /// the agent can `mount -t virtiofs limina-NAME <dir>` by hand).
    #[arg(long = "share", value_name = "[NAME=]PATH[:ro]")]
    share: Vec<String>,

    /// Number of vCPUs.
    #[arg(long, default_value_t = 4)]
    cpus: u8,

    /// Guest RAM in MiB.
    #[arg(long, default_value_t = 4096)]
    ram_mib: usize,

    /// Guest vsock port for the guest agent (host listens on --vsock-socket).
    #[arg(long, requires = "vsock_socket")]
    vsock_port: Option<u32>,

    /// Host UNIX socket path the host side listens on for the guest agent.
    #[arg(long, requires = "vsock_port")]
    vsock_socket: Option<PathBuf>,

    /// Bind the supervisor-owned control plane at this path instead of the private
    /// default (lets a test harness join the plane as a peer). Unlike --vsock-*, the
    /// supervisor still serves the protocol itself.
    #[arg(long, conflicts_with = "vsock_socket")]
    control_socket: Option<PathBuf>,

    /// Capture the guest serial console to this file.
    #[arg(long)]
    console: Option<PathBuf>,

    /// Optional FIFO/file feeding the guest serial console input (pairs with --console).
    #[arg(long, requires = "console")]
    console_input: Option<PathBuf>,

    /// Wire the guest serial to an interactive pseudo-terminal instead of a file; the
    /// worker prints the slave device path to attach with `screen <path>`.
    #[arg(long, conflicts_with = "console")]
    console_pty: bool,

    /// Enable VM suspend (M9): forward `--snapshot-file <path>` to the worker so a SIGUSR1 to the
    /// worker writes a VM snapshot there and exits "snapshotted" (126). Resume is AUTOMATIC and
    /// one-shot: a snapshot present at this path when the worker spawns is consumed and restored
    /// (pass the SAME machine config it was suspended with). There is deliberately no --restore
    /// flag — a restore mismatched against the suspend state destroys the disk (see
    /// supervisor::take_pending_resume).
    #[arg(long)]
    snapshot_file: Option<PathBuf>,

    /// Discard a pending suspend for this run: delete the armed snapshot so this boot is COLD
    /// instead of resuming it. Flat `--disk` runs arm suspend by default with the snapshot
    /// living beside the boot disk (`<disk>.limina-suspend.bin` — the pair is only valid
    /// together); without this flag an existing snapshot is always consumed and resumed — a VM
    /// never boots past a pending resume.
    #[arg(long)]
    discard_suspend: bool,

    /// Managed-VM only (M9.2): the bundle's `state.toml`, so the supervisor can persist the
    /// `[suspended]` record when the worker exits 126. Set by `cli_from_definition`; not a user
    /// flag. Distinct from `--window-state-file` (which is windowed-display only).
    #[arg(skip)]
    suspend_state_file: Option<PathBuf>,

    /// Window-close policy (M9.4). Set by `cli_from_definition` from `[display]
    /// on_window_close`; not a user flag. The default (Suspend) only takes effect when
    /// suspend is armed (`suspend_state_file` + `snapshot_file`), i.e. managed VMs — a flat
    /// `--disk` run has nothing to persist a suspend into and resolves to Shutdown.
    #[arg(skip)]
    on_window_close: vmlib::schema::WindowCloseAction,

    /// Capture the guest virtio-console (`hvc0`) output to this file — the robust
    /// bidirectional console. Pair with `console=hvc0` on the cmdline and
    /// --virtio-console-input to make hvc0 the guest's interactive `/dev/console`.
    #[arg(long)]
    virtio_console: Option<PathBuf>,

    /// Optional FIFO/file feeding the guest virtio-console (`hvc0`) input.
    #[arg(long, requires = "virtio_console")]
    virtio_console_input: Option<PathBuf>,

    /// Open a native window showing the guest display (the worker streams its scanout as
    /// a shared IOSurface). Mutually exclusive with --display-capture.
    #[arg(long, conflicts_with = "display_capture")]
    window: bool,

    /// Attach a virtio-gpu display and capture presented frames to this PNG path.
    #[arg(long)]
    display_capture: Option<PathBuf>,

    /// Attach a virtio-gpu display (at --display-size) with no window, whose frames the worker
    /// hands to this supervisor as a windowed one does, so `limina debug <vm> capture still|start|
    /// stop` work on a headless run. Off by default: without it a headless worker publishes no
    /// surfaces, and since the worker's display sink is chosen when it launches, capture cannot be
    /// turned on later. `LIMINA_HEADLESS_CAPTURE=1` asks for it too, on a flat run that names no
    /// other display (never on a managed VM). A display changes the guest's device set, so a suspend taken with it resumes only
    /// with one.
    #[arg(long, conflicts_with_all = ["window", "display_capture"])]
    headless_capture: bool,

    /// Give a headless run the virtio keyboard, pointer, mouse and touchpad a windowed run
    /// always has, so `limina input` can drive it. Changes the guest's device set, so a
    /// suspend taken with it resumes only with it. Implied by --window. A managed VM sets it
    /// with `[hardware] input = true`, or `limina start <vm> --input` for one run.
    #[arg(long)]
    input: bool,

    /// Display size as WIDTHxHEIGHT (e.g. 1280x800). Used with --display-capture; windowed
    /// boots derive their size from --display-resolution (this is only the last-resort
    /// fallback on a screen-less host).
    #[arg(long, default_value = "1280x800")]
    display_size: String,

    /// How many virtio-gpu scanouts to configure (1..=16). `num_scanouts` is device-config
    /// state the guest driver reads once at probe, so every display a VM may *ever* be given
    /// has to exist from boot: slot 0 boots connected, the rest boot disconnected and wait to
    /// be given an identity. 1 is the single-display device limina has always built.
    /// Falls back to `LIMINA_DISPLAY_POOL` so the spike scripts can drive it.
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..=16))]
    display_pool: Option<u32>,

    /// What resolution the guest display is driven to (windowed boots only): `host` (default)
    /// follows the screen the window is on, letterboxing the window as needed — fullscreen
    /// needs no modeset; `dynamic` makes the guest follow the window (drag-end resize, and
    /// guest modesets resize the window — the original behavior); WIDTHxHEIGHT fixes it
    /// (letterboxed, driven once at boot, never re-pushed).
    #[arg(
        long,
        default_value = "host",
        value_parser = parse_display_resolution_arg,
        conflicts_with = "display_capture"
    )]
    display_resolution: vmlib::schema::DisplayResolution,

    /// Persist + restore the VM window's frame (and dynamic-mode resolution) in this TOML
    /// file. Managed starts pass the bundle's state.toml automatically; ad-hoc --window runs
    /// opt in with an explicit path (no persistence otherwise).
    #[arg(long, requires = "window")]
    window_state_file: Option<PathBuf>,

    /// UNIX-socket path for runtime display-resize requests, forwarded to the worker. The
    /// window-resize gesture and the test harness connect here to reflow the guest resolution.
    #[arg(long)]
    display_control_socket: Option<PathBuf>,

    /// Dynamic memory range as `MIN..MAX` (M6), e.g. `2G..12G` or `2048..12288` (bare = MiB).
    /// `MAX` is the RAM libkrun allocates (overrides --ram-mib); the balloon policy shrinks
    /// effective guest RAM toward `MIN` under low pressure and grows it back toward `MAX` under
    /// load. Implies a balloon control socket. Omitted ⇒ static `--ram-mib`.
    #[arg(long)]
    memory: Option<String>,

    /// UNIX-socket path for runtime balloon control (M6), forwarded to the worker. The
    /// dynamic-memory policy and the test harness connect here to drive the target / read `stats`.
    /// Auto-allocated when `--memory` is given.
    #[arg(long)]
    balloon_control_socket: Option<PathBuf>,

    /// How hard the balloon reclaims idle guest memory (only meaningful with `--memory`).
    /// `moderate` (default) and `light` key the squeeze to HOST memory pressure and leave the
    /// guest a page-cache allowance while the host is fine; `aggressive` squeezes to the floor
    /// whenever the guest is idle; `disabled` never drives the balloon (free-page reporting
    /// still returns freed guest memory). See spikes/mem-overhead-2026-07-02 for the numbers.
    #[arg(long, value_enum, default_value_t = balloon_policy::ReclaimMode::Moderate)]
    reclaim: balloon_policy::ReclaimMode,

    /// How hard idle guest vCPUs are offlined (the CPU sibling of `--reclaim`). `--cpus` is the
    /// maximum and what the VM boots with; this governs how far below it the guest may be asked
    /// to go while it has nothing to run — `light` gives back at most half, `moderate` squeezes
    /// toward two, `aggressive` toward one. `disabled` (the default) never offlines anything, and
    /// the guest is not even asked to report. A vCPU that is online but only lightly busy still
    /// costs the host per-vCPU timer exits; see `crate::vcpu_policy` for the measurement.
    #[arg(long, value_enum, default_value_t = vcpu_policy::CpuReclaim::Disabled)]
    cpu_reclaim: vcpu_policy::CpuReclaim,

    /// Expose the virtual cpufreq controller (`qemu,virtual-cpufreq`) to the guest — forwarded to
    /// the worker. OFF by default. It does not make anything run faster: it gives the guest
    /// cpufreq policies and a frequency-invariance source, which are two of the preconditions for
    /// Energy Aware Scheduling. Linux binds it with its own in-tree driver (a module in stock
    /// Fedora), so a guest needs no limina components for it.
    #[arg(long)]
    cpufreq: bool,

    /// How many vCPUs to make "little": slower on paper (`capacity-dmips-mhz`), in their own
    /// perf domain, and backed by a vCPU thread at a macOS QoS class that lands it on an
    /// efficiency core. The last N vCPUs; CPU0 never is. Requires `--cpufreq`. Default 0.
    #[arg(long, default_value_t = 0)]
    little_vcpus: u32,

    /// Attach a TPM 2.0 (the TIS interface over MMIO, `tcg,tpm-tis-mmio`) — forwarded to the
    /// worker. OFF by default. Stock Linux binds it with its in-tree `tpm_tis` driver, so a guest
    /// needs no limina components. Without `--tpm-state` the TPM is new at every boot.
    #[arg(long)]
    tpm: bool,

    /// Keep the TPM's state in FILE across boots (implies `--tpm`) — forwarded to the worker.
    /// Without it, `--tpm` is new at every boot. A managed VM with `tpm = true` keeps its state
    /// in the bundle's `tpm.state`.
    #[arg(long, value_name = "FILE")]
    tpm_state: Option<PathBuf>,

    /// Keep the firmware's UEFI variables in FILE across boots — forwarded to the worker. EFI
    /// boot only. Without it they live in RAM and every boot starts with none, so shim's fallback
    /// recreates the boot entry each time. A managed VM keeps them in the bundle's `efi.vars`.
    #[arg(long, value_name = "FILE", conflicts_with = "kernel")]
    efi_vars: Option<PathBuf>,

    /// How the machine is described to the OS: `acpi` (the default for a firmware boot) or
    /// `device-tree` (what a `--kernel` boot always gets, since an OS finds ACPI only through the
    /// firmware). A resumed guest keeps the machine it was suspended on, whatever this says. A
    /// managed VM takes it from `hardware.machine` (docs/design/firmware-and-acpi.md).
    #[arg(long, value_enum)]
    machine: Option<vmlib::schema::Machine>,

    /// On the ACPI machine, whether the guest runs a console on the serial line: `off` (the
    /// default), `both` (the firmware adds `console=` arguments to a Linux kernel's command line,
    /// keeping the display's console and splash; forwarded as `--extra-bootargs`) or `only` (an
    /// SPCR table makes the serial line the only console; forwarded as `--acpi-spcr`). The
    /// device-tree machine always names the serial port. A managed VM takes it from
    /// `hardware.serial_console`.
    #[arg(long, value_enum, default_value_t)]
    serial_console: vmlib::schema::SerialConsole,

    /// Advertise `VIRTIO_BALLOON_F_REPORTING` (free page reporting) to the guest on every boot.
    /// Without it a managed VM offers it once its guest agent has named a kernel that carries
    /// upstream 0b45f6927a14 (`page_reporting`): an older Linux guest that negotiates page
    /// reporting crashes on suspend-to-idle.
    #[arg(long)]
    balloon_free_page_reporting: bool,

    /// Advertise `VIRTIO_BALLOON_F_DEFLATE_ON_OOM` to the guest — forwarded to the worker.
    /// OFF by default (M6 addendum): the bit makes Linux keep ballooned pages inside
    /// `MemTotal`, so an inflated dynamic VM reads as nearly out of memory and systemd-oomd
    /// starts killing; the PSI policy's deflate is the release path instead. Escape hatch for a
    /// guest whose workload provably needs the in-kernel deflate-at-OOM net.
    #[arg(long)]
    balloon_deflate_on_oom: bool,

    /// Force the software-2D-only GPU (no virglrenderer/venus). Default is the coexist device
    /// (software-2D 2D + Venus 3D). Use for the capture oracle or the local-Terminal GPU-init hang.
    #[arg(long)]
    gpu_software_2d: bool,

    /// Keep the key the renderer signs the guest's pipeline-cache data with in FILE — forwarded
    /// to the worker, which makes it when absent. The same key on every boot keeps the guest's
    /// shader caches warm; without one every boot starts cold. A managed VM keeps its key in the
    /// bundle's `pipeline-cache.key`.
    #[arg(long, value_name = "FILE")]
    gpu_cache_key: Option<PathBuf>,

    /// Keep the host shader cache — what the worker's Mesa compiles for this guest — in DIR,
    /// forwarded to the worker. A managed VM keeps its own under `~/Library/Caches/Limina`;
    /// without this flag a VM shares that directory's `shader-cache/adhoc`.
    #[arg(long, value_name = "DIR")]
    gpu_shader_cache: Option<PathBuf>,

    /// Stage-2 translation granule for the VM (macOS 26+). `4k` (the default) is what lets a
    /// 4 KiB-page guest map its virtio-gpu host-visible blobs at all (spikes/hv-ipa-granule/);
    /// `16k` matches the Apple silicon host page size and is a few percent faster for a guest
    /// whose own pages are that size. Chosen at VM creation, so it applies from the next boot
    /// and cannot change while a VM runs.
    #[arg(long, value_enum, default_value_t = vmlib::schema::IpaGranule::FourK)]
    ipa_granule: vmlib::schema::IpaGranule,

    /// Give the guest EL2, so it can run KVM and VMs of its own (nested virtualization). Needs
    /// an M3 or later Mac; the worker refuses it elsewhere. A resumed guest gets what it was
    /// suspended with instead, whatever this says. A managed VM takes it from
    /// `hardware.nested_virt` (off by default), ignored where the Mac cannot offer it.
    #[arg(long)]
    nested_virt: bool,

    /// Offer the guest limina's Metal-level GPU transport, which only a guest with limina's
    /// vendor GPU drivers uses. A resumed guest gets what it was suspended with instead. A
    /// managed VM takes it from `display.metal_transport` (off by default).
    #[arg(long)]
    gpu_metal: bool,

    /// Offer the guest hardware video encoding, where this Mac has an encoder cleared for it. A
    /// resumed guest goes on with the offer it had or did not have. A managed VM takes it from
    /// `display.video_encode` (off by default).
    #[arg(long)]
    video_encode: bool,

    /// Do NOT mirror the host battery into the guest. By default the worker attaches a
    /// virtio-i2c SBS battery mirroring the host's whenever the host has one (stock guests
    /// pick it up via i2c-virtio + sbs-battery and show charge natively); desktops without
    /// a battery attach nothing either way.
    #[arg(long)]
    no_battery: bool,

    /// Do NOT attach the guest audio device. By default a native virtio-snd card
    /// (device ID 25) driving the host's CoreAudio output is attached; the guest's
    /// stock virtio_snd driver binds it and PipeWire routes to it with no guest-side
    /// components. This turns audio off entirely.
    #[arg(long)]
    no_snd: bool,

    /// Let the guest capture the host microphone via the virtio-snd input stream. Opt-in
    /// and OFF by default for privacy (unlike audio output). No effect with `--no-snd`.
    /// First guest capture triggers the macOS mic permission prompt.
    #[arg(long)]
    mic: bool,

    /// Attach the emulated xHCI USB controller (platform `generic-xhci`). This is the **default**;
    /// a stock guest binds it with its own xhci-plat driver and brings the USB root hub up with no
    /// guest-side components, and it carries the FIDO authenticator gadget. The flag is kept for
    /// explicitness / to override an earlier `--no-usb`.
    #[arg(long, overrides_with = "no_usb")]
    usb: bool,

    /// Do NOT attach the emulated USB controller (and thus no FIDO/fingerprint gadgets). USB is on
    /// by default; this is the opt-out. If both `--usb` and `--no-usb` appear the last one wins.
    #[arg(long, overrides_with = "usb")]
    no_usb: bool,

    /// Present an impersonated match-on-chip fingerprint reader (Touch-ID-backed) to the guest.
    /// This is the **default**; it rides the emulated controller (so it implies USB) and stock
    /// Fedora's libfprint/fprintd bind it with zero guest components — every match is a host Touch
    /// ID prompt. Advertised only on a Mac with a usable Touch ID sensor (else silently absent), and
    /// inert until the guest enables `pam_fprintd`. The flag is kept to override an earlier
    /// `--no-fingerprint`.
    #[arg(long, overrides_with = "no_fingerprint")]
    fingerprint: bool,

    /// Do NOT present the fingerprint reader (leaves the guest's login/sudo surface unchanged). The
    /// reader is on by default; this is the opt-out. If both flags appear the last one wins. The USB
    /// controller still attaches unless `--no-usb` is also given.
    #[arg(long, overrides_with = "fingerprint")]
    no_fingerprint: bool,

    /// Offer the guest a Touch-ID-backed FIDO2/WebAuthn authenticator. This is the **default**, on
    /// both transports (the stock-tier USB gadget and the enhanced-tier uhid device the agent
    /// creates). Advertised only where a Secure Enclave can back it (else silently absent). The
    /// flag is kept to override an earlier `--no-fido`.
    #[arg(long, overrides_with = "no_fido")]
    fido: bool,

    /// Do NOT offer the FIDO authenticator — on **either** transport, so the guest gets no passkey
    /// surface at all. The point of the switch: this VM's passkeys would live in the host keychain,
    /// and a guest that shouldn't reach them shouldn't be handed a door. FIDO is on by default; if
    /// both flags appear the last one wins.
    #[arg(long, overrides_with = "fido")]
    no_fido: bool,

    /// What to do with the guest when the HOST goes to sleep: `s2idle` (default) suspends
    /// the guest first (sleep-button pulse, held until it quiesces) and wakes it on host
    /// wake, so its wall clock and timers come back correct on every tier; `ignore` leaves
    /// it running with a frozen counter across the host sleep. Managed VMs set this via
    /// `vm.toml [power] on_host_sleep`.
    #[arg(long, value_parser = ["s2idle", "ignore"])]
    on_host_sleep: Option<String>,

    /// Attach a NIC with outbound networking and an SSH forward: on vmnet shared (NAT through
    /// macOS), moving to a user-mode NAT (limina-netd) when vmnet cannot serve — it will not
    /// start, or a VPN takes its route — and back when it can. The guest takes its address by
    /// DHCP on either side, and the SSH forward works the same on both.
    #[arg(long, conflicts_with_all = ["net_vmnet", "net_netd"])]
    net: bool,

    /// Attach a NIC on a vmnet interface alone: `shared` (NAT through macOS), `host`
    /// (host-only) or `bridged:<interface>` (e.g. `bridged:en0`, a lease from the LAN). No SSH
    /// forward: `limina address` names the guest's address, and only Apple's own tools reach it
    /// from the host without a Local Network grant.
    #[arg(long, value_name = "MODE", value_parser = parse_vmnet_mode, conflicts_with = "net_netd")]
    net_vmnet: Option<String>,

    /// Attach a NIC on limina-netd alone, the user-mode NAT `--net` falls back on: the worker
    /// spawns netd itself and talks to it over shared memory.
    #[arg(long)]
    net_netd: bool,

    /// Host port for inbound SSH to the guest (`127.0.0.1:<port> → guest:22`). When omitted, the
    /// first free port from 2222 up is auto-allocated, so two or more VMs run in parallel without
    /// colliding — the resolved port is logged at startup. Pass an explicit value to pin it
    /// (errors if that port is busy). Needs --net or --net-netd; must be 1024–65535.
    #[arg(long)]
    ssh_port: Option<u16>,

    /// Guest MAC address for the NIC (aa:bb:cc:dd:ee:ff). Managed VMs pass their persistent
    /// per-VM MAC from vm.toml; when omitted, `--net` derives one from the boot disk's path, so a
    /// VM keeps its vmnet lease from boot to boot.
    #[arg(long, value_parser = parse_mac_arg)]
    net_mac: Option<String>,

    /// Seconds to wait for an orderly guest power-off before force-killing.
    #[arg(long, default_value_t = 20)]
    shutdown_grace_secs: u64,

    /// Path to the limina-vmm worker binary (default: sibling of this executable;
    /// override with $LIMINA_VMM_BIN).
    #[arg(long)]
    vmm_bin: Option<PathBuf>,

    /// Modifier normalization (menu: Input ▸ Modifier Normalization): map the Mac's modifier row
    /// onto the PC row the guest expects — Control stays Control, the Option position becomes
    /// Meta/Super and the Command position becomes Alt, which puts Alt under the thumb. Applied
    /// to the PHYSICAL key, so macOS's own Modifier Keys remapping is read and undone first.
    /// This is the **default**; the flag is kept for explicitness and to override an earlier
    /// --no-normalize-modifiers. The guest still owns the keyboard layout. Only
    /// meaningful with --window.
    #[arg(long, overrides_with = "no_normalize_modifiers")]
    normalize_modifiers: bool,

    /// Leave the modifiers alone: the guest gets whatever macOS reports, host remapping included
    /// (Command stays Meta/Super, Option stays Alt). The opt-out for --normalize-modifiers; if
    /// both appear the last one on the command line wins.
    #[arg(long, overrides_with = "normalize_modifiers")]
    no_normalize_modifiers: bool,

    /// Drive the guest at the host display's device pixels rather than its points, so a Retina
    /// panel renders at its native resolution and the guest picks a 2x scale. This is the
    /// **default**; the flag is kept for explicitness and to override an earlier --no-hidpi.
    #[arg(long, overrides_with = "no_hidpi")]
    hidpi: bool,

    /// Drive the guest point-for-pixel instead, halving a Retina panel's resolution and letting
    /// Core Animation upscale. Softer, but a quarter of the guest framebuffer and fill — the
    /// opt-out for --hidpi; if both appear the last one on the command line wins.
    #[arg(long, overrides_with = "hidpi")]
    no_hidpi: bool,

    /// What fullscreen does with the camera housing ("notch") on a built-in Retina display:
    /// `avoid` (default) keeps the guest below it, leaving that strip black; `extend` gives the
    /// guest the full panel and lets the housing overlap its top edge.
    #[arg(long, value_name = "avoid|extend", default_value_t = crate::vmlib::schema::NotchPolicy::Avoid)]
    notch: crate::vmlib::schema::NotchPolicy,

    /// Seconds the pointer must be pressed against a fullscreen guest's TOP edge before it is let
    /// out (0 disables the grab); the side edges earn their release sooner. In fullscreen the
    /// pointer is held inside the guest, so a flick toward the top edge cannot reveal the macOS
    /// menu bar and a flick sideways cannot land on the next display; a deliberate press still
    /// leaves. Pre-2026-08 point values (50/100/200) are still accepted and migrated. Needs the
    /// Accessibility grant pointer capture uses.
    #[arg(long, value_name = "SECONDS", default_value_t = crate::vmlib::schema::DEFAULT_EDGE_RESISTANCE)]
    edge_resistance: f64,

    /// Disable the soft keyboard grab. By default, while the VM window is focused, system
    /// key combos (Cmd-Tab, Cmd-Space, …) go to the guest — the mouse stays free, clicking
    /// another window (or Ctrl-Opt) returns the keyboard to the host.
    #[arg(long)]
    no_soft_kbd_grab: bool,

    /// Title for the VM window (managed starts pass the VM's name; default "Limina").
    #[arg(long, hide = true)]
    window_title: Option<String>,

    /// Run in the background, detached from this terminal or ssh session, which returns at once.
    /// The VM leads its own session, logs to --log instead of the terminal, and keeps none of the
    /// launching shell's descriptors. Once it answers, one line is printed for scripts:
    /// `limina: detached pid=<supervisor pid> log=<path>`. Stop it with `limina stop <disk>`. A disk
    /// that is already running is refused. Exit status 3: started, but not answering yet after 30 s
    /// (the line is still printed).
    #[arg(long)]
    detach: bool,

    /// Where a --detach run logs (supervisor and worker). Default: beside the boot disk, as
    /// `<disk>.limina.log`; previous runs' logs are kept as `<disk>.limina.1.log` and up.
    #[arg(long, value_name = "FILE", requires = "detach")]
    log: Option<PathBuf>,
}

/// Managed-VM subcommands (docs/design/vm-definitions.md Phase 1): a VM definition
/// is a `.liminavm` bundle in the library; `start` resolves it to the same `Cli`
/// the flat flags produce, so both paths share every semantic downstream.
#[derive(clap::Subcommand, Debug)]
enum Cmd {
    /// Open the VM control center window (also the default when run with no arguments).
    Center,
    /// Create a managed VM in the library, optionally importing an existing disk image.
    Create(CreateArgs),
    /// Start a managed VM by name or .liminavm bundle path.
    Start(StartArgs),
    /// List managed VMs and their status.
    Ls,
    /// Report whether a managed VM can start, and why not (exit 1 if it cannot).
    Check(CheckArgs),
    /// Ask a running VM to shut down (--force kills it instead). Works for managed VMs and flat
    /// `--disk` runs alike.
    Stop(StopArgs),
    /// Power-cycle a running VM: kill its worker and cold-boot a fresh one behind the same
    /// supervisor, window and SSH port, as a hard reset would. Nothing in the guest is asked or
    /// saved. Off by default: the VM refuses until its lifecycle-control lever is on
    /// (LIMINA_LIFECYCLE_CONTROL=1, the Debug menu, or `limina debug <vm> lever lifecycle-control
    /// on`).
    Reset(ResetArgs),
    /// Suspend a running managed VM (M9.2): snapshot the guest and tear it down; the next `start`
    /// resumes it. Falls back to leaving the VM running if the guest can't quiesce (e.g. a
    /// virtiofs share refuses suspend-to-idle).
    Suspend(SuspendArgs),
    /// Delete a stopped managed VM's bundle (disks outside the bundle are never touched).
    Rm(RmArgs),
    /// Change a running VM's log filters, diagnostic traces and harness access levers without
    /// restarting it. Changes last until the VM exits.
    Debug(DebugArgs),
    /// Print a running VM's SSH forward port, or move it to another host port. A move lasts
    /// until the VM exits; the port in its definition is the one the next start uses.
    SshPort(SshPortArgs),
    /// Print the address a running VM's guest holds on its NIC, as its DHCP acknowledgement gave
    /// it: the way to reach a bridged guest, whose address the LAN hands out.
    Address(AddressArgs),
    /// Move a running VM's `--net-auto` NIC to vmnet or limina-netd, as a VPN taking vmnet's
    /// route would. Off by default: the VM refuses until its net-switch lever is on
    /// (LIMINA_NET_SWITCH=1, the Debug menu, or `limina debug <vm> lever net-switch on`).
    NetSwitch(NetSwitchArgs),
    /// Inject keyboard and pointer events into a running VM's virtio-input devices — the real
    /// device path the guest's seat sees, with no window or focus involved. Off by default: the
    /// VM refuses until its input-inject lever is on (LIMINA_INPUT_INJECT=1, the Debug menu, or
    /// `limina debug <vm> lever input-inject on`).
    Input(InputArgs),
    /// Attach to a running VM's serial line (the firmware's and loaders' text, and the guest's
    /// serial console when it has one): its recent output, then everything as it arrives,
    /// across reboots. Ctrl-] detaches. Typing reaches the guest only while the VM's
    /// console-input lever is on (LIMINA_CONSOLE_INPUT=1, the Debug menu, or
    /// `limina debug <vm> lever console-input on`). Every boot is also logged to the VM's
    /// logs/console.log.
    Console(ConsoleArgs),
}

#[derive(clap::Args, Debug)]
struct ConsoleArgs {
    /// VM name, .liminavm bundle path, the boot-disk path of a flat `--disk` run, or a
    /// supervisor pid.
    vm: String,
}

#[derive(clap::Args, Debug)]
#[command(after_help = inject::HELP)]
struct InputArgs {
    /// VM name, .liminavm bundle path, the boot-disk path of a flat `--disk` run, or a
    /// supervisor pid. A headless run needs `--input` to have devices to inject into.
    vm: String,
    /// Leave keys and buttons this command pressed held after it exits. By default whatever
    /// a connection leaves pressed is released when it closes; a later `release` undoes this.
    #[arg(long)]
    keep_held: bool,
    /// One verb and its arguments (see VERBS). Omitted or `-`: verbs are read from stdin, one
    /// per line, over one connection — what a script that holds a key across verbs needs.
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    verb: Vec<String>,
}

#[derive(clap::Args, Debug)]
struct NetSwitchArgs {
    /// VM name, .liminavm bundle path, the boot-disk path of a flat `--disk` run, or a
    /// supervisor pid.
    vm: String,
    /// `vmnet` or `netd`.
    side: runtime_ctl::NetSide,
}

#[derive(clap::Args, Debug)]
struct SshPortArgs {
    /// VM name, .liminavm bundle path, the boot-disk path of a flat `--disk` run, or a
    /// supervisor pid.
    vm: String,
    /// The host port to move the forward to; omitted, the current one is printed.
    port: Option<u16>,
}

#[derive(clap::Args, Debug)]
struct AddressArgs {
    /// VM name, .liminavm bundle path, the boot-disk path of a flat `--disk` run, or a
    /// supervisor pid.
    vm: String,
}

#[derive(clap::Args, Debug)]
struct DebugArgs {
    /// VM name, .liminavm bundle path, the boot-disk path of a flat `--disk` run, or a
    /// supervisor pid.
    vm: String,
    /// What to do; `status` when omitted.
    #[command(subcommand)]
    action: Option<DebugAction>,
}

#[derive(clap::Subcommand, Debug)]
enum DebugAction {
    /// Print both log filters and every lever.
    Status,
    /// Replace the log filter (`RUST_LOG` syntax, e.g. `warn,limina::window=debug`), or go back
    /// to the one the VM started with (`default`). Both processes unless one is named.
    Log {
        filter: String,
        /// Only the supervisor (the app: window, input, policy).
        #[arg(long, conflicts_with = "worker")]
        supervisor: bool,
        /// Only the worker (the VMM: devices, GPU, libkrun).
        #[arg(long)]
        worker: bool,
    },
    /// What holds the supervisor's and the worker's memory, by kind, without suspending either
    /// (vmmap does): the task ledger, the malloc zones, the address space by region kind, the GPU
    /// host's footprint, and — while the `memory-trace` lever is on — the allocation census.
    Memory,
    /// Turn a lever on or off: a diagnostic trace, or harness access (`input-inject`,
    /// `debug-port`). `status` lists them.
    Lever { name: String, state: OnOff },
    /// Record every frame the VM's windows put on glass, each tagged (display, flip number,
    /// IOSurface, size, host clocks), into a directory: `start <dir>`, then `stop`, which prints
    /// the summary. Same output as `LIMINA_WINDOW_CAPTURE_DIR`. `still <png> [slot]` writes the
    /// frame on glass now. See docs/graphics.md §8.
    Capture {
        #[command(subcommand)]
        action: CaptureAction,
    },
}

#[derive(clap::Subcommand, Debug)]
enum CaptureAction {
    /// Start capturing into DIR (created if missing; one that already holds a capture is refused).
    Start {
        dir: PathBuf,
        /// What each frame gets beside its tag and timing. `timing` writes no images: no disk,
        /// and no GPU copy holding the frame on glass (which can delay its shown-ack ~1 ms).
        /// `video` writes one HEVC movie per display and size, each frame at its present time:
        /// lossy, so pixel-exact checks stay on `images`.
        #[arg(long, value_enum, default_value_t = CaptureModeArg::Images)]
        mode: CaptureModeArg,
    },
    /// Stop, wait for the frames already copied to be written, and print the summary.
    Stop,
    /// Write the frame on glass on one display to PNG now — however long ago it went up, and
    /// whether or not a capture is running — and print its tag (one JSON line, the records'
    /// vocabulary). An existing file is replaced.
    Still {
        png: PathBuf,
        /// The guest display (slot); the main window's when omitted.
        slot: Option<usize>,
    },
}

#[derive(clap::ValueEnum, Clone, Copy, Debug)]
enum CaptureModeArg {
    Images,
    Timing,
    Video,
}

impl From<CaptureModeArg> for limina_debug::wire::CaptureMode {
    fn from(m: CaptureModeArg) -> Self {
        match m {
            CaptureModeArg::Images => Self::Images,
            CaptureModeArg::Timing => Self::Timing,
            CaptureModeArg::Video => Self::Video,
        }
    }
}

#[derive(clap::ValueEnum, Clone, Copy, Debug)]
enum OnOff {
    On,
    Off,
}

#[derive(clap::Args, Debug)]
struct CheckArgs {
    /// VM name (library lookup) or path to a .liminavm bundle.
    vm: String,
}

#[derive(clap::Args, Debug)]
struct CreateArgs {
    /// Name of the new VM (the bundle becomes <name>.liminavm in the library).
    name: String,
    /// Existing disk image to import as the VM's boot disk.
    #[arg(long)]
    disk: Option<PathBuf>,
    /// Reference the disk where it is instead of cloning/copying it into the bundle.
    #[arg(long, requires = "disk")]
    in_place: bool,
    /// Create a blank sparse boot disk of this size (e.g. "40G") instead of importing one.
    #[arg(long, conflicts_with = "disk", value_name = "SIZE")]
    blank: Option<String>,
    /// Attach an installer/media ISO (referenced in place, read-only). With --blank and
    /// no bootable disk, the firmware boots the ISO — the OS-install path.
    #[arg(long, value_name = "PATH")]
    cdrom: Option<PathBuf>,
    /// Number of vCPUs.
    #[arg(long, default_value_t = 4)]
    cpus: u8,
    /// Maximum memory (e.g. "4G", "8GiB"; managed VMs are always dynamic with a 1 GiB
    /// floor — the reclaim mode governs how hard the balloon claws idle memory back).
    #[arg(long, default_value = "4G")]
    memory: String,
    /// Pin the inbound-SSH host port (default 0 = auto-allocate from 2222 up).
    #[arg(long, default_value_t = 0)]
    ssh_port: u16,
    /// Create the VM headless (no window when started).
    #[arg(long)]
    no_window: bool,
    /// Create the bundle in this directory instead of the default library.
    #[arg(long)]
    dir: Option<PathBuf>,
}

#[derive(clap::Args, Debug)]
struct StartArgs {
    /// VM name (library lookup) or path to a .liminavm bundle.
    vm: String,
    /// Agree to what the machine reaches on this Mac without being asked. A machine that was not
    /// created on this Mac asks before its first start, and when it reaches something new.
    #[arg(long)]
    approve: bool,
    #[command(flatten)]
    overrides: StartOverrides,
}

/// One-shot overrides for `limina start` — `None`/unset means "use the definition".
/// Deliberately NOT a flattened `Cli`: its `default_value_t` fields can't distinguish
/// "user passed the default" from "user passed nothing".
#[derive(clap::Args, Debug, Default)]
struct StartOverrides {
    /// Open a window even if the definition says headless.
    #[arg(long, overrides_with = "no_window")]
    window: bool,
    /// Run headless even if the definition wants a window.
    #[arg(long, overrides_with = "window")]
    no_window: bool,
    /// Give a headless run its input devices for this run, as `[hardware] input = true` does
    /// (no effect windowed). A suspend taken with them resumes only with them.
    #[arg(long)]
    input: bool,
    /// Override the vCPU count for this run.
    #[arg(long)]
    cpus: Option<u8>,
    /// Override the maximum memory for this run (e.g. "8G"; managed VMs are always dynamic
    /// with a 1 GiB floor — use --reclaim disabled for static-like behavior).
    #[arg(long)]
    memory: Option<String>,
    /// Override the memory reclaim mode for this run (disabled/light/moderate/aggressive).
    #[arg(long, value_enum)]
    reclaim: Option<balloon_policy::ReclaimMode>,
    /// Override the vCPU reclaim mode for this run (disabled/light/moderate/aggressive).
    #[arg(long, value_enum)]
    cpu_reclaim: Option<vcpu_policy::CpuReclaim>,
    /// Override the inbound-SSH host port for this run.
    #[arg(long)]
    ssh_port: Option<u16>,
    /// Override the boot firmware for this run.
    #[arg(long)]
    firmware: Option<PathBuf>,
    /// Override the display resolution mode for this run (host, dynamic, or WIDTHxHEIGHT).
    #[arg(long, value_parser = parse_display_resolution_arg)]
    display_resolution: Option<vmlib::schema::DisplayResolution>,
    /// Path to the limina-vmm worker binary (default: sibling of this executable).
    #[arg(long)]
    vmm_bin: Option<PathBuf>,
    /// Seconds to wait for an orderly guest power-off before force-killing.
    #[arg(long)]
    shutdown_grace_secs: Option<u64>,
    /// Capture the guest serial console to this file (harness/debug).
    #[arg(long)]
    console: Option<PathBuf>,
    /// Bind the control plane at this path (lets a test harness join as a peer).
    #[arg(long)]
    control_socket: Option<PathBuf>,
    /// Throw away a pending suspended session and boot fresh.
    #[arg(long)]
    discard_suspend: bool,
    /// Open on the firmware's console and show the loader's boot menu, for this boot only.
    #[arg(long)]
    boot_menu: bool,
}

#[derive(clap::Args, Debug)]
struct StopArgs {
    /// VM name, .liminavm bundle path, the boot-disk path of a flat `--disk` run, or a
    /// supervisor pid.
    vm: String,
    /// Kill the VM immediately instead of asking it to power off (a second SIGTERM to the
    /// supervisor, which SIGKILLs the worker and tears its gateway down; no suspend snapshot is
    /// written). An ordinary `limina stop` never kills: it asks, and a guest that refuses keeps
    /// running.
    #[arg(long)]
    force: bool,
    /// Seconds to wait for the VM to be gone before reporting that it is still running.
    #[arg(long, value_name = "SECONDS", default_value_t = 60)]
    timeout: u64,
}

#[derive(clap::Args, Debug)]
struct ResetArgs {
    /// VM name, .liminavm bundle path, the boot-disk path of a flat `--disk` run, or a
    /// supervisor pid.
    vm: String,
}

#[derive(clap::Args, Debug)]
struct SuspendArgs {
    /// VM name, .liminavm bundle path, or — for a flat `--disk` run — the boot-disk path
    /// (the snapshot lands beside the disk; the next flat run of it resumes).
    vm: String,
}

#[derive(clap::Args, Debug)]
struct RmArgs {
    /// VM name or .liminavm bundle path.
    vm: String,
    /// Force-stop the VM first if it is running.
    #[arg(long)]
    force: bool,
}

impl Cli {
    /// Effective modifier-normalization policy. **On by default**;
    /// `--no-normalize-modifiers` opts out. The two flags override each other (last-wins, via
    /// clap `overrides_with`), so this OR is exact for every combination and reads both fields
    /// (no dead-code on the opt-out flag).
    fn normalize_modifiers_enabled(&self) -> bool {
        self.normalize_modifiers || !self.no_normalize_modifiers
    }

    /// Effective HiDPI policy. On by default; `--no-hidpi` opts out. Same last-wins
    /// `overrides_with` pairing as the normalization flags, so this OR is exact everywhere.
    fn hidpi_enabled(&self) -> bool {
        self.hidpi || !self.no_hidpi
    }

    /// Effective USB-controller policy. On by default (`--no-usb` opts out); `--usb`/`--no-usb`
    /// override each other last-wins (clap `overrides_with`), so this OR is exact and reads both
    /// fields. The FIDO gadget rides this, and `--fingerprint` implies it.
    fn usb_enabled(&self) -> bool {
        self.usb || !self.no_usb
    }

    /// Effective fingerprint-reader policy. On by default (`--no-fingerprint` opts out); same
    /// last-wins idiom as [`Self::usb_enabled`]. Gated further at runtime on a usable Touch ID
    /// sensor, so a Mac without one silently omits the reader regardless.
    fn fingerprint_enabled(&self) -> bool {
        self.fingerprint || !self.no_fingerprint
    }

    /// Effective FIDO-authenticator policy. On by default (`--no-fido` opts out); same last-wins
    /// idiom as [`Self::usb_enabled`]. Gated further at runtime on a usable Secure Enclave.
    ///
    /// Deliberately NOT implied by `--no-usb`: FIDO has two transports and the uhid one (via
    /// `limina-agent`) needs no controller, so dropping USB must not silently take passkeys with
    /// it. Conversely this flag covers *both*, because a half-disabled credential surface is not
    /// a disabled one.
    fn fido_enabled(&self) -> bool {
        self.fido || !self.no_fido
    }
}

/// Raise RLIMIT_NOFILE's soft limit toward the hard cap. A Dock/Finder-launched process
/// inherits launchd's 256-fd soft default, and the venus render server spends one fd per
/// guest shm blob — a GNOME login's context burst exhausts 256, every subsequent blob or
/// context create fails EMFILE, guest venus init dies and gnome-shell aborts at login
/// (observed with the worker idling just 6 fds from the ceiling). Terminal launches
/// inherit a high shell limit, which is why dev runs never hit it. Called first thing in
/// main so every child (center → `limina start` → limina-vmm → limina-netd) inherits the
/// raised limit; the worker also raises its own. macOS rejects an unbounded setrlimit
/// (rlim_max reads RLIM_INFINITY but the kernel caps at kern.maxfilesperproc), so clamp
/// to OPEN_MAX (10240), which is always accepted and plenty for any session.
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

fn main() -> Result<()> {
    raise_fd_limit();

    // Panics go to a file BEFORE anything else installs a hook: a Dock-launched app has no
    // stderr, so without this the message our loud assertions exist to print is simply lost
    // (see `limina_paniclog`). `supervisor::install_panic_kill_hook` chains on top of this later.
    limina_paniclog::install(env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));

    let mut cli = Cli::parse();

    // The control center and a VM's supervisor log at the build's default (info, or warn in a
    // release build); a command that answers and exits stays at warn. RUST_LOG overrides both,
    // and a running VM can change it (`limina debug`, the Debug menu). User-facing output (e.g.
    // the SSH-forward hint below) is printed directly, not via the logger, so it survives any
    // level.
    let long_lived = matches!(cli.cmd, None | Some(Cmd::Center) | Some(Cmd::Start(_)));
    limina_debug::logger::init_with(
        if long_lived {
            limina_debug::logger::DEFAULT_SPEC
        } else {
            limina_debug::logger::QUIET_SPEC
        },
        |_| {},
    );
    match cli.cmd.take() {
        Some(Cmd::Center) => center::run(),
        Some(Cmd::Create(args)) => cmd_create(args),
        Some(Cmd::Start(args)) => cmd_start(args),
        Some(Cmd::Ls) => cmd_ls(),
        Some(Cmd::Check(a)) => cmd_check(a),
        Some(Cmd::Stop(args)) => cmd_stop(args),
        Some(Cmd::Reset(args)) => cmd_reset(args),
        Some(Cmd::Suspend(args)) => cmd_suspend(args),
        Some(Cmd::Rm(args)) => cmd_rm(args),
        Some(Cmd::Debug(args)) => cmd_debug(args),
        Some(Cmd::SshPort(args)) => cmd_ssh_port(args),
        Some(Cmd::Address(args)) => cmd_address(args),
        Some(Cmd::Console(args)) => cmd_console(args),
        Some(Cmd::NetSwitch(args)) => {
            let pid = debug_target_pid(&args.vm)?;
            runtime_ctl::request(pid, runtime_ctl::Request::NetSwitch(args.side))?;
            println!(
                "{}: moving the NIC; the VM log says when it is done",
                args.vm
            );
            Ok(())
        }
        Some(Cmd::Input(args)) if inject::is_keys(&args.verb) => {
            // The client's own answer: no VM to find, no lever to ask.
            for l in inject::key_list() {
                answer(format_args!("{l}"))?;
            }
            Ok(())
        }
        Some(Cmd::Input(args)) => {
            inject::client(debug_target_pid(&args.vm)?, args.keep_held, &args.verb)
        }
        // Bare `limina` — a double-clicked limina.app or a plain terminal launch —
        // opens the control center. Any flag at all means the flat ephemeral-VM CLI.
        None if std::env::args_os().len() == 1 => center::run(),
        None if cli.detach => {
            let disk = cli.disk.first().map(|s| parse_disk(s)).transpose()?;
            let log = match &cli.log {
                Some(l) => l.clone(),
                None => lifecycle::default_log(disk.as_ref().map(|d| d.path.as_path()))?,
            };
            lifecycle::launch(&log, disk.as_ref().map(|d| d.path.as_path()))
        }
        None => run_vm(cli),
    }
}

fn cmd_create(args: CreateArgs) -> Result<()> {
    let memory = vmlib::schema::Memory::parse(&args.memory).context("--memory")?;
    let dest = args.dir.unwrap_or_else(vmlib::bundle::library_dir);
    vmlib::bundle::ensure_volume_mounted(&dest)?;
    std::fs::create_dir_all(&dest)
        .with_context(|| format!("creating the VM library {}", dest.display()))?;
    let opts = vmlib::import::CreateOpts {
        name: args.name,
        disk: args.disk,
        import_mode: if args.in_place {
            vmlib::import::ImportMode::ReferenceInPlace
        } else {
            vmlib::import::ImportMode::CloneIntoBundle
        },
        blank_size: args
            .blank
            .as_deref()
            .map(parse_disk_size)
            .transpose()
            .context("--blank")?,
        cdrom: args.cdrom,
        cpus: args.cpus,
        memory,
        ssh_port: args.ssh_port,
        window: !args.no_window,
    };
    let bundle = vmlib::import::create(&opts, &dest)?;
    println!("created {}", bundle.path.display());
    Ok(())
}

/// The definition as this run will actually use it. Pre-flight has to see the overridden
/// values or it would block a start that `--firmware` or `--cpus` was about to make valid —
/// a check that cannot prove a failure must not produce one.
fn cfg_with_overrides(
    cfg: &vmlib::schema::VmConfig,
    ov: &StartOverrides,
) -> vmlib::schema::VmConfig {
    let mut cfg = cfg.clone();
    if let Some(m) = ov.cpu_reclaim {
        cfg.hardware.cpu_reclaim = m;
    }
    if let Some(c) = ov.cpus {
        cfg.hardware.cpus = c;
    }
    if let Some(m) = &ov.memory {
        cfg.hardware.memory = vmlib::schema::Memory(m.clone());
    }
    if let Some(fw) = &ov.firmware {
        cfg.boot.firmware = Some(fw.clone());
    }
    if let Some(port) = ov.ssh_port
        && cfg.network().is_some()
    {
        cfg.networks[0].ssh_port = port;
    }
    if ov.window {
        cfg.display.window = true;
    }
    if ov.no_window {
        cfg.display.window = false;
    }
    if ov.input {
        cfg.hardware.input = true;
    }
    if let Some(m) = ov.reclaim {
        cfg.hardware.reclaim = m;
    }
    if let Some(r) = ov.display_resolution {
        cfg.display.resolution = r;
    }
    cfg
}

fn cmd_start(args: StartArgs) -> Result<()> {
    let bundle = vmlib::bundle::resolve(&args.vm)?;
    let mut cfg = bundle.load()?;
    // Before the run lock (see `docs/design/vm-start-preflight.md` §3.4): everything the
    // supervisor validates today happens inside run_vm, with the lock already held and the
    // message going only to whatever captured our stdout.
    ensure_startable(&bundle, &cfg, &args.overrides, false)?;
    settle_approval(&bundle, &cfg, args.approve)?;
    // Exclusive run lock + pidfile: taken before the VM comes up so a double-start
    // fails fast, leaked deliberately because every supervisor exit path is
    // process::exit — the kernel releases the flock with the process.
    let lock = vmlib::runtime::acquire(&bundle)?;
    // From here Settings cannot save. A save that got in before is what this run is of.
    let now = bundle.load()?;
    if toml::to_string(&now)? != toml::to_string(&cfg)? {
        ensure_startable(&bundle, &now, &args.overrides, true)?;
        cfg = now;
    }
    // Of the definition this run is of, which can be newer than the one asked about.
    vmlib::approval::ensure_agreed(&bundle, &cfg)?;
    let cli = cli_from_definition(&cfg, &bundle, &args.overrides)?;
    place_boot_entry(&bundle, &cfg, args.overrides.discard_suspend);
    supervisor::set_held(&cfg_with_overrides(&cfg, &args.overrides));
    vmlib::runtime::write_pidfile(&bundle)?;
    runtime_ctl::keep_history(bundle.usage_history());
    std::mem::forget(lock);
    run_vm(cli)
}

/// Put the boot entry that carries out the VM's start order where it belongs in its `efi.vars`
/// (`vmlib::boot_entry`), with the run lock held and before any worker maps the file. A start
/// that resumes a session leaves the store alone: the session brings its own back; `cold` says
/// the session there is will be thrown away, so this is a start from off after all. A store that
/// cannot be written does not stop the start; the VM then starts as its firmware finds it.
fn place_boot_entry(bundle: &vmlib::bundle::VmBundle, cfg: &vmlib::schema::VmConfig, cold: bool) {
    use vmlib::{boot_entry, start_order};
    if !cold && vmlib::resume::session(&bundle.snapshot_bin()).is_some() {
        return;
    }
    let usual = start_order::usual(cfg.disks.len(), cfg.cdroms.len());
    let place = boot_entry::place(&start_order::of(cfg), &usual);
    match boot_entry::write(&bundle.efi_vars(), place) {
        Ok(true) => log::info!("start order: the boot entry is now {place:?} in efi.vars"),
        Ok(false) => {}
        Err(e) => log::warn!("start order: the boot entry could not be placed: {e:#}"),
    }
}

/// Ask in the terminal what the machine has to ask before it starts, unless `approve` answers.
fn settle_approval(
    bundle: &vmlib::bundle::VmBundle,
    cfg: &vmlib::schema::VmConfig,
    approve: bool,
) -> Result<()> {
    use std::io::{BufRead, IsTerminal, Write};
    let Some(question) = vmlib::approval::question(bundle, cfg) else {
        return Ok(());
    };
    if !approve {
        if !(std::io::stdin().is_terminal() && std::io::stderr().is_terminal()) {
            return Err(vmlib::approval::Unasked(question).into());
        }
        eprint!("{}\n{} [y/N] ", question.listed(), question.title());
        std::io::stderr().flush()?;
        let mut answer = String::new();
        std::io::stdin().lock().read_line(&mut answer)?;
        anyhow::ensure!(
            matches!(answer.trim().to_lowercase().as_str(), "y" | "yes"),
            "{} was not started",
            question.name
        );
    }
    vmlib::approval::agree(&question)
}

/// `ours`: the run lock is held, by us.
fn ensure_startable(
    bundle: &vmlib::bundle::VmBundle,
    cfg: &vmlib::schema::VmConfig,
    overrides: &StartOverrides,
    ours: bool,
) -> Result<()> {
    let mut report = vmlib::preflight::check(
        bundle,
        &cfg_with_overrides(cfg, overrides),
        vmlib::preflight::Depth::Full,
    );
    if ours {
        report
            .findings
            .retain(|f| f.code != vmlib::preflight::Code::AlreadyRunning);
    }
    if overrides.discard_suspend {
        // The session this refuses to resume is about to be thrown away.
        report.findings.retain(|f| !f.code.is_about_the_session());
    }
    report
        .ensure_startable()
        .with_context(|| format!("{} cannot start", bundle.shown_name()))
}

/// Print a line of a command's answer. A reader that closes the pipe early has what it wanted, so
/// the rest is dropped and the command ends as it would have; `println!` panics there, because
/// Rust ignores `SIGPIPE`. Only for commands that print and exit.
fn answer(line: std::fmt::Arguments) -> Result<()> {
    use std::io::Write;
    match writeln!(std::io::stdout(), "{line}") {
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        written => written.context("writing to standard output"),
    }
}

/// The same report the play button and `limina start` consult, printed. Useful on its own for
/// a VM copied between Macs, and it gives tests a surface that is not `start`'s stderr.
fn cmd_check(args: CheckArgs) -> Result<()> {
    let bundle = vmlib::bundle::resolve(&args.vm)?;
    let cfg = bundle.load()?;
    let report = vmlib::preflight::check(&bundle, &cfg, vmlib::preflight::Depth::Full);
    for f in &report.findings {
        let tag = match f.severity {
            vmlib::preflight::Severity::Blocker => "BLOCKER",
            vmlib::preflight::Severity::Warning => "warning",
        };
        // The code is the stable name for a finding (prose is free to improve) and the
        // subject is the exact thing at fault — both worth quoting in a bug report.
        answer(format_args!("{tag} {:?}  {}", f.code, f.subject))?;
        answer(format_args!("    {f}"))?;
    }
    if report.is_startable() {
        answer(format_args!("{} can start.", bundle.shown_name()))?;
        return Ok(());
    }
    anyhow::bail!("{} cannot start", bundle.shown_name());
}

fn cmd_ls() -> Result<()> {
    let all = vmlib::bundle::list()?;
    if all.is_empty() {
        answer(format_args!(
            "no VMs in {} (create one with `limina create`)",
            vmlib::bundle::library_dir().display()
        ))?;
        return Ok(());
    }
    answer(format_args!(
        "{:<24} {:<24} {:>4}  {:<12} {:<6}",
        "NAME", "STATUS", "CPUS", "MEMORY", "SSH"
    ))?;
    for bundle in all {
        let state = vmlib::runtime::state(&bundle);
        // One at rest that cannot start says so here rather than looking merely idle; `limina check
        // <vm>` prints the reason.
        let blocked = !state.is_up()
            && bundle.load().is_ok_and(|cfg| {
                !vmlib::preflight::check(&bundle, &cfg, vmlib::preflight::Depth::Cheap)
                    .is_startable()
            });
        let status = format!("{state}{}", if blocked { " (blocked)" } else { "" });
        match bundle.load() {
            Ok(cfg) => {
                let mem = cfg.hardware.memory.0.clone();
                let ssh = match cfg.network() {
                    Some(n) if n.mode == vmlib::schema::NetMode::Bridged => "bridged".to_string(),
                    Some(n) if n.ssh_port != 0 => n.ssh_port.to_string(),
                    Some(_) => "auto".to_string(),
                    None => "-".to_string(),
                };
                answer(format_args!(
                    "{:<24} {:<24} {:>4}  {:<12} {:<6}",
                    bundle.display_name(&cfg),
                    status,
                    cfg.hardware.cpus,
                    mem,
                    ssh
                ))?;
            }
            Err(e) => {
                answer(format_args!("{:<24} broken: {e:#}", bundle.shown_name()))?;
            }
        }
    }
    Ok(())
}

fn cmd_stop(args: StopArgs) -> Result<()> {
    let timeout = Duration::from_secs(args.timeout);
    let bundle = match vmlib::bundle::resolve(&args.vm) {
        Ok(b) => b,
        // A flat run: no bundle, so no run lock to watch — the supervisor's own exit is the
        // answer.
        Err(bundle_err) => {
            let pid = flat_stop_target(&args.vm).map_err(|e| e.context(bundle_err))?;
            lifecycle::stop_pid(pid, &args.vm, args.force, timeout)?;
            let disk = Path::new(&args.vm);
            if disk.is_file() {
                wait_for_flat_disk(disk);
            }
            println!("{} stopped", args.vm);
            return Ok(());
        }
    };
    let state = vmlib::runtime::state(&bundle);
    let Some(pid) = state.pid() else {
        println!("{} is not running ({state})", bundle.shown_name());
        return Ok(());
    };
    vmlib::runtime::signal_stop(pid, args.force)?;
    // The default 60s covers a slow guest shutdown (a seated desktop's own teardown is ~30s). A
    // stop never kills the guest on its own, so overrunning this means the guest is still
    // running, not that anything is broken — say what ends it.
    if vmlib::runtime::wait_stopped(&bundle, timeout) {
        println!("{} stopped", bundle.shown_name());
        Ok(())
    } else if args.force {
        anyhow::bail!(
            "{} did not stop within {timeout:?} (supervisor pid {pid})",
            bundle.shown_name()
        )
    } else {
        anyhow::bail!(
            "{} is still running after {timeout:?}: the guest has not powered off (supervisor \
             pid {pid}). A stop never kills a VM on its own — `limina stop --force {}` ends it.",
            bundle.shown_name(),
            bundle.shown_name()
        )
    }
}

/// Wait for the worker of a run that has ended to let go of its boot disk, so that the next run of
/// it can start.
fn wait_for_flat_disk(disk: &Path) {
    vmlib::runtime::wait_for_disks(
        &disk.display().to_string(),
        &[disk.to_path_buf()],
        vmlib::runtime::DISK_RELEASE_GRACE,
    );
}

/// The supervisor `limina stop` signals for a VM that is not a managed one: a flat run's boot
/// disk, or a pid — which must be a `limina` process, so a typo cannot SIGTERM anything else.
fn flat_stop_target(vm: &str) -> Result<i32> {
    let disk = Path::new(vm);
    if disk.is_file() {
        return flat_supervisor_pid(disk, "stop them individually by supervisor pid");
    }
    let pid: i32 = vm
        .parse()
        .ok()
        .with_context(|| format!("{vm} is not a VM name, a boot disk or a pid"))?;
    anyhow::ensure!(
        lifecycle::is_supervisor(pid),
        "pid {pid} is not a running limina supervisor"
    );
    Ok(pid)
}

/// `limina reset`: power-cycle the VM through its supervisor's runtime socket.
fn cmd_reset(args: ResetArgs) -> Result<()> {
    let pid = debug_target_pid(&args.vm)?;
    let worker = runtime_ctl::request_reset(pid)?;
    println!("{} reset (worker pid {worker})", args.vm);
    Ok(())
}

fn cmd_suspend(args: SuspendArgs) -> Result<()> {
    // Task #20: `limina suspend` also reaches FLAT runs — pass the boot disk path instead of
    // a bundle name. Bundles keep priority (the existing contract); the disk-file fallback
    // only engages when no bundle resolves and the argument names an existing file.
    let bundle = match vmlib::bundle::resolve(&args.vm) {
        Ok(b) => b,
        Err(bundle_err) => {
            let disk = Path::new(&args.vm);
            if disk.is_file() {
                return cmd_suspend_flat(disk);
            }
            return Err(bundle_err);
        }
    };
    use vmlib::runtime::MachineState;
    let pid = match vmlib::runtime::state(&bundle) {
        MachineState::Stopped => {
            println!("{} is not running", bundle.shown_name());
            return Ok(());
        }
        MachineState::Suspended | MachineState::Parked { .. } => {
            println!("{} is already suspended", bundle.shown_name());
            return Ok(());
        }
        MachineState::Stopping { .. } => {
            anyhow::bail!("{} is shutting down", bundle.shown_name())
        }
        MachineState::Running { pid } | MachineState::Paused { pid } => pid,
    };
    vmlib::runtime::suspend_and_wait(&bundle, pid)?;
    println!("{} suspended", bundle.shown_name());
    Ok(())
}

/// Task #20: suspend a running FLAT `--disk` run by its boot-disk path. The supervisor is
/// found by scanning for a `limina` process whose argv names this disk (flat runs have no
/// bundle/state registry — the disk IS the identity); success = the default-armed snapshot
/// (`<disk>.limina-suspend.bin`) exists, and the supervisor has exited or parked on it. The next flat run of the same
/// disk auto-resumes it.
fn cmd_suspend_flat(disk: &Path) -> Result<()> {
    // Deliberately NOT canonicalized: the running supervisor's argv and the default-armed
    // snapshot both use the path exactly as the run was invoked (`/var/...` vs
    // `/private/var/...` are different strings), so matching keys on the same spelling.
    let snap = PathBuf::from(format!("{}.limina-suspend.bin", disk.display()));

    let pid = flat_supervisor_pid(disk, "suspend them individually with kill -TSTP")?;

    vmlib::runtime::signal_suspend(pid)?;
    // Waited for as on the managed path. The SNAPSHOT is the success signal, published atomically
    // (stream-to-.tmp + rename); then the supervisor settles, as it does for a managed VM
    // ([`vmlib::runtime::suspend_and_wait`]).
    use vmlib::runtime::{SETTLE_GRACE, SuspendVerdict, SuspendWait, is_parked, suspend_verdict};
    let mut wait = SuspendWait::new();
    let mut landed_at = None;
    loop {
        let expired = wait.expired(pid);
        // The supervisor first: the snapshot is there before it goes.
        let running = !lifecycle::exited(pid);
        let landed = snap.exists();
        let settled = landed && {
            let since = *landed_at.get_or_insert_with(std::time::Instant::now);
            !running || since.elapsed() >= SETTLE_GRACE || is_parked(pid)
        };
        match suspend_verdict(landed, running, settled, expired) {
            SuspendVerdict::Suspended => {
                if !running {
                    wait_for_flat_disk(disk);
                }
                println!(
                    "suspended; snapshot at {} — the next run of this disk resumes it",
                    snap.display()
                );
                return Ok(());
            }
            SuspendVerdict::StoppedWithout => anyhow::bail!(
                "the VM stopped without leaving a snapshot at {} (it may have powered off, or \
                 was started with an explicit --snapshot-file elsewhere)",
                snap.display()
            ),
            SuspendVerdict::NotSuspended => anyhow::bail!(
                "the VM did not suspend — the guest could not quiesce (a virtiofs \
                 share or a guest ignoring the suspend button); it is still running"
            ),
            SuspendVerdict::Wait => std::thread::sleep(Duration::from_millis(200)),
        }
    }
}

/// The supervisor of the running flat `--disk` run whose boot disk is `disk`.
///
/// `several` says what to do instead when more than one matches.
fn flat_supervisor_pid(disk: &Path, several: &str) -> Result<i32> {
    // Every supervisor answering on its runtime socket whose run reports exactly this boot disk
    // (`lifecycle::supervisors_on`). A parked one is kept as a candidate: it has no worker and
    // nothing left to suspend, and can share the disk path with a fresh run of the same disk.
    let supervisors = lifecycle::supervisors_on(disk);
    pick_flat_supervisor(&supervisors).map_err(|e| match e {
        FlatPick::None => anyhow::anyhow!(
            "no running limina supervisor found for {} (is the VM running from this disk?)",
            disk.display()
        ),
        FlatPick::AllParked(pids) => anyhow::anyhow!(
            "the VM on {} is already suspended (supervisor pids {pids:?} parked on its snapshot)",
            disk.display()
        ),
        FlatPick::Several(pids) => anyhow::anyhow!(
            "multiple limina supervisors match {} (pids {pids:?}); {several}",
            disk.display()
        ),
    })
}

/// Why no single supervisor was picked.
#[derive(Debug, PartialEq, Eq)]
enum FlatPick {
    None,
    AllParked(Vec<i32>),
    Several(Vec<i32>),
}

/// The one live supervisor among `(pid, parked)` candidates. Parked ones are skipped: their guest
/// is already suspended, and the parked window would otherwise make a later run of the same disk
/// ambiguous.
fn pick_flat_supervisor(candidates: &[(i32, bool)]) -> Result<i32, FlatPick> {
    let live: Vec<i32> = candidates
        .iter()
        .filter(|(_, parked)| !parked)
        .map(|(pid, _)| *pid)
        .collect();
    match (live.as_slice(), candidates) {
        ([pid], _) => Ok(*pid),
        ([], []) => Err(FlatPick::None),
        ([], parked) => Err(FlatPick::AllParked(parked.iter().map(|c| c.0).collect())),
        (many, _) => Err(FlatPick::Several(many.to_vec())),
    }
}

/// `limina debug`: find the VM's supervisor and talk to its debug socket.
fn cmd_debug(args: DebugArgs) -> Result<()> {
    let pid = debug_target_pid(&args.vm)?;
    let request = match args.action.unwrap_or(DebugAction::Status) {
        DebugAction::Status => limina_debug::wire::Request::Status,
        DebugAction::Memory => limina_debug::wire::Request::Memory,
        DebugAction::Log {
            filter,
            supervisor,
            worker,
        } => limina_debug::wire::Request::Log {
            scope: match (supervisor, worker) {
                (true, _) => limina_debug::wire::Scope::Supervisor,
                (_, true) => limina_debug::wire::Scope::Worker,
                _ => limina_debug::wire::Scope::All,
            },
            spec: filter,
        },
        DebugAction::Lever { name, state } => limina_debug::wire::Request::Lever {
            name,
            on: matches!(state, OnOff::On),
        },
        DebugAction::Capture {
            action: CaptureAction::Start { dir, mode },
        } => {
            // Absolute here: the supervisor's working directory is not the caller's.
            let dir = std::path::absolute(&dir)
                .with_context(|| format!("resolving {}", dir.display()))?;
            limina_debug::wire::Request::Capture(limina_debug::wire::Capture::Start {
                dir: dir.to_string_lossy().into_owned(),
                mode: mode.into(),
            })
        }
        DebugAction::Capture {
            action: CaptureAction::Stop,
        } => limina_debug::wire::Request::Capture(limina_debug::wire::Capture::Stop),
        DebugAction::Capture {
            action: CaptureAction::Still { png, slot },
        } => {
            // Absolute here, as for `start`: the supervisor's working directory is not the
            // caller's.
            let png = std::path::absolute(&png)
                .with_context(|| format!("resolving {}", png.display()))?;
            limina_debug::wire::Request::Capture(limina_debug::wire::Capture::Still {
                slot,
                path: png.to_string_lossy().into_owned(),
            })
        }
    };
    debug_ctl::client(pid, &[request])
}

/// `limina ssh-port`: ask the VM's supervisor where its SSH forward is, or move it.
fn cmd_ssh_port(args: SshPortArgs) -> Result<()> {
    let pid = debug_target_pid(&args.vm)?;
    let req = match args.port {
        Some(p) => runtime_ctl::Request::SshPort(p),
        None => runtime_ctl::Request::Info,
    };
    match runtime_ctl::request(pid, req)?.ssh_port {
        Some(p) => answer(format_args!("{p}")),
        None => anyhow::bail!("{} has no SSH forward (no NAT network)", args.vm),
    }
}

/// Ctrl-]: what `limina console` takes as "detach" rather than a byte for the guest, as telnet
/// and virsh do.
const CONSOLE_DETACH: u8 = 0x1d;

/// `limina console`: the VM's serial line on this terminal, raw, until Ctrl-] or the VM exits.
fn cmd_console(args: ConsoleArgs) -> Result<()> {
    use std::io::{Read, Write};
    let pid = debug_target_pid(&args.vm)?;
    let stream = runtime_ctl::console(pid)?;
    eprintln!(
        "limina: attached to {}'s serial line; Ctrl-] detaches\r",
        args.vm
    );
    let _raw = RawTerminal::enter();
    let mut from_vm = stream.try_clone()?;
    let output = std::thread::spawn(move || {
        let mut out = std::io::stdout();
        let mut buf = [0u8; 4096];
        while let Ok(n) = from_vm.read(&mut buf) {
            if n == 0 || out.write_all(&buf[..n]).and_then(|()| out.flush()).is_err() {
                break;
            }
        }
        // The VM is gone (powered off, or its supervisor quit): so is the console.
        drop(RawTerminal::restore_saved());
        eprintln!("\r\nlimina: the VM's serial line closed");
        std::process::exit(0);
    });
    let mut to_vm = stream;
    let mut stdin = std::io::stdin();
    let mut buf = [0u8; 1024];
    loop {
        let n = stdin.read(&mut buf)?;
        if n == 0 {
            // Input ended (a script, `< /dev/null`): the output still runs, as ssh's does,
            // until the VM's line closes.
            let _ = output.join();
            return Ok(());
        }
        let typed = &buf[..n];
        let end = typed.iter().position(|&b| b == CONSOLE_DETACH);
        to_vm.write_all(&typed[..end.unwrap_or(n)])?;
        if end.is_some() {
            break;
        }
    }
    drop(_raw);
    eprintln!("\r\nlimina: detached");
    Ok(())
}

/// The terminal in raw mode for as long as this lives, so every key reaches the guest as typed
/// (Ctrl-C included); a terminal that is not a tty is left alone.
struct RawTerminal(Option<libc::termios>);

static SAVED_TERMIOS: std::sync::Mutex<Option<libc::termios>> = std::sync::Mutex::new(None);

impl RawTerminal {
    fn enter() -> RawTerminal {
        // SAFETY: tcgetattr/tcsetattr on stdin with a termios we own; failures leave it as is.
        unsafe {
            let mut t: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(libc::STDIN_FILENO, &mut t) != 0 {
                return RawTerminal(None);
            }
            *SAVED_TERMIOS.lock().unwrap_or_else(|p| p.into_inner()) = Some(t);
            let saved = t;
            libc::cfmakeraw(&mut t);
            libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &t);
            RawTerminal(Some(saved))
        }
    }

    /// The saved settings, for the reader thread's exit, which never runs `Drop`.
    fn restore_saved() -> RawTerminal {
        RawTerminal(
            SAVED_TERMIOS
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .take(),
        )
    }
}

impl Drop for RawTerminal {
    fn drop(&mut self) {
        if let Some(t) = self.0.take() {
            // SAFETY: restoring the settings tcgetattr gave us.
            unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &t) };
        }
    }
}

/// `limina address`: ask the VM's supervisor which address its guest holds.
fn cmd_address(args: AddressArgs) -> Result<()> {
    let pid = debug_target_pid(&args.vm)?;
    match runtime_ctl::request(pid, runtime_ctl::Request::Info)?.address {
        runtime_ctl::GuestAddress::At(ip) => answer(format_args!("{ip}")),
        runtime_ctl::GuestAddress::None => {
            anyhow::bail!(
                "{} has no address yet (no NIC, or no DHCP lease yet)",
                args.vm
            )
        }
        runtime_ctl::GuestAddress::Failed(why) => {
            anyhow::bail!("{}'s network did not start: {why}", args.vm)
        }
    }
}

/// The supervisor pid `limina debug` means: a managed VM first (the existing contract for every
/// verb), then a flat run's boot disk, then a bare pid.
fn debug_target_pid(vm: &str) -> Result<u32> {
    let bundle_err = match vmlib::bundle::resolve(vm) {
        Ok(bundle) => {
            let state = vmlib::runtime::state(&bundle);
            return match state.pid() {
                Some(pid) => Ok(pid as u32),
                None => anyhow::bail!("{} is not running ({state})", bundle.shown_name()),
            };
        }
        Err(e) => e,
    };
    let disk = Path::new(vm);
    if disk.is_file() {
        return Ok(flat_supervisor_pid(disk, "name one by its supervisor pid instead")? as u32);
    }
    if let Ok(pid) = vm.parse::<u32>() {
        return Ok(pid);
    }
    Err(bundle_err)
}

fn cmd_rm(args: RmArgs) -> Result<()> {
    let bundle = vmlib::bundle::resolve(&args.vm)?;
    if let Some(pid) = vmlib::runtime::state(&bundle).pid() {
        anyhow::ensure!(
            args.force,
            "{} is running; stop it first or pass --force",
            bundle.shown_name()
        );
        vmlib::runtime::signal_stop(pid, true)?;
        anyhow::ensure!(
            vmlib::runtime::wait_stopped(&bundle, Duration::from_secs(30)),
            "{} did not stop; not deleting",
            bundle.shown_name()
        );
    }
    vmlib::import::remove(&bundle)?;
    println!("deleted {}", bundle.path.display());
    Ok(())
}

/// Resolve a VM definition to the `Cli` the flat flags would have produced — the
/// definition layer is pure policy over the existing invocation shape, so disks,
/// firmware resolution, the gateway, the control plane and the reboot relaunch all
/// behave identically for managed and ephemeral VMs. Overrides win over the
/// definition; everything else takes the flat CLI's defaults.
fn cli_from_definition(
    cfg: &vmlib::schema::VmConfig,
    bundle: &vmlib::bundle::VmBundle,
    ov: &StartOverrides,
) -> Result<Cli> {
    use vmlib::schema::{GpuMode, Memory, NetMode, memory_to_cli};

    if let Some(s) = &ov.memory {
        Memory::parse(s).context("--memory")?;
    }
    // The options are applied here and nowhere below, so that what runs is what the checks looked at
    // and what a suspend records. `firmware` and `ssh_port` are read again: a firmware named here is
    // not relative to the bundle, and a port has to be refused where there is no forward.
    let cfg = &cfg_with_overrides(cfg, ov);
    let (ram_mib, memory) = memory_to_cli(&cfg.hardware.memory)?;

    let mut disk = Vec::new();
    for d in &cfg.disks {
        let p = bundle.resolve_path(&d.path);
        let s = path_arg(&p)?;
        let qcow2 = d.format == Some(vmlib::schema::DiskFormat::Qcow2);
        disk.push(format!(
            "{s}{}{}",
            if qcow2 { ":qcow2" } else { "" },
            if d.ro { ":ro" } else { "" }
        ));
    }
    let cdrom: Vec<PathBuf> = cfg
        .cdroms
        .iter()
        .map(|c| bundle.resolve_path(&c.path))
        .collect();
    let mut share = Vec::new();
    for s in &cfg.shares {
        let p = path_arg(&s.path)?;
        let ro = if s.ro { ":ro" } else { "" };
        share.push(match &s.name {
            Some(n) => format!("{n}={p}{ro}"),
            None => format!("{p}{ro}"),
        });
    }

    let nic = cfg.network();
    let net = nic.is_some_and(|n| n.mode == NetMode::Nat);
    let bridged = match nic {
        Some(n) if n.mode == NetMode::Bridged => Some(
            n.uplink
                .clone()
                .context("a bridged [[network]] needs the host interface it joins (uplink)")?,
        ),
        _ => None,
    };
    let ssh_port = ov.ssh_port.or_else(|| {
        nic.filter(|n| n.mode == NetMode::Nat)
            .and_then(|n| (n.ssh_port != 0).then_some(n.ssh_port))
    });
    anyhow::ensure!(
        net || ssh_port.is_none(),
        "--ssh-port needs a NAT [[network]] in the definition (a bridged one has no SSH forward)"
    );

    // M9.2 managed-VM suspend wiring. Always arm suspend by giving the worker a snapshot path (the
    // bundle's run/snapshot.bin) and the state.toml to persist into, so `limina suspend` works on
    // any running managed VM. Resume needs no wiring here: a snapshot present at that path is
    // detected — and consumed, single-use — at worker spawn (supervisor::take_pending_resume), so
    // a suspended VM resumes and a reboot relaunch cold-boots, by construction.
    let snapshot_bin = bundle.snapshot_bin();
    let state_toml = bundle.state_toml();

    let window = cfg.display.window;
    let firmware = ov
        .firmware
        .clone()
        .or_else(|| cfg.boot.firmware.as_ref().map(|f| bundle.resolve_path(f)));

    Ok(Cli {
        cmd: None,
        firmware,
        boot_logo: cfg.boot.logo.as_ref().map(|f| bundle.resolve_path(f)),
        kernel: None,
        initramfs: None,
        cmdline: None,
        // The only OEM string a managed VM carries. Secrets (which ones, and where a .liminavm
        // would keep them) are a decision of their own.
        smbios_oem_string: if cfg.hardware.snd && cfg.hardware.snd_short_steps {
            vec![guest_sound::oem_string()]
        } else {
            Vec::new()
        },
        rootfs: None,
        disk,
        read_only: false,
        cdrom,
        drive_order: vmlib::start_order::of(cfg),
        share,
        cpus: cfg.hardware.cpus,
        cpu_reclaim: cfg.hardware.cpu_reclaim,
        // Not in vm.toml yet: this is still an experiment driven from the CLI.
        cpufreq: false,
        little_vcpus: 0,
        tpm: cfg.hardware.tpm,
        tpm_state: cfg.hardware.tpm.then(|| bundle.tpm_state()),
        efi_vars: Some(bundle.efi_vars()),
        machine: Some(cfg.hardware.machine),
        serial_console: cfg.hardware.serial_console,
        ram_mib,
        vsock_port: None,
        vsock_socket: None,
        control_socket: ov.control_socket.clone(),
        console: ov.console.clone(),
        console_input: None,
        console_pty: false,
        // M9.2 suspend wiring (computed above): arm the worker's snapshot path and hand run_vm
        // the state.toml to persist `[suspended]` into on a 126 exit.
        snapshot_file: Some(snapshot_bin),
        discard_suspend: ov.discard_suspend,
        boot_menu: ov.boot_menu,
        suspend_state_file: Some(state_toml),
        on_window_close: cfg.display.on_window_close,
        virtio_console: None,
        virtio_console_input: None,
        window,
        display_capture: None,
        headless_capture: false,
        // Read only on the headless path (`supervisor::run`): a windowed run wires its own
        // devices, so this never changes a windowed VM's device set.
        input: cfg.hardware.input,
        // Dynamic-mode first-boot fallback only; the real initial size is derived per
        // display mode (and remembered state) in run_vm's windowed branch.
        display_size: "1280x800".into(),
        // Managed VMs do not size the pool yet; that becomes a `vm.toml` setting with the slot
        // model. `LIMINA_DISPLAY_POOL` still reaches it, which is what the spikes drive.
        display_pool: None,
        display_resolution: cfg.display.resolution,
        window_state_file: window.then(|| bundle.state_toml()),
        display_control_socket: None,
        memory,
        balloon_control_socket: None,
        // Not forced: each boot follows what the guest's kernel taught (`page_reporting`).
        balloon_free_page_reporting: false,
        balloon_deflate_on_oom: cfg.hardware.balloon_deflate_on_oom,
        reclaim: cfg.hardware.reclaim,
        gpu_software_2d: cfg.display.gpu == GpuMode::Software2d,
        gpu_cache_key: Some(bundle.pipeline_cache_key()),
        gpu_shader_cache: vmlib::bundle::shader_cache_dir(&cfg.identity.uuid),
        ipa_granule: cfg.hardware.ipa_granule,
        // A definition that asks for it on a Mac that cannot do it boots without it, like any
        // other host capability the guest is offered only where it exists.
        nested_virt: cfg.hardware.nested_virt && nested_virt::host_supports(),
        gpu_metal: cfg.display.metal_transport && cfg.display.gpu != GpuMode::Software2d,
        video_encode: cfg.display.video_encode && cfg.display.gpu != GpuMode::Software2d,
        no_battery: !cfg.hardware.battery,
        no_snd: !cfg.hardware.snd,
        mic: cfg.hardware.mic,
        // Encode the definition's usb/fingerprint/fido policy as the equivalent flag pairs, so
        // usb_enabled()/fingerprint_enabled()/fido_enabled() resolve to exactly cfg.hardware.*.
        usb: cfg.hardware.usb,
        no_usb: !cfg.hardware.usb,
        fingerprint: cfg.hardware.fingerprint,
        no_fingerprint: !cfg.hardware.fingerprint,
        fido: cfg.hardware.fido,
        no_fido: !cfg.hardware.fido,
        on_host_sleep: Some(cfg.power.on_host_sleep.as_flag().to_string()),
        net,
        net_vmnet: bridged.map(|ifname| format!("bridged:{ifname}")),
        net_netd: false,
        net_mac: cfg.network().map(|n| n.mac.clone()),
        ssh_port,
        shutdown_grace_secs: ov.shutdown_grace_secs.unwrap_or(20),
        vmm_bin: ov.vmm_bin.clone(),
        // Encode the definition's swap policy as the equivalent flag pair, so
        // normalize_modifiers_enabled() resolves to exactly cfg.input.normalize_modifiers.
        normalize_modifiers: cfg.input.normalize_modifiers,
        no_normalize_modifiers: !cfg.input.normalize_modifiers,
        hidpi: cfg.display.hidpi,
        no_hidpi: !cfg.display.hidpi,
        notch: cfg.display.notch,
        edge_resistance: cfg.display.edge_resistance,
        no_soft_kbd_grab: false,
        window_title: Some(bundle.display_name(cfg)),
        // A managed start already runs detached (the control center's `start_vm`); `limina
        // start` from a terminal stays in the foreground.
        detach: false,
        log: None,
    })
}

/// Boot and supervise one VM described by a fully-resolved `Cli` — the flat-flag
/// invocation today, or (later) one synthesized from a managed VM definition. On
/// success it never returns to the caller: the windowed path runs the AppKit loop
/// forever and the headless path ends in `process::exit`.
/// Everything that must be torn down before the process leaves, from any exit path.
///
/// One call rather than a list at each site: the supervisor exits from seven places (the headless
/// tail of [`run_vm`] plus six in the windowed AppKit timer), all via `process::exit`, so a
/// teardown step added to only six of them is the natural bug. Each callee is idempotent.
fn exit_cleanup() {
    control::cleanup();
    debug_ctl::cleanup();
    runtime_ctl::cleanup();
    window::frame_capture::finish_at_exit();
}

/// Whether a run frames for a headless capture: the flag, or `LIMINA_HEADLESS_CAPTURE=1` on a flat
/// run that names no other display (`other_display`: `--window` or `--display-capture`). The
/// variable never overrides a display the command line chose, and never reaches a managed VM
/// (`managed`): it would change the VM's device set, which its snapshots must keep. A run that
/// ignores it says so, and one that honours it warns that it attached a display.
fn headless_capture_wanted(
    flag: bool,
    env: Option<&std::ffi::OsStr>,
    other_display: bool,
    managed: bool,
) -> bool {
    if flag {
        return true;
    }
    if env.is_none_or(|v| v != "1") {
        return false;
    }
    if other_display {
        log::info!("LIMINA_HEADLESS_CAPTURE ignored: this run names its own display");
        return false;
    }
    if managed {
        log::warn!(
            "LIMINA_HEADLESS_CAPTURE ignored: a managed VM's devices come from its definition, \
             and a display added from the environment would break its snapshots"
        );
        return false;
    }
    log::warn!(
        "LIMINA_HEADLESS_CAPTURE=1: attached a virtio-gpu display for headless frame capture \
         (the guest's device set changes, so a suspend taken now resumes only with it)"
    );
    true
}

/// A file that belongs to this run alone, removed when the run ends.
struct RemoveOnDrop(PathBuf);

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn run_vm(mut cli: Cli) -> Result<()> {
    // A VM can run for days; a log file it was handed must not grow for as long.
    vmlib::logrot::bound_stderr_for_this_run();
    // Task #20: flat runs get suspend armed by default (and --discard-suspend honored) before
    // anything below reads cli.snapshot_file.
    default_arm_flat_suspend(&mut cli)?;
    let cli = cli;
    // Resolved before the windowed path below moves fields out of `cli`.
    let machine = machine(&cli)?;
    // Resolve modifier normalization up front (default ON; --no-normalize-modifiers opts out) before any
    // field of `cli` is moved out below, so the windowed path can use it freely. It is applied to
    // the PHYSICAL key, so it needs macOS's own Modifier Keys configuration to read past — that is
    // read once here, deliberately, so no held key can outlive the map that pressed it.
    let remap = limina_input::keymap::KeyRemap {
        normalize: cli.normalize_modifiers_enabled(),
        host: hostmods::read(),
    };
    // HiDPI: whether a guest pixel is a device pixel or a point (default ON). Resolved here for
    // the same reason — the windowed path below moves fields out of `cli`.
    let hidpi = cli.hidpi_enabled();
    // Camera-housing policy and fullscreen edge resistance, read before the windowed path moves
    // fields out of `cli`.
    let notch = cli.notch;
    let edge_resistance = cli.edge_resistance;
    // USB controller + fingerprint reader: on by default (--no-usb / --no-fingerprint opt out).
    // Resolved up front, before any field of `cli` is moved out below. USB is the master switch —
    // the reader rides the controller, so --no-usb also suppresses it (no orphan gadget).
    let usb = cli.usb_enabled();
    let fingerprint = usb && cli.fingerprint_enabled();
    // FIDO is NOT gated on `usb`: its uhid transport rides the agent, not the controller.
    let fido = cli.fido_enabled();
    // Same reason as the flags above — this reads whole-`cli` fields, and `vmm_bin` moves one out.
    let fido_store_target = fido_store_path(&cli);
    let vmm_bin = resolve_vmm_bin(cli.vmm_bin).context("locating the limina-vmm worker binary")?;

    // Dynamic memory (M6): --memory MIN..MAX overrides --ram-mib with MAX (what libkrun allocates)
    // and keeps MIN for the balloon policy. The balloon control socket is auto-allocated below.
    let mem_range = cli.memory.as_deref().map(parse_memory_range).transpose()?;
    let ram_mib = mem_range.map(|(_, max)| max).unwrap_or(cli.ram_mib);

    // The worker listeners the supervisor drives itself go over a link, not a path, so no other
    // process can reach them (`limina_launch::connect`). Each spawn arms the links listed here.
    let mut links: Vec<(&'static str, Connector)> = Vec::new();

    // Runtime log filters and levers (`limina debug`, the Debug menu). The worker's filter goes
    // over its own link. A socket that cannot be bound costs only the runtime switches.
    debug_ctl::set_worker_link(worker_link(&mut links, "--debug-control-fd"));
    if let Err(e) = debug_ctl::serve() {
        log::warn!("debug: no runtime log/lever control for this run: {e:#}");
    }
    // Before the first spawn: a `malloc-stacks` lever the last run armed applies to this one.
    debug_ctl::arm_next_start(cli.snapshot_file.as_deref());
    // What the control center and `limina ssh-port` ask a running VM, and the SSH forward move.
    // The boot disk it reports is what `limina <verb> <disk>` finds a flat run by.
    runtime_ctl::set_disk(
        cli.disk
            .first()
            .and_then(|spec| parse_disk(spec).ok())
            .map(|d| lifecycle::canonical_disk(&d.path)),
    );
    if cli.window {
        runtime_ctl::set_windowed();
    }
    supervisor::set_run(
        cli.disk
            .iter()
            .filter_map(|spec| parse_disk(spec).ok())
            .map(|d| (d.path, d.read_only))
            .collect(),
        cli.ipa_granule,
    );
    if let Err(e) = runtime_ctl::serve() {
        log::warn!("runtime: no runtime socket for this run: {e:#}");
    }
    runtime_ctl::sample_usage();

    // Balloon control (M6): an explicit socket path wins (the harness drives it); else a link
    // when --memory is given.
    let balloon_socket = match &cli.balloon_control_socket {
        Some(path) => Some(Endpoint::Path(path.clone())),
        None => mem_range
            .is_some()
            .then(|| worker_link(&mut links, "--balloon-control-fd")),
    };

    // The PSI autoballoon policy runs in the supervisor when a range + socket both exist (and
    // reclaim isn't disabled): it consumes guest MemPressure over the control plane, samples
    // host memory pressure, and drives the balloon target per the reclaim mode.
    let balloon_policy = match (mem_range, balloon_socket.clone()) {
        (Some((min, max)), Some(sock)) if cli.reclaim != balloon_policy::ReclaimMode::Disabled => {
            log::info!(
                "dynamic memory: {min}..{max} MiB (reclaim {:?})",
                cli.reclaim
            );
            // Managed VMs trace into the bundle by default (<bundle>/logs/), so the
            // decision journal exists on a plain Dock launch — no env plumbing. The
            // bundle root is state.toml's parent; flat runs have no bundle and stay
            // env-only (LIMINA_BALLOON_TRACE always overrides either way).
            let default_trace = cli
                .suspend_state_file
                .as_deref()
                .and_then(|st| st.parent())
                .map(|bundle| bundle.join("logs").join("balloon-trace.jsonl"));
            Some(balloon_policy::BalloonPolicy::new(
                min as u32 * balloon_policy::PAGES_PER_MIB,
                max as u32 * balloon_policy::PAGES_PER_MIB,
                cli.reclaim,
                sock,
                default_trace,
            ))
        }
        (Some((min, max)), Some(_)) => {
            log::info!("dynamic memory: {min}..{max} MiB (reclaim disabled — balloon idle)");
            None
        }
        _ => None,
    };

    // The dynamic vCPU policy (the CPU sibling of the balloon above): it consumes guest
    // CpuPressure over the same control plane and answers with how many vCPUs to keep online.
    // `new` returns None whenever the mode is disabled or the VM has no vCPUs to spare, and that
    // None is what withholds the `vcpu` capability — so the guest never reports either.
    let little = if cli.cpufreq { cli.little_vcpus } else { 0 };
    let vcpu_policy = vcpu_policy::VcpuPolicy::new(cli.cpus, cli.cpu_reclaim)
        .map(|p| p.with_little_vcpus(little));

    // Forward the VM options to the worker's CLI.
    // `--ram-mib` and the rest of the memory flags are decided per spawn (`elastic_mem`).
    let mut args: Vec<String> = vec!["--cpus".into(), cli.cpus.to_string()];
    let mem = elastic_mem::MemSpec {
        ram_mib: ram_mib as u64,
        range: mem_range.map(|(min, max)| (min as u64, max as u64)),
        reclaim: cli.reclaim,
        owned_blocks: std::env::var("LIMINA_GUEST_RAM").as_deref() != Ok("anon"),
        fixed_region_mib: std::env::var("LIMINA_VIRTIO_MEM")
            .ok()
            .and_then(|v| v.parse().ok()),
        force_split: std::env::var("LIMINA_VIRTIO_MEM").as_deref() == Ok("split"),
        state_file: cli.suspend_state_file.clone(),
        socket: balloon_socket.clone(),
    };
    // A logo the firmware would refuse is refused here, before anything starts: the window
    // pre-paints it, and a firmware that drew its own logo instead would undo that.
    let boot_logo = cli
        .boot_logo
        .as_deref()
        .map(window::bootlogo::load)
        .transpose()?;
    supervisor::BOOT_MENU.store(cli.boot_menu, std::sync::atomic::Ordering::SeqCst);
    // Boot source. clap guarantees firmware and kernel don't both appear; we resolve the
    // rest: an explicit --firmware is honored, and a windowed boot with neither given
    // defaults to the GOP firmware so EFI/GRUB/early-kernel render in the window (M2.5
    // Phase 3). A headless boot still needs an explicit --firmware or --kernel.
    // Held for the supervisor's life: removes an ad-hoc run's variable store when it ends.
    let mut _session_vars = None;
    if let Some(kernel) = &cli.kernel {
        args.push("--kernel".into());
        args.push(path_arg(kernel)?);
        if let Some(initramfs) = &cli.initramfs {
            args.push("--initramfs".into());
            args.push(path_arg(initramfs)?);
        }
        if let Some(cmdline) = &cli.cmdline {
            args.push("--cmdline".into());
            args.push(cmdline.clone());
        }
    } else {
        let firmware = match &cli.firmware {
            Some(f) => f.clone(),
            None => {
                anyhow::ensure!(
                    cli.window,
                    "one of --firmware or --kernel is required (a default firmware is only \
                     resolved for windowed boots)"
                );
                let exe_dir = std::env::current_exe()
                    .ok()
                    .and_then(|p| p.parent().map(Path::to_path_buf))
                    .unwrap_or_else(|| PathBuf::from("."));
                let env_override = std::env::var_os("LIMINA_FIRMWARE").map(PathBuf::from);
                let path = resolve_windowed_firmware(&exe_dir, env_override, |p| p.exists())
                    .context(
                        "no --firmware given and no default firmware found; pass --firmware or \
                         build the firmware with `scripts/build-firmware.sh`",
                    )?;
                log::info!("windowed boot: using firmware {}", path.display());
                path
            }
        };
        args.push("--firmware".into());
        args.push(path_arg(&firmware)?);
        if let Some(logo) = &cli.boot_logo {
            args.push("--boot-logo".into());
            args.push(path_arg(logo)?);
        }
        // SMBIOS lives on the firmware path only, so forward inside this arm — clap's
        // `conflicts_with = "kernel"` already rejects the other combination up front.
        for oem in &cli.smbios_oem_string {
            args.push("--smbios-oem-string".into());
            args.push(oem.clone());
        }
        // So does the variable store, which only a firmware reads. With a TPM, shim's fallback
        // resets after writing the boot entry, and variables lost in that reset make it a loop
        // (docs/design/efi-vars.md). So an ad-hoc TPM run with no store named gets one for as long
        // as this supervisor runs, reboots included, as its TPM is ephemeral for the run.
        let vars = match &cli.efi_vars {
            Some(vars) => Some(vars.clone()),
            None if cli.tpm || cli.tpm_state.is_some() => {
                let path = std::env::temp_dir()
                    .join(format!("limina-efi-vars-{}.vars", std::process::id()));
                // A store left by an earlier process with this pid is not this run's.
                let _ = std::fs::remove_file(&path);
                _session_vars = Some(RemoveOnDrop(path.clone()));
                Some(path)
            }
            None => None,
        };
        if let Some(vars) = vars {
            args.push("--efi-vars".into());
            args.push(path_arg(&vars)?);
        }
        // The worker reads these only on the ACPI machine, which is decided per spawn.
        match cli.serial_console {
            vmlib::schema::SerialConsole::Off => {}
            vmlib::schema::SerialConsole::Both => {
                args.push("--extra-bootargs".into());
                args.push(vmlib::schema::SerialConsole::BOTH_BOOTARGS.into());
            }
            vmlib::schema::SerialConsole::Only => args.push("--acpi-spcr".into()),
        }
    }
    if let Some(rootfs) = &cli.rootfs {
        args.push("--rootfs".into());
        args.push(path_arg(rootfs)?);
    }
    // Disks (M10): repeatable `--disk PATH[:ro][:create=SIZE]` + `--cdrom PATH`. See build_disk_args.
    args.extend(build_disk_args(
        &cli.disk,
        cli.read_only,
        &cli.cdrom,
        &cli.drive_order,
    )?);
    {
        let mut tags = std::collections::HashSet::new();
        for spec in &cli.share {
            let share = parse_share(spec)?;
            anyhow::ensure!(
                tags.insert(share.tag.clone()),
                "duplicate share name (tag {}): pass NAME=PATH to disambiguate",
                share.tag
            );
            args.push("--share".into());
            args.push(format!(
                "{}={}{}",
                share.tag,
                share
                    .path
                    .to_str()
                    .with_context(|| format!("share path is not valid UTF-8: {:?}", share.path))?,
                if share.read_only { ":ro" } else { "" }
            ));
        }
    }
    // Guest-agent control plane (M5/D8). Two modes:
    //  - explicit --vsock-* given (the test harness driving the protocol itself): pass the
    //    raw plumbing through and do NOT run our own host side;
    //  - otherwise (the product default): the supervisor owns the channel — bind a private
    //    control socket, wire the worker's vsock device at the well-known CONTROL_PORT,
    //    and serve HELLO/WELCOME/heartbeats. Guests without an agent simply never connect;
    //    guests with one get orderly SHUTDOWN on window-close/SIGTERM.
    // FIDO passkey store: shared by BOTH transports — the control-plane uhid/agent path and
    // the stock-tier USB gadget (M14 Stage C) — so a guest with either (or both) speaks to one
    // store. `Some` only where a Secure Enclave (or the test-approve knob) can back the
    // authenticator (stock-degrade rule). Somewhere to keep the passkeys is a *precondition*, not
    // a convenience — see `fido_store_path` for where each shape of run keeps them, and why a run
    // that can keep none gets no authenticator rather than an amnesiac one.
    // `--no-fido` cuts it off here, at the store — which is what makes the opt-out cover BOTH
    // transports at once: with no store the control plane serves no uhid authenticator and the USB
    // gadget below is never wired.
    let fido_store = if fido {
        fido::store_if_capable(fido_store_target)
    } else {
        None
    };
    // Which FIDO transport this run serves — never both, or the guest ends up with two
    // authenticators sharing one store (two Touch ID sheets per ceremony, two credentials per
    // registration). The USB gadget wins wherever the controller is on, because every guest has
    // it; the control plane withholds the `fido` capability accordingly, which is what keeps the
    // agent from raising its uhid device (see `control::welcome_caps`).
    let usb_fido_gadget = usb && fido_store.is_some();

    // Fingerprint reader template store (M14 wave 3): the single enrolled `user_id`, persisted next
    // to state.toml so it survives boots. `Some` only where a Touch ID sensor is present (or the
    // test-approve knob) — gated on `has_touchid` (sensor presence), NOT bare SEP presence, so a
    // Mac with no Touch ID never advertises the reader. Momentary unavailability (clamshell/locked)
    // is the verify prompt's problem, not the gate's.
    let moc_store = if fingerprint {
        moc::store_if_capable(
            cli.suspend_state_file
                .as_ref()
                .and_then(|s| s.parent())
                .map(|dir| dir.join("moc-templates.json")),
        )
    } else {
        None
    };

    let control = if let (Some(port), Some(socket)) = (&cli.vsock_port, &cli.vsock_socket) {
        args.push("--vsock-port".into());
        args.push(port.to_string());
        args.push("--vsock-socket".into());
        args.push(path_arg(socket)?);
        None
    } else {
        let socket = cli.control_socket.clone().unwrap_or_else(|| {
            std::env::temp_dir().join(format!("limina-ctrl-{}.sock", std::process::id()))
        });
        match control::ControlPlane::start(
            &socket,
            balloon_policy,
            vcpu_policy,
            fido_store.clone(),
            usb_fido_gadget,
        ) {
            Ok(cp) => {
                args.push("--vsock-port".into());
                args.push(limina_proto::CONTROL_PORT.to_string());
                args.push("--vsock-socket".into());
                args.push(path_arg(&socket)?);
                Some(cp)
            }
            Err(e) => {
                // The VM is fully usable without the control plane; degrade, don't die.
                log::warn!("control plane disabled: {e:#}");
                None
            }
        }
    };
    if let Some(console) = &cli.console {
        args.push("--console".into());
        args.push(path_arg(console)?);
    }
    if let Some(console_input) = &cli.console_input {
        args.push("--console-input".into());
        args.push(path_arg(console_input)?);
    }
    if let Some(virtio_console) = &cli.virtio_console {
        args.push("--virtio-console".into());
        args.push(path_arg(virtio_console)?);
    }
    if let Some(virtio_console_input) = &cli.virtio_console_input {
        args.push("--virtio-console-input".into());
        args.push(path_arg(virtio_console_input)?);
    }
    if cli.console_pty {
        args.push("--console-pty".into());
    }
    // VM suspend (M9): forward the snapshot file path to the worker (which installs the SIGUSR1
    // trigger). Works for both the headless and windowed paths since it rides `args`/`base_args`.
    if let Some(path) = &cli.snapshot_file {
        args.push("--snapshot-file".into());
        // A managed machine's is a session only once its record is beside it.
        args.push(if cli.suspend_state_file.is_some() {
            path_arg(&vmlib::resume::arriving(path))?
        } else {
            path_arg(path)?
        });
    }
    let grace = Duration::from_secs(cli.shutdown_grace_secs);

    // GPU mode applies to both the windowed and capture display paths (worker default is the
    // coexist device; this forwards the software-2D-only override).
    if cli.gpu_software_2d {
        args.push("--gpu-software-2d".into());
    }
    if let Some(key) = &cli.gpu_cache_key {
        args.push("--gpu-cache-key".into());
        args.push(path_arg(key)?);
    }
    let shader_cache = cli
        .gpu_shader_cache
        .clone()
        .unwrap_or_else(vmlib::bundle::adhoc_shader_cache_dir);
    args.push("--gpu-shader-cache".into());
    args.push(path_arg(&shader_cache)?);
    args.push("--ipa-granule".into());
    args.push(cli.ipa_granule.flag().into());
    if cli.no_battery {
        args.push("--no-battery".into());
    }
    if cli.no_snd {
        args.push("--no-snd".into());
    }
    if cli.mic {
        args.push("--mic".into());
    }
    // The virtual cpufreq controller (off by default). Carries no interrupt, so its position
    // among the forwarded flags is free.
    if cli.cpufreq {
        args.push("--cpufreq".into());
        if cli.little_vcpus > 0 {
            args.push("--little-vcpus".into());
            args.push(cli.little_vcpus.to_string());
        }
    }
    // The TPM (off by default). Carries no interrupt either.
    if let Some(state) = &cli.tpm_state {
        args.push("--tpm-state".into());
        args.push(path_arg(state)?);
    } else if cli.tpm {
        args.push("--tpm".into());
    }
    // The emulated USB controller (on by default). Push --usb to the worker once; the FIDO and
    // fingerprint gadgets below cold-plug onto it additively. `fingerprint` already implies `usb`.
    if usb {
        args.push("--usb".into());
        // Stock-tier FIDO USB gadget (M14 Stage C): only when we can back it with a passkey
        // store (SEP present, or the test knob). The worker takes our connection over its link
        // and we serve CTAPHID on it with an authenticator sharing `fido_store`. Every spawn
        // re-arms the link, so a reboot relaunch is reconnected by the serve thread. Additive:
        // the uhid/agent path is untouched.
        if let Some(store) = &fido_store {
            fido::usb::serve(worker_link(&mut links, "--fido-fd"), store.clone());
        }
    }
    // Stock-tier fingerprint reader gadget (M14 wave 3): the same proxy shape as FIDO. Gated on a
    // usable Touch ID sensor (or the test knob) via `moc_store`. The worker presents the elanmoc
    // identity and takes our connection over its link; the supervisor runs the protocol + Touch ID.
    if fingerprint && let Some(store) = &moc_store {
        moc::usb::serve(
            worker_link(&mut links, "--moc-fd"),
            store.clone(),
            fingerprint_vm_label(cli.window_title.as_deref()),
        );
    }
    if let Some(policy) = &cli.on_host_sleep {
        args.push("--on-host-sleep".into());
        args.push(policy.clone());
    }

    // Runtime display-resize control: the windowed resize gesture drives it. An explicit socket
    // path is forwarded for the worker to bind (the test harness connects there too); a windowed
    // boot without one gets a link, so dragging the window Just Works.
    let resize_socket = match &cli.display_control_socket {
        Some(path) => Some(Endpoint::Path(path.clone())),
        None => cli
            .window
            .then(|| worker_link(&mut links, "--display-control-fd")),
    };
    if let Some(Endpoint::Path(path)) = &resize_socket {
        args.push("--display-control-socket".into());
        args.push(path_arg(path)?);
    }

    // Runtime balloon control (M6): an explicit path is forwarded for the worker to bind; a link
    // travels with each spawn instead. Resolved above and shared with the policy.
    if let Some(Endpoint::Path(path)) = &balloon_socket {
        args.push("--balloon-control-socket".into());
        args.push(path_arg(path)?);
    }

    // DEFLATE_ON_OOM escape hatch (see the flag doc: default off so balloon accounting stays
    // transparent and systemd-oomd doesn't fire against phantom memory use).
    if cli.balloon_deflate_on_oom {
        args.push("--balloon-deflate-on-oom".into());
    }

    anyhow::ensure!(
        cli.net_mac.is_none() || cli.net || cli.net_vmnet.is_some() || cli.net_netd,
        "--net-mac needs a NIC: pass --net, --net-vmnet or --net-netd"
    );
    anyhow::ensure!(
        cli.ssh_port.is_none() || cli.net || cli.net_netd,
        "--ssh-port needs a NIC with a forward: pass --net or --net-netd"
    );
    let mut ssh_forward = None;
    if cli.net || cli.net_netd {
        if cli.net {
            // On vmnet every guest of the host shares one segment and one pool of leases, so a VM
            // needs a MAC of its own, and the same one at every boot.
            let mac = cli.net_mac.clone().unwrap_or_else(|| disk_mac(&cli.disk));
            println!("vmnet NIC with limina-netd to fall back on, guest MAC {mac}");
            args.push("--net-auto".into());
            args.push("--net-mac".into());
            args.push(mac);
        } else {
            println!("limina-netd NIC");
            args.push("--net-netd".into());
            if let Some(mac) = &cli.net_mac {
                args.push("--net-mac".into());
                args.push(mac.clone());
            }
        }
        // The worker binds the SSH forward (netd carries its connections), so it is up by the
        // time the guest is; the port is checked here so a taken one fails before the boot.
        if let Some(p) = cli.ssh_port {
            anyhow::ensure!(
                p >= forward::SSH_PORT_MIN,
                "--ssh-port must be between {} and 65535, got {p}",
                forward::SSH_PORT_MIN
            );
        }
        let (port, claim) = forward::allocate_ssh_port(cli.ssh_port)?;
        args.push("--net-forward".into());
        args.push(format!("127.0.0.1:{port}:22"));
        let link = worker_link(&mut links, "--net-control-fd");
        if cli.net {
            runtime_ctl::set_net_control(Some(link.clone()));
        }
        runtime_ctl::follow_address(link.clone());
        ssh_forward = Some(forward::SshForward::on_worker(
            port,
            cli.ssh_port.is_none(),
            claim,
            link,
        ));
        println!("guest SSH forward ready: ssh -p {port} <user>@127.0.0.1");
    }
    runtime_ctl::set_forward(ssh_forward.clone());
    if let Some(mode) = &cli.net_vmnet {
        // Every vmnet guest of a mode shares one segment, and a bridged one the LAN's, so the
        // fixed vfkit MAC would collide between two VMs here; and each DHCP server keeps a lease
        // per MAC, so the MAC stays the same from boot to boot.
        let mac = cli.net_mac.clone().unwrap_or_else(|| disk_mac(&cli.disk));
        println!("vmnet {mode} NIC, guest MAC {mac}");
        args.push("--net-vmnet".into());
        args.push(mode.clone());
        args.push("--net-mac".into());
        args.push(mac);
        runtime_ctl::follow_address(worker_link(&mut links, "--net-control-fd"));
    }

    // The scanout pool belongs to the DEVICE, so it is pushed here — above the windowed branch,
    // which returns, and above the capture branch. It has been placed inside each of those in
    // turn, and each time the other path silently booted at a pool of 1.
    // A windowed VM defaults to a pool of four, because the slots have to exist before a panel
    // can be given one: `num_scanouts` is read once at probe, so a display cannot be added to a
    // running device. An idle slot costs nothing measurable (`spikes/scanout-pool/RESULTS.md`
    // measured 1/4/8 against the same guest), and a guest sees the spares as inert disconnected
    // connectors. Capture runs stay at one — they have no host panels to mirror.
    let pool = cli
        .display_pool
        .or_else(display_pool_from_env)
        .unwrap_or(if cli.window { 4 } else { 1 });
    if pool > 1 {
        args.push("--display-pool".into());
        args.push(pool.to_string());
    }

    // What the debug port reports about this run (every spawn adds its own launch facts).
    // (`cli` is partly moved by now, so the fields are read one by one.)
    let headless_capture = headless_capture_wanted(
        cli.headless_capture,
        std::env::var_os("LIMINA_HEADLESS_CAPTURE").as_deref(),
        cli.window || cli.display_capture.is_some(),
        cli.suspend_state_file.is_some(),
    );
    let display = if cli.window {
        "window"
    } else if cli.display_capture.is_some() {
        "capture"
    } else if headless_capture {
        "headless-capture"
    } else {
        "none"
    };
    let managed = cli.suspend_state_file.is_some();
    debug_port::set_run_facts(debug_port::RunFacts {
        vm_kind: if managed { "managed" } else { "flat" },
        vm: if managed {
            cli.window_title.clone().unwrap_or_default()
        } else {
            cli.disk
                .first()
                .and_then(|spec| parse_disk(spec).ok())
                .and_then(|d| d.path.file_name().map(|n| n.to_string_lossy().into_owned()))
                .unwrap_or_default()
        },
        boot: if cli.kernel.is_some() {
            "kernel"
        } else {
            "efi"
        },
        // The worker attaches a virtio-gpu only for a window or a capture.
        gpu: match (display, cli.gpu_software_2d) {
            ("none", _) => "none",
            (_, true) => "software-2d",
            (_, false) => "coexist",
        },
        display,
        display_pool: if display == "none" { 0 } else { pool },
        cpus: cli.cpus,
        ram_mib,
    });

    // Windowed mode: open a native window in the supervisor and stream the guest scanout
    // from the worker over a control socketpair (the worker publishes shared IOSurfaces).
    if cli.window {
        window::frame_capture::set_source(window::frame_capture::Source::Window);
        // Remembered window state (managed VMs: the bundle's state.toml). Loaded before the
        // worker spawns because the initial --display-size derives from it (dynamic mode) or
        // from the screen the remembered frame is on (host mode).
        let win_state = cli
            .window_state_file
            .as_deref()
            .and_then(vmlib::state::load)
            .and_then(|s| s.window);
        let restore_frame = win_state.map(|w| w.frame);
        // The VM comes back in the mode it stopped in, on the panel it stopped on (best-effort —
        // see `screen_info_for_restore`). Both halves are needed before the worker spawns: the
        // guest must boot at the size it will actually be displayed at, or fullscreen lands a
        // moment later and re-modesets in front of the user.
        let start_fullscreen = win_state.is_some_and(|w| w.fullscreen);
        // The remembered panel. It feeds BOTH halves — the screen this sizes the guest for, and
        // (via the session) the screen the window actually opens on. They must not disagree.
        let fullscreen_display = win_state.and_then(|w| w.fullscreen_display);
        let screen = window::screen_info_for_restore(restore_frame, fullscreen_display, cli.notch);
        // Dynamic first-boot (nothing remembered): the half-area default at the SCREEN's
        // aspect — the same rule that sizes the first window, so window == guest with no
        // early re-modeset. --display-size only backstops a screen-less host.
        // Points to guest pixels for the screen this boot targets. Everything derived from the
        // *screen* or from a remembered *window* size is in points and goes through it; an
        // explicit --display-size and a fixed resolution are already pixel counts and do not.
        let scale = window::fit::Scale::new(screen.as_ref().map_or(1.0, |s| s.backing), hidpi);
        let to_guest = |(w, h): (u32, u32)| scale.to_guest((f64::from(w), f64::from(h)));
        let fallback = screen
            .as_ref()
            .map(|s| {
                to_guest(window::fit::default_window_content(
                    s.frame,
                    (f64::from(s.frame.0), f64::from(s.frame.1)),
                    s.visible,
                ))
            })
            .unwrap_or(parse_display_size(&cli.display_size)?);
        // Restoring fullscreen, the remembered *window* content is the wrong target: what the
        // guest will occupy is this screen's fullscreen content area, which is what `screen`
        // already carries (host mode uses it unconditionally; this makes dynamic agree for the
        // one boot where the window is about to fill the screen).
        let remembered_content = if start_fullscreen {
            screen.as_ref().map(|s| to_guest(s.frame))
        } else {
            win_state.map(|w| to_guest(w.content))
        };
        let (width, height) = initial_display_size(
            cli.display_resolution,
            remembered_content,
            screen.as_ref().map(|s| to_guest(s.frame)),
            fallback,
        );
        // Match-host derives this from the panel, so it gets the same scale-friendly trim the
        // runtime pushes get (`hostdisplay::describe`) — otherwise the guest boots at the raw
        // panel height and re-modesets to the snapped one the first time the window reports its
        // screen. A fixed size or an explicit --display-size is the user's number, not ours.
        let (width, height) = match cli.display_resolution {
            vmlib::schema::DisplayResolution::Host => {
                window::fit::snap_to_scalable((width, height))
            }
            _ => (width, height),
        };
        // First-appearance window: half the display's area at the guest's aspect, so the
        // window is neither tiny, nor screen-filling, nor letterboxed on first show.
        // ...but the first-appearance *window* size stays in points. Only the aspect of
        // (width, height) matters here, and scaling both axes leaves that untouched.
        let default_content = screen
            .as_ref()
            .map(|s| {
                window::fit::default_window_content(
                    (width, height),
                    (f64::from(s.frame.0), f64::from(s.frame.1)),
                    s.visible,
                )
            })
            .unwrap_or_else(|| {
                let (w, h) = scale.to_points((width, height));
                (w.round() as u32, h.round() as u32)
            });
        return session::run_windowed(session::SessionConfig {
            display_pool: pool,
            hidpi,
            notch,
            edge_resistance,
            vmm_bin,
            base_args: args,
            mem,
            links,
            grace,
            width,
            height,
            ssh: ssh_forward,
            control,
            resize_socket,
            remap,
            soft_kbd_grab: !cli.no_soft_kbd_grab,
            title: cli.window_title.clone().unwrap_or_else(|| "Limina".into()),
            mode: cli.display_resolution,
            state_path: cli.window_state_file.clone(),
            restore_frame,
            fullscreen_display,
            start_fullscreen,
            default_content,
            suspend_state_file: cli.suspend_state_file.clone(),
            snapshot_file: cli.snapshot_file.clone(),
            nested_virt: cli.nested_virt,
            gpu_metal: cli.gpu_metal,
            video_encode: cli.video_encode,
            page_reporting: cli.balloon_free_page_reporting,
            machine,
            on_window_close: cli.on_window_close,
            // The restore splash lives beside the snapshot (`splash_beside`).
            splash_save_path: cli
                .snapshot_file
                .as_ref()
                .map(|p| splash_beside(p, cli.suspend_state_file.is_some())),
            // A resume is pending iff the armed snapshot exists (a PEEK — the consume happens
            // at worker spawn inside the session). Separate from `restore_splash`, which is
            // additionally conditioned on the splash FILE existing: a restore with no splash
            // is still a restore, and the display path has to know.
            restoring: cli
                .snapshot_file
                .as_ref()
                .is_some_and(|p| vmlib::resume::session(p).is_some()),
            // Checked as the firmware will check it (`bootlogo::load`) before any start.
            boot_logo: boot_logo.clone(),
            // The firmware opens on its console: no logo to pre-paint.
            boot_menu: cli.boot_menu,
            // Show its splash until the first frame.
            restore_splash: cli
                .snapshot_file
                .as_ref()
                .filter(|p| vmlib::resume::session(p).is_some())
                .map(|p| splash_beside(p, cli.suspend_state_file.is_some()))
                .filter(|p| p.exists()),
        });
    }

    if let Some(display_capture) = &cli.display_capture {
        args.push("--display-capture".into());
        args.push(path_arg(display_capture)?);
        args.push("--display-size".into());
        args.push(cli.display_size.clone());
        // What `limina input abs-px` maps against when it is not told a mode.
        inject::set_headless_mode(parse_display_size(&cli.display_size)?);
    }
    // A display whose frames reach this supervisor with no window. The worker's control channel
    // and `--display-size` are added per spawn (`supervisor::run`).
    let headless_display = if headless_capture {
        let (w, h) = parse_display_size(&cli.display_size)?;
        inject::set_headless_mode((w, h));
        Some(window::headless::HeadlessDisplay::new(w, h))
    } else {
        if std::env::var_os("LIMINA_WINDOW_CAPTURE_DIR").is_some() {
            log::warn!(
                "LIMINA_WINDOW_CAPTURE_DIR ignored: {}",
                window::frame_capture::no_source()
            );
        }
        None
    };

    let spec = WorkerSpec {
        vmm_bin,
        args,
        shutdown_grace: grace,
        snapshot_file: cli.snapshot_file.clone(),
        suspend_state_file: cli.suspend_state_file.clone(),
        nested_virt: cli.nested_virt,
        gpu_metal: cli.gpu_metal,
        video_encode: cli.video_encode,
        page_reporting: cli.balloon_free_page_reporting,
        machine,
        mem,
        links,
    };

    let code = supervisor::run(
        &spec,
        control.as_ref(),
        cli.input,
        headless_display.as_ref(),
    )?;
    // M9.2: the worker exited 126 → the guest was snapshotted and torn down by the suspend bracket.
    // Persist the `[suspended]` record (UI status; the snapshot file itself is what the next
    // start's auto-resume detects). Managed VMs only (a flat `--disk` run sets no
    // `suspend_state_file`, so this is a no-op there).
    if code == supervisor::WORKER_EXIT_SNAPSHOT {
        if let Some(snapshot) = &cli.snapshot_file {
            supervisor::land_suspend(snapshot, cli.suspend_state_file.is_some());
        }
        if cli.suspend_state_file.is_none()
            && let Some(snapshot) = &cli.snapshot_file
        {
            // Flat run (#20): no state.toml to persist into — the snapshot beside the disk IS
            // the record. Printed directly (default log level hides info!) so the CLI user
            // learns the resume contract.
            println!(
                "suspended; snapshot at {} — the next run of this disk resumes it \
                 (--discard-suspend to cold-boot)",
                snapshot.display()
            );
        }
    }
    if code == supervisor::WORKER_EXIT_RESTORE_REFUSED
        && let Some(snapshot) = &cli.snapshot_file
    {
        supervisor::keep_refused_snapshot(snapshot, cli.suspend_state_file.as_deref());
    }
    // The worker is gone: a consumed snapshot (this run restored from it) has no further use —
    // free the ~half-GB. Missing file is the normal case.
    if let Some(snapshot) = &cli.snapshot_file {
        let _ = std::fs::remove_file(snapshot.with_extension("bin.consumed"));
    }
    // Explicit: process::exit skips destructors, so tear the control socket down before exiting.
    exit_cleanup();
    std::process::exit(code);
}

/// clap value parser for `--display-resolution` (host | dynamic | WIDTHxHEIGHT).
fn parse_display_resolution_arg(s: &str) -> Result<vmlib::schema::DisplayResolution> {
    s.parse()
}

/// The guest resolution a windowed boot starts at, by display mode: host → the target
/// screen's point size (`None` on a screen-less host → the fallback); dynamic → the
/// remembered window content size, else the fallback (the half-area screen-aspect
/// default, or `--display-size` on a screen-less host); fixed → the configured
/// resolution. Pure — the screen size is injected — so it tests headless.
fn initial_display_size(
    mode: vmlib::schema::DisplayResolution,
    remembered: Option<(u32, u32)>,
    screen_points: Option<(u32, u32)>,
    fallback: (u32, u32),
) -> (u32, u32) {
    use vmlib::schema::DisplayResolution::*;
    match mode {
        Host => screen_points.unwrap_or(fallback),
        Dynamic => remembered.unwrap_or(fallback),
        Fixed(w, h) => (w, h),
    }
}

/// `LIMINA_DISPLAY_POOL`, the env fallback for `--display-pool`. It exists so the spike and boot
/// scripts, which drive the whole stack through environment variables, can size the pool without
/// each of them growing a pass-through flag. Out-of-range values warn and fall back rather than
/// fail: this is a debugging knob, and a typo in it must not stop a VM from booting.
fn display_pool_from_env() -> Option<u32> {
    let raw = std::env::var("LIMINA_DISPLAY_POOL").ok()?;
    match raw.trim().parse::<u32>() {
        Ok(n) if (1..=16).contains(&n) => Some(n),
        _ => {
            log::warn!("LIMINA_DISPLAY_POOL={raw:?} is not 1..=16; using the default pool");
            None
        }
    }
}

/// Parse a `WIDTHxHEIGHT` string into `(width, height)`.
fn parse_display_size(s: &str) -> Result<(u32, u32)> {
    let (w, h) = s
        .split_once(['x', 'X'])
        .ok_or_else(|| anyhow::anyhow!("display size must be WIDTHxHEIGHT, got {s:?}"))?;
    Ok((
        w.trim().parse().context("display width")?,
        h.trim().parse().context("display height")?,
    ))
}

/// Resolve the worker binary: explicit flag, then $LIMINA_VMM_BIN, then a sibling of
/// this executable (the common cargo `target/<profile>/` layout).
fn resolve_vmm_bin(flag: Option<PathBuf>) -> Result<PathBuf> {
    if let Some(p) = flag {
        return Ok(p);
    }
    if let Ok(p) = std::env::var("LIMINA_VMM_BIN") {
        return Ok(PathBuf::from(p));
    }
    let exe = std::env::current_exe().context("current_exe")?;
    let sibling = exe
        .parent()
        .context("executable has no parent dir")?
        .join("limina-vmm");
    anyhow::ensure!(
        sibling.exists(),
        "limina-vmm not found next to {exe:?}; pass --vmm-bin or set LIMINA_VMM_BIN"
    );
    Ok(sibling)
}

/// The machine a cold boot describes: `--machine`, else ACPI for a firmware boot and a device
/// tree for a `--kernel` one, which cannot have ACPI (the OS finds it only through the firmware).
fn machine(cli: &Cli) -> Result<vmlib::schema::Machine> {
    use vmlib::schema::Machine;
    match (cli.machine, cli.kernel.is_some()) {
        (Some(Machine::Acpi), true) => anyhow::bail!(
            "--machine acpi needs a firmware boot: an OS finds ACPI only through the firmware, \
             and --kernel boots without one"
        ),
        (Some(m), _) => Ok(m),
        (None, true) => Ok(Machine::DeviceTree),
        (None, false) => Ok(Machine::Acpi),
    }
}

/// Candidate firmware locations for a windowed boot, in priority order:
///   1. `env_override` (`$LIMINA_FIRMWARE`) — explicit operator choice;
///   2. the app bundle's Resources (`limina.app/Contents/MacOS/limina` → `../Resources/…`)
///      — the productized location once we bundle the firmware;
///   3. the in-repo dev build artifact (`target/<profile>/limina` → `../firmware/…`),
///      produced by `scripts/build-firmware.sh`.
///
/// Pure (no I/O) so the ordering is unit-testable; existence is checked by the caller.
fn windowed_firmware_candidates(exe_dir: &Path, env_override: Option<PathBuf>) -> Vec<PathBuf> {
    let mut v = Vec::new();
    if let Some(p) = env_override {
        v.push(p);
    }
    v.push(exe_dir.join("../Resources/efi.fd"));
    v.push(exe_dir.join("../firmware/efi.fd"));
    v
}

/// Resolve the firmware for a windowed boot when the user gave no explicit `--firmware`: the
/// first candidate that exists, or `None`. `exists` is injected so the selection is
/// unit-testable.
fn resolve_windowed_firmware(
    exe_dir: &Path,
    env_override: Option<PathBuf>,
    exists: impl Fn(&Path) -> bool,
) -> Option<PathBuf> {
    windowed_firmware_candidates(exe_dir, env_override)
        .into_iter()
        .find(|p| exists(p))
}

/// The windowed-boot firmware limina would actually pick right now, for pre-flight. Same
/// resolution the start path uses (`resolve_windowed_firmware`), with the real environment
/// and executable location filled in.
pub(crate) fn resolve_windowed_firmware_for_preflight() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let exe_dir = exe.parent()?.to_path_buf();
    let env_override = std::env::var_os("LIMINA_FIRMWARE").map(PathBuf::from);
    resolve_windowed_firmware(&exe_dir, env_override, |p| p.exists())
}

fn path_arg(p: &std::path::Path) -> Result<String> {
    p.to_str()
        .map(str::to_string)
        .with_context(|| format!("path is not valid UTF-8: {p:?}"))
}

/// A human label for the fingerprint Touch ID sheet. Managed starts pass the same effective
/// display name used by the VM window; flat runs use a generic fallback.
fn fingerprint_vm_label(window_title: Option<&str>) -> String {
    window_title
        .map(str::to_owned)
        .unwrap_or_else(|| "your VM".to_string())
}

/// clap value-parser for `--net-vmnet`: `shared`, `host` or `bridged:<interface>`.
fn parse_vmnet_mode(s: &str) -> Result<String, String> {
    match s.split_once(':') {
        None if s == "shared" || s == "host" => Ok(s.to_string()),
        Some(("bridged", ifname)) if !ifname.is_empty() => Ok(s.to_string()),
        _ => Err(format!(
            "expected shared, host or bridged:<interface>, got {s:?}"
        )),
    }
}

/// A random locally-administered unicast MAC, `aa:bb:cc:dd:ee:ff`.
/// The MAC a `--net` VM that names none takes: one derived from its boot disk's path, so it
/// keeps its vmnet lease from boot to boot and two disks never share one. With no disk, a random
/// one.
fn disk_mac(disks: &[String]) -> String {
    match disks.first() {
        Some(disk) => {
            let path = std::fs::canonicalize(disk)
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|_| disk.clone());
            vmlib::schema::mac_for_uuid(&path)
        }
        None => random_local_mac(),
    }
}

fn random_local_mac() -> String {
    let mut b = [0u8; 6];
    // SAFETY: arc4random_buf fills exactly the buffer it is given.
    unsafe { libc::arc4random_buf(b.as_mut_ptr().cast(), b.len()) };
    b[0] = (b[0] & 0xfc) | 0x02;
    b.iter()
        .map(|o| format!("{o:02x}"))
        .collect::<Vec<_>>()
        .join(":")
}

/// clap value-parser for `--net-mac`: validate + normalize `aa:bb:cc:dd:ee:ff` to lowercase.
fn parse_mac_arg(s: &str) -> Result<String, String> {
    let parts: Vec<&str> = s.split(':').collect();
    if parts.len() != 6
        || parts
            .iter()
            .any(|p| p.len() != 2 || u8::from_str_radix(p, 16).is_err())
    {
        return Err(format!(
            "MAC must be six colon-separated hex octets (aa:bb:cc:dd:ee:ff), got {s:?}"
        ));
    }
    Ok(s.to_ascii_lowercase())
}

/// Parse a `MIN..MAX` dynamic-memory range (M6) into `(min_mib, max_mib)`. Each bound is a size with
/// an optional `G`/`M` suffix (case-insensitive); a bare number is MiB. e.g. `2G..12G`, `2048..12288`.
/// A worker listener reached over a link (`limina_launch::connect`): record it for every spawn to
/// arm under `flag`, and return the endpoint the supervisor connects through.
fn worker_link(links: &mut Vec<(&'static str, Connector)>, flag: &'static str) -> Endpoint {
    let connector = Connector::new();
    links.push((flag, connector.clone()));
    Endpoint::Link(connector)
}

fn parse_memory_range(s: &str) -> Result<(usize, usize)> {
    let (min_s, max_s) = s
        .split_once("..")
        .with_context(|| format!("--memory must be MIN..MAX (e.g. 2G..12G), got {s:?}"))?;
    let min = parse_size_mib(min_s)?;
    let max = parse_size_mib(max_s)?;
    anyhow::ensure!(
        min > 0 && min <= max,
        "--memory MIN ({min} MiB) must be > 0 and <= MAX ({max} MiB)"
    );
    Ok((min, max))
}

/// Parse a memory size into MiB. Optional suffix, case-insensitive: `G`/`GB`/`GiB` (all GiB —
/// RAM sizes are binary) or `M`/`MB`/`MiB`; a bare number is MiB.
fn parse_size_mib(s: &str) -> Result<usize> {
    let s = s.trim();
    let lower = s.to_ascii_lowercase();
    let (num, mult) = if let Some(n) = lower
        .strip_suffix("gib")
        .or_else(|| lower.strip_suffix("gb"))
        .or_else(|| lower.strip_suffix('g'))
    {
        (n, 1024)
    } else if let Some(n) = lower
        .strip_suffix("mib")
        .or_else(|| lower.strip_suffix("mb"))
        .or_else(|| lower.strip_suffix('m'))
    {
        (n, 1)
    } else {
        (lower.as_str(), 1)
    };
    let v: usize = num
        .trim()
        .parse()
        .with_context(|| format!("invalid memory size {s:?}"))?;
    Ok(v * mult)
}

/// A parsed `--share [NAME=]PATH[:ro]` spec, normalized to the worker's `tag=path` form.
#[derive(Debug)]
struct ShareSpec {
    tag: String,
    path: PathBuf,
    read_only: bool,
}

/// Parse a `--share [NAME=]PATH[:ro]` spec. NAME defaults to the directory basename; the
/// virtiofs tag is `limina-NAME` (the prefix the guest agent auto-mounts under /media).
/// virtio-fs tags are capped at 36 bytes on the wire, hence the length check.
fn parse_share(spec: &str) -> Result<ShareSpec> {
    let (name, rest) = match spec.split_once('=') {
        Some((n, r)) => (Some(n.to_string()), r),
        None => (None, spec),
    };
    let (path_str, read_only) = match rest.strip_suffix(":ro") {
        Some(p) => (p, true),
        None => (rest, false),
    };
    anyhow::ensure!(!path_str.is_empty(), "--share has an empty path: {spec:?}");
    let path = PathBuf::from(path_str);
    // A share is host-filesystem exposure, and the only path limina resolves against the
    // process working directory rather than a bundle. Relative is refused so that choosing
    // where the user launches from cannot choose what is mounted; a symlinked root is refused
    // so a plausible name cannot be retargeted after the fact. (libkrun opens the share root
    // O_NOFOLLOW, which covers the final component only — this is the same rule, made ours
    // and testable.) See `docs/design/vm-start-preflight.md` §3.5.
    anyhow::ensure!(
        path.is_absolute(),
        "share path must be absolute: {path:?}; a relative share resolves against the working \
         directory, which lets anyone who can write that directory choose what is shared"
    );
    let meta = std::fs::symlink_metadata(&path)
        .with_context(|| format!("share path not accessible: {path:?}"))?;
    anyhow::ensure!(
        !meta.file_type().is_symlink(),
        "share path is a symlink: {path:?}; point the share at the real directory"
    );
    anyhow::ensure!(meta.is_dir(), "share path is not a directory: {path:?}");
    // Carry the canonical path, so what we validated is what the worker opens.
    let path = path
        .canonicalize()
        .with_context(|| format!("resolving share path {path:?}"))?;

    let name = match name {
        Some(n) => n,
        None => path
            .file_name()
            .and_then(|n| n.to_str())
            .with_context(|| format!("cannot derive a share name from {path:?}; pass NAME=PATH"))?
            .to_string(),
    };
    // The name doubles as the guest mount-point basename and rides the virtiofs tag:
    // keep it filesystem- and tag-safe.
    let name: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    anyhow::ensure!(
        !name.is_empty(),
        "share name is empty after sanitizing: {spec:?}"
    );
    let tag = format!("limina-{name}");
    anyhow::ensure!(
        tag.len() <= 36,
        "share name too long ({} bytes; virtiofs tags are capped at 36): {tag}",
        tag.len()
    );
    Ok(ShareSpec {
        tag,
        path,
        read_only,
    })
}

/// A parsed `--disk PATH[:qcow2][:ro][:create=SIZE]` option.
#[derive(Debug, PartialEq, Eq)]
struct DiskOpt {
    path: PathBuf,
    read_only: bool,
    /// A qcow2 image whose header may name other files to open.
    qcow2: bool,
    /// When set, create a blank sparse raw of this many bytes at `path` if it's absent.
    create: Option<u64>,
}

/// Parse `--disk PATH[:qcow2][:ro][:create=SIZE]`. Recognized `:`-suffixes are
/// stripped from the right in any order; everything left is the path, so interior colons in a
/// path are fine. The one un-escapable edge (shared with `--share`): a path that literally ends
/// in `:ro` is read as the flag. `SIZE` accepts a `K`/`M`/`G`/`T` binary suffix (bare = bytes).
/// Task #20: a flat `--disk` run arms suspend BY DEFAULT, with the snapshot beside the boot
/// disk (`<disk>.limina-suspend.bin` — a snapshot is single-use against the disk exactly as
/// the suspend left it, so the pair must travel together). This gives the CLI dev loop the
/// same invariant managed VMs already have: a VM never boots PAST a pending resume — an
/// armed path with an existing snapshot auto-resumes at spawn (`take_pending_resume`), and
/// `--discard-suspend` is the explicit cold-boot escape. Managed starts (which pass
/// `--suspend-state-file` + their bundle's snapshot path) are untouched, an explicit
/// `--snapshot-file` always wins, and a read-only boot disk (`:ro` / `--read-only`) or an
/// ISO-only boot stays unarmed (nothing durable to resume against).
fn default_arm_flat_suspend(cli: &mut Cli) -> Result<()> {
    if cli.snapshot_file.is_none()
        && cli.suspend_state_file.is_none()
        && let Some(spec) = cli.disk.first()
    {
        let disk = parse_disk(spec)?;
        if !disk.read_only && !cli.read_only {
            let armed = PathBuf::from(format!("{}.limina-suspend.bin", disk.path.display()));
            if armed.exists() {
                log::info!(
                    "pending suspend found at {} — resuming (pass --discard-suspend to \
                         cold-boot instead)",
                    armed.display()
                );
            } else {
                log::info!(
                    "suspend armed by default: snapshot path {}",
                    armed.display()
                );
            }
            cli.snapshot_file = Some(armed);
        }
    }
    if cli.discard_suspend
        && let Some(snap) = cli.snapshot_file.clone()
        && vmlib::resume::session(&snap).is_some()
    {
        vmlib::resume::discard(&snap)
            .with_context(|| format!("discarding the pending suspend {snap:?}"))?;
        let managed = cli.suspend_state_file.is_some();
        let _ = std::fs::remove_file(splash_beside(&snap, managed));
        if let Some(state) = &cli.suspend_state_file {
            let _ = vmlib::state::set_suspended(state, None);
        }
        println!("discarded pending suspend {} — cold boot", snap.display());
    }
    Ok(())
}

/// The restore splash that goes with a snapshot. The snapshot itself is renamed `.consumed` at
/// restore; the splash is not. A managed VM keeps `run/splash.png` in its private bundle dir; a
/// flat run's snapshot sits NEXT TO THE DISK in a shared directory, so its splash is
/// disk-derived (`<disk>.limina-suspend.splash.png`) to avoid cross-VM collisions (#20).
fn splash_beside(snapshot: &std::path::Path, managed: bool) -> PathBuf {
    if managed {
        snapshot.with_file_name("splash.png")
    } else {
        snapshot.with_extension("splash.png")
    }
}

/// Where this run keeps its passkeys — or `None`, which means *no authenticator at all*
/// ([`fido::store_if_capable`]: somewhere to keep them is a precondition, not a convenience).
///
/// A managed VM gets its bundle dir, next to `state.toml`. A flat `--disk` run gets a sidecar
/// beside its boot disk, `<disk>.limina-fido.json`, on the same reasoning that puts
/// `<disk>.limina-suspend.bin` there: credentials belong to the guest that registered them and
/// should travel with it. Deriving it rather than demanding `LIMINA_FIDO_STORE` is what keeps the
/// precondition from quietly disabling passkeys across the whole CLI dev loop.
///
/// `None` is left for the runs where an authenticator would be *amnesiac*: a read-only boot disk
/// (nowhere to write the sidecar), and no disk at all — an L1 initrd guest or an ISO. Those get no
/// device rather than one that registers a passkey a site then keeps forever while our half dies
/// with the process. `LIMINA_FIDO_STORE` still overrides, which is how the L1 tests opt in.
fn fido_store_path(cli: &Cli) -> Option<PathBuf> {
    if let Some(state) = &cli.suspend_state_file {
        return state.parent().map(|dir| dir.join("fido-credentials.json"));
    }
    let disk = parse_disk(cli.disk.first()?).ok()?;
    if disk.read_only || cli.read_only {
        return None;
    }
    Some(PathBuf::from(format!(
        "{}.limina-fido.json",
        disk.path.display()
    )))
}

fn parse_disk(spec: &str) -> Result<DiskOpt> {
    let mut rest = spec;
    let mut read_only = false;
    let mut qcow2 = false;
    let mut create = None;
    while let Some(colon) = rest.rfind(':') {
        let token = &rest[colon + 1..];
        if token == "ro" {
            anyhow::ensure!(!read_only, "--disk {spec:?}: ':ro' given twice");
            read_only = true;
        } else if token == "qcow2" {
            anyhow::ensure!(!qcow2, "--disk {spec:?}: ':qcow2' given twice");
            qcow2 = true;
        } else if let Some(size) = token.strip_prefix("create=") {
            anyhow::ensure!(create.is_none(), "--disk {spec:?}: ':create=' given twice");
            create =
                Some(parse_disk_size(size).with_context(|| format!("--disk {spec:?}: bad size"))?);
        } else {
            break;
        }
        rest = &rest[..colon];
    }
    anyhow::ensure!(!rest.is_empty(), "--disk has an empty path: {spec:?}");
    anyhow::ensure!(
        !(qcow2 && create.is_some()),
        "--disk {spec:?}: ':create=' makes a raw image, so it can't be ':qcow2'"
    );
    Ok(DiskOpt {
        path: PathBuf::from(rest),
        read_only,
        qcow2,
        create,
    })
}

/// Build the `--disk PATH[:ro]` args to forward to the worker: the data disks (`--read-only`
/// folds into the first), then each `--cdrom` as a read-only disk appended after them, or all of
/// them in `order` when it names one. The worker attaches them as they come: the first is `vda`
/// (block id `"root"`), the rest `vdb`, `vdc`, … and the firmware finds them in that order too.
/// Does the host-side work: `:create=SIZE` makes a blank sparse image, every path is
/// validated (regular file or block device), and a path attached twice — across disks *and* cdroms
/// — is rejected (canonicalized, since a writable image attached twice to one VM corrupts it).
fn build_disk_args(
    disks: &[String],
    read_only: bool,
    cdroms: &[PathBuf],
    order: &[vmlib::start_order::Drive],
) -> Result<Vec<String>> {
    use vmlib::start_order::Drive;
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut check_unique = |path: &Path| -> Result<()> {
        let key = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        anyhow::ensure!(
            seen.insert(key),
            "disk path attached more than once: {path:?}"
        );
        Ok(())
    };
    for (i, spec) in disks.iter().enumerate() {
        let mut disk = parse_disk(spec)?;
        if i == 0 && read_only {
            disk.read_only = true;
        }
        if let Some(size) = disk.create {
            create_disk_image(&disk.path, size)?;
        }
        vmlib::preflight::validate_disk_path(&disk.path)?;
        check_unique(&disk.path)?;
        if !disk.qcow2
            && let Some(named) = vmlib::approval::named_file(&disk.path)
        {
            anyhow::bail!(
                "{:?} is a qcow2 image that needs {named}, which limina opens only if you say the \
                 image is yours: add :qcow2 after its path. Don't if it was ever a guest's raw \
                 disk, because the guest may have written that name",
                disk.path
            );
        }
        out.push((
            Drive::Disk(i),
            format!(
                "{}{}{}",
                path_arg(&disk.path)?,
                if disk.qcow2 { ":qcow2" } else { "" },
                if disk.read_only { ":ro" } else { "" }
            ),
        ));
    }
    // `--cdrom PATH` is sugar for a read-only `--disk`, appended after the data disks. No
    // `:create`/`:ro` suffix parsing — it's always an existing, read-only image.
    for (k, iso) in cdroms.iter().enumerate() {
        vmlib::preflight::validate_disk_path(iso)?;
        check_unique(iso)?;
        out.push((Drive::Cdrom(k), format!("{}:ro", path_arg(iso)?)));
    }
    // A drive the order names comes where it names it; any it leaves out keeps its place after.
    let place = |drive: &Drive| order.iter().position(|d| d == drive).unwrap_or(usize::MAX);
    out.sort_by_key(|(drive, _)| place(drive));
    Ok(out
        .into_iter()
        .flat_map(|(_, spec)| ["--disk".to_string(), spec])
        .collect())
}

/// Parse a disk size into bytes. `50G`/`512M`/`1T`/`100K` (binary, ×1024); bare = bytes.
fn parse_disk_size(s: &str) -> Result<u64> {
    vmlib::disk_image::parse_size(s)
}

/// Create a blank sparse raw image of `size` bytes at `path` if it doesn't exist. Idempotent
/// when the file is already present at exactly that size; refuses to touch a file of a
/// different size (never resizes/clobbers an existing disk).
fn create_disk_image(path: &Path, size: u64) -> Result<()> {
    if let Ok(meta) = std::fs::metadata(path) {
        anyhow::ensure!(
            meta.is_file(),
            "--disk :create target exists and is not a regular file: {path:?}"
        );
        anyhow::ensure!(
            meta.len() == size,
            "--disk :create target {path:?} already exists at {} bytes (requested {size}); \
             refusing to resize — remove it or drop :create to attach it as-is",
            meta.len()
        );
        return Ok(());
    }
    let f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .with_context(|| format!("creating disk image {path:?}"))?;
    f.set_len(size) // sparse: allocates no blocks until written
        .with_context(|| format!("sizing new disk image {path:?} to {size} bytes"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn headless_capture_is_its_own_display_and_off_unless_asked() {
        let disk = "/tmp/limina-headless-capture-test.raw";
        let cli = Cli::try_parse_from(["limina", "--disk", disk]).unwrap();
        assert!(!cli.headless_capture);
        let cli = Cli::try_parse_from(["limina", "--disk", disk, "--headless-capture"]).unwrap();
        assert!(cli.headless_capture);
        for other in [&["--window"][..], &["--display-capture", "/tmp/x.png"][..]] {
            let mut argv = vec!["limina", "--disk", disk, "--headless-capture"];
            argv.extend_from_slice(other);
            assert!(
                Cli::try_parse_from(&argv).is_err(),
                "--headless-capture accepted with {other:?}"
            );
        }
        let one = Some(std::ffi::OsStr::new("1"));
        assert!(headless_capture_wanted(true, None, false, false));
        assert!(!headless_capture_wanted(false, None, false, false));
        assert!(headless_capture_wanted(false, one, false, false));
        assert!(!headless_capture_wanted(
            false,
            Some(std::ffi::OsStr::new("0")),
            false,
            false
        ));
        // The variable never overrides a display the command line chose.
        assert!(!headless_capture_wanted(false, one, true, false));
        // Nor reaches a managed VM, whose device set its snapshots depend on; the flag still can.
        assert!(!headless_capture_wanted(false, one, false, true));
        assert!(headless_capture_wanted(true, None, false, true));
    }

    #[test]
    fn a_parked_supervisor_is_not_a_suspend_target() {
        assert_eq!(pick_flat_supervisor(&[(10, false)]), Ok(10));
        assert_eq!(pick_flat_supervisor(&[(10, true), (11, false)]), Ok(11));
        assert_eq!(pick_flat_supervisor(&[]), Err(FlatPick::None));
        assert_eq!(
            pick_flat_supervisor(&[(10, true)]),
            Err(FlatPick::AllParked(vec![10]))
        );
        assert_eq!(
            pick_flat_supervisor(&[(10, false), (11, false), (12, true)]),
            Err(FlatPick::Several(vec![10, 11]))
        );
    }

    /// A share is host-filesystem exposure and the only path we resolve against the process
    /// working directory. Relative is refused so nobody can pick the base by choosing where
    /// the user launches from; a symlinked root is refused so nobody can retarget the name
    /// after the fact. See `docs/design/vm-start-preflight.md` §3.5.
    #[test]
    fn share_paths_are_absolute_non_symlink_and_canonical() {
        let dir = std::env::temp_dir().join(format!("limina-sharetest-{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        let real = dir.join("real");
        let secret = dir.join("very-secret");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::create_dir_all(&secret).unwrap();

        // Relative: refused outright, however innocuous it looks.
        let err = parse_share("harmless/docs").expect_err("a relative share must be refused");
        assert!(format!("{err:#}").contains("must be absolute"), "{err:#}");

        // A symlinked root is refused rather than followed -- the attack is a plausible name
        // pointing somewhere else, so following it silently is the whole problem.
        let link = dir.join("harmless");
        std::os::unix::fs::symlink(&secret, &link).unwrap();
        let err = parse_share(link.to_str().unwrap())
            .expect_err("a symlinked share root must be refused");
        assert!(format!("{err:#}").contains("symlink"), "{err:#}");

        // A plain directory is accepted and carried canonicalized, so what we validate is
        // what the worker opens (macOS /tmp is itself a symlink to /private/tmp).
        let spec = parse_share(real.to_str().unwrap()).unwrap();
        assert_eq!(spec.path, real.canonicalize().unwrap());
        assert!(spec.path.is_absolute());

        std::fs::remove_dir_all(&dir).ok();
    }

    /// Task #20: flat runs default-arm suspend beside the boot disk; read-only and
    /// explicitly-configured runs don't; --discard-suspend deletes a pending snapshot.
    #[test]
    fn flat_suspend_default_arming() {
        use clap::Parser;
        let dir = std::env::temp_dir().join(format!("limina-armtest-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let disk = dir.join("vm.raw");
        std::fs::write(&disk, b"x").unwrap();
        let disk_s = disk.to_str().unwrap();
        let armed = PathBuf::from(format!("{disk_s}.limina-suspend.bin"));

        // Plain flat run: armed at the derived path.
        let mut cli = Cli::try_parse_from(["limina", "--disk", disk_s]).unwrap();
        default_arm_flat_suspend(&mut cli).unwrap();
        assert_eq!(cli.snapshot_file.as_ref(), Some(&armed));

        // Read-only boot disk (either spelling): NOT armed.
        for argv in [
            vec!["limina", "--disk", disk_s, "--read-only"],
            vec!["limina", "--disk", &format!("{disk_s}:ro")],
        ] {
            let mut cli = Cli::try_parse_from(argv).unwrap();
            default_arm_flat_suspend(&mut cli).unwrap();
            assert_eq!(cli.snapshot_file, None, "read-only disks must not arm");
        }

        // Explicit --snapshot-file wins over the derivation.
        let explicit = dir.join("explicit.bin");
        let mut cli = Cli::try_parse_from([
            "limina",
            "--disk",
            disk_s,
            "--snapshot-file",
            explicit.to_str().unwrap(),
        ])
        .unwrap();
        default_arm_flat_suspend(&mut cli).unwrap();
        assert_eq!(cli.snapshot_file.as_ref(), Some(&explicit));

        // Managed shape (suspend_state_file set by cli_from_definition — an #[arg(skip)]
        // field, never a user flag): untouched.
        let mut cli = Cli::try_parse_from(["limina", "--disk", disk_s]).unwrap();
        cli.suspend_state_file = Some(dir.join("state.toml"));
        default_arm_flat_suspend(&mut cli).unwrap();
        assert_eq!(
            cli.snapshot_file, None,
            "managed starts pass their own path"
        );

        // --discard-suspend deletes a pending snapshot at the armed path.
        std::fs::write(&armed, b"pending").unwrap();
        let mut cli =
            Cli::try_parse_from(["limina", "--disk", disk_s, "--discard-suspend"]).unwrap();
        default_arm_flat_suspend(&mut cli).unwrap();
        assert_eq!(
            cli.snapshot_file.as_ref(),
            Some(&armed),
            "still armed for future suspends"
        );
        assert!(
            !armed.exists(),
            "--discard-suspend must delete the pending snapshot"
        );

        // A managed --discard-suspend takes the whole session: the snapshot, the bundle's
        // run/splash.png beside it, and the [suspended] record.
        let run = dir.join("run");
        std::fs::create_dir_all(&run).unwrap();
        let snap = run.join("snapshot.bin");
        let state = dir.join("state.toml");
        std::fs::write(&snap, b"pending").unwrap();
        std::fs::write(run.join("splash.png"), b"png").unwrap();
        vmlib::state::set_suspended(
            &state,
            Some(vmlib::state::Suspended {
                snapshot: snap.clone(),
                ..Default::default()
            }),
        )
        .unwrap();
        let mut cli =
            Cli::try_parse_from(["limina", "--disk", disk_s, "--discard-suspend"]).unwrap();
        cli.suspend_state_file = Some(state.clone());
        cli.snapshot_file = Some(snap.clone());
        default_arm_flat_suspend(&mut cli).unwrap();
        assert!(!snap.exists(), "the managed snapshot is discarded");
        assert!(!run.join("splash.png").exists(), "and its splash with it");
        assert_eq!(
            vmlib::state::load(&state).and_then(|s| s.suspended),
            None,
            "and the [suspended] record"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A dev `--disk` run keeps its passkeys next to the disk, and the runs that *can't* keep
    /// them get no authenticator at all rather than an amnesiac one.
    #[test]
    fn passkeys_live_beside_the_disk_they_were_registered_from() {
        let disk = "/images/fedora.raw";

        let cli = Cli::try_parse_from(["limina", "--disk", disk]).unwrap();
        assert_eq!(
            fido_store_path(&cli),
            Some(PathBuf::from("/images/fedora.raw.limina-fido.json")),
            "a flat run must persist by default, not lose passkeys on exit"
        );

        // Managed VMs keep theirs in the bundle, beside state.toml.
        let mut cli = Cli::try_parse_from(["limina", "--disk", disk]).unwrap();
        cli.suspend_state_file = Some(PathBuf::from("/vms/dev.liminavm/state.toml"));
        assert_eq!(
            fido_store_path(&cli),
            Some(PathBuf::from("/vms/dev.liminavm/fido-credentials.json"))
        );

        // Nowhere to write it (read-only, either spelling) and nothing to write it beside
        // (initrd/ISO boot): no store, which means no authenticator.
        for argv in [
            vec!["limina", "--disk", disk, "--read-only"],
            vec!["limina", "--disk", "/images/fedora.raw:ro"],
            vec!["limina"],
        ] {
            let cli = Cli::try_parse_from(&argv).unwrap();
            assert_eq!(
                fido_store_path(&cli),
                None,
                "{argv:?} has nowhere to keep a passkey"
            );
        }
    }

    /// Guards the launchd-256-fd login crash: with the soft limit dropped to
    /// the Finder-launch default, raise_fd_limit must lift it to OPEN_MAX (or the hard cap
    /// if lower). The real reproducer is launchd-only (12 concurrent venus contexts all
    /// EMFILE'd); this pins the mechanism the fix relies on.
    #[test]
    fn raise_fd_limit_lifts_the_launchd_default() {
        unsafe {
            let mut orig = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            assert_eq!(libc::getrlimit(libc::RLIMIT_NOFILE, &mut orig), 0);
            let lowered = libc::rlimit {
                rlim_cur: 256,
                rlim_max: orig.rlim_max,
            };
            assert_eq!(libc::setrlimit(libc::RLIMIT_NOFILE, &lowered), 0);

            raise_fd_limit();

            let mut now = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            assert_eq!(libc::getrlimit(libc::RLIMIT_NOFILE, &mut now), 0);
            let want = 10240u64.min(orig.rlim_max);
            assert_eq!(now.rlim_cur, want, "soft fd limit not raised");

            // Restore the original soft limit for the rest of the test process.
            let _ = libc::setrlimit(libc::RLIMIT_NOFILE, &orig);
        }
    }

    #[test]
    fn memory_range_parses_suffixes_and_bare_mib() {
        assert_eq!(parse_memory_range("2G..12G").unwrap(), (2048, 12288));
        assert_eq!(parse_memory_range("512M..4096").unwrap(), (512, 4096));
        // GB/GiB/MB/MiB spellings (all binary), any case.
        assert_eq!(parse_size_mib("8GB").unwrap(), 8192);
        assert_eq!(parse_size_mib("8GiB").unwrap(), 8192);
        assert_eq!(parse_size_mib("8gib").unwrap(), 8192);
        assert_eq!(parse_size_mib("512MB").unwrap(), 512);
        assert_eq!(parse_size_mib("512MiB").unwrap(), 512);
        assert_eq!(parse_size_mib(" 4 G ").unwrap(), 4096);
        assert!(parse_size_mib("8QB").is_err());
        assert_eq!(parse_memory_range("2048..12288").unwrap(), (2048, 12288));
        assert_eq!(parse_memory_range(" 1g .. 2g ").unwrap(), (1024, 2048));
        // min must be > 0 and <= max
        assert!(parse_memory_range("0..4G").is_err());
        assert!(parse_memory_range("8G..2G").is_err());
        // malformed
        assert!(parse_memory_range("4G").is_err());
        assert!(parse_memory_range("xx..2G").is_err());
    }

    #[test]
    fn firmware_candidates_are_env_then_bundle_then_dev() {
        let exe = Path::new("/app/Contents/MacOS");
        let c = windowed_firmware_candidates(exe, Some(PathBuf::from("/custom/fw.fd")));
        assert_eq!(c[0], PathBuf::from("/custom/fw.fd"));
        assert_eq!(c[1], exe.join("../Resources/efi.fd"));
        assert_eq!(c[2], exe.join("../firmware/efi.fd"));
        // Without an env override the bundle path leads.
        let c = windowed_firmware_candidates(exe, None);
        assert_eq!(c[0], exe.join("../Resources/efi.fd"));
        assert_eq!(c.len(), 2);
    }

    #[test]
    fn resolves_dev_gop_artifact_when_present() {
        let exe = Path::new("/repo/target/debug");
        let dev = exe.join("../firmware/efi.fd");
        let present: HashSet<PathBuf> = [dev.clone()].into_iter().collect();
        let p = resolve_windowed_firmware(exe, None, |q| present.contains(q)).expect("resolves");
        assert_eq!(p, dev);
    }

    #[test]
    fn bundled_gop_wins_over_dev_artifact() {
        let exe = Path::new("/app/Contents/MacOS");
        let bundle = exe.join("../Resources/efi.fd");
        let dev = exe.join("../firmware/efi.fd");
        let present: HashSet<PathBuf> = [bundle.clone(), dev].into_iter().collect();
        let p = resolve_windowed_firmware(exe, None, |q| present.contains(q)).expect("resolves");
        assert_eq!(p, bundle);
    }

    #[test]
    fn env_override_wins_over_everything() {
        let exe = Path::new("/repo/target/debug");
        let custom = PathBuf::from("/custom/fw.fd");
        let dev = exe.join("../firmware/efi.fd");
        let present: HashSet<PathBuf> = [custom.clone(), dev].into_iter().collect();
        let p = resolve_windowed_firmware(exe, Some(custom.clone()), |q| present.contains(q))
            .expect("resolves");
        assert_eq!(p, custom);
    }

    #[test]
    fn none_when_no_firmware_exists_at_all() {
        let exe = Path::new("/repo/target/debug");
        assert!(resolve_windowed_firmware(exe, None, |_| false).is_none());
    }

    #[test]
    fn parse_disk_plain_path() {
        let d = parse_disk("/images/fedora.raw").unwrap();
        assert_eq!(d.path, PathBuf::from("/images/fedora.raw"));
        assert!(!d.read_only);
        assert_eq!(d.create, None);
    }

    #[test]
    fn parse_disk_ro_and_create_in_either_order() {
        let a = parse_disk("/d/data.raw:ro:create=50G").unwrap();
        let b = parse_disk("/d/data.raw:create=50G:ro").unwrap();
        for d in [&a, &b] {
            assert_eq!(d.path, PathBuf::from("/d/data.raw"));
            assert!(d.read_only);
            assert_eq!(d.create, Some(50 * 1024 * 1024 * 1024));
        }
        assert_eq!(a, b);
    }

    #[test]
    fn a_qcow2_image_that_names_a_file_needs_the_users_word() {
        let dir = std::env::temp_dir().join(format!("limina-named-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let image = dir.join("overlay.qcow2");
        let mut head = vec![0u8; 512];
        head[..4].copy_from_slice(b"QFI\xfb");
        head[4..8].copy_from_slice(&2u32.to_be_bytes());
        head[8..16].copy_from_slice(&100u64.to_be_bytes());
        head[16..20].copy_from_slice(&9u32.to_be_bytes());
        head[100..109].copy_from_slice(b"/etc/host");
        std::fs::write(&image, head).unwrap();
        let spec = path_arg(&image).unwrap().to_string();
        let refused = build_disk_args(std::slice::from_ref(&spec), false, &[], &[]).unwrap_err();
        assert!(format!("{refused:#}").contains("/etc/host"), "{refused:#}");
        assert_eq!(
            build_disk_args(&[format!("{spec}:ro:qcow2")], false, &[], &[]).unwrap(),
            vec!["--disk".to_string(), format!("{spec}:qcow2:ro")]
        );
        assert!(parse_disk("/d/new:qcow2:create=1G").is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn parse_disk_keeps_interior_colons_in_path() {
        // A colon that isn't a recognized trailing option stays part of the path.
        let d = parse_disk("/weird:dir/disk.raw").unwrap();
        assert_eq!(d.path, PathBuf::from("/weird:dir/disk.raw"));
        assert!(!d.read_only);
        // …but with a recognized suffix, only that suffix is stripped.
        let d = parse_disk("/weird:dir/disk.raw:ro").unwrap();
        assert_eq!(d.path, PathBuf::from("/weird:dir/disk.raw"));
        assert!(d.read_only);
    }

    #[test]
    fn parse_disk_rejects_dupes_and_empty() {
        assert!(parse_disk(":ro").is_err()); // empty path
        assert!(parse_disk("/d/a.raw:ro:ro").is_err());
        assert!(parse_disk("/d/a.raw:create=1G:create=2G").is_err());
        assert!(parse_disk("/d/a.raw:create=notasize").is_err());
    }

    #[test]
    fn disk_size_units() {
        assert_eq!(parse_disk_size("512").unwrap(), 512);
        assert_eq!(parse_disk_size("100K").unwrap(), 100 * 1024);
        assert_eq!(parse_disk_size("512M").unwrap(), 512 * 1024 * 1024);
        assert_eq!(parse_disk_size("50G").unwrap(), 50 * 1024 * 1024 * 1024);
        assert_eq!(
            parse_disk_size("2T").unwrap(),
            2 * 1024 * 1024 * 1024 * 1024
        );
        assert_eq!(parse_disk_size(" 1g ").unwrap(), 1024 * 1024 * 1024);
        assert!(parse_disk_size("0").is_err());
        assert!(parse_disk_size("xx").is_err());
        assert!(parse_disk_size("").is_err());
    }

    #[test]
    fn create_disk_image_is_sparse_and_idempotent() {
        let dir = std::env::temp_dir().join(format!("limina-disktest-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("new.raw");
        let _ = std::fs::remove_file(&p);

        // Creates a file of the requested size…
        create_disk_image(&p, 64 * 1024 * 1024).unwrap();
        assert_eq!(std::fs::metadata(&p).unwrap().len(), 64 * 1024 * 1024);
        // …and validates as a regular file.
        vmlib::preflight::validate_disk_path(&p).unwrap();
        // Idempotent at the same size.
        create_disk_image(&p, 64 * 1024 * 1024).unwrap();
        // Refuses a different size rather than clobbering.
        assert!(create_disk_image(&p, 32 * 1024 * 1024).is_err());

        std::fs::remove_file(&p).ok();
        // A path that doesn't exist fails validation with the create hint.
        assert!(vmlib::preflight::validate_disk_path(&p).is_err());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn build_disk_args_orders_disks_then_cdroms_folds_ro_and_dedups() {
        let dir = std::env::temp_dir().join(format!("limina-cdromtest-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let data = dir.join("data.raw");
        let iso = dir.join("media.iso");
        std::fs::write(&data, b"x").unwrap();
        std::fs::write(&iso, b"y").unwrap();
        let ds = data.to_str().unwrap().to_string();

        // A data disk + a --cdrom: the cdrom is appended after, read-only.
        let args = build_disk_args(
            std::slice::from_ref(&ds),
            false,
            std::slice::from_ref(&iso),
            &[],
        )
        .unwrap();
        assert_eq!(
            args,
            vec![
                "--disk".to_string(),
                path_arg(&data).unwrap(),
                "--disk".to_string(),
                format!("{}:ro", path_arg(&iso).unwrap()),
            ]
        );

        // With an order that puts the CD first, the worker gets it first; a drive the order
        // leaves out follows those it names.
        use vmlib::start_order::Drive;
        let cd_first = [
            "--disk".to_string(),
            format!("{}:ro", path_arg(&iso).unwrap()),
            "--disk".to_string(),
            path_arg(&data).unwrap(),
        ];
        for order in [
            &[Drive::Cdrom(0), Drive::Disk(0)][..],
            &[Drive::Cdrom(0)][..],
        ] {
            let args = build_disk_args(
                std::slice::from_ref(&ds),
                false,
                std::slice::from_ref(&iso),
                order,
            )
            .unwrap();
            assert_eq!(args, cd_first);
        }

        // `--read-only` folds `:ro` into the FIRST disk only.
        let args = build_disk_args(std::slice::from_ref(&ds), true, &[], &[]).unwrap();
        assert_eq!(
            args,
            vec![
                "--disk".to_string(),
                format!("{}:ro", path_arg(&data).unwrap())
            ]
        );

        // A path given as both `--disk` and `--cdrom` (or twice) is rejected.
        assert!(
            build_disk_args(
                std::slice::from_ref(&ds),
                false,
                std::slice::from_ref(&data),
                &[]
            )
            .is_err()
        );

        // `:create=SIZE` makes a missing data disk, then forwards it read-write (no `:ro`).
        let made = dir.join("created.raw");
        let _ = std::fs::remove_file(&made);
        let spec = format!("{}:create=8M", made.to_str().unwrap());
        let args = build_disk_args(std::slice::from_ref(&spec), false, &[], &[]).unwrap();
        assert_eq!(args, vec!["--disk".to_string(), path_arg(&made).unwrap()]);
        assert_eq!(std::fs::metadata(&made).unwrap().len(), 8 * 1024 * 1024);

        std::fs::remove_dir_all(&dir).ok();
    }

    /// Modifier normalization is ON by default; `--no-normalize-modifiers` opts out; the two
    /// flags override each other last-wins. Parses real argv through clap so the
    /// `overrides_with` wiring is exercised (not just the boolean expression). `--window` is
    /// required for the windowed path but the policy parses regardless, so argv stays minimal.
    fn swap_for(extra: &[&str]) -> bool {
        let mut argv = vec!["limina"];
        argv.extend_from_slice(extra);
        Cli::try_parse_from(argv)
            .expect("parsing normalization flags")
            .normalize_modifiers_enabled()
    }

    /// A definition + empty overrides must map onto the exact `Cli` the equivalent
    /// flat invocation would produce — the definition layer is policy, not mechanism.
    #[test]
    fn definition_maps_onto_the_flat_cli() {
        use crate::vmlib::bundle::VmBundle;
        use crate::vmlib::schema::*;

        let bundle = VmBundle::new("/lib/Fedora.liminavm");
        let cfg = VmConfig {
            config_version: CONFIG_VERSION,
            identity: Identity {
                name: Some("Workstation".into()),
                uuid: "3f2c1e9a-0000-4000-8000-000000000001".into(),
                created: "t".into(),
                colour: None,
            },
            hardware: Hardware {
                cpus: 6,
                memory: Memory("8G".into()),
                ..Hardware::default()
            },
            disks: vec![
                DiskEntry {
                    path: "disks/root.raw".into(),
                    ro: false,
                    format: None,
                },
                DiskEntry {
                    path: "/elsewhere/data.raw".into(),
                    ro: true,
                    format: None,
                },
            ],
            cdroms: vec![CdromEntry {
                path: "media.iso".into(),
            }],
            networks: vec![NetworkEntry {
                mode: NetMode::Nat,
                mac: "5a:00:00:00:00:01".into(),
                ssh_port: 2299,
                uplink: None,
            }],
            network_off: None,
            shares: vec![ShareEntry {
                name: Some("Projects".into()),
                path: "/Users/x/Projects".into(),
                ro: true,
            }],
            boot: BootCfg {
                firmware: Some("fw/KRUN_EFI.fd".into()),
                logo: None,
                order: Vec::new(),
            },
            display: DisplayCfg {
                window: false,
                gpu: GpuMode::Software2d,
                resolution: DisplayResolution::Fixed(1600, 1000),
                on_window_close: vmlib::schema::WindowCloseAction::Suspend,
                hidpi: true,
                notch: vmlib::schema::NotchPolicy::Extend,
                edge_resistance: 0.0,
                metal_transport: true,
                video_encode: true,
            },
            input: InputCfg {
                normalize_modifiers: false,
            },
            power: PowerCfg::default(),
        };

        let cli = cli_from_definition(&cfg, &bundle, &StartOverrides::default()).unwrap();
        let oem_strings = |snd, snd_short_steps| {
            let mut cfg = cfg.clone();
            cfg.hardware.snd = snd;
            cfg.hardware.snd_short_steps = snd_short_steps;
            let cli = cli_from_definition(&cfg, &bundle, &StartOverrides::default()).unwrap();
            cli.smbios_oem_string
        };
        assert_eq!(oem_strings(true, true), [guest_sound::oem_string()]);
        assert!(oem_strings(true, false).is_empty());
        assert!(oem_strings(false, true).is_empty());
        assert_eq!(cli.cpus, 6);
        assert_eq!(
            cli.on_host_sleep.as_deref(),
            Some("s2idle"),
            "the default [power] policy must reach the worker flag"
        );
        assert_eq!(cli.ram_mib, 8192, "the max is what libkrun allocates");
        assert_eq!(
            cli.memory.as_deref(),
            Some("1024..8192"),
            "managed VMs always boot dynamic, floored at 1 GiB"
        );
        assert_eq!(
            cli.disk,
            vec![
                "/lib/Fedora.liminavm/disks/root.raw".to_string(),
                "/elsewhere/data.raw:ro".to_string(),
            ],
            "bundle-relative resolved, order preserved, ro suffixed"
        );
        assert_eq!(
            cli.cdrom,
            vec![PathBuf::from("/lib/Fedora.liminavm/media.iso")]
        );
        assert_eq!(cli.share, vec!["Projects=/Users/x/Projects:ro".to_string()]);
        assert!(cli.net);
        assert_eq!(cli.ssh_port, Some(2299));
        assert_eq!(
            cli.net_mac.as_deref(),
            Some("5a:00:00:00:00:01"),
            "the persistent per-VM MAC reaches the worker"
        );
        assert!(!cli.window);
        assert!(cli.gpu_software_2d);
        // A software-2D GPU has no 3D device for the transport to extend.
        assert!(!cli.gpu_metal);
        assert!(
            !cli.video_encode,
            "nor for the encoder, which is reached through one"
        );
        assert_eq!(
            cli.gpu_cache_key.as_deref(),
            Some(std::path::Path::new(
                "/lib/Fedora.liminavm/pipeline-cache.key"
            )),
            "a managed VM keeps one pipeline-cache key, in its bundle"
        );
        assert_eq!(
            cli.gpu_shader_cache,
            vmlib::bundle::shader_cache_dir("3f2c1e9a-0000-4000-8000-000000000001"),
            "a managed VM keeps its own host shader cache, keyed by its uuid"
        );
        assert!(cli.gpu_shader_cache.is_some());
        assert_eq!(
            cli.ipa_granule,
            vmlib::schema::IpaGranule::FourK,
            "a definition that says nothing gets the granule every guest can use"
        );
        assert_eq!(
            cli.firmware,
            Some(PathBuf::from("/lib/Fedora.liminavm/fw/KRUN_EFI.fd"))
        );
        assert!(
            !cli.normalize_modifiers_enabled(),
            "the definition's normalize_modifiers=false wins"
        );
        assert!(
            cli.usb_enabled(),
            "USB is on by default (like snd/battery) — the definition's default reaches the flag"
        );
        assert!(
            cli.fingerprint_enabled(),
            "the fingerprint reader is on by default; runtime still gates it on a Touch ID sensor"
        );
        assert!(
            cli.fido_enabled(),
            "the FIDO authenticator is on by default; runtime still gates it on a Secure Enclave"
        );
        assert_eq!(cli.shutdown_grace_secs, 20, "flat default");
        assert_eq!(cli.window_title.as_deref(), Some("Workstation"));
        assert_eq!(
            fingerprint_vm_label(cli.window_title.as_deref()),
            "Workstation"
        );
        assert_eq!(cli.display_resolution, DisplayResolution::Fixed(1600, 1000));
        assert_eq!(
            cli.window_state_file, None,
            "a headless start carries no window state"
        );
        assert!(cli.cmd.is_none());
    }

    /// The display mode flows definition → Cli (override wins), and a windowed managed
    /// start carries the bundle's state.toml path so the window can remember its frame.
    #[test]
    fn display_resolution_flows_from_definition_and_overrides() {
        use crate::vmlib::bundle::VmBundle;
        use crate::vmlib::schema::*;

        let bundle = VmBundle::new("/lib/vm.liminavm");
        let mut cfg = VmConfig {
            config_version: CONFIG_VERSION,
            identity: Identity {
                name: None,
                uuid: "u".into(),
                created: "t".into(),
                colour: None,
            },
            hardware: Hardware::default(),
            disks: vec![],
            cdroms: vec![],
            networks: vec![],
            network_off: None,
            shares: vec![],
            boot: BootCfg::default(),
            display: DisplayCfg::default(), // window = true, resolution = host
            input: InputCfg::default(),
            power: PowerCfg::default(),
        };

        let cli = cli_from_definition(&cfg, &bundle, &StartOverrides::default()).unwrap();
        assert_eq!(cli.window_title.as_deref(), Some("vm"));
        assert_eq!(
            cli.display_resolution,
            DisplayResolution::Host,
            "match-host is the default"
        );
        assert_eq!(
            cli.window_state_file,
            Some(PathBuf::from("/lib/vm.liminavm/state.toml")),
            "windowed managed starts persist window state in the bundle"
        );

        cfg.display.resolution = DisplayResolution::Dynamic;
        let ov = StartOverrides {
            display_resolution: Some(DisplayResolution::Fixed(1024, 768)),
            ..Default::default()
        };
        let cli = cli_from_definition(&cfg, &bundle, &ov).unwrap();
        assert_eq!(
            cli.display_resolution,
            DisplayResolution::Fixed(1024, 768),
            "the one-shot override beats the definition"
        );
    }

    /// The boot resolution per display mode: host follows the screen (fallback on a
    /// screen-less host), dynamic follows the remembered window (fallback on first boot),
    /// fixed is verbatim.
    #[test]
    fn initial_display_size_derivation() {
        use crate::vmlib::schema::DisplayResolution::*;

        let screen = Some((1728, 1117));
        let remembered = Some((1400, 900));
        let fallback = (1280, 800);

        assert_eq!(
            initial_display_size(Host, remembered, screen, fallback),
            (1728, 1117),
            "host mode ignores the remembered content size"
        );
        assert_eq!(initial_display_size(Host, None, None, fallback), fallback);
        assert_eq!(
            initial_display_size(Dynamic, remembered, screen, fallback),
            (1400, 900)
        );
        assert_eq!(
            initial_display_size(Dynamic, None, screen, fallback),
            fallback
        );
        assert_eq!(
            initial_display_size(Fixed(1920, 1080), remembered, screen, fallback),
            (1920, 1080)
        );
    }

    #[test]
    fn start_overrides_beat_the_definition() {
        use crate::vmlib::bundle::VmBundle;
        use crate::vmlib::schema::*;

        let bundle = VmBundle::new("/lib/vm.liminavm");
        let cfg = VmConfig {
            config_version: CONFIG_VERSION,
            identity: Identity {
                name: None,
                uuid: "u".into(),
                created: "t".into(),
                colour: None,
            },
            hardware: Hardware::default(), // cpus 4, 4G max
            disks: vec![],
            cdroms: vec![],
            networks: vec![NetworkEntry {
                mode: NetMode::Nat,
                mac: "m".into(),
                ssh_port: 0,
                uplink: None,
            }],
            network_off: None,
            shares: vec![],
            boot: BootCfg::default(),
            display: DisplayCfg::default(), // window = true
            input: InputCfg::default(),
            power: PowerCfg::default(),
        };

        let ov = StartOverrides {
            no_window: true,
            cpus: Some(2),
            memory: Some("1G".into()),
            ssh_port: Some(2444),
            firmware: Some("/fw.fd".into()),
            shutdown_grace_secs: Some(5),
            ..Default::default()
        };
        let cli = cli_from_definition(&cfg, &bundle, &ov).unwrap();
        assert!(!cli.window, "--no-window override beats window=true");
        assert_eq!(cli.cpus, 2);
        assert_eq!(cli.ram_mib, 1024);
        assert_eq!(
            cli.memory.as_deref(),
            Some("1024..1024"),
            "a max at the floor degrades to a no-op range (room 0)"
        );
        assert_eq!(cli.ssh_port, Some(2444));
        assert_eq!(cli.firmware, Some(PathBuf::from("/fw.fd")));
        assert_eq!(cli.shutdown_grace_secs, 5);

        // An ssh-port override without any [[network]] is an error, not silence.
        let mut no_net = cfg.clone();
        no_net.networks.clear();
        let ov = StartOverrides {
            ssh_port: Some(2444),
            ..Default::default()
        };
        assert!(cli_from_definition(&no_net, &bundle, &ov).is_err());
    }

    /// `[hardware] input` gives a headless managed VM the input devices `limina input` needs;
    /// `start --input` does it for one run. A windowed VM has them regardless, and the setting
    /// reaches only the headless supervisor path (`supervisor::run`), so it cannot change a
    /// windowed VM's device set.
    #[test]
    fn headless_input_flows_from_definition_and_override() {
        use crate::vmlib::bundle::VmBundle;
        use crate::vmlib::schema::*;

        let bundle = VmBundle::new("/lib/vm.liminavm");
        let mut cfg = VmConfig {
            config_version: CONFIG_VERSION,
            identity: Identity {
                name: None,
                uuid: "u".into(),
                created: "t".into(),
                colour: None,
            },
            hardware: Hardware::default(),
            disks: vec![],
            cdroms: vec![],
            networks: vec![],
            network_off: None,
            shares: vec![],
            boot: BootCfg::default(),
            display: DisplayCfg {
                window: false,
                ..DisplayCfg::default()
            },
            input: InputCfg::default(),
            power: PowerCfg::default(),
        };

        let cli = cli_from_definition(&cfg, &bundle, &StartOverrides::default()).unwrap();
        assert!(!cli.input, "no input devices unless the definition asks");

        let ov = StartOverrides {
            input: true,
            ..Default::default()
        };
        let cli = cli_from_definition(&cfg, &bundle, &ov).unwrap();
        assert!(cli.input, "`start --input` adds them for this run");
        assert!(
            cfg_with_overrides(&cfg, &ov).hardware.input,
            "pre-flight sees the run's devices"
        );

        cfg.hardware.input = true;
        let cli = cli_from_definition(&cfg, &bundle, &StartOverrides::default()).unwrap();
        assert!(cli.input, "the definition's input = true reaches the flag");
        assert!(!cli.window);

        // Windowed: the window's own devices, whatever the setting says.
        cfg.display.window = true;
        let cli = cli_from_definition(&cfg, &bundle, &StartOverrides::default()).unwrap();
        assert!(cli.window);

        let parsed = Cli::try_parse_from(["limina", "start", "fedora", "--input"]).unwrap();
        match parsed.cmd {
            Some(Cmd::Start(a)) => assert!(a.overrides.input),
            other => panic!("expected start, got {other:?}"),
        }
    }

    #[test]
    fn subcommands_parse_and_flat_cli_is_untouched() {
        // Flat invocation (the harness shape) still parses with no subcommand.
        let cli = Cli::try_parse_from(["limina", "--window", "--cpus", "2"]).unwrap();
        assert!(cli.cmd.is_none());
        assert!(cli.window);
        assert_eq!(cli.cpus, 2);

        // start with overrides.
        let cli = Cli::try_parse_from(["limina", "start", "fedora", "--cpus", "2", "--no-window"])
            .unwrap();
        match cli.cmd {
            Some(Cmd::Start(a)) => {
                assert_eq!(a.vm, "fedora");
                assert_eq!(a.overrides.cpus, Some(2));
                assert!(a.overrides.no_window);
                assert!(!a.overrides.window);
            }
            other => panic!("expected start, got {other:?}"),
        }

        // create with an import.
        let cli = Cli::try_parse_from([
            "limina", "create", "dev", "--disk", "/i/f.raw", "--memory", "8G",
        ])
        .unwrap();
        match cli.cmd {
            Some(Cmd::Create(a)) => {
                assert_eq!(a.name, "dev");
                assert_eq!(a.disk, Some(PathBuf::from("/i/f.raw")));
                assert_eq!(a.memory, "8G");
                assert!(!a.in_place);
                assert_eq!(a.ssh_port, 0);
            }
            other => panic!("expected create, got {other:?}"),
        }

        // --in-place requires --disk.
        assert!(Cli::try_parse_from(["limina", "create", "dev", "--in-place"]).is_err());

        // A blank disk + ISO (the OS-install shape); --blank and --disk conflict.
        let cli = Cli::try_parse_from([
            "limina", "create", "inst", "--blank", "40G", "--cdrom", "/i/f.iso",
        ])
        .unwrap();
        match cli.cmd {
            Some(Cmd::Create(a)) => {
                assert_eq!(a.blank.as_deref(), Some("40G"));
                assert_eq!(a.cdrom, Some(PathBuf::from("/i/f.iso")));
                assert!(a.disk.is_none());
            }
            other => panic!("expected create, got {other:?}"),
        }
        assert!(
            Cli::try_parse_from(["limina", "create", "x", "--blank", "1G", "--disk", "/d.raw"])
                .is_err()
        );

        // stop/rm/ls/center parse.
        assert!(matches!(
            Cli::try_parse_from(["limina", "stop", "dev", "--force"])
                .unwrap()
                .cmd,
            Some(Cmd::Stop(StopArgs { force: true, .. }))
        ));
        assert!(matches!(
            Cli::try_parse_from(["limina", "rm", "dev"]).unwrap().cmd,
            Some(Cmd::Rm(RmArgs { force: false, .. }))
        ));
        assert!(matches!(
            Cli::try_parse_from(["limina", "ls"]).unwrap().cmd,
            Some(Cmd::Ls)
        ));
        assert!(matches!(
            Cli::try_parse_from(["limina", "center"]).unwrap().cmd,
            Some(Cmd::Center)
        ));
    }

    #[test]
    fn modifier_normalization_is_default_on_with_opt_out() {
        // Default: ON (PC-style muscle memory out of the box).
        assert!(swap_for(&[]), "normalization should default ON");
        assert!(swap_for(&["--normalize-modifiers"]));
        // Opt-out turns it off.
        assert!(
            !swap_for(&["--no-normalize-modifiers"]),
            "--no-normalize-modifiers should disable"
        );
        // Both given → last one on the line wins (clap overrides_with).
        assert!(
            !swap_for(&["--normalize-modifiers", "--no-normalize-modifiers"]),
            "last flag (--no) wins"
        );
        assert!(
            swap_for(&["--no-normalize-modifiers", "--normalize-modifiers"]),
            "last flag (--normalize) wins"
        );
    }

    /// The USB controller and fingerprint reader are ON by default (like snd/battery), with
    /// `--no-usb` / `--no-fingerprint` opt-outs that override the positive flag last-wins. Parses
    /// real argv so the `overrides_with` wiring is exercised.
    #[test]
    fn usb_fingerprint_and_fido_are_default_on_with_opt_out() {
        let parse = |extra: &[&str]| {
            let mut argv = vec!["limina"];
            argv.extend_from_slice(extra);
            Cli::try_parse_from(argv).expect("parsing usb/fingerprint/fido flags")
        };

        // Bare invocation: all three on out of the box.
        let c = parse(&[]);
        assert!(c.usb_enabled(), "USB should default ON");
        assert!(c.fingerprint_enabled(), "fingerprint should default ON");
        assert!(c.fido_enabled(), "FIDO should default ON");

        // Opt-outs turn each off independently.
        assert!(!parse(&["--no-usb"]).usb_enabled(), "--no-usb disables");
        assert!(
            !parse(&["--no-fingerprint"]).fingerprint_enabled(),
            "--no-fingerprint disables"
        );
        assert!(!parse(&["--no-fido"]).fido_enabled(), "--no-fido disables");

        // --no-usb leaves the fingerprint flag on (though run_vm skips the reader without USB);
        // the two knobs are orthogonal at parse time.
        assert!(parse(&["--no-usb"]).fingerprint_enabled());
        // FIDO is likewise orthogonal, and stays that way at RUNTIME too: its uhid transport rides
        // the agent, not the controller, so --no-usb must not take passkeys with it.
        assert!(parse(&["--no-usb"]).fido_enabled());
        // And --no-fido leaves the controller alone — the fingerprint reader is a separate surface.
        assert!(parse(&["--no-fido"]).usb_enabled());
        assert!(parse(&["--no-fido"]).fingerprint_enabled());

        // Last flag on the line wins (clap overrides_with).
        assert!(
            !parse(&["--usb", "--no-usb"]).usb_enabled(),
            "last flag (--no-usb) wins"
        );
        assert!(
            parse(&["--no-usb", "--usb"]).usb_enabled(),
            "last flag (--usb) wins"
        );
        assert!(
            !parse(&["--fido", "--no-fido"]).fido_enabled(),
            "last flag (--no-fido) wins"
        );
        assert!(
            parse(&["--no-fido", "--fido"]).fido_enabled(),
            "last flag (--fido) wins"
        );
    }

    /// The unattended-lifecycle surface: `--detach [--log]` on the flat CLI, `stop --timeout`,
    /// and `reset`, each naming a VM the way `debug` and `ssh-port` do.
    #[test]
    fn lifecycle_verbs_parse() {
        let cli = Cli::try_parse_from(["limina", "--disk", "/v/a.raw", "--detach"]).unwrap();
        assert!(cli.cmd.is_none() && cli.detach && cli.log.is_none());
        let cli =
            Cli::try_parse_from(["limina", "--disk", "d", "--detach", "--log", "/l"]).unwrap();
        assert_eq!(cli.log, Some(PathBuf::from("/l")));
        // --log means nothing without --detach: a foreground run logs to its own stderr.
        assert!(Cli::try_parse_from(["limina", "--disk", "d", "--log", "/l"]).is_err());

        match Cli::try_parse_from(["limina", "stop", "/v/a.raw", "--timeout", "5"])
            .unwrap()
            .cmd
        {
            Some(Cmd::Stop(a)) => {
                assert_eq!((a.vm.as_str(), a.force, a.timeout), ("/v/a.raw", false, 5));
            }
            other => panic!("expected stop, got {other:?}"),
        }
        match Cli::try_parse_from(["limina", "reset", "4242"])
            .unwrap()
            .cmd
        {
            Some(Cmd::Reset(a)) => assert_eq!(a.vm, "4242"),
            other => panic!("expected reset, got {other:?}"),
        }
        assert!(Cli::try_parse_from(["limina", "reset"]).is_err());
    }

    /// A pid given to `stop` is only signalled when it is a limina supervisor.
    #[test]
    fn stop_refuses_a_pid_that_is_not_limina() {
        let err = flat_stop_target("1").unwrap_err().to_string();
        assert!(err.contains("not a running limina supervisor"), "{err}");
        let err = flat_stop_target("no-such-vm").unwrap_err().to_string();
        assert!(err.contains("not a VM name"), "{err}");
    }
}
