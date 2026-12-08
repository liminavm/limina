// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! The control-center's one ObjC class: app delegate + row-button action target.
//!
//! The visible list is a vertical `NSStackView` of row views rebuilt from a
//! [`model::snapshot`] only when it changes. Each row is: status dot + a multi-line
//! info block (name / config+status / disks / ssh) + an action row of SF-symbol
//! icon buttons. Buttons carry the row index in their `tag`.
//!
//! Lifecycle affordances: Stop asks for the graceful ladder and the button then
//! MORPHS into a force-stop (bolt) icon — the discoverable UI for the "second
//! signal skips the grace" escalation. Deletion moves the bundle to the macOS
//! Trash (never a hard rm from the UI), optionally relocating in-bundle disk
//! images out first ("Keep Disks").
//!
//! Long-running operations (reset, import copies) run on background threads; they
//! report errors into a shared queue the next refresh drains into an alert, and
//! mark their bundle "busy" so the row shows a placeholder meanwhile.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::ptr::NonNull;
use std::sync::{Arc, Mutex};

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::Sel;
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, Message, define_class, msg_send, sel};
use objc2_app_kit::{
    NSAlert, NSAlertFirstButtonReturn, NSAlertSecondButtonReturn, NSApplication,
    NSApplicationDelegate, NSApplicationTerminateReply, NSBox, NSBoxType, NSButton, NSColor,
    NSFont, NSImage, NSLayoutAttribute, NSLayoutConstraint, NSLayoutConstraintOrientation,
    NSModalResponseOK, NSOpenPanel, NSPasteboard, NSPasteboardTypeString, NSScrollView,
    NSStackView, NSStackViewGravity, NSTextField, NSUserInterfaceLayoutOrientation, NSView,
    NSWindow,
};
use objc2_foundation::{
    NSArray, NSEdgeInsets, NSFileManager, NSNotification, NSObject, NSObjectProtocol, NSPoint,
    NSRect, NSRunLoop, NSRunLoopCommonModes, NSSize, NSString, NSTimer, NSURL,
};

use super::settings_window::SettingsWindow;
use super::{model, model::VmRow, spawn};
use crate::vmlib;

/// Window-content margin, shared by the chrome layout and the fit-to-content math.
const MARGIN: f64 = 16.0;

/// How often the center re-reads the library while nothing asks it to.
pub const SNAPSHOT_EVERY: std::time::Duration = std::time::Duration::from_secs(1);

/// The list stack's right edge inset (keeps rows clear of the overlay scroller).
const LIST_RIGHT_INSET: f64 = 6.0;

pub struct CenterIvars {
    /// The last-applied snapshot (row order = view order = button tags).
    rows: RefCell<Vec<VmRow>>,
    /// The row list (rebuilt in place). Set once by `build_ui`.
    list: RefCell<Option<Retained<NSStackView>>>,
    /// "No virtual machines yet" placeholder, hidden while rows exist.
    empty_label: RefCell<Option<Retained<NSTextField>>>,
    /// Bundles with an in-flight background operation (reset/import): their rows
    /// show a placeholder instead of buttons. Arc: background threads clear it.
    busy: Arc<Mutex<HashSet<PathBuf>>>,
    /// Bundles the user asked to stop (graceful ladder in flight): their Stop
    /// button morphs into the force-stop bolt. Main-thread only; pruned when the
    /// row is no longer running.
    stopping: RefCell<HashSet<PathBuf>>,
    /// Errors from background threads, drained into an alert on the next refresh.
    errors: Arc<Mutex<Vec<String>>>,
    /// Takes the library snapshots off the main thread (see [`model::Snapshotter`]).
    snapshotter: model::Snapshotter,
    /// When the last snapshot was asked for; the tick asks at most once per
    /// [`SNAPSHOT_EVERY`] unless a user action wants one now.
    last_request: std::cell::Cell<Option<std::time::Instant>>,
    /// A user action asked for a refresh: rebuild from the next snapshot even if it
    /// matches the rows on screen.
    force_next: std::cell::Cell<bool>,
    /// busy+stopping as of the last rebuild, so a state flip alone triggers one.
    last_busy: RefCell<HashSet<PathBuf>>,
    last_stopping: RefCell<HashSet<PathBuf>>,
    /// Non-list window chrome height (margins + header + gap), measured by
    /// `build_ui`; `fit_window_to_content` adds the list's fitting height to it.
    chrome_h: std::cell::Cell<f64>,
    /// The center window, for re-showing after close (the center is persistent:
    /// closing the window hides it, Dock-click/reopen or the show-center
    /// notification brings it back). Set once by `new`.
    window: RefCell<Option<Retained<NSWindow>>>,
    /// Open Settings windows, one per VM. The center keeps them (AppKit's links to them are
    /// weak), tells them when their VM starts or stops, and drops them once closed.
    settings: RefCell<HashMap<PathBuf, Retained<SettingsWindow>>>,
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
                if !vmlib::runtime::status(&bundle).is_running() {
                    let errors = self.ivars().errors.clone();
                    if let Err(e) = spawn::start_vm(&bundle, &errors) {
                        self.alert("Could not start the VM", &format!("{e:#}"));
                    }
                }
            }
            self.refresh(true);
        }
    }

    impl CenterController {
        #[unsafe(method(startClicked:))]
        fn start_clicked(&self, sender: &NSButton) {
            if let Some(row) = self.row_for(sender) {
                let errors = self.ivars().errors.clone();
                if let Err(e) = spawn::start_vm(&row.bundle, &errors) {
                    self.alert("Could not start the VM", &format!("{e:#}"));
                }
                self.refresh(true);
            }
        }

        #[unsafe(method(discardSuspendClicked:))]
        fn discard_suspend_clicked(&self, sender: &NSButton) {
            if let Some(row) = self.row_for(sender) {
                self.run_discard_suspend_flow(&row);
                self.refresh(true);
            }
        }

        #[unsafe(method(stopClicked:))]
        fn stop_clicked(&self, sender: &NSButton) {
            if let Some(row) = self.row_for(sender) {
                if let Err(e) = spawn::stop_vm(&row.bundle, false) {
                    self.alert("Could not stop the VM", &format!("{e:#}"));
                    return;
                }
                // Graceful ladder is in flight: morph this row's Stop into the
                // force-stop bolt (the discoverable second tap).
                self.ivars()
                    .stopping
                    .borrow_mut()
                    .insert(row.bundle.path.clone());
                self.refresh(true);
            }
        }

        #[unsafe(method(forceStopClicked:))]
        fn force_stop_clicked(&self, sender: &NSButton) {
            if let Some(row) = self.row_for(sender)
                && let Err(e) = spawn::stop_vm(&row.bundle, true) {
                    self.alert("Could not force-stop the VM", &format!("{e:#}"));
                }
        }

        #[unsafe(method(resetClicked:))]
        fn reset_clicked(&self, sender: &NSButton) {
            let Some(row) = self.row_for(sender) else { return };
            let ivars = self.ivars();
            ivars.busy.lock().unwrap().insert(row.bundle.path.clone());
            let busy = ivars.busy.clone();
            let errors = ivars.errors.clone();
            let bundle = row.bundle.clone();
            // Blocking (stop + wait for the flock + start) — never on the main thread.
            std::thread::spawn(move || {
                if let Err(e) = spawn::reset_vm(&bundle, &errors) {
                    errors
                        .lock()
                        .unwrap()
                        .push(format!("Resetting {}: {e:#}", bundle.dir_name()));
                }
                busy.lock().unwrap().remove(&bundle.path);
            });
            self.refresh(true);
        }

        #[unsafe(method(settingsClicked:))]
        fn settings_clicked(&self, sender: &NSButton) {
            if let Some(row) = self.row_for(sender) {
                self.open_settings(&row);
            }
        }

        #[unsafe(method(deleteClicked:))]
        fn delete_clicked(&self, sender: &NSButton) {
            if let Some(row) = self.row_for(sender) {
                self.run_delete_flow(&row);
                self.refresh(true);
            }
        }

        #[unsafe(method(copySshClicked:))]
        fn copy_ssh_clicked(&self, sender: &NSButton) {
            if let Some(row) = self.row_for(sender)
                && let Some(ssh) = &row.ssh {
                    let pb = NSPasteboard::generalPasteboard();
                    pb.clearContents();
                    pb.setString_forType(&NSString::from_str(ssh), unsafe {
                        NSPasteboardTypeString
                    });
                    // Feedback in place: flip the clicked command to "Copied ✓",
                    // then force a row rebuild to restore it.
                    sender.setTitle(&NSString::from_str("Copied ✓"));
                    let controller = self.retain();
                    let block = RcBlock::new(move |_t: NonNull<NSTimer>| {
                        controller.refresh(true);
                    });
                    let timer =
                        unsafe { NSTimer::timerWithTimeInterval_repeats_block(1.2, false, &block) };
                    unsafe {
                        NSRunLoop::currentRunLoop().addTimer_forMode(&timer, NSRunLoopCommonModes);
                    }
                }
        }

        // Move a running VM's SSH forward. The supervisor does it and pushes the new port
        // back over the row's live link, so the next refresh shows it.
        #[unsafe(method(sshPortClicked:))]
        fn ssh_port_clicked(&self, sender: &NSButton) {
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
            let (pid, name) = (row.pid as u32, row.name.clone());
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

        #[unsafe(method(newVmClicked:))]
        fn new_vm_clicked(&self, _sender: &NSButton) {
            self.run_new_vm_flow();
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
    pub fn new(mtm: MainThreadMarker, window: &NSWindow) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(CenterIvars {
            rows: RefCell::new(Vec::new()),
            list: RefCell::new(None),
            empty_label: RefCell::new(None),
            busy: Arc::new(Mutex::new(HashSet::new())),
            stopping: RefCell::new(HashSet::new()),
            errors: Arc::new(Mutex::new(Vec::new())),
            snapshotter: model::Snapshotter::default(),
            last_request: std::cell::Cell::new(None),
            force_next: std::cell::Cell::new(false),
            last_busy: RefCell::new(HashSet::new()),
            last_stopping: RefCell::new(HashSet::new()),
            chrome_h: std::cell::Cell::new(0.0),
            window: RefCell::new(None),
            settings: RefCell::new(HashMap::new()),
        });
        // SAFETY: NSObject's init signature.
        let this: Retained<Self> = unsafe { msg_send![super(this), init] };
        *this.ivars().window.borrow_mut() = Some(window.retain());
        this.build_ui(mtm, window);
        this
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

    /// Build the static chrome: header (title + New…), the scrolling row list, and
    /// the empty-state label — all positioned by Auto Layout. (No manual frames:
    /// `stackViewWithViews` opts out of autoresizing-mask translation, so masks
    /// would be silently ignored and the header would drift on window resize.)
    fn build_ui(&self, mtm: MainThreadMarker, window: &NSWindow) {
        let content = window.contentView().expect("window content view");

        let header = NSStackView::stackViewWithViews(&NSArray::new(), mtm);
        header.setOrientation(NSUserInterfaceLayoutOrientation::Horizontal);
        header.setAlignment(NSLayoutAttribute::CenterY);
        let title = NSTextField::labelWithString(&NSString::from_str("Virtual Machines"), mtm);
        title.setFont(Some(&NSFont::boldSystemFontOfSize(16.0)));
        header.addView_inGravity(&title, NSStackViewGravity::Leading);
        let new_vm = unsafe {
            NSButton::buttonWithTitle_target_action(
                &NSString::from_str("New…"),
                Some(self.as_ref()),
                Some(sel!(newVmClicked:)),
                mtm,
            )
        };
        header.addView_inGravity(&new_vm, NSStackViewGravity::Trailing);
        content.addSubview(&header);

        // The row list lives in a scroll view filling the rest of the window, so a
        // large library scrolls instead of clipping. The stack is the document view,
        // pinned to the clip view's top/leading/width by Auto Layout; its height is
        // intrinsic (>= the clip so short content stays top-anchored).
        let scroll = NSScrollView::new(mtm);
        scroll.setTranslatesAutoresizingMaskIntoConstraints(false);
        scroll.setHasVerticalScroller(true);
        scroll.setDrawsBackground(false);

        let list = NSStackView::stackViewWithViews(&NSArray::new(), mtm);
        list.setOrientation(NSUserInterfaceLayoutOrientation::Vertical);
        // Rows are left-anchored and stretched to the list width by explicit
        // constraints in rebuild_rows — alignment alone left short rows hugging
        // their content, so dots/buttons drifted between rows of different widths.
        list.setAlignment(NSLayoutAttribute::Leading);
        list.setSpacing(8.0);
        // Keep the rows clear of the overlay scroller on the right.
        list.setEdgeInsets(NSEdgeInsets {
            top: 2.0,
            left: 0.0,
            bottom: 2.0,
            right: LIST_RIGHT_INSET,
        });
        list.setTranslatesAutoresizingMaskIntoConstraints(false);
        scroll.setDocumentView(Some(&list));
        let clip = scroll.contentView();
        content.addSubview(&scroll);

        let empty = NSTextField::labelWithString(
            &NSString::from_str(
                "No virtual machines yet.\nClick New… to import a disk image or create an empty VM.",
            ),
            mtm,
        );
        empty.setTextColor(Some(&NSColor::secondaryLabelColor()));
        empty.setTranslatesAutoresizingMaskIntoConstraints(false);
        content.addSubview(&empty);

        NSLayoutConstraint::activateConstraints(&NSArray::from_retained_slice(&[
            // Header: pinned to the top edge, full width.
            header
                .topAnchor()
                .constraintEqualToAnchor_constant(&content.topAnchor(), MARGIN),
            header
                .leadingAnchor()
                .constraintEqualToAnchor_constant(&content.leadingAnchor(), MARGIN),
            header
                .trailingAnchor()
                .constraintEqualToAnchor_constant(&content.trailingAnchor(), -MARGIN),
            // Scroll view: everything below the header.
            scroll
                .topAnchor()
                .constraintEqualToAnchor_constant(&header.bottomAnchor(), 8.0),
            scroll
                .leadingAnchor()
                .constraintEqualToAnchor_constant(&content.leadingAnchor(), MARGIN),
            scroll
                .trailingAnchor()
                .constraintEqualToAnchor_constant(&content.trailingAnchor(), -MARGIN),
            scroll
                .bottomAnchor()
                .constraintEqualToAnchor_constant(&content.bottomAnchor(), -MARGIN),
            // Document stack inside the clip view (top-anchored short content).
            list.topAnchor().constraintEqualToAnchor(&clip.topAnchor()),
            list.leadingAnchor()
                .constraintEqualToAnchor(&clip.leadingAnchor()),
            list.widthAnchor()
                .constraintEqualToAnchor(&clip.widthAnchor()),
            list.heightAnchor()
                .constraintGreaterThanOrEqualToAnchor(&clip.heightAnchor()),
            // Empty-state placeholder just below the header.
            empty
                .topAnchor()
                .constraintEqualToAnchor_constant(&header.bottomAnchor(), 24.0),
            empty
                .leadingAnchor()
                .constraintEqualToAnchor_constant(&content.leadingAnchor(), MARGIN + 4.0),
        ]));

        *self.ivars().list.borrow_mut() = Some(list);
        *self.ivars().empty_label.borrow_mut() = Some(empty);
        self.ivars()
            .chrome_h
            .set(2.0 * MARGIN + header.fittingSize().height + 8.0);
    }

    /// Refresh the model and rebuild the rows if anything changed (or `force`).
    /// Also drains background-thread errors into an alert. Called by the timer and after
    /// every user action.
    ///
    /// The snapshot itself runs on a background thread ([`model::Snapshotter`]): it
    /// `stat()`s every VM's disks, which a dead network mount can block for seconds. This
    /// asks for one and applies whichever has finished; `force` makes the next one rebuild
    /// the rows even if nothing in it changed. Busy/stopping flips are local state and
    /// apply at once, against the rows already on screen.
    pub fn refresh(&self, force: bool) {
        let drained: Vec<String> = std::mem::take(&mut *self.ivars().errors.lock().unwrap());
        if !drained.is_empty() {
            self.alert("Background operation failed", &drained.join("\n\n"));
        }

        let iv = self.ivars();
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
        let fresh = iv.snapshotter.take();
        if let Some(rows) = &fresh {
            self.sync_settings(rows);
        }
        let force = fresh.is_some() && iv.force_next.take();
        let snap = fresh.unwrap_or_else(|| iv.rows.borrow().clone());
        // Prune transient per-bundle state that resolved itself: a bundle that is
        // no longer running is done "stopping".
        self.ivars()
            .stopping
            .borrow_mut()
            .retain(|p| snap.iter().any(|r| &r.bundle.path == p && r.running));

        let busy_now = self.ivars().busy.lock().unwrap().clone();
        let stopping_now = self.ivars().stopping.borrow().clone();
        let changed = force
            || snap != *self.ivars().rows.borrow()
            || busy_now != *self.ivars().last_busy.borrow()
            || stopping_now != *self.ivars().last_stopping.borrow();
        if !changed {
            return;
        }
        self.rebuild_rows(&snap, &busy_now, &stopping_now);
        *self.ivars().rows.borrow_mut() = snap;
        *self.ivars().last_busy.borrow_mut() = busy_now;
        *self.ivars().last_stopping.borrow_mut() = stopping_now;
        self.fit_window_to_content();
    }

    /// Track the list with the window size: after a rebuild, resize (animated, top-left
    /// corner pinned) so the rows fit exactly — height shrinks/grows with the VM count,
    /// width follows the widest card (a lone short-named VM gets a compact window, a
    /// long ssh line widens it) — clamped to the screen. Position stays the user's.
    fn fit_window_to_content(&self) {
        let list_ref = self.ivars().list.borrow();
        let Some(list) = list_ref.as_ref() else {
            return;
        };
        let Some(window) = list.window() else {
            return;
        };
        let fitting = list.fittingSize();
        let (max_h, max_w) = window
            .screen()
            .map(|s| {
                let f = s.visibleFrame().size;
                (f.height - 40.0, f.width - 80.0)
            })
            .unwrap_or((800.0, 1200.0));
        let desired_h =
            (self.ivars().chrome_h.get() + fitting.height.max(60.0)).clamp(160.0, max_h.max(160.0));
        let desired_w = (fitting.width + 2.0 * MARGIN).clamp(380.0, max_w.max(380.0));
        let frame = window.frame();
        let content = window.contentRectForFrameRect(frame);
        if (content.size.height - desired_h).abs() < 1.0
            && (content.size.width - desired_w).abs() < 1.0
        {
            return;
        }
        let mut new_frame = window.frameRectForContentRect(NSRect::new(
            content.origin,
            NSSize::new(desired_w, desired_h),
        ));
        new_frame.origin.y = frame.origin.y + frame.size.height - new_frame.size.height;
        new_frame.origin.x = frame.origin.x;
        window.setFrame_display_animate(new_frame, true, true);
    }

    fn rebuild_rows(&self, rows: &[VmRow], busy: &HashSet<PathBuf>, stopping: &HashSet<PathBuf>) {
        let mtm = self.mtm();
        let list_ref = self.ivars().list.borrow();
        let Some(list) = list_ref.as_ref() else {
            return;
        };

        for v in list.arrangedSubviews().iter() {
            list.removeArrangedSubview(&v);
            v.removeFromSuperview();
        }
        // Every card (and separator) spans the full list width, so the widest row
        // sets the pace and status dots / action buttons line up across VMs.
        let full_width = |v: &NSView| {
            v.widthAnchor()
                .constraintEqualToAnchor_constant(&list.widthAnchor(), -LIST_RIGHT_INSET)
                .setActive(true);
        };
        for (i, row) in rows.iter().enumerate() {
            let view = self.row_view(
                mtm,
                i,
                row,
                busy.contains(&row.bundle.path),
                stopping.contains(&row.bundle.path),
            );
            list.addView_inGravity(&view, NSStackViewGravity::Top);
            full_width(&view);
            if i + 1 < rows.len() {
                let sep = separator(mtm);
                list.addView_inGravity(&sep, NSStackViewGravity::Top);
                full_width(&sep);
            }
        }
        if let Some(empty) = self.ivars().empty_label.borrow().as_ref() {
            empty.setHidden(!rows.is_empty());
        }
    }

    /// One VM row: `● | name / config·status / disks / ssh (copy) / [actions…]`.
    fn row_view(
        &self,
        mtm: MainThreadMarker,
        index: usize,
        row: &VmRow,
        busy: bool,
        stopping: bool,
    ) -> Retained<NSView> {
        let outer = NSStackView::stackViewWithViews(&NSArray::new(), mtm);
        outer.setOrientation(NSUserInterfaceLayoutOrientation::Horizontal);
        outer.setAlignment(NSLayoutAttribute::Top);
        outer.setSpacing(8.0);

        let dot = NSTextField::labelWithString(&NSString::from_str("●"), mtm);
        let dot_color = if row.broken {
            NSColor::systemRedColor()
        } else if row.running {
            NSColor::systemGreenColor()
        } else {
            NSColor::tertiaryLabelColor()
        };
        dot.setTextColor(Some(&dot_color));
        outer.addView_inGravity(&dot, NSStackViewGravity::Leading);

        // Text lines anchor left (Width is NOT a valid stack alignment — it silently
        // fell back to centering, which is what skewed rows against each other); the
        // ssh and action rows get explicit full-width constraints below so their
        // trailing content reaches the card's right edge.
        let info = NSStackView::stackViewWithViews(&NSArray::new(), mtm);
        info.setOrientation(NSUserInterfaceLayoutOrientation::Vertical);
        info.setAlignment(NSLayoutAttribute::Leading);
        info.setSpacing(3.0);
        let info_wide = |v: &NSView| {
            v.widthAnchor()
                .constraintEqualToAnchor(&info.widthAnchor())
                .setActive(true);
        };

        let name = NSTextField::labelWithString(&NSString::from_str(&row.name), mtm);
        name.setFont(Some(&NSFont::boldSystemFontOfSize(13.0)));
        info.addView_inGravity(&name, NSStackViewGravity::Top);

        let mut status = row.summary.clone();
        if busy {
            status.push_str(" · working…");
        } else if stopping {
            status.push_str(" · stopping…");
        } else if row.running {
            status.push_str(&format!(" · running (pid {})", row.pid));
        } else if row.suspended && !row.broken {
            status.push_str(" · suspended");
        } else if !row.broken {
            status.push_str(" · stopped");
        }
        info.addView_inGravity(&small_label(mtm, &status), NSStackViewGravity::Top);

        if !row.disks.is_empty() {
            info.addView_inGravity(&small_label(mtm, &row.disks), NSStackViewGravity::Top);
        }
        if let Some(ssh) = &row.ssh {
            // Right-aligned on its own line. A real command is itself the copy
            // affordance: a borderless text button that copies on click (the action
            // flips its title to "Copied ✓" for a moment).
            let ssh_row = NSStackView::stackViewWithViews(&NSArray::new(), mtm);
            ssh_row.setOrientation(NSUserInterfaceLayoutOrientation::Horizontal);
            ssh_row.setAlignment(NSLayoutAttribute::CenterY);
            if ssh.starts_with("ssh ") {
                let cmd = unsafe {
                    NSButton::buttonWithTitle_target_action(
                        &NSString::from_str(ssh),
                        Some(self.as_ref()),
                        Some(sel!(copySshClicked:)),
                        mtm,
                    )
                };
                cmd.setBordered(false);
                cmd.setFont(Some(&NSFont::systemFontOfSize(11.0)));
                cmd.setContentTintColor(Some(&NSColor::linkColor()));
                cmd.setToolTip(Some(&NSString::from_str("Click to copy")));
                cmd.setTag(index as isize);
                ssh_row.addView_inGravity(&cmd, NSStackViewGravity::Trailing);
            } else {
                ssh_row.addView_inGravity(&small_label(mtm, ssh), NSStackViewGravity::Trailing);
            }
            info.addView_inGravity(&ssh_row, NSStackViewGravity::Top);
            info_wide(&ssh_row);
        }

        // The action row: lifecycle icons leading, Settings…/trash trailing.
        let actions = NSStackView::stackViewWithViews(&NSArray::new(), mtm);
        actions.setOrientation(NSUserInterfaceLayoutOrientation::Horizontal);
        actions.setAlignment(NSLayoutAttribute::CenterY);
        actions.setSpacing(6.0);
        if busy {
            actions.addView_inGravity(&small_label(mtm, "Working…"), NSStackViewGravity::Leading);
        } else if row.broken {
            let trash =
                self.icon_button(mtm, "trash", "Move to Trash", sel!(deleteClicked:), index);
            actions.addView_inGravity(&trash, NSStackViewGravity::Trailing);
        } else if row.running {
            if stopping {
                // The graceful ladder is running: the second tap is the kill.
                let force = self.icon_button(
                    mtm,
                    "bolt.fill",
                    "Force Stop — kill immediately (shutdown in progress…)",
                    sel!(forceStopClicked:),
                    index,
                );
                actions.addView_inGravity(&force, NSStackViewGravity::Leading);
            } else {
                let stop = self.icon_button(
                    mtm,
                    "power",
                    "Shut Down (then click again to force-kill)",
                    sel!(stopClicked:),
                    index,
                );
                actions.addView_inGravity(&stop, NSStackViewGravity::Leading);
            }
            let reset = self.icon_button(
                mtm,
                "arrow.counterclockwise",
                "Reset (kill and start again)",
                sel!(resetClicked:),
                index,
            );
            actions.addView_inGravity(&reset, NSStackViewGravity::Leading);
            if row.forward {
                let ssh = self.icon_button(
                    mtm,
                    "network",
                    "Move SSH to another host port (until the VM stops)",
                    sel!(sshPortClicked:),
                    index,
                );
                actions.addView_inGravity(&ssh, NSStackViewGravity::Trailing);
            }
            // Open while running too: the window shows the settings, and says they change once
            // the VM is shut down.
            actions.addView_inGravity(
                &self.settings_button(mtm, index),
                NSStackViewGravity::Trailing,
            );
        } else {
            // A start that pre-flight already knows cannot work: leave the button visible so
            // the row still reads as a VM, but disabled and carrying the reason. Clicking a
            // control that silently does nothing is the bug this whole path exists to fix.
            let start = match &row.blocked {
                Some(why) => self.icon_button(
                    mtm,
                    "play.fill",
                    &format!("Cannot start: {why}"),
                    sel!(startClicked:),
                    index,
                ),
                None if row.suspended => self.icon_button(
                    mtm,
                    "play.fill",
                    "Resume the suspended session",
                    sel!(startClicked:),
                    index,
                ),
                None => self.icon_button(mtm, "play.fill", "Start", sel!(startClicked:), index),
            };
            start.setEnabled(row.blocked.is_none());
            actions.addView_inGravity(&start, NSStackViewGravity::Leading);
            // The way out of a session that cannot or should not resume (one suspended with
            // different devices is refused every time): next to Start, since what it changes
            // is what Start does.
            if row.suspended {
                let discard = self.icon_button(
                    mtm,
                    "xmark.circle",
                    "Discard the suspended session (the next start boots fresh)",
                    sel!(discardSuspendClicked:),
                    index,
                );
                actions.addView_inGravity(&discard, NSStackViewGravity::Leading);
            }
            actions.addView_inGravity(
                &self.settings_button(mtm, index),
                NSStackViewGravity::Trailing,
            );
            let trash =
                self.icon_button(mtm, "trash", "Move to Trash", sel!(deleteClicked:), index);
            actions.addView_inGravity(&trash, NSStackViewGravity::Trailing);
        }
        info.addView_inGravity(&actions, NSStackViewGravity::Top);
        info_wide(&actions);

        // The info column absorbs the row's slack width: gravity areas never stretch
        // their views on their own (hugging low alone did nothing), so pin info's
        // trailing edge to the row's — that way the ssh command and the trailing
        // action buttons reach the same right edge on every card.
        info.setContentHuggingPriority_forOrientation(
            1.0,
            NSLayoutConstraintOrientation::Horizontal,
        );
        outer.addView_inGravity(&info, NSStackViewGravity::Leading);
        info.trailingAnchor()
            .constraintEqualToAnchor(&outer.trailingAnchor())
            .setActive(true);
        Retained::into_super(outer)
    }

    /// An SF-symbol icon button with a tooltip (falls back to a title button if the
    /// symbol is unavailable). `tag` = row index.
    fn icon_button(
        &self,
        mtm: MainThreadMarker,
        symbol: &str,
        tooltip: &str,
        action: Sel,
        tag: usize,
    ) -> Retained<NSButton> {
        let b = match NSImage::imageWithSystemSymbolName_accessibilityDescription(
            &NSString::from_str(symbol),
            Some(&NSString::from_str(tooltip)),
        ) {
            Some(img) => unsafe {
                NSButton::buttonWithImage_target_action(
                    &img,
                    Some(self.as_ref()),
                    Some(action),
                    mtm,
                )
            },
            None => unsafe {
                NSButton::buttonWithTitle_target_action(
                    &NSString::from_str(tooltip),
                    Some(self.as_ref()),
                    Some(action),
                    mtm,
                )
            },
        };
        b.setTag(tag as isize);
        b.setToolTip(Some(&NSString::from_str(tooltip)));
        b
    }

    /// The Settings… button of row `index`.
    fn settings_button(&self, mtm: MainThreadMarker, index: usize) -> Retained<NSButton> {
        // SAFETY: standard target/action wiring; self outlives the center window.
        let b = unsafe {
            NSButton::buttonWithTitle_target_action(
                &NSString::from_str("Settings…"),
                Some(self.as_ref()),
                Some(sel!(settingsClicked:)),
                mtm,
            )
        };
        b.setTag(index as isize);
        b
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
                Some(r) => w.set_state(r.running, r.suspended),
                None => {
                    w.close();
                    self.ivars().settings.borrow_mut().remove(&path);
                }
            }
        }
    }

    /// The row a clicked button belongs to (its `tag` indexes the applied snapshot).
    fn row_for(&self, sender: &NSButton) -> Option<VmRow> {
        let idx = usize::try_from(sender.tag()).ok()?;
        self.ivars().rows.borrow().get(idx).cloned()
    }

    fn alert(&self, title: &str, text: &str) {
        let alert = NSAlert::new(self.mtm());
        alert.setMessageText(&NSString::from_str(title));
        alert.setInformativeText(&NSString::from_str(text));
        alert.runModal();
    }

    /// Discard a suspended session after a confirmation: it is the guest's whole running state
    /// (open windows, unsaved work), and unlike Delete nothing goes to the Trash.
    fn run_discard_suspend_flow(&self, row: &VmRow) {
        // The row is up to a refresh old: the VM may have been started since.
        if matches!(
            crate::vmlib::runtime::status(&row.bundle),
            crate::vmlib::runtime::VmStatus::Running { .. }
        ) {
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
    /// then trashes the rest. Disks referenced by absolute path are never touched.
    fn run_delete_flow(&self, row: &VmRow) {
        if row.running {
            self.alert("VM is running", "Stop the VM before deleting it.");
            return;
        }
        let mtm = self.mtm();
        // Which disks live inside the bundle? (broken bundle: unknown → whole-bundle trash only)
        let bundle_disks: Vec<PathBuf> = row
            .bundle
            .load()
            .map(|cfg| {
                cfg.disks
                    .iter()
                    .filter(|d| !d.path.is_absolute())
                    .map(|d| d.path.clone())
                    .collect()
            })
            .unwrap_or_default();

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

fn small_label(mtm: MainThreadMarker, text: &str) -> Retained<NSTextField> {
    let l = NSTextField::labelWithString(&NSString::from_str(text), mtm);
    l.setFont(Some(&NSFont::systemFontOfSize(11.0)));
    l.setTextColor(Some(&NSColor::secondaryLabelColor()));
    l
}

fn separator(mtm: MainThreadMarker) -> Retained<NSView> {
    let sep = NSBox::initWithFrame(NSBox::alloc(mtm), rect(0.0, 0.0, 100.0, 1.0));
    sep.setBoxType(NSBoxType::Separator);
    Retained::into_super(sep)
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
