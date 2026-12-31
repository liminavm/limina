// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! The center's layout, asked of AppKit itself. No window and no harness: AppKit lays views out on
//! the main thread only, so `main` is the test, and answers the few flags cargo and nextest use.

#[path = "../src/center/layout.rs"]
mod layout;

use layout::{card_body, fixed_size, stack};
use objc2::rc::Retained;
use objc2::{MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{NSLayoutAttribute, NSStackViewDistribution, NSView};
use objc2_foundation::{NSPoint, NSRect, NSSize};

const NAME: &str = "a_card_has_one_height";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let has = |flag: &str| args.iter().any(|a| a == flag);
    // It is never an ignored test.
    if has("--ignored") {
        return;
    }
    if has("--list") {
        println!("{NAME}: test");
        return;
    }
    let names: Vec<&String> = args.iter().filter(|a| !a.starts_with('-')).collect();
    if !names.is_empty() && !names.iter().any(|n| NAME.contains(n.as_str())) {
        return;
    }
    a_card_has_one_height();
    println!("test {NAME} ... ok");
}

/// Beside a taller card, a height the constraints leave open is laid out as one thing and drawn as
/// another: an unreadable machine's name went 36 points up, out of its card.
fn a_card_has_one_height() {
    let mtm = MainThreadMarker::new().expect("main is the main thread");
    // `reason`: how tall the text is, one line and two.
    for (broken, reason) in [(true, 14.0), (true, 28.0), (false, 30.0)] {
        let block = |w: f64, h: f64| -> Retained<NSView> {
            let v = NSView::new(mtm);
            fixed_size(&v, w, h);
            v
        };
        let picture = block(128.0, 80.0);
        let title = stack(mtm, false, 8.0, &[&block(60.0, 17.0)]);
        let config = stack(mtm, true, 2.0, &[&block(100.0, reason)]);
        let numbers = stack(mtm, false, 18.0, &[&block(60.0, 33.0)]);
        let bottom = stack(mtm, false, 6.0, &[&block(60.0, 24.0)]);
        let body = card_body(mtm, &picture, &title, &config, &numbers, &bottom, broken);
        body.setTranslatesAutoresizingMaskIntoConstraints(false);
        let page = NSView::initWithFrame(
            NSView::alloc(mtm),
            NSRect::new(NSPoint::ZERO, NSSize::new(820.0, 400.0)),
        );
        // The card beside it, taller by its figures.
        let row = stack(mtm, false, 12.0, &[&body, &block(400.0, 123.0)]);
        row.setAlignment(NSLayoutAttribute::Top);
        row.setDistribution(NSStackViewDistribution::FillEqually);
        row.setTranslatesAutoresizingMaskIntoConstraints(false);
        page.addSubview(&row);
        row.leadingAnchor()
            .constraintEqualToAnchor(&page.leadingAnchor())
            .setActive(true);
        row.topAnchor()
            .constraintEqualToAnchor(&page.topAnchor())
            .setActive(true);
        page.layoutSubtreeIfNeeded();
        let height = body.frame().size.height;
        let text = 17.0 + 6.0 + reason + 6.0 + if broken { 6.0 } else { 33.0 + 6.0 } + 24.0;
        assert_eq!(height, f64::max(80.0, text), "broken {broken}, {reason}");
        // Moves a view whose constraints allow it to another of its places.
        for _ in 0..8 {
            exercise(&body);
            page.layoutSubtreeIfNeeded();
            assert_eq!(
                body.frame().size.height,
                height,
                "broken {broken}, {reason}: more than one height fits"
            );
        }
    }
}

fn exercise(v: &NSView) {
    v.exerciseAmbiguityInLayout();
    for inner in v.subviews() {
        exercise(&inner);
    }
}
