// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! A machine's details page, Overview: its picture, name and state with the buttons for what it
//! can do now, then its memory, CPU, configuration, disks and SSH. What it says is worked out
//! here, AppKit-free and tested; [`build`] draws it, and the controller decides when to build it
//! and updates its figures in place.

use std::path::PathBuf;

use objc2::MainThreadMarker;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2_app_kit::{
    NSBox, NSButton, NSColor, NSFont, NSImage, NSImageView, NSLayoutAttribute,
    NSLayoutConstraintOrientation, NSLineBreakMode, NSStackView, NSStackViewDistribution,
    NSStackViewGravity, NSTextField, NSUnderlineStyle, NSView,
};
use objc2_foundation::{
    NSAttributedString, NSDictionary, NSMutableAttributedString, NSNumber, NSString,
};

use super::cards::{self, Phase};
use super::model::{Network, VmRow};
use super::trouble::{Excerpt, Trouble};
use super::view;

/// The title of the button that copies why a machine cannot be read.
pub const COPY_ERROR: &str = "Copy Error";

/// The memory section's three figures, each a value and what it is.
pub fn memory_figures(row: &VmRow) -> [(String, &'static str); 3] {
    let dash = || "—".to_string();
    let usage = row.usage.filter(|_| row.state.is_up());
    let held = usage.map_or_else(dash, |u| cards::mib(u.held_mib));
    let in_use = usage
        .and_then(|u| u.in_use_mib)
        .map_or_else(dash, cards::mib);
    let max = if row.mem_max_mib > 0 {
        cards::mib(row.mem_max_mib)
    } else {
        dash()
    };
    [
        (held, "held on the Mac"),
        (in_use, "in use by Linux"),
        (max, "the most it can take"),
    ]
}

/// The line under the memory figures: what they mean for a machine in this state.
pub fn memory_note(row: &VmRow, phase: Phase) -> String {
    let max = (row.mem_max_mib > 0).then(|| cards::mib(row.mem_max_mib));
    match phase {
        Phase::Running | Phase::Paused | Phase::Stopping => match row.usage {
            None => "Waiting for the machine to report its memory.".into(),
            Some(u) if u.in_use_mib.is_none() => {
                "What macOS bills this machine. Linux has not said what it uses yet.".into()
            }
            Some(_) => "What macOS bills this machine, and what Linux says it uses of it.".into(),
        },
        Phase::Parked | Phase::Suspended => match max {
            Some(m) => format!("Suspended, it holds no memory. It takes up to {m} when resumed."),
            None => "Suspended, it holds no memory.".into(),
        },
        Phase::Stopped => "Stopped, it holds no memory.".into(),
        Phase::Busy | Phase::Broken => String::new(),
    }
}

/// The CPU section's figure and the line under it.
pub fn cpu_figure(row: &VmRow) -> (String, String) {
    let value = match row.usage {
        Some(u) if row.state.is_up() => cards::percent(u.cpu_permille),
        _ => "—".into(),
    };
    let vcpus = if row.cpus == 1 {
        "1 vCPU".to_string()
    } else {
        format!("{} vCPUs", row.cpus)
    };
    (value, format!("of the Mac · {vcpus}"))
}

/// The configuration section: what the machine is, a row each.
pub fn configuration(row: &VmRow) -> Vec<(&'static str, String)> {
    let mut rows = vec![(
        "Processors",
        if row.cpus == 1 {
            "1 vCPU".to_string()
        } else {
            format!("{} vCPU", row.cpus)
        },
    )];
    if row.mem_max_mib > 0 {
        rows.push(("Memory", format!("up to {}", cards::mib(row.mem_max_mib))));
    }
    rows.push((
        "Display",
        if row.windowed { "Window" } else { "Headless" }.into(),
    ));
    rows.push(("Disk", disk_value(row)));
    rows.push((
        "Network",
        match &row.network {
            Network::None => "None".into(),
            other => cards::network_word(other),
        },
    ));
    rows.push(("Microphone", if row.mic { "On" } else { "Off" }.into()));
    rows
}

/// The shared folders section: a folder and what the machine may do in it, a row each.
pub fn share_rows(row: &VmRow) -> Vec<(String, &'static str)> {
    row.shares
        .iter()
        .map(|(path, ro)| {
            let mode = if *ro { "Read only" } else { "Read and write" };
            (crate::vmlib::approval::shown(path), mode)
        })
        .collect()
}

/// "41 GB of 64 GB": what the disks take on the Mac, of what they can grow to.
pub fn disk_value(row: &VmRow) -> String {
    match (row.disk_used, row.disk_capacity) {
        (_, 0) if row.disk_used == 0 => "—".into(),
        (used, 0) => cards::bytes(used),
        (used, cap) => format!("{} of {}", cards::bytes(used), cards::bytes(cap)),
    }
}

/// The disks section: one line per disk or CD, as the library describes them.
pub fn disk_lines(row: &VmRow) -> Vec<String> {
    row.disks
        .split(" · ")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect()
}

/// How the SSH section reads.
#[derive(Debug, PartialEq, Eq)]
pub enum Ssh {
    /// A command to copy, on a button that copies it.
    Command(String),
    /// What stands in for one: a port still to come, an address still to be leased.
    Note(String),
    /// The NIC would not start, and why: said in red.
    Failed(String),
    /// No network, so no SSH.
    None,
}

pub fn ssh(row: &VmRow) -> Ssh {
    match row.ssh.as_deref() {
        Some(s) if s.starts_with("ssh ") => Ssh::Command(s.into()),
        Some(s) if s.starts_with("network failed") => Ssh::Failed(s.into()),
        Some("ssh: port assigned at start") => {
            Ssh::Note("Its SSH port is picked when it starts.".into())
        }
        Some("ssh: port not yet known") => Ssh::Note("Waiting for its SSH port.".into()),
        Some(s) => {
            let mut chars = s.chars();
            let first = chars.next().map(|c| c.to_uppercase().to_string());
            Ssh::Note(format!("{}{}.", first.unwrap_or_default(), chars.as_str()))
        }
        None => Ssh::None,
    }
}

/// The parts of the Overview the controller updates in place between rebuilds.
pub struct OverviewRefs {
    /// The machine's index in the rows.
    pub index: usize,
    pub state: Retained<NSTextField>,
    pub memory: [Retained<NSTextField>; 3],
    pub memory_note: Retained<NSTextField>,
    pub cpu: Retained<NSTextField>,
    pub disk: Option<Retained<NSTextField>>,
    /// A running machine's live picture, renewed in place as new ones arrive.
    pub picture: Option<(Retained<NSImageView>, PathBuf)>,
}

/// What the controller hands [`build`]: the parts that depend on its own state.
pub struct Parts<'a> {
    pub index: usize,
    pub phase: Phase,
    pub frame: Option<&'a NSImage>,
    /// The header's buttons, in order: the main one first.
    pub buttons: Vec<Retained<NSButton>>,
    /// Sections abreast: 2 in a wide window, else 1.
    pub columns: usize,
    /// The library folder, as the sidebar writes it.
    pub location: String,
}

/// The Overview of `row`.
pub fn build(
    mtm: MainThreadMarker,
    target: &AnyObject,
    row: &VmRow,
    parts: Parts<'_>,
) -> (Retained<NSView>, OverviewRefs) {
    // Header: picture, name, state, what is wrong, the buttons.
    let (picture, shown) =
        view::thumbnail(mtm, row.colour, parts.frame, row.windowed, 176.0, 110.0);
    let live = shown
        .filter(|_| row.state.has_guest())
        .zip(row.thumbnail.clone());
    let swatch = view::label(mtm, "■", 16.0, false);
    swatch.setTextColor(Some(&view::tint(row.colour)));
    let name = view::label(mtm, &row.name, 20.0, true);
    let title = view::stack(mtm, false, 8.0, &[&swatch, &name]);
    let state = view::secondary(mtm, "", 13.0);
    let head = view::stack(mtm, true, 6.0, &[&title, &state]);
    if let Some(t) = &cards::blocked_line(row) {
        let l = wrapping(mtm, t, 12.5);
        l.setTextColor(Some(&NSColor::systemRedColor()));
        head.addView_inGravity(&l, NSStackViewGravity::Top);
        view::same_width(&l, &head, 0.0);
    }
    let buttons: Vec<&NSView> = parts.buttons.iter().map(|b| &****b).collect();
    let row_of_buttons = view::stack(mtm, false, 8.0, &buttons);
    head.addView_inGravity(&row_of_buttons, NSStackViewGravity::Top);
    head.setCustomSpacing_afterView(12.0, &state);
    let header = view::stack(mtm, false, 16.0, &[&picture, &head]);
    header.setAlignment(NSLayoutAttribute::Top);
    head.setContentHuggingPriority_forOrientation(1.0, NSLayoutConstraintOrientation::Horizontal);

    let page = view::stack(mtm, true, 16.0, &[&header]);
    view::same_width(&header, &page, 0.0);

    // Memory.
    let figures = memory_figures(row);
    let mut values = Vec::new();
    let mut figure_views: Vec<Retained<NSView>> = Vec::new();
    for (value, caption) in &figures {
        let v = view::label(mtm, value, 20.0, true);
        let c = view::secondary(mtm, caption, 11.5);
        figure_views.push(Retained::into_super(view::stack(mtm, true, 1.0, &[&v, &c])));
        values.push(v);
    }
    let refs: Vec<&NSView> = figure_views.iter().map(|v| &**v).collect();
    let numbers = view::stack(mtm, false, 22.0, &refs);
    numbers.setAlignment(NSLayoutAttribute::Top);
    let memory_note = wrapping(mtm, &memory_note(row, parts.phase), 11.5);
    memory_note.setTextColor(Some(&NSColor::secondaryLabelColor()));
    let memory = section(mtm, "Memory", &[&numbers, &memory_note]);

    // CPU.
    let (cpu_value, cpu_caption) = cpu_figure(row);
    let cpu = view::label(mtm, &cpu_value, 20.0, true);
    let cpu_line = view::stack(
        mtm,
        false,
        8.0,
        &[&cpu, &view::secondary(mtm, &cpu_caption, 11.5)],
    );
    cpu_line.setAlignment(NSLayoutAttribute::FirstBaseline);
    let cpu_box = section(mtm, "CPU", &[&cpu_line]);

    // Configuration, with where the machine lives.
    let mut disk = None;
    let mut kv: Vec<Retained<NSView>> = Vec::new();
    if !row.broken {
        for (k, v) in configuration(row) {
            let (line, value) = pair(mtm, k, &v);
            if k == "Disk" {
                disk = Some(value);
            }
            kv.push(line);
        }
    }
    let (location, value) = pair(mtm, "Location", &parts.location);
    value.setLineBreakMode(NSLineBreakMode::ByTruncatingMiddle);
    value.setToolTip(Some(&NSString::from_str(
        &row.bundle.path.display().to_string(),
    )));
    kv.push(location);
    let kv_refs: Vec<&NSView> = kv.iter().map(|v| &**v).collect();
    let config = section(mtm, "Configuration", &kv_refs);

    let mut left: Vec<Retained<NSBox>> = Vec::new();
    let mut right: Vec<Retained<NSBox>> = Vec::new();
    if !row.broken {
        left.push(memory);
        left.push(cpu_box);
    }
    if let Some(t) = &row.trouble {
        let views = trouble(mtm, target, t, parts.index as isize);
        let refs: Vec<&NSView> = views.iter().map(|v| &**v).collect();
        right.push(section(mtm, "What is wrong", &refs));
    }
    right.push(config);

    if !row.broken {
        // Disks.
        let lines: Vec<Retained<NSTextField>> = disk_lines(row)
            .iter()
            .map(|d| view::label(mtm, d, 12.5, false))
            .collect();
        let none = view::secondary(mtm, "No disks", 12.5);
        let line_refs: Vec<&NSView> = if lines.is_empty() {
            vec![&**none]
        } else {
            lines.iter().map(|l| &****l).collect()
        };
        right.push(section(mtm, "Disks", &line_refs));

        // Shared folders.
        let mut lines: Vec<Retained<NSView>> = Vec::new();
        for (path, mode) in share_rows(row) {
            let p = view::label(mtm, &path, 12.5, false);
            p.setLineBreakMode(NSLineBreakMode::ByTruncatingMiddle);
            p.setToolTip(Some(&NSString::from_str(&path)));
            let m = view::secondary(mtm, mode, 12.5);
            view::keep_whole(&m);
            let line = view::stack(mtm, false, 12.0, &[&p, &view::spacer(mtm), &m]);
            line.setDistribution(NSStackViewDistribution::Fill);
            lines.push(Retained::into_super(line));
        }
        if lines.is_empty() {
            let none = view::secondary(mtm, "None", 12.5);
            lines.push(Retained::into_super(Retained::into_super(none)));
        }
        let refs: Vec<&NSView> = lines.iter().map(|l| &**l).collect();
        right.push(section(mtm, "Shared folders", &refs));

        // SSH.
        let body: Retained<NSView> = match ssh(row) {
            Ssh::Command(cmd) => {
                let b = view::button(
                    mtm,
                    target,
                    &cmd,
                    objc2::sel!(copySshClicked:),
                    parts.index as isize,
                );
                b.setToolTip(Some(&NSString::from_str("Copy the SSH command")));
                b.setFont(Some(&NSFont::monospacedSystemFontOfSize_weight(
                    12.0,
                    // SAFETY: an AppKit constant.
                    unsafe { objc2_app_kit::NSFontWeightRegular },
                )));
                // As wide as the command, at the start of the line; a click copies it.
                let hint = view::secondary(mtm, "Click to copy", 11.5);
                let line = view::stack(mtm, false, 10.0, &[&b, &hint, &view::spacer(mtm)]);
                line.setDistribution(NSStackViewDistribution::Fill);
                Retained::into_super(line)
            }
            Ssh::Note(n) => Retained::into_super(Retained::into_super(wrapping(mtm, &n, 12.5))),
            Ssh::Failed(f) => {
                let l = wrapping(mtm, &f, 12.5);
                l.setTextColor(Some(&NSColor::systemRedColor()));
                Retained::into_super(Retained::into_super(l))
            }
            Ssh::None => Retained::into_super(Retained::into_super(view::secondary(
                mtm,
                "No network, so no SSH.",
                12.5,
            ))),
        };
        left.push(section(mtm, "SSH", &[&body]));
    }

    // A machine that cannot be read has nothing to put beside: its boxes take the whole width.
    if parts.columns >= 2 && !left.is_empty() {
        let l = column(mtm, &left);
        let r = column(mtm, &right);
        let both = view::equal_row(mtm, 14.0, &[&l, &r]);
        page.addView_inGravity(&both, NSStackViewGravity::Top);
        view::same_width(&both, &page, 0.0);
    } else {
        for b in left.iter().chain(right.iter()) {
            page.addView_inGravity(b, NSStackViewGravity::Top);
            view::same_width(b, &page, 0.0);
        }
    }

    let [held, in_use, max] = <[Retained<NSTextField>; 3]>::try_from(values)
        .unwrap_or_else(|_| unreachable!("three memory figures"));
    (
        Retained::into_super(page),
        OverviewRefs {
            index: parts.index,
            state,
            memory: [held, in_use, max],
            memory_note,
            cpu,
            disk,
            picture: live,
        },
    )
}

/// What the page says of a machine that cannot be read: the error in words, the line it is about,
/// and a button that copies it as it came.
fn trouble(
    mtm: MainThreadMarker,
    target: &AnyObject,
    t: &Trouble,
    tag: isize,
) -> Vec<Retained<NSView>> {
    let as_view = |l: Retained<NSTextField>| Retained::into_super(Retained::into_super(l));
    let mut views = vec![as_view(wrapping(mtm, &t.full, 12.5))];
    if let Some(x) = &t.excerpt {
        views.push(excerpt(mtm, x));
    }
    let note = view::secondary(mtm, t.way_out, 11.5);
    let copy = view::button(mtm, target, COPY_ERROR, objc2::sel!(copyErrorClicked:), tag);
    let line = view::stack(mtm, false, 12.0, &[&note, &view::spacer(mtm), &copy]);
    line.setDistribution(NSStackViewDistribution::Fill);
    views.push(Retained::into_super(line));
    views
}

/// The faulty line on a ground of its own, numbered, the fault underlined in red.
fn excerpt(mtm: MainThreadMarker, x: &Excerpt) -> Retained<NSView> {
    // SAFETY: AppKit constants.
    let (font_key, colour_key, underline_key, weight) = unsafe {
        (
            objc2_app_kit::NSFontAttributeName,
            objc2_app_kit::NSForegroundColorAttributeName,
            objc2_app_kit::NSUnderlineStyleAttributeName,
            objc2_app_kit::NSFontWeightRegular,
        )
    };
    let font = NSFont::monospacedSystemFontOfSize_weight(12.0, weight);
    let thick = NSNumber::new_isize(NSUnderlineStyle::Thick.0);
    let text = NSMutableAttributedString::new();
    let add = |part: &str, colour: &NSColor, fault: bool| {
        let attributes = if fault {
            NSDictionary::<NSString, AnyObject>::from_slices(
                &[font_key, colour_key, underline_key],
                &[font.as_ref(), colour.as_ref(), thick.as_ref()],
            )
        } else {
            NSDictionary::<NSString, AnyObject>::from_slices(
                &[font_key, colour_key],
                &[font.as_ref(), colour.as_ref()],
            )
        };
        // SAFETY: each attribute has the class its key asks for.
        let piece = unsafe {
            NSAttributedString::new_with_attributes(&NSString::from_str(part), &attributes)
        };
        text.appendAttributedString(&piece);
    };
    let ink = NSColor::labelColor();
    add(
        &format!("{}  ", x.line),
        &NSColor::secondaryLabelColor(),
        false,
    );
    add(&x.before, &ink, false);
    add(&x.fault, &NSColor::systemRedColor(), true);
    add(&x.after, &ink, false);
    let line = view::label(mtm, "", 12.0, false);
    line.setAttributedStringValue(&text);
    let name = view::secondary(mtm, "vm.toml", 11.5);
    let inner = view::stack(mtm, true, 4.0, &[&name, &line]);
    let b = NSBox::new(mtm);
    view::hold(&b, &inner, 12.0, 10.0);
    b.setBorderWidth(0.0);
    b.setCornerRadius(7.0);
    b.setFillColor(&NSColor::systemGrayColor().colorWithAlphaComponent(0.12));
    Retained::into_super(b)
}

/// A titled box of the page, its views one under the other.
fn section(mtm: MainThreadMarker, title: &str, views: &[&NSView]) -> Retained<NSBox> {
    let t = view::label(mtm, title, 13.0, true);
    let inner = view::stack(mtm, true, 8.0, &[&t]);
    inner.setCustomSpacing_afterView(10.0, &t);
    for v in views {
        inner.addView_inGravity(v, NSStackViewGravity::Top);
        view::same_width(v, &inner, 0.0);
    }
    let b = NSBox::new(mtm);
    view::hold(&b, &inner, 16.0, 14.0);
    view::style_card(&b, false);
    b
}

/// Boxes one under the other, hanging from the top of a column. The space under the shorter of two
/// columns is a view's of its own: without one, a box was sometimes stretched to fill it.
fn column(mtm: MainThreadMarker, boxes: &[Retained<NSBox>]) -> Retained<NSStackView> {
    let c = view::stack(mtm, true, 14.0, &[]);
    for b in boxes {
        c.addView_inGravity(b, NSStackViewGravity::Top);
        view::same_width(b, &c, 0.0);
    }
    let slack = NSView::new(mtm);
    slack.setContentHuggingPriority_forOrientation(1.0, NSLayoutConstraintOrientation::Vertical);
    c.addView_inGravity(&slack, NSStackViewGravity::Top);
    if let Some(last) = boxes.last() {
        c.setCustomSpacing_afterView(0.0, last);
    }
    c.setDistribution(NSStackViewDistribution::Fill);
    c
}

/// A configuration row: what it is on the left, its value on the right. Returns the value.
fn pair(
    mtm: MainThreadMarker,
    key: &str,
    value: &str,
) -> (Retained<NSView>, Retained<NSTextField>) {
    let k = view::secondary(mtm, key, 12.5);
    k.setContentCompressionResistancePriority_forOrientation(
        750.0,
        NSLayoutConstraintOrientation::Horizontal,
    );
    let v = view::label(mtm, value, 12.5, false);
    v.setAlignment(objc2_app_kit::NSTextAlignment::Right);
    let line = view::stack(mtm, false, 12.0, &[&k, &view::spacer(mtm), &v]);
    line.setDistribution(NSStackViewDistribution::Fill);
    (Retained::into_super(line), v)
}

/// A label that wraps to as many lines as its text needs.
pub(super) fn wrapping(mtm: MainThreadMarker, text: &str, size: f64) -> Retained<NSTextField> {
    let l = NSTextField::wrappingLabelWithString(&NSString::from_str(text), mtm);
    l.setFont(Some(&NSFont::systemFontOfSize(size)));
    l.setSelectable(false);
    l
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime_ctl::Usage;
    use crate::vmlib::runtime::MachineState;

    fn row() -> VmRow {
        VmRow {
            state: MachineState::Running { pid: 1 },
            ssh: Some("ssh -p 2222 127.0.0.1".into()),
            forward: true,
            usage: Some(Usage {
                held_mib: 5222,
                in_use_mib: Some(3 * 1024),
                cpu_permille: 70,
            }),
            ..VmRow::for_test()
        }
    }

    #[test]
    fn memory_reads_held_in_use_and_ceiling() {
        let r = row();
        let f = memory_figures(&r);
        assert_eq!(
            f.map(|(v, _)| v),
            ["5.1 GB".to_string(), "3.0 GB".into(), "12 GB".into()]
        );
        assert_eq!(
            memory_note(&r, Phase::Running),
            "What macOS bills this machine, and what Linux says it uses of it."
        );
        let stopped = VmRow {
            state: MachineState::Stopped,
            usage: None,
            ..row()
        };
        assert_eq!(
            memory_figures(&stopped).map(|(v, _)| v),
            ["—".to_string(), "—".into(), "12 GB".into()]
        );
        assert_eq!(
            memory_note(&stopped, Phase::Suspended),
            "Suspended, it holds no memory. It takes up to 12 GB when resumed."
        );
        assert_eq!(
            memory_note(&stopped, Phase::Stopped),
            "Stopped, it holds no memory."
        );
    }

    #[test]
    fn a_stopped_machine_reads_its_last_usage_as_none() {
        // A report left over from before it stopped is not what it costs now.
        let r = VmRow {
            state: MachineState::Stopped,
            ..row()
        };
        assert_eq!(memory_figures(&r)[0].0, "—");
        assert_eq!(cpu_figure(&r).0, "—");
    }

    #[test]
    fn cpu_reads_against_the_mac() {
        assert_eq!(
            cpu_figure(&row()),
            ("7%".to_string(), "of the Mac · 4 vCPUs".to_string())
        );
    }

    #[test]
    fn configuration_rows_say_what_the_machine_is() {
        let c = configuration(&row());
        assert_eq!(
            c,
            vec![
                ("Processors", "4 vCPU".to_string()),
                ("Memory", "up to 12 GB".into()),
                ("Display", "Window".into()),
                ("Disk", "41 GB of 64 GB".into()),
                ("Network", "Shared".into()),
                ("Microphone", "Off".into()),
            ]
        );
        let headless = VmRow {
            windowed: false,
            network: Network::None,
            disk_capacity: 0,
            disk_used: 0,
            mem_max_mib: 0,
            ..row()
        };
        let c = configuration(&headless);
        assert!(!c.iter().any(|(k, _)| *k == "Memory"), "{c:?}");
        assert!(c.contains(&("Display", "Headless".into())));
        assert!(c.contains(&("Disk", "—".into())));
        assert!(c.contains(&("Network", "None".into())));
    }

    #[test]
    fn the_folders_and_the_microphone_it_reaches_are_shown() {
        let r = VmRow {
            mic: true,
            shares: vec![("/srv/in".into(), true), ("/srv/out".into(), false)],
            ..row()
        };
        assert!(configuration(&r).contains(&("Microphone", "On".into())));
        assert_eq!(
            share_rows(&r),
            [
                ("/srv/in".to_string(), "Read only"),
                ("/srv/out".into(), "Read and write"),
            ]
        );
    }

    #[test]
    fn disks_list_one_a_line() {
        assert_eq!(disk_lines(&row()), ["root.raw (64 GB)", "iso: fedora.iso"]);
        let none = VmRow {
            disks: String::new(),
            ..row()
        };
        assert!(disk_lines(&none).is_empty());
    }

    #[test]
    fn ssh_is_a_command_or_says_why_not() {
        assert_eq!(ssh(&row()), Ssh::Command("ssh -p 2222 127.0.0.1".into()));
        let with = |s: Option<&str>| {
            ssh(&VmRow {
                ssh: s.map(String::from),
                ..row()
            })
        };
        assert_eq!(
            with(Some("ssh: port assigned at start")),
            Ssh::Note("Its SSH port is picked when it starts.".into())
        );
        assert_eq!(
            with(Some("bridged on en0: waiting for an address")),
            Ssh::Note("Bridged on en0: waiting for an address.".into())
        );
        assert_eq!(
            with(Some("network failed: no vmnet")),
            Ssh::Failed("network failed: no vmnet".into())
        );
        assert_eq!(with(None), Ssh::None);
    }
}
