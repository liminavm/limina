// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! What the Disks section shows: one row per drive, and the scale its size sliders use.
//!
//! Everything here is decided from the VM's definition, the edits waiting in the window and the
//! files on this Mac, with no AppKit in it, so it is tested as it is. `disks_view` draws it.
//!
//! Sizes are binary (a "GB" here is 2³⁰ bytes), as `vm.toml` and the guest count them.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use super::settings::{DiskView, NewDisk, cdrom_problem, gb};
use crate::vmlib::bundle::VmBundle;
use crate::vmlib::disk_image::{self, Kind};
use crate::vmlib::schema::DiskFormat;
use crate::vmlib::start_order;

pub const GB: u64 = 1 << 30;

/// The picture a row carries for what its drive is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Picture {
    /// A disk kept in the VM's own folder.
    Disk,
    /// A disk image kept somewhere else on this Mac.
    Linked,
    Cd,
    /// A disk Save makes.
    New,
    /// A disk or CD whose file is not there.
    Missing(Missing),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Missing {
    Disk,
    Cd,
}

/// How the words beside a drive's name read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    /// Something Save will do.
    Pending,
    /// Something wrong with the drive as it is.
    Bad,
    /// That the VM starts from this one.
    First,
}

/// What a row's button does; the number is the place of its disk, added disk or CD-ROM drive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Act {
    Grow(usize),
    Detach(usize),
    Keep(usize),
    Remove(usize),
    Change(usize),
    Eject(usize),
}

impl Act {
    pub fn title(self) -> &'static str {
        match self {
            Act::Grow(_) => "Grow",
            Act::Detach(_) => "Detach",
            Act::Keep(_) => "Keep",
            Act::Remove(_) => "Remove",
            Act::Change(_) => "Change",
            Act::Eject(_) => "Eject",
        }
    }

    pub fn place(self) -> usize {
        match self {
            Act::Grow(i)
            | Act::Detach(i)
            | Act::Keep(i)
            | Act::Remove(i)
            | Act::Change(i)
            | Act::Eject(i) => i,
        }
    }
}

/// A disk's bar: how wide it is beside the VM's largest disk, and how much of it is filled.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Bar {
    /// Of the room a bar has, 0..=1.
    pub width: f64,
    /// Of the bar, 0..=1: what the image takes on this Mac.
    pub filled: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    pub picture: Picture,
    pub name: String,
    pub note: Option<(String, Tone)>,
    pub bar: Option<Bar>,
    pub detail: String,
    pub acts: Vec<Act>,
    /// Where the file is on this Mac, for the row's tooltip.
    pub path: PathBuf,
    /// What the start order knows the drive by: its path as `vm.toml` writes it.
    pub key: PathBuf,
    /// Whether the row can be moved one place up, and one down.
    pub up: bool,
    pub down: bool,
}

/// The VM's drives as the window holds them: its disks as they were when it opened, and the
/// edits Save would make.
pub struct Drives<'a> {
    pub bundle: &'a VmBundle,
    pub disks: &'a [DiskView],
    /// Each disk's size as [`super::settings::Form::disk_sizes`] carries it.
    pub sizes: &'a [String],
    pub detached: &'a [bool],
    pub added: &'a [NewDisk],
    pub cdroms: &'a [PathBuf],
    /// The order the VM starts its drives in, by [`Row::key`]; a drive it leaves out follows
    /// those it names.
    pub order: &'a [PathBuf],
    /// What was found at each path that is not one of `disks`.
    pub seen: &'a Seen,
}

/// An image as it was found, and the format it was read as.
type Looked = (Option<DiskFormat>, Option<disk_image::Image>);

/// What the list found at the paths it had to look at: a CD-ROM's image, and an image Save
/// would attach. Each is looked at once and remembered until [`Seen::forget`], so that drawing
/// the list again, which every keystroke in the window does, opens no file. A path on a network
/// volume that has gone away can take a long time to answer.
#[derive(Default)]
pub struct Seen {
    cds: RefCell<HashMap<PathBuf, Option<&'static str>>>,
    /// By path, with the format it was read as.
    images: RefCell<HashMap<PathBuf, Looked>>,
}

impl Seen {
    /// What is wrong with the CD-ROM image at `path`, as [`cdrom_problem`] says it.
    fn cd(&self, bundle: &VmBundle, path: &Path) -> Option<&'static str> {
        *self
            .cds
            .borrow_mut()
            .entry(path.to_path_buf())
            .or_insert_with(|| cdrom_problem(bundle, path))
    }

    /// The image at `path`, if it is one.
    fn image(&self, path: &Path, format: Option<DiskFormat>) -> Option<disk_image::Image> {
        let mut images = self.images.borrow_mut();
        match images.get(path) {
            Some((as_format, image)) if *as_format == format => *image,
            _ => {
                let image = disk_image::inspect(path, format).ok();
                images.insert(path.to_path_buf(), (format, image));
                image
            }
        }
    }

    /// Look again at everything: the window was opened, reverted or saved.
    pub fn forget(&self) {
        self.cds.borrow_mut().clear();
        self.images.borrow_mut().clear();
    }
}

/// The disk images a bundle holds, each as a path inside it: what "Keep Disks" moves out before
/// the bundle goes to the Trash. `named` is every disk the VM's definition names, none when it
/// could not be read. After those the definition keeps in the bundle come the other files in
/// its `disks` folder, by name: a disk detached in Settings stays there, attached to nothing,
/// and is as much the user's data as the ones still attached.
pub fn images_in_bundle(bundle: &VmBundle, named: &[PathBuf]) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = named.iter().filter(|p| !p.is_absolute()).cloned().collect();
    let is_named = |file: &Path| out.iter().any(|p| bundle.resolve_path(p) == file);
    let mut loose: Vec<PathBuf> = std::fs::read_dir(bundle.path.join("disks"))
        .into_iter()
        .flatten()
        .flatten()
        // A file of its own, not a link to one elsewhere, and not one being written.
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
        .filter(|e| !is_named(&e.path()))
        .map(|e| Path::new("disks").join(e.file_name()))
        .collect();
    loose.sort();
    out.extend(loose);
    out
}

/// The rows, in the order the VM tries them at start. `disks_open` and `cdroms_open` say whether
/// each kind can be changed now (not while the VM runs or is suspended); a row that cannot be
/// changed has no buttons, and the order can be changed only when both can.
pub fn rows(d: &Drives, disks_open: bool, cdroms_open: bool) -> Vec<Row> {
    let unordered = unordered_rows(d, disks_open, cdroms_open);
    let keyed: Vec<(usize, &Path)> = unordered
        .iter()
        .enumerate()
        .map(|(i, row)| (i, row.key.as_path()))
        .collect();
    let places = start_order::ordered(&keyed, d.order);
    let mut rows: Vec<Row> = places.iter().map(|i| unordered[*i].clone()).collect();
    let (count, movable) = (rows.len(), disks_open && cdroms_open);
    for (i, row) in rows.iter_mut().enumerate() {
        row.up = movable && i > 0;
        row.down = movable && i + 1 < count;
    }
    // Said only where there is an order to speak of, and nothing more pressing to say.
    if let Some(first) = rows.first_mut()
        && count > 1
        && first.note.is_none()
    {
        first.note = Some(("Starts first".to_string(), Tone::First));
    }
    rows
}

/// The keys of `keys` with the one at `from` moved to place `to`.
pub fn moved(keys: &[PathBuf], from: usize, to: usize) -> Vec<PathBuf> {
    let mut keys = keys.to_vec();
    if from < keys.len() && to < keys.len() {
        let key = keys.remove(from);
        keys.insert(to, key);
    }
    keys
}

/// The place a row dragged from place `from` takes when let go `y` points below the top of a
/// list of `count` rows, each `pitch` tall: it goes into the gap nearest to `y`.
pub fn drop_place(y: f64, pitch: f64, count: usize, from: usize) -> usize {
    if count == 0 || pitch <= 0.0 {
        return 0;
    }
    let gap = (y / pitch).round().clamp(0.0, count as f64) as usize;
    // The gaps on either side of the row itself leave it where it is.
    let place = if gap > from { gap - 1 } else { gap };
    place.min(count - 1)
}

/// The rows as `vm.toml` lists their drives: its disks, the disks Save adds, then its CD-ROM
/// drives.
fn unordered_rows(d: &Drives, disks_open: bool, cdroms_open: bool) -> Vec<Row> {
    let added: Vec<(&NewDisk, Option<disk_image::Image>)> = d
        .added
        .iter()
        .map(|n| match n {
            NewDisk::Existing { path, format } => (n, d.seen.image(path, *format)),
            NewDisk::Blank { .. } => (n, None),
        })
        .collect();
    let largest = d
        .disks
        .iter()
        .filter_map(|v| v.image)
        .chain(added.iter().filter_map(|(_, i)| *i))
        .map(|i| i.len)
        .max()
        .unwrap_or(0);
    let mut out = Vec::new();
    for (i, disk) in d.disks.iter().enumerate() {
        let gone = d.detached.get(i).copied().unwrap_or(false);
        let mut acts = Vec::new();
        if disks_open && !gone && disk.growable().is_ok() {
            acts.push(Act::Grow(i));
        }
        // The first disk is the one the VM starts from.
        if disks_open && i > 0 {
            acts.push(if gone { Act::Keep(i) } else { Act::Detach(i) });
        }
        let note = if gone {
            Some(("Detached when you save".to_string(), Tone::Pending))
        } else if disk.image.is_none() {
            Some(("File not found".to_string(), Tone::Bad))
        } else {
            grow_target(d.sizes.get(i), disk).map(|to| {
                (
                    format!("Grows to {} when you save", amount(to)),
                    Tone::Pending,
                )
            })
        };
        let mut row = image_row(d.bundle, &disk.path, disk.image, largest);
        if disk.ro && disk.image.is_some() {
            row.detail.push_str(" · Read-only");
        }
        out.push(Row {
            note,
            acts,
            key: disk.entry.clone(),
            ..row
        });
    }
    for (j, (new, image)) in added.iter().enumerate() {
        let acts = if disks_open {
            vec![Act::Remove(j)]
        } else {
            Vec::new()
        };
        out.push(match new {
            NewDisk::Blank { path, size } => Row {
                picture: Picture::New,
                name: stem(path),
                note: Some(("Made when you save".to_string(), Tone::Pending)),
                bar: None,
                detail: format!("New, {} · In this machine", amount(*size)),
                acts,
                path: d.bundle.resolve_path(path),
                key: path.clone(),
                up: false,
                down: false,
            },
            NewDisk::Existing { path, .. } => Row {
                note: Some(("Attached when you save".to_string(), Tone::Pending)),
                acts,
                key: path.clone(),
                ..image_row(d.bundle, path, *image, largest)
            },
        });
    }
    for (k, path) in d.cdroms.iter().enumerate() {
        let problem = d.seen.cd(d.bundle, path);
        let on_mac = d.bundle.resolve_path(path);
        out.push(Row {
            picture: match problem {
                Some(_) => Picture::Missing(Missing::Cd),
                None => Picture::Cd,
            },
            name: file_name(path),
            note: problem.map(|p| {
                let text = if p == "Not found" {
                    "File not found"
                } else {
                    p
                };
                (text.to_string(), Tone::Bad)
            }),
            bar: None,
            detail: format!("CD · {}", folder(&on_mac)),
            acts: if cdroms_open {
                vec![Act::Change(k), Act::Eject(k)]
            } else {
                Vec::new()
            },
            path: on_mac,
            key: path.clone(),
            up: false,
            down: false,
        });
    }
    out
}

/// The row of a disk image at `path` (as it is on this Mac), without its note and buttons.
fn image_row(
    bundle: &VmBundle,
    path: &Path,
    image: Option<disk_image::Image>,
    largest: u64,
) -> Row {
    let inside = path.starts_with(&bundle.path);
    let place = if inside {
        "In this machine".to_string()
    } else {
        format!("Linked from {}", folder(path))
    };
    let (picture, bar, detail) = match image {
        None => (Picture::Missing(Missing::Disk), None, place),
        Some(i) if i.kind == Kind::Device => (
            Picture::Linked,
            None,
            format!("A device · {}", path.display()),
        ),
        Some(i) => {
            let mut detail = format!("{} · {place}", used_of(i.allocated, i.len));
            if i.kind == Kind::Qcow2 {
                detail.push_str(" · qcow2");
            }
            let picture = if inside {
                Picture::Disk
            } else {
                Picture::Linked
            };
            (picture, Some(bar(i, largest)), detail)
        }
    };
    Row {
        picture,
        name: stem(path),
        note: None,
        bar,
        detail,
        acts: Vec::new(),
        path: path.to_path_buf(),
        key: path.to_path_buf(),
        up: false,
        down: false,
    }
}

/// The least of a bar's room a disk gets, so a small one beside a large one is still a bar.
const LEAST_BAR: f64 = 0.25;

fn bar(image: disk_image::Image, largest: u64) -> Bar {
    let share = |part: u64, whole: u64| match whole {
        0 => 0.0,
        _ => (part as f64 / whole as f64).clamp(0.0, 1.0),
    };
    Bar {
        width: share(image.len, largest).max(LEAST_BAR),
        filled: share(image.allocated, image.len),
    }
}

/// What disk `disk` grows to on Save, from its size as the window holds it: `None` when it was
/// left as it is, or is not a size bigger than the disk.
fn grow_target(size: Option<&String>, disk: &DiskView) -> Option<u64> {
    let (size, image) = (size?, disk.image?);
    if size.trim() == disk.size_text().trim() {
        return None;
    }
    disk_image::parse_size(size)
        .ok()
        .map(disk_image::round_up_mib)
        .filter(|to| *to > image.len)
}

/// A size as people read it: "40 GB", "1.5 GB", "320 MB".
pub fn amount(bytes: u64) -> String {
    if bytes >= GB {
        gb(bytes)
    } else {
        format!("{} MB", bytes >> 20)
    }
}

/// "12 of 40 GB": how much of a disk is filled, with the unit once when both share it.
pub fn used_of(used: u64, of: u64) -> String {
    let (u, o) = (amount(used), amount(of));
    match (u.strip_suffix(" GB"), o.ends_with(" GB")) {
        (Some(number), true) => format!("{number} of {o}"),
        _ => format!("{u} of {o}"),
    }
}

fn stem(path: &Path) -> String {
    path.file_stem()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

/// The name of the folder a file is in.
fn folder(path: &Path) -> String {
    path.parent()
        .and_then(Path::file_name)
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "this Mac".to_string())
}

/// A whole number of GB as typed in a field that shows "GB" beside it: digits, more than
/// none, and not so many that the bytes overflow.
pub fn whole_gb(typed: &str) -> Option<u64> {
    let n: u64 = typed.trim().parse().ok()?;
    (n > 0 && n.checked_mul(GB).is_some()).then_some(n)
}

/// The sizes a size slider stops at, in GB: `least`, `most`, and between them the usual sizes
/// (16, 32, 64 and doubling, into terabytes where there is room). One too close to either end
/// to be told from it is left out. Empty when there is no room to choose in.
pub fn size_stops(least: u64, most: u64) -> Vec<u64> {
    if most <= least {
        return Vec::new();
    }
    let mut stops = vec![least];
    let mut usual: u64 = 16;
    while usual < most {
        if usual > least
            && usual.saturating_mul(4) >= least.saturating_mul(5)
            && usual.saturating_mul(5) <= most.saturating_mul(4)
        {
            stops.push(usual);
        }
        usual = usual.saturating_mul(2);
    }
    stops.push(most);
    stops
}

/// The size at slider position `pos`, which runs from 0 to `stops.len() - 1`: each stop is one
/// step from the next, and the sizes between two stops are spread evenly between them.
pub fn stop_value(stops: &[u64], pos: f64) -> u64 {
    let (Some(&first), Some(&last)) = (stops.first(), stops.last()) else {
        return 0;
    };
    if pos <= 0.0 {
        return first;
    }
    let below = pos.floor() as usize;
    if below + 1 >= stops.len() {
        return last;
    }
    let (a, b) = (stops[below], stops[below + 1]);
    a + ((pos - below as f64) * (b - a) as f64).round() as u64
}

/// Where the slider stands for `size` GB: the inverse of [`stop_value`], held to its ends.
pub fn stop_pos(stops: &[u64], size: u64) -> f64 {
    let (Some(&first), Some(&last)) = (stops.first(), stops.last()) else {
        return 0.0;
    };
    if size <= first {
        return 0.0;
    }
    if size >= last {
        return (stops.len() - 1) as f64;
    }
    let below = stops.iter().rposition(|s| *s <= size).unwrap_or(0);
    let (a, b) = (stops[below], stops[below + 1]);
    below as f64 + (size - a) as f64 / (b - a) as f64
}

/// The whole GB a disk of `len` bytes may grow to with `free` bytes left on its volume: from
/// the size it is (rounded down, which is where the slider leaves it as it is) to all the room.
pub fn grow_range(len: u64, free: u64) -> (u64, u64) {
    (len / GB, len.saturating_add(free) / GB)
}

/// What the sheet for a new disk opens at, with room for `most` GB: 32, or half the room when
/// that is less than twice as much.
pub fn new_start(most: u64) -> u64 {
    if most >= 64 { 32 } else { (most / 2).max(1) }
}

/// What a new size sheet opens at: half as big again when growing, held to the room there is.
pub fn grow_start(least: u64, most: u64) -> u64 {
    (least + least.div_ceil(2)).clamp((least + 1).min(most), most)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bundle(name: &str) -> VmBundle {
        let lib = std::env::temp_dir().join(format!("limina-drives-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&lib);
        let bundle = VmBundle::new(lib.join("Rows.liminavm"));
        std::fs::create_dir_all(bundle.path.join("disks")).unwrap();
        bundle
    }

    /// A sparse raw image of `len` bytes with `filled` bytes written at its start.
    fn image(path: &Path, len: u64, filled: usize) -> DiskView {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, vec![7u8; filled]).unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_len(len)
            .unwrap();
        view(path)
    }

    fn view(path: &Path) -> DiskView {
        DiskView {
            path: path.to_path_buf(),
            shown: path.display().to_string(),
            entry: path.to_path_buf(),
            ro: false,
            image: disk_image::inspect(path, None).ok(),
        }
    }

    #[test]
    fn each_drive_is_a_row_in_the_order_the_vm_tries_them() {
        let b = bundle("order");
        let elsewhere = b.path.parent().unwrap().join("Pictures");
        let disks = [
            image(&b.path.join("disks/root.raw"), 40 * GB, 1 << 20),
            image(&elsewhere.join("photos.raw"), 20 * GB, 0),
        ];
        let iso = elsewhere.join("Fedora-Server-45.iso");
        std::fs::write(&iso, b"cd").unwrap();
        let sizes: Vec<String> = disks.iter().map(DiskView::size_text).collect();
        let added = [NewDisk::Blank {
            path: "disks/data.raw".into(),
            size: 32 * GB,
        }];
        let drives = Drives {
            bundle: &b,
            disks: &disks,
            sizes: &sizes,
            detached: &[false, false],
            added: &added,
            cdroms: &[iso.clone(), "gone.iso".into()],
            seen: &Seen::default(),
            order: &[],
        };
        let rows = rows(&drives, true, true);
        let names: Vec<&str> = rows.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(
            names,
            ["root", "photos", "data", "Fedora-Server-45.iso", "gone.iso"]
        );
        // The disk the VM starts from grows and is never detached; the others can be.
        assert_eq!(rows[0].picture, Picture::Disk);
        assert_eq!(rows[0].acts, [Act::Grow(0)]);
        assert!(
            rows[0].detail.ends_with("of 40 GB · In this machine"),
            "{}",
            rows[0].detail
        );
        assert_eq!(rows[0].bar.unwrap().width, 1.0);
        assert_eq!(rows[1].picture, Picture::Linked);
        assert_eq!(rows[1].acts, [Act::Grow(1), Act::Detach(1)]);
        assert!(
            rows[1].detail.ends_with("Linked from Pictures"),
            "{}",
            rows[1].detail
        );
        assert_eq!(rows[1].bar.unwrap().width, 0.5);
        assert_eq!(rows[2].picture, Picture::New);
        assert_eq!(rows[2].detail, "New, 32 GB · In this machine");
        assert_eq!(rows[2].acts, [Act::Remove(0)]);
        assert_eq!(rows[3].picture, Picture::Cd);
        assert_eq!(rows[3].detail, "CD · Pictures");
        assert_eq!(rows[3].acts, [Act::Change(0), Act::Eject(0)]);
        assert_eq!(rows[3].note, None);
        assert_eq!(rows[4].picture, Picture::Missing(Missing::Cd));
        assert_eq!(rows[4].note, Some(("File not found".into(), Tone::Bad)));
    }

    /// Three drives that are there: two disks and a CD, known to the order as `root`, `photos`
    /// and `cd`.
    fn three(name: &str) -> (VmBundle, Vec<DiskView>, PathBuf) {
        let b = bundle(name);
        let mut disks = vec![
            image(&b.path.join("disks/root.raw"), 40 * GB, 0),
            image(&b.path.join("disks/photos.raw"), 20 * GB, 0),
        ];
        disks[0].entry = "root".into();
        disks[1].entry = "photos".into();
        let iso = b.path.join("cd");
        std::fs::write(&iso, b"cd").unwrap();
        (b, disks, iso)
    }

    #[test]
    fn the_rows_follow_the_start_order_and_the_first_says_so() {
        let (b, disks, iso) = three("startorder");
        let sizes: Vec<String> = disks.iter().map(DiskView::size_text).collect();
        let cdroms = [iso.clone()];
        let named = |order: &[PathBuf], open: bool| {
            rows(
                &Drives {
                    seen: &Seen::default(),
                    bundle: &b,
                    disks: &disks,
                    sizes: &sizes,
                    detached: &[false, false],
                    added: &[],
                    cdroms: &cdroms,
                    order,
                },
                open,
                open,
            )
        };
        // No order: the disks, then the CD.
        let usual = named(&[], true);
        let keys: Vec<&Path> = usual.iter().map(|r| r.key.as_path()).collect();
        assert_eq!(
            keys,
            [Path::new("root"), Path::new("photos"), iso.as_path()]
        );
        assert_eq!(usual[0].note, Some(("Starts first".into(), Tone::First)));
        assert_eq!(usual[1].note, None);
        // Each can move where there is somewhere to move to.
        let moves: Vec<(bool, bool)> = usual.iter().map(|r| (r.up, r.down)).collect();
        assert_eq!(moves, [(false, true), (true, true), (true, false)]);

        // The CD first: it is the one that says so, and the buttons stay with their drives.
        let cd_first = named(std::slice::from_ref(&iso), true);
        let names: Vec<&str> = cd_first.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["cd", "root", "photos"]);
        assert_eq!(cd_first[0].note, Some(("Starts first".into(), Tone::First)));
        assert_eq!(cd_first[0].acts, [Act::Change(0), Act::Eject(0)]);
        assert_eq!(cd_first[1].acts, [Act::Grow(0)]);
        assert_eq!(cd_first[2].acts, [Act::Grow(1), Act::Detach(1)]);

        // A VM that cannot be changed shows its order and cannot have it moved.
        let locked = named(std::slice::from_ref(&iso), false);
        assert_eq!(locked[0].name, "cd");
        assert!(locked.iter().all(|r| !r.up && !r.down));
    }

    #[test]
    fn the_first_row_says_what_is_wrong_with_it_before_that_it_starts_first() {
        let (b, disks, _) = three("firstbad");
        let sizes: Vec<String> = disks.iter().map(DiskView::size_text).collect();
        let cdroms = [PathBuf::from("/nowhere/gone.iso")];
        let rows = rows(
            &Drives {
                seen: &Seen::default(),
                bundle: &b,
                disks: &disks,
                sizes: &sizes,
                detached: &[false, false],
                added: &[],
                cdroms: &cdroms,
                order: &cdroms,
            },
            true,
            true,
        );
        assert_eq!(rows[0].note, Some(("File not found".into(), Tone::Bad)));
        // With one drive there is no order to speak of.
        let one = super::rows(
            &Drives {
                seen: &Seen::default(),
                bundle: &b,
                disks: &disks[..1],
                sizes: &sizes[..1],
                detached: &[false],
                added: &[],
                cdroms: &[],
                order: &[],
            },
            true,
            true,
        );
        assert_eq!(one[0].note, None);
        assert!(!one[0].up && !one[0].down);
    }

    #[test]
    fn a_row_moves_to_the_place_it_is_given() {
        let keys: Vec<PathBuf> = ["a", "b", "c"].iter().map(PathBuf::from).collect();
        let names = |keys: Vec<PathBuf>| -> Vec<String> {
            keys.iter().map(|k| k.display().to_string()).collect()
        };
        assert_eq!(names(moved(&keys, 2, 0)), ["c", "a", "b"]);
        assert_eq!(names(moved(&keys, 0, 1)), ["b", "a", "c"]);
        assert_eq!(names(moved(&keys, 0, 2)), ["b", "c", "a"]);
        // A place that is not in the list moves nothing.
        assert_eq!(names(moved(&keys, 0, 3)), ["a", "b", "c"]);
        assert_eq!(names(moved(&keys, 5, 0)), ["a", "b", "c"]);
    }

    #[test]
    fn a_dragged_row_lands_in_the_gap_nearest_to_where_it_is_let_go() {
        // Three rows, each 69 points from the next.
        let at = |y: f64, from: usize| drop_place(y, 69.0, 3, from);
        // The last row, let go at the very top, becomes the first.
        assert_eq!(at(2.0, 2), 0);
        // Let go just past the middle of the second row, it goes under it: second of three.
        assert_eq!(at(110.0, 0), 1);
        // Either gap beside the row itself leaves it where it is.
        assert_eq!(at(60.0, 1), 1);
        assert_eq!(at(140.0, 1), 1);
        // Below the list is the last place, above it the first.
        assert_eq!(at(900.0, 0), 2);
        assert_eq!(at(-50.0, 2), 0);
        // A list with nothing in it has nowhere to go.
        assert_eq!(drop_place(10.0, 69.0, 0, 0), 0);
    }

    #[test]
    fn drawing_the_list_again_does_not_look_at_the_files_again() {
        let b = bundle("seen");
        let iso = b.path.join("f.iso");
        let extra = b.path.join("extra.raw");
        std::fs::write(&iso, b"cd").unwrap();
        std::fs::write(&extra, vec![0u8; 4096]).unwrap();
        let added = [NewDisk::Existing {
            path: extra.clone(),
            format: None,
        }];
        let cdroms = [iso.clone()];
        let seen = Seen::default();
        let notes = || -> Vec<(Picture, Option<Bar>)> {
            rows(
                &Drives {
                    order: &[],
                    bundle: &b,
                    disks: &[],
                    sizes: &[],
                    detached: &[],
                    added: &added,
                    cdroms: &cdroms,
                    seen: &seen,
                },
                true,
                true,
            )
            .iter()
            .map(|r| (r.picture, r.bar))
            .collect()
        };
        let first = notes();
        assert_eq!(first[0].0, Picture::Disk);
        assert_eq!(first[1].0, Picture::Cd);
        // Both files go away. The list as drawn again has not looked: a volume that stopped
        // answering would otherwise hold the window at every keystroke.
        std::fs::remove_file(&iso).unwrap();
        std::fs::remove_file(&extra).unwrap();
        assert_eq!(notes(), first);
        // Opening, reverting and saving look again.
        seen.forget();
        let again = notes();
        assert_eq!(again[0].0, Picture::Missing(Missing::Disk));
        assert_eq!(again[1].0, Picture::Missing(Missing::Cd));
    }

    #[test]
    fn keeping_the_disks_keeps_one_that_was_detached_too() {
        let b = bundle("kept");
        let disks = b.path.join("disks");
        std::fs::create_dir_all(&disks).unwrap();
        for name in ["root.raw", "data.raw", ".data.raw.tmp"] {
            std::fs::write(disks.join(name), b"x").unwrap();
        }
        std::fs::create_dir_all(disks.join("folder")).unwrap();
        std::os::unix::fs::symlink("/etc/hosts", disks.join("link.raw")).unwrap();
        // The definition names `root`, and a disk kept elsewhere. `data` was detached in
        // Settings, which leaves its file where it was.
        let named: Vec<PathBuf> = ["disks/root.raw", "/elsewhere/big.raw"]
            .iter()
            .map(PathBuf::from)
            .collect();
        let names = |named: &[PathBuf]| -> Vec<String> {
            images_in_bundle(&b, named)
                .iter()
                .map(|p| p.display().to_string())
                .collect()
        };
        assert_eq!(names(&named), ["disks/root.raw", "disks/data.raw"]);
        // A definition that cannot be read still has its disks.
        assert_eq!(names(&[]), ["disks/data.raw", "disks/root.raw"]);
    }

    #[test]
    fn a_row_says_what_save_will_do_to_its_disk() {
        let b = bundle("pending");
        let disks = [
            image(&b.path.join("disks/root.raw"), 40 * GB, 0),
            image(&b.path.join("disks/data.raw"), 8 * GB, 0),
            view(&b.path.join("disks/lost.raw")),
        ];
        let drives = Drives {
            bundle: &b,
            disks: &disks,
            sizes: &["60G".into(), "8G".into(), String::new()],
            detached: &[false, true, false],
            added: &[],
            cdroms: &[],
            seen: &Seen::default(),
            order: &[],
        };
        let rows = rows(&drives, true, true);
        assert_eq!(
            rows[0].note,
            Some(("Grows to 60 GB when you save".into(), Tone::Pending))
        );
        // A detached disk is kept or let go, not grown.
        assert_eq!(
            rows[1].note,
            Some(("Detached when you save".into(), Tone::Pending))
        );
        assert_eq!(rows[1].acts, [Act::Keep(1)]);
        // One whose file is gone can only be detached.
        assert_eq!(rows[2].picture, Picture::Missing(Missing::Disk));
        assert_eq!(rows[2].note, Some(("File not found".into(), Tone::Bad)));
        assert_eq!(rows[2].acts, [Act::Detach(2)]);
        assert_eq!(rows[2].bar, None);
    }

    #[test]
    fn a_vm_that_runs_or_is_suspended_has_rows_without_buttons() {
        let b = bundle("locked");
        let disks = [image(&b.path.join("disks/root.raw"), 4 * GB, 0)];
        let drives = Drives {
            bundle: &b,
            disks: &disks,
            sizes: &["4G".into()],
            detached: &[false],
            added: &[],
            cdroms: &["a.iso".into()],
            seen: &Seen::default(),
            order: &[],
        };
        assert!(
            rows(&drives, false, false)
                .iter()
                .all(|r| r.acts.is_empty())
        );
        // Each kind by its own rule.
        let mixed = rows(&drives, false, true);
        assert!(mixed[0].acts.is_empty());
        assert_eq!(mixed[1].acts, [Act::Change(0), Act::Eject(0)]);
    }

    #[test]
    fn a_qcow2_image_and_a_read_only_disk_say_so() {
        let b = bundle("kinds");
        let path = b.path.join("disks/big.qcow2");
        let mut header = vec![0u8; 512];
        header[..4].copy_from_slice(b"QFI\xfb");
        header[4..8].copy_from_slice(&3u32.to_be_bytes());
        header[24..32].copy_from_slice(&(64 * GB).to_be_bytes());
        std::fs::write(&path, &header).unwrap();
        let mut ro = image(&b.path.join("disks/ro.raw"), 2 * GB, 0);
        ro.ro = true;
        let disks = [view(&path), ro];
        let drives = Drives {
            bundle: &b,
            disks: &disks,
            sizes: &[String::new(), String::new()],
            detached: &[false, false],
            added: &[],
            cdroms: &[],
            seen: &Seen::default(),
            order: &[],
        };
        let rows = rows(&drives, true, true);
        // The size of the disk it holds, not of the file: it reads 64 GB, and is not grown here.
        assert!(rows[0].detail.contains("of 64 GB") && rows[0].detail.ends_with("· qcow2"));
        assert!(rows[0].acts.is_empty());
        assert!(
            rows[1].detail.ends_with("· Read-only"),
            "{}",
            rows[1].detail
        );
        assert_eq!(rows[1].acts, [Act::Detach(1)]);
    }

    #[test]
    fn sizes_read_the_way_people_say_them() {
        assert_eq!(amount(40 * GB), "40 GB");
        assert_eq!(amount(320 << 20), "320 MB");
        assert_eq!(used_of(12 * GB, 40 * GB), "12 of 40 GB");
        assert_eq!(used_of(193 << 10, 64 * GB), "0 MB of 64 GB");
    }

    #[test]
    fn a_typed_size_is_whole_gigabytes() {
        // The field shows its unit, so "32" is 32 GB and never 32 bytes.
        assert_eq!(whole_gb("32"), Some(32));
        assert_eq!(whole_gb(" 2048 "), Some(2048));
        for not in ["", "0", "32G", "1.5", "-4", "lots", "99999999999999999999"] {
            assert_eq!(whole_gb(not), None, "{not:?}");
        }
        assert_eq!(whole_gb(&(u64::MAX / GB + 1).to_string()), None);
    }

    #[test]
    fn a_slider_stops_at_the_usual_sizes_between_its_ends() {
        assert_eq!(size_stops(1, 288), [1, 16, 32, 64, 128, 288]);
        // Into terabytes where there is room.
        assert_eq!(
            size_stops(1, 3000),
            [1, 16, 32, 64, 128, 256, 512, 1024, 2048, 3000]
        );
        // Growing a 40 GB disk: nothing below it, and nothing crowding either end.
        assert_eq!(size_stops(40, 328), [40, 64, 128, 256, 328]);
        assert_eq!(size_stops(60, 70), [60, 70]);
        assert_eq!(size_stops(15, 130), [15, 32, 64, 130]);
        // No room, no slider.
        assert!(size_stops(40, 40).is_empty());
        assert!(size_stops(40, 12).is_empty());
    }

    #[test]
    fn a_slider_position_and_a_size_turn_into_each_other() {
        let stops = size_stops(1, 288);
        assert_eq!(stop_value(&stops, 0.0), 1);
        assert_eq!(stop_value(&stops, 2.0), 32);
        assert_eq!(stop_value(&stops, 2.5), 48);
        assert_eq!(stop_value(&stops, 5.0), 288);
        assert_eq!(stop_value(&stops, 9.0), 288);
        assert_eq!(stop_value(&stops, -1.0), 1);
        // Every size in range is reached again from where the slider stands for it.
        for size in 1..=288 {
            assert_eq!(stop_value(&stops, stop_pos(&stops, size)), size);
        }
        assert_eq!(stop_pos(&stops, 0), 0.0);
        assert_eq!(stop_pos(&stops, 5000), 5.0);
        assert_eq!(stop_value(&[], 1.0), 0);
        assert_eq!(stop_pos(&[], 4), 0.0);
    }

    #[test]
    fn growing_starts_at_the_disk_and_ends_at_the_room_there_is() {
        assert_eq!(grow_range(40 * GB, 288 * GB), (40, 328));
        // A disk that is not whole GB: the left end leaves it as it is.
        assert_eq!(grow_range(5 * GB / 2, GB), (2, 3));
        assert_eq!(grow_start(40, 328), 60);
        assert_eq!(grow_start(40, 45), 45);
        assert_eq!(grow_start(2, 3), 3);
        assert_eq!(grow_start(1, 500), 2);
        // A new disk: 32 GB where that leaves as much again, else half of what there is.
        assert_eq!(new_start(288), 32);
        assert_eq!(new_start(64), 32);
        assert_eq!(new_start(40), 20);
        assert_eq!(new_start(1), 1);
    }
}
