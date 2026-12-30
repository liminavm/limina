// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! What a machine reaches on this Mac outside its own bundle, and whether the user has agreed.
//!
//! A bundle can come from anyone, and its `vm.toml` can ask for any folder, any disk image and the
//! microphone. So a machine this Mac did not create asks before its first start, and again when it
//! reaches something new. Machines limina creates, and the changes its Settings make, are agreed to
//! by having been made there. `limina start` holds every start to this, whoever asked for it; the
//! control center asks in a window first.
//!
//! What was agreed to is kept outside the bundles, by the machine's uuid: a bundle cannot bring its
//! own approval.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Seek, SeekFrom};
use std::os::fd::AsRawFd;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use super::bundle::{self, VmBundle};
use super::schema::{NetMode, VmConfig};

/// One thing outside its bundle that a machine uses.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Reach {
    /// A shared folder.
    Folder {
        path: PathBuf,
        ro: bool,
    },
    /// A disk or CD image.
    Disk {
        path: PathBuf,
        ro: bool,
    },
    /// Another file it is given to read: what a disk image is based on, a firmware, a logo.
    File {
        path: PathBuf,
    },
    Microphone,
    /// Its network joins this Mac's, on this interface.
    Bridged {
        uplink: String,
    },
}

impl Reach {
    /// How it is written down once agreed to.
    fn key(&self) -> String {
        let mode = |ro: &bool| if *ro { "read" } else { "write" };
        match self {
            Reach::Folder { path, ro } => format!("folder {} {}", mode(ro), path.display()),
            Reach::Disk { path, ro } => format!("disk {} {}", mode(ro), path.display()),
            Reach::File { path } => format!("file {}", path.display()),
            Reach::Microphone => "microphone".into(),
            Reach::Bridged { uplink } => format!("bridged {uplink}"),
        }
    }

    /// Whether `agreed` covers it. Leave to write is leave to read.
    fn covered_by(&self, agreed: &BTreeSet<String>) -> bool {
        let writable = match self {
            Reach::Folder { path, ro: true } => Some(Reach::Folder {
                path: path.clone(),
                ro: false,
            }),
            Reach::Disk { path, ro: true } => Some(Reach::Disk {
                path: path.clone(),
                ro: false,
            }),
            _ => None,
        };
        agreed.contains(&self.key()) || writable.is_some_and(|w| agreed.contains(&w.key()))
    }

    /// What it is, and which one: "Folder", "~/Projects (read and write)".
    pub fn describe(&self) -> (&'static str, String) {
        let mode = |ro: &bool| if *ro { "read only" } else { "read and write" };
        match self {
            Reach::Folder { path, ro } => ("Folder", format!("{} ({})", shown(path), mode(ro))),
            Reach::Disk { path, ro } => ("Disk", format!("{} ({})", shown(path), mode(ro))),
            Reach::File { path } => ("File", format!("{} (read only)", shown(path))),
            Reach::Microphone => ("Microphone", "what this Mac hears".into()),
            Reach::Bridged { uplink } if uplink.is_empty() => {
                ("Network", "joins this Mac's own".into())
            }
            Reach::Bridged { uplink } => (
                "Network",
                format!("joins this Mac's own, on {}", plain(uplink)),
            ),
        }
    }
}

/// `path` as people write it, from the home folder, with nothing in it that could pass for more of
/// the question.
pub fn shown(path: &Path) -> String {
    let home = std::env::var_os("HOME").unwrap_or_default();
    plain(&match path.strip_prefix(&home) {
        Ok(rest) if !home.is_empty() && !rest.as_os_str().is_empty() => {
            format!("~/{}", rest.display())
        }
        _ => path.display().to_string(),
    })
}

/// `text` from a definition, on one line and in its own order: a control character could move the
/// terminal's cursor or start a line, and a direction mark turn a name around.
pub fn plain(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}' => {
                '\u{fffd}'
            }
            c if c.is_control() => '\u{fffd}',
            c => c,
        })
        .collect()
}

/// Everything the machine reaches outside its bundle. Looks at the files it names, so it can block
/// on a volume that has gone away.
pub fn reach(bundle: &VmBundle, cfg: &VmConfig) -> Vec<Reach> {
    let mut found = BTreeSet::new();
    for s in &cfg.shares {
        found.insert(Reach::Folder {
            path: real(&s.path),
            ro: s.ro,
        });
    }
    let images = (cfg.disks.iter().map(|d| (&d.path, d.ro)))
        .chain(cfg.cdroms.iter().map(|c| (&c.path, true)));
    for (path, ro) in images {
        let path = real(&bundle.resolve_path(path));
        for file in based_on(&path) {
            if outside(bundle, &file) {
                found.insert(Reach::File { path: file });
            }
        }
        if outside(bundle, &path) {
            found.insert(Reach::Disk { path, ro });
        }
    }
    for path in [&cfg.boot.firmware, &cfg.boot.logo].into_iter().flatten() {
        let path = real(&bundle.resolve_path(path));
        if outside(bundle, &path) {
            found.insert(Reach::File { path });
        }
    }
    if cfg.hardware.snd && cfg.hardware.mic {
        found.insert(Reach::Microphone);
    }
    if let Some(net) = cfg.network().filter(|n| n.mode == NetMode::Bridged) {
        found.insert(Reach::Bridged {
            uplink: net.uplink.clone().unwrap_or_default(),
        });
    }
    found.into_iter().collect()
}

/// Where `path` leads once every link in it is followed. One that is not there keeps its links but
/// not its "..", so that it cannot read as inside a folder it climbs out of.
fn real(path: &Path) -> PathBuf {
    if let Ok(p) = path.canonicalize() {
        return p;
    }
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

fn outside(bundle: &VmBundle, path: &Path) -> bool {
    !path.starts_with(real(&bundle.path)) && !path.starts_with(&bundle.path)
}

/// How long a chain of disk images is followed: longer than any real one.
const LONGEST_CHAIN: usize = 32;

/// The files a disk image is made of besides itself: a qcow2 image can name one it is based on, and
/// one that holds its data, and opening it opens them.
fn based_on(image: &Path) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = Vec::new();
    let mut next = vec![image.to_path_buf()];
    while let Some(image) = next.pop() {
        if found.len() >= LONGEST_CHAIN {
            break;
        }
        for name in qcow2_names(&image).unwrap_or_default() {
            let named = real(&image.parent().unwrap_or(Path::new("/")).join(name));
            if !found.contains(&named) {
                found.push(named.clone());
                next.push(named);
            }
        }
    }
    found
}

/// A file `image` can't be opened without besides itself, if it is a qcow2 image that names one.
pub fn named_file(image: &Path) -> Option<String> {
    qcow2_names(image)?.into_iter().next()
}

/// The files a qcow2 image's header names. `None` for anything else.
fn qcow2_names(image: &Path) -> Option<Vec<String>> {
    // Longer than the format lets a name be.
    const LONGEST_NAME: usize = 4096;
    const DATA_FILE_NAME: u32 = 0x4441_5441;
    // A pipe or a device would block, or do something, on being opened.
    if !std::fs::metadata(image).ok()?.is_file() {
        return None;
    }
    let mut file = std::fs::File::open(image).ok()?;
    let mut read_at = |at: u64, len: usize| -> Option<Vec<u8>> {
        let mut buf = vec![0u8; len];
        file.seek(SeekFrom::Start(at)).ok()?;
        file.read_exact(&mut buf).ok()?;
        Some(buf)
    };
    let u32_at = |b: &[u8], at: usize| {
        b.get(at..at + 4)
            .map(|b| u32::from_be_bytes(b.try_into().expect("four bytes")))
    };
    let head = read_at(0, 72)?;
    if head[..4] != *b"QFI\xfb" {
        return None;
    }
    let mut names = Vec::new();
    let mut name = |bytes: Option<Vec<u8>>| {
        if let Some(b) = bytes.filter(|b| !b.is_empty()) {
            names.push(String::from_utf8_lossy(&b).into_owned());
        }
    };
    let backing_at = u64::from_be_bytes(head[8..16].try_into().expect("eight bytes"));
    let backing_len = u32_at(&head, 16)? as usize;
    if backing_at != 0 && backing_len <= LONGEST_NAME {
        name(read_at(backing_at, backing_len));
    }
    // Version 3 says where its header ends; its extensions follow, each a type and a length, padded
    // to eight bytes, up to one of type 0.
    let version = u32_at(&head, 4)?;
    let mut at = match version {
        3.. => u64::from(u32_at(&read_at(100, 4)?, 0)?),
        _ => 72,
    };
    for _ in 0..64 {
        let Some(ext) = read_at(at, 8) else { break };
        let (kind, len) = (u32_at(&ext, 0)?, u32_at(&ext, 4)? as usize);
        if kind == 0 {
            break;
        }
        if kind == DATA_FILE_NAME && len <= LONGEST_NAME {
            name(read_at(at + 8, len));
        }
        at = at.checked_add(8 + (len as u64).next_multiple_of(8))?;
    }
    Some(names)
}

/// What to ask before a machine starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Question {
    pub bundle: VmBundle,
    pub name: String,
    /// Agreed to before, with less.
    pub known: bool,
    /// All it reaches, not only what is new.
    pub reach: Vec<Reach>,
    key: String,
}

impl Question {
    /// The first line: what is asked.
    pub fn title(&self) -> String {
        format!("Start “{}”?", self.name)
    }

    /// Why it is asked, and what the list under it is.
    pub fn text(&self) -> String {
        let why = if self.known {
            "This machine now reaches more of this Mac than you agreed to."
        } else {
            "This machine wasn't created on this Mac."
        };
        let list = if self.reach.is_empty() {
            "It doesn't ask to use anything else on this Mac."
        } else {
            "It asks to use:"
        };
        format!("{why} {list}")
    }

    /// The text and the list under it, for a terminal.
    pub fn listed(&self) -> String {
        let mut out = self.text();
        for (what, which) in self.reach.iter().map(Reach::describe) {
            out.push_str(&format!("\n    {what:<12}{which}"));
        }
        out
    }
}

/// A start refused because its question was never put to the user, in the words of the command
/// line. The control center takes the question out of it and asks.
#[derive(Debug)]
pub struct Unasked(pub Question);

impl std::fmt::Display for Unasked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} needs your agreement to start. {}\nStart it in a terminal to be asked, or with \
             --approve to agree.",
            self.0.name,
            self.0.listed()
        )
    }
}

impl std::error::Error for Unasked {}

/// Refuse a start that has something to ask first.
pub fn ensure_agreed(bundle: &VmBundle, cfg: &VmConfig) -> Result<()> {
    match question(bundle, cfg) {
        Some(q) => Err(Unasked(q).into()),
        None => Ok(()),
    }
}

/// What has to be asked before the machine starts, or `None` when all of it is agreed to. Blocks as
/// [`reach`] does.
pub fn question(bundle: &VmBundle, cfg: &VmConfig) -> Option<Question> {
    let store = Store::open().unwrap_or_else(|e| {
        // Asking again is the safe answer to not knowing.
        log::warn!("cannot read which machines were agreed to: {e:#}");
        Store::default()
    });
    let (key, reach) = (key(bundle, cfg), reach(bundle, cfg));
    let agreed = store.machines.get(&key);
    if agreed.is_some_and(|m| reach.iter().all(|r| r.covered_by(&m.reach))) {
        return None;
    }
    Some(Question {
        bundle: bundle.clone(),
        name: plain(&bundle.display_name(cfg)),
        known: agreed.is_some(),
        reach,
        key,
    })
}

/// The user agreed to what `question` listed, and to nothing it did not.
pub fn agree(question: &Question) -> Result<()> {
    Store::change(|s| s.add(&question.key, &question.reach))
}

/// The machine is limina's own making, or its own change: everything it reaches now was asked for.
pub fn made_here(bundle: &VmBundle, cfg: &VmConfig) -> Result<()> {
    let (key, reach) = (key(bundle, cfg), reach(bundle, cfg));
    Store::change(|s| s.add(&key, &reach))
}

/// Take the machines already in the library as agreed to, the first time the library is there to
/// read: they were started freely until now.
pub fn begin() -> Result<()> {
    if Store::read().is_ok_and(|s| s.library_taken) || library_away() {
        return Ok(());
    }
    Store::change(|_| {})
}

/// The library is on a volume that is not mounted.
fn library_away() -> bool {
    bundle::unmounted_volume(&bundle::library_dir(), bundle::is_mount_point).is_some()
}

/// The uuid, which a machine keeps when it is moved or renamed. One written without a uuid goes by
/// its place.
fn key(bundle: &VmBundle, cfg: &VmConfig) -> String {
    match cfg.identity.uuid.trim() {
        "" => real(&bundle.path).display().to_string(),
        uuid => uuid.to_string(),
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Store {
    /// The machines that were in the library before there was a record are in it.
    #[serde(default)]
    library_taken: bool,
    #[serde(default)]
    machines: BTreeMap<String, Machine>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Machine {
    #[serde(default)]
    reach: BTreeSet<String>,
}

impl Store {
    /// `$LIMINA_VM_LIBRARY` names a library of its own (tests, a portable setup), whose record goes
    /// with it. The user's is beside the host's settings.
    fn path() -> PathBuf {
        match std::env::var_os("LIMINA_VM_LIBRARY") {
            Some(lib) => PathBuf::from(lib).join(".approvals.toml"),
            // A test without a library of its own is not to write in the user's.
            None if cfg!(test) => std::env::temp_dir()
                .join(format!("limina-approvals-{}", std::process::id()))
                .join("approvals.toml"),
            None => bundle::app_support_dir().join("approvals.toml"),
        }
    }

    /// The record, with the machines in the library if they were never taken into it.
    fn open() -> Result<Store> {
        let mut store = Self::read()?;
        if !store.library_taken && !library_away() {
            for b in bundle::list().unwrap_or_default() {
                if let Ok(cfg) = b.load() {
                    store.add(&key(&b, &cfg), &reach(&b, &cfg));
                }
            }
            store.library_taken = true;
        }
        Ok(store)
    }

    fn read() -> Result<Store> {
        let path = Self::path();
        match std::fs::read_to_string(&path) {
            Ok(text) => {
                toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    fn add(&mut self, key: &str, reach: &[Reach]) {
        let machine = self.machines.entry(key.to_string()).or_default();
        machine.reach.extend(reach.iter().map(Reach::key));
    }

    /// Change the record, one process at a time.
    fn change(with: impl FnOnce(&mut Store)) -> Result<()> {
        let path = Self::path();
        let dir = path.parent().context("the record has a folder")?;
        // Never a library: it can be on a volume that is not mounted.
        bundle::ensure_volume_mounted(dir)?;
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        let lock_path = path.with_extension("lock");
        let lock = std::fs::File::create(&lock_path)
            .with_context(|| format!("creating {}", lock_path.display()))?;
        // SAFETY: a valid fd, held until the end of this function.
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(std::io::Error::last_os_error())
                .with_context(|| format!("locking {}", lock_path.display()));
        }
        let mut store = Self::open()?;
        with(&mut store);
        let text = toml::to_string_pretty(&store).context("writing the record")?;
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, text).with_context(|| format!("writing {}", tmp.display()))?;
        std::fs::rename(&tmp, &path).with_context(|| format!("writing {}", path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vmlib::bundle::tests::{basic_opts, env_lock, scratch_library};
    use crate::vmlib::import::create;
    use crate::vmlib::schema::{DiskEntry, ShareEntry};

    /// A library of its own, with a record already, so what is put in it by hand is new to it.
    struct Lib {
        dir: PathBuf,
        _env: std::sync::MutexGuard<'static, ()>,
    }

    impl Lib {
        fn new(tag: &str) -> Lib {
            let env = env_lock();
            let dir = scratch_library(tag).canonicalize().unwrap();
            unsafe { std::env::set_var("LIMINA_VM_LIBRARY", &dir) };
            begin().unwrap();
            Lib { dir, _env: env }
        }

        /// A machine someone else made, with `more` in its vm.toml.
        fn stranger(&self, more: &str) -> VmBundle {
            let b = VmBundle::new(self.dir.join("Stranger.liminavm"));
            std::fs::create_dir_all(b.disks_dir()).unwrap();
            let toml = format!(
                "config_version = 1\n[identity]\nuuid = \"aaaa-1\"\ncreated = \"2026-01-01T00:00:00Z\"\n\
                 [hardware]\ncpus = 2\nmemory = \"2G\"\n{more}"
            );
            std::fs::write(b.vm_toml(), toml).unwrap();
            b
        }
    }

    impl Drop for Lib {
        fn drop(&mut self) {
            unsafe { std::env::remove_var("LIMINA_VM_LIBRARY") };
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn ask(b: &VmBundle) -> Option<Question> {
        question(b, &b.load().unwrap())
    }

    fn qcow2(path: &Path, backing: &str, data: Option<&str>) {
        let mut img = vec![0u8; 1024];
        img[..4].copy_from_slice(b"QFI\xfb");
        img[4..8].copy_from_slice(&3u32.to_be_bytes());
        img[8..16].copy_from_slice(&512u64.to_be_bytes());
        img[16..20].copy_from_slice(&(backing.len() as u32).to_be_bytes());
        img[100..104].copy_from_slice(&104u32.to_be_bytes());
        // An extension to step over, of a length that needs padding.
        img[104..108].copy_from_slice(&0xe279_2acau32.to_be_bytes());
        img[108..112].copy_from_slice(&3u32.to_be_bytes());
        if let Some(d) = data {
            img[120..124].copy_from_slice(&0x4441_5441u32.to_be_bytes());
            img[124..128].copy_from_slice(&(d.len() as u32).to_be_bytes());
            img[128..128 + d.len()].copy_from_slice(d.as_bytes());
        }
        img[512..512 + backing.len()].copy_from_slice(backing.as_bytes());
        std::fs::write(path, img).unwrap();
    }

    #[test]
    fn a_machine_made_elsewhere_asks_once() {
        let lib = Lib::new("ask-once");
        let b = lib.stranger("");
        let q = ask(&b).expect("a stranger is asked about");
        assert!(!q.known);
        assert_eq!(q.reach, []);
        assert_eq!(
            q.text(),
            "This machine wasn't created on this Mac. \
             It doesn't ask to use anything else on this Mac."
        );
        agree(&q).unwrap();
        assert_eq!(ask(&b), None);
    }

    #[test]
    fn a_machine_made_here_does_not_ask() {
        let lib = Lib::new("made-here");
        let b = create(&basic_opts("Mine"), &lib.dir).unwrap();
        assert_eq!(ask(&b), None);
    }

    #[test]
    fn the_machines_already_in_the_library_do_not_ask() {
        let lib = Lib::new("already-there");
        // In this order: a test beside this one can write a record at any moment, and that has to
        // find the machine there already.
        let b = lib.stranger("[[share]]\npath = \"/usr/lib\"\n");
        std::fs::remove_file(Store::path()).unwrap();
        begin().unwrap();
        assert_eq!(ask(&b), None);
        // The record is there now, and one that comes later is new.
        std::fs::write(
            b.vm_toml(),
            std::fs::read_to_string(b.vm_toml())
                .unwrap()
                .replace("aaaa-1", "bbbb-2"),
        )
        .unwrap();
        begin().unwrap();
        assert!(ask(&b).is_some());
    }

    #[test]
    fn it_asks_again_only_for_something_new() {
        let lib = Lib::new("ask-again");
        let shared = |ro: bool| format!("[[share]]\npath = \"/usr/lib\"\nro = {ro}\n");
        let b = lib.stranger(&shared(true));
        agree(&ask(&b).unwrap()).unwrap();
        assert_eq!(ask(&b), None);
        lib.stranger(&shared(false));
        let q = ask(&b).expect("writing was not agreed to");
        assert!(q.known);
        agree(&q).unwrap();
        assert_eq!(ask(&b), None);
        // Less than was agreed to.
        lib.stranger(&shared(true));
        assert_eq!(ask(&b), None);
        lib.stranger("");
        assert_eq!(ask(&b), None);
        // With sound off there is no microphone to ask about.
        lib.stranger("mic = true\nsnd = false\n");
        assert_eq!(ask(&b), None);
        lib.stranger("mic = true\n");
        assert_eq!(ask(&b).unwrap().reach, [Reach::Microphone]);
    }

    #[test]
    fn agreeing_covers_what_was_listed_and_no_more() {
        let lib = Lib::new("as-listed");
        let b = lib.stranger("");
        let q = ask(&b).unwrap();
        // Changed while the question was up.
        lib.stranger("mic = true\n");
        agree(&q).unwrap();
        assert!(ask(&b).is_some());
    }

    #[test]
    fn a_change_saved_in_settings_is_agreed_to_with_the_machine_it_is_made_to() {
        let lib = Lib::new("settings");
        let save = |b: &VmBundle| {
            let was = b.load().unwrap();
            let mut cfg = was.clone();
            cfg.shares = vec![ShareEntry {
                name: None,
                path: "/usr/lib".into(),
                ro: false,
            }];
            b.save_changes(&was, &cfg).unwrap();
        };
        let mine = create(&basic_opts("Mine"), &lib.dir).unwrap();
        save(&mine);
        assert_eq!(ask(&mine), None);
        // Editing a stranger's machine is not agreeing to the rest of it.
        let b = lib.stranger("mic = true\n");
        save(&b);
        assert_eq!(ask(&b).unwrap().reach.len(), 2);
    }

    #[test]
    fn a_disk_is_judged_by_where_it_is() {
        let lib = Lib::new("disks");
        let away = lib.dir.join("away.raw");
        std::fs::write(&away, b"x").unwrap();
        let b = lib.stranger("");
        std::fs::write(b.disks_dir().join("root.raw"), b"x").unwrap();
        std::os::unix::fs::symlink(&away, b.disks_dir().join("link.raw")).unwrap();
        let reach_of = |path: &str| {
            let mut cfg = b.load().unwrap();
            cfg.disks = vec![DiskEntry {
                path: path.into(),
                ro: false,
                format: None,
            }];
            reach(&b, &cfg)
        };
        assert_eq!(reach_of("disks/root.raw"), []);
        let out = |path: PathBuf| vec![Reach::Disk { path, ro: false }];
        assert_eq!(reach_of("disks/link.raw"), out(away.clone()));
        assert_eq!(reach_of("../away.raw"), out(away.clone()));
        assert_eq!(reach_of(away.to_str().unwrap()), out(away));
        // Not there to follow.
        assert_eq!(
            reach_of("disks/../../gone.raw"),
            out(lib.dir.join("gone.raw"))
        );
    }

    #[test]
    fn the_files_an_image_is_made_of_are_reached_too() {
        let lib = Lib::new("qcow2");
        let secret = lib.dir.join("secret");
        std::fs::write(&secret, b"x").unwrap();
        let b = lib.stranger("[[disk]]\npath = \"disks/top.qcow2\"\n");
        let at = |n: &str| b.disks_dir().join(n);
        qcow2(&at("top.qcow2"), "middle.qcow2", None);
        qcow2(&at("middle.qcow2"), "../../secret", Some("/etc/hosts"));
        assert_eq!(
            reach(&b, &b.load().unwrap()),
            [
                Reach::File {
                    path: real(Path::new("/etc/hosts"))
                },
                Reach::File { path: secret },
            ]
        );
        // One that is based on itself ends.
        qcow2(&at("top.qcow2"), "top.qcow2", None);
        assert_eq!(reach(&b, &b.load().unwrap()), []);
    }

    #[test]
    fn what_a_definition_says_stays_on_its_line() {
        assert_eq!(
            plain("a\nb\u{1b}[2J\u{202e}c"),
            "a\u{fffd}b\u{fffd}[2J\u{fffd}c"
        );
        assert_eq!(plain("Área de Trabalho"), "Área de Trabalho");
    }

    #[test]
    fn a_record_that_cannot_be_read_asks() {
        let lib = Lib::new("spoiled");
        let b = create(&basic_opts("Mine"), &lib.dir).unwrap();
        std::fs::write(Store::path(), "not toml [").unwrap();
        let q = ask(&b).expect("not knowing is asking");
        assert!(agree(&q).is_err(), "what it held is not thrown away");
    }
}
