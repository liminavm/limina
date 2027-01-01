// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! What a disk image is on this Mac, and making a raw one bigger.
//!
//! Growing only ever adds empty space at the end of a raw image: the file is made longer, which
//! on APFS allocates nothing until the guest writes there. The guest's partition and file system
//! still end where they did; growing them into the new space is the guest's business. A qcow2
//! image records its size in its header, which this does not rewrite, so it is never grown here.
//! Shrinking is never offered: it would cut off whatever the guest keeps at the end.

use std::io::Read;
use std::os::fd::AsRawFd;
use std::path::Path;

use anyhow::{Context, Result};

use super::schema::DiskFormat;

/// The first bytes of a qcow2 image.
const QCOW2_MAGIC: &[u8; 4] = b"QFI\xfb";

/// What kind of image a disk is, as far as growing it goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Raw,
    /// Vouched for in `vm.toml`, or its first bytes say so (which a guest can write on a raw
    /// disk: either way its size is not ours to change).
    Qcow2,
    /// A block device: its size is the device's.
    Device,
}

/// A disk image as it is now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Image {
    pub kind: Kind,
    /// The size the guest sees: a raw image's length, and what a qcow2 image's header says its
    /// disk is (the file's length when it has no header to read).
    pub len: u64,
    /// What it takes on this Mac's disk: less than `len` while it is sparse.
    pub allocated: u64,
}

/// The image at `path`; `format` is what `vm.toml` vouches for.
pub fn inspect(path: &Path, format: Option<DiskFormat>) -> std::io::Result<Image> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let m = std::fs::metadata(path)?;
    if m.file_type().is_block_device() || !m.is_file() {
        return Ok(Image {
            kind: Kind::Device,
            len: 0,
            allocated: 0,
        });
    }
    let kind = if format == Some(DiskFormat::Qcow2) || starts_as_qcow2(path) {
        Kind::Qcow2
    } else {
        Kind::Raw
    };
    let len = match kind {
        Kind::Qcow2 => qcow2_disk_size(path).unwrap_or(m.len()),
        _ => m.len(),
    };
    Ok(Image {
        kind,
        len,
        allocated: m.blocks().saturating_mul(512),
    })
}

/// The size of the disk a qcow2 image holds, from its header (version 2 and up keep it at
/// bytes 24..32, big-endian). It is only ever shown: a guest can write such a header on a raw
/// disk of its own, so nothing is sized or allocated by it.
fn qcow2_disk_size(path: &Path) -> Option<u64> {
    let mut header = [0u8; 32];
    std::fs::File::open(path)
        .and_then(|mut f| f.read_exact(&mut header))
        .ok()?;
    let version = u32::from_be_bytes(header[4..8].try_into().ok()?);
    (&header[..4] == QCOW2_MAGIC && version >= 2)
        .then(|| u64::from_be_bytes(header[24..32].try_into().unwrap_or_default()))
}

fn starts_as_qcow2(path: &Path) -> bool {
    let mut magic = [0u8; 4];
    std::fs::File::open(path)
        .and_then(|mut f| f.read_exact(&mut magic))
        .is_ok_and(|()| &magic == QCOW2_MAGIC)
}

/// Make the raw image at `path` `to` bytes long. Refuses anything that is not a raw image
/// strictly smaller than `to`, a size that is not whole 512-byte sectors, and an image another
/// running VM has open read-write (its worker holds an exclusive lock on it).
pub fn grow(path: &Path, to: u64) -> Result<()> {
    anyhow::ensure!(
        to.is_multiple_of(512),
        "{} cannot be grown to {to} bytes: a disk is a whole number of 512-byte sectors",
        path.display()
    );
    let image = inspect(path, None).with_context(|| format!("reading {}", path.display()))?;
    anyhow::ensure!(
        image.kind == Kind::Raw,
        "{} is not a raw image, so it cannot be grown here",
        path.display()
    );
    anyhow::ensure!(
        to > image.len,
        "{} is already {} bytes; it can only be made bigger",
        path.display(),
        image.len
    );
    let f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .with_context(|| format!("opening {}", path.display()))?;
    // SAFETY: `f` owns a valid fd for the duration of the call; the lock goes with it.
    let rc = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc != 0 {
        let e = std::io::Error::last_os_error();
        anyhow::ensure!(
            e.raw_os_error() != Some(libc::EWOULDBLOCK),
            "{} is in use by a running VM; stop it to grow the disk",
            path.display()
        );
        return Err(e).with_context(|| format!("locking {}", path.display()));
    }
    f.set_len(to)
        .with_context(|| format!("growing {} to {to} bytes", path.display()))?;
    f.sync_all()
        .with_context(|| format!("syncing {}", path.display()))?;
    Ok(())
}

/// Make a new blank raw image of `size` bytes at `path`, sparse, and its folder if it has none.
/// Refuses a path that is already there: whatever it is, it is not ours to replace. A file it
/// made and then could not size is removed again.
pub fn create_blank(path: &Path, size: u64) -> Result<()> {
    anyhow::ensure!(
        size > 0 && size.is_multiple_of(512),
        "a new disk is a whole number of 512-byte sectors, not {size} bytes"
    );
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .with_context(|| format!("creating {}", path.display()))?;
    let sized = f
        .set_len(size)
        .with_context(|| format!("sizing {} to {size} bytes", path.display()))
        .and_then(|()| {
            f.sync_all()
                .with_context(|| format!("syncing {}", path.display()))
        });
    if sized.is_err() {
        let _ = std::fs::remove_file(path);
    }
    sized
}

/// The room left on the volume that holds `path`, for whoever is not root.
/// A path that is not there yet is asked of the nearest folder above it that is.
pub fn free_space(path: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let there = path.ancestors().find(|p| p.exists())?;
    let c = std::ffi::CString::new(there.as_os_str().as_bytes()).ok()?;
    // SAFETY: `c` is a NUL-terminated path and `st` is written only by a call that succeeds.
    let st = unsafe {
        let mut st = std::mem::zeroed::<libc::statfs>();
        (libc::statfs(c.as_ptr(), &mut st) == 0).then_some(st)?
    };
    Some(st.f_bavail.saturating_mul(u64::from(st.f_bsize)))
}

/// Parse a disk size into bytes: `50G`, `512M`, `1T`, `100K` (binary, ×1024), with an optional
/// `B`/`iB` after the unit (`50GB`, `50GiB`); a bare number is bytes.
pub fn parse_size(s: &str) -> Result<u64> {
    let t = s.trim();
    let t = t
        .strip_suffix("iB")
        .or_else(|| t.strip_suffix("ib"))
        .or_else(|| {
            t.strip_suffix(['B', 'b'])
                .filter(|n| n.ends_with(char::is_alphabetic))
        })
        .unwrap_or(t);
    let (num, mult): (&str, u64) = if let Some(n) = t.strip_suffix(['T', 't']) {
        (n, 1 << 40)
    } else if let Some(n) = t.strip_suffix(['G', 'g']) {
        (n, 1 << 30)
    } else if let Some(n) = t.strip_suffix(['M', 'm']) {
        (n, 1 << 20)
    } else if let Some(n) = t.strip_suffix(['K', 'k']) {
        (n, 1 << 10)
    } else {
        (t, 1)
    };
    let v: u64 = num
        .trim()
        .parse()
        .with_context(|| format!("invalid disk size {s:?}"))?;
    anyhow::ensure!(v > 0, "disk size must be greater than zero: {s:?}");
    v.checked_mul(mult)
        .with_context(|| format!("disk size overflows u64: {s:?}"))
}

/// A size the way [`parse_size`] reads it back exactly: in the largest unit it is a whole
/// number of, so the field showing a disk's size, left alone, means the same size.
pub fn size_text(bytes: u64) -> String {
    for (unit, mult) in [
        ("T", 1u64 << 40),
        ("G", 1 << 30),
        ("M", 1 << 20),
        ("K", 1 << 10),
    ] {
        if bytes >= mult && bytes.is_multiple_of(mult) {
            return format!("{}{unit}", bytes / mult);
        }
    }
    bytes.to_string()
}

/// `bytes` rounded up to a whole MiB, which is what a grown disk is given.
pub fn round_up_mib(bytes: u64) -> u64 {
    bytes.div_ceil(1 << 20).saturating_mul(1 << 20)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_qcow2_image_is_the_size_its_header_gives_the_disk() {
        let path = scratch("qcow2-size");
        let mut header = vec![0u8; 512];
        header[..4].copy_from_slice(QCOW2_MAGIC);
        header[4..8].copy_from_slice(&3u32.to_be_bytes());
        header[24..32].copy_from_slice(&(64u64 << 30).to_be_bytes());
        std::fs::write(&path, &header).unwrap();
        let image = inspect(&path, None).unwrap();
        assert_eq!(image.kind, Kind::Qcow2);
        assert_eq!(image.len, 64 << 30);
        // Vouched for as qcow2 with no header to read: all there is to go by is the file.
        std::fs::write(&path, [0u8; 512]).unwrap();
        let image = inspect(&path, Some(DiskFormat::Qcow2)).unwrap();
        assert_eq!((image.kind, image.len), (Kind::Qcow2, 512));
    }

    #[test]
    fn a_blank_disk_that_cannot_be_sized_leaves_nothing_behind() {
        let path = scratch("blank-too-big");
        assert!(create_blank(&path, 9_000_000 << 40).is_err());
        assert!(!path.exists(), "an empty {} was left", path.display());
    }

    #[test]
    fn free_space_is_asked_of_the_nearest_folder_that_exists() {
        let dir = scratch("free-space");
        let there = free_space(dir.parent().unwrap()).expect("the scratch folder is on a volume");
        assert!(there > 0);
        assert!(
            free_space(&dir.join("not/made/yet.raw")).is_some(),
            "a file not made yet is asked of the volume of the nearest folder above it"
        );
    }

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("limina-disk-image-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("disk.raw")
    }

    fn make(path: &Path, len: u64) {
        let f = std::fs::File::create(path).unwrap();
        f.set_len(len).unwrap();
    }

    #[test]
    fn sizes_round_trip_through_their_text() {
        for bytes in [
            512,
            1 << 20,
            50 << 30,
            (50 << 30) + (1 << 20),
            2 << 40,
            1536,
        ] {
            assert_eq!(parse_size(&size_text(bytes)).unwrap(), bytes, "{bytes}");
        }
        assert_eq!(size_text(50 << 30), "50G");
        assert_eq!(size_text(1536 << 20), "1536M");
        assert_eq!(parse_size(" 60G ").unwrap(), 60 << 30);
        assert_eq!(parse_size("60GiB").unwrap(), 60 << 30);
        assert_eq!(parse_size("60GB").unwrap(), 60 << 30);
        assert_eq!(parse_size("512").unwrap(), 512);
        assert!(parse_size("0").is_err());
        assert!(parse_size("lots").is_err());
        assert!(parse_size("B").is_err());
    }

    #[test]
    fn a_raw_image_grows_sparse_and_keeps_what_it_holds() {
        let path = scratch("grow");
        make(&path, 8 << 20);
        std::fs::write(&path, b"guest data").unwrap();
        make_len(&path, 8 << 20);
        let before = inspect(&path, None).unwrap();
        assert_eq!(before.kind, Kind::Raw);
        grow(&path, 64 << 20).unwrap();
        let after = inspect(&path, None).unwrap();
        assert_eq!(after.len, 64 << 20);
        assert!(after.allocated < 8 << 20, "the new space is not allocated");
        assert_eq!(&std::fs::read(&path).unwrap()[..10], b"guest data");
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    fn make_len(path: &Path, len: u64) {
        std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_len(len)
            .unwrap();
    }

    #[test]
    fn a_disk_is_never_shrunk_or_left_the_same() {
        let path = scratch("shrink");
        make(&path, 8 << 20);
        assert!(grow(&path, 4 << 20).is_err());
        assert!(grow(&path, 8 << 20).is_err());
        assert!(grow(&path, (16 << 20) + 1).is_err(), "not whole sectors");
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 8 << 20);
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn a_qcow2_image_is_not_grown() {
        let path = scratch("qcow2");
        make(&path, 8 << 20);
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[..4].copy_from_slice(QCOW2_MAGIC);
        std::fs::write(&path, &bytes).unwrap();
        assert_eq!(inspect(&path, None).unwrap().kind, Kind::Qcow2);
        assert!(grow(&path, 16 << 20).is_err());
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 8 << 20);
        // Vouched for in vm.toml, whatever its first bytes are.
        let other = path.with_file_name("vouched.qcow2");
        make(&other, 8 << 20);
        assert_eq!(
            inspect(&other, Some(DiskFormat::Qcow2)).unwrap().kind,
            Kind::Qcow2
        );
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn a_disk_a_running_vm_holds_is_not_grown() {
        let path = scratch("held");
        make(&path, 8 << 20);
        let held = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        // SAFETY: valid fd, held for the test.
        assert_eq!(
            unsafe { libc::flock(held.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
        let err = format!("{:#}", grow(&path, 16 << 20).unwrap_err());
        assert!(err.contains("in use by a running VM"), "{err}");
        drop(held);
        grow(&path, 16 << 20).unwrap();
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn a_blank_disk_is_sparse_and_never_replaces_a_file() {
        let path = scratch("blank").with_file_name("new/data.raw");
        create_blank(&path, 64 << 20).unwrap();
        let made = inspect(&path, None).unwrap();
        assert_eq!((made.kind, made.len), (Kind::Raw, 64 << 20));
        assert!(
            made.allocated < 1 << 20,
            "nothing is allocated until written"
        );
        std::fs::write(&path, b"guest data").unwrap();
        assert!(create_blank(&path, 64 << 20).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"guest data");
        assert!(create_blank(&path.with_file_name("odd.raw"), 1000).is_err());
        std::fs::remove_dir_all(path.parent().unwrap().parent().unwrap()).ok();
    }

    #[test]
    fn sizes_round_up_to_a_mib() {
        assert_eq!(round_up_mib(1), 1 << 20);
        assert_eq!(round_up_mib(1 << 20), 1 << 20);
        assert_eq!(round_up_mib((50 << 30) + 1), (50 << 30) + (1 << 20));
    }
}
