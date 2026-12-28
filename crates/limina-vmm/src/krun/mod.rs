// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! The limina ⇄ libkrun facade.
//!
//! This module is the *one* place that translates limina's typed [`VmSpec`] into
//! libkrun's `VmResources` plus the devices to attach, and drives the microVM. It
//! deliberately reimplements the orchestration that libkrun's own `VmmBuilder` does
//! internally, so that all coupling to libkrun's *internal* Rust API is concentrated
//! here — an upstream rebase that changes `VmResources`/`build_microvm` touches this
//! module and nothing else (architecture decision D2.1).

mod battery;
mod connections;
mod console;
mod display_update;
mod lease;
mod lookups;
pub(crate) mod metal_ext;
mod netd;
mod switch;
mod uplink;

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, anyhow};
use crossbeam_channel::unbounded;
use devices::display::{DisplayInfo, DisplayInfoEdid, EdidIdentity, EdidParams};
use devices::virtio::block::{DiskFormat, SyncMode};
use devices::virtio::gpu::timing::TimingPage;
use devices::virtio::net::backend::ExternalBackend;
use devices::virtio::net::vmnet::{Vmnet, VmnetConfig, VmnetMode as KrunVmnetMode, VmnetSubnet};
use devices::virtio::{
    BalloonControlHandle, BlockMediaHandle, DisplayResizeHandle, MemControlHandle,
    RendererCallbacks,
};
use krun_lib::vmm;
use krun_lib::{
    BalloonDevice, BlockDevice, DeviceManager, FsDevice, GpuCapset, GpuDevice, I2cBatteryDevice,
    InputDevice, MmioDeviceManager, NetDevice, NetFlags, RngDevice, SndDevice, TsiFlags,
    VirtioMemDevice, VsockDevice,
};
use limina_display::{CaptureConfig, CaptureDisplay, WindowConfig, WindowDisplay};
use limina_displayctl::DisplayCommand;
use limina_launch::connect::ListenAt;
use polly::event_manager::EventManager;
use vmm::resources::VmResources;
use vmm::vmm_config::external_kernel::{ExternalKernel, KernelFormat};
use vmm::vmm_config::firmware::FirmwareConfig;
use vmm::vmm_config::machine_config::VmConfig;

use self::display_update::{display_update_from, timing_grid_from};
use crate::config::{
    BootSource, DiskSpec, DisplaySink, DisplaySpec, FsShare, InputSpec, KernelSpec, NetBackend,
    NetSpec, VmSpec, VmnetMode, VsockSpec,
};
use connections::Connections;

/// The subnet every limina VM on vmnet shared asks for, so they share one network. Left to itself,
/// vmnet shared mode takes 192.168.64.0/24, which Apple's `container` also claims for its default
/// network; when InternetSharing sees the two claim one subnet it deletes the bridge a running VM is
/// on, and every interface attached afterwards fails and is never cleaned up. Also clear of
/// limina-netd's 192.168.127.0/24, vmnet host-only's 192.168.128.0/24, and Lima's and Colima's
/// 192.168.105 and .106.
const SHARED_SUBNET: VmnetSubnet = VmnetSubnet {
    gateway: std::net::Ipv4Addr::new(192, 168, 223, 1),
    dhcp_end: std::net::Ipv4Addr::new(192, 168, 223, 254),
    mask: std::net::Ipv4Addr::new(255, 255, 255, 0),
};

/// Standard libkrun guest CID.
const GUEST_CID: u32 = 3;

// virtio-net feature bits (mirrors libkrun's C-API `NET_FEATURE_*` so we don't depend on
// private consts).
const NET_FEATURE_CSUM: u32 = 1 << 0;
const NET_FEATURE_GUEST_CSUM: u32 = 1 << 1;
const NET_FEATURE_GUEST_TSO4: u32 = 1 << 7;
const NET_FEATURE_GUEST_TSO6: u32 = 1 << 8;
const NET_FEATURE_HOST_TSO4: u32 = 1 << 11;
const NET_FEATURE_HOST_TSO6: u32 = 1 << 12;

/// virtio-net offload features for a vmnet NIC: checksum and TCP segmentation both ways, IPv6
/// included, since vmnet's one TSO switch covers both directions and both families. No UFO:
/// vmnet does not take it.
const NET_VMNET_FEATURES: u32 = NET_FEATURE_CSUM
    | NET_FEATURE_GUEST_CSUM
    | NET_FEATURE_GUEST_TSO4
    | NET_FEATURE_GUEST_TSO6
    | NET_FEATURE_HOST_TSO4
    | NET_FEATURE_HOST_TSO6;

/// virtio-net offload features for a NIC on limina-netd: vmnet's, so a NIC can move between the
/// two. netd takes the guest's large segments whole and never sends any of its own, which a guest
/// that takes them does not mind.
const NET_NETD_FEATURES: u32 = NET_VMNET_FEATURES;

/// Guest MAC for a NIC the supervisor names none for: the well-known vfkit/krunkit MAC. netd
/// leases its one guest address to whichever MAC asks; on vmnet, where every guest of the host
/// shares a segment, the supervisor always names one. (`5a` = locally administered, unicast.)
const NET_GUEST_MAC: [u8; 6] = [0x5a, 0x94, 0xef, 0xe4, 0x0c, 0xee];

// virglrenderer init flag bits (see docs/graphics.md §2).
const VIRGLRENDERER_USE_EGL: u32 = 1 << 0;
#[allow(dead_code)]
const VIRGLRENDERER_THREAD_SYNC: u32 = 1 << 1;
const VIRGLRENDERER_USE_SURFACELESS: u32 = 1 << 3;
const VIRGLRENDERER_USE_GLES: u32 = 1 << 4;
const VIRGLRENDERER_VENUS: u32 = 1 << 6;
const VIRGLRENDERER_NO_VIRGL: u32 = 1 << 7;
#[allow(dead_code)]
const VIRGLRENDERER_USE_ASYNC_FENCE_CB: u32 = 1 << 8;
const VIRGLRENDERER_RENDER_SERVER: u32 = 1 << 9;
const VIRGLRENDERER_USE_VIDEO: u32 = 1 << 11;

/// virgl_flags for the **coexist** virtio-gpu (tier-2, the default): venus (Vulkan) **and** vrend
/// (GL via zink-on-KosmicKrisp) on top of the unconditional software-2D scanout.
///
/// `VENUS | USE_EGL | USE_GLES | USE_SURFACELESS | THREAD_SYNC | ASYNC_FENCE_CB | RENDER_SERVER`:
/// - `VENUS` (0x40): Vulkan passthrough (enhanced/16k tier) → KosmicKrisp → Metal.
/// - `USE_EGL` (0x1) + `USE_SURFACELESS` (0x8) + `USE_GLES` (0x10): bring up vrend's own surfaceless
///   EGL winsys → **zink-on-KK** → Metal, giving accelerated **GL** for the stock-4k baseline via
///   virgl's copy model (no `hv_vm_map`, so immune to the 16k/4k page wall). GLES (not desktop GL):
///   on macOS epoxy routes desktop-GL calls to Apple's system OpenGL framework (→ glFlush crash with
///   no CGL context); GLES dlopens `libGLESv2` → resolves to our zink-on-KK Mesa. Guest GL is
///   unaffected — virglrenderer translates guest GL → host GLES. (Proven: `spikes/virgl-zink-kk`.)
///   `NO_VIRGL` (0x80) was historically forced ON because Apple Silicon has no host GL; zink-on-KK
///   removes that constraint, so it's now OFF and vrend is enabled.
/// - `RENDER_SERVER` (0x200): our virglrenderer is built with `render-server-mode=thread`; 1.3.0
///   only initializes Venus when this is set (`proxy_renderer_init` is gated on it).
/// - `THREAD_SYNC` (0x2) + `ASYNC_FENCE_CB` (0x100): the render-server model retires venus fences
///   ASYNCHRONOUSLY (fence eventfd + sync thread → `write_context_fence` → rutabaga → guest IRQ);
///   without them the guest hangs forever in `glFinish`/`vkQueueWaitIdle`.
///
/// - `USE_VIDEO` (0x800): hardware video decode. The guest's own `virtio_gpu_drv_video.so` — which
///   stock Fedora already ships — talks VA-API over the virgl command stream to a host backend;
///   ours is VideoToolbox (virglrs `src/videotoolbox.rs`), since upstream implements only libva.
///   Costs nothing on a Mac without silicon for a codec: the backend then advertises no video caps
///   and the guest driver reports no profiles, i.e. software decode, so there is nothing to gate.
///
/// The software-2D path still serves all 2D/scanout commands (unconditional); venus + vrend add 3D
/// contexts on top. Two-tier safety: if renderer init fails, libkrun degrades to software-2D.
/// Override at runtime with `LIMINA_VIRGL_FLAGS` (e.g. for experiments).
const GPU_COEXIST_FLAGS: u32 = VIRGLRENDERER_VENUS
    | VIRGLRENDERER_USE_EGL
    | VIRGLRENDERER_USE_GLES
    | VIRGLRENDERER_USE_SURFACELESS
    | VIRGLRENDERER_THREAD_SYNC
    | VIRGLRENDERER_USE_ASYNC_FENCE_CB
    | VIRGLRENDERER_RENDER_SERVER
    | VIRGLRENDERER_USE_VIDEO;

/// The virtio devices of one VM, in the order they are attached.
///
/// The order is load-bearing: the attach order assigns each device its MMIO window and IRQ, the
/// guest binds its drivers to those, and a snapshot records them and refuses to restore into a
/// machine where they moved. It is the order libkrun's builder used before devices became
/// caller-supplied — balloon, battery, sound, RNG, console, GPU, input, shares, disks, vsock,
/// network — so a VM keeps its layout, and a snapshot taken before that change still restores.
pub type Devices = MmioDeviceManager<'static>;

/// Translate a [`VmSpec`] into a libkrun [`VmResources`] and the [`Devices`] to attach. No VM is
/// started yet. The NIC's connections are noted in `connections`.
fn build_resources(
    spec: &VmSpec,
    connections: Option<&Arc<Connections>>,
) -> Result<(VmResources, Devices)> {
    let mut vmr = VmResources::default();

    vmr.set_vm_config(&VmConfig {
        vcpu_count: Some(spec.cpus),
        mem_size_mib: Some(spec.ram_mib),
        ht_enabled: Some(false),
        cpu_template: None,
    })
    .map_err(|e| anyhow!("set_vm_config: {e:?}"))?;

    // A guest reset (PSCI SYSTEM_RESET) ends the worker with the code the supervisor relaunches
    // on (`limina::supervisor::WORKER_EXIT_REBOOT`), never a clean power-off's 0. Set here rather
    // than left to libkrun's default, which is a platform's to choose and upstream's is 0.
    vmr.reset_exit_code = Some(vmm::FC_EXIT_CODE_REBOOT);

    // Stage-2 granule. Left alone unless asked: the host default is the host page size, and a
    // guest whose own pages are that size or larger never notices. A 4 KiB-page guest does --
    // its virtio-gpu host-visible blobs land on 4 KiB-granular guest addresses that a 16 KiB
    // granule cannot express, and hv_vm_map refuses them (spikes/hv-ipa-granule/).
    vmr.ipa_granule = spec.ipa_granule.map(|g| match g {
        crate::config::IpaGranule::FourK => vmm::resources::IpaGranule::FourK,
        crate::config::IpaGranule::SixteenK => vmm::resources::IpaGranule::SixteenK,
    });

    vmr.guest_ram_blocks = spec
        .guest_ram_blocks
        .clone()
        .map(vmm::resources::BlockLayout::new)
        .transpose()
        .map_err(|e| anyhow!("guest RAM block layout: {e}"))?;

    // Nested virtualization: HVF only offers EL2 on M3 and later, and asking for it elsewhere
    // fails deep in VM creation with a generic error, so check up front.
    if spec.nested_virt {
        anyhow::ensure!(
            krun_lib::check_nested_virt(),
            "--nested-virt: this host's Hypervisor.framework does not support EL2 (needs M3+, macOS 15+)"
        );
        vmr.nested_enabled = true;
    }

    match &spec.boot {
        // EFI boot: load the firmware image; the guest boots its own kernel off the
        // disk's ESP (Payload::Firmware). No bundled kernel, no root_disk_remount.
        BootSource::Firmware(path) => {
            vmr.set_firmware_config(FirmwareConfig { path: path.clone() });
        }
        // Direct kernel boot (Payload::ExternalKernel): our own raw Image + initramfs.
        BootSource::Kernel(kernel) => set_external_kernel(&mut vmr, kernel)?,
    }

    // SMBIOS Type 11 OEM strings. Left `None` when empty: libkrun then writes no Type 11
    // structure at all, so a guest that asked for nothing sees exactly the SMBIOS it always did.
    if !spec.smbios_oem_strings.is_empty() {
        vmr.smbios_oem_strings = Some(spec.smbios_oem_strings.clone());
    }

    let blocks = spec
        .disks
        .iter()
        .map(block_device)
        .collect::<Result<Vec<_>>>()?;

    let shares = spec
        .shares
        .iter()
        .map(fs_device)
        .collect::<Result<Vec<_>>>()?;

    let vsock = spec.vsock.as_ref().map(vsock_device).transpose()?;

    let gpu = spec
        .display
        .as_ref()
        .map(|display| gpu_device(display, &spec.disks))
        .transpose()?;

    // The USB HID keyboard gadget is built here, before the input devices, because the key
    // router that decides where a keystroke goes is interposed as those are registered — but
    // it is cold-plugged *after* the other gadgets below, so adding it does not renumber the
    // ports an existing snapshot was captured with.
    let mut usb_keyboard = None;
    let mut inputs = Vec::new();
    if let Some(input) = &spec.input {
        let hid_sink = spec.usb.then(|| {
            let (gadget, sink) = crate::usb_kbd::build();
            usb_keyboard = Some(gadget);
            sink
        });
        inputs = input_devices(input, hid_sink);
    }

    let net = spec
        .net
        .as_ref()
        .map(|net| net_device(net, connections))
        .transpose()?;
    if net.is_some() {
        // `KRUN_DHCP=1` drives libkrun's *own* guest init (the L1/krun-guest path). A stock
        // Fedora guest ignores it and runs DHCP via NetworkManager against vmnet's or netd's
        // DHCP server either way.
        let epilog = vmr.kernel_cmdline.epilog.get_or_insert_with(String::new);
        if !epilog.is_empty() {
            epilog.push(' ');
        }
        epilog.push_str("KRUN_DHCP=1");
    }

    if let Some(console) = &spec.console {
        console::attach(&mut vmr, console).context("attaching serial console")?;
    } else {
        console::attach_dropped(&mut vmr);
    }

    // Host battery mirror (virtio-i2c SBS battery): only when asked AND the host
    // actually has a battery to mirror (or the fake hook is set) — a desktop Mac
    // attaches nothing and the guest correctly shows no battery.
    let battery = if spec.battery
        && let Some(provider) = battery::provider()
    {
        log::info!("battery: mirroring the host battery into the guest");
        Some(I2cBatteryDevice::new(provider))
    } else {
        None
    };

    // One virtio-console device carries the data console (hvc0) and the named agent ports, so
    // the ports land after hvc0 in a fixed order and the guest's topology is the same on every
    // launch.
    let mut console_ports = console::Ports::default();
    if let Some(vc) = &spec.virtio_console {
        console_ports
            .virtio(vc)
            .context("attaching virtio-console")?;
    }

    // M12: the named `com.redhat.spice.0` port that starts a stock guest's spice-vdagent.
    // The supervisor holds the other end and speaks the protocol (crate::vdagent); we only
    // put the device on the bus. Always present when the supervisor made a port for it, so
    // the guest's device topology does not depend on how the VM was launched.
    if let Some(fd) = spec.spice_fd {
        console_ports.spice(fd);
    }

    // The named `org.qemu.guest_agent.0` port that starts a stock guest's qemu-guest-agent
    // (udev-triggered on the port name, exactly like the spice one above). Attached after
    // the spice port so the port order — and therefore the guest's device topology — is the
    // same on every launch.
    if let Some(fd) = spec.qga_fd {
        console_ports.qga(fd);
    }

    // The named `org.limina.debug.0` port a guest reads the host build from (the supervisor
    // answers on the other end). Last, after qga, for the same fixed-order reason.
    if let Some(fd) = spec.debug_port_fd {
        console_ports.debug(fd);
    }
    let console = console_ports
        .build()
        .context("building the virtio-console device")?;

    let balloon = BalloonDevice::new()
        .map_err(|e| anyhow!("balloon: {e:?}"))?
        .free_page_reporting(spec.free_page_reporting)
        .deflate_on_oom(spec.deflate_on_oom);
    // Native virtio-snd audio device (device ID 25). On by default; the guest's stock
    // virtio_snd driver binds it and exposes an ALSA card with no guest components.
    let snd = spec.snd.then(|| {
        // Mic capture is opt-in (default off, privacy).
        let mut snd = SndDevice::new().capture(spec.mic);
        // Tell the supervisor when the guest's playback stream comes and goes, so it can
        // announce the VM to macOS as a media player while the guest holds the audio device
        // open. Only possible with a window: the control socketpair is the supervisor's, and a
        // headless VM has no media session to hold.
        if let Some(DisplaySink::Window { control_fd, .. }) = spec.display.as_ref().map(|d| &d.sink)
        {
            if let Some(cb) = crate::audio_state::control_writer(*control_fd) {
                snd = snd.pcm_state_callback(cb);
            }
            if let Some(cb) = crate::audio_state::audibility_writer(*control_fd) {
                snd = snd.pcm_audibility_callback(crate::audio_state::PAUSE_SILENCE, cb);
            }
        }
        snd
    });
    // Emulated xHCI USB controller (opt-in, default off). A stock guest binds it via
    // its own xhci-plat driver and enumerates any cold-plugged device models.
    vmr.usb = spec.usb;
    vmr.cpufreq = spec.cpufreq;
    vmr.little_vcpus = spec.little_vcpus;
    vmr.tpm = spec.tpm;
    vmr.tpm_state = spec.tpm_state.clone();
    // The install's CA is opened only for a TPM that lacks the certificate: once per TPM.
    vmr.tpm_ek_certifier = Some(std::sync::Arc::new(|point: &[u8]| {
        crate::tpm_ek::EkCa::open_or_create(&crate::tpm_ek::ca_dir())?.certify(point)
    }));
    vmr.efi_vars = spec.efi_vars.clone();
    vmr.boot_menu = spec.boot_menu;
    vmr.boot_disc = spec.boot_disc;
    if let Some(path) = &spec.boot_logo {
        vmr.boot_logo = Some(
            std::fs::read(path).with_context(|| format!("reading boot logo {}", path.display()))?,
        );
    }
    vmr.acpi_enabled = spec.acpi;
    vmr.acpi_spcr = spec.acpi_spcr;
    // Like the SPCR, for the ACPI machine: the device tree's `stdout-path` already gives a
    // device-tree guest a serial console beside the display.
    vmr.extra_bootargs = spec.extra_bootargs.clone().filter(|_| spec.acpi);
    // Test hook (not a user feature): with --usb, LIMINA_USB_MOCK selects a cold-plugged
    // mock gadget so a stock guest enumerates a device. `enum` (or the legacy `1`) is the
    // vendor-specific enumeration-only mock; `hid` is the full-speed HID echo gadget that
    // exercises the non-EP0 (interrupt IN/OUT) data path. The real gadgets (FIDO HID,
    // fingerprint reader) land in later waves.
    if spec.usb {
        match std::env::var("LIMINA_USB_MOCK").ok().as_deref() {
            Some("hid") => {
                vmr.usb_devices
                    .push(std::sync::Arc::new(devices::usb::HidMockDevice::new()));
                log::info!("USB: cold-plugging the HID echo mock (LIMINA_USB_MOCK=hid)");
            }
            Some("enum") | Some("1") => {
                vmr.usb_devices
                    .push(std::sync::Arc::new(devices::usb::MockUsbDevice::new()));
                log::info!("USB: cold-plugging the enumeration mock (LIMINA_USB_MOCK=enum)");
            }
            Some(other) => {
                log::warn!("USB: unknown LIMINA_USB_MOCK={other:?}; no mock attached");
            }
            None => {}
        }
        // Real FIDO authenticator gadget (M14 Stage C): the supervisor gates this on a usable
        // Secure Enclave + passkey store, so if it handed us a socket we cold-plug the gadget
        // and bridge CTAPHID to the supervisor's authenticator. Additive: it coexists with any
        // mock above and with the agent/uhid path (a guest with both gets both transports).
        if let Some(socket) = &spec.fido_socket {
            match crate::fido_usb::build(socket) {
                Ok(gadget) => {
                    vmr.usb_devices.push(gadget);
                    log::info!("USB: cold-plugging the FIDO authenticator gadget ({socket})");
                }
                Err(e) => log::warn!("USB: FIDO gadget disabled: {e:#}"),
            }
        }
        // Fingerprint reader gadget (M14 wave 3): the supervisor gates this on a usable Touch ID
        // sensor + template store, so if it handed us a socket we cold-plug the elanmoc identity and
        // bridge its bulk protocol to the supervisor. Additive: coexists with the FIDO gadget and any
        // mock above (a guest can have both a FIDO key and a fingerprint reader).
        if let Some(socket) = &spec.moc_socket {
            match crate::moc_usb::build(socket) {
                Ok(gadget) => {
                    vmr.usb_devices.push(gadget);
                    log::info!("USB: cold-plugging the fingerprint reader gadget ({socket})");
                }
                Err(e) => log::warn!("USB: fingerprint gadget disabled: {e:#}"),
            }
        }
        // The HID keyboard gadget (built above with the input devices, so the key router
        // could be interposed there). Last, so it takes a port after the gadgets that
        // predate it rather than renumbering them.
        if let Some(gadget) = usb_keyboard {
            vmr.usb_devices.push(gadget);
            log::info!(
                "USB: cold-plugging the HID keyboard gadget (the pre-virtio-input keyboard)"
            );
        }
    }

    let mut devices = Devices::new();
    devices.add(balloon);
    if let Some(mib) = spec.virtio_mem_mib {
        devices.add(VirtioMemDevice::new((mib << 20) as usize));
    }
    if let Some(battery) = battery {
        devices.add(battery);
    }
    if let Some(snd) = snd {
        devices.add(snd);
    }
    devices.add(RngDevice::new().map_err(|e| anyhow!("rng: {e:?}"))?);
    if let Some(console) = console {
        devices.add(console);
    }
    if let Some(gpu) = gpu {
        devices.add(gpu);
    }
    for input in inputs {
        devices.add(input);
    }
    for share in shares {
        devices.add(share);
    }
    for block in blocks {
        devices.add(block);
    }
    if let Some(vsock) = vsock {
        devices.add(vsock);
    }
    if let Some(net) = net {
        devices.add(net);
    }

    Ok((vmr, devices))
}

/// Attach a virtio-gpu display at the requested mode, with the chosen host sink (PNG capture
/// oracle or shared-IOSurface window). Selects the GPU mode: the coexist device by default
/// (software-2D 2D/scanout + Venus 3D, degrading to software-2D if venus init fails), or
/// software-2D-only when forced via `--gpu-software-2d`.
/// Pad an ASCII name into the EDID product-name descriptor's fixed 13 bytes.
fn edid_name(text: &str) -> [u8; 13] {
    let mut out = [b' '; 13];
    let bytes = text.as_bytes();
    let n = bytes.len().min(12);
    out[..n].copy_from_slice(&bytes[..n]);
    out[n] = 0x0A;
    out
}

/// The monitor identity the guest boots with, before anything pushes a real one.
///
/// A guest compositor keys its remembered per-monitor configuration on vendor/product/serial,
/// so the identity is not cosmetic: it decides *whose* remembered scale and layout this VM
/// picks up. Left unset, every guest boots as libkrun's anonymous `RHT`/`krun-display`/serial 1
/// — one name shared by every VM on the machine and baked into any image captured with a seated
/// session, so a remembered scale recorded once is inherited by every VM afterwards. Measured:
/// the L2 golden carries a monitors.xml pinning scale 2 to exactly that identity, which outranks
/// whatever density the EDID claims and is why a 2560x1440 desktop seated at 2x.
///
/// The serial is derived from the boot disk, so it is stable across boots of one VM — a
/// compositor that remembers this monitor finds it again next time — and distinct between VMs,
/// so neither inherits the other's configuration.
///
/// A windowed boot replaces this with the host screen's identity on the first poll after a
/// frame. This is what the display has until then, and the only identity a boot with no window
/// ever gets. Non-windowed boots are the odd ones for limina — which is exactly why they must
/// not sit in a state a windowed boot never reaches.
fn boot_identity(disks: &[DiskSpec]) -> EdidIdentity {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    match disks.first() {
        Some(disk) => disk.path.hash(&mut hasher),
        // No disk is a direct-kernel boot; every such VM on this host shares one identity, which
        // is still better than sharing one with every VM that ever ran.
        None => "limina-diskless".hash(&mut hasher),
    }
    EdidIdentity {
        manufacturer: *b"LMN",
        product_id: 0x4C56,
        // Non-zero, and the low bits carry the entropy.
        serial: (hasher.finish() as u32) | 1,
        product_name: edid_name("limina"),
        serial_string: None,
    }
}

fn gpu_device(display: &DisplaySpec, disks: &[DiskSpec]) -> Result<GpuDevice> {
    // Power-user escape hatch: LIMINA_VIRGL_FLAGS=0x.. forces a specific renderer flag set
    // (and thus the renderer/coexist path) without recompiling — for experiments/sweeps. libkrun
    // adjusts two sets: VENUS always runs the render server, and NO_VIRGL without VENUS leaves no
    // capset, which is the software-2D device.
    let virgl_override = std::env::var("LIMINA_VIRGL_FLAGS").ok().and_then(|s| {
        let s = s.trim();
        s.strip_prefix("0x")
            .map(|h| u32::from_str_radix(h, 16))
            .unwrap_or_else(|| s.parse::<u32>())
            .ok()
    });
    // GPU mode (precedence: env override > --gpu-software-2d > default coexist):
    //  - coexist (DEFAULT): software-2D serves 2D/scanout, a VENUS|NO_VIRGL rutabaga adds 3D.
    //    If venus init fails, libkrun degrades to software-2D (no panic), so making this the
    //    default is safe — the enhancement is additive and self-degrading.
    //  - --gpu-software-2d: force software-2D only (the 2D capture oracle; the local-Terminal
    //    GPU-init hang, which graceful degradation can't catch because it's a block not an error).
    let (software_2d, flags) = match (virgl_override, display.software_2d) {
        (Some(f), _) => (false, f),
        (None, true) => (true, GPU_COEXIST_FLAGS), // flags unused when software_2d (no rutabaga)
        (None, false) => (false, GPU_COEXIST_FLAGS),
    };
    // Multisampling on the GL tier loses the host Vulkan device: a WebGL context created with
    // {antialias:true} — which is also what a bare getContext('webgl') gives, since the spec
    // defaults it true — takes a GPU address fault within a couple of frames, and the same page
    // with {antialias:false} runs indefinitely (spikes/webgl-msaa/RESULTS.md). Until that is
    // understood, do not tell the guest multisampling exists: it then reports antialias:false to
    // the page, which is the spec's own degradation and what every browser already handles.
    // Set VREND_MAX_SAMPLES yourself (to 4, say) to put it back for testing.
    if std::env::var_os("VREND_MAX_SAMPLES").is_none() {
        // SAFETY: single-threaded here — this runs during VM construction, before any renderer
        // thread exists, and virglrenderer reads the variable once when it fills its caps.
        unsafe { std::env::set_var("VREND_MAX_SAMPLES", "1") };
    }
    // A guest shader that runs a few tens of milliseconds without yielding is stopped by macOS's
    // GPU watchdog, and every such stop restarts the host's GPU for every application on it.
    // KosmicKrisp survives the hang and zink counts it against the guest context that caused it
    // (spikes/timer-query-hang): a context may cause two, after which it is reset and vrend
    // refuses it; once the VM has caused four, any further hang resets its context at once, until
    // an hour passes with no hang (zink's ZINK_HANG_FORGIVE_S default) and the count starts over.
    // Set ZINK_HANG_LIMIT / ZINK_HANG_BUDGET / ZINK_HANG_FORGIVE_S yourself to change that.
    for (var, value) in [("ZINK_HANG_LIMIT", "2"), ("ZINK_HANG_BUDGET", "4")] {
        if std::env::var_os(var).is_none() {
            // SAFETY: as for VREND_MAX_SAMPLES above -- before any renderer thread exists, and
            // zink reads these once when it creates its screen.
            unsafe { std::env::set_var(var, value) };
        }
    }
    log::info!(
        "virtio-gpu virgl_flags = {flags:#x}, software_2d = {software_2d} (coexist = {}), \
         vrend max_samples ceiling = {}",
        !software_2d,
        std::env::var("VREND_MAX_SAMPLES").unwrap_or_else(|_| "unset".into())
    );
    // Slot 0 is the display the guest boots on. The rest of the pool exists only so a display
    // can be *added* later without rebuilding the device — `num_scanouts` is config-space state
    // read once by the driver — so they boot disconnected: the guest sees the connectors, reports
    // them unplugged, and hands us a slot to fill whenever limina pushes an identity and connects
    // it. A pool of 1 produces exactly the device we shipped before this existed.
    let identity = boot_identity(disks);
    let mut slot0 = DisplayInfo::new(display.width, display.height);
    slot0.edid = DisplayInfoEdid::Generated(EdidParams {
        identity: Some(identity),
        ..EdidParams::default()
    });
    let mut displays = vec![slot0];
    for _ in 1..display.pool {
        let mut spare = DisplayInfo::new(display.width, display.height);
        spare.enabled = false;
        displays.push(spare);
    }
    log::info!(
        "virtio-gpu displays: {} scanout(s), slot 0 connected at {}x{} as LMN/limina serial \
         {:#010x}",
        display.pool,
        display.width,
        display.height,
        identity.serial
    );

    let mut gpu = GpuDevice::new(gpu_capsets(flags))
        .map_err(|e| anyhow!("virtio-gpu: {e:?}"))?
        .virglrenderer_flags(flags & !GPU_NAMED_FLAGS)
        .software_2d(software_2d);
    gpu.set_use_egl(flags & VIRGLRENDERER_USE_EGL != 0);
    gpu.set_use_gles(flags & VIRGLRENDERER_USE_GLES != 0);
    gpu.set_use_surfaceless(flags & VIRGLRENDERER_USE_SURFACELESS != 0);
    gpu.set_render_server(flags & VIRGLRENDERER_RENDER_SERVER != 0);
    match &display.sink {
        DisplaySink::CapturePng(png_path) => gpu.set_display_backend(CaptureDisplay {
            config: CaptureConfig {
                png_path: png_path.clone(),
            },
            displays,
        }),
        DisplaySink::Window {
            control_fd,
            surface_port_name,
        } => gpu.set_display_backend(WindowDisplay {
            config: WindowConfig {
                control_fd: *control_fd,
                surface_port_name: surface_port_name.clone(),
            },
            displays,
        }),
    }
    let gpu = gpu.renderer_callbacks(renderer_callbacks(&display.sink));
    // A key that cannot be read or made costs the guest its warm caches, never the boot.
    let gpu = match display
        .pipeline_cache_key
        .as_deref()
        .map(crate::pipeline_cache_key::load_or_create)
    {
        Some(Ok(key)) => gpu.pipeline_cache_key(key),
        Some(Err(e)) => {
            log::warn!("virtio-gpu: no pipeline-cache key, guest caches start cold: {e:#}");
            gpu
        }
        None => gpu,
    };
    Ok(match (software_2d, metal_ext::start(display.metal)) {
        (false, Some(ext)) => gpu.extension(ext, metal_ext::ARENA_WINDOW),
        _ => gpu,
    })
}

/// What the renderer tells this process of, for a guest shown in a window. A capture has no
/// supervisor to hand a surface to, and reads the frames itself.
fn renderer_callbacks(sink: &DisplaySink) -> RendererCallbacks {
    let DisplaySink::Window {
        control_fd,
        surface_port_name,
    } = sink
    else {
        return RendererCallbacks::default();
    };
    RendererCallbacks {
        // The renderer mints the accelerated tiers' surfaces itself, so it gets its own way to
        // hand them to the supervisor (the sw2d ring uses the WindowConfig).
        publisher: surface_port_name
            .as_deref()
            .and_then(crate::surface_publisher::to_supervisor),
        // The Metal transport's scanouts are shown as copies this process blits.
        copier: Some(crate::scanout_copier::blitter()),
        // Whether the guest is decoding video, for the supervisor's keep-the-display-awake policy.
        decode_observer: crate::video_state::reporter(*control_fd),
    }
}

/// The bits [`GpuDevice`] takes as capsets or named options rather than as raw renderer flags.
const GPU_NAMED_FLAGS: u32 = VIRGLRENDERER_VENUS
    | VIRGLRENDERER_NO_VIRGL
    | VIRGLRENDERER_USE_EGL
    | VIRGLRENDERER_USE_GLES
    | VIRGLRENDERER_USE_SURFACELESS
    | VIRGLRENDERER_RENDER_SERVER;

/// The capsets a renderer flag set backs: venus for `VENUS`, virgl and virgl2 unless `NO_VIRGL`.
/// Only these are advertised, so the guest never probes a context the renderer cannot serve.
fn gpu_capsets(flags: u32) -> GpuCapset {
    let mut capsets = GpuCapset::empty();
    if flags & VIRGLRENDERER_VENUS != 0 {
        capsets |= GpuCapset::VENUS;
    }
    if flags & VIRGLRENDERER_NO_VIRGL == 0 {
        capsets |= GpuCapset::VIRGL;
    }
    capsets
}

/// Attach a virtio-keyboard and a virtio-absolute-pointer, plus the optional relative mouse
/// and multitouch touchpad. Each reads evdev events the
/// supervisor writes (as 8-byte datagrams) to an inherited socket fd; we register the
/// native Rust backends (D2.1) on those fds. Each is named `input<n>` in attach order.
///
/// With the USB controller present, a HID keyboard gadget is cold-plugged alongside and the
/// key router is interposed on the keyboard socket, so keys still reach the guest in the
/// window where it has no `virtio_input` driver — a stock encrypted-root guest cannot answer
/// its own LUKS prompt otherwise (`docs/design/usb-hid-keyboard.md`).
fn input_devices(
    input: &InputSpec,
    hid_sink: Option<limina_input::router::HidReportSink>,
) -> Vec<InputDevice> {
    log::info!(
        "virtio-input: keyboard fd={}, pointer fd={}, rel-pointer fd={}, touchpad fd={} ({:?})",
        input.kbd_fd,
        input.ptr_fd,
        input.rel_ptr_fd,
        input.touchpad_fd,
        input.touchpad_geometry
    );
    use limina_input::backends;
    let mut devices = vec![
        InputDevice::new(backends::keyboard(input.kbd_fd, hid_sink)),
        InputDevice::new(backends::pointer(input.ptr_fd)),
    ];
    // The relative-pointer (mouse) device for capture mode is optional (M8).
    if input.rel_ptr_fd >= 0 {
        devices.push(InputDevice::new(backends::rel_pointer(input.rel_ptr_fd)));
    }
    if input.touchpad_fd >= 0 {
        devices.push(InputDevice::new(backends::touchpad(
            input.touchpad_fd,
            input.touchpad_geometry,
        )));
    }
    devices
}

/// Configure a direct kernel boot (raw aarch64 `Image` + optional cpio initramfs).
///
/// libkrun loads the Image at `0x8000_0000`, the initramfs just below the FDT, and
/// passes our cmdline through the device tree. `initramfs_size` must be the real file
/// size — libkrun reserves guest RAM for it from that figure.
fn set_external_kernel(vmr: &mut VmResources, kernel: &KernelSpec) -> Result<()> {
    let initramfs_size = match &kernel.initramfs {
        Some(path) => std::fs::metadata(path)
            .with_context(|| format!("stat initramfs {path:?}"))?
            .len(),
        None => 0,
    };

    vmr.external_kernel = Some(ExternalKernel {
        path: kernel.image.clone(),
        format: KernelFormat::Raw,
        initramfs_path: kernel.initramfs.clone(),
        initramfs_size,
        cmdline: kernel.cmdline.clone(),
    });

    Ok(())
}

/// Share a host directory into the guest over virtio-fs. A `/dev/root`-tagged share
/// becomes the guest root (paired with `rootfstype=virtiofs` on the cmdline).
fn fs_device(share: &FsShare) -> Result<FsDevice<'static>> {
    if share.read_only {
        FsDevice::new_read_only(&share.tag, &share.path)
    } else {
        FsDevice::new(&share.tag, &share.path)
    }
    .map_err(|e| anyhow!("virtio-fs share {:?}: {e:?}", share.tag))
}

/// Wire a vsock device so the guest agent can reach the host. `listen = false` means
/// the host listens on `socket_path` and the guest connects to `CID_HOST(2):port`;
/// libkrun bridges the two.
fn vsock_device(vsock: &VsockSpec) -> Result<VsockDevice> {
    let mut device = VsockDevice::new(GUEST_CID.into(), TsiFlags::empty())
        .map_err(|e| anyhow!("vsock: {e:?}"))?;
    device.add_unix_port(vsock.port, &vsock.socket_path, false);
    if let Some((port, path)) = &vsock.bench {
        anyhow::ensure!(
            *port != vsock.port,
            "LIMINA_VSOCK_BENCH port {port} is the control plane's"
        );
        log::warn!("vsock: bench port {port} bridged to {path:?} (LIMINA_VSOCK_BENCH)");
        device.add_unix_port(*port, path, false);
    }
    // Our guests take the time over the control plane; none listens on libkrun's timesync
    // port, so its per-minute datagram only ever came back as a reset.
    Ok(device.timesync(false))
}

/// Attach the guest's NIC. Every backend connects lazily, when the guest activates the device
/// during boot: a vmnet interface started in this process, a limina-netd this process spawns, or
/// both under the switch. Each is read on the way for the guest's lease ([`lease`]), which the
/// control link reports to the supervisor, and for its `connections`.
fn net_device(net: &NetSpec, connections: Option<&Arc<Connections>>) -> Result<NetDevice> {
    let mac = net.mac.unwrap_or(NET_GUEST_MAC);
    let lease = lease::Lease::new(mac);
    let read = |build: ExternalBackend| {
        let build = match connections {
            Some(conns) => connections::noted(build, conns.clone()),
            None => build,
        };
        lease::observed(build, lease.clone())
    };
    let serve = |forwards: Option<Arc<netd::Forwards>>, switch| -> Result<()> {
        if let Some(at) = net.control.clone() {
            netd::serve_control(at, forwards, switch, lease.clone())
                .context("listening for network control")?;
        }
        Ok(())
    };
    match &net.backend {
        NetBackend::Vmnet(mode) => {
            let config = VmnetConfig {
                mode: match mode {
                    VmnetMode::Shared => KrunVmnetMode::Shared,
                    VmnetMode::Host => KrunVmnetMode::Host,
                    VmnetMode::Bridged(_) => KrunVmnetMode::Bridged,
                },
                bridged_interface: match mode {
                    VmnetMode::Bridged(ifname) => Some(ifname.clone()),
                    _ => None,
                },
                subnet: matches!(mode, VmnetMode::Shared).then_some(SHARED_SUBNET),
            };
            serve(None, None)?;
            let build: ExternalBackend = Arc::new(move |features| {
                Vmnet::start(config.clone(), features).map(|v| {
                    Box::new(v) as Box<dyn devices::virtio::net::backend::NetBackend + Send>
                })
            });
            // vmnet hands over its own header, so the device's checksum flag has no say.
            NetDevice::new_external(
                "eth0",
                read(build),
                mac,
                NET_VMNET_FEATURES,
                NetFlags::empty(),
            )
            .map_err(|e| anyhow!("virtio-net (vmnet): {e:?}"))
        }
        NetBackend::Netd(spec) => {
            let exe = netd::netd_exe().context("locating limina-netd")?;
            anyhow::ensure!(exe.exists(), "limina-netd is not at {}", exe.display());
            let forwards = netd_forwards(spec)?;
            serve(Some(forwards.clone()), None)?;
            // netd sets each frame's header itself, so the device's checksum flag has no say.
            NetDevice::new_external(
                "eth0",
                read(netd::backend(exe, forwards)),
                mac,
                NET_NETD_FEATURES,
                NetFlags::empty(),
            )
            .map_err(|e| anyhow!("virtio-net (limina-netd): {e:?}"))
        }
        NetBackend::Auto(spec) => {
            let exe = netd::netd_exe().context("locating limina-netd")?;
            anyhow::ensure!(exe.exists(), "limina-netd is not at {}", exe.display());
            let forwards = netd_forwards(spec)?;
            let control = switch::SwitchControl::new(VmnetConfig {
                mode: KrunVmnetMode::Shared,
                bridged_interface: None,
                subnet: Some(SHARED_SUBNET),
            })
            .context("starting the network switch")?;
            serve(Some(forwards.clone()), Some(control.clone()))?;
            // vmnet and netd each set their frames' headers, so the device's flag has no say.
            let device = NetDevice::new_external(
                "eth0",
                read(switch::backend(exe, forwards, control.clone())),
                mac,
                NET_VMNET_FEATURES,
                NetFlags::empty(),
            )
            .map_err(|e| anyhow!("virtio-net (vmnet with limina-netd): {e:?}"))?;
            control.set_link(device.link());
            Ok(device)
        }
    }
}

/// A netd NIC's forwards, each bound now so a taken port fails before the boot.
fn netd_forwards(spec: &crate::config::NetdSpec) -> Result<Arc<netd::Forwards>> {
    let forwards = Arc::new(netd::Forwards::default());
    for &(host, guest_port) in &spec.forwards {
        forwards
            .add(host, guest_port)
            .with_context(|| format!("forwarding {host} to guest port {guest_port}"))?;
    }
    Ok(forwards)
}

/// Detect the disk image format by its magic, so a user needn't tag `--disk foo.qcow2` (M10
/// Phase 4). qcow2 files start with `"QFI\xfb"`; everything else we treat as raw — libkrun's only
/// other always-present format here. A short or unreadable file → raw (the safe default; libkrun
/// surfaces a genuine open failure later). Auto-detect supersedes the design's planned explicit
/// `:qcow2` suffix: it removes the silent-corruption footgun of opening a qcow2 as raw, and a real
/// qcow2 always carries the magic so detection is unambiguous.
fn detect_image_type(path: &std::path::Path) -> DiskFormat {
    use std::io::Read;
    const QCOW_MAGIC: [u8; 4] = [0x51, 0x46, 0x49, 0xfb]; // "QFI\xfb"
    let mut buf = [0u8; 4];
    match std::fs::File::open(path).and_then(|mut f| f.read_exact(&mut buf)) {
        Ok(()) if buf == QCOW_MAGIC => DiskFormat::Qcow2,
        _ => DiskFormat::Raw,
    }
}

/// A virtio-blk device on `disk`. libkrun picks write-back caching for an image file.
fn block_device(disk: &DiskSpec) -> Result<BlockDevice> {
    let format = if disk.qcow2 {
        DiskFormat::Qcow2
    } else {
        detect_image_type(&disk.path)
    };
    let mut device = BlockDevice::new(&disk.id, &disk.path, format)
        .map_err(|e| anyhow!("virtio-blk {}: {e:?}", disk.id))?;
    device.set_read_only(disk.read_only);
    // Found by its magic alone, a qcow2 header may be something the guest wrote on a raw disk, and
    // it can name any file on the host.
    device.set_open_referenced_files(disk.qcow2);
    device.set_sync_mode(SyncMode::Full);
    Ok(device)
}

/// Whether [`boot`] got as far as a VM whose guest may have run.
static VM_BUILT: AtomicBool = AtomicBool::new(false);

/// Whether the guest may have run in this process. Until it has, its disk is as it was.
pub fn vm_was_built() -> bool {
    VM_BUILT.load(Ordering::SeqCst)
}

/// Build and run the microVM. Blocks indefinitely running our own event loop.
///
/// On guest power-off, libkrun's `Vmm::stop` calls `libc::exit` and tears down this
/// process — which is exactly why the VMM runs as a dedicated worker rather than
/// in-process with the UI (decision D3). So on a clean shutdown this never returns;
/// it returns `Err` only on a build/run failure.
pub fn boot(spec: &VmSpec) -> Result<()> {
    // The guest's open connections, to end what a suspend cuts of them.
    let connections = match &spec.net {
        Some(net) if net.backend.nats() => Some(
            Connections::new(net.mac.unwrap_or(NET_GUEST_MAC))
                .context("noting the guest's connections")?,
        ),
        _ => None,
    };
    if let (Some(conns), Some(path)) = (&connections, &spec.restore_file) {
        conns.restore(path);
    }
    let (vmr, devices) =
        build_resources(spec, connections.as_ref()).context("building VmResources")?;

    // Guest shutdown eventfd + SIGTERM/SIGINT handlers (graceful power-off request).
    let shutdown_efd = crate::shutdown::install().context("installing shutdown handler")?;

    // Guest suspend eventfd + SIGUSR2 handler (M9 freeze trigger, stock tier): pulses the
    // GPIO KEY_SLEEP button so a stock guest's logind enters suspend-to-idle, no agent needed.
    let suspend_efd = crate::suspend::install().context("installing suspend handler")?;

    // Guest restart eventfd + SIGHUP handler: pulses the GPIO KEY_RESTART button so a stock
    // guest's logind reboots gracefully (worker exits 125 → supervisor relaunches a fresh worker).
    let restart_efd = crate::restart::install().context("installing restart handler")?;

    // Guest wake eventfd (M9 restore): pulses the GPIO KEY_WAKEUP (wakeup-source) button to bring a
    // suspended guest out of s2idle. Injected internally on restore; SIGWINCH is an out-of-band seam.
    let wake_efd = crate::wake::install().context("installing wake handler")?;

    let mut event_manager = EventManager::new().map_err(|e| anyhow!("EventManager::new: {e:?}"))?;
    // The worker channel carries virtio-gpu blob-mapping messages (macOS): the GPU
    // device asks the VMM to map host GPU memory into guest space. We service it on a
    // dedicated thread below, exactly as `krun_start_enter` does (required once the GPU
    // device exists; harmless otherwise).
    let (worker_tx, worker_rx) = unbounded();

    let boot = match &spec.boot {
        BootSource::Firmware(_) => "EFI firmware",
        BootSource::Kernel(_) => "direct kernel",
    };
    log::info!(
        "building microVM: {} vcpu(s), {} MiB, {} disk(s), {} share(s), display={}, boot={boot}",
        spec.cpus,
        spec.ram_mib,
        spec.disks.len(),
        spec.shares.len(),
        spec.display.is_some(),
    );
    let vmm = match vmm::builder::build_microvm(
        &vmr,
        &mut event_manager,
        Some(shutdown_efd),
        Some(suspend_efd),
        Some(restart_efd),
        Some(wake_efd),
        worker_tx,
        Box::new(devices),
        spec.restore_file.clone(),
    ) {
        Ok(vmm) => vmm,
        // libkrun has already logged how the devices differ, and that line must reach the log
        // before the exit. Nothing is running yet, so no other teardown is needed; the
        // distinct code tells the supervisor to keep the snapshot.
        Err(vmm::builder::StartMicrovmError::Internal(vmm::Error::RestoreRefused(_))) => {
            crate::exit_flushing_logs(crate::WORKER_EXIT_RESTORE_REFUSED)
        }
        // Any other failure to build a restoring VM is a snapshot this machine cannot take: other
        // vCPUs or memory than it was saved with, or a damaged file. The guest has not run, so
        // its disk is as the suspend left it and the snapshot is still good for a resume with
        // the hardware it was saved with: refuse, so the supervisor keeps it and the user is
        // told, rather than exiting as a crash that costs them the session.
        Err(e) if spec.restore_file.is_some() => {
            log::error!("restore refused: the snapshot cannot be restored into this VM: {e:?}");
            crate::exit_flushing_logs(crate::WORKER_EXIT_RESTORE_REFUSED)
        }
        Err(e) => return Err(anyhow!("build_microvm: {e:?}")),
    };
    // Before anything else that can fail: from here on the guest may be writing its disk, so a
    // snapshot restored above is spent whatever happens next.
    VM_BUILT.store(true, Ordering::SeqCst);
    if let Some(path) = &spec.restore_file {
        log::info!("restoring from snapshot {path:?}");
        if let Some(conns) = &connections {
            conns.restored(path);
        }
    }

    // Runtime display resize: if a control listener was requested, wire it to the live virtio-gpu
    // device's resize handle. This is a dedicated UNIX stream, decoupled from the present/ack
    // control channel on purpose (see docs/design/runtime-display-resize.md).
    if let Some(at) = spec
        .display
        .as_ref()
        .and_then(|d| d.control_socket.as_ref())
    {
        let timing = vmm.lock().unwrap().gpu_timing();
        match vmm.lock().unwrap().gpu_resize_handle() {
            Some(handle) => install_resize_listener(at.clone(), handle, timing)
                .context("installing the display-resize listener")?,
            None => log::error!(
                "display control requested but the GPU resize handle is unavailable; \
                 runtime display resize is disabled"
            ),
        }
    }

    // Runtime balloon control (M6 dynamic memory): if a control listener was requested, wire it to
    // the live virtio-balloon's control handle. A dedicated UNIX stream, mirroring the display
    // resize one. libkrun stays mechanism-only; the target policy lives in the supervisor.
    // The guest probes virtio-mem after its kernel boots, long after this, and plugs what it is
    // asked for then.
    if let Some(mib) = spec.virtio_mem_requested_mib
        && let Some(mem) = vmm.lock().unwrap().mem_control_handle()
    {
        let asked = mem.set_requested_size(mib << 20);
        log::info!(
            "virtio-mem: the guest is asked to plug {} MiB from boot",
            asked >> 20
        );
    }

    if let Some(at) = spec.balloon_control_socket.as_ref() {
        let vmm = vmm.lock().unwrap();
        match vmm.balloon_control_handle() {
            Some(handle) => install_balloon_listener(at.clone(), handle, vmm.mem_control_handle())
                .context("installing the balloon control listener")?,
            None => log::error!(
                "balloon control requested but the balloon control handle is unavailable; \
                 dynamic memory is disabled"
            ),
        }
    }

    if let Some(path) = spec.media_control_socket.as_ref() {
        let vmm = vmm.lock().unwrap();
        let drives: Vec<(String, BlockMediaHandle)> = spec
            .disks
            .iter()
            .filter(|disk| disk.read_only)
            .filter_map(|disk| Some((disk.id.clone(), vmm.block_media_handle(&disk.id)?)))
            .collect();
        install_media_listener(path, drives).context("installing the media control listener")?;
    }

    // VM snapshot trigger (M9 suspend/resume): when a snapshot path was requested, install the
    // SIGUSR1 handler + a trigger thread. On signal it locks the Vmm, quiesces the vCPUs, writes
    // the snapshot, and exits 126 ("snapshotted") — the supervisor reports the VM suspended and,
    // unlike a reboot, does NOT relaunch. `save_snapshot` self-quiesces (the per-vCPU Snapshot
    // event saves-then-parks each vCPU), so there is no pause first. None is needed, and one would
    // no longer hurt: a paused vCPU answers the Snapshot where it stands (it used to discard it
    // and time the save out). A FAILED save is now recoverable: the parked vCPUs are
    // resumed (`resume_parked_vcpus`) and the guest woken, so the VM lives on (only if that resume
    // itself fails is it fatal, exit 1).
    // The raw SIGUSR1 seam dumps a RUNNING (unquiesced) guest — an L1 test vehicle, never a
    // production path (a raw snapshot restores into subtle corruption; mistaking this seam for
    // the bracket manufactured a false wedge diagnosis once — task #20). Only installed when the
    // harness explicitly arms it, so a stray `kill -USR1` on a real worker is inert.
    let raw_seam_armed = std::env::var_os("LIMINA_RAW_SNAPSHOT_SEAM").is_some();
    if spec.snapshot_file.is_none() || !raw_seam_armed {
        // Inert means IGNORED: without a handler, SIGUSR1's default disposition TERMINATES
        // the process — a stray signal would kill the VM instead of doing nothing.
        unsafe { libc::signal(libc::SIGUSR1, libc::SIG_IGN) };
    }
    if let Some(path) = spec.snapshot_file.clone().filter(|_| raw_seam_armed) {
        let trigger = crate::snapshot::install().context("installing the snapshot trigger")?;
        let vmm_for_snapshot = vmm.clone();
        let connections = connections.clone();
        let snap_path = path.clone();
        std::thread::Builder::new()
            .name("snapshot-trigger".into())
            .spawn(move || {
                // Block until SIGUSR1 writes the trigger eventfd.
                if let Err(e) = trigger.read() {
                    log::error!("snapshot: trigger read failed: {e}; suspend disabled");
                    return;
                }
                log::info!("snapshot: SIGUSR1 received, capturing VM state to {snap_path:?}");
                let mut guard = vmm_for_snapshot.lock().unwrap();
                if let Some(conns) = &connections {
                    conns.save(&snap_path);
                }
                match guard.save_snapshot(&snap_path) {
                    Ok(()) => {
                        log::info!("snapshot: complete; exiting 126 (snapshotted)");
                        guard.stop(crate::WORKER_EXIT_SNAPSHOT); // runs exit observers, then libc::_exit — never returns
                    }
                    Err(e) => {
                        // Abort path: the vCPUs are parked (snapshot_vcpus). Resume them so the guest
                        // returns to execution instead of wedging, then inject the wake so a
                        // bracket-suspended guest comes back out of s2idle. Non-fatal — the VM lives on
                        // and the supervisor just sees the suspend request fail.
                        log::error!("snapshot: save failed: {e:?}; resuming the guest (abort, non-fatal)");
                        match guard.resume_parked_vcpus() {
                            Ok(()) => {
                                drop(guard);
                                crate::wake::guest(&vmm_for_snapshot);
                                log::warn!(
                                    "snapshot: aborted and guest resumed; suspend request failed"
                                );
                            }
                            Err(re) => {
                                log::error!(
                                    "snapshot: resume after failed save also failed: {re:?}; the guest \
                                     is wedged — exiting 1"
                                );
                                guard.stop(1);
                            }
                        }
                    }
                }
            })
            .map_err(|e| anyhow!("spawning the snapshot trigger thread: {e}"))?;
    }

    // M9.2 suspend bracket (the PRODUCTION suspend path) — armed whenever a snapshot path is
    // set, independent of the raw test seam above. On SIGTSTP: pulse the guest suspend
    // button, wait for the guest to s2idle-quiesce (every virtio device reset to INIT — the
    // `is_quiesced` oracle), then snapshot + exit 126. Unlike the raw SIGUSR1 path above it
    // NEVER snapshots a non-quiesced guest, so a restore always resumes cleanly. If the guest
    // never quiesces within the timeout (e.g. a virtiofs mount refuses s2idle), the bracket
    // wakes it back out of suspend and keeps the VM running — the supervisor sees no exit-126
    // and reports the suspend failed. See `crate::bracket` and docs/design/m9.2-*.md.
    if spec.snapshot_file.is_none() {
        // Unarmed workers must IGNORE SIGTSTP: its default disposition STOPS the process — a
        // stray relay would wedge the VM (same inert-not-fatal rule as SIGUSR1 above).
        unsafe { libc::signal(libc::SIGTSTP, libc::SIG_IGN) };
    }
    if let Some(path) = spec.snapshot_file.clone() {
        let bracket_path = path.clone();
        let trigger =
            crate::bracket::install().context("installing the suspend-bracket trigger")?;
        let vmm_for_bracket = vmm.clone();
        let connections = connections.clone();
        std::thread::Builder::new()
            .name("suspend-bracket".into())
            .spawn(move || loop {
                if let Err(e) = trigger.read() {
                    log::error!("bracket: trigger read failed: {e}; suspend bracket disabled");
                    return;
                }
                // LIMINA_BRACKET_NO_BUTTON: the caller already arranged the guest-side suspend
                // (e.g. the L2 test schedules `systemctl suspend` in-guest because a fresh seated
                // session can swallow the button). Pulsing the button TOO means the guest gets two
                // suspend requests; the one that lands after userspace freezes replays on resume
                // and re-suspends the restored guest into an unwakeable sleep (run-11 MMIO trace:
                // thaw renegotiates every device, then everything freezes back to 0).
                // LIMINA_BRACKET_NO_BUTTON: the caller already arranged the guest-side
                // suspend, so a second pulse would replay on resume (see QuiesceRequest).
                let pulse_button = std::env::var_os("LIMINA_BRACKET_NO_BUTTON").is_none();
                log::info!(
                    "bracket: SIGTSTP received; quiescing the guest (button pulse: {pulse_button})"
                );

                // Same sequence the host-sleep bracket runs — one implementation, this
                // caller's budgets AND this caller's bar. A snapshot's precondition is
                // devices at INIT; it does NOT need `Parked`, because `save_snapshot` ->
                // `snapshot_vcpus` parks every vCPU itself at a clean boundary. Only the
                // host-sleep bracket needs `Parked`, because there the guest keeps running
                // afterwards and must have classified the stop as suspend.
                // A restored seated session has taken 23.5 s to reach SYSTEM_SUSPEND (a fresh one
                // 11 s). The budget plus ABORT_GRACE stays under the supervisor's 60 s
                // SUSPEND_BRACKET_TIMEOUT, so the supervisor never gives up on a bracket that is
                // still deciding.
                const QUIESCE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(45);
                const ABORT_GRACE: std::time::Duration = std::time::Duration::from_secs(10);
                let outcome = crate::quiesce::quiesce_guest(
                    &vmm_for_bracket,
                    &crate::quiesce::QuiesceRequest {
                        pulse_button,
                        device_budget: QUIESCE_TIMEOUT,
                        park_budget: std::time::Duration::from_secs(8),
                        park_settle: std::time::Duration::from_millis(300),
                    },
                );

                if !outcome.allows_snapshot() {
                    let holdouts = vmm_for_bracket.lock().unwrap().quiesce_holdouts();
                    // "bracket: ABORTED" is a stable marker the L1 abort guard counts (once
                    // per SIGTSTP, to prove the bracket re-arms). Keep it verbatim and put
                    // any rewording in the prose that follows it.
                    log::warn!(
                        "bracket: ABORTED — guest did not quiesce within {QUIESCE_TIMEOUT:?} \
                         (holdouts: {holdouts:?}); aborting the suspend (VM lives on)"
                    );
                    // Not suspended, still running — so a guest that falls asleep late has to be
                    // woken once it is asleep, when the wake can land.
                    match crate::quiesce::watch_for_late_sleep(&vmm_for_bracket, ABORT_GRACE) {
                        crate::quiesce::LateSleep::Slept => log::info!(
                            "bracket: the guest finished suspending inside the {ABORT_GRACE:?} \
                             grace; waking it"
                        ),
                        crate::quiesce::LateSleep::Awake => log::info!(
                            "bracket: the guest is still awake after the {ABORT_GRACE:?} grace; \
                             sending the wake button"
                        ),
                    }
                    crate::wake::guest(&vmm_for_bracket);
                    continue; // re-arm: the next SIGTSTP gets a fresh bracket
                }

                log::info!("bracket: guest quiesced; capturing snapshot to {bracket_path:?}");
                if let Some(conns) = &connections {
                    conns.save(&bracket_path);
                }
                let mut guard = vmm_for_bracket.lock().unwrap();
                match guard.save_snapshot(&bracket_path) {
                    Ok(()) => {
                        log::info!("bracket: snapshot complete; exiting 126 (suspended)");
                        guard.stop(crate::WORKER_EXIT_SNAPSHOT); // exit observers, then libc::_exit — never returns
                    }
                    Err(e) => {
                        // Same abort as the raw path: the vCPUs were parked by save_snapshot; resume
                        // them and wake the guest so the VM lives on. Only a failed resume is fatal.
                        log::error!(
                            "bracket: save failed: {e:?}; resuming the guest (abort, non-fatal)"
                        );
                        match guard.resume_parked_vcpus() {
                            Ok(()) => {
                                drop(guard);
                                crate::wake::guest(&vmm_for_bracket);
                                log::warn!(
                                    "bracket: aborted and guest resumed; suspend request failed"
                                );
                            }
                            Err(re) => {
                                log::error!(
                                    "bracket: resume after failed save also failed: {re:?}; the \
                                     guest is wedged — exiting 1"
                                );
                                guard.stop(1);
                            }
                        }
                    }
                }
            })
            .map_err(|e| anyhow!("spawning the suspend-bracket thread: {e}"))?;
    }

    // Host-sleep integration (docs/design/host-sleep-s2idle.md §4): s2idle the guest around
    // host sleep so its own thaw restores the wall clock (0088 RTC) and its apps see an honest
    // suspend — and wake it on host wake, but only if WE put it to sleep. Works for any guest
    // with zero guest components; independent of the snapshot machinery above.
    if spec.host_sleep_s2idle {
        crate::power::start(vmm.clone());
    }

    // Start the GPU worker-message servicer when a display is attached (mirrors
    // krun_start_enter's `if gpu_virgl_flags.is_some()`). Without it, a guest blob map
    // would block the GPU worker forever waiting on a reply.
    if spec.display.is_some() {
        vmm::worker::start_worker_thread(vmm.clone(), worker_rx)
            .map_err(|e| anyhow!("start_worker_thread: {e:?}"))?;
    }
    log::info!("microVM running; entering event loop (SIGTERM/SIGINT → guest power-off)");

    // M9 restore: a suspended guest was snapshotted asleep, in s2idle or with its boot vCPU parked
    // in PSCI SYSTEM_SUSPEND (the snapshot carries that park and the restored vCPU re-enters it).
    // Inject the wake (KEY_WAKEUP) so it runs its own resume path and re-initialises its virtio
    // devices (the 0058 thaw ladder). The wake_efd is level-triggered, so the first event-loop
    // iteration below delivers it to the GPIO device, which wakes a SYSTEM_SUSPEND park and then
    // raises the line. The restored vCPUs may not be back in their parks yet: a SYSTEM_SUSPEND
    // park holds a wake that arrives first (`VcpuList::wake_system_suspended`), and an s2idle
    // guest's SPI stays pending in the restored GIC. Harmless if the snapshot was of a running
    // guest.
    if spec.restore_file.is_some() {
        // The raw pulse, not `wake::guest`: the GPIO device already does the system-suspend wake,
        // and the pulse is what an s2idle guest needs.
        log::info!("restore: injecting guest wake (KEY_WAKEUP) to resume from s2idle");
        crate::wake::pulse();
        // Display re-probe nudge. A restored guest's driver is long past its boot-time
        // connector probe, so nothing would ever make it re-issue GET_EDID into this fresh
        // device — and the first GET_EDID is what reports the firmware→OS handover the
        // supervisor's display table waits for (its "known gap": a fresh supervisor held the
        // restored guest to slot 0 until reboot). An empty update rides the runtime-resize
        // path: the GPU worker raises a display-event config-change, the woken guest re-reads
        // display info and re-reads every EDID, and the handover re-fires. Queued HERE, after
        // the GIC restore — an interrupt raised during device-state restore is wiped by the
        // GIC state restored after it (measured: the nudge from the GPU worker's staged-replay
        // branch never reached the guest).
        match vmm.lock().unwrap().gpu_resize_handle() {
            Some(handle) => {
                handle.update(devices::virtio::DisplayUpdate {
                    display_id: 0,
                    ..Default::default()
                });
            }
            None => log::warn!(
                "restore: no GPU resize handle; the display phase handover cannot be re-elicited"
            ),
        }
    }

    // Keep the Vmm alive for the lifetime of the event loop.
    let _vmm = vmm;
    loop {
        event_manager
            .run()
            .map_err(|e| anyhow!("event loop: {e:?}"))?;
    }
}

/// Listen (at a path or on the supervisor's link) for newline-delimited display commands for the live GPU
/// via `handle`: `resize <w> <h>` (display 0) and the general `display id=… …` form carrying
/// identity, mode list, refresh range and connection state. Each accepted connection is read to
/// EOF; both the supervisor and the test harness connect per command, so a migration cycle
/// arrives as two connections in order (see `limina::window::send_display_commands`).
/// Runs on a detached thread for the VMM's lifetime. The wire format lives in
/// `limina-displayctl`. See docs/design/runtime-display-resize.md and
/// docs/design/stable-edid-hotplug.md.
///
/// `vsync id=… …` states the host vsync grid for a display on the GPU extension's timing page
/// (`timing`, when the extension has one; otherwise the line is dropped and the guest keeps its own
/// timer). See docs/design/host-vblank.md.
fn install_resize_listener(
    at: ListenAt,
    handle: DisplayResizeHandle,
    timing: Option<Arc<TimingPage>>,
) -> Result<()> {
    use std::io::BufRead;

    let place = at.to_string();
    let listener = at
        .listen()
        .with_context(|| format!("listening for display control at {place}"))?;
    log::info!("display-resize: listening at {place}");
    std::thread::Builder::new()
        .name("display-resize".into())
        .spawn(move || {
            for stream in listener.incoming() {
                let stream = match stream {
                    Ok(s) => s,
                    Err(e) => {
                        log::error!("display-resize: accept failed: {e}");
                        continue;
                    }
                };
                for line in std::io::BufReader::new(stream).lines() {
                    let Ok(line) = line else { break };
                    match DisplayCommand::parse(&line) {
                        Some(DisplayCommand::Resize { width, height }) => {
                            log::info!("display-control: resize {width}x{height}");
                            handle.request(0, width, height);
                        }
                        Some(DisplayCommand::Display(control)) => {
                            log::info!("display-control: {control:?}");
                            handle.update(display_update_from(control));
                        }
                        Some(DisplayCommand::Vsync { display_id, grid }) => {
                            log::debug!("display-control: vsync {display_id} {grid:?}");
                            if let Some(timing) = &timing {
                                timing.set_grid(display_id, grid.map(timing_grid_from));
                            }
                        }
                        None => log::warn!("display-control: ignoring control line {line:?}"),
                    }
                }
            }
        })
        .context("spawning the display-resize listener thread")?;
    Ok(())
}

/// Listen (at a path or on the supervisor's link) for commands that drive the live virtio-balloon via `handle` (M6 dynamic
/// memory). Newline-delimited commands:
/// - `target <bytes>` → set the balloon target (rounded to 4 KiB pages); the guest inflates/deflates.
/// - `stats`          → reply `target=<bytes> actual=<bytes> reclaimed=<bytes>` (the last commanded
///   target, the guest's self-reported balloon size, and total reclaimed) on the same connection.
/// - `mem <bytes>`    → ask the guest to plug that much of the virtio-mem region, when there is one;
///   `stats` then also reports `mem_region`, `mem_requested`, `mem_plugged` and `mem_bound` (1
///   once the guest's driver has activated the device).
///
/// Runs on a detached thread for the VMM's lifetime; the supervisor policy and the test harness
/// connect to it. Mirrors [`install_resize_listener`].
fn install_balloon_listener(
    at: ListenAt,
    handle: BalloonControlHandle,
    mem: Option<MemControlHandle>,
) -> Result<()> {
    let place = at.to_string();
    let listener = at
        .listen()
        .with_context(|| format!("listening for balloon control at {place}"))?;
    log::info!("balloon: control listening at {place}");
    // The last commanded target (bytes), shared across connections so `stats` can report it.
    // Targets only ever arrive through this socket, so this is authoritative.
    let target_bytes = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    std::thread::Builder::new()
        .name("balloon-control".into())
        .spawn(move || {
            for stream in listener.incoming() {
                let stream = match stream {
                    Ok(s) => s,
                    Err(e) => {
                        log::error!("balloon: accept failed: {e}");
                        continue;
                    }
                };
                // One thread per connection: the supervisor's policy holds a long-lived connection,
                // so a single-threaded accept loop would block all other clients (e.g. a `stats`
                // query) behind it. Each connection is independent and cheap.
                let handle = handle.clone();
                let mem = mem.clone();
                let target_bytes = target_bytes.clone();
                if let Err(e) = std::thread::Builder::new()
                    .name("balloon-conn".into())
                    .spawn(move || serve_balloon_conn(stream, handle, mem, target_bytes))
                {
                    log::error!("balloon: cannot spawn connection thread: {e}");
                }
            }
        })
        .context("spawning the balloon control listener thread")?;
    Ok(())
}

/// The worker's own compressor-billed bytes and phys_footprint, from `TASK_VM_INFO`.
/// `internal_compressed` isn't reachable from userspace without the ledger syscall, but the
/// task-wide `compressed` tracks it closely enough for trend observability (the policy's
/// idle-scrub evidence and the decision trace). Returns zeros on failure.
#[cfg(target_os = "macos")]
fn task_compressed_and_footprint() -> (u64, u64) {
    // task_vm_info_data_t through phys_footprint (TASK_VM_INFO rev 1); the kernel fills at
    // most the count it's handed, so older/newer kernels are both fine.
    #[repr(C)]
    #[derive(Default)]
    struct TaskVmInfo {
        virtual_size: u64,
        region_count: i32,
        page_size: i32,
        resident_size: u64,
        resident_size_peak: u64,
        device: u64,
        device_peak: u64,
        internal: u64,
        internal_peak: u64,
        external: u64,
        external_peak: u64,
        reusable: u64,
        reusable_peak: u64,
        purgeable_volatile_pmap: u64,
        purgeable_volatile_resident: u64,
        purgeable_volatile_virtual: u64,
        compressed: u64,
        compressed_peak: u64,
        compressed_lifetime: u64,
        phys_footprint: i64,
    }
    const TASK_VM_INFO: u32 = 22;
    unsafe extern "C" {
        static mach_task_self_: u32;
        fn task_info(task: u32, flavor: u32, info: *mut i32, count: *mut u32) -> i32;
    }
    let mut info = TaskVmInfo::default();
    let mut count = (std::mem::size_of::<TaskVmInfo>() / std::mem::size_of::<i32>()) as u32;
    let kr = unsafe {
        task_info(
            mach_task_self_,
            TASK_VM_INFO,
            &mut info as *mut TaskVmInfo as *mut i32,
            &mut count,
        )
    };
    if kr == 0 {
        (info.compressed, info.phys_footprint.max(0) as u64)
    } else {
        (0, 0)
    }
}

#[cfg(not(target_os = "macos"))]
fn task_compressed_and_footprint() -> (u64, u64) {
    (0, 0)
}

/// Listen at `path` for media changes to `drives`, the read-only disks by id.
fn install_media_listener(path: &Path, drives: Vec<(String, BlockMediaHandle)>) -> Result<()> {
    let _ = std::fs::remove_file(path);
    let listener = std::os::unix::net::UnixListener::bind(path)
        .with_context(|| format!("listening for media control at {}", path.display()))?;
    log::info!(
        "media: control listening at {} for {:?}",
        path.display(),
        drives.iter().map(|(id, _)| id).collect::<Vec<_>>()
    );
    std::thread::Builder::new()
        .name("media-control".into())
        .spawn(move || {
            for stream in listener.incoming().flatten() {
                serve_media_conn(stream, &drives);
            }
        })
        .context("spawning the media control listener thread")?;
    Ok(())
}

/// One request of a media control connection, `change <disk id> <path>`, answered `ok` or
/// `error: …`. The path is the rest of the line, so it may hold spaces.
fn media_request(line: &str, drives: &[(String, BlockMediaHandle)]) -> Result<u64, String> {
    let rest = line
        .strip_prefix("change ")
        .ok_or_else(|| format!("unknown request {line:?}"))?;
    let (id, path) = rest
        .split_once(' ')
        .ok_or("change needs a disk id and a path")?;
    let handle = drives
        .iter()
        .find_map(|(drive, handle)| (drive == id).then_some(handle))
        .ok_or_else(|| format!("{id} is not a read-only disk of this VM"))?;
    let path = Path::new(path);
    if !path.is_absolute() || !path.is_file() {
        return Err(format!("{} is not a file", path.display()));
    }
    let sectors = handle
        .change_media(path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    log::info!(
        "media: {id} now holds {} ({sectors} sectors)",
        path.display()
    );
    Ok(sectors)
}

fn serve_media_conn(stream: std::os::unix::net::UnixStream, drives: &[(String, BlockMediaHandle)]) {
    use std::io::{BufRead, Write};
    let Ok(mut writer) = stream.try_clone() else {
        return;
    };
    for line in std::io::BufReader::new(stream).lines() {
        let Ok(line) = line else { break };
        let reply = match media_request(&line, drives) {
            Ok(_) => "ok\n".to_string(),
            Err(why) => {
                log::warn!("media: {why}");
                format!("error: {why}\n")
            }
        };
        if writer.write_all(reply.as_bytes()).is_err() {
            break;
        }
    }
}

/// Serve one balloon control connection: `target <bytes>` drives the live balloon, `stats` replies
/// with `target=<bytes> actual=<bytes> reclaimed=<bytes> heals=<n> released=<bytes>
/// remapped=<bytes> strays=<n>` (the commanded target vs the guest's self-reported size — a gap
/// between the two is the guest failing/refusing to inflate; the rest are the stage-2
/// release/heal counters), plus the worker's own `compressed`/`footprint` ledger view. Reads
/// until EOF.
fn serve_balloon_conn(
    stream: std::os::unix::net::UnixStream,
    handle: BalloonControlHandle,
    mem: Option<MemControlHandle>,
    target_bytes: std::sync::Arc<std::sync::atomic::AtomicU64>,
) {
    use std::io::{BufRead, Write};
    use std::sync::atomic::Ordering;
    let mut writer = match stream.try_clone() {
        Ok(w) => w,
        Err(e) => {
            log::error!("balloon: failed to clone control stream: {e}");
            return;
        }
    };
    for line in std::io::BufReader::new(stream).lines() {
        let Ok(line) = line else { break };
        let mut parts = line.split_whitespace();
        match parts.next() {
            Some("target") => match parts.next().and_then(|s| s.parse::<u64>().ok()) {
                Some(bytes) => {
                    let pages = (bytes >> 12).min(u32::MAX as u64) as u32;
                    log::info!("balloon: target {bytes} bytes ({pages} pages)");
                    target_bytes.store(bytes, Ordering::Relaxed);
                    handle.set_target_pages(pages);
                }
                None => log::warn!("balloon: ignoring malformed target line {line:?}"),
            },
            Some("settle") => {
                log::info!("balloon: ledger settle sweep requested");
                handle.settle_sweep();
            }
            Some("mem") => match (&mem, parts.next().and_then(|s| s.parse::<u64>().ok())) {
                (Some(mem), Some(bytes)) => {
                    let asked = mem.set_requested_size(bytes);
                    log::info!("virtio-mem: requested size {asked} bytes (asked for {bytes})");
                }
                (None, _) => log::warn!("virtio-mem: no device to take {line:?}"),
                (_, None) => log::warn!("virtio-mem: ignoring malformed line {line:?}"),
            },
            Some("stats") => {
                let stats = handle.get_stats();
                let actual_bytes = (stats.actual_pages as u64) << 12;
                let (compressed, footprint) = task_compressed_and_footprint();
                let mem_stats = mem.as_ref().map_or(String::new(), |mem| {
                    let s = mem.stats();
                    format!(
                        " mem_region={} mem_requested={} mem_plugged={} mem_bound={}",
                        s.region_size, s.requested_size, s.plugged_size, s.bound as u8
                    )
                });
                if let Err(e) = writeln!(
                    writer,
                    "target={} actual={actual_bytes} reclaimed={} heals={} released={} \
                     remapped={} strays={} sweeps={} sweep_debited={} sweep_ms={} \
                     sweep_faults={} compressed={compressed} footprint={footprint}{mem_stats}",
                    target_bytes.load(Ordering::Relaxed),
                    stats.reclaimed_bytes,
                    stats.heals,
                    stats.released_bytes,
                    stats.remapped_bytes,
                    stats.stray_faults,
                    stats.sweeps,
                    stats.sweep_debited_bytes,
                    stats.sweep_ms,
                    stats.sweep_faults
                )
                .and_then(|()| writer.flush())
                {
                    log::warn!("balloon: failed to reply to stats: {e}");
                    break;
                }
            }
            _ => log::warn!("balloon: ignoring control line {line:?}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        DiskFormat, GPU_COEXIST_FLAGS, GPU_NAMED_FLAGS, GpuCapset, VIRGLRENDERER_NO_VIRGL,
        VIRGLRENDERER_RENDER_SERVER, VIRGLRENDERER_THREAD_SYNC, VIRGLRENDERER_USE_ASYNC_FENCE_CB,
        VIRGLRENDERER_USE_VIDEO, VIRGLRENDERER_VENUS, detect_image_type, gpu_capsets,
    };
    use crate::config::{BootSource, VmSpec};
    use std::path::PathBuf;

    /// A minimal EFI-boot spec: firmware only, no devices. The firmware path is the one that
    /// matters for SMBIOS (libkrun writes the table only when RAM starts at the EFI base).
    fn efi_spec() -> VmSpec {
        VmSpec {
            cpus: 1,
            ram_mib: 512,
            ipa_granule: None,
            nested_virt: false,
            balloon_control_socket: None,
            media_control_socket: None,
            boot: BootSource::Firmware(PathBuf::from("/nonexistent/KRUN_EFI.fd")),
            disks: Vec::new(),
            shares: Vec::new(),
            vsock: None,
            console: None,
            virtio_console: None,
            spice_fd: None,
            qga_fd: None,
            debug_port_fd: None,
            display: None,
            input: None,
            net: None,
            battery: false,
            snd: false,
            mic: false,
            usb: false,
            cpufreq: false,
            little_vcpus: 0,
            tpm: false,
            tpm_state: None,
            efi_vars: None,
            boot_logo: None,
            boot_menu: false,
            boot_disc: false,
            acpi: false,
            acpi_spcr: false,
            extra_bootargs: None,
            fido_socket: None,
            moc_socket: None,
            free_page_reporting: false,
            deflate_on_oom: false,
            guest_ram_blocks: None,
            virtio_mem_mib: None,
            virtio_mem_requested_mib: None,
            snapshot_file: None,
            restore_file: None,
            host_sleep_s2idle: false,
            smbios_oem_strings: Vec::new(),
        }
    }

    /// SMBIOS Type 11 OEM strings reach libkrun verbatim and in order. This is the transport
    /// systemd reads `io.systemd.credential:` from, so a mangled or reordered string is a
    /// silently-wrong credential rather than a visible failure.
    #[test]
    fn smbios_oem_strings_reach_vm_resources() {
        let mut spec = efi_spec();
        spec.smbios_oem_strings = vec![
            "io.systemd.credential:passwd.hashed-password.root=$y$j9T$abc".to_string(),
            "io.systemd.credential:vmm.notify_socket=vsock:2:1234".to_string(),
        ];

        let (vmr, _) = super::build_resources(&spec, None).expect("build_resources");

        assert_eq!(
            vmr.smbios_oem_strings.as_deref(),
            Some(spec.smbios_oem_strings.as_slice()),
            "OEM strings must reach libkrun unmodified and in order"
        );
    }

    /// No strings must leave the field `None`, not `Some(vec![])`. libkrun writes the Type 11
    /// structure only when the field is `Some` (`write_type_11_table` returns early on `None`),
    /// so an empty `Some` would emit an empty OEM-strings structure into every VM's SMBIOS —
    /// a gratuitous change to the stock-baseline guest for a feature it never asked for.
    #[test]
    fn no_oem_strings_means_no_type_11_structure() {
        let (vmr, _) = super::build_resources(&efi_spec(), None).expect("build_resources");
        assert!(
            vmr.smbios_oem_strings.is_none(),
            "an empty OEM-string list must not emit a Type 11 structure"
        );
    }

    /// The TASK_VM_INFO struct layout is hand-declared; prove `phys_footprint` lands on the
    /// right offset by cross-checking against `proc_pid_rusage`'s independent reading of the
    /// same ledger in the same process. A layout slip would land on a different (wildly
    /// disagreeing) field, not a near-match.
    #[cfg(target_os = "macos")]
    #[test]
    fn task_vm_info_layout_matches_rusage() {
        let (compressed, footprint) = super::task_compressed_and_footprint();
        assert!(
            footprint > 0,
            "task_info failed or footprint field misplaced"
        );

        let mut info: libc::rusage_info_v2 = unsafe { std::mem::zeroed() };
        let rc = unsafe {
            libc::proc_pid_rusage(
                std::process::id() as i32,
                libc::RUSAGE_INFO_V2,
                &mut info as *mut libc::rusage_info_v2 as *mut libc::rusage_info_t,
            )
        };
        assert_eq!(rc, 0);
        let delta = footprint.abs_diff(info.ri_phys_footprint);
        assert!(
            delta < 64 << 20,
            "TASK_VM_INFO footprint {footprint} vs rusage {} — layout offset is wrong",
            info.ri_phys_footprint
        );
        // A test process may legitimately have 0 compressed; the field just mustn't be junk.
        assert!(compressed < 1 << 40, "compressed field reads as garbage");
    }

    #[test]
    fn detect_image_type_by_magic() {
        let dir = std::env::temp_dir().join(format!("limina-fmttest-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let qcow = dir.join("x.qcow2");
        let raw = dir.join("x.raw");
        let tiny = dir.join("tiny");
        std::fs::write(&qcow, [0x51, 0x46, 0x49, 0xfb, 0, 0]).unwrap(); // "QFI\xfb" + payload
        std::fs::write(&raw, [0u8; 16]).unwrap(); // zeros (a fresh sparse raw)
        std::fs::write(&tiny, [0x51, 0x46]).unwrap(); // <4 bytes — short read

        assert!(matches!(detect_image_type(&qcow), DiskFormat::Qcow2));
        assert!(matches!(detect_image_type(&raw), DiskFormat::Raw));
        assert!(matches!(detect_image_type(&tiny), DiskFormat::Raw));
        // A missing file falls back to raw (libkrun surfaces the real open error).
        assert!(matches!(
            detect_image_type(&dir.join("nope")),
            DiskFormat::Raw
        ));

        std::fs::remove_dir_all(&dir).ok();
    }

    /// The coexist flags advertise venus and both virgl capsets; `NO_VIRGL` drops virgl.
    #[test]
    fn gpu_capsets_follow_the_renderer_flags() {
        assert_eq!(
            gpu_capsets(GPU_COEXIST_FLAGS),
            GpuCapset::VENUS | GpuCapset::VIRGL
        );
        assert_eq!(
            gpu_capsets(VIRGLRENDERER_VENUS | VIRGLRENDERER_NO_VIRGL),
            GpuCapset::VENUS
        );
        assert_eq!(gpu_capsets(0), GpuCapset::VIRGL);
    }

    /// What the named options do not carry still reaches the renderer as raw flags.
    #[test]
    fn gpu_raw_flags_keep_what_the_options_cannot_say() {
        assert_eq!(
            GPU_COEXIST_FLAGS & !GPU_NAMED_FLAGS,
            VIRGLRENDERER_THREAD_SYNC | VIRGLRENDERER_USE_ASYNC_FENCE_CB | VIRGLRENDERER_USE_VIDEO
        );
        assert_ne!(GPU_COEXIST_FLAGS & VIRGLRENDERER_RENDER_SERVER, 0);
    }
}
