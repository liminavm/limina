// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! The Mac's own encoder, through the process that guards it.
//!
//! **This can take the Mac down.** Nothing here runs unless `LIMINA_REAL_ENCODER` names the steps to
//! run, `all` or some of them with commas between, and only whoever may have the Mac panic says so:
//!
//! ```text
//! LIMINA_REAL_ENCODER=first cargo test -p limina-encoder --test real -- --nocapture
//! ```
//!
//! The steps go from what has been done most to what has been done least, and the first thing wrong
//! ends the run. What is about to be tried is on disk before it is, in `target/encoder-runs/log.txt`,
//! with the coded streams and the pictures that went in beside it for a decoder to compare:
//!
//! ```text
//! ffmpeg -i X.h264 -f rawvideo -pix_fmt nv12 -s WxH -i X.yuv -lavfi psnr -f null -
//! ```
//!
//! The encoder's process is never killed from here, whatever becomes of the run.

use std::fs::File;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use limina_encoder::backend::Backend;
use limina_encoder::client::{Helper, Stream};
use limina_encoder::proto::{Frame, OUTPUT_BYTES, Profile, Rate, StreamSpec};
use limina_mach::Port;

mod common;

type Step = (&'static str, fn(&mut Run));

const STEPS: [Step; 9] = [
    ("first", first),
    ("steady", steady),
    ("keys", keys),
    ("rates", rates),
    ("shapes", shapes),
    ("small", small),
    ("sessions", sessions),
    ("speed", speed),
    ("long", long),
];

/// How many of a stream's frames have their pictures kept, for the comparison.
const KEPT: u32 = 30;
/// Pictures a stream goes around.
const PICTURES: u32 = 8;

struct Run {
    helper: Arc<Helper>,
    dir: PathBuf,
    log: File,
}

/// One stream to encode.
struct Plan<'a> {
    name: &'a str,
    profile: Profile,
    width: u32,
    height: u32,
    frames: u32,
    /// Whether a frame has to be an IDR. The first always is.
    key: fn(u32) -> bool,
    /// Bits and frames per second, at a frame.
    rate: fn(u32) -> (u32, u32),
    /// How long there is for a frame, where the run keeps to a pace.
    pace: Option<Duration>,
}

impl Default for Plan<'_> {
    fn default() -> Self {
        Plan {
            name: "",
            profile: Profile::High,
            width: 1280,
            height: 720,
            frames: 60,
            key: |_| false,
            rate: |_| (8_000_000, 60),
            pace: None,
        }
    }
}

#[test]
fn the_macs_encoder() {
    let Ok(asked) = std::env::var("LIMINA_REAL_ENCODER") else {
        eprintln!("skipping: the Mac's encoder is used only where LIMINA_REAL_ENCODER says so");
        return;
    };
    let asked: Vec<&str> = asked.split(',').collect();
    for name in &asked {
        let known = *name == "all" || STEPS.iter().any(|(step, _)| step == name);
        assert!(known, "no step is called {name:?}");
    }
    assert!(common::has_gui_domain(), "no gui domain to load a job into");
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/encoder-runs");
    std::fs::create_dir_all(&dir).expect("making the run's folder");
    let log = File::options()
        .create(true)
        .append(true)
        .open(dir.join("log.txt"))
        .expect("the log");
    let exe = env!("CARGO_BIN_EXE_limina-encoder").into();
    let helper = Helper::new(exe, Backend::VideoToolbox);
    let mut run = Run { helper, dir, log };
    for (name, step) in STEPS {
        if asked.contains(&name) || asked == ["all"] {
            run.say(&format!("== {name}"));
            step(&mut run);
        }
    }
    run.say("== done");
}

fn first(run: &mut Run) {
    run.encode(&Plan {
        name: "first",
        frames: 1,
        ..Plan::default()
    });
}

/// What had finished cleanly before there was a step to do it.
fn steady(run: &mut Run) {
    run.encode(&Plan {
        name: "steady-720",
        ..Plan::default()
    });
    run.encode(&Plan {
        name: "steady-1080",
        width: 1920,
        height: 1080,
        ..Plan::default()
    });
    run.encode(&Plan {
        name: "steady-2160",
        width: 3840,
        height: 2160,
        rate: |_| (33_000_000, 60),
        ..Plan::default()
    });
}

fn keys(run: &mut Run) {
    run.encode(&Plan {
        name: "keys",
        frames: 90,
        key: |n| n % 30 == 0 || n == 31,
        ..Plan::default()
    });
}

fn rates(run: &mut Run) {
    run.encode(&Plan {
        name: "rates",
        frames: 180,
        rate: |n| match n / 60 {
            0 => (8_000_000, 60),
            1 => (1_000_000, 30),
            _ => (20_000_000, 60),
        },
        ..Plan::default()
    });
    run.encode(&Plan {
        name: "rate-lowest",
        rate: |_| (100_000, 1),
        ..Plan::default()
    });
    run.encode(&Plan {
        name: "rate-highest",
        width: 1920,
        height: 1080,
        rate: |_| (100_000_000, 60),
        ..Plan::default()
    });
}

fn shapes(run: &mut Run) {
    for (name, profile) in [
        ("baseline", Profile::Baseline),
        ("main", Profile::Main),
        ("high", Profile::High),
    ] {
        run.encode(&Plan {
            name,
            profile,
            ..Plan::default()
        });
    }
    for (width, height) in [
        (1920, 1088),
        (1366, 768),
        (854, 480),
        (1080, 1920),
        (640, 362),
        (322, 242),
        (176, 144),
    ] {
        run.encode(&Plan {
            name: &format!("shape-{width}x{height}"),
            width,
            height,
            rate: |_| (2_000_000, 30),
            ..Plan::default()
        });
    }
}

fn small(run: &mut Run) {
    for (width, height) in [(128, 96), (64, 64), (32, 32), (16, 16)] {
        run.encode(&Plan {
            name: &format!("small-{width}x{height}"),
            width,
            height,
            rate: |_| (500_000, 30),
            ..Plan::default()
        });
    }
}

fn sessions(run: &mut Run) {
    for n in 0..12 {
        run.encode(&Plan {
            name: &format!("session-{n}"),
            width: if n % 2 == 0 { 1280 } else { 1920 },
            height: if n % 2 == 0 { 720 } else { 1080 },
            frames: 5,
            ..Plan::default()
        });
    }
}

/// The same stream as fast as it goes, and with a frame due every 60th and every 30th of a second.
fn speed(run: &mut Run) {
    for (name, pace) in [
        ("speed-flat-out", None),
        ("speed-60", Some(Duration::from_micros(16_667))),
        ("speed-30", Some(Duration::from_micros(33_333))),
    ] {
        run.encode(&Plan {
            name,
            width: 1920,
            height: 1080,
            frames: 600,
            pace,
            ..Plan::default()
        });
    }
}

fn long(run: &mut Run) {
    run.encode(&Plan {
        name: "long",
        width: 1920,
        height: 1080,
        frames: 60 * 120,
        key: |n| n % 120 == 0,
        pace: Some(Duration::from_micros(16_667)),
        ..Plan::default()
    });
}

fn draw(n: u32) -> impl Fn(usize, usize, usize) -> u8 {
    let n = n as usize;
    move |plane, x, y| match plane {
        0 => 16 + ((x + y + n * 4) % 220) as u8,
        // Pairs of Cb and Cr.
        _ if x % 2 == 0 => 64 + ((x / 2 + n) % 128) as u8,
        _ => 64 + ((y + n) % 128) as u8,
    }
}

impl Run {
    fn say(&mut self, what: &str) {
        eprintln!("{what}");
        writeln!(self.log, "{what}").expect("writing the log");
        // On the disk, and not only in the system's hands, by the time it is tried.
        self.log.sync_all().expect("syncing the log");
    }

    fn open(&mut self, spec: &StreamSpec) -> Stream {
        let deadline = Instant::now() + Duration::from_secs(110);
        loop {
            match self.helper.open(spec) {
                Ok(stream) => return stream,
                Err(why)
                    if (why.contains("still starting") || why.contains("too many videos"))
                        && Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(200));
                }
                Err(why) => {
                    self.say(&format!("   NO STREAM: {why}"));
                    panic!("no stream: {why}");
                }
            }
        }
    }

    fn encode(&mut self, plan: &Plan<'_>) {
        let Plan {
            name,
            profile,
            width,
            height,
            frames,
            ..
        } = *plan;
        self.say(&format!(
            "-- {name}: {width}x{height} {profile:?}, {frames} frames, from {:?}",
            (plan.rate)(0)
        ));
        let pictures: Vec<_> = (0..PICTURES.min(frames))
            .map(|n| common::drawn(width, height, draw(n)).0)
            .collect();
        let spec = StreamSpec {
            profile,
            width,
            height,
        };
        let mut stream = self.open(&spec);
        let (mut coded, mut took) = (Vec::new(), Vec::new());
        let began = Instant::now();
        for n in 0..frames {
            if let Some(pace) = plan.pace {
                std::thread::sleep((pace * n).saturating_sub(began.elapsed()));
            }
            let (bits_per_second, fps) = (plan.rate)(n);
            let key = n == 0 || (plan.key)(n);
            let frame = Frame {
                key,
                rate: Rate {
                    bits_per_second,
                    frames: (fps, 1),
                },
                room: OUTPUT_BYTES as u32,
            };
            let picture = &pictures[(n % PICTURES) as usize];
            // SAFETY: a send right just made, and given to nobody else.
            let port = unsafe { Port::from_send(picture.create_mach_port()) };
            let start = Instant::now();
            match stream.encode(&frame, port) {
                Ok(unit) => {
                    took.push(start.elapsed());
                    let sets = unit.get(4).is_some_and(|header| header & 0x1f == 7);
                    if sets != key {
                        self.say(&format!("   frame {n}: key {key}, and sets {sets}"));
                        panic!("{name}: frame {n} is not what was asked for");
                    }
                    coded.extend(unit);
                }
                Err(lost) => {
                    let after = start.elapsed();
                    self.say(&format!("   FRAME {n} LOST after {after:?}: {lost:?}"));
                    panic!("{name}: frame {n}: {lost:?}");
                }
            }
        }
        drop(stream);
        let elapsed = began.elapsed().as_secs_f64();
        let tenths: Vec<String> = took
            .chunks(took.len().div_ceil(10))
            .map(|part| {
                let mut part = part.to_vec();
                part.sort();
                format!("{:.1}", part[part.len() / 2].as_secs_f64() * 1e3)
            })
            .collect();
        self.say(&format!(
            "   {:.1} frames a second; ms a frame, by tenths of the run: {}",
            f64::from(frames) / elapsed,
            tenths.join(" ")
        ));
        took.sort();
        let at = |part: f64| took[((took.len() - 1) as f64 * part) as usize].as_secs_f64() * 1e3;
        self.say(&format!(
            "   ok: {} bytes; a frame took {:.1} ms, {:.1} at 95%, {:.1} at most",
            coded.len(),
            at(0.5),
            at(0.95),
            at(1.0)
        ));
        let file = |end: &str| self.dir.join(format!("{name}.{end}"));
        std::fs::write(file("h264"), &coded).expect("writing the stream");
        let mut raw = Vec::new();
        for n in 0..frames.min(KEPT) {
            let draw = draw(n % PICTURES);
            for (plane, rows) in [(0, height), (1, height / 2)] {
                for y in 0..rows as usize {
                    raw.extend((0..width as usize).map(|x| draw(plane, x, y)));
                }
            }
        }
        std::fs::write(file("yuv"), &raw).expect("writing the pictures");
    }
}
