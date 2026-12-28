// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! Repeats the name lookups the Mac ignores right after a resume
//! (`docs/design/multi-vm-networking.md` §3.6).
//!
//! vmnet's bridge goes with the last guest on it. When a resume brings it back, the name server the
//! Mac runs at its address says nothing to what it is asked in the first one to two seconds, and a
//! guest's resolver asks again only after five. The worker keeps what the guest asks in that time
//! and asks again for it, until there is an answer.

use std::net::SocketAddrV4;
use std::time::{Duration, Instant};

use super::connections::{ETH_LEN, IP_LEN, be16, ip_at};
use super::switch::NETD_NET;

/// How long after the guest's first frame its lookups are kept.
const NEW: Duration = Duration::from_secs(4);
/// How long one is repeated: about when the guest's resolver gives up on it.
const REPEATED: Duration = Duration::from_secs(5);
const EVERY: Duration = Duration::from_millis(250);
/// The most kept at once; the guest's own retry is left to serve the rest.
const MAX_KEPT: usize = 64;

const DNS: u16 = 53;
const UDP: u8 = 17;
const UDP_LEN: usize = 8;

/// A lookup, as its answer names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Name {
    guest: SocketAddrV4,
    server: SocketAddrV4,
    /// The number the guest gave it.
    id: u16,
}

/// A DNS message, one way or the other.
struct Message {
    src: SocketAddrV4,
    dst: SocketAddrV4,
    id: u16,
    answer: bool,
}

struct Kept {
    name: Name,
    /// The frame as the guest sent it, its virtio-net header first.
    sent: Vec<u8>,
    due: Instant,
    until: Instant,
}

/// The lookups of a guest that has just been resumed. The default keeps none.
#[derive(Default)]
pub struct Lookups {
    /// When to keep no more of them: at first how long the guest has to say something at all.
    until: Option<Instant>,
    heard: bool,
    kept: Vec<Kept>,
    pub repeated: usize,
}

/// The message in a frame, taken as DNS, when it is a whole one over UDP and IPv4.
fn message(frame: &[u8]) -> Option<Message> {
    if be16(frame, 12)? != 0x0800 {
        return None;
    }
    let ip = frame.get(ETH_LEN..)?;
    let ihl = usize::from(ip.first()? & 0x0f) * 4;
    // Neither a later piece nor one with more to follow.
    if ihl < IP_LEN || *ip.get(9)? != UDP || be16(ip, 6)? & 0x3fff != 0 {
        return None;
    }
    let udp = ip.get(ihl..)?;
    let dns = udp.get(UDP_LEN..)?;
    Some(Message {
        src: SocketAddrV4::new(ip_at(ip, 12)?, be16(udp, 0)?),
        dst: SocketAddrV4::new(ip_at(ip, 16)?, be16(udp, 2)?),
        id: be16(dns, 0)?,
        answer: be16(dns, 2)? & 0x8000 != 0,
    })
}

/// The lookup a frame from the guest asks of the Mac's name server on vmnet. netd's is there from
/// the start, and one beyond the subnet is not the Mac's.
fn question(frame: &[u8]) -> Option<Name> {
    let m = message(frame)?;
    let (guest, server) = (m.src.ip().octets(), m.dst.ip().octets());
    // vmnet's subnet is a /24 (`SHARED_SUBNET`).
    let near = guest[..3] == server[..3] && server[..3] != NETD_NET;
    (m.dst.port() == DNS && !m.answer && near).then_some(Name {
        guest: m.src,
        server: m.dst,
        id: m.id,
    })
}

impl Lookups {
    /// Those of a guest about to be resumed, which has `patience` to say its first word.
    pub fn after_resume(now: Instant, patience: Duration) -> Self {
        Lookups {
            until: Some(now + patience),
            ..Lookups::default()
        }
    }

    /// Takes a frame from the guest, `hdr_len` bytes of virtio-net header first.
    pub fn guest_sent(&mut self, buf: &[u8], hdr_len: usize, now: Instant) {
        let Some(until) = self.until else { return };
        if now >= until {
            self.until = None;
            return;
        }
        if !self.heard {
            self.heard = true;
            self.until = Some(now + NEW);
        }
        let Some(name) = buf.get(hdr_len..).and_then(question) else {
            return;
        };
        // The guest asking again itself starts it over.
        self.kept.retain(|k| k.name != name);
        if self.kept.len() < MAX_KEPT {
            self.kept.push(Kept {
                name,
                sent: buf.to_vec(),
                due: now + EVERY,
                until: now + REPEATED,
            });
        }
    }

    /// Takes a frame to the guest: the lookup it answers is done.
    pub fn guest_gets(&mut self, frame: &[u8]) {
        if self.kept.is_empty() {
            return;
        }
        if let Some(m) = message(frame).filter(|m| m.answer) {
            let name = Name {
                guest: m.dst,
                server: m.src,
                id: m.id,
            };
            self.kept.retain(|k| k.name != name);
        }
    }

    /// The frames to send to the network again.
    pub fn again(&mut self, now: Instant) -> Vec<Vec<u8>> {
        self.kept.retain(|k| now < k.until);
        let mut out = Vec::new();
        for k in self.kept.iter_mut().filter(|k| now >= k.due) {
            k.due = now + EVERY;
            out.push(k.sent.clone());
        }
        self.repeated += out.len();
        out
    }

    /// Whether there is nothing left to keep or repeat.
    pub fn done(&self, now: Instant) -> bool {
        self.kept.is_empty() && self.until.is_none_or(|t| now >= t)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GUEST: [u8; 4] = [192, 168, 223, 2];
    const MAC: [u8; 4] = [192, 168, 223, 1];
    const HDR: usize = 12;
    const PATIENCE: Duration = Duration::from_secs(120);

    fn frame(src: ([u8; 4], u16), dst: ([u8; 4], u16), id: u16, answer: bool) -> Vec<u8> {
        let mut f = vec![0u8; ETH_LEN + IP_LEN + UDP_LEN + 12];
        f[12..14].copy_from_slice(&[8, 0]);
        f[ETH_LEN] = 0x45;
        f[ETH_LEN + 6] = 0x40; // do not fragment
        f[ETH_LEN + 9] = UDP;
        f[ETH_LEN + 12..ETH_LEN + 16].copy_from_slice(&src.0);
        f[ETH_LEN + 16..ETH_LEN + 20].copy_from_slice(&dst.0);
        let udp = &mut f[ETH_LEN + IP_LEN..];
        udp[0..2].copy_from_slice(&src.1.to_be_bytes());
        udp[2..4].copy_from_slice(&dst.1.to_be_bytes());
        udp[8..10].copy_from_slice(&id.to_be_bytes());
        udp[10] = if answer { 0x81 } else { 1 };
        f
    }

    /// As the guest sends it, with a header that says something.
    fn asks(server: [u8; 4], port: u16, id: u16) -> Vec<u8> {
        let mut buf = vec![1u8; HDR];
        buf.extend(frame((GUEST, port), (server, DNS), id, false));
        buf
    }

    fn resumed(t: Instant) -> Lookups {
        Lookups::after_resume(t, PATIENCE)
    }

    #[test]
    fn a_lookup_is_repeated_as_it_was_sent_until_it_is_answered() {
        let t = Instant::now();
        let mut l = resumed(t);
        let q = asks(MAC, 40000, 7);
        l.guest_sent(&q, HDR, t);
        assert!(l.again(t).is_empty());
        assert_eq!(l.again(t + EVERY), std::slice::from_ref(&q));
        assert!(l.again(t + EVERY).is_empty());
        assert_eq!(l.again(t + 2 * EVERY), [q]);
        // Another's answer, and a question, are not its answer.
        l.guest_gets(&frame((MAC, DNS), (GUEST, 40000), 8, true));
        l.guest_gets(&frame((MAC, DNS), (GUEST, 40001), 7, true));
        l.guest_gets(&frame((MAC, DNS), (GUEST, 40000), 7, false));
        assert_eq!(l.again(t + 3 * EVERY).len(), 1);
        l.guest_gets(&frame((MAC, DNS), (GUEST, 40000), 7, true));
        assert!(l.again(t + 4 * EVERY).is_empty());
        assert!(!l.done(t + 4 * EVERY));
        assert!(l.done(t + NEW));
        assert_eq!(l.repeated, 3);
    }

    #[test]
    fn one_never_answered_is_let_go() {
        let t = Instant::now();
        let mut l = resumed(t);
        l.guest_sent(&asks(MAC, 40000, 7), HDR, t);
        assert!(!l.done(t + NEW));
        assert!(l.again(t + REPEATED).is_empty());
        assert!(l.done(t + REPEATED));
    }

    #[test]
    fn only_the_first_seconds_of_a_resumed_guest_count() {
        let t = Instant::now();
        let mut booted = Lookups::default();
        booted.guest_sent(&asks(MAC, 40000, 7), HDR, t);
        assert!(booted.done(t));

        // They start with the guest's first word, however late.
        let mut l = resumed(t);
        let woke = t + Duration::from_secs(30);
        l.guest_sent(&[0; 60], HDR, woke);
        l.guest_sent(&asks(MAC, 40000, 7), HDR, woke + NEW / 2);
        l.guest_sent(&asks(MAC, 40000, 8), HDR, woke + NEW);
        assert_eq!(l.kept.len(), 1);

        assert!(resumed(t).done(t + PATIENCE));
    }

    #[test]
    fn a_server_that_is_not_vmnets_is_not_asked_again() {
        let t = Instant::now();
        let mut l = resumed(t);
        l.guest_sent(&asks([8, 8, 8, 8], 40000, 7), HDR, t);
        let mut netd = vec![0u8; HDR];
        netd.extend(frame(
            ([192, 168, 127, 2], 40000),
            ([192, 168, 127, 1], DNS),
            7,
            false,
        ));
        l.guest_sent(&netd, HDR, t);
        let mut other = asks(MAC, 40000, 7);
        other[HDR + ETH_LEN + IP_LEN + 3] = 123;
        l.guest_sent(&other, HDR, t);
        assert!(l.kept.is_empty());
    }

    #[test]
    fn what_is_cut_short_or_in_pieces_is_no_lookup() {
        let q = frame((GUEST, 40000), (MAC, DNS), 7, false);
        assert!(question(&q).is_some());
        for n in 0..ETH_LEN + IP_LEN + UDP_LEN + 4 {
            assert_eq!(question(&q[..n]), None, "{n} bytes");
        }
        let mut piece = q;
        piece[ETH_LEN + 6] = 0x20;
        assert_eq!(question(&piece), None);
    }

    #[test]
    fn a_guest_that_asks_without_end_costs_no_more_than_the_most_kept() {
        let t = Instant::now();
        let mut l = resumed(t);
        for id in 0..1000 {
            l.guest_sent(&asks(MAC, 40000, id), HDR, t);
            l.guest_sent(&asks(MAC, 40000, 0), HDR, t);
        }
        assert_eq!(l.kept.len(), MAX_KEPT);
    }
}
