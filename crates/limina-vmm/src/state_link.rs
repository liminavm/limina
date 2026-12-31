// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! What the worker tells its supervisor about the state of the VM, on a channel every worker has,
//! windowed or not (`--state-fd`). One line each:
//!
//! - `diskfull <MiB> <volume>`: the guest is paused until that much is free there.
//! - `diskroom`: it runs on.
//! - `suspend saving`: the guest is quiet and its snapshot is being written, however long it takes.
//! - `suspend over`: this suspend is not going to happen, and the guest runs on.
//! - `video offered`: the guest is told of a video encoder, whether or not there is one behind it.

use std::fs::File;
use std::io::Write;
use std::os::fd::{FromRawFd, OwnedFd, RawFd};
use std::sync::{Mutex, OnceLock};

static LINK: OnceLock<Mutex<File>> = OnceLock::new();

/// Take `fd`, the inherited end of the channel.
pub fn install(fd: RawFd) {
    // SAFETY: inherited for this and nothing else, and taken once (the caller is `main`).
    let link = File::from(unsafe { OwnedFd::from_raw_fd(fd) });
    let _ = LINK.set(Mutex::new(link));
}

/// Say `line`. Nothing to say it to is a worker run by hand.
pub fn say(line: &str) {
    let Some(link) = LINK.get() else { return };
    let mut link = link.lock().unwrap_or_else(|e| e.into_inner());
    if let Err(e) = link.write_all(format!("{line}\n").as_bytes()) {
        log::error!("telling the supervisor {line:?} failed: {e}");
    }
}
