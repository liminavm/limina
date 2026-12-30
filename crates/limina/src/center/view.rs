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
    NSBox, NSBoxType, NSButton, NSClipView, NSColor, NSEvent, NSFont, NSImage, NSImageScaling,
    NSImageSymbolConfiguration, NSImageView, NSLayoutAttribute, NSLayoutConstraintOrientation,
    NSLineBreakMode, NSMenu, NSResponder, NSStackView, NSStackViewDistribution, NSStackViewGravity,
    NSTextField, NSTitlePosition, NSUserInterfaceLayoutOrientation, NSView,
};
use objc2_foundation::{NSArray, NSEdgeInsets, NSObject, NSPoint, NSRect, NSSize, NSString};

use super::cards::Segment;
use super::controller::CenterController;

/// Which of the controller's things a [`Pick`] stands for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    /// The sidebar's Machines item: the whole library, nothing selected.
    All,
    /// The sidebar's Resources item.
    Resources,
    /// The VM at this index of the rows on screen, as a card or a list row.
    Vm(usize),
    /// The same, from the sidebar's machine list: a click shows its details.
    Details(usize),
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
                Target::Vm(i) | Target::Details(i) => self.ivars().controller.card_menu(i),
                Target::All | Target::Resources => None,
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

/// The border of a card's box, which its content is laid out inside of.
const CARD_BORDER: f64 = 1.0;

/// The width of what a card `width` points wide [`hold`]s `dx` from its edges.
pub fn inside_card(width: f64, dx: f64) -> f64 {
    (width - 2.0 * (dx + CARD_BORDER)).floor()
}

/// A card's box, and its selection ring. The ring is the layer's border, drawn over the box's
/// own: a box inset its content by its border's width, so a thicker border for the selection
/// moved everything in the card by a point.
pub fn style_card(card: &NSBox, selected: bool) {
    card.setCornerRadius(10.0);
    card.setFillColor(&NSColor::controlBackgroundColor());
    card.setBorderColor(&NSColor::separatorColor());
    card.setBorderWidth(CARD_BORDER);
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

/// A list row: a tint of the accent when selected, as a selected row in a source list.
pub fn style_list_row(row: &NSBox, selected: bool) {
    row.setCornerRadius(6.0);
    row.setBorderWidth(0.0);
    let fill = if selected {
        NSColor::controlAccentColor().colorWithAlphaComponent(0.18)
    } else {
        NSColor::clearColor()
    };
    row.setFillColor(&fill);
}

/// The inset of a list row's cells inside its box, the header's included so they line up.
pub const LIST_INSET: f64 = 6.0;

/// The list's columns after the machine's name, which takes what they leave.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Col {
    State,
    Cpus,
    Memory,
    Cpu,
    Disk,
    Network,
}

impl Col {
    fn title(self) -> &'static str {
        match self {
            Col::State => "State",
            Col::Cpus => "vCPU",
            Col::Memory => "Memory held",
            Col::Cpu => "CPU",
            Col::Disk => "Disk",
            Col::Network => "Network",
        }
    }

    /// Its width, in points.
    fn width(self) -> f64 {
        match self {
            Col::State => 146.0,
            Col::Cpus => 44.0,
            Col::Memory => 116.0,
            Col::Cpu => 52.0,
            Col::Disk => 110.0,
            Col::Network => 90.0,
        }
    }
}

/// The columns at each of the list's widths ([`list_level`]): a narrow window keeps what says
/// most, the state and the memory.
fn columns(level: usize) -> &'static [Col] {
    match level {
        0 | 1 => &[Col::State, Col::Memory],
        2 => &[Col::State, Col::Cpus, Col::Memory, Col::Cpu],
        _ => &[
            Col::State,
            Col::Cpus,
            Col::Memory,
            Col::Cpu,
            Col::Disk,
            Col::Network,
        ],
    }
}

/// The "…" column, the gap between columns, and the least the name is given.
const MORE_W: f64 = 22.0;
const COLUMN_GAP: f64 = 8.0;
const NAME_MIN: f64 = 118.0;

/// Where a list row's note starts: under the machine's name, past its swatch.
const NOTE_INDENT: f64 = 17.0;

/// How many of the list's columns fit `width` points of the Machines view (its margins, the box
/// and the rows' inset included): 3 for all of them, down to 1.
pub fn list_level(width: f64, margins: f64) -> usize {
    let chrome = margins + 2.0 * 6.0 + 2.0 * LIST_INSET;
    (2..=3)
        .rev()
        .find(|&level| {
            let cols = columns(level);
            let fixed: f64 = cols.iter().map(|c| c.width()).sum::<f64>() + MORE_W;
            let gaps = COLUMN_GAP * (cols.len() + 1) as f64;
            chrome + NAME_MIN + fixed + gaps <= width
        })
        .unwrap_or(1)
}

/// What one list row says.
pub struct ListRow<'a> {
    pub name: &'a str,
    /// Its colour ([`tint`]).
    pub colour: usize,
    /// A line of its own under the row, as wide as the row: why a broken bundle cannot be read, or
    /// why a machine cannot start (`note_alert`, drawn in red as on its card).
    pub note: Option<&'a str>,
    pub note_alert: bool,
    pub dot: &'a NSColor,
    pub cpus: &'a str,
    pub held: &'a str,
    pub cpu: &'a str,
    pub disk: &'a str,
    pub network: &'a str,
}

/// A list row's views, and the ones the controller updates in place. A figure whose column is
/// not shown is still made, just not placed.
pub struct ListCells {
    pub view: Retained<NSView>,
    pub state: Retained<NSTextField>,
    /// The Memory cell (for its tooltip) and its value.
    pub held: Retained<NSView>,
    pub held_value: Retained<NSTextField>,
    pub cpu: Retained<NSTextField>,
    pub disk: Retained<NSTextField>,
}

/// `views` in a cell `width` points wide; `None` takes what the fixed cells leave.
fn cell(mtm: MainThreadMarker, views: &[&NSView], width: Option<f64>) -> Retained<NSView> {
    let c = stack(mtm, false, 6.0, views);
    c.setTranslatesAutoresizingMaskIntoConstraints(false);
    // As tall as what it holds: one left to fill the row's height put its "…" button lower.
    c.setHuggingPriority_forOrientation(750.0, NSLayoutConstraintOrientation::Vertical);
    match width {
        Some(w) => {
            // Below the window's own resize priorities: the columns never hold the window wider
            // than the user drags it. The controller drops columns at the next tick instead.
            let fixed = c.widthAnchor().constraintEqualToConstant(w);
            fixed.setPriority(490.0);
            fixed.setActive(true);
        }
        None => {
            c.setContentHuggingPriority_forOrientation(
                1.0,
                NSLayoutConstraintOrientation::Horizontal,
            );
            c.setContentCompressionResistancePriority_forOrientation(
                250.0,
                NSLayoutConstraintOrientation::Horizontal,
            );
        }
    }
    Retained::into_super(c)
}

/// The name's cell and the column cells, `make` filling each column, in one row.
fn line(
    mtm: MainThreadMarker,
    name: Retained<NSView>,
    level: usize,
    mut make: impl FnMut(Col) -> Retained<NSView>,
    more: Retained<NSView>,
) -> Retained<NSStackView> {
    let mut cells = vec![name];
    cells.extend(columns(level).iter().map(|&c| make(c)));
    cells.push(more);
    let refs: Vec<&NSView> = cells.iter().map(|v| &**v).collect();
    let line = stack(mtm, false, COLUMN_GAP, &refs);
    // The name's cell, the one with no width of its own, takes the slack, so every row's columns
    // line up with the header's.
    line.setDistribution(NSStackViewDistribution::Fill);
    line
}

/// One machine's row of the list, with the columns `level` fits.
pub fn list_row(mtm: MainThreadMarker, row: &ListRow, level: usize, more: &NSButton) -> ListCells {
    let swatch = label(mtm, "■", 11.0, false);
    swatch.setTextColor(Some(&tint(row.colour)));
    keep_whole(&swatch);
    let name = label(mtm, row.name, 13.0, true);
    let dot = label(mtm, "●", 10.0, false);
    dot.setTextColor(Some(row.dot));
    keep_whole(&dot);
    let state = secondary(mtm, "", 12.0);
    let held_value = label(mtm, row.held, 12.0, false);
    let cpu = label(mtm, row.cpu, 12.0, false);
    let disk = label(mtm, row.disk, 12.0, false);
    let held = cell(mtm, &[&held_value], Some(Col::Memory.width()));
    let cells = line(
        mtm,
        cell(mtm, &[&swatch, &name], None),
        level,
        |c| match c {
            Col::State => cell(mtm, &[&dot, &state], Some(c.width())),
            Col::Cpus => cell(mtm, &[&label(mtm, row.cpus, 12.0, false)], Some(c.width())),
            Col::Memory => held.clone(),
            Col::Cpu => cell(mtm, &[&cpu], Some(c.width())),
            Col::Disk => cell(mtm, &[&disk], Some(c.width())),
            Col::Network => cell(
                mtm,
                &[&label(mtm, row.network, 12.0, false)],
                Some(c.width()),
            ),
        },
        cell(mtm, &[more], Some(MORE_W)),
    );
    let view = stack(mtm, true, 1.0, &[&cells]);
    same_width(&cells, &view, 0.0);
    if let Some(note) = row.note {
        let n = secondary(mtm, note.lines().next().unwrap_or(note), 11.0);
        n.setToolTip(Some(&NSString::from_str(note)));
        if row.note_alert {
            n.setTextColor(Some(&NSColor::systemRedColor()));
        }
        let under = stack(mtm, false, 0.0, &[&n]);
        under.setEdgeInsets(NSEdgeInsets {
            top: 0.0,
            left: NOTE_INDENT,
            bottom: 0.0,
            right: 0.0,
        });
        view.addView_inGravity(&under, NSStackViewGravity::Leading);
        same_width(&under, &view, 0.0);
    }
    ListCells {
        view: Retained::into_super(view),
        state,
        held,
        held_value,
        cpu,
        disk,
    }
}

/// The list's column titles, lined up with [`list_row`]'s cells.
pub fn list_header(mtm: MainThreadMarker, level: usize) -> Retained<NSView> {
    let title = |t: &str| {
        let l = secondary(mtm, t, 11.0);
        l.setFont(Some(&NSFont::boldSystemFontOfSize(11.0)));
        l
    };
    let row = line(
        mtm,
        cell(mtm, &[&title("Machine")], None),
        level,
        |c| cell(mtm, &[&title(c.title())], Some(c.width())),
        cell(mtm, &[], Some(MORE_W)),
    );
    let b = NSBox::new(mtm);
    hold(&b, &row, LIST_INSET, 4.0);
    b.setBorderWidth(0.0);
    b.setFillColor(&NSColor::clearColor());
    Retained::into_super(b)
}

/// The colour a VM is drawn in (its swatch, thumbnail tint, share of the memory bar): `colour`
/// is its index in [`crate::vmlib::colour::PALETTE`], whose names these follow in order.
pub fn tint(colour: usize) -> Retained<NSColor> {
    let palette = [
        NSColor::systemBlueColor,
        NSColor::systemOrangeColor,
        NSColor::systemGreenColor,
        NSColor::systemPurpleColor,
        NSColor::systemPinkColor,
        NSColor::systemTealColor,
        NSColor::systemIndigoColor,
        NSColor::systemYellowColor,
        NSColor::systemBrownColor,
        NSColor::systemMintColor,
        NSColor::systemCyanColor,
    ];
    palette[colour % palette.len()]()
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

/// Keep `l` whole when the text beside it is too long: a [`label`] gives way to any other alike, so
/// a long name could take the space of the mark or the state next to it instead of its own.
pub fn keep_whole(l: &NSTextField) {
    l.setContentCompressionResistancePriority_forOrientation(
        260.0,
        NSLayoutConstraintOrientation::Horizontal,
    );
}

pub fn secondary(mtm: MainThreadMarker, text: &str, size: f64) -> Retained<NSTextField> {
    let l = label(mtm, text, size, false);
    l.setTextColor(Some(&NSColor::secondaryLabelColor()));
    l
}

/// Set a label's text only when it changes, so an unchanged figure costs no redraw.
pub fn set_text(label: &NSTextField, text: &str) {
    if label.stringValue().to_string() != text {
        label.setStringValue(&NSString::from_str(text));
    }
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

define_class!(
    /// A scroll view's clip view that measures from its top. AppKit keeps a clip view's origin
    /// through a resize, and measured from the bottom that keeps the bottom of the page still: a
    /// window made taller, or a page that grew, then lost its top out of view.
    // SAFETY: NSClipView has no subclassing requirements beyond its initializers'; the overridden
    // method's signature matches NSView's.
    #[unsafe(super(NSClipView, NSView, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "LiminaTopClipView"]
    pub struct TopClip;

    impl TopClip {
        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool {
            true
        }
    }
);

impl TopClip {
    pub fn new(mtm: MainThreadMarker) -> Retained<TopClip> {
        // SAFETY: NSView's plain initializer, on the main thread.
        unsafe { msg_send![TopClip::alloc(mtm), init] }
    }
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
    colour: usize,
    frame: Option<&NSImage>,
    windowed: bool,
    width: f64,
    height: f64,
) -> (Retained<NSView>, Option<Retained<NSImageView>>) {
    let tile = NSBox::new(mtm);
    tile.setBoxType(NSBoxType::Custom);
    tile.setTitlePosition(NSTitlePosition::NoTitle);
    tile.setCornerRadius(7.0);
    tile.setBorderWidth(0.0);
    tile.setContentViewMargins(NSSize::new(0.0, 0.0));
    fixed_size(&tile, width, height);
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
            tile.setFillColor(&tint(colour).colorWithAlphaComponent(0.28));
            let img = symbol(
                if windowed { "display" } else { "server.rack" },
                height * 0.375,
            )
            .unwrap_or_default();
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

/// The memory bar's free part and its swatch: the grey of "macOS and apps", thinned. The system
/// fill colours are too faint for a swatch.
fn free_colour() -> Retained<NSColor> {
    NSColor::systemGrayColor().colorWithAlphaComponent(0.4)
}

/// A borderless box of one colour.
pub fn block(mtm: MainThreadMarker, colour: &NSColor, radius: f64) -> Retained<NSBox> {
    let b = NSBox::new(mtm);
    b.setBoxType(NSBoxType::Custom);
    b.setTitlePosition(NSTitlePosition::NoTitle);
    b.setBorderWidth(0.0);
    b.setCornerRadius(radius);
    b.setFillColor(colour);
    b.setTranslatesAutoresizingMaskIntoConstraints(false);
    b
}

/// Between two items of the memory bar's legend.
pub const LEGEND_GAP: f64 = 16.0;

/// Which items stand on each line of a legend `available` points wide, each `widths` wide. An
/// item too wide for any line has one to itself.
pub fn legend_lines(widths: &[f64], available: f64) -> Vec<std::ops::Range<usize>> {
    let mut lines = Vec::new();
    let (mut from, mut taken) = (0, 0.0);
    for (i, w) in widths.iter().enumerate() {
        if i > from && taken + LEGEND_GAP + w > available {
            lines.push(from..i);
            (from, taken) = (i, *w);
        } else {
            taken += w + if i > from { LEGEND_GAP } else { 0.0 };
        }
    }
    if from < widths.len() {
        lines.push(from..widths.len());
    }
    lines
}

/// The Mac memory bar, `width` points wide: each segment as wide as its share, coloured as the VM
/// it is, the free part as the bar's own ground; a legend underneath, on as many lines as it
/// needs.
pub fn memory_bar(
    mtm: MainThreadMarker,
    segments: &[Segment],
    colours: &[usize],
    width: f64,
) -> Retained<NSView> {
    let colour = |s: &Segment, last: bool| -> Retained<NSColor> {
        match s.vm {
            Some(i) => tint(colours.get(i).copied().unwrap_or(0)),
            None if last => free_colour(),
            None => NSColor::systemGrayColor(),
        }
    };
    let ground = block(mtm, &free_colour(), 4.0);
    ground.setContentViewMargins(NSSize::new(0.0, 0.0));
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

    let mut items = Vec::new();
    let n = segments.len();
    for (k, s) in segments.iter().enumerate() {
        let last = k + 1 == n;
        if !last && s.share >= 0.004 {
            let piece = block(mtm, &colour(s, last), 3.0);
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
        // A box, not a "■": text in a translucent colour is drawn stronger than a fill, and the
        // swatch has to match the bar.
        let swatch = block(mtm, &colour(s, last), 1.0);
        fixed_size(&swatch, 8.0, 8.0);
        let value = label(mtm, &s.label, 12.0, true);
        // A name too long for a line of its own is what gives way, not its figure.
        keep_whole(&value);
        let caption = secondary(mtm, &s.caption, 12.0);
        let item = stack(mtm, false, 4.0, &[&swatch, &value, &caption]);
        items.push(item);
    }
    let all = stack(mtm, true, 4.0, &[&ground]);
    all.setCustomSpacing_afterView(8.0, &ground);
    same_width(&ground, &all, 0.0);
    let widths: Vec<f64> = items.iter().map(|i| i.fittingSize().width.ceil()).collect();
    for line in legend_lines(&widths, width) {
        let views: Vec<&NSView> = items[line].iter().map(|i| &***i).collect();
        let legend = stack(mtm, false, LEGEND_GAP, &views);
        legend.setDistribution(NSStackViewDistribution::Fill);
        legend.addView_inGravity(&spacer(mtm), NSStackViewGravity::Leading);
        // `legend_lines` fills the line to its end, so the spacer may not cost it a gap.
        if let Some(last) = views.last() {
            legend.setCustomSpacing_afterView(0.0, last);
        }
        all.addView_inGravity(&legend, NSStackViewGravity::Leading);
        same_width(&legend, &all, 0.0);
    }
    Retained::into_super(all)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Text widths measured at the list's 12 points, plus the 4 a label adds.
    #[test]
    fn the_longest_state_and_memory_fit_their_columns() {
        let dot = 12.0 + 4.0 + 6.0;
        assert!(
            Col::State.width() >= dot + 120.0 + 4.0,
            "Suspended 365 days"
        );
        assert!(Col::Memory.width() >= 106.0 + 4.0, "1012 MB of 64 GB");
    }

    /// Measured with AppKit: a 500-point box with a 1-point border, its content held 16 points
    /// from the edges, lays that out 466 wide. Two points more cut the legend's last item.
    #[test]
    fn a_cards_border_is_not_its_contents_to_use() {
        assert_eq!(inside_card(500.0, 16.0), 466.0);
        assert_eq!(inside_card(500.5, 16.0), 466.0);
    }

    /// The legend's items go on another line before any of them is cut.
    #[test]
    fn a_legend_that_does_not_fit_takes_another_line() {
        // What two running machines and a 740-point window come to.
        let widths = [147.0, 134.0, 132.0, 72.0];
        let lines = |widths: &[f64], available: f64| -> Vec<(usize, usize)> {
            legend_lines(widths, available)
                .into_iter()
                .map(|l| (l.start, l.end))
                .collect()
        };
        assert_eq!(lines(&widths, 760.0), [(0, 4)]);
        assert_eq!(lines(&widths, 533.0), [(0, 4)]);
        assert_eq!(lines(&widths, 532.0), [(0, 3), (3, 4)]);
        assert_eq!(lines(&[900.0, 50.0], 500.0), [(0, 1), (1, 2)]);
        assert_eq!(lines(&[], 500.0), []);
    }

    /// The list drops columns as the window narrows, the name always keeping its least width.
    #[test]
    fn a_narrower_list_keeps_fewer_columns() {
        // The first launch's 1000-point window, less the sidebar, shows every column.
        assert_eq!(list_level(1000.0 - 180.0, 40.0), 3);
        assert_eq!(list_level(817.0, 40.0), 2);
        assert_eq!(list_level(602.0, 40.0), 2);
        assert_eq!(list_level(601.0, 40.0), 1);
        assert_eq!(list_level(300.0, 40.0), 1);
    }
}
