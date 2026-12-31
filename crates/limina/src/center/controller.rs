// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! The control center's one ObjC class: app delegate, toolbar delegate, and the target of every
//! card, sidebar row and Machine menu item.
//!
//! The window is a sidebar (the Machines item, the machine list, ways to make a new one) beside
//! the Machines view: the Mac memory bar, then a card per VM, or a row per VM in list mode
//! (View ▸ As List, the toolbar's Cards/List switch). Find Machine narrows the view to the
//! machines whose names match; the sidebar keeps every machine. Both are rebuilt from a
//! [`model::snapshot`] only when what they show changes shape (a VM added, started, renamed…);
//! the figures that move every second (memory, CPU, how long) are updated in place, so a card
//! never flickers under the pointer or under an open menu.
//!
//! One click on a card or a sidebar row selects the VM, two open it (start, resume, or bring its
//! window forward). Everything else lives in the card's menu (right click, or the "…" button)
//! and the main menu's Machine menu, which act on the card clicked or on the selection; a
//! sender's `tag` is the row index, -1 for "the selection".
//!
//! The sidebar's Resources item shows what the machines took of the Mac over the last five
//! minutes, hour or day instead (`resources`). What the body shows is one [`Page`]; its title, the sidebar's mark, the
//! toolbar and Escape follow from it.
//!
//! Lifecycle affordances: Shut Down asks for the graceful ladder, and while it runs the card's
//! main button becomes Force Stop — the discoverable UI for the "second signal skips the grace"
//! escalation. Deletion moves the bundle to the macOS Trash (never a hard rm from the UI),
//! optionally relocating in-bundle disk images out first ("Keep Disks").
//!
//! The menu-bar icon lists the machines by state and opens one with a click; it stays while the
//! window is closed, and hides from its own menu (or View ▸ Show Icon in Menu Bar).
//!
//! Long-running operations (reset, suspend, import copies) run on background threads; they report errors
//! into a shared queue the next refresh drains into an alert, and mark their bundle "busy" so the
//! card says so meanwhile.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::ptr::NonNull;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject, Sel};
use objc2::{
    AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, Message, define_class, msg_send, sel,
};
use objc2_app_kit::{
    NSAlert, NSAlertFirstButtonReturn, NSAlertSecondButtonReturn, NSApplication,
    NSApplicationActivationOptions, NSApplicationDelegate, NSApplicationTerminateReply, NSBox,
    NSButton, NSColor, NSControlStateValueOff, NSControlStateValueOn, NSEvent,
    NSEventModifierFlags, NSImage, NSImageView, NSLayoutAttribute, NSMenu, NSMenuDelegate,
    NSMenuItem, NSMenuItemValidation, NSModalResponseOK, NSOpenPanel, NSPasteboard,
    NSPasteboardTypeString, NSRunningApplication, NSScrollView, NSSearchField, NSSearchToolbarItem,
    NSSegmentSwitchTracking, NSSegmentedControl, NSSplitViewController, NSSplitViewItem,
    NSStackView, NSStackViewGravity, NSStatusBar, NSStatusItem, NSTextField, NSToolbar,
    NSToolbarDelegate, NSToolbarDisplayMode, NSToolbarFlexibleSpaceItemIdentifier, NSToolbarItem,
    NSVariableStatusItemLength, NSView, NSViewController, NSWindow, NSWindowToolbarStyle,
    NSWorkspace,
};
use objc2_foundation::{
    NSArray, NSCopying, NSDefaultRunLoopMode, NSEdgeInsets, NSFileManager, NSNotification,
    NSObject, NSObjectProtocol, NSPoint, NSRect, NSRunLoop, NSRunLoopCommonModes, NSSize, NSString,
    NSTimer, NSURL, NSUserDefaults,
};

use super::cards::{self, Action, Phase};
use super::settings_window::SettingsWindow;
use super::view::{self, Pick, Target, set_text};
use super::{asking, model, model::VmRow, overview, resources, spawn, usage};
use crate::vmlib;
use crate::vmlib::runtime::MachineState;

/// How often the center re-reads the library while nothing asks it to.
pub const SNAPSHOT_EVERY: std::time::Duration = std::time::Duration::from_secs(1);

/// Margin around the Machines view's content.
const MARGIN: f64 = 20.0;
/// What the memory box shows: the bar's segments, the note under it, and the bar's width.
type MemoryShown = (Vec<cards::Segment>, Option<String>, f64);
/// Between the memory box's edge and what it holds, at the sides.
const MEMORY_INSET: f64 = 14.0;

/// Gap between cards.
const GAP: f64 = 12.0;

/// The Machines view lays cards out two abreast from this content width.
const TWO_COLUMNS_FROM: f64 = 720.0;

/// The toolbar's New Machine item, its Cards/List switch and its Find Machine field.
const NEW_ID: &str = "LiminaNewMachine";
const MODE_ID: &str = "LiminaViewMode";
const FIND_ID: &str = "LiminaFindMachine";
/// And the Resources page's 5 Minutes/Hour/Day switch, in their place.
const RANGE_ID: &str = "LiminaUsageRange";

/// Where the view mode and the menu-bar icon's switch are kept between launches.
const LIST_KEY: &str = "LiminaMachinesAsList";
const ICON_KEY: &str = "LiminaHideMenuBarIcon";

/// What the window's body shows.
#[derive(Clone, PartialEq)]
enum Page {
    /// Every machine, as cards or as a list.
    Machines,
    /// One machine's details; it is the selected one.
    Details(PathBuf),
    Resources,
}

/// What a card shows that the controller changes in place between rebuilds.
struct CardRefs {
    /// The VM's index in the rows: with Find narrowing the view, not the card's position.
    index: usize,
    /// A list row rather than a card: drawn selected differently, its figures read "x of y".
    list: bool,
    card: Retained<Pick>,
    state: Retained<NSTextField>,
    figures: [Retained<NSTextField>; 3],
    held: Retained<NSView>,
    /// A running machine's live picture, renewed in place as new ones arrive.
    picture: Option<(Retained<NSImageView>, PathBuf)>,
}

/// Everything that, when it changes, rebuilds the cards and the sidebar rather than updating them.
#[derive(Clone, PartialEq)]
struct Shape {
    rows: Vec<CardShape>,
    /// Cards abreast; in list mode, how many of its columns fit ([`view::list_level`]).
    columns: usize,
    list: bool,
    find: String,
    page: Page,
}

/// One card's part of the [`Shape`]: what is drawn once and not updated in place.
#[derive(Clone, PartialEq)]
struct CardShape {
    path: PathBuf,
    name: String,
    phase: Phase,
    config: [String; 2],
    ssh: Option<String>,
    since: Option<i64>,
    /// The picture, and when a saved frame was written: it can land after the card is drawn.
    /// A running machine's live picture is renewed in place, so its time is left out.
    frame: Option<(PathBuf, Option<i64>)>,
    blocked: Option<String>,
    /// The folders and the microphone, which the details show.
    shares: Vec<(PathBuf, bool)>,
    mic: bool,
    /// The tile's tint and the swatch: Settings can change it.
    colour: usize,
}

pub struct CenterIvars {
    /// The last-applied snapshot (row order = view order = button tags).
    rows: RefCell<Vec<VmRow>>,
    /// The sidebar's machine list, the memory bar's slot, the cards' column, the empty-library
    /// note: set once by `build_ui`.
    sidebar_vms: RefCell<Option<Retained<NSStackView>>>,
    machines_item: RefCell<Option<Retained<Pick>>>,
    resources_item: RefCell<Option<Retained<Pick>>>,
    sidebar_rows: RefCell<Vec<Retained<Pick>>>,
    library_note: RefCell<Option<Retained<NSTextField>>>,
    memory_slot: RefCell<Option<Retained<NSStackView>>>,
    grid: RefCell<Option<Retained<NSStackView>>>,
    scroll: RefCell<Option<Retained<NSScrollView>>>,
    empty_label: RefCell<Option<Retained<NSTextField>>>,
    /// What an empty library shows instead of cards: what to do first, and the buttons for it.
    welcome: RefCell<Option<Retained<NSView>>>,
    /// The "Double-click a machine…" line, and the sidebar's Machines heading: both say nothing
    /// with no machine to point at.
    hint: RefCell<Option<Retained<NSTextField>>>,
    machines_heading: RefCell<Option<Retained<NSView>>>,
    /// The library's size beside the sidebar's Machines item.
    count_label: RefCell<Option<Retained<NSTextField>>>,
    /// The cards on screen, in row order, and the shape they were built for.
    cards: RefCell<Vec<CardRefs>>,
    shape: RefCell<Option<Shape>>,
    /// The memory bar's last contents, so it is rebuilt only when they change.
    memory_shown: RefCell<Option<MemoryShown>>,
    /// The selected VM, by bundle path, so it survives a rebuild and a reorder.
    selected: RefCell<Option<PathBuf>>,
    /// Suspended frames, decoded once per file version.
    frames: RefCell<HashMap<PathBuf, (SystemTime, Retained<NSImage>)>>,
    /// Bundles with an in-flight background operation (reset/import): their cards say so and
    /// offer nothing. Arc: background threads clear it.
    busy: Arc<model::Operations>,
    /// Bundles the user asked to stop (graceful ladder in flight): their main button becomes
    /// Force Stop. Main-thread only; pruned when the VM is no longer running.
    stopping: RefCell<HashSet<PathBuf>>,
    /// Errors from background threads, drained into an alert on the next refresh.
    errors: Arc<Mutex<Vec<String>>>,
    /// Starts that wait for the user's word (see [`vmlib::approval`]), from the same threads; and
    /// the machines whose question is up.
    questions: Arc<Mutex<Vec<vmlib::approval::Question>>>,
    asking: RefCell<HashSet<PathBuf>>,
    /// Takes the library snapshots off the main thread (see [`model::Snapshotter`]).
    snapshotter: model::Snapshotter,
    /// When the last snapshot was asked for; the tick asks at most once per
    /// [`SNAPSHOT_EVERY`] unless a user action wants one now.
    last_request: Cell<Option<std::time::Instant>>,
    /// A user action asked for a refresh: rebuild from the next snapshot even if it
    /// matches what is on screen.
    force_next: Cell<bool>,
    /// The center window, for re-showing after close (the center is persistent: closing the
    /// window hides it, Dock-click/reopen or the show-center notification brings it back).
    window: RefCell<Option<Retained<NSWindow>>>,
    /// Open Settings windows, one per VM. The center keeps them (AppKit's links to them are
    /// weak), tells them when their VM starts or stops, and drops them once closed.
    settings: RefCell<HashMap<PathBuf, Retained<SettingsWindow>>>,
    /// List mode (View ▸ As List), and the toolbar switch that shows it.
    list: Cell<bool>,
    mode_switch: RefCell<Option<Retained<NSSegmentedControl>>>,
    /// Find Machine's text, and its toolbar item (⌘F begins a search in it).
    find: RefCell<String>,
    find_item: RefCell<Option<Retained<NSSearchToolbarItem>>>,
    /// The menu-bar icon while it is shown.
    status_item: RefCell<Option<Retained<NSStatusItem>>>,
    /// What the body shows. Each page has a view of its own, and only that page's is shown.
    page: RefCell<Page>,
    machines_slot: RefCell<Option<Retained<NSStackView>>>,
    detail_slot: RefCell<Option<Retained<NSStackView>>>,
    resources_slot: RefCell<Option<Retained<NSStackView>>>,
    /// The parts of a machine's details that change in place.
    overview: RefCell<Option<overview::OverviewRefs>>,
    /// The Resources page while it is on screen, and how far back it looks.
    resources: RefCell<Option<resources::Page>>,
    range: Cell<usage::Range>,
    /// The key monitor that takes Escape on any other page back to the Machines view.
    escape: RefCell<Option<Retained<AnyObject>>>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements; CenterController does not
    // implement Drop; all protocol method signatures below match AppKit's.
    #[unsafe(super = NSObject)]
    #[thread_kind = MainThreadOnly]
    #[name = "LiminaCenterController"]
    #[ivars = CenterIvars]
    pub struct CenterController;

    unsafe impl NSObjectProtocol for CenterController {}

    unsafe impl NSApplicationDelegate for CenterController {
        // The center is persistent: closing its window only hides it (the Dock
        // icon, a reopen, or the show-center notification brings it back), and
        // Cmd-Q is the real quit. Running VMs are independent children either way.
        #[unsafe(method(applicationShouldTerminateAfterLastWindowClosed:))]
        fn should_terminate_after_last_window_closed(&self, _app: &NSApplication) -> bool {
            false
        }

        // Quitting: each Settings window with unsaved edits asks Save / Don't Save / Cancel
        // first, and Cancel in any of them keeps the app running.
        #[unsafe(method(applicationShouldTerminate:))]
        fn should_terminate(&self, _app: &NSApplication) -> NSApplicationTerminateReply {
            let open: Vec<Retained<SettingsWindow>> =
                self.ivars().settings.borrow().values().cloned().collect();
            if open.iter().all(|w| w.confirm_quit()) {
                NSApplicationTerminateReply::TerminateNow
            } else {
                NSApplicationTerminateReply::TerminateCancel
            }
        }

        // Dock-icon click (or app reopen) with the window closed: re-show it.
        #[unsafe(method(applicationShouldHandleReopen:hasVisibleWindows:))]
        fn should_handle_reopen(&self, _app: &NSApplication, has_visible: bool) -> bool {
            if !has_visible {
                self.show_window();
            }
            true
        }

        // Finder opened one or more `.liminavm` bundles (double-click, or a drop
        // on the Dock icon — CFBundleDocumentTypes in build-app.sh routes them
        // here). Start each stopped one; a running one just stays as it is.
        #[unsafe(method(application:openURLs:))]
        fn application_open_urls(&self, _app: &NSApplication, urls: &NSArray<NSURL>) {
            for url in urls.iter() {
                let Some(path) = url.path().map(|p| PathBuf::from(p.to_string())) else {
                    continue;
                };
                let bundle = vmlib::bundle::VmBundle::new(&path);
                if !bundle.vm_toml().is_file() {
                    self.alert(
                        "Not a Limina VM",
                        &format!("{} does not contain a vm.toml.", path.display()),
                    );
                    continue;
                }
                if !vmlib::runtime::is_up(&bundle) {
                    self.start(&bundle);
                }
            }
            self.refresh(true);
        }
    }

    unsafe impl NSToolbarDelegate for CenterController {
        #[unsafe(method_id(toolbar:itemForItemIdentifier:willBeInsertedIntoToolbar:))]
        fn item_for_identifier(
            &self,
            _toolbar: &NSToolbar,
            identifier: &NSString,
            _flag: bool,
        ) -> Option<Retained<NSToolbarItem>> {
            self.toolbar_item(identifier)
        }

        #[unsafe(method_id(toolbarDefaultItemIdentifiers:))]
        fn default_identifiers(&self, _toolbar: &NSToolbar) -> Retained<NSArray<NSString>> {
            toolbar_identifiers(toolbar_items(&Page::Machines))
        }

        #[unsafe(method_id(toolbarAllowedItemIdentifiers:))]
        fn allowed_identifiers(&self, _toolbar: &NSToolbar) -> Retained<NSArray<NSString>> {
            toolbar_identifiers(&[MODE_ID, FIND_ID, NEW_ID, RANGE_ID])
        }
    }

    // The menu-bar icon's menu is made when it opens, so it lists the machines as they are.
    unsafe impl NSMenuDelegate for CenterController {
        #[unsafe(method(menuNeedsUpdate:))]
        fn menu_needs_update(&self, menu: &NSMenu) {
            self.fill_status_menu(menu);
        }
    }

    unsafe impl NSMenuItemValidation for CenterController {
        #[unsafe(method(validateMenuItem:))]
        fn validate_menu_item(&self, item: &NSMenuItem) -> bool {
            self.validate(item)
        }
    }

    impl CenterController {
        #[unsafe(method(startClicked:))]
        fn start_clicked(&self, sender: &AnyObject) {
            if let Some(row) = self.row_for(sender) {
                self.start(&row.bundle);
            }
        }

        #[unsafe(method(showWindowClicked:))]
        fn show_window_clicked(&self, sender: &AnyObject) {
            if let Some(row) = self.row_for(sender) {
                show_vm_window(&row);
            }
        }

        #[unsafe(method(discardSuspendClicked:))]
        fn discard_suspend_clicked(&self, sender: &AnyObject) {
            if let Some(row) = self.row_for(sender) {
                self.run_discard_suspend_flow(&row);
                self.refresh(true);
            }
        }

        #[unsafe(method(stopClicked:))]
        fn stop_clicked(&self, sender: &AnyObject) {
            if let Some(row) = self.row_for(sender) {
                if let Err(e) = spawn::stop_vm(&row.bundle, false) {
                    self.alert("Could not stop the VM", &format!("{e:#}"));
                    return;
                }
                // Graceful ladder is in flight: the card's main button becomes Force Stop
                // (the discoverable second tap).
                self.ivars()
                    .stopping
                    .borrow_mut()
                    .insert(row.bundle.path.clone());
                self.refresh(true);
            }
        }

        #[unsafe(method(forceStopClicked:))]
        fn force_stop_clicked(&self, sender: &AnyObject) {
            let Some(row) = self.row_for(sender) else { return };
            self.work_on(&row.bundle, "Force-stopping", |bundle, _| {
                spawn::stop_vm(bundle, true)?;
                // Until it can be started again.
                vmlib::runtime::wait_stopped(bundle, std::time::Duration::from_secs(5));
                Ok(())
            });
        }

        #[unsafe(method(resetClicked:))]
        fn reset_clicked(&self, sender: &AnyObject) {
            let Some(row) = self.row_for(sender) else { return };
            if !self.confirm_reset(&row) {
                return;
            }
            self.work_on(&row.bundle, "Resetting", spawn::reset_vm);
        }

        #[unsafe(method(settingsClicked:))]
        fn settings_clicked(&self, sender: &AnyObject) {
            if let Some(row) = self.row_for(sender) {
                self.open_settings(&row);
            }
        }

        #[unsafe(method(showInFinderClicked:))]
        fn show_in_finder_clicked(&self, sender: &AnyObject) {
            if let Some(row) = self.row_for(sender)
                && let Some(s) = row.bundle.path.to_str()
            {
                let url = NSURL::fileURLWithPath(&NSString::from_str(s));
                NSWorkspace::sharedWorkspace()
                    .activateFileViewerSelectingURLs(&NSArray::from_retained_slice(&[url]));
            }
        }

        #[unsafe(method(deleteClicked:))]
        fn delete_clicked(&self, sender: &AnyObject) {
            if let Some(row) = self.row_for(sender) {
                self.run_delete_flow(&row);
                self.refresh(true);
            }
        }

        #[unsafe(method(copySshClicked:))]
        fn copy_ssh_clicked(&self, sender: &AnyObject) {
            let Some(row) = self.row_for(sender) else { return };
            let Some(ssh) = row.ssh.as_deref().filter(|s| s.starts_with("ssh ")) else {
                return;
            };
            copy(ssh, sender, ssh);
        }

        // The details page of a machine that cannot be read: its error, as it came.
        #[unsafe(method(copyErrorClicked:))]
        fn copy_error_clicked(&self, sender: &AnyObject) {
            if let Some(t) = self.row_for(sender).and_then(|r| r.trouble) {
                copy(&t.raw, sender, overview::COPY_ERROR);
            }
        }

        // And its vm.toml, in the user's text editor.
        #[unsafe(method(openDefinitionClicked:))]
        fn open_definition_clicked(&self, sender: &AnyObject) {
            let Some(row) = self.row_for(sender) else { return };
            // `-t`: a Mac without a program for .toml files still has a text editor.
            let opened = std::process::Command::new("/usr/bin/open")
                .arg("-t")
                .arg(row.bundle.vm_toml())
                .status();
            if !opened.is_ok_and(|s| s.success()) {
                self.alert(
                    "Could not open vm.toml",
                    &format!("It is at {}.", row.bundle.vm_toml().display()),
                );
            }
        }

        // Move a running VM's SSH forward. The supervisor does it and pushes the new port
        // back over the VM's live link, so the next refresh shows it.
        #[unsafe(method(sshPortClicked:))]
        fn ssh_port_clicked(&self, sender: &AnyObject) {
            let Some(row) = self.row_for(sender) else { return };
            let current = row
                .ssh
                .as_deref()
                .and_then(|s| s.strip_prefix("ssh -p "))
                .and_then(|rest| rest.split_whitespace().next())
                .unwrap_or("");
            let Some(text) = self.prompt_text(
                "Move SSH",
                "Host port for the guest's SSH from now until the VM stops. \
                 Settings… sets the port it starts with.",
                current,
            ) else {
                return;
            };
            let Ok(port) = text.trim().parse::<u16>() else {
                self.alert("Invalid port", &format!("{:?} is not a port number.", text.trim()));
                return;
            };
            let errors = self.ivars().errors.clone();
            let (pid, name) = (row.state.pid().unwrap_or(0) as u32, row.name.clone());
            // Asks the worker, which is quick, but never on the main thread.
            std::thread::spawn(move || {
                let req = crate::runtime_ctl::Request::SshPort(port);
                if let Err(e) = crate::runtime_ctl::request(pid, req) {
                    errors
                        .lock()
                        .unwrap()
                        .push(format!("Moving SSH for {name}: {e:#}"));
                }
            });
        }

        // The card's "…" button: its menu, just under it.
        #[unsafe(method(moreClicked:))]
        fn more_clicked(&self, sender: &NSButton) {
            let Ok(i) = usize::try_from(sender.tag()) else { return };
            if let Some(menu) = self.card_menu(i) {
                menu.popUpMenuPositioningItem_atLocation_inView(
                    None,
                    NSPoint::new(0.0, sender.bounds().size.height + 4.0),
                    Some(sender),
                );
            }
        }

        #[unsafe(method(newVmClicked:))]
        fn new_vm_clicked(&self, _sender: Option<&AnyObject>) {
            // From the menu-bar icon the app may be in the background, the window closed.
            self.show_window();
            self.run_new_vm_flow();
        }

        // File ▸ Open Machine, and a machine in the menu-bar icon's menu: what a double click
        // does.
        #[unsafe(method(openClicked:))]
        fn open_clicked(&self, sender: &AnyObject) {
            if let Some(row) = self.row_for(sender) {
                self.open(&row);
            }
        }

        #[unsafe(method(suspendClicked:))]
        fn suspend_clicked(&self, sender: &AnyObject) {
            let Some(row) = self.row_for(sender) else { return };
            let pid = row.state.pid().unwrap_or(0);
            // Up to 75 s of waiting for the snapshot.
            self.work_on(&row.bundle, "Suspending", move |bundle, _| {
                vmlib::runtime::suspend_and_wait(bundle, pid)
            });
        }

        #[unsafe(method(showCardsClicked:))]
        fn show_cards_clicked(&self, _sender: Option<&AnyObject>) {
            self.set_list(false);
        }

        #[unsafe(method(showListClicked:))]
        fn show_list_clicked(&self, _sender: Option<&AnyObject>) {
            self.set_list(true);
        }

        #[unsafe(method(modeChanged:))]
        fn mode_changed(&self, sender: &NSSegmentedControl) {
            self.set_list(sender.selectedSegment() == 1);
        }

        #[unsafe(method(findChanged:))]
        fn find_changed(&self, sender: &NSSearchField) {
            let find = sender.stringValue().to_string();
            // The field says its text again when it leaves the toolbar, on the way to Resources.
            if find == *self.ivars().find.borrow() {
                return;
            }
            // Finding a machine is done in the Machines view.
            let finding = !find.trim().is_empty();
            *self.ivars().find.borrow_mut() = find;
            if finding {
                self.go(Page::Machines);
            }
            self.refresh(false);
        }

        #[unsafe(method(findClicked:))]
        fn find_clicked(&self, _sender: Option<&AnyObject>) {
            self.show_window();
            // The Resources page has no Find field.
            if *self.ivars().page.borrow() == Page::Resources {
                self.go(Page::Machines);
            }
            // A field put in the toolbar just now takes the cursor only once it is in the window.
            self.after_this_tick(|me| me.begin_find());
            // A menu item pressed through accessibility puts the cursor back where it was after
            // that, so look again.
            self.after(0.2, |me| me.begin_find());
        }

        // View ▸ Machines: the whole library, nothing selected.
        #[unsafe(method(machinesClicked:))]
        fn machines_clicked(&self, _sender: Option<&AnyObject>) {
            self.show_window();
            self.picked(Target::All, false);
        }

        // View ▸ Resources.
        #[unsafe(method(resourcesClicked:))]
        fn resources_clicked(&self, _sender: Option<&AnyObject>) {
            self.show_window();
            self.picked(Target::Resources, false);
        }

        #[unsafe(method(rangeChanged:))]
        fn range_changed(&self, sender: &NSSegmentedControl) {
            let picked = usize::try_from(sender.selectedSegment()).unwrap_or(0);
            if let Some((range, _)) = usage::Range::ALL.get(picked) {
                self.ivars().range.set(*range);
            }
            self.update_resources(&self.ivars().rows.borrow().clone());
        }

        // Machine ▸ Show Details, and the card's menu: the machine's details page.
        #[unsafe(method(showDetailsClicked:))]
        fn show_details_clicked(&self, sender: &AnyObject) {
            if let Some(row) = self.row_for(sender) {
                self.show_window();
                self.select(Some(&row.bundle.path));
                self.show_details();
            }
        }

        #[unsafe(method(showCenterClicked:))]
        fn show_center_clicked(&self, _sender: Option<&AnyObject>) {
            self.show_window();
        }

        #[unsafe(method(toggleMenuBarIconClicked:))]
        fn toggle_menu_bar_icon_clicked(&self, _sender: Option<&AnyObject>) {
            let show = self.ivars().status_item.borrow().is_none();
            self.show_menu_bar_icon(show);
            if !is_test_center() {
                NSUserDefaults::standardUserDefaults()
                    .setBool_forKey(!show, &NSString::from_str(ICON_KEY));
            }
        }

        #[unsafe(method(importClicked:))]
        fn import_clicked(&self, _sender: Option<&AnyObject>) {
            self.run_import_flow();
        }

        #[unsafe(method(emptyVmClicked:))]
        fn empty_vm_clicked(&self, _sender: Option<&AnyObject>) {
            self.run_blank_vm_flow();
        }

        // The show-center distributed notification (posted by a second `limina
        // center` or a VM window's "Control Center…" menu item).
        #[unsafe(method(showCenterRequested:))]
        fn show_center_requested(&self, _note: &NSNotification) {
            self.show_window();
        }
    }
);

impl CenterController {
    /// The toolbar's items: the Cards/List switch, Find Machine and New Machine.
    fn toolbar_item(&self, identifier: &NSString) -> Option<Retained<NSToolbarItem>> {
        let mtm = self.mtm();
        let id = identifier.to_string();
        let item = if id == NEW_ID {
            let item = NSToolbarItem::initWithItemIdentifier(NSToolbarItem::alloc(mtm), identifier);
            item.setLabel(&NSString::from_str("New Machine"));
            item.setToolTip(Some(&NSString::from_str(
                "Import a disk image, or make an empty machine to install into",
            )));
            if let Some(img) = view::symbol("plus", 14.0) {
                item.setImage(Some(&img));
            }
            item.setBordered(true);
            // SAFETY: the controller outlives its window and so the toolbar.
            unsafe {
                item.setTarget(Some(self.as_ref()));
                item.setAction(Some(sel!(newVmClicked:)));
            }
            item
        } else if id == MODE_ID {
            let images: Vec<Retained<NSImage>> =
                [("square.grid.2x2", "Cards"), ("list.bullet", "List")]
                    .iter()
                    .filter_map(|(name, what)| {
                        NSImage::imageWithSystemSymbolName_accessibilityDescription(
                            &NSString::from_str(name),
                            Some(&NSString::from_str(what)),
                        )
                    })
                    .collect();
            // SAFETY: standard target/action wiring; the controller outlives the toolbar.
            let switch = unsafe {
                NSSegmentedControl::segmentedControlWithImages_trackingMode_target_action(
                    &NSArray::from_retained_slice(&images),
                    NSSegmentSwitchTracking::SelectOne,
                    Some(self.as_ref()),
                    Some(sel!(modeChanged:)),
                    mtm,
                )
            };
            switch.setToolTip_forSegment(Some(&NSString::from_str("Show machines as cards")), 0);
            switch.setToolTip_forSegment(Some(&NSString::from_str("Show machines as a list")), 1);
            switch.setSelectedSegment(isize::from(self.ivars().list.get()));
            let item = NSToolbarItem::initWithItemIdentifier(NSToolbarItem::alloc(mtm), identifier);
            item.setLabel(&NSString::from_str("View"));
            item.setView(Some(&switch));
            *self.ivars().mode_switch.borrow_mut() = Some(switch);
            item
        } else if id == RANGE_ID {
            let labels = usage::Range::ALL.map(|(_, name)| NSString::from_str(name));
            // SAFETY: standard target/action wiring; the controller outlives the toolbar.
            let switch = unsafe {
                NSSegmentedControl::segmentedControlWithLabels_trackingMode_target_action(
                    &NSArray::from_retained_slice(&labels),
                    NSSegmentSwitchTracking::SelectOne,
                    Some(self.as_ref()),
                    Some(sel!(rangeChanged:)),
                    mtm,
                )
            };
            let range = self.ivars().range.get();
            let shown = usage::Range::ALL.iter().position(|(r, _)| *r == range);
            switch.setSelectedSegment(shown.unwrap_or(0) as isize);
            let item = NSToolbarItem::initWithItemIdentifier(NSToolbarItem::alloc(mtm), identifier);
            item.setLabel(&NSString::from_str("Time Shown"));
            item.setView(Some(&switch));
            item
        } else if id == FIND_ID {
            let item = NSSearchToolbarItem::initWithItemIdentifier(
                NSSearchToolbarItem::alloc(mtm),
                identifier,
            );
            let field: Retained<NSSearchField> = item.searchField();
            field.setPlaceholderString(Some(&NSString::from_str("Find Machine")));
            field.setSendsSearchStringImmediately(true);
            field.setStringValue(&NSString::from_str(&self.ivars().find.borrow()));
            // SAFETY: standard target/action wiring; the controller outlives the toolbar.
            unsafe {
                field.setTarget(Some(self.as_ref()));
                field.setAction(Some(sel!(findChanged:)));
            }
            item.setLabel(&NSString::from_str("Find"));
            *self.ivars().find_item.borrow_mut() = Some(item.clone());
            Retained::into_super(item)
        } else {
            return None;
        };
        Some(item)
    }
}

/// The toolbar's items after the space that puts them at its trailing end: about machines, the New
/// Machine button last; on the Resources page, how far back it looks.
fn toolbar_items(page: &Page) -> &'static [&'static str] {
    match page {
        Page::Machines | Page::Details(_) => &[MODE_ID, FIND_ID, NEW_ID],
        Page::Resources => &[RANGE_ID],
    }
}

/// The toolbar's identifiers: the space, then `items`.
fn toolbar_identifiers(items: &[&str]) -> Retained<NSArray<NSString>> {
    // SAFETY: an AppKit constant, valid for the life of the process.
    let mut all = vec![unsafe { NSToolbarFlexibleSpaceItemIdentifier }.copy()];
    all.extend(items.iter().map(|i| NSString::from_str(i)));
    NSArray::from_retained_slice(&all)
}

/// Bring a running VM's window forward: it lives in the VM's own supervisor process.
fn show_vm_window(row: &VmRow) {
    let pid = row.state.pid().unwrap_or(0);
    let name = row.name.clone();
    // Asked of the machine's own process: macOS lets this one bring another's window forward only
    // while it is the active application, and choosing from the menu-bar icon's menu does not
    // make it so. Off the main thread, since a supervisor that is stuck does not answer.
    let asked = std::thread::Builder::new()
        .name(format!("center-show-{pid}"))
        .spawn(move || {
            if let Err(e) =
                crate::runtime_ctl::request(pid as u32, crate::runtime_ctl::Request::Show)
            {
                log::warn!("control center: {name}'s window was not asked forward: {e:#}");
            }
        });
    if let Err(e) = asked {
        log::warn!("control center: no thread to show a window from: {e}");
    }
    // One left running by an older Limina does not know the request.
    if let Some(app) = NSRunningApplication::runningApplicationWithProcessIdentifier(pid) {
        #[allow(deprecated)]
        app.activateWithOptions(NSApplicationActivationOptions::ActivateIgnoringOtherApps);
    }
}

/// The card menu's items and the Machine menu's: title, action, key equivalent (with ⌘), and
/// extra modifiers. Separators are empty titles.
const ACTIONS: &[(&str, &str, &str)] = &[
    ("Show Window", "showWindowClicked:", ""),
    ("Start", "startClicked:", "r"),
    ("Suspend", "suspendClicked:", ""),
    ("Shut Down", "stopClicked:", ""),
    ("Force Stop", "forceStopClicked:", ""),
    ("Reset…", "resetClicked:", ""),
    ("Discard Suspended Session…", "discardSuspendClicked:", ""),
    ("", "", ""),
    ("Copy SSH Command", "copySshClicked:", "c"),
    ("Move SSH…", "sshPortClicked:", ""),
    ("", "", ""),
    ("Show Details", "showDetailsClicked:", ""),
    ("Settings…", "settingsClicked:", "i"),
    ("Show in Finder", "showInFinderClicked:", "R"),
    ("", "", ""),
    ("Move to Trash…", "deleteClicked:", "\u{8}"),
];

/// The action a control's selector asks for on a machine, if it is one.
fn action_of(selector: Sel) -> Option<Action> {
    [
        (sel!(showWindowClicked:), Action::ShowWindow),
        (sel!(startClicked:), Action::Start),
        (sel!(openClicked:), Action::Open),
        (sel!(suspendClicked:), Action::Suspend),
        (sel!(stopClicked:), Action::ShutDown),
        (sel!(forceStopClicked:), Action::ForceStop),
        (sel!(resetClicked:), Action::Reset),
        (sel!(discardSuspendClicked:), Action::DiscardSuspend),
        (sel!(copySshClicked:), Action::CopySsh),
        (sel!(sshPortClicked:), Action::MoveSsh),
        (sel!(settingsClicked:), Action::Settings),
        (sel!(showInFinderClicked:), Action::ShowInFinder),
        (sel!(deleteClicked:), Action::Delete),
    ]
    .into_iter()
    .find_map(|(s, action)| (s == selector).then_some(action))
}

impl CenterController {
    pub fn new(mtm: MainThreadMarker, window: &NSWindow) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(CenterIvars {
            rows: RefCell::new(Vec::new()),
            sidebar_vms: RefCell::new(None),
            machines_item: RefCell::new(None),
            resources_item: RefCell::new(None),
            sidebar_rows: RefCell::new(Vec::new()),
            library_note: RefCell::new(None),
            memory_slot: RefCell::new(None),
            grid: RefCell::new(None),
            scroll: RefCell::new(None),
            empty_label: RefCell::new(None),
            welcome: RefCell::new(None),
            hint: RefCell::new(None),
            machines_heading: RefCell::new(None),
            count_label: RefCell::new(None),
            cards: RefCell::new(Vec::new()),
            shape: RefCell::new(None),
            memory_shown: RefCell::new(None),
            selected: RefCell::new(None),
            frames: RefCell::new(HashMap::new()),
            busy: Arc::new(model::Operations::default()),
            stopping: RefCell::new(HashSet::new()),
            errors: Arc::new(Mutex::new(Vec::new())),
            questions: Arc::default(),
            asking: RefCell::default(),
            snapshotter: model::Snapshotter::default(),
            last_request: Cell::new(None),
            force_next: Cell::new(false),
            window: RefCell::new(None),
            settings: RefCell::new(HashMap::new()),
            list: Cell::new(
                !is_test_center()
                    && NSUserDefaults::standardUserDefaults()
                        .boolForKey(&NSString::from_str(LIST_KEY)),
            ),
            mode_switch: RefCell::new(None),
            find: RefCell::new(String::new()),
            find_item: RefCell::new(None),
            status_item: RefCell::new(None),
            page: RefCell::new(Page::Machines),
            machines_slot: RefCell::new(None),
            detail_slot: RefCell::new(None),
            resources_slot: RefCell::new(None),
            overview: RefCell::new(None),
            resources: RefCell::new(None),
            range: Cell::new(usage::Range::Minutes),
            escape: RefCell::new(None),
        });
        // SAFETY: NSObject's init signature.
        let this: Retained<Self> = unsafe { msg_send![super(this), init] };
        *this.ivars().window.borrow_mut() = Some(window.retain());
        this.build_ui(mtm, window);
        this
    }

    /// The menu bar, and the menu-bar icon unless it was hidden (or this is a test center).
    pub fn install_menus(&self, mtm: MainThreadMarker, app: &NSApplication) {
        super::menus::install(mtm, app, self.as_ref());
        self.watch_escape();
        let hidden = if is_test_center() {
            std::env::var("LIMINA_MENU_BAR_ICON").as_deref() != Ok("1")
        } else {
            NSUserDefaults::standardUserDefaults().boolForKey(&NSString::from_str(ICON_KEY))
        };
        self.show_menu_bar_icon(!hidden);
    }

    /// Escape on a machine's details, or on the Resources page, goes back to the Machines view,
    /// Find's text kept, wherever the focus is. A key monitor and not a key equivalent: AppKit
    /// hands a plain Escape to the focused view as cancelOperation: (the Find field clears itself
    /// on it) before any menu sees it. On the Machines view Escape goes where it always did.
    fn watch_escape(&self) {
        const ESCAPE: u16 = 53;
        let me = objc2::rc::Weak::from_retained(&self.retain());
        let block = RcBlock::new(move |event: NonNull<NSEvent>| -> *mut NSEvent {
            // SAFETY: the monitor hands over a valid event for the call's duration.
            let ev = unsafe { event.as_ref() };
            let plain =
                (ev.modifierFlags() & NSEventModifierFlags::DeviceIndependentFlagsMask).is_empty();
            if let Some(me) = me.load()
                && ev.keyCode() == ESCAPE
                && plain
                && *me.ivars().page.borrow() != Page::Machines
                && ev.window(MainThreadMarker::from(&*me)).is_some_and(|w| {
                    me.ivars()
                        .window
                        .borrow()
                        .as_ref()
                        .is_some_and(|ours| std::ptr::eq(&*w, &**ours))
                })
            {
                me.go(Page::Machines);
                return std::ptr::null_mut();
            }
            event.as_ptr()
        });
        // SAFETY: the handler returns the event or null, as the monitor requires.
        let monitor = unsafe {
            NSEvent::addLocalMonitorForEventsMatchingMask_handler(
                objc2_app_kit::NSEventMask::KeyDown,
                &block,
            )
        };
        *self.ivars().escape.borrow_mut() = monitor;
    }

    /// Show the machines as cards or as a list, and remember which.
    fn set_list(&self, list: bool) {
        let iv = self.ivars();
        iv.list.set(list);
        // Cards or a list are ways of showing the Machines view: asking for one goes there.
        self.go(Page::Machines);
        if let Some(switch) = iv.mode_switch.borrow().as_ref() {
            switch.setSelectedSegment(isize::from(list));
        }
        if !is_test_center() {
            NSUserDefaults::standardUserDefaults()
                .setBool_forKey(list, &NSString::from_str(LIST_KEY));
        }
        self.refresh(false);
    }

    /// Put the menu-bar icon up, or take it down.
    fn show_menu_bar_icon(&self, show: bool) {
        let iv = self.ivars();
        let mtm = self.mtm();
        if !show {
            if let Some(item) = iv.status_item.borrow_mut().take() {
                NSStatusBar::systemStatusBar().removeStatusItem(&item);
            }
            return;
        }
        if iv.status_item.borrow().is_some() {
            return;
        }
        let item = NSStatusBar::systemStatusBar().statusItemWithLength(NSVariableStatusItemLength);
        if let Some(button) = item.button(mtm) {
            if let Some(img) = NSImage::imageWithSystemSymbolName_accessibilityDescription(
                &NSString::from_str("server.rack"),
                Some(&NSString::from_str("Limina")),
            ) {
                img.setTemplate(true);
                button.setImage(Some(&img));
            }
            button.setToolTip(Some(&NSString::from_str("Limina machines")));
        }
        let menu = NSMenu::new(mtm);
        menu.setDelegate(Some(ProtocolObject::from_ref(self)));
        item.setMenu(Some(&menu));
        *iv.status_item.borrow_mut() = Some(item);
    }

    /// The menu-bar icon's menu: the machines by state, each opening as a double click would,
    /// then New Machine…, the window, the icon's own switch and Quit.
    fn fill_status_menu(&self, menu: &NSMenu) {
        let mtm = self.mtm();
        menu.removeAllItems();
        let rows = self.ivars().rows.borrow().clone();
        let now = now();
        // The menu's three groups, in order.
        let group = |p: Phase| match p {
            Phase::Running | Phase::Paused | Phase::Stopping | Phase::Busy => 0,
            Phase::Parked | Phase::Suspended => 1,
            Phase::Stopped | Phase::Broken => 2,
        };
        for (g, title) in ["Running", "Suspended", "Stopped"].into_iter().enumerate() {
            let mut header = false;
            for (i, row) in rows.iter().enumerate() {
                let phase = self.phase(row);
                if group(phase) != g {
                    continue;
                }
                if !header {
                    menu.addItem(&NSMenuItem::sectionHeaderWithTitle(
                        &NSString::from_str(title),
                        mtm,
                    ));
                    header = true;
                }
                let item = self.menu_item(mtm, &row.name, "openClicked:", "", i as isize);
                let what = match phase {
                    Phase::Running | Phase::Paused | Phase::Parked if row.windowed => {
                        "Show Window".to_string()
                    }
                    Phase::Suspended => "Resume".to_string(),
                    Phase::Stopped if row.blocked.is_none() => "Start".to_string(),
                    _ => cards::state_line(phase, row.since, now),
                };
                let held = cards::figures(row)[0].clone();
                item.setSubtitle(Some(&NSString::from_str(
                    &if row.state.is_up() && held != "—" {
                        format!("{what} · {held} held")
                    } else {
                        what
                    },
                )));
                menu.addItem(&item);
            }
        }
        if !rows.is_empty() {
            menu.addItem(&NSMenuItem::separatorItem(mtm));
        }
        menu.addItem(&self.menu_item(mtm, "New Machine…", "newVmClicked:", "", -1));
        menu.addItem(&self.menu_item(mtm, "Open Limina", "showCenterClicked:", "", -1));
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        menu.addItem(&self.menu_item(
            mtm,
            "Show Icon in Menu Bar",
            "toggleMenuBarIconClicked:",
            "",
            -1,
        ));
        // SAFETY: AppKit's own action, no target: the application answers it.
        let quit = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(mtm),
                &NSString::from_str("Quit Limina"),
                Some(sel!(terminate:)),
                &NSString::new(),
            )
        };
        menu.addItem(&quit);
    }

    fn menu_item(
        &self,
        mtm: MainThreadMarker,
        title: &str,
        action: &str,
        key: &str,
        tag: isize,
    ) -> Retained<NSMenuItem> {
        // SAFETY: standard target/action wiring; the controller outlives every menu.
        let item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(mtm),
                &NSString::from_str(title),
                Some(Sel::register(&std::ffi::CString::new(action).unwrap())),
                &NSString::from_str(key),
            )
        };
        // ⌥⌘C copies the SSH command: plain ⌘C is the Edit menu's.
        if action == "copySshClicked:" {
            item.setKeyEquivalentModifierMask(
                NSEventModifierFlags::Command | NSEventModifierFlags::Option,
            );
        }
        unsafe { item.setTarget(Some(self.as_ref())) };
        item.setTag(tag);
        item
    }

    /// The card's menu: what can be done to VM `index` now.
    pub fn card_menu(&self, index: usize) -> Option<Retained<NSMenu>> {
        let row = self.ivars().rows.borrow().get(index).cloned()?;
        // The Resources page marks no machine, so none is selected there: the Machine menu would
        // act on it unseen. These items name their machine themselves.
        if *self.ivars().page.borrow() != Page::Resources {
            self.select(Some(&row.bundle.path));
        }
        let mtm = self.mtm();
        let menu = NSMenu::new(mtm);
        let mut pending_separator = false;
        for &(title, action, key) in ACTIONS {
            if title.is_empty() {
                pending_separator = menu.numberOfItems() > 0;
                continue;
            }
            let sel = Sel::register(&std::ffi::CString::new(action).unwrap());
            if !self.allowed(sel, &row) {
                continue;
            }
            if pending_separator {
                menu.addItem(&NSMenuItem::separatorItem(mtm));
                pending_separator = false;
            }
            let title = if sel == sel!(startClicked:) && row.state == MachineState::Suspended {
                "Resume"
            } else {
                title
            };
            let item = self.menu_item(mtm, title, action, key, index as isize);
            menu.addItem(&item);
        }
        log::debug!(
            "control center: {}'s menu: {}",
            row.name,
            menu.itemArray()
                .iter()
                .filter(|i| !i.isSeparatorItem())
                .map(|i| i.title().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        );
        Some(menu)
    }

    fn validate(&self, item: &NSMenuItem) -> bool {
        let Some(action) = item.action() else {
            return true;
        };
        if [
            sel!(newVmClicked:),
            sel!(importClicked:),
            sel!(emptyVmClicked:),
            sel!(findClicked:),
            sel!(machinesClicked:),
            sel!(resourcesClicked:),
            sel!(showCenterClicked:),
        ]
        .contains(&action)
        {
            return true;
        }
        let on = |yes: bool| {
            item.setState(if yes {
                NSControlStateValueOn
            } else {
                NSControlStateValueOff
            })
        };
        if action == sel!(showCardsClicked:) || action == sel!(showListClicked:) {
            on(self.ivars().list.get() == (action == sel!(showListClicked:)));
            return true;
        }
        if action == sel!(toggleMenuBarIconClicked:) {
            on(self.ivars().status_item.borrow().is_some());
            return true;
        }
        let Some(row) = self.row_for(item) else {
            return false;
        };
        // Start's title follows what it will do.
        if action == sel!(startClicked:) {
            item.setTitle(&NSString::from_str(
                if row.state == MachineState::Suspended {
                    "Resume"
                } else {
                    "Start"
                },
            ));
        }
        self.allowed(action, &row)
    }

    /// Whether `action` applies to `row` as it stands.
    fn allowed(&self, action: Sel, row: &VmRow) -> bool {
        if action == sel!(showDetailsClicked:) {
            // Not the page already on screen.
            return self.detail_path().as_ref() != Some(&row.bundle.path);
        }
        action_of(action).is_some_and(|a| a.allowed(row, self.phase(row)))
    }

    fn phase(&self, row: &VmRow) -> Phase {
        let iv = self.ivars();
        Phase::of(
            row,
            iv.busy.is_busy(&row.bundle.path),
            iv.stopping.borrow().contains(&row.bundle.path),
        )
    }

    /// A card or sidebar row was clicked: select it, and on a double click open it.
    /// A sidebar machine shows its details as well; the sidebar's Machines and Resources items
    /// show those pages.
    pub fn picked(&self, target: Target, open: bool) {
        let row = match target {
            Target::All | Target::Resources => None,
            Target::Vm(i) | Target::Details(i) => self.ivars().rows.borrow().get(i).cloned(),
        };
        self.select(row.as_ref().map(|r| &r.bundle.path));
        match target {
            Target::All => self.go(Page::Machines),
            Target::Resources => self.go(Page::Resources),
            Target::Details(_) => self.show_details(),
            Target::Vm(_) => {}
        }
        if let (Some(row), true) = (row, open) {
            self.open(&row);
        }
    }

    /// Show the selected machine's details, or with none selected the Machines view.
    fn show_details(&self) {
        let selected = self.ivars().selected.borrow().clone();
        self.go(selected.map_or(Page::Machines, Page::Details));
    }

    /// Show `page`.
    fn go(&self, page: Page) {
        let iv = self.ivars();
        let before = iv.page.replace(page.clone());
        if before == page {
            return;
        }
        let on = page == Page::Resources;
        super::live::want_histories(on);
        if toolbar_items(&before) != toolbar_items(&page) {
            self.fill_toolbar(toolbar_items(&page));
        }
        self.show_selection();
        // The rows on screen have no histories yet: ask for some now.
        self.refresh(on);
    }

    /// Put `items` in the toolbar, after its space.
    fn fill_toolbar(&self, items: &[&str]) {
        let window = self.ivars().window.borrow().clone();
        let Some(toolbar) = window.and_then(|w| w.toolbar()) else {
            return;
        };
        while toolbar.items().len() > 1 {
            toolbar.removeItemAtIndex(1);
        }
        for (i, item) in items.iter().enumerate() {
            toolbar.insertItemWithItemIdentifier_atIndex(&NSString::from_str(item), 1 + i as isize);
        }
    }

    /// Opening a VM: bring its window forward if it is running, else start or resume it. One that
    /// cannot be read opens on its details, which say why.
    fn open(&self, row: &VmRow) {
        if self.allowed(sel!(showWindowClicked:), row) {
            show_vm_window(row);
        } else if self.allowed(sel!(startClicked:), row) {
            self.start(&row.bundle);
        } else if row.broken {
            self.show_details();
        }
    }

    fn start(&self, bundle: &vmlib::bundle::VmBundle) {
        self.work_on(bundle, "Starting", spawn::start_vm);
    }

    /// Do something that can block to a machine, on a thread of its own: its card reads "Working…"
    /// until the first snapshot after it, and what went wrong is said by the next refresh. `doing`
    /// begins that sentence.
    fn work_on(
        &self,
        bundle: &vmlib::bundle::VmBundle,
        doing: &'static str,
        work: impl FnOnce(&vmlib::bundle::VmBundle, &spawn::ErrorSink) -> anyhow::Result<()>
        + Send
        + 'static,
    ) {
        let ivars = self.ivars();
        let (busy, errors) = (ivars.busy.clone(), ivars.errors.clone());
        let questions = ivars.questions.clone();
        let bundle = bundle.clone();
        // Its card offers nothing meanwhile, but Finder can still open it.
        if !busy.start(&bundle.path) {
            log::info!("{doing} {}: it is still busy; ignored", bundle.shown_name());
            return;
        }
        std::thread::spawn(move || {
            match work(&bundle, &errors).map_err(|e| e.downcast::<vmlib::approval::Unasked>()) {
                Ok(()) => {}
                Err(Ok(unasked)) => questions
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .push(unasked.0),
                Err(Err(e)) => {
                    let what = format!("{doing} {}: {e:#}", bundle.shown_name());
                    errors.lock().unwrap_or_else(|p| p.into_inner()).push(what);
                }
            }
            busy.end(&bundle.path);
        });
        self.refresh(true);
    }

    /// Select a VM (or none), marking its card and sidebar row; no rebuild.
    fn select(&self, path: Option<&PathBuf>) {
        let iv = self.ivars();
        *iv.selected.borrow_mut() = path.cloned();
        // The details are the selected machine's, whatever selected it.
        if let (Page::Details(shown), Some(path)) = (&mut *iv.page.borrow_mut(), path) {
            *shown = path.clone();
        }
        self.show_selection();
    }

    fn show_selection(&self) {
        let iv = self.ivars();
        let selected = iv.selected.borrow().clone();
        let rows = iv.rows.borrow();
        let is = |i: usize| {
            selected
                .as_ref()
                .is_some_and(|p| rows.get(i).is_some_and(|r| &r.bundle.path == p))
        };
        for c in iv.cards.borrow().iter() {
            if c.list {
                view::style_list_row(&c.card, is(c.index));
            } else {
                view::style_card(&c.card, is(c.index));
            }
        }
        // The sidebar marks the page shown.
        let page = iv.page.borrow().clone();
        for (i, r) in iv.sidebar_rows.borrow().iter().enumerate() {
            view::style_sidebar_row(r, matches!(page, Page::Details(_)) && is(i));
        }
        for (item, its) in [
            (&iv.machines_item, Page::Machines),
            (&iv.resources_item, Page::Resources),
        ] {
            if let Some(item) = item.borrow().as_ref() {
                view::style_sidebar_row(item, page == its);
            }
        }
    }

    /// Re-show the (possibly closed/hidden) center window and bring the app forward.
    fn show_window(&self) {
        if let Some(window) = self.ivars().window.borrow().as_ref() {
            window.makeKeyAndOrderFront(None);
        }
        let app = NSApplication::sharedApplication(self.mtm());
        #[allow(deprecated)]
        app.activateIgnoringOtherApps(true);
        self.refresh(true);
    }

    /// Build the static chrome: the toolbar, the sidebar, and the Machines view's scroll view
    /// with its memory bar slot, card column and empty-library note.
    fn build_ui(&self, mtm: MainThreadMarker, window: &NSWindow) {
        let toolbar = NSToolbar::initWithIdentifier(
            NSToolbar::alloc(mtm),
            &NSString::from_str("LiminaCenter"),
        );
        toolbar.setDelegate(Some(ProtocolObject::from_ref(self)));
        toolbar.setDisplayMode(NSToolbarDisplayMode::IconOnly);
        toolbar.setAllowsUserCustomization(false);
        window.setToolbarStyle(NSWindowToolbarStyle::Unified);
        window.setToolbar(Some(&toolbar));

        let sidebar = self.build_sidebar(mtm);
        let main = self.build_main(mtm);

        let split = NSSplitViewController::new(mtm);
        let side_vc = NSViewController::new(mtm);
        side_vc.setView(&sidebar);
        let side_item = NSSplitViewItem::sidebarWithViewController(&side_vc);
        side_item.setMinimumThickness(180.0);
        side_item.setMaximumThickness(280.0);
        side_item.setCanCollapse(true);
        split.addSplitViewItem(&side_item);
        let main_vc = NSViewController::new(mtm);
        main_vc.setView(&main);
        split.addSplitViewItem(&NSSplitViewItem::splitViewItemWithViewController(&main_vc));
        let frame = window.frame();
        window.setContentViewController(Some(&split));
        // Setting a content view controller sizes the window to it; keep the one asked for.
        window.setFrame_display(frame, false);
    }

    fn build_sidebar(&self, mtm: MainThreadMarker) -> Retained<NSView> {
        let target: &AnyObject = self.as_ref();
        let count = view::secondary(mtm, "", 12.0);
        let all_label = view::label(mtm, "Machines", 13.0, false);
        let all_row = view::stack(mtm, false, 6.0, &[&all_label, &view::spacer(mtm), &count]);
        let all = Pick::new(mtm, self, Target::All, &all_row, 6.0);
        let resources = view::label(mtm, "Resources", 13.0, false);
        let resources_row = view::stack(mtm, false, 6.0, &[&resources, &view::spacer(mtm)]);
        let resources = Pick::new(mtm, self, Target::Resources, &resources_row, 6.0);

        let vms = view::stack(mtm, true, 2.0, &[]);
        let import = view::button(mtm, target, "Import Disk Image…", sel!(importClicked:), -1);
        let empty = view::button(mtm, target, "Empty Machine…", sel!(emptyVmClicked:), -1);
        for (b, sym) in [(&import, "square.and.arrow.down"), (&empty, "plus.square")] {
            b.setBordered(false);
            if let Some(img) = view::symbol(sym, 12.0) {
                b.setImage(Some(&img));
                b.setImagePosition(objc2_app_kit::NSCellImagePosition::ImageLeading);
            }
        }
        let note = view::secondary(mtm, "", 11.0);

        let column = view::stack(mtm, true, 2.0, &[]);
        column.setEdgeInsets(NSEdgeInsets {
            top: 8.0,
            left: 10.0,
            bottom: 10.0,
            right: 10.0,
        });
        let header = |t: &str| {
            let h = view::secondary(mtm, t, 11.0);
            h.setFont(Some(&objc2_app_kit::NSFont::boldSystemFontOfSize(11.0)));
            let s = view::stack(mtm, false, 0.0, &[&h]);
            s.setEdgeInsets(NSEdgeInsets {
                top: 12.0,
                left: 6.0,
                bottom: 2.0,
                right: 6.0,
            });
            s
        };
        let machines_heading = header("Machines");
        let wide: Vec<Retained<NSView>> = vec![
            Retained::into_super(Retained::into_super(all.clone())),
            Retained::into_super(Retained::into_super(resources.clone())),
            Retained::into_super(machines_heading.clone()),
            Retained::into_super(vms.clone()),
            Retained::into_super(header("New")),
        ];
        for v in &wide {
            column.addView_inGravity(v, NSStackViewGravity::Top);
            view::same_width(v, &column, 20.0);
        }
        column.addView_inGravity(&import, NSStackViewGravity::Top);
        column.addView_inGravity(&empty, NSStackViewGravity::Top);
        note.setLineBreakMode(objc2_app_kit::NSLineBreakMode::ByTruncatingMiddle);

        // The column hangs from the top, below the title bar the sidebar runs under; the
        // library note sits at the bottom. Neither stretches to fill the height.
        let container = NSView::new(mtm);
        column.setTranslatesAutoresizingMaskIntoConstraints(false);
        note.setTranslatesAutoresizingMaskIntoConstraints(false);
        container.addSubview(&column);
        container.addSubview(&note);
        objc2_app_kit::NSLayoutConstraint::activateConstraints(&NSArray::from_retained_slice(&[
            column
                .topAnchor()
                .constraintEqualToAnchor(&container.safeAreaLayoutGuide().topAnchor()),
            column
                .leadingAnchor()
                .constraintEqualToAnchor(&container.leadingAnchor()),
            column
                .trailingAnchor()
                .constraintEqualToAnchor(&container.trailingAnchor()),
            note.leadingAnchor()
                .constraintEqualToAnchor_constant(&container.leadingAnchor(), 16.0),
            note.trailingAnchor()
                .constraintEqualToAnchor_constant(&container.trailingAnchor(), -16.0),
            note.bottomAnchor()
                .constraintEqualToAnchor_constant(&container.bottomAnchor(), -12.0),
        ]));

        let iv = self.ivars();
        *iv.sidebar_vms.borrow_mut() = Some(vms);
        *iv.machines_heading.borrow_mut() = Some(Retained::into_super(machines_heading));
        *iv.machines_item.borrow_mut() = Some(all);
        *iv.resources_item.borrow_mut() = Some(resources);
        *iv.library_note.borrow_mut() = Some(note);
        *iv.count_label.borrow_mut() = Some(count);
        container
    }

    fn build_main(&self, mtm: MainThreadMarker) -> Retained<NSView> {
        let content = NSView::new(mtm);
        let scroll = NSScrollView::new(mtm);
        scroll.setContentView(&view::TopClip::new(mtm));
        scroll.setTranslatesAutoresizingMaskIntoConstraints(false);
        scroll.setHasVerticalScroller(true);
        scroll.setDrawsBackground(false);
        content.addSubview(&scroll);

        let memory_slot = view::stack(mtm, true, 0.0, &[]);
        let detail_slot = view::stack(mtm, true, 0.0, &[]);
        let resources_slot = view::stack(mtm, true, 0.0, &[]);
        let machines_slot = view::stack(mtm, true, 16.0, &[]);
        let grid = view::stack(mtm, true, GAP, &[]);
        // Only for a Find that matches nothing; an empty library has the welcome.
        let empty = view::secondary(mtm, "", 13.0);
        let welcome = self.welcome(mtm);
        let hint = view::secondary(
            mtm,
            "Double-click a machine to open it. Right-click, or click …, for everything else.",
            11.0,
        );
        hint.setTextColor(Some(&NSColor::tertiaryLabelColor()));
        let doc = view::stack(mtm, true, 16.0, &[]);
        doc.setEdgeInsets(NSEdgeInsets {
            top: MARGIN,
            left: MARGIN,
            bottom: MARGIN,
            right: MARGIN,
        });
        for v in [
            Retained::into_super(memory_slot.clone()),
            Retained::into_super(Retained::into_super(empty.clone())),
            welcome.clone(),
            Retained::into_super(grid.clone()),
            Retained::into_super(Retained::into_super(hint.clone())),
        ] {
            machines_slot.addView_inGravity(&v, NSStackViewGravity::Top);
            view::same_width(&v, &machines_slot, 0.0);
        }
        // One view for each page, and one of them shown.
        for v in [&machines_slot, &detail_slot, &resources_slot] {
            doc.addView_inGravity(v, NSStackViewGravity::Top);
            view::same_width(v, &doc, 2.0 * MARGIN);
        }
        detail_slot.setHidden(true);
        resources_slot.setHidden(true);
        // The document is at least as tall as the scroll view; the spacer takes the slack, so the
        // views keep their spacing instead of spreading apart.
        doc.setDistribution(objc2_app_kit::NSStackViewDistribution::Fill);
        let slack = NSView::new(mtm);
        slack.setContentHuggingPriority_forOrientation(
            1.0,
            objc2_app_kit::NSLayoutConstraintOrientation::Vertical,
        );
        doc.addView_inGravity(&slack, NSStackViewGravity::Top);
        doc.setTranslatesAutoresizingMaskIntoConstraints(false);
        scroll.setDocumentView(Some(&doc));
        let clip = scroll.contentView();
        // Below the window's own resize priorities (490 is AppKit's for a drag that does not resize
        // the window): what a page needs may be cut, and never holds the window wide or widens it.
        let width = doc
            .widthAnchor()
            .constraintEqualToAnchor(&clip.widthAnchor());
        width.setPriority(490.0);
        scroll.setHorizontalScrollElasticity(objc2_app_kit::NSScrollElasticity::None);
        objc2_app_kit::NSLayoutConstraint::activateConstraints(&NSArray::from_retained_slice(&[
            scroll
                .topAnchor()
                .constraintEqualToAnchor(&content.safeAreaLayoutGuide().topAnchor()),
            scroll
                .leadingAnchor()
                .constraintEqualToAnchor(&content.leadingAnchor()),
            scroll
                .trailingAnchor()
                .constraintEqualToAnchor(&content.trailingAnchor()),
            scroll
                .bottomAnchor()
                .constraintEqualToAnchor(&content.bottomAnchor()),
            doc.topAnchor().constraintEqualToAnchor(&clip.topAnchor()),
            doc.leadingAnchor()
                .constraintEqualToAnchor(&clip.leadingAnchor()),
            width,
            doc.heightAnchor()
                .constraintGreaterThanOrEqualToAnchor(&clip.heightAnchor()),
        ]));
        let iv = self.ivars();
        *iv.memory_slot.borrow_mut() = Some(memory_slot);
        *iv.machines_slot.borrow_mut() = Some(machines_slot);
        *iv.detail_slot.borrow_mut() = Some(detail_slot);
        *iv.resources_slot.borrow_mut() = Some(resources_slot);
        *iv.grid.borrow_mut() = Some(grid);
        *iv.scroll.borrow_mut() = Some(scroll);
        *iv.empty_label.borrow_mut() = Some(empty);
        *iv.welcome.borrow_mut() = Some(welcome);
        *iv.hint.borrow_mut() = Some(hint);
        content
    }

    /// An empty library's first screen: what a machine is made from, and a button for each way.
    fn welcome(&self, mtm: MainThreadMarker) -> Retained<NSView> {
        let target: &AnyObject = self.as_ref();
        let title = view::label(mtm, "No machines yet", 15.0, true);
        let text = view::secondary(
            mtm,
            "Make a new machine, or import a disk image you already have.",
            13.0,
        );
        let new = view::button(mtm, target, "New Machine…", sel!(newVmClicked:), -1);
        new.setKeyEquivalent(&NSString::from_str("\r"));
        let import = view::button(mtm, target, "Import Disk Image…", sel!(importClicked:), -1);
        let buttons = view::stack(mtm, false, 8.0, &[&new, &import]);
        let s = view::stack(mtm, true, 8.0, &[&title, &text, &buttons]);
        s.setAlignment(NSLayoutAttribute::Leading);
        s.setHidden(true);
        Retained::into_super(s)
    }

    /// Refresh the model and bring the window up to date: rebuild the cards and the sidebar if
    /// what they show changed shape (or `force`), else update the figures in place. Also drains
    /// background-thread errors into an alert. Called by the timer and after every user action.
    ///
    /// The snapshot itself runs on a background thread ([`model::Snapshotter`]): it `stat()`s
    /// every VM's disks, which a dead network mount can block for seconds. This asks for one and
    /// applies whichever has finished; `force` makes the next one rebuild even if nothing in it
    /// changed. Busy/stopping flips are local state and apply at once, against the rows already
    /// on screen.
    pub fn refresh(&self, force: bool) {
        let drained: Vec<String> = std::mem::take(&mut *self.ivars().errors.lock().unwrap());
        if !drained.is_empty() {
            self.after_this_tick(move |me| {
                me.alert("Background operation failed", &drained.join("\n\n"));
            });
        }
        let questions = std::mem::take(
            &mut *self
                .ivars()
                .questions
                .lock()
                .unwrap_or_else(|p| p.into_inner()),
        );
        for q in questions {
            // Finder can open it again while its question is up.
            if self
                .ivars()
                .asking
                .borrow_mut()
                .insert(q.bundle.path.clone())
            {
                self.after_this_tick(move |me| me.ask_to_start(&q));
            }
        }

        let iv = self.ivars();
        // Running machines' pictures are asked for only while someone can see them.
        let seen = iv.window.borrow().as_ref().is_some_and(|w| {
            w.isVisible()
                && w.occlusionState()
                    .contains(objc2_app_kit::NSWindowOcclusionState::Visible)
        });
        super::live::want_pictures(seen);
        if force {
            iv.force_next.set(true);
        }
        let due = iv
            .last_request
            .get()
            .is_none_or(|t| t.elapsed() >= SNAPSHOT_EVERY);
        if (force || due) && iv.snapshotter.request() {
            iv.last_request.set(Some(std::time::Instant::now()));
        }
        let fresh = iv.snapshotter.take().map(|(taken, rows)| {
            iv.busy.seen(taken);
            rows
        });
        if let Some(rows) = &fresh {
            self.sync_settings(rows);
        }
        let force = fresh.is_some() && iv.force_next.take();
        let new = fresh.is_some();
        let snap = fresh.unwrap_or_else(|| iv.rows.borrow().clone());
        // A button that is replaced between the press and the release never acts, so the page is
        // rebuilt once the mouse is let go. Not so for a new width: that is the window's edge
        // being dragged.
        if NSEvent::pressedMouseButtons() & 1 != 0 {
            let shape = self.shape_of(&snap);
            let put_off = iv
                .shape
                .borrow()
                .as_ref()
                .is_some_and(|s| s.columns == shape.columns && (force || *s != shape));
            if put_off {
                iv.force_next.set(force || iv.force_next.get());
                iv.last_request.set(None);
                return;
            }
        }
        // A bundle that is no longer running is done "stopping".
        iv.stopping
            .borrow_mut()
            .retain(|p| snap.iter().any(|r| &r.bundle.path == p && r.state.is_up()));
        // A selection whose VM is gone goes with it.
        let gone = iv
            .selected
            .borrow()
            .as_ref()
            .is_some_and(|p| !snap.iter().any(|r| &r.bundle.path == p));
        if gone {
            *iv.selected.borrow_mut() = None;
            if self.detail_path().is_some() {
                *iv.page.borrow_mut() = Page::Machines;
            }
        }

        *iv.rows.borrow_mut() = snap.clone();
        let shape = self.shape_of(&snap);
        let rebuilt = force || iv.shape.borrow().as_ref() != Some(&shape);
        if rebuilt {
            self.rebuild(&snap, shape.columns);
            let turned = iv
                .shape
                .borrow()
                .as_ref()
                .is_some_and(|s| s.page != shape.page);
            // Another page starts at its top, wherever the last one was scrolled to.
            if turned && let Some(scroll) = iv.scroll.borrow().as_ref() {
                let clip = scroll.contentView();
                clip.scrollToPoint(NSPoint::new(0.0, 0.0));
                scroll.reflectScrolledClipView(&clip);
            }
            *iv.shape.borrow_mut() = Some(shape);
        }
        // The figures change only with a snapshot; redoing them every tick would reset an open
        // tooltip and read the Mac's memory four times a second for nothing.
        if new || rebuilt {
            self.update_in_place(&snap);
            // The clip view's layout is what places the document, and AppKit can lay out what is
            // in the document at a new height without marking the clip view: the document then
            // keeps the last page's taller frame, and the page sits low under blank space.
            if let Some(scroll) = iv.scroll.borrow().as_ref() {
                scroll.contentView().setNeedsLayout(true);
            }
        }
    }

    /// How wide the part of the window beside the sidebar is.
    fn body_width(&self) -> f64 {
        self.ivars()
            .scroll
            .borrow()
            .as_ref()
            .map_or(0.0, |s| s.contentView().bounds().size.width)
    }

    fn columns(&self) -> usize {
        let width = self.body_width();
        if self.ivars().list.get() && *self.ivars().page.borrow() == Page::Machines {
            view::list_level(width, 2.0 * MARGIN)
        } else if width >= TWO_COLUMNS_FROM {
            2
        } else {
            1
        }
    }

    fn shape_of(&self, rows: &[VmRow]) -> Shape {
        Shape {
            rows: rows
                .iter()
                .map(|r| CardShape {
                    path: r.bundle.path.clone(),
                    name: r.name.clone(),
                    phase: self.phase(r),
                    config: cards::config_lines(r),
                    ssh: r.ssh.clone(),
                    since: r.since,
                    frame: r.thumbnail.as_ref().map(|p| {
                        let stamp = (!r.state.has_guest())
                            .then(|| super::model::modified(p))
                            .flatten();
                        (p.clone(), stamp)
                    }),
                    blocked: r.blocked.clone(),
                    shares: r.shares.clone(),
                    mic: r.mic,
                    colour: r.colour,
                })
                .collect(),
            columns: self.columns(),
            list: self.ivars().list.get(),
            find: self.ivars().find.borrow().clone(),
            page: self.ivars().page.borrow().clone(),
        }
    }

    /// The machine whose details are on screen, if they are.
    fn detail_path(&self) -> Option<PathBuf> {
        match &*self.ivars().page.borrow() {
            Page::Details(path) => Some(path.clone()),
            Page::Machines | Page::Resources => None,
        }
    }

    /// Rebuild the cards and the sidebar's machine list.
    fn rebuild(&self, rows: &[VmRow], columns: usize) {
        let mtm = self.mtm();
        let iv = self.ivars();
        // Sidebar.
        if let Some(list) = iv.sidebar_vms.borrow().as_ref() {
            clear(list);
            let mut picks = Vec::new();
            for (i, row) in rows.iter().enumerate() {
                let dot = view::label(mtm, "●", 10.0, false);
                dot.setTextColor(Some(&phase_colour(self.phase(row))));
                view::keep_whole(&dot);
                let name = view::label(mtm, &row.name, 13.0, false);
                let line = view::stack(mtm, false, 6.0, &[&dot, &name]);
                let pick = Pick::new(mtm, self, Target::Details(i), &line, 4.0);
                pick.setToolTip(Some(&NSString::from_str(&cards::state_line(
                    self.phase(row),
                    row.since,
                    now(),
                ))));
                list.addView_inGravity(&pick, NSStackViewGravity::Top);
                view::same_width(&pick, list, 0.0);
                picks.push(pick);
            }
            *iv.sidebar_rows.borrow_mut() = picks;
        }
        let Some(grid) = iv.grid.borrow().clone() else {
            return;
        };
        clear(&grid);
        let detail = self
            .detail_path()
            .and_then(|p| rows.iter().position(|r| r.bundle.path == p));
        self.build_details(rows, detail, columns);
        let page = iv.page.borrow().clone();
        for (slot, shown) in [
            (&iv.machines_slot, page == Page::Machines),
            (&iv.detail_slot, matches!(page, Page::Details(_))),
            (&iv.resources_slot, page == Page::Resources),
        ] {
            if let Some(slot) = slot.borrow().as_ref() {
                slot.setHidden(!shown);
            }
        }
        if page != Page::Resources {
            if let Some(slot) = iv.resources_slot.borrow().as_ref() {
                clear(slot);
            }
            *iv.resources.borrow_mut() = None;
        }
        // The window is named for what it shows.
        if let Some(w) = iv.window.borrow().as_ref() {
            let title = match (&page, detail) {
                (_, Some(i)) => rows[i].name.as_str(),
                (Page::Resources, _) => "Resources",
                _ => "Machines",
            };
            if w.title().to_string() != title {
                w.setTitle(&NSString::from_str(title));
            }
        }
        if let Some(h) = iv.machines_heading.borrow().as_ref() {
            h.setHidden(rows.is_empty());
        }
        if page != Page::Machines {
            *iv.cards.borrow_mut() = Vec::new();
            self.show_selection();
            return;
        }
        // Find narrows the view to the machines it picks out; each keeps its index in `rows`.
        let find = iv.find.borrow().clone();
        let shown: Vec<(usize, &VmRow)> = rows
            .iter()
            .enumerate()
            .filter(|(_, r)| cards::matches(&r.name, &find))
            .collect();
        let built: Vec<CardRefs> = if iv.list.get() {
            self.build_list(mtm, &grid, &shown, columns)
        } else {
            self.build_cards(mtm, &grid, &shown, columns)
        };
        *iv.cards.borrow_mut() = built;
        if let Some(w) = iv.welcome.borrow().as_ref() {
            w.setHidden(!rows.is_empty());
        }
        if let Some(h) = iv.hint.borrow().as_ref() {
            h.setHidden(shown.is_empty());
        }
        if let Some(empty) = iv.empty_label.borrow().as_ref() {
            let note = (!rows.is_empty() && shown.is_empty())
                .then(|| format!("No machines match “{}”.", find.trim()));
            empty.setHidden(note.is_none());
            if let Some(note) = note {
                set_text(empty, &note);
            }
        }
        self.show_selection();
    }

    /// The details of the machine at `detail`, or none.
    fn build_details(&self, rows: &[VmRow], detail: Option<usize>, columns: usize) {
        let iv = self.ivars();
        let mtm = self.mtm();
        let Some(slot) = iv.detail_slot.borrow().clone() else {
            return;
        };
        clear(&slot);
        *iv.overview.borrow_mut() = None;
        let Some(i) = detail else {
            return;
        };
        let row = &rows[i];
        let phase = self.phase(row);
        let frame = row.thumbnail.as_deref().and_then(|p| self.frame(p));
        let (page, refs) = overview::build(
            mtm,
            self.as_ref(),
            row,
            overview::Parts {
                index: i,
                phase,
                frame: frame.as_deref(),
                buttons: self.detail_buttons(mtm, row, phase, i as isize),
                columns,
                location: tilde(&row.bundle.path),
            },
        );
        slot.addView_inGravity(&page, NSStackViewGravity::Top);
        view::same_width(&page, &slot, 0.0);
        *iv.overview.borrow_mut() = Some(refs);
    }

    /// The details page's buttons: the card's main one, then Suspend and Settings… when they
    /// apply and it is not one of them, then the "…" menu with everything else (Shut Down
    /// included). More would hold the window wider than its 740-point minimum.
    fn detail_buttons(
        &self,
        mtm: MainThreadMarker,
        row: &VmRow,
        phase: Phase,
        tag: isize,
    ) -> Vec<Retained<NSButton>> {
        let target: &AnyObject = self.as_ref();
        let mut buttons = Vec::new();
        // The card's button is the way here: a machine that cannot be read has its ways out.
        let main = match &row.trouble {
            Some(t) => {
                if t.has_file {
                    let open = view::button(
                        mtm,
                        target,
                        "Open vm.toml",
                        sel!(openDefinitionClicked:),
                        tag,
                    );
                    open.setBezelColor(Some(&NSColor::controlAccentColor()));
                    buttons.push(open);
                }
                Some(view::button(
                    mtm,
                    target,
                    "Show in Finder",
                    sel!(showInFinderClicked:),
                    tag,
                ))
            }
            None => self.main_button(mtm, row, phase, tag),
        };
        let main_action = main.as_ref().and_then(|b| b.action());
        buttons.extend(main);
        for (title, action) in [
            ("Suspend", sel!(suspendClicked:)),
            ("Settings…", sel!(settingsClicked:)),
        ] {
            if Some(action) != main_action && self.allowed(action, row) {
                buttons.push(view::button(mtm, target, title, action, tag));
            }
        }
        buttons.push(view::icon_button(
            mtm,
            target,
            "ellipsis.circle",
            "More actions",
            sel!(moreClicked:),
            tag,
        ));
        buttons
    }

    /// The cards, `columns` abreast.
    fn build_cards(
        &self,
        mtm: MainThreadMarker,
        grid: &NSStackView,
        shown: &[(usize, &VmRow)],
        columns: usize,
    ) -> Vec<CardRefs> {
        let built: Vec<CardRefs> = shown
            .iter()
            .map(|&(i, row)| self.card(mtm, i, row))
            .collect();
        for chunk in built.chunks(columns) {
            let mut views: Vec<Retained<NSView>> = chunk
                .iter()
                .map(|c| Retained::into_super(Retained::into_super(c.card.clone())))
                .collect();
            while views.len() < columns {
                views.push(NSView::new(mtm));
            }
            let refs: Vec<&NSView> = views.iter().map(|v| &**v).collect();
            let line = view::equal_row(mtm, GAP, &refs);
            grid.addView_inGravity(&line, NSStackViewGravity::Top);
            view::same_width(&line, grid, 0.0);
        }
        built
    }

    /// The list: a header, then a row per machine in one box, with the columns `level` fits.
    fn build_list(
        &self,
        mtm: MainThreadMarker,
        grid: &NSStackView,
        shown: &[(usize, &VmRow)],
        level: usize,
    ) -> Vec<CardRefs> {
        if shown.is_empty() {
            return Vec::new();
        }
        let target: &AnyObject = self.as_ref();
        let column = view::stack(mtm, true, 2.0, &[]);
        let header = view::list_header(mtm, level);
        column.addView_inGravity(&header, NSStackViewGravity::Top);
        view::same_width(&header, &column, 0.0);
        let mut built = Vec::new();
        for &(i, row) in shown {
            let phase = self.phase(row);
            let [held, cpu, disk] = cards::list_figures(row);
            let more = view::icon_button(
                mtm,
                target,
                "ellipsis.circle",
                "More actions",
                sel!(moreClicked:),
                i as isize,
            );
            let cells = view::list_row(
                mtm,
                &view::ListRow {
                    name: &row.name,
                    colour: row.colour,
                    note: if row.broken {
                        Some(row.summary.clone())
                    } else {
                        cards::blocked_line(row)
                    }
                    .as_deref(),
                    note_alert: row.blocked.is_some(),
                    dot: &phase_colour(phase),
                    // A bundle that cannot be read has no vCPUs or network to speak of.
                    cpus: &if row.broken {
                        "—".to_string()
                    } else {
                        row.cpus.to_string()
                    },
                    held: &held,
                    cpu: &cpu,
                    disk: &disk,
                    network: &if row.broken {
                        "—".to_string()
                    } else {
                        cards::network_word(&row.network)
                    },
                },
                level,
                &more,
            );
            let pick = Pick::new(mtm, self, Target::Vm(i), &cells.view, view::LIST_INSET);
            cells
                .held
                .setToolTip(Some(&NSString::from_str(&cards::memory_tip(row))));
            column.addView_inGravity(&pick, NSStackViewGravity::Top);
            view::same_width(&pick, &column, 0.0);
            built.push(CardRefs {
                index: i,
                list: true,
                card: pick,
                state: cells.state,
                figures: [cells.held_value, cells.cpu, cells.disk],
                held: cells.held,
                picture: None,
            });
        }
        let boxed = NSBox::new(mtm);
        view::hold(&boxed, &column, 6.0, 6.0);
        view::style_card(&boxed, false);
        grid.addView_inGravity(&boxed, NSStackViewGravity::Top);
        view::same_width(&boxed, grid, 0.0);
        built
    }

    /// One VM's card: its picture beside its name and state, configuration, figures, and the
    /// "…" menu with the main button.
    fn card(&self, mtm: MainThreadMarker, index: usize, row: &VmRow) -> CardRefs {
        let target: &AnyObject = self.as_ref();
        let tag = index as isize;
        let phase = self.phase(row);
        let frame = row.thumbnail.as_deref().and_then(|p| self.frame(p));
        let (picture, shown) =
            view::thumbnail(mtm, row.colour, frame.as_deref(), row.windowed, 128.0, 80.0);
        let live = shown
            .filter(|_| row.state.has_guest())
            .zip(row.thumbnail.clone());

        let name = view::label(mtm, &row.name, 14.0, true);
        let state = view::secondary(mtm, "", 12.0);
        view::keep_whole(&state);
        let title = view::stack(mtm, false, 8.0, &[&name, &state]);
        let [compute, rest] = cards::config_lines(row);
        let blocked = cards::blocked_line(row);
        let rest_label = view::secondary(mtm, blocked.as_deref().unwrap_or(&rest), 11.5);
        if blocked.is_some() {
            rest_label.setTextColor(Some(&NSColor::systemRedColor()));
        }
        // A stack gives a hidden view's space back: a broken bundle's one line stands alone.
        rest_label.setHidden(rest.is_empty() && blocked.is_none());
        let compute_label = view::secondary(mtm, &compute, 11.5);
        if row.broken {
            compute_label.setTextColor(Some(&NSColor::systemRedColor()));
            // A sentence, not a list: it wraps before it is cut.
            compute_label.setLineBreakMode(objc2_app_kit::NSLineBreakMode::ByWordWrapping);
            compute_label.setMaximumNumberOfLines(2);
            if let Some(cell) = compute_label.cell() {
                cell.setTruncatesLastVisibleLine(true);
            }
        }
        // A narrow card cuts these lines short; the whole of each is a hover away.
        for (l, text) in [
            (&compute_label, compute.as_str()),
            (&rest_label, blocked.as_deref().unwrap_or(&rest)),
        ] {
            l.setToolTip(Some(&NSString::from_str(text)));
        }
        let config = view::stack(mtm, true, 2.0, &[&compute_label, &rest_label]);
        config.setAlignment(NSLayoutAttribute::Leading);
        let [held, cpu, disk] = cards::figures(row);
        let (held_view, held_value) = view::figure(mtm, &held, "memory held");
        let (cpu_view, cpu_value) = view::figure(mtm, &cpu, "CPU");
        let (disk_view, disk_value) = view::figure(mtm, &disk, "disk");
        disk_view.setToolTip(Some(&NSString::from_str(&format!(
            "What the disks take on this Mac{}",
            if row.disk_capacity > 0 {
                format!(", of {} they can grow to", cards::bytes(row.disk_capacity))
            } else {
                String::new()
            }
        ))));
        let numbers = view::stack(mtm, false, 18.0, &[&held_view, &cpu_view, &disk_view]);
        numbers.setAlignment(NSLayoutAttribute::Top);

        let bottom = view::stack(mtm, false, 6.0, &[]);
        // The SSH command is in the menus (Copy SSH Command); the card has room only for a
        // network that failed.
        match row.ssh.as_deref() {
            // The only place a NIC that would not start says why.
            Some(failed) if failed.starts_with("network failed") => {
                let why = view::secondary(mtm, failed, 11.0);
                why.setTextColor(Some(&NSColor::systemRedColor()));
                why.setLineBreakMode(objc2_app_kit::NSLineBreakMode::ByTruncatingTail);
                why.setToolTip(Some(&NSString::from_str(failed)));
                why.setContentCompressionResistancePriority_forOrientation(
                    250.0,
                    objc2_app_kit::NSLayoutConstraintOrientation::Horizontal,
                );
                bottom.addView_inGravity(&why, NSStackViewGravity::Leading);
            }
            // A port still to be assigned, or an address still to come, is not worth a line.
            _ => {}
        }
        bottom.addView_inGravity(&view::spacer(mtm), NSStackViewGravity::Leading);
        let more = view::icon_button(
            mtm,
            target,
            "ellipsis.circle",
            "More actions",
            sel!(moreClicked:),
            tag,
        );
        // The "…" button goes last: the main button's width follows its title, and the menu stays
        // in one place at the card's corner whatever the machine is doing.
        if let Some(main) = self.main_button(mtm, row, phase, tag) {
            bottom.addView_inGravity(&main, NSStackViewGravity::Trailing);
        }
        bottom.addView_inGravity(&more, NSStackViewGravity::Trailing);

        // It costs nothing the Mac can tell, so it has no figures.
        numbers.setHidden(row.broken);
        let info = view::stack(mtm, true, 6.0, &[&title, &config, &numbers]);
        if row.broken {
            view::same_width(&config, &info, 0.0);
            view::same_width(&compute_label, &config, 0.0);
        }
        if row.broken {
            // Its text can be shorter than the picture: the button still goes at the bottom, and
            // the space above it is this view's, not the title's to stretch into.
            info.addView_inGravity(&NSView::new(mtm), NSStackViewGravity::Top);
        }
        info.addView_inGravity(&bottom, NSStackViewGravity::Top);
        view::same_width(&bottom, &info, 0.0);
        let body = view::stack(mtm, false, 12.0, &[&picture, &info]);
        body.setAlignment(NSLayoutAttribute::Top);
        if row.broken {
            info.heightAnchor()
                .constraintGreaterThanOrEqualToAnchor(&picture.heightAnchor())
                .setActive(true);
        }
        info.setContentHuggingPriority_forOrientation(
            1.0,
            objc2_app_kit::NSLayoutConstraintOrientation::Horizontal,
        );
        info.trailingAnchor()
            .constraintEqualToAnchor(&body.trailingAnchor())
            .setActive(true);
        let card = Pick::new(mtm, self, Target::Vm(index), &body, 12.0);
        CardRefs {
            index,
            list: false,
            card,
            state,
            figures: [held_value, cpu_value, disk_value],
            held: held_view,
            picture: live,
        }
    }

    /// The card's one button: what a double click would do, or the way out of what is happening.
    fn main_button(
        &self,
        mtm: MainThreadMarker,
        row: &VmRow,
        phase: Phase,
        tag: isize,
    ) -> Option<Retained<NSButton>> {
        let target: &AnyObject = self.as_ref();
        let (title, action) = match phase {
            Phase::Busy => {
                let b = view::button(mtm, target, "Working…", sel!(startClicked:), tag);
                b.setEnabled(false);
                return Some(b);
            }
            Phase::Broken => ("Details", sel!(showDetailsClicked:)),
            Phase::Stopping => ("Force Stop", sel!(forceStopClicked:)),
            Phase::Running | Phase::Paused | Phase::Parked if row.windowed => {
                ("Show Window", sel!(showWindowClicked:))
            }
            Phase::Running | Phase::Paused | Phase::Parked => ("Shut Down", sel!(stopClicked:)),
            Phase::Suspended => ("Resume", sel!(startClicked:)),
            Phase::Stopped => ("Start", sel!(startClicked:)),
        };
        let b = view::button(mtm, target, title, action, tag);
        if action == sel!(startClicked:)
            && let Some(why) = &row.blocked
        {
            // Visible but disabled, carrying the reason: clicking a control that silently does
            // nothing is the bug this path exists to prevent.
            b.setEnabled(false);
            b.setToolTip(Some(&NSString::from_str(&format!("Cannot start: {why}"))));
        }
        Some(b)
    }

    /// The figures that move every second, the window's summary, the library note and the
    /// memory bar: updated without a rebuild.
    fn update_in_place(&self, rows: &[VmRow]) {
        let iv = self.ivars();
        let now = now();
        let phases: Vec<Phase> = rows.iter().map(|r| self.phase(r)).collect();
        for c in iv.cards.borrow().iter() {
            let (Some(row), Some(&phase)) = (rows.get(c.index), phases.get(c.index)) else {
                continue;
            };
            set_text(&c.state, &cards::state_line(phase, row.since, now));
            let figures = if c.list {
                cards::list_figures(row)
            } else {
                cards::figures(row)
            };
            for (label, text) in c.figures.iter().zip(figures) {
                set_text(label, &text);
            }
            c.held
                .setToolTip(Some(&NSString::from_str(&cards::memory_tip(row))));
            if let Some((shown, path)) = &c.picture
                && let Some(img) = self.frame(path)
                && shown.image().as_deref() != Some(&*img)
            {
                shown.setImage(Some(&img));
            }
        }
        if let Some(o) = iv.overview.borrow().as_ref()
            && let (Some(row), Some(&phase)) = (rows.get(o.index), phases.get(o.index))
        {
            set_text(&o.state, &cards::state_line(phase, row.since, now));
            for (label, (text, _)) in o.memory.iter().zip(overview::memory_figures(row)) {
                set_text(label, &text);
            }
            set_text(&o.memory_note, &overview::memory_note(row, phase));
            set_text(&o.cpu, &overview::cpu_figure(row).0);
            if let Some(disk) = &o.disk {
                set_text(disk, &overview::disk_value(row));
            }
            if let Some((shown, path)) = &o.picture
                && let Some(img) = self.frame(path)
                && shown.image().as_deref() != Some(&*img)
            {
                shown.setImage(Some(&img));
            }
        }
        if let Some(window) = iv.window.borrow().as_ref() {
            // One that is worked on is counted as what it is meanwhile: a start that is still
            // asking its question runs nothing.
            let counted: Vec<Phase> = rows
                .iter()
                .map(|r| Phase::of(r, false, self.phase(r) == Phase::Stopping))
                .collect();
            let summary = cards::summary(&counted);
            if window.subtitle().to_string() != summary {
                window.setSubtitle(&NSString::from_str(&summary));
            }
        }
        if let Some(note) = iv.library_note.borrow().as_ref() {
            let used: u64 = rows.iter().map(|r| r.disk_used).sum();
            let shown = tilde(&vmlib::bundle::library_dir());
            set_text(note, &format!("{shown} · {}", cards::bytes(used)));
        }
        if let Some(count) = iv.count_label.borrow().as_ref() {
            set_text(count, &rows.len().to_string());
        }
        self.update_memory(rows);
        self.update_resources(rows);
    }

    /// Bring the Resources page up to date, if it is the one shown.
    fn update_resources(&self, rows: &[VmRow]) {
        let iv = self.ivars();
        if *iv.page.borrow() != Page::Resources {
            return;
        }
        let Some(slot) = iv.resources_slot.borrow().clone() else {
            return;
        };
        let total = super::settings::host_memory_bytes().unwrap_or(0) >> 20;
        // Nothing until the first snapshot with the histories in it, a moment after the click.
        let Some(picture) = usage::picture(rows, iv.range.get(), now(), total) else {
            return;
        };
        let picture = std::rc::Rc::new(picture);
        let shape = resources::Shape::of(&picture, self.body_width() - 2.0 * MARGIN);
        if iv.resources.borrow().as_ref().map(|p| &p.shape) != Some(&shape) {
            clear(&slot);
            let page = resources::build(self.mtm(), self, shape, &picture);
            slot.addView_inGravity(&page.view, NSStackViewGravity::Top);
            view::same_width(&page.view, &slot, 0.0);
            *iv.resources.borrow_mut() = Some(page);
        }
        if let Some(page) = iv.resources.borrow().as_ref() {
            page.update(&picture);
        }
    }

    /// The pointer moved over one of the Resources page's charts, or off them.
    pub fn pointed(&self, at: Option<(usage::Measure, i64)>) {
        if let Some(page) = self.ivars().resources.borrow().as_ref() {
            page.point(at);
        }
    }

    fn update_memory(&self, rows: &[VmRow]) {
        let iv = self.ivars();
        let Some(slot) = iv.memory_slot.borrow().clone() else {
            return;
        };
        if *iv.page.borrow() != Page::Machines {
            return;
        }
        let Some((total, used)) = cards::mac_memory() else {
            slot.setHidden(true);
            return;
        };
        let holding: Vec<(usize, String, u64)> = rows
            .iter()
            .enumerate()
            .filter(|(_, r)| r.state.is_up())
            .filter_map(|(i, r)| {
                let u = r.usage?;
                (u.held_mib > 0).then(|| (i, r.name.clone(), u.held_mib * 1024 * 1024))
            })
            .collect();
        let segments = cards::memory_bar(total, used, &holding);
        let suspended: Vec<(String, u64)> = rows
            .iter()
            // A parked window's guest is suspended too, and takes its memory back the same way.
            .filter(|r| r.state.is_suspended())
            .map(|r| (r.name.clone(), r.mem_max_mib))
            .collect();
        let note = cards::resume_note(&suspended);
        // Rebuilt only when what it says changes: macOS's own count moves every second, the
        // labels much less often.
        let labels: Vec<cards::Segment> = segments
            .iter()
            .map(|s| cards::Segment {
                share: (s.share * 200.0).round() / 200.0,
                ..s.clone()
            })
            .collect();
        // The bar's own width: the legend breaks its lines by it.
        let width = view::inside_card(self.body_width() - 2.0 * MARGIN, MEMORY_INSET);
        let shown = Some((labels.clone(), note.clone(), width));
        if *iv.memory_shown.borrow() == shown {
            return;
        }
        *iv.memory_shown.borrow_mut() = shown;
        clear(&slot);
        let mtm = self.mtm();
        let colours: Vec<usize> = rows.iter().map(|r| r.colour).collect();
        let title = view::label(mtm, "Your Mac's memory", 13.0, true);
        let about = view::secondary(
            mtm,
            &format!(
                "{} · machines grow into the free part and give it back",
                cards::bytes(total)
            ),
            12.0,
        );
        let head = view::stack(mtm, false, 10.0, &[&title, &about]);
        let bar = view::memory_bar(mtm, &labels, &colours, width);
        let inner = view::stack(mtm, true, 10.0, &[&head, &bar]);
        if let Some(note) = note {
            let n = view::secondary(mtm, &note, 11.5);
            inner.addView_inGravity(&n, NSStackViewGravity::Top);
        }
        view::same_width(&bar, &inner, 0.0);
        let boxed = NSBox::new(mtm);
        view::hold(&boxed, &inner, MEMORY_INSET, 12.0);
        view::style_card(&boxed, false);
        slot.addView_inGravity(&boxed, NSStackViewGravity::Top);
        view::same_width(&boxed, &slot, 0.0);
        slot.setHidden(false);
    }

    /// A suspended VM's saved frame, decoded once per version of the file.
    fn frame(&self, path: &Path) -> Option<Retained<NSImage>> {
        let modified = std::fs::metadata(path).ok()?.modified().ok()?;
        let mut frames = self.ivars().frames.borrow_mut();
        if let Some((at, img)) = frames.get(path)
            && *at == modified
        {
            return Some(img.clone());
        }
        let img =
            NSImage::initWithContentsOfFile(NSImage::alloc(), &NSString::from_str(path.to_str()?))?;
        frames.insert(path.to_path_buf(), (modified, img.clone()));
        Some(img)
    }

    /// Show `row`'s Settings window, opening it if it is not open yet.
    ///
    /// The map is never borrowed across a call into a window: those can run a modal alert,
    /// and the center's timer keeps firing (and syncing the windows) inside it.
    fn open_settings(&self, row: &VmRow) {
        let existing = {
            let mut open = self.ivars().settings.borrow_mut();
            open.retain(|_, w| !w.is_closed());
            open.get(&row.bundle.path).cloned()
        };
        if let Some(w) = existing {
            w.bring_forward();
            return;
        }
        if let Some(w) = SettingsWindow::open(self.mtm(), row) {
            self.ivars()
                .settings
                .borrow_mut()
                .insert(row.bundle.path.clone(), w);
        }
    }

    /// Tell the open Settings windows how their VMs stand, close those whose VM is gone, and
    /// drop the ones the user closed.
    fn sync_settings(&self, rows: &[VmRow]) {
        let open: Vec<(PathBuf, Retained<SettingsWindow>)> = {
            let mut open = self.ivars().settings.borrow_mut();
            open.retain(|_, w| !w.is_closed());
            open.iter().map(|(p, w)| (p.clone(), w.clone())).collect()
        };
        for (path, w) in open {
            match rows.iter().find(|r| r.bundle.path == path) {
                Some(r) => w.set_state(r.state),
                None => {
                    w.close();
                    self.ivars().settings.borrow_mut().remove(&path);
                }
            }
        }
    }

    /// The VM a sender acts on: the one in its `tag`, or the selection for a tag of -1 (the
    /// main menu's Machine items).
    fn row_for(&self, sender: &AnyObject) -> Option<VmRow> {
        // SAFETY: every sender here is an NSControl or an NSMenuItem, both of which have `tag`.
        let tag: isize = unsafe { msg_send![sender, tag] };
        let rows = self.ivars().rows.borrow();
        match usize::try_from(tag) {
            Ok(i) => rows.get(i).cloned(),
            Err(_) => {
                // A selection Find has hidden is not one a menu item may act on unseen.
                let selected = self.ivars().selected.borrow();
                let path = selected.as_ref()?;
                let find = self.ivars().find.borrow();
                rows.iter()
                    .find(|r| &r.bundle.path == path && cards::matches(&r.name, &find))
                    .cloned()
            }
        }
    }

    /// Run `f`, which puts up an alert, once the status timer's tick is done: a modal alert run
    /// inside it would hold the timer (and the window's update, and the capture lever behind it)
    /// until it is dismissed. The status timer runs in common modes, so it keeps going under the
    /// alert.
    fn after_this_tick(&self, f: impl Fn(&Self) + 'static) {
        self.after(0.0, f);
    }

    /// Put the cursor in the Find field, unless it is there.
    fn begin_find(&self) {
        let item = self.ivars().find_item.borrow().clone();
        if let Some(item) = item
            && item.searchField().currentEditor().is_none()
        {
            item.beginSearchInteraction();
        }
    }

    /// Run `f` in `secs` seconds, with no tick of the status timer around it.
    fn after(&self, secs: f64, f: impl Fn(&Self) + 'static) {
        let me = self.retain();
        let block = RcBlock::new(move |_t: NonNull<NSTimer>| f(&me));
        // SAFETY: the timer is added to this thread's run loop, the main one, and keeps the block.
        unsafe {
            let timer = NSTimer::timerWithTimeInterval_repeats_block(secs, false, &block);
            NSRunLoop::currentRunLoop().addTimer_forMode(&timer, NSDefaultRunLoopMode);
        }
    }

    /// Ask what a machine has to ask before it starts, and start it if the user says so.
    fn ask_to_start(&self, question: &vmlib::approval::Question) {
        // It can have been asked for from the menu-bar icon, with another application in front.
        #[allow(deprecated)]
        NSApplication::sharedApplication(self.mtm()).activateIgnoringOtherApps(true);
        let yes = asking::ask(self.mtm(), question);
        self.ivars()
            .asking
            .borrow_mut()
            .remove(&question.bundle.path);
        if !yes {
            return;
        }
        match vmlib::approval::agree(question) {
            Ok(()) => self.start(&question.bundle),
            Err(e) => self.alert("Could not start the machine", &format!("{e:#}")),
        }
    }

    fn alert(&self, title: &str, text: &str) {
        let alert = NSAlert::new(self.mtm());
        alert.setMessageText(&NSString::from_str(title));
        alert.setInformativeText(&NSString::from_str(text));
        alert.runModal();
    }

    /// Whether to reset `row`: it asks, as Discard does, since a reset loses the guest's running
    /// state too. Holding ⌥ as the item is chosen skips the question.
    fn confirm_reset(&self, row: &VmRow) -> bool {
        if NSEvent::modifierFlags_class().contains(NSEventModifierFlags::Option) {
            return true;
        }
        let alert = NSAlert::new(self.mtm());
        alert.setMessageText(&NSString::from_str(&format!("Reset “{}”?", row.name)));
        alert.setInformativeText(&NSString::from_str(
            "It restarts at once, like pressing a reset button: anything not saved in it is lost. \
             Hold ⌥ to reset without asking.",
        ));
        alert.addButtonWithTitle(&NSString::from_str("Reset"));
        alert.addButtonWithTitle(&NSString::from_str("Cancel"));
        alert.runModal() == NSAlertFirstButtonReturn
    }

    /// Discard a suspended session after a confirmation: it is the guest's whole running state
    /// (open windows, unsaved work), and unlike Delete nothing goes to the Trash.
    fn run_discard_suspend_flow(&self, row: &VmRow) {
        // The row is up to a refresh old: the VM may have been started since.
        if vmlib::runtime::is_up(&row.bundle) {
            self.alert(
                "VM is running",
                "The suspended session has already been resumed.",
            );
            return;
        }
        let alert = NSAlert::new(self.mtm());
        alert.setMessageText(&NSString::from_str(&format!(
            "Discard “{}”'s suspended session?",
            row.name
        )));
        alert.setInformativeText(&NSString::from_str(
            "The next start boots the VM fresh. Anything open in the suspended session — \
             windows, unsaved work — is lost; the disks are kept as they are.",
        ));
        alert.addButtonWithTitle(&NSString::from_str("Discard"));
        alert.addButtonWithTitle(&NSString::from_str("Cancel"));
        if alert.runModal() != NSAlertFirstButtonReturn {
            return;
        }
        if let Err(e) = row.bundle.discard_suspend() {
            self.alert("Could not discard the suspended session", &format!("{e:#}"));
        }
    }

    /// Delete = move to the macOS Trash (recoverable), with a choice about disks:
    /// "Move to Trash" trashes the whole bundle (in-bundle disks included);
    /// "Keep Disks" first relocates in-bundle disk images out beside the bundle,
    /// detached ones included, then trashes the rest. Disks referenced by absolute path are never touched.
    fn run_delete_flow(&self, row: &VmRow) {
        if row.state.is_up() {
            self.alert("VM is running", "Stop the VM before deleting it.");
            return;
        }
        let mtm = self.mtm();
        // Which disks live inside the bundle? Those its definition names, and any it no longer
        // does: a detached disk is still there (a broken bundle has only the second kind).
        let named: Vec<PathBuf> = row
            .bundle
            .load()
            .map(|cfg| cfg.disks.iter().map(|d| d.path.clone()).collect())
            .unwrap_or_default();
        let bundle_disks = super::drives::images_in_bundle(&row.bundle, &named);

        let alert = NSAlert::new(mtm);
        alert.setMessageText(&NSString::from_str(&format!(
            "Move “{}” to the Trash?",
            row.name
        )));
        alert.setInformativeText(&NSString::from_str(if bundle_disks.is_empty() {
            "The VM bundle will be moved to the Trash. \
             Disk images outside the bundle are never touched."
        } else {
            "The VM and the disk images inside its bundle will be moved to the Trash \
             (recoverable from there). “Keep Disks” moves the disk images out into the \
             VM library first. Disk images outside the bundle are never touched."
        }));
        alert.addButtonWithTitle(&NSString::from_str("Move to Trash"));
        if !bundle_disks.is_empty() {
            alert.addButtonWithTitle(&NSString::from_str("Keep Disks"));
        }
        alert.addButtonWithTitle(&NSString::from_str("Cancel"));

        let response = alert.runModal();
        let keep_disks = !bundle_disks.is_empty() && response == NSAlertSecondButtonReturn;
        if response != NSAlertFirstButtonReturn && !keep_disks {
            return; // Cancel
        }

        let result = (|| -> anyhow::Result<()> {
            if keep_disks {
                let dest_dir = vmlib::bundle::library_dir();
                for rel in &bundle_disks {
                    let src = row.bundle.resolve_path(rel);
                    if !src.exists() {
                        continue;
                    }
                    let file = rel
                        .file_name()
                        .map(|f| f.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "disk.raw".into());
                    let dest = unique_path(&dest_dir.join(format!("{}-{}", row.name, file)));
                    std::fs::rename(&src, &dest).map_err(|e| {
                        anyhow::anyhow!("moving {} out of the bundle: {e}", src.display())
                    })?;
                }
            }
            trash(&row.bundle.path)
        })();
        if let Err(e) = result {
            self.alert("Could not delete the VM", &format!("{e:#}"));
        }
    }

    /// New…: the one entry point for making VMs — import an existing disk image,
    /// or create an empty VM (blank sparse disk + optional installer ISO).
    fn run_new_vm_flow(&self) {
        let alert = NSAlert::new(self.mtm());
        alert.setMessageText(&NSString::from_str("New Virtual Machine"));
        alert.setInformativeText(&NSString::from_str(
            "Import an existing disk image as a VM, or create an empty VM with a \
             blank disk (attach an installer ISO to install an OS into it).",
        ));
        alert.addButtonWithTitle(&NSString::from_str("Import a Disk Image…"));
        alert.addButtonWithTitle(&NSString::from_str("New Empty VM…"));
        alert.addButtonWithTitle(&NSString::from_str("Cancel"));
        match alert.runModal() {
            r if r == NSAlertFirstButtonReturn => self.run_import_flow(),
            r if r == NSAlertSecondButtonReturn => self.run_blank_vm_flow(),
            _ => {}
        }
    }

    /// New empty VM: name + blank-disk size, then an optional installer ISO. With a
    /// blank disk and an ISO, the firmware finds no bootable disk and boots the ISO
    /// (El Torito → the installer) — the OS-install path.
    fn run_blank_vm_flow(&self) {
        let mtm = self.mtm();
        let alert = NSAlert::new(mtm);
        alert.setMessageText(&NSString::from_str("New Empty VM"));
        alert.setInformativeText(&NSString::from_str(
            "The boot disk is created blank and sparse — it only uses real space as \
             the guest writes.",
        ));
        alert.addButtonWithTitle(&NSString::from_str("Create"));
        alert.addButtonWithTitle(&NSString::from_str("Cancel"));
        let accessory = NSView::initWithFrame(NSView::alloc(mtm), rect(0.0, 0.0, 300.0, 62.0));
        let name_field = labeled_field(mtm, &accessory, 34.0, "Name:", "New VM");
        let size_field = labeled_field(mtm, &accessory, 4.0, "Disk size:", "40G");
        alert.setAccessoryView(Some(&accessory));
        if alert.runModal() != NSAlertFirstButtonReturn {
            return;
        }
        let name = name_field.stringValue().to_string().trim().to_string();
        if name.is_empty() {
            self.alert("Cannot create the VM", "The VM needs a non-empty name.");
            return;
        }
        let size = match crate::parse_disk_size(&size_field.stringValue().to_string()) {
            Ok(s) => s,
            Err(e) => {
                self.alert("Invalid disk size", &format!("{e:#}"));
                return;
            }
        };

        // Optional installer ISO (referenced where it is, read-only by nature).
        let iso_alert = NSAlert::new(mtm);
        iso_alert.setMessageText(&NSString::from_str("Attach an installer ISO?"));
        iso_alert.setInformativeText(&NSString::from_str(
            "With a blank disk and an ISO attached, starting the VM boots the OS installer.",
        ));
        iso_alert.addButtonWithTitle(&NSString::from_str("Choose ISO…"));
        iso_alert.addButtonWithTitle(&NSString::from_str("No ISO"));
        iso_alert.addButtonWithTitle(&NSString::from_str("Cancel"));
        let cdrom = match iso_alert.runModal() {
            r if r == NSAlertFirstButtonReturn => {
                let panel = NSOpenPanel::openPanel(mtm);
                panel.setCanChooseFiles(true);
                panel.setCanChooseDirectories(false);
                panel.setAllowsMultipleSelection(false);
                if panel.runModal() != NSModalResponseOK {
                    return; // backing out of the picker cancels the flow
                }
                panel
                    .URL()
                    .and_then(|u| u.path())
                    .map(|p| PathBuf::from(p.to_string()))
            }
            r if r == NSAlertSecondButtonReturn => None,
            _ => return,
        };

        // Creating the blank sparse disk is instant; no background thread needed.
        let result = (|| -> anyhow::Result<()> {
            let dest = vmlib::bundle::library_dir();
            vmlib::bundle::ensure_volume_mounted(&dest)?;
            std::fs::create_dir_all(&dest)?;
            vmlib::import::create(
                &vmlib::import::CreateOpts {
                    name,
                    disk: None,
                    import_mode: vmlib::import::ImportMode::CloneIntoBundle,
                    blank_size: Some(size),
                    cdrom,
                    cpus: 4,
                    memory: vmlib::schema::Memory::default(),
                    ssh_port: 0,
                    window: true,
                },
                &dest,
            )?;
            Ok(())
        })();
        if let Err(e) = result {
            self.alert("Could not create the VM", &format!("{e:#}"));
        }
        self.refresh(true);
    }

    /// Import: pick a disk image, name the VM, clone it into a new bundle in the
    /// library. The clone runs off the main thread (instant on-volume via APFS
    /// clonefile, but a cross-volume copy of a big image takes a while).
    fn run_import_flow(&self) {
        let mtm = self.mtm();
        let panel = NSOpenPanel::openPanel(mtm);
        panel.setCanChooseFiles(true);
        panel.setCanChooseDirectories(false);
        panel.setAllowsMultipleSelection(false);
        if panel.runModal() != NSModalResponseOK {
            return;
        }
        let Some(disk) = panel
            .URL()
            .and_then(|u| u.path())
            .map(|p| PathBuf::from(p.to_string()))
        else {
            return;
        };
        let default_name = disk
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("New VM")
            .to_string();
        let Some(name) = self.prompt_text(
            "Import Disk Image",
            "Name for the new virtual machine:",
            &default_name,
        ) else {
            return;
        };
        let name = name.trim().to_string();
        if name.is_empty() {
            self.alert("Import failed", "The VM needs a non-empty name.");
            return;
        }

        let errors = self.ivars().errors.clone();
        std::thread::spawn(move || {
            let run = || -> anyhow::Result<()> {
                let dest = vmlib::bundle::library_dir();
                vmlib::bundle::ensure_volume_mounted(&dest)?;
                std::fs::create_dir_all(&dest)?;
                vmlib::import::create(
                    &vmlib::import::CreateOpts {
                        name: name.clone(),
                        disk: Some(disk.clone()),
                        import_mode: vmlib::import::ImportMode::CloneIntoBundle,
                        blank_size: None,
                        cdrom: None,
                        cpus: 4,
                        memory: vmlib::schema::Memory::default(),
                        ssh_port: 0,
                        window: true,
                    },
                    &dest,
                )?;
                Ok(())
            };
            if let Err(e) = run() {
                errors
                    .lock()
                    .unwrap()
                    .push(format!("Importing {}: {e:#}", disk.display()));
            }
        });
    }

    /// A modal alert with a single text field; `Some(text)` on OK.
    fn prompt_text(&self, title: &str, message: &str, initial: &str) -> Option<String> {
        let mtm = self.mtm();
        let alert = NSAlert::new(mtm);
        alert.setMessageText(&NSString::from_str(title));
        alert.setInformativeText(&NSString::from_str(message));
        alert.addButtonWithTitle(&NSString::from_str("OK"));
        alert.addButtonWithTitle(&NSString::from_str("Cancel"));
        let field = NSTextField::textFieldWithString(&NSString::from_str(initial), mtm);
        field.setFrame(rect(0.0, 0.0, 240.0, 24.0));
        alert.setAccessoryView(Some(&field));
        (alert.runModal() == NSAlertFirstButtonReturn).then(|| field.stringValue().to_string())
    }
}

fn rect(x: f64, y: f64, w: f64, h: f64) -> NSRect {
    NSRect::new(NSPoint::new(x, y), NSSize::new(w, h))
}

/// Empty a stack view.
fn clear(stack: &NSStackView) {
    for v in stack.arrangedSubviews().iter() {
        stack.removeArrangedSubview(&v);
        v.removeFromSuperview();
    }
}

/// `path` as the Finder's Go menu would write it: "~/Virtual Machines" under the home folder.
fn tilde(path: &Path) -> String {
    let home = std::env::var("HOME").unwrap_or_default();
    match path.strip_prefix(&home) {
        Ok(rest) if !home.is_empty() => format!("~/{}", rest.display()),
        _ => path.display().to_string(),
    }
}

/// Now, in Unix seconds.
fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// Put `text` on the clipboard. A button that was clicked for it says so in place: it reads
/// "Copied ✓" for a moment, then `title` again.
fn copy(text: &str, sender: &AnyObject, title: &str) {
    let pb = NSPasteboard::generalPasteboard();
    pb.clearContents();
    // SAFETY: an AppKit constant.
    pb.setString_forType(&NSString::from_str(text), unsafe { NSPasteboardTypeString });
    let Some(button) = sender.downcast_ref::<NSButton>() else {
        return;
    };
    button.setTitle(&NSString::from_str("Copied ✓"));
    let button = button.retain();
    let title = title.to_string();
    let block = RcBlock::new(move |_t: NonNull<NSTimer>| {
        button.setTitle(&NSString::from_str(&title));
    });
    // SAFETY: the block runs on this, the main, thread's run loop.
    unsafe {
        let timer = NSTimer::timerWithTimeInterval_repeats_block(1.2, false, &block);
        NSRunLoop::currentRunLoop().addTimer_forMode(&timer, NSRunLoopCommonModes);
    }
}

/// The sidebar dot's colour for a VM's phase.
fn phase_colour(phase: Phase) -> Retained<NSColor> {
    match phase {
        Phase::Broken => NSColor::systemRedColor(),
        Phase::Running | Phase::Stopping | Phase::Busy => NSColor::systemGreenColor(),
        Phase::Paused => NSColor::systemYellowColor(),
        Phase::Parked | Phase::Suspended => NSColor::systemOrangeColor(),
        Phase::Stopped => NSColor::tertiaryLabelColor(),
    }
}

/// A center a test opened on its own library (`LIMINA_VM_LIBRARY`): it keeps out of the menu
/// bar unless `LIMINA_MENU_BAR_ICON=1`, so a test run does not put a second icon beside the
/// user's, and leaves the user's own choices alone.
fn is_test_center() -> bool {
    std::env::var_os("LIMINA_VM_LIBRARY").is_some()
}

/// Move a path to the macOS Trash (recoverable — the UI never hard-deletes).
fn trash(path: &Path) -> anyhow::Result<()> {
    let s = path
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("path is not valid UTF-8: {path:?}"))?;
    let url = NSURL::fileURLWithPath(&NSString::from_str(s));
    NSFileManager::defaultManager()
        .trashItemAtURL_resultingItemURL_error(&url, None)
        .map_err(|e| anyhow::anyhow!("moving {} to the Trash: {}", path.display(), e))
}

/// `p`, or `p` with `-1`/`-2`/… appended before the extension until it's free.
fn unique_path(p: &Path) -> PathBuf {
    if !p.exists() {
        return p.to_path_buf();
    }
    let stem = p.file_stem().map(|s| s.to_string_lossy().into_owned());
    let ext = p.extension().map(|e| e.to_string_lossy().into_owned());
    let dir = p.parent().unwrap_or(Path::new("."));
    for n in 1..1000 {
        let name = match (&stem, &ext) {
            (Some(s), Some(e)) => format!("{s}-{n}.{e}"),
            (Some(s), None) => format!("{s}-{n}"),
            _ => format!("disk-{n}"),
        };
        let candidate = dir.join(name);
        if !candidate.exists() {
            return candidate;
        }
    }
    p.to_path_buf()
}

/// A `Label:` + editable field pair placed at `y` inside an alert's accessory view.
fn labeled_field(
    mtm: MainThreadMarker,
    parent: &NSView,
    y: f64,
    label: &str,
    value: &str,
) -> Retained<NSTextField> {
    let l = NSTextField::labelWithString(&NSString::from_str(label), mtm);
    l.setFrame(rect(0.0, y + 3.0, 84.0, 18.0));
    parent.addSubview(&l);
    let f = NSTextField::textFieldWithString(&NSString::from_str(value), mtm);
    f.setFrame(rect(90.0, y, 200.0, 24.0));
    parent.addSubview(&f);
    f
}
