// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! The Machines view's AppKit pieces: the clickable box cards and sidebar rows are made of, the
//! card itself, the Mac memory bar, and the small builders they share. What they say comes from
//! `cards`; what clicks do is the controller's.

use std::cell::Cell;

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Sel};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, Message, define_class, msg_send};
use objc2_app_kit::{
    NSBox, NSBoxType, NSButton, NSColor, NSEvent, NSFont, NSImage, NSImageScaling,
    NSImageSymbolConfiguration, NSImageView, NSLayoutAttribute, NSLayoutConstraintOrientation,
    NSLineBreakMode, NSMenu, NSResponder, NSStackView, NSStackViewDistribution, NSStackViewGravity,
    NSTextField, NSTitlePosition, NSUserInterfaceLayoutOrientation, NSView,
};
use objc2_foundation::{NSArray, NSObject, NSPoint, NSRect, NSSize, NSString};

use super::cards::Segment;
use super::controller::CenterController;

/// Which of the controller's things a [`Pick`] stands for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    /// The sidebar's Machines item: the whole library, nothing selected.
    All,
    /// The VM at this index of the rows on screen.
    Vm(usize),
}

pub struct PickIvars {
    controller: Retained<CenterController>,
    target: Cell<Target>,
}

define_class!(
    // SAFETY: NSBox has no subclassing requirements; Pick does not implement Drop; the
    // overridden methods' signatures match NSView's.
    #[unsafe(super(NSBox, NSView, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "LiminaMachinePick"]
    #[ivars = PickIvars]
    pub struct Pick;

    impl Pick {
        // One click selects, two open: the Finder's grammar for things in a window.
        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            let iv = self.ivars();
            iv.controller.picked(iv.target.get(), event.clickCount() >= 2);
        }

        // A click in an inactive window selects too, rather than only activating it.
        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> bool {
            true
        }

        #[unsafe(method_id(menuForEvent:))]
        fn menu_for_event(&self, _event: &NSEvent) -> Option<Retained<NSMenu>> {
            match self.ivars().target.get() {
                Target::Vm(i) => self.ivars().controller.card_menu(i),
                Target::All => None,
            }
        }
    }
);

impl Pick {
    /// A rounded box around `content` that reports clicks on itself to `controller`.
    pub fn new(
        mtm: MainThreadMarker,
        controller: &CenterController,
        target: Target,
        content: &NSView,
        margins: f64,
    ) -> Retained<Pick> {
        let this = Pick::alloc(mtm).set_ivars(PickIvars {
            controller: controller.retain(),
            target: Cell::new(target),
        });
        // SAFETY: NSBox's designated initializer.
        let this: Retained<Pick> = unsafe {
            msg_send![super(this), initWithFrame: NSRect::new(NSPoint::ZERO, NSSize::new(100.0, 40.0))]
        };
        hold(&this, content, margins, margins);
        this
    }
}

/// Make `b` a plain custom box around `content`, inset by the margins. The content is pinned by
/// constraints: a stack view does not take the frame `setContentView` would give it, and left
/// unconstrained it collapses or overlaps its neighbours.
pub fn hold(b: &NSBox, content: &NSView, dx: f64, dy: f64) {
    b.setBoxType(NSBoxType::Custom);
    b.setTitlePosition(NSTitlePosition::NoTitle);
    b.setContentViewMargins(NSSize::new(0.0, 0.0));
    let Some(inside) = b.contentView() else {
        return;
    };
    content.setTranslatesAutoresizingMaskIntoConstraints(false);
    inside.addSubview(content);
    content
        .leadingAnchor()
        .constraintEqualToAnchor_constant(&inside.leadingAnchor(), dx)
        .setActive(true);
    content
        .trailingAnchor()
        .constraintEqualToAnchor_constant(&inside.trailingAnchor(), -dx)
        .setActive(true);
    content
        .topAnchor()
        .constraintEqualToAnchor_constant(&inside.topAnchor(), dy)
        .setActive(true);
    content
        .bottomAnchor()
        .constraintEqualToAnchor_constant(&inside.bottomAnchor(), -dy)
        .setActive(true);
}

/// How a card or a sidebar row looks when selected and when not.
/// A card's box, and its selection ring. The ring is the layer's border, drawn over the box's
/// own: a box inset its content by its border's width, so a thicker border for the selection
/// moved everything in the card by a point.
pub fn style_card(card: &NSBox, selected: bool) {
    card.setCornerRadius(10.0);
    card.setFillColor(&NSColor::controlBackgroundColor());
    card.setBorderColor(&NSColor::separatorColor());
    card.setBorderWidth(1.0);
    card.setWantsLayer(true);
    if let Some(layer) = card.layer() {
        layer.setCornerRadius(10.0);
        layer.setBorderWidth(if selected { 2.0 } else { 0.0 });
        layer.setBorderColor(Some(&NSColor::controlAccentColor().CGColor()));
    }
}

pub fn style_sidebar_row(row: &NSBox, selected: bool) {
    row.setCornerRadius(6.0);
    row.setBorderWidth(0.0);
    let fill = if selected {
        NSColor::quaternaryLabelColor()
    } else {
        NSColor::clearColor()
    };
    row.setFillColor(&fill);
}

/// The colour a VM is drawn in (its thumbnail tint, its share of the memory bar), steady for its
/// name.
pub fn tint(name: &str) -> Retained<NSColor> {
    let palette = [
        NSColor::systemBlueColor,
        NSColor::systemOrangeColor,
        NSColor::systemGreenColor,
        NSColor::systemPurpleColor,
        NSColor::systemPinkColor,
        NSColor::systemTealColor,
        NSColor::systemIndigoColor,
        NSColor::systemYellowColor,
    ];
    let h = name
        .bytes()
        .fold(0usize, |h, b| h.wrapping_mul(31).wrapping_add(b as usize));
    palette[h % palette.len()]()
}

pub fn label(mtm: MainThreadMarker, text: &str, size: f64, bold: bool) -> Retained<NSTextField> {
    let l = NSTextField::labelWithString(&NSString::from_str(text), mtm);
    let font = if bold {
        NSFont::boldSystemFontOfSize(size)
    } else {
        NSFont::systemFontOfSize(size)
    };
    l.setFont(Some(&font));
    l.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
    // Long names and lines give way before the window grows.
    l.setContentCompressionResistancePriority_forOrientation(
        250.0,
        NSLayoutConstraintOrientation::Horizontal,
    );
    l
}

pub fn secondary(mtm: MainThreadMarker, text: &str, size: f64) -> Retained<NSTextField> {
    let l = label(mtm, text, size, false);
    l.setTextColor(Some(&NSColor::secondaryLabelColor()));
    l
}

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

/// A stack whose children share its width equally (a row of cards).
pub fn equal_row(mtm: MainThreadMarker, spacing: f64, views: &[&NSView]) -> Retained<NSStackView> {
    let s = stack(mtm, false, spacing, views);
    s.setAlignment(NSLayoutAttribute::Top);
    s.setDistribution(NSStackViewDistribution::FillEqually);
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

pub fn spacer(mtm: MainThreadMarker) -> Retained<NSView> {
    let v = NSView::new(mtm);
    v.setContentHuggingPriority_forOrientation(1.0, NSLayoutConstraintOrientation::Horizontal);
    v
}

/// An SF Symbol, at `size` points, or `None` if this macOS has no such symbol.
pub fn symbol(name: &str, size: f64) -> Option<Retained<NSImage>> {
    let img = NSImage::imageWithSystemSymbolName_accessibilityDescription(
        &NSString::from_str(name),
        None,
    )?;
    // SAFETY: an AppKit constant.
    let weight = unsafe { objc2_app_kit::NSFontWeightLight };
    img.imageWithSymbolConfiguration(
        &NSImageSymbolConfiguration::configurationWithPointSize_weight(size, weight),
    )
}

/// A button wired to the controller, carrying the VM's index in its tag.
pub fn button(
    mtm: MainThreadMarker,
    target: &AnyObject,
    title: &str,
    action: Sel,
    tag: isize,
) -> Retained<NSButton> {
    // SAFETY: standard target/action wiring; the controller outlives its window.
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

/// A borderless icon button.
pub fn icon_button(
    mtm: MainThreadMarker,
    target: &AnyObject,
    symbol_name: &str,
    tip: &str,
    action: Sel,
    tag: isize,
) -> Retained<NSButton> {
    let b = button(mtm, target, "", action, tag);
    if let Some(img) = NSImage::imageWithSystemSymbolName_accessibilityDescription(
        &NSString::from_str(symbol_name),
        Some(&NSString::from_str(tip)),
    ) {
        b.setImage(Some(&img));
    } else {
        b.setTitle(&NSString::from_str(tip));
    }
    b.setBordered(false);
    b.setToolTip(Some(&NSString::from_str(tip)));
    b
}

/// The card's picture: the machine's frame on black, or a tile in its colour with a display or
/// server symbol. Returns the tile and, with a frame, the image view to renew it in.
pub fn thumbnail(
    mtm: MainThreadMarker,
    name: &str,
    frame: Option<&NSImage>,
    windowed: bool,
) -> (Retained<NSView>, Option<Retained<NSImageView>>) {
    let tile = NSBox::new(mtm);
    tile.setBoxType(NSBoxType::Custom);
    tile.setTitlePosition(NSTitlePosition::NoTitle);
    tile.setCornerRadius(7.0);
    tile.setBorderWidth(0.0);
    tile.setContentViewMargins(NSSize::new(0.0, 0.0));
    fixed_size(&tile, 128.0, 80.0);
    let mut shown = None;
    let view = match frame {
        Some(img) => {
            tile.setFillColor(&NSColor::blackColor());
            let v = NSImageView::imageViewWithImage(img, mtm);
            v.setImageScaling(NSImageScaling::ScaleProportionallyUpOrDown);
            shown = Some(v.clone());
            v
        }
        None => {
            tile.setFillColor(&tint(name).colorWithAlphaComponent(0.28));
            let img =
                symbol(if windowed { "display" } else { "server.rack" }, 30.0).unwrap_or_default();
            let v = NSImageView::imageViewWithImage(&img, mtm);
            v.setContentTintColor(Some(&NSColor::secondaryLabelColor()));
            v
        }
    };
    tile.setContentView(Some(&view));
    (Retained::into_super(tile), shown)
}

/// One of the card's figures: the value large, what it is underneath. Returns the value label,
/// which the controller updates in place.
pub fn figure(
    mtm: MainThreadMarker,
    value: &str,
    caption: &str,
) -> (Retained<NSView>, Retained<NSTextField>) {
    let v = label(mtm, value, 15.0, true);
    let c = secondary(mtm, caption, 11.0);
    let s = stack(mtm, true, 1.0, &[&v, &c]);
    (Retained::into_super(s), v)
}

/// The Mac memory bar: each segment as wide as its share, coloured as the VM it is, the free
/// part as the bar's own ground; a legend underneath.
pub fn memory_bar(
    mtm: MainThreadMarker,
    segments: &[Segment],
    names: &[String],
) -> Retained<NSView> {
    let colour = |s: &Segment, last: bool| -> Retained<NSColor> {
        match s.vm {
            Some(i) => tint(names.get(i).map_or("", String::as_str)),
            None if last => NSColor::quaternarySystemFillColor(),
            None => NSColor::systemGrayColor(),
        }
    };
    let ground = NSBox::new(mtm);
    ground.setBoxType(NSBoxType::Custom);
    ground.setTitlePosition(NSTitlePosition::NoTitle);
    ground.setBorderWidth(0.0);
    ground.setCornerRadius(4.0);
    ground.setFillColor(&NSColor::quaternarySystemFillColor());
    ground.setContentViewMargins(NSSize::new(0.0, 0.0));
    ground.setTranslatesAutoresizingMaskIntoConstraints(false);
    ground
        .heightAnchor()
        .constraintEqualToConstant(12.0)
        .setActive(true);
    let bar = stack(mtm, false, 1.0, &[]);
    bar.setTranslatesAutoresizingMaskIntoConstraints(false);
    ground.addSubview(&bar);
    bar.leadingAnchor()
        .constraintEqualToAnchor(&ground.leadingAnchor())
        .setActive(true);
    bar.topAnchor()
        .constraintEqualToAnchor(&ground.topAnchor())
        .setActive(true);
    bar.bottomAnchor()
        .constraintEqualToAnchor(&ground.bottomAnchor())
        .setActive(true);

    let legend = stack(mtm, false, 16.0, &[]);
    let n = segments.len();
    for (k, s) in segments.iter().enumerate() {
        let last = k + 1 == n;
        if !last && s.share >= 0.004 {
            let piece = NSBox::new(mtm);
            piece.setBoxType(NSBoxType::Custom);
            piece.setTitlePosition(NSTitlePosition::NoTitle);
            piece.setBorderWidth(0.0);
            piece.setCornerRadius(3.0);
            piece.setFillColor(&colour(s, last));
            piece.setTranslatesAutoresizingMaskIntoConstraints(false);
            bar.addView_inGravity(&piece, NSStackViewGravity::Leading);
            piece
                .widthAnchor()
                .constraintEqualToAnchor_multiplier(&ground.widthAnchor(), s.share)
                .setActive(true);
            piece
                .heightAnchor()
                .constraintEqualToAnchor(&ground.heightAnchor())
                .setActive(true);
        }
        let swatch = label(mtm, "■", 11.0, false);
        swatch.setTextColor(Some(&colour(s, last)));
        let value = label(mtm, &s.label, 12.0, true);
        let caption = secondary(mtm, &s.caption, 12.0);
        let item = stack(mtm, false, 4.0, &[&swatch, &value, &caption]);
        legend.addView_inGravity(&item, NSStackViewGravity::Leading);
    }
    legend.setDistribution(NSStackViewDistribution::Fill);
    legend.addView_inGravity(&spacer(mtm), NSStackViewGravity::Leading);
    let all = stack(mtm, true, 8.0, &[&ground, &legend]);
    same_width(&legend, &all, 0.0);
    same_width(&ground, &all, 0.0);
    Retained::into_super(all)
}
