// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! `state.toml` — mutable per-VM machine state, kept OUT of the user-editable
//! `vm.toml` (a window drag must never rewrite config, and a state save must never
//! race a user's editor). Lives at the bundle root so it travels with a
//! Finder-copied bundle, unlike NSUserDefaults frame autosave. Deliberately
//! disposable: missing or corrupt state is `None`, never an error — deleting the
//! file just forgets the window placement.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct VmState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<WindowState>,
    /// Present iff the VM was suspended (M9.2): the guest was snapshotted to `snapshot` and the
    /// process torn down. STATUS ONLY (what `limina ls` / the control center show): the resume
    /// decision is made from the snapshot file's presence at worker spawn, not from this record
    /// (`supervisor::take_pending_resume`, which also clears this when it consumes the snapshot —
    /// or reconciles a stale record whose snapshot is gone). Absent for a normally-stopped or
    /// running VM.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suspended: Option<Suspended>,
    /// Which guest connector each host panel owns, as `[panel_key, slot]` pairs.
    ///
    /// A compositor identifies a monitor by connector name *and* vendor/product/serial, and the
    /// connector name is the scanout index — so a panel that lands on a different slot next run
    /// is a different monitor to the guest, with its own remembered arrangement. Keeping the
    /// assignment is what makes a panel the same monitor tomorrow as it was today.
    ///
    /// Keys go through i64 for TOML's signed integers, like `fullscreen_display`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub display_slots: Vec<(i64, u32)>,
    /// Host panels the user has switched off in the Displays menu, as panel keys.
    ///
    /// Keyed on the panel and not the connector because that is what was switched off — a
    /// display, not a slot. It also has to outlive the assignment: a panel that is unplugged has
    /// no slot to carry the decision, and would otherwise come back switched on.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub display_disabled: Vec<i64>,
    /// The Displays menu's "Use Other Screens When Fullscreen": fullscreen lights up every
    /// attached panel instead of taking only the window's own. Off by default — one screen is
    /// what fullscreen means until the user asks for more.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fullscreen_all_displays: bool,
    /// The Input menu's "Modifier Normalization" switch.
    ///
    /// `Option` rather than `bool` because its default is **on**, so absent has to mean "never
    /// touched" and not "off" — a VM that has never seen the menu must keep taking its answer
    /// from `[input] normalize_modifiers`. Once the menu moves it, this wins: the menu is the
    /// later and more specific instruction.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modifier_normalize: Option<bool>,
    /// The Input menu's "Three-Finger Gestures in the VM" switch. Default on, so absent means
    /// never touched, as with [`Self::modifier_normalize`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub three_finger_gestures: Option<bool>,
    /// The Input menu's "Guest-Controlled Pointer" switch. Default off. It took over the "Raw
    /// Trackpad While Captured" switch, whose saved choice it reads.
    #[serde(
        default,
        alias = "raw_trackpad",
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub guest_pointer: bool,
    /// The Input menu's "Taps and Clicks with Two or More Fingers in the VM" switch. Default
    /// on, so absent means never touched.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guest_taps: Option<bool>,
    /// The Input menu's "Tap-and-Drag in the VM" switch. Default on, so absent means never
    /// touched.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tap_drag: Option<bool>,
    /// Whether the guest has bound a virtio-mem device (`crate::elastic_mem`): its boots then
    /// take RAM at the VM's minimum and plug the rest. `None` until a boot has shown it, and
    /// again after one that ran long without binding it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub virtio_mem: Option<bool>,
    /// Whether the guest's kernel takes free page reporting safely (`crate::page_reporting`),
    /// from the kernel release its agent last named. `None` until an agent has answered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page_reporting: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct WindowState {
    /// NSWindow frame in screen points, Cocoa bottom-left origin: `[x, y, w, h]`.
    ///
    /// Always the last **windowed** frame, even when the VM exits fullscreen-mode: it is what
    /// leaving fullscreen restores to, so a fullscreen exit must not overwrite it with a
    /// screen-sized rectangle.
    pub frame: [f64; 4],
    /// Content size in points — the guest resolution dynamic mode boots back into.
    /// Stored directly so restore needs no style-mask metrics math.
    pub content: (u32, u32),
    /// The VM was **fullscreen** when it last stopped (or was suspended), and should come back
    /// that way. Separate from [`Self::frame`] because the two answer different questions:
    /// where the window goes, and whether it then goes fullscreen.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fullscreen: bool,
    /// Stable identity of the display it was fullscreen on — `hostdisplay`'s vendor/model/serial
    /// hash, **not** a `CGDirectDisplayID`. Display ids are reassigned across reboots and
    /// hotplugs, which is the exact situation this record exists to survive.
    ///
    /// Absent (or no longer attached) restores fullscreen on the main display: "was fullscreen"
    /// is the stronger memory and the display is best-effort, so undocking never silently leaves
    /// the VM windowed.
    ///
    /// Persisted through i64 (`u64_bits_as_i64`): TOML integers are i64 and the identity key is
    /// a full-width hash, so a key with bit 63 set would otherwise make the whole state save
    /// fail — fullscreen placement silently never persisted on affected displays.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "u64_bits_as_i64"
    )]
    pub fullscreen_display: Option<u64>,
}

/// Bit-preserving u64 ↔ i64 bridge for TOML, which has no unsigned integers. Keys already
/// saved by older builds were necessarily ≤ `i64::MAX` and load unchanged.
mod u64_bits_as_i64 {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S: Serializer>(v: &Option<u64>, s: S) -> Result<S::Ok, S::Error> {
        v.map(|k| k as i64).serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u64>, D::Error> {
        Ok(Option::<i64>::deserialize(d)?.map(|k| k as u64))
    }
}

/// A durable "this VM is suspended" record (M9.2). See [`VmState::suspended`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Suspended {
    /// The snapshot file the worker wrote (the bundle's `run/snapshot.bin`).
    pub snapshot: PathBuf,
    /// The stage-2 granule the guest was saved under. A resume under a coarser one cannot
    /// express the layout the guest already built (`vmlib::preflight` refuses it). `None` in a
    /// record written before the granule was recorded: nothing is known, so nothing is refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ipa_granule: Option<super::schema::IpaGranule>,
    /// Whether the guest was saved with EL2 (nested virtualization). A guest's own hypervisor
    /// lives in EL2 registers, so the resume must give it EL2 again, and one saved without it
    /// cannot be handed EL2 mid-run: the resume follows this, whatever `hardware.nested_virt`
    /// says now. `None` in a record written before it was kept, when no managed VM ran nested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nested_virt: Option<bool>,
    /// Whether the guest was saved with the Metal-level GPU transport offered. Its contexts and
    /// arenas are in the snapshot's virtio-gpu state, which a worker without the transport cannot
    /// take: the resume follows this, whatever `display.metal_transport` says now. `None` in a
    /// record written before it was kept, when no managed VM offered the transport.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_metal: Option<bool>,
    /// The machine the guest was saved on. Its kernel took ACPI or a device tree at boot and keeps
    /// what it took, so the resume follows this, whatever `hardware.machine` says now. `None` in
    /// a record written before it was kept, when every managed VM ran on a device tree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<super::schema::Machine>,
    /// How the guest's memory was laid out (`crate::elastic_mem`). Its memory map is part of
    /// the snapshot, so the resume follows this, whatever has been learned since. `None` in a
    /// record written before it was kept, when every VM took all its RAM up front.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mem_layout: Option<crate::elastic_mem::MemLayout>,
    /// Whether the guest was offered free page reporting (`crate::page_reporting`). It negotiated
    /// the balloon's features before it was saved, so the resume follows this, whatever has been
    /// learned since. `None` in a record written before it was kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page_reporting: Option<bool>,
    /// The guest's disks as the suspend left them, in order. The guest carries on with what it had
    /// of them in memory, and writes that over whatever is there. `None` in a record written before
    /// it was kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disks: Option<Vec<SavedDisk>>,
}

/// A disk of a suspended guest: enough to tell that it is the same one and that nothing has written
/// to it since. No path and no inode, since a machine's folder can be moved and copied.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedDisk {
    pub size: u64,
    /// When it was last written, in Unix seconds.
    pub modified: i64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ro: bool,
}

impl SavedDisk {
    /// The disk at `path` as it is now.
    pub fn of(path: &Path, ro: bool) -> std::io::Result<SavedDisk> {
        use std::os::unix::fs::MetadataExt;
        let m = std::fs::metadata(path)?;
        // A device's node says nothing about what is on it, and a restart or a replug makes a new
        // one. All that can be told is that it is still a device.
        if !m.is_file() {
            return Ok(SavedDisk {
                size: 0,
                modified: 0,
                ro,
            });
        }
        Ok(SavedDisk {
            size: m.len(),
            modified: m.mtime(),
            ro,
        })
    }

    /// How `now` differs, for a person. The time is compared to two seconds, which is as fine as a
    /// copy through an exFAT disk keeps it.
    pub fn change(&self, now: &SavedDisk) -> Option<&'static str> {
        if self.size != now.size {
            Some("has another size")
        } else if self.modified.abs_diff(now.modified) > 2 {
            Some("was written to")
        } else if self.ro != now.ro {
            Some("was made read-only or writable")
        } else {
            None
        }
    }
}

/// Load the state file. Missing, unreadable, or corrupt → `None` (state is
/// disposable; the caller falls back to first-boot behavior).
pub fn load(path: &Path) -> Option<VmState> {
    let text = std::fs::read_to_string(path).ok()?;
    toml::from_str(&text).ok()
}

/// Change one thing in the file and leave the rest of it alone: read, change and write as one step,
/// under a lock that every saver takes, in this process or another. The session monitor, the
/// window's save threads and the learners each save at moments of their own. Nothing is written
/// when nothing changed.
fn change(path: &Path, with: impl FnOnce(&mut VmState)) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    let lock = std::fs::File::create(path.with_extension("toml.lock"))?;
    // SAFETY: a valid fd, held until the end of this function.
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let was = match std::fs::read_to_string(path) {
        Ok(text) => match toml::from_str::<VmState>(&text) {
            Ok(state) => Some(state),
            Err(e) => {
                // A newer limina's, or damaged. Saving over it would lose the rest of it.
                let aside = path.with_extension("toml.unreadable");
                log::warn!(
                    "{} cannot be read ({e}); keeping it as {} and starting a new one",
                    path.display(),
                    aside.display()
                );
                std::fs::rename(path, &aside)?;
                None
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    let mut state = was.clone().unwrap_or_default();
    with(&mut state);
    if was.unwrap_or_default() == state {
        return Ok(());
    }
    save(path, &state)
}

/// Load-modify-save the `[suspended]` record while preserving every other field (window
/// placement). Passing `Some(..)` marks the VM suspended (worker exited 126); `None` clears it
/// (consumed on restore, or a normal stop). A missing/corrupt file starts from `VmState::default`.
pub fn set_suspended(path: &Path, suspended: Option<Suspended>) -> std::io::Result<()> {
    change(path, |s| s.suspended = suspended)
}

/// Merge-save the window placement, leaving everything else alone.
pub fn set_window(path: &Path, window: Option<WindowState>) -> std::io::Result<()> {
    change(path, |s| s.window = window)
}

/// Merge-save the panel→connector assignment, leaving the window placement and any
/// `[suspended]` record alone. Same merge discipline as [`set_window`], for the same reason.
pub fn set_display_slots(path: &Path, slots: Vec<(i64, u32)>) -> std::io::Result<()> {
    change(path, |s| s.display_slots = slots)
}

/// Merge-save the set of switched-off displays, leaving everything else alone.
pub fn set_display_disabled(path: &Path, disabled: Vec<i64>) -> std::io::Result<()> {
    change(path, |s| s.display_disabled = disabled)
}

/// Merge-save the fullscreen-uses-other-screens switch, leaving everything else alone.
pub fn set_fullscreen_all_displays(path: &Path, on: bool) -> std::io::Result<()> {
    change(path, |s| s.fullscreen_all_displays = on)
}

/// Merge-save the modifier-normalization switch, leaving everything else alone.
pub fn set_modifier_normalize(path: &Path, on: bool) -> std::io::Result<()> {
    change(path, |s| s.modifier_normalize = Some(on))
}

/// Merge-save the three-finger gestures switch, leaving everything else alone.
pub fn set_three_finger_gestures(path: &Path, on: bool) -> std::io::Result<()> {
    change(path, |s| s.three_finger_gestures = Some(on))
}

/// Merge-save the guest-controlled pointer switch, leaving everything else alone.
pub fn set_guest_pointer(path: &Path, on: bool) -> std::io::Result<()> {
    change(path, |s| s.guest_pointer = on)
}

/// Merge-save the guest-taps switch, leaving everything else alone.
pub fn set_guest_taps(path: &Path, on: bool) -> std::io::Result<()> {
    change(path, |s| s.guest_taps = Some(on))
}

/// Merge-save the tap-and-drag switch, leaving everything else alone.
pub fn set_tap_drag(path: &Path, on: bool) -> std::io::Result<()> {
    change(path, |s| s.tap_drag = Some(on))
}

/// Merge-save what was learned of the guest's virtio-mem driver, leaving everything else alone.
pub fn set_virtio_mem(path: &Path, bound: Option<bool>) -> std::io::Result<()> {
    change(path, |s| s.virtio_mem = bound)
}

/// Merge-save whether the guest's kernel takes free page reporting, leaving everything else alone.
pub fn set_page_reporting(path: &Path, safe: Option<bool>) -> std::io::Result<()> {
    change(path, |s| s.page_reporting = safe)
}

/// Write the whole file, atomically. [`change`] is what a saver calls. Best-effort at the call
/// sites: losing a window placement is not worth failing anything.
fn save(path: &Path, state: &VmState) -> std::io::Result<()> {
    let text = format!(
        "# limina per-VM machine state — safe to delete.\n{}",
        toml::to_string_pretty(state).map_err(std::io::Error::other)?
    );
    let tmp = path.with_extension("toml.tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "limina-state-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A device node's time is the node's own, so it must not read as a disk written to.
    #[test]
    fn a_device_is_not_compared_by_its_node() {
        let device = SavedDisk::of(Path::new("/dev/null"), false).unwrap();
        assert_eq!((device.size, device.modified), (0, 0));
        let file = SavedDisk::of(&std::env::current_exe().unwrap(), false).unwrap();
        assert!(device.change(&file).is_some());
    }

    #[test]
    fn round_trips_and_cleans_the_tmp_file() {
        let dir = scratch("roundtrip");
        let path = dir.join("state.toml");
        let state = VmState {
            window: Some(WindowState {
                frame: [100.0, 200.0, 1280.0, 828.0],
                content: (1280, 800),
                fullscreen: true,
                fullscreen_display: Some(0x1234_5678_9abc_def0),
            }),
            suspended: None,
            display_slots: vec![(0x1111, 0), (0x2222, 1)],
            display_disabled: Vec::new(),
            fullscreen_all_displays: true,
            modifier_normalize: None,
            three_finger_gestures: None,
            guest_pointer: false,
            guest_taps: None,
            tap_drag: None,
            virtio_mem: None,
            page_reporting: None,
        };
        save(&path, &state).unwrap();
        assert_eq!(load(&path), Some(state));
        assert!(!dir.join("state.toml.tmp").exists(), "tmp file cleaned");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn round_trips_a_top_bit_identity_key() {
        // The display identity_key is an FNV-1a-derived u64 — bit 63 is a coin flip. TOML
        // integers are i64, so a key > i64::MAX must still save (bit-preserved through i64),
        // or fullscreen placement silently never persists on affected displays.
        let dir = scratch("topbit");
        let path = dir.join("state.toml");
        let state = VmState {
            window: Some(WindowState {
                frame: [0.0, 0.0, 1512.0, 982.0],
                content: (1512, 982),
                fullscreen: true,
                fullscreen_display: Some(0x9abc_def0_1234_5678),
            }),
            suspended: None,
            display_slots: Vec::new(),
            display_disabled: Vec::new(),
            fullscreen_all_displays: false,
            modifier_normalize: None,
            three_finger_gestures: None,
            guest_pointer: false,
            guest_taps: None,
            tap_drag: None,
            virtio_mem: None,
            page_reporting: None,
        };
        save(&path, &state).expect("a top-bit identity key must be persistable");
        assert_eq!(load(&path), Some(state));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_dogfood_record_parses_with_its_identity_key_intact() {
        // Verbatim from a dogfood state.toml, from a session where a fullscreen VM kept
        // restoring on the internal display. The suspicion was another silent type
        // mis-serialization (the frame/content class); it was not — the key survives byte for
        // byte and decomposes into a sane panel (serial 0x3704f790, product 0xf13b, 60 Hz), so
        // the fault was downstream, in which SCREEN the window was then placed on. Keep this
        // pinned: it is cheap, and it stops the next reader from re-litigating the file format.
        let dir = scratch("dogfood");
        let path = dir.join("state.toml");
        std::fs::write(
            &path,
            "# limina per-VM machine state — safe to delete.\n\
             [window]\n\
             frame = [\n    3840.0,\n    919.0,\n    2048.0,\n    1286.0,\n]\n\
             content = [\n    2048,\n    1286,\n]\n\
             fullscreen = true\n\
             fullscreen_display = 3964565773887406140\n",
        )
        .unwrap();
        let win = load(&path).expect("the record parses").window.unwrap();
        assert_eq!(win.frame, [3840.0, 919.0, 2048.0, 1286.0]);
        assert_eq!(win.content, (2048, 1286));
        assert!(win.fullscreen);
        let key = win.fullscreen_display.expect("identity key preserved");
        assert_eq!(key, 3_964_565_773_887_406_140);
        // A key written by the older layout, which folded the refresh into the low 16 bits
        // (`serial << 32 | product << 16 | refresh`). It still round-trips bit-for-bit, which is
        // all this test is about. It no longer *matches* a live display — the current layout
        // leaves those bits zero, since refresh is a mode property and not part of a panel's
        // identity — so such a record falls through to the frame/main-display path and re-saves
        // in the new layout on the next fullscreen. It can never mis-match: a live key has zeros
        // exactly where this one carries 60.
        assert_eq!(
            key & 0xffff,
            60,
            "the old layout's refresh field, preserved"
        );
        assert_eq!((key >> 16) & 0xffff, 0xf13b, "product code");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn set_suspended_preserves_window_and_round_trips() {
        let dir = scratch("suspended");
        let path = dir.join("state.toml");
        let win = WindowState {
            frame: [10.0, 20.0, 640.0, 480.0],
            content: (640, 480),
            fullscreen: false,
            fullscreen_display: None,
        };
        save(
            &path,
            &VmState {
                window: Some(win),
                suspended: None,
                display_slots: Vec::new(),
                display_disabled: Vec::new(),
                fullscreen_all_displays: false,
                modifier_normalize: None,
                three_finger_gestures: None,
                guest_pointer: false,
                guest_taps: None,
                tap_drag: None,
                virtio_mem: None,
                page_reporting: None,
            },
        )
        .unwrap();
        // Mark suspended — the window placement must survive.
        let snap = std::path::PathBuf::from("/tmp/snap.bin");
        set_suspended(
            &path,
            Some(Suspended {
                snapshot: snap.clone(),
                ipa_granule: None,
                nested_virt: None,
                gpu_metal: None,
                machine: None,
                mem_layout: None,
                page_reporting: None,
                disks: None,
            }),
        )
        .unwrap();
        let loaded = load(&path).unwrap();
        assert_eq!(loaded.window, Some(win), "window preserved across suspend");
        assert_eq!(
            loaded.suspended,
            Some(Suspended {
                snapshot: snap,
                ipa_granule: None,
                nested_virt: None,
                gpu_metal: None,
                machine: None,
                mem_layout: None,
                page_reporting: None,
                disks: None,
            })
        );
        // Clear it — window still preserved.
        set_suspended(&path, None).unwrap();
        let cleared = load(&path).unwrap();
        assert_eq!(cleared.window, Some(win));
        assert_eq!(cleared.suspended, None);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_top_bit_panel_key_survives_the_slot_assignment_round_trip() {
        // Same hazard as `fullscreen_display`: panel keys are full-width hashes and TOML has no
        // unsigned integers, so a key with bit 63 set must be bit-preserved through i64 or the
        // whole state save fails and the assignment silently never persists.
        let dir = scratch("slotkeys");
        let path = dir.join("state.toml");
        let slots = vec![(0x9abc_def0_1234_5678_u64 as i64, 1), (7, 0)];
        set_display_slots(&path, slots.clone()).expect("a top-bit panel key must be persistable");
        assert_eq!(load(&path).unwrap().display_slots, slots);
    }

    #[test]
    fn the_switched_off_displays_survive_the_round_trip_beside_the_assignment() {
        // Same top-bit hazard as the assignment, and the two must not overwrite each other:
        // they are saved from the same tick by two separate merge-saves.
        let dir = scratch("displayoff");
        let path = dir.join("state.toml");
        let disabled = vec![0x9abc_def0_1234_5678_u64 as i64, 7];
        set_display_slots(&path, vec![(7, 1)]).unwrap();
        set_display_disabled(&path, disabled.clone()).unwrap();
        let back = load(&path).unwrap();
        assert_eq!(back.display_disabled, disabled);
        assert_eq!(back.display_slots, vec![(7, 1)]);
    }

    #[test]
    fn the_fullscreen_all_displays_switch_merges_beside_the_display_state() {
        // Saved from the same render-timer tick as the assignment and the switched-off set —
        // three separate merge-saves that must not clobber each other. Absent means off.
        let dir = scratch("fsall");
        let path = dir.join("state.toml");
        set_display_slots(&path, vec![(7, 1)]).unwrap();
        set_fullscreen_all_displays(&path, true).unwrap();
        let back = load(&path).unwrap();
        assert!(back.fullscreen_all_displays);
        assert_eq!(back.display_slots, vec![(7, 1)]);
        set_fullscreen_all_displays(&path, false).unwrap();
        let back = load(&path).unwrap();
        assert!(!back.fullscreen_all_displays, "off must persist as off");
        assert_eq!(back.display_slots, vec![(7, 1)]);
    }

    #[test]
    fn the_modifier_normalization_switch_remembers_off_and_absence() {
        // The switch defaults ON, so "absent" cannot mean "off" — absent has to stay absent, or
        // a VM nobody has touched would come back with normalization disabled.
        let dir = scratch("modnorm");
        let path = dir.join("state.toml");
        set_display_slots(&path, vec![(7, 1)]).unwrap();
        assert_eq!(
            load(&path).unwrap().modifier_normalize,
            None,
            "untouched must stay untouched, not become false"
        );
        set_modifier_normalize(&path, false).unwrap();
        let back = load(&path).unwrap();
        assert_eq!(back.modifier_normalize, Some(false), "off must persist");
        assert_eq!(back.display_slots, vec![(7, 1)], "merged, not clobbered");
        set_modifier_normalize(&path, true).unwrap();
        assert_eq!(load(&path).unwrap().modifier_normalize, Some(true));
    }

    #[test]
    fn the_guest_pointer_switch_remembers_on() {
        let dir = scratch("guestpointer");
        let path = dir.join("state.toml");
        set_display_slots(&path, vec![(7, 1)]).unwrap();
        assert!(!load(&path).unwrap().guest_pointer);
        set_guest_pointer(&path, true).unwrap();
        let back = load(&path).unwrap();
        assert!(back.guest_pointer, "on must persist");
        assert_eq!(back.display_slots, vec![(7, 1)], "merged, not clobbered");
        set_guest_pointer(&path, false).unwrap();
        assert!(!load(&path).unwrap().guest_pointer);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_saved_raw_trackpad_choice_carries_over_to_the_guest_pointer() {
        let dir = scratch("rawtrackpad");
        let path = dir.join("state.toml");
        std::fs::write(&path, "raw_trackpad = true\n").unwrap();
        assert!(load(&path).unwrap().guest_pointer);
        // Any merge-save rewrites the file.
        set_tap_drag(&path, false).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("guest_pointer = true") && !text.contains("raw_trackpad"),
            "saved under its new name: {text}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_guest_taps_and_tap_drag_switches_remember_off_and_absence() {
        let dir = scratch("guesttaps");
        let path = dir.join("state.toml");
        set_display_slots(&path, vec![(7, 1)]).unwrap();
        let back = load(&path).unwrap();
        assert_eq!((back.guest_taps, back.tap_drag), (None, None));
        set_guest_taps(&path, false).unwrap();
        set_tap_drag(&path, false).unwrap();
        let back = load(&path).unwrap();
        assert_eq!((back.guest_taps, back.tap_drag), (Some(false), Some(false)));
        assert_eq!(back.display_slots, vec![(7, 1)], "merged, not clobbered");
        set_guest_taps(&path, true).unwrap();
        assert_eq!(load(&path).unwrap().guest_taps, Some(true));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_three_finger_switch_remembers_off_and_absence() {
        let dir = scratch("threefinger");
        let path = dir.join("state.toml");
        set_display_slots(&path, vec![(7, 1)]).unwrap();
        assert_eq!(load(&path).unwrap().three_finger_gestures, None);
        set_three_finger_gestures(&path, false).unwrap();
        let back = load(&path).unwrap();
        assert_eq!(back.three_finger_gestures, Some(false), "off must persist");
        assert_eq!(back.display_slots, vec![(7, 1)], "merged, not clobbered");
        set_three_finger_gestures(&path, true).unwrap();
        assert_eq!(load(&path).unwrap().three_finger_gestures, Some(true));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn set_display_slots_preserves_the_window_placement() {
        let dir = scratch("slotmerge");
        let path = dir.join("state.toml");
        let win = WindowState {
            frame: [10.0, 20.0, 800.0, 600.0],
            content: (800, 600),
            fullscreen: false,
            fullscreen_display: None,
        };
        set_window(&path, Some(win)).unwrap();
        set_display_slots(&path, vec![(0x1111, 0)]).unwrap();
        let back = load(&path).unwrap();
        assert_eq!(
            back.window,
            Some(win),
            "a slot save must not clobber the frame"
        );
        assert_eq!(back.display_slots, vec![(0x1111, 0)]);
    }

    #[test]
    fn set_window_preserves_suspended() {
        // The windowed-suspend ordering: the monitor thread persists [suspended], then the
        // window's final state save runs. It must MERGE, not clobber (the M9.4-1a bug class).
        let dir = scratch("setwindow");
        let path = dir.join("state.toml");
        let snap = std::path::PathBuf::from("/tmp/snap.bin");
        set_suspended(
            &path,
            Some(Suspended {
                snapshot: snap.clone(),
                ipa_granule: None,
                nested_virt: None,
                gpu_metal: None,
                machine: None,
                mem_layout: None,
                page_reporting: None,
                disks: None,
            }),
        )
        .unwrap();
        let win = WindowState {
            frame: [1.0, 2.0, 800.0, 600.0],
            content: (800, 600),
            fullscreen: true,
            fullscreen_display: None,
        };
        set_window(&path, Some(win)).unwrap();
        let loaded = load(&path).unwrap();
        assert_eq!(
            loaded.suspended,
            Some(Suspended {
                snapshot: snap,
                ipa_granule: None,
                nested_virt: None,
                gpu_metal: None,
                machine: None,
                mem_layout: None,
                page_reporting: None,
                disks: None,
            }),
            "suspend record survives a window save"
        );
        assert_eq!(loaded.window, Some(win));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The granule rides the record so a resume can refuse a coarser one; a record from before
    /// it was kept must still load, as "unknown".
    #[test]
    fn the_suspend_record_keeps_its_granule_and_old_records_still_load() {
        use crate::vmlib::schema::IpaGranule;
        let dir = std::env::temp_dir().join(format!("limina-state-gran-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state.toml");
        let rec = Suspended {
            snapshot: PathBuf::from("/b/run/snapshot.bin"),
            ipa_granule: Some(IpaGranule::FourK),
            nested_virt: None,
            gpu_metal: None,
            machine: None,
            mem_layout: None,
            page_reporting: None,
            disks: None,
        };
        set_suspended(&path, Some(rec.clone())).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("ipa_granule = \"4k\""), "{text}");
        assert_eq!(load(&path).unwrap().suspended, Some(rec));

        std::fs::write(&path, "[suspended]\nsnapshot = \"/b/run/snapshot.bin\"\n").unwrap();
        assert_eq!(
            load(&path).unwrap().suspended.map(|s| s.ipa_granule),
            Some(None),
            "a record written before the granule was kept loads with it unknown"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_state_file_written_before_fullscreen_memory_still_loads() {
        // Every existing managed VM has one of these on disk. The new fields must default rather
        // than make the whole record unreadable — losing it would silently reset the window
        // placement of every VM on the machine at the first launch after an upgrade.
        let dir = scratch("compat");
        let path = dir.join("state.toml");
        std::fs::write(
            &path,
            "[window]\nframe = [10.0, 20.0, 1280.0, 828.0]\ncontent = [1280, 800]\n",
        )
        .unwrap();
        let win = load(&path).unwrap().window.unwrap();
        assert_eq!(win.frame, [10.0, 20.0, 1280.0, 828.0]);
        assert_eq!(win.content, (1280, 800));
        assert!(!win.fullscreen, "absent means windowed");
        assert_eq!(win.fullscreen_display, None);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_windowed_vm_writes_no_fullscreen_keys_at_all() {
        // `skip_serializing_if` keeps the common record identical to what shipped before, so a
        // downgrade reads it too and nobody is puzzled by `fullscreen = false` in every file.
        let dir = scratch("skip");
        let path = dir.join("state.toml");
        set_window(
            &path,
            Some(WindowState {
                frame: [0.0, 0.0, 800.0, 600.0],
                content: (800, 600),
                fullscreen: false,
                fullscreen_display: None,
            }),
        )
        .unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("fullscreen"), "got: {text}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn missing_or_corrupt_is_none() {
        let dir = scratch("corrupt");
        assert_eq!(load(&dir.join("state.toml")), None, "missing file");
        let path = dir.join("state.toml");
        std::fs::write(&path, "not [valid toml").unwrap();
        assert_eq!(load(&path), None, "corrupt file");
        // An empty-but-valid file is a state with no window section.
        std::fs::write(&path, "").unwrap();
        assert_eq!(load(&path), Some(VmState::default()));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The monitor, the window and the learner threads each save their own field, at any moment.
    #[test]
    fn savers_at_once_keep_each_others_fields() {
        let dir = scratch("at-once");
        let path = dir.join("state.toml");
        for round in 0..50u32 {
            let slots = vec![(i64::from(round) + 1, round)];
            std::thread::scope(|s| {
                s.spawn(|| set_display_slots(&path, slots.clone()).unwrap());
                s.spawn(|| set_virtio_mem(&path, Some(round % 2 == 0)).unwrap());
                s.spawn(|| set_page_reporting(&path, Some(round % 2 == 1)).unwrap());
            });
            let got = load(&path).expect("a readable file");
            assert_eq!(got.display_slots, slots, "round {round}");
            assert_eq!(got.virtio_mem, Some(round % 2 == 0), "round {round}");
            assert_eq!(got.page_reporting, Some(round % 2 == 1), "round {round}");
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A newer limina may have written a value this one cannot read: its file is set aside, not
    /// replaced by the one field being saved.
    #[test]
    fn a_file_that_cannot_be_read_is_set_aside() {
        let dir = scratch("unreadable");
        let path = dir.join("state.toml");
        std::fs::write(&path, "virtio_mem = \"later\"\n").unwrap();
        set_page_reporting(&path, Some(true)).unwrap();
        assert_eq!(load(&path).unwrap().page_reporting, Some(true));
        let aside = std::fs::read_to_string(dir.join("state.toml.unreadable")).unwrap();
        assert!(aside.contains("later"), "{aside}");
        std::fs::remove_dir_all(&dir).ok();
    }
}
