// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! The Limina app's main menu, as the round-3 boards drew it, less what is not built yet
//! (snapshots, diagnostics, duplicate, export, help): those come with the features. Items the
//! controller answers act on the selected machine (tag -1) and are enabled by its
//! `validateMenuItem:`; the rest are AppKit's own and go down the responder chain.

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Sel};
use objc2::{MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{NSApplication, NSEventModifierFlags, NSMenu, NSMenuItem};
use objc2_foundation::NSString;

/// Who answers an item.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum To {
    /// The center's controller.
    Center,
    /// AppKit, down the responder chain (no target).
    Chain,
}

/// One menu item: title, action, key equivalent (with ⌘; an upper-case letter adds ⇧), extra
/// modifiers, and who answers it. An empty title is a separator.
pub struct Item {
    pub title: &'static str,
    pub action: &'static str,
    pub key: &'static str,
    pub extra: NSEventModifierFlags,
    pub to: To,
}

const NONE: NSEventModifierFlags = NSEventModifierFlags(0);

const fn c(title: &'static str, action: &'static str, key: &'static str) -> Item {
    Item {
        title,
        action,
        key,
        extra: NONE,
        to: To::Center,
    }
}

const fn a(title: &'static str, action: &'static str, key: &'static str) -> Item {
    Item {
        title,
        action,
        key,
        extra: NONE,
        to: To::Chain,
    }
}

const SEP: Item = a("", "", "");

pub const FILE: &[Item] = &[
    c("New Machine…", "newVmClicked:", "n"),
    c("Import Disk Image…", "importClicked:", ""),
    SEP,
    c("Open Machine", "openClicked:", "o"),
    c("Show in Finder", "showInFinderClicked:", "R"),
    SEP,
    c("Move to Trash…", "deleteClicked:", "\u{8}"),
    SEP,
    a("Close", "performClose:", "w"),
];

pub const EDIT: &[Item] = &[
    a("Undo", "undo:", "z"),
    a("Redo", "redo:", "Z"),
    SEP,
    a("Cut", "cut:", "x"),
    a("Copy", "copy:", "c"),
    a("Paste", "paste:", "v"),
    // ⌥⌘C: plain ⌘C is Copy's.
    Item {
        extra: NSEventModifierFlags::Option,
        ..c("Copy SSH Command", "copySshClicked:", "c")
    },
    SEP,
    c("Find Machine", "findClicked:", "f"),
    a("Select All", "selectAll:", "a"),
];

pub const VIEW: &[Item] = &[
    c("Machines", "machinesClicked:", "1"),
    SEP,
    c("As Cards", "showCardsClicked:", ""),
    c("As List", "showListClicked:", ""),
    SEP,
    Item {
        extra: NSEventModifierFlags::Control,
        ..a("Show Sidebar", "toggleSidebar:", "s")
    },
    c("Show Icon in Menu Bar", "toggleMenuBarIconClicked:", ""),
];

pub const MACHINE: &[Item] = &[
    c("Start", "startClicked:", "r"),
    c("Suspend", "suspendClicked:", ""),
    c("Shut Down", "stopClicked:", ""),
    c("Force Stop", "forceStopClicked:", ""),
    c("Reset…", "resetClicked:", ""),
    c("Discard Suspended Session…", "discardSuspendClicked:", ""),
    SEP,
    c("Move SSH…", "sshPortClicked:", ""),
    SEP,
    c("Show Details", "showDetailsClicked:", ""),
    c("Settings…", "settingsClicked:", "i"),
    SEP,
    c("Show Window", "showWindowClicked:", "\r"),
];

pub const WINDOW: &[Item] = &[
    a("Minimize", "performMiniaturize:", "m"),
    a("Zoom", "performZoom:", ""),
    SEP,
    a("Bring All to Front", "arrangeInFront:", ""),
];

/// A menu item answering `action`, aimed at `target` for [`To::Center`].
pub fn item(mtm: MainThreadMarker, spec: &Item, target: &AnyObject) -> Retained<NSMenuItem> {
    if spec.title.is_empty() {
        return NSMenuItem::separatorItem(mtm);
    }
    let action = Sel::register(&std::ffi::CString::new(spec.action).unwrap());
    // SAFETY: standard target/action wiring; the controller outlives every menu.
    let item = unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(
            NSMenuItem::alloc(mtm),
            &NSString::from_str(spec.title),
            Some(action),
            &NSString::from_str(spec.key),
        )
    };
    if spec.extra != NONE {
        item.setKeyEquivalentModifierMask(NSEventModifierFlags::Command | spec.extra);
    }
    if spec.to == To::Center {
        unsafe { item.setTarget(Some(target)) };
        item.setTag(-1);
    }
    item
}

/// A titled menu of `items`, as the menu bar holds it.
pub fn menu(
    mtm: MainThreadMarker,
    title: &str,
    items: &[Item],
    target: &AnyObject,
) -> (Retained<NSMenuItem>, Retained<NSMenu>) {
    let menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str(title));
    for spec in items {
        menu.addItem(&item(mtm, spec, target));
    }
    let holder = NSMenuItem::new(mtm);
    holder.setSubmenu(Some(&menu));
    (holder, menu)
}

/// Escape on a machine's details goes back to the Machines view: a hidden View item, so the key
/// works wherever the focus is (the Find field too) without a menu line that only says "Esc".
fn back_item(mtm: MainThreadMarker, target: &AnyObject) -> Retained<NSMenuItem> {
    let back = item(
        mtm,
        &c("Back to Machines", "backClicked:", "\u{1b}"),
        target,
    );
    back.setKeyEquivalentModifierMask(NSEventModifierFlags::empty());
    back.setHidden(true);
    back.setAllowsKeyEquivalentWhenHidden(true);
    back
}

/// The whole menu bar: Limina, File, Edit, View, Machine, Window.
pub fn install(mtm: MainThreadMarker, app: &NSApplication, target: &AnyObject) {
    let bar = NSMenu::new(mtm);

    let app_menu = NSMenu::new(mtm);
    // The same About dialog the VM window's menu opens — version, build date, dependency
    // revisions: "what am I running?" has to be answerable before any VM is started.
    app_menu.addItem(&crate::about::menu_item(mtm));
    app_menu.addItem(&NSMenuItem::separatorItem(mtm));
    for spec in [
        a("Hide Limina", "hide:", "h"),
        Item {
            extra: NSEventModifierFlags::Option,
            ..a("Hide Others", "hideOtherApplications:", "h")
        },
        a("Show All", "unhideAllApplications:", ""),
        SEP,
        // Quitting the window's app leaves running machines running: they are not its children.
        a("Quit Limina", "terminate:", "q"),
    ] {
        app_menu.addItem(&item(mtm, &spec, target));
    }
    let app_item = NSMenuItem::new(mtm);
    app_item.setSubmenu(Some(&app_menu));
    bar.addItem(&app_item);

    for (title, items) in [
        ("File", FILE),
        ("Edit", EDIT),
        ("View", VIEW),
        ("Machine", MACHINE),
    ] {
        let (holder, menu) = menu(mtm, title, items, target);
        if title == "View" {
            menu.addItem(&back_item(mtm, target));
        }
        bar.addItem(&holder);
    }
    let (window_item, window_menu) = menu(mtm, "Window", WINDOW, target);
    bar.addItem(&window_item);
    app.setMainMenu(Some(&bar));
    // AppKit lists the open windows under these items, and the View menu gains Enter Full Screen.
    app.setWindowsMenu(Some(&window_menu));
}
