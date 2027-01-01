// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! L2: a managed VM suspended while it encodes video goes on when it is resumed, and what becomes
//! of its frames is what the Mac it wakes up on can do: they are encoded where there is an encoder,
//! and each fails, by its feedback, where the setting was turned off meanwhile or the encoder went.
//! No encoder of the Mac's is used: the fake one is, or none.
//!
//! The guest was told of an encoder when it booted and is not told again, so it goes on encoding
//! with the codec it has, and later makes another, as a program that starts a second video does. A
//! host that no longer answers for either costs the program its GL context: its commands then go
//! nowhere, and the feedback stays as the program left it (`status=0`).
//!
//! Vehicle: the Fedora image through `limina create/start/suspend`, since what a session was told is
//! in a managed VM's resume record, and with a window, since a managed VM without one has no GPU.
//! In the guest, limina-init from the L1 test guest runs as an ordinary program
//! (`--video-encode-loop`), so that the image's Mesa need not have the encoder.
//!
//! SKIPs without the KosmicKrisp ICD or the zink-on-KK prefix. Gated behind LIMINA_HVF_TESTS.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use limina_test::{Boot, GuestConfig};

const VM: &str = "encodes";
const LOG: &str = "/tmp/venc.log";
const PROGRAM: &str = "/tmp/venc";
/// The file that has the program start another codec.
const AGAIN: &str = "/tmp/venc-again";

/// What is different when the VM is resumed.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Resumed {
    WithItsEncoder,
    TurnedOff,
    WithNoEncoder,
}

struct KillOnDrop(std::process::Child, PathBuf, PathBuf);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        limina_test::force_stop_child(&mut self.0, &self.1, &self.2, Duration::from_secs(15));
    }
}

/// One line the program says of a frame.
#[derive(Clone, PartialEq, Eq, Debug)]
struct Frame {
    n: u64,
    codec: u32,
    waited: bool,
    status: u32,
    size: u32,
    ms: u64,
}

/// The frames `log` tells of. A line that is still being written is not there yet.
fn frames(log: &str) -> Vec<Frame> {
    let one = |line: &str| {
        let rest = line.strip_prefix("venc: frame ")?;
        let field = |name: &str| {
            let mut words = rest.split_whitespace();
            words.find_map(|w| w.strip_prefix(name)?.strip_prefix('='))
        };
        Some(Frame {
            n: rest.split_whitespace().next()?.parse().ok()?,
            codec: field("codec")?.parse().ok()?,
            waited: field("waited")? == "true",
            status: field("status")?.parse().ok()?,
            size: field("size")?.parse().ok()?,
            ms: field("ms")?.parse().ok()?,
        })
    };
    log.split_inclusive('\n')
        .filter(|l| l.ends_with('\n'))
        .filter_map(one)
        .collect()
}

#[test]
fn a_frame_is_read_from_a_whole_line_only() {
    let line = "venc: frame 7 codec=2 ran=true waited=true status=3 size=0 ms=4 coded=<>\n";
    let frame = Frame {
        n: 7,
        codec: 2,
        waited: true,
        status: 3,
        size: 0,
        ms: 4,
    };
    let log = format!("venc: codec 2 made=true\n{line}{}", line.trim_end());
    assert_eq!(frames(&log), [frame]);
}

struct Vm {
    cfg: GuestConfig,
    library: PathBuf,
    port: String,
}

impl Vm {
    fn limina(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(&self.cfg.limina_bin);
        cmd.env("LIMINA_VM_LIBRARY", &self.library).args(args);
        cmd
    }

    fn ok(&self, args: &[&str]) {
        let out = self.limina(args).output().expect("spawning limina");
        assert!(out.status.success(), "limina {args:?}: {out:?}");
    }

    fn bundle(&self) -> PathBuf {
        self.library.join(format!("{VM}.liminavm"))
    }

    /// Turn encoding on or off, as a user would: by editing vm.toml.
    fn set_encoding(&self, on: bool) {
        let path = self.bundle().join("vm.toml");
        let text = std::fs::read_to_string(&path).expect("reading vm.toml");
        let kept: String = text
            .split_inclusive('\n')
            .filter(|l| !l.starts_with("video_encode"))
            .collect();
        assert!(kept.contains("[display]\n"), "no [display]:\n{kept}");
        let line = format!("[display]\nvideo_encode = {on}\n");
        std::fs::write(&path, kept.replacen("[display]\n", &line, 1)).expect("writing vm.toml");
    }

    /// `limina start`, with the fake encoder for the Mac's or with nothing there.
    fn start(&self, log: &Path, fake: bool) -> KillOnDrop {
        let Boot::Firmware { firmware, .. } = &self.cfg.boot else {
            unreachable!("checked when it was made");
        };
        let file = std::fs::File::create(log).expect("creating a start log");
        let mut cmd = self.limina(&["start", VM, "--window", "--shutdown-grace-secs", "5"]);
        cmd.args(["--ssh-port", &self.port])
            .arg("--firmware")
            .arg(firmware)
            .arg("--vmm-bin")
            .arg(&self.cfg.vmm_bin)
            .env("RUST_LOG", "warn,limina=info,limina_vmm=info")
            .env(
                "VK_ICD_FILENAMES",
                limina_test::kosmickrisp_icd().expect("checked before"),
            )
            .envs(self.cfg.envs.iter().cloned())
            // Never unset: that would be the Mac's own encoder.
            .env(
                "LIMINA_VIDEO_ENCODE_FAKE",
                if fake { "succeed" } else { "none" },
            )
            .stdin(Stdio::null())
            .stdout(file.try_clone().expect("cloning the log"))
            .stderr(file);
        KillOnDrop(
            cmd.spawn().expect("spawning limina start"),
            self.cfg.limina_bin.clone(),
            self.cfg.vmm_bin.clone(),
        )
    }

    fn ssh_command(&self, cmd: &str) -> Command {
        let mut ssh = Command::new("ssh");
        ssh.args(["-p", &self.port]);
        for option in [
            "StrictHostKeyChecking=no",
            "UserKnownHostsFile=/dev/null",
            "ConnectTimeout=5",
            "BatchMode=yes",
            "LogLevel=ERROR",
        ] {
            ssh.args(["-o", option]);
        }
        ssh.arg("claude@127.0.0.1").arg(cmd).stderr(Stdio::null());
        ssh
    }

    fn ssh(&self, cmd: &str) -> Option<String> {
        let out = self.ssh_command(cmd).output().ok()?;
        let said = String::from_utf8_lossy(&out.stdout).trim_end().to_string();
        out.status.success().then_some(said)
    }

    /// Put the program in the guest and leave it running, outliving the ssh session.
    fn run_the_program(&self) {
        let program = limina_test::repo_root().join("target/test-guest/rootfs/init");
        let file = std::fs::File::open(&program)
            .unwrap_or_else(|e| panic!("{program:?} (scripts/build-test-guest.sh): {e}"));
        let sent = self
            .ssh_command(&format!("cat > {PROGRAM} && chmod +x {PROGRAM}"))
            .stdin(file)
            .status();
        assert!(sent.expect("spawning ssh").success(), "sending the program");
        self.ssh(&format!(
            "systemd-run --user --unit venc --collect -p StandardOutput=file:{LOG} \
             -p StandardError=file:{LOG} {PROGRAM} --video-encode-loop {AGAIN}"
        ))
        .expect("starting the program");
    }

    fn frames(&self) -> Vec<Frame> {
        frames(
            &self
                .ssh(&format!("cat {LOG}; echo"))
                .expect("reading its log"),
        )
    }

    /// The program's frames with `codec` past frame `after`, once there are `count`.
    fn wait_for_frames(&self, codec: u32, after: u64, count: usize) -> Vec<Frame> {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let mut all = self.frames();
            all.retain(|f| f.codec == codec && f.n > after);
            if all.len() >= count {
                return all;
            }
            assert!(
                Instant::now() < deadline,
                "{} of {count} frames of codec {codec} past {after}:\n{}",
                all.len(),
                self.ssh(&format!("tail -n 20 {LOG}")).unwrap_or_default()
            );
            std::thread::sleep(Duration::from_millis(500));
        }
    }
}

fn wait_until(within: Duration, mut done: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + within;
    while !done() {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_secs(1));
    }
    true
}

fn a_vm_suspended_as_it_encodes(name: &str, port: u16, resumed: Resumed) {
    if !limina_test::require_hvf_or_skip(name) {
        return;
    }
    if limina_test::kosmickrisp_icd().is_none() || limina_test::zink_kk_mesa_prefix().is_none() {
        eprintln!("SKIPPED {name}: no KosmicKrisp ICD or zink-on-KK Mesa prefix");
        return;
    }
    let cfg = GuestConfig::fedora_from_env()
        .expect("resolving guest config")
        .with_virgl_host_gl();
    let Boot::Firmware { disk, .. } = &cfg.boot else {
        panic!("fedora_from_env must give a firmware boot");
    };
    let disk = disk.to_str().expect("a UTF-8 path").to_string();
    let library = std::env::temp_dir().join(format!("limina-venc-{port}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&library);
    std::fs::create_dir_all(&library).expect("creating the library");
    let vm = Vm {
        cfg,
        library,
        port: port.to_string(),
    };
    vm.ok(&["create", VM, "--disk", &disk]);
    vm.set_encoding(true);

    let log = vm.library.join("start1.log");
    let mut first = vm.start(&log, true);
    let text = |log: &Path| std::fs::read_to_string(log).unwrap_or_default();
    let up = wait_until(Duration::from_secs(180), || vm.ssh("true").is_some());
    assert!(up, "the guest never reached ssh:\n{}", text(&log));
    vm.run_the_program();
    let said = vm.wait_for_frames(1, 0, 20);
    let encoded = said.iter().filter(|f| f.status == 2).count();
    assert!(encoded > 10, "the premise: it encodes: {said:?}");
    let boot_id = vm
        .ssh("cat /proc/sys/kernel/random/boot_id")
        .expect("boot_id");
    // A seated session needs a moment before the suspend key means anything.
    std::thread::sleep(Duration::from_secs(20));

    let before = vm.frames().last().expect("it encodes still").clone();
    assert_eq!(before.status, 2, "{before:?}");
    let out = vm
        .limina(&["suspend", VM])
        .output()
        .expect("spawning limina suspend");
    assert!(out.status.success(), "{out:?}\n{}", text(&log));
    let _ = first.0.wait();
    drop(first);
    let record = text(&vm.bundle().join("run/resume.toml"));
    assert!(record.contains("video_encode = true"), "{record}");

    if resumed == Resumed::TurnedOff {
        vm.set_encoding(false);
    }
    let log = vm.library.join("start2.log");
    let mut second = vm.start(&log, resumed != Resumed::WithNoEncoder);
    let up = wait_until(Duration::from_secs(120), || vm.ssh("true").is_some());
    assert!(up, "the guest did not come back:\n{}", text(&log));
    assert_eq!(
        vm.ssh("cat /proc/sys/kernel/random/boot_id").as_ref(),
        Some(&boot_id),
        "it was resumed, not booted"
    );

    // With the codec it had, and then with one made after the resume.
    let last = vm.frames().last().expect("its log is there").n;
    assert!(last > before.n, "the program went on");
    let mut after = vm.wait_for_frames(1, last, 20);
    vm.ssh(&format!("touch {AGAIN}")).expect("asking for more");
    after.extend(vm.wait_for_frames(2, last, 20));
    let host = text(&log);
    let about: Vec<&str> = host.lines().filter(|l| l.contains("ideo enco")).collect();
    let about = about.join("\n");
    eprintln!(
        "{resumed:?}: {} frames after the resume, the slowest {} ms\n{about}",
        after.len(),
        after.iter().map(|f| f.ms).max().unwrap_or(0)
    );
    for frame in &after {
        assert!(
            frame.waited && frame.ms < 3000,
            "a fence held: {frame:?}\n{about}"
        );
        match resumed {
            Resumed::WithItsEncoder => {
                assert!(frame.status == 2 && frame.size > 0, "{frame:?}\n{about}")
            }
            _ => assert!(
                (frame.status, frame.size) == (3, 0),
                "not a failure told: {frame:?}\n{about}"
            ),
        }
    }
    let reason = match resumed {
        Resumed::WithItsEncoder => "video encoder: process ",
        Resumed::TurnedOff => "video encoding is off: the guest was told of an encoder before",
        Resumed::WithNoEncoder => "the encoder its guest was told of is gone",
    };
    assert!(about.contains(reason), "{about}");

    // The guest and the one worker that took it up are there, and nothing was lost between them.
    let launches = limina_test::logged_identities(&host);
    assert_eq!(
        launches.len(),
        1,
        "another worker was started: {launches:?}"
    );
    assert_eq!(launches[0].get("resumed").map(String::as_str), Some("yes"));
    assert_eq!(
        vm.ssh("systemctl --user is-active venc").as_deref(),
        Some("active")
    );
    let errors = vm
        .ssh("sudo journalctl -kb --no-pager | grep -E 'virtio_gpu.*(ERROR|timed out)' || true")
        .expect("reading the kernel's log");
    assert_eq!(errors, "", "the guest's kernel saw the GPU fail");

    // Asked in the guest: a seated GNOME answers the power button with a question. A service that
    // will not stop holds a resumed guest up for systemd's 45 s. Fedora's package daemon may take five
    // minutes, until the metadata fetch it is in has ended (docs/hardening-backlog.md): it is killed.
    let _ = vm.ssh("sudo systemctl kill -s KILL dnf5daemon-server; sudo systemctl poweroff");
    let ended = wait_until(
        Duration::from_secs(120),
        || matches!(second.0.try_wait(), Ok(Some(status)) if status.success()),
    );
    assert!(ended, "the VM did not power off:\n{}", text(&log));
    drop(second);
    let _ = std::fs::remove_dir_all(&vm.library);
}

#[test]
fn a_vm_suspended_as_it_encodes_goes_on_with_its_encoder() {
    a_vm_suspended_as_it_encodes(
        "a_vm_suspended_as_it_encodes_goes_on_with_its_encoder",
        2252,
        Resumed::WithItsEncoder,
    );
}

#[test]
fn a_vm_suspended_as_it_encodes_is_failed_once_encoding_is_off() {
    a_vm_suspended_as_it_encodes(
        "a_vm_suspended_as_it_encodes_is_failed_once_encoding_is_off",
        2253,
        Resumed::TurnedOff,
    );
}

#[test]
fn a_vm_suspended_as_it_encodes_is_failed_once_its_encoder_is_gone() {
    a_vm_suspended_as_it_encodes(
        "a_vm_suspended_as_it_encodes_is_failed_once_its_encoder_is_gone",
        2254,
        Resumed::WithNoEncoder,
    );
}
