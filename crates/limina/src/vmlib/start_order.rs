// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! The order a VM tries its drives in at start.
//!
//! `vm.toml` keeps it as `[boot] order`, a list of the drives' paths as their own entries write
//! them. Without one the order is the disks as listed, then the CD-ROM drives, which is what a VM
//! had before there was a list. A path the list names that no drive has is passed over, and a
//! drive it does not name comes after those it does, so a list written for other drives still
//! gives every drive a place.
//!
//! Two things carry the order out. The worker is given the drives in it, so the firmware finds
//! their file systems in it. And while the order is not the usual one, the VM's `efi.vars` holds
//! a boot entry that is tried first and starts the first drive that can start
//! ([`super::boot_entry`]).

use std::path::{Path, PathBuf};

use super::schema::VmConfig;

/// One of a VM's drives, by its place among its kind in `vm.toml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Drive {
    Disk(usize),
    Cdrom(usize),
}

/// The order without a list: the disks, then the CD-ROM drives.
pub fn usual(disks: usize, cdroms: usize) -> Vec<Drive> {
    (0..disks)
        .map(Drive::Disk)
        .chain((0..cdroms).map(Drive::Cdrom))
        .collect()
}

/// What [`held`] says of the order without a list.
pub const USUAL: &str = "the usual one";

/// The order `cfg` starts its drives in, for the record of a suspend: [`USUAL`], which stays
/// that as drives come and go, or the drives in words, "CD 1, disk 1, disk 2".
pub fn held(cfg: &VmConfig) -> String {
    let order = of(cfg);
    if order == usual(cfg.disks.len(), cfg.cdroms.len()) {
        return USUAL.to_string();
    }
    let each: Vec<String> = order
        .iter()
        .map(|d| match d {
            Drive::Disk(i) => format!("disk {}", i + 1),
            Drive::Cdrom(i) => format!("CD {}", i + 1),
        })
        .collect();
    each.join(", ")
}

/// `paths` in the order `wanted` names them. Each of `wanted` takes the first path equal to it
/// that is not taken yet; the paths left over follow as they were.
pub fn ordered<T: Copy>(paths: &[(T, &Path)], wanted: &[PathBuf]) -> Vec<T> {
    let mut taken = vec![false; paths.len()];
    let mut out = Vec::with_capacity(paths.len());
    for want in wanted {
        let found = paths
            .iter()
            .enumerate()
            .find(|(i, (_, path))| !taken[*i] && *path == want.as_path());
        if let Some((i, (drive, _))) = found {
            taken[i] = true;
            out.push(*drive);
        }
    }
    out.extend(
        paths
            .iter()
            .enumerate()
            .filter(|(i, _)| !taken[*i])
            .map(|(_, (drive, _))| *drive),
    );
    out
}

fn drives(cfg: &VmConfig) -> Vec<(Drive, &Path)> {
    let disks = cfg.disks.iter().map(|d| d.path.as_path());
    let cdroms = cfg.cdroms.iter().map(|c| c.path.as_path());
    usual(cfg.disks.len(), cfg.cdroms.len())
        .into_iter()
        .zip(disks.chain(cdroms))
        .collect()
}

/// Every drive of `cfg`, in the order it starts them.
pub fn of(cfg: &VmConfig) -> Vec<Drive> {
    ordered(&drives(cfg), &cfg.boot.order)
}

/// Write `wanted` into `cfg` as its order: every drive it has, by path, or nothing when that is
/// the usual order.
pub fn set(cfg: &mut VmConfig, wanted: &[PathBuf]) {
    let all = drives(cfg);
    let order = ordered(&all, wanted);
    cfg.boot.order = if order == usual(cfg.disks.len(), cfg.cdroms.len()) {
        Vec::new()
    } else {
        let path_of = |drive: &Drive| {
            all.iter()
                .find(|(d, _)| d == drive)
                .map(|(_, path)| path.to_path_buf())
        };
        order.iter().filter_map(path_of).collect()
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vmlib::schema::{CdromEntry, DiskEntry};

    fn cfg(disks: &[&str], cdroms: &[&str], order: &[&str]) -> VmConfig {
        let mut cfg = crate::vmlib::schema::tests::minimal();
        cfg.disks = disks
            .iter()
            .map(|p| DiskEntry {
                path: p.into(),
                ro: false,
                format: None,
            })
            .collect();
        cfg.cdroms = cdroms
            .iter()
            .map(|p| CdromEntry { path: p.into() })
            .collect();
        cfg.boot.order = order.iter().map(PathBuf::from).collect();
        cfg
    }

    #[test]
    fn without_a_list_the_disks_start_before_the_cdroms() {
        let cfg = cfg(&["disks/root.raw", "/d/photos.raw"], &["/i/f.iso"], &[]);
        assert_eq!(of(&cfg), [Drive::Disk(0), Drive::Disk(1), Drive::Cdrom(0)]);
    }

    #[test]
    fn a_list_puts_the_drives_it_names_first_and_keeps_the_rest() {
        let cfg = cfg(
            &["disks/root.raw", "/d/photos.raw"],
            &["/i/f.iso"],
            // One that is not a drive of this VM, then the CD.
            &["/i/gone.iso", "/i/f.iso"],
        );
        assert_eq!(of(&cfg), [Drive::Cdrom(0), Drive::Disk(0), Drive::Disk(1)]);
    }

    #[test]
    fn a_path_named_twice_is_one_drive() {
        let cfg = cfg(&["a.raw", "b.raw"], &[], &["b.raw", "b.raw"]);
        assert_eq!(of(&cfg), [Drive::Disk(1), Drive::Disk(0)]);
    }

    #[test]
    fn setting_the_usual_order_writes_no_list() {
        let mut c = cfg(&["a.raw"], &["f.iso"], &["f.iso", "a.raw"]);
        set(&mut c, &["a.raw".into(), "f.iso".into()]);
        assert!(c.boot.order.is_empty());
        // Whatever is left out comes last, so naming the CD alone is the whole order.
        set(&mut c, &["f.iso".into()]);
        assert_eq!(
            c.boot.order,
            [PathBuf::from("f.iso"), PathBuf::from("a.raw")]
        );
        // A drive that is gone drops out of the list with it.
        c.cdroms.clear();
        let was = c.boot.order.clone();
        set(&mut c, &was);
        assert!(c.boot.order.is_empty());
    }
}
