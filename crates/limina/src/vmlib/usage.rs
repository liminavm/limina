// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! What a machine cost the Mac over the last day: `run/usage` in its bundle.
//!
//! The supervisor writes it, because it is the one process that is there whenever the machine
//! runs; the control center's Resources page reads it, for stopped machines too. One line per
//! [`EVERY`] of running, `<when it ended, Unix seconds> <seconds covered> <MiB held, the highest>
//! <CPU, thousandths of the Mac, the average>`. A stretch without lines is one the machine did
//! not run in. Lines older than [`KEEP_SECS`] are dropped, so the file stays under 100 kB.
//!
//! The last few minutes are also kept reading by reading ([`Recent`]), in the supervisor's memory:
//! the page's shortest view asks a running machine for them (`runtime_ctl`'s `recent`).

use std::collections::VecDeque;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::runtime_ctl::Usage;

/// How much running one line covers.
pub const EVERY: Duration = Duration::from_secs(30);

/// How far back lines are kept: the day the page shows, and an hour to spare.
pub const KEEP_SECS: i64 = 25 * 3600;

/// How many lines the file may hold before the old ones are dropped: a full [`KEEP_SECS`] and a
/// few hours more, so that it is not rewritten at every line.
const MAX_LINES: usize = 3600;

/// How far the wall clock may stray from the time a reading took before the two are no longer
/// one stretch: the Mac slept, or its clock was set.
const CLOCK_SLACK_SECS: f64 = 5.0;

/// One line: what the machine cost over the `secs` seconds up to `at`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sample {
    pub at: i64,
    pub secs: i64,
    pub held_mib: u64,
    pub cpu_permille: u32,
}

impl Sample {
    pub fn line(&self) -> String {
        format!(
            "{} {} {} {}\n",
            self.at, self.secs, self.held_mib, self.cpu_permille
        )
    }

    /// `None` for anything but a whole line: one cut short by a crash, or a newer format's.
    pub fn parse(line: &str) -> Option<Sample> {
        let mut f = line.split(' ');
        let s = Sample {
            at: f.next()?.parse().ok()?,
            secs: f.next()?.parse().ok()?,
            held_mib: f.next()?.parse().ok()?,
            cpu_permille: f.next()?.parse().ok()?,
        };
        (f.next().is_none() && s.secs > 0 && s.secs <= KEEP_SECS).then_some(s)
    }
}

/// The samples in the file at `path`, oldest first. A missing or unreadable file has none.
pub fn load(path: &Path) -> Vec<Sample> {
    let bytes = std::fs::read(path).unwrap_or_default();
    let text = String::from_utf8_lossy(&bytes);
    // Whole lines only: the last piece is empty, or a line still being written.
    let whole = text.rsplit_once('\n').map_or("", |(lines, _)| lines);
    let mut all: Vec<Sample> = whole.lines().filter_map(Sample::parse).collect();
    all.sort_by_key(|s| s.at);
    all
}

/// How long [`Recent`] keeps a reading: the five minutes the page shows, and some to spare.
const RECENT_SECS: i64 = 330;

/// The last few minutes, a sample per reading.
#[derive(Default)]
pub struct Recent {
    samples: VecDeque<Sample>,
    /// When the last reading was, if the next follows on from it.
    last: Option<i64>,
}

impl Recent {
    pub const fn new() -> Self {
        Recent {
            samples: VecDeque::new(),
            last: None,
        }
    }

    /// As [`Recorder::note`].
    pub fn note(&mut self, reading: Option<(Usage, Duration)>, now: i64) {
        while self
            .samples
            .front()
            .is_some_and(|s| s.at <= now - RECENT_SECS || s.at > now)
        {
            self.samples.pop_front();
        }
        let Some((usage, took)) = reading else {
            self.last = None;
            return;
        };
        let took = took.as_secs_f64();
        // Up to the reading before it by the clock, which is in whole seconds: rounding each
        // reading's own time would leave a second between some of them that nothing covers.
        let secs = self
            .last
            .map(|last| now - last)
            .filter(|&s| (s as f64 - took).abs() <= CLOCK_SLACK_SECS)
            .unwrap_or(took.round() as i64);
        if secs > 0 {
            self.samples.push_back(Sample {
                at: now,
                secs,
                held_mib: usage.held_mib,
                cpu_permille: usage.cpu_permille,
            });
        }
        self.last = Some(now);
    }

    pub fn samples(&self) -> impl Iterator<Item = &Sample> {
        self.samples.iter()
    }
}

/// The stretch a line is being gathered over.
struct Stretch {
    /// When its last reading was taken.
    at: i64,
    secs: f64,
    held_mib: u64,
    /// CPU, thousandths of the Mac times seconds.
    cpu: f64,
}

/// Writes a run's readings to its file.
pub struct Recorder {
    path: PathBuf,
    stretch: Option<Stretch>,
    /// How many lines the file has, once it has been looked at.
    lines: Option<usize>,
    failed: bool,
}

impl Recorder {
    pub fn new(path: PathBuf) -> Self {
        Recorder {
            path,
            stretch: None,
            lines: None,
            failed: false,
        }
    }

    /// A reading taken at `now` (Unix seconds) of the `took` before it; `None` while there is no
    /// guest to read.
    pub fn note(&mut self, reading: Option<(Usage, Duration)>, now: i64) {
        let Some((usage, took)) = reading else {
            self.finish();
            return;
        };
        let took = took.as_secs_f64();
        if self
            .stretch
            .as_ref()
            .is_some_and(|s| ((now - s.at) as f64 - took).abs() > CLOCK_SLACK_SECS)
        {
            self.finish();
        }
        let s = self.stretch.get_or_insert(Stretch {
            at: now,
            secs: 0.0,
            held_mib: 0,
            cpu: 0.0,
        });
        s.at = now;
        s.secs += took;
        s.held_mib = s.held_mib.max(usage.held_mib);
        s.cpu += f64::from(usage.cpu_permille) * took;
        if s.secs >= EVERY.as_secs_f64() {
            self.finish();
        }
    }

    /// Write what has been gathered, if anything.
    pub fn finish(&mut self) {
        let Some(s) = self.stretch.take() else {
            return;
        };
        if s.secs <= 0.0 {
            return;
        }
        let sample = Sample {
            at: s.at,
            secs: (s.secs.round() as i64).max(1),
            held_mib: s.held_mib,
            cpu_permille: (s.cpu / s.secs).round() as u32,
        };
        match self.append(&sample) {
            Ok(()) => self.failed = false,
            // Once: a full disk would otherwise say so twice a minute.
            Err(e) if !self.failed => {
                self.failed = true;
                log::warn!("cannot keep the usage history {}: {e}", self.path.display());
            }
            Err(_) => {}
        }
    }

    fn append(&mut self, sample: &Sample) -> std::io::Result<()> {
        if self.lines.is_none_or(|n| n >= MAX_LINES) {
            return self.rewrite(sample);
        }
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(&self.path)?;
        f.write_all(sample.line().as_bytes())?;
        self.lines = self.lines.map(|n| n + 1);
        Ok(())
    }

    /// Write the file anew: the lines still worth keeping, then `sample`. Also what a run's first
    /// line does, so that a line the last run left half written does not spoil it.
    fn rewrite(&mut self, sample: &Sample) -> std::io::Result<()> {
        let mut kept = load(&self.path);
        // A clock that was ahead left lines from the future, which would never grow old.
        kept.retain(|s| s.at > sample.at - KEEP_SECS && s.at < sample.at);
        kept.push(*sample);
        let text: String = kept.iter().map(Sample::line).collect();
        let tmp = self.path.with_extension("new");
        std::fs::write(&tmp, text)?;
        std::fs::rename(&tmp, &self.path)?;
        self.lines = Some(kept.len());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("limina-usage-{tag}-{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("usage")
    }

    fn reading(held_mib: u64, cpu_permille: u32, secs: u64) -> Option<(Usage, Duration)> {
        Some((
            Usage {
                held_mib,
                in_use_mib: None,
                cpu_permille,
            },
            Duration::from_secs(secs),
        ))
    }

    #[test]
    fn a_line_covers_half_a_minute_its_highest_memory_and_average_cpu() {
        let path = scratch("line");
        let mut r = Recorder::new(path.clone());
        for i in 1..=15 {
            let (held, cpu) = if i <= 5 { (900, 300) } else { (700, 0) };
            r.note(reading(held, cpu, 2), 1000 + 2 * i);
        }
        assert_eq!(
            load(&path),
            [Sample {
                at: 1030,
                secs: 30,
                held_mib: 900,
                cpu_permille: 100
            }]
        );
    }

    /// A guest that goes away (a stop, a suspend) leaves its last seconds behind at once.
    #[test]
    fn the_end_of_a_run_is_written() {
        let path = scratch("end");
        let mut r = Recorder::new(path.clone());
        r.note(reading(500, 40, 2), 1000);
        r.note(reading(500, 40, 2), 1002);
        r.note(None, 1004);
        r.note(None, 1006);
        let all = load(&path);
        assert_eq!(all.len(), 1);
        assert_eq!((all[0].at, all[0].secs), (1002, 4));
    }

    /// The Mac slept between two readings: the time asleep belongs to neither line.
    #[test]
    fn a_sleep_ends_the_stretch_where_it_began() {
        let path = scratch("sleep");
        let mut r = Recorder::new(path.clone());
        r.note(reading(500, 40, 2), 1000);
        r.note(reading(500, 40, 2), 9000);
        r.note(None, 9002);
        let ends: Vec<_> = load(&path).iter().map(|s| (s.at, s.secs)).collect();
        assert_eq!(ends, [(1000, 2), (9000, 2)]);
    }

    /// Old lines, lines from the future and half a line all go when a run begins.
    #[test]
    fn a_run_begins_by_dropping_what_is_not_worth_keeping() {
        let path = scratch("trim");
        let now = 1_000_000;
        let line = |at: i64| format!("{at} 30 100 5\n");
        let text = format!(
            "{}{}{}99999",
            line(now - KEEP_SECS - 1),
            line(now - 60),
            line(now + 500)
        );
        std::fs::write(&path, text).unwrap();
        let mut r = Recorder::new(path.clone());
        r.note(reading(100, 5, 30), now);
        r.note(reading(100, 5, 30), now + 30);
        let ats: Vec<_> = load(&path).iter().map(|s| s.at).collect();
        assert_eq!(ats, [now - 60, now, now + 30]);
    }

    /// A run of many days: the file never holds much more than the time it keeps.
    #[test]
    fn a_long_run_stays_small() {
        let path = scratch("long");
        let mut r = Recorder::new(path.clone());
        let mut most = 0;
        for i in 0..(MAX_LINES as i64 + 200) {
            r.note(reading(100, 5, 30), 30 * i);
            if i >= MAX_LINES as i64 - 2 {
                most = most.max(load(&path).len());
            }
        }
        assert_eq!(most, MAX_LINES);
        let all = load(&path);
        assert!(all.len() < MAX_LINES);
        let span = all.last().unwrap().at - all[0].at;
        assert!(span >= 24 * 3600, "a whole day is kept: {span}");
    }

    /// Readings a little over two seconds apart land on whole seconds two or three apart; the
    /// samples cover all of it, each second once.
    #[test]
    fn the_recent_readings_leave_no_second_out() {
        let mut r = Recent::new();
        let mut at = 1000;
        for i in 0..400 {
            at += if i % 7 == 0 { 3 } else { 2 };
            r.note(
                reading(100, 5, 0).map(|(u, _)| (u, Duration::from_millis(2140))),
                at,
            );
        }
        let all: Vec<Sample> = r.samples().copied().collect();
        for w in all.windows(2) {
            assert_eq!(w[0].at, w[1].at - w[1].secs);
        }
        let span = at - (all[0].at - all[0].secs);
        assert!((300..=335).contains(&span), "{span}");
        // A pause belongs to no sample, and neither does a sleep.
        r.note(None, at + 2);
        r.note(reading(100, 5, 2), at + 60);
        r.note(reading(100, 5, 2), at + 9000);
        assert_eq!(r.samples().map(|s| s.secs).collect::<Vec<_>>(), [2]);
    }

    #[test]
    fn a_missing_or_garbled_file_has_no_samples() {
        let path = scratch("garbled");
        assert_eq!(load(&path), []);
        std::fs::write(
            &path,
            b"\xff\xfe\n12 0 1 1\n1 2 3\n1 2 3 4 5\n9 30 1 2\n7 3",
        )
        .unwrap();
        assert_eq!(load(&path).len(), 1);
    }
}
