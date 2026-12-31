// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! How the center's views are put together, apart from what they say and do. It uses nothing else
//! of the crate's, so that `tests/center_layout.rs` can take it in: AppKit lays views out on the
//! main thread only, which a `#[test]` is never on.

use objc2::MainThreadMarker;
use objc2::rc::Retained;
use objc2_app_kit::{
    NSLayoutAttribute, NSLayoutConstraintOrientation, NSStackView, NSStackViewGravity,
    NSUserInterfaceLayoutOrientation, NSView,
};
use objc2_foundation::NSArray;

pub fn stack(
    mtm: MainThreadMarker,
    vertical: bool,
    spacing: f64,
    views: &[&NSView],
) -> Retained<NSStackView> {
    let s = NSStackView::stackViewWithViews(&NSArray::new(), mtm);
    s.setOrientation(if vertical {
        NSUserInterfaceLayoutOrientation::Vertical
    } else {
        NSUserInterfaceLayoutOrientation::Horizontal
    });
    s.setAlignment(if vertical {
        NSLayoutAttribute::Leading
    } else {
        NSLayoutAttribute::CenterY
    });
    s.setSpacing(spacing);
    for v in views {
        s.addView_inGravity(v, NSStackViewGravity::Leading);
    }
    s
}

/// Pin `v`'s width to `to`'s, less `inset`.
pub fn same_width(v: &NSView, to: &NSView, inset: f64) {
    v.widthAnchor()
        .constraintEqualToAnchor_constant(&to.widthAnchor(), -inset)
        .setActive(true);
}

pub fn fixed_size(v: &NSView, w: f64, h: f64) {
    v.setTranslatesAutoresizingMaskIntoConstraints(false);
    v.widthAnchor().constraintEqualToConstant(w).setActive(true);
    v.heightAnchor()
        .constraintEqualToConstant(h)
        .setActive(true);
}

/// What a card says beside its picture, top to bottom. A `broken` machine's has no figures and can
/// be shorter than the picture: its buttons still go at the bottom, and the space above them is a
/// view's of its own, not the title's to stretch into.
pub fn card_body(
    mtm: MainThreadMarker,
    picture: &NSView,
    title: &NSView,
    config: &NSView,
    numbers: &NSView,
    bottom: &NSView,
    broken: bool,
) -> Retained<NSStackView> {
    // It costs nothing the Mac can tell, so it has no figures.
    numbers.setHidden(broken);
    let info = stack(mtm, true, 6.0, &[title, config, numbers]);
    if broken {
        same_width(config, &info, 0.0);
        // It asks for no height, however weakly: beside a taller card, one that asked for nothing
        // left this card two heights, and AppKit placed the text by one and drew the card at the
        // other.
        let space = NSView::new(mtm);
        let none = space.heightAnchor().constraintEqualToConstant(0.0);
        none.setPriority(1.0);
        none.setActive(true);
        info.addView_inGravity(&space, NSStackViewGravity::Top);
    }
    info.addView_inGravity(bottom, NSStackViewGravity::Top);
    same_width(bottom, &info, 0.0);
    let body = stack(mtm, false, 12.0, &[picture, &info]);
    body.setAlignment(NSLayoutAttribute::Top);
    if broken {
        info.heightAnchor()
            .constraintGreaterThanOrEqualToAnchor(&picture.heightAnchor())
            .setActive(true);
    }
    info.setContentHuggingPriority_forOrientation(1.0, NSLayoutConstraintOrientation::Horizontal);
    info.trailingAnchor()
        .constraintEqualToAnchor(&body.trailingAnchor())
        .setActive(true);
    body
}
