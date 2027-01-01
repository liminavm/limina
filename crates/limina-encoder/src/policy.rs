// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! What an encoder may be asked to do.
//!
//! One documented combination of VideoToolbox settings hung the encoder hardware, so nothing here
//! passes a setting through: a request says what it wants, and this picks an entry of a closed list.
//! [`Plan`] is the only thing a backend takes, and only [`Plan::new`] makes one.

use std::time::{Duration, Instant};

use crate::proto::{Profile, Rate, StreamSpec};

/// The largest picture encoded, in either order of asking: what the offer to the guest says and
/// what a request is held to.
pub const MAX_WIDTH: u32 = 3840;
pub const MAX_HEIGHT: u32 = 2160;
/// The smallest, a macroblock.
const MIN_SIDE: u32 = 16;

/// Bits per second. The top is well above what a 2160p recording asks for.
const BITRATE: std::ops::RangeInclusive<u32> = 100_000..=100_000_000;
/// Frames per second. A hint for the rate control and nothing else: frames are encoded as they
/// come.
const FRAME_RATE: std::ops::RangeInclusive<u32> = 1..=60;

/// How long an encoder has for anything it is asked. The slowest frame measured took 24 ms, so this
/// does not fire on a busy Mac.
pub const DEADLINE: Duration = Duration::from_secs(3);

/// The settings an encoder is ever given, each a combination that has been tried on its own.
///
/// `VariableBitRate` and the `VBV*` keys are not here and must not be: that is the combination that
/// hung the encoder.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Setting {
    /// H.264, an average bitrate, no frame reordering, and not in the encoder's "real time".
    H264AverageBitrate,
}

/// One stream as it will be encoded: every number in range, and a setting from the list.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Plan {
    setting: Setting,
    profile: Profile,
    width: u32,
    height: u32,
}

impl Plan {
    /// The plan for what was asked. A size out of range is refused, since a picture of another size
    /// is not what the guest wants.
    pub fn new(asked: &StreamSpec) -> Result<Plan, &'static str> {
        let StreamSpec {
            profile,
            width,
            height,
        } = *asked;
        if width % 2 != 0 || height % 2 != 0 {
            return Err("a 4:2:0 picture has even sides");
        }
        if !(MIN_SIDE..=MAX_WIDTH).contains(&width) || !(MIN_SIDE..=MAX_HEIGHT).contains(&height) {
            return Err("the picture's size is outside what is encoded");
        }
        Ok(Plan {
            setting: Setting::H264AverageBitrate,
            profile,
            width,
            height,
        })
    }

    pub fn setting(&self) -> Setting {
        self.setting
    }

    pub fn profile(&self) -> Profile {
        self.profile
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }
}

/// A rate an encoder is given: in range whatever was asked.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Target {
    bits_per_second: u32,
    frames_per_second: u32,
}

impl Target {
    pub fn new(asked: &Rate) -> Target {
        let (num, den) = asked.frames;
        let frames = num.checked_div(den).unwrap_or(0);
        Target {
            bits_per_second: asked
                .bits_per_second
                .clamp(*BITRATE.start(), *BITRATE.end()),
            frames_per_second: frames.clamp(*FRAME_RATE.start(), *FRAME_RATE.end()),
        }
    }

    pub fn bits_per_second(&self) -> u32 {
        self.bits_per_second
    }

    pub fn frames_per_second(&self) -> u32 {
        self.frames_per_second
    }
}

/// How often a session may be made. A guest that changes its stream at every frame would otherwise
/// make one at every frame, and making them is not something the hardware has been tried at.
pub struct Openings {
    left: u32,
    since: Instant,
}

/// Sessions that may be made at once, after a quiet spell.
const BURST: u32 = 5;
/// How long it takes to earn another.
const EVERY: Duration = Duration::from_secs(2);

impl Openings {
    pub fn new(now: Instant) -> Openings {
        Openings {
            left: BURST,
            since: now,
        }
    }

    /// Whether another may be made now.
    pub fn take(&mut self, now: Instant) -> bool {
        let earned = now.duration_since(self.since).as_millis() / EVERY.as_millis();
        if earned > 0 {
            self.left = BURST.min(
                self.left
                    .saturating_add(u32::try_from(earned).unwrap_or(BURST)),
            );
            self.since = now;
        }
        if self.left == 0 {
            return false;
        }
        self.left -= 1;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(width: u32, height: u32) -> StreamSpec {
        StreamSpec {
            profile: Profile::Main,
            width,
            height,
        }
    }

    #[test]
    fn only_an_even_size_in_range_is_planned() {
        for (w, h) in [(16, 16), (1920, 1080), (3840, 2160)] {
            let plan = Plan::new(&spec(w, h)).expect("a size that is encoded");
            assert_eq!((plan.width(), plan.height()), (w, h));
            assert_eq!(plan.setting(), Setting::H264AverageBitrate);
        }
        for (w, h) in [
            (0, 0),
            (14, 16),
            (16, 14),
            (1921, 1080),
            (1920, 1081),
            (3842, 2160),
            (3840, 2162),
            (u32::MAX - 1, 16),
        ] {
            assert!(Plan::new(&spec(w, h)).is_err(), "{w}x{h}");
        }
    }

    #[test]
    fn a_rate_is_brought_into_range() {
        let target = |bits, frames| {
            let t = Target::new(&Rate {
                bits_per_second: bits,
                frames,
            });
            (t.bits_per_second(), t.frames_per_second())
        };
        assert_eq!(target(8_000_000, (30, 1)), (8_000_000, 30));
        assert_eq!(target(8_000_000, (30000, 1001)), (8_000_000, 29));
        assert_eq!(target(0, (0, 0)), (100_000, 1));
        assert_eq!(target(u32::MAX, (u32::MAX, 1)), (100_000_000, 60));
    }

    #[test]
    fn sessions_are_made_in_a_burst_and_then_only_so_often() {
        let start = Instant::now();
        let mut openings = Openings::new(start);
        assert!((0..BURST).all(|_| openings.take(start)));
        assert!(!openings.take(start));
        assert!(!openings.take(start + EVERY - Duration::from_millis(1)));
        assert!(openings.take(start + EVERY));
        assert!(!openings.take(start + EVERY), "one was earned, not two");
        let later = start + EVERY * 1000;
        assert!((0..BURST).all(|_| openings.take(later)));
        assert!(
            !openings.take(later),
            "a long quiet earns a burst and no more"
        );
    }
}
