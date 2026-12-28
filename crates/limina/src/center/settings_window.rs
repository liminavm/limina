// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! A VM's Settings window: a sidebar of sections (General, Processors & Memory, Display,
//! Network, Disks, Security, Advanced) and, beside it, the selected section's settings, each with its
//! explanation written out underneath rather than behind a "?".
//!
//! One window per VM, opened from the control center and kept by it (the center holds the
//! only strong reference; AppKit's delegate and data-source links are weak). Nothing is written
//! until Save, Save checks the values the way the CLI does, every change applies the next time
//! the VM starts, and a TPM reset or a disk grown is only carried out by the Save that follows it. While the VM runs the window shows
//! the settings but does not let them change; the center tells it when that flips
//! ([`SettingsWindow::set_state`]).
//!
//! "Edited" is decided by comparing the `vm.toml` Save would write now with the one it would
//! have written when the window opened, so there is no per-control bookkeeping to forget.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSAlert, NSAlertFirstButtonReturn, NSAlertSecondButtonReturn, NSBackingStoreType, NSBox,
    NSBoxType, NSButton, NSColor, NSControl, NSControlStateValueOff, NSControlStateValueOn,
    NSControlTextEditingDelegate, NSFont, NSImage, NSImageView, NSLayoutAttribute,
    NSLayoutConstraint, NSModalResponseOK, NSOpenPanel, NSPopUpButton, NSScrollView, NSStackView,
    NSStackViewGravity, NSTableCellView, NSTableColumn, NSTableView, NSTableViewDataSource,
    NSTableViewDelegate, NSTableViewStyle, NSTextAlignment, NSTextField, NSTextFieldDelegate,
    NSUserInterfaceLayoutOrientation, NSView, NSWindow, NSWindowDelegate, NSWindowStyleMask,
};
use objc2_foundation::{
    NSArray, NSEdgeInsets, NSIndexSet, NSInteger, NSNotification, NSObject, NSObjectProtocol,
    NSPoint, NSRect, NSSize, NSString,
};

use super::model::VmRow;
use super::settings::{self as s, Caps, DiskView, Form, NewDisk, NicChoice};
use crate::vmlib::bundle::VmBundle;
use crate::vmlib::runtime::MachineState;
use crate::vmlib::schema::{DisplayResolution, VmConfig};

/// The sidebar's sections: title, SF symbol, and the line under the section's title.
const SECTIONS: [(&str, &str, &str); 7] = [
    ("General", "gearshape", "What this VM is called."),
    (
        "Processors & Memory",
        "cpu",
        "How much of this Mac the VM may use, and how readily it gives it back.",
    ),
    (
        "Display",
        "display",
        "How the guest's screen follows the window and the Mac's displays.",
    ),
    (
        "Network",
        "network",
        "How the guest reaches the network, and how you reach it.",
    ),
    (
        "Disks",
        "internaldrive",
        "The VM's disks and CD-ROM drives.",
    ),
    ("Security", "lock.shield", "The VM's virtual TPM."),
    (
        "Advanced",
        "wrench.and.screwdriver",
        "How the hardware is described to the guest.",
    ),
];
const GENERAL: usize = 0;
const PROCESSORS: usize = 1;
const DISPLAY: usize = 2;
const NETWORK: usize = 3;
const DISKS: usize = 4;
const SECURITY: usize = 5;
const ADVANCED: usize = 6;

const SIDEBAR_W: f64 = 200.0;
const LABEL_W: f64 = 130.0;
const HELP_W: f64 = 400.0;

/// The tag the Network popup's NAT item carries, so its action can tell it apart.
const NAT_TAG: isize = 1;

/// The controls, kept to read the form back and to enable/disable them as the VM's state and
/// the other controls change.
struct Controls {
    name: Retained<NSTextField>,
    colour: Retained<NSPopUpButton>,
    cpus: Retained<NSPopUpButton>,
    memory: Retained<NSTextField>,
    cpu_reclaim: Retained<NSPopUpButton>,
    reclaim: Retained<NSPopUpButton>,
    granule: Retained<NSPopUpButton>,
    display: Retained<NSPopUpButton>,
    resolution: Retained<NSPopUpButton>,
    notch: Retained<NSPopUpButton>,
    hold: Retained<NSPopUpButton>,
    metal: Retained<NSButton>,
    network: Retained<NSPopUpButton>,
    ssh: Retained<NSTextField>,
    tpm: Retained<NSButton>,
    tpm_reset: Retained<NSButton>,
    machine: Retained<NSPopUpButton>,
    nested: Retained<NSButton>,
    short_steps: Retained<NSButton>,
    /// The notes that say why a control is locked, shown only while it is.
    cpus_lock: Retained<NSTextField>,
    memory_lock: Retained<NSTextField>,
    granule_lock: Retained<NSTextField>,
    machine_lock: Retained<NSTextField>,
    network_lock: Retained<NSTextField>,
    tpm_lock: Retained<NSTextField>,
    nested_lock: Retained<NSTextField>,
    short_steps_lock: Retained<NSTextField>,
    display_lock: Retained<NSTextField>,
    /// Each disk's size, in `vm.toml` order, and the note that locks it.
    disk_sizes: Vec<Retained<NSTextField>>,
    disk_locks: Vec<Retained<NSTextField>>,
    /// Detach/Keep for each disk but the first, and the note a detached one shows.
    disk_detach: Vec<Option<Retained<NSButton>>>,
    disk_detached_notes: Vec<Retained<NSTextField>>,
    /// Holds one row per disk to be attached, rebuilt as they are added and removed.
    added_list: Retained<NSStackView>,
    disk_attach: Retained<NSButton>,
    disk_new: Retained<NSButton>,
    disk_attach_lock: Retained<NSTextField>,
    /// Holds one row per CD-ROM drive, rebuilt as they are attached and ejected.
    cdrom_list: Retained<NSStackView>,
    cdrom_add: Retained<NSButton>,
    cdrom_lock: Retained<NSTextField>,
    boot_cdrom: Retained<NSButton>,
}

/// What the controls were built from, needed to read them back.
struct Opened {
    cfg: VmConfig,
    /// [`s::fingerprint`] of what Save would have written as the window opened.
    baseline: String,
    nic_choices: Vec<NicChoice>,
    resolutions: Vec<(u32, u32)>,
    cpu_values: Vec<u8>,
    /// The VM had a saved TPM state to reset.
    tpm_has_state: bool,
    /// The VM's disks as they were when the window opened.
    disks: Vec<DiskView>,
}

pub struct SettingsIvars {
    bundle: VmBundle,
    caps: Caps,
    window: RefCell<Option<Retained<NSWindow>>>,
    table: RefCell<Option<Retained<NSTableView>>>,
    /// Holds the section views; only the selected one is shown.
    pane: RefCell<Option<Retained<NSView>>>,
    sections: RefCell<Vec<Retained<NSView>>>,
    controls: RefCell<Option<Controls>>,
    opened: RefCell<Option<Opened>>,
    banner: RefCell<Option<Retained<NSView>>>,
    banner_text: RefCell<Option<Retained<NSTextField>>>,
    status: RefCell<Option<Retained<NSTextField>>>,
    save: RefCell<Option<Retained<NSButton>>>,
    revert: RefCell<Option<Retained<NSButton>>>,
    state: Cell<MachineState>,
    tpm_reset_armed: Cell<bool>,
    /// The CD-ROM images as they will be saved, as `vm.toml` writes them.
    cdroms: RefCell<Vec<PathBuf>>,
    /// The Choose…/Eject buttons of the CD-ROM rows, enabled with the VM's state.
    cdrom_buttons: RefCell<Vec<Retained<NSButton>>>,
    /// The VM's disks Save takes out of `vm.toml`, by place, and those it adds.
    detached: RefCell<Vec<bool>>,
    added: RefCell<Vec<NewDisk>>,
    /// The Remove buttons of the rows of disks to be added.
    added_buttons: RefCell<Vec<Retained<NSButton>>>,
    selected: Cell<usize>,
    /// The window was closed; the center drops this controller on its next refresh.
    closed: Cell<bool>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements; SettingsWindow does not implement
    // Drop; all protocol method signatures below match AppKit's.
    #[unsafe(super = NSObject)]
    #[thread_kind = MainThreadOnly]
    #[name = "LiminaVmSettingsWindow"]
    #[ivars = SettingsIvars]
    pub struct SettingsWindow;

    unsafe impl NSObjectProtocol for SettingsWindow {}

    unsafe impl NSWindowDelegate for SettingsWindow {
        // Unsaved edits: ask, the way a document window does.
        #[unsafe(method(windowShouldClose:))]
        fn window_should_close(&self, _sender: &NSWindow) -> bool {
            self.confirm_discard()
        }

        #[unsafe(method(windowWillClose:))]
        fn window_will_close(&self, _note: &NSNotification) {
            self.ivars().closed.set(true);
        }
    }

    unsafe impl NSControlTextEditingDelegate for SettingsWindow {
        // A text field changed: re-decide "edited", and check the value as it is typed.
        #[unsafe(method(controlTextDidChange:))]
        fn control_text_did_change(&self, _note: &NSNotification) {
            self.update();
        }
    }

    unsafe impl NSTextFieldDelegate for SettingsWindow {}

    unsafe impl NSTableViewDataSource for SettingsWindow {
        #[unsafe(method(numberOfRowsInTableView:))]
        fn number_of_rows(&self, _table: &NSTableView) -> NSInteger {
            SECTIONS.len() as NSInteger
        }
    }

    unsafe impl NSTableViewDelegate for SettingsWindow {
        #[unsafe(method_id(tableView:viewForTableColumn:row:))]
        fn view_for_row(
            &self,
            _table: &NSTableView,
            _column: Option<&NSTableColumn>,
            row: NSInteger,
        ) -> Option<Retained<NSView>> {
            let section = usize::try_from(row).ok().and_then(|i| SECTIONS.get(i));
            section.map(|(title, symbol, _)| sidebar_cell(self.mtm(), title, symbol))
        }

        #[unsafe(method(tableViewSelectionDidChange:))]
        fn selection_did_change(&self, _note: &NSNotification) {
            let row = self
                .ivars()
                .table
                .borrow()
                .as_ref()
                .map(|t| t.selectedRow())
                .unwrap_or(-1);
            if let Ok(row) = usize::try_from(row) {
                self.show_section(row);
            }
        }
    }

    impl SettingsWindow {
        #[unsafe(method(settingChanged:))]
        fn setting_changed(&self, _sender: &AnyObject) {
            self.update();
        }

        #[unsafe(method(saveClicked:))]
        fn save_clicked(&self, _sender: &AnyObject) {
            self.save();
        }

        #[unsafe(method(revertClicked:))]
        fn revert_clicked(&self, _sender: &AnyObject) {
            self.reload();
        }

        // Confirm, then arm the reset: the state file is only deleted by the Save that follows.
        #[unsafe(method(resetTpmClicked:))]
        fn reset_tpm_clicked(&self, _sender: &AnyObject) {
            self.arm_tpm_reset();
        }

        #[unsafe(method(cdromAddClicked:))]
        fn cdrom_add_clicked(&self, _sender: &AnyObject) {
            if let Some(path) = self.pick_cdrom_image(None) {
                self.ivars().cdroms.borrow_mut().push(path);
                self.cdroms_changed();
            }
        }

        // The button's tag is the drive's place in the list.
        #[unsafe(method(cdromChooseClicked:))]
        fn cdrom_choose_clicked(&self, sender: &AnyObject) {
            // SAFETY: only NSButtons send this action, and `tag` is an NSControl property.
            let tag: NSInteger = unsafe { msg_send![sender, tag] };
            let Ok(i) = usize::try_from(tag) else { return };
            if let Some(pid) = self.running_pid() {
                self.change_disc_now(pid, i, true);
                return;
            }
            if let Some(path) = self.pick_cdrom_image(Some(i))
                && let Some(slot) = self.ivars().cdroms.borrow_mut().get_mut(i)
            {
                *slot = path;
            }
            self.cdroms_changed();
        }

        // Detach, or Keep once detached: the tag is the disk's place.
        #[unsafe(method(diskDetachClicked:))]
        fn disk_detach_clicked(&self, sender: &AnyObject) {
            // SAFETY: only NSButtons send this action, and `tag` is an NSControl property.
            let tag: NSInteger = unsafe { msg_send![sender, tag] };
            let Ok(i) = usize::try_from(tag) else { return };
            if let Some(d) = self.ivars().detached.borrow_mut().get_mut(i) {
                *d = !*d;
            }
            self.update();
        }

        #[unsafe(method(diskAttachClicked:))]
        fn disk_attach_clicked(&self, _sender: &AnyObject) {
            self.attach_existing_disk();
        }

        #[unsafe(method(diskNewClicked:))]
        fn disk_new_clicked(&self, _sender: &AnyObject) {
            self.add_blank_disk();
        }

        #[unsafe(method(diskRemoveClicked:))]
        fn disk_remove_clicked(&self, sender: &AnyObject) {
            // SAFETY: as for Detach.
            let tag: NSInteger = unsafe { msg_send![sender, tag] };
            let Ok(i) = usize::try_from(tag) else { return };
            {
                let mut added = self.ivars().added.borrow_mut();
                if i < added.len() {
                    added.remove(i);
                }
            }
            self.added_changed();
        }

        // Acts at once, with or without unsaved edits: it is a request to the next start, kept
        // beside `vm.toml`, not in it.
        #[unsafe(method(bootCdromClicked:))]
        fn boot_cdrom_clicked(&self, sender: &AnyObject) {
            // SAFETY: only the checkbox sends this action, and `state` is an NSButton property.
            let state: NSInteger = unsafe { msg_send![sender, state] };
            let marker = self.ivars().bundle.boot_cdrom_next();
            let done = if state == NSControlStateValueOn {
                std::fs::write(&marker, "").map_err(|e| e.to_string())
            } else {
                match std::fs::remove_file(&marker) {
                    Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.to_string()),
                    _ => Ok(()),
                }
            };
            if let Err(e) = done {
                alert(self.mtm(), "Could not note that for the next start", &e);
            }
            self.update();
        }

        #[unsafe(method(cdromEjectClicked:))]
        fn cdrom_eject_clicked(&self, sender: &AnyObject) {
            // SAFETY: as for Choose….
            let tag: NSInteger = unsafe { msg_send![sender, tag] };
            let Ok(i) = usize::try_from(tag) else { return };
            if let Some(pid) = self.running_pid() {
                self.change_disc_now(pid, i, false);
                return;
            }
            {
                let mut cdroms = self.ivars().cdroms.borrow_mut();
                if i < cdroms.len() {
                    cdroms.remove(i);
                }
            }
            self.cdroms_changed();
        }
    }
);

impl SettingsWindow {
    /// Open a Settings window for `row`'s VM, or `None` (after telling the user) when its
    /// `vm.toml` cannot be read.
    pub fn open(mtm: MainThreadMarker, row: &VmRow) -> Option<Retained<Self>> {
        let this = Self::alloc(mtm).set_ivars(SettingsIvars {
            bundle: row.bundle.clone(),
            caps: Caps::of_this_mac(),
            window: RefCell::new(None),
            table: RefCell::new(None),
            pane: RefCell::new(None),
            sections: RefCell::new(Vec::new()),
            controls: RefCell::new(None),
            opened: RefCell::new(None),
            banner: RefCell::new(None),
            banner_text: RefCell::new(None),
            status: RefCell::new(None),
            save: RefCell::new(None),
            revert: RefCell::new(None),
            state: Cell::new(row.state),
            tpm_reset_armed: Cell::new(false),
            cdroms: RefCell::new(Vec::new()),
            cdrom_buttons: RefCell::new(Vec::new()),
            detached: RefCell::new(Vec::new()),
            added: RefCell::new(Vec::new()),
            added_buttons: RefCell::new(Vec::new()),
            selected: Cell::new(PROCESSORS),
            closed: Cell::new(false),
        });
        // SAFETY: NSObject's init signature.
        let this: Retained<Self> = unsafe { msg_send![super(this), init] };
        this.build_window();
        if !this.reload() {
            this.ivars().closed.set(true);
            if let Some(w) = this.window() {
                w.close();
            }
            return None;
        }
        this.select_row(this.ivars().selected.get());
        if let Some(w) = this.window() {
            w.center();
            w.makeKeyAndOrderFront(None);
        }
        Some(this)
    }

    /// The window was closed, by the user or because its VM went away.
    pub fn is_closed(&self) -> bool {
        self.ivars().closed.get()
    }

    pub fn bring_forward(&self) {
        if let Some(w) = self.window() {
            w.makeKeyAndOrderFront(None);
        }
    }

    /// Close without asking (the VM was deleted).
    pub fn close(&self) {
        self.ivars().closed.set(true);
        if let Some(w) = self.window() {
            w.close();
        }
    }

    /// The VM started, stopped or was suspended. With nothing edited the window re-reads the
    /// VM, which also picks up a name or setting changed elsewhere; with edits pending it keeps
    /// them and only re-decides what may be changed and saved.
    pub fn set_state(&self, state: MachineState) {
        let iv = self.ivars();
        if iv.state.get() == state {
            return;
        }
        iv.state.set(state);
        let (running, suspended) = (state.is_up(), state == MachineState::Suspended);
        // A pending TPM reset was confirmed for a stopped VM; once it runs or is suspended the
        // TPM lives in the guest or its saved session, and deleting its state would leave a
        // session the worker refuses to resume. It has to be asked for again.
        if running || suspended {
            iv.tpm_reset_armed.set(false);
        }
        // A suspended VM resumes with the devices it was saved with (vCPUs, memory, page size,
        // machine, network, TPM, nested VMs, display): show those, rather than an edit Save would no longer
        // write.
        if suspended
            && let (Some(c), Some(o)) = (iv.controls.borrow().as_ref(), iv.opened.borrow().as_ref())
        {
            c.granule
                .selectItemAtIndex(s::granule_index(o.cfg.hardware.ipa_granule));
            c.machine
                .selectItemAtIndex(s::machine_index(o.cfg.hardware.machine));
            c.cpus.selectItemAtIndex(
                o.cpu_values
                    .iter()
                    .position(|&n| n == o.cfg.hardware.cpus)
                    .unwrap_or(0) as isize,
            );
            c.memory
                .setStringValue(&NSString::from_str(&o.cfg.hardware.memory.0));
            c.network
                .selectItemAtIndex(s::nic_index(o.cfg.network(), &o.nic_choices));
            c.tpm.setState(if o.cfg.hardware.tpm {
                NSControlStateValueOn
            } else {
                NSControlStateValueOff
            });
            c.nested
                .setState(if o.cfg.hardware.nested_virt && iv.caps.nested_supported {
                    NSControlStateValueOn
                } else {
                    NSControlStateValueOff
                });
            c.short_steps
                .setState(if o.cfg.hardware.snd_short_steps && o.cfg.hardware.snd {
                    NSControlStateValueOn
                } else {
                    NSControlStateValueOff
                });
            let d = &o.cfg.display;
            c.display.selectItemAtIndex(s::display_index(d.resolution));
            c.resolution
                .selectItemAtIndex(s::resolution_index(d.resolution, &o.resolutions));
            c.notch.selectItemAtIndex(s::notch_index(d.notch));
            c.hold.selectItemAtIndex(s::hold_index(d.edge_resistance));
            c.metal
                .setState(if d.metal_transport && s::metal_possible(&o.cfg) {
                    NSControlStateValueOn
                } else {
                    NSControlStateValueOff
                });
            for (field, disk) in c.disk_sizes.iter().zip(&o.disks) {
                field.setStringValue(&NSString::from_str(&disk.size_text()));
            }
        }
        if suspended && let Some(o) = iv.opened.borrow().as_ref() {
            *iv.cdroms.borrow_mut() = o.cfg.cdroms.iter().map(|c| c.path.clone()).collect();
        }
        if suspended {
            iv.detached.borrow_mut().iter_mut().for_each(|d| *d = false);
            iv.added.borrow_mut().clear();
            self.rebuild_cdroms();
            self.rebuild_added();
        }
        if self.is_dirty() {
            self.update();
        } else {
            self.reload();
        }
    }

    /// Ask about unsaved edits before the app quits; `false` cancels the quit.
    pub fn confirm_quit(&self) -> bool {
        self.is_closed() || self.confirm_discard()
    }

    /// What this Mac allows, and what the VM's state locks.
    fn caps_now(&self) -> Caps {
        let iv = self.ivars();
        Caps {
            suspended: iv.state.get() == MachineState::Suspended,
            ..iv.caps
        }
    }

    fn window(&self) -> Option<Retained<NSWindow>> {
        self.ivars().window.borrow().clone()
    }

    /// The window's frame: the sidebar, the banner above the pane, the pane, and the footer
    /// with the status line and Revert/Save. The sections themselves are built by `reload`.
    fn build_window(&self) {
        let mtm = self.mtm();
        let style = NSWindowStyleMask::Titled
            | NSWindowStyleMask::Closable
            | NSWindowStyleMask::Miniaturizable
            | NSWindowStyleMask::Resizable;
        let window = unsafe {
            NSWindow::initWithContentRect_styleMask_backing_defer(
                NSWindow::alloc(mtm),
                rect(0.0, 0.0, 800.0, 640.0),
                style,
                NSBackingStoreType::Buffered,
                false,
            )
        };
        // Owned by this controller, which the center keeps; not released by closing.
        unsafe { window.setReleasedWhenClosed(false) };
        window.setContentMinSize(NSSize::new(700.0, 440.0));
        window.setDelegate(Some(ProtocolObject::from_ref(self)));
        let content = window.contentView().expect("window content view");

        // Sidebar: a source-list table of the sections.
        let table = NSTableView::new(mtm);
        let column = NSTableColumn::initWithIdentifier(
            NSTableColumn::alloc(mtm),
            &NSString::from_str("section"),
        );
        column.setWidth(SIDEBAR_W - 20.0);
        table.addTableColumn(&column);
        table.setHeaderView(None);
        table.setStyle(NSTableViewStyle::SourceList);
        table.setRowHeight(28.0);
        // SAFETY: self implements both protocols and outlives the table (the center keeps it).
        unsafe {
            table.setDataSource(Some(ProtocolObject::from_ref(self)));
            table.setDelegate(Some(ProtocolObject::from_ref(self)));
        }
        let sidebar = NSScrollView::new(mtm);
        sidebar.setTranslatesAutoresizingMaskIntoConstraints(false);
        sidebar.setHasVerticalScroller(true);
        sidebar.setDrawsBackground(false);
        sidebar.setDocumentView(Some(&table));
        content.addSubview(&sidebar);

        let divider = vertical_separator(mtm);
        content.addSubview(&divider);

        // Banner: why nothing can be changed right now (the VM is running).
        let banner_text = NSTextField::wrappingLabelWithString(&NSString::new(), mtm);
        banner_text.setFont(Some(&NSFont::systemFontOfSize(12.0)));
        banner_text.setTranslatesAutoresizingMaskIntoConstraints(false);
        let banner_icon = symbol_view(mtm, "info.circle.fill");
        banner_icon.setContentTintColor(Some(&NSColor::systemOrangeColor()));
        let banner = hstack(mtm, 8.0, NSLayoutAttribute::CenterY);
        banner.setEdgeInsets(NSEdgeInsets {
            top: 8.0,
            left: 24.0,
            bottom: 8.0,
            right: 24.0,
        });
        banner.addView_inGravity(&banner_icon, NSStackViewGravity::Leading);
        banner.addView_inGravity(&banner_text, NSStackViewGravity::Leading);
        banner.setWantsLayer(true);
        if let Some(layer) = banner.layer() {
            let tint = NSColor::systemOrangeColor().colorWithAlphaComponent(0.12);
            layer.setBackgroundColor(Some(&tint.CGColor()));
        }
        let pane = NSView::new(mtm);
        // The banner over the pane, in a stack so that hiding the banner gives its height back
        // (a hidden view held by plain constraints keeps its space).
        let column = vstack(mtm, 0.0);
        column.setDistribution(objc2_app_kit::NSStackViewDistribution::Fill);
        column.addView_inGravity(&banner, NSStackViewGravity::Top);
        column.addView_inGravity(&pane, NSStackViewGravity::Top);
        banner.setContentHuggingPriority_forOrientation(
            999.0,
            objc2_app_kit::NSLayoutConstraintOrientation::Vertical,
        );
        banner.setContentCompressionResistancePriority_forOrientation(
            999.0,
            objc2_app_kit::NSLayoutConstraintOrientation::Vertical,
        );
        pane.setContentHuggingPriority_forOrientation(
            1.0,
            objc2_app_kit::NSLayoutConstraintOrientation::Vertical,
        );
        column.setTranslatesAutoresizingMaskIntoConstraints(false);
        content.addSubview(&column);

        let footer_line = horizontal_separator(mtm);
        content.addSubview(&footer_line);

        let status = NSTextField::wrappingLabelWithString(&NSString::new(), mtm);
        status.setFont(Some(&NSFont::systemFontOfSize(11.0)));
        status.setTranslatesAutoresizingMaskIntoConstraints(false);
        let revert = unsafe {
            NSButton::buttonWithTitle_target_action(
                &NSString::from_str("Revert"),
                Some(self.as_ref()),
                Some(sel!(revertClicked:)),
                mtm,
            )
        };
        let save = unsafe {
            NSButton::buttonWithTitle_target_action(
                &NSString::from_str("Save"),
                Some(self.as_ref()),
                Some(sel!(saveClicked:)),
                mtm,
            )
        };
        save.setKeyEquivalent(&NSString::from_str("\r"));
        let footer = hstack(mtm, 8.0, NSLayoutAttribute::CenterY);
        footer.addView_inGravity(&status, NSStackViewGravity::Leading);
        footer.addView_inGravity(&revert, NSStackViewGravity::Trailing);
        footer.addView_inGravity(&save, NSStackViewGravity::Trailing);
        status.setContentCompressionResistancePriority_forOrientation(
            1.0,
            objc2_app_kit::NSLayoutConstraintOrientation::Horizontal,
        );
        footer.setTranslatesAutoresizingMaskIntoConstraints(false);
        content.addSubview(&footer);

        NSLayoutConstraint::activateConstraints(&NSArray::from_retained_slice(&[
            sidebar
                .topAnchor()
                .constraintEqualToAnchor(&content.topAnchor()),
            sidebar
                .bottomAnchor()
                .constraintEqualToAnchor(&content.bottomAnchor()),
            sidebar
                .leadingAnchor()
                .constraintEqualToAnchor(&content.leadingAnchor()),
            sidebar.widthAnchor().constraintEqualToConstant(SIDEBAR_W),
            divider
                .topAnchor()
                .constraintEqualToAnchor(&content.topAnchor()),
            divider
                .bottomAnchor()
                .constraintEqualToAnchor(&content.bottomAnchor()),
            divider
                .leadingAnchor()
                .constraintEqualToAnchor(&sidebar.trailingAnchor()),
            divider.widthAnchor().constraintEqualToConstant(1.0),
            column
                .topAnchor()
                .constraintEqualToAnchor(&content.topAnchor()),
            column
                .leadingAnchor()
                .constraintEqualToAnchor(&divider.trailingAnchor()),
            column
                .trailingAnchor()
                .constraintEqualToAnchor(&content.trailingAnchor()),
            banner
                .widthAnchor()
                .constraintEqualToAnchor(&column.widthAnchor()),
            banner
                .heightAnchor()
                .constraintGreaterThanOrEqualToConstant(36.0),
            pane.widthAnchor()
                .constraintEqualToAnchor(&column.widthAnchor()),
            footer_line
                .topAnchor()
                .constraintEqualToAnchor(&column.bottomAnchor()),
            footer_line
                .leadingAnchor()
                .constraintEqualToAnchor(&divider.trailingAnchor()),
            footer_line
                .trailingAnchor()
                .constraintEqualToAnchor(&content.trailingAnchor()),
            footer_line.heightAnchor().constraintEqualToConstant(1.0),
            footer
                .topAnchor()
                .constraintEqualToAnchor_constant(&footer_line.bottomAnchor(), 12.0),
            footer
                .leadingAnchor()
                .constraintEqualToAnchor_constant(&divider.trailingAnchor(), 24.0),
            footer
                .trailingAnchor()
                .constraintEqualToAnchor_constant(&content.trailingAnchor(), -20.0),
            footer
                .bottomAnchor()
                .constraintEqualToAnchor_constant(&content.bottomAnchor(), -14.0),
        ]));

        *self.ivars().window.borrow_mut() = Some(window);
        *self.ivars().table.borrow_mut() = Some(table);
        *self.ivars().pane.borrow_mut() = Some(pane);
        *self.ivars().banner.borrow_mut() = Some(Retained::into_super(banner));
        *self.ivars().banner_text.borrow_mut() = Some(banner_text);
        *self.ivars().status.borrow_mut() = Some(status);
        *self.ivars().save.borrow_mut() = Some(save);
        *self.ivars().revert.borrow_mut() = Some(revert);
    }

    /// (Re)read the VM's configuration and rebuild every section from it, dropping any edits
    /// and a pending TPM reset. `false` (after telling the user) when it cannot be read.
    fn reload(&self) -> bool {
        let mtm = self.mtm();
        let iv = self.ivars();
        let cfg = match iv.bundle.load() {
            Ok(c) => c,
            Err(e) => {
                alert(mtm, "Cannot open the settings", &format!("{e:#}"));
                return false;
            }
        };
        let name = cfg
            .identity
            .name
            .clone()
            .unwrap_or_else(|| iv.bundle.dir_name());
        if let Some(w) = self.window() {
            w.setTitle(&NSString::from_str(&format!("{name} — Settings")));
        }
        iv.tpm_reset_armed.set(false);

        let uplinks = crate::uplinks::bridgeable();
        let nic_choices = s::nic_choices(cfg.network(), &uplinks);
        let resolutions = s::resolution_choices(cfg.display.resolution);
        let max_cpus = s::host_cpus().max(cfg.hardware.cpus).max(1);
        let cpu_values: Vec<u8> = (1..=max_cpus).collect();
        let tpm_has_state = iv.bundle.tpm_state().exists();
        let disks = DiskView::of(&iv.bundle, &cfg);
        let form = Form::from_config(&cfg, &nic_choices);
        *iv.cdroms.borrow_mut() = form.cdroms.clone();
        *iv.detached.borrow_mut() = vec![false; disks.len()];
        iv.added.borrow_mut().clear();

        let mut built = SectionBuilder::new(self, mtm);
        let (sections, controls) =
            built.build(&cfg, &form, &nic_choices, &resolutions, &cpu_values, &disks);

        if let Some(pane) = iv.pane.borrow().as_ref() {
            for old in iv.sections.borrow().iter() {
                old.removeFromSuperview();
            }
            for view in &sections {
                view.setTranslatesAutoresizingMaskIntoConstraints(false);
                pane.addSubview(view);
                NSLayoutConstraint::activateConstraints(&NSArray::from_retained_slice(&[
                    view.topAnchor().constraintEqualToAnchor(&pane.topAnchor()),
                    view.bottomAnchor()
                        .constraintEqualToAnchor(&pane.bottomAnchor()),
                    view.leadingAnchor()
                        .constraintEqualToAnchor(&pane.leadingAnchor()),
                    view.trailingAnchor()
                        .constraintEqualToAnchor(&pane.trailingAnchor()),
                ]));
            }
        }
        *iv.sections.borrow_mut() = sections;
        *iv.controls.borrow_mut() = Some(controls);
        *iv.opened.borrow_mut() = Some(Opened {
            cfg,
            baseline: String::new(),
            nic_choices,
            resolutions,
            cpu_values,
            tpm_has_state,
            disks,
        });
        self.rebuild_cdroms();
        self.rebuild_added();
        // The baseline is what Save would write from the controls as built, not the file as
        // read: a value the controls can only show approximately (an old edge-hold encoding)
        // then does not mark a window nobody touched as edited.
        let baseline = match self.candidate() {
            Some(Ok(c)) => s::fingerprint(&c),
            _ => String::new(),
        };
        if let Some(o) = iv.opened.borrow_mut().as_mut() {
            o.baseline = baseline;
        }
        self.show_section(iv.selected.get());
        self.update();
        true
    }

    fn select_row(&self, index: usize) {
        if let Some(table) = self.ivars().table.borrow().as_ref() {
            table.selectRowIndexes_byExtendingSelection(
                &NSIndexSet::indexSetWithIndex(index),
                false,
            );
        }
    }

    fn show_section(&self, index: usize) {
        self.ivars().selected.set(index);
        for (i, view) in self.ivars().sections.borrow().iter().enumerate() {
            view.setHidden(i != index);
        }
    }

    /// The form as the controls hold it now.
    fn read_form(&self) -> Option<Form> {
        let controls = self.ivars().controls.borrow();
        let c = controls.as_ref()?;
        let opened = self.ivars().opened.borrow();
        let o = opened.as_ref()?;
        let pick = |p: &NSPopUpButton| p.indexOfSelectedItem().max(0) as usize;
        let cpus = o.cpu_values.get(pick(&c.cpus)).copied().unwrap_or(1);
        let resolution = match c.display.indexOfSelectedItem() {
            0 => DisplayResolution::Host,
            1 => DisplayResolution::Dynamic,
            _ => {
                let (w, h) = o
                    .resolutions
                    .get(pick(&c.resolution))
                    .copied()
                    .unwrap_or((1920, 1080));
                DisplayResolution::Fixed(w, h)
            }
        };
        let nic = o
            .nic_choices
            .get(pick(&c.network))
            .cloned()
            .unwrap_or(NicChoice::None);
        let current_hold = o.cfg.display.edge_resistance;
        Some(Form {
            name: c.name.stringValue().to_string(),
            // The first item is Automatic; the palette follows in order.
            colour: usize::try_from(c.colour.indexOfSelectedItem() - 1).ok(),
            cpus,
            memory: c.memory.stringValue().to_string(),
            cpu_reclaim: s::cpu_reclaim_from_index(c.cpu_reclaim.indexOfSelectedItem()),
            reclaim: s::reclaim_from_index(c.reclaim.indexOfSelectedItem()),
            granule: s::granule_from_index(c.granule.indexOfSelectedItem()),
            machine: s::machine_from_index(c.machine.indexOfSelectedItem()),
            nested: c.nested.state() == NSControlStateValueOn,
            short_steps: c.short_steps.state() == NSControlStateValueOn,
            tpm: c.tpm.state() == NSControlStateValueOn,
            nic,
            ssh_port: c.ssh.stringValue().to_string(),
            resolution,
            notch: s::notch_from_index(c.notch.indexOfSelectedItem()),
            edge_hold: s::hold_from_index(c.hold.indexOfSelectedItem(), current_hold),
            metal: c.metal.state() == NSControlStateValueOn,
            cdroms: self.ivars().cdroms.borrow().clone(),
            disk_sizes: c
                .disk_sizes
                .iter()
                .map(|f| f.stringValue().to_string())
                .collect(),
            detached: self.ivars().detached.borrow().clone(),
            added: self.ivars().added.borrow().clone(),
        })
    }

    /// What Save would write now: the configuration, or why the values cannot be saved.
    fn candidate(&self) -> Option<anyhow::Result<VmConfig>> {
        let form = self.read_form()?;
        let opened = self.ivars().opened.borrow();
        let o = opened.as_ref()?;
        let caps = self.caps_now();
        // A size that cannot be saved holds up Save like any other value.
        Some(
            form.apply(&o.cfg, caps)
                .and_then(|cfg| form.grows(&o.disks, caps).map(|_| cfg))
                .and_then(|cfg| s::attached_once(&self.ivars().bundle, &o.cfg, &cfg).map(|()| cfg)),
        )
    }

    /// The disks Save grows, and to what.
    fn grows(&self) -> Vec<(PathBuf, u64)> {
        let Some(form) = self.read_form() else {
            return Vec::new();
        };
        let opened = self.ivars().opened.borrow();
        let Some(o) = opened.as_ref() else {
            return Vec::new();
        };
        form.grows(&o.disks, self.caps_now()).unwrap_or_default()
    }

    fn is_dirty(&self) -> bool {
        if self.ivars().tpm_reset_armed.get() || !self.grows().is_empty() {
            return true;
        }
        let baseline = match self.ivars().opened.borrow().as_ref() {
            Some(o) => o.baseline.clone(),
            None => return false,
        };
        match self.candidate() {
            Some(Ok(cfg)) => s::fingerprint(&cfg) != baseline,
            Some(Err(_)) => true,
            None => false,
        }
    }

    /// Re-decide everything that follows from the controls and the VM's state: which controls
    /// are live, the lock notes, the banner, the status line, Save/Revert and the window's
    /// edited dot.
    fn update(&self) {
        let iv = self.ivars();
        let running = iv.state.get().is_up();
        let suspended = iv.state.get() == MachineState::Suspended;
        let armed = iv.tpm_reset_armed.get();
        let candidate = self.candidate();
        let dirty = self.is_dirty();

        if let (Some(c), Some(o)) = (iv.controls.borrow().as_ref(), iv.opened.borrow().as_ref()) {
            let live = !running;
            // What the session of a suspended VM was saved with stays as it is.
            let may = |key| live && crate::vmlib::rules::may_change(key, suspended);
            let by_key: [(&NSControl, &str); 13] = [
                (&c.name, "identity.name"),
                (&c.colour, "identity.colour"),
                (&c.cpu_reclaim, "hardware.cpu_reclaim"),
                (&c.reclaim, "hardware.reclaim"),
                (&c.cpus, "hardware.cpus"),
                (&c.memory, "hardware.memory"),
                (&c.granule, "hardware.ipa_granule"),
                (&c.machine, "hardware.machine"),
                (&c.network, "network.mac"),
                (&c.tpm, "hardware.tpm"),
                (&c.display, "display.resolution"),
                (&c.notch, "display.notch"),
                (&c.hold, "display.edge-resistance"),
            ];
            for (control, key) in by_key {
                control.setEnabled(may(key));
            }
            c.nested
                .setEnabled(may("hardware.nested_virt") && iv.caps.nested_supported);
            c.short_steps
                .setEnabled(may("hardware.snd_short_steps") && o.cfg.hardware.snd);
            c.metal
                .setEnabled(may("display.metal_transport") && s::metal_possible(&o.cfg));
            c.resolution.setEnabled(
                may("display.resolution")
                    && c.display.indexOfSelectedItem() == s::DISPLAY_FIXED_INDEX,
            );
            c.ssh.setEnabled(
                may("network.ssh_port")
                    && c.network.selectedItem().is_some_and(|i| i.tag() == NAT_TAG),
            );
            c.tpm_reset
                .setEnabled(may("hardware.tpm") && !armed && o.tpm_has_state);
            c.tpm_reset.setTitle(&NSString::from_str(if armed {
                "Will Reset on Save"
            } else {
                "Reset TPM…"
            }));
            // A closed popup explains how its setting works, then the choice it shows.
            for (p, about) in [
                (&c.cpu_reclaim, s::CPU_RECLAIM_ABOUT),
                (&c.reclaim, s::RECLAIM_ABOUT),
                (&c.granule, s::GRANULE_ABOUT),
                (&c.display, s::DISPLAY_ABOUT),
                (&c.notch, s::NOTCH_ABOUT),
                (&c.hold, s::HOLD_ABOUT),
                (&c.network, s::NETWORK_ABOUT),
                (&c.machine, s::MACHINE_ABOUT),
            ] {
                let tip = match p.selectedItem().and_then(|i| i.toolTip()) {
                    Some(choice) => format!("{about}\n\n{choice}"),
                    None => about.to_string(),
                };
                p.setToolTip(Some(&NSString::from_str(&tip)));
            }
            c.cpus_lock.setHidden(!suspended);
            c.memory_lock.setHidden(!suspended);
            c.granule_lock.setHidden(!suspended);
            c.machine_lock.setHidden(!suspended);
            c.network_lock.setHidden(!suspended);
            c.tpm_lock.setHidden(!suspended);
            c.nested_lock
                .setHidden(!suspended || !iv.caps.nested_supported);
            c.short_steps_lock
                .setHidden(!suspended || !o.cfg.hardware.snd);
            c.display_lock.setHidden(!suspended);
            let detached = iv.detached.borrow();
            let gone = |i: usize| detached.get(i).copied().unwrap_or(false);
            for (i, ((field, lock), disk)) in c
                .disk_sizes
                .iter()
                .zip(&c.disk_locks)
                .zip(&o.disks)
                .enumerate()
            {
                field.setEnabled(may("disk.path") && disk.growable().is_ok() && !gone(i));
                lock.setHidden(!suspended);
            }
            for (i, (button, note)) in c.disk_detach.iter().zip(&c.disk_detached_notes).enumerate()
            {
                note.setHidden(!gone(i));
                if let Some(b) = button {
                    b.setEnabled(may("disk.path"));
                    b.setTitle(&NSString::from_str(if gone(i) { "Keep" } else { "Detach" }));
                }
            }
            drop(detached);
            let disks_free = may("disk.path");
            c.disk_attach.setEnabled(disks_free);
            c.disk_new.setEnabled(disks_free);
            c.disk_attach_lock.setHidden(!suspended);
            for b in iv.added_buttons.borrow().iter() {
                b.setEnabled(disks_free);
            }
            let cdroms_free = may("cdrom.path");
            c.cdrom_add.setEnabled(cdroms_free);
            // A running VM's drives take another disc as they are (`crate::media`); with edits
            // waiting, the rows are not the drives it has.
            let swap_now = self.running_pid().is_some() && !dirty;
            let tip = swap_now.then(|| {
                NSString::from_str(
                    "Changes the disc now, while the VM runs. Unmount it in the guest first.",
                )
            });
            for b in iv.cdrom_buttons.borrow().iter() {
                b.setEnabled(cdroms_free || swap_now);
                b.setToolTip(tip.as_deref());
            }
            c.cdrom_lock.setHidden(!suspended);
            // By the drives the definition has, which are the ones the next start gets.
            c.boot_cdrom.setEnabled(!o.cfg.cdroms.is_empty());
            c.boot_cdrom
                .setState(if iv.bundle.boot_cdrom_next().exists() {
                    NSControlStateValueOn
                } else {
                    NSControlStateValueOff
                });
        }

        let name = self
            .window()
            .map(|w| w.title().to_string())
            .and_then(|t| t.strip_suffix(" — Settings").map(str::to_string))
            .unwrap_or_default();
        if let Some(banner) = iv.banner.borrow().as_ref() {
            banner.setHidden(!running);
        }
        if let Some(text) = iv.banner_text.borrow().as_ref() {
            text.setStringValue(&NSString::from_str(&why_locked(
                &name,
                iv.state.get(),
                dirty,
            )));
        }

        let error = match &candidate {
            // The top-level message only: it already names the setting and what to type, and
            // the parser's own detail under it repeats the value in other words.
            Some(Err(e)) => Some(format!("{e}")),
            _ => None,
        };
        if let Some(status) = iv.status.borrow().as_ref() {
            match &error {
                Some(e) => {
                    status.setStringValue(&NSString::from_str(e));
                    status.setTextColor(Some(&NSColor::systemRedColor()));
                }
                None => {
                    let text = status_note(
                        &name,
                        armed,
                        !self.grows().is_empty(),
                        dirty,
                        iv.bundle.boot_cdrom_next().exists(),
                    );
                    let text = text.as_str();
                    status.setStringValue(&NSString::from_str(text));
                    status.setTextColor(Some(&NSColor::secondaryLabelColor()));
                }
            }
        }
        if let Some(save) = iv.save.borrow().as_ref() {
            save.setEnabled(dirty && error.is_none() && !running);
        }
        if let Some(revert) = iv.revert.borrow().as_ref() {
            revert.setEnabled(dirty);
        }
        if let Some(w) = self.window() {
            w.setDocumentEdited(dirty);
        }
    }

    /// Write the edits. `true` when they are on disk (or there were none).
    fn save(&self) -> bool {
        let mtm = self.mtm();
        if !self.is_dirty() {
            return true;
        }
        // The center's view of the VM can be a second old: look again now, so a VM started or
        // suspended a moment ago is held to the rules for that state, not the one shown.
        // Then it stays so until the edits are on disk.
        let bundle = &self.ivars().bundle;
        let held = match crate::vmlib::runtime::hold_stopped(bundle) {
            Ok(held) => held,
            Err(e) => {
                alert(mtm, "Could not save the settings", &format!("{e:#}"));
                return false;
            }
        };
        // By the run lock alone: this is the main thread, and a supervisor can be slow to answer.
        // One that is up may be shutting down or suspended in its window, which the lock does not
        // tell: what the last refresh said stands.
        let state = crate::vmlib::runtime::state_told(bundle, |_| Default::default());
        if !(state.is_up() && self.ivars().state.get().is_up()) {
            self.set_state(state);
        }
        let state = self.ivars().state.get();
        if state.is_up() {
            alert(
                mtm,
                "These settings cannot be saved now",
                &why_locked(&bundle.shown_name(), state, true),
            );
            return false;
        }
        let cfg = match self.candidate() {
            Some(Ok(cfg)) => cfg,
            Some(Err(e)) => {
                // Let go first: an alert can stay up, and the VM could not start under it.
                drop(held);
                alert(mtm, "These settings cannot be saved", &format!("{e}"));
                return false;
            }
            None => return false,
        };
        let Some(opened) = self.ivars().opened.borrow().as_ref().map(|o| o.cfg.clone()) else {
            return false;
        };
        let grows = self.grows();
        if !grows.is_empty() {
            // Let go while asking: the alert can stay up, and the VM could not start under it.
            drop(held);
            if !confirm_grows(mtm, &grows) {
                return false;
            }
            return self.save_and_grow(&opened, &cfg, &grows);
        }
        if let Err(e) = self.write_config(&opened, &cfg) {
            drop(held);
            alert(mtm, "Could not save the settings", &format!("{e:#}"));
            return false;
        }
        // Only now, once the configuration is on disk: delete tpm.state so the next start
        // makes a fresh TPM. Ok(false) (nothing to remove) is a no-op, not an error.
        let reset = match self.ivars().tpm_reset_armed.get() {
            true => bundle.reset_tpm().map(drop),
            false => Ok(()),
        };
        drop(held);
        if let Err(e) = reset {
            alert(mtm, "Could not reset the TPM", &format!("{e:#}"));
        }
        self.reload();
        true
    }

    /// Save once disks are to grow and that was confirmed, held stopped throughout: the disks
    /// first, then the configuration, then a TPM reset. Growing is the step that can fail and
    /// cannot be undone, so nothing else is written until every disk has grown.
    fn save_and_grow(&self, opened: &VmConfig, cfg: &VmConfig, grows: &[(PathBuf, u64)]) -> bool {
        let mtm = self.mtm();
        let bundle = &self.ivars().bundle;
        let held = match crate::vmlib::runtime::hold_stopped(bundle) {
            Ok(held) => held,
            Err(e) => {
                alert(mtm, "Could not save the settings", &format!("{e:#}"));
                return false;
            }
        };
        if crate::vmlib::runtime::state_told(bundle, |_| Default::default()).is_up() {
            drop(held);
            alert(
                mtm,
                "These settings cannot be saved now",
                &why_locked(&bundle.shown_name(), self.ivars().state.get(), true),
            );
            return false;
        }
        let outcome = s::grow_then_write(grows, crate::vmlib::disk_image::grow, || {
            self.write_config(opened, cfg)
        });
        let reset = match outcome == s::GrowSave::Done && self.ivars().tpm_reset_armed.get() {
            true => bundle.reset_tpm().map(drop),
            false => Ok(()),
        };
        drop(held);
        if let Some(problem) = outcome.problem() {
            alert(mtm, "Could not save the settings", &problem);
        }
        if let Err(e) = reset {
            alert(mtm, "Could not reset the TPM", &format!("{e:#}"));
        }
        // Re-read either way: a disk that grew before a failure shows its new size.
        self.reload();
        outcome == s::GrowSave::Done
    }

    /// Make the new blank disks, then write `vm.toml`; a disk made for a configuration that
    /// could not be written is removed again, so nothing is left that no definition names.
    fn write_config(&self, opened: &VmConfig, cfg: &VmConfig) -> anyhow::Result<()> {
        let bundle = &self.ivars().bundle;
        let made = match self.read_form() {
            Some(form) => form.creations(bundle, self.caps_now()),
            None => Vec::new(),
        };
        let mut done: Vec<PathBuf> = Vec::new();
        let undo = |done: &[PathBuf]| {
            for path in done {
                let _ = std::fs::remove_file(path);
            }
        };
        for (path, size) in &made {
            if let Err(e) = crate::vmlib::disk_image::create_blank(path, *size) {
                undo(&done);
                return Err(e);
            }
            done.push(path.clone());
        }
        bundle
            .save_changes(opened, cfg)
            .inspect_err(|_| undo(&done))
    }

    /// Every image the VM will have attached after Save, as they are on this Mac: the disks it
    /// keeps, the ones it adds, and its CD-ROMs but the one in drive `but_drive` (the drive
    /// whose image is being chosen).
    fn attached_images(&self, but_drive: Option<usize>) -> Vec<PathBuf> {
        let iv = self.ivars();
        let detached = iv.detached.borrow();
        let mut out: Vec<PathBuf> = iv
            .opened
            .borrow()
            .as_ref()
            .map(|o| {
                o.disks
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| !detached.get(*i).copied().unwrap_or(false))
                    .map(|(_, d)| d.path.clone())
                    .collect()
            })
            .unwrap_or_default();
        out.extend(
            iv.added
                .borrow()
                .iter()
                .map(|d| iv.bundle.resolve_path(d.path())),
        );
        out.extend(
            iv.cdroms
                .borrow()
                .iter()
                .enumerate()
                .filter(|(i, _)| Some(*i) != but_drive)
                .map(|(_, path)| iv.bundle.resolve_path(path)),
        );
        out
    }

    fn attach_existing_disk(&self) {
        let mtm = self.mtm();
        let panel = NSOpenPanel::openPanel(mtm);
        panel.setCanChooseFiles(true);
        panel.setCanChooseDirectories(false);
        panel.setAllowsMultipleSelection(false);
        panel.setTitle(Some(&NSString::from_str("Choose a Disk Image")));
        if panel.runModal() != NSModalResponseOK {
            return;
        }
        let Some(path) = panel
            .URL()
            .and_then(|u| u.path())
            .map(|p| PathBuf::from(p.to_string()))
        else {
            return;
        };
        match s::existing_disk(&path, &self.attached_images(None)) {
            Ok(disk) => {
                self.ivars().added.borrow_mut().push(disk);
                self.added_changed();
            }
            Err(e) => alert(mtm, "This disk cannot be attached", &format!("{e:#}")),
        }
    }

    fn add_blank_disk(&self) {
        let mtm = self.mtm();
        let alert = NSAlert::new(mtm);
        alert.setMessageText(&NSString::from_str("New Disk"));
        alert.setInformativeText(&NSString::from_str(
            "How big the new disk is: \"32G\", \"64GiB\" or \"1T\". It is made in this VM's \
             folder when you save, and takes room on this Mac only as the guest fills it. The guest \
             sees it empty: partition and format it there before use.",
        ));
        alert.addButtonWithTitle(&NSString::from_str("Add"));
        alert.addButtonWithTitle(&NSString::from_str("Cancel"));
        let field = NSTextField::textFieldWithString(&NSString::from_str("32G"), mtm);
        field.setFrame(rect(0.0, 0.0, 240.0, 24.0));
        alert.setAccessoryView(Some(&field));
        if alert.runModal() != NSAlertFirstButtonReturn {
            return;
        }
        let typed = field.stringValue().to_string();
        let size = match crate::vmlib::disk_image::parse_size(&typed) {
            Ok(size) => crate::vmlib::disk_image::round_up_mib(size),
            Err(_) => {
                self::alert(
                    mtm,
                    "This is not a size",
                    &format!(
                        "{:?} is not a size. Use \"32G\", \"64GiB\" or \"1T\".",
                        typed.trim()
                    ),
                );
                return;
            }
        };
        let iv = self.ivars();
        // Every disk the definition names counts, its file there or not; so do the detached,
        // which Keep can bring back.
        let mut taken = self.attached_images(None);
        if let Some(o) = iv.opened.borrow().as_ref() {
            taken.extend(o.disks.iter().map(|d| d.path.clone()));
        }
        let path = s::blank_disk_path(&iv.bundle, &taken);
        iv.added.borrow_mut().push(NewDisk::Blank { path, size });
        self.added_changed();
    }

    fn added_changed(&self) {
        self.rebuild_added();
        self.update();
    }

    /// One row per disk Save attaches: what it is, and Remove.
    fn rebuild_added(&self) {
        let mtm = self.mtm();
        let iv = self.ivars();
        let controls = iv.controls.borrow();
        let Some(c) = controls.as_ref() else {
            return;
        };
        for view in c.added_list.views().iter() {
            c.added_list.removeView(&view);
        }
        let builder = SectionBuilder::new(self, mtm);
        let mut buttons = Vec::new();
        let added = iv.added.borrow().clone();
        for (i, disk) in added.iter().enumerate() {
            let name = disk
                .path()
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| disk.path().display().to_string());
            let image = NSTextField::labelWithString(&NSString::from_str(&name), mtm);
            image.setLineBreakMode(objc2_app_kit::NSLineBreakMode::ByTruncatingMiddle);
            image
                .widthAnchor()
                .constraintLessThanOrEqualToConstant(220.0)
                .setActive(true);
            let what = match disk {
                NewDisk::Blank { size, .. } => {
                    format!("new, {} — made when you save", human_bytes(*size))
                }
                NewDisk::Existing { path, format } => {
                    // What the image is by its own bytes, which is how the worker opens it.
                    match crate::vmlib::disk_image::inspect(path, *format) {
                        Ok(i) if i.kind == crate::vmlib::disk_image::Kind::Qcow2 => {
                            format!("qcow2, {}", human_bytes(i.len))
                        }
                        Ok(i) => human_bytes(i.len),
                        Err(_) => String::new(),
                    }
                }
            };
            let note = small_label(mtm, &what);
            // SAFETY: standard target/action wiring; the owner outlives its window's controls.
            let remove = unsafe {
                NSButton::buttonWithTitle_target_action(
                    &NSString::from_str("Remove"),
                    Some(self.as_ref()),
                    Some(sel!(diskRemoveClicked:)),
                    mtm,
                )
            };
            remove.setTag(i as NSInteger);
            buttons.push(remove.clone());
            let shown = iv.bundle.resolve_path(disk.path()).display().to_string();
            builder.row(
                &c.added_list,
                "New disk",
                &[&image, &note, &remove],
                &format!("{shown}. Attached when you save."),
                None,
            );
        }
        drop(controls);
        *iv.added_buttons.borrow_mut() = buttons;
    }

    /// An image for a CD-ROM drive, from an open panel.
    /// Ask for a CD-ROM image for drive `drive` (`None`: a new drive). One the VM already has
    /// attached is refused here, since Save would not write it.
    fn pick_cdrom_image(&self, drive: Option<usize>) -> Option<PathBuf> {
        let panel = NSOpenPanel::openPanel(self.mtm());
        panel.setCanChooseFiles(true);
        panel.setCanChooseDirectories(false);
        panel.setAllowsMultipleSelection(false);
        panel.setTitle(Some(&NSString::from_str("Choose a CD-ROM Image")));
        if panel.runModal() != NSModalResponseOK {
            return None;
        }
        let path = panel
            .URL()
            .and_then(|u| u.path())
            .map(|p| PathBuf::from(p.to_string()))?;
        match s::cdrom_choice(&path, &self.attached_images(drive)) {
            Ok(()) => Some(path),
            Err(e) => {
                alert(
                    self.mtm(),
                    "This image cannot be attached",
                    &format!("{e:#}"),
                );
                None
            }
        }
    }

    fn cdroms_changed(&self) {
        self.rebuild_cdroms();
        self.update();
    }

    /// The supervisor of the VM while it runs: not while it is suspended or shutting down.
    fn running_pid(&self) -> Option<u32> {
        match self.ivars().state.get() {
            MachineState::Running { pid } => u32::try_from(pid).ok(),
            _ => None,
        }
    }

    /// Choose… or Eject on a running VM: change the disc in drive `i` now. A disc put in is also
    /// the one the settings name from here on; an ejected one stays named, because the drive
    /// stays in the machine until it is shut down.
    fn change_disc_now(&self, pid: u32, i: usize, insert: bool) {
        let mtm = self.mtm();
        let bundle = &self.ivars().bundle;
        let image = match insert {
            true => match self.pick_cdrom_image(Some(i)) {
                Some(path) => Some(bundle.resolve_path(&path)),
                None => return,
            },
            false => None,
        };
        let change = crate::media::Change {
            drive: i + 1,
            image: image.clone(),
        };
        if let Err(e) = crate::runtime_ctl::cdrom(pid, Some(&change)) {
            alert(mtm, "The disc could not be changed", &format!("{e:#}"));
            return;
        }
        let Some(image) = image else {
            alert(
                mtm,
                "The disc was ejected",
                &format!(
                    "The drive is empty until {name} stops. Its settings still name the disc, \
                     so it is back in the drive at the next start: to remove the drive, eject \
                     it here once {name} is shut down.",
                    name = bundle.shown_name()
                ),
            );
            return;
        };
        let Some(from) = self.ivars().opened.borrow().as_ref().map(|o| o.cfg.clone()) else {
            return;
        };
        let mut to = from.clone();
        if let Some(drive) = to.cdroms.get_mut(i) {
            drive.path = image;
        }
        if let Err(e) = bundle.save_changes(&from, &to) {
            alert(
                mtm,
                "The disc was changed, but not the settings",
                &format!(
                    "The guest has the new disc until it stops. The settings still name the \
                     old one: {e:#}"
                ),
            );
        }
        self.reload();
    }

    /// One row per CD-ROM drive in the list Save would write: its image, whether it is there,
    /// and Choose…/Eject.
    fn rebuild_cdroms(&self) {
        let mtm = self.mtm();
        let iv = self.ivars();
        let controls = iv.controls.borrow();
        let Some(c) = controls.as_ref() else {
            return;
        };
        for view in c.cdrom_list.views().iter() {
            c.cdrom_list.removeView(&view);
        }
        let builder = SectionBuilder::new(self, mtm);
        let mut buttons = Vec::new();
        let cdroms = iv.cdroms.borrow().clone();
        if cdroms.is_empty() {
            let none = small_label(mtm, "None");
            builder.row(
                &c.cdrom_list,
                "CD-ROM",
                &[&none],
                "No CD-ROM drive: the guest boots from its disk.",
                None,
            );
        }
        for (i, path) in cdroms.iter().enumerate() {
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.display().to_string());
            let image = NSTextField::labelWithString(&NSString::from_str(&name), mtm);
            image.setToolTip(Some(&NSString::from_str(&path.display().to_string())));
            image.setLineBreakMode(objc2_app_kit::NSLineBreakMode::ByTruncatingMiddle);
            image
                .widthAnchor()
                .constraintLessThanOrEqualToConstant(220.0)
                .setActive(true);
            let mut row: Vec<Retained<NSView>> =
                vec![Retained::into_super(Retained::into_super(image))];
            if let Some(problem) = s::cdrom_problem(&iv.bundle, path) {
                let note = small_label(mtm, problem);
                note.setTextColor(Some(&NSColor::systemRedColor()));
                row.push(Retained::into_super(Retained::into_super(note)));
            }
            for (title, action) in [
                ("Choose…", sel!(cdromChooseClicked:)),
                ("Eject", sel!(cdromEjectClicked:)),
            ] {
                // SAFETY: standard target/action wiring; the owner outlives its window's controls.
                let b = unsafe {
                    NSButton::buttonWithTitle_target_action(
                        &NSString::from_str(title),
                        Some(self.as_ref()),
                        Some(action),
                        mtm,
                    )
                };
                b.setTag(i as NSInteger);
                buttons.push(b.clone());
                row.push(Retained::into_super(Retained::into_super(b)));
            }
            let views: Vec<&NSView> = row.iter().map(|v| &**v).collect();
            let shown = iv.bundle.resolve_path(path).display().to_string();
            builder.row(&c.cdrom_list, "CD-ROM", &views, &shown, None);
        }
        drop(controls);
        *iv.cdrom_buttons.borrow_mut() = buttons;
    }

    /// Closing with edits: Save, Don't Save or Cancel. `true` lets the window close.
    fn confirm_discard(&self) -> bool {
        if !self.is_dirty() {
            return true;
        }
        let mtm = self.mtm();
        let alert = NSAlert::new(mtm);
        let title = self
            .window()
            .map(|w| w.title().to_string())
            .unwrap_or_default();
        let name = title.strip_suffix(" — Settings").unwrap_or(&title);
        alert.setMessageText(&NSString::from_str(&format!(
            "Save your changes to the settings of “{name}”?"
        )));
        alert.setInformativeText(&NSString::from_str(
            "If you don't save, your changes are lost.",
        ));
        alert.addButtonWithTitle(&NSString::from_str("Save"));
        alert.addButtonWithTitle(&NSString::from_str("Don't Save"));
        alert.addButtonWithTitle(&NSString::from_str("Cancel"));
        match alert.runModal() {
            r if r == NSAlertFirstButtonReturn => self.save(),
            r if r == NSAlertSecondButtonReturn => true,
            _ => false,
        }
    }

    fn arm_tpm_reset(&self) {
        let mtm = self.mtm();
        let alert = NSAlert::new(mtm);
        alert.setMessageText(&NSString::from_str(&format!(
            "Reset the TPM for “{}”?",
            self.ivars().bundle.shown_name()
        )));
        alert.setInformativeText(&NSString::from_str(
            "A fresh TPM is created the next time the VM starts. Every secret sealed to the \
             current one — disk-encryption keys, keys, certificates — becomes unrecoverable, \
             and this can't be undone. The reset is carried out when you click Save.",
        ));
        alert.addButtonWithTitle(&NSString::from_str("Reset TPM"));
        alert.addButtonWithTitle(&NSString::from_str("Cancel"));
        if alert.runModal() != NSAlertFirstButtonReturn {
            return;
        }
        self.ivars().tpm_reset_armed.set(true);
        self.update();
    }
}

/// Builds the section views and the controls in them.
struct SectionBuilder<'a> {
    owner: &'a SettingsWindow,
    mtm: MainThreadMarker,
}

impl<'a> SectionBuilder<'a> {
    fn new(owner: &'a SettingsWindow, mtm: MainThreadMarker) -> Self {
        SectionBuilder { owner, mtm }
    }

    fn build(
        &mut self,
        cfg: &VmConfig,
        form: &Form,
        nic_choices: &[NicChoice],
        resolutions: &[(u32, u32)],
        cpu_values: &[u8],
        disks: &[DiskView],
    ) -> (Vec<Retained<NSView>>, Controls) {
        let mtm = self.mtm;
        let mut pages: Vec<Retained<NSStackView>> = SECTIONS
            .iter()
            .map(|(t, _, sub)| self.page(t, sub))
            .collect();

        // General.
        let name = self.field(&form.name, 260.0);
        name.setPlaceholderString(Some(&NSString::from_str(
            &self.owner.ivars().bundle.dir_name(),
        )));
        self.row(
            &pages[GENERAL],
            "Name",
            &[&name],
            "Shown in the control center and the VM window.",
            None,
        );
        let mut colour_titles = vec!["Automatic".to_string()];
        colour_titles.extend(crate::vmlib::colour::PALETTE.iter().map(|c| {
            let mut t = c.to_string();
            t[..1].make_ascii_uppercase();
            t
        }));
        let colour = self.popup(
            &colour_titles.iter().map(String::as_str).collect::<Vec<_>>(),
            &[],
            form.colour.map_or(0, |c| c as isize + 1),
        );
        for i in 0..crate::vmlib::colour::PALETTE.len() {
            if let Some(item) = colour.itemAtIndex(i as isize + 1) {
                item.setImage(swatch(i).as_deref());
            }
        }
        self.row(
            &pages[GENERAL],
            "Colour",
            &[&colour],
            "Its swatch and tile in the control center. Automatic gives it one no other machine has.",
            None,
        );
        let location = small_label(mtm, &self.owner.ivars().bundle.path.display().to_string());
        location.setSelectable(true);
        self.row(&pages[GENERAL], "Location", &[&location], "", None);

        // Processors & Memory.
        let cpu_titles: Vec<String> = cpu_values.iter().map(u8::to_string).collect();
        let cpus = self.popup(
            &cpu_titles.iter().map(String::as_str).collect::<Vec<_>>(),
            &[],
            cpu_values.iter().position(|&n| n == form.cpus).unwrap_or(0) as isize,
        );
        let cpus_note = small_label(mtm, &format!("of {} on this Mac", s::host_cpus()));
        let cpus_lock = lock_note(mtm, "Locked while the VM is suspended.");
        self.row(
            &pages[PROCESSORS],
            "Virtual CPUs",
            &[&cpus, &cpus_note],
            "How many CPUs the guest sees.",
            Some(&cpus_lock),
        );
        let cpu_reclaim = self.popup(
            &s::CPU_RECLAIM_CHOICES,
            &s::CPU_RECLAIM_TIPS,
            s::cpu_reclaim_index(form.cpu_reclaim),
        );
        self.row(
            &pages[PROCESSORS],
            "CPU reclaim",
            &[&cpu_reclaim],
            "Hands idle virtual CPUs back to the Mac.",
            None,
        );
        let memory = self.field(&form.memory, 90.0);
        memory.setToolTip(Some(&NSString::from_str(
            "\"8G\", \"8GiB\", or a number of MiB. The guest starts smaller and grows as Linux \
             needs it.",
        )));
        let memory_note = small_label(
            mtm,
            &s::host_memory_bytes()
                .map(|b| format!("of {} on this Mac", s::gb(b)))
                .unwrap_or_default(),
        );
        let memory_lock = lock_note(mtm, "Locked while the VM is suspended.");
        self.row(
            &pages[PROCESSORS],
            "Memory",
            &[&memory, &memory_note],
            "The most RAM the guest can have.",
            Some(&memory_lock),
        );
        let reclaim = self.popup(
            &s::RECLAIM_CHOICES,
            &s::RECLAIM_TIPS,
            s::reclaim_index(form.reclaim),
        );
        self.row(
            &pages[PROCESSORS],
            "Reclaim",
            &[&reclaim],
            "How readily idle guest memory goes back to the Mac.",
            None,
        );
        let granule = self.popup(
            &s::GRANULE_CHOICES,
            &s::GRANULE_TIPS,
            s::granule_index(form.granule),
        );
        let granule_lock = lock_note(mtm, "Locked while the VM is suspended.");
        self.row(
            &pages[PROCESSORS],
            "Memory pages",
            &[&granule],
            "Must suit the page size of the guest's kernel.",
            Some(&granule_lock),
        );

        // Display.
        let display = self.popup(
            &s::DISPLAY_CHOICES,
            &s::DISPLAY_TIPS,
            s::display_index(form.resolution),
        );
        let display_lock = lock_note(mtm, "Locked while the VM is suspended.");
        self.row(
            &pages[DISPLAY],
            "Resolution",
            &[&display],
            "How the guest's resolution follows the window.",
            Some(&display_lock),
        );
        let res_titles: Vec<String> = resolutions
            .iter()
            .map(|(w, h)| format!("{w} × {h}"))
            .collect();
        let resolution = self.popup(
            &res_titles.iter().map(String::as_str).collect::<Vec<_>>(),
            &[],
            s::resolution_index(form.resolution, resolutions),
        );
        self.row(
            &pages[DISPLAY],
            "Fixed size",
            &[&resolution],
            "Used with Fixed Size.",
            None,
        );
        let notch = self.popup(
            &s::NOTCH_CHOICES,
            &s::NOTCH_TIPS,
            s::notch_index(form.notch),
        );
        self.row(
            &pages[DISPLAY],
            "Notch",
            &[&notch],
            "Full screen on a MacBook's built-in display.",
            None,
        );
        let hold_titles = s::hold_titles();
        let hold_tips = s::hold_tips();
        let hold = self.popup(
            &hold_titles.iter().map(String::as_str).collect::<Vec<_>>(),
            &hold_tips.iter().map(String::as_str).collect::<Vec<_>>(),
            s::hold_index(form.edge_hold),
        );
        self.row(
            &pages[DISPLAY],
            "Edge hold",
            &[&hold],
            "How firmly the pointer stays in a full-screen guest. Needs Accessibility permission.",
            None,
        );
        let metal = self.checkbox("Metal transport", form.metal && s::metal_possible(cfg));
        metal.setToolTip(Some(&NSString::from_str(
            "Only a guest with Limina's GPU drivers uses it; any other keeps rendering as before, \
             so turning it on is harmless.",
        )));
        let metal_help = if s::metal_possible(cfg) {
            "Experimental: Limina's own GPU transport to Metal."
        } else {
            "Not available: this VM's GPU is software 2D only."
        };
        self.row(&pages[DISPLAY], "GPU", &[&metal], metal_help, None);

        // Network.
        let nic_titles: Vec<String> = nic_choices.iter().map(NicChoice::title).collect();
        let nic_tips: Vec<String> = nic_choices.iter().map(NicChoice::tip).collect();
        let network = self.popup(
            &nic_titles.iter().map(String::as_str).collect::<Vec<_>>(),
            &nic_tips.iter().map(String::as_str).collect::<Vec<_>>(),
            s::nic_index(cfg.network(), nic_choices),
        );
        for (i, choice) in nic_choices.iter().enumerate() {
            if let Some(item) = network.itemAtIndex(i as isize) {
                item.setTag(if *choice == NicChoice::Nat {
                    NAT_TAG
                } else {
                    0
                });
            }
        }
        let network_lock = lock_note(mtm, "Locked while the VM is suspended.");
        self.row(
            &pages[NETWORK],
            "Network",
            &[&network],
            "How the guest reaches the network.",
            Some(&network_lock),
        );
        let ssh = self.field(&form.ssh_port, 70.0);
        ssh.setToolTip(Some(&NSString::from_str(
            "A running VM's forward can also be moved from the control center until it stops.",
        )));
        let ssh_note = small_label(mtm, "0 = automatic");
        self.row(
            &pages[NETWORK],
            "SSH port",
            &[&ssh, &ssh_note],
            "The port on this Mac forwarded to the guest's SSH, with NAT.",
            None,
        );

        // Disks.
        let mut disk_sizes = Vec::new();
        let mut disk_locks = Vec::new();
        let mut disk_detach = Vec::new();
        let mut disk_detached_notes = Vec::new();
        if disks.is_empty() {
            let none = small_label(mtm, "None");
            self.row(&pages[DISKS], "Disk", &[&none], "", None);
        }
        for (i, disk) in disks.iter().enumerate() {
            let label = if disks.len() == 1 {
                "Disk".to_string()
            } else {
                format!("Disk {}", i + 1)
            };
            let size = self.field(&disk.size_text(), 90.0);
            size.setToolTip(Some(&NSString::from_str(
                "\"64G\", \"64GiB\" or \"1T\". A disk can only be made bigger.",
            )));
            let used = match disk.image {
                Some(img) if img.kind != crate::vmlib::disk_image::Kind::Device => {
                    format!("{} used on this Mac", human_bytes(img.allocated))
                }
                Some(_) => "a block device".to_string(),
                None => "not found".to_string(),
            };
            let note = small_label(mtm, &used);
            if disk.image.is_none() {
                note.setTextColor(Some(&NSColor::systemRedColor()));
            }
            let mut help = disk.shown.clone();
            if disk.ro {
                help.push_str(" (read-only)");
            }
            help.push_str(match disk.growable() {
                Ok(()) => {
                    ". Type a bigger size to grow it when you save. The guest then has to grow its \
                     partition and file system into the new space."
                }
                Err(_) if disk.image.is_none() => ".",
                Err(_) => "",
            });
            if let (Err(why), Some(_)) = (disk.growable(), disk.image) {
                help.push_str(&format!(". It cannot be grown here: {why}."));
            }
            let lock = lock_note(mtm, "Locked while the VM is suspended.");
            let detached_note = small_label(mtm, "Detached when you save");
            detached_note.setTextColor(Some(&NSColor::systemOrangeColor()));
            detached_note.setHidden(true);
            // The first disk is the one the VM starts from.
            let detach = (i > 0).then(|| {
                // SAFETY: standard target/action wiring; the owner outlives its window's controls.
                let b = unsafe {
                    NSButton::buttonWithTitle_target_action(
                        &NSString::from_str("Detach"),
                        Some(self.owner.as_ref()),
                        Some(sel!(diskDetachClicked:)),
                        mtm,
                    )
                };
                b.setTag(i as NSInteger);
                b.setToolTip(Some(&NSString::from_str(
                    "Takes the disk out of this VM when you save. Its image stays where it is.",
                )));
                b
            });
            let mut line: Vec<&NSView> = vec![&size, &note];
            if let Some(b) = &detach {
                line.push(b);
            }
            line.push(&detached_note);
            self.row(&pages[DISKS], &label, &line, &help, Some(&lock));
            disk_sizes.push(size);
            disk_locks.push(lock);
            disk_detach.push(detach);
            disk_detached_notes.push(detached_note);
        }
        let added_list = vstack(mtm, 14.0);
        pages[DISKS].addView_inGravity(&added_list, NSStackViewGravity::Top);
        // SAFETY: standard target/action wiring; the owner outlives its window's controls.
        let (disk_attach, disk_new) = unsafe {
            (
                NSButton::buttonWithTitle_target_action(
                    &NSString::from_str("Add Disk Image…"),
                    Some(self.owner.as_ref()),
                    Some(sel!(diskAttachClicked:)),
                    mtm,
                ),
                NSButton::buttonWithTitle_target_action(
                    &NSString::from_str("New Disk…"),
                    Some(self.owner.as_ref()),
                    Some(sel!(diskNewClicked:)),
                    mtm,
                ),
            )
        };
        let attach_lock = lock_note(mtm, "Locked while the VM is suspended.");
        self.row(
            &pages[DISKS],
            "",
            &[&disk_attach, &disk_new],
            "Attach a disk image you already have, or make a new, empty one in this VM's folder. \
             Either is attached when you save.",
            Some(&attach_lock),
        );
        let cdrom_list = vstack(mtm, 14.0);
        pages[DISKS].addView_inGravity(&cdrom_list, NSStackViewGravity::Top);
        // SAFETY: standard target/action wiring; the owner outlives its window's controls.
        let cdrom_add = unsafe {
            NSButton::buttonWithTitle_target_action(
                &NSString::from_str("Add CD-ROM…"),
                Some(self.owner.as_ref()),
                Some(sel!(cdromAddClicked:)),
                mtm,
            )
        };
        let cdrom_lock = lock_note(mtm, "Locked while the VM is suspended.");
        self.row(
            &pages[DISKS],
            "",
            &[&cdrom_add],
            "An installer or other disk image, which the guest sees as a CD in a drive of its own. \
             It is attached read-only.",
            Some(&cdrom_lock),
        );

        // Not a setting: it is asked of the next start and gone once that start took it.
        // SAFETY: standard checkbox constructor and target/action wiring.
        let boot_cdrom = unsafe {
            NSButton::checkboxWithTitle_target_action(
                &NSString::from_str("Start from the CD-ROM next time"),
                Some(self.owner.as_ref()),
                Some(sel!(bootCdromClicked:)),
                mtm,
            )
        };
        self.row(
            &pages[DISKS],
            "",
            &[&boot_cdrom],
            "A system installed on the disk otherwise always starts first, and the CD-ROM is \
             only reached when the disk has nothing to start. Ticking this takes effect at \
             once, with nothing to save: it applies to the next start that is not a resume, \
             and clears itself.",
            None,
        );

        // Security.
        let tpm = self.checkbox("Enabled", form.tpm);
        tpm.setToolTip(Some(&NSString::from_str(
            "Stock Linux uses it through its built-in driver. Its state is kept in the VM's \
             bundle, so a copy of the VM carries the same TPM and everything sealed to it.",
        )));
        let tpm_reset = unsafe {
            NSButton::buttonWithTitle_target_action(
                &NSString::from_str("Reset TPM…"),
                Some(self.owner.as_ref()),
                Some(sel!(resetTpmClicked:)),
                mtm,
            )
        };
        let tpm_has_state = self.owner.ivars().bundle.tpm_state().exists();
        tpm_reset.setToolTip(Some(&NSString::from_str(if tpm_has_state {
            "Replaces the TPM with a fresh one at the next start. Every secret sealed to it \
             becomes unrecoverable. Carried out when you save."
        } else {
            "Nothing to reset yet: the TPM is created the first time the VM starts with it on."
        })));
        let tpm_lock = lock_note(mtm, "Locked while the VM is suspended.");
        self.row(
            &pages[SECURITY],
            "TPM 2.0",
            &[&tpm, &tpm_reset],
            "A virtual TPM the guest can seal secrets to, like disk-encryption keys.",
            Some(&tpm_lock),
        );

        // Advanced.
        let machine = self.popup(
            &s::MACHINE_CHOICES,
            &s::MACHINE_TIPS,
            s::machine_index(form.machine),
        );
        let machine_lock = lock_note(mtm, "Locked while the VM is suspended.");
        self.row(
            &pages[ADVANCED],
            "Machine",
            &[&machine],
            "How the hardware is described to the guest.",
            Some(&machine_lock),
        );
        let nested_ok = self.owner.ivars().caps.nested_supported;
        let nested = self.checkbox("Allow VMs inside this VM", form.nested && nested_ok);
        nested.setToolTip(Some(&NSString::from_str(
            "KVM and everything built on it: QEMU, libvirt, Kata, Android emulators, Firecracker. \
             Every context switch in the guest costs several times as much, even when no VM runs, and the guest's \
             own VMs get at most 64 GB of address space.",
        )));
        let nested_lock = lock_note(mtm, "Locked while the VM is suspended.");
        let nested_help = if nested_ok {
            "Lets the guest run virtual machines of its own."
        } else {
            "Not available: needs a Mac with an M3 or later."
        };
        self.row(
            &pages[ADVANCED],
            "Nested VMs",
            &[&nested],
            nested_help,
            Some(&nested_lock),
        );
        let short_steps = self.checkbox(
            "Keep in step with video",
            form.short_steps && cfg.hardware.snd,
        );
        short_steps.setToolTip(Some(&NSString::from_str(
            "For a guest without Limina's tools, where a video's sound can start up to a tenth of \
             a second late. At each start its PipeWire is told to pass sound on every 21 ms \
             instead of every 43. Nothing is written to its disk, and a value chosen in the guest \
             is left alone.",
        )));
        let short_steps_lock = lock_note(mtm, "Locked while the VM is suspended.");
        let short_steps_help = if cfg.hardware.snd {
            "Sets up shorter sound steps in the guest at each start."
        } else {
            "Not available: this VM has no sound device."
        };
        self.row(
            &pages[ADVANCED],
            "Sound",
            &[&short_steps],
            short_steps_help,
            Some(&short_steps_lock),
        );

        let views = pages
            .drain(..)
            .map(|page| Retained::into_super(scrolling(mtm, &page)))
            .collect();
        let controls = Controls {
            name,
            colour,
            cpus,
            memory,
            cpu_reclaim,
            reclaim,
            granule,
            display,
            resolution,
            notch,
            hold,
            metal,
            network,
            ssh,
            tpm,
            tpm_reset,
            machine,
            nested,
            short_steps,
            cpus_lock,
            memory_lock,
            granule_lock,
            machine_lock,
            network_lock,
            tpm_lock,
            nested_lock,
            short_steps_lock,
            display_lock,
            disk_sizes,
            disk_locks,
            disk_detach,
            disk_detached_notes,
            added_list,
            disk_attach,
            disk_new,
            disk_attach_lock: attach_lock,
            cdrom_list,
            cdrom_add,
            cdrom_lock,
            boot_cdrom,
        };
        (views, controls)
    }

    /// A section's page: its title, the line under it, then its rows.
    fn page(&self, title: &str, subtitle: &str) -> Retained<NSStackView> {
        let mtm = self.mtm;
        let page = vstack(mtm, 14.0);
        page.setEdgeInsets(NSEdgeInsets {
            top: 22.0,
            left: 24.0,
            bottom: 22.0,
            right: 24.0,
        });
        let heading = vstack(mtm, 3.0);
        let t = NSTextField::labelWithString(&NSString::from_str(title), mtm);
        t.setFont(Some(&NSFont::boldSystemFontOfSize(18.0)));
        heading.addView_inGravity(&t, NSStackViewGravity::Top);
        let sub = NSTextField::wrappingLabelWithString(&NSString::from_str(subtitle), mtm);
        sub.setTextColor(Some(&NSColor::secondaryLabelColor()));
        sub.setPreferredMaxLayoutWidth(LABEL_W + HELP_W);
        heading.addView_inGravity(&sub, NSStackViewGravity::Top);
        page.addView_inGravity(&heading, NSStackViewGravity::Top);
        page
    }

    /// One setting: its label on the left; on the right its controls, the explanation under
    /// them, and a note saying why it is locked when it is.
    fn row(
        &self,
        page: &NSStackView,
        label: &str,
        controls: &[&NSView],
        help: &str,
        lock: Option<&NSTextField>,
    ) {
        let mtm = self.mtm;
        let row = hstack(mtm, 12.0, NSLayoutAttribute::FirstBaseline);
        let text = if label.is_empty() {
            String::new()
        } else {
            format!("{label}:")
        };
        let l = NSTextField::labelWithString(&NSString::from_str(&text), mtm);
        l.setAlignment(NSTextAlignment::Right);
        l.widthAnchor()
            .constraintEqualToConstant(LABEL_W)
            .setActive(true);
        row.addView_inGravity(&l, NSStackViewGravity::Leading);

        let right = vstack(mtm, 5.0);
        let line = hstack(mtm, 8.0, NSLayoutAttribute::FirstBaseline);
        for c in controls {
            line.addView_inGravity(c, NSStackViewGravity::Leading);
        }
        right.addView_inGravity(&line, NSStackViewGravity::Top);
        if !help.is_empty() {
            let h = NSTextField::wrappingLabelWithString(&NSString::from_str(help), mtm);
            h.setFont(Some(&NSFont::systemFontOfSize(11.0)));
            h.setTextColor(Some(&NSColor::secondaryLabelColor()));
            h.setPreferredMaxLayoutWidth(HELP_W);
            h.widthAnchor()
                .constraintLessThanOrEqualToConstant(HELP_W)
                .setActive(true);
            right.addView_inGravity(&h, NSStackViewGravity::Top);
        }
        if let Some(lock) = lock {
            right.addView_inGravity(lock, NSStackViewGravity::Top);
        }
        row.addView_inGravity(&right, NSStackViewGravity::Leading);
        page.addView_inGravity(&row, NSStackViewGravity::Top);
    }

    /// A popup of `choices`; `tips[i]` (when given) explains choice `i`, after its name, while
    /// the pointer rests on it in the open menu, and on the closed popup while it is selected.
    fn popup(&self, choices: &[&str], tips: &[&str], selected: isize) -> Retained<NSPopUpButton> {
        let p = NSPopUpButton::initWithFrame_pullsDown(
            NSPopUpButton::alloc(self.mtm),
            rect(0.0, 0.0, 200.0, 26.0),
            false,
        );
        for (i, title) in choices.iter().enumerate() {
            p.addItemWithTitle(&NSString::from_str(title));
            if let (Some(tip), Some(item)) = (tips.get(i), p.lastItem()) {
                item.setToolTip(Some(&NSString::from_str(&format!("{title}: {tip}"))));
            }
        }
        p.selectItemAtIndex(selected);
        // SAFETY: standard target/action wiring; the owner outlives its window's controls.
        unsafe {
            p.setTarget(Some(self.owner.as_ref()));
            p.setAction(Some(sel!(settingChanged:)));
        }
        p
    }

    fn field(&self, value: &str, width: f64) -> Retained<NSTextField> {
        let f = NSTextField::textFieldWithString(&NSString::from_str(value), self.mtm);
        f.widthAnchor()
            .constraintEqualToConstant(width)
            .setActive(true);
        // SAFETY: the owner implements the protocol and outlives its window's controls.
        unsafe { f.setDelegate(Some(ProtocolObject::from_ref(self.owner))) };
        f
    }

    fn checkbox(&self, title: &str, on: bool) -> Retained<NSButton> {
        // SAFETY: standard checkbox constructor and target/action wiring.
        let b = unsafe {
            NSButton::checkboxWithTitle_target_action(
                &NSString::from_str(title),
                Some(self.owner.as_ref()),
                Some(sel!(settingChanged:)),
                self.mtm,
            )
        };
        b.setState(if on {
            NSControlStateValueOn
        } else {
            NSControlStateValueOff
        });
        b
    }
}

/// A page in a scroll view, pinned to the top so a short page does not float to the middle.
pub(super) fn scrolling(mtm: MainThreadMarker, page: &NSStackView) -> Retained<NSScrollView> {
    let scroll = NSScrollView::new(mtm);
    scroll.setHasVerticalScroller(true);
    scroll.setDrawsBackground(false);
    // The page sits at the top of a document view at least as tall as the clip: the page
    // keeps its own height (a stack stretched to the clip spreads its rows), and the clip view
    // being unflipped would otherwise hold a short document view at its bottom.
    let doc = NSView::new(mtm);
    doc.setTranslatesAutoresizingMaskIntoConstraints(false);
    page.setTranslatesAutoresizingMaskIntoConstraints(false);
    doc.addSubview(page);
    scroll.setDocumentView(Some(&doc));
    let clip = scroll.contentView();
    let fit = doc
        .heightAnchor()
        .constraintEqualToAnchor(&clip.heightAnchor());
    fit.setPriority(250.0);
    NSLayoutConstraint::activateConstraints(&NSArray::from_retained_slice(&[
        doc.topAnchor().constraintEqualToAnchor(&clip.topAnchor()),
        doc.leadingAnchor()
            .constraintEqualToAnchor(&clip.leadingAnchor()),
        doc.widthAnchor()
            .constraintEqualToAnchor(&clip.widthAnchor()),
        doc.heightAnchor()
            .constraintGreaterThanOrEqualToAnchor(&clip.heightAnchor()),
        fit,
        page.topAnchor().constraintEqualToAnchor(&doc.topAnchor()),
        page.leadingAnchor()
            .constraintEqualToAnchor(&doc.leadingAnchor()),
        page.trailingAnchor()
            .constraintEqualToAnchor(&doc.trailingAnchor()),
        page.bottomAnchor()
            .constraintLessThanOrEqualToAnchor(&doc.bottomAnchor()),
    ]));
    scroll
}

/// A sidebar row: the section's symbol and title.
fn sidebar_cell(mtm: MainThreadMarker, title: &str, symbol: &str) -> Retained<NSView> {
    let cell = NSTableCellView::new(mtm);
    let image = symbol_view(mtm, symbol);
    image.setTranslatesAutoresizingMaskIntoConstraints(false);
    let text = NSTextField::labelWithString(&NSString::from_str(title), mtm);
    text.setTranslatesAutoresizingMaskIntoConstraints(false);
    cell.addSubview(&image);
    cell.addSubview(&text);
    // SAFETY: plain property setters; the views are the cell's own subviews.
    unsafe {
        cell.setImageView(Some(&image));
        cell.setTextField(Some(&text));
    }
    NSLayoutConstraint::activateConstraints(&NSArray::from_retained_slice(&[
        image
            .leadingAnchor()
            .constraintEqualToAnchor_constant(&cell.leadingAnchor(), 6.0),
        image
            .centerYAnchor()
            .constraintEqualToAnchor(&cell.centerYAnchor()),
        image.widthAnchor().constraintEqualToConstant(18.0),
        text.leadingAnchor()
            .constraintEqualToAnchor_constant(&image.trailingAnchor(), 8.0),
        text.trailingAnchor()
            .constraintLessThanOrEqualToAnchor_constant(&cell.trailingAnchor(), -6.0),
        text.centerYAnchor()
            .constraintEqualToAnchor(&cell.centerYAnchor()),
    ]));
    Retained::into_super(cell)
}

fn symbol_view(mtm: MainThreadMarker, symbol: &str) -> Retained<NSImageView> {
    let image = NSImage::imageWithSystemSymbolName_accessibilityDescription(
        &NSString::from_str(symbol),
        None,
    )
    .unwrap_or_default();
    NSImageView::imageViewWithImage(&image, mtm)
}

/// A filled circle in palette colour `i`, for the Colour popup's items.
fn swatch(i: usize) -> Option<Retained<objc2_app_kit::NSImage>> {
    let img = objc2_app_kit::NSImage::imageWithSystemSymbolName_accessibilityDescription(
        &NSString::from_str("circle.fill"),
        None,
    )?;
    let colours = objc2_foundation::NSArray::from_retained_slice(&[super::view::tint(i)]);
    img.imageWithSymbolConfiguration(
        &objc2_app_kit::NSImageSymbolConfiguration::configurationWithPaletteColors(&colours),
    )
}

/// Bytes as people read them: "1.5 GB", "320 MB".
fn human_bytes(bytes: u64) -> String {
    if bytes >= 1 << 30 {
        s::gb(bytes)
    } else {
        format!("{} MB", bytes >> 20)
    }
}

/// Ask before growing disks: there is no making one smaller again.
fn confirm_grows(mtm: MainThreadMarker, grows: &[(PathBuf, u64)]) -> bool {
    let alert = NSAlert::new(mtm);
    let list: Vec<String> = grows
        .iter()
        .map(|(path, to)| {
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.display().to_string());
            format!("{name} to {}", human_bytes(*to))
        })
        .collect();
    alert.setMessageText(&NSString::from_str(&format!("Grow {}?", list.join(", "))));
    alert.setInformativeText(&NSString::from_str(
        "The new space is added, empty, at the end of the disk, and takes room on this Mac only as \
         the guest fills it. A disk cannot be made smaller again. To use the space, grow the \
         guest's partition and file system from inside it (GNOME Disks, or growpart followed by \
         resize2fs or btrfs filesystem resize).",
    ));
    alert.addButtonWithTitle(&NSString::from_str("Grow"));
    alert.addButtonWithTitle(&NSString::from_str("Cancel"));
    alert.runModal() == NSAlertFirstButtonReturn
}

fn small_label(mtm: MainThreadMarker, text: &str) -> Retained<NSTextField> {
    let l = NSTextField::labelWithString(&NSString::from_str(text), mtm);
    l.setFont(Some(&NSFont::systemFontOfSize(11.0)));
    l.setTextColor(Some(&NSColor::secondaryLabelColor()));
    l
}

/// Why a control is locked, under its explanation; hidden until it is.
fn lock_note(mtm: MainThreadMarker, text: &str) -> Retained<NSTextField> {
    let l = NSTextField::wrappingLabelWithString(&NSString::from_str(text), mtm);
    l.setToolTip(Some(&NSString::from_str(
        "A suspended VM resumes the way it was saved. Resume it and shut it down, or discard \
         the suspended session, to change this.",
    )));
    l.setFont(Some(&NSFont::systemFontOfSize(11.0)));
    l.setTextColor(Some(&NSColor::systemOrangeColor()));
    l.setPreferredMaxLayoutWidth(HELP_W);
    l.widthAnchor()
        .constraintLessThanOrEqualToConstant(HELP_W)
        .setActive(true);
    l.setHidden(true);
    l
}

fn vstack(mtm: MainThreadMarker, spacing: f64) -> Retained<NSStackView> {
    let v = NSStackView::stackViewWithViews(&NSArray::new(), mtm);
    v.setOrientation(NSUserInterfaceLayoutOrientation::Vertical);
    v.setAlignment(NSLayoutAttribute::Leading);
    v.setSpacing(spacing);
    v
}

fn hstack(mtm: MainThreadMarker, spacing: f64, align: NSLayoutAttribute) -> Retained<NSStackView> {
    let h = NSStackView::stackViewWithViews(&NSArray::new(), mtm);
    h.setOrientation(NSUserInterfaceLayoutOrientation::Horizontal);
    h.setAlignment(align);
    h.setSpacing(spacing);
    h
}

fn vertical_separator(mtm: MainThreadMarker) -> Retained<NSBox> {
    let b = NSBox::initWithFrame(NSBox::alloc(mtm), rect(0.0, 0.0, 1.0, 100.0));
    b.setBoxType(NSBoxType::Separator);
    b.setTranslatesAutoresizingMaskIntoConstraints(false);
    b
}

fn horizontal_separator(mtm: MainThreadMarker) -> Retained<NSBox> {
    let b = NSBox::initWithFrame(NSBox::alloc(mtm), rect(0.0, 0.0, 100.0, 1.0));
    b.setBoxType(NSBoxType::Separator);
    b.setTranslatesAutoresizingMaskIntoConstraints(false);
    b
}

fn alert(mtm: MainThreadMarker, title: &str, text: &str) {
    let alert = NSAlert::new(mtm);
    alert.setMessageText(&NSString::from_str(title));
    alert.setInformativeText(&NSString::from_str(text));
    alert.runModal();
}

fn rect(x: f64, y: f64, w: f64, h: f64) -> NSRect {
    NSRect::new(NSPoint::new(x, y), NSSize::new(w, h))
}

/// The line beside Save while nothing is wrong: what saving will do, and, with `boot_cdrom`, that
/// the next start is from the CD-ROM. That request is recorded when ticked, so with no edits
/// (`dirty`) the line says there is nothing to save, which a greyed Save alone does not.
fn status_note(name: &str, armed: bool, growing: bool, dirty: bool, boot_cdrom: bool) -> String {
    let saving = match (armed, growing) {
        (true, true) => {
            "The TPM is reset and the disks grown when you save. Changes apply the next time the \
             VM starts."
        }
        (true, false) => {
            "The TPM is reset when you save. Changes apply the next time the VM starts."
        }
        (false, true) => {
            "The disks are grown when you save. Changes apply the next time the VM starts."
        }
        (false, false) => "Changes apply the next time the VM starts.",
    };
    match (boot_cdrom, dirty || armed || growing) {
        (false, _) => saving.to_string(),
        (true, false) => {
            format!("{name} will start from the CD-ROM next time. Nothing to save.")
        }
        (true, true) => format!("{name} will start from the CD-ROM next time. {saving}"),
    }
}

/// Why the settings of a machine that is up cannot be changed, and what to do about it. `dirty`:
/// there are changes waiting in the window.
fn why_locked(name: &str, state: MachineState, dirty: bool) -> String {
    match (state, dirty) {
        (MachineState::Stopping { .. }, false) => {
            format!("{name} is shutting down. Its settings can be changed once it has stopped.")
        }
        (MachineState::Stopping { .. }, true) => format!(
            "{name} is shutting down. Your changes are kept: save them once it has stopped."
        ),
        (MachineState::Parked { .. }, false) => {
            format!(
                "{name} is suspended, with its window open. Close its window to change its settings."
            )
        }
        (MachineState::Parked { .. }, true) => format!(
            "{name} is suspended, with its window open. Your changes are kept: close its window \
             to save them."
        ),
        (_, false) => format!("{name} is running. Shut it down to change its settings."),
        (_, true) => {
            format!("{name} is running. Your changes are kept: shut it down to save them.")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_status_line_says_a_cdrom_start_is_recorded_and_needs_no_save() {
        let plain = "Changes apply the next time the VM starts.";
        assert_eq!(status_note("debian", false, false, false, false), plain);
        assert_eq!(status_note("debian", false, false, true, false), plain);
        assert_eq!(
            status_note("debian", false, false, false, true),
            "debian will start from the CD-ROM next time. Nothing to save."
        );
        // With edits waiting there is something to save, and the line still says both.
        let both = status_note("debian", false, true, true, true);
        assert!(both.starts_with("debian will start from the CD-ROM next time. "));
        assert!(both.ends_with(
            "The disks are grown when you save. Changes apply the next time the VM starts."
        ));
        assert!(!both.contains("Nothing to save"));
    }

    #[test]
    fn the_lock_note_says_what_the_machine_is_doing() {
        let pid = 7;
        for (state, says) in [
            (MachineState::Running { pid }, "is running"),
            (MachineState::Stopping { pid }, "is shutting down"),
            (MachineState::Parked { pid }, "is suspended"),
        ] {
            for dirty in [false, true] {
                let note = why_locked("Fedora", state, dirty);
                assert!(note.starts_with(&format!("Fedora {says}")), "{note}");
                assert_eq!(note.contains("Your changes are kept"), dirty, "{note}");
            }
        }
    }
}
