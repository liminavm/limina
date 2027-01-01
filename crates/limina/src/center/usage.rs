// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! What the Resources page shows, worked out from the machines' usage histories
//! (`vmlib::usage`): the stacked chart's points, the table's figures and the words. AppKit-free
//! and tested; `resources` draws it.

use std::path::PathBuf;

use super::cards;
use super::live::History;
use super::model::VmRow;
use crate::vmlib::usage::{EVERY, Sample};

/// How far back the page looks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Range {
    Minutes,
    Hour,
    Day,
}

impl Range {
    /// All of them, as the switch has them, and their names there.
    pub const ALL: [(Range, &str); 3] = [
        (Range::Minutes, "Last 5 Minutes"),
        (Range::Hour, "Last Hour"),
        (Range::Day, "Last Day"),
    ];

    /// The time one point of the chart stands for, seconds.
    pub fn bucket(self) -> i64 {
        match self {
            // As often as the supervisor takes a reading (`runtime_ctl::USAGE_EVERY`).
            Range::Minutes => 2,
            Range::Hour => 30,
            Range::Day => 300,
        }
    }

    fn buckets(self) -> usize {
        match self {
            Range::Minutes => 150,
            Range::Hour => 120,
            Range::Day => 288,
        }
    }

    /// "over the last day"
    pub fn words(self) -> &'static str {
        match self {
            Range::Minutes => "over the last 5 minutes",
            Range::Hour => "over the last hour",
            Range::Day => "over the last day",
        }
    }

    /// "in the last day"
    pub fn in_words(self) -> &'static str {
        match self {
            Range::Minutes => "in the last 5 minutes",
            Range::Hour => "in the last hour",
            Range::Day => "in the last day",
        }
    }

    /// Between two labels of the time axis, seconds.
    pub fn label_every(self) -> i64 {
        match self {
            Range::Minutes => 60,
            Range::Hour => 10 * 60,
            Range::Day => 3 * 3600,
        }
    }
}

/// A machine during one bucket it ran in, averaged over the time it did.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Point {
    pub held_mib: f64,
    pub cpu_permille: f64,
}

/// One machine that ran within the range.
#[derive(Debug, Clone, PartialEq)]
pub struct Machine {
    pub path: PathBuf,
    pub name: String,
    pub colour: usize,
    /// One per bucket; `None` where it did not run.
    pub points: Vec<Option<Point>>,
    /// Memory (MiB) and CPU (thousandths of the Mac) as it is now; `None` when it is not running.
    pub now: Option<(u64, u32)>,
    pub highest_mib: u64,
    pub average_permille: u32,
    pub ran_secs: i64,
}

/// The page's figures at one moment.
#[derive(Debug, Clone, PartialEq)]
pub struct Picture {
    pub range: Range,
    /// When the first bucket starts, Unix seconds.
    pub from: i64,
    /// The Mac's memory, MiB.
    pub total_mib: u64,
    /// In the library's order, the first at the bottom of the stack.
    pub machines: Vec<Machine>,
}

/// Which of the two charts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Measure {
    Memory,
    Cpu,
}

impl Measure {
    pub fn of(self, p: &Point) -> f64 {
        match self {
            Measure::Memory => p.held_mib,
            Measure::Cpu => p.cpu_permille,
        }
    }
}

/// How much of `[from, to)` the sample covers, seconds.
fn overlap(s: &Sample, from: i64, to: i64) -> i64 {
    (s.at.min(to) - (s.at - s.secs).max(from)).max(0)
}

/// The page at `now`, or `None` while the histories have not been read yet.
pub fn picture(rows: &[VmRow], range: Range, now: i64, total_mib: u64) -> Option<Picture> {
    if rows.iter().any(|r| r.history.is_none()) {
        return None;
    }
    // Buckets start at whole multiples of their length, so the shape stands still as time passes
    // instead of being averaged anew each second.
    let bucket = range.bucket();
    let n = range.buckets();
    let to = end(rows, range, now);
    let from = to - n as i64 * bucket;
    let machines = rows
        .iter()
        .filter_map(|row| machine(row, range, from, to, now))
        .collect();
    Some(Picture {
        range,
        from,
        total_mib,
        machines,
    })
}

/// How long a running machine's next reading is waited for before the chart goes on without it.
const READING_LATE_SECS: i64 = 6;

/// Where the chart ends: always at a bucket there is something to draw in, so that it moves and
/// fills in the same step.
///
/// The longer views end with the bucket `now` is in, which fills as it passes. The shortest ends
/// with the last bucket that every running machine's readings cover, so it moves when they come
/// and no point changes once it is drawn.
fn end(rows: &[VmRow], range: Range, now: i64) -> i64 {
    let bucket = range.bucket();
    if range != Range::Minutes {
        // Not the bucket that only begins now: nothing is known of it yet.
        return (now - 1).div_euclid(bucket) * bucket + bucket;
    }
    rows.iter()
        .filter(|r| r.state.has_guest())
        .filter_map(|r| Some(r.history.as_ref()?.recent.last()?.at))
        // One started by an older Limina has none, and a stuck one's grow old.
        .filter(|at| (now - READING_LATE_SECS..=now).contains(at))
        .min()
        .unwrap_or(now)
        .div_euclid(bucket)
        * bucket
}

/// The samples a view of `range` is drawn from. The shortest takes every reading there is, and the
/// file's half minutes for what ran before the first of them and after the last: a machine that
/// ran on, and stopped, while the page was not there to ask.
fn samples(history: &History, range: Range) -> Vec<Sample> {
    let day = history.day.iter().copied();
    if range != Range::Minutes {
        return day.collect();
    }
    let (Some(first), Some(last)) = (history.recent.first(), history.recent.last()) else {
        return day.collect();
    };
    let from = first.at - first.secs;
    let after = day.clone().filter(|s| s.at > last.at).map(|s| Sample {
        secs: s.secs.min(s.at - last.at),
        ..s
    });
    day.filter(|s| s.at <= from)
        .chain(history.recent.iter().copied())
        .chain(after)
        .collect()
}

fn machine(row: &VmRow, range: Range, from: i64, to: i64, now: i64) -> Option<Machine> {
    let (bucket, n) = (range.bucket(), range.buckets());
    let usage = row.usage.filter(|_| row.state.has_guest());
    let mut history = samples(row.history.as_ref()?, range);
    history.retain(|s| s.at <= now);
    // They can be half a minute behind; its supervisor's last report stands for the rest.
    let upto = to.min(now);
    let newest = history.last().map_or(0, |s| s.at);
    let live = usage.filter(|_| newest < upto).map(|u| Sample {
        at: upto,
        secs: (upto - newest).clamp(1, EVERY.as_secs() as i64),
        held_mib: u.held_mib,
        cpu_permille: u.cpu_permille,
    });
    // Per bucket: seconds, and memory and CPU times seconds.
    let mut sums = vec![(0i64, 0.0f64, 0.0f64); n];
    let (mut ran, mut cpu, mut highest) = (0i64, 0.0f64, 0u64);
    for s in history.iter().chain(live.iter()) {
        let in_range = overlap(s, from, upto);
        if in_range == 0 {
            continue;
        }
        ran += in_range;
        cpu += f64::from(s.cpu_permille) * in_range as f64;
        highest = highest.max(s.held_mib);
        let first = (s.at - s.secs).max(from) - from;
        let last = s.at.min(upto) - 1 - from;
        for i in first / bucket..=(last / bucket).min(n as i64 - 1) {
            let start = from + i * bucket;
            let secs = overlap(s, start, start + bucket);
            let sum = &mut sums[i as usize];
            sum.0 += secs;
            sum.1 += s.held_mib as f64 * secs as f64;
            sum.2 += f64::from(s.cpu_permille) * secs as f64;
        }
    }
    (ran > 0).then(|| Machine {
        path: row.bundle.path.clone(),
        name: row.name.clone(),
        colour: row.colour,
        points: sums
            .iter()
            .map(|&(secs, held, cpu)| {
                (secs > 0).then_some(Point {
                    held_mib: held / secs as f64,
                    cpu_permille: cpu / secs as f64,
                })
            })
            .collect(),
        now: usage.map(|u| (u.held_mib, u.cpu_permille)),
        highest_mib: highest,
        average_permille: (cpu / ran as f64).round() as u32,
        ran_secs: ran,
    })
}

/// A vertex of a band's outline: how far along the chart, in buckets, and between which heights.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Edge {
    pub x: f64,
    pub below: f64,
    pub above: f64,
}

impl Picture {
    pub fn buckets(&self) -> usize {
        self.range.buckets()
    }

    /// The top of the chart's scale: the Mac's memory (more, should the machines hold more of it
    /// compressed than it has), or the whole of its CPU.
    pub fn top(&self, measure: Measure) -> f64 {
        let peak = (0..self.buckets())
            .map(|i| self.together(measure, i))
            .fold(0.0, f64::max);
        match measure {
            Measure::Memory => (self.total_mib as f64).max(peak),
            Measure::Cpu => 1000.0,
        }
    }

    /// The scale's lines: a value and its label, the highest with its unit.
    pub fn ticks(&self, measure: Measure) -> Vec<(f64, String)> {
        (0..=4)
            .map(|q| match measure {
                Measure::Memory => {
                    let v = self.total_mib as f64 * f64::from(q) / 4.0;
                    let gb = v / 1024.0;
                    let text = if (gb - gb.round()).abs() < 0.05 {
                        format!("{}", gb.round())
                    } else {
                        format!("{gb:.1}")
                    };
                    (v, if q == 4 { format!("{text} GB") } else { text })
                }
                Measure::Cpu => {
                    let unit = if q == 4 { "%" } else { "" };
                    (250.0 * f64::from(q), format!("{}{unit}", 25 * q))
                }
            })
            .collect()
    }

    /// All machines together in bucket `i`.
    pub fn together(&self, measure: Measure, i: usize) -> f64 {
        self.machines
            .iter()
            .filter_map(|m| m.points[i].as_ref())
            .map(|p| measure.of(p))
            .sum()
    }

    /// Machine `m`'s band of the stack, a piece per stretch it ran without a break. Between two
    /// buckets with the same machines running the outline goes straight from middle to middle;
    /// where one starts or stops it steps at the edge, in every band alike, so the bands meet
    /// without a gap or an overlap.
    pub fn band(&self, measure: Measure, m: usize) -> Vec<Vec<Edge>> {
        let n = self.buckets();
        let steps = |i: usize| {
            i == 0
                || i == n
                || self
                    .machines
                    .iter()
                    .any(|m| m.points[i - 1].is_some() != m.points[i].is_some())
        };
        let mut pieces = Vec::new();
        let mut piece: Vec<Edge> = Vec::new();
        for i in 0..n {
            let Some(p) = &self.machines[m].points[i] else {
                if !piece.is_empty() {
                    pieces.push(std::mem::take(&mut piece));
                }
                continue;
            };
            let below: f64 = self.machines[..m]
                .iter()
                .filter_map(|o| o.points[i].as_ref())
                .map(|p| measure.of(p))
                .sum();
            let at = |x: f64| Edge {
                x,
                below,
                above: below + measure.of(p),
            };
            if steps(i) {
                piece.push(at(i as f64));
            }
            piece.push(at(i as f64 + 0.5));
            if steps(i + 1) {
                piece.push(at(i as f64 + 1.0));
            }
        }
        if !piece.is_empty() {
            pieces.push(piece);
        }
        pieces
    }

    /// The time in the middle of bucket `i`.
    pub fn time(&self, i: usize) -> i64 {
        self.from + i as i64 * self.range.bucket() + self.range.bucket() / 2
    }

    /// The bucket `time` falls in, if it is on the chart.
    pub fn bucket_at(&self, time: i64) -> Option<usize> {
        let i = usize::try_from((time - self.from).div_euclid(self.range.bucket())).ok()?;
        (i < self.buckets()).then_some(i)
    }

    /// Beside the Memory heading.
    pub fn memory_line(&self) -> String {
        let mac = cards::mib(self.total_mib);
        match self.now() {
            Some((held, _)) => format!("{} of this Mac’s {mac} held now", cards::mib(held)),
            None => format!("none of this Mac’s {mac} held now"),
        }
    }

    /// Beside the CPU heading.
    pub fn cpu_line(&self) -> String {
        match self.now() {
            Some((_, cpu)) => format!("{} of this Mac now", cards::percent(cpu)),
            None => "none of this Mac now".into(),
        }
    }

    /// The running machines' memory and CPU together, `None` with none running.
    fn now(&self) -> Option<(u64, u32)> {
        self.machines
            .iter()
            .filter_map(|m| m.now)
            .reduce(|a, b| (a.0 + b.0, a.1 + b.1))
    }

    /// What the pointer's box says of bucket `i`.
    pub fn tip(&self, i: usize) -> Vec<TipRow> {
        // From the top of the stack down, as the chart has them.
        let mut rows: Vec<TipRow> = self
            .machines
            .iter()
            .rev()
            .filter_map(|m| {
                let p = m.points[i].as_ref()?;
                Some(TipRow {
                    colour: Some(m.colour),
                    name: m.name.clone(),
                    figures: figures(p.held_mib, p.cpu_permille),
                })
            })
            .collect();
        match rows.len() {
            0 => rows.push(TipRow {
                colour: None,
                name: "No machine was running".into(),
                figures: Default::default(),
            }),
            1 => {}
            _ => rows.push(TipRow {
                colour: None,
                name: "Together".into(),
                figures: figures(
                    self.together(Measure::Memory, i),
                    self.together(Measure::Cpu, i),
                ),
            }),
        }
        rows
    }
}

fn figures(held_mib: f64, cpu_permille: f64) -> [String; 2] {
    [
        cards::mib(held_mib.round() as u64),
        cards::percent(cpu_permille.round() as u32),
    ]
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TipRow {
    pub colour: Option<usize>,
    pub name: String,
    pub figures: [String; 2],
}

/// The table's columns after the machine's name.
pub const COLUMNS: [(&str, f64); 5] = [
    ("Memory now", 84.0),
    ("Highest", 72.0),
    ("CPU now", 68.0),
    ("Average while running", 136.0),
    ("Ran for", 92.0),
];
pub const COLUMN_GAP: f64 = 12.0;
/// The least the name is given before a column goes.
const NAME_MIN: f64 = 120.0;

/// Which of [`COLUMNS`] fit in `width` points: the average goes first, then the highest.
pub fn columns(width: f64) -> &'static [usize] {
    const SETS: [&[usize]; 3] = [&[0, 1, 2, 3, 4], &[0, 1, 2, 4], &[0, 2, 4]];
    SETS.into_iter()
        .find(|set| {
            let taken: f64 = set.iter().map(|&c| COLUMNS[c].1 + COLUMN_GAP).sum();
            taken + NAME_MIN <= width
        })
        .unwrap_or(SETS[2])
}

/// A machine's figures, in [`COLUMNS`]' order.
pub fn table_row(m: &Machine) -> [String; 5] {
    let dash = || "—".to_string();
    [
        m.now.map_or_else(dash, |(held, _)| cards::mib(held)),
        cards::mib(m.highest_mib),
        m.now.map_or_else(dash, |(_, cpu)| cards::percent(cpu)),
        cards::percent(m.average_permille),
        duration(m.ran_secs),
    ]
}

/// "12 h 55 min", "40 min", "under 1 min", to the nearest minute.
fn duration(secs: i64) -> String {
    let mins = (secs + 30) / 60;
    match (mins / 60, mins % 60) {
        (0, 0) => "under 1 min".into(),
        (0, m) => format!("{m} min"),
        (h, 0) => format!("{h} h"),
        (h, m) => format!("{h} h {m:02} min"),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::runtime_ctl::Usage;
    use crate::vmlib::bundle::VmBundle;
    use crate::vmlib::runtime::MachineState;

    /// On a bucket's edge, for every range.
    const NOW: i64 = 1_800_000_000;

    /// A machine that ran from `from` to `to` seconds before [`NOW`], holding `held` MiB.
    fn ran(name: &str, held: u64, cpu: u32, spans: &[(i64, i64)]) -> VmRow {
        let mut samples = Vec::new();
        for &(from, to) in spans {
            let mut at = NOW - from + 30;
            while at <= NOW - to {
                samples.push(Sample {
                    at,
                    secs: 30,
                    held_mib: held,
                    cpu_permille: cpu,
                });
                at += 30;
            }
        }
        VmRow {
            bundle: VmBundle::new(format!("/lib/{name}.liminavm")),
            name: name.into(),
            history: Some(History {
                day: Arc::new(samples),
                recent: Arc::default(),
            }),
            ..VmRow::for_test()
        }
    }

    fn day(rows: &[VmRow]) -> Picture {
        picture(rows, Range::Day, NOW, 32 * 1024).unwrap()
    }

    #[test]
    fn a_stopped_machine_shows_when_it_ran_and_what_it_took() {
        let p = day(&[ran("A", 4096, 100, &[(7200, 3600)])]);
        let m = &p.machines[0];
        assert_eq!(m.points.iter().flatten().count(), 12);
        assert_eq!(
            m.points.iter().flatten().next().unwrap(),
            &Point {
                held_mib: 4096.0,
                cpu_permille: 100.0
            }
        );
        assert_eq!(
            p.bucket_at(NOW - 7200),
            m.points.iter().position(Option::is_some)
        );
        assert_eq!(table_row(m), ["—", "4.0 GB", "—", "10%", "1 h"]);
        assert_eq!(p.memory_line(), "none of this Mac’s 32 GB held now");
        assert_eq!(p.cpu_line(), "none of this Mac now");
    }

    /// Only machines with something in the range are on the page, and only that part of it counts.
    #[test]
    fn the_range_cuts_what_ran_before_it() {
        let rows = [
            ran("Old", 1024, 10, &[(7200, 5400)]),
            ran("Both", 1024, 10, &[(7200, 5400), (4500, 1800)]),
        ];
        let p = picture(&rows, Range::Hour, NOW, 32 * 1024).unwrap();
        assert_eq!(p.machines.len(), 1);
        let ran = p.machines[0].ran_secs;
        assert!((1770..=1800).contains(&ran), "{ran}");
        assert_eq!(day(&rows).machines[1].ran_secs, 1800 + 2700);
    }

    /// A machine started moments ago is there before its first line is written, and a running
    /// one's newest seconds come from its supervisor.
    #[test]
    fn a_running_machine_reaches_up_to_now() {
        let up = |row: VmRow| VmRow {
            state: MachineState::Running { pid: 1 },
            usage: Some(Usage {
                held_mib: 2048,
                in_use_mib: None,
                cpu_permille: 300,
            }),
            ..row
        };
        let p = day(&[up(ran("New", 0, 0, &[]))]);
        assert_eq!(p.machines[0].now, Some((2048, 300)));
        assert_eq!(p.machines[0].points.iter().flatten().count(), 1);
        let m = &day(&[up(ran("On", 1024, 100, &[(3600, 10)]))]).machines[0];
        assert_eq!(m.highest_mib, 2048);
        assert!((3585..=3600).contains(&m.ran_secs), "{}", m.ran_secs);
    }

    /// The five-minute view has a point for every reading, none twice for being in the file too,
    /// and the file's own for a run that ended before these readings began.
    #[test]
    fn the_shortest_view_shows_every_reading() {
        let mut row = ran("A", 1000, 100, &[(280, 220), (120, 0)]);
        let recent = (1..=60)
            .map(|i| Sample {
                at: NOW - 120 + 2 * i,
                secs: 2,
                held_mib: 2000,
                cpu_permille: if i == 30 { 900 } else { 0 },
            })
            .collect();
        row.history.as_mut().unwrap().recent = Arc::new(recent);
        let rows = [row];
        let p = picture(&rows, Range::Minutes, NOW, 32 * 1024).unwrap();
        let m = &p.machines[0];
        assert_eq!(m.ran_secs, 60 + 120);
        let shown: Vec<f64> = m.points.iter().flatten().map(|p| p.held_mib).collect();
        assert_eq!(shown.len(), 30 + 60);
        assert_eq!((shown[0], shown[89]), (1000.0, 2000.0));
        let spikes = m
            .points
            .iter()
            .flatten()
            .filter(|p| p.cpu_permille == 900.0);
        assert_eq!(spikes.count(), 1);
        // The longer views stay with the file.
        assert_eq!(day(&rows).machines[0].highest_mib, 1000);
    }

    /// The page was left while a machine ran, and opened again after it stopped: what it did
    /// meanwhile is there, once.
    #[test]
    fn a_run_that_ended_unwatched_is_whole() {
        let mut row = ran("A", 1000, 100, &[(280, 40)]);
        // Asked last between two of the file's lines.
        let recent = (0..50).map(|i| Sample {
            at: NOW - 278 + 2 * i,
            secs: 2,
            held_mib: 1000,
            cpu_permille: 100,
        });
        row.history.as_mut().unwrap().recent = Arc::new(recent.collect());
        let p = picture(&[row], Range::Minutes, NOW, 32 * 1024).unwrap();
        assert_eq!(p.machines[0].ran_secs, 240);
        assert_eq!(p.machines[0].points.iter().flatten().count(), 120);
    }

    /// Second by second, with two machines read at different moments: the chart reaches its right
    /// edge for both of them every time it is drawn, so it never shifts first and fills in later.
    /// In the five-minute view a point, once drawn, also keeps its height.
    #[test]
    fn the_chart_never_moves_ahead_of_what_it_shows() {
        for range in [Range::Minutes, Range::Hour, Range::Day] {
            let mut drawn = std::collections::HashMap::new();
            for now in NOW..NOW + 700 {
                let rows = [0, 1].map(|m| {
                    // Every 2.1 seconds or so, and told to the page up to a second late.
                    let at = |i: i64| NOW - 360 + (i * 21 + 7 * m) / 10;
                    let recent: Vec<Sample> = (1..)
                        .map(|i| Sample {
                            at: at(i),
                            secs: at(i) - at(i - 1),
                            held_mib: 1000 + 100 * (i as u64 % 7),
                            cpu_permille: 0,
                        })
                        .take_while(|s| s.at < now)
                        .collect();
                    let mut row = ran("M", 1000, 0, &[(7200, 0)]);
                    let history = row.history.as_mut().unwrap();
                    let mut day = (*history.day).clone();
                    day.extend(
                        (1..)
                            .map(|i| Sample {
                                at: NOW + 31 * i,
                                secs: 31,
                                ..day[0]
                            })
                            .take_while(|s| s.at < now)
                            .collect::<Vec<_>>(),
                    );
                    history.day = Arc::new(day);
                    row.state = MachineState::Running { pid: 1 };
                    row.usage = Some(Usage {
                        held_mib: recent.last().unwrap().held_mib,
                        in_use_mib: None,
                        cpu_permille: 0,
                    });
                    history_set(&mut row, recent);
                    row
                });
                let p = picture(&rows, range, now, 32 * 1024).unwrap();
                for (m, machine) in p.machines.iter().enumerate() {
                    assert!(
                        machine.points.last().unwrap().is_some(),
                        "{range:?}: nothing at the edge at {}",
                        now - NOW
                    );
                    if range == Range::Minutes {
                        for (i, point) in machine.points.iter().enumerate() {
                            let was = drawn.entry((m, p.time(i))).or_insert(*point);
                            assert_eq!(was, point, "{} at {}", p.time(i) - NOW, now - NOW);
                        }
                        // And it is not far behind either.
                        assert!(now - p.time(p.buckets() - 1) <= 7);
                    }
                }
            }
        }
    }

    fn history_set(row: &mut VmRow, recent: Vec<Sample>) {
        row.history.as_mut().unwrap().recent = Arc::new(recent);
    }

    /// Suspended in its window a machine has a supervisor and no guest: it holds nothing.
    #[test]
    fn a_parked_machine_is_not_running() {
        let row = VmRow {
            state: MachineState::Parked { pid: 1 },
            usage: Some(Usage::default()),
            ..ran("P", 1024, 10, &[(3600, 1800)])
        };
        assert_eq!(day(&[row]).machines[0].now, None);
    }

    #[test]
    fn nothing_is_said_before_the_histories_are_read() {
        let row = VmRow {
            history: None,
            ..VmRow::for_test()
        };
        assert_eq!(picture(&[row], Range::Day, NOW, 1024), None);
        assert_eq!(day(&[]).machines, []);
    }

    /// The bands stand on each other: at every place one ends, the next begins at that height.
    #[test]
    fn the_bands_meet() {
        let p = day(&[
            ran("A", 4096, 100, &[(36000, 18000), (9000, 3000)]),
            ran("B", 2048, 400, &[(27000, 6000)]),
        ]);
        let [a, b] = [0, 1].map(|m| p.band(Measure::Memory, m));
        assert_eq!((a.len(), b.len()), (2, 1));
        for e in &b[0] {
            // At a step an edge has two heights; one of A's must be where B stands.
            let under: Vec<f64> = a
                .iter()
                .flatten()
                .filter(|u| u.x == e.x)
                .map(|u| u.above)
                .collect();
            assert!(
                under.contains(&e.below) || (e.below == 0.0 && under.len() < 2),
                "at {}: {under:?} under {}",
                e.x,
                e.below
            );
            assert_eq!(e.above - e.below, 2048.0);
        }
        // A stretch reaches the edges of its first and last buckets.
        assert_eq!(a[0][0].x.fract(), 0.0);
        assert_eq!(a[0].last().unwrap().x - a[0][0].x, 60.0);
        // And a machine that ran for a moment is still something to see.
        let short = day(&[ran("S", 1, 1, &[(600, 570)])]);
        let piece = &short.band(Measure::Cpu, 0)[0];
        assert_eq!(piece.last().unwrap().x - piece[0].x, 1.0);
    }

    #[test]
    fn the_pointer_box_reads_down_the_stack_and_adds_up() {
        let p = day(&[
            ran("A", 4096, 180, &[(3600, 0)]),
            ran("B", 2048, 540, &[(1800, 0)]),
        ]);
        let last = p.bucket_at(NOW - 60).unwrap();
        let rows = p.tip(last);
        let names: Vec<_> = rows.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["B", "A", "Together"]);
        assert_eq!(rows[2].figures, ["6.0 GB", "72%"]);
        assert_eq!(p.tip(p.bucket_at(NOW - 2400).unwrap()).len(), 1);
        assert_eq!(p.tip(0)[0].name, "No machine was running");
    }

    #[test]
    fn the_scale_is_the_mac() {
        let p = day(&[ran("A", 4096, 100, &[(3600, 0)])]);
        let labels = |m| p.ticks(m).into_iter().map(|t| t.1).collect::<Vec<_>>();
        assert_eq!(labels(Measure::Memory), ["0", "8", "16", "24", "32 GB"]);
        assert_eq!(labels(Measure::Cpu), ["0", "25", "50", "75", "100%"]);
        let small = picture(&[], Range::Day, NOW, 18 * 1024).unwrap();
        assert_eq!(small.ticks(Measure::Memory)[1].1, "4.5");
        assert_eq!(p.top(Measure::Memory), 32.0 * 1024.0);
        let over = day(&[ran("A", 40 * 1024, 100, &[(3600, 0)])]);
        assert_eq!(over.top(Measure::Memory), 40.0 * 1024.0);
    }

    #[test]
    fn a_narrow_table_drops_columns() {
        assert_eq!(columns(746.0).len(), 5);
        // The window at its narrowest.
        assert_eq!(columns(486.0), [0, 1, 2, 4]);
        assert_eq!(columns(388.0), [0, 2, 4]);
    }

    #[test]
    fn durations_read_as_a_person_says_them() {
        let said = [29, 59, 2400, 3585, 46500].map(duration);
        assert_eq!(
            said,
            ["under 1 min", "1 min", "40 min", "1 h", "12 h 55 min"]
        );
    }
}
