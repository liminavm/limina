// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! Saying in the sequence parameter set that frames come in the order they are shown.
//!
//! The Mac's encoder leaves it out. A decoder then has to suppose that they may not, and may hold
//! back as many frames as the stream keeps for reference before it shows the first: four, which a
//! video call has no time for. ITU-T H.264, 7.3.2.1.1 for the set and E.1.1 for what is added.

/// `set` with the order of its frames said, or `None` to leave it as it is: it says something
/// already, or has in it what an encoder of ours does not write.
pub fn in_order(set: &[u8]) -> Option<Vec<u8>> {
    let bits = Bits::of(set);
    let mut read = Reader { bits: &bits, at: 0 };
    let header = read.take(8)?;
    let profile = read.take(8)?;
    // The constraints and the level.
    read.take(16)?;
    read.ue()?;
    match (header & 0x1f, profile) {
        (7, 66 | 77) => {}
        (7, 100) => {
            let (chroma, luma_depth, chroma_depth) = (read.ue()?, read.ue()?, read.ue()?);
            let (bypass, scaling) = (read.take(1)?, read.take(1)?);
            if (chroma, luma_depth, chroma_depth, bypass, scaling) != (1, 0, 0, 0, 0) {
                return None;
            }
        }
        _ => return None,
    }
    read.ue()?;
    match read.ue()? {
        0 => {
            read.ue()?;
        }
        2 => {}
        _ => return None,
    }
    let references = read.ue()?;
    read.take(1)?;
    read.ue()?;
    read.ue()?;
    // Whether all of it is frames, and if not, one bit more.
    if read.take(1)? == 0 {
        read.take(1)?;
    }
    read.take(1)?;
    if read.take(1)? == 1 {
        for _ in 0..4 {
            read.ue()?;
        }
    }
    let vui = read.at;
    if read.take(1)? != 0 {
        return None;
    }
    let mut out = Bits(bits.0[..vui].to_vec());
    out.0.push(true);
    // Nothing of the shape of a pixel, overscan, the signal, the chroma's place, the timing, either
    // buffer model or the fields.
    out.0.extend([false; 8]);
    // And then the one thing it is for: vectors may leave the picture, no bound on a picture's or a
    // macroblock's size, vectors as long as they get, nothing out of order, and what is kept.
    out.0.extend([true, true]);
    for value in [0, 0, 15, 15, 0, references] {
        out.ue(value);
    }
    Some(out.close())
}

/// A unit's bits, without the bytes that keep a start code from appearing in it.
struct Bits(Vec<bool>);

impl Bits {
    fn of(unit: &[u8]) -> Bits {
        let mut bits = Vec::with_capacity(unit.len() * 8);
        let mut zeros = 0;
        for &byte in unit {
            if zeros >= 2 && byte == 3 {
                zeros = 0;
                continue;
            }
            zeros = if byte == 0 { zeros + 1 } else { 0 };
            bits.extend((0..8).rev().map(|n| byte >> n & 1 == 1));
        }
        Bits(bits)
    }

    fn ue(&mut self, value: u32) {
        let coded = value + 1;
        let length = coded.ilog2();
        self.0.extend((0..length).map(|_| false));
        self.0
            .extend((0..=length).rev().map(|n| coded >> n & 1 == 1));
    }

    /// The unit, ended and with those bytes put back.
    fn close(mut self) -> Vec<u8> {
        self.0.push(true);
        self.0.resize(self.0.len().next_multiple_of(8), false);
        let mut out = Vec::with_capacity(self.0.len() / 8 + 4);
        let mut zeros = 0;
        for byte in self.0.chunks(8) {
            let byte = byte.iter().fold(0, |byte, bit| byte << 1 | u8::from(*bit));
            if zeros >= 2 && byte <= 3 {
                out.push(3);
                zeros = 0;
            }
            zeros = if byte == 0 { zeros + 1 } else { 0 };
            out.push(byte);
        }
        out
    }
}

struct Reader<'a> {
    bits: &'a Bits,
    at: usize,
}

impl Reader<'_> {
    fn take(&mut self, count: usize) -> Option<u32> {
        let bits = self.bits.0.get(self.at..self.at + count)?;
        self.at += count;
        Some(
            bits.iter()
                .fold(0, |value, bit| value << 1 | u32::from(*bit)),
        )
    }

    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while self.take(1)? == 0 {
            zeros += 1;
            if zeros > 16 {
                return None;
            }
        }
        Some((1 << zeros) - 1 + self.take(zeros)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the Mac's encoder wrote for 1920x1080 in High, and for 1280x720 in Baseline.
    const HIGH: [u8; 13] = [
        0x27, 0x64, 0x00, 0x2a, 0xac, 0x56, 0x50, 0x1e, 0x00, 0x89, 0xf9, 0x50, 0x00,
    ];
    const BASELINE: [u8; 12] = [
        0x27, 0x42, 0xc0, 0x20, 0xab, 0x30, 0x0a, 0x00, 0xb7, 0x20, 0x00, 0x00,
    ];

    /// The set as far as its end: the zeros after are the next start code's.
    fn set(bytes: &[u8]) -> &[u8] {
        let end = bytes.iter().rposition(|b| *b != 0).unwrap() + 1;
        &bytes[..end]
    }

    #[test]
    fn the_encoders_sets_get_their_order_said() {
        for written in [set(&HIGH), set(&BASELINE)] {
            let said = in_order(written).expect("one of ours");
            let (before, after) = (Bits::of(written), Bits::of(&said));
            let stop = before.0.iter().rposition(|bit| *bit).unwrap();
            let vui = stop - 1;
            assert!(!before.0[vui], "it said nothing before");
            assert_eq!(after.0[..vui], before.0[..vui], "the rest is as it was");
            let mut read = Reader {
                bits: &after,
                at: vui,
            };
            assert_eq!(read.take(1), Some(1));
            assert_eq!(read.take(8), Some(0));
            assert_eq!(read.take(2), Some(0b11));
            let limits: Vec<_> = (0..6).map(|_| read.ue().unwrap()).collect();
            assert_eq!(limits[..5], [0, 0, 15, 15, 0], "none out of order");
            assert!(limits[5] >= 1, "and as many kept as are referred to");
            assert_eq!(read.take(1), Some(1), "the end");
            assert!(after.0[read.at..].iter().all(|bit| !bit));
            assert!(in_order(&said).is_none(), "it has been said");
        }
    }

    #[test]
    fn a_set_that_is_cut_short_or_another_unit_is_left_alone() {
        let whole = set(&HIGH);
        for end in 0..whole.len() - 1 {
            assert!(in_order(&whole[..end]).is_none(), "{end} bytes");
        }
        let mut picture = whole.to_vec();
        picture[0] = 0x28;
        assert!(in_order(&picture).is_none());
        picture[0] = 0x27;
        picture[1] = 110;
        assert!(in_order(&picture).is_none(), "a profile never asked for");
    }

    #[test]
    fn a_start_code_cannot_appear() {
        let bits = Bits::of(&[0x27, 0, 0, 3, 1, 0, 0, 3, 0, 0, 3, 3]);
        assert_eq!(bits.0.len(), 9 * 8);
        assert_eq!(bits.close(), [0x27, 0, 0, 3, 1, 0, 0, 3, 0, 0, 3, 3, 0x80]);
    }
}
