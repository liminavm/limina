// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! The question before a machine that was not made on this Mac starts
//! ([`crate::vmlib::approval`]): what it reaches here, and whether to start it.

use std::ptr::NonNull;

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::{MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSAlert, NSAlertSecondButtonReturn, NSEvent, NSEventMask, NSFont, NSTextField, NSView,
};
use objc2_foundation::{NSPoint, NSRect, NSSize, NSString};

use super::{settings_window, view};
use crate::vmlib::approval::Question;

const WIDTH: f64 = 380.0;
/// Beyond this the list scrolls: a long one must not push the buttons off the screen.
const TALLEST: f64 = 240.0;

const ESCAPE: u16 = 53;

/// Ask. Return and Escape both press Cancel.
pub fn ask(mtm: MainThreadMarker, question: &Question) -> bool {
    let alert = NSAlert::new(mtm);
    alert.setMessageText(&NSString::from_str(&question.title()));
    alert.setInformativeText(&NSString::from_str(&question.text()));
    if !question.reach.is_empty() {
        alert.setAccessoryView(Some(&list(mtm, question)));
    }
    let cancel = alert.addButtonWithTitle(&NSString::from_str("Cancel"));
    alert.addButtonWithTitle(&NSString::from_str("Start"));
    // An alert gives a button of that name Escape, even the first, and then Return presses
    // nothing. A button has one key, so Escape is watched for.
    cancel.setKeyEquivalent(&NSString::from_str("\r"));
    let block = RcBlock::new(move |event: NonNull<NSEvent>| -> *mut NSEvent {
        // SAFETY: the monitor hands over a valid event for the call's duration.
        if unsafe { event.as_ref() }.keyCode() == ESCAPE {
            // SAFETY: a button takes any sender, or none.
            unsafe { cancel.performClick(None) };
            return std::ptr::null_mut();
        }
        event.as_ptr()
    });
    // SAFETY: the handler returns the event or null, as the monitor requires.
    let monitor = unsafe {
        NSEvent::addLocalMonitorForEventsMatchingMask_handler(NSEventMask::KeyDown, &block)
    };
    let start = alert.runModal() == NSAlertSecondButtonReturn;
    if let Some(m) = monitor {
        // SAFETY: the monitor added above, removed once.
        unsafe { NSEvent::removeMonitor(&m) };
    }
    start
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
