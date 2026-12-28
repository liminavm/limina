// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! A suspend ends the NAT a guest's connections went through, and after the resume the worker says
//! so to the guest (`docs/design/multi-vm-networking.md` §3.6): a program waiting on one is told
//! within seconds, not after its own timeout. A connection to the Mac itself went through no NAT;
//! on vmnet it is still there, and must stay.
//!
//! The Mac's name server on vmnet ignores what it is asked in the first seconds after the guest is
//! back, so the worker repeats a lookup for it: one asked once, right at the wake, is answered.
//!
//! The guest holds an idle connection to an SSH server on the Internet, which waits two minutes for
//! a client that says nothing, and one to a listener in this process.
//!
//! Gated behind LIMINA_HVF_TESTS; run via `scripts/test-boot.sh`.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::time::Duration;

use limina_test::{Boot, Guest, GuestConfig, test_mac};

/// Opens the connections, waits for the wake (the wall clock runs ahead of the monotonic one across
/// a suspend), then says what became of them.
const PROBE: &str = r#"
import select, socket, subprocess, sys, threading, time
far = socket.create_connection(("github.com", 22), 20)
far.recv(200)
near = None
def lookup(server):
    query = bytes.fromhex("4c4d01000001000000000000") + b"\7example\3com\0\0\1\0\1"
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    s.settimeout(10)
    while True:
        try:
            s.sendto(query, (server, 53))
            break
        except OSError:
            time.sleep(0.02)
    asked = time.monotonic()
    try:
        ok = s.recv(2048)[:2] == query[:2]
        said = "answered" if ok else "garbled"
    except OSError:
        said = "silent"
    print("lookup: %s, asked %.2f s after the wake, waited %.2f s"
          % (said, asked - woke, time.monotonic() - asked), flush=True)
if len(sys.argv) > 1:
    via = subprocess.check_output(["ip", "route", "show", "default"], text=True).split()[2]
    near = socket.create_connection((via, int(sys.argv[1])), 20)
print("connected", flush=True)
ahead = time.time() - time.monotonic()
while time.time() - time.monotonic() - ahead < 1:
    if select.select([far], [], [], 0.1)[0]:
        sys.exit("the far end closed before the suspend")
woke = time.monotonic()
asking = threading.Thread(target=lookup, args=(via,)) if near else None
if asking:
    asking.start()
if not select.select([far], [], [], 25)[0]:
    print("far: silent")
else:
    try:
        print("far: closed" if not far.recv(1) else "far: data")
    except ConnectionResetError:
        print("far: reset")
print("after", round(time.monotonic() - woke, 1))
if near:
    asking.join()
    # Past the last question the worker asks.
    time.sleep(10)
    near.settimeout(10)
    try:
        near.sendall(b"still here?")
        print("near:", near.recv(100).decode())
    except OSError as e:
        print("near:", e)
print("done", flush=True)
"#;

/// Answers every connection with what it is sent; the port.
fn echo() -> u16 {
    let listener = TcpListener::bind(("0.0.0.0", 0)).expect("a listener for the guest");
    let port = listener.local_addr().expect("its address").port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            std::thread::spawn(move || {
                let mut buf = [0u8; 256];
                while let Ok(n) = stream.read(&mut buf) {
                    if n == 0 || stream.write_all(&buf[..n]).is_err() {
                        break;
                    }
                }
            });
        }
    });
    port
}

#[test]
fn a_resumed_guest_on_vmnet_hears_which_connections_are_gone() {
    resume(
        "a_resumed_guest_on_vmnet_hears_which_connections_are_gone",
        GuestConfig::with_net,
        true,
    );
}

#[test]
fn a_resumed_guest_on_netd_hears_which_connections_are_gone() {
    resume(
        "a_resumed_guest_on_netd_hears_which_connections_are_gone",
        GuestConfig::with_net_netd,
        false,
    );
}

/// Suspends and restores a guest on `nic`; with `near`, one that also holds a connection to the Mac.
fn resume(name: &str, nic: fn(GuestConfig) -> GuestConfig, near: bool) {
    if !limina_test::require_hvf_or_skip(name) {
        return;
    }
    let base = GuestConfig::baseline_fedora_from_env().expect("resolving guest config");
    let base = nic(base)
        .with_net_mac(&test_mac())
        .with_supervisor_log()
        .with_env("RUST_LOG", "warn,limina_vmm=info,limina_netd=info");

    let mut g1 = Guest::boot(&base.clone().with_snapshot()).expect("spawning the supervisor");
    g1.wait_for_ssh(Duration::from_secs(300))
        .expect("guest did not reach sshd");
    let arg = if near {
        echo().to_string()
    } else {
        String::new()
    };
    g1.ssh_exec(&format!(
        "cat > /tmp/probe.py <<'PROBE'\n{PROBE}\nPROBE\n\
         systemd-run --user --unit probe -p StandardOutput=file:/tmp/probe.log \
         -p StandardError=file:/tmp/probe.log python3 /tmp/probe.py {arg}"
    ))
    .expect("starting the probe");
    g1.ssh_exec("timeout 30 sh -c 'until grep -q connected /tmp/probe.log; do sleep 0.2; done'")
        .unwrap_or_else(|e| {
            let log = g1.ssh_exec("cat /tmp/probe.log").unwrap_or_default();
            panic!("the probe did not connect: {e:#}\n{log}")
        });

    g1.suspend_bracket().expect("sending the suspend bracket");
    let outcome = g1
        .wait_supervisor_exit(Duration::from_secs(180))
        .expect("supervisor did not exit after the suspend bracket");
    assert_eq!(
        outcome.code,
        Some(126),
        "the guest did not suspend: {outcome:?}\n{}",
        g1.supervisor_log()
    );

    // The session, the connections noted beside it included.
    let dir = std::env::temp_dir().join(format!("limina-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("a directory for the session");
    let from = g1.snapshot_path().expect("a snapshot path").to_path_buf();
    let snap = dir.join("snapshot");
    std::fs::copy(&from, &snap).expect("keeping the snapshot");
    let noted = |s: &std::path::Path| s.with_extension("connections");
    let kept = std::fs::copy(noted(&from), noted(&snap)).is_ok();
    eprintln!("connections noted beside the snapshot: {kept}");
    let disk = dir.join("disk.raw");
    limina_test::cow_clone(&g1.scratch_dir().join("disk.raw"), &disk).expect("keeping the disk");
    drop(g1);

    let mut cfg2 = base.restore_from(&snap);
    if let Boot::Firmware { disk: d, .. } = &mut cfg2.boot {
        *d = disk.clone();
    }
    let mut g2 = Guest::boot(&cfg2).expect("spawning the restoring supervisor");
    g2.wait_for_launch_kind(1, true, Duration::from_secs(60))
        .expect("the supervisor did not resume the snapshot");
    g2.wait_for_ssh(Duration::from_secs(120))
        .expect("the restored guest never reached sshd");
    let said = g2
        .ssh_exec_timeout(
            "timeout 60 sh -c 'until ! systemctl --user is-active -q probe; do sleep 0.5; done'; \
             cat /tmp/probe.log",
            Duration::from_secs(80),
        )
        .expect("reading what the probe saw");
    let log = g2.supervisor_log();
    for l in log.lines().filter(|l| l.contains("network:")) {
        eprintln!("{l}");
    }
    eprintln!("{said}");
    let _ = g2.shutdown(Duration::from_secs(30));
    let _ = std::fs::remove_dir_all(&dir);

    assert!(
        said.contains("far: reset"),
        "the guest was not told its connection is gone:\n{said}\n{log}"
    );
    if near {
        assert!(
            said.contains("lookup: answered"),
            "a lookup asked right after the wake was lost:\n{said}\n{log}"
        );
        assert!(
            said.contains("near: still here?"),
            "the connection to the Mac did not outlive the resume:\n{said}\n{log}"
        );
    }
    assert!(!noted(&snap).exists());
}
