// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! A VM's Settings window: a sidebar of sections (General, Processors & Memory, Display,
//! Network, Security, Advanced) and, beside it, the selected section's settings, each with its
//! explanation written out underneath rather than behind a "?".
//!
//! One window per VM, opened from the control center and kept by it (the center holds the
//! only strong reference; AppKit's delegate and data-source links are weak). Nothing is written
//! until Save, Save checks the values the way the CLI does, every change applies the next time
//! the VM starts, and a TPM reset is only carried out by the Save that follows it. While the VM runs the window shows
//! the settings but does not let them change; the center tells it when that flips
//! ([`SettingsWindow::set_state`]).
//!
//! "Edited" is decided by comparing the `vm.toml` Save would write now with the one it would
//! have written when the window opened, so there is no per-control bookkeeping to forget.

use std::cell::{Cell, RefCell};

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSAlert, NSAlertFirstButtonReturn, NSAlertSecondButtonReturn, NSBackingStoreType, NSBox,
    NSBoxType, NSButton, NSColor, NSControl, NSControlStateValueOff, NSControlStateValueOn,
    NSControlTextEditingDelegate, NSFont, NSImage, NSImageView, NSLayoutAttribute,
    NSLayoutConstraint, NSPopUpButton, NSScrollView, NSStackView, NSStackViewGravity,
    NSTableCellView, NSTableColumn, NSTableView, NSTableViewDataSource, NSTableViewDelegate,
    NSTableViewStyle, NSTextAlignment, NSTextField, NSTextFieldDelegate,
    NSUserInterfaceLayoutOrientation, NSView, NSWindow, NSWindowDelegate, NSWindowStyleMask,
};
use objc2_foundation::{
    NSArray, NSEdgeInsets, NSIndexSet, NSInteger, NSNotification, NSObject, NSObjectProtocol,
    NSPoint, NSRect, NSSize, NSString,
};

use super::model::VmRow;
use super::settings::{self as s, Caps, Form, NicChoice};
use crate::vmlib::bundle::VmBundle;
use crate::vmlib::schema::{DisplayResolution, VmConfig};

/// The sidebar's sections: title, SF symbol, and the line under the section's title.
const SECTIONS: [(&str, &str, &str); 6] = [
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
const SECURITY: usize = 4;
const ADVANCED: usize = 5;

const SIDEBAR_W: f64 = 200.0;
const LABEL_W: f64 = 130.0;
const HELP_W: f64 = 400.0;

/// The tag the Network popup's NAT item carries, so its action can tell it apart.
const NAT_TAG: isize = 1;

/// The controls, kept to read the form back and to enable/disable them as the VM's state and
/// the other controls change.
struct Controls {
    name: Retained<NSTextField>,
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
    /// The notes that say why a control is locked, shown only while it is.
    granule_lock: Retained<NSTextField>,
    machine_lock: Retained<NSTextField>,
    tpm_lock: Retained<NSTextField>,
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
    running: Cell<bool>,
    suspended: Cell<bool>,
    tpm_reset_armed: Cell<bool>,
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
            running: Cell::new(row.running),
            suspended: Cell::new(row.suspended),
            tpm_reset_armed: Cell::new(false),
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
    pub fn set_state(&self, running: bool, suspended: bool) {
        let iv = self.ivars();
        if iv.running.get() == running && iv.suspended.get() == suspended {
            return;
        }
        iv.running.set(running);
        iv.suspended.set(suspended);
        // A pending TPM reset was confirmed for a stopped VM; once it runs or is suspended the
        // TPM lives in the guest or its saved session, and deleting its state would leave a
        // session the worker refuses to resume. It has to be asked for again.
        if running || suspended {
            iv.tpm_reset_armed.set(false);
        }
        // A suspended VM resumes with the page size and machine it was saved with: show those,
        // rather than an edit Save would no longer write.
        if suspended
            && let (Some(c), Some(o)) = (iv.controls.borrow().as_ref(), iv.opened.borrow().as_ref())
        {
            c.granule
                .selectItemAtIndex(s::granule_index(o.cfg.hardware.ipa_granule));
            c.machine
                .selectItemAtIndex(s::machine_index(o.cfg.hardware.machine));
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
            suspended: iv.suspended.get() && !iv.running.get(),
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
        let nic_choices = s::nic_choices(cfg.networks.first(), &uplinks);
        let resolutions = s::resolution_choices(cfg.display.resolution);
        let max_cpus = s::host_cpus().max(cfg.hardware.cpus).max(1);
        let cpu_values: Vec<u8> = (1..=max_cpus).collect();
        let tpm_has_state = iv.bundle.tpm_state().exists();
        let form = Form::from_config(&cfg, &nic_choices);

        let mut built = SectionBuilder::new(self, mtm);
        let (sections, controls) =
            built.build(&cfg, &form, &nic_choices, &resolutions, &cpu_values);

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
        });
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
            cpus,
            memory: c.memory.stringValue().to_string(),
            cpu_reclaim: s::cpu_reclaim_from_index(c.cpu_reclaim.indexOfSelectedItem()),
            reclaim: s::reclaim_from_index(c.reclaim.indexOfSelectedItem()),
            granule: s::granule_from_index(c.granule.indexOfSelectedItem()),
            machine: s::machine_from_index(c.machine.indexOfSelectedItem()),
            nested: c.nested.state() == NSControlStateValueOn,
            tpm: c.tpm.state() == NSControlStateValueOn,
            nic,
            ssh_port: c.ssh.stringValue().to_string(),
            resolution,
            notch: s::notch_from_index(c.notch.indexOfSelectedItem()),
            edge_hold: s::hold_from_index(c.hold.indexOfSelectedItem(), current_hold),
            metal: c.metal.state() == NSControlStateValueOn,
        })
    }

    /// What Save would write now: the configuration, or why the values cannot be saved.
    fn candidate(&self) -> Option<anyhow::Result<VmConfig>> {
        let form = self.read_form()?;
        let opened = self.ivars().opened.borrow();
        let o = opened.as_ref()?;
        Some(form.apply(&o.cfg, self.caps_now()))
    }

    fn is_dirty(&self) -> bool {
        if self.ivars().tpm_reset_armed.get() {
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
        let running = iv.running.get();
        let suspended = iv.suspended.get() && !running;
        let armed = iv.tpm_reset_armed.get();
        let candidate = self.candidate();
        let dirty = self.is_dirty();

        if let (Some(c), Some(o)) = (iv.controls.borrow().as_ref(), iv.opened.borrow().as_ref()) {
            let live = !running;
            let always: [&NSControl; 10] = [
                &c.name,
                &c.cpus,
                &c.memory,
                &c.cpu_reclaim,
                &c.reclaim,
                &c.display,
                &c.notch,
                &c.hold,
                &c.network,
                &c.tpm,
            ];
            for control in always {
                control.setEnabled(live);
            }
            c.granule.setEnabled(live && !suspended);
            c.machine.setEnabled(live && !suspended);
            c.nested.setEnabled(live && iv.caps.nested_supported);
            c.metal.setEnabled(live && s::metal_possible(&o.cfg));
            c.resolution
                .setEnabled(live && c.display.indexOfSelectedItem() == s::DISPLAY_FIXED_INDEX);
            c.ssh
                .setEnabled(live && c.network.selectedItem().is_some_and(|i| i.tag() == NAT_TAG));
            c.tpm_reset
                .setEnabled(live && !suspended && !armed && o.tpm_has_state);
            c.tpm_reset.setTitle(&NSString::from_str(if armed {
                "Will Reset on Save"
            } else {
                "Reset TPM…"
            }));
            c.granule_lock.setHidden(!suspended);
            c.machine_lock.setHidden(!suspended);
            c.tpm_lock.setHidden(!suspended);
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
            text.setStringValue(&NSString::from_str(&if dirty {
                format!("{name} is running. Your changes are kept: shut it down to save them.")
            } else {
                format!("{name} is running. Shut it down to change its settings.")
            }));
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
                    let text = if armed {
                        "The TPM is reset when you save. Changes apply the next time the VM starts."
                    } else {
                        "Changes apply the next time the VM starts."
                    };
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
        let bundle = &self.ivars().bundle;
        let running = crate::vmlib::runtime::status(bundle).is_running();
        let suspended = !running && bundle.snapshot_bin().exists();
        self.set_state(running, suspended);
        if self.ivars().running.get() {
            alert(
                mtm,
                "The VM is running",
                "Shut it down to save these settings. Your changes stay in this window until then.",
            );
            return false;
        }
        let cfg = match self.candidate() {
            Some(Ok(cfg)) => cfg,
            Some(Err(e)) => {
                alert(mtm, "These settings cannot be saved", &format!("{e}"));
                return false;
            }
            None => return false,
        };
        if let Err(e) = bundle.save(&cfg) {
            alert(mtm, "Could not save the settings", &format!("{e:#}"));
            return false;
        }
        // Only now, once the configuration is on disk: delete tpm.state so the next start
        // makes a fresh TPM. Ok(false) (nothing to remove) is a no-op, not an error.
        if self.ivars().tpm_reset_armed.get()
            && let Err(e) = bundle.reset_tpm()
        {
            alert(mtm, "Could not reset the TPM", &format!("{e:#}"));
        }
        self.reload();
        true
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
            self.ivars().bundle.dir_name()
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
            "Shown in the control center and the VM window. Leave it empty to use the name of \
             the VM's folder.",
            None,
        );
        let location = small_label(mtm, &self.owner.ivars().bundle.path.display().to_string());
        location.setSelectable(true);
        self.row(&pages[GENERAL], "Location", &[&location], "", None);

        // Processors & Memory.
        let cpu_titles: Vec<String> = cpu_values.iter().map(u8::to_string).collect();
        let cpus = self.popup(
            &cpu_titles.iter().map(String::as_str).collect::<Vec<_>>(),
            cpu_values.iter().position(|&n| n == form.cpus).unwrap_or(0) as isize,
        );
        let cpus_note = small_label(mtm, &format!("of {} on this Mac", s::host_cpus()));
        self.row(
            &pages[PROCESSORS],
            "Virtual CPUs",
            &[&cpus, &cpus_note],
            "How many CPUs the guest sees.",
            None,
        );
        let cpu_reclaim = self.popup(
            &s::CPU_RECLAIM_CHOICES,
            s::cpu_reclaim_index(form.cpu_reclaim),
        );
        self.row(
            &pages[PROCESSORS],
            "CPU reclaim",
            &[&cpu_reclaim],
            "Whether idle virtual CPUs are handed back to the Mac while the guest has nothing to \
             run, and taken up again as soon as it has work. Off keeps every vCPU running, and \
             is the safe choice: while CPUs are handed back the guest reports fewer of them, so \
             a build started at that moment can size itself to the smaller number and stay there \
             for its whole run. Light gives back at most half of them; Moderate goes down to \
             two; Aggressive to one.",
            None,
        );
        let memory = self.field(&form.memory, 90.0);
        let memory_note = small_label(
            mtm,
            &s::host_memory_bytes()
                .map(|b| format!("of {} on this Mac", s::gb(b)))
                .unwrap_or_default(),
        );
        self.row(
            &pages[PROCESSORS],
            "Memory",
            &[&memory, &memory_note],
            "The most RAM the guest can have: \"8G\", \"8GiB\", or a number of MiB. It starts \
             smaller and grows as Linux needs it; idle memory goes back to the Mac as Reclaim \
             below says.",
            None,
        );
        let reclaim = self.popup(&s::RECLAIM_CHOICES, s::reclaim_index(form.reclaim));
        self.row(
            &pages[PROCESSORS],
            "Reclaim",
            &[&reclaim],
            "How hard idle guest memory is returned to the Mac. Moderate keeps some guest disk \
             cache unless the Mac is under memory pressure; Light engages only when the Mac is; \
             Aggressive always squeezes; Disabled never reclaims.",
            None,
        );
        let granule = self.popup(&s::GRANULE_CHOICES, s::granule_index(form.granule));
        let granule_lock = lock_note(
            mtm,
            "Locked while the VM is suspended: resume it and shut it down, or discard the \
             suspended session, to change the memory page size.",
        );
        self.row(
            &pages[PROCESSORS],
            "Memory pages",
            &[&granule],
            "How finely the Mac maps this VM's memory. 4 KB suits any guest, including a stock \
             Linux distro whose own pages are 4 KB — such a guest gets no hardware Vulkan \
             without it, though OpenGL stays accelerated either way. Choose 16 KB only if this \
             guest runs a kernel with 16 KB pages: it then matches the Mac's own page size and \
             runs a few percent faster.",
            Some(&granule_lock),
        );

        // Display.
        let display = self.popup(&s::DISPLAY_CHOICES, s::display_index(form.resolution));
        self.row(
            &pages[DISPLAY],
            "Resolution",
            &[&display],
            "Match Host drives the guest to the resolution of the screen the window is on, \
             letterboxing the window as needed (full screen fits exactly). Dynamic makes the \
             guest follow the window as you resize it. Fixed Size drives one resolution at boot \
             and never changes it.",
            None,
        );
        let res_titles: Vec<String> = resolutions
            .iter()
            .map(|(w, h)| format!("{w} × {h}"))
            .collect();
        let resolution = self.popup(
            &res_titles.iter().map(String::as_str).collect::<Vec<_>>(),
            s::resolution_index(form.resolution, resolutions),
        );
        self.row(
            &pages[DISPLAY],
            "Fixed size",
            &[&resolution],
            "The guest's resolution with Fixed Size: the sizes this Mac offers for its display.",
            None,
        );
        let notch = self.popup(&s::NOTCH_CHOICES, s::notch_index(form.notch));
        self.row(
            &pages[DISPLAY],
            "Notch",
            &[&notch],
            "What a full-screen guest does with the camera housing on a MacBook's built-in \
             display. Avoid keeps the guest below it and leaves that strip black; Use Full \
             Screen gives the guest the whole panel, with the housing covering part of its top \
             edge. No effect on an external display.",
            None,
        );
        let hold_titles = s::hold_titles();
        let hold = self.popup(
            &hold_titles.iter().map(String::as_str).collect::<Vec<_>>(),
            s::hold_index(form.edge_hold),
        );
        self.row(
            &pages[DISPLAY],
            "Edge hold",
            &[&hold],
            "In full screen the pointer is held inside the guest, so a stray flick can't reveal \
             the Mac's menu bar or land on the next display. Press it against an edge and hold \
             to let it out — this is how long that press has to last at the top edge, where it \
             also brings the Mac's menu bar back; the sides let go sooner. Off leaves the \
             pointer free, exactly as in a window. Needs Accessibility permission, like pointer \
             capture; without it the pointer stays free whatever this says.",
            None,
        );
        let metal = self.checkbox("Metal transport", form.metal && s::metal_possible(cfg));
        let metal_help = if s::metal_possible(cfg) {
            "Experimental. Offers the guest Limina's own GPU transport, which hands its \
             rendering to Metal with less translation than venus or virgl. Only a guest with \
             Limina's GPU drivers installed uses it; any other keeps rendering as before, so \
             turning it on is harmless."
        } else {
            "Not available: this VM's GPU is software 2D only, which has no 3D device to extend."
        };
        self.row(&pages[DISPLAY], "GPU", &[&metal], metal_help, None);

        // Network.
        let nic_titles: Vec<String> = nic_choices.iter().map(NicChoice::title).collect();
        let network = self.popup(
            &nic_titles.iter().map(String::as_str).collect::<Vec<_>>(),
            s::nic_index(cfg.networks.first(), nic_choices),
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
        self.row(
            &pages[NETWORK],
            "Network",
            &[&network],
            "NAT shares this Mac's connection: the guest is reached through the SSH port below, \
             and moves to Limina's own NAT on its own when a VPN takes macOS's. Bridged puts the \
             guest on the network of the interface you pick, with an address from that \
             network's router, as if it were another machine there; it goes around this Mac's \
             VPN, and the control center shows its address once it has one. Bridging over Wi-Fi \
             depends on the access point allowing it.",
            None,
        );
        let ssh = self.field(&form.ssh_port, 70.0);
        let ssh_note = small_label(mtm, "0 = pick a free port at each start");
        self.row(
            &pages[NETWORK],
            "SSH port",
            &[&ssh, &ssh_note],
            "The port on this Mac forwarded to the guest's SSH, with NAT. A running VM's forward \
             can also be moved from the control center until it stops.",
            None,
        );

        // Security.
        let tpm = self.checkbox("Enabled", form.tpm);
        let tpm_reset = unsafe {
            NSButton::buttonWithTitle_target_action(
                &NSString::from_str("Reset TPM…"),
                Some(self.owner.as_ref()),
                Some(sel!(resetTpmClicked:)),
                mtm,
            )
        };
        let tpm_lock = lock_note(
            mtm,
            "Reset is locked while the VM is suspended: the TPM then lives in the saved \
             session. Resume it and shut it down, or discard the session, to reset it.",
        );
        let tpm_has_state = self.owner.ivars().bundle.tpm_state().exists();
        let tpm_help = if tpm_has_state {
            "A virtual TPM 2.0 the guest can seal secrets to — disk-encryption keys bound to boot \
             measurements, keys, certificates. Stock Linux binds it with its built-in driver, no \
             Limina guest components. Its state is kept inside this VM's bundle, so a copy of \
             the VM carries the same TPM and everything sealed to it. Reset throws that away and \
             makes a fresh one on the next start, which invalidates every sealed secret and \
             cannot be undone."
        } else {
            "A virtual TPM 2.0 the guest can seal secrets to — disk-encryption keys bound to boot \
             measurements, keys, certificates. Stock Linux binds it with its built-in driver, no \
             Limina guest components. Its state is kept inside this VM's bundle; there is none \
             yet to reset — it is created the first time the VM starts with the TPM on."
        };
        self.row(
            &pages[SECURITY],
            "TPM 2.0",
            &[&tpm, &tpm_reset],
            tpm_help,
            Some(&tpm_lock),
        );

        // Advanced.
        let machine = self.popup(&s::MACHINE_CHOICES, s::machine_index(form.machine));
        let machine_lock = lock_note(
            mtm,
            "Locked while the VM is suspended: resume it and shut it down, or discard the \
             suspended session, to change the machine type.",
        );
        self.row(
            &pages[ADVANCED],
            "Machine",
            &[&machine],
            "How the VM's hardware is described to the guest. ACPI, the default, is what PCs \
             and Arm servers use: a stock guest gets its power and sleep buttons, the TPM and \
             the battery through it. Device tree is the older Arm description: it keeps the \
             guest's second clock (rtc1) and the experimental CPU frequency device, which the \
             ACPI machine does not describe yet.",
            Some(&machine_lock),
        );
        let nested_ok = self.owner.ivars().caps.nested_supported;
        let nested = self.checkbox("Allow VMs inside this VM", form.nested && nested_ok);
        let nested_help = if nested_ok {
            "Lets the guest run virtual machines of its own: KVM, and everything built on it — \
             QEMU, libvirt, Kata containers, Android emulators, Firecracker. It has a price even \
             when no VM runs: every context switch in the guest costs several times as much, so \
             turn it on only where you need it. The guest's own VMs get at most 64 GB of address \
             space, so a tool that asks for more by default has to be told to ask for less."
        } else {
            "Not available on this Mac: running VMs inside a VM needs an M3 or later."
        };
        self.row(
            &pages[ADVANCED],
            "Nested VMs",
            &[&nested],
            nested_help,
            None,
        );

        let views = pages
            .drain(..)
            .map(|page| Retained::into_super(scrolling(mtm, &page)))
            .collect();
        let controls = Controls {
            name,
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
            granule_lock,
            machine_lock,
            tpm_lock,
        };
        (views, controls)
    }

    /// A section's page: its title, the line under it, then its rows.
    fn page(&self, title: &str, subtitle: &str) -> Retained<NSStackView> {
        let mtm = self.mtm;
        let page = vstack(mtm, 18.0);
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
        let l = NSTextField::labelWithString(&NSString::from_str(&format!("{label}:")), mtm);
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

    fn popup(&self, choices: &[&str], selected: isize) -> Retained<NSPopUpButton> {
        let p = NSPopUpButton::initWithFrame_pullsDown(
            NSPopUpButton::alloc(self.mtm),
            rect(0.0, 0.0, 200.0, 26.0),
            false,
        );
        for title in choices {
            p.addItemWithTitle(&NSString::from_str(title));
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
fn scrolling(mtm: MainThreadMarker, page: &NSStackView) -> Retained<NSScrollView> {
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

fn small_label(mtm: MainThreadMarker, text: &str) -> Retained<NSTextField> {
    let l = NSTextField::labelWithString(&NSString::from_str(text), mtm);
    l.setFont(Some(&NSFont::systemFontOfSize(11.0)));
    l.setTextColor(Some(&NSColor::secondaryLabelColor()));
    l
}

/// Why a control is locked, under its explanation; hidden until it is.
fn lock_note(mtm: MainThreadMarker, text: &str) -> Retained<NSTextField> {
    let l = NSTextField::wrappingLabelWithString(&NSString::from_str(text), mtm);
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
