// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! A managed machine's suspended session, on disk: `run/snapshot.bin`, the guest, and
//! `run/resume.toml` beside it, what the guest was started with and must be given again
//! ([`Suspended`]).
//!
//! The snapshot cannot be resumed without the record, so the record is there first. A spawn writes
//! what it started the worker with ([`begin`]). The worker saves its snapshot as
//! [`arriving`], a name nothing resumes from, and once it has gone the supervisor completes the
//! record with the disks as they were left and gives the snapshot its own name ([`land`]). A
//! supervisor that died before that leaves a whole snapshot and a record without the disks; the next
//! start takes both ([`adopt`]).
//!
//! A snapshot saved this way is marked. If its record is missing or cannot be read, the session is
//! refused and kept: resuming on a guess gives the guest another machine than the one it runs on.
//! An unmarked snapshot is an older limina's, whose record was in `state.toml` and could lack
//! fields; that one resumes as it always did. So does a flat `--disk` run's, which has no record and
//! resumes with what it is started with.

use std::ffi::CString;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::state::{self, Suspended};

/// Raised when a record can no longer be read as this one is.
const VERSION: u32 = 1;

/// The attribute that says a snapshot has a record beside it. It goes where the file goes; through
/// a disk that drops it, the snapshot reads as an older limina's.
const MARK: &std::ffi::CStr = c"org.limina.resume-record";

#[derive(Serialize, Deserialize)]
struct File {
    version: u32,
    #[serde(flatten)]
    record: Suspended,
}

/// What is known of the machine a snapshot was saved on.
#[derive(Debug, Clone, PartialEq)]
pub enum Found {
    /// Its record.
    Recorded(Suspended),
    /// An older limina's record, from `state.toml`: what it lacks was not kept then.
    Old(Suspended),
    /// An older limina's snapshot, whose record is gone.
    Unrecorded,
    /// There has to be a record, and this is what is wrong with it.
    Missing(String),
}

impl Found {
    pub fn record(&self) -> Option<&Suspended> {
        match self {
            Found::Recorded(r) | Found::Old(r) => Some(r),
            Found::Unrecorded | Found::Missing(_) => None,
        }
    }
}

/// The name the worker saves a snapshot under.
pub fn arriving(snapshot: &Path) -> PathBuf {
    snapshot.with_extension("bin.new")
}

/// The record beside a snapshot.
pub fn record_path(snapshot: &Path) -> PathBuf {
    snapshot.with_file_name("resume.toml")
}

/// The guest's open connections, which the worker writes beside the snapshot and takes back at the
/// resume (`limina-vmm`'s `krun::connections`, which has the same name by hand).
fn connections_path(snapshot: &Path) -> PathBuf {
    snapshot.with_extension("connections")
}

/// The session's snapshot, under whichever name it has.
pub fn session(snapshot: &Path) -> Option<PathBuf> {
    [snapshot.to_path_buf(), arriving(snapshot)]
        .into_iter()
        .find(|p| p.exists())
}

/// Record what the worker being started gives its guest. Its disks are the guest's from here on.
pub fn begin(snapshot: &Path, shape: &Suspended) -> std::io::Result<()> {
    write(
        &record_path(snapshot),
        &Suspended {
            disks: None,
            ..shape.clone()
        },
    )
}

/// Make the snapshot a worker has just saved the machine's session.
pub fn land(snapshot: &Path, shape: &Suspended) -> std::io::Result<()> {
    // Unmarked, the session is resumed without a record, which the worker refuses if it does not
    // fit. Marked, it could not be resumed at all.
    let recorded = write(&record_path(snapshot), shape);
    if recorded.is_ok() {
        mark(&arriving(snapshot))?;
    }
    std::fs::rename(arriving(snapshot), snapshot)?;
    recorded
}

/// Take in a snapshot whose supervisor died before it could [`land`] it.
pub fn adopt(snapshot: &Path) {
    let new = arriving(snapshot);
    if !new.exists() {
        return;
    }
    log::warn!(
        "the session at {} was saved as its supervisor went; taking it",
        new.display()
    );
    let taken = mark(&new).and_then(|()| std::fs::rename(&new, snapshot));
    if let Err(e) = taken {
        log::error!("the session at {} could not be taken: {e}", new.display());
    }
}

/// What is known of the machine the session at `snapshot` was saved on.
pub fn find(snapshot: &Path, state_file: &Path) -> Found {
    let marked = !snapshot.exists() || is_marked(snapshot);
    if !marked {
        return match state::load(state_file).and_then(|s| s.suspended) {
            Some(old) => Found::Old(old),
            None => Found::Unrecorded,
        };
    }
    let text = match std::fs::read_to_string(record_path(snapshot)) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Found::Missing("run/resume.toml is missing".into());
        }
        Err(e) => return Found::Missing(format!("run/resume.toml cannot be read ({e})")),
    };
    match toml::from_str::<File>(&text) {
        Ok(f) if f.version != VERSION => {
            Found::Missing("run/resume.toml was written by another version of limina".into())
        }
        Ok(f) if !is_whole(&f.record) => Found::Missing("run/resume.toml is incomplete".into()),
        Ok(f) => Found::Recorded(f.record),
        Err(e) => Found::Missing(format!("run/resume.toml cannot be read ({})", e.message())),
    }
}

/// Throw the session at `snapshot` away, under either of its names.
pub fn discard(snapshot: &Path) -> std::io::Result<()> {
    for file in [
        snapshot.to_path_buf(),
        arriving(snapshot),
        record_path(snapshot),
        connections_path(snapshot),
    ] {
        match std::fs::remove_file(&file) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    Ok(())
}

/// What to say when a session is refused for want of its record.
pub fn refusal(why: &str) -> String {
    format!(
        "{why}: the suspended session cannot be resumed without it, because it says what the \
         machine was started with. The session is kept"
    )
}

/// Put back what a refused resume took, exactly.
pub fn put_back(snapshot: &Path, state_file: &Path, found: &Found) -> std::io::Result<()> {
    match found {
        Found::Recorded(r) => write(&record_path(snapshot), r),
        Found::Old(r) => state::set_suspended(state_file, Some(r.clone())),
        Found::Unrecorded | Found::Missing(_) => Ok(()),
    }
}

/// Whether the record says everything a resume follows. The disks can be unknown ([`adopt`]).
fn is_whole(r: &Suspended) -> bool {
    r.ipa_granule.is_some()
        && r.nested_virt.is_some()
        && r.gpu_metal.is_some()
        && r.machine.is_some()
        && r.mem_layout.is_some()
        && r.page_reporting.is_some()
        && r.held.is_some()
}

fn write(path: &Path, record: &Suspended) -> std::io::Result<()> {
    let text = toml::to_string_pretty(&File {
        version: VERSION,
        record: record.clone(),
    })
    .map_err(std::io::Error::other)?;
    let tmp = path.with_extension("toml.tmp");
    let mut file = std::fs::File::create(&tmp)?;
    write!(
        file,
        "# What the suspended session beside this was started with. It cannot be resumed without \
         this file.\n{text}"
    )?;
    file.sync_all()?;
    std::fs::rename(&tmp, path)
}

fn mark(snapshot: &Path) -> std::io::Result<()> {
    let path = CString::new(snapshot.as_os_str().as_bytes())?;
    // SAFETY: both strings are terminated, and the value is one byte long.
    let rc = unsafe { libc::setxattr(path.as_ptr(), MARK.as_ptr(), c"1".as_ptr().cast(), 1, 0, 0) };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

fn is_marked(snapshot: &Path) -> bool {
    let Ok(path) = CString::new(snapshot.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: both strings are terminated; with no buffer the call only answers the size.
    unsafe { libc::getxattr(path.as_ptr(), MARK.as_ptr(), std::ptr::null_mut(), 0, 0, 0) >= 0 }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::elastic_mem::MemLayout;
    use crate::vmlib::schema::{IpaGranule, Machine};
    use crate::vmlib::state::SavedDisk;

    fn scratch(tag: &str) -> (PathBuf, PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!("limina-resume-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("run")).unwrap();
        let (snap, state) = (dir.join("run/snapshot.bin"), dir.join("state.toml"));
        (dir, snap, state)
    }

    fn shape() -> Suspended {
        Suspended {
            ipa_granule: Some(IpaGranule::FourK),
            nested_virt: Some(false),
            gpu_metal: Some(true),
            machine: Some(Machine::Acpi),
            mem_layout: Some(MemLayout::Split {
                ram_mib: 1024,
                region_mib: 3072,
            }),
            page_reporting: Some(true),
            held: Some([("hardware.cpus".to_string(), "4".to_string())].into()),
            disks: Some(vec![SavedDisk {
                size: 42,
                modified: 7,
                ro: false,
            }]),
            ..Default::default()
        }
    }

    #[test]
    fn a_landed_session_says_what_it_was_started_with() {
        let (dir, snap, state) = scratch("landed");
        begin(&snap, &shape()).unwrap();
        std::fs::write(arriving(&snap), b"guest").unwrap();
        land(&snap, &shape()).unwrap();
        assert_eq!(std::fs::read(&snap).unwrap(), b"guest");
        assert!(!arriving(&snap).exists());
        assert_eq!(find(&snap, &state), Found::Recorded(shape()));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// `state.toml` has nothing to do with it any more, and says that it is safe to delete.
    #[test]
    fn a_session_without_its_record_is_named_not_guessed_at() {
        let (dir, snap, state) = scratch("lost");
        std::fs::write(arriving(&snap), b"guest").unwrap();
        land(&snap, &shape()).unwrap();
        let why = |f: Found| match f {
            Found::Missing(why) => why,
            other => panic!("{other:?}"),
        };
        std::fs::write(record_path(&snap), "version = 1\nnested_virt = false\n").unwrap();
        assert!(why(find(&snap, &state)).contains("incomplete"));
        std::fs::write(record_path(&snap), "version = 9\n").unwrap();
        assert!(why(find(&snap, &state)).contains("another version"));
        std::fs::write(record_path(&snap), "not toml").unwrap();
        assert!(why(find(&snap, &state)).contains("cannot be read"));
        std::fs::remove_file(record_path(&snap)).unwrap();
        assert!(why(find(&snap, &state)).contains("missing"));
        assert!(snap.exists(), "looking loses nothing");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn an_older_liminas_session_keeps_its_record_and_what_it_lacks() {
        let (dir, snap, state) = scratch("old");
        std::fs::write(&snap, b"guest").unwrap();
        assert_eq!(find(&snap, &state), Found::Unrecorded);
        let old = Suspended {
            snapshot: snap.clone(),
            machine: Some(Machine::DeviceTree),
            ..Default::default()
        };
        state::set_suspended(&state, Some(old.clone())).unwrap();
        assert_eq!(find(&snap, &state), Found::Old(old));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The supervisor can be gone by the time the worker has saved: a logout, a force quit.
    #[test]
    fn a_session_whose_supervisor_died_is_taken_by_the_next_start() {
        let (dir, snap, state) = scratch("adopt");
        begin(&snap, &shape()).unwrap();
        std::fs::write(arriving(&snap), b"guest").unwrap();
        assert_eq!(session(&snap), Some(arriving(&snap)));
        adopt(&snap);
        assert_eq!(session(&snap), Some(snap.clone()));
        let want = Suspended {
            disks: None,
            ..shape()
        };
        assert_eq!(find(&snap, &state), Found::Recorded(want));
        std::fs::remove_dir_all(&dir).ok();
    }
}
