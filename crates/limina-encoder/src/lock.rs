// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! One encoder session for the whole Mac, whoever is logged in: a file, and the lock on it.
//!
//! The lock goes with the process that has it, however it ends, so nothing has to be cleaned up
//! after a crash. The file stays. What is written in it says who has the lock, for the message that
//! tells another VM why it has no encoder.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

/// Where the lock on the real encoder is. Outside any account, and not in `/tmp`, where a file
/// nobody touched for a few days is deleted and a second one would be another lock.
pub const REAL: &str = "/Users/Shared/.limina-video-encoder.lock";

/// The lock, held until this goes.
#[derive(Debug)]
pub struct Lock(File);

impl Lock {
    /// Take the lock on `path`, or say who has it.
    pub fn take(path: &Path) -> Result<Lock, String> {
        let refused = |e: io::Error| format!("the encoder's lock {}: {e}", path.display());
        let mut file = open(path).map_err(refused)?;
        if !file.metadata().map_err(refused)?.is_file() {
            return Err(refused(io::Error::other("it is not a file")));
        }
        // SAFETY: flock on a descriptor this owns.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            let e = io::Error::last_os_error();
            if e.raw_os_error() != Some(libc::EWOULDBLOCK) {
                return Err(refused(e));
            }
            let mut who = String::new();
            // Only for the message. A file that says nothing is still locked.
            let _ = Read::by_ref(&mut file).take(200).read_to_string(&mut who);
            let who = if who.trim().is_empty() {
                "another process"
            } else {
                who.trim()
            };
            return Err(format!("the Mac's one video encoder is in use by {who}"));
        }
        let mut lock = Lock(file);
        lock.note(&format!("process {}", std::process::id()));
        Ok(lock)
    }

    /// Say something about whoever has the lock. Another account's file is locked and not written.
    pub fn note(&mut self, what: &str) {
        let _ = self
            .0
            .seek(SeekFrom::Start(0))
            .and_then(|_| self.0.set_len(0))
            .and_then(|()| self.0.write_all(what.as_bytes()));
    }
}

fn open(path: &Path) -> io::Result<File> {
    let mut how = File::options();
    // A link planted at the path is not followed.
    how.read(true).custom_flags(libc::O_NOFOLLOW).mode(0o644);
    match how.clone().write(true).create(true).open(path) {
        // Made by another account: a lock needs no more than to read it.
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => how.open(path),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("limina-encoder-lock-{}-{name}", std::process::id()))
    }

    #[test]
    fn one_has_the_lock_and_the_next_is_told_who() {
        let path = scratch("one");
        let mut first = Lock::take(&path).expect("nobody has it");
        let refused = Lock::take(&path).expect_err("the first has it");
        assert!(
            refused.contains(&format!("process {}", std::process::id())),
            "{refused}"
        );
        first.note("process 7, which stopped answering");
        let refused = Lock::take(&path).expect_err("the first has it");
        assert!(
            refused.contains("process 7, which stopped answering"),
            "{refused}"
        );
        drop(first);
        drop(Lock::take(&path).expect("it was given back"));
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn a_link_or_a_directory_is_no_lock() {
        let (target, link) = (scratch("target"), scratch("link"));
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(Lock::take(&link).is_err());
        assert!(!target.exists(), "nothing is made at the end of it");
        std::fs::remove_file(&link).unwrap();
        assert!(Lock::take(&std::env::temp_dir()).is_err());
    }

    /// A file of another account's can be read and not written.
    #[test]
    fn a_file_that_cannot_be_written_can_be_locked() {
        use std::os::unix::fs::PermissionsExt;
        let path = scratch("read-only");
        std::fs::write(&path, "").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
        let lock = Lock::take(&path).expect("reading is enough");
        assert!(Lock::take(&path).is_err());
        drop(lock);
        std::fs::remove_file(&path).unwrap();
    }
}
