// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! The Disks section's drawings: the picture of each kind of drive, and the striped fill that
//! stands for space a sheet is about to add.
//!
//! They are drawn here, not taken from the system's symbols, so a drive looks like a drive and
//! a CD like a CD at the size a row shows them. The same drawing serves both appearances: a
//! drive is a light object on either ground.

use std::cell::Cell;

use objc2::rc::Retained;
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_app_kit::{NSBezierPath, NSColor, NSResponder, NSView};
use objc2_foundation::{NSObject, NSPoint, NSRect, NSSize};

use super::drives::{Missing, Picture};

fn rgb(hex: u32) -> Retained<NSColor> {
    let part = |shift: u32| f64::from((hex >> shift) & 0xff) / 255.0;
    NSColor::colorWithSRGBRed_green_blue_alpha(part(16), part(8), part(0), 1.0)
}

fn rect(x: f64, y: f64, w: f64, h: f64) -> NSRect {
    NSRect::new(NSPoint::new(x, y), NSSize::new(w, h))
}

fn round(r: NSRect, radius: f64) -> Retained<NSBezierPath> {
    NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(r, radius, radius)
}

fn circle(cx: f64, cy: f64, r: f64) -> Retained<NSBezierPath> {
    NSBezierPath::bezierPathWithOvalInRect(rect(cx - r, cy - r, 2.0 * r, 2.0 * r))
}

fn line(from: (f64, f64), to: (f64, f64), width: f64) -> Retained<NSBezierPath> {
    let path = NSBezierPath::new();
    path.moveToPoint(NSPoint::new(from.0, from.1));
    path.lineToPoint(NSPoint::new(to.0, to.1));
    path.setLineWidth(width);
    path.setLineCapStyle(objc2_app_kit::NSLineCapStyle::Round);
    path
}

fn dashed(path: &NSBezierPath, width: f64) {
    let pattern = [3.5, 2.5];
    path.setLineWidth(width);
    // SAFETY: `pattern` holds the two lengths the count names, and is copied by the call.
    unsafe { path.setLineDash_count_phase(pattern.as_ptr(), 2, 0.0) };
}

/// A disk drive in `r`: a light case with its label and light, on a darker foot.
fn drive(r: NSRect) {
    let (x, y, w, h) = (r.origin.x, r.origin.y, r.size.width, r.size.height);
    let radius = h * 0.16;
    rgb(0x9a9fac).setFill();
    round(rect(x, y, w, h), radius).fill();
    rgb(0xdfe1e7).setFill();
    round(rect(x, y, w, h * 0.84), radius).fill();
    // The label, with two lines of writing on it.
    rgb(0xf3f4f7).setFill();
    round(
        rect(x + w * 0.09, y + h * 0.13, w * 0.82, h * 0.56),
        radius * 0.7,
    )
    .fill();
    rgb(0xaeb3bf).setStroke();
    let left = x + w * 0.19;
    line((left, y + h * 0.29), (left + w * 0.3, y + h * 0.29), 1.4).stroke();
    line((left, y + h * 0.44), (left + w * 0.2, y + h * 0.44), 1.4).stroke();
    rgb(0x34c759).setFill();
    circle(x + w * 0.8, y + h * 0.55, (h * 0.055).max(1.3)).fill();
    rgb(0x8d92a0).setStroke();
    let outline = round(rect(x + 0.25, y + 0.25, w - 0.5, h - 0.5), radius);
    outline.setLineWidth(0.5);
    outline.stroke();
}

/// A CD in the circle of radius `r` about (`cx`, `cy`): a disc that catches the light in
/// colours, around its hub.
fn disc(cx: f64, cy: f64, r: f64) {
    rgb(0xe2e4ea).setFill();
    circle(cx, cy, r).fill();
    // Where it shines: (from, to) in degrees, and the colour.
    for (from, to, colour) in [
        (18.0, 62.0, 0xf2b98b_u32),
        (118.0, 162.0, 0xcdb8ea),
        (198.0, 242.0, 0xa9dcc0),
        (298.0, 342.0, 0x9fc4ee),
    ] {
        let wedge = NSBezierPath::new();
        wedge.moveToPoint(NSPoint::new(cx, cy));
        wedge.appendBezierPathWithArcWithCenter_radius_startAngle_endAngle(
            NSPoint::new(cx, cy),
            r,
            from,
            to,
        );
        wedge.closePath();
        rgb(colour).setFill();
        wedge.fill();
    }
    rgb(0xf4f5f8).setFill();
    circle(cx, cy, r * 0.4).fill();
    rgb(0x7e8492).setFill();
    circle(cx, cy, r * 0.2).fill();
    rgb(0xf4f5f8).setFill();
    circle(cx, cy, r * 0.075).fill();
    rgb(0x9a9fac).setStroke();
    let edge = circle(cx, cy, r - 0.25);
    edge.setLineWidth(0.5);
    edge.stroke();
}

/// A round badge at a picture's lower right corner, ringed so it stands off what is under it.
fn badge(bounds: NSRect, colour: &NSColor) -> (f64, f64, f64) {
    let r = (bounds.size.height * 0.2).max(5.5);
    let (cx, cy) = (bounds.size.width - r - 0.5, bounds.size.height - r - 0.5);
    NSColor::controlBackgroundColor().setFill();
    circle(cx, cy, r + 1.5).fill();
    colour.setFill();
    circle(cx, cy, r).fill();
    NSColor::whiteColor().setStroke();
    (cx, cy, r)
}

/// The arrow of a file kept somewhere else.
fn linked_badge(bounds: NSRect) {
    let (cx, cy, r) = badge(bounds, &rgb(0x2f6fcb));
    let d = r * 0.38;
    let width = (r * 0.26).max(1.2);
    line((cx - d, cy + d), (cx + d, cy - d), width).stroke();
    line((cx - d * 0.5, cy - d), (cx + d, cy - d), width).stroke();
    line((cx + d, cy - d), (cx + d, cy + d * 0.5), width).stroke();
}

/// The mark of a file that is not there.
fn missing_badge(bounds: NSRect) {
    let (cx, cy, r) = badge(bounds, &NSColor::systemRedColor());
    let width = (r * 0.3).max(1.3);
    line((cx, cy - r * 0.5), (cx, cy + r * 0.1), width).stroke();
    line((cx, cy + r * 0.5), (cx, cy + r * 0.5), width).stroke();
}

fn draw(what: Picture, bounds: NSRect) {
    let (w, h) = (bounds.size.width, bounds.size.height);
    // A drive is wider than tall, and sits in the middle of its picture.
    let case = rect(1.0, h * 0.14, w - 2.0, h * 0.72);
    let (cx, cy, r) = (w / 2.0, h / 2.0, w.min(h) / 2.0 - 1.0);
    match what {
        Picture::Disk => drive(case),
        Picture::Linked => {
            drive(case);
            linked_badge(bounds);
        }
        Picture::Cd => disc(cx, cy, r),
        Picture::New => {
            let accent = NSColor::controlAccentColor();
            accent.setStroke();
            let outline = round(rect(2.0, h * 0.14, w - 4.0, h * 0.72), h * 0.14);
            dashed(&outline, 1.6);
            outline.stroke();
            let arm = h * 0.17;
            line((cx - arm, cy), (cx + arm, cy), 2.0).stroke();
            line((cx, cy - arm), (cx, cy + arm), 2.0).stroke();
        }
        Picture::Missing(kind) => {
            NSColor::tertiaryLabelColor().setStroke();
            match kind {
                Missing::Disk => {
                    let outline = round(rect(2.0, h * 0.14, w - 4.0, h * 0.72), h * 0.14);
                    dashed(&outline, 1.3);
                    outline.stroke();
                }
                Missing::Cd => {
                    let edge = circle(cx, cy, r - 0.5);
                    dashed(&edge, 1.3);
                    edge.stroke();
                    let hub = circle(cx, cy, r * 0.28);
                    hub.setLineWidth(1.3);
                    hub.stroke();
                }
            }
            missing_badge(bounds);
        }
    }
}

define_class!(
    // SAFETY: NSView has no subclassing requirements; Art does not implement Drop; the
    // overridden methods' signatures match NSView's.
    #[unsafe(super(NSView, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "LiminaDriveArt"]
    #[ivars = Cell<Picture>]
    pub struct Art;

    impl Art {
        // Measured from the top, as the drawings are written.
        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool {
            true
        }

        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, _dirty: NSRect) {
            draw(self.ivars().get(), self.bounds());
        }
    }
);

impl Art {
    /// The picture of `what`, `width` by `height` points.
    pub fn new(mtm: MainThreadMarker, what: Picture, width: f64, height: f64) -> Retained<Art> {
        let this = Art::alloc(mtm).set_ivars(Cell::new(what));
        // SAFETY: NSView's designated initializer.
        let this: Retained<Art> =
            unsafe { msg_send![super(this), initWithFrame: rect(0.0, 0.0, width, height)] };
        this.setTranslatesAutoresizingMaskIntoConstraints(false);
        this.widthAnchor()
            .constraintEqualToConstant(width)
            .setActive(true);
        this.heightAnchor()
            .constraintEqualToConstant(height)
            .setActive(true);
        this
    }
}

define_class!(
    // SAFETY: NSView has no subclassing requirements; Hatch does not implement Drop; the
    // overridden methods' signatures match NSView's.
    #[unsafe(super(NSView, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "LiminaHatchFill"]
    pub struct Hatch;

    impl Hatch {
        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool {
            true
        }

        // The accent colour with lighter stripes across it: space that is not there yet. The
        // stripes tell it from a filled bar on a Mac whose accent is the bar's own blue.
        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, _dirty: NSRect) {
            let bounds = self.bounds();
            NSBezierPath::clipRect(bounds);
            NSColor::controlAccentColor().setFill();
            NSBezierPath::fillRect(bounds);
            NSColor::whiteColor()
                .colorWithAlphaComponent(0.32)
                .setStroke();
            let h = bounds.size.height;
            let mut x = -h;
            while x < bounds.size.width {
                line((x, h), (x + h, 0.0), 3.0).stroke();
                x += 9.0;
            }
        }
    }
);

impl Hatch {
    pub fn new(mtm: MainThreadMarker) -> Retained<Hatch> {
        // SAFETY: NSView's plain initializer, on the main thread.
        let this: Retained<Hatch> = unsafe { msg_send![Hatch::alloc(mtm), init] };
        this.setTranslatesAutoresizingMaskIntoConstraints(false);
        // It is as wide as the size chosen, which changes: draw again whenever it does.
        this.setLayerContentsRedrawPolicy(
            objc2_app_kit::NSViewLayerContentsRedrawPolicy::DuringViewResize,
        );
        this
    }
}
