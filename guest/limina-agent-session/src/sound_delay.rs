// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! Tell PipeWire how long the host's output takes after our sound device.
//!
//! The device reports it and the driver passes it on in `snd_pcm_delay`, but PipeWire asks ALSA
//! only what is queued, so players hold the picture against a clock that is early by the whole
//! output: 28 ms on a Mac's speakers, about 190 on a Bluetooth headset. The sink's
//! `ProcessLatency` is where PipeWire takes such a figure from outside, so it is copied there.
//!
//! A PipeWire that counts the driver's delay itself says so with an `api.alsa.driver-delay` setting,
//! and gets nothing from us. Neither does a sink whose latency someone else has set.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use serde_json::Value;

/// A smaller change is not worth making every player reschedule.
const MATTERS_NS: u64 = 2_000_000;

/// One reading of a playing stream.
#[derive(Clone, Copy, PartialEq, Debug)]
struct Reading {
    /// When the stream was started, as the kernel prints it: a new sink is a new start.
    started: f64,
    /// What comes after the queue.
    delay_ns: u64,
}

/// The value of `key` in one of ALSA's `key : value` files.
fn field<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    text.lines().find_map(|l| {
        let (k, v) = l.split_once(':')?;
        (k.trim() == key).then_some(v.trim())
    })
}

/// `None` for a stream that is not playing, whose delay is not known.
fn reading(status: &str, hw_params: &str) -> Option<Reading> {
    let frames = |key| field(status, key)?.parse::<i64>().ok();
    if field(status, "state")? != "RUNNING" {
        return None;
    }
    let rate: u64 = field(hw_params, "rate")?.split(' ').next()?.parse().ok()?;
    let queued = frames("appl_ptr")? - frames("hw_ptr")?;
    let after = u64::try_from(frames("delay")? - queued).ok()?;
    Some(Reading {
        started: field(status, "trigger_time")?.parse().ok()?,
        delay_ns: (after * 1_000_000_000).checked_div(rate)?,
    })
}

/// PipeWire's sink over a card.
#[derive(Clone, Copy, PartialEq, Debug)]
struct Sink {
    id: u64,
    latency_ns: u64,
    /// It adds the driver's delay itself.
    counts_delay: bool,
}

/// The sink over ALSA card `card` in what `pw-dump` printed.
fn sink_of(dump: &Value, card: u64) -> Option<Sink> {
    dump.as_array()?.iter().find_map(|o| {
        let info = &o["info"];
        let props = &info["props"];
        // A number in a dump of 1.6, a string in some others.
        let on = &props["api.alsa.pcm.card"];
        let on = on.as_u64().or_else(|| on.as_str()?.parse().ok())?;
        if props["media.class"] != "Audio/Sink" || on != card {
            return None;
        }
        let params = &info["params"];
        let settings = params["Props"].as_array().into_iter().flatten();
        Some(Sink {
            id: o["id"].as_u64()?,
            latency_ns: params["ProcessLatency"][0]["ns"].as_u64().unwrap_or(0),
            counts_delay: settings.filter_map(|p| p["params"].as_array()).any(|p| {
                p.chunks(2)
                    .any(|kv| *kv == ["api.alsa.driver-delay".into(), Value::Bool(true)])
            }),
        })
    })
}

/// What to set the sink's latency to, if anything. `mine` is what we last set.
fn wanted(delay_ns: u64, sink: Sink, mine: Option<u64>) -> Option<u64> {
    let ours = sink.latency_ns == 0 || mine == Some(sink.latency_ns);
    let to = if sink.counts_delay { 0 } else { delay_ns };
    let matters = sink.latency_ns.abs_diff(to) >= MATTERS_NS;
    (ours && matters).then_some(to)
}

/// The cards of our device: `(number, the playback stream's directory)`.
fn cards() -> Vec<(u64, PathBuf)> {
    let Ok(all) = std::fs::read_dir("/sys/class/sound") else {
        return Vec::new();
    };
    all.flatten()
        .filter_map(|e| {
            let name = e.file_name();
            let n = name.to_str()?.strip_prefix("card")?.parse().ok()?;
            let driver = std::fs::read_link(e.path().join("device/driver")).ok()?;
            let ours = driver.file_name()? == "virtio_snd";
            ours.then(|| (n, PathBuf::from(format!("/proc/asound/card{n}/pcm0p/sub0"))))
        })
        .collect()
}

fn read(stream: &Path) -> Option<Reading> {
    let file = |name| std::fs::read_to_string(stream.join(name)).ok();
    reading(&file("status")?, &file("hw_params")?)
}

/// Where the last figure set is kept, for an agent restarted while the sink lives on.
fn note() -> Option<PathBuf> {
    Some(PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?).join("limina-sound-delay"))
}

fn apply(card: u64, delay_ns: u64) -> Result<(), String> {
    let run = |cmd: &mut Command| {
        let out = cmd.stdin(Stdio::null()).output();
        let out = out.map_err(|e| format!("{}: {e}", cmd.get_program().display()))?;
        if !out.status.success() {
            return Err(format!("{}: {}", cmd.get_program().display(), out.status));
        }
        Ok(out.stdout)
    };
    let dump = serde_json::from_slice(&run(&mut Command::new("pw-dump"))?)
        .map_err(|e| format!("pw-dump: {e}"))?;
    let sink = sink_of(&dump, card).ok_or("PipeWire has no sink over our card")?;
    let note = note();
    let mine = note
        .as_ref()
        .and_then(|p| std::fs::read_to_string(p).ok()?.parse().ok());
    let Some(ns) = wanted(delay_ns, sink, mine) else {
        return Ok(());
    };
    if let Some(p) = note {
        // Before the change: a figure of ours that is not noted would pass for someone else's.
        std::fs::write(p, ns.to_string()).map_err(|e| format!("noting the delay: {e}"))?;
    }
    run(Command::new("pw-cli")
        .args(["set-param", &sink.id.to_string(), "ProcessLatency"])
        .arg(format!("{{ ns = {ns} }}")))?;
    eprintln!(
        "limina-agent-session: the host's sound output takes {} ms; PipeWire told",
        ns / 1_000_000
    );
    Ok(())
}

/// Follow the delay of our sound device for as long as the session lasts.
pub fn spawn() {
    std::thread::spawn(|| {
        let mut last: Option<Reading> = None;
        let mut applied: Option<Reading> = None;
        let mut said = String::new();
        loop {
            // A sink that is new has none of what the one before it was told, and the driver knows
            // no delay before the first buffer comes back: two readings that agree.
            let now = cards()
                .into_iter()
                .find_map(|(n, at)| Some((n, read(&at)?)));
            if let Some((card, r)) = now {
                let near = |o: Option<Reading>| {
                    o.is_some_and(|o| {
                        o.started == r.started && o.delay_ns.abs_diff(r.delay_ns) < MATTERS_NS
                    })
                };
                if near(last) && !near(applied) {
                    match apply(card, r.delay_ns) {
                        Ok(()) => applied = Some(r),
                        Err(e) if e != said => {
                            eprintln!("limina-agent-session: sound delay: {e}");
                            said = e;
                        }
                        Err(_) => {}
                    }
                }
            }
            last = now.map(|(_, r)| r);
            std::thread::sleep(Duration::from_secs(if now.is_some() { 1 } else { 3 }));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const STATUS: &str = "state: RUNNING\nowner_pid   : 3719\ntrigger_time: 96.312640209\n\
        tstamp      : 98.263903655\ndelay       : 4418\navail       : 5120\navail_max   : 6144\n\
        -----\nhw_ptr      : 93696\nappl_ptr    : 96768\n";
    const HW: &str = "access: MMAP_INTERLEAVED\nformat: S16_LE\nrate: 48000 (48000/1)\n";

    #[test]
    fn the_delay_is_what_comes_after_the_queue() {
        let r = reading(STATUS, HW).expect("a playing stream");
        assert_eq!(r.delay_ns, 1346 * 1_000_000_000 / 48_000);
        assert_eq!(reading("closed\n", "closed\n"), None);
        assert_eq!(reading(&STATUS.replace("RUNNING", "PREPARED"), HW), None);
    }

    fn dump(latency: u64, setting: Value) -> Value {
        json!([
            { "id": 52, "info": { "props": { "media.class": "Audio/Sink" }, "params": {} } },
            { "id": 58, "info": { "props": { "media.class": "Audio/Source", "api.alsa.pcm.card": 0 } } },
            { "id": 59, "info": {
                "props": { "media.class": "Audio/Sink", "api.alsa.pcm.card": 0 },
                "params": {
                    "ProcessLatency": [{ "quantum": 0.0, "rate": 0, "ns": latency }],
                    "Props": [{ "volume": 1.0 }, { "params": ["api.alsa.headroom", 512, "api.alsa.driver-delay", setting] }]
                } } }
        ])
    }

    #[test]
    fn the_sink_is_the_one_over_our_card() {
        let sink = sink_of(&dump(7, Value::Bool(false)), 0);
        assert_eq!(
            sink,
            Some(Sink {
                id: 59,
                latency_ns: 7,
                counts_delay: false
            })
        );
        assert_eq!(sink_of(&dump(7, Value::Bool(false)), 1), None);
        assert!(sink_of(&dump(0, Value::Bool(true)), 0).is_some_and(|s| s.counts_delay));
    }

    #[test]
    fn a_latency_is_set_once_and_never_over_someone_elses() {
        let sink = |latency_ns, counts_delay| Sink {
            id: 1,
            latency_ns,
            counts_delay,
        };
        let (speakers, headset) = (28_000_000, 187_000_000);
        assert_eq!(wanted(speakers, sink(0, false), None), Some(speakers));
        assert_eq!(
            wanted(speakers, sink(speakers, false), Some(speakers)),
            None
        );
        assert_eq!(
            wanted(headset, sink(speakers, false), Some(speakers)),
            Some(headset)
        );
        assert_eq!(
            wanted(headset, sink(50_000_000, false), Some(speakers)),
            None,
            "set by hand"
        );
        assert_eq!(
            wanted(headset, sink(50_000_000, false), None),
            None,
            "set by hand"
        );
    }

    /// Both would count it twice.
    #[test]
    fn a_pipewire_that_counts_the_delay_is_left_with_none_of_ours() {
        let sink = |latency_ns| Sink {
            id: 1,
            latency_ns,
            counts_delay: true,
        };
        assert_eq!(wanted(187_000_000, sink(0), None), None);
        assert_eq!(
            wanted(187_000_000, sink(28_000_000), Some(28_000_000)),
            Some(0)
        );
    }
}
