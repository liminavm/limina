// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! The Resources page: the memory and the CPU every machine took of the Mac over the last five
//! minutes, hour or day, stacked in one chart each on the same time axis, and a table of the same machines. The
//! figures come from `usage`; the controller decides when the page is built, and hands it a new
//! [`Picture`] every second.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{
    AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, Message, define_class, msg_send,
};
use objc2_app_kit::{
    NSBezierPath, NSBox, NSBoxType, NSColor, NSEvent, NSFont, NSFontAttributeName,
    NSForegroundColorAttributeName, NSLayoutConstraintOrientation, NSResponder, NSShadow,
    NSStackViewDistribution, NSStackViewGravity, NSStringDrawing, NSTextAlignment, NSTextField,
    NSTrackingArea, NSTrackingAreaOptions, NSView,
};
use objc2_foundation::{
    NSDate, NSDateFormatter, NSDictionary, NSObject, NSPoint, NSRect, NSSize, NSString,
};

use super::controller::CenterController;
use super::usage::{self, COLUMN_GAP, COLUMNS, Measure, Picture, Range, TipRow};
use super::view;

/// The charts' plot starts here, right of the scale's labels, and ends this far from the edge.
const PLOT_LEFT: f64 = 48.0;
const PLOT_RIGHT: f64 = 2.0;
/// Above the plot, for half a label; below it, for the time axis.
const PLOT_TOP: f64 = 8.0;
const AXIS: f64 = 24.0;
const LABEL: f64 = 11.0;

/// A box's inset from its edge.
const INSET: f64 = 16.0;

/// What, when it changes, rebuilds the page rather than updating it.
#[derive(Clone, PartialEq)]
pub struct Shape {
    range: Range,
    /// The width inside a box: the legend breaks its lines by it, and the table drops columns.
    width: f64,
    machines: Vec<(PathBuf, String, usize)>,
}

impl Shape {
    /// The page's shape for a body `width` points wide between its margins.
    pub fn of(picture: &Picture, width: f64) -> Shape {
        Shape {
            range: picture.range,
            width: view::inside_card(width, INSET),
            machines: picture
                .machines
                .iter()
                .map(|m| (m.path.clone(), m.name.clone(), m.colour))
                .collect(),
        }
    }
}

/// The page while it is on screen.
pub struct Page {
    pub shape: Shape,
    pub view: Retained<NSView>,
    /// The rest; `None` with nothing to show.
    body: Option<Body>,
}

struct Body {
    memory: Retained<Chart>,
    cpu: Retained<Chart>,
    memory_line: Retained<NSTextField>,
    cpu_line: Retained<NSTextField>,
    /// The table's cells that are shown, a row per machine, each with its column.
    cells: Vec<Vec<(usize, Retained<NSTextField>)>>,
    tip: Retained<Tip>,
    /// Which chart the pointer is on, and the time it points at.
    pointed: Cell<Option<(Measure, i64)>>,
    picture: RefCell<Rc<Picture>>,
}

impl Page {
    /// Show `picture`, of the shape the page was built for.
    pub fn update(&self, picture: &Rc<Picture>) {
        let Some(b) = &self.body else {
            return;
        };
        view::set_text(&b.memory_line, &picture.memory_line());
        view::set_text(&b.cpu_line, &picture.cpu_line());
        for (cells, m) in b.cells.iter().zip(&picture.machines) {
            let figures = usage::table_row(m);
            for (column, cell) in cells {
                view::set_text(cell, &figures[*column]);
            }
        }
        *b.picture.borrow_mut() = picture.clone();
        for chart in [&b.memory, &b.cpu] {
            chart.show(picture);
        }
        self.point(b.pointed.get());
    }

    /// The pointer is over a chart, at a time; or over neither.
    pub fn point(&self, at: Option<(Measure, i64)>) {
        let Some(b) = &self.body else {
            return;
        };
        b.pointed.set(at);
        let picture = b.picture.borrow().clone();
        let bucket = at.and_then(|(_, time)| picture.bucket_at(time));
        for chart in [&b.memory, &b.cpu] {
            chart.mark(bucket);
        }
        let (Some((measure, _)), Some(i)) = (at, bucket) else {
            b.tip.setHidden(true);
            return;
        };
        let chart = match measure {
            Measure::Memory => &b.memory,
            Measure::Cpu => &b.cpu,
        };
        let size = b
            .tip
            .say(&moment(picture.time(i), picture.range), picture.tip(i));
        // Beside the line and never under the pointer: to its right, or its left where there is
        // no room.
        let line =
            chart.convertPoint_toView(NSPoint::new(chart.x(i as f64 + 0.5), 0.0), Some(&self.view));
        let width = self.view.bounds().size.width;
        let x = if line.x + 14.0 + size.width <= width {
            line.x + 14.0
        } else {
            (line.x - 14.0 - size.width).max(0.0)
        };
        // The chart counts down from its top, the page up from its bottom.
        b.tip.setFrame(NSRect::new(
            NSPoint::new(x, line.y - 4.0 - size.height),
            size,
        ));
        b.tip.setHidden(false);
    }
}

/// Build the page for `shape`; [`Page::update`] fills it in.
pub fn build(
    mtm: MainThreadMarker,
    controller: &CenterController,
    shape: Shape,
    picture: &Rc<Picture>,
) -> Page {
    if shape.machines.is_empty() {
        let page = Page {
            shape,
            view: nothing(mtm, picture.range),
            body: None,
        };
        return page;
    }
    let chart = |measure, height| Chart::new(mtm, controller, measure, picture, height);
    let memory = chart(Measure::Memory, 150.0);
    let cpu = chart(Measure::Cpu, 110.0);

    let memory_line = view::secondary(mtm, "", 12.0);
    let cpu_line = view::secondary(mtm, "", 12.0);
    let mut upper = headed(mtm, "Memory", &memory_line, &shape);
    upper.push(Retained::into_super(memory.clone()));
    let title = view::label(mtm, "CPU", 13.0, true);
    let lower: Vec<Retained<NSView>> = vec![
        Retained::into_super(view::stack(mtm, false, 10.0, &[&title, &cpu_line])),
        Retained::into_super(cpu.clone()),
    ];
    let (table, cells) = table(mtm, &shape);

    let page = view::stack(mtm, true, 14.0, &[]);
    for views in [upper, lower, table] {
        let b = boxed(mtm, &views);
        page.addView_inGravity(&b, NSStackViewGravity::Top);
        view::same_width(&b, &page, 0.0);
    }
    // Over everything else, and placed by hand.
    let tip = Tip::new(mtm);
    page.addSubview(&tip);
    Page {
        shape,
        view: Retained::into_super(page),
        body: Some(Body {
            memory,
            cpu,
            memory_line,
            cpu_line,
            cells,
            tip,
            pointed: Cell::new(None),
            picture: RefCell::new(picture.clone()),
        }),
    }
}

/// The page before anything has run.
fn nothing(mtm: MainThreadMarker, range: Range) -> Retained<NSView> {
    let title = view::label(mtm, "Nothing to show", 15.0, true);
    let text = view::secondary(mtm, &format!("No machine ran {}.", range.in_words()), 13.0);
    let more = super::overview::wrapping(
        mtm,
        match range {
            Range::Day => {
                "Start one, and its memory and CPU appear here. They are kept while this window is \
                 closed, too."
            }
            Range::Minutes | Range::Hour => {
                "Start one, and its memory and CPU appear here, or look further back with the \
                 switch above."
            }
        },
        13.0,
    );
    more.setTextColor(Some(&NSColor::secondaryLabelColor()));
    let all = view::stack(mtm, true, 8.0, &[&title, &text, &more]);
    view::same_width(&more, &all, 0.0);
    Retained::into_super(all)
}

/// A box of the page, its views one under the other across its width.
fn boxed(mtm: MainThreadMarker, views: &[Retained<NSView>]) -> Retained<NSBox> {
    let inner = view::stack(mtm, true, 10.0, &[]);
    for v in views {
        inner.addView_inGravity(v, NSStackViewGravity::Top);
        view::same_width(v, &inner, 0.0);
    }
    let b = NSBox::new(mtm);
    view::hold(&b, &inner, INSET, 14.0);
    view::style_card(&b, false);
    b
}

/// A heading with a line beside it and the machines' legend: at the end of the same line when
/// both fit, else on lines of its own.
fn headed(
    mtm: MainThreadMarker,
    title: &str,
    line: &NSTextField,
    shape: &Shape,
) -> Vec<Retained<NSView>> {
    /// The longest the line beside the heading gets ("19 GB of this Mac's 128 GB held now").
    const HEADING: f64 = 320.0;
    let title = view::label(mtm, title, 13.0, true);
    let items: Vec<Retained<NSView>> = shape
        .machines
        .iter()
        .map(|(_, name, colour)| {
            let name = view::secondary(mtm, name, 12.0);
            Retained::into_super(view::stack(
                mtm,
                false,
                5.0,
                &[&swatch(mtm, *colour), &name],
            ))
        })
        .collect();
    let widths: Vec<f64> = items.iter().map(|i| i.fittingSize().width.ceil()).collect();
    let all: f64 =
        widths.iter().sum::<f64>() + view::LEGEND_GAP * (widths.len().saturating_sub(1)) as f64;
    let row = |before: &[&NSView], items: &[Retained<NSView>], after: bool| {
        let r = view::stack(mtm, false, 10.0, before);
        r.setDistribution(NSStackViewDistribution::Fill);
        for (i, item) in items.iter().enumerate() {
            r.addView_inGravity(item, NSStackViewGravity::Leading);
            if i + 1 < items.len() {
                r.setCustomSpacing_afterView(view::LEGEND_GAP, item);
            }
        }
        if after {
            let slack = view::spacer(mtm);
            r.addView_inGravity(&slack, NSStackViewGravity::Leading);
            if let Some(last) = items.last() {
                r.setCustomSpacing_afterView(0.0, last);
            }
        }
        Retained::into_super(r)
    };
    let spacer = view::spacer(mtm);
    if HEADING + all <= shape.width {
        return vec![row(&[&title, line, &spacer], &items, false)];
    }
    let mut rows = vec![row(&[&title, line, &spacer], &[], false)];
    for l in view::legend_lines(&widths, shape.width) {
        rows.push(row(&[], &items[l], true));
    }
    rows
}

/// A machine's colour, as a small square.
fn swatch(mtm: MainThreadMarker, colour: usize) -> Retained<NSBox> {
    let s = view::block(mtm, &view::tint(colour), 2.0);
    view::fixed_size(&s, 9.0, 9.0);
    s
}

type Cells = Vec<Vec<(usize, Retained<NSTextField>)>>;

/// The table under the charts, and its cells to fill in.
fn table(mtm: MainThreadMarker, shape: &Shape) -> (Vec<Retained<NSView>>, Cells) {
    let shown = usage::columns(shape.width);
    let line = |name: &NSView, cells: &[Retained<NSTextField>]| {
        name.setContentHuggingPriority_forOrientation(
            1.0,
            NSLayoutConstraintOrientation::Horizontal,
        );
        let l = view::stack(mtm, false, COLUMN_GAP, &[name]);
        l.setDistribution(NSStackViewDistribution::Fill);
        for (cell, &c) in cells.iter().zip(shown) {
            cell.setAlignment(NSTextAlignment::Right);
            // Below the window's own resize priorities, as the machine list's columns are.
            let width = cell.widthAnchor().constraintEqualToConstant(COLUMNS[c].1);
            width.setPriority(490.0);
            width.setActive(true);
            l.addView_inGravity(cell, NSStackViewGravity::Leading);
        }
        Retained::into_super(l)
    };
    let title = view::label(mtm, "By machine", 13.0, true);
    let about = view::secondary(mtm, shape.range.words(), 12.0);
    let mut views: Vec<Retained<NSView>> = vec![Retained::into_super(view::stack(
        mtm,
        false,
        10.0,
        &[&title, &about],
    ))];
    let titles: Vec<Retained<NSTextField>> = shown
        .iter()
        .map(|&c| view::secondary(mtm, COLUMNS[c].0, 11.5))
        .collect();
    let machine = view::secondary(mtm, "Machine", 11.5);
    let first = view::stack(mtm, false, 0.0, &[&machine, &view::spacer(mtm)]);
    first.setDistribution(NSStackViewDistribution::Fill);
    views.push(line(&first, &titles));
    let mut cells = Vec::new();
    for (_, name, colour) in &shape.machines {
        let rule = NSBox::new(mtm);
        rule.setBoxType(NSBoxType::Separator);
        views.push(Retained::into_super(rule));
        let figures: Vec<Retained<NSTextField>> = shown
            .iter()
            .map(|_| {
                let l = view::label(mtm, "", 13.0, false);
                // Digits of one width, so a figure does not shiver as it changes.
                l.setFont(Some(&NSFont::monospacedDigitSystemFontOfSize_weight(
                    13.0,
                    // SAFETY: an AppKit constant.
                    unsafe { objc2_app_kit::NSFontWeightRegular },
                )));
                l
            })
            .collect();
        let label = view::label(mtm, name, 13.0, true);
        label.setToolTip(Some(&NSString::from_str(name)));
        let name = view::stack(
            mtm,
            false,
            7.0,
            &[&swatch(mtm, *colour), &label, &view::spacer(mtm)],
        );
        name.setDistribution(NSStackViewDistribution::Fill);
        views.push(line(&name, &figures));
        cells.push(shown.iter().copied().zip(figures).collect());
    }
    (views, cells)
}

thread_local! {
    /// The user's clock, to the minute and to the second.
    static CLOCKS: [Retained<NSDateFormatter>; 2] = ["jmm", "jmmss"].map(|template| {
        let f = NSDateFormatter::new();
        f.setLocalizedDateFormatFromTemplate(&NSString::from_str(template));
        f
    });
}

fn write_time(time: i64, seconds: bool) -> String {
    CLOCKS.with(|clocks| {
        clocks[usize::from(seconds)]
            .stringFromDate(&NSDate::dateWithTimeIntervalSince1970(time as f64))
            .to_string()
    })
}

/// `time` as the user's clock writes it: "15:00", "3:00 PM".
fn clock(time: i64) -> String {
    write_time(time, false)
}

/// The time of one point of the chart, as finely as the range tells them apart.
fn moment(time: i64, range: Range) -> String {
    write_time(time, range == Range::Minutes)
}

/// Seconds between local time and UTC at `time`.
fn utc_offset(time: i64) -> i64 {
    // SAFETY: localtime_r fills the zeroed tm it is given.
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&time, &mut tm);
        tm.tm_gmtoff
    }
}

/// The times in `(from, to)` that are whole multiples of `every` on a clock `offset(time)`
/// seconds ahead of UTC. Looked for a quarter of an hour (or `every`) at a time, since the
/// offset can change on the way.
fn axis_times(from: i64, to: i64, every: i64, offset: impl Fn(i64) -> i64) -> Vec<i64> {
    let step = every.min(900);
    ((from.div_euclid(step) + 1) * step..to)
        .step_by(step as usize)
        .filter(|&t| (t + offset(t)).rem_euclid(every) == 0)
        .collect()
}

/// `text` at `size` in `colour`, ready to draw, with the size it takes.
struct Text {
    text: Retained<NSString>,
    attributes: Retained<NSDictionary<NSString, AnyObject>>,
    size: NSSize,
}

impl Text {
    fn new(text: &str, font: &NSFont, colour: &NSColor) -> Text {
        // SAFETY: AppKit constants.
        let keys = unsafe { [NSFontAttributeName, NSForegroundColorAttributeName] };
        let attributes = NSDictionary::<NSString, AnyObject>::from_slices(
            &keys,
            &[font.as_ref(), colour.as_ref()],
        );
        let text = NSString::from_str(text);
        // SAFETY: each attribute has the class its key asks for.
        let size = unsafe { text.sizeWithAttributes(Some(&attributes)) };
        Text {
            text,
            attributes,
            size,
        }
    }

    /// `text` cut to fit `width`, an ellipsis for what is gone.
    fn fitting(text: &str, font: &NSFont, colour: &NSColor, width: f64) -> Text {
        let whole = Text::new(text, font, colour);
        if whole.size.width <= width {
            return whole;
        }
        let mut chars: Vec<char> = text.chars().collect();
        loop {
            chars.pop();
            let cut: String = chars.iter().collect();
            let t = Text::new(&format!("{}…", cut.trim_end()), font, colour);
            if t.size.width <= width || chars.is_empty() {
                return t;
            }
        }
    }

    fn draw(&self, x: f64, y: f64) {
        // SAFETY: as in `new`.
        unsafe {
            self.text
                .drawAtPoint_withAttributes(NSPoint::new(x, y), Some(&self.attributes));
        }
    }
}

pub struct ChartIvars {
    controller: Retained<CenterController>,
    measure: Measure,
    picture: RefCell<Rc<Picture>>,
    /// The bucket the pointer's line is drawn at.
    marked: Cell<Option<usize>>,
}

define_class!(
    // SAFETY: NSView has no subclassing requirements; Chart does not implement Drop; the
    // overridden methods' signatures match NSView's.
    #[unsafe(super(NSView, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "LiminaUsageChart"]
    #[ivars = ChartIvars]
    pub struct Chart;

    impl Chart {
        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool {
            true
        }

        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, _dirty: NSRect) {
            self.draw();
        }

        #[unsafe(method(mouseMoved:))]
        fn mouse_moved(&self, event: &NSEvent) {
            self.pointed_at(event);
        }

        #[unsafe(method(mouseEntered:))]
        fn mouse_entered(&self, event: &NSEvent) {
            self.pointed_at(event);
        }

        #[unsafe(method(mouseExited:))]
        fn mouse_exited(&self, _event: &NSEvent) {
            self.ivars().controller.pointed(None);
        }
    }
);

impl Chart {
    fn new(
        mtm: MainThreadMarker,
        controller: &CenterController,
        measure: Measure,
        picture: &Rc<Picture>,
        height: f64,
    ) -> Retained<Chart> {
        let this = Chart::alloc(mtm).set_ivars(ChartIvars {
            controller: controller.retain(),
            measure,
            picture: RefCell::new(picture.clone()),
            marked: Cell::new(None),
        });
        // SAFETY: NSView's designated initializer.
        let this: Retained<Chart> = unsafe {
            msg_send![super(this), initWithFrame: NSRect::new(NSPoint::ZERO, NSSize::new(400.0, height))]
        };
        this.setTranslatesAutoresizingMaskIntoConstraints(false);
        this.heightAnchor()
            .constraintEqualToConstant(PLOT_TOP + height + AXIS)
            .setActive(true);
        // SAFETY: the owner is the view itself, which holds the area.
        let tracking = unsafe {
            NSTrackingArea::initWithRect_options_owner_userInfo(
                NSTrackingArea::alloc(),
                NSRect::ZERO,
                NSTrackingAreaOptions::MouseMoved
                    | NSTrackingAreaOptions::MouseEnteredAndExited
                    | NSTrackingAreaOptions::ActiveInActiveApp
                    | NSTrackingAreaOptions::InVisibleRect,
                Some(&this),
                None,
            )
        };
        this.addTrackingArea(&tracking);
        // SAFETY: AppKit constants and setters on the main thread.
        unsafe {
            let _: () = msg_send![&*this, setAccessibilityElement: true];
            let _: () =
                msg_send![&*this, setAccessibilityRole: objc2_app_kit::NSAccessibilityImageRole];
        }
        this
    }

    fn show(&self, picture: &Rc<Picture>) {
        let iv = self.ivars();
        let (what, now) = match iv.measure {
            Measure::Memory => ("Memory each machine held", picture.memory_line()),
            Measure::Cpu => ("CPU each machine used", picture.cpu_line()),
        };
        let said = format!("{what} {}, stacked; {now}", picture.range.words());
        // SAFETY: a setter taking a string.
        unsafe {
            let _: () = msg_send![self, setAccessibilityLabel: &*NSString::from_str(&said)];
        }
        *iv.picture.borrow_mut() = picture.clone();
        self.setNeedsDisplay(true);
    }

    fn mark(&self, bucket: Option<usize>) {
        if self.ivars().marked.replace(bucket) != bucket {
            self.setNeedsDisplay(true);
        }
    }

    fn plot_width(&self) -> f64 {
        (self.bounds().size.width - PLOT_LEFT - PLOT_RIGHT).max(1.0)
    }

    /// Where `buckets` buckets from the start are.
    fn x(&self, buckets: f64) -> f64 {
        let n = self.ivars().picture.borrow().buckets() as f64;
        PLOT_LEFT + self.plot_width() * buckets / n
    }

    fn pointed_at(&self, event: &NSEvent) {
        let iv = self.ivars();
        let p = self.convertPoint_fromView(event.locationInWindow(), None);
        let picture = iv.picture.borrow().clone();
        let along = (p.x - PLOT_LEFT) / self.plot_width();
        let at = (0.0..1.0).contains(&along).then(|| {
            let i = (along * picture.buckets() as f64) as usize;
            (iv.measure, picture.time(i))
        });
        iv.controller.pointed(at);
    }

    fn draw(&self) {
        let iv = self.ivars();
        let picture = iv.picture.borrow().clone();
        let right = PLOT_LEFT + self.plot_width();
        let bottom = self.bounds().size.height - AXIS;
        let top = picture.top(iv.measure);
        let y = |v: f64| bottom - (bottom - PLOT_TOP) * (v / top).clamp(0.0, 1.0);
        let font = NSFont::monospacedDigitSystemFontOfSize_weight(
            LABEL,
            // SAFETY: an AppKit constant.
            unsafe { objc2_app_kit::NSFontWeightRegular },
        );
        let ink = NSColor::secondaryLabelColor();
        let across = |at: f64, colour: &NSColor| {
            colour.setFill();
            NSBezierPath::fillRect(NSRect::new(
                NSPoint::new(PLOT_LEFT, at - 0.5),
                NSSize::new(right - PLOT_LEFT, 1.0),
            ));
        };
        let faint = NSColor::separatorColor().colorWithAlphaComponent(0.07);
        for (v, label) in picture.ticks(iv.measure) {
            let at = y(v).round();
            across(at, &faint);
            let t = Text::new(&label, &font, &ink);
            t.draw(PLOT_LEFT - 8.0 - t.size.width, at - t.size.height / 2.0);
        }
        let end = picture.from + picture.buckets() as i64 * picture.range.bucket();
        for time in axis_times(picture.from, end, picture.range.label_every(), utc_offset) {
            let along = (time - picture.from) as f64 / picture.range.bucket() as f64;
            let t = Text::new(&clock(time), &font, &ink);
            let x = self.x(along) - t.size.width / 2.0;
            // One that would run out of the chart is left out.
            if x >= PLOT_LEFT - 8.0 && x + t.size.width <= right + PLOT_RIGHT {
                t.draw(x, bottom + 7.0);
            }
        }
        let ground = NSColor::controlBackgroundColor();
        for (m, machine) in picture.machines.iter().enumerate() {
            for piece in picture.band(iv.measure, m) {
                let at = |x: f64, v: f64| NSPoint::new(self.x(x), y(v));
                let outline = NSBezierPath::new();
                let seam = NSBezierPath::new();
                let mut drawing = false;
                for (k, e) in piece.iter().enumerate() {
                    let p = at(e.x, e.below);
                    if k == 0 {
                        outline.moveToPoint(p);
                    } else {
                        outline.lineToPoint(p);
                    }
                    // Only along what is thick enough to spare it: the seam would hide a machine
                    // that takes next to nothing.
                    let thick = y(e.below) - y(e.above) >= 3.0;
                    if thick && drawing {
                        seam.lineToPoint(p);
                    } else if thick {
                        seam.moveToPoint(p);
                    }
                    drawing = thick;
                }
                for e in piece.iter().rev() {
                    outline.lineToPoint(at(e.x, e.above));
                }
                outline.closePath();
                view::tint(machine.colour).setFill();
                outline.fill();
                // A hair of the ground between two machines, so that they are told apart by more
                // than their colours.
                if m > 0 {
                    ground.setStroke();
                    seam.setLineWidth(1.0);
                    seam.stroke();
                }
            }
        }
        across(bottom, &NSColor::separatorColor());
        if let Some(i) = iv.marked.get() {
            NSColor::labelColor().setFill();
            NSBezierPath::fillRect(NSRect::new(
                NSPoint::new(self.x(i as f64 + 0.5).round() - 0.5, PLOT_TOP - 4.0),
                NSSize::new(1.0, bottom - PLOT_TOP + 4.0),
            ));
        }
    }
}

/// What the pointer's box says.
#[derive(Default)]
pub struct TipIvars {
    time: RefCell<String>,
    rows: RefCell<Vec<TipRow>>,
}

/// Its sizes: the inset, a row's height, the swatch with its gap, the gap before each figure, and
/// the widest a name may be.
const TIP_INSET: f64 = 12.0;
const TIP_ROW: f64 = 19.0;
const TIP_SWATCH: f64 = 15.0;
const TIP_GAP: f64 = 16.0;
const TIP_NAME: f64 = 200.0;

define_class!(
    // SAFETY: NSView has no subclassing requirements; Tip does not implement Drop; the
    // overridden methods' signatures match NSView's.
    #[unsafe(super(NSView, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "LiminaUsageTip"]
    #[ivars = TipIvars]
    pub struct Tip;

    impl Tip {
        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool {
            true
        }

        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, _dirty: NSRect) {
            self.draw();
        }

        // It is only read: a click goes to what is under it.
        #[unsafe(method_id(hitTest:))]
        fn hit_test(&self, _point: NSPoint) -> Option<Retained<NSView>> {
            None
        }
    }
);

/// A line of the box: the machine's colour, its name, its figures.
type TipLine = (Option<usize>, Text, [Text; 2]);

/// The box laid out: its texts, and the width of the name column and of the figures'.
struct TipLayout {
    time: Text,
    rows: Vec<TipLine>,
    name: f64,
    figures: [f64; 2],
}

impl TipLayout {
    fn size(&self) -> NSSize {
        let figures = self.figures.iter().sum::<f64>()
            + TIP_GAP * self.figures.iter().filter(|w| **w > 0.0).count() as f64;
        NSSize::new(
            (2.0 * TIP_INSET + (self.name + figures).max(self.time.size.width)).ceil(),
            2.0 * 9.0 + TIP_ROW * (self.rows.len() + 1) as f64,
        )
    }
}

impl Tip {
    fn new(mtm: MainThreadMarker) -> Retained<Tip> {
        let this = Tip::alloc(mtm).set_ivars(TipIvars::default());
        // SAFETY: NSView's designated initializer.
        let this: Retained<Tip> = unsafe { msg_send![super(this), initWithFrame: NSRect::ZERO] };
        this.setHidden(true);
        let shadow = NSShadow::new();
        shadow.setShadowColor(Some(&NSColor::blackColor().colorWithAlphaComponent(0.25)));
        shadow.setShadowBlurRadius(12.0);
        shadow.setShadowOffset(NSSize::new(0.0, -4.0));
        this.setWantsLayer(true);
        this.setShadow(Some(&shadow));
        this
    }

    /// Say this, and how much room it takes.
    fn say(&self, time: &str, rows: Vec<TipRow>) -> NSSize {
        *self.ivars().time.borrow_mut() = time.into();
        *self.ivars().rows.borrow_mut() = rows;
        self.setNeedsDisplay(true);
        self.layout_text().size()
    }

    fn layout_text(&self) -> TipLayout {
        let iv = self.ivars();
        let ink = NSColor::labelColor();
        let plain = NSFont::monospacedDigitSystemFontOfSize_weight(
            12.0,
            // SAFETY: an AppKit constant.
            unsafe { objc2_app_kit::NSFontWeightRegular },
        );
        let bold = NSFont::boldSystemFontOfSize(12.0);
        let rows: Vec<_> = iv
            .rows
            .borrow()
            .iter()
            .map(|r| {
                (
                    r.colour,
                    Text::fitting(&r.name, &plain, &ink, TIP_NAME),
                    r.figures.each_ref().map(|f| Text::new(f, &plain, &ink)),
                )
            })
            .collect();
        let widest = |w: &dyn Fn(&TipLine) -> f64| rows.iter().map(w).fold(0.0, f64::max);
        TipLayout {
            time: Text::new(&iv.time.borrow(), &bold, &ink),
            name: widest(&|r| r.1.size.width + if r.0.is_some() { TIP_SWATCH } else { 0.0 }),
            figures: [
                widest(&|r| r.2[0].size.width),
                widest(&|r| r.2[1].size.width),
            ],
            rows,
        }
    }

    fn draw(&self) {
        let bounds = self.bounds();
        let inside = NSRect::new(
            NSPoint::new(0.5, 0.5),
            NSSize::new(bounds.size.width - 1.0, bounds.size.height - 1.0),
        );
        let ground = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(inside, 9.0, 9.0);
        NSColor::windowBackgroundColor().setFill();
        ground.fill();
        NSColor::separatorColor().setStroke();
        ground.stroke();
        let l = self.layout_text();
        l.time
            .draw(TIP_INSET, 9.0 + (TIP_ROW - l.time.size.height) / 2.0);
        for (k, (colour, name, figures)) in l.rows.iter().enumerate() {
            let y = 9.0 + TIP_ROW * (k + 1) as f64;
            let mid = |t: &Text| y + (TIP_ROW - t.size.height) / 2.0;
            let mut x = TIP_INSET;
            match colour {
                Some(c) => {
                    view::tint(*c).setFill();
                    let square = NSRect::new(
                        NSPoint::new(x, y + (TIP_ROW - 9.0) / 2.0),
                        NSSize::new(9.0, 9.0),
                    );
                    NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(square, 2.0, 2.0)
                        .fill();
                    x += TIP_SWATCH;
                }
                // All the machines together: a line sets it off from them.
                None if k > 0 => {
                    NSColor::separatorColor().setFill();
                    NSBezierPath::fillRect(NSRect::new(
                        NSPoint::new(TIP_INSET, y),
                        NSSize::new(bounds.size.width - 2.0 * TIP_INSET, 1.0),
                    ));
                }
                None => {}
            }
            name.draw(x, mid(name));
            let mut end = TIP_INSET + l.name;
            for (f, width) in figures.iter().zip(l.figures) {
                end += TIP_GAP + width;
                f.draw(end - f.size.width, mid(f));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Labels stand at whole hours of the user's clock, whatever its distance from UTC, and
    /// across a change of it.
    #[test]
    fn the_time_axis_is_labelled_at_round_local_hours() {
        const H: i64 = 3600;
        let day = 20_000 * 24 * H;
        let india = axis_times(day, day + 24 * H, 3 * H, |_| 5 * H + 1800);
        assert_eq!(india.len(), 8);
        assert_eq!((india[0] + 5 * H + 1800) % (3 * H), 0);
        let hour = axis_times(day + 1, day + H, 600, |_| -3 * H);
        assert_eq!(hour, [600, 1200, 1800, 2400, 3000].map(|s| day + s));
        // The clock goes forward an hour at noon: the labels after it stand an hour closer.
        let summer = axis_times(day, day + 24 * H, 3 * H, |t| {
            if t >= day + 12 * H { H } else { 0 }
        });
        assert_eq!(summer[..4], [3, 6, 9, 14].map(|h| day + h * H));
    }
}
