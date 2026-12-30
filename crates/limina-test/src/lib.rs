// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! End-to-end test harness for limina.
//!
//! The whole point of this crate is to exercise limina **the way a user does** — by
//! launching the real `limina` supervisor binary, which spawns the real (codesigned)
//! `limina-vmm` worker, which boots a guest on Hypervisor.framework. We assert on what
//! the guest emits and then drive a clean teardown. There are deliberately **no
//! shortcuts to libkrun's internal API**: if a test passes here, the shipped binaries
//! work.
//!
//! Boot tests need HVF (codesign + `com.apple.security.hypervisor`) and a guest image,
//! so they cannot run under a plain sandboxed `cargo test`. They are gated behind the
//! `LIMINA_HVF_TESTS` env var; use [`require_hvf_or_skip`] at the top of each. The
//! `scripts/test-boot.sh` runner builds, signs, and runs them with the gate set.
//!
//! ## Layers (see docs/roadmap.md testing plan)
//! - **L0** — pure unit tests in the crates themselves (no HVF). Not here.
//! - **L1** — fast boot tests against our own tiny kernel + Rust init (sub-second).
//!   *Coming next*; the [`Guest`] harness is built to host them.
//! - **L2** — stock-baseline conformance against the unmodified Fedora image. This is
//!   what `tests/boot.rs` exercises today.

use std::ffi::OsStr;
use std::fs;
use std::io::{BufReader, Read, Write};
use std::net::TcpStream;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
// Re-exported so tests can build display commands without depending on the crate directly.
pub use limina_displayctl::{DisplayCommand, DisplayControl, EdidSpec, RangeSpec, VsyncGrid};

pub mod bench;
pub mod landmarks;
pub mod metal;
pub mod renderer;

/// Stable location of the firmware, Cardea (built by `scripts/build-firmware.sh`), which is what
/// limina ships. Overridable with `LIMINA_FIRMWARE`.
const DEFAULT_FIRMWARE: &str = "target/firmware/efi.fd";

/// The firmware every EFI-boot test uses: `LIMINA_FIRMWARE` if set, else [`DEFAULT_FIRMWARE`].
/// An error (the test should SKIP) when it is not there.
fn built_firmware() -> Result<PathBuf> {
    let firmware = std::env::var("LIMINA_FIRMWARE")
        .map(PathBuf::from)
        .unwrap_or_else(|_| repo_root().join(DEFAULT_FIRMWARE));
    anyhow::ensure!(
        firmware.exists(),
        "firmware not found at {firmware:?}; build it with `scripts/build-firmware.sh` (or set \
         LIMINA_FIRMWARE)"
    );
    Ok(firmware)
}

/// The launchd label prefix of the worker jobs a supervisor starts; the supervisor's pid and a
/// per-spawn counter follow it. Mirrors `crates/limina/src/launcher.rs`.
pub const WORKER_JOB_PREFIX: &str = "eti.noronha.limina.worker.";

/// The venus ICD a guest command pins Vulkan to, as a shell expression the guest's shell expands:
/// limina's own venus where the guest has limina's GPU drivers, the distro's otherwise. Beside
/// ours the distro's venus serves only a client that names it, so a pin to its path would test
/// the distro's driver on an enhanced image. A macro, for `concat!` in a `const`; [`VENUS_ICD`]
/// for a `format!` string.
#[macro_export]
macro_rules! venus_icd {
    () => {
        "$(for f in /etc/vulkan/icd.d/limina-venus.json \
         /usr/share/vulkan/icd.d/virtio_icd.aarch64.json; do [ -e $f ] && echo $f && break; done)"
    };
}

/// [`venus_icd!`] as a constant.
pub const VENUS_ICD: &str = venus_icd!();

/// The direct children of `pid` (empty when it has none, or is gone).
pub fn child_pids(pid: libc::pid_t) -> Vec<libc::pid_t> {
    // Size, then fill; a child can appear in between, so leave headroom.
    let cap = unsafe { libc::proc_listchildpids(pid, std::ptr::null_mut(), 0) };
    if cap <= 0 {
        return Vec::new();
    }
    let mut pids = vec![0i32; cap as usize + 16];
    let n = unsafe {
        libc::proc_listchildpids(
            pid,
            pids.as_mut_ptr() as *mut libc::c_void,
            std::mem::size_of_val(pids.as_slice()) as libc::c_int,
        )
    };
    pids.truncate(n.max(0) as usize);
    pids.retain(|&p| p > 0);
    pids
}

/// The `limina-vmm` worker of the supervisor `supervisor`, a process whose executable is
/// `vmm_bin` — see [`Guest::worker_pid`], which this is for a supervisor the harness did not
/// spawn itself (a `--detach` run).
pub fn worker_pid_of(supervisor: libc::pid_t, vmm_bin: &Path) -> Result<libc::pid_t> {
    let run = run_worker_pids(supervisor, vmm_bin);
    let is_launcher = |p: libc::pid_t| {
        proc_argv(p).is_some_and(|a| a.get(1).map(String::as_str) == Some("--launcher"))
    };
    if let Some(&pid) = run.iter().find(|&&p| !is_launcher(p)) {
        return Ok(pid);
    }
    bail!(
        "no worker {vmm_bin:?} under supervisor {supervisor} (its children: {:?}; the run's \
         launchers: {run:?})",
        child_pids(supervisor)
    )
}

/// Run `remote_cmd` as the test images' `claude` user over the SSH forward on host port `port`,
/// returning its stdout — [`Guest::ssh_exec_timeout`] for a VM the harness did not spawn itself.
pub fn ssh_exec_on(port: u16, remote_cmd: &str, timeout: Duration) -> Result<String> {
    let port_s = port.to_string();
    let login = format!("claude@{FORWARDED_SSH_HOST}");
    let mut cmd = Command::new("ssh");
    cmd.args(["-p", &port_s]);
    cmd.args(SSH_SHARED_OPTS);
    cmd.args(["-o", "ConnectTimeout=10"]);
    cmd.args([login.as_str(), remote_cmd]);
    let out = run_capped(cmd, timeout).with_context(|| {
        format!("ssh `{remote_cmd}` to the guest ({FORWARDED_SSH_HOST}:{port})")
    })?;
    if !out.status.success() {
        bail!(
            "ssh `{remote_cmd}` failed ({}):\n{}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

std::thread_local! {
    /// How many VMs this test thread has given a MAC.
    static MACS_GIVEN: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// The MAC the harness gives a test's VM on the default NIC. On vmnet a MAC holds a lease from
/// one pool the whole host shares, for a day, so a fresh MAC per boot would drain it within a
/// suite run or two. This one is derived from the test's name (its thread's) and how many VMs the
/// test has booted before: each test keeps its own leases run after run, and two VMs of one test
/// never share one. A thread with no name (one a test spawned) gets a random MAC.
pub fn test_mac() -> String {
    let given = MACS_GIVEN.with(|n| n.replace(n.get() + 1));
    let mut b = [0u8; 6];
    match std::thread::current().name() {
        Some(name) => {
            // FNV-1a 64, folded onto the 6 bytes.
            let mut h: u64 = 0xcbf29ce484222325;
            for byte in format!("{name}#{given}").bytes() {
                h ^= u64::from(byte);
                h = h.wrapping_mul(0x100000001b3);
            }
            b.copy_from_slice(&h.to_be_bytes()[2..]);
        }
        // SAFETY: arc4random_buf fills exactly the buffer it is given.
        None => unsafe { libc::arc4random_buf(b.as_mut_ptr().cast(), b.len()) },
    }
    b[0] = (b[0] & 0xfc) | 0x02; // unicast, locally administered
    b.map(|o| format!("{o:02x}")).join(":")
}

/// The address macOS's DHCP server (bootpd) leased to the guest NIC with MAC `mac` on a vmnet
/// shared or host network, from `/var/db/dhcpd_leases`. bootpd writes each octet without its
/// leading zero (`2:c:4c:…`), so octets are compared as numbers.
pub fn vmnet_lease(mac: &str) -> Option<std::net::Ipv4Addr> {
    let octets = |s: &str| -> Option<Vec<u8>> {
        s.split(':')
            .map(|o| u8::from_str_radix(o, 16).ok())
            .collect()
    };
    let want = octets(mac)?;
    let leases = std::fs::read_to_string("/var/db/dhcpd_leases").ok()?;
    leases.split('}').find_map(|entry| {
        let field = |key: &str| {
            entry
                .lines()
                .find_map(|l| l.trim().strip_prefix(key)?.strip_prefix('='))
        };
        let hw = field("hw_address")?.split_once(',')?.1;
        (octets(hw)? == want).then(|| field("ip_address")?.parse().ok())?
    })
}

/// Run `remote_cmd` as the test images' `claude` user on the guest's own address `host`, port 22,
/// returning its stdout: the `--net-vmnet` path, which has no SSH forward. With `stdin`, that file
/// is fed to the remote command. Apple's `/usr/bin/ssh` by full path: macOS's Local Network
/// policy drops connections to a vmnet guest from ad-hoc binaries (the test binary among them)
/// and lets platform binaries through (`spikes/vmnet-network-probe/RESULTS.md`).
pub fn ssh_exec_at(
    host: &str,
    remote_cmd: &str,
    stdin: Option<&Path>,
    timeout: Duration,
) -> Result<Vec<u8>> {
    let login = format!("claude@{host}");
    let mut cmd = match stdin {
        // run_capped gives the child a null stdin, so a shell does the redirect.
        Some(path) => {
            let mut sh = Command::new("/bin/sh");
            sh.args(["-c", "f=$1; shift; exec /usr/bin/ssh \"$@\" < \"$f\"", "sh"]);
            sh.arg(path);
            sh
        }
        None => Command::new("/usr/bin/ssh"),
    };
    cmd.args(SSH_SHARED_OPTS);
    cmd.args(["-o", "ConnectTimeout=10"]);
    cmd.args([login.as_str(), remote_cmd]);
    let out = run_capped(cmd, timeout)
        .with_context(|| format!("ssh `{remote_cmd}` to the guest ({host})"))?;
    if !out.status.success() {
        bail!(
            "ssh `{remote_cmd}` to {host} failed ({}):\n{}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(out.stdout)
}

/// [`Guest::wait_for_ssh`] for a VM the harness did not spawn itself: wait until a real session
/// can be established on host port `port`. `supervisor_alive` is polled between tries, and a
/// `false` ends the wait at once.
pub fn wait_for_ssh_on(
    port: u16,
    timeout: Duration,
    mut supervisor_alive: impl FnMut() -> bool,
) -> Result<String> {
    Guest::wait_for_ssh_ready(port, timeout, || {
        Ok((!supervisor_alive()).then(|| "supervisor gone".to_string()))
    })
}

/// The canonical executable path of `pid`, or `None` if it is gone or unreadable.
pub fn pid_path(pid: libc::pid_t) -> Option<PathBuf> {
    let mut buf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    let len =
        unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr() as *mut libc::c_void, buf.len() as u32) };
    if len <= 0 {
        return None;
    }
    buf.truncate(len as usize);
    let path = PathBuf::from(String::from_utf8_lossy(&buf).into_owned());
    Some(path.canonicalize().unwrap_or(path))
}

/// The parent pid of `pid`, or `None` if it is gone.
pub fn parent_pid(pid: libc::pid_t) -> Option<libc::pid_t> {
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
    (n == size).then_some(info.pbi_ppid as libc::pid_t)
}

/// The argv of a same-user process, read with `KERN_PROCARGS2`: an `argc`, the executable path,
/// NUL padding, then `argc` NUL-terminated strings (the environment follows).
pub fn proc_argv(pid: libc::pid_t) -> Option<Vec<String>> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    let mut size: libc::size_t = 0;
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            std::ptr::null_mut(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || size < 4 {
        return None;
    }
    let mut buf = vec![0u8; size];
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            buf.as_mut_ptr() as *mut libc::c_void,
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 {
        return None;
    }
    buf.truncate(size);
    let argc = i32::from_ne_bytes(buf[..4].try_into().ok()?) as usize;
    let rest = &buf[4..];
    let exe_end = rest.iter().position(|&b| b == 0)?;
    let mut strings = rest[exe_end..]
        .split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned());
    Some((0..argc).map_while(|_| strings.next()).collect())
}

/// Default EFI-bootable aarch64 installer ISO for the M10 Phase 3a boot-from-media test
/// ([`GuestConfig::iso_boot_from_env`]). Gitignored & large (~1.1 GB) like the `.raw` images, so the
/// test SKIPs when it (or `LIMINA_TEST_ISO`) is absent. Fetch from dl.fedoraproject.org.
const DEFAULT_TEST_ISO: &str = "Fedora-Server-netinst-aarch64-43-1.6.iso";

/// The Fedora release the L2 image set targets — `LIMINA_FEDORA_REL` (default `"45"`). Every role
/// is mirrored per release (`Fedora-Workstation-<REL>.<role>.raw`, `docs/images.md`), so this one
/// var moves the whole suite, the synoik and KDE images included. Per-image overrides
/// (`LIMINA_TEST_DISK`, `LIMINA_TEST_DISK_ENH`, …) still win when set.
///
/// The default must be the release the guest components are built for: a suite on an older
/// family certifies stale guests (an F43 kernel without `uinput` once failed the vdagent
/// clipboard test for no fault of ours).
fn fedora_rel() -> String {
    std::env::var("LIMINA_FEDORA_REL").unwrap_or_else(|_| "45".to_string())
}

/// Resolve a release-specific guest image by ROLE → `Fedora-Workstation-<REL>.<role>.raw` in the
/// repo root. Key roles:
/// - `stock.test` — the **stock-tier** frozen CoW snapshot of `accessible` (stock kernel/mesa,
///   `claude` + SSH key + autologin, no enhancements). MUST stay stock: the EFI boot tests
///   (`fedora_from_env`) boot its own stock Fedora kernel to prove the compatibility floor, and the
///   venus tests (`enhanced_fedora_from_env`) boot it with an external 16 KiB kernel to prove stock
///   mesa's venus works on 16 KiB pages.
/// - `enhanced.test` — the enhanced golden ([`GuestConfig::seated_efi_fedora_from_env`]).
///
/// Created once with `cp -c Fedora-Workstation-<REL>.accessible.raw Fedora-Workstation-<REL>.<role>.raw`
/// (APFS clone: instant, shares blocks); refresh by re-cloning. Per-run the harness still makes its
/// own writable clone for net/disk-root boots.
fn fedora_image(role: &str) -> PathBuf {
    repo_root().join(format!("Fedora-Workstation-{}.{role}.raw", fedora_rel()))
}

/// Loopback host the worker binds the inbound SSH forward on (`<host>:<ssh_port>` → the guest's
/// port 22, carried by limina-netd).
const FORWARDED_SSH_HOST: &str = "127.0.0.1";

/// The SSH options every harness invocation shares — `ssh` and `scp` alike. Key auth as the
/// in-image `claude` user, no host-key state (a per-VM forward reuses `127.0.0.1:<port>` across
/// boots, so the key legitimately changes), and BatchMode so a missing key fails fast instead
/// of prompting.
///
/// `LogLevel=INFO`, not ERROR, because ERROR suppresses the only line that explains the
/// failures we actually hit. A connection that is ACCEPTED and then dropped before the key
/// exchange completes exits 255 with a COMPLETELY EMPTY stderr at ERROR; `Connection closed
/// by <host> port N` and the server's own refusal text are INFO-level (measured against
/// OpenSSH 10.x, 2026-09-23 — of the connection-level failures only `connect …: Connection
/// refused` survives at ERROR). That is the difference between "the forward is not listening"
/// and "it listened, dialed, and the guest refused the login", and one suite log held ten
/// bare 255s that recorded nothing about themselves. stderr is read ONLY when a command
/// fails, so the noisier level costs nothing on the happy path: it just puts ssh's
/// known-hosts warning into messages that were already errors. See
/// `spikes/ssh-staging-race/`.
const SSH_SHARED_OPTS: [&str; 8] = [
    "-o",
    "StrictHostKeyChecking=no",
    "-o",
    "UserKnownHostsFile=/dev/null",
    "-o",
    "BatchMode=yes",
    "-o",
    "LogLevel=INFO",
];
/// The supervisor's default inbound SSH-forward host port; per-VM overridable via `--ssh-port` so several
/// VMs can run in parallel without colliding (see [`GuestConfig::with_ssh_port`]).
const DEFAULT_SSH_PORT: u16 = 2222;

/// Hard cap on any single guest ssh/scp command, so a wedged guest-side process fails the
/// test instead of stalling the whole suite (a zink lost-wakeup deadlock once froze
/// eglretrace mid-`venus_replay` and the un-capped ssh blocked `test-boot.sh` for 100
/// minutes — spikes/venus-replay-zink-hang-2026-07-12/). Generous on purpose: the longest
/// legitimate steps (the ~1 GiB trace-fixture upload through the forward, a full llvmpipe
/// reference replay) finish in a few minutes. Steps that truly need more pass their own
/// deadline via [`Guest::ssh_exec_timeout`].
pub const SSH_CMD_TIMEOUT: Duration = Duration::from_secs(900);

/// Run a spawned command to completion with a deadline: pipe and drain stdout/stderr on
/// threads (so a chatty child can't block on a full pipe), poll for exit, and on expiry
/// kill the child and fail with whatever output it produced. The `Command::output()`
/// shape, minus the ability to hang forever.
fn run_capped(cmd: Command, timeout: Duration) -> Result<std::process::Output> {
    run_capped_or(cmd, timeout, || {})
}

/// [`run_capped`], calling `at_expiry` when the deadline passes and *before* the child is killed.
///
/// The ordering is the point. Killing a local `ssh` hangs up its remote command, so a guest
/// process that was wedged is gone by the time anything could look at it; this is the one moment
/// it is still there to be asked why.
fn run_capped_or(
    mut cmd: Command,
    timeout: Duration,
    at_expiry: impl FnOnce(),
) -> Result<std::process::Output> {
    let mut at_expiry = Some(at_expiry);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().context("spawning the command")?;
    let drain = |pipe: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut pipe) = pipe {
                let _ = pipe.read_to_end(&mut buf);
            }
            buf
        })
    };
    let out_t = drain(child.stdout.take().map(|p| Box::new(p) as _));
    let err_t = drain(child.stderr.take().map(|p| Box::new(p) as _));
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait().context("waiting for the command")? {
            Some(status) => break Some(status),
            None if Instant::now() >= deadline => {
                if let Some(f) = at_expiry.take() {
                    f();
                }
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            None => std::thread::sleep(Duration::from_millis(100)),
        }
    };
    let stdout = out_t.join().unwrap_or_default();
    let stderr = err_t.join().unwrap_or_default();
    match status {
        Some(status) => Ok(std::process::Output {
            status,
            stdout,
            stderr,
        }),
        None => bail!(
            "command did not finish within {timeout:?} (killed).\nstdout tail:\n{}\nstderr tail:\n{}",
            tail(&String::from_utf8_lossy(&stdout), 10),
            tail(&String::from_utf8_lossy(&stderr), 10)
        ),
    }
}

/// Is HVF-backed boot testing enabled for this run?
///
/// Returns true iff `LIMINA_HVF_TESTS` is set to a truthy value (`1`/`true`/`yes`). Boot
/// tests are skipped otherwise so a plain `cargo test` (no codesigning, often
/// sandboxed) stays green.
pub fn hvf_enabled() -> bool {
    matches!(
        std::env::var("LIMINA_HVF_TESTS").ok().as_deref(),
        Some("1") | Some("true") | Some("yes")
    )
}

/// Whether a guest kernel release (`uname -r`) is one the supervisor offers free page reporting
/// to: mainline from 7.2, and 7.1 from 7.1.8, the series the test images run. A kernel without
/// upstream 0b45f6927a14 crashes on suspend-to-idle once it negotiates reporting, so a test that
/// forces it across a suspend skips the others. The full table, older stable series included, is
/// `crates/limina/src/page_reporting.rs`.
pub fn kernel_takes_page_reporting(release: &str) -> bool {
    let mut v = release
        .split(|c: char| !c.is_ascii_digit())
        .map(|n| n.parse::<u32>().unwrap_or(0));
    let (major, minor, patch) = (
        v.next().unwrap_or(0),
        v.next().unwrap_or(0),
        v.next().unwrap_or(0),
    );
    (major, minor) >= (7, 2) || ((major, minor) == (7, 1) && patch >= 8)
}

/// Gate a boot test. Call at the top: `if !require_hvf_or_skip("name") { return; }`.
///
/// Prints a clear SKIPPED line (Rust's test harness has no native "skipped" state, so a
/// skipped boot test reports as passed — the message is how you tell them apart).
#[must_use]
pub fn require_hvf_or_skip(test_name: &str) -> bool {
    if hvf_enabled() {
        return true;
    }
    eprintln!(
        "SKIPPED {test_name}: HVF boot tests are off. Set LIMINA_HVF_TESTS=1 and run via \
         scripts/test-boot.sh (builds + codesigns the worker)."
    );
    false
}

/// The cargo target profile dir (e.g. `target/debug`), derived from the running test
/// binary, which lives at `target/<profile>/deps/<test>-<hash>`.
fn target_profile_dir() -> Result<PathBuf> {
    let exe = std::env::current_exe().context("current_exe")?;
    // .../target/<profile>/deps/<test bin>  ->  .../target/<profile>
    let deps = exe.parent().context("test exe has no parent")?;
    let profile = if deps.file_name() == Some(OsStr::new("deps")) {
        deps.parent().context("deps has no parent")?
    } else {
        deps
    };
    Ok(profile.to_path_buf())
}

/// Resolve a built binary by name: `$<env_override>` if set, else next to the test
/// binary in the cargo target dir.
/// The shipped `limina` front-end binary (honors `LIMINA_BIN`). For tests that drive the CLI
/// without booting anything — `limina check`, a start refused before the spawn — and so have
/// no reason to resolve a guest image or firmware.
pub fn limina_bin() -> Result<PathBuf> {
    resolve_bin("limina", "LIMINA_BIN")
}

fn resolve_bin(name: &str, env_override: &str) -> Result<PathBuf> {
    if let Ok(p) = std::env::var(env_override) {
        let p = PathBuf::from(p);
        anyhow::ensure!(p.exists(), "{env_override}={p:?} does not exist");
        return Ok(p);
    }
    let p = target_profile_dir()?.join(name);
    anyhow::ensure!(
        p.exists(),
        "{name} not found at {p:?}; build it first (cargo build -p limina -p limina-vmm) \
         or set {env_override}"
    );
    Ok(p)
}

/// Assert the worker binary still carries `com.apple.security.hypervisor`.
///
/// Any cargo invocation that relinks the worker (a concurrent build, an editor task, an
/// app-bundle build sharing `target/`) replaces the codesigned copy with a plain
/// linker-signed one — and every subsequent boot then dies with the thoroughly misleading
/// `build_microvm: Internal(Vm(VmSetup(VmCreate)))` (hv_vm_create → HV_DENIED). This burnt
/// a debugging session (the whole test-boot tail failed because a parallel
/// build unsigned the worker mid-suite). Checking up front turns that mystery into a
/// one-line diagnosis.
fn ensure_hypervisor_entitlement(vmm_bin: &Path) -> Result<()> {
    let out = Command::new("codesign")
        .args(["-d", "--entitlements", "-"])
        .arg(vmm_bin)
        .output()
        .context("running codesign to check the worker's entitlements")?;
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    anyhow::ensure!(
        text.contains("com.apple.security.hypervisor"),
        "worker {vmm_bin:?} is not signed with com.apple.security.hypervisor — a build \
         relinked it after signing (hv_vm_create would fail as VmSetup(VmCreate)). \
         Re-sign with crates/limina-vmm/sign.sh, and don't run cargo builds concurrently \
         with the boot tests."
    );
    Ok(())
}

/// Resolve the **KosmicKrisp** host Vulkan ICD — limina's one supported venus backend.
///
/// venus (the guest 3D path) is driven on the host by a Vulkan driver. We support exactly one:
/// KosmicKrisp (mesa's Vulkan-on-Metal), a machine-local dev build under
/// `/Volumes/mesa-cs/build-kk`. MoltenVK is **not** supported — its venus path corrupts the
/// guest compositor (the #28 coherency / #32 stencil class of bugs KK fixed), so we never fall
/// through to the Vulkan loader's MoltenVK default. Returns `None` when KK isn't built/mounted;
/// callers either SKIP (a venus-requiring test) or degrade to software-2D (see [`Guest::boot`]).
/// Same discovery as `spikes/venus-draw-probe/boot-seated-kk.sh`.
pub fn kosmickrisp_icd() -> Option<PathBuf> {
    let dir = Path::new("/Volumes/mesa-cs/build-kk/src/kosmickrisp/vulkan");
    std::fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .find(|p| {
            p.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                n.starts_with("kosmickrisp_mesa_devenv_icd.") && n.ends_with(".json")
            })
        })
}

/// Resolve the **zink-on-KosmicKrisp** host GL Mesa prefix — the GL provider for
/// virglrenderer's `vrend` (the baseline-tier virgl path; see memory `limina-baseline-3d-plan`
/// and `spikes/virgl-zink-kk`). A stock 4 KiB guest can't map venus's host-visible blobs, so it
/// drives virgl/vrend, whose host GL is zink-on-KK from this machine-local Mesa build (default
/// `/Volumes/mesa-cs/zink-kk-prefix`, override `MESA_PREFIX`). Returns `None` when it isn't
/// built/mounted; a virgl-requiring test should SKIP. Same prefix as
/// `spikes/virgl-zink-kk/boot-virgl-guest.sh` and the worker `build.rs`.
pub fn zink_kk_mesa_prefix() -> Option<PathBuf> {
    let prefix = std::env::var("MESA_PREFIX")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/Volumes/mesa-cs/zink-kk-prefix"));
    // egl.pc is the load-bearing artifact (vrend dlopens libEGL/libGLESv2 from here at runtime).
    prefix
        .join("lib/pkgconfig/egl.pc")
        .exists()
        .then_some(prefix)
}

/// What the guest boots from.
#[derive(Debug, Clone)]
pub enum Boot {
    /// EFI firmware + a disk image — the L2 stock-baseline path.
    Firmware {
        firmware: PathBuf,
        disk: PathBuf,
        /// Open the disk read-only so tests never mutate a shared image.
        read_only: bool,
    },
    /// Direct kernel + virtio-fs rootfs directory + cmdline — the fast L1 path.
    Kernel {
        kernel: PathBuf,
        rootfs: PathBuf,
        cmdline: String,
    },
    /// Direct kernel + a virtio-blk disk holding the root fs + cmdline — the **enhanced
    /// tier**: our custom (e.g. 16 KiB-page) kernel direct-booting a real distro disk with
    /// no initramfs (all drivers built in). The cmdline names the root device (e.g.
    /// `root=/dev/vda3 rootflags=subvol=root rootfstype=btrfs`).
    KernelDisk {
        kernel: PathBuf,
        disk: PathBuf,
        cmdline: String,
    },
}

/// An extra data disk attached *after* the boot disk (so it enumerates as `vdb`, `vdc`, …) —
/// M10 multiple-disk support. The harness never mutates a shared source image: a blank disk is
/// created in the scratch dir, and a writable existing image is cow-cloned there first.
#[derive(Debug, Clone)]
pub enum DataDisk {
    /// A disk used where it is.
    InPlace { path: PathBuf },
    /// A blank sparse raw of `size_bytes`, created in the scratch dir and attached read-write.
    Blank { size_bytes: u64 },
    /// A blank qcow2 of `size_bytes` *virtual* size (created via `qemu-img` in the scratch dir,
    /// attached read-write). The physical file is tiny, so the guest only sees the full size if
    /// the worker opens it AS qcow2 — the discriminator for the format-detection test.
    BlankQcow2 { size_bytes: u64 },
    /// An existing image: cow-cloned into scratch when read-write, attached in place when `:ro`.
    Existing { path: PathBuf, read_only: bool },
}

/// A vsock channel to the guest agent: the host listens on `socket_path`, the guest
/// connects to `CID_HOST:port`.
#[derive(Debug, Clone)]
pub struct VsockCfg {
    pub port: u32,
    pub socket_path: PathBuf,
}

/// A virtio-gpu display attached to the guest, with frame capture for assertions.
#[derive(Debug, Clone)]
pub struct DisplayCfg {
    pub width: u32,
    pub height: u32,
    /// Force the software-2D-only GPU (`--gpu-software-2d`). True for the deterministic 2D
    /// capture oracle (no venus/Metal dep); false to run the default **coexist** device so
    /// venus 3D is available (the enhanced-tier path). A display is required for the GPU
    /// device to exist at all, even when a test only probes 3D over SSH.
    pub software_2d: bool,
    /// Where the guest's frames go on the host.
    pub sink: DisplaySink,
    /// How many virtio-gpu scanouts to configure (`--display-pool`). 1 is the single-display
    /// device every test but the multi-display ones wants. Slots above 0 boot disconnected.
    pub pool: u32,
}

/// The host sink a [`DisplayCfg`] sends the guest's frames to. The CLI makes the three mutually
/// exclusive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplaySink {
    /// `--display-capture <png>`: the worker writes the latest frame to a PNG in the scratch dir
    /// ([`Guest::read_capture`]). No window, and no `limina debug <vm> capture`.
    Png,
    /// `--window`: a real native window. Required by any test whose subject is the SUPERVISOR's
    /// frame-apply path: `--display-capture` never runs `window::run`, so a capture boot would
    /// exercise none of it and pass against a broken window. No PNG.
    Window,
    /// `--headless-capture`: no window, but the worker hands its frames to the supervisor, so
    /// `limina debug <vm> capture start|stop|still` work ([`Guest::stills`]). No PNG.
    HeadlessCapture,
}

/// Which guest console device an interactive (`console_input`) session is wired through.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsoleChannel {
    /// The PL011 serial tty (`ttyAMA0`) — the firmware/early-boot console *and*, since the
    /// halfword-MMIO fix, a working interactive serial shell (the M2.5 Track A goal).
    Serial,
    /// virtio-console (`hvc0`) — the robust bidirectional data console.
    Virtio,
}

/// How to boot a guest under the harness.
#[derive(Debug, Clone)]
pub struct GuestConfig {
    /// The `limina` supervisor binary (it locates the `limina-vmm` worker as its sibling).
    pub limina_bin: PathBuf,
    /// The `limina-vmm` worker binary — not launched directly, but tracked so the harness
    /// can guarantee no orphaned VM survives a wedged supervisor.
    pub vmm_bin: PathBuf,
    /// What the guest boots from.
    pub boot: Boot,
    /// Optional vsock channel to the guest agent.
    pub vsock: Option<VsockCfg>,
    /// Optional virtio-gpu display; when set, frames are captured for assertions.
    pub display: Option<DisplayCfg>,
    /// vCPUs.
    pub cpus: u8,
    /// Guest RAM in MiB.
    pub ram_mib: usize,
    /// Grace the *supervisor* gives the guest to power off before it force-kills the
    /// worker. Kept short for tests.
    pub shutdown_grace: Duration,
    /// Wire an interactive console: the harness feeds the guest serial *input* via a FIFO
    /// (so a test can type), in addition to capturing output. See [`Guest::console_send`].
    pub console_input: bool,
    /// Which device an interactive console is wired through (only meaningful when
    /// `console_input` is set).
    pub console_channel: ConsoleChannel,
    /// Attach the default NIC (`--net`): vmnet shared, with limina-netd to fall back on and the
    /// SSH forward through netd on either side. Its log lines land in the supervisor's.
    pub net: bool,
    /// Put that NIC on a `limina-netd` alone (`--net-netd`). Set via
    /// [`with_net_netd`](GuestConfig::with_net_netd).
    pub net_netd: bool,
    /// Per-VM host port for the inbound SSH forward (`--ssh-port`). `None` → the supervisor
    /// default ([`DEFAULT_SSH_PORT`], 2222). Give two concurrent VMs distinct ports so they don't
    /// collide on the host port — what lets more than one run in parallel. Set via
    /// [`with_ssh_port`](GuestConfig::with_ssh_port) (which also implies `net`).
    pub ssh_port: Option<u16>,
    /// Custom guest MAC for the NIC (`--net-mac`), as a managed VM passes its persistent one.
    /// `None` → on the default NIC, one derived from the test's name ([`test_mac`]); on netd,
    /// the worker's well-known vfkit MAC. Set via [`with_net_mac`](GuestConfig::with_net_mac)
    /// (which also implies `net`).
    pub net_mac: Option<String>,
    /// Capture the supervisor's own stderr (its log) to a scratch file instead of letting
    /// it flow to the test's stderr — for asserting on supervisor-side events (e.g. the
    /// control plane's "guest agent connected"). See [`Guest::wait_for_supervisor_log`].
    pub supervisor_log: bool,
    /// Run the supervisor in a terminal of its own, as a shell would. See
    /// [`GuestConfig::with_terminal`].
    pub terminal: bool,
    /// Pin the supervisor-owned control socket to a known scratch path (`--control-socket`)
    /// so the harness can join the plane as a peer itself. See [`Guest::connect_control`].
    pub control_socket: bool,
    /// Bind a runtime balloon control socket (`--balloon-control-socket`, M6 dynamic memory) at a
    /// known scratch path so the harness can drive the target / read `stats`. See
    /// [`Guest::set_balloon_target`] / [`Guest::balloon_stats`].
    pub balloon_control: bool,
    /// Dynamic-memory range `(min_mib, max_mib)` passed as `--memory MIN..MAX` (M6). `MAX` becomes
    /// the guest RAM; setting this starts the supervisor's PSI autoballoon policy. See
    /// [`with_memory`](GuestConfig::with_memory).
    pub memory: Option<(usize, usize)>,
    /// `--reclaim` mode override for the autoballoon policy (the supervisor defaults to
    /// moderate); the bench sweeps this axis.
    pub reclaim: Option<String>,
    /// Extra environment variables for the supervisor process (e.g. `LIMINA_PASTEBOARD`).
    pub envs: Vec<(String, String)>,
    /// Host directories shared into the guest (`--share name=path[:ro]` → virtiofs tag
    /// `limina-<name>`, auto-mounted at `/media/<name>` by the guest init/agent). The
    /// bool is read-only.
    pub shares: Vec<(String, PathBuf, bool)>,
    /// Extra data disks attached after the boot disk (M10) — they enumerate as `vdb`, `vdc`, …
    /// in this order. See [`with_blank_data_disk`](GuestConfig::with_blank_data_disk) /
    /// [`with_data_disk`](GuestConfig::with_data_disk).
    pub data_disks: Vec<DataDisk>,
    /// Enable host-side VM snapshot/suspend (M9): the supervisor passes `--snapshot-file
    /// <scratch>/snapshot` to the worker, so a [`Guest::snapshot`] (SIGUSR1) writes the snapshot
    /// there; the worker then exits "snapshotted" (126) and the supervisor stops (suspend =
    /// teardown, NOT relaunch). See [`with_snapshot`](GuestConfig::with_snapshot) and
    /// [`Guest::snapshot_path`].
    pub snapshot: bool,
    /// Resume from a VM snapshot instead of cold-booting (M9): arms `--snapshot-file` at this
    /// path, and the supervisor's auto-resume (a pending snapshot at the armed path is consumed
    /// and restored, one-shot) picks it up. Set via [`restore_from`](GuestConfig::restore_from)
    /// with the snapshot a previous [`Guest`]'s [`Guest::snapshot`] wrote — models the real
    /// suspend/resume split (a second, separate boot finds the file). NOTE: the consume renames
    /// the file to `<name>.consumed`. `None` = cold boot.
    pub restore_from: Option<PathBuf>,
    /// Extra flags appended verbatim to the `limina` supervisor command line, for options the
    /// harness has no dedicated knob for (e.g. `--balloon-free-page-reporting`). Set via
    /// [`with_supervisor_arg`](GuestConfig::with_supervisor_arg).
    pub extra_supervisor_args: Vec<String>,
    /// After [`Guest::wait_for_ssh`], read the guest's debug port and require its
    /// `supervisor_pid` to be this guest's supervisor: proof the ssh forward reached this VM and
    /// not another one on the host. Turns the `debug-port` lever on (`LIMINA_DEBUG_PORT=1`) and
    /// needs root in the guest. Set via
    /// [`with_ssh_target_check`](GuestConfig::with_ssh_target_check).
    pub ssh_target_check: bool,
}

impl GuestConfig {
    /// L2 config: the in-repo Fedora image via EFI firmware (read-only).
    ///
    /// Overrides: `LIMINA_BIN`, `LIMINA_VMM_BIN`, `LIMINA_FIRMWARE`, `LIMINA_TEST_DISK`,
    /// `LIMINA_TEST_SHUTDOWN_GRACE` (seconds).
    pub fn fedora_from_env() -> Result<GuestConfig> {
        let firmware = built_firmware()?;

        let disk = match std::env::var("LIMINA_TEST_DISK") {
            Ok(p) => PathBuf::from(p),
            Err(_) => fedora_image("stock.test"),
        };
        anyhow::ensure!(
            disk.exists(),
            "guest disk not found at {disk:?} (set LIMINA_TEST_DISK)"
        );

        Ok(GuestConfig {
            limina_bin: resolve_bin("limina", "LIMINA_BIN")?,
            vmm_bin: resolve_bin("limina-vmm", "LIMINA_VMM_BIN")?,
            boot: Boot::Firmware {
                firmware,
                disk,
                read_only: true,
            },
            vsock: None,
            display: None,
            cpus: 4,
            ram_mib: 4096,
            shutdown_grace: Duration::from_secs(grace_from_env()),
            console_input: false,
            console_channel: ConsoleChannel::Virtio,
            net: false,
            ssh_port: None,
            net_netd: false,
            net_mac: None,
            supervisor_log: false,
            terminal: false,
            control_socket: false,
            balloon_control: false,
            memory: None,
            reclaim: None,
            envs: Vec::new(),
            shares: Vec::new(),
            data_disks: Vec::new(),
            snapshot: false,
            restore_from: None,
            extra_supervisor_args: Vec::new(),
            ssh_target_check: false,
        })
    }

    /// L2 config for the vTPM's consumers: [`GuestConfig::fedora_from_env`] on the stock image
    /// with the TPM consumers installed (the release's `tpm.test` role, made by
    /// `scripts/provision/make-tpm-test-image.sh`), with NAT. The TPM itself is the test's to
    /// attach. Override: `LIMINA_TEST_DISK_TPM`. Returns an error (the test should SKIP) when the
    /// image is missing — it is a machine-local golden, see `docs/images.md`.
    pub fn tpm_fedora_from_env() -> Result<GuestConfig> {
        let disk = match std::env::var("LIMINA_TEST_DISK_TPM") {
            Ok(p) => PathBuf::from(p),
            Err(_) => fedora_image("tpm.test"),
        };
        anyhow::ensure!(
            disk.exists(),
            "vTPM test disk not found at {disk:?}; make it with \
             `scripts/provision/make-tpm-test-image.sh` (or set LIMINA_TEST_DISK_TPM)"
        );
        let mut cfg = GuestConfig::fedora_from_env()?;
        if let Boot::Firmware { disk: d, .. } = &mut cfg.boot {
            *d = disk;
        }
        Ok(cfg.with_net())
    }

    /// L2 config that EFI-boots the Fedora image on **our GOP firmware** with a captured
    /// software-2D display + NAT — the vehicle for the *visual* boot test (firmware → GRUB →
    /// kernel rendered into the window, read via [`Guest::wait_for_capture`]). `with_net` forces
    /// a writable COW clone, so the shared image is never mutated and the guest can complete boot.
    ///
    /// Overrides: `LIMINA_FIRMWARE` (default [`DEFAULT_FIRMWARE`]), plus the usual
    /// `LIMINA_TEST_DISK`/`LIMINA_BIN`/`LIMINA_VMM_BIN`. Returns an error (the test should SKIP) if the
    /// firmware is missing — build it with `scripts/build-firmware.sh`.
    pub fn fedora_gop_from_env() -> Result<GuestConfig> {
        let firmware = built_firmware()?;
        let mut cfg = GuestConfig::fedora_from_env()?;
        if let Boot::Firmware { firmware: f, .. } = &mut cfg.boot {
            *f = firmware;
        }
        // software-2D display capture (the GOP scanout oracle) + NAT (writable clone + sshd).
        Ok(cfg.with_display(1280, 800).with_net())
    }

    /// L2 config that EFI-boots an **aarch64 installer ISO as the sole disk** on our GOP firmware
    /// (M10 Phase 3a — boot from install media). The ISO is `vda` (read-only); the firmware's El
    /// Torito + FAT driver stack discovers the embedded ESP and chainloads the ISO's bootloader
    /// (`\EFI\BOOT\BOOTAA64.EFI` → GRUB). There is **no `--kernel`, no separate root disk, and no
    /// guest agent / SSH** — pure firmware self-discovery; the test watches the firmware/GRUB
    /// **console** ([`Guest::wait_for`]) for the bootloader-reached signal.
    ///
    /// Overrides: `LIMINA_TEST_ISO` (default repo-root [`DEFAULT_TEST_ISO`]), `LIMINA_FIRMWARE`
    /// (default [`DEFAULT_FIRMWARE`]). Returns an error (the test should SKIP) if the GOP firmware
    /// or the ISO is missing — both are gitignored & large.
    pub fn iso_boot_from_env() -> Result<GuestConfig> {
        let firmware = built_firmware()?;
        let iso = std::env::var("LIMINA_TEST_ISO")
            .map(PathBuf::from)
            .unwrap_or_else(|_| repo_root().join(DEFAULT_TEST_ISO));
        anyhow::ensure!(
            iso.exists(),
            "test ISO not found at {iso:?} (set LIMINA_TEST_ISO); fetch an EFI-bootable aarch64 \
             installer ISO, e.g. {DEFAULT_TEST_ISO} from dl.fedoraproject.org"
        );

        // Build directly (not via `fedora_from_env`, which would require the Fedora root disk): the
        // ISO IS the boot disk. No display — GRUB still mirrors its menu to the firmware's serial
        // ConOut even with the GOP firmware, so a serial `wait_for` is the lean, deterministic signal
        // (the spike's GOP-scanout PNG is the separate visual proof; see spikes/m10-iso-boot).
        Ok(GuestConfig {
            limina_bin: resolve_bin("limina", "LIMINA_BIN")?,
            vmm_bin: resolve_bin("limina-vmm", "LIMINA_VMM_BIN")?,
            boot: Boot::Firmware {
                firmware,
                disk: iso,
                read_only: true,
            },
            vsock: None,
            display: None,
            cpus: 4,
            ram_mib: 4096,
            shutdown_grace: Duration::from_secs(grace_from_env()),
            console_input: false,
            console_channel: ConsoleChannel::Virtio,
            net: false,
            ssh_port: None,
            net_netd: false,
            net_mac: None,
            supervisor_log: false,
            terminal: false,
            control_socket: false,
            balloon_control: false,
            memory: None,
            reclaim: None,
            envs: Vec::new(),
            shares: Vec::new(),
            data_disks: Vec::new(),
            snapshot: false,
            restore_from: None,
            extra_supervisor_args: Vec::new(),
            ssh_target_check: false,
        })
    }

    /// L2 baseline-tier config: a **stock 4 KiB** Fedora that **autologins to a seated GNOME
    /// session**, EFI-booted on the GOP firmware. The vehicle for baseline-3D (virgl) tests that
    /// need a real GL session over SSH — this release's seated stock desktop, the same
    /// `Fedora-Workstation-<REL>.stock.test.raw` the other stock tests use (`accessible` autologins,
    /// so its `stock.test` snapshot is a seated session; see `docs/images.md`). Pair with
    /// [`with_coexist_display`](GuestConfig::with_coexist_display) +
    /// [`with_virgl_host_gl`](GuestConfig::with_virgl_host_gl) + [`with_net`](GuestConfig::with_net).
    ///
    /// Overrides: `LIMINA_TEST_DISK_BASELINE` (default = this release's `stock.test`),
    /// `LIMINA_FIRMWARE` (default [`DEFAULT_FIRMWARE`]), plus the usual
    /// `LIMINA_BIN`/`LIMINA_VMM_BIN`. Returns an error (the test should SKIP) if the GOP firmware
    /// or the baseline disk is missing.
    pub fn baseline_fedora_from_env() -> Result<GuestConfig> {
        let firmware = built_firmware()?;
        let disk = match std::env::var("LIMINA_TEST_DISK_BASELINE") {
            Ok(p) => PathBuf::from(p),
            Err(_) => fedora_image("stock.test"),
        };
        anyhow::ensure!(
            disk.exists(),
            "baseline (4 KiB autologin) disk not found at {disk:?} (set LIMINA_TEST_DISK_BASELINE); \
             this is the machine-local seated baseline, see memory `limina-fedora-access`"
        );
        let mut cfg = GuestConfig::fedora_from_env()?;
        cfg.boot = Boot::Firmware {
            firmware,
            disk,
            read_only: true, // with_net cow-clones to a writable disk; the source stays pristine
        };
        Ok(cfg)
    }

    /// L1 config: our tiny direct-boot guest (kernel Image + virtio-fs rootfs).
    ///
    /// Build it first with `scripts/build-test-guest.sh`. Overrides: `LIMINA_BIN`,
    /// `LIMINA_VMM_BIN`, `LIMINA_TEST_KERNEL`, `LIMINA_TEST_ROOTFS`, `LIMINA_TEST_CMDLINE`,
    /// `LIMINA_TEST_SHUTDOWN_GRACE`.
    pub fn l1_from_env() -> Result<GuestConfig> {
        let guest_dir = repo_root().join("target/test-guest");
        let kernel = std::env::var("LIMINA_TEST_KERNEL")
            .map(PathBuf::from)
            .unwrap_or_else(|_| guest_dir.join("Image"));
        let rootfs = std::env::var("LIMINA_TEST_ROOTFS")
            .map(PathBuf::from)
            .unwrap_or_else(|_| guest_dir.join("rootfs"));
        anyhow::ensure!(
            kernel.exists() && rootfs.exists(),
            "L1 guest missing ({kernel:?} / {rootfs:?}); run scripts/build-test-guest.sh"
        );
        let cmdline = std::env::var("LIMINA_TEST_CMDLINE")
            .unwrap_or_else(|_| "console=ttyAMA0 rootfstype=virtiofs rw init=/init".to_string());

        Ok(GuestConfig {
            limina_bin: resolve_bin("limina", "LIMINA_BIN")?,
            vmm_bin: resolve_bin("limina-vmm", "LIMINA_VMM_BIN")?,
            boot: Boot::Kernel {
                kernel,
                rootfs,
                cmdline,
            },
            vsock: None,
            display: None,
            cpus: 2,
            ram_mib: 1024,
            shutdown_grace: Duration::from_secs(grace_from_env()),
            console_input: false,
            console_channel: ConsoleChannel::Virtio,
            net: false,
            ssh_port: None,
            net_netd: false,
            net_mac: None,
            supervisor_log: false,
            terminal: false,
            control_socket: false,
            balloon_control: false,
            memory: None,
            reclaim: None,
            envs: Vec::new(),
            shares: Vec::new(),
            data_disks: Vec::new(),
            snapshot: false,
            restore_from: None,
            extra_supervisor_args: Vec::new(),
            ssh_target_check: false,
        })
    }

    /// Minimal config for a bare-metal `--kernel` Image with no guest userspace — the harness
    /// just boots it and observes how the VM ends (e.g. `spikes/hvf-trap-probe`, which probes
    /// libkrun's HVF PSCI handling and then powers itself off). `rootfs` is a throwaway dir the
    /// guest never mounts (libkrun still exports it over virtio-fs); we point it at the Image's
    /// own directory so it always exists.
    pub fn raw_kernel(kernel: PathBuf) -> Result<GuestConfig> {
        let rootfs = kernel
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(repo_root);
        Ok(GuestConfig {
            limina_bin: resolve_bin("limina", "LIMINA_BIN")?,
            vmm_bin: resolve_bin("limina-vmm", "LIMINA_VMM_BIN")?,
            boot: Boot::Kernel {
                kernel,
                rootfs,
                cmdline: "console=ttyAMA0".to_string(),
            },
            vsock: None,
            display: None,
            cpus: 1,
            ram_mib: 512,
            shutdown_grace: Duration::from_secs(grace_from_env()),
            console_input: false,
            console_channel: ConsoleChannel::Virtio,
            net: false,
            ssh_port: None,
            net_netd: false,
            net_mac: None,
            supervisor_log: false,
            terminal: false,
            control_socket: false,
            balloon_control: false,
            memory: None,
            reclaim: None,
            envs: Vec::new(),
            shares: Vec::new(),
            data_disks: Vec::new(),
            snapshot: false,
            restore_from: None,
            extra_supervisor_args: Vec::new(),
            ssh_target_check: false,
        })
    }

    /// Enhanced-tier config: our custom **16 KiB-page** kernel direct-booting the in-repo
    /// Fedora image's btrfs root (no initramfs), with the coexist (venus) GPU and NAT so a
    /// test can SSH in and confirm venus. A 16 KiB guest places host-visible virtio-gpu blobs
    /// on 16 KiB boundaries, so `hv_vm_map` accepts them and venus works (vs the stock 4 KiB
    /// guest, which degrades to llvmpipe) — see memory `limina-tier2-venus`.
    ///
    /// Build the kernel first: `scripts/build-test-kernel.sh PAGESIZE=16k`. Overrides:
    /// `LIMINA_TEST_KERNEL_16K` (default `target/test-guest/kernel/Image-16k`), `LIMINA_TEST_DISK`,
    /// plus the usual `LIMINA_BIN`/`LIMINA_VMM_BIN`. Returns an error (the test should SKIP) if the
    /// 16 KiB kernel or the disk is missing.
    pub fn enhanced_fedora_from_env() -> Result<GuestConfig> {
        let kernel = std::env::var("LIMINA_TEST_KERNEL_16K")
            .map(PathBuf::from)
            .unwrap_or_else(|_| repo_root().join("target/test-guest/kernel/Image-16k"));
        anyhow::ensure!(
            kernel.exists(),
            "16 KiB kernel not found at {kernel:?}; build it with \
             `scripts/build-test-kernel.sh PAGESIZE=16k` (or set LIMINA_TEST_KERNEL_16K)"
        );
        let disk = match std::env::var("LIMINA_TEST_DISK") {
            Ok(p) => PathBuf::from(p),
            Err(_) => fedora_image("stock.test"),
        };
        anyhow::ensure!(
            disk.exists(),
            "guest disk not found at {disk:?} (set LIMINA_TEST_DISK)"
        );

        Ok(GuestConfig {
            limina_bin: resolve_bin("limina", "LIMINA_BIN")?,
            vmm_bin: resolve_bin("limina-vmm", "LIMINA_VMM_BIN")?,
            boot: Boot::KernelDisk {
                kernel,
                disk,
                // vda3 = Fedora's btrfs root (subvol=root); selinux=0 keeps a custom-kernel
                // boot simple; ttyAMA0 surfaces the kernel/login banner in the console capture.
                // systemd.zram=0: the injected test kernel has no zram module, and Fedora's
                // zram-generator otherwise emits dev-zram0.swap, which sysinit waits 45 s for
                // (50 s to sshd instead of 6 s, measured 2026-09-16). The token disables the
                // generator; the image keeps its zram config, as a stock guest does.
                cmdline: "root=/dev/vda3 rootflags=subvol=root rootfstype=btrfs rw selinux=0 \
                          console=ttyAMA0 systemd.zram=0"
                    .to_string(),
            },
            vsock: None,
            display: None,
            cpus: 4,
            ram_mib: 4096,
            shutdown_grace: Duration::from_secs(grace_from_env()),
            console_input: false,
            console_channel: ConsoleChannel::Virtio,
            net: false,
            ssh_port: None,
            net_netd: false,
            net_mac: None,
            supervisor_log: false,
            terminal: false,
            control_socket: false,
            balloon_control: false,
            memory: None,
            reclaim: None,
            envs: Vec::new(),
            shares: Vec::new(),
            data_disks: Vec::new(),
            snapshot: false,
            restore_from: None,
            extra_supervisor_args: Vec::new(),
            ssh_target_check: false,
        })
    }

    /// **The enhanced-tier L2 vehicle**: EFI-boot the **seated ENHANCED test golden**
    /// (`Fedora-Workstation-<REL>.enhanced.test.raw`, override `LIMINA_TEST_DISK_ENH`) through the
    /// GOP firmware — the guest's OWN installed 16k kernel + initrd, enforcing SELinux, exactly as
    /// production boots it (`cargo xtask run --disk`). The image is the RPM-delivered enhanced
    /// tier (16k kernel + venus mesa at `/usr`) with gdm autologin to a gnome-shell-on-venus
    /// session, plus the test tooling baked in — `apitrace`/`eglretrace` and
    /// `/opt/gfxreconstruct/bin/gfxrecon-replay` (see `docs/images.md`). Use it for anything that
    /// needs a *running graphical session*, the real classic-vrend world next to venus, or simply
    /// the shipped enhanced kernel (virtio-fs on ≥7.1, vCPU hotplug, s2idle with every device
    /// freezing). The only L2 boots that still inject a test kernel are the
    /// [`enhanced_fedora_from_env`](GuestConfig::enhanced_fedora_from_env) ones, which exist to
    /// exercise the 16 KiB-kernel-on-stock-userspace mix.
    ///
    /// No display is attached by default; a venus test adds `with_coexist_display`, and
    /// [`Guest::boot`] then wires KosmicKrisp automatically — see [`kosmickrisp_icd`]; a
    /// venus-requiring test should still SKIP up front when KK is absent (so it doesn't silently
    /// run on the software-2D fallback). Overrides: `LIMINA_FIRMWARE`, `LIMINA_TEST_DISK_ENH`,
    /// plus the usual `LIMINA_BIN`/`LIMINA_VMM_BIN`. Returns an error (the test should SKIP) if the
    /// GOP firmware or the enhanced disk is missing; it does not need any test kernel.
    ///
    /// The host offers the Metal transport, which the enhanced images' vendor GPU drivers take:
    /// the desktop and its clients run on it. `LIMINA_TEST_TRANSPORT=venus` runs them on venus.
    /// The synoik config inherits it; the KDE one does not. See [`metal::enhanced_on_transport`].
    pub fn seated_efi_fedora_from_env() -> Result<GuestConfig> {
        let disk = match std::env::var("LIMINA_TEST_DISK_ENH") {
            Ok(p) => PathBuf::from(p),
            Err(_) => fedora_image("enhanced.test"),
        };
        anyhow::ensure!(
            disk.exists(),
            "seated enhanced disk not found at {disk:?} (set LIMINA_TEST_DISK_ENH); this is the \
             machine-local enhanced test golden, see docs/images.md"
        );
        let cfg = GuestConfig::seated_efi_fedora_from_env_with_disk(disk)?;
        Ok(if metal::enhanced_on_transport() {
            cfg.with_env("LIMINA_GPU_METAL", "1")
        } else {
            cfg
        })
    }

    /// The seated EFI boot of [`GuestConfig::seated_efi_fedora_from_env`] on a given disk.
    fn seated_efi_fedora_from_env_with_disk(disk: PathBuf) -> Result<GuestConfig> {
        let firmware = built_firmware()?;
        let mut cfg = GuestConfig::fedora_from_env()?;
        cfg.boot = Boot::Firmware {
            firmware,
            disk,
            read_only: true, // with_net cow-clones to a writable disk; the source stays pristine
        };
        Ok(cfg)
    }

    /// Like [`GuestConfig::seated_efi_fedora_from_env`], but booting the **metal** test image with
    /// the native-context GPU transport on: the stock-kernel seated desktop with limina's vendor
    /// GPU drivers installed by `scripts/provision/deliver-metal-transport.sh` (see [`metal`]), so
    /// gnome-shell and its clients run on the transport. `LIMINA_TEST_DISK_METAL` overrides.
    pub fn metal_efi_fedora_from_env() -> Result<GuestConfig> {
        Ok(Self::metal_image_efi_fedora_from_env()?.with_env("LIMINA_GPU_METAL", "1"))
    }

    /// The metal test image **without** the transport: the same installed guest, on a host that
    /// does not offer it, which must come up stock.
    pub fn metal_image_efi_fedora_from_env() -> Result<GuestConfig> {
        let disk = match std::env::var("LIMINA_TEST_DISK_METAL") {
            Ok(p) => PathBuf::from(p),
            Err(_) => fedora_image("metal.test"),
        };
        anyhow::ensure!(
            disk.exists(),
            "metal test disk not found at {disk:?} (set LIMINA_TEST_DISK_METAL): clone the \
             stock.test golden and run scripts/provision/deliver-metal-transport.sh on it, see \
             docs/images.md"
        );
        GuestConfig::seated_efi_fedora_from_env_with_disk(disk)
    }

    /// Like [`GuestConfig::seated_efi_fedora_from_env`], but booting the **synoik** enhanced image
    /// — the same enhanced userspace with synoik, our Vulkan compositor, in place of
    /// gnome-shell/mutter.
    ///
    /// The disk is the release's `enhanced.synoik` role; `LIMINA_TEST_DISK_SYNOIK` overrides for a
    /// deliberate different disk (e.g. an older clone, to check the test discriminates).
    ///
    /// **EFI is load-bearing here, not stylistic.** The injected 6.12 test kernel (`Image-16k`,
    /// built *before* the 2026-08-04 drop of our two virtio-gpu plane commits — `74ae69adc645`
    /// advertise `DRM_FORMAT_MOD_LINEAR`, `1f4c2049b30b` widen the primary plane format list) still
    /// advertises LINEAR, so synoik's format negotiation succeeds on it whatever the compositor
    /// does — a test injecting it would be green today and blind to the whole failure class. Only
    /// the guest's **own installed kernel**, booted through the GOP firmware, meets a stock
    /// virtio-gpu plane. See `docs/images.md` §KNOWN DRIFT.
    ///
    /// Overrides: `LIMINA_TEST_DISK_SYNOIK`, `LIMINA_FIRMWARE`, plus the usual
    /// `LIMINA_BIN`/`LIMINA_VMM_BIN`. Returns an error (the test should SKIP) if the GOP firmware
    /// or the synoik image is missing — it is a machine-local golden, see `docs/images.md`.
    pub fn seated_efi_synoik_from_env() -> Result<GuestConfig> {
        let disk = match std::env::var("LIMINA_TEST_DISK_SYNOIK") {
            Ok(p) => PathBuf::from(p),
            Err(_) => fedora_image("enhanced.synoik"),
        };
        anyhow::ensure!(
            disk.exists(),
            "synoik enhanced disk not found at {disk:?} (set LIMINA_TEST_DISK_SYNOIK); this is a \
             machine-local golden, see docs/images.md"
        );
        let mut cfg = GuestConfig::seated_efi_fedora_from_env()?;
        match &mut cfg.boot {
            Boot::Firmware { disk: d, .. } => *d = disk,
            other => anyhow::bail!("seated_efi_fedora_from_env built an unexpected boot {other:?}"),
        }
        Ok(cfg)
    }

    /// Like [`GuestConfig::seated_efi_fedora_from_env`], but booting the **KDE Plasma** enhanced
    /// image — the same enhanced userspace with GDM autologin into Plasma, so KWin composites on
    /// virgl/vrend where the GNOME golden runs mutter.
    ///
    /// The host never offers the Metal transport here, whatever `LIMINA_TEST_TRANSPORT` says: the
    /// KDE tests guard the vrend path, and a KWin offered the transport composites on zink over it.
    ///
    /// The disk is the release's `enhanced.kde` role.
    /// Overrides: `LIMINA_TEST_DISK_KDE`, `LIMINA_FIRMWARE`, plus the usual
    /// `LIMINA_BIN`/`LIMINA_VMM_BIN`. Returns an error (the test should SKIP) if the GOP firmware
    /// or the KDE image is missing — it is a machine-local golden, see `docs/images.md`.
    pub fn seated_efi_kde_from_env() -> Result<GuestConfig> {
        let disk = match std::env::var("LIMINA_TEST_DISK_KDE") {
            Ok(p) => PathBuf::from(p),
            Err(_) => fedora_image("enhanced.kde"),
        };
        anyhow::ensure!(
            disk.exists(),
            "KDE enhanced disk not found at {disk:?} (set LIMINA_TEST_DISK_KDE); this is a \
             machine-local golden, see docs/images.md"
        );
        GuestConfig::seated_efi_fedora_from_env_with_disk(disk)
    }

    /// Append a verbatim extra flag to the `limina` supervisor command line.
    pub fn with_supervisor_arg(mut self, arg: &str) -> GuestConfig {
        self.extra_supervisor_args.push(arg.to_string());
        self
    }

    /// Attach the default NIC (`--net`): vmnet shared with limina-netd to fall back on, and the
    /// SSH forward on a pre-allocated port.
    pub fn with_net(mut self) -> GuestConfig {
        self.net = true;
        self
    }

    /// Like [`with_net`](GuestConfig::with_net) but on `limina-netd` alone (`--net-netd`), with the
    /// same SSH forward on its pre-allocated port.
    pub fn with_net_netd(mut self) -> GuestConfig {
        self.net = true;
        self.net_netd = true;
        self
    }

    /// Like [`with_net`](GuestConfig::with_net) but pin the inbound SSH forward to a specific
    /// host `port` (`--ssh-port`) instead of the default 2222. Give two concurrent VMs distinct
    /// ports so they can run in parallel without colliding on the host port;
    /// [`Guest::wait_for_ssh`]/[`Guest::ssh_exec`] then target that VM's own port.
    pub fn with_ssh_port(mut self, port: u16) -> GuestConfig {
        self.net = true;
        self.ssh_port = Some(port);
        self
    }

    /// Like [`with_net`](GuestConfig::with_net) but give the guest NIC a custom MAC
    /// (`--net-mac`) — the managed-VM path, which passes the VM's persistent MAC.
    pub fn with_net_mac(mut self, mac: &str) -> GuestConfig {
        self.net = true;
        self.net_mac = Some(mac.to_string());
        self
    }

    /// Attach a virtio-gpu display at `width`x`height` and capture presented frames. Use
    /// [`Guest::display_capture_path`]/[`Guest::wait_for_capture`] after boot to read the
    /// captured PNG. The L1 init draws a deterministic pattern to `/dev/fb0` and forces a
    /// flush, so the present is explicit rather than relying on fbcon's deferred I/O.
    pub fn with_display(mut self, width: u32, height: u32) -> GuestConfig {
        self.display = Some(DisplayCfg {
            width,
            height,
            software_2d: true,
            sink: DisplaySink::Png,
            pool: 1,
        });
        self
    }

    /// Configure a scanout **pool** of `pool` displays instead of one. Slot 0 boots connected
    /// at the size the display builder set; every other slot boots disconnected, waiting for a
    /// [`Guest::update_display`] to give it an identity and connect it. `num_scanouts` is
    /// virtio-gpu config-space state, so this is the only place the count can be chosen — a
    /// display cannot be added to a running device. Call after a display builder.
    pub fn with_display_pool(mut self, pool: u32) -> GuestConfig {
        let display = self
            .display
            .as_mut()
            .expect("with_display_pool needs a display builder first");
        display.pool = pool;
        self
    }

    /// Attach a virtio-gpu display running the default **coexist** device (software-2D 2D +
    /// venus 3D) — i.e. *without* `--gpu-software-2d`, so venus is available. Use when a test
    /// needs the GPU device present to probe 3D (e.g. `vulkaninfo` over SSH) rather than to
    /// assert on captured 2D pixels. See [`GuestConfig::enhanced_fedora_from_env`].
    pub fn with_coexist_display(mut self, width: u32, height: u32) -> GuestConfig {
        self.display = Some(DisplayCfg {
            width,
            height,
            software_2d: false,
            sink: DisplaySink::Png,
            pool: 1,
        });
        // A coexist display runs virglrenderer's `vrend` half (host GL via zink-on-KK), whose
        // `virgl_renderer_init` dlopens libEGL at startup — so a coexist boot ALWAYS needs the
        // host-GL worker env, or the worker aborts with "Couldn't open libEGL.dylib" before the
        // guest even comes up. Wire it here so every coexist test (venus, venus_replay, the stock
        // render test) gets it automatically; `with_virgl_host_gl` is idempotent, so an explicit
        // call afterwards is a harmless no-op. (KK absent → `Guest::boot` degrades to software-2D,
        // which doesn't touch libEGL, so the env is set-but-unused and still harmless.)
        self.with_virgl_host_gl()
    }

    /// A coexist display shown in a **real native window** (`--window`) at a pinned
    /// resolution, instead of captured to a PNG.
    ///
    /// Use this — and only this — when the subject under test is the SUPERVISOR's own
    /// frame-apply path. `--display-capture` boots never enter `window::run`, so a capture
    /// boot exercises none of the window's per-scanout state and would pass green against a
    /// window that leaks a framebuffer per frame (which is exactly what limina `8e00d94`
    /// fixed). Pinning `--display-resolution` to `width`x`height` keeps the scanout size
    /// independent of whichever host screen the window opens on, so byte thresholds and
    /// surface counts mean the same thing on every rig.
    ///
    /// A window really does open during the run, so a test using this belongs in the
    /// EXCLUSIVE set in `.config/nextest.toml` — it should not overlap other guests.
    pub fn with_windowed_coexist_display(mut self, width: u32, height: u32) -> GuestConfig {
        self.display = Some(DisplayCfg {
            width,
            height,
            software_2d: false,
            sink: DisplaySink::Window,
            pool: 1,
        });
        self.with_virgl_host_gl()
    }

    /// A coexist display with no window whose frames still reach the supervisor
    /// (`--headless-capture`), so [`Guest::stills`] and `limina debug <vm> capture start|stop`
    /// work on a headless run. There is no PNG: [`Guest::read_capture`] fails on it.
    pub fn with_headless_capture_display(mut self, width: u32, height: u32) -> GuestConfig {
        self.display = Some(DisplayCfg {
            width,
            height,
            software_2d: false,
            sink: DisplaySink::HeadlessCapture,
            pool: 1,
        });
        self.with_virgl_host_gl()
    }

    /// Wire the **zink-on-KosmicKrisp host GL** worker environment so virglrenderer's `vrend`
    /// resolves its host GL to our Mesa build (the baseline-tier virgl path). Mirrors
    /// `spikes/virgl-zink-kk/boot-virgl-guest.sh`: point the dynamic loader and Mesa at the
    /// zink-on-KK prefix + our EGL-enabled epoxy, force the zink gallium driver, and pick the
    /// surfaceless EGL platform. These are HOST env vars on the worker (codesigned with
    /// `allow-dyld-environment-variables`, so `DYLD_*` survives); the worker propagates them from
    /// the supervisor it is spawned from. The KK Vulkan ICD itself is wired automatically by
    /// [`Guest::boot`] for any coexist display. No-op-safe: a test should still SKIP up front when
    /// [`zink_kk_mesa_prefix`] / [`kosmickrisp_icd`] are absent (else vrend can't bring up host GL).
    ///
    /// Production will instead bundle these dylibs in the `.app` via `@rpath` (no `DYLD_*`); this
    /// is the dev/test path. Pair with [`with_coexist_display`](GuestConfig::with_coexist_display).
    pub fn with_virgl_host_gl(mut self) -> GuestConfig {
        let prefix = zink_kk_mesa_prefix()
            .unwrap_or_else(|| PathBuf::from("/Volumes/mesa-cs/zink-kk-prefix"));
        let epoxy = repo_root().join("third_party/epoxy-egl-prefix");
        let dyld = format!(
            "{}/lib:{}/lib:/opt/homebrew/lib",
            prefix.display(),
            epoxy.display()
        );
        let drivers = format!("{}/lib", prefix.display());
        // Since the MTL4 rebase, mesa's zink dlopens "@rpath/libvulkan.1.dylib" and
        // the installed libgallium carries no matching LC_RPATH (meson strips build rpaths at
        // install), so the dlopen fails → `virgl_renderer_init` fails → the worker silently
        // degrades to software-2D and every seated/venus test dies downstream (caught live:
        // a full suite run failed this way). DYLD_LIBRARY_PATH intercepts by leaf
        // name BEFORE rpath resolution — but pointing it at all of /opt/homebrew/lib would
        // shadow every Homebrew leaf name for the whole process tree, so use a shim dir
        // holding ONLY the Vulkan loader symlink (same shim as boot-enhanced-efi-kk.sh).
        let shim = prefix.join("vulkan-rpath");
        let _ = std::fs::create_dir_all(&shim);
        let shim_loader = shim.join("libvulkan.1.dylib");
        if !shim_loader.exists() {
            let _ = std::os::unix::fs::symlink("/opt/homebrew/lib/libvulkan.1.dylib", &shim_loader);
        }
        let shim = shim.display().to_string();
        for (k, v) in [
            ("DYLD_LIBRARY_PATH", shim.as_str()),
            ("DYLD_FALLBACK_LIBRARY_PATH", dyld.as_str()),
            ("MESA_LOADER_DRIVER_OVERRIDE", "zink"),
            ("GALLIUM_DRIVER", "zink"),
            ("LIBGL_DRIVERS_PATH", drivers.as_str()),
            ("EGL_PLATFORM", "surfaceless"),
        ] {
            // Idempotent: `with_coexist_display` already applies these, and a test may also call
            // this explicitly — don't double-push (a caller's own override of a key also wins).
            if !self.envs.iter().any(|(ek, _)| ek == k) {
                self.envs.push((k.to_string(), v.to_string()));
            }
        }
        self
    }

    /// Append `extra` to the guest kernel cmdline (direct-kernel boots only). E.g.
    /// `systemd.unit=multi-user.target` to boot without a graphical session — useful when a
    /// test must manipulate the GPU device (driver unbind/rebind) without a compositor
    /// holding `card0`. No-op for firmware boots (the cmdline is GRUB-owned there).
    pub fn with_cmdline_extra(mut self, extra: &str) -> GuestConfig {
        match &mut self.boot {
            Boot::Kernel { cmdline, .. } | Boot::KernelDisk { cmdline, .. } => {
                cmdline.push(' ');
                cmdline.push_str(extra);
            }
            Boot::Firmware { .. } => {}
        }
        self
    }

    /// Enable the guest vsock agent on `port`: the host listens on a UNIX socket and the
    /// kernel cmdline gets `limina.agent_port=<port>` so the init runs the agent. Kernel
    /// boot only (the L1 guest). The HARNESS drives the host side of the protocol
    /// (`agent_accept`) — limina passes the vsock plumbing through and stays out of it.
    pub fn with_vsock(mut self, port: u32) -> GuestConfig {
        let socket_path = std::env::temp_dir().join(format!(
            "limina-vsock-{}-{}.sock",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        if let Boot::Kernel { cmdline, .. } = &mut self.boot {
            cmdline.push_str(&format!(" limina.agent_port={port}"));
        }
        self.vsock = Some(VsockCfg { port, socket_path });
        self
    }

    /// Wire the vsock bridge for the **M7 USB/IP mock-attach** test: same plumbing as
    /// [`with_vsock`](GuestConfig::with_vsock) (host listens on a unix socket, guest connects to
    /// `CID_HOST:port`), but the init runs the USB/IP *client* (`limina.usb_attach=<port>`) instead
    /// of the control agent. The test then [`accept_usbip_mock`](Guest::accept_usbip_mock)s the
    /// connection and serves the hardware-free CDC-ACM mock on it. Kernel boot only.
    pub fn with_usbip_vsock(mut self, port: u32) -> GuestConfig {
        let socket_path = std::env::temp_dir().join(format!(
            "limina-usbip-{}-{}.sock",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        if let Boot::Kernel { cmdline, .. } = &mut self.boot {
            cmdline.push_str(&format!(" limina.usb_attach={port}"));
        }
        self.vsock = Some(VsockCfg { port, socket_path });
        self
    }

    /// Run the guest agent against the **supervisor-owned** control plane (the product
    /// path): append the `limina.agent_port=` cmdline token at the well-known
    /// [`limina_proto::CONTROL_PORT`] WITHOUT binding a harness-side socket — limina itself
    /// binds the control socket and serves HELLO/WELCOME/SHUTDOWN. Direct-kernel boots only.
    pub fn with_control_agent(mut self) -> GuestConfig {
        match &mut self.boot {
            Boot::Kernel { cmdline, .. } | Boot::KernelDisk { cmdline, .. } => {
                cmdline.push_str(&format!(
                    " limina.agent_port={}",
                    limina_proto::CONTROL_PORT
                ));
            }
            Boot::Firmware { .. } => {}
        }
        self
    }

    /// Check that ssh reaches THIS VM: once [`Guest::wait_for_ssh`] has a session, the guest's
    /// debug port must name this guest's supervisor (`supervisor_pid`). Every test image shares
    /// one login, so a forward that lands on another VM passes every other check. Off by
    /// default: it turns the `debug-port` lever on for the run (`LIMINA_DEBUG_PORT=1`, which
    /// changes no device — the port is always on the bus) and needs root in the guest, so a
    /// stock-floor verdict should not depend on it.
    pub fn with_ssh_target_check(mut self) -> GuestConfig {
        self.ssh_target_check = true;
        self.with_env("LIMINA_DEBUG_PORT", "1")
    }

    /// Capture the supervisor's stderr (its log) into the scratch dir for assertions.
    pub fn with_supervisor_log(mut self) -> GuestConfig {
        self.supervisor_log = true;
        self
    }

    /// Start the supervisor in a terminal that [`Guest::close_terminal`] closes under it. What it
    /// writes there is its log ([`GuestConfig::with_supervisor_log`]).
    pub fn with_terminal(mut self) -> GuestConfig {
        self.terminal = true;
        self.with_supervisor_log()
    }

    /// Enable host-side VM snapshot/suspend (M9): the worker gets `--snapshot-file
    /// <scratch>/snapshot`, so [`Guest::snapshot`] can trigger a suspend + auto-resume cycle.
    pub fn with_snapshot(mut self) -> GuestConfig {
        self.snapshot = true;
        self
    }

    /// Resume from a VM snapshot (M9): arms `--snapshot-file` at the given path so the
    /// supervisor's auto-resume consumes it (single-use rename to `.consumed`) and the worker
    /// restores RAM + vCPUs + GIC instead of cold-booting. Pass the snapshot file a previous
    /// suspended [`Guest`] wrote (from [`Guest::snapshot_path`]); keep that Guest alive until this
    /// one has booted, since the file lives in its scratch dir. Use the SAME cpus/ram/boot config.
    pub fn restore_from(mut self, snapshot: impl Into<PathBuf>) -> GuestConfig {
        self.restore_from = Some(snapshot.into());
        self
    }

    /// Pin the supervisor-owned control socket to a known scratch path so the harness can
    /// connect to the plane as a peer itself (playing e.g. a clipboard-capable agent —
    /// protocol-identical to a guest connecting through the vsock bridge). Pair with
    /// [`Guest::connect_control`].
    pub fn with_control_socket(mut self) -> GuestConfig {
        self.control_socket = true;
        self
    }

    /// Bind a runtime balloon control socket (M6 dynamic memory) at a known scratch path, so the
    /// harness can drive the target with [`Guest::set_balloon_target`] and read [`Guest::balloon_stats`].
    pub fn with_balloon_control(mut self) -> GuestConfig {
        self.balloon_control = true;
        self
    }

    /// Set the dynamic-memory range `MIN..MAX` MiB (M6): the supervisor allocates `MAX` RAM and runs
    /// the PSI autoballoon policy. Pair with [`with_control_socket`](GuestConfig::with_control_socket)
    /// (to inject `MemPressure` as a peer) and [`with_balloon_control`](GuestConfig::with_balloon_control)
    /// (to read back the target the policy commands).
    pub fn with_memory(mut self, min_mib: usize, max_mib: usize) -> GuestConfig {
        self.memory = Some((min_mib, max_mib));
        self.ram_mib = max_mib;
        self
    }

    /// Select the autoballoon `--reclaim` mode (`disabled`/`light`/`moderate`/`aggressive`;
    /// the supervisor defaults to moderate). Only meaningful with [`GuestConfig::with_memory`].
    pub fn with_reclaim(mut self, mode: &str) -> GuestConfig {
        self.reclaim = Some(mode.to_string());
        self
    }

    /// Set an environment variable on the spawned supervisor (e.g. `LIMINA_PASTEBOARD` to
    /// point the clipboard bridge at a private named pasteboard).
    pub fn with_env(mut self, key: &str, value: &str) -> GuestConfig {
        self.envs.push((key.to_string(), value.to_string()));
        self
    }

    /// Share a host directory into the guest (`--share name=path`): virtiofs tag
    /// `limina-<name>`, auto-mounted at `/media/<name>` by the guest init/agent.
    pub fn with_share(mut self, name: &str, host_dir: &Path) -> GuestConfig {
        self.shares
            .push((name.to_string(), host_dir.to_path_buf(), false));
        self
    }

    /// Like [`GuestConfig::with_share`], but read-only (`--share name=path:ro`).
    pub fn with_share_ro(mut self, name: &str, host_dir: &Path) -> GuestConfig {
        self.shares
            .push((name.to_string(), host_dir.to_path_buf(), true));
        self
    }

    /// Attach a blank, writable data disk of `size_bytes` after the boot disk (M10). The harness
    /// creates a sparse raw in the scratch dir; the guest sees it as the next `vdX` (e.g. `vdb`),
    /// unformatted. Repeatable; disks attach in call order.
    pub fn with_blank_data_disk(mut self, size_bytes: u64) -> GuestConfig {
        self.data_disks.push(DataDisk::Blank { size_bytes });
        self
    }

    /// Attach a blank, writable **qcow2** data disk of `size_bytes` *virtual* size after the boot
    /// disk (M10 Phase 4). Created via `qemu-img` in scratch; the physical file is tiny, so the
    /// guest sees the full size only if the worker auto-detects the qcow2 format.
    pub fn with_qcow2_data_disk(mut self, size_bytes: u64) -> GuestConfig {
        self.data_disks.push(DataDisk::BlankQcow2 { size_bytes });
        self
    }

    /// Attach the disk at `path` itself, writable, not a clone: for a test of the volume it is on.
    pub fn with_data_disk_in_place(mut self, path: &Path) -> GuestConfig {
        self.data_disks.push(DataDisk::InPlace {
            path: path.to_path_buf(),
        });
        self
    }

    /// Attach an existing image as a data disk after the boot disk (M10). Read-write images are
    /// cow-cloned into scratch first (the shared source is never mutated); `read_only` attaches
    /// the source in place as `:ro`.
    pub fn with_data_disk(mut self, path: &Path, read_only: bool) -> GuestConfig {
        self.data_disks.push(DataDisk::Existing {
            path: path.to_path_buf(),
            read_only,
        });
        self
    }

    /// Append a whitespace-separated token to the kernel cmdline (direct-kernel boots
    /// only) — e.g. a `limina.*` mode flag the guest init understands.
    pub fn with_cmdline_token(mut self, token: &str) -> GuestConfig {
        match &mut self.boot {
            Boot::Kernel { cmdline, .. } | Boot::KernelDisk { cmdline, .. } => {
                cmdline.push(' ');
                cmdline.push_str(token);
            }
            Boot::Firmware { .. } => {}
        }
        self
    }

    /// Enable an interactive console: the harness feeds the guest console input via a FIFO
    /// (see [`Guest::console_send`]) on top of capturing output. Pair with a guest that
    /// reads the console — e.g. the L1 init's echo mode (`limina.console_echo`).
    ///
    /// This routes the console over **virtio-console (`hvc0`)**, the robust queue-based data
    /// console. (For the PL011 serial tty instead, use [`with_serial_input`].) To make hvc0
    /// the guest's `/dev/console` (so both kernel log and the init's I/O flow through it) we
    /// swap `console=ttyAMA0` → `console=hvc0` on the kernel cmdline.
    pub fn with_console_input(mut self) -> GuestConfig {
        self.console_input = true;
        self.console_channel = ConsoleChannel::Virtio;
        if let Boot::Kernel { cmdline, .. } = &mut self.boot {
            *cmdline = cmdline.replace("console=ttyAMA0", "console=hvc0");
        }
        self
    }

    /// Enable an interactive console over the **PL011 serial tty** (`ttyAMA0`) — the
    /// firmware/early-boot console, now also a working interactive serial shell after the
    /// halfword-MMIO fix (M2.5 Track A). Unlike [`with_console_input`] this keeps
    /// `console=ttyAMA0`, so the guest's `/dev/console` is the PL011 and both kernel log
    /// and the init's I/O flow through it. The harness feeds input via a FIFO on the same
    /// `--console`/`--console-input` device path (see [`Guest::console_send`]).
    pub fn with_serial_input(mut self) -> GuestConfig {
        self.console_input = true;
        self.console_channel = ConsoleChannel::Serial;
        self
    }

    /// Append `extra` (space-prefixed) to the kernel command line. Kernel boot only.
    pub fn append_cmdline(mut self, extra: &str) -> GuestConfig {
        if let Boot::Kernel { cmdline, .. } = &mut self.boot {
            cmdline.push(' ');
            cmdline.push_str(extra);
        }
        self
    }
}

/// Supervisor power-off grace (seconds), from `LIMINA_TEST_SHUTDOWN_GRACE` or 3.
fn grace_from_env() -> u64 {
    std::env::var("LIMINA_TEST_SHUTDOWN_GRACE")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(3)
}

/// Repo root, derived from this crate's compile-time manifest dir
/// (`crates/limina-test` -> repo root).
pub fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Monotonic-ish unique suffix for scratch files (avoids `Math.random`/time deps).
static SEQ: AtomicU64 = AtomicU64::new(0);

/// A running guest under supervision. Drop tears it down so a panicking assertion can
/// never leak a live VM.
pub struct Guest {
    /// The supervisor child process.
    child: Child,
    /// Supervisor pid (for explicit signalling).
    pid: libc::pid_t,
    /// Where the guest serial console is captured.
    console_path: PathBuf,
    /// Scratch dir holding the console capture; removed on drop.
    scratch: PathBuf,
    /// Worker binary path, used by the orphan safety-net.
    vmm_bin: PathBuf,
    /// The `limina` binary this guest runs under, for the CLI verbs a user would reach for
    /// (`limina stop`, `limina debug`).
    limina_bin: PathBuf,
    /// Host vsock listener (bound before boot so the guest agent can connect).
    vsock_listener: Option<UnixListener>,
    /// vsock socket path, removed on drop.
    vsock_socket: Option<PathBuf>,
    /// Captured-scanout PNG path (inside `scratch`), if a display was configured.
    capture_png: Option<PathBuf>,
    /// Runtime display-resize control socket (inside `scratch`), bound by the worker when a
    /// display is attached. See [`Guest::resize_display`].
    resize_socket: Option<PathBuf>,
    /// Runtime balloon control socket (inside `scratch`), bound by the worker when
    /// [`GuestConfig::balloon_control`] is set. See [`Guest::set_balloon_target`].
    balloon_socket: Option<PathBuf>,
    /// Write handle to the guest console input FIFO, if an interactive console was enabled.
    console_in: Option<fs::File>,
    /// The guest NIC's MAC as the harness passed it (`--net-mac`), if it named one.
    net_mac: Option<String>,
    /// Host port of the inbound `127.0.0.1:<port> → guest:22` forward (the `--ssh-port`
    /// the supervisor was launched with; default [`DEFAULT_SSH_PORT`]). Distinct per VM lets
    /// several run in parallel; [`Guest::wait_for_ssh`]/[`Guest::ssh_exec`] target it.
    ssh_port: u16,
    /// Path to the captured supervisor stderr (inside `scratch`), if enabled.
    supervisor_log: Option<PathBuf>,
    /// The copy of the supervisor's stdout kept when its log is not captured (inside `scratch`):
    /// where [`Guest::identities`] reads the identity blocks then.
    stdout_log: Option<PathBuf>,
    /// The terminal the supervisor runs in ([`GuestConfig::with_terminal`]), until it is closed.
    terminal: Option<Terminal>,
    /// Path to the pinned supervisor-owned control socket (inside `scratch`), if enabled.
    control_socket: Option<PathBuf>,
    /// The armed VM snapshot path: `<scratch>/snapshot` if [`GuestConfig::snapshot`] was set,
    /// or the [`GuestConfig::restore_from`] path. A [`Guest::snapshot`] writes it; a later boot
    /// arming the same path auto-resumes from it (consuming it — rename to `.consumed`).
    snapshot_path: Option<PathBuf>,
    /// [`GuestConfig::ssh_target_check`].
    ssh_target_check: bool,
    /// Set once teardown has run, so Drop doesn't double-kill.
    torn_down: bool,
}

/// A decoded captured scanout frame (8-bit RGBA, row-major).
#[derive(Debug, Clone)]
pub struct CapturedFrame {
    pub width: u32,
    pub height: u32,
    /// `width * height * 4` bytes, RGBA8.
    pub rgba: Vec<u8>,
}

impl CapturedFrame {
    /// The RGBA pixel at `(x, y)` (zero if out of bounds).
    pub fn pixel(&self, x: u32, y: u32) -> [u8; 4] {
        if x >= self.width || y >= self.height {
            return [0, 0, 0, 0];
        }
        let i = ((y * self.width + x) * 4) as usize;
        [
            self.rgba[i],
            self.rgba[i + 1],
            self.rgba[i + 2],
            self.rgba[i + 3],
        ]
    }

    /// Count of distinct RGBA pixel values — a cheap "is there content?" probe. A blank
    /// (uniform) frame yields 1; rendered text/graphics yields many.
    pub fn distinct_colors(&self) -> usize {
        let mut set = std::collections::HashSet::new();
        for px in self.rgba.as_chunks::<4>().0 {
            set.insert([px[0], px[1], px[2], px[3]]);
        }
        set.len()
    }

    /// Decode an 8-bit RGBA or RGB PNG (the capture sink writes RGBA, `capture still` RGB); RGB
    /// pixels get an opaque alpha.
    pub fn from_png(path: &Path) -> Result<CapturedFrame> {
        let file = fs::File::open(path).with_context(|| format!("opening capture {path:?}"))?;
        let mut reader = png::Decoder::new(BufReader::new(file))
            .read_info()
            .context("reading PNG header")?;
        let mut buf = vec![
            0u8;
            reader
                .output_buffer_size()
                .expect("the image fits in memory")
        ];
        let info = reader.next_frame(&mut buf).context("decoding PNG frame")?;
        buf.truncate(info.buffer_size());
        anyhow::ensure!(
            info.bit_depth == png::BitDepth::Eight,
            "unexpected capture bit depth {:?} (expected 8)",
            info.bit_depth
        );
        let rgba = match info.color_type {
            png::ColorType::Rgba => buf,
            png::ColorType::Rgb => buf
                .as_chunks::<3>()
                .0
                .iter()
                .flat_map(|&[r, g, b]| [r, g, b, 255])
                .collect(),
            other => bail!("unexpected capture colour type {other:?} (expected RGBA or RGB)"),
        };
        Ok(CapturedFrame {
            width: info.width,
            height: info.height,
            rgba,
        })
    }

    /// `(distinct colours, dominant colour's share)`: the two numbers the rich-frame bar reads.
    pub fn richness(&self) -> (usize, f64) {
        (self.distinct_colors(), self.dominant_color().1)
    }

    /// Whether the most common colour covers at least `min_share` of the frame and lies within
    /// `lo..=hi` on every RGB channel: a frame of one known solid colour, give or take rounding.
    pub fn dominant_within(&self, lo: [u8; 3], hi: [u8; 3], min_share: f64) -> bool {
        let ([r, g, b, _], share) = self.dominant_color();
        share >= min_share
            && [r, g, b]
                .iter()
                .zip(lo.iter().zip(&hi))
                .all(|(c, (l, h))| (l..=h).contains(&c))
    }

    /// The most common RGBA pixel (the presumed background) and its share of all pixels.
    pub fn dominant_color(&self) -> ([u8; 4], f64) {
        let mut counts = std::collections::HashMap::new();
        let total = (self.rgba.len() / 4).max(1);
        for px in self.rgba.as_chunks::<4>().0 {
            *counts.entry([px[0], px[1], px[2], px[3]]).or_insert(0u64) += 1;
        }
        counts
            .into_iter()
            .max_by_key(|&(_, n)| n)
            .map(|(c, n)| (c, n as f64 / total as f64))
            .unwrap_or(([0, 0, 0, 0], 1.0))
    }
}

/// Whether `frame` is one of `guest/kmschurn.py`'s Vulkan frames: a solid clear to
/// (0.1, g, 0.9) in UNORM, so red ≈ 26 and blue ≈ 230 with any green.
pub fn is_kmschurn_frame(frame: &CapturedFrame) -> bool {
    frame.dominant_within([20, 0, 224], [32, 255, 236], 0.98)
}

/// Takes `limina debug <supervisor> capture still` of a windowed guest: the frame on the
/// window's glass now, with its tag line ([`limina_framecap::Still`]). Owns only the binary,
/// the pid and a directory, so it can be moved to a thread that watches the window while the
/// test drives the guest over ssh. Get one from [`Guest::stills`].
///
/// Works on a windowed guest and on a `--headless-capture` one. A `--display-capture` guest's
/// frames never reach the supervisor, and the CLI refuses the still.
#[derive(Debug, Clone)]
pub struct Stills {
    limina_bin: PathBuf,
    supervisor: libc::pid_t,
    dir: PathBuf,
}

impl Stills {
    /// One still of `slot` (the first window when `None`), decoded.
    pub fn take(&self, slot: Option<usize>) -> Result<(limina_framecap::Still, CapturedFrame)> {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let png = self.dir.join(format!("still-{n}.png"));
        let mut cmd = Command::new(&self.limina_bin);
        cmd.arg("debug")
            .arg(self.supervisor.to_string())
            .args(["capture", "still"])
            .arg(&png);
        if let Some(slot) = slot {
            cmd.arg(slot.to_string());
        }
        let out = run_capped(cmd, Duration::from_secs(20)).context("running capture still")?;
        let said = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        anyhow::ensure!(out.status.success(), "capture still was refused: {said}");
        let still = said
            .lines()
            .find_map(|l| limina_framecap::Still::parse(l).ok())
            .with_context(|| format!("capture still printed no tag line: {said}"))?;
        let frame = CapturedFrame::from_png(&png)?;
        let _ = fs::remove_file(&png);
        Ok((still, frame))
    }

    /// Take stills of the first window every 500 ms until one satisfies `ok`, and return it;
    /// the error describes the last still taken (or why none could be).
    pub fn wait_for(
        &self,
        timeout: Duration,
        ok: impl Fn(&limina_framecap::Still, &CapturedFrame) -> bool,
    ) -> Result<(limina_framecap::Still, CapturedFrame)> {
        let deadline = Instant::now() + timeout;
        loop {
            let last = match self.take(None) {
                Ok((still, frame)) if ok(&still, &frame) => return Ok((still, frame)),
                Ok((still, frame)) => {
                    let (colors, dominance) = frame.richness();
                    format!(
                        "{colors} colors, dominant {:?} at {dominance:.2}, {still:?}",
                        frame.dominant_color().0
                    )
                }
                Err(e) => format!("{e:#}"),
            };
            if Instant::now() >= deadline {
                bail!("no still met the bar within {timeout:?}; the last: {last}");
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    }
}

/// One `stats` reply from the worker's balloon control socket, all in bytes. `target` is the
/// last commanded balloon size, `actual` the guest driver's self-reported size, `reclaimed`
/// the cumulative host memory returned via `MADV_FREE_REUSABLE`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BalloonStats {
    pub target: u64,
    pub actual: u64,
    pub reclaimed: u64,
    /// Stage-2 heal faults taken (guest touches on released ranges), cumulative.
    pub heals: u64,
    /// Bytes stage-2 unmapped by release, cumulative.
    pub released: u64,
    /// Bytes re-validated and re-mapped (heals + deflate reclaims), cumulative.
    pub remapped: u64,
    /// Stage-2 translation faults outside every released range (should stay 0).
    pub strays: u64,
    /// Ledger settle sweeps completed (task-pmap double-billing debit), cumulative.
    pub sweeps: u64,
    /// Bytes the last settle sweep debited off the worker's phys_footprint.
    pub sweep_debited: u64,
    /// Wall-clock duration of the last settle sweep, in milliseconds.
    pub sweep_ms: u64,
    /// Worker-thread guest-RAM touches fielded by the sweep fault handler, cumulative.
    pub sweep_faults: u64,
    /// The worker's task-wide compressor-billed bytes (TASK_VM_INFO).
    pub compressed: u64,
    /// The worker's phys_footprint as the worker itself reads it (TASK_VM_INFO).
    pub footprint: u64,
    /// The virtio-mem region's size, what the host asks the guest to plug of it, and what the
    /// guest has plugged; all 0 without the device.
    pub mem_region: u64,
    pub mem_requested: u64,
    pub mem_plugged: u64,
    /// 1 once the guest's virtio-mem driver has activated the device.
    pub mem_bound: u64,
}

/// How the supervisor (and thus the VM) ended.
#[derive(Debug, Clone, Copy)]
pub struct Outcome {
    /// Exit code the supervisor returned, if it exited normally.
    pub code: Option<i32>,
    /// Signal that killed the supervisor, if any.
    pub signal: Option<i32>,
    /// True if the harness had to force the supervisor down (it didn't exit in time).
    pub forced: bool,
}

impl Guest {
    /// Boot a guest: launch the `limina` supervisor with the given config and capture its
    /// serial console to a scratch file. Returns once the process is spawned (boot
    /// proceeds asynchronously — use [`Guest::wait_for`] to await a marker).
    pub fn boot(cfg: &GuestConfig) -> Result<Guest> {
        // Fail fast (and legibly) if a concurrent build stripped the worker's hypervisor
        // entitlement — otherwise every boot dies as a cryptic VmSetup(VmCreate).
        ensure_hypervisor_entitlement(&cfg.vmm_bin)?;

        let scratch = std::env::temp_dir().join(format!(
            "limina-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&scratch)
            .with_context(|| format!("creating scratch dir {scratch:?}"))?;
        let console_path = scratch.join("console.log");

        let mut cmd = Command::new(&cfg.limina_bin);
        cmd.arg("--cpus")
            .arg(cfg.cpus.to_string())
            .arg("--ram-mib")
            .arg(cfg.ram_mib.to_string())
            .arg("--shutdown-grace-secs")
            .arg(cfg.shutdown_grace.as_secs().to_string())
            // Point the supervisor at our built worker explicitly, so the harness and
            // supervisor never disagree about which binary is under test.
            .arg("--vmm-bin")
            .arg(&cfg.vmm_bin);
        match &cfg.boot {
            Boot::Firmware {
                firmware,
                disk,
                read_only,
            } => {
                // Networking needs the guest to reach userspace (NetworkManager does DHCP),
                // but a read-only root never gets there — Fedora can't mount rw and stalls
                // before NM. So for net tests, boot a *writable* APFS COW clone (`cp -c`:
                // instant, space-shared) inside the scratch dir, removed with it on Drop.
                let (disk_arg, read_only) = if cfg.net {
                    let clone = scratch.join("disk.raw");
                    cow_clone(disk, &clone)
                        .with_context(|| format!("cow-cloning {disk:?} for a writable net boot"))?;
                    (clone, false)
                } else {
                    (disk.clone(), *read_only)
                };
                cmd.arg("--firmware")
                    .arg(firmware)
                    .arg("--disk")
                    .arg(&disk_arg);
                if read_only {
                    cmd.arg("--read-only");
                }
            }
            Boot::Kernel {
                kernel,
                rootfs,
                cmdline,
            } => {
                // The guest serves this directory rw as its virtio-fs root, so give each guest
                // its own APFS clone (per-file cow, the tree is small) — concurrent tests must
                // never share a writable rootfs, and even sequential runs stop dirtying the
                // built golden. Same philosophy as the disk clones above.
                let rootfs_clone = scratch.join("rootfs");
                cow_clone_dir(rootfs, &rootfs_clone)
                    .with_context(|| format!("cow-cloning rootfs {rootfs:?} for this guest"))?;
                cmd.arg("--kernel")
                    .arg(kernel)
                    .arg("--rootfs")
                    .arg(&rootfs_clone)
                    .arg("--cmdline")
                    .arg(cmdline);
            }
            Boot::KernelDisk {
                kernel,
                disk,
                cmdline,
            } => {
                // The guest mounts this disk rw as its root (and NetworkManager needs to write),
                // so boot a writable APFS COW clone — never mutate the shared image. (Same
                // reasoning as the Firmware+net path above.)
                let clone = scratch.join("disk.raw");
                cow_clone(disk, &clone)
                    .with_context(|| format!("cow-cloning {disk:?} for an enhanced-tier boot"))?;
                cmd.arg("--kernel")
                    .arg(kernel)
                    .arg("--cmdline")
                    .arg(cmdline)
                    .arg("--disk")
                    .arg(&clone);
            }
        }
        // Extra data disks (M10): one --disk per data disk AFTER the boot disk, so the guest
        // enumerates them as vdb, vdc, … in declared order (attach order = device order).
        for (i, dd) in cfg.data_disks.iter().enumerate() {
            let arg = match dd {
                DataDisk::Blank { size_bytes } => {
                    let p = scratch.join(format!("data{i}.raw"));
                    let f = fs::File::create(&p)
                        .with_context(|| format!("creating blank data disk {p:?}"))?;
                    f.set_len(*size_bytes)
                        .with_context(|| format!("sizing blank data disk {p:?} to {size_bytes}"))?;
                    p.to_str()
                        .with_context(|| format!("data disk path not UTF-8: {p:?}"))?
                        .to_string()
                }
                DataDisk::BlankQcow2 { size_bytes } => {
                    let p = scratch.join(format!("data{i}.qcow2"));
                    let status = std::process::Command::new("qemu-img")
                        .args(["create", "-q", "-f", "qcow2"])
                        .arg(&p)
                        .arg(format!("{size_bytes}"))
                        .status()
                        .with_context(|| "running qemu-img create (is qemu installed?)")?;
                    anyhow::ensure!(status.success(), "qemu-img create failed for {p:?}");
                    p.to_str()
                        .with_context(|| format!("data disk path not UTF-8: {p:?}"))?
                        .to_string()
                }
                DataDisk::Existing {
                    path,
                    read_only: true,
                } => {
                    let s = path
                        .to_str()
                        .with_context(|| format!("data disk path not UTF-8: {path:?}"))?;
                    format!("{s}:ro")
                }
                DataDisk::InPlace { path } => path
                    .to_str()
                    .with_context(|| format!("data disk path not UTF-8: {path:?}"))?
                    .to_string(),
                DataDisk::Existing {
                    path,
                    read_only: false,
                } => {
                    let p = scratch.join(format!("data{i}.raw"));
                    cow_clone(path, &p)
                        .with_context(|| format!("cow-cloning data disk {path:?}"))?;
                    p.to_str()
                        .with_context(|| format!("data disk path not UTF-8: {p:?}"))?
                        .to_string()
                }
            };
            cmd.arg("--disk").arg(arg);
        }
        for (name, dir, read_only) in &cfg.shares {
            let dir_str = dir
                .to_str()
                .with_context(|| format!("share dir is not valid UTF-8: {dir:?}"))?;
            let ro = if *read_only { ":ro" } else { "" };
            cmd.arg("--share").arg(format!("{name}={dir_str}{ro}"));
        }
        // Console capture. Two channels, by use case:
        //  - Interactive (`with_console_input`): route over virtio-console (`hvc0`). The
        //    guest exposes hvc0 as a real bidirectional tty out of the box; with
        //    `console=hvc0` (set by `with_console_input`) it's the guest's `/dev/console`,
        //    so kernel log AND the init's I/O both land in `console_path`. A FIFO feeds
        //    input — opened O_RDWR here (never blocks, never EOFs) before spawn, so a test
        //    can `console_send` the instant the guest starts reading.
        //  - Output-only: the PL011 serial captured to `console_path` (the default path).
        let console_in = if cfg.console_input {
            let fifo = scratch.join("console.in");
            mkfifo(&fifo)?;
            let (out_flag, in_flag) = match cfg.console_channel {
                // PL011 serial tty (ttyAMA0): the same --console device, now bidirectional.
                ConsoleChannel::Serial => ("--console", "--console-input"),
                // virtio-console (hvc0): the robust bidirectional data console.
                ConsoleChannel::Virtio => ("--virtio-console", "--virtio-console-input"),
            };
            cmd.arg(out_flag).arg(&console_path).arg(in_flag).arg(&fifo);
            let file = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&fifo)
                .with_context(|| format!("opening console input fifo {fifo:?}"))?;
            Some(file)
        } else {
            cmd.arg("--console").arg(&console_path);
            None
        };

        // VM snapshot file (M9 suspend/resume): the worker writes the snapshot here on a SIGUSR1
        // trigger, then exits "snapshotted" (126) and the supervisor stops (no relaunch). Resume
        // is AUTOMATIC and one-shot (M9.4): arming a path where a snapshot already exists makes
        // the supervisor consume it (rename `.consumed`) and boot the worker restoring — there is
        // no `--restore` flag anymore, so `restore_from` is just arming a pre-existing snapshot.
        let snapshot_path = cfg
            .restore_from
            .clone()
            .or_else(|| cfg.snapshot.then(|| scratch.join("snapshot")));
        if let Some(path) = &snapshot_path {
            cmd.arg("--snapshot-file").arg(path);
        }

        // Display: capture the scanout into the scratch dir (auto-cleaned on Drop). Whenever a
        // display is attached we also wire a runtime resize control socket so tests can drive
        // window-resize via [`Guest::resize_display`] (the worker binds it; we connect per call).
        let resize_socket = cfg.display.as_ref().map(|_| scratch.join("resize.sock"));

        // Balloon control socket (M6 dynamic memory): bound by the worker when requested, driven by
        // the harness via [`Guest::set_balloon_target`] / [`Guest::balloon_stats`].
        let balloon_socket = cfg.balloon_control.then(|| scratch.join("balloon.sock"));
        if let Some(path) = &balloon_socket {
            cmd.arg("--balloon-control-socket").arg(path);
        }
        // Dynamic-memory range (M6): starts the supervisor's PSI autoballoon policy.
        if let Some((min, max)) = cfg.memory {
            cmd.arg("--memory").arg(format!("{min}..{max}"));
        }
        if let Some(mode) = &cfg.reclaim {
            cmd.arg("--reclaim").arg(mode);
        }
        let capture_png = match &cfg.display {
            Some(d) => {
                // A windowed display opens a REAL NSWindow and runs the supervisor's
                // frame-apply path (`window::run`) — the only way to exercise host-side
                // per-scanout state, since `--display-capture` never enters that code at
                // all. `--display-resolution WIDTHxHEIGHT` pins the guest mode so the
                // surface size doesn't vary with whichever screen the window lands on.
                // The two flags are mutually exclusive in the CLI, so there is no capture
                // PNG for a windowed boot.
                let png = scratch.join("scanout.png");
                if d.sink == DisplaySink::Window {
                    cmd.arg("--window")
                        .arg("--display-resolution")
                        .arg(format!("{}x{}", d.width, d.height))
                        .arg("--display-control-socket")
                        .arg(
                            resize_socket
                                .as_ref()
                                .expect("resize_socket set with a display"),
                        );
                } else {
                    if d.sink == DisplaySink::HeadlessCapture {
                        cmd.arg("--headless-capture");
                    } else {
                        cmd.arg("--display-capture").arg(&png);
                    }
                    cmd.arg("--display-size")
                        .arg(format!("{}x{}", d.width, d.height))
                        .arg("--display-control-socket")
                        .arg(
                            resize_socket
                                .as_ref()
                                .expect("resize_socket set with a display"),
                        );
                }
                // The scanout pool. Omitted at 1 so every existing test still spawns the exact
                // argv it always did, and a pool test is visibly the only one asking for more.
                if d.pool > 1 {
                    cmd.arg("--display-pool").arg(d.pool.to_string());
                }
                // The 2D capture oracle forces the software-2D GPU so it's deterministic and
                // independent of venus/Metal (the worker default is the coexist device). A
                // coexist/3D test (`with_coexist_display`) leaves venus on.
                if d.software_2d {
                    cmd.arg("--gpu-software-2d");
                } else {
                    // Coexist/venus: KosmicKrisp is our ONLY supported host Vulkan backend.
                    // Point the worker at it; if KK isn't built, degrade to software-2D
                    // (llvmpipe) rather than fall through to the loader's MoltenVK default,
                    // whose venus path crashes the guest compositor (#28/#32 class). Respect an
                    // explicit caller-set VK_ICD_FILENAMES (e.g. a one-off A/B).
                    let explicit_icd = cfg.envs.iter().any(|(k, _)| k == "VK_ICD_FILENAMES");
                    if !explicit_icd {
                        match kosmickrisp_icd() {
                            Some(icd) => {
                                cmd.env("VK_ICD_FILENAMES", &icd);
                            }
                            None => {
                                eprintln!(
                                    "limina-test: no KosmicKrisp ICD under /Volumes/mesa-cs/build-kk \
                                     — venus unavailable, degrading to software-2D (MoltenVK is \
                                     not a supported backend)"
                                );
                                cmd.arg("--gpu-software-2d");
                            }
                        }
                    }
                }
                // A PNG only for the PNG sink: the others hand their pixels to the supervisor,
                // so `wait_for_capture` must fail loudly rather than wait on a PNG nothing writes.
                (d.sink == DisplaySink::Png).then_some(png)
            }
            None => None,
        };

        // Filled in by the net block below with the port the supervisor is TOLD to use
        // (explicit cfg.ssh_port or a pre-allocated ephemeral one).
        let mut allocated_ssh_port: Option<u16> = None;

        // vsock: bind the host listener BEFORE spawning, so the guest agent's connect
        // (which libkrun bridges to this socket) can't race ahead of us.
        let (vsock_listener, vsock_socket) = match &cfg.vsock {
            Some(v) => {
                let _ = fs::remove_file(&v.socket_path);
                let listener = UnixListener::bind(&v.socket_path)
                    .with_context(|| format!("binding vsock socket {:?}", v.socket_path))?;
                cmd.arg("--vsock-port")
                    .arg(v.port.to_string())
                    .arg("--vsock-socket")
                    .arg(&v.socket_path);
                (Some(listener), Some(v.socket_path.clone()))
            }
            None => (None, None),
        };

        // Networking: the supervisor's NIC, with its SSH forward.
        let mut net_mac = None;
        if cfg.net {
            cmd.arg(if cfg.net_netd { "--net-netd" } else { "--net" });
            // Per-VM SSH-forward port — ALWAYS passed explicitly. When the flag is absent the
            // supervisor AUTO-ALLOCATES from 2222 up, so with another VM holding 2222 the forward
            // silently lands elsewhere while a harness that assumes 2222 ssh'es into the BYSTANDER
            // VM's guest (identical test creds — every check "works", against the wrong guest;
            // cost an evening of phantom venus failures). Pre-allocating an ephemeral
            // port here keeps the port known without parsing the supervisor log.
            let port = match cfg.ssh_port {
                Some(p) => p,
                None => std::net::TcpListener::bind((FORWARDED_SSH_HOST, 0))
                    .context("probing a free ssh-forward port")?
                    .local_addr()
                    .context("reading the probed ssh-forward port")?
                    .port(),
            };
            allocated_ssh_port = Some(port);
            cmd.arg("--ssh-port").arg(port.to_string());
            // On vmnet the MAC is the guest's identity in one pool of leases the whole host shares,
            // for a day: a test's own name gives it the same lease every run.
            net_mac = cfg
                .net_mac
                .clone()
                .or_else(|| (!cfg.net_netd).then(test_mac));
            if let Some(mac) = &net_mac {
                cmd.arg("--net-mac").arg(mac);
            }
        }

        // Control socket at a known path, so the test can join the supervisor-owned
        // plane as a peer (see connect_control).
        let control_socket = if cfg.control_socket {
            let sock = scratch.join("control.sock");
            cmd.arg("--control-socket").arg(&sock);
            Some(sock)
        } else {
            None
        };

        for arg in &cfg.extra_supervisor_args {
            cmd.arg(arg);
        }

        for (k, v) in &cfg.envs {
            cmd.env(k, v);
        }

        // Several L1 tests assert on info-level supervisor log lines (e.g. "guest agent
        // connected"). Since the supervisor's logger now defaults to warn (quiet production
        // logs), those lines are suppressed unless RUST_LOG opts in — which silently broke the
        // control-plane tests. Default the spawned supervisor to info here, respecting an
        // explicit level from the caller's env or cfg.envs.
        let rust_log_chosen = std::env::var_os("RUST_LOG").is_some()
            || cfg.envs.iter().any(|(k, _)| k.as_str() == "RUST_LOG");
        if !rust_log_chosen {
            cmd.env("RUST_LOG", "info");
        }

        // Supervisor/worker logs: flow to the test's stderr by default (visible with
        // --nocapture); captured to a scratch file when the test asserts on them. Capture
        // BOTH streams: worker-side log lines have been observed on the supervisor's stdout
        // (not just stderr) in capture-display boots, and an assertion needle that lands on
        // the un-captured stream times out invisibly (venus_fence_present found this —
        // its [FENCEPRESENT] worker oracle fired on stdout while the file got stderr only).
        cmd.stdin(Stdio::null());
        let mut terminal = None;
        let supervisor_log = if cfg.supervisor_log {
            let path = scratch.join("supervisor.log");
            let file = fs::File::create(&path)
                .with_context(|| format!("creating supervisor log {path:?}"))?;
            let stdout_file = file
                .try_clone()
                .with_context(|| format!("cloning supervisor log handle {path:?}"))?;
            if cfg.terminal {
                terminal = Some(Terminal::attach(&mut cmd, file)?);
            } else {
                cmd.stderr(Stdio::from(file));
                cmd.stdout(Stdio::from(stdout_file));
            }
            Some(path)
        } else {
            None
        };
        // Without a captured log, stdout is still kept: the supervisor prints its identity block
        // there at every worker launch ([`Guest::identities`]), whatever the debug-port lever
        // says. It is teed, so it still reaches the test's own stdout as it did before.
        let stdout_log = if supervisor_log.is_none() {
            let path = scratch.join("supervisor.stdout");
            fs::File::create(&path)
                .with_context(|| format!("creating the supervisor stdout copy {path:?}"))?;
            cmd.stdout(Stdio::piped());
            Some(path)
        } else {
            None
        };

        let mut child = cmd
            .spawn()
            .with_context(|| format!("spawning supervisor {:?}", cfg.limina_bin))?;
        // The terminal's other end is in `cmd` until it goes; only the run may hold it.
        drop(cmd);
        let pid = child.id() as libc::pid_t;
        if let (Some(path), Some(pipe)) = (&stdout_log, child.stdout.take()) {
            tee_to_stdout(pipe, path.clone());
        }

        Ok(Guest {
            child,
            pid,
            console_path,
            scratch,
            vmm_bin: cfg.vmm_bin.clone(),
            limina_bin: cfg.limina_bin.clone(),
            vsock_listener,
            vsock_socket,
            capture_png,
            resize_socket,
            balloon_socket,
            console_in,
            net_mac,
            ssh_port: allocated_ssh_port.unwrap_or(DEFAULT_SSH_PORT),
            supervisor_log,
            stdout_log,
            terminal,
            control_socket,
            snapshot_path,
            ssh_target_check: cfg.ssh_target_check,
            torn_down: false,
        })
    }

    /// Connect to the supervisor-owned control socket as a peer (requires
    /// [`GuestConfig::with_control_socket`]), retrying until the supervisor binds it.
    /// The returned [`AgentConn`] speaks raw limina-proto — the caller does its own
    /// HELLO/WELCOME handshake, exactly like a guest agent would.
    pub fn connect_control(&mut self, timeout: Duration) -> Result<AgentConn> {
        let sock = self
            .control_socket
            .clone()
            .context("no control socket (use GuestConfig::with_control_socket)")?;
        let deadline = Instant::now() + timeout;
        loop {
            match UnixStream::connect(&sock) {
                Ok(stream) => return Ok(AgentConn { stream }),
                Err(_) if Instant::now() < deadline => {
                    if let Some(status) = self.child.try_wait().context("polling supervisor")? {
                        bail!("supervisor exited ({status:?}) before binding {sock:?}");
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(e) => {
                    return Err(e)
                        .with_context(|| format!("connecting to control socket {sock:?}"));
                }
            }
        }
    }

    /// Path to the captured-scanout PNG (inside the scratch dir), if a display was
    /// configured. The file appears once the guest presents its first frame and is
    /// overwritten with each subsequent frame (latest wins). Removed on Drop.
    pub fn display_capture_path(&self) -> Option<&Path> {
        self.capture_png.as_deref()
    }

    /// Request a runtime display resize: connect to the worker's display-control socket and
    /// send `resize <width> <height>`. The worker applies it to the live virtio-gpu (raising a
    /// config-change), so the guest re-modesets to the new resolution. Retries the connect for
    /// a few seconds because the worker binds the socket partway through boot. Requires a
    /// display in the [`GuestConfig`]. See `docs/design/runtime-display-resize.md`.
    pub fn resize_display(&self, width: u32, height: u32) -> Result<()> {
        self.send_display_command(&DisplayCommand::Resize { width, height })
    }

    /// Push a full display update — identity, mode list, refresh range, connection state — the
    /// way the supervisor does when the window moves to another host display. See
    /// `docs/design/stable-edid-hotplug.md`.
    pub fn update_display(&self, control: DisplayControl) -> Result<()> {
        self.send_display_command(&DisplayCommand::Display(control))
    }

    /// Send any display-control command (see `limina-displayctl`), e.g. a `vsync` grid.
    pub fn send_display_command(&self, command: &DisplayCommand) -> Result<()> {
        use std::io::Write;
        let path = self
            .resize_socket
            .as_ref()
            .context("display commands require a display in the GuestConfig")?;
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut stream = loop {
            match UnixStream::connect(path) {
                Ok(s) => break s,
                Err(e) if Instant::now() < deadline => {
                    // The worker hasn't bound the socket yet (early boot); back off and retry.
                    std::thread::sleep(Duration::from_millis(100));
                    let _ = e;
                }
                Err(e) => {
                    return Err(e).with_context(|| {
                        format!("connecting to the display-control socket {path:?}")
                    });
                }
            }
        };
        let line = command.to_wire();
        writeln!(stream, "{line}").with_context(|| format!("sending {line:?} to {path:?}"))?;
        stream.flush().ok();
        Ok(())
    }

    /// Connect to the worker's balloon control socket (M6), retrying for a few seconds because the
    /// worker binds it partway through boot. Requires [`GuestConfig::with_balloon_control`].
    fn connect_balloon(&self) -> Result<UnixStream> {
        let path = self
            .balloon_socket
            .as_ref()
            .context("balloon control requires GuestConfig::with_balloon_control")?;
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            match UnixStream::connect(path) {
                Ok(s) => return Ok(s),
                Err(_) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(100));
                }
                Err(e) => {
                    return Err(e).with_context(|| {
                        format!("connecting to the balloon-control socket {path:?}")
                    });
                }
            }
        }
    }

    /// Set the balloon target in bytes: the worker forwards it to the live virtio-balloon (which
    /// inflates/deflates toward it). M6 dynamic memory.
    pub fn set_balloon_target(&self, bytes: u64) -> Result<()> {
        use std::io::Write;
        let mut stream = self.connect_balloon()?;
        writeln!(stream, "target {bytes}").context("sending balloon target")?;
        stream.flush().ok();
        Ok(())
    }

    /// Ask the guest to plug `bytes` of the virtio-mem region (see `LIMINA_VIRTIO_MEM`); read
    /// back what it plugged with [`Guest::balloon_stats`].
    pub fn set_mem_target(&self, bytes: u64) -> Result<()> {
        use std::io::Write;
        let mut stream = self.connect_balloon()?;
        writeln!(stream, "mem {bytes}").context("sending the virtio-mem requested size")?;
        stream.flush().ok();
        Ok(())
    }

    /// Read balloon stats from the worker. The `target`/`actual` gap is the oscillation /
    /// "Out of puff" signature — a held nonzero gap means the guest is chasing a target it
    /// cannot fill. M6 dynamic memory.
    pub fn balloon_stats(&self) -> Result<BalloonStats> {
        use std::io::{BufRead, BufReader, Write};
        let mut stream = self.connect_balloon()?;
        writeln!(stream, "stats").context("requesting balloon stats")?;
        stream.flush().ok();
        let mut line = String::new();
        BufReader::new(&stream)
            .read_line(&mut line)
            .context("reading balloon stats reply")?;
        // Reply: `target=<bytes> actual=<bytes> reclaimed=<bytes> heals=<n> released=<bytes>
        // remapped=<bytes> strays=<n>`.
        let mut stats = BalloonStats::default();
        for tok in line.split_whitespace() {
            let Some((k, v)) = tok.split_once('=') else {
                continue;
            };
            let v: u64 = v.parse().unwrap_or(0);
            match k {
                "target" => stats.target = v,
                "actual" => stats.actual = v,
                "reclaimed" => stats.reclaimed = v,
                "heals" => stats.heals = v,
                "released" => stats.released = v,
                "remapped" => stats.remapped = v,
                "strays" => stats.strays = v,
                "sweeps" => stats.sweeps = v,
                "sweep_debited" => stats.sweep_debited = v,
                "sweep_ms" => stats.sweep_ms = v,
                "sweep_faults" => stats.sweep_faults = v,
                "compressed" => stats.compressed = v,
                "footprint" => stats.footprint = v,
                "mem_region" => stats.mem_region = v,
                "mem_requested" => stats.mem_requested = v,
                "mem_plugged" => stats.mem_plugged = v,
                "mem_bound" => stats.mem_bound = v,
                _ => {}
            }
        }
        Ok(stats)
    }

    /// Request a ledger settle sweep (task-pmap double-billing debit; no reply — poll
    /// [`Guest::balloon_stats`] for `sweeps` to advance). M6 dynamic memory / hv-ledger-gap.
    pub fn settle_sweep(&self) -> Result<()> {
        use std::io::Write;
        let mut stream = self.connect_balloon()?;
        writeln!(stream, "settle").context("sending settle sweep command")?;
        stream.flush().ok();
        Ok(())
    }

    /// Decode the current captured scanout PNG. Errors if no display was configured or no
    /// frame has been captured yet. The worker writes the PNG atomically (temp + rename),
    /// so any file that exists is complete.
    pub fn read_capture(&self) -> Result<CapturedFrame> {
        let path = self
            .capture_png
            .as_ref()
            .context("no display configured (use GuestConfig::with_display)")?;
        CapturedFrame::from_png(path)
    }

    /// Poll the capture sink until a frame has at least `min_colors` distinct colours and no
    /// colour covering `max_dominance` or more of it, and return that frame. A painted desktop
    /// (wallpaper, panels, text) clears 1000 / 0.90 easily; a black, stuck or single-colour
    /// screen sits near 1 colour at ~100%. The sink rewrites its PNG only when the screen
    /// changes, so a static desktop needs polling, not one read. Fails early if the supervisor
    /// exits; the error names the richest frame seen, for the caller's message.
    pub fn wait_for_rich_capture(
        &mut self,
        timeout: Duration,
        min_colors: usize,
        max_dominance: f64,
    ) -> Result<CapturedFrame> {
        let deadline = Instant::now() + timeout;
        let mut richest = (0usize, 1.0f64);
        loop {
            if let Ok(frame) = self.read_capture() {
                let (colors, dominance) = frame.richness();
                if colors > richest.0 {
                    richest = (colors, dominance);
                }
                if colors >= min_colors && dominance < max_dominance {
                    return Ok(frame);
                }
            }
            let (colors, dominance) = richest;
            if let Some(status) = self.child.try_wait().context("polling supervisor")? {
                bail!(
                    "the supervisor exited ({status}) before a rich frame (richest: {colors} \
                     colors, {dominance:.2} dominant)"
                );
            }
            if Instant::now() >= deadline {
                bail!(
                    "no frame with {min_colors}+ colors and < {max_dominance:.2} dominant within \
                     {timeout:?} (richest: {colors} colors, {dominance:.2} dominant)"
                );
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    /// A [`Stills`] for this guest's window, writing under the scratch dir.
    pub fn stills(&self) -> Stills {
        Stills {
            limina_bin: self.limina_bin.clone(),
            supervisor: self.pid,
            dir: self.scratch.clone(),
        }
    }

    /// Block until at least one scanout frame has been captured (and decode it), or
    /// `timeout` elapses, or the supervisor exits first. The returned frame is the latest
    /// one present when the wait succeeds.
    pub fn wait_for_capture(&mut self, timeout: Duration) -> Result<CapturedFrame> {
        let deadline = Instant::now() + timeout;
        loop {
            if self.capture_png.as_ref().is_some_and(|p| p.exists())
                && let Ok(frame) = self.read_capture()
            {
                return Ok(frame);
            }
            if let Some(status) = self.child.try_wait().context("polling supervisor")? {
                // The supervisor exited; a final frame may have landed just before it did.
                if let Ok(frame) = self.read_capture() {
                    return Ok(frame);
                }
                bail!("supervisor exited ({status}) before any frame was captured");
            }
            if Instant::now() >= deadline {
                bail!("timed out after {timeout:?} waiting for a captured frame");
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Accept the guest agent's vsock connection (the guest connects shortly after boot),
    /// returning a typed control-plane channel (limina-proto frames). Errors if no vsock was
    /// configured, the guest never connects within `timeout`, or the supervisor exits first.
    pub fn agent_accept(&mut self, timeout: Duration) -> Result<AgentConn> {
        let listener = self
            .vsock_listener
            .as_ref()
            .context("no vsock configured (use GuestConfig::with_vsock)")?;
        listener
            .set_nonblocking(true)
            .context("set_nonblocking on vsock listener")?;

        let deadline = Instant::now() + timeout;
        loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false).ok();
                    return Ok(AgentConn { stream });
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    if let Some(status) = self.child.try_wait().context("polling supervisor")? {
                        bail!("supervisor exited ({status}) before the guest agent connected");
                    }
                    if Instant::now() >= deadline {
                        bail!("timed out after {timeout:?} waiting for the guest agent");
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(e) => return Err(e).context("accepting guest agent connection"),
            }
        }
    }

    /// Accept the guest's USB/IP connection (M7) and serve the hardware-free **CDC-ACM mock** on it
    /// in a background thread. The guest (`limina.usb_attach`) connects, imports the mock, and hands
    /// the fd to `vhci_hcd`; `limina_usbip::serve` answers the import + every URB the kernel submits,
    /// so the mock device enumerates as `/dev/ttyACM0`. The serve thread runs until the guest detaches
    /// (the test asserts the guest's `RESULT: ttyACM0 …` marker, then powers off). Returns once the
    /// connection is accepted and the server thread is running.
    pub fn accept_usbip_mock(&mut self, timeout: Duration) -> Result<()> {
        let listener = self
            .vsock_listener
            .as_ref()
            .context("no vsock configured (use GuestConfig::with_usbip_vsock)")?;
        listener
            .set_nonblocking(true)
            .context("set_nonblocking on vsock listener")?;

        let deadline = Instant::now() + timeout;
        let stream = loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false).ok();
                    break stream;
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    if let Some(status) = self.child.try_wait().context("polling supervisor")? {
                        bail!(
                            "supervisor exited ({status}) before the guest USB/IP client connected"
                        );
                    }
                    if Instant::now() >= deadline {
                        bail!("timed out after {timeout:?} waiting for the guest USB/IP client");
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(e) => return Err(e).context("accepting guest USB/IP connection"),
            }
        };

        // serve() blocks in the URB loop until the guest detaches; run it off the test thread.
        std::thread::spawn(move || {
            let backend = limina_usbip::MockBackend::new();
            if let Err(e) = limina_usbip::serve(stream, &backend) {
                eprintln!("usbip mock server ended: {e}");
            }
        });
        Ok(())
    }

    /// Current captured console text (lossy UTF-8; empty if nothing yet).
    pub fn console(&self) -> String {
        fs::read(&self.console_path)
            .map(|b| String::from_utf8_lossy(&b).into_owned())
            .unwrap_or_default()
    }

    /// Block until `needle` appears in the console, or `timeout` elapses, or the
    /// supervisor exits early (all three are errors except the match).
    pub fn wait_for(&mut self, needle: &str, timeout: Duration) -> Result<()> {
        let deadline = Instant::now() + timeout;
        loop {
            let console = self.console();
            if console.contains(needle) {
                return Ok(());
            }
            if let Some(status) = self.child.try_wait().context("polling supervisor")? {
                bail!(
                    "supervisor exited ({status}) before console showed {needle:?}.\n\
                     --- console tail ---\n{}",
                    tail(&console, 40)
                );
            }
            if Instant::now() >= deadline {
                bail!(
                    "timed out after {timeout:?} waiting for {needle:?}.\n\
                     --- console tail ---\n{}",
                    tail(&console, 40)
                );
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Close the terminal the supervisor runs in ([`GuestConfig::with_terminal`]), as closing its
    /// window does: the kernel hangs it up and every later write to it fails.
    pub fn close_terminal(&mut self) {
        let terminal = self.terminal.take();
        drop(terminal.expect("no terminal (use GuestConfig::with_terminal)"));
    }

    /// Current captured supervisor log text (lossy UTF-8; empty if not captured / nothing
    /// yet). Requires [`GuestConfig::with_supervisor_log`].
    pub fn supervisor_log(&self) -> String {
        self.supervisor_log
            .as_ref()
            .and_then(|p| fs::read(p).ok())
            .map(|b| String::from_utf8_lossy(&b).into_owned())
            .unwrap_or_default()
    }

    /// Block until `needle` appears in the supervisor's log, or `timeout` elapses, or the
    /// supervisor exits early. Requires [`GuestConfig::with_supervisor_log`].
    pub fn wait_for_supervisor_log(&mut self, needle: &str, timeout: Duration) -> Result<()> {
        anyhow::ensure!(
            self.supervisor_log.is_some(),
            "no supervisor log (use GuestConfig::with_supervisor_log)"
        );
        let deadline = Instant::now() + timeout;
        loop {
            let log = self.supervisor_log();
            if log.contains(needle) {
                return Ok(());
            }
            if let Some(status) = self.child.try_wait().context("polling supervisor")? {
                bail!(
                    "supervisor exited ({status}) before its log showed {needle:?}.\n\
                     --- supervisor log tail ---\n{}",
                    tail(&log, 20)
                );
            }
            if Instant::now() >= deadline {
                bail!(
                    "timed out after {timeout:?} waiting for {needle:?} in the supervisor log.\n\
                     --- supervisor log tail ---\n{}",
                    tail(&log, 20)
                );
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// What the supervisor wrote to its stdout so far: the captured log with
    /// [`GuestConfig::with_supervisor_log`] (stdout and stderr together), else the stdout copy
    /// every boot keeps.
    fn host_log(&self) -> String {
        self.supervisor_log
            .as_ref()
            .or(self.stdout_log.as_ref())
            .and_then(|p| fs::read(p).ok())
            .map(|b| String::from_utf8_lossy(&b).into_owned())
            .unwrap_or_default()
    }

    /// Every worker launch of this supervisor so far, in order, from the identity blocks it
    /// printed ([`logged_identities`]). The first is the boot; a guest reboot, a `limina reset`
    /// and a resume from the parked window each add one with a fresh `launch_id`; an in-place
    /// suspend adds none. Needs nothing in the guest and no lever.
    pub fn identities(&self) -> Vec<Identity> {
        logged_identities(&self.host_log())
    }

    /// Wait until the supervisor has printed `n` launches (1-based) and return the `n`th. The
    /// block lands right after the spawn, while the guest is still booting. Fails on `timeout`,
    /// or when the supervisor exits without having printed it.
    pub fn wait_for_launch(&mut self, n: usize, timeout: Duration) -> Result<Identity> {
        anyhow::ensure!(n >= 1, "launches count from 1");
        let deadline = Instant::now() + timeout;
        loop {
            let ids = self.identities();
            if ids.len() >= n {
                return Ok(ids[n - 1].clone());
            }
            let exited = self.child.try_wait().context("polling supervisor")?;
            if exited.is_some() || Instant::now() >= deadline {
                // One more look: the block may have landed just before the exit.
                let ids = self.identities();
                if ids.len() >= n {
                    return Ok(ids[n - 1].clone());
                }
                bail!(
                    "the supervisor printed {} launch identity block(s), wanted {n} ({}).\n\
                     --- supervisor stdout tail ---\n{}",
                    ids.len(),
                    match exited {
                        Some(status) => format!("it exited: {status}"),
                        None => format!("waited {timeout:?}"),
                    },
                    tail(&self.host_log(), 30)
                );
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    /// Wait for the first launch and require its virtio-gpu to be `tier`: `coexist`
    /// (software-2D plus venus/vrend), `software-2d`, or `none`.
    ///
    /// This is the device the supervisor configured, so it catches [`Guest::boot`] degrading a
    /// coexist display to software-2D on a host without KosmicKrisp, and any other path that
    /// lands on the wrong device. It does not see a renderer that fails later inside the worker;
    /// what the guest actually renders on is for the guest to say (`vulkaninfo`, the
    /// compositor's renderer string).
    pub fn wait_for_gpu(&mut self, tier: &str, timeout: Duration) -> Result<Identity> {
        let launch = self.wait_for_launch(1, timeout)?;
        anyhow::ensure!(
            launch.get("gpu").map(String::as_str) == Some(tier),
            "the guest got the {:?} virtio-gpu, not {tier:?}: {launch:?}",
            launch
                .get("gpu")
                .map(String::as_str)
                .unwrap_or("(none named)"),
        );
        Ok(launch)
    }

    /// The launch running now: the last identity block printed, waiting up to 30 s for the
    /// first. Pair with [`Guest::assert_same_launch`] around something that must not relaunch
    /// the worker.
    pub fn current_launch(&mut self) -> Result<Identity> {
        self.wait_for_launch(1, Duration::from_secs(30))?;
        self.identities()
            .pop()
            .context("the identity blocks vanished from the log")
    }

    /// Fail if the supervisor has launched a worker since `launch` ([`Guest::current_launch`]):
    /// an in-place suspend, a host sleep or a GPU reset keep the same worker, so `launch` must
    /// still be the last block. Unlike comparing worker pids, a recycled pid cannot fool it.
    pub fn assert_same_launch(&self, launch: &Identity) -> Result<()> {
        let ids = self.identities();
        let last = ids.last();
        anyhow::ensure!(
            last.and_then(|l| l.get("launch_id")) == launch.get("launch_id"),
            "the worker was relaunched: launch {:?} is no longer the last of {} printed (now \
             {:?})",
            launch.get("launch_id"),
            ids.len(),
            last.and_then(|l| l.get("launch_id")),
        );
        Ok(())
    }

    /// [`Guest::wait_for_launch`], requiring launch `n` to be a resume from a snapshot
    /// (`resumed=yes`: the supervisor handed the worker `--restore`) or a cold boot (`no`).
    ///
    /// This is the supervisor's decision, printed before the worker runs: it says the launch
    /// set out to restore, not that the guest came back. A resume test still checks the guest's
    /// `boot_id` for that.
    pub fn wait_for_launch_kind(
        &mut self,
        n: usize,
        resumed: bool,
        timeout: Duration,
    ) -> Result<Identity> {
        let launch = self.wait_for_launch(n, timeout)?;
        let want = if resumed { "yes" } else { "no" };
        anyhow::ensure!(
            launch.get("resumed").map(String::as_str) == Some(want),
            "launch {n} was {}, not {}: {launch:?}",
            describe_resumed(launch.get("resumed")),
            describe_resumed(Some(&want.to_string())),
        );
        Ok(launch)
    }

    /// Reboot the guest from inside and wait until it is back: the supervisor relaunches the
    /// worker (a new identity block, with a `launch_id` of its own) and ssh reaches the fresh
    /// boot. Fails unless the guest's `boot_id` changed too — the guest's own evidence that it
    /// rebooted, next to the host's that the worker relaunched.
    ///
    /// The reboot is scheduled a second out (`systemd-run --on-active=1 systemctl reboot`), so
    /// the ssh that asks for it returns before its connection drops. Launches are counted from
    /// what has been printed when it is asked, so a boot that already relaunched once on its way
    /// up (shim's fallback reset with a TPM) is waited on correctly. Requires
    /// [`GuestConfig::with_net`] and a guest that answers ssh.
    pub fn reboot_and_wait(&mut self, timeout: Duration) -> Result<Rebooted> {
        let deadline = Instant::now() + timeout;
        let boot_id = |g: &Guest| -> Result<String> {
            Ok(g.ssh_exec("cat /proc/sys/kernel/random/boot_id")?
                .trim()
                .to_string())
        };
        let boot_id_before = boot_id(self).context("reading the boot_id before the reboot")?;
        let launches = self.identities();
        let before = launches.last().cloned();
        self.ssh_exec("sudo systemd-run --on-active=1 systemctl reboot")
            .context("scheduling the guest reboot")?;
        let launch = self
            .wait_for_launch(
                launches.len() + 1,
                deadline.saturating_duration_since(Instant::now()),
            )
            .context(
                "the worker was not relaunched after the guest rebooted — the supervisor exited, \
                 or treated the reboot as a power-off",
            )?;
        anyhow::ensure!(
            before
                .as_ref()
                .is_none_or(|b| b.get("launch_id") != launch.get("launch_id")),
            "the relaunch reused the previous launch_id: {before:?} -> {launch:?}"
        );
        self.wait_for_ssh(deadline.saturating_duration_since(Instant::now()))
            .context("the rebooted guest never answered ssh")?;
        let boot_id_after = boot_id(self).context("reading the boot_id after the reboot")?;
        anyhow::ensure!(
            boot_id_after != boot_id_before,
            "the worker relaunched but the guest kept boot_id {boot_id_before}: the relaunch \
             did not boot the guest afresh"
        );
        Ok(Rebooted {
            boot_id_before,
            boot_id_after,
            launch,
        })
    }

    /// One debug-port answer, read in the guest over ssh with [`debug_port_reader`]. The guest
    /// only answers with the `debug-port` lever on (`LIMINA_DEBUG_PORT=1` at boot or
    /// `limina debug <pid> lever debug-port on`); off, every request reads `error=disabled`.
    pub fn debug_port(&self, request: &str) -> Result<std::collections::BTreeMap<String, String>> {
        let out = self
            .ssh_exec_timeout(&debug_port_reader(request), Duration::from_secs(60))
            .with_context(|| format!("reading the debug port's {request:?} in the guest"))?;
        Ok(parse_port_answer(&out))
    }

    /// The identity the guest reads from its debug port ([`Guest::debug_port`]`("identity")`):
    /// which launch it is running under, from the inside.
    pub fn port_identity(&self) -> Result<Identity> {
        self.debug_port("identity")
    }

    /// The guest NIC's MAC, as the harness gave it to the supervisor (`None` on a netd NIC that
    /// named none, which takes the worker's well-known one).
    pub fn net_mac(&self) -> Option<&str> {
        self.net_mac.as_deref()
    }

    /// The host port of this VM's SSH forward (`127.0.0.1:<port> → guest:22`) — the explicit
    /// [`GuestConfig::with_ssh_port`] or the ephemeral port the harness pre-allocated at boot.
    pub fn ssh_port(&self) -> u16 {
        self.ssh_port
    }

    /// Block until the guest's SSH is **usable** — not merely answering — through the
    /// inbound port-forward (`127.0.0.1:<ssh_port> → guest:22`, this VM's
    /// [`GuestConfig::with_ssh_port`] or 2222). Returns the banner it saw
    /// (e.g. `SSH-2.0-OpenSSH_10.0`), so it still reads as proof of the inbound NAT path
    /// end to end (host → the forward → guest sshd) — what makes
    /// `ssh -p 2222 user@127.0.0.1` work. Requires [`GuestConfig::with_net`].
    ///
    /// **The banner is not readiness**, which is what this used to assume. sshd sends it the
    /// moment it listens, but `pam_nologin` refuses every unprivileged login until
    /// `systemd-user-sessions.service` has removed `/run/nologin`, and nothing orders sshd
    /// after that. A login inside the gap gets
    /// `"System is booting up. Unprivileged users are not permitted to log in yet."` and ssh
    /// exits 255. Measured on the F44 test image, 2026-09-23
    /// (`spikes/ssh-staging-race/window-probe.py`, three guests resident): the banner lands at
    /// ~3.2 s and the gap is **0 s on five boots in eight and ~1.0-1.14 s on the other three**.
    /// Every networked test runs its first `ssh_exec` straight after this call, so landing in
    /// that gap is a red suite — `venus_clear_rect` did exactly that, and the failure was
    /// unreadable because ssh at `LogLevel=ERROR` prints nothing for it (see
    /// [`SSH_SHARED_OPTS`]).
    ///
    /// So: wait for the banner, then keep going until a real session can actually be
    /// established. The second stage costs about a second on the boots that need it and
    /// nothing on the rest.
    ///
    /// With [`GuestConfig::with_ssh_target_check`] it then also requires the guest's debug port
    /// to name this guest's supervisor ([`Guest::check_ssh_target`]).
    pub fn wait_for_ssh(&mut self, timeout: Duration) -> Result<String> {
        let started = Instant::now();
        let port = self.ssh_port;
        let child = &mut self.child;
        let banner = Self::wait_for_ssh_ready(port, timeout, || {
            Ok(child
                .try_wait()
                .context("polling supervisor")?
                .map(|status| status.to_string()))
        })?;
        if self.ssh_target_check {
            self.check_ssh_target(
                timeout
                    .saturating_sub(started.elapsed())
                    .max(Duration::from_secs(30)),
            )?;
        }
        Ok(banner)
    }

    /// Require the VM this guest's ssh forward reaches to be this one: its debug port's
    /// `supervisor_pid` must be this guest's supervisor. Needs the `debug-port` lever on and
    /// root in the guest ([`GuestConfig::with_ssh_target_check`] arranges the lever). The port
    /// is polled for a while, as its device node can appear a beat after sshd answers.
    pub fn check_ssh_target(&self, timeout: Duration) -> Result<()> {
        let deadline = Instant::now() + timeout;
        loop {
            let read = self.port_identity();
            if let Ok(id) = &read
                && let Some(pid) = id.get("supervisor_pid")
            {
                anyhow::ensure!(
                    pid == &self.pid.to_string(),
                    "ssh on port {} reached the VM of supervisor {pid}, not this guest's ({}): \
                     the forward lands on another VM",
                    self.ssh_port,
                    self.pid
                );
                eprintln!(
                    "ssh target verified: port {} reaches the VM of supervisor {pid}",
                    self.ssh_port
                );
                return Ok(());
            }
            if Instant::now() >= deadline {
                bail!(
                    "the guest's debug port never named its supervisor within {timeout:?} (is \
                     the debug-port lever on?): {read:?}"
                );
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    }

    /// The two-stage wait behind [`Guest::wait_for_ssh`], taking the port and a liveness
    /// probe rather than a `Guest` so it can be tested against a fake sshd without a VM.
    fn wait_for_ssh_ready(
        port: u16,
        timeout: Duration,
        mut supervisor_exited: impl FnMut() -> Result<Option<String>>,
    ) -> Result<String> {
        let deadline = Instant::now() + timeout;
        let forward = format!("{FORWARDED_SSH_HOST}:{port}");
        let addr: std::net::SocketAddr = forward.parse().expect("valid forward addr");

        // Stage 1 — a banner. The forward accepts immediately and only yields a banner once it
        // can reach the guest, so an empty/short read means "not yet".
        let banner = loop {
            if let Ok(mut stream) = TcpStream::connect_timeout(&addr, Duration::from_secs(2)) {
                stream.set_read_timeout(Some(Duration::from_secs(2))).ok();
                let mut buf = [0u8; 128];
                if let Ok(n) = stream.read(&mut buf) {
                    let banner = String::from_utf8_lossy(&buf[..n]).trim().to_string();
                    if banner.starts_with("SSH-") {
                        break banner;
                    }
                }
            }
            if let Some(status) = supervisor_exited()? {
                bail!("supervisor exited ({status}) before SSH was reachable");
            }
            if Instant::now() >= deadline {
                bail!("no SSH banner from {forward} within {timeout:?}");
            }
            std::thread::sleep(Duration::from_millis(500));
        };

        // Stage 2 — a session, which is what every caller actually wants. See the doc
        // comment on [`Guest::wait_for_ssh`] for why the banner does not imply one.
        loop {
            let last = match Self::ssh_session_ready(port) {
                Ok(()) => return Ok(banner),
                Err(why) => why,
            };
            if let Some(status) = supervisor_exited()? {
                bail!("supervisor exited ({status}) after answering {banner} on {forward}");
            }
            if Instant::now() >= deadline {
                bail!(
                    "{forward} answered {banner} but no SSH session could be established \
                     within {timeout:?}; last ssh error: {last}"
                );
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    /// Can a real SSH **session** be established on `port`? `true` is the cheapest remote
    /// command that still runs the whole ladder — transport, key auth, and PAM's account
    /// stage, which is the part the banner says nothing about. Returns ssh's own explanation
    /// on failure, flattened to one line.
    fn ssh_session_ready(port: u16) -> std::result::Result<(), String> {
        let port = port.to_string();
        let login = format!("claude@{FORWARDED_SSH_HOST}");
        let mut cmd = Command::new("ssh");
        cmd.args(["-p", &port]);
        cmd.args(SSH_SHARED_OPTS);
        // Short, because this is a poll: a probe that outlives what it polls for is just a
        // slower poll.
        cmd.args(["-o", "ConnectTimeout=5"]);
        cmd.args([login.as_str(), "true"]);
        match run_capped(cmd, Duration::from_secs(30)) {
            Ok(out) if out.status.success() => Ok(()),
            Ok(out) => Err(format!(
                "{} ({})",
                String::from_utf8_lossy(&out.stderr)
                    .trim()
                    .replace('\n', " | "),
                out.status
            )),
            Err(e) => Err(format!("{e:#}")),
        }
    }

    /// Run `remote_cmd` in the guest over SSH (through the `127.0.0.1:<ssh_port> → guest:22`
    /// forward, this VM's [`GuestConfig::with_ssh_port`] or 2222) and return its stdout. Logs in as
    /// the in-image `claude` user via the host's default key (passwordless — see memory
    /// `limina-fedora-access`); host-key checks are disabled (the per-VM forward reuses
    /// `127.0.0.1:<ssh_port>` across boots). Requires [`GuestConfig::with_net`] and a booted guest
    /// running sshd — call [`Guest::wait_for_ssh`] first. Errors if ssh exits non-zero
    /// (stderr is included in the message).
    pub fn ssh_exec(&self, remote_cmd: &str) -> Result<String> {
        self.ssh_exec_timeout(remote_cmd, SSH_CMD_TIMEOUT)
    }

    /// Leave the primary card to a test's own KMS presenter: isolate to `multi-user.target`,
    /// which evicts the session compositor, then stop kmscon, which from Fedora 45 on is the VT
    /// console and holds DRM master under that target too. Settles for 3 s, as the compositor's
    /// exit releases the card asynchronously.
    pub fn release_drm_master(&self) -> Result<()> {
        self.ssh_exec(
            "sudo -n systemctl isolate multi-user.target && \
             sudo -n systemctl stop 'kmsconvt@*.service'",
        )
        .context("isolating to multi-user.target and stopping kmscon")?;
        std::thread::sleep(Duration::from_secs(3));
        Ok(())
    }

    /// [`Guest::ssh_exec`] with an explicit deadline, for steps legitimately longer (or
    /// tighter) than the default cap. On expiry the local ssh is killed and the call fails;
    /// the remote command may keep running in the guest (fine for tests — the VM is torn
    /// down with the `Guest`).
    pub fn ssh_exec_timeout(&self, remote_cmd: &str, timeout: Duration) -> Result<String> {
        self.ssh_exec_timeout_or(remote_cmd, timeout, || {})
    }

    /// [`Guest::ssh_exec_timeout`], calling `at_expiry` when the deadline passes while the remote
    /// command is still running — the moment to take [`Guest::forensics`], since the kill that
    /// follows hangs the command up.
    pub fn ssh_exec_timeout_or(
        &self,
        remote_cmd: &str,
        timeout: Duration,
        at_expiry: impl FnOnce(),
    ) -> Result<String> {
        let port = self.ssh_port.to_string();
        let login = format!("claude@{FORWARDED_SSH_HOST}");
        let mut cmd = Command::new("ssh");
        cmd.args(["-p", &port]);
        cmd.args(SSH_SHARED_OPTS);
        cmd.args(["-o", "ConnectTimeout=10"]);
        cmd.args([login.as_str(), remote_cmd]);
        let out = run_capped_or(cmd, timeout, at_expiry).with_context(|| {
            format!("ssh `{remote_cmd}` to the guest ({FORWARDED_SSH_HOST}:{port})")
        })?;
        if !out.status.success() {
            bail!(
                "ssh `{remote_cmd}` failed ({}):\n{}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    /// Keep running `remote_cmd` over SSH until it succeeds (exit 0) or `timeout` elapses;
    /// returns the first successful stdout. For waiting on guest-side state that comes up
    /// asynchronously after sshd (e.g. the autologin graphical session).
    pub fn ssh_poll(&self, remote_cmd: &str, timeout: Duration) -> Result<String> {
        let deadline = Instant::now() + timeout;
        loop {
            let last_err = match self.ssh_exec(remote_cmd) {
                Ok(out) => return Ok(out),
                Err(e) => e,
            };
            if Instant::now() >= deadline {
                bail!("`{remote_cmd}` did not succeed within {timeout:?}; last: {last_err}");
            }
            std::thread::sleep(Duration::from_secs(2));
        }
    }

    /// Fail if this restore lost anything of the GPU's: see [`restore_losses`]. Call it once the
    /// restored guest answers. The lines are printed here because the scratch dir goes with the
    /// `Guest`.
    pub fn assert_restore_lost_nothing(&self) -> Result<()> {
        let log = self.supervisor_log();
        let lost = restore_losses(&log);
        if lost.is_empty() {
            return Ok(());
        }
        bail!(
            "the restore lost GPU state ({} line(s)):\n{}",
            lost.len(),
            lost.join("\n")
        )
    }

    /// Fail if the guest kernel logged a GPU error since it last suspended. Call it after a
    /// restore, once SSH answers.
    ///
    /// A restore test cannot see these any other way: the images' `kernel.printk` keeps all but
    /// emergency messages off the console, so a virtio-gpu `response 0x…` error (logged at `err`)
    /// never reaches `console.log`. The journal has the whole boot, which a resumed guest shares
    /// with its pre-suspend self, so only lines after the last `PM: suspend entry` count. The
    /// offending lines are printed here because the scratch dir goes with the `Guest`.
    pub fn assert_no_restore_kernel_errors(&self) -> Result<()> {
        let errors =
            self.ssh_exec("sudo journalctl -k -p err --no-pager -o short-monotonic || true")?;
        let anchor = self.ssh_exec(
            "sudo journalctl -k --no-pager -o short-monotonic -g 'PM: suspend entry' || true",
        )?;
        let bad = restore_kernel_errors(&errors, &anchor);
        if bad.is_empty() {
            return Ok(());
        }
        eprintln!("guest kernel GPU errors since the last suspend:");
        for line in &bad {
            eprintln!("  {line}");
        }
        bail!(
            "the guest kernel logged {} GPU error(s) after the restore:\n{}",
            bad.len(),
            bad.join("\n")
        )
    }

    /// The pid of the `limina` supervisor this guest is running under. Signal it to drive the
    /// real stop ladder (SIGTERM = the graceful path, a second one = force) while keeping the
    /// `Guest` alive to read its supervisor log — [`Guest::shutdown`] consumes the guest and
    /// takes its scratch dir, and with it the log, so a test that asserts on *how* the VM
    /// stopped needs this plus [`Guest::wait_for_exit`].
    pub fn supervisor_pid(&self) -> libc::pid_t {
        self.pid
    }

    /// The pid of the `limina-vmm` worker, a process whose executable is
    /// [`vmm_bin`](GuestConfig::vmm_bin). The supervisor normally has launchd start it, through a
    /// `limina-vmm --launcher <job label>` whose label carries the supervisor's pid, so the worker
    /// is that launcher's child. When the launchd path is unavailable (or `LIMINA_WORKER_LAUNCH=
    /// spawn`) it is the supervisor's own child, among others, so both matches go by the
    /// executable path, not the first child.
    pub fn worker_pid(&self) -> Result<libc::pid_t> {
        worker_pid_of(self.pid, &self.vmm_bin)
    }

    /// Trigger a host-side VM snapshot/suspend (M9): send `SIGUSR1` to the running worker, which
    /// quiesces the vCPUs, serializes vCPU + GIC + RAM state to the `--snapshot-file`, and exits
    /// with the "snapshotted" disposition (126); the supervisor reports the VM suspended and stops
    /// (suspend = teardown, NOT relaunch). Requires [`GuestConfig::with_snapshot`]. Returns once the
    /// signal is sent — await the exit via [`Guest::wait_supervisor_exit`], then resume in a fresh
    /// boot with [`GuestConfig::restore_from`] the [`Guest::snapshot_path`].
    pub fn snapshot(&self) -> Result<()> {
        anyhow::ensure!(
            self.snapshot_path.is_some(),
            "no snapshot file configured (use GuestConfig::with_snapshot)"
        );
        let worker = self.worker_pid()?;
        let rc = unsafe { libc::kill(worker, libc::SIGUSR1) };
        anyhow::ensure!(
            rc == 0,
            "kill(worker={worker}, SIGUSR1) failed: {}",
            std::io::Error::last_os_error()
        );
        Ok(())
    }

    /// Trigger the M9.2 **suspend bracket**: send `SIGTSTP` to the worker, which pulses the guest
    /// suspend button, polls the quiesce oracle, and — only if the guest fully s2idle-quiesces —
    /// snapshots + exits 126. On a guest that CANNOT quiesce (e.g. a virtiofs rootfs, whose
    /// `virtio_fs_freeze` returns -EOPNOTSUPP so s2idle aborts in-guest) the bracket times out, wakes
    /// the guest, and the worker keeps running — the fail-safe abort path this exercises. Requires
    /// [`GuestConfig::with_snapshot`] (which arms the bracket thread).
    pub fn suspend_bracket(&self) -> Result<()> {
        anyhow::ensure!(
            self.snapshot_path.is_some(),
            "no snapshot file configured (use GuestConfig::with_snapshot)"
        );
        let worker = self.worker_pid()?;
        let rc = unsafe { libc::kill(worker, libc::SIGTSTP) };
        anyhow::ensure!(
            rc == 0,
            "kill(worker={worker}, SIGTSTP) failed: {}",
            std::io::Error::last_os_error()
        );
        Ok(())
    }

    /// Trigger the suspend bracket the way a USER does: `SIGTSTP` to the **supervisor**, which is
    /// exactly what `limina suspend` sends (`vmlib::runtime`) and what the window's Suspend item
    /// ends up doing. [`Guest::suspend_bracket`] signals the worker directly, which is the right
    /// seam for testing the worker's own bracket but SKIPS everything the supervisor does first —
    /// including bringing dynamically-offlined vCPUs back before the snapshot (task #41). A test
    /// of supervisor-side pre-snapshot work has to come in through here.
    pub fn suspend_via_supervisor(&self) -> Result<()> {
        anyhow::ensure!(
            self.snapshot_path.is_some(),
            "no snapshot file configured (use GuestConfig::with_snapshot)"
        );
        let rc = unsafe { libc::kill(self.pid, libc::SIGTSTP) };
        anyhow::ensure!(
            rc == 0,
            "kill(supervisor={}, SIGTSTP) failed: {}",
            self.pid,
            std::io::Error::last_os_error()
        );
        Ok(())
    }

    /// Path to the VM snapshot file (inside the scratch dir), if [`GuestConfig::with_snapshot`]
    /// was set. Exists only after a [`Guest::snapshot`] has been taken.
    pub fn snapshot_path(&self) -> Option<&Path> {
        self.snapshot_path.as_deref()
    }

    /// The EFFECTIVE virtio-fs rootfs directory this guest serves — the per-guest APFS clone
    /// inside the scratch dir, NOT the shared tree named in [`GuestConfig`]. Tests that use the
    /// rootfs as a host↔guest channel must write their fixtures into the config tree BEFORE
    /// [`Guest::boot`] (the clone captures them) and read the guest's output HERE afterward.
    pub fn rootfs_dir(&self) -> PathBuf {
        self.scratch.join("rootfs")
    }

    /// The `limina-vmm` worker's `phys_footprint` in bytes — the page count macOS bills the process
    /// (Activity Monitor's "Memory", `proc_pid_rusage`'s `ri_phys_footprint`). The **worker** owns
    /// the guest-RAM `MAP_ANON` (the supervisor doesn't), so this is the number that must DROP when
    /// the guest returns memory through the balloon's free-page reporting / inflate. The go-to
    /// signal for M6 dynamic-memory tests.
    pub fn worker_phys_footprint(&self) -> Result<u64> {
        let worker = self.worker_pid()?;
        // SAFETY: zeroed POD; proc_pid_rusage fills it. The buffer arg is `rusage_info_t`
        // (`*mut c_void`) per Apple's API — we pass a pointer to our v2 struct.
        let mut info: libc::rusage_info_v2 = unsafe { std::mem::zeroed() };
        let rc = unsafe {
            libc::proc_pid_rusage(
                worker,
                libc::RUSAGE_INFO_V2,
                &mut info as *mut libc::rusage_info_v2 as *mut libc::rusage_info_t,
            )
        };
        anyhow::ensure!(rc == 0, "proc_pid_rusage(worker={worker}) failed: rc={rc}");
        Ok(info.ri_phys_footprint)
    }

    /// scp options matching [`Guest::ssh_exec`]'s ssh invocation, targeting THIS VM's forward port
    /// (scp's port flag is `-P`, capitalized). Built per-guest so a multi-VM test copies to the
    /// right VM instead of always 2222.
    fn scp_opts(&self) -> Vec<String> {
        let mut v = vec!["-P".to_string(), self.ssh_port.to_string()];
        v.extend(SSH_SHARED_OPTS.iter().map(|o| (*o).to_string()));
        v.push("-q".to_string());
        v
    }

    /// Copy a local file into the guest at `remote_path` via scp (same forward and login
    /// as [`Guest::ssh_exec`]).
    pub fn scp_to_guest(&self, local: &Path, remote_path: &str) -> Result<()> {
        let mut cmd = Command::new("scp");
        cmd.args(self.scp_opts())
            .arg(local)
            .arg(format!("claude@{FORWARDED_SSH_HOST}:{remote_path}"));
        let out = run_capped(cmd, SSH_CMD_TIMEOUT).context("scp to the guest")?;
        anyhow::ensure!(
            out.status.success(),
            "scp {local:?} -> guest:{remote_path} failed ({}):\n{}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
        Ok(())
    }

    /// Copy guest files matching `remote_glob` (expanded by the guest shell) into the local
    /// directory `local_dir` via scp.
    pub fn scp_from_guest(&self, remote_glob: &str, local_dir: &Path) -> Result<()> {
        fs::create_dir_all(local_dir)
            .with_context(|| format!("creating {local_dir:?} for scp output"))?;
        let mut cmd = Command::new("scp");
        cmd.args(self.scp_opts())
            .arg(format!("claude@{FORWARDED_SSH_HOST}:{remote_glob}"))
            .arg(local_dir);
        let out = run_capped(cmd, SSH_CMD_TIMEOUT).context("scp from the guest")?;
        anyhow::ensure!(
            out.status.success(),
            "scp guest:{remote_glob} -> {local_dir:?} failed ({}):\n{}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
        Ok(())
    }

    /// The per-guest scratch directory (removed on drop) — a place for test-local
    /// artifacts like pulled snapshot frames.
    pub fn scratch_dir(&self) -> &Path {
        &self.scratch
    }

    /// Record what a guest-side step that never came back was doing, while the guest is still up
    /// to be asked, and return the directory it went to.
    ///
    /// A wedged step fails as a timeout, and the evidence that would explain it dies with the VM:
    /// Drop removes the scratch dir and its supervisor log, and nothing ever looked inside the
    /// guest. So this keeps, under `target/test-forensics/`, the supervisor and console logs, the
    /// last captured scanout, a `sample` of the worker, and — for every guest process named
    /// `process` — each thread's state, `wchan` and blocked syscall plus an `eu-stack` of the whole
    /// process. Those are what tell a guest driver waiting on itself from a guest waiting on the
    /// host. Best effort throughout: a step that fails writes why into its file and the rest go on.
    ///
    /// `LIMINA_TEST_HOLD_ON_FAIL=1` then keeps the VM up for live debugging, until the `HOLD` file
    /// the message names is removed (or four hours pass).
    pub fn forensics(&self, what: &str, process: &str) -> PathBuf {
        let test = std::thread::current()
            .name()
            .unwrap_or("unnamed")
            .replace("::", "-");
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let dir = repo_root()
            .join("target/test-forensics")
            .join(format!("{test}-{stamp}-{}", self.pid));
        if let Err(e) = fs::create_dir_all(&dir) {
            eprintln!("forensics: cannot create {dir:?}: {e}");
            return dir;
        }
        let note = |name: &str, body: &str| {
            let _ = fs::write(dir.join(name), body);
        };
        note("what.txt", &format!("{what}\nguest process: {process}\n"));

        for (src, name) in [
            (self.supervisor_log.as_ref(), "supervisor.log"),
            (self.stdout_log.as_ref(), "supervisor.stdout"),
            (Some(&self.console_path), "console.log"),
            (self.capture_png.as_ref(), "scanout.png"),
        ] {
            if let Some(src) = src
                && let Err(e) = fs::copy(src, dir.join(name))
            {
                note(&format!("{name}.missing"), &format!("{src:?}: {e}\n"));
            }
        }

        // The guest first: it is the side a wedge usually leaves something to read on, and a
        // `sample` of a busy worker takes seconds the guest may not have.
        let dump = format!(
            "for p in $(pgrep -x {process}); do \
               echo \"=== pid $p: $(tr '\\0' ' ' < /proc/$p/cmdline)\"; \
               for t in /proc/$p/task/*; do \
                 echo \"--- tid ${{t##*/}} $(cat $t/comm) state=$(awk '/^State:/{{print $2}}' $t/status) \
                       wchan=$(cat $t/wchan) syscall=$(cat $t/syscall 2>&1)\"; \
               done; \
               if command -v eu-stack >/dev/null; then \
                 sudo -n eu-stack -p $p 2>&1 || eu-stack -p $p 2>&1; \
               else echo '(no eu-stack in this guest: dnf install elfutils)'; fi; \
             done; \
             echo '=== uptime'; uptime; \
             echo '=== pressure'; grep -H . /proc/pressure/* 2>&1; \
             echo '=== ps'; ps -eo pid,stat,wchan:24,pcpu,etime,comm --sort=-pcpu; \
             echo '=== dmesg'; sudo -n dmesg 2>&1 | tail -n 80"
        );
        match self.ssh_exec_timeout(&dump, Duration::from_secs(90)) {
            Ok(out) => note("guest.txt", &out),
            Err(e) => note(
                "guest.txt",
                &format!("the guest could not be asked: {e:#}\n"),
            ),
        }

        match self.worker_pid() {
            Ok(pid) => {
                let out = dir.join("worker-sample.txt");
                let mut cmd = Command::new("sample");
                cmd.arg(pid.to_string()).arg("3").arg("-file").arg(&out);
                if let Err(e) = run_capped(cmd, Duration::from_secs(60)) {
                    note("worker-sample.missing", &format!("{e:#}\n"));
                }
            }
            Err(e) => note("worker-sample.missing", &format!("{e:#}\n")),
        }

        eprintln!("forensics for {what}: {}", dir.display());
        if std::env::var_os("LIMINA_TEST_HOLD_ON_FAIL").is_some() {
            let hold = dir.join("HOLD");
            note(
                "HOLD",
                &format!(
                    "ssh -p {} claude@{FORWARDED_SSH_HOST}\nworker pid: {:?}\nrm this file to let \
                     the test finish\n",
                    self.ssh_port,
                    self.worker_pid().ok()
                ),
            );
            eprintln!(
                "HOLDING the VM for live debugging: ssh -p {} claude@{FORWARDED_SSH_HOST}; \
                 rm {} to release it",
                self.ssh_port,
                hold.display()
            );
            let until = Instant::now() + Duration::from_secs(4 * 3600);
            while hold.exists() && Instant::now() < until {
                std::thread::sleep(Duration::from_secs(5));
            }
        }
        dir
    }

    /// Feed `line` (a newline is appended) to the guest serial console input. Requires
    /// [`GuestConfig::with_console_input`]. Lets a test "type" at the guest — e.g. a command
    /// for the L1 init's echo mode (or, later, a real shell) to read and respond to.
    pub fn console_send(&mut self, line: &str) -> Result<()> {
        self.console_write(format!("{line}\n").as_bytes())
    }

    /// Feed `bytes` to the guest console input exactly as given, with no newline: a keypress
    /// for a firmware or bootloader menu, where a stray Enter would pick an entry.
    pub fn console_write(&mut self, bytes: &[u8]) -> Result<()> {
        let f = self
            .console_in
            .as_mut()
            .context("console input not enabled (use GuestConfig::with_console_input)")?;
        f.write_all(bytes)
            .and_then(|()| f.flush())
            .context("writing to console input fifo")?;
        Ok(())
    }

    /// Send `cmd` to the guest's console **command mode** (the L1 init's `limina.console_shell`)
    /// and return that command's output — everything the guest wrote between this command and its
    /// `LIMINA_SHELL_DONE` frame terminator. Requires an interactive console
    /// ([`GuestConfig::with_serial_input`]/[`with_console_input`]) and a guest in shell mode
    /// (await `LIMINA_SHELL_READY` first). This is the "type a command, assert its output"
    /// primitive that closes M2.5 Track A; tests typically `.contains()` on the result.
    ///
    /// Robust against interleaved kernel log: we slice between the previous frame boundary
    /// (the ready marker or the prior `DONE` line) and *this* command's `DONE`, keyed off the
    /// running count of terminators rather than fragile offsets.
    pub fn console_command(&mut self, cmd: &str, timeout: Duration) -> Result<String> {
        const DONE: &str = "LIMINA_SHELL_DONE";
        const READY: &str = "LIMINA_SHELL_READY";
        let done_before = self.console().matches(DONE).count();
        self.console_send(cmd)?;
        let deadline = Instant::now() + timeout;
        loop {
            let console = self.console();
            let dones: Vec<usize> = console.match_indices(DONE).map(|(i, _)| i).collect();
            if dones.len() > done_before {
                let this = dones[done_before];
                // Output starts after the previous frame boundary: the ready marker for the
                // first command, otherwise the end of the prior DONE line. Both boundaries are
                // ASCII, so these byte offsets are valid UTF-8 slice points.
                let start = if done_before == 0 {
                    console.find(READY).map(|i| i + READY.len()).unwrap_or(0)
                } else {
                    let prev = dones[done_before - 1];
                    console[prev..]
                        .find('\n')
                        .map(|nl| prev + nl + 1)
                        .unwrap_or(prev)
                };
                return Ok(console[start..this].trim().to_string());
            }
            if let Some(status) = self.child.try_wait().context("polling supervisor")? {
                bail!(
                    "supervisor exited ({status}) before console command {cmd:?} completed.\n\
                     --- console tail ---\n{}",
                    tail(&console, 40)
                );
            }
            if Instant::now() >= deadline {
                bail!(
                    "timed out after {timeout:?} waiting for {cmd:?} to complete (no {DONE}).\n\
                     --- console tail ---\n{}",
                    tail(&console, 40)
                );
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Request a clean shutdown (SIGTERM to the supervisor, which asks the guest to
    /// power off, climbing the rungs of its stop ladder), then wait up to `timeout` for the
    /// supervisor to exit. A guest that ignores every rung is *not* killed by that first
    /// signal — nothing in limina kills on a timer — so on overrun this escalates the way a
    /// user would, with a second SIGTERM (the force path), and only SIGKILLs if that fails too.
    pub fn shutdown(mut self, timeout: Duration) -> Result<Outcome> {
        let outcome = self.terminate(timeout)?;
        Ok(outcome)
    }

    /// Tear down a guest that **cannot power itself off** — one still in firmware/GRUB, or a
    /// stock image with neither `limina-agent` nor a reachable `qemu-guest-agent`. limina
    /// deliberately never kills such a guest on a timer (an ordinary stop is a request and
    /// nothing more), so asking politely would just burn `timeout` and come back `forced`.
    ///
    /// This asks the way a user would: `limina stop --force <supervisor pid>`. The supervisor
    /// still does its own clean teardown, so a `forced: true` outcome from here means the
    /// *supervisor* is wedged — which keeps that flag meaningful as an oracle instead of merely
    /// restating what the guest cannot do.
    ///
    /// When the CLI cannot reach the supervisor (it answers `stop` only once its runtime socket
    /// is up) or does not end it, this falls back to sending the force pair itself, so the
    /// teardown never depends on the CLI working.
    pub fn force_shutdown(mut self, timeout: Duration) -> Result<Outcome> {
        let budget = timeout.max(Duration::from_secs(1));
        let mut stop = Command::new(&self.limina_bin);
        stop.args([
            "stop",
            "--force",
            "--timeout",
            &budget.as_secs().to_string(),
            &self.pid.to_string(),
        ]);
        let cli = run_capped(stop, budget + Duration::from_secs(10));
        if self
            .child
            .try_wait()
            .context("polling supervisor")?
            .is_some()
        {
            return self.terminate(Duration::ZERO);
        }
        eprintln!(
            "limina-test: `limina stop --force {}` did not end the supervisor ({}); sending the \
             force signals directly",
            self.pid,
            match &cli {
                Ok(out) => format!(
                    "{}: {}",
                    out.status,
                    String::from_utf8_lossy(&out.stderr).trim()
                ),
                Err(e) => format!("{e:#}"),
            }
        );
        // `terminate` sends the second one, which is what makes the pair a force. The gap is
        // load-bearing: standard signals do not queue, so two SIGTERMs sent back to back
        // collapse into one delivery and the supervisor's counter never reaches 2 — the same
        // trap `vmlib::runtime::signal_stop` re-delivers around.
        unsafe {
            libc::kill(self.pid, libc::SIGTERM);
        }
        std::thread::sleep(Duration::from_millis(250));
        self.terminate(timeout)
    }

    /// Wait for the supervisor (and thus the VM) to exit **on its own** — for guests that
    /// self-terminate, e.g. one that powers itself off. Sends no signal while waiting, so the
    /// returned [`Outcome`] reflects how the guest ended (clean power-off → `code: Some(0)`; a
    /// crashed worker → non-zero / signal). On timeout it force-tears-down so no VM is left
    /// holding HVF, and the outcome is marked `forced`.
    pub fn wait_for_exit(mut self, timeout: Duration) -> Result<Outcome> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.child.try_wait().context("polling supervisor")? {
                self.torn_down = true;
                return Ok(self.outcome_from(status, false));
            }
            if Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        // Didn't self-exit in time — force it down (no orphaned VM).
        self.terminate(Duration::from_secs(0))
    }

    /// Wait for the supervisor to exit **on its own**, returning its [`Outcome`], **without**
    /// consuming the `Guest` or removing its scratch dir. Use this (not [`Guest::wait_for_exit`],
    /// which consumes `self` and so drops the scratch) when the run leaves an artifact behind that
    /// a follow-up needs — e.g. a suspend's `--snapshot-file`, which a second `Guest` restores
    /// from: the file lives in *this* Guest's scratch, so this Guest must stay alive (in scope)
    /// until the restoring boot has read it. Reaps the child so `Drop` won't signal a dead pid; on
    /// timeout it errors and leaves teardown to `Drop`.
    pub fn wait_supervisor_exit(&mut self, timeout: Duration) -> Result<Outcome> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.child.try_wait().context("polling supervisor")? {
                self.torn_down = true; // reaped; Drop must not signal a now-dead pid
                return Ok(self.outcome_from(status, false));
            }
            if Instant::now() >= deadline {
                bail!(
                    "supervisor did not exit within {timeout:?}.\n--- console tail ---\n{}",
                    tail(&self.console(), 40)
                );
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Internal teardown shared by [`Guest::shutdown`] and `Drop`.
    fn terminate(&mut self, timeout: Duration) -> Result<Outcome> {
        if self.torn_down {
            return Ok(Outcome {
                code: None,
                signal: None,
                forced: false,
            });
        }
        self.torn_down = true;

        // Already gone?
        if let Some(status) = self.child.try_wait().context("polling supervisor")? {
            return Ok(self.outcome_from(status, false));
        }

        // Ask nicely: SIGTERM the supervisor; it drives guest power-off then reaps the
        // worker. Reaping the supervisor guarantees the worker is reaped too.
        unsafe {
            libc::kill(self.pid, libc::SIGTERM);
        }
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.child.try_wait().context("polling supervisor")? {
                return Ok(self.outcome_from(status, false));
            }
            if Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }

        // Overran. An ordinary stop never kills the guest — the supervisor asks and then waits
        // — so a guest that ignores every rung is still running here, by design. Escalate the
        // way a user would: a SECOND SIGTERM is the force path, and the supervisor then tears
        // its own worker down cleanly instead of being killed out from under it.
        unsafe {
            libc::kill(self.pid, libc::SIGTERM);
        }
        let forced_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < forced_deadline {
            if let Some(status) = self.child.try_wait().context("polling supervisor")? {
                return Ok(self.outcome_from(status, true));
            }
            std::thread::sleep(Duration::from_millis(100));
        }

        // Even force didn't take: the supervisor itself is wedged. Kill it and net its orphaned
        // worker, so a test run can never leave a live VM holding HVF. The worker is found by
        // its lineage, so it has to be found BEFORE the kill: once the supervisor is gone, a
        // worker it spawned as its own child is reparented and nothing ties it to this run.
        let workers = run_worker_pids(self.pid, &self.vmm_bin);
        unsafe {
            libc::kill(self.pid, libc::SIGKILL);
        }
        kill_worker_pids(&workers, &self.vmm_bin);
        // A worker the supervisor launched in the moment between the look and the kill is still
        // under a launcher whose job label names this run.
        self.kill_stray_workers();
        let status = self
            .child
            .wait()
            .context("waiting on supervisor after SIGKILL")?;
        Ok(self.outcome_from(status, true))
    }

    fn outcome_from(&self, status: std::process::ExitStatus, forced: bool) -> Outcome {
        use std::os::unix::process::ExitStatusExt;
        Outcome {
            code: status.code(),
            signal: status.signal(),
            forced,
        }
    }

    /// Best-effort: SIGKILL this run's worker processes ([`kill_run_workers`]). Only reached on
    /// the forced path.
    fn kill_stray_workers(&self) {
        kill_run_workers(self.pid, &self.vmm_bin);
    }
}

/// The controlling side of a terminal a supervisor runs in. Dropping it hangs the terminal up.
struct Terminal {
    done: std::sync::Arc<std::sync::atomic::AtomicBool>,
    reader: Option<std::thread::JoinHandle<()>>,
}

impl Terminal {
    /// Give `cmd` a new terminal, as the leader of a session of its own, and copy what is written
    /// there into `log`.
    fn attach(cmd: &mut Command, mut log: fs::File) -> Result<Terminal> {
        use std::io::{Read, Write};
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        use std::os::unix::process::CommandExt;
        let (mut master, mut slave) = (-1, -1);
        // SAFETY: two out-parameters; no name, modes or size are asked for.
        let rc = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        anyhow::ensure!(rc == 0, "openpty: {}", std::io::Error::last_os_error());
        // SAFETY: two fresh descriptors nothing else owns.
        let (mut master, slave) =
            unsafe { (fs::File::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
        for fd in [master.as_raw_fd(), slave.as_raw_fd()] {
            // SAFETY: descriptors we own. The run gets the terminal as its stdio, nothing more.
            unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
        }
        cmd.stdin(Stdio::from(slave.try_clone()?));
        cmd.stdout(Stdio::from(slave.try_clone()?));
        cmd.stderr(Stdio::from(slave));
        // SAFETY: only async-signal-safe calls between fork and exec.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop = done.clone();
        // The thread owns the only copy of the controlling side, so its end is the hang-up.
        let reader = std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while !stop.load(Ordering::Relaxed) {
                let mut p = libc::pollfd {
                    fd: master.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                // SAFETY: one valid pollfd.
                if unsafe { libc::poll(&mut p, 1, 50) } > 0 {
                    match master.read(&mut buf) {
                        Ok(n) if n > 0 => {
                            let _ = log.write_all(&buf[..n]);
                        }
                        _ => std::thread::sleep(Duration::from_millis(50)),
                    }
                }
            }
        });
        Ok(Terminal {
            done,
            reader: Some(reader),
        })
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        self.done.store(true, Ordering::Relaxed);
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

impl Drop for Guest {
    fn drop(&mut self) {
        // Don't let a panicking test leak a live VM. Give the graceful path a short,
        // bounded window, then the forced path nets everything.
        let grace = Duration::from_secs(8);
        let _ = self.terminate(grace);
        // LIMINA_TEST_KEEP_SCRATCH=1 preserves the scratch dir (console/supervisor
        // logs, snapshot) for post-mortem — the logs are otherwise unrecoverable
        // when a multi-generation test fails past its first restore.
        if std::env::var_os("LIMINA_TEST_KEEP_SCRATCH").is_none() {
            let _ = fs::remove_dir_all(&self.scratch);
        }
        if let Some(sock) = &self.vsock_socket {
            let _ = fs::remove_file(sock);
        }
    }
}

/// A line-oriented connection to the guest vsock agent.
pub struct AgentConn {
    stream: UnixStream,
}

impl AgentConn {
    /// Receive one control-plane message, honoring `timeout`. Errors on timeout, EOF, or
    /// a malformed frame. Returns `(channel, message)`; unknown message types come back
    /// as [`limina_proto::Message::Unknown`], not as errors.
    pub fn recv(&mut self, timeout: Duration) -> Result<(u32, limina_proto::Message)> {
        self.stream
            .set_read_timeout(Some(timeout))
            .context("set_read_timeout")?;
        limina_proto::read_message(&mut self.stream)
            .context("reading control-plane message from guest agent (timeout?)")
    }

    /// Send one message to the agent on the control channel.
    pub fn send(&mut self, msg: &limina_proto::Message) -> Result<()> {
        limina_proto::write_message(&mut self.stream, limina_proto::CHANNEL_CONTROL, msg)
            .context("sending control-plane message to guest agent")
    }
}

/// SIGKILL the worker processes of the supervisor `supervisor` — its worker and, on the launchd
/// path, the launcher — and nothing else. Every pid is re-checked to still be `vmm_bin` right
/// before the kill, so a pid recycled since it was found is left alone.
///
/// Only processes of this one run are matched, by lineage: parallel tests and other sessions run
/// the same worker binary, and every supervisor names it in its own argv (`--vmm-bin`), so
/// anything keyed on the path alone reaches their VMs too.
pub fn kill_run_workers(supervisor: libc::pid_t, vmm_bin: &Path) {
    kill_worker_pids(&run_worker_pids(supervisor, vmm_bin), vmm_bin);
}

/// Force-stop a supervisor the harness spawned itself but not through [`Guest`] (a
/// `limina start <vm>` child, say) and reap it — the safety net for a test that dies mid-way.
///
/// First the way a user would, `limina stop --force <pid>`. If that cannot reach the supervisor
/// or does not end it, the force signals directly: SIGTERM re-delivered every 200 ms, never two
/// back to back — standard signals do not queue, so a pair sent together arrives as one, and one
/// is an ordinary stop that waits on the guest. Last, SIGKILL for the supervisor and its run's
/// worker ([`kill_run_workers`]). Never depends on the CLI to finish the job.
pub fn force_stop_child(
    child: &mut Child,
    limina_bin: &Path,
    vmm_bin: &Path,
    timeout: Duration,
) -> std::process::ExitStatus {
    let pid = child.id() as libc::pid_t;
    let exited = |child: &mut Child, within: Duration| {
        let deadline = Instant::now() + within;
        loop {
            if let Ok(Some(status)) = child.try_wait() {
                return Some(status);
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    };
    if let Some(status) = exited(child, Duration::ZERO) {
        return status;
    }
    let budget = timeout.max(Duration::from_secs(1));
    let mut stop = Command::new(limina_bin);
    stop.args([
        "stop",
        "--force",
        "--timeout",
        &budget.as_secs().to_string(),
        &pid.to_string(),
    ]);
    let _ = run_capped(stop, budget + Duration::from_secs(10));
    if let Some(status) = exited(child, Duration::from_secs(1)) {
        return status;
    }
    for _ in 0..5 {
        unsafe { libc::kill(pid, libc::SIGTERM) };
        if let Some(status) = exited(child, Duration::from_millis(200)) {
            return status;
        }
    }
    if let Some(status) = exited(child, budget) {
        return status;
    }
    let workers = run_worker_pids(pid, vmm_bin);
    let _ = child.kill();
    kill_worker_pids(&workers, vmm_bin);
    kill_run_workers(pid, vmm_bin);
    child.wait().unwrap_or_else(|_| {
        use std::os::unix::process::ExitStatusExt;
        std::process::ExitStatus::from_raw(libc::SIGKILL)
    })
}

/// SIGKILL each of `pids` that is still running `vmm_bin`, workers before their launchers.
fn kill_worker_pids(pids: &[libc::pid_t], vmm_bin: &Path) {
    let want = vmm_bin
        .canonicalize()
        .unwrap_or_else(|_| vmm_bin.to_path_buf());
    for &pid in pids {
        if pid > 1 && pid_path(pid).as_ref() == Some(&want) {
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
    }
}

/// The worker processes of the supervisor `supervisor` (see [`run_worker_pids_with`]), read from
/// the live process table.
pub fn run_worker_pids(supervisor: libc::pid_t, vmm_bin: &Path) -> Vec<libc::pid_t> {
    let want = vmm_bin
        .canonicalize()
        .unwrap_or_else(|_| vmm_bin.to_path_buf());
    run_worker_pids_with(supervisor, &want, child_pids, pid_path, proc_argv)
}

/// The processes of one run that execute the worker binary `want` (canonical): the worker as
/// the supervisor's own child, and on the launchd path each `limina-vmm --launcher <label>`
/// whose job label carries this supervisor's pid together with the worker under it. Workers come
/// first, launchers after, so a kill in this order takes the worker down before the process
/// that would notice it go.
///
/// The process table is read through the three functions so the selection can be tested
/// without running any of it.
pub fn run_worker_pids_with(
    supervisor: libc::pid_t,
    want: &Path,
    children: impl Fn(libc::pid_t) -> Vec<libc::pid_t>,
    exe: impl Fn(libc::pid_t) -> Option<PathBuf>,
    argv: impl Fn(libc::pid_t) -> Option<Vec<String>>,
) -> Vec<libc::pid_t> {
    let is_worker_bin = |p: libc::pid_t| exe(p).as_deref() == Some(want);
    let mut workers: Vec<libc::pid_t> = children(supervisor)
        .into_iter()
        .filter(|&p| is_worker_bin(p))
        .collect();
    let label = format!("{WORKER_JOB_PREFIX}{supervisor}.");
    let launchers: Vec<libc::pid_t> = children(1)
        .into_iter()
        .filter(|&p| is_worker_bin(p))
        .filter(|&p| {
            argv(p).is_some_and(|a| {
                a.get(1).map(String::as_str) == Some("--launcher")
                    && a.get(2).is_some_and(|l| l.starts_with(&label))
            })
        })
        .collect();
    for &launcher in &launchers {
        workers.extend(children(launcher).into_iter().filter(|&p| is_worker_bin(p)));
    }
    workers.extend(launchers);
    workers
}

/// Copy everything read from `pipe` to the file at `path` and to this process's stdout, until
/// the last writer closes it. Runs on its own thread.
fn tee_to_stdout(mut pipe: impl Read + Send + 'static, path: PathBuf) {
    std::thread::spawn(move || {
        let mut file = fs::OpenOptions::new().append(true).open(&path).ok();
        let mut buf = [0u8; 8192];
        loop {
            let n = match pipe.read(&mut buf) {
                Ok(0) => return,
                Ok(n) => n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => return,
            };
            if let Some(f) = file.as_mut() {
                let _ = f.write_all(&buf[..n]);
            }
            let mut out = std::io::stdout().lock();
            let _ = out.write_all(&buf[..n]);
            let _ = out.flush();
        }
    });
}

/// One worker launch as the supervisor describes it: the `key=value` fields of its identity
/// block (`docs/design/debug-port.md`, *The `identity` answer*). The same keys a guest reads from
/// the debug port. `resumed`, `gpu`, `boot` and `cpus` are what the supervisor configured for
/// the launch, not what the guest saw.
pub type Identity = std::collections::BTreeMap<String, String>;

/// A guest reboot as [`Guest::reboot_and_wait`] saw it.
#[derive(Debug, Clone)]
pub struct Rebooted {
    /// The guest's `boot_id` before the reboot and after it (they differ).
    pub boot_id_before: String,
    pub boot_id_after: String,
    /// The relaunched worker's identity block.
    pub launch: Identity,
}

fn describe_resumed(v: Option<&String>) -> &'static str {
    match v.map(String::as_str) {
        Some("yes") => "a resume (resumed=yes)",
        Some("no") => "a cold boot (resumed=no)",
        _ => "neither (no resumed= field)",
    }
}

/// The prefix of every identity line the supervisor prints.
const IDENTITY_LINE: &str = "limina: identity ";

/// The identity blocks the supervisor printed in `log`, one per worker launch, in order.
///
/// Every launch prints one, at its spawn, to the supervisor's stdout, whatever the `debug-port`
/// lever says (the lever gates only the guest's answers), so reading these needs nothing in the
/// guest. Only complete blocks are returned: `worker_pid` is the last field, and a log read
/// mid-print would otherwise hand back half a launch.
pub fn logged_identities(log: &str) -> Vec<Identity> {
    let mut out: Vec<Identity> = Vec::new();
    for line in log.lines() {
        let Some(kv) = line.strip_prefix(IDENTITY_LINE) else {
            continue;
        };
        let Some((k, v)) = kv.split_once('=') else {
            continue;
        };
        if k == "format" {
            out.push(Identity::new());
        }
        if let Some(block) = out.last_mut() {
            block.insert(k.to_string(), v.to_string());
        }
    }
    out.retain(|b| b.contains_key("worker_pid"));
    out
}

/// The documented stock-tools reader for one debug-port request (`docs/design/debug-port.md`),
/// as root, because stock udev leaves `/dev/vport*` root-only. Skips anything before the first
/// `format=` line (the tail of an answer an earlier reader abandoned), stops at the `.`
/// terminator, and gives up after 10 s of silence rather than hang. bash and coreutils only.
pub fn debug_port_reader(request: &str) -> String {
    format!(
        "sudo bash -c 'exec 3<>/dev/virtio-ports/org.limina.debug.0; \
         echo {request} >&3; on=; while IFS= read -r -t 10 l <&3; do \
         case $l in format=*) on=1;; esac; [ -n \"$on\" ] || continue; \
         [ \"$l\" = . ] && break; echo \"$l\"; done'"
    )
}

/// A debug-port answer as `key -> value`: every line holding an `=`, value verbatim.
pub fn parse_port_answer(text: &str) -> std::collections::BTreeMap<String, String> {
    text.lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.trim().to_string(), v.to_string()))
        .collect()
}

/// Last `n` lines of `s`.
fn tail(s: &str, n: usize) -> String {
    let lines: Vec<&str> = s.lines().collect();
    let start = lines.len().saturating_sub(n);
    lines[start..].join("\n")
}

/// APFS copy-on-write clone `src` → `dst` (`cp -c`): instant and space-shared, so a test
/// can boot a *writable* copy of the multi-GB image without mutating or duplicating it.
/// Public: suspend/restore tests use it to preserve a suspended guest's disk past its
/// scratch teardown (the restore must resume against the exact suspended filesystem).
pub fn cow_clone(src: &Path, dst: &Path) -> Result<()> {
    let status = Command::new("cp")
        .arg("-c")
        .arg(src)
        .arg(dst)
        .status()
        .with_context(|| format!("running cp -c {src:?} {dst:?}"))?;
    anyhow::ensure!(status.success(), "cp -c {src:?} {dst:?} failed ({status})");
    Ok(())
}

/// APFS copy-on-write clone of a whole DIRECTORY (`cp -cR`): per-file clones, so a guest can
/// get its own writable virtio-fs rootfs tree without copying the bytes. `dst` must not exist.
fn cow_clone_dir(src: &Path, dst: &Path) -> Result<()> {
    let status = Command::new("cp")
        .arg("-cR")
        .arg(src)
        .arg(dst)
        .status()
        .with_context(|| format!("running cp -cR {src:?} {dst:?}"))?;
    anyhow::ensure!(status.success(), "cp -cR {src:?} {dst:?} failed ({status})");
    Ok(())
}

/// Create a FIFO (named pipe) at `path`, mode 0600.
fn mkfifo(path: &Path) -> Result<()> {
    let c = std::ffi::CString::new(path.to_string_lossy().into_owned())
        .with_context(|| format!("path with NUL: {path:?}"))?;
    // SAFETY: `c` is a valid NUL-terminated C string for the lifetime of the call.
    if unsafe { libc::mkfifo(c.as_ptr(), 0o600) } != 0 {
        return Err(std::io::Error::last_os_error()).with_context(|| format!("mkfifo {path:?}"));
    }
    Ok(())
}

/// Quiet the things a fresh desktop does on its own, so a test measures its own workload
/// rather than the machine's background life.
///
/// The update machinery is both the loudest and the hungriest of them, and it has now
/// produced two failures that looked like something else entirely:
///
/// - **A rendering bug.** An update check ends in a notification banner drawn over the
///   desktop, at the top of the screen, between two captures a landmark test is comparing.
/// - **A broken discard path.** On F44 the daemon is `dnf5daemon-server` (PackageKit is
///   gone), and a seated guest stages a full *offline system update* within minutes of
///   login: `/var/lib/dnf` grew **4708 -> 5707 MiB in four minutes** in the window
///   `l2_qga_fstrim` spends waiting for a trim. btrfs put that gigabyte straight back into
///   the block group the test's deleted payload had just vacated, so the host file could not
///   return those blocks and the trim read as broken. Measured 2026-09-24;
///   `spikes/qga-fstrim/RESULTS.md` has the numbers.
///
/// Hence the order below: kill the asker (`gnome-software`) first, then stop **and mask**
/// each daemon, because they are socket-, timer- and D-Bus-activated and a stop alone just
/// invites the next request to start them again mid-test.
///
/// The commands are best-effort on purpose. A guest without these services, or with no GNOME
/// session behind the compositor under test, should not fail here -- the point is to remove
/// a disturbance where one exists, not to require it. Masking touches only the booted COW
/// clone, which is discarded at teardown.
///
/// This does NOT stop a clock. A panel clock advancing between two captures is a *correct*
/// desktop, and a test whose landmarks cover the panel has to account for that itself.
pub fn quiesce_desktop(guest: &Guest) {
    let cmds = [
        // The asker goes first, so nothing re-requests a download between stop and mask.
        // `-x` (exact process name), NOT `-f`: a full-command-line match also matches the
        // shell sshd started to run this very command, so `pkill -f` would kill its own
        // parent before reporting anything.
        "pkill -x gnome-software 2>/dev/null || true",
        // F44's package daemon. Without this the guest quietly downloads ~1 GiB.
        "sudo systemctl stop dnf5daemon-server.service 2>/dev/null || true",
        "sudo systemctl mask dnf5daemon-server.service 2>/dev/null || true",
        // Its predecessor, for older images.
        "sudo systemctl stop packagekit.service packagekit-offline-update.service 2>/dev/null || true",
        "sudo systemctl mask packagekit.service 2>/dev/null || true",
        "sudo systemctl stop dnf-makecache.timer 2>/dev/null || true",
        // The other downloader a desktop drives on its own.
        "sudo systemctl stop flatpak-system-helper.service 2>/dev/null || true",
        "sudo systemctl mask flatpak-system-helper.service 2>/dev/null || true",
        // Do Not Disturb, for a session that has a GNOME shell to listen.
        "export XDG_RUNTIME_DIR=/run/user/1000          DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus;          gsettings set org.gnome.desktop.notifications show-banners false 2>/dev/null || true",
        "export XDG_RUNTIME_DIR=/run/user/1000          DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus;          gsettings set org.gnome.desktop.screensaver idle-activation-enabled false 2>/dev/null || true",
        "export XDG_RUNTIME_DIR=/run/user/1000          DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus;          gsettings set org.gnome.desktop.session idle-delay 0 2>/dev/null || true",
    ];
    for c in cmds {
        let _ = guest.ssh_exec(c);
    }
}

/// Lines where a venus ring went **fatal**: it stopped consuming, and every
/// `vkWaitRingSeqnoMESA` on it now waits for a head that will never move again. The guest's
/// compositor parks in that wait holding the last frame it presented — a correct-looking
/// picture — which is why this has to be asserted on rather than inferred from pixels.
///
/// The markers mirror the three `die()` sites in virglrs `src/venus/ring_thread.rs`, matched on
/// the stable tail of each sentence because the rest of the line carries ids and seqnos.
///
/// This needle read `wait_ring_seqno STUCK` until 2026-09-08. That is the **C** renderer's
/// wording and appears nowhere in virglrs, so it matched nothing for the entire life of the Rust
/// renderer: `l2_synoik_restore_landmarks` printed `ring stalls: 0` on restores whose compositor
/// context had just been poisoned by the first marker below. Pair it with
/// [`renderer::spoke`](crate::renderer::spoke) — the positive control that the renderer wrote to
/// this log at all, without which "no stalls" and "no renderer" read alike.
///
/// The `ring-seqno wait stuck >500ms` line is deliberately absent: virglrs prints it as a
/// diagnostic and then goes on waiting, so it fires on host load and says nothing about a ring
/// that is actually finished.
pub fn ring_stalls(log: &str) -> Vec<&str> {
    /// The waiter and its own ring thread are blocked on each other.
    const DEADLOCKED: &str = "neither can proceed";
    /// The ring is drained and the guest asked to be told about bytes it never sent.
    const UNREACHABLE: &str = "cannot reach ring seqno";
    /// The guest wrote more than its own ring buffer holds.
    const OVERRAN: &str = "-byte ring";
    log.lines()
        .filter(|l| {
            [DEADLOCKED, UNREACHABLE, OVERRAN]
                .iter()
                .any(|m| l.contains(m))
        })
        .collect()
}

/// What a restore did not bring back, from a restoring worker's supervisor log: every error the
/// GPU restore logged (a refused arena, a context restored lost, a dropped or failed replay), and
/// every account the GPU host gave of a value it could not reproduce (its `restore:` lines, which
/// it logs only when something is lost).
///
/// A restore can lose a context and still look right: the rest of the device comes back, and a
/// still desktop shows the lost client's last frame. So a test that restores GPU state asserts
/// this is empty rather than leaving it to the pixels. The worker's
/// `gpu restore: extension: N contexts, ... back` line says the extension was restored at all.
pub fn restore_losses(log: &str) -> Vec<&str> {
    log.lines()
        .filter(|l| {
            (l.contains("ERROR") && l.contains("gpu restore:"))
                || (l.contains("limina_gpu_host") && l.contains("] restore:"))
                || l.contains("staged snapshot replay failed")
                || l.contains("replay dropped")
        })
        .collect()
}

/// The GPU errors in a guest's `journalctl -k -p err -o short-monotonic` output that were logged
/// at or after the last line of `suspends` (the same format, filtered to `PM: suspend entry`), so
/// a resumed guest is judged on what happened since it went to sleep and not on its boot. With no
/// suspend on record every line counts.
pub fn restore_kernel_errors(errors: &str, suspends: &str) -> Vec<String> {
    /// `[   12.345678] host kernel: …` → 12.345678.
    fn stamp(line: &str) -> Option<f64> {
        let rest = line.trim_start().strip_prefix('[')?;
        rest[..rest.find(']')?].trim().parse().ok()
    }
    const GPU: [&str; 3] = ["virtio_gpu", "[drm]", "*ERROR*"];
    let since = suspends.lines().rev().find_map(stamp).unwrap_or(f64::MIN);
    errors
        .lines()
        .filter(|l| stamp(l).is_some_and(|t| t >= since))
        .filter(|l| GPU.iter().any(|m| l.contains(m)))
        .map(str::to_string)
        .collect()
}

pub fn assert_console_has(console: &str, needles: &[&str]) -> Result<()> {
    for n in needles {
        if !console.contains(n) {
            return Err(anyhow!(
                "console missing expected marker {n:?}.\n--- tail ---\n{}",
                tail(console, 40)
            ));
        }
    }
    Ok(())
}

// --- named-pasteboard helpers (the M5 clipboard-bridge oracle) -----------------------
//
// Tests point the supervisor at a private NAMED pasteboard via the LIMINA_PASTEBOARD env
// (never the user's real clipboard) and use these to play the macOS side: reading what
// the bridge wrote, and writing what the bridge should offer to the guest.

/// Read the string content of the named pasteboard (None if empty/non-string).
pub fn pasteboard_text(name: &str) -> Option<String> {
    use objc2_app_kit::{NSPasteboard, NSPasteboardTypeString};
    use objc2_foundation::NSString;
    unsafe {
        let pb = NSPasteboard::pasteboardWithName(&NSString::from_str(name));
        pb.stringForType(NSPasteboardTypeString)
            .map(|s| s.to_string())
    }
}

/// Replace the named pasteboard's content with `text` (bumps its change count, exactly
/// like a macOS app copying).
pub fn set_pasteboard_text(name: &str, text: &str) {
    use objc2_app_kit::{NSPasteboard, NSPasteboardTypeString};
    use objc2_foundation::NSString;
    unsafe {
        let pb = NSPasteboard::pasteboardWithName(&NSString::from_str(name));
        pb.clearContents();
        pb.setString_forType(&NSString::from_str(text), NSPasteboardTypeString);
    }
}

/// Like [`set_pasteboard_text`], but with a deliberate delay between `clearContents` and
/// `setString` — a magnified version of the window every real writer opens (AppKit bumps
/// `changeCount` on the clear, NOT on the subsequent write). Lets a test force the
/// clipboard poller to observe the pasteboard mid-write deterministically.
pub fn set_pasteboard_text_slowly(name: &str, text: &str, midwrite_delay: Duration) {
    use objc2_app_kit::{NSPasteboard, NSPasteboardTypeString};
    use objc2_foundation::NSString;
    unsafe {
        let pb = NSPasteboard::pasteboardWithName(&NSString::from_str(name));
        pb.clearContents();
        std::thread::sleep(midwrite_delay);
        pb.setString_forType(&NSString::from_str(text), NSPasteboardTypeString);
    }
}

#[cfg(test)]
mod identity_tests {
    use super::*;

    /// Two launches between other log lines, and a third still being printed.
    const LOG: &str = "\
guest SSH forward ready: ssh -p 2300 <user>@127.0.0.1
limina: identity format=1
limina: identity limina_git_rev=0123456789ab
limina: identity launch_id=aaaa
limina: identity resumed=no
limina: identity gpu=coexist
limina: identity supervisor_pid=10
limina: identity worker_pid=11
[2026-10-10T00:00:00Z INFO  limina::supervisor] guest rebooted; relaunching
limina: identity format=1
limina: identity launch_id=bbbb
limina: identity resumed=no
limina: identity vm=disk with spaces.raw
limina: identity supervisor_pid=10
limina: identity worker_pid=12
limina: identity format=1
limina: identity launch_id=cccc
";

    #[test]
    fn launches_are_read_in_order_and_a_half_printed_one_is_not_one_yet() {
        let ids = logged_identities(LOG);
        assert_eq!(ids.len(), 2, "{ids:?}");
        assert_eq!(ids[0]["launch_id"], "aaaa");
        assert_eq!(ids[0]["gpu"], "coexist");
        assert_eq!(ids[1]["launch_id"], "bbbb");
        assert_eq!(ids[1]["worker_pid"], "12");
        assert_eq!(ids[1]["vm"], "disk with spaces.raw");
        assert!(!ids[1].contains_key("gpu"), "a field leaked between blocks");
        assert!(logged_identities("no identity here\n").is_empty());
    }

    #[test]
    fn a_port_answer_parses_like_the_documented_reader_prints_it() {
        let answer =
            "format=1\nerror=disabled\nenable=start the VM with LIMINA_DEBUG_PORT=1, or …\n";
        let m = parse_port_answer(answer);
        assert_eq!(m["format"], "1");
        assert_eq!(m["error"], "disabled");
        assert!(m["enable"].contains("LIMINA_DEBUG_PORT=1"));
        assert_eq!(m.len(), 3);
        let reader = debug_port_reader("host-state");
        assert!(reader.contains("echo host-state >&3"), "{reader}");
        assert!(reader.contains("/dev/virtio-ports/org.limina.debug.0"));
    }
}

#[cfg(test)]
mod teardown_tests {
    use super::*;

    /// The launchd path, on a fabricated process table: this run's launcher and the worker under
    /// it are found, and another supervisor's — including one whose pid has this one's as a
    /// prefix — are not. So is a direct child, and nothing that is not the worker binary.
    #[test]
    fn a_runs_workers_are_selected_by_lineage() {
        let vmm = Path::new("/opt/limina/limina-vmm");
        let other = Path::new("/bin/sh");
        // pid -> (parent, exe, argv)
        let table: Vec<(libc::pid_t, libc::pid_t, &Path, Vec<String>)> = vec![
            (100, 50, other, vec!["limina".into()]),
            // This supervisor's own child worker (the spawn path) and another child of it.
            (101, 100, vmm, vec!["limina-vmm".into(), "--cpus".into()]),
            (102, 100, other, vec!["limina".into()]),
            // This run's launcher (a child of launchd) and the worker under it.
            (
                200,
                1,
                vmm,
                vec![
                    "limina-vmm".into(),
                    "--launcher".into(),
                    format!("{WORKER_JOB_PREFIX}100.2"),
                ],
            ),
            (201, 200, vmm, vec!["limina-vmm".into()]),
            // Supervisor 1000's launcher: its label starts with "…worker.100" too.
            (
                300,
                1,
                vmm,
                vec![
                    "limina-vmm".into(),
                    "--launcher".into(),
                    format!("{WORKER_JOB_PREFIX}1000.0"),
                ],
            ),
            (301, 300, vmm, vec!["limina-vmm".into()]),
            // Another worker binary entirely, under a launcher-looking argv.
            (
                400,
                1,
                other,
                vec![
                    "x".into(),
                    "--launcher".into(),
                    format!("{WORKER_JOB_PREFIX}100.3"),
                ],
            ),
        ];
        let children = |p: libc::pid_t| {
            table
                .iter()
                .filter(|r| r.1 == p)
                .map(|r| r.0)
                .collect::<Vec<_>>()
        };
        let exe = |p: libc::pid_t| table.iter().find(|r| r.0 == p).map(|r| r.2.to_path_buf());
        let argv = |p: libc::pid_t| table.iter().find(|r| r.0 == p).map(|r| r.3.clone());
        assert_eq!(
            run_worker_pids_with(100, vmm, children, exe, argv),
            vec![101, 201, 200],
            "workers first, then this run's launcher, and nothing of supervisor 1000's"
        );
    }

    fn dead_within(child: &mut Child, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if child.try_wait().ok().flatten().is_some() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }

    /// The forced teardown kills this run's worker and nothing else. Parallel tests share one
    /// worker binary, and every supervisor names it in its own argv (`--vmm-bin`), so a match on
    /// the path reaches other runs' workers and supervisors too.
    ///
    /// Three processes, all carrying the fake worker's path: this test's own child running it
    /// (the run's worker, the test process standing in for its supervisor), a process running it
    /// under another parent (another run's worker), and a shell with the path in its argv
    /// (another run's supervisor). Only the first may die.
    #[test]
    fn a_forced_teardown_kills_only_its_own_worker() {
        let dir = std::env::temp_dir().join(format!(
            "limina-test-teardown-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let fake = dir.join("limina-vmm");
        fs::copy("/bin/sleep", &fake).unwrap();
        // A copied platform binary is killed at exec until it carries a signature of its own.
        let signed = Command::new("codesign")
            .args(["-s", "-", "-f"])
            .arg(&fake)
            .output()
            .unwrap();
        assert!(signed.status.success(), "ad-hoc signing the fake worker");
        let fake = fake.canonicalize().unwrap();

        // No inherited stdio: the shells' own children outlive a kill of the shell, and one
        // holding the test's output open reads to nextest as a leak.
        let quiet = |mut c: Command| {
            c.stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            c.spawn().unwrap()
        };
        let mut ours = quiet({
            let mut c = Command::new(&fake);
            c.arg("300");
            c
        });
        let mut other_worker = quiet({
            let mut c = Command::new("/bin/sh");
            c.arg("-c").arg("\"$0\" 300 & wait").arg(&fake);
            c
        });
        let mut other_supervisor = quiet({
            let mut c = Command::new("/bin/sh");
            c.args(["-c", "sleep 300; :", "limina", "--vmm-bin"])
                .arg(&fake);
            c
        });
        // Let the shell start its worker.
        let deadline = Instant::now() + Duration::from_secs(10);
        let theirs = loop {
            let kids = child_pids(other_worker.id() as libc::pid_t);
            if let Some(&p) = kids.iter().find(|&&p| pid_path(p).as_ref() == Some(&fake)) {
                break p;
            }
            assert!(
                Instant::now() < deadline,
                "the other run's worker never started"
            );
            std::thread::sleep(Duration::from_millis(20));
        };

        kill_run_workers(std::process::id() as libc::pid_t, &fake);

        let ours_died = dead_within(&mut ours, Duration::from_secs(5));
        // A SIGKILL is not instant to observe, and a killed process lingers as a zombie, which
        // still answers kill(0) — so give the others time to die and ask for the executable,
        // which a zombie no longer has.
        std::thread::sleep(Duration::from_millis(500));
        let theirs_alive = pid_path(theirs).as_ref() == Some(&fake);
        let other_supervisor_alive = other_supervisor.try_wait().ok().flatten().is_none();
        for p in child_pids(other_supervisor.id() as libc::pid_t) {
            unsafe { libc::kill(p, libc::SIGKILL) };
        }
        for c in [&mut ours, &mut other_worker, &mut other_supervisor] {
            let _ = c.kill();
            let _ = c.wait();
        }
        unsafe { libc::kill(theirs, libc::SIGKILL) };
        let _ = fs::remove_dir_all(&dir);

        assert!(
            ours_died,
            "the run's own worker survived its forced teardown"
        );
        assert!(
            theirs_alive,
            "the forced teardown killed another run's worker"
        );
        assert!(
            other_supervisor_alive,
            "the forced teardown killed another run's supervisor"
        );
    }
}

#[cfg(test)]
mod restore_losses_tests {
    use super::restore_losses;

    #[test]
    fn a_refused_arena_and_a_lost_context_are_losses() {
        // The first two lines are the failed run's, verbatim; the third its GPU host's account.
        let log = "\
[2026-10-16T22:29:15.368506Z INFO  limina_vmm::krun] display-resize: listening at \"/tmp/r.sock\"\n\
[2026-10-16T22:29:15.862151Z ERROR krun_devices::virtio::gpu::worker] gpu restore: extension: GPU host refused arena: status 5\n\
[2026-10-16T23:56:53.122616Z WARN  limina_gpu_host::server] restore: arena 3 of context 1 wanted at 0x1504180000, the space offers 0x1504178000\n\
[2026-10-17T00:00:00.000000Z ERROR krun_devices::virtio::gpu::ext] gpu restore: extension: context 3 restored lost: an arena of its is not at its address\n";
        assert_eq!(restore_losses(log).len(), 3);
    }

    #[test]
    fn a_whole_restore_is_not_a_loss() {
        let log = "\
[2026-10-17T00:11:30.896181Z INFO  limina_gpu_host::server] GPU host up on Apple M1 Max\n\
[2026-10-17T00:11:35.418061Z INFO  krun::vmm::builder] restore: read + validated the snapshot head (1099 MiB file) in 4.5s\n\
[2026-10-17T00:11:39.000000Z INFO  krun_devices::virtio::gpu::worker] gpu restore: extension: 2 contexts, 9 arenas, 3 surfaces back\n\
[2026-10-17T00:11:39.000000Z WARN  krun_devices::virtio::gpu::worker] gpu restore: surface 50: rows not written; blank until redrawn\n";
        assert!(restore_losses(log).is_empty());
    }
}

#[cfg(test)]
mod restore_kernel_errors_tests {
    use super::restore_kernel_errors;

    const ERRORS: &str = "\
[    3.101000] fedora kernel: [drm] *ERROR* boot-time noise that predates the suspend
[    4.200000] fedora kernel: nvme nvme0: unrelated error
[  812.400000] fedora kernel: virtio_gpu virtio1: response 0x1200 (command 0x105)
[  812.400100] fedora kernel: [drm:virtio_gpu_dequeue_ctrl_func] *ERROR* response 0x1203
[  813.000000] fedora kernel: usb 1-1: unrelated error after the restore
";

    #[test]
    fn only_gpu_errors_after_the_last_suspend_count() {
        let suspends = "\
[  300.000000] fedora kernel: PM: suspend entry (deep)
[  800.000000] fedora kernel: PM: suspend entry (deep)
";
        let bad = restore_kernel_errors(ERRORS, suspends);
        assert_eq!(bad.len(), 2, "{bad:?}");
        assert!(bad[0].contains("response 0x1200"));
        assert!(bad[1].contains("response 0x1203"));
    }

    #[test]
    fn a_clean_restore_has_nothing_to_report() {
        let suspends = "[  900.000000] fedora kernel: PM: suspend entry (deep)\n";
        assert!(restore_kernel_errors(ERRORS, suspends).is_empty());
        assert!(restore_kernel_errors("-- No entries --\n", suspends).is_empty());
    }

    #[test]
    fn with_no_suspend_on_record_the_whole_boot_counts() {
        let bad = restore_kernel_errors(ERRORS, "-- No entries --\n");
        assert_eq!(bad.len(), 3, "{bad:?}");
    }
}

#[cfg(test)]
mod run_capped_tests {
    use super::*;

    #[test]
    fn quick_command_returns_output() {
        let mut cmd = Command::new("/bin/echo");
        cmd.arg("hello");
        let out = run_capped(cmd, Duration::from_secs(10)).expect("echo runs");
        assert!(out.status.success());
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "hello");
    }

    #[test]
    fn wedged_command_is_killed_at_the_deadline() {
        let mut cmd = Command::new("/bin/sleep");
        cmd.arg("3600");
        let start = Instant::now();
        let err = run_capped(cmd, Duration::from_millis(300)).expect_err("must time out");
        assert!(start.elapsed() < Duration::from_secs(10), "killed promptly");
        assert!(err.to_string().contains("did not finish"), "{err}");
    }

    /// The one line that made this needle matter, captured verbatim from a synoik restore on
    /// 2026-09-08 (worker log, `RUST_LOG=info`). The previous needle read the C's
    /// `wait_ring_seqno STUCK` and scored this log as zero stalls.
    const SYNOIK_RESTORE_DEADLOCK: &str = "\
[2026-09-08T10:54:20Z INFO  limina::window] display: restored guest\n\
[virglrs] ctx 2: 187653480211552 waits for ring seqno 232956 while 187653480211552 sleeps for \
virtqueue                      seqno 1, which only this stream can publish -- neither can proceed\n\
[2026-09-08T10:54:20.721976Z ERROR krun_rutabaga_gfx::virgl_renderer] virglrs: ring wait: the \
context is poisoned\n";

    #[test]
    fn a_ring_that_deadlocked_on_restore_is_counted() {
        let stalls = ring_stalls(SYNOIK_RESTORE_DEADLOCK);
        assert_eq!(stalls.len(), 1, "got {stalls:?}");
        assert!(
            stalls[0].contains("waits for ring seqno 232956"),
            "{stalls:?}"
        );
    }

    /// The C's spelling must NOT be what this matches — restoring it would re-open the gap,
    /// since virglrs never prints it.
    #[test]
    fn the_c_renderers_wording_is_not_what_we_look_for() {
        let c_only = "[virgl] vkr: wait_ring_seqno STUCK ring 1 seqno 5\n";
        assert!(ring_stalls(c_only).is_empty(), "matched the C's wording");
    }

    /// A ring that is merely slow is not a ring that is finished: virglrs logs this and keeps
    /// waiting, so counting it would make the oracle fire on host load.
    #[test]
    fn the_slow_wait_diagnostic_is_not_a_stall() {
        let slow = "[virglrs] ctx 2: 99 ring-seqno wait stuck >500ms: want 7 head 3 tail 9 \
                    status 0x1\n";
        assert!(
            ring_stalls(slow).is_empty(),
            "counted the non-fatal diagnostic"
        );
    }

    #[test]
    fn the_other_two_fatal_endings_are_counted() {
        let drained = "[virglrs] ctx 2: 99 is drained at 4 and cannot reach ring seqno 12\n";
        let overran = "[virglrs] 99: guest wrote 9000 bytes into a 4096-byte ring\n";
        assert_eq!(ring_stalls(drained).len(), 1, "drained ring missed");
        assert_eq!(ring_stalls(overran).len(), 1, "ring overrun missed");
    }

    #[test]
    fn a_healthy_restore_has_no_stalls() {
        let healthy = "\
[virglrs] vrend: OpenGL ES 3.1 Mesa 26.3.0-devel (gles 31), 152 formats\n\
[2026-09-08T10:54:20.656434Z INFO  krun_devices::virtio::gpu::virtio_gpu] gpu restore: resource \
content restored (2 contexts, 0 failed), 1 scanout flips\n";
        assert!(
            ring_stalls(healthy).is_empty(),
            "false positive on a clean restore"
        );
    }

    /// A guest that answers the banner and refuses every session. That is not a contrivance:
    /// it is exactly the state a real guest is in between sshd starting to listen and
    /// `systemd-user-sessions.service` removing `/run/nologin`, and it is the state the
    /// banner-only wait used to call "ready" (measured ~1.0-1.14 s wide on three boots in
    /// eight -- `spikes/ssh-staging-race/`).
    fn banner_only_sshd() -> (u16, std::sync::Arc<std::sync::atomic::AtomicBool>) {
        use std::io::Write;
        use std::sync::atomic::{AtomicBool, Ordering};

        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("binding a fake sshd");
        let port = listener.local_addr().expect("fake sshd addr").port();
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let flag = std::sync::Arc::clone(&stop);
        std::thread::spawn(move || {
            listener.set_nonblocking(true).ok();
            while !flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    // Greet and hang up, over and over: every probe sees a healthy banner and
                    // no session, however many times it asks.
                    Ok((mut c, _)) => {
                        let _ = c.write_all(b"SSH-2.0-OpenSSH_10.2\r\n");
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(20)),
                }
            }
        });
        (port, stop)
    }

    fn a_closed_port() -> u16 {
        let l = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("probing a free port");
        let port = l.local_addr().expect("probed addr").port();
        drop(l);
        port
    }

    /// The bug `venus_clear_rect` died of: the wait returned on the banner, the caller ran its
    /// first command, and the guest refused it with `pam_nologin`.
    #[test]
    fn a_banner_alone_is_not_readiness() {
        let (port, stop) = banner_only_sshd();
        let started = Instant::now();
        let err = Guest::wait_for_ssh_ready(port, Duration::from_secs(4), || Ok(None))
            .expect_err("a guest that only answers banners must NOT count as ready");
        stop.store(true, std::sync::atomic::Ordering::Relaxed);

        let msg = err.to_string();
        // It saw the banner -- so this is the second stage failing, not the first.
        assert!(msg.contains("SSH-2.0-OpenSSH_10.2"), "{msg}");
        assert!(msg.contains("no SSH session could be established"), "{msg}");
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "the wait ran far past its own timeout: {:?}",
            started.elapsed()
        );
    }

    /// The first stage still has to be able to fail on its own, and say which one it was.
    #[test]
    fn a_forward_that_never_answers_fails_at_the_banner() {
        let err = Guest::wait_for_ssh_ready(a_closed_port(), Duration::from_secs(2), || Ok(None))
            .expect_err("nothing is listening");
        assert!(err.to_string().contains("no SSH banner"), "{err}");
    }

    /// A supervisor that died must end the wait now, not at the timeout -- the whole point of
    /// polling it. Generous timeout, so a wait that ignored it would blow the assertion.
    #[test]
    fn a_dead_supervisor_ends_the_wait_immediately() {
        let started = Instant::now();
        let err = Guest::wait_for_ssh_ready(a_closed_port(), Duration::from_secs(120), || {
            Ok(Some("exit status: 1".to_string()))
        })
        .expect_err("the supervisor is gone");
        assert!(err.to_string().contains("supervisor exited"), "{err}");
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "waited {:?} for a supervisor that was already gone",
            started.elapsed()
        );
    }

    #[test]
    fn failing_command_reports_status_not_timeout() {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "echo oops >&2; exit 3"]);
        let out = run_capped(cmd, Duration::from_secs(10)).expect("sh runs to completion");
        assert_eq!(out.status.code(), Some(3));
        assert_eq!(String::from_utf8_lossy(&out.stderr).trim(), "oops");
    }
}

#[cfg(test)]
mod frame_tests {
    use super::*;

    fn write_png(path: &Path, color: png::ColorType, w: u32, h: u32, data: &[u8]) {
        let file = fs::File::create(path).unwrap();
        let mut enc = png::Encoder::new(std::io::BufWriter::new(file), w, h);
        enc.set_color(color);
        enc.set_depth(png::BitDepth::Eight);
        enc.write_header().unwrap().write_image_data(data).unwrap();
    }

    /// `capture still` writes RGB, the capture sink RGBA; both decode to the same frame.
    #[test]
    fn an_rgb_still_and_an_rgba_capture_decode_alike() {
        let dir = std::env::temp_dir().join(format!("limina-frame-tests-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        // 2x2: three of the presenter's clear colour, one black.
        let px = [26u8, 128, 230];
        let rgb: Vec<u8> = [px, px, px, [0, 0, 0]].concat();
        let rgba: Vec<u8> = [
            [26u8, 128, 230, 255],
            [26, 128, 230, 255],
            [26, 128, 230, 255],
            [0, 0, 0, 255],
        ]
        .concat();
        write_png(&dir.join("rgb.png"), png::ColorType::Rgb, 2, 2, &rgb);
        write_png(&dir.join("rgba.png"), png::ColorType::Rgba, 2, 2, &rgba);
        let a = CapturedFrame::from_png(&dir.join("rgb.png")).unwrap();
        let b = CapturedFrame::from_png(&dir.join("rgba.png")).unwrap();
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(a.rgba, b.rgba);
        assert_eq!((a.width, a.height), (2, 2));
        assert_eq!(a.richness(), (2, 0.75));
        assert!(a.dominant_within([20, 0, 224], [32, 255, 236], 0.75));
        assert!(
            !a.dominant_within([20, 0, 224], [32, 255, 236], 0.98),
            "share too low"
        );
        assert!(
            !a.dominant_within([0, 0, 0], [10, 255, 236], 0.5),
            "red out of range"
        );
    }
}

#[cfg(test)]
mod mac_tests {
    use super::*;

    /// A test's VMs get the same MACs every run, distinct from each other, locally administered.
    #[test]
    fn a_tests_vms_keep_their_macs_from_run_to_run() {
        let run = || {
            std::thread::Builder::new()
                .name("net::some_test".into())
                .spawn(|| (test_mac(), test_mac()))
                .unwrap()
                .join()
                .unwrap()
        };
        let (first, second) = run();
        assert_eq!(run(), (first.clone(), second.clone()));
        assert_ne!(first, second);
        let octet = u8::from_str_radix(&first[..2], 16).unwrap();
        assert_eq!(octet & 0x03, 0x02, "{first}");
    }
}
