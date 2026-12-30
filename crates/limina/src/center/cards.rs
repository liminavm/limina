// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! What the Machines view says, as text: each card's lines, the window's summary, and the Mac
//! memory bar's split. AppKit-free so it is unit-testable; `view` draws it.

use super::model::{Network, VmRow};
use crate::vmlib::runtime::MachineState;

/// What a card's VM is doing, from the user's side. Busy and stopping are the controller's own
/// state (an operation it started), the rest comes from the row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Phase {
    /// Its definition cannot be read, and it is not running. One that runs is in the phase it is
    /// in: it has still to be shown, and stopped.
    Broken,
    Busy,
    Stopping,
    Running,
    /// Its guest is stopped until the Mac has room for its disk.
    Paused,
    /// Running, but parked on a suspended guest: the supervisor waits for a click.
    Parked,
    Suspended,
    Stopped,
}

impl Phase {
    pub fn of(row: &VmRow, busy: bool, stopping: bool) -> Phase {
        if row.broken && !row.state.is_up() {
            return Phase::Broken;
        }
        if busy {
            return Phase::Busy;
        }
        match row.state {
            // The supervisor says so too, a moment later than the click.
            MachineState::Running { .. }
            | MachineState::Paused { .. }
            | MachineState::Parked { .. }
                if stopping =>
            {
                Phase::Stopping
            }
            MachineState::Paused { .. } => Phase::Paused,
            MachineState::Stopping { .. } => Phase::Stopping,
            MachineState::Parked { .. } => Phase::Parked,
            MachineState::Running { .. } => Phase::Running,
            MachineState::Suspended => Phase::Suspended,
            MachineState::Stopped => Phase::Stopped,
        }
    }

    /// The state in a word or two.
    fn word(self) -> &'static str {
        match self {
            Phase::Broken => "Cannot be read",
            Phase::Busy => "Working…",
            Phase::Stopping => "Shutting down…",
            Phase::Running => "Running",
            Phase::Paused => "Paused: disk full",
            Phase::Parked | Phase::Suspended => "Suspended",
            Phase::Stopped => "Stopped",
        }
    }
}

/// What a user can ask for on a machine, from its card, its menus or its details.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    ShowWindow,
    Start,
    /// What a double click does.
    Open,
    Suspend,
    ShutDown,
    ForceStop,
    Reset,
    DiscardSuspend,
    CopySsh,
    MoveSsh,
    Settings,
    ShowInFinder,
    Delete,
}

impl Action {
    /// Whether it applies to `row`, which is in `phase`.
    pub fn allowed(self, row: &VmRow, phase: Phase) -> bool {
        let live = matches!(
            phase,
            Phase::Running | Phase::Paused | Phase::Parked | Phase::Stopping
        );
        let at_rest = matches!(phase, Phase::Stopped | Phase::Suspended);
        match self {
            Action::ShowWindow => live && row.windowed,
            Action::Start => at_rest && row.blocked.is_none(),
            Action::Open => {
                Action::ShowWindow.allowed(row, phase) || Action::Start.allowed(row, phase)
            }
            Action::Suspend => phase == Phase::Running,
            Action::ShutDown => matches!(phase, Phase::Running | Phase::Paused | Phase::Parked),
            Action::ForceStop => live,
            // A reset starts it again, which takes a definition.
            Action::Reset => live && !row.broken,
            Action::DiscardSuspend => phase == Phase::Suspended,
            Action::CopySsh => row.ssh.as_deref().is_some_and(|s| s.starts_with("ssh ")),
            Action::MoveSsh => live && row.forward,
            Action::Settings => !row.broken && phase != Phase::Busy,
            Action::ShowInFinder => true,
            Action::Delete => at_rest || phase == Phase::Broken,
        }
    }
}

/// The card's state line: "Running 3 h", "Suspended 2 days", "Stopped".
pub fn state_line(phase: Phase, since: Option<i64>, now: i64) -> String {
    let word = phase.word();
    match (phase, since) {
        (Phase::Running | Phase::Parked | Phase::Suspended, Some(t)) => match ago(now - t) {
            Some(span) => format!("{word} {span}"),
            None => word.to_string(),
        },
        _ => word.to_string(),
    }
}

/// How long `secs` is, coarsely; `None` under a minute.
fn ago(secs: i64) -> Option<String> {
    const MIN: i64 = 60;
    const HOUR: i64 = 60 * MIN;
    const DAY: i64 = 24 * HOUR;
    Some(match secs {
        s if s < MIN => return None,
        s if s < HOUR => format!("{} min", s / MIN),
        s if s < DAY => format!("{} h", s / HOUR),
        s if s < 2 * DAY => "1 day".into(),
        s => format!("{} days", s / DAY),
    })
}

/// Why a machine that can be read cannot start, said where its configuration's second line
/// would be (and under its name in the list), not only in the greyed-out Start's tooltip.
pub fn blocked_line(row: &VmRow) -> Option<String> {
    (!row.broken)
        .then_some(row.blocked.as_deref())
        .flatten()
        .map(|why| format!("Cannot start: {why}"))
}

/// The card's configuration, in two lines so a card two abreast need not cut it short:
/// "4 vCPU · up to 12 GB", then "64 GB disk · shared network". A broken bundle says why, once.
pub fn config_lines(row: &VmRow) -> [String; 2] {
    if row.broken {
        return [row.summary.clone(), String::new()];
    }
    configuration(
        row.cpus,
        row.mem_max_mib,
        row.disk_capacity,
        &row.network,
        row.windowed,
    )
}

fn configuration(
    cpus: u32,
    mem_max_mib: u64,
    disk_capacity: u64,
    network: &Network,
    windowed: bool,
) -> [String; 2] {
    let mut compute = vec![format!("{cpus} vCPU")];
    if mem_max_mib > 0 {
        compute.push(format!("up to {}", mib(mem_max_mib)));
    }
    // On the shorter line: the second is the one a card two abreast cuts.
    if !windowed {
        compute.push("headless".into());
    }
    let mut rest = Vec::new();
    if disk_capacity > 0 {
        rest.push(format!("{} disk", bytes(disk_capacity)));
    }
    rest.push(match network {
        Network::None => "no network".into(),
        Network::Shared => "shared network".into(),
        Network::Bridged(on) if on.is_empty() => "bridged".into(),
        Network::Bridged(on) => format!("bridged {on}"),
    });
    [compute.join(" · "), rest.join(" · ")]
}

/// The card's three figures: memory held on the Mac, CPU, disk taken. A dash where there is
/// nothing to say: a VM without a worker holds no memory and burns no CPU.
pub fn figures(row: &VmRow) -> [String; 3] {
    let dash = || "—".to_string();
    let (held, cpu) = match row.usage {
        Some(u) if row.state.is_up() => (mib(u.held_mib), percent(u.cpu_permille)),
        _ => (dash(), dash()),
    };
    let disk = if row.disk_used > 0 {
        bytes(row.disk_used)
    } else {
        dash()
    };
    [held, cpu, disk]
}

/// The list's three figures, each against what it can grow to: "3.0 GB of 6.0 GB" held, CPU,
/// "41 GB of 64 GB" of disk. A dash where there is nothing to say, as on a card.
pub fn list_figures(row: &VmRow) -> [String; 3] {
    let [held, cpu, disk] = figures(row);
    let max = (row.mem_max_mib > 0).then(|| mib(row.mem_max_mib));
    let capacity = (row.disk_capacity > 0).then(|| bytes(row.disk_capacity));
    // A machine that holds nothing says what it may take; a disk that takes nothing says so.
    let held = match (held.as_str(), &max) {
        ("—", Some(m)) => format!("up to {m}"),
        _ => of(&held, max.as_deref()),
    };
    let disk = if row.disk_used == 0 && capacity.is_some() {
        bytes(0)
    } else {
        disk
    };
    [held, cpu, of(&disk, capacity.as_deref())]
}

/// "`part` of `whole`", or `part` alone without a whole.
fn of(part: &str, whole: Option<&str>) -> String {
    match whole {
        Some(w) => format!("{part} of {w}"),
        None => part.to_string(),
    }
}

/// The list's Network column, in a word or two.
pub fn network_word(network: &Network) -> String {
    match network {
        Network::None => "None".into(),
        Network::Shared => "Shared".into(),
        Network::Bridged(on) if on.is_empty() => "Bridged".into(),
        Network::Bridged(on) => format!("Bridged {on}"),
    }
}

/// Whether Find Machine's text picks out `name`: every word of it somewhere in the name, case
/// ignored. Nothing typed picks out every machine.
pub fn matches(name: &str, find: &str) -> bool {
    let name = name.to_lowercase();
    find.split_whitespace()
        .all(|word| name.contains(&word.to_lowercase()))
}

/// The tooltip on the memory figure: what Linux itself says it uses, when it says.
pub fn memory_tip(row: &VmRow) -> String {
    match row.usage.and_then(|u| u.in_use_mib) {
        Some(m) => format!(
            "What macOS bills this machine. Linux says it is using {} of it.",
            mib(m)
        ),
        None => "What macOS bills this machine.".into(),
    }
}

/// "1 running · 1 suspended · 2 stopped", leaving out the zeros. What is wrong comes first: a
/// narrow window cuts the end.
pub fn summary(phases: &[Phase]) -> String {
    let count = |f: fn(Phase) -> bool| phases.iter().filter(|&&p| f(p)).count();
    let running = count(|p| matches!(p, Phase::Running | Phase::Stopping | Phase::Busy));
    let suspended = count(|p| matches!(p, Phase::Parked | Phase::Suspended));
    let stopped = count(|p| matches!(p, Phase::Stopped));
    let broken = count(|p| matches!(p, Phase::Broken));
    let paused = count(|p| matches!(p, Phase::Paused));
    let parts: Vec<String> = [
        (broken, "unreadable"),
        (paused, "paused"),
        (running, "running"),
        (suspended, "suspended"),
        (stopped, "stopped"),
    ]
    .into_iter()
    .filter(|(n, _)| *n > 0)
    .map(|(n, w)| format!("{n} {w}"))
    .collect();
    if parts.is_empty() {
        "No machines yet".into()
    } else {
        parts.join(" · ")
    }
}

/// `n` MiB for a person: "812 MB", "5.1 GB", "12 GB".
pub fn mib(n: u64) -> String {
    bytes(n * 1024 * 1024)
}

/// `n` bytes for a person, in powers of 1024 as macOS's memory figures are.
pub fn bytes(n: u64) -> String {
    const G: f64 = 1024.0 * 1024.0 * 1024.0;
    const M: f64 = 1024.0 * 1024.0;
    let g = n as f64 / G;
    if g >= 9.95 {
        format!("{} GB", g.round())
    } else if g >= 0.995 {
        format!("{g:.1} GB")
    } else {
        format!(
            "{} MB",
            (n as f64 / M).round().max(if n > 0 { 1.0 } else { 0.0 })
        )
    }
}

/// Thousandths of the Mac as a percentage: "7%", "0.4%", "0%".
pub fn percent(permille: u32) -> String {
    if permille == 0 || permille >= 10 {
        format!("{}%", (permille + 5) / 10)
    } else {
        format!("{:.1}%", f64::from(permille) / 10.0)
    }
}

/// One piece of the Mac memory bar.
#[derive(Debug, Clone, PartialEq)]
pub struct Segment {
    /// Share of the Mac's memory, 0..=1.
    pub share: f64,
    /// Which VM, or `None` for macOS and apps / free.
    pub vm: Option<usize>,
    pub label: String,
    pub caption: String,
}

/// The Mac memory bar: macOS and apps, each running VM's footprint, then what is free. `vms`
/// are (index, name, held bytes) for the VMs that hold memory now.
pub fn memory_bar(total: u64, used: u64, vms: &[(usize, String, u64)]) -> Vec<Segment> {
    if total == 0 {
        return Vec::new();
    }
    let share = |b: u64| (b as f64 / total as f64).clamp(0.0, 1.0);
    let held: u64 = vms.iter().map(|(_, _, b)| b).sum();
    let used = used.min(total).max(held);
    let mut bar = vec![Segment {
        share: share(used - held),
        vm: None,
        label: bytes(used - held),
        caption: "macOS and apps".into(),
    }];
    bar.extend(vms.iter().map(|(i, name, b)| Segment {
        share: share(*b),
        vm: Some(*i),
        label: bytes(*b),
        caption: name.clone(),
    }));
    bar.push(Segment {
        share: share(total - used),
        vm: None,
        label: bytes(total - used),
        caption: "free".into(),
    });
    bar
}

/// The note beside the bar: what a suspended machine takes back when it resumes, so the free
/// figure is read against it. `suspended` are (name, memory ceiling MiB).
pub fn resume_note(suspended: &[(String, u64)]) -> Option<String> {
    match suspended {
        [] => None,
        [(name, max)] => Some(format!("{name} takes up to {} on resume", mib(*max))),
        many => Some(format!(
            "{} suspended machines take up to {} on resume",
            many.len(),
            mib(many.iter().map(|(_, m)| m).sum())
        )),
    }
}

/// The Mac's memory: (total, in use) bytes, "in use" as Activity Monitor counts it (app memory,
/// wired, compressed). `None` if macOS will not say.
pub fn mac_memory() -> Option<(u64, u64)> {
    let mut total: u64 = 0;
    let mut len = std::mem::size_of::<u64>();
    // SAFETY: hw.memsize is a u64; `len` is its size.
    let rc = unsafe {
        libc::sysctlbyname(
            c"hw.memsize".as_ptr(),
            &mut total as *mut u64 as *mut libc::c_void,
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || total == 0 {
        return None;
    }
    // SAFETY: a zeroed vm_statistics64 that host_statistics64 fills, `count` in its own units.
    let mut vm: libc::vm_statistics64 = unsafe { std::mem::zeroed() };
    let mut count = libc::HOST_VM_INFO64_COUNT;
    #[allow(deprecated)]
    let host = unsafe { libc::mach_host_self() };
    let kr = unsafe {
        libc::host_statistics64(
            host,
            libc::HOST_VM_INFO64,
            &mut vm as *mut libc::vm_statistics64 as *mut libc::integer_t,
            &mut count,
        )
    };
    if kr != 0 {
        return None;
    }
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(0) as u64;
    let pages = u64::from(vm.internal_page_count).saturating_sub(u64::from(vm.purgeable_count))
        + u64::from(vm.wire_count)
        + u64::from(vm.compressor_page_count);
    Some((total, (pages * page).min(total)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The table in `docs/ui-test-plan.md` A6: what each state of a machine offers.
    #[test]
    fn each_state_offers_what_can_be_done_in_it() {
        use Action::*;
        let all = [
            ShowWindow,
            Start,
            Open,
            Suspend,
            ShutDown,
            ForceStop,
            Reset,
            DiscardSuspend,
            CopySsh,
            MoveSsh,
            Settings,
            ShowInFinder,
            Delete,
        ];
        let offers = |row: &VmRow, busy: bool, stopping: bool| -> Vec<Action> {
            let phase = Phase::of(row, busy, stopping);
            all.into_iter().filter(|a| a.allowed(row, phase)).collect()
        };
        let row = VmRow::for_test;
        let running = || VmRow {
            state: MachineState::Running { pid: 1 },
            windowed: true,
            forward: true,
            ..row()
        };
        let live = [
            ShowWindow,
            Open,
            Suspend,
            ShutDown,
            ForceStop,
            Reset,
            MoveSsh,
            Settings,
            ShowInFinder,
        ];
        assert_eq!(offers(&running(), false, false), live);
        assert_eq!(
            offers(
                &VmRow {
                    state: MachineState::Parked { pid: 1 },
                    ..running()
                },
                false,
                false
            ),
            live.into_iter()
                .filter(|a| *a != Suspend)
                .collect::<Vec<_>>()
        );
        assert_eq!(
            offers(&running(), false, true),
            [
                ShowWindow,
                Open,
                ForceStop,
                Reset,
                MoveSsh,
                Settings,
                ShowInFinder
            ]
        );
        // Stopped from the command line: the supervisor says it is on its way.
        let stopping = VmRow {
            state: MachineState::Stopping { pid: 1 },
            ..running()
        };
        assert_eq!(
            offers(&stopping, false, false),
            offers(&running(), false, true)
        );
        assert_eq!(offers(&running(), true, false), [ShowInFinder]);
        assert_eq!(
            offers(&row(), false, false),
            [Start, Open, Settings, ShowInFinder, Delete]
        );
        assert_eq!(
            offers(
                &VmRow {
                    state: MachineState::Suspended,
                    ..row()
                },
                false,
                false
            ),
            [Start, Open, DiscardSuspend, Settings, ShowInFinder, Delete]
        );
        let blocked = || Some("the disk is missing".to_string());
        assert_eq!(
            offers(
                &VmRow {
                    blocked: blocked(),
                    ..row()
                },
                false,
                false
            ),
            [Settings, ShowInFinder, Delete]
        );
        // Unreadable, at rest and running: the second is a guest someone is using.
        let broken = |of: VmRow| VmRow {
            broken: true,
            blocked: blocked(),
            ..of
        };
        assert_eq!(offers(&broken(row()), false, false), [ShowInFinder, Delete]);
        assert_eq!(
            offers(
                &broken(VmRow {
                    forward: false,
                    ..running()
                }),
                false,
                false
            ),
            [ShowWindow, Open, Suspend, ShutDown, ForceStop, ShowInFinder]
        );
    }

    #[test]
    fn the_configuration_is_compute_then_the_rest() {
        assert_eq!(
            configuration(4, 8192, 40 << 30, &Network::Shared, false),
            [
                "4 vCPU · up to 8.0 GB · headless".to_string(),
                "40 GB disk · shared network".to_string()
            ]
        );
        assert_eq!(
            configuration(2, 0, 0, &Network::Bridged("en0".into()), true)[1],
            "bridged en0"
        );
    }

    #[test]
    fn the_list_reads_each_figure_against_its_ceiling() {
        assert_eq!(of("3.0 GB", Some("6.0 GB")), "3.0 GB of 6.0 GB");
        assert_eq!(of("—", Some("6.0 GB")), "— of 6.0 GB");
        assert_eq!(of("—", None), "—");
        assert_eq!(bytes(0), "0 MB");
        assert_eq!(network_word(&Network::Shared), "Shared");
        assert_eq!(network_word(&Network::None), "None");
        assert_eq!(network_word(&Network::Bridged("en0".into())), "Bridged en0");
        assert_eq!(network_word(&Network::Bridged(String::new())), "Bridged");
    }

    #[test]
    fn find_picks_out_machines_by_any_part_of_their_name() {
        assert!(matches("Fedora Test", ""));
        assert!(matches("Fedora Test", "  "));
        assert!(matches("Fedora Test", "fed"));
        assert!(matches("Fedora Test", "TEST fedora"));
        assert!(!matches("Fedora Test", "ubuntu"));
        assert!(!matches("Fedora Test", "fedora ubuntu"));
    }

    #[test]
    fn the_state_line_says_how_long() {
        let now = 1_000_000;
        assert_eq!(state_line(Phase::Running, Some(now - 30), now), "Running");
        assert_eq!(
            state_line(Phase::Running, Some(now - 600), now),
            "Running 10 min"
        );
        assert_eq!(
            state_line(Phase::Running, Some(now - 3 * 3600 - 5), now),
            "Running 3 h"
        );
        assert_eq!(
            state_line(Phase::Suspended, Some(now - 30 * 3600), now),
            "Suspended 1 day"
        );
        assert_eq!(
            state_line(Phase::Suspended, Some(now - 50 * 3600), now),
            "Suspended 2 days"
        );
        assert_eq!(state_line(Phase::Parked, None, now), "Suspended");
        assert_eq!(state_line(Phase::Stopped, Some(now - 600), now), "Stopped");
        assert_eq!(
            state_line(Phase::Stopping, Some(now - 600), now),
            "Shutting down…"
        );
    }

    #[test]
    fn sizes_read_as_macos_writes_them() {
        assert_eq!(mib(812), "812 MB");
        assert_eq!(mib(5222), "5.1 GB");
        assert_eq!(mib(12 * 1024), "12 GB");
        assert_eq!(bytes(64 * 1024 * 1024 * 1024), "64 GB");
        assert_eq!(bytes(0), "0 MB");
        assert_eq!(percent(70), "7%");
        assert_eq!(percent(4), "0.4%");
        assert_eq!(percent(0), "0%");
        assert_eq!(percent(1000), "100%");
    }

    #[test]
    fn the_summary_leaves_out_zeros() {
        use Phase::*;
        assert_eq!(
            summary(&[Running, Suspended, Stopped, Stopped]),
            "1 running · 1 suspended · 2 stopped"
        );
        assert_eq!(summary(&[Parked, Stopped]), "1 suspended · 1 stopped");
        assert_eq!(summary(&[]), "No machines yet");
        assert_eq!(summary(&[Stopped, Broken]), "1 unreadable · 1 stopped");
    }

    #[test]
    fn the_memory_bar_splits_the_mac() {
        const G: u64 = 1024 * 1024 * 1024;
        let bar = memory_bar(32 * G, 18 * G, &[(0, "dogfood".into(), 5 * G)]);
        assert_eq!(bar.len(), 3);
        assert_eq!(
            (bar[0].label.as_str(), bar[0].caption.as_str()),
            ("13 GB", "macOS and apps")
        );
        assert_eq!((bar[1].vm, bar[1].label.as_str()), (Some(0), "5.0 GB"));
        assert_eq!(
            (bar[2].label.as_str(), bar[2].caption.as_str()),
            ("14 GB", "free")
        );
        let total: f64 = bar.iter().map(|s| s.share).sum();
        assert!((total - 1.0).abs() < 1e-9, "{total}");
        // A footprint read after macOS's own count never goes negative.
        let bar = memory_bar(32 * G, 4 * G, &[(0, "a".into(), 6 * G)]);
        assert_eq!(bar[0].share, 0.0);
        assert!(memory_bar(0, 0, &[]).is_empty());
    }

    #[test]
    fn the_resume_note_names_what_comes_back() {
        assert_eq!(resume_note(&[]), None);
        assert_eq!(
            resume_note(&[("build-box".into(), 16 * 1024)]).as_deref(),
            Some("build-box takes up to 16 GB on resume")
        );
        assert_eq!(
            resume_note(&[("a".into(), 4096), ("b".into(), 8192)]).as_deref(),
            Some("2 suspended machines take up to 12 GB on resume")
        );
    }

    #[test]
    fn the_mac_says_how_much_memory_it_has() {
        let (total, used) = mac_memory().expect("macOS reports its memory");
        assert!(total >= 1024 * 1024 * 1024, "{total}");
        assert!(used > 0 && used <= total, "{used} of {total}");
    }
}
