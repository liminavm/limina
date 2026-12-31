// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! The Disks section's views: the list of drives, the notice over it while the VM cannot be
//! changed, and the sheets that add a drive and size a disk.
//!
//! What they show is decided in `drives`; this only draws it. Every button sends its action to
//! the Settings window, with its drive's place in its tag.

use std::cell::Cell;

use objc2::rc::{Retained, Weak};
use objc2::runtime::{AnyObject, Sel};
use objc2::{
    ClassType, DefinedClass, MainThreadMarker, MainThreadOnly, Message, define_class, msg_send, sel,
};
use objc2_app_kit::{
    NSApplication, NSBackingStoreType, NSBox, NSBoxType, NSButton, NSColor, NSEvent, NSFont,
    NSImage, NSImageSymbolConfiguration, NSImageView, NSLayoutAttribute, NSLayoutConstraint,
    NSResponder, NSSlider, NSStackView, NSStackViewDistribution, NSStackViewGravity,
    NSTextAlignment, NSTextField, NSTitlePosition, NSUserInterfaceLayoutOrientation, NSView,
    NSWindow, NSWindowStyleMask,
};
use objc2_foundation::{
    NSArray, NSEdgeInsets, NSInteger, NSObject, NSPoint, NSRect, NSSize, NSString,
};

use super::drive_art::{Art, Hatch};
use super::drives::{self, Act, Bar, GB, Picture, Row, Tone};
use super::view::spacer;
use crate::vmlib::disk_image::Image;

/// How wide the list is: the width the other sections' rows take.
pub const LIST_W: f64 = 530.0;
/// The room the bar of the VM's largest disk takes in its row.
const BAR_W: f64 = 250.0;
/// The same in a list that shows the order, whose rows also hold a number and two movers.
const BAR_NUMBERED_W: f64 = 190.0;
/// How tall a drive's row is.
const ROW_H: f64 = 68.0;
/// From the top of one row to the top of the next: a row and the rule under it.
const ROW_PITCH: f64 = ROW_H + 1.0;
/// The blue of a bar's filled part: the same on every Mac, so it reads as "filled" whatever
/// the accent colour is.
const FILLED: u32 = 0x4a7fc1;
/// How wide a size sheet's bar and slider are.
const SHEET_W: f64 = 390.0;

/// What a sheet's button ends it with: its tag.
pub const CANCEL: NSInteger = 0;
pub const OK: NSInteger = 1;
pub const ADD_NEW: NSInteger = 1;
pub const ADD_IMAGE: NSInteger = 2;
pub const ADD_CD: NSInteger = 3;

fn rect(w: f64, h: f64) -> NSRect {
    NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(w, h))
}

fn label(mtm: MainThreadMarker, text: &str, size: f64, bold: bool) -> Retained<NSTextField> {
    let l = NSTextField::labelWithString(&NSString::from_str(text), mtm);
    let font = match bold {
        true => NSFont::boldSystemFontOfSize(size),
        false => NSFont::systemFontOfSize(size),
    };
    l.setFont(Some(&font));
    l
}

fn small(mtm: MainThreadMarker, text: &str) -> Retained<NSTextField> {
    let l = label(mtm, text, 11.0, false);
    l.setTextColor(Some(&NSColor::secondaryLabelColor()));
    l
}

fn stack(
    mtm: MainThreadMarker,
    orientation: NSUserInterfaceLayoutOrientation,
    align: NSLayoutAttribute,
    spacing: f64,
) -> Retained<NSStackView> {
    let s = NSStackView::stackViewWithViews(&NSArray::new(), mtm);
    s.setOrientation(orientation);
    s.setAlignment(align);
    s.setSpacing(spacing);
    s
}

fn column(mtm: MainThreadMarker, align: NSLayoutAttribute, spacing: f64) -> Retained<NSStackView> {
    stack(
        mtm,
        NSUserInterfaceLayoutOrientation::Vertical,
        align,
        spacing,
    )
}

fn line(mtm: MainThreadMarker, align: NSLayoutAttribute, spacing: f64) -> Retained<NSStackView> {
    stack(
        mtm,
        NSUserInterfaceLayoutOrientation::Horizontal,
        align,
        spacing,
    )
}

fn add(stack: &NSStackView, view: &NSView) {
    stack.addView_inGravity(view, NSStackViewGravity::Top);
}

fn sized(view: &NSView, w: Option<f64>, h: Option<f64>) {
    view.setTranslatesAutoresizingMaskIntoConstraints(false);
    if let Some(w) = w {
        view.widthAnchor()
            .constraintEqualToConstant(w)
            .setActive(true);
    }
    if let Some(h) = h {
        view.heightAnchor()
            .constraintEqualToConstant(h)
            .setActive(true);
    }
}

/// A box of one flat colour, with no border and no title.
fn fill(mtm: MainThreadMarker, colour: &NSColor) -> Retained<NSBox> {
    let b = NSBox::initWithFrame(NSBox::alloc(mtm), rect(10.0, 10.0));
    b.setBoxType(NSBoxType::Custom);
    b.setTitlePosition(NSTitlePosition::NoTitle);
    b.setBorderWidth(0.0);
    b.setFillColor(colour);
    b.setContentViewMargins(NSSize::new(0.0, 0.0));
    b.setTranslatesAutoresizingMaskIntoConstraints(false);
    b
}

/// A rounded, bordered box around `content`, which gives it its size.
fn card(mtm: MainThreadMarker, content: &NSView, fill_colour: &NSColor) -> Retained<NSBox> {
    let b = fill(mtm, fill_colour);
    b.setCornerRadius(10.0);
    b.setBorderWidth(1.0);
    b.setBorderColor(&NSColor::separatorColor());
    content.setTranslatesAutoresizingMaskIntoConstraints(false);
    b.addSubview(content);
    NSLayoutConstraint::activateConstraints(&NSArray::from_retained_slice(&[
        content.topAnchor().constraintEqualToAnchor(&b.topAnchor()),
        content
            .bottomAnchor()
            .constraintEqualToAnchor(&b.bottomAnchor()),
        content
            .leadingAnchor()
            .constraintEqualToAnchor(&b.leadingAnchor()),
        content
            .trailingAnchor()
            .constraintEqualToAnchor(&b.trailingAnchor()),
    ]));
    b
}

/// What Save will do, the drive the VM starts from, and the space a sheet is about to add:
/// the Mac's accent colour. Where that space is a bar it is striped as well ([`Hatch`]), which
/// tells it from a filled bar on a Mac whose accent is blue.
fn pending_colour() -> Retained<NSColor> {
    NSColor::controlAccentColor()
}

fn filled_colour() -> Retained<NSColor> {
    let part = |shift: u32| f64::from((FILLED >> shift) & 0xff) / 255.0;
    NSColor::colorWithSRGBRed_green_blue_alpha(part(16), part(8), part(0), 1.0)
}

/// The track a bar is drawn on, in either appearance.
fn track_colour() -> Retained<NSColor> {
    NSColor::tertiaryLabelColor().colorWithAlphaComponent(0.22)
}

fn symbol(
    mtm: MainThreadMarker,
    name: &str,
    points: f64,
    colour: &NSColor,
) -> Option<Retained<NSImageView>> {
    let image = NSImage::imageWithSystemSymbolName_accessibilityDescription(
        &NSString::from_str(name),
        None,
    )?;
    // SAFETY: an AppKit constant.
    let weight = unsafe { objc2_app_kit::NSFontWeightRegular };
    let image = image.imageWithSymbolConfiguration(
        &NSImageSymbolConfiguration::configurationWithPointSize_weight(points, weight),
    )?;
    let view = NSImageView::imageViewWithImage(&image, mtm);
    view.setContentTintColor(Some(colour));
    view.setTranslatesAutoresizingMaskIntoConstraints(false);
    Some(view)
}

/// The picture of a drive, drawn `points` tall ([`Art`]). A CD is as wide as it is tall; a
/// drive is wider.
fn picture(mtm: MainThreadMarker, what: Picture, points: f64) -> Retained<NSView> {
    Retained::into_super(Art::new(mtm, what, (points * 1.3).round(), points))
}

/// A disk's bar in its row: as wide as its share of the largest disk, filled as far as the
/// image takes room on this Mac.
fn bar(mtm: MainThreadMarker, b: Bar, full: f64) -> Retained<NSView> {
    let width = (full * b.width).round();
    let holder = rounded(mtm, width, 8.0);
    let track = fill(mtm, &track_colour());
    let filled = fill(mtm, &filled_colour());
    holder.addSubview(&track);
    holder.addSubview(&filled);
    // Whatever is filled shows, however little.
    let shown = match b.filled > 0.0 {
        true => (width * b.filled).max(3.0),
        false => 0.0,
    };
    NSLayoutConstraint::activateConstraints(&NSArray::from_retained_slice(&[
        track
            .leadingAnchor()
            .constraintEqualToAnchor(&holder.leadingAnchor()),
        track
            .trailingAnchor()
            .constraintEqualToAnchor(&holder.trailingAnchor()),
        track
            .topAnchor()
            .constraintEqualToAnchor(&holder.topAnchor()),
        track
            .bottomAnchor()
            .constraintEqualToAnchor(&holder.bottomAnchor()),
        filled
            .leadingAnchor()
            .constraintEqualToAnchor(&holder.leadingAnchor()),
        filled
            .topAnchor()
            .constraintEqualToAnchor(&holder.topAnchor()),
        filled
            .bottomAnchor()
            .constraintEqualToAnchor(&holder.bottomAnchor()),
        filled.widthAnchor().constraintEqualToConstant(shown),
    ]));
    holder
}

/// A view of a fixed size that clips what is in it to rounded ends.
fn rounded(mtm: MainThreadMarker, w: f64, h: f64) -> Retained<NSView> {
    let v = NSView::new(mtm);
    sized(&v, Some(w), Some(h));
    v.setWantsLayer(true);
    if let Some(layer) = v.layer() {
        layer.setCornerRadius(h / 2.0);
        layer.setMasksToBounds(true);
    }
    v
}

fn action(act: Act) -> Sel {
    match act {
        Act::Grow(_) => sel!(diskGrowClicked:),
        Act::Detach(_) | Act::Keep(_) => sel!(diskDetachClicked:),
        Act::Remove(_) => sel!(diskRemoveClicked:),
        Act::Change(_) => sel!(cdromChooseClicked:),
        Act::Eject(_) => sel!(cdromEjectClicked:),
    }
}

fn button(
    mtm: MainThreadMarker,
    target: &AnyObject,
    title: &str,
    action: Sel,
    tag: NSInteger,
) -> Retained<NSButton> {
    // SAFETY: standard target/action wiring; the Settings window outlives its controls and
    // implements every action sent here.
    let b = unsafe {
        NSButton::buttonWithTitle_target_action(
            &NSString::from_str(title),
            Some(target),
            Some(action),
            mtm,
        )
    };
    b.setTag(tag);
    b
}

/// Let `text` be squeezed, at `priority`, before anything that holds its width harder.
fn yields(text: &NSTextField, priority: f32) {
    text.setContentCompressionResistancePriority_forOrientation(
        priority,
        objc2_app_kit::NSLayoutConstraintOrientation::Horizontal,
    );
}

/// A row's place in the order, in a circle: filled with the accent colour for the first.
fn number(mtm: MainThreadMarker, place: usize, dim: bool) -> Retained<NSView> {
    // In a list that cannot be changed every number is the plain grey one: a faded accent
    // colour under white digits does not read on a light window.
    let first = place == 0 && !dim;
    let colour = match first {
        true => pending_colour(),
        false => track_colour(),
    };
    let disc = fill(mtm, &colour);
    disc.setCornerRadius(13.0);
    sized(&disc, Some(26.0), Some(26.0));
    let digits = label(mtm, &(place + 1).to_string(), 12.0, true);
    if first {
        digits.setTextColor(Some(&NSColor::whiteColor()));
    }
    digits.setTranslatesAutoresizingMaskIntoConstraints(false);
    disc.addSubview(&digits);
    NSLayoutConstraint::activateConstraints(&NSArray::from_retained_slice(&[
        digits
            .centerXAnchor()
            .constraintEqualToAnchor(&disc.centerXAnchor()),
        digits
            .centerYAnchor()
            .constraintEqualToAnchor(&disc.centerYAnchor()),
    ]));
    Retained::into_super(disc)
}

/// The two small buttons that move a row one place up or down.
fn movers(mtm: MainThreadMarker, target: &AnyObject, row: &Row, place: usize) -> Retained<NSView> {
    let v = column(mtm, NSLayoutAttribute::CenterX, 3.0);
    for (name, action, able, tip) in [
        (
            "chevron.up",
            sel!(driveUpClicked:),
            row.up,
            "Start it earlier",
        ),
        (
            "chevron.down",
            sel!(driveDownClicked:),
            row.down,
            "Start it later",
        ),
    ] {
        let b = button(mtm, target, "", action, place as NSInteger);
        if let Some(image) = NSImage::imageWithSystemSymbolName_accessibilityDescription(
            &NSString::from_str(name),
            Some(&NSString::from_str(tip)),
        ) {
            b.setImage(Some(&image));
            b.setImagePosition(objc2_app_kit::NSCellImagePosition::ImageOnly);
        }
        b.setControlSize(objc2_app_kit::NSControlSize::Small);
        b.setEnabled(able);
        b.setToolTip(Some(&NSString::from_str(tip)));
        sized(&b, Some(26.0), None);
        add(&v, &b);
    }
    Retained::into_super(v)
}

fn row_view(
    mtm: MainThreadMarker,
    target: &AnyObject,
    row: &Row,
    place: usize,
    numbered: bool,
    dim: bool,
) -> Retained<NSView> {
    let h = line(mtm, NSLayoutAttribute::CenterY, 12.0);
    h.setEdgeInsets(NSEdgeInsets {
        top: 0.0,
        left: 14.0,
        bottom: 0.0,
        right: 14.0,
    });
    // Every row the same height, with or without a bar, so the list keeps one rhythm.
    sized(&h, Some(LIST_W), Some(ROW_H));
    let pic = picture(mtm, row.picture, 34.0);
    let text = column(mtm, NSLayoutAttribute::Leading, 4.0);
    let top = line(mtm, NSLayoutAttribute::FirstBaseline, 8.0);
    let name = label(mtm, &row.name, 13.0, true);
    name.setLineBreakMode(objc2_app_kit::NSLineBreakMode::ByTruncatingMiddle);
    name.widthAnchor()
        .constraintLessThanOrEqualToConstant(190.0)
        .setActive(true);
    add(&top, &name);
    if let Some((words, tone)) = &row.note {
        let note = label(mtm, words, 11.0, false);
        let colour = match tone {
            Tone::Pending | Tone::First => pending_colour(),
            Tone::Bad => NSColor::systemRedColor(),
        };
        note.setTextColor(Some(&colour));
        note.setLineBreakMode(objc2_app_kit::NSLineBreakMode::ByTruncatingTail);
        yields(&note, 300.0);
        add(&top, &note);
    }
    add(&text, &top);
    if let Some(b) = row.bar {
        // A numbered row gives room to its number and its two movers.
        let full = if numbered { BAR_NUMBERED_W } else { BAR_W };
        add(&text, &bar(mtm, b, full));
    }
    let detail = small(mtm, &row.detail);
    // Where a row is short of room it is the words that give way, never a button: the detail
    // loses its end, then the note beside the name.
    detail.setLineBreakMode(objc2_app_kit::NSLineBreakMode::ByTruncatingTail);
    yields(&detail, 250.0);
    add(&text, &detail);
    if dim {
        pic.setAlphaValue(0.55);
        text.setAlphaValue(0.6);
    }
    if numbered {
        let n = number(mtm, place, dim);
        add(&h, &n);
    }
    add(&h, &pic);
    add(&h, &text);
    add(&h, &spacer(mtm));
    for act in &row.acts {
        let b = button(
            mtm,
            target,
            act.title(),
            action(*act),
            act.place() as NSInteger,
        );
        b.setContentCompressionResistancePriority_forOrientation(
            1000.0,
            objc2_app_kit::NSLayoutConstraintOrientation::Horizontal,
        );
        add(&h, &b);
    }
    if row.up || row.down {
        add(&h, &movers(mtm, target, row, place));
    }
    h.setToolTip(Some(&NSString::from_str(&row.path.display().to_string())));
    Retained::into_super(h)
}

pub struct DragIvars {
    target: Weak<AnyObject>,
    count: usize,
    /// The row the pointer went down on, and where.
    from: Cell<Option<(usize, f64)>>,
    /// Whether the pointer has moved far enough since for this to be a drag.
    dragging: Cell<bool>,
    /// The move the last drag asked for: from which place to which.
    asked: Cell<Option<(usize, usize)>>,
    /// The line that shows where the row would go.
    marker: Retained<NSBox>,
}

define_class!(
    /// The list of drives while its order can be changed: a row dragged up or down is let go
    /// in the gap it should move to, and the Settings window is told (`driveDragged:`).
    // SAFETY: NSView has no subclassing requirements; DragList does not implement Drop; the
    // overridden methods' signatures match NSView's.
    #[unsafe(super(NSView, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "LiminaDriveList"]
    #[ivars = DragIvars]
    pub struct DragList;

    impl DragList {
        // Measured from the top, as the rows are counted.
        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool {
            true
        }

        // A row is dragged by any part of it that is not a button: its labels and pictures
        // would otherwise take the click and do nothing with it.
        #[unsafe(method_id(hitTest:))]
        fn hit_test(&self, point: NSPoint) -> Option<Retained<NSView>> {
            self.row_or_button(point)
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            let y = self.y_of(event);
            let row = (y / ROW_PITCH).floor();
            let iv = self.ivars();
            iv.dragging.set(false);
            iv.from
                .set((row >= 0.0 && (row as usize) < iv.count).then_some((row as usize, y)));
        }

        #[unsafe(method(mouseDragged:))]
        fn mouse_dragged(&self, event: &NSEvent) {
            let iv = self.ivars();
            let Some((from, start)) = iv.from.get() else {
                return;
            };
            let y = self.y_of(event);
            if !iv.dragging.get() && (y - start).abs() < 4.0 {
                return;
            }
            iv.dragging.set(true);
            let to = drives::drop_place(y, ROW_PITCH, iv.count, from);
            // The line stands in the gap the row would move into: over the row that is at
            // `to` now when it moves up, under it when it moves down.
            let gap = if to > from { to + 1 } else { to };
            iv.marker.setHidden(to == from);
            iv.marker.setFrame(NSRect::new(
                NSPoint::new(10.0, (gap as f64 * ROW_PITCH - 2.0).max(0.0)),
                NSSize::new(LIST_W - 20.0, 3.0),
            ));
        }

        #[unsafe(method(mouseUp:))]
        fn mouse_up(&self, event: &NSEvent) {
            let iv = self.ivars();
            iv.marker.setHidden(true);
            let from = iv.from.take();
            if !iv.dragging.replace(false) {
                return;
            }
            let Some((from, _)) = from else { return };
            let to = drives::drop_place(self.y_of(event), ROW_PITCH, iv.count, from);
            if to == from {
                return;
            }
            iv.asked.set(Some((from, to)));
            if let Some(target) = iv.target.load() {
                // SAFETY: the Settings window implements `driveDragged:` taking its sender.
                let _: () = unsafe { msg_send![&*target, driveDragged: self] };
            }
        }
    }
);

impl DragList {
    fn new(
        mtm: MainThreadMarker,
        target: &AnyObject,
        content: &NSView,
        count: usize,
    ) -> Retained<DragList> {
        let marker = fill(mtm, &pending_colour());
        marker.setCornerRadius(1.5);
        marker.setTranslatesAutoresizingMaskIntoConstraints(true);
        marker.setHidden(true);
        let this = DragList::alloc(mtm).set_ivars(DragIvars {
            target: Weak::new(target),
            count,
            from: Cell::new(None),
            dragging: Cell::new(false),
            asked: Cell::new(None),
            marker: marker.clone(),
        });
        // SAFETY: NSView's plain initializer, on the main thread.
        let this: Retained<DragList> = unsafe { msg_send![super(this), init] };
        this.setTranslatesAutoresizingMaskIntoConstraints(false);
        content.setTranslatesAutoresizingMaskIntoConstraints(false);
        this.addSubview(content);
        this.addSubview(&marker);
        NSLayoutConstraint::activateConstraints(&NSArray::from_retained_slice(&[
            content
                .topAnchor()
                .constraintEqualToAnchor(&this.topAnchor()),
            content
                .bottomAnchor()
                .constraintEqualToAnchor(&this.bottomAnchor()),
            content
                .leadingAnchor()
                .constraintEqualToAnchor(&this.leadingAnchor()),
            content
                .trailingAnchor()
                .constraintEqualToAnchor(&this.trailingAnchor()),
        ]));
        this
    }

    /// What a click at `point` (in the superview's space) lands on: a button, or the list.
    fn row_or_button(&self, point: NSPoint) -> Option<Retained<NSView>> {
        // SAFETY: NSView's own hitTest:, with the point it was given.
        let hit: Option<Retained<NSView>> = unsafe { msg_send![super(self), hitTest: point] };
        let hit = hit?;
        let me: &NSView = self.as_super();
        let mut at = Some(hit.clone());
        while let Some(view) = at {
            if std::ptr::eq(&*view, me) {
                break;
            }
            if view.downcast_ref::<NSButton>().is_some() {
                return Some(hit);
            }
            // SAFETY: a view's superview is read on the main thread, where views live.
            at = unsafe { view.superview() };
        }
        Some(me.retain())
    }

    /// How far below the list's top `event` happened.
    fn y_of(&self, event: &NSEvent) -> f64 {
        self.convertPoint_fromView(event.locationInWindow(), None).y
    }

    /// The move the drag that just ended asked for: the row at the first place to the second.
    pub fn asked(&self) -> Option<(usize, usize)> {
        self.ivars().asked.take()
    }
}

/// The list: one row per drive in a card, or a line saying there are none. Under it, while
/// the order can be changed, what the order is and how to change it.
pub fn list(
    mtm: MainThreadMarker,
    target: &AnyObject,
    rows: &[Row],
    dim: bool,
) -> Retained<NSView> {
    let all = column(mtm, NSLayoutAttribute::Leading, 0.0);
    if rows.is_empty() {
        let none = line(mtm, NSLayoutAttribute::CenterY, 0.0);
        none.setEdgeInsets(NSEdgeInsets {
            top: 16.0,
            left: 16.0,
            bottom: 16.0,
            right: 16.0,
        });
        sized(&none, Some(LIST_W), None);
        add(&none, &small(mtm, "No disks or CD-ROM drives."));
        add(&all, &none);
    }
    // With one drive there is no order to show.
    let numbered = rows.len() > 1;
    for (i, row) in rows.iter().enumerate() {
        if i > 0 {
            let rule = fill(mtm, &NSColor::separatorColor());
            sized(&rule, Some(LIST_W), Some(1.0));
            add(&all, &rule);
        }
        add(&all, &row_view(mtm, target, row, i, numbered, dim));
    }
    let boxed = Retained::into_super(card(mtm, &all, &NSColor::controlBackgroundColor()));
    if !numbered {
        return boxed;
    }
    let movable = rows.iter().any(|r| r.up || r.down);
    let whole = column(mtm, NSLayoutAttribute::Leading, 8.0);
    let about = match movable {
        true => {
            add(&whole, &DragList::new(mtm, target, &boxed, rows.len()));
            "Starts from 1. If nothing there can start, it tries the next. Drag to reorder."
        }
        false => {
            add(&whole, &boxed);
            "Starts from 1. If nothing there can start, it tries the next."
        }
    };
    add(&whole, &small(mtm, about));
    Retained::into_super(whole)
}

/// The one line over the list while its VM cannot be changed: what it is doing, and what to do.
pub fn notice(mtm: MainThreadMarker, strong: &str, rest: &str) -> Retained<NSView> {
    let h = line(mtm, NSLayoutAttribute::CenterY, 8.0);
    h.setEdgeInsets(NSEdgeInsets {
        top: 11.0,
        left: 14.0,
        bottom: 11.0,
        right: 14.0,
    });
    sized(&h, Some(LIST_W), None);
    if let Some(lock) = symbol(mtm, "lock.fill", 14.0, &NSColor::systemOrangeColor()) {
        add(&h, &lock);
    }
    add(&h, &label(mtm, strong, 13.0, true));
    let rest = label(mtm, rest, 13.0, false);
    rest.setTextColor(Some(&NSColor::secondaryLabelColor()));
    add(&h, &rest);
    add(&h, &spacer(mtm));
    Retained::into_super(card(mtm, &h, &NSColor::controlBackgroundColor()))
}

/// The Add button over the list.
pub fn add_button(mtm: MainThreadMarker, target: &AnyObject) -> Retained<NSButton> {
    let b = button(mtm, target, "Add…", sel!(driveAddClicked:), 0);
    b.setBezelColor(Some(&NSColor::controlAccentColor()));
    b.setToolTip(Some(&NSString::from_str(
        "A new empty disk, a disk image you already have, or a CD or installer image.",
    )));
    b
}

/// A window to run as a sheet, as big as `content` wants.
fn sheet(mtm: MainThreadMarker, content: &NSStackView) -> Retained<NSWindow> {
    content.setEdgeInsets(NSEdgeInsets {
        top: 22.0,
        left: 24.0,
        bottom: 20.0,
        right: 24.0,
    });
    let size = content.fittingSize();
    // SAFETY: the plain designated initialiser; the window is kept by whoever runs it.
    let window = unsafe {
        NSWindow::initWithContentRect_styleMask_backing_defer(
            NSWindow::alloc(mtm),
            rect(size.width, size.height),
            NSWindowStyleMask::Titled,
            NSBackingStoreType::Buffered,
            false,
        )
    };
    // SAFETY: owned by the caller's `Retained`, so closing must not release it as well.
    unsafe { window.setReleasedWhenClosed(false) };
    window.setContentView(Some(content));
    window.setContentSize(size);
    window
}

/// Show `sheet` on `parent` and wait for one of its buttons: what `end` was told.
pub fn run(mtm: MainThreadMarker, parent: &NSWindow, sheet: &NSWindow) -> NSInteger {
    parent.beginSheet_completionHandler(sheet, None);
    let code = NSApplication::sharedApplication(mtm).runModalForWindow(sheet);
    parent.endSheet(sheet);
    sheet.orderOut(None);
    code
}

/// End the sheet that is up with `code`: what a sheet's buttons do, through the window.
pub fn end(mtm: MainThreadMarker, code: NSInteger) {
    NSApplication::sharedApplication(mtm).stopModalWithCode(code);
}

fn sheet_button(
    mtm: MainThreadMarker,
    target: &AnyObject,
    title: &str,
    code: NSInteger,
) -> Retained<NSButton> {
    let b = button(mtm, target, title, sel!(sheetEnd:), code);
    // Return for the button that goes ahead, Escape for the one that does not.
    b.setKeyEquivalent(&NSString::from_str(if code == CANCEL {
        "\u{1b}"
    } else {
        "\r"
    }));
    b
}

/// One thing to add: its picture, what it is, and a line about it, all of it a button.
fn choice(
    mtm: MainThreadMarker,
    target: &AnyObject,
    what: Picture,
    title: &str,
    about: &str,
    code: NSInteger,
) -> Retained<NSView> {
    let v = column(mtm, NSLayoutAttribute::CenterX, 6.0);
    v.setEdgeInsets(NSEdgeInsets {
        top: 18.0,
        left: 10.0,
        bottom: 16.0,
        right: 10.0,
    });
    sized(&v, Some(160.0), Some(160.0));
    add(&v, &picture(mtm, what, 46.0));
    add(&v, &label(mtm, title, 13.0, true));
    let about_label = NSTextField::wrappingLabelWithString(&NSString::from_str(about), mtm);
    about_label.setFont(Some(&NSFont::systemFontOfSize(11.0)));
    about_label.setTextColor(Some(&NSColor::secondaryLabelColor()));
    about_label.setAlignment(NSTextAlignment::Center);
    about_label.setPreferredMaxLayoutWidth(136.0);
    add(&v, &about_label);
    let boxed = card(mtm, &v, &NSColor::controlBackgroundColor());
    // The whole card is the button: one that draws nothing, over it.
    let over = button(mtm, target, title, sel!(sheetEnd:), code);
    over.setTransparent(true);
    over.setToolTip(Some(&NSString::from_str(about)));
    over.setTranslatesAutoresizingMaskIntoConstraints(false);
    boxed.addSubview(&over);
    NSLayoutConstraint::activateConstraints(&NSArray::from_retained_slice(&[
        over.topAnchor().constraintEqualToAnchor(&boxed.topAnchor()),
        over.bottomAnchor()
            .constraintEqualToAnchor(&boxed.bottomAnchor()),
        over.leadingAnchor()
            .constraintEqualToAnchor(&boxed.leadingAnchor()),
        over.trailingAnchor()
            .constraintEqualToAnchor(&boxed.trailingAnchor()),
    ]));
    Retained::into_super(boxed)
}

/// The sheet that asks what to add. It ends with [`ADD_NEW`], [`ADD_IMAGE`], [`ADD_CD`] or
/// [`CANCEL`].
pub fn add_sheet(mtm: MainThreadMarker, target: &AnyObject) -> Retained<NSWindow> {
    let all = column(mtm, NSLayoutAttribute::Leading, 16.0);
    let head = line(mtm, NSLayoutAttribute::CenterY, 8.0);
    add(&head, &label(mtm, "What do you want to add?", 15.0, true));
    add(&head, &spacer(mtm));
    add(&head, &sheet_button(mtm, target, "Cancel", CANCEL));
    let cards = line(mtm, NSLayoutAttribute::Top, 12.0);
    for (what, title, about, code) in [
        (
            Picture::New,
            "New disk",
            "Empty space for the machine",
            ADD_NEW,
        ),
        (
            Picture::Linked,
            "Disk image",
            "A disk you already have",
            ADD_IMAGE,
        ),
        (
            Picture::Cd,
            "CD or installer",
            "An ISO file, read only",
            ADD_CD,
        ),
    ] {
        add(&cards, &choice(mtm, target, what, title, about, code));
    }
    add(&all, &head);
    add(&all, &cards);
    head.widthAnchor()
        .constraintEqualToAnchor(&cards.widthAnchor())
        .setActive(true);
    sheet(mtm, &all)
}

/// What a size sheet is sizing.
#[derive(Clone, Copy)]
enum Sizing {
    /// A new disk, with `free` bytes on the volume it goes on.
    New { free: u64 },
    /// A disk that is `image` now.
    Grow { image: Image },
}

/// The sheet that sizes a new disk or grows one: a number of GB, typed or slid to, a bar that
/// shows what it comes to, and the button that takes it. It ends with [`OK`] or [`CANCEL`].
pub struct SizeSheet {
    pub window: Retained<NSWindow>,
    /// The number of GB. The Settings window is its delegate, and tells [`SizeSheet::typed`].
    pub field: Retained<NSTextField>,
    slider: Retained<NSSlider>,
    ok: Retained<NSButton>,
    sizing: Sizing,
    stops: Vec<u64>,
    /// The widths of the bar's first parts; the last takes what is left.
    parts: Vec<Retained<NSLayoutConstraint>>,
    left: Retained<NSTextField>,
    middle: Retained<NSTextField>,
    right: Retained<NSTextField>,
}

impl SizeSheet {
    /// For a new disk on a volume with `free` bytes left. `None` when there is no room for one.
    pub fn new_disk(mtm: MainThreadMarker, target: &AnyObject, free: u64) -> Option<Self> {
        let stops = drives::size_stops(1, free / GB);
        let start = drives::new_start(*stops.last()?);
        Some(Self::build(
            mtm,
            target,
            Sizing::New { free },
            stops,
            start,
            "New disk",
            Picture::New,
        ))
    }

    /// For growing the disk called `name`, with `free` bytes left on its volume. `None` when
    /// there is no room to grow it by a whole GB.
    pub fn grow(
        mtm: MainThreadMarker,
        target: &AnyObject,
        name: &str,
        image: Image,
        free: u64,
    ) -> Option<Self> {
        let (least, most) = drives::grow_range(image.len, free);
        let stops = drives::size_stops(least, most);
        if stops.is_empty() {
            return None;
        }
        Some(Self::build(
            mtm,
            target,
            Sizing::Grow { image },
            stops,
            drives::grow_start(least, most),
            &format!("Grow {name}"),
            Picture::Disk,
        ))
    }

    fn build(
        mtm: MainThreadMarker,
        target: &AnyObject,
        sizing: Sizing,
        stops: Vec<u64>,
        start: u64,
        title: &str,
        what: Picture,
    ) -> Self {
        let all = column(mtm, NSLayoutAttribute::Leading, 10.0);

        // What it is, and the number.
        let head = line(mtm, NSLayoutAttribute::CenterY, 14.0);
        add(&head, &picture(mtm, what, 44.0));
        let words = column(mtm, NSLayoutAttribute::Leading, 2.0);
        add(&words, &label(mtm, title, 15.0, true));
        let number = line(mtm, NSLayoutAttribute::FirstBaseline, 6.0);
        if let Sizing::Grow { image } = sizing {
            let from = drives::amount(image.len);
            let from = from.strip_suffix(" GB").unwrap_or(&from);
            add(&number, &label(mtm, &format!("{from} →"), 24.0, true));
        }
        let field = NSTextField::textFieldWithString(&NSString::from_str(&start.to_string()), mtm);
        field.setFont(Some(&NSFont::boldSystemFontOfSize(24.0)));
        field.setAlignment(NSTextAlignment::Right);
        sized(&field, Some(92.0), None);
        add(&number, &field);
        add(&number, &label(mtm, "GB", 24.0, true));
        add(&words, &number);
        add(&head, &words);
        add(&all, &head);

        // The bar, and under it what its parts are.
        if matches!(sizing, Sizing::New { .. }) {
            add(&all, &label(mtm, "Free on this Mac", 11.0, true));
        }
        // Each part of the bar: a colour, or the stripes of space that is not there yet.
        let colours = match sizing {
            Sizing::New { .. } => vec![None, Some(track_colour())],
            Sizing::Grow { .. } => vec![Some(filled_colour()), Some(track_colour()), None],
        };
        let holder = rounded(mtm, SHEET_W, 22.0);
        if let Some(layer) = holder.layer() {
            layer.setCornerRadius(5.0);
        }
        let mut parts = Vec::new();
        let mut before = holder.leadingAnchor();
        for (i, colour) in colours.iter().enumerate() {
            let part: Retained<NSView> = match colour {
                Some(colour) => Retained::into_super(fill(mtm, colour)),
                None => Retained::into_super(Hatch::new(mtm)),
            };
            holder.addSubview(&part);
            let mut held = vec![
                part.leadingAnchor().constraintEqualToAnchor(&before),
                part.topAnchor()
                    .constraintEqualToAnchor(&holder.topAnchor()),
                part.bottomAnchor()
                    .constraintEqualToAnchor(&holder.bottomAnchor()),
            ];
            if i + 1 == colours.len() {
                held.push(
                    part.trailingAnchor()
                        .constraintEqualToAnchor(&holder.trailingAnchor()),
                );
            } else {
                let width = part.widthAnchor().constraintEqualToConstant(0.0);
                parts.push(width.clone());
                held.push(width);
            }
            NSLayoutConstraint::activateConstraints(&NSArray::from_retained_slice(&held));
            before = part.trailingAnchor();
        }
        add(&all, &holder);
        let under = line(mtm, NSLayoutAttribute::FirstBaseline, 14.0);
        sized(&under, Some(SHEET_W), None);
        let left = small(mtm, "");
        let middle = small(mtm, "");
        let right = small(mtm, "");
        match sizing {
            Sizing::New { .. } => {
                left.setTextColor(Some(&pending_colour()));
                left.setFont(Some(&NSFont::boldSystemFontOfSize(11.0)));
                add(&under, &left);
                add(&under, &spacer(mtm));
                add(&under, &right);
            }
            Sizing::Grow { .. } => {
                right.setTextColor(Some(&pending_colour()));
                right.setFont(Some(&NSFont::boldSystemFontOfSize(11.0)));
                add(&under, &left);
                add(&under, &middle);
                add(&under, &right);
                add(&under, &spacer(mtm));
            }
        }
        add(&all, &under);

        // The slider: one step from each stop to the next.
        let last = (stops.len() - 1) as f64;
        // SAFETY: standard target/action wiring; the Settings window implements the action.
        let slider = unsafe {
            NSSlider::sliderWithValue_minValue_maxValue_target_action(
                drives::stop_pos(&stops, start),
                0.0,
                last,
                Some(target),
                Some(sel!(sizeSliderMoved:)),
                mtm,
            )
        };
        slider.setContinuous(true);
        sized(&slider, Some(SHEET_W), None);
        add(&all, &slider);
        if matches!(sizing, Sizing::New { .. }) {
            slider.setNumberOfTickMarks(stops.len() as NSInteger);
            let marks = line(mtm, NSLayoutAttribute::FirstBaseline, 0.0);
            marks.setDistribution(NSStackViewDistribution::EqualCentering);
            sized(&marks, Some(SHEET_W), None);
            for (i, stop) in stops.iter().enumerate() {
                // The left end is the least there is, which needs no name.
                let words = match i {
                    0 => String::new(),
                    i if i + 1 == stops.len() => "All".to_string(),
                    _ => stop.to_string(),
                };
                add(&marks, &small(mtm, &words));
            }
            add(&all, &marks);
        }

        let notes: &[&str] = match sizing {
            Sizing::New { .. } => &["It starts almost empty and grows to this as it fills up."],
            Sizing::Grow { .. } => &[
                "A disk can't be made smaller again.",
                "Afterwards, extend the partition inside the guest.",
            ],
        };
        let about = column(mtm, NSLayoutAttribute::Leading, 3.0);
        for note in notes {
            add(&about, &small(mtm, note));
        }
        add(&all, &about);

        let buttons = line(mtm, NSLayoutAttribute::CenterY, 8.0);
        sized(&buttons, Some(SHEET_W), None);
        let go = match sizing {
            Sizing::New { .. } => "Add",
            Sizing::Grow { .. } => "Grow",
        };
        let ok = sheet_button(mtm, target, go, OK);
        add(&buttons, &spacer(mtm));
        add(&buttons, &sheet_button(mtm, target, "Cancel", CANCEL));
        add(&buttons, &ok);
        add(&all, &buttons);

        let window = sheet(mtm, &all);
        let made = SizeSheet {
            window,
            field,
            slider,
            ok,
            sizing,
            stops,
            parts,
            left,
            middle,
            right,
        };
        made.show();
        made
    }

    /// The most GB this sheet takes.
    fn most(&self) -> u64 {
        self.stops.last().copied().unwrap_or(0)
    }

    /// The number of GB chosen, when it is one this sheet can take: within the room there is,
    /// and for a disk that grows, bigger than it is.
    pub fn chosen(&self) -> Option<u64> {
        let size = drives::whole_gb(&self.field.stringValue().to_string())?;
        let bigger = match self.sizing {
            Sizing::New { .. } => true,
            Sizing::Grow { image } => size.saturating_mul(GB) > image.len,
        };
        (size <= self.most() && bigger).then_some(size)
    }

    /// The slider was moved: the number follows it.
    pub fn slider_moved(&self) {
        let size = drives::stop_value(&self.stops, self.slider.doubleValue());
        self.field
            .setStringValue(&NSString::from_str(&size.to_string()));
        self.show();
    }

    /// The number was typed: the slider follows it, where it is a size.
    pub fn typed(&self) {
        if let Some(size) = drives::whole_gb(&self.field.stringValue().to_string()) {
            self.slider
                .setDoubleValue(drives::stop_pos(&self.stops, size));
        }
        self.show();
    }

    /// Draw the bar and its words for the number as it stands, and let the button go ahead
    /// only with a size that can be taken.
    fn show(&self) {
        let chosen = self.chosen();
        self.ok.setEnabled(chosen.is_some());
        let Some(size) = chosen else {
            return;
        };
        let bytes = size.saturating_mul(GB);
        let share = |part: u64, whole: u64| match whole {
            0 => 0.0,
            _ => (SHEET_W * part as f64 / whole as f64).clamp(0.0, SHEET_W),
        };
        let say = |l: &NSTextField, words: String| l.setStringValue(&NSString::from_str(&words));
        match self.sizing {
            Sizing::New { free } => {
                if let Some(first) = self.parts.first() {
                    first.setConstant(share(bytes, free));
                }
                say(&self.left, format!("Up to {}", drives::amount(bytes)));
                say(
                    &self.right,
                    format!("{} left", drives::amount(free.saturating_sub(bytes))),
                );
            }
            Sizing::Grow { image } => {
                let filled = image.allocated.min(image.len);
                if let [first, second] = self.parts.as_slice() {
                    first.setConstant(share(filled, bytes));
                    second.setConstant(share(image.len - filled, bytes));
                }
                say(
                    &self.left,
                    format!("{} filled on this Mac", drives::amount(filled)),
                );
                say(
                    &self.middle,
                    format!("{} not yet filled", drives::amount(image.len - filled)),
                );
                say(
                    &self.right,
                    format!("+{} new", drives::amount(bytes - image.len)),
                );
            }
        }
    }
}
