// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! What the worker and the encoder's process say to each other, in Mach messages.
//!
//! Every request gets one answer. A request is a goal: there is no key, no name and no spare field
//! for a setting of the encoder's own, and there must not be one. The coded bytes come back in
//! memory the worker shared when it opened the stream; everything else is in the message.

use std::io;

/// The two are always from one build. The number is there for a parked process of an older one.
pub const VERSION: u32 = 1;

/// How much a coded frame may take: more than a raw one of the largest picture.
pub const OUTPUT_BYTES: usize = 16 << 20;

/// `HELLO`: version. The answer carries a send right to the port everything else goes to.
pub const HELLO: i32 = 0x4c45_0001;
/// `OPEN`: a [`StreamSpec`], and a memory entry of [`OUTPUT_BYTES`].
pub const OPEN: i32 = 0x4c45_0002;
/// `ENCODE`: a [`Frame`], and the surface it is on.
pub const ENCODE: i32 = 0x4c45_0003;
/// `CLOSE`: the stream is over.
pub const CLOSE: i32 = 0x4c45_0004;
/// To the encoder's process from itself: the worker is gone, or somebody asked it to end.
pub const QUIT: i32 = 0x4c45_00ff;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Profile {
    Baseline,
    Main,
    High,
}

impl Profile {
    const ALL: [Profile; 3] = [Profile::Baseline, Profile::Main, Profile::High];
}

/// What stays the same for the whole of a stream.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct StreamSpec {
    pub profile: Profile,
    pub width: u32,
    pub height: u32,
}

/// What a stream should cost.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Rate {
    pub bits_per_second: u32,
    /// Frames per second, as a fraction.
    pub frames: (u32, u32),
}

/// One frame to encode.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Frame {
    /// Whether it has to be an IDR.
    pub key: bool,
    pub rate: Rate,
    /// The most bytes there is a use for.
    pub room: u32,
}

/// An answer. The words are for a log.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Answer {
    /// Done. For a frame, how many bytes it came to.
    Done(u32),
    /// Not this frame. The stream goes on.
    Lost(String),
    /// Not this stream, and nothing is wrong: asked for something that is not encoded, or somebody
    /// else has the encoder.
    Refused(String),
    /// The encoder stopped answering. There is no other until the Mac restarts.
    Hung(String),
}

fn words(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

/// The first `N` words of a message, which may be padded past them.
fn read<const N: usize>(data: &[u8]) -> io::Result<[u32; N]> {
    let mut out = [0; N];
    let (chunks, _) = data.as_chunks::<4>();
    if chunks.len() < N {
        return Err(io::Error::other("a message cut short"));
    }
    out.iter_mut()
        .zip(chunks)
        .for_each(|(word, chunk)| *word = u32::from_le_bytes(*chunk));
    Ok(out)
}

impl StreamSpec {
    pub fn encode(&self) -> Vec<u8> {
        let profile = Profile::ALL
            .iter()
            .position(|p| *p == self.profile)
            .expect("one of all");
        words(&[profile as u32, self.width, self.height])
    }

    pub fn decode(data: &[u8]) -> io::Result<StreamSpec> {
        let [profile, width, height] = read(data)?;
        let profile = *Profile::ALL
            .get(profile as usize)
            .ok_or_else(|| io::Error::other("no such profile"))?;
        Ok(StreamSpec {
            profile,
            width,
            height,
        })
    }
}

impl Frame {
    pub fn encode(&self) -> Vec<u8> {
        let Rate {
            bits_per_second,
            frames: (num, den),
        } = self.rate;
        words(&[self.key.into(), bits_per_second, num, den, self.room])
    }

    pub fn decode(data: &[u8]) -> io::Result<Frame> {
        let [key, bits_per_second, num, den, room] = read(data)?;
        let rate = Rate {
            bits_per_second,
            frames: (num, den),
        };
        Ok(Frame {
            key: key != 0,
            rate,
            room,
        })
    }
}

pub fn encode_hello() -> Vec<u8> {
    words(&[VERSION])
}

pub fn decode_hello(data: &[u8]) -> io::Result<u32> {
    let [version] = read(data)?;
    Ok(version)
}

/// The longest reason sent. It has to fit in a message with room to spare.
const REASON_BYTES: usize = 1024;

impl Answer {
    pub fn encode(&self) -> Vec<u8> {
        let (kind, value, why) = match self {
            Answer::Done(n) => (0, *n, ""),
            Answer::Lost(why) => (1, 0, why.as_str()),
            Answer::Refused(why) => (2, 0, why.as_str()),
            Answer::Hung(why) => (3, 0, why.as_str()),
        };
        let why = &why[..why.floor_char_boundary(REASON_BYTES)];
        let mut out = words(&[kind, value, why.len() as u32]);
        out.extend_from_slice(why.as_bytes());
        out
    }

    pub fn decode(data: &[u8]) -> io::Result<Answer> {
        let [kind, value, len] = read(data)?;
        let why = data[12..]
            .get(..len as usize)
            .ok_or_else(|| io::Error::other("a reason cut short"))?;
        let why = String::from_utf8_lossy(why).into_owned();
        Ok(match kind {
            0 => Answer::Done(value),
            1 => Answer::Lost(why),
            2 => Answer::Refused(why),
            3 => Answer::Hung(why),
            _ => return Err(io::Error::other("no such answer")),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// As it arrives: padded to a whole number of words.
    fn sent(mut data: Vec<u8>) -> Vec<u8> {
        data.resize(data.len().next_multiple_of(4), 0);
        data
    }

    #[test]
    fn everything_said_is_heard_as_it_was_said() {
        for profile in Profile::ALL {
            let spec = StreamSpec {
                profile,
                width: 1920,
                height: 1080,
            };
            assert_eq!(StreamSpec::decode(&sent(spec.encode())).unwrap(), spec);
        }
        let rate = Rate {
            bits_per_second: 8_000_000,
            frames: (30000, 1001),
        };
        let frame = Frame {
            key: true,
            rate,
            room: 4096,
        };
        assert_eq!(Frame::decode(&sent(frame.encode())).unwrap(), frame);
        for answer in [
            Answer::Done(77),
            Answer::Lost("a".into()),
            Answer::Refused("é in use".into()),
            Answer::Hung(String::new()),
        ] {
            assert_eq!(Answer::decode(&sent(answer.encode())).unwrap(), answer);
        }
    }

    #[test]
    fn a_long_reason_is_cut_at_a_character_and_a_short_message_is_refused() {
        let Answer::Lost(why) =
            Answer::decode(&Answer::Lost("é".repeat(REASON_BYTES)).encode()).unwrap()
        else {
            panic!("another answer");
        };
        assert_eq!(why, "é".repeat(REASON_BYTES / 2));
        assert!(Frame::decode(&[0; 19]).is_err());
        assert!(StreamSpec::decode(&[]).is_err());
        assert!(
            StreamSpec::decode(&words(&[3, 64, 64])).is_err(),
            "no fourth profile"
        );
        assert!(
            Answer::decode(&words(&[1, 0, 5])).is_err(),
            "a reason that is not there"
        );
        assert!(Answer::decode(&words(&[9, 0, 0])).is_err());
    }
}
