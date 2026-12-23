// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! The question before a machine that was not made on this Mac starts
//! ([`crate::vmlib::approval`]): what it reaches here, and whether to start it.

use objc2::rc::Retained;
use objc2::{MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{NSAlert, NSAlertSecondButtonReturn, NSFont, NSTextField, NSView};
use objc2_foundation::{NSPoint, NSRect, NSSize, NSString};

use super::{settings_window, view};
use crate::vmlib::approval::Question;

const WIDTH: f64 = 380.0;
/// Beyond this the list scrolls: a long one must not push the buttons off the screen.
const TALLEST: f64 = 240.0;

/// Ask. Cancel is what Return presses.
pub fn ask(mtm: MainThreadMarker, question: &Question) -> bool {
    let alert = NSAlert::new(mtm);
    alert.setMessageText(&NSString::from_str(&question.title()));
    alert.setInformativeText(&NSString::from_str(&question.text()));
    if !question.reach.is_empty() {
        alert.setAccessoryView(Some(&list(mtm, question)));
    }
    alert.addButtonWithTitle(&NSString::from_str("Cancel"));
    alert.addButtonWithTitle(&NSString::from_str("Start"));
    alert.runModal() == NSAlertSecondButtonReturn
}

/// What it reaches, a row each: what it is, and which one.
fn list(mtm: MainThreadMarker, question: &Question) -> Retained<NSView> {
    const WHAT: f64 = 84.0;
    const GAP: f64 = 8.0;
    // Clear of the scroller.
    const WHICH: f64 = WIDTH - WHAT - GAP - 16.0;
    let rows = view::stack(mtm, true, 6.0, &[]);
    for (what, which) in question.reach.iter().map(|r| r.describe()) {
        let k = view::secondary(mtm, what, 12.0);
        k.widthAnchor()
            .constraintEqualToConstant(WHAT)
            .setActive(true);
        // Whole, on as many lines as it takes: the end of a path is what tells it from another.
        let v = NSTextField::wrappingLabelWithString(&NSString::from_str(&which), mtm);
        v.setFont(Some(&NSFont::systemFontOfSize(12.0)));
        v.setPreferredMaxLayoutWidth(WHICH);
        v.widthAnchor()
            .constraintEqualToConstant(WHICH)
            .setActive(true);
        let row = view::stack(mtm, false, GAP, &[&k, &v]);
        row.setAlignment(objc2_app_kit::NSLayoutAttribute::FirstBaseline);
        rows.addView_inGravity(&row, objc2_app_kit::NSStackViewGravity::Top);
    }
    let height = rows.fittingSize().height.min(TALLEST);
    let scroll = settings_window::scrolling(mtm, &rows);
    let frame = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(WIDTH, height));
    let holder = NSView::initWithFrame(NSView::alloc(mtm), frame);
    scroll.setFrame(frame);
    holder.addSubview(&scroll);
    holder
}
