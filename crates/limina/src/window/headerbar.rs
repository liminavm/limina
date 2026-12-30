// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! The VM window's header bar: a unified toolbar under the title, with the VM's name, a
//! subtitle saying what it is doing, one status pill and a Suspend/Resume button.
//!
//! The pill is the only status in the bar. It says whether the pointer is captured and how to
//! change that, or that the VM is suspended; clicking it opens a menu with the window's input and
//! display options. A menu rather than a popover on purpose: the window's event monitor forwards
//! every event over the guest's picture to the guest, and a popover is just another window over
//! that picture. A menu runs its own tracking loop, which the monitor never sees.
//!
//! Fullscreen is the green button's, so the bar has no button for it. In fullscreen the bar hides
//! with the menu bar (`AutoHideToolbar`, from the window delegate): a visible bar would shrink the
//! content view, which the fullscreen code would read as the camera housing's inset.

use std::cell::Cell;

use objc2::rc::Retained;
use objc2::runtime::{NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSBox, NSBoxType, NSButton, NSColor, NSFont, NSImage, NSImageScaling, NSMenu, NSMenuItem,
    NSTitlePosition, NSToolbar, NSToolbarDelegate, NSToolbarDisplayMode,
    NSToolbarFlexibleSpaceItemIdentifier, NSToolbarItem, NSView, NSWindow, NSWindowToolbarStyle,
};
use objc2_foundation::{NSArray, NSCopying, NSPoint, NSRect, NSSize, NSString};

use super::{MENU_CTX, ParkPhase, VmMenuActions, populate_displays_menu, populate_input_menu};

const PILL_ID: &str = "LiminaStatusPill";
const SUSPEND_ID: &str = "LiminaSuspend";
const PILL_H: f64 = 26.0;
const PILL_PAD: f64 = 10.0;

/// What the bar shows; the pill and the subtitle are both read off it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Status {
    /// Running, the pointer free to leave the window.
    Free,
    /// Running, the pointer captured by the guest (a hard grab or fullscreen's).
    Captured,
    /// The guest is stopped until the Mac has room for its disk.
    DiskFull,
    /// A suspend is being saved.
    Suspending,
    /// Parked: the window shows the last frame and waits for a click.
    Suspended,
    /// A resume was asked for and the restored guest has not presented yet.
    Resuming,
}

/// The status for this tick. Lifecycle wins over input: a parked VM has no grab to speak of.
pub(crate) fn status_of(
    phase: ParkPhase,
    disk_full: bool,
    suspending: bool,
    captured: bool,
) -> Status {
    match phase {
        ParkPhase::Parked => Status::Suspended,
        ParkPhase::Resuming => Status::Resuming,
        ParkPhase::Live if disk_full => Status::DiskFull,
        ParkPhase::Live if suspending => Status::Suspending,
        ParkPhase::Live if captured => Status::Captured,
        ParkPhase::Live => Status::Free,
    }
}

impl Status {
    /// The pill's SF Symbol, its words, and the hint after them.
    fn pill(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Status::Free => ("cursorarrow", "Pointer free", "⌃⌘G captures"),
            Status::Captured => ("lock.fill", "Pointer captured", "⌃⌥ releases"),
            Status::DiskFull => ("externaldrive.badge.exclamationmark", "Paused", "disk full"),
            Status::Suspending => ("pause.circle", "Suspending…", ""),
            Status::Suspended => ("pause.circle", "Suspended", "click to resume"),
            Status::Resuming => ("play.circle", "Resuming…", ""),
        }
    }

    fn tooltip(self) -> &'static str {
        match self {
            Status::Free | Status::Captured => {
                "⌃⌘G captures the pointer for the VM and ⌃⌥ releases it; full screen captures it \
                 too. Click for input and display options."
            }
            Status::DiskFull => {
                "The Mac has no room for what the VM writes to its disk. Free some space, and it \
                 runs on."
            }
            Status::Suspending => "Saving the VM's state.",
            Status::Suspended => "Click anywhere in the window, or Resume, to bring the VM back.",
            Status::Resuming => "Restoring the VM's state.",
        }
    }

    fn word(self) -> &'static str {
        match self {
            Status::Free | Status::Captured => "Running",
            Status::DiskFull => "Paused, disk full",
            Status::Suspending => "Suspending",
            Status::Suspended => "Suspended",
            Status::Resuming => "Resuming",
        }
    }
}

/// `12 GB`, `1.5 GB`: one decimal, dropped when it is zero.
fn gb(gib: f64) -> String {
    let s = format!("{gib:.1}");
    format!("{} GB", s.strip_suffix(".0").unwrap_or(&s))
}

/// The line under the VM's name: what it is doing and how much memory it has.
pub(crate) fn subtitle(status: Status, used_kib: Option<u64>, max_mib: u64) -> String {
    let max = gb(max_mib as f64 / 1024.0);
    match (status, used_kib) {
        (Status::Free | Status::Captured, Some(used)) => format!(
            "{} · {} of {max} in use",
            status.word(),
            gb(used as f64 / (1024.0 * 1024.0))
        ),
        _ if max_mib == 0 => status.word().to_string(),
        _ => format!("{} · {max}", status.word()),
    }
}

pub(crate) struct Ivars {
    actions: Retained<VmMenuActions>,
    pill: Retained<NSBox>,
    pill_button: Retained<NSButton>,
    /// The pill's width, which the toolbar would otherwise stretch to fill its space.
    pill_width: Retained<objc2_app_kit::NSLayoutConstraint>,
    suspend: Retained<NSButton>,
    shown: Cell<Option<Status>>,
    subtitle: std::cell::RefCell<String>,
    /// The pill's menu while it is open, so a change it no longer describes can close it.
    open_menu: std::cell::RefCell<Option<Retained<NSMenu>>>,
    /// Whether the window was fullscreen at the last update.
    fullscreen: Cell<bool>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements and the class has no Drop.
    #[unsafe(super = NSObject)]
    #[thread_kind = MainThreadOnly]
    #[name = "LiminaHeaderBar"]
    #[ivars = Ivars]
    pub(crate) struct HeaderBar;

    unsafe impl NSObjectProtocol for HeaderBar {}

    unsafe impl NSToolbarDelegate for HeaderBar {
        #[unsafe(method_id(toolbar:itemForItemIdentifier:willBeInsertedIntoToolbar:))]
        fn item_for_identifier(
            &self,
            _toolbar: &NSToolbar,
            identifier: &NSString,
            _flag: bool,
        ) -> Option<Retained<NSToolbarItem>> {
            let mtm = self.mtm();
            let id = identifier.to_string();
            let view: Option<(&str, &NSView)> = if id == PILL_ID {
                Some(("Status", &self.ivars().pill))
            } else if id == SUSPEND_ID {
                Some(("Suspend", &self.ivars().suspend))
            } else {
                None
            };
            view.map(|(label, view)| {
                let item =
                    NSToolbarItem::initWithItemIdentifier(NSToolbarItem::alloc(mtm), identifier);
                item.setLabel(&NSString::from_str(label));
                item.setView(Some(view));
                item
            })
        }

        #[unsafe(method_id(toolbarDefaultItemIdentifiers:))]
        fn default_identifiers(&self, _toolbar: &NSToolbar) -> Retained<NSArray<NSString>> {
            self.identifiers()
        }

        #[unsafe(method_id(toolbarAllowedItemIdentifiers:))]
        fn allowed_identifiers(&self, _toolbar: &NSToolbar) -> Retained<NSArray<NSString>> {
            self.identifiers()
        }
    }

    impl HeaderBar {
        #[unsafe(method(pillClicked:))]
        fn pill_clicked(&self, _sender: &NSButton) {
            if self.ivars().shown.get() == Some(Status::Suspended) {
                super::request_suspend_or_resume("status pill");
                return;
            }
            let menu = self.options_menu();
            let pill = &self.ivars().pill;
            log::debug!("header bar: the pill's menu, {} items", menu.numberOfItems());
            // Kept while it tracks: the render timer keeps ticking under an open menu, and
            // `update` closes it when the window goes fullscreen or the VM changes state.
            self.ivars().open_menu.replace(Some(menu.clone()));
            // Just under the pill: the box is not flipped, so below it is negative y.
            menu.popUpMenuPositioningItem_atLocation_inView(
                None,
                NSPoint::new(0.0, -6.0),
                Some(pill),
            );
            self.ivars().open_menu.replace(None);
            log::debug!("header bar: the pill's menu closed");
        }

        #[unsafe(method(suspendClicked:))]
        fn suspend_clicked(&self, _sender: &NSButton) {
            super::request_suspend_or_resume("toolbar");
        }
    }
);

impl HeaderBar {
    /// Give `window` its header bar. Call before the window is placed, so centering and the
    /// restored frame already account for the taller title area.
    pub(crate) fn install(
        mtm: MainThreadMarker,
        window: &NSWindow,
        actions: Retained<VmMenuActions>,
    ) -> Retained<Self> {
        let pill_button = NSButton::new(mtm);
        pill_button.setBordered(false);
        pill_button.setFont(Some(&NSFont::systemFontOfSize(12.0)));
        pill_button.setImageScaling(NSImageScaling::ScaleProportionallyDown);
        pill_button.setImagePosition(objc2_app_kit::NSCellImagePosition::ImageLeading);

        let pill = NSBox::new(mtm);
        pill.setBoxType(NSBoxType::Custom);
        pill.setTitlePosition(NSTitlePosition::NoTitle);
        pill.setBorderWidth(0.0);
        pill.setCornerRadius(PILL_H / 2.0);
        pill.setContentViewMargins(NSSize::new(PILL_PAD, 0.0));
        pill.setContentView(Some(&pill_button));
        pill.setTranslatesAutoresizingMaskIntoConstraints(false);
        pill.heightAnchor()
            .constraintEqualToConstant(PILL_H)
            .setActive(true);
        let pill_width = pill.widthAnchor().constraintEqualToConstant(PILL_H);
        pill_width.setActive(true);

        let suspend = NSButton::new(mtm);
        suspend.setBordered(true);
        suspend.setBezelStyle(objc2_app_kit::NSBezelStyle::Toolbar);

        let this = Self::alloc(mtm).set_ivars(Ivars {
            actions,
            pill,
            pill_button,
            pill_width,
            suspend,
            shown: Cell::new(None),
            subtitle: std::cell::RefCell::new(String::new()),
            open_menu: std::cell::RefCell::new(None),
            fullscreen: Cell::new(false),
        });
        let this: Retained<Self> = unsafe { msg_send![super(this), init] };
        let iv = this.ivars();
        // SAFETY: standard target/action wiring; the header bar lives as long as the window.
        unsafe {
            iv.pill_button.setTarget(Some(&this));
            iv.pill_button.setAction(Some(sel!(pillClicked:)));
            iv.suspend.setTarget(Some(&this));
            iv.suspend.setAction(Some(sel!(suspendClicked:)));
        }
        this.show(Status::Free);

        let toolbar = NSToolbar::initWithIdentifier(
            NSToolbar::alloc(mtm),
            &NSString::from_str("LiminaVmToolbar"),
        );
        toolbar.setDelegate(Some(ProtocolObject::from_ref(&*this)));
        toolbar.setDisplayMode(NSToolbarDisplayMode::IconOnly);
        toolbar.setAllowsUserCustomization(false);
        window.setToolbarStyle(NSWindowToolbarStyle::Unified);
        window.setToolbar(Some(&toolbar));
        this
    }

    fn identifiers(&self) -> Retained<NSArray<NSString>> {
        let mut ids = vec![
            // SAFETY: an AppKit constant, valid for the life of the process.
            unsafe { NSToolbarFlexibleSpaceItemIdentifier }.copy(),
            NSString::from_str(PILL_ID),
        ];
        if MENU_CTX.with(|c| c.borrow().suspend_armed) {
            ids.push(NSString::from_str(SUSPEND_ID));
        }
        NSArray::from_retained_slice(&ids)
    }

    /// Bring the bar up to date; touches AppKit only when something it shows has changed.
    pub(crate) fn update(&self, window: &NSWindow, status: Status, subtitle: String) {
        let iv = self.ivars();
        let fullscreen = window
            .styleMask()
            .contains(objc2_app_kit::NSWindowStyleMask::FullScreen);
        let moved = iv.fullscreen.replace(fullscreen) != fullscreen;
        let changed = iv.shown.get() != Some(status);
        // The pill's menu describes the window as it was opened: going fullscreen hides the bar
        // it hangs from, and a new state (captured, suspending) makes its options moot.
        if (moved || changed)
            && let Some(menu) = iv.open_menu.borrow().as_ref()
        {
            menu.cancelTracking();
        }
        if changed {
            self.show(status);
        }
        let mut shown = iv.subtitle.borrow_mut();
        if *shown != subtitle {
            window.setSubtitle(&NSString::from_str(&subtitle));
            *shown = subtitle;
        }
    }

    fn show(&self, status: Status) {
        let iv = self.ivars();
        iv.shown.set(Some(status));
        let (symbol, words, hint) = status.pill();
        let title = if hint.is_empty() {
            words.to_string()
        } else {
            format!("{words}  ·  {hint}")
        };
        let captured = status == Status::Captured;
        let button = &iv.pill_button;
        button.setTitle(&NSString::from_str(&title));
        let image = NSImage::imageWithSystemSymbolName_accessibilityDescription(
            &NSString::from_str(symbol),
            None,
        );
        button.setImage(image.as_deref());
        let tint = if captured {
            NSColor::whiteColor()
        } else {
            NSColor::labelColor()
        };
        button.setContentTintColor(Some(&tint));
        // The title's colour follows the tint only for template images; set it outright.
        let attributed = attributed_title(&title, &tint);
        button.setAttributedTitle(&attributed);
        button.setToolTip(Some(&NSString::from_str(status.tooltip())));
        iv.pill.setFillColor(&*if captured {
            NSColor::controlAccentColor()
        } else {
            NSColor::quaternaryLabelColor()
        });
        let size = button.fittingSize();
        iv.pill_width
            .setConstant((size.width + 2.0 * PILL_PAD).ceil());
        button.setFrame(NSRect::new(
            NSPoint::new(0.0, 0.0),
            NSSize::new(size.width, PILL_H),
        ));

        let parked = status == Status::Suspended;
        let (symbol, tip) = if parked {
            ("play.fill", "Resume")
        } else {
            ("pause.fill", "Suspend")
        };
        let suspend = &iv.suspend;
        suspend.setImage(
            NSImage::imageWithSystemSymbolName_accessibilityDescription(
                &NSString::from_str(symbol),
                Some(&NSString::from_str(tip)),
            )
            .as_deref(),
        );
        suspend.setToolTip(Some(&NSString::from_str(tip)));
        suspend.setEnabled(matches!(
            status,
            Status::Free | Status::Captured | Status::Suspended
        ));
    }

    /// The pill's menu: how capture works, then the Input and Displays options (the same items,
    /// targets and checkmarks as the menu bar's), then the VM's own verbs.
    fn options_menu(&self) -> Retained<NSMenu> {
        let mtm = self.mtm();
        let actions = &*self.ivars().actions;
        let menu = NSMenu::new(mtm);
        menu.setAutoenablesItems(true);
        let note = |text: &str| {
            let item = NSMenuItem::new(mtm);
            item.setTitle(&NSString::from_str(text));
            item.setEnabled(false);
            item
        };
        menu.addItem(&note("⌃⌘G captures the pointer · ⌃⌥ releases it"));
        let section = |title: &str, fill: &dyn Fn(&NSMenu)| {
            menu.addItem(&NSMenuItem::separatorItem(mtm));
            menu.addItem(&NSMenuItem::sectionHeaderWithTitle(
                &NSString::from_str(title),
                mtm,
            ));
            let source = NSMenu::new(mtm);
            fill(&source);
            // Move the items over: they keep their targets, tags and states.
            for item in source.itemArray().iter() {
                source.removeItem(&item);
                menu.addItem(&item);
            }
        };
        section("Input", &|m| populate_input_menu(m, mtm, actions));
        section("Displays", &|m| populate_displays_menu(m, mtm, actions));
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        let verb = |title: &str, action: objc2::runtime::Sel| {
            let item = unsafe {
                NSMenuItem::initWithTitle_action_keyEquivalent(
                    NSMenuItem::alloc(mtm),
                    &NSString::from_str(title),
                    Some(action),
                    &NSString::from_str(""),
                )
            };
            unsafe { item.setTarget(Some(actions)) };
            menu.addItem(&item);
        };
        if MENU_CTX.with(|c| c.borrow().ssh.is_some()) {
            verb("Copy SSH Command", sel!(copySshVm:));
        }
        verb("Settings…", sel!(showControlCenter:));
        menu
    }
}

fn attributed_title(
    title: &str,
    color: &NSColor,
) -> Retained<objc2_foundation::NSAttributedString> {
    use objc2_foundation::{NSAttributedString, NSDictionary};
    let key = unsafe { objc2_app_kit::NSForegroundColorAttributeName };
    let font_key = unsafe { objc2_app_kit::NSFontAttributeName };
    let font = NSFont::systemFontOfSize(12.0);
    let attrs = NSDictionary::<NSString, objc2::runtime::AnyObject>::from_slices(
        &[key, font_key],
        &[color.as_ref(), font.as_ref()],
    );
    unsafe { NSAttributedString::new_with_attributes(&NSString::from_str(title), &attrs) }
}

/// Lifecycle wins over input, and every state names its own pill.
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lifecycle_wins_over_capture() {
        assert_eq!(
            status_of(ParkPhase::Parked, false, false, true),
            Status::Suspended
        );
        assert_eq!(
            status_of(ParkPhase::Resuming, false, false, true),
            Status::Resuming
        );
        assert_eq!(
            status_of(ParkPhase::Live, false, true, true),
            Status::Suspending
        );
        assert_eq!(
            status_of(ParkPhase::Live, false, false, true),
            Status::Captured
        );
        assert_eq!(
            status_of(ParkPhase::Live, false, false, false),
            Status::Free
        );
        assert_eq!(
            status_of(ParkPhase::Live, true, false, true),
            Status::DiskFull
        );
    }

    #[test]
    fn the_pill_names_the_shortcut_that_changes_the_state() {
        assert!(Status::Free.pill().2.contains("⌃⌘G"));
        assert!(Status::Captured.pill().2.contains("⌃⌥"));
    }

    #[test]
    fn the_subtitle_says_what_the_vm_is_doing_and_its_memory() {
        let gib = 1024 * 1024;
        assert_eq!(
            subtitle(Status::Free, Some(5 * gib + gib / 10), 12 * 1024),
            "Running · 5.1 GB of 12 GB in use"
        );
        assert_eq!(
            subtitle(Status::Captured, None, 12 * 1024),
            "Running · 12 GB"
        );
        assert_eq!(
            subtitle(Status::Suspended, Some(gib), 1536),
            "Suspended · 1.5 GB"
        );
        assert_eq!(subtitle(Status::Resuming, None, 0), "Resuming");
    }
}
