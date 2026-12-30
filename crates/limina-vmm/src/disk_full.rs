// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! Pause the VM while the Mac has no room for what its guest writes.
//!
//! A write the Mac refuses for want of space would reach the guest as an I/O error, and its file
//! system would turn read-only until a reboot, losing what it had not committed. So libkrun's block
//! device keeps such a request and asks here when to try it again ([`on`]), and the guest is
//! stopped meanwhile: a guest that runs on without its disk has its service watchdogs kill the
//! services that wait for it, the seat's among them.
//!
//! Nothing accepted before is lost: APFS keeps the data of a write it took, fails every sync until
//! there is room, and completes the first one after (measured, `spikes/disk-full`).
//!
//! It resumes by itself once the volume has [`need`] free, not at the first free byte, which the
//! request at hand would use up.

use std::collections::BTreeSet;
use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, OnceLock};

use devices::virtio::{HostFull, HostFullFn};
use krun_lib::vmm::Vmm;

/// The disks that keep a request.
static KEEPING: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
/// Wakes the thread that pauses and resumes: the block device's own must not touch the VM's lock.
static CHANGED: OnceLock<Sender<()>> = OnceLock::new();

/// The free space a volume of `total` bytes needs before the guest runs again.
fn need(total: u64) -> u64 {
    (1 << 30).min(total / 20)
}

/// The volume `path` is on.
struct Volume {
    total: u64,
    free: u64,
    mounted_on: PathBuf,
}

impl Volume {
    fn of(path: &Path) -> Option<Self> {
        let path = CString::new(path.as_os_str().as_bytes()).ok()?;
        // SAFETY: `path` is a C string, and `fs` is only read once statfs has filled it.
        let fs = unsafe {
            let mut fs = std::mem::zeroed::<libc::statfs>();
            (libc::statfs(path.as_ptr(), &mut fs) == 0).then_some(fs)?
        };
        // SAFETY: the kernel terminates the name within its array.
        let mounted_on = unsafe { std::ffi::CStr::from_ptr(fs.f_mntonname.as_ptr()) };
        Some(Self {
            total: fs.f_blocks * u64::from(fs.f_bsize),
            free: fs.f_bavail * u64::from(fs.f_bsize),
            mounted_on: PathBuf::from(std::ffi::OsStr::from_bytes(mounted_on.to_bytes())),
        })
    }

    /// Its name; empty for the Mac's own disk.
    fn name(&self) -> String {
        match self.mounted_on.to_str() {
            Some("/" | "/System/Volumes/Data") => String::new(),
            _ => self
                .mounted_on
                .file_name()
                .map(|n| n.to_string_lossy().replace('\n', " "))
                .unwrap_or_default(),
        }
    }
}

/// Is a disk keeping a request, and the guest to stay stopped for it?
pub fn holds() -> bool {
    !keeping().is_empty()
}

fn keeping() -> std::sync::MutexGuard<'static, BTreeSet<String>> {
    KEEPING.lock().unwrap_or_else(|e| e.into_inner())
}

/// The callback for the disk `id` in the file `path`.
pub fn on(id: &str, path: &Path) -> HostFullFn {
    let (id, path) = (id.to_string(), path.to_path_buf());
    Arc::new(move |event| {
        let volume = Volume::of(&path);
        match event {
            HostFull::Full => {
                let first = {
                    let mut keeping = keeping();
                    let first = keeping.is_empty();
                    keeping.insert(id.clone());
                    first
                };
                if first {
                    let (need, name) = volume
                        .as_ref()
                        .map_or((0, String::new()), |v| (need(v.total), v.name()));
                    log::warn!(
                        "disk {id}: no room on the Mac for what the guest writes ({}); pausing the \
                         guest until {} MiB are free",
                        path.display(),
                        need >> 20
                    );
                    crate::state_link::say(&format!("diskfull {} {name}", need >> 20));
                    changed();
                }
                // No answer about the volume: let the request itself find out.
                volume.is_none_or(|v| v.free >= need(v.total))
            }
            HostFull::Over => {
                let last = {
                    let mut keeping = keeping();
                    keeping.remove(&id) && keeping.is_empty()
                };
                if last {
                    log::info!("disk {id}: the Mac has room again; the guest runs on");
                    crate::state_link::say("diskroom");
                    changed();
                }
                false
            }
        }
    })
}

fn changed() {
    if let Some(tx) = CHANGED.get() {
        let _ = tx.send(());
    }
}

/// Start pausing and resuming `vmm`.
pub fn start(vmm: Arc<Mutex<Vmm>>) {
    let (tx, rx) = std::sync::mpsc::channel();
    if CHANGED.set(tx).is_err() {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("disk-full".into())
        .spawn(move || {
            loop {
                settle(&vmm);
                if rx.recv().is_err() {
                    return;
                }
            }
        });
    if let Err(e) = spawned {
        log::error!("disk full: no thread to pause the guest with: {e}");
    }
}

/// Stop the guest or let it run, whichever it is to do now.
fn settle(vmm: &Mutex<Vmm>) {
    // Decided under the VM's lock, as the host-sleep bracket decides, so neither undoes the other.
    let mut vmm = vmm.lock().unwrap();
    let done = if holds() {
        vmm.pause()
    } else if crate::power::host_asleep() {
        return;
    } else {
        // The pause is hidden from the guest's clocks, so nothing in it times out. The clock
        // correctors bring the time of day back.
        vmm.resume()
    };
    if let Err(e) = done {
        log::error!("disk full: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_room_asked_for_fits_the_volume() {
        assert_eq!(need(1 << 40), 1 << 30);
        assert_eq!(need(200 << 20), 10 << 20);
    }

    #[test]
    fn the_guest_stays_stopped_until_no_disk_keeps_a_request() {
        let here = std::env::temp_dir();
        let (root, data) = (on("root", &here), on("data", &here));
        assert!(!holds());
        root(HostFull::Full);
        root(HostFull::Full);
        data(HostFull::Full);
        root(HostFull::Over);
        assert!(holds(), "the other disk still waits");
        data(HostFull::Over);
        assert!(!holds());
    }
}
