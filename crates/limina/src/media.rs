// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Neilor Mendes

//! Changing the disc in a CD-ROM drive while the VM runs.
//!
//! A CD-ROM drive is a read-only disk. The worker can put another image behind one and tell the
//! guest its size changed (`--media-control-socket`); this is the supervisor's side: which
//! drives the run has, what each holds now, and the same for the worker that replaces this one
//! on a reboot, reset or resume. An ejected drive holds an empty file, so the guest keeps the
//! drive and reads it as zero bytes long.
//!
//! The guest is not asked: a filesystem it still has mounted from the old disc keeps what it
//! cached of it, as with a disc pulled from a real drive. It unmounts first.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use limina_launch::connect::Endpoint;

/// One CD-ROM drive of this run.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Drive {
    /// The worker's id for the disk (`disk<n>`).
    id: String,
    /// The image the run's arguments name.
    booted: PathBuf,
    /// What it was changed to since: an image, or `None` for ejected.
    changed: Option<Option<PathBuf>>,
}

impl Drive {
    fn holds(&self) -> Option<&Path> {
        match &self.changed {
            Some(now) => now.as_deref(),
            None => Some(&self.booted),
        }
    }
}

#[derive(Debug)]
struct Media {
    socket: PathBuf,
    /// The file an ejected drive holds.
    empty: PathBuf,
    /// Every other image the VM has attached, which a drive must not be given.
    disks: Vec<PathBuf>,
    drives: Vec<Drive>,
}

static MEDIA: Mutex<Option<Media>> = Mutex::new(None);

fn lock() -> std::sync::MutexGuard<'static, Option<Media>> {
    MEDIA.lock().unwrap_or_else(|e| e.into_inner())
}

/// The worker's id for the `index`th `--disk` it is given.
pub fn disk_id(index: usize) -> String {
    if index == 0 {
        "root".into()
    } else {
        format!("disk{index}")
    }
}

/// Publish the run's CD-ROM drives, the `cdroms` after `disks` in the worker's order. Returns the
/// arguments that make the worker listen for their changes; none without a drive.
pub fn set(socket: PathBuf, disks: Vec<PathBuf>, cdroms: &[PathBuf]) -> Vec<String> {
    if cdroms.is_empty() {
        return Vec::new();
    }
    let drives = cdroms
        .iter()
        .enumerate()
        .map(|(i, path)| Drive {
            id: disk_id(disks.len() + i),
            booted: path.clone(),
            changed: None,
        })
        .collect();
    let args = vec![
        "--media-control-socket".to_string(),
        socket.to_string_lossy().into_owned(),
    ];
    *lock() = Some(Media {
        empty: socket.with_extension("empty"),
        socket,
        disks,
        drives,
    });
    args
}

/// One line a drive: `cdrom <n> <image>`, or `cdrom <n> empty`.
pub fn report() -> Vec<String> {
    lock().as_ref().map_or_else(Vec::new, |media| {
        media
            .drives
            .iter()
            .enumerate()
            .map(|(i, drive)| match drive.holds() {
                Some(image) => format!("cdrom {} {}", i + 1, image.display()),
                None => format!("cdrom {} empty", i + 1),
            })
            .collect()
    })
}

/// A change asked of a drive, counted from 1: another image, or none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub drive: usize,
    pub image: Option<PathBuf>,
}

impl Change {
    /// `<n> eject`, or `<n> insert <path>` with the path to the line's end.
    pub fn parse(rest: &str) -> Result<Self, String> {
        let (drive, what) = rest
            .trim()
            .split_once(' ')
            .ok_or("cdrom needs a drive number and eject or insert <image>")?;
        let drive = drive
            .parse::<usize>()
            .ok()
            .filter(|n| *n > 0)
            .ok_or_else(|| format!("{drive:?} is not a drive number (the first is 1)"))?;
        let image = match what.trim() {
            "eject" => None,
            other => {
                let path = other
                    .strip_prefix("insert ")
                    .map(str::trim)
                    .filter(|p| !p.is_empty())
                    .ok_or_else(|| format!("{other:?} is neither eject nor insert <image>"))?;
                Some(PathBuf::from(path))
            }
        };
        Ok(Self { drive, image })
    }

    pub fn to_line(&self) -> String {
        match &self.image {
            Some(image) => format!("cdrom {} insert {}", self.drive, image.display()),
            None => format!("cdrom {} eject", self.drive),
        }
    }
}

/// What the worker is to be told for `change`, checked against the run: the drive's id and the
/// file it will hold.
fn plan(media: &Media, change: &Change) -> Result<(String, PathBuf), String> {
    let drive = media
        .drives
        .get(change.drive - 1)
        .ok_or_else(|| match media.drives.len() {
            0 => "this VM has no CD-ROM drive: add one in its Settings while it is shut down"
                .to_string(),
            n => format!("this VM has no CD-ROM drive {} (it has {n})", change.drive),
        })?;
    let Some(image) = &change.image else {
        return Ok((drive.id.clone(), media.empty.clone()));
    };
    if !image.is_absolute() {
        return Err(format!("{} is not a full path", image.display()));
    }
    crate::vmlib::preflight::validate_disk_path(image).map_err(|e| format!("{e:#}"))?;
    let real = image.canonicalize().unwrap_or_else(|_| image.clone());
    let same = |other: &Path| other.canonicalize().unwrap_or_else(|_| other.to_path_buf()) == real;
    let elsewhere = media.disks.iter().any(|d| same(d))
        || media
            .drives
            .iter()
            .enumerate()
            .any(|(i, d)| i != change.drive - 1 && d.holds().is_some_and(same));
    if elsewhere {
        return Err(format!(
            "{} is already attached to this VM",
            image.display()
        ));
    }
    Ok((drive.id.clone(), real))
}

/// Carry `change` out on the running worker.
pub fn change(change: &Change) -> Result<(), String> {
    let mut media = lock();
    let media = media
        .as_mut()
        .ok_or("this VM has no CD-ROM drive: add one in its Settings while it is shut down")?;
    let (id, file) = plan(media, change)?;
    if change.image.is_none() {
        std::fs::File::create(&file)
            .map_err(|e| format!("making the empty disc {}: {e}", file.display()))?;
    }
    crate::forward::worker_request(
        &Endpoint::Path(media.socket.clone()),
        &format!("change {id} {}", file.display()),
    )
    .map_err(|e| format!("{e:#}"))?;
    media.drives[change.drive - 1].changed = Some(change.image.as_ref().map(|_| file.clone()));
    match &change.image {
        Some(_) => log::info!(
            "media: CD-ROM drive {} now holds {}",
            change.drive,
            file.display()
        ),
        None => log::info!("media: CD-ROM drive {} was ejected", change.drive),
    }
    Ok(())
}

/// Give the worker about to be spawned the discs the drives hold now, in place of the ones the
/// run began with.
pub fn on_spawn(args: &mut [OsString]) {
    let media = lock();
    let Some(media) = media.as_ref() else { return };
    for drive in &media.drives {
        let Some(changed) = &drive.changed else {
            continue;
        };
        let booted = OsString::from(format!("{}:ro", drive.booted.display()));
        let now = changed.as_deref().unwrap_or(&media.empty);
        for i in 1..args.len() {
            if args[i - 1] == "--disk" && args[i] == booted {
                args[i] = format!("{}:ro", now.display()).into();
            }
        }
    }
}

/// Remove what the run left behind.
pub fn cleanup() {
    if let Some(media) = lock().take() {
        let _ = std::fs::remove_file(&media.socket);
        let _ = std::fs::remove_file(&media.empty);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("limina-media-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn media(dir: &Path) -> Media {
        let file = |name: &str| {
            let path = dir.join(name);
            std::fs::write(&path, [0u8; 4096]).unwrap();
            path.canonicalize().unwrap()
        };
        Media {
            socket: dir.join("media.sock"),
            empty: dir.join("media.empty"),
            disks: vec![file("root.raw")],
            drives: vec![
                Drive {
                    id: disk_id(1),
                    booted: file("a.iso"),
                    changed: None,
                },
                Drive {
                    id: disk_id(2),
                    booted: file("b.iso"),
                    changed: None,
                },
            ],
        }
    }

    #[test]
    fn a_change_is_read_with_the_spaces_of_its_path() {
        assert_eq!(
            Change::parse("2 insert /isos/my disc.iso"),
            Ok(Change {
                drive: 2,
                image: Some("/isos/my disc.iso".into())
            })
        );
        let eject = Change {
            drive: 1,
            image: None,
        };
        assert_eq!(Change::parse("1 eject"), Ok(eject.clone()));
        assert_eq!(
            Change::parse(eject.to_line().strip_prefix("cdrom ").unwrap()),
            Ok(eject)
        );
        for bad in ["", "1", "0 eject", "x eject", "1 insert", "1 swap /a.iso"] {
            assert!(Change::parse(bad).is_err(), "{bad:?} was taken");
        }
    }

    #[test]
    fn a_drive_takes_an_image_no_other_device_holds() {
        let dir = scratch("plan");
        let media = media(&dir);
        let c = dir.join("c.iso");
        std::fs::write(&c, [0u8; 4096]).unwrap();
        let ask = |drive, image: Option<&Path>| {
            plan(
                &media,
                &Change {
                    drive,
                    image: image.map(Path::to_path_buf),
                },
            )
        };
        assert_eq!(
            ask(2, Some(&c)),
            Ok((disk_id(2), c.canonicalize().unwrap()))
        );
        assert_eq!(ask(1, None), Ok((disk_id(1), media.empty.clone())));
        // Its own disc again is a change like any other; another device's image is not.
        assert!(ask(1, Some(&media.drives[0].booted)).is_ok());
        for taken in [&media.drives[1].booted, &media.disks[0]] {
            let refused = ask(1, Some(taken)).unwrap_err();
            assert!(refused.contains("already attached"), "{refused}");
        }
        assert!(ask(3, None).unwrap_err().contains("no CD-ROM drive 3"));
        assert!(
            ask(1, Some(Path::new("c.iso")))
                .unwrap_err()
                .contains("full path")
        );
        assert!(ask(1, Some(&dir.join("missing.iso"))).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_next_worker_gets_the_discs_the_drives_hold_now() {
        let dir = scratch("spawn");
        let mut held = media(&dir);
        let (a, b) = (held.drives[0].booted.clone(), held.drives[1].booted.clone());
        let root = held.disks[0].clone();
        held.drives[0].changed = Some(None);
        held.drives[1].changed = Some(Some("/isos/c.iso".into()));
        let empty = held.empty.clone();
        *lock() = Some(held);
        let mut args: Vec<OsString> = [
            "--disk".to_string(),
            root.display().to_string(),
            "--disk".into(),
            format!("{}:ro", a.display()),
            "--disk".into(),
            format!("{}:ro", b.display()),
        ]
        .map(OsString::from)
        .to_vec();
        on_spawn(&mut args);
        assert_eq!(
            report(),
            ["cdrom 1 empty".to_string(), "cdrom 2 /isos/c.iso".into()]
        );
        *lock() = None;
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(args[1], OsString::from(root.display().to_string()));
        assert_eq!(args[3], OsString::from(format!("{}:ro", empty.display())));
        assert_eq!(args[5], OsString::from("/isos/c.iso:ro"));
    }
}
