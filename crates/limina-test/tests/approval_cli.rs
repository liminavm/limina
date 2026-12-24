// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! L1: the shipped `limina start` refuses a machine that has something to ask the user first, and
//! names what it reaches.
//!
//! The rules are unit-tested in `vmlib::approval`; this covers that every start goes through them,
//! for one with no terminal to ask in. Not HVF-gated: a start that is agreed to is stopped here by
//! a worker that does not exist, so nothing boots.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

fn limina(bin: &Path, library: &Path, args: &[&str]) -> Output {
    Command::new(bin)
        .env("LIMINA_VM_LIBRARY", library)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("spawning limina")
}

/// Start `vm` with no worker to run: what it says, and whether it was refused for want of an
/// answer.
fn start(bin: &Path, library: &Path, more: &[&str]) -> (String, bool) {
    // The start checks want a firmware to be there, whatever is in it.
    let firmware = library.join("firmware.fd");
    std::fs::write(&firmware, []).expect("writing a firmware");
    let firmware = firmware.to_str().expect("a UTF-8 path");
    let mut args = vec!["start", "Guest", "--vmm-bin", "/nonexistent/limina-vmm"];
    args.extend(["--firmware", firmware]);
    args.extend(more);
    let out = limina(bin, library, &args);
    assert!(!out.status.success(), "there is no worker to start");
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    let asked = err.contains("needs your agreement");
    (err, asked)
}

#[test]
fn a_start_with_something_to_ask_is_refused_until_it_is_agreed_to() {
    let Ok(bin) = limina_test::limina_bin() else {
        eprintln!("skipping: limina not built (cargo build -p limina)");
        return;
    };
    let library: PathBuf =
        std::env::temp_dir().join(format!("limina-approval-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&library);
    let shared = library.join("shared");
    std::fs::create_dir_all(&shared).unwrap();
    let shared = shared.canonicalize().unwrap();

    let out = limina(&bin, &library, &["create", "Guest", "--blank", "64M"]);
    assert!(out.status.success(), "{out:?}");
    let (err, asked) = start(&bin, &library, &[]);
    assert!(!asked, "made here, it has nothing to ask: {err}");

    // Someone else's hand, or a text editor.
    let toml = library.join("Guest.liminavm/vm.toml");
    let mut text = std::fs::read_to_string(&toml).unwrap();
    text.push_str(&format!("\n[[share]]\npath = {shared:?}\n"));
    std::fs::write(&toml, text).unwrap();
    // The start above was let through, and may have left its own.
    let pidfile = library.join("Guest.liminavm/run/supervisor.pid");
    let _ = std::fs::remove_file(&pidfile);
    let (err, asked) = start(&bin, &library, &[]);
    assert!(asked, "{err}");
    assert!(err.contains("(read and write)"), "{err}");
    assert!(err.contains("shared"), "the folder is named: {err}");
    assert!(
        !pidfile.exists(),
        "a refused start must not write a pidfile"
    );

    let (err, asked) = start(&bin, &library, &["--approve"]);
    assert!(!asked, "{err}");
    let (err, asked) = start(&bin, &library, &[]);
    assert!(!asked, "agreed to once is enough: {err}");

    std::fs::remove_dir_all(&library).ok();
}
