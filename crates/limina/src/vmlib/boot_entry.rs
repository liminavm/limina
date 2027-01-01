// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! The boot entry that makes the firmware start a VM's drives in the order `vm.toml` gives.
//!
//! Cardea tries `BootNext`, then each entry of `BootOrder`, and only then the default loader
//! (`\EFI\BOOT\BOOTAA64.EFI`) on each file system, in the order it found the drives
//! (`third_party/cardea/crates/bootmgr/src/lib.rs`, `run`). An installed system writes an entry
//! for itself, so a CD-ROM put before its disk would never be reached by the default loaders.
//!
//! limina's entry names that loader by its file alone. The firmware expands such a path to the
//! file on every file system, in the order of the drives, and starts the first one that is there
//! (`expand` and `try_option`, same file). The worker gets the drives in the VM's order
//! ([`super::start_order`]), so the entry starts the first drive in it that can start.
//!
//! The entry is first in `BootOrder` whenever the order is not the usual one, so nothing an
//! installed system wrote is tried before it, and absent with the usual order, where a store is
//! as the guest left it. It is first even when the first disk still leads and only the drives
//! after it were moved: an installed system on a later disk has an entry of its own, which would
//! otherwise be tried before a CD-ROM put ahead of that disk.
//!
//! A disk started through the entry starts from its default loader. Where that is shim with its
//! fallback beside it, fallback writes the system's own entry first again and goes on to start
//! it (seen on Fedora, with and without a TPM, with no reset in between). The entry is put back
//! in its place at the next start from off.
//!
//! The store is only ever changed while its VM is off: the firmware maps the same file.

use std::path::Path;

use anyhow::{Context, Result};
use cardea_varstore::load_option::{self, LOAD_OPTION_ACTIVE, LoadOption};
use cardea_varstore::{Attributes, EFI_GLOBAL_VARIABLE, OpenError, Phase, Request, VarStore};

/// How big a store's file is: libkrun's `EFI_VARS_SIZE`, which refuses any other.
pub const STORE_SIZE: usize = 256 << 10;

/// What tells limina's entry from every other: its description.
const DESCRIPTION: &str = "limina: the drives in order";

/// The removable-media default loader for AArch64 (UEFI 2.10 §3.5.1.1).
const LOADER: &str = "\\EFI\\BOOT\\BOOTAA64.EFI";

/// Where limina's entry belongs in `BootOrder`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place {
    /// The usual order: no entry.
    Absent,
    /// Before every other entry.
    First,
}

/// The place for a VM whose order is `order`.
pub fn place(order: &[super::start_order::Drive], usual: &[super::start_order::Drive]) -> Place {
    if order == usual {
        Place::Absent
    } else {
        Place::First
    }
}

fn units(text: &str) -> Vec<u16> {
    text.encode_utf16().collect()
}

/// A device path of one file node and the end node: `File(LOADER)`.
fn loader_path() -> Vec<u8> {
    let name: Vec<u8> = units(LOADER)
        .into_iter()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect();
    let len = (name.len() + 4) as u16;
    // Media device path, file path node; then end of the whole path.
    let mut path = vec![0x04, 0x04];
    path.extend(len.to_le_bytes());
    path.extend(name);
    path.extend([0x7f, 0xff, 0x04, 0x00]);
    path
}

fn option_name(number: u16) -> Vec<u16> {
    units(&format!("Boot{number:04X}"))
}

/// The number of a `Boot####` variable name.
fn option_number(name: &[u16]) -> Option<u16> {
    let name = String::from_utf16(name).ok()?;
    let digits = name.strip_prefix("Boot")?;
    (digits.len() == 4
        && digits
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_lowercase()))
    .then(|| u16::from_str_radix(digits, 16).ok())
    .flatten()
}

fn is_ours(data: &[u8]) -> bool {
    LoadOption::parse(data).is_ok_and(|o| o.description.iter().eq(DESCRIPTION.encode_utf16()))
}

/// Put limina's entry at `place` in the store in `window`, which is a store's whole file.
/// Whether anything was written. A window nothing has written yet is formatted only when there
/// is an entry to put in it.
pub fn apply(window: &mut [u8], place: Place) -> Result<bool> {
    let blank = matches!(
        VarStore::open(&mut window.to_vec()),
        Err(OpenError::Erased | OpenError::Blank)
    );
    if blank && place == Place::Absent {
        return Ok(false);
    }
    let was = window.to_vec();
    let (mut store, _) = VarStore::open_or_format(window)
        .map_err(|e| anyhow::anyhow!("it is not a variable store the firmware would open: {e}"))?;

    let mut ours = Vec::new();
    let mut numbers = Vec::new();
    let mut order: Vec<u16> = Vec::new();
    for v in store.variables(Phase::BootServices) {
        if v.guid != EFI_GLOBAL_VARIABLE {
            continue;
        }
        let name: Vec<u16> = v.name.iter().collect();
        if name == units("BootOrder") {
            order = v
                .data
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_le_bytes(*c))
                .collect();
        } else if let Some(number) = option_number(&name) {
            numbers.push(number);
            if is_ours(v.data) {
                ours.push(number);
            }
        }
    }

    let set = |store: &mut VarStore, name: &[u16], request: Request, data: &[u8]| {
        store
            .set(
                name,
                &EFI_GLOBAL_VARIABLE,
                request,
                data,
                Phase::BootServices,
            )
            .map_err(|e| {
                anyhow::anyhow!(
                    "the store refused {}: {e:?}",
                    String::from_utf16_lossy(name)
                )
            })
    };
    let mut rest: Vec<u16> = order
        .iter()
        .copied()
        .filter(|n| !ours.contains(n))
        .collect();
    // One entry is kept, under the number it has; any other of ours is a leftover.
    let keep = (place != Place::Absent)
        .then(|| ours.first().copied())
        .flatten();
    for number in ours.iter().filter(|n| Some(**n) != keep) {
        set(&mut store, &option_name(*number), Request::DELETE, &[])?;
    }
    let wanted = match place {
        Place::Absent => rest,
        Place::First => {
            let number = match keep {
                Some(n) => n,
                None => {
                    let free = (0..=u16::MAX).find(|n| !numbers.contains(n));
                    let number = free.context("every boot entry number is taken")?;
                    let mut option = vec![0u8; 512];
                    let len = load_option::encode(
                        LOAD_OPTION_ACTIVE,
                        &units(DESCRIPTION),
                        &loader_path(),
                        &[],
                        &mut option,
                    )
                    .map_err(|e| anyhow::anyhow!("the entry could not be written: {e:?}"))?;
                    set(
                        &mut store,
                        &option_name(number),
                        Request::write(Attributes::NV_BS_RT),
                        &option[..len],
                    )?;
                    number
                }
            };
            rest.insert(0, number);
            rest
        }
    };
    if wanted != order {
        let bytes: Vec<u8> = wanted.iter().flat_map(|n| n.to_le_bytes()).collect();
        let request = match bytes.is_empty() {
            true => Request::DELETE,
            false => Request::write(Attributes::NV_BS_RT),
        };
        set(&mut store, &units("BootOrder"), request, &bytes)?;
    }
    Ok(window[..] != was[..])
}

/// Put limina's entry at `place` in the store file at `path`, making the file when it is not
/// there and an entry is wanted. Only for a VM that is off. Whether the file was written.
pub fn write(path: &Path, place: Place) -> Result<bool> {
    let mut window = match std::fs::read(path) {
        Ok(bytes) if !bytes.is_empty() => bytes,
        Ok(_) => vec![0; STORE_SIZE],
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => vec![0; STORE_SIZE],
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    anyhow::ensure!(
        window.len() == STORE_SIZE,
        "{} is {} bytes, and a variable store is {STORE_SIZE}",
        path.display(),
        window.len()
    );
    if !apply(&mut window, place).with_context(|| path.display().to_string())? {
        return Ok(false);
    }
    // Beside it and renamed over it, so a store is never half written; and as private as the
    // one it replaces, which a new file would not be by itself.
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let mode = std::fs::metadata(path).map_or(0o600, |m| m.permissions().mode() & 0o777);
    let beside = path.with_extension("vars.new");
    let _ = std::fs::remove_file(&beside);
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(&beside)
        .and_then(|mut f| std::io::Write::write_all(&mut f, &window))
        .and_then(|()| std::fs::set_permissions(&beside, std::fs::Permissions::from_mode(mode)))
        .and_then(|()| std::fs::rename(&beside, path))
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vmlib::start_order::Drive::{Cdrom, Disk};

    /// What the firmware would read back: `BootOrder`, and each entry's description by number.
    fn read(window: &mut [u8]) -> (Vec<u16>, Vec<(u16, String)>) {
        let store = VarStore::open(window).unwrap();
        let mut order = Vec::new();
        let mut options = Vec::new();
        for v in store.variables(Phase::BootServices) {
            let name: Vec<u16> = v.name.iter().collect();
            if name == units("BootOrder") {
                order = v
                    .data
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|c| u16::from_le_bytes(*c))
                    .collect();
            } else if let Some(n) = option_number(&name) {
                let o = LoadOption::parse(v.data).unwrap();
                options.push((
                    n,
                    String::from_utf16(&o.description.iter().collect::<Vec<_>>()).unwrap(),
                ));
            }
        }
        options.sort();
        (order, options)
    }

    /// A store an installed system left: its own entry, `Boot0000`, alone in `BootOrder`.
    fn installed() -> Vec<u8> {
        let mut window = vec![0u8; STORE_SIZE];
        {
            let (mut store, _) = VarStore::open_or_format(&mut window).unwrap();
            let mut option = vec![0u8; 256];
            let len = load_option::encode(
                LOAD_OPTION_ACTIVE,
                &units("Fedora"),
                &loader_path(),
                &[],
                &mut option,
            )
            .unwrap();
            let nv = Request::write(Attributes::NV_BS_RT);
            store
                .set(
                    &option_name(0),
                    &EFI_GLOBAL_VARIABLE,
                    nv,
                    &option[..len],
                    Phase::BootServices,
                )
                .unwrap();
            store
                .set(
                    &units("BootOrder"),
                    &EFI_GLOBAL_VARIABLE,
                    nv,
                    &[0, 0],
                    Phase::BootServices,
                )
                .unwrap();
        }
        window
    }

    #[test]
    fn the_place_follows_what_leads_the_order() {
        let usual = [Disk(0), Disk(1), Cdrom(0)];
        assert_eq!(place(&usual, &usual), Place::Absent);
        assert_eq!(place(&[Cdrom(0), Disk(0), Disk(1)], &usual), Place::First);
        assert_eq!(place(&[Disk(1), Disk(0), Cdrom(0)], &usual), Place::First);
        // The first disk still leads, and a CD-ROM is ahead of the second disk. A system on that
        // disk has an entry of its own, which only an entry before it keeps from starting first.
        assert_eq!(place(&[Disk(0), Cdrom(0), Disk(1)], &usual), Place::First);
    }

    #[test]
    fn the_entry_goes_before_what_an_installed_system_wrote() {
        let mut window = installed();
        assert!(apply(&mut window, Place::First).unwrap());
        let (order, options) = read(&mut window);
        assert_eq!(order, [1, 0]);
        assert_eq!(
            options,
            [(0, "Fedora".to_string()), (1, DESCRIPTION.to_string())]
        );
        // The firmware reads the entry as a path that names the default loader and no device.
        let store = VarStore::open(&mut window).unwrap();
        let entry = store
            .get(&option_name(1), &EFI_GLOBAL_VARIABLE, Phase::BootServices)
            .unwrap();
        let option = LoadOption::parse(entry.data).unwrap();
        assert!(option.is_active());
        assert_eq!(option.file_path_list, loader_path());
    }

    #[test]
    fn asking_again_writes_nothing() {
        let mut window = installed();
        apply(&mut window, Place::First).unwrap();
        assert!(!apply(&mut window, Place::First).unwrap());
    }

    #[test]
    fn the_guest_moving_its_own_entry_first_is_undone_and_the_entry_is_not_doubled() {
        let mut window = installed();
        apply(&mut window, Place::First).unwrap();
        {
            // What shim's fallback does: its entry first again.
            let mut store = VarStore::open(&mut window).unwrap();
            let nv = Request::write(Attributes::NV_BS_RT);
            store
                .set(
                    &units("BootOrder"),
                    &EFI_GLOBAL_VARIABLE,
                    nv,
                    &[0, 0, 1, 0],
                    Phase::BootServices,
                )
                .unwrap();
        }
        assert!(apply(&mut window, Place::First).unwrap());
        let (order, options) = read(&mut window);
        assert_eq!(order, [1, 0]);
        assert_eq!(options.len(), 2);
    }

    #[test]
    fn the_usual_order_takes_the_entry_out_and_leaves_the_rest() {
        let mut window = installed();
        apply(&mut window, Place::First).unwrap();
        assert!(apply(&mut window, Place::Absent).unwrap());
        let (order, options) = read(&mut window);
        assert_eq!(order, [0]);
        assert_eq!(options, [(0, "Fedora".to_string())]);
    }

    #[test]
    fn a_store_nothing_wrote_is_left_alone_until_there_is_an_entry_to_write() {
        let mut window = vec![0u8; STORE_SIZE];
        assert!(!apply(&mut window, Place::Absent).unwrap());
        assert!(window.iter().all(|b| *b == 0));
        assert!(apply(&mut window, Place::First).unwrap());
        let (order, options) = read(&mut window);
        assert_eq!(order, [0]);
        assert_eq!(options, [(0, DESCRIPTION.to_string())]);
    }

    #[test]
    fn a_store_the_firmware_would_not_open_is_refused_untouched() {
        let mut window = vec![0x5au8; STORE_SIZE];
        assert!(apply(&mut window, Place::First).is_err());
        assert!(window.iter().all(|b| *b == 0x5a));
    }

    #[test]
    fn a_file_is_made_for_an_entry_and_a_wrong_sized_one_is_refused() {
        let dir = std::env::temp_dir().join(format!("limina-bootentry-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let vars = dir.join("efi.vars");
        assert!(!write(&vars, Place::Absent).unwrap());
        assert!(!vars.exists());
        assert!(write(&vars, Place::First).unwrap());
        assert_eq!(std::fs::metadata(&vars).unwrap().len(), STORE_SIZE as u64);
        assert!(!dir.join("efi.vars.new").exists());
        // The store holds the guest's Secure Boot keys and whatever else it kept: the file stays
        // as private as it was, whatever the umask would give a new one.
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&vars), 0o600);
        std::fs::set_permissions(&vars, std::fs::Permissions::from_mode(0o640)).unwrap();
        assert!(write(&vars, Place::Absent).unwrap());
        assert_eq!(mode(&vars), 0o640);
        std::fs::write(&vars, [0u8; 100]).unwrap();
        assert!(write(&vars, Place::First).is_err());
        std::fs::remove_dir_all(&dir).ok();
    }
}
