// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! L2 managed-VM definition tests: the `.liminavm` lifecycle end-to-end through the
//! shipped `limina` binary's subcommands (create → start → ls → double-start
//! fail-fast → stop → rm), booting the real supervisor → worker → HVF chain.
//!
//! Unlike the other L2 tests this does NOT go through `Guest::boot` (that drives the
//! flat flags); the subject here is the definition layer itself, so every step spawns
//! `limina <verb>` exactly as a user would. The shared `.test` image is never
//! mutated: `create --disk` clones it into the bundle (APFS COW), and the guest
//! boots the clone.
//!
//! Gated behind LIMINA_HVF_TESTS; run via `scripts/test-boot.sh`.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use limina_test::{Boot, GuestConfig};

/// Force-stop the `limina start` supervisor (and let its own teardown net the worker) if
/// the test dies mid-way, so a failed assertion never leaks a running VM. The binaries are the
/// ones the run uses: `limina stop --force` first, and the worker binary for the last-resort
/// kill of this run's worker ([`limina_test::force_stop_child`]).
struct KillOnDrop(std::process::Child, PathBuf, PathBuf);

impl KillOnDrop {
    fn new(child: std::process::Child, cfg: &GuestConfig) -> KillOnDrop {
        KillOnDrop(child, cfg.limina_bin.clone(), cfg.vmm_bin.clone())
    }
}

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        limina_test::force_stop_child(&mut self.0, &self.1, &self.2, Duration::from_secs(15));
    }
}

fn limina_cmd(limina_bin: &Path, library: &Path) -> Command {
    let mut cmd = Command::new(limina_bin);
    cmd.env("LIMINA_VM_LIBRARY", library);
    cmd
}

fn run_ok(cmd: &mut Command, what: &str) -> String {
    let out = cmd
        .output()
        .unwrap_or_else(|e| panic!("spawning {what}: {e}"));
    assert!(
        out.status.success(),
        "{what} failed ({}):\nstdout: {}\nstderr: {}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn managed_vm_lifecycle_create_start_stop_rm() {
    if !limina_test::require_hvf_or_skip("managed_vm_lifecycle_create_start_stop_rm") {
        return;
    }

    // Reuse the harness's binary/firmware/image resolution (LIMINA_BIN,
    // LIMINA_FIRMWARE, LIMINA_TEST_DISK all honored).
    let cfg = GuestConfig::fedora_from_env().expect("resolving guest config");
    let Boot::Firmware { firmware, disk, .. } = &cfg.boot else {
        panic!("fedora_from_env must give a firmware boot");
    };

    let scratch = std::env::temp_dir().join(format!("limina-vmdef-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&scratch);
    std::fs::create_dir_all(&scratch).expect("creating the scratch library");

    // --- create: import the shared image as a managed VM (COW clone into the bundle).
    let mut create = limina_cmd(&cfg.limina_bin, &scratch);
    create.args(["create", "vmdef-test", "--disk"]).arg(disk);
    run_ok(&mut create, "limina create");
    let bundle = scratch.join("vmdef-test.liminavm");
    assert!(bundle.join("vm.toml").is_file(), "vm.toml written");
    assert!(
        bundle.join("disks/root.raw").is_file(),
        "disk cloned into the bundle"
    );

    // --- start: headless boot from the definition. The bundle's NAT default exercises
    // the gateway path; the console override gives us the boot oracle.
    let console = scratch.join("console.log");
    let mut start = limina_cmd(&cfg.limina_bin, &scratch);
    start
        .args([
            "start",
            "vmdef-test",
            "--no-window",
            "--shutdown-grace-secs",
            "3",
        ])
        .arg("--firmware")
        .arg(firmware)
        .arg("--vmm-bin")
        .arg(&cfg.vmm_bin)
        .arg("--console")
        .arg(&console)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let child = KillOnDrop::new(start.spawn().expect("spawning limina start"), &cfg);
    let supervisor_pid = child.0.id();

    // Boot oracle: GRUB's own `Booting \`Fedora …'` line on the captured serial console —
    // proves the definition resolved to a real bootable VM (firmware read the cloned
    // virtio-blk disk, found the ESP, ran the bootloader, which picked its entry). The menu
    // header is not a usable marker: the images boot with a zero GRUB timeout, and GRUB skips
    // drawing the menu when there is nothing to wait for.
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        let text = std::fs::read_to_string(&console).unwrap_or_default();
        if text.contains("Booting `Fedora") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "guest did not reach GRUB within 90s; console so far:\n{text}"
        );
        std::thread::sleep(Duration::from_millis(250));
    }

    // The run lock + pidfile are live and truthful.
    let pidfile = bundle.join("run/supervisor.pid");
    let recorded: u32 = std::fs::read_to_string(&pidfile)
        .expect("pidfile written")
        .trim()
        .parse()
        .expect("pidfile holds a pid");
    assert_eq!(recorded, supervisor_pid, "pidfile names the start process");

    // --- ls sees it running.
    let ls = run_ok(limina_cmd(&cfg.limina_bin, &scratch).arg("ls"), "limina ls");
    assert!(
        ls.contains("vmdef-test") && ls.contains("running"),
        "ls should show the VM running:\n{ls}"
    );

    // --- double start fails fast on the flock (well under the boot timescale).
    let t0 = Instant::now();
    let mut again = limina_cmd(&cfg.limina_bin, &scratch);
    again
        .args([
            "start",
            "vmdef-test",
            "--no-window",
            "--shutdown-grace-secs",
            "3",
        ])
        .arg("--firmware")
        .arg(firmware)
        .arg("--vmm-bin")
        .arg(&cfg.vmm_bin);
    let out = again.output().expect("spawning the second start");
    let elapsed = t0.elapsed();
    assert!(
        !out.status.success(),
        "a second start of a running VM must fail"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("already running"),
        "second start should say why:\n{stderr}"
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "flock fail-fast took {elapsed:?}"
    );

    // --- stop: the stop path via the pidfile, releasing the run lock and updating the
    // recorded state. `--force` because the guest sits in GRUB — no kernel, no agent,
    // nothing that could act on the power button — and an ordinary `limina stop` is a
    // *request*: it waits on a guest that ignores it rather than killing it (the ladder
    // itself is the subject of `l1_stop_never_kills`, not of this lifecycle test).
    run_ok(
        limina_cmd(&cfg.limina_bin, &scratch).args(["stop", "--force", "vmdef-test"]),
        "limina stop --force",
    );
    let mut child = child;
    let deadline = Instant::now() + Duration::from_secs(15);
    let status = loop {
        if let Some(s) = child.0.try_wait().expect("reaping limina start") {
            break s;
        }
        assert!(
            Instant::now() < deadline,
            "limina start did not exit after stop"
        );
        std::thread::sleep(Duration::from_millis(100));
    };
    eprintln!("limina start exited: {status}");

    let ls = run_ok(limina_cmd(&cfg.limina_bin, &scratch).arg("ls"), "limina ls");
    assert!(
        ls.contains("stopped"),
        "ls should show the VM stopped after stop:\n{ls}"
    );

    // --- rm deletes the bundle (with its cloned disk) but never the source image.
    run_ok(
        limina_cmd(&cfg.limina_bin, &scratch).args(["rm", "vmdef-test"]),
        "limina rm",
    );
    assert!(!bundle.exists(), "bundle deleted");
    assert!(disk.exists(), "the shared source image must survive rm");

    let _ = std::fs::remove_dir_all(&scratch);
}

/// `create --in-place` + `start <bundle-path>` (no library lookup): the definition
/// references the image where it is; nothing is copied into the bundle. Pure
/// host-side (no boot), so it runs even without HVF — but it still drives the real
/// binary, so keep it here with the lifecycle test rather than in unit tests.
#[test]
fn managed_vm_in_place_import_references_the_source() {
    let cfg = GuestConfig::fedora_from_env().expect("resolving guest config");
    let Boot::Firmware { disk, .. } = &cfg.boot else {
        panic!("fedora_from_env must give a firmware boot");
    };

    let scratch = std::env::temp_dir().join(format!("limina-vmdef-ip-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&scratch);
    std::fs::create_dir_all(&scratch).expect("creating the scratch library");

    let mut create = limina_cmd(&cfg.limina_bin, &scratch);
    create
        .args(["create", "inplace-test", "--in-place", "--disk"])
        .arg(disk);
    run_ok(&mut create, "limina create --in-place");

    let bundle = scratch.join("inplace-test.liminavm");
    let toml = std::fs::read_to_string(bundle.join("vm.toml")).expect("vm.toml");
    let canonical: PathBuf = disk.canonicalize().expect("canonicalizing the image");
    assert!(
        toml.contains(canonical.to_str().unwrap()),
        "vm.toml must reference the source image absolutely:\n{toml}"
    );
    assert!(
        !bundle.join("disks/root.raw").exists(),
        "--in-place must not copy the image"
    );

    run_ok(
        limina_cmd(&cfg.limina_bin, &scratch).args(["rm", "inplace-test"]),
        "limina rm",
    );
    assert!(disk.exists(), "the referenced image must survive rm");

    let _ = std::fs::remove_dir_all(&scratch);
}

/// Run a command in the guest over SSH (key auth, BatchMode so a missing key fails fast instead of
/// prompting). `None` if SSH isn't up or the command failed. The managed VM's `--ssh-port` gives a
/// deterministic host port (the worker forwards it to the guest's sshd).
fn ssh_exec(port: &str, cmd: &str) -> Option<String> {
    let out = Command::new("ssh")
        .args([
            "-p",
            port,
            "-o",
            "StrictHostKeyChecking=no",
            "-o",
            "UserKnownHostsFile=/dev/null",
            "-o",
            "ConnectTimeout=5",
            "-o",
            "BatchMode=yes",
            "-o",
            "LogLevel=ERROR",
            "claude@127.0.0.1",
            cmd,
        ])
        .stderr(Stdio::null())
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Poll until the guest answers SSH or the timeout expires.
/// The live USB probe (`guest/usbprobe.py`) — reports the device's `devnum` *and* issues a real
/// `GET_DESCRIPTOR` control transfer through usbfs, so it distinguishes "still listed" from
/// "still working". See its module docs.
const USBPROBE: &str = include_str!("../guest/usbprobe.py");
/// The impersonated Elan fingerprint reader (`crates/limina-vmm/src/moc_usb.rs`), attached to
/// every managed VM now that USB is on by default.
const MOC_VID_PID: &str = "04f3:0c7d";

fn stage_usbprobe(port: &str) {
    ssh_exec(
        port,
        &format!("cat > /tmp/usbprobe.py <<'USBPROBE_PY_EOF'\n{USBPROBE}\nUSBPROBE_PY_EOF"),
    )
    .expect("staging usbprobe.py in the guest");
}

/// Run the probe, returning its `USBPROBE:` line. Retries: the gadget needs a beat to enumerate
/// after boot, and after a restore the first control transfer can land while the guest still
/// thaws.
fn usbprobe(port: &str, what: &str) -> String {
    let mut last = String::new();
    for _ in 0..15 {
        if let Some(out) = ssh_exec(
            port,
            &format!("sudo python3 /tmp/usbprobe.py {MOC_VID_PID}"),
        ) {
            last = out
                .lines()
                .find(|l| l.starts_with("USBPROBE:"))
                .unwrap_or("")
                .trim()
                .to_string();
            if last.starts_with("USBPROBE: ok") {
                return last;
            }
        }
        std::thread::sleep(Duration::from_secs(2));
    }
    panic!("live USB probe never succeeded {what}: {last:?}");
}

fn wait_ssh(port: &str, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if ssh_exec(port, "true").is_some() {
            return true;
        }
        std::thread::sleep(Duration::from_secs(2));
    }
    false
}

/// M9.2 managed suspend/resume happy path — the flagship suspend feature end-to-end through the real
/// verbs: `create → start → suspend → start`. A full-distro disk VM (systemd + logind s2idle the
/// guest when the supervisor pulses the GPIO suspend button) is snapshotted and torn down by
/// `limina suspend` (a snapshot in run/, with its record beside it), and the next
/// `limina start` RESTORES it — the guest resumes the **same boot_id** (resumed, not rebooted) with
/// live networking, and the session is consumed. Needs the Fedora image + SSH; skips
/// (via `fedora_from_env`) if the image/firmware are absent.
#[test]
fn managed_vm_suspends_and_resumes() {
    if !limina_test::require_hvf_or_skip("managed_vm_suspends_and_resumes") {
        return;
    }

    let cfg = GuestConfig::fedora_from_env().expect("resolving guest config");
    let Boot::Firmware { firmware, disk, .. } = &cfg.boot else {
        panic!("fedora_from_env must give a firmware boot");
    };
    const PORT: &str = "2244";

    let scratch = std::env::temp_dir().join(format!("limina-vmdef-sr-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&scratch);
    std::fs::create_dir_all(&scratch).expect("creating the scratch library");

    // create: COW-clone the shared image into the bundle (never mutate the source). 4 GiB is
    // load-bearing, NOT arbitrary: the guest-RAM region is then exactly 0x1_0000_0000 bytes, which is
    // the value that overflowed the snapshot format's byte-section length when it was a u32 (truncated
    // to 0 → restore wrote back an empty region → guest resumed into blank RAM). This test is the
    // ≥4 GiB restore regression guard for libkrun patch 0067; a ≤2 GiB VM cannot reach the bug. The
    // managed VM is dynamic with a 1 GiB floor, so the resident cost stays modest.
    run_ok(
        limina_cmd(&cfg.limina_bin, &scratch)
            .args(["create", "susp-test", "--memory", "4G", "--disk"])
            .arg(disk),
        "limina create",
    );
    let bundle = scratch.join("susp-test.liminavm");

    // A fresh `limina start` command (headless; deterministic SSH port). Reused for the cold boot
    // and the restore boot — the disk/firmware/vmm all come from the definition + overrides.
    // Each start's stdout and stderr go to its own log: the supervisor prints a launch identity
    // block there at every worker spawn, which is how the test tells a resume from a cold boot.
    let start_cmd = |log: &Path| {
        let log = std::fs::File::create(log).expect("creating a start log");
        let mut c = limina_cmd(&cfg.limina_bin, &scratch);
        c.args([
            "start",
            "susp-test",
            "--no-window",
            "--shutdown-grace-secs",
            "5",
            "--ssh-port",
            PORT,
        ])
        .arg("--firmware")
        .arg(firmware)
        .arg("--vmm-bin")
        .arg(&cfg.vmm_bin)
        // USB is on by default now, so this managed VM carries the FIDO + fingerprint gadgets.
        // Test-approve makes the fingerprint reader attach on a host with no usable Touch ID
        // sensor too, so the USB survival assertions below are deterministic in CI.
        .env("LIMINA_FP_TEST_APPROVE", "1")
        .stdin(Stdio::null())
        .stdout(log.try_clone().expect("cloning the start log"))
        .stderr(log);
        c
    };
    let log1 = scratch.join("start1.log");
    let log2 = scratch.join("start2.log");
    let launches = |log: &Path| {
        limina_test::logged_identities(&std::fs::read_to_string(log).unwrap_or_default())
    };

    // --- cold boot ---
    let mut boot1 = KillOnDrop::new(
        start_cmd(&log1).spawn().expect("spawning limina start #1"),
        &cfg,
    );
    assert!(
        wait_ssh(PORT, Duration::from_secs(150)),
        "guest did not reach SSH on the cold boot"
    );
    let cold = launches(&log1);
    assert!(
        cold.len() == 1 && cold[0].get("resumed").map(String::as_str) == Some("no"),
        "the first start must be one cold-boot launch: {cold:?}"
    );
    let pre = ssh_exec(PORT, "cat /proc/sys/kernel/random/boot_id")
        .expect("reading the pre-suspend boot_id over SSH");
    assert!(!pre.is_empty(), "empty pre-suspend boot_id");
    // A guest with nothing of ours installed still gets the short sound steps, from the firmware
    // strings, and none of it is kept: the file is in /run and its disk has no trace.
    let sound = ssh_exec(
        PORT,
        "systemctl --user start pipewire.service; \
         pw-metadata -n settings 0 clock.max-quantum; \
         ls /run/systemd/user/pipewire.service.d; \
         sudo find /etc /usr/share/pipewire /home -path '*pipewire*limina*'",
    )
    .expect("asking the guest for its sound steps");
    assert!(
        sound.contains("value:'1024'") && sound.contains("90-limina.conf"),
        "the guest must hand sound over in steps of at most 1024 frames:\n{sound}"
    );
    assert!(
        !sound.contains("/etc/") && !sound.contains("/usr/") && !sound.contains("/home/"),
        "the setting must not reach the guest's disk:\n{sound}"
    );
    // Silence NTP for the wallclock guard below: the clock must come out right via the RTC
    // path alone (PL031 → rtc-efi → kernel sleeptime injection), not because chrony fixed it.
    let _ = ssh_exec(PORT, "sudo systemctl stop chronyd || true");

    // USB baseline. `limina suspend` tears the WORKER down and the restore builds a fresh one, so
    // the emulated xHCI controller is reborn — while the guest suspended through xHCI's own
    // USBCMD.CSS save-restore and light-resumes expecting its rings, slots and ports intact. If
    // the controller state is not carried in the snapshot, xhci_resume's very first step (a
    // handshake on USBSTS.CNR, which only HCRST clears and a light resume never issues) spins for
    // its full TEN-SECOND timeout and then declares the HCD dead — USB gone for the session, and
    // the guest can no longer quiesce for the NEXT suspend. See docs/design/usb-xhci-snapshot/.
    stage_usbprobe(PORT);
    let usb_before = usbprobe(PORT, "before the suspend");
    eprintln!("pre-suspend USB: {usb_before}");

    // --- suspend: `limina suspend` relays SIGTSTP → the supervisor runs the bracket (snapshot +
    // teardown), persists [suspended], and the start #1 supervisor exits 126. cmd_suspend blocks
    // until the VM stops, so a success here already means the teardown happened.
    run_ok(
        limina_cmd(&cfg.limina_bin, &scratch).args(["suspend", "susp-test"]),
        "limina suspend",
    );
    let st = boot1.0.wait().expect("reaping the suspended start #1");
    assert_eq!(
        st.code(),
        Some(126),
        "the suspended supervisor should exit 126 (snapshotted); got {st:?}"
    );
    let record = std::fs::read_to_string(bundle.join("run/resume.toml")).unwrap_or_default();
    assert!(
        record.contains("[[disks]]") && record.contains("machine = "),
        "run/resume.toml must say what the guest was started with, and its disks:\n{record}"
    );
    // What it resumes from is not in the file that says it is safe to delete.
    let _ = std::fs::remove_file(bundle.join("state.toml"));
    let snap = bundle.join("run/snapshot.bin");
    let snap_len = std::fs::metadata(&snap).map(|m| m.len()).unwrap_or(0);
    assert!(
        snap_len > 4096,
        "snapshot.bin missing or implausibly small ({snap_len} bytes)"
    );

    // A real wallclock gap while suspended, so the clock guard below has a signal: if the
    // resume path failed to advance CLOCK_REALTIME (broken RTC anchoring or sleeptime
    // injection), the guest would come back ~20s behind — far outside the 5s tolerance.
    std::thread::sleep(Duration::from_secs(15));

    // --- restore: the next start finds the pending snapshot and auto-resumes ---
    let mut boot2 = KillOnDrop::new(
        start_cmd(&log2)
            .spawn()
            .expect("spawning limina start #2 (restore)"),
        &cfg,
    );
    assert!(
        wait_ssh(PORT, Duration::from_secs(150)),
        "guest did not come back on SSH after the restore"
    );
    let resumed = launches(&log2);
    assert!(
        resumed.len() == 1 && resumed[0].get("resumed").map(String::as_str) == Some("yes"),
        "the second start must resume the pending snapshot: {resumed:?}"
    );
    let post = ssh_exec(PORT, "cat /proc/sys/kernel/random/boot_id")
        .expect("reading the post-restore boot_id over SSH");
    assert_eq!(
        pre, post,
        "boot_id changed → the VM REBOOTED instead of resuming from the snapshot"
    );
    // The USB devices came back on the FRESH worker's controller: the same device (a differing
    // devnum would mean it re-enumerated) and a live control transfer through the restored rings,
    // slots and event ring.
    let usb_after = usbprobe(PORT, "after the restore");
    eprintln!("post-restore USB: {usb_after}");
    assert_eq!(
        usb_after, usb_before,
        "the USB device did not survive the snapshot restore unchanged"
    );
    let xhci = ssh_exec(PORT, "sudo dmesg | grep -Ei 'xhci|usb' | tail -40").unwrap_or_default();
    for bad in ["HC died", "Controller not ready", "command ring"] {
        assert!(
            !xhci.contains(bad),
            "the guest's xHCI controller reported {bad:?} after the restore:\n{xhci}"
        );
    }
    // Wallclock guard (M9.4 "stock resume clock-step"): a STOCK
    // guest — no limina-agent, NTP stopped above — must resume with a correct CLOCK_REALTIME
    // purely via the kernel's s2idle thaw re-reading the RTC and injecting the slept duration.
    // The RTC is honest because libkrun 0088 anchors the PL031 to host CLOCK_REALTIME (served
    // to this guest through the firmware's rtc-efi runtime service); the restore rebuilds it at the
    // current host time. A regression here strands resumed guests behind by the suspend gap.
    let guest_now: f64 = ssh_exec(PORT, "date +%s.%N")
        .expect("reading the guest wallclock over SSH")
        .trim()
        .parse()
        .expect("parsing the guest wallclock");
    let host_now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("host wallclock")
        .as_secs_f64();
    let skew = guest_now - host_now;
    assert!(
        skew.abs() <= 5.0,
        "guest wallclock skewed {skew:+.1}s from the host after resume — the RTC \
         sleeptime-injection path is broken (PL031 anchoring / snapshot RTC rebuild)"
    );
    // SINGLE-USE (M9.4-1b): the snapshot must be renamed off its canonical path at consume time —
    // a snapshot restored twice against the advanced disk destroys the filesystem (stale btrfs
    // metadata), so after a restore NOTHING may find it at the canonical name.
    assert!(
        !snap.exists(),
        "snapshot.bin must be renamed away (single-use) once a restore consumed it"
    );

    // --- reboot after restore: --restore must be ONE-SHOT across worker relaunches ---
    // The disk-destruction bug (found in dogfooding): the reboot relaunch reused
    // the original worker argv INCLUDING --restore, so an in-guest reboot of a restored
    // session re-applied the stale pre-resume RAM over the now-advanced disk (btrfs
    // "parent transid verify failed" → emergency mode). A reboot must produce a genuine
    // fresh boot: NEW boot_id, healthy writable filesystem.
    let _ = ssh_exec(PORT, "sudo reboot"); // the connection drops mid-command; error is fine
    // The relaunch is the supervisor's second identity block, and it must be a cold boot:
    // `resumed=yes` there is exactly the decision that re-applied the stale snapshot.
    let deadline = Instant::now() + Duration::from_secs(180);
    let relaunch = loop {
        let ids = launches(&log2);
        if ids.len() >= 2 {
            break ids[1].clone();
        }
        assert!(
            Instant::now() < deadline,
            "the supervisor never relaunched the worker after the in-guest reboot: {ids:?}"
        );
        std::thread::sleep(Duration::from_millis(500));
    };
    assert_eq!(
        relaunch.get("resumed").map(String::as_str),
        Some("no"),
        "the reboot relaunch restored the snapshot again (the one-shot --restore bug): \
         {relaunch:?}"
    );
    assert_ne!(relaunch.get("launch_id"), resumed[0].get("launch_id"));
    assert!(
        wait_ssh(PORT, Duration::from_secs(180)),
        "guest did not come back on SSH after the in-guest reboot"
    );
    let post_reboot = ssh_exec(PORT, "cat /proc/sys/kernel/random/boot_id")
        .expect("reading the post-reboot boot_id over SSH");
    assert_ne!(
        pre, post_reboot,
        "boot_id UNCHANGED after an in-guest reboot → the relaunch re-applied the stale \
         snapshot (the disk-destroying --restore-survives-relaunch bug)"
    );
    let fs_ok = ssh_exec(PORT, "touch /var/tmp/reboot-ok && sync && echo fs-ok");
    assert_eq!(
        fs_ok.as_deref().map(str::trim),
        Some("fs-ok"),
        "filesystem unhealthy after the reboot (read-only remount = stale-snapshot damage)"
    );

    // --- teardown: stop the restored VM, then rm the bundle ---
    run_ok(
        limina_cmd(&cfg.limina_bin, &scratch).args(["stop", "susp-test"]),
        "limina stop",
    );
    let _ = boot2.0.wait();
    // The worker exit also reaps the consumed copy (the ~half-GB cleanup).
    assert!(
        !bundle.join("run/snapshot.bin.consumed").exists(),
        "the consumed snapshot copy must be deleted once the worker exits"
    );
    run_ok(
        limina_cmd(&cfg.limina_bin, &scratch).args(["rm", "susp-test"]),
        "limina rm",
    );
    assert!(disk.exists(), "the shared source image must survive");
    let _ = std::fs::remove_dir_all(&scratch);
}

/// `limina suspend` on a **windowed** managed VM — the shape the app and dogfood actually run,
/// which the headless test above never exercises. A windowed supervisor handles the suspend
/// itself (the window decides what a finished suspend means), so the run lock is not what tells
/// the CLI the suspend landed: the snapshot and the record beside it are. The CLI must say
/// "suspended" as soon as those exist, not wait out its budget and blame the guest.
#[test]
fn managed_windowed_vm_cli_suspend_reports_success() {
    if !limina_test::require_hvf_or_skip("managed_windowed_vm_cli_suspend_reports_success") {
        return;
    }

    let cfg = GuestConfig::fedora_from_env().expect("resolving guest config");
    let Boot::Firmware { firmware, disk, .. } = &cfg.boot else {
        panic!("fedora_from_env must give a firmware boot");
    };
    const PORT: &str = "2246";

    let scratch = std::env::temp_dir().join(format!("limina-vmdef-win-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&scratch);
    std::fs::create_dir_all(&scratch).expect("creating the scratch library");
    run_ok(
        limina_cmd(&cfg.limina_bin, &scratch)
            .args(["create", "susp-win", "--disk"])
            .arg(disk),
        "limina create",
    );
    let bundle = scratch.join("susp-win.liminavm");

    // Windowed start: the definition's default is a window. The worker needs a host Vulkan ICD
    // for its coexist GPU, exactly as `Guest::boot` arranges for a windowed display.
    let sup_log = scratch.join("start.log");
    let log_file = std::fs::File::create(&sup_log).expect("creating the start log");
    let mut start = limina_cmd(&cfg.limina_bin, &scratch);
    start
        .args([
            "start",
            "susp-win",
            "--window",
            "--shutdown-grace-secs",
            "5",
            "--ssh-port",
            PORT,
        ])
        .arg("--firmware")
        .arg(firmware)
        .arg("--vmm-bin")
        .arg(&cfg.vmm_bin)
        .env("RUST_LOG", "warn,limina=info")
        .stdin(Stdio::null())
        .stdout(log_file.try_clone().expect("cloning the log fd"))
        .stderr(log_file);
    match limina_test::kosmickrisp_icd() {
        Some(icd) => {
            start.env("VK_ICD_FILENAMES", icd);
        }
        None => {
            eprintln!(
                "SKIPPED managed_windowed_vm_cli_suspend_reports_success: no KosmicKrisp ICD"
            );
            return;
        }
    }
    let mut boot = KillOnDrop::new(start.spawn().expect("spawning limina start"), &cfg);
    let log = || std::fs::read_to_string(&sup_log).unwrap_or_default();
    assert!(
        wait_ssh(PORT, Duration::from_secs(150)),
        "guest did not reach SSH on the windowed boot\n{}",
        log()
    );
    // A seated session needs a moment before the suspend key means anything.
    std::thread::sleep(Duration::from_secs(20));

    let t0 = Instant::now();
    let out = limina_cmd(&cfg.limina_bin, &scratch)
        .args(["suspend", "susp-win"])
        .output()
        .expect("running limina suspend");
    let took = t0.elapsed();
    let record = std::fs::read_to_string(bundle.join("run/resume.toml")).unwrap_or_default();
    assert!(
        out.status.success(),
        "`limina suspend` failed after {took:?} ({}):\nstdout: {}\nstderr: {}\nresume.toml:\n{record}\n\
         supervisor log:\n{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
        log()
    );
    assert!(
        record.contains("[[disks]]") && bundle.join("run/snapshot.bin").exists(),
        "a successful `limina suspend` must leave the record and the snapshot:\n{record}"
    );
    eprintln!("limina suspend reported success after {took:?}");
    // Done means done: the supervisor has gone too. It writes the record while it is still
    // winding down, and a caller acting on the success (the control center's card, a start
    // taking the run lock) must not meet a VM that still reads as running.
    let ls = run_ok(limina_cmd(&cfg.limina_bin, &scratch).arg("ls"), "limina ls");
    assert!(
        !ls.contains("running"),
        "`limina suspend` returned while the VM still reads as running:\n{ls}"
    );

    // Whatever the supervisor does next, one SIGTERM must end it.
    unsafe { libc::kill(boot.0.id() as i32, libc::SIGTERM) };
    let deadline = Instant::now() + Duration::from_secs(20);
    let ended = loop {
        if let Some(s) = boot.0.try_wait().expect("polling limina start") {
            break Some(s);
        }
        if Instant::now() >= deadline {
            break None;
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    assert!(
        ended.is_some(),
        "the supervisor ignored SIGTERM after the suspend\n{}",
        log()
    );
    drop(boot);
    let _ = std::fs::remove_dir_all(&scratch);
}

/// The in-guest evdev reader `l2_input_inject` uses (see its module docs for the traps).
const INJECT_READER: &str = include_str!("../guest/injectreader.py");

/// Run `limina <args>` against the scratch library; whether it succeeded, and what it printed.
fn limina_out(
    limina_bin: &Path,
    library: &Path,
    args: &[&str],
    stdin: Option<&str>,
) -> (bool, String) {
    use std::io::Write;
    let mut child = limina_cmd(limina_bin, library)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawning limina");
    let mut pipe = child.stdin.take().unwrap();
    if let Some(text) = stdin {
        pipe.write_all(text.as_bytes()).unwrap();
    }
    drop(pipe);
    let out = child.wait_with_output().expect("limina did not run");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (out.status.success(), text)
}

/// A **headless managed VM** asked for input devices in its definition (`[hardware] input =
/// true`) gets the virtio keyboard, tablet and mouse, and `limina input` reaches them — the shape
/// a guest-compositor harness runs unattended. Without the field a headless managed VM has none
/// (`limina input` answers that there is nothing to inject into), so the devices appearing at all
/// is the field taking effect. Injection stays behind the `input-inject` lever: a verb is refused
/// first, then the lever is turned on at runtime, as a harness would.
///
/// Oracle: the guest's own evdev nodes, grabbed and read raw, must carry exactly the injected
/// events (`guest/injectreader.py`).
#[test]
fn managed_headless_vm_with_input_takes_injection() {
    let name = "managed_headless_vm_with_input_takes_injection";
    if !limina_test::require_hvf_or_skip(name) {
        return;
    }
    assert!(
        std::env::var_os("LIMINA_INPUT_INJECT").is_none(),
        "{name}: unset LIMINA_INPUT_INJECT; this test owns the lever's starting value"
    );
    let cfg = GuestConfig::fedora_from_env().expect("resolving guest config");
    let Boot::Firmware { firmware, disk, .. } = &cfg.boot else {
        panic!("fedora_from_env must give a firmware boot");
    };
    const PORT: &str = "2248";

    let scratch = std::env::temp_dir().join(format!("limina-vmdef-in-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&scratch);
    std::fs::create_dir_all(&scratch).expect("creating the scratch library");
    run_ok(
        limina_cmd(&cfg.limina_bin, &scratch)
            .args(["create", "input-test", "--no-window", "--disk"])
            .arg(disk),
        "limina create",
    );
    let bundle = scratch.join("input-test.liminavm");

    // The definition is the subject: set the field the way a user would, by editing vm.toml.
    let toml_path = bundle.join("vm.toml");
    let text = std::fs::read_to_string(&toml_path).expect("reading vm.toml");
    assert!(
        text.contains("[hardware]\n"),
        "vm.toml has no [hardware] table:\n{text}"
    );
    // `create` writes the default out (`input = false`); a definition from before the field has
    // no line at all.
    let edited = if text.contains("\ninput = false\n") {
        text.replacen("\ninput = false\n", "\ninput = true\n", 1)
    } else {
        text.replacen("[hardware]\n", "[hardware]\ninput = true\n", 1)
    };
    std::fs::write(&toml_path, edited).expect("writing vm.toml");

    let sup_log = scratch.join("start.log");
    let log_file = std::fs::File::create(&sup_log).expect("creating the start log");
    let mut start = limina_cmd(&cfg.limina_bin, &scratch);
    start
        .args([
            "start",
            "input-test",
            "--shutdown-grace-secs",
            "5",
            "--ssh-port",
            PORT,
        ])
        .arg("--firmware")
        .arg(firmware)
        .arg("--vmm-bin")
        .arg(&cfg.vmm_bin)
        .env(
            "RUST_LOG",
            "warn,limina=info,krun::vmm=info,krun_devices=info",
        )
        .stdin(Stdio::null())
        .stdout(log_file.try_clone().expect("cloning the log fd"))
        .stderr(log_file);
    let mut boot = KillOnDrop::new(start.spawn().expect("spawning limina start"), &cfg);
    // `limina input` and `limina debug` name the VM as a harness would: by its definition.
    let pid = "input-test";
    let log = || std::fs::read_to_string(&sup_log).unwrap_or_default();
    assert!(
        wait_ssh(PORT, Duration::from_secs(180)),
        "{name}: guest did not reach SSH\n{}",
        log()
    );

    // The devices exist, and the driver bound them (the key router needs that before the first
    // key, or keys go to the USB HID gadget instead).
    let deadline = Instant::now() + Duration::from_secs(120);
    while ssh_exec(
        PORT,
        "grep -q 'limina Virtual Keyboard' /proc/bus/input/devices && \
         grep -q 'limina Virtual Pointer' /proc/bus/input/devices && \
         grep -q 'limina Virtual Mouse' /proc/bus/input/devices",
    )
    .is_none()
    {
        assert!(
            Instant::now() < deadline,
            "{name}: the virtio input devices never appeared in a headless managed VM with \
             [hardware] input = true:\n{}\nsupervisor log:\n{}",
            ssh_exec(PORT, "cat /proc/bus/input/devices").unwrap_or_default(),
            log()
        );
        std::thread::sleep(Duration::from_secs(2));
    }

    ssh_exec(
        PORT,
        &format!(
            "rm -f /tmp/limina-inject-ready; cat > /tmp/inject-reader.py <<'INJECT_READER_EOF'\n\
             {INJECT_READER}\nINJECT_READER_EOF"
        ),
    )
    .expect("staging the reader in the guest");
    let reader = Command::new("ssh")
        .args([
            "-p",
            PORT,
            "-o",
            "StrictHostKeyChecking=no",
            "-o",
            "UserKnownHostsFile=/dev/null",
            "-o",
            "ConnectTimeout=5",
            "-o",
            "BatchMode=yes",
            "-o",
            "LogLevel=ERROR",
            "claude@127.0.0.1",
            "sudo -n python3 /tmp/inject-reader.py 60",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawning the guest reader");
    let deadline = Instant::now() + Duration::from_secs(30);
    while ssh_exec(PORT, "test -e /tmp/limina-inject-ready").is_none() {
        assert!(
            Instant::now() < deadline,
            "{name}: the reader never opened the nodes"
        );
        std::thread::sleep(Duration::from_millis(500));
    }

    // Lever off: refused, and nothing reaches the guest (the exact comparison below proves it).
    let (ok, said) = limina_out(
        &cfg.limina_bin,
        &scratch,
        &["input", pid, "key", "tap", "KEY_F15"],
        None,
    );
    eprintln!("{name}: with the lever off, limina input said: {said}");
    assert!(
        !ok && said.contains("input injection is off"),
        "{name}: injection was not refused with the lever off: {said}"
    );
    let (ok, said) = limina_out(
        &cfg.limina_bin,
        &scratch,
        &["debug", pid, "lever", "input-inject", "on"],
        None,
    );
    assert!(ok, "{name}: turning the lever on failed: {said}");

    let script = "key tap KEY_F13\nabs 16384 8192\nrel 7 -3\nsleep 50\nkey tap KEY_F14\n";
    let (ok, said) = limina_out(
        &cfg.limina_bin,
        &scratch,
        &["input", pid, "-"],
        Some(script),
    );
    eprintln!("{name}: limina input said: {said}");
    assert!(ok, "{name}: `limina input` failed: {said}");

    let out = reader.wait_with_output().expect("the guest reader failed");
    let output = String::from_utf8_lossy(&out.stdout).into_owned();
    eprintln!(
        "{name}: the guest read:\n{output}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        output.contains("END"),
        "{name}: the end marker never reached the virtio keyboard:\n{output}"
    );
    let events = |dev: &str| -> Vec<(u16, u16, i32)> {
        output
            .lines()
            .filter_map(|l| {
                let mut w = l.split_whitespace();
                (w.next()? == dev).then_some(())?;
                Some((
                    w.next()?.parse().ok()?,
                    w.next()?.parse().ok()?,
                    w.next()?.parse().ok()?,
                ))
            })
            .collect()
    };
    const SYN: (u16, u16, i32) = (0, 0, 0);
    let tap = |k: u16| vec![(1, k, 1), SYN, (1, k, 0), SYN];
    let mut kbd = tap(183); // KEY_F13; KEY_F15 was refused and must be absent
    kbd.extend(tap(184)); // KEY_F14, the end marker
    assert_eq!(events("kbd"), kbd, "{name}: the keyboard node");
    assert_eq!(
        events("ptr"),
        vec![(3, 0, 16384), (3, 1, 8192), SYN],
        "{name}: the tablet node"
    );
    assert_eq!(
        events("rel"),
        vec![(2, 0, 7), (2, 1, -3), SYN],
        "{name}: the mouse node"
    );

    run_ok(
        limina_cmd(&cfg.limina_bin, &scratch).args(["stop", "input-test"]),
        "limina stop",
    );
    let _ = boot.0.wait();
    run_ok(
        limina_cmd(&cfg.limina_bin, &scratch).args(["rm", "input-test"]),
        "limina rm",
    );
    assert!(disk.exists(), "the shared source image must survive");
    let _ = std::fs::remove_dir_all(&scratch);
}
