// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! Ends the guest's TCP connections that a suspend cut (`docs/design/multi-vm-networking.md` §3.6).
//!
//! The NAT a connection went through goes with the worker: vmnet forgets it with the interface, and
//! limina-netd is a new process. Nothing tells the guest, so a program waiting on such a connection
//! waits for its own timeout, or for ever. The worker therefore notes the guest's open connections
//! as their segments pass, writes them beside the snapshot, and after a resume asks the guest
//! about each: a keepalive, which a TCP answers with what it expects next, and a reset with exactly
//! that number, the only one RFC 5961 has it accept. A segment the guest sends of its own accord on
//! such a connection is answered the same way.
//!
//! A connection to the Mac itself, or to another guest on the same vmnet subnet, never went through
//! a NAT and is still there after the resume: it is left alone. So is everything on a bridged NIC,
//! which is not wrapped at all.
//!
//! The same wrapper repeats the name lookups the Mac ignores right after a resume (`lookups.rs`).

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::io;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixDatagram;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use devices::virtio::net::backend::{
    ExternalBackend, NetBackend, ReadError, Reconnect, WriteError,
};

use super::lookups::Lookups;
use super::switch::NETD_NET;

/// The virtio-net header (`virtio_net_hdr_v1`) every frame starts with.
const VNET_HDR_LEN: usize = 12;
pub(super) const ETH_LEN: usize = 14;
pub(super) const IP_LEN: usize = 20;
const TCP_LEN: usize = 20;

const FIN: u8 = 0x01;
const SYN: u8 = 0x02;
const RST: u8 = 0x04;
const ACK: u8 = 0x10;

/// The most connections kept; past it the ones idle the longest are forgotten.
const MAX_OPEN: usize = 4096;

/// How long after each question the next is asked. The first can come before the guest has a route
/// back to the peer, and a guest that has none drops it.
const AGAIN: [Duration; 4] = [
    Duration::from_millis(500),
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
];

/// How long a resumed guest has to be back at its old address before its connections are let go:
/// at another one, nothing sent to the old reaches them.
const PATIENCE: Duration = Duration::from_secs(120);

/// Where frames made here say they come from, until the guest has named its gateway.
const SOME_MAC: [u8; 6] = [0x02, 0, 0, 0, 0, 1];

/// A connection, by its two ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Conn {
    guest: SocketAddrV4,
    peer: SocketAddrV4,
}

/// What the guest last said on a connection.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Said {
    /// The sequence number it would send next.
    next: u32,
    /// What it expects from its peer next.
    ack: u32,
}

#[derive(Default)]
struct Open {
    said: Said,
    guest_closed: bool,
    peer_closed: bool,
    /// When it last spoke, in frames.
    at: u64,
}

struct Cut {
    said: Said,
    asked: usize,
    /// When to ask, once the guest is back at the connection's address.
    due: Option<Instant>,
}

/// A TCP segment's parts that matter here.
#[derive(Debug, PartialEq, Eq)]
struct Segment {
    src: SocketAddrV4,
    dst: SocketAddrV4,
    flags: u8,
    seq: u32,
    ack: u32,
    /// How far it moves its sender's sequence number.
    len: u32,
}

pub(super) fn be16(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(b.get(at..at + 2)?.try_into().ok()?))
}

fn be32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

pub(super) fn ip_at(b: &[u8], at: usize) -> Option<Ipv4Addr> {
    be32(b, at).map(Ipv4Addr::from)
}

/// The TCP segment in an Ethernet frame, if it holds the start of one over IPv4.
fn segment(frame: &[u8]) -> Option<Segment> {
    if be16(frame, 12)? != 0x0800 {
        return None;
    }
    let ip = frame.get(ETH_LEN..)?;
    let ihl = usize::from(ip.first()? & 0x0f) * 4;
    if ihl < IP_LEN || *ip.get(9)? != 6 || be16(ip, 6)? & 0x1fff != 0 {
        return None;
    }
    let tcp = ip.get(ihl..)?;
    let doff = usize::from(*tcp.get(12)? >> 4) * 4;
    let flags = *tcp.get(13)?;
    let data = usize::from(be16(ip, 2)?).saturating_sub(ihl + doff) as u32;
    Some(Segment {
        src: SocketAddrV4::new(ip_at(ip, 12)?, be16(tcp, 0)?),
        dst: SocketAddrV4::new(ip_at(ip, 16)?, be16(tcp, 2)?),
        flags,
        seq: be32(tcp, 4)?,
        ack: be32(tcp, 8)?,
        len: data + u32::from(flags & SYN != 0) + u32::from(flags & FIN != 0),
    })
}

/// The address the guest shows it holds by sending `frame`: an IPv4 packet's source, or the
/// sender in an ARP packet. A probe for an address it does not hold yet names none.
fn sender(frame: &[u8]) -> Option<Ipv4Addr> {
    let ip = match be16(frame, 12)? {
        0x0800 => ip_at(frame, ETH_LEN + 12)?,
        0x0806 => ip_at(frame, ETH_LEN + 14)?,
        _ => return None,
    };
    (!ip.is_unspecified()).then_some(ip)
}

/// The Internet checksum of `parts` laid end to end; each but the last has an even length.
fn checksum(parts: &[&[u8]]) -> u16 {
    let mut sum: u32 = 0;
    for pair in parts.iter().flat_map(|p| p.chunks(2)) {
        sum += u32::from(pair[0]) << 8 | u32::from(*pair.get(1).unwrap_or(&0));
    }
    while sum > 0xffff {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

/// A frame to the guest holding a segment without data from `conn`'s peer.
fn from_peer(
    conn: &Conn,
    guest_mac: [u8; 6],
    from: [u8; 6],
    flags: u8,
    seq: u32,
    ack: u32,
) -> Vec<u8> {
    let mut f = vec![0u8; ETH_LEN + IP_LEN + TCP_LEN];
    f[0..6].copy_from_slice(&guest_mac);
    f[6..12].copy_from_slice(&from);
    f[12..14].copy_from_slice(&0x0800u16.to_be_bytes());
    let (src, dst) = (conn.peer.ip().octets(), conn.guest.ip().octets());

    let ip = &mut f[ETH_LEN..ETH_LEN + IP_LEN];
    ip[0] = 0x45;
    ip[2..4].copy_from_slice(&((IP_LEN + TCP_LEN) as u16).to_be_bytes());
    ip[6] = 0x40; // do not fragment
    ip[8] = 64;
    ip[9] = 6;
    ip[12..16].copy_from_slice(&src);
    ip[16..20].copy_from_slice(&dst);
    let sum = checksum(&[ip]);
    ip[10..12].copy_from_slice(&sum.to_be_bytes());

    let tcp = &mut f[ETH_LEN + IP_LEN..];
    tcp[0..2].copy_from_slice(&conn.peer.port().to_be_bytes());
    tcp[2..4].copy_from_slice(&conn.guest.port().to_be_bytes());
    tcp[4..8].copy_from_slice(&seq.to_be_bytes());
    tcp[8..12].copy_from_slice(&ack.to_be_bytes());
    tcp[12] = (TCP_LEN as u8 / 4) << 4;
    tcp[13] = flags;
    if flags & RST == 0 {
        tcp[14..16].copy_from_slice(&0xffffu16.to_be_bytes());
    }
    let sum = checksum(&[&src, &dst, &[0, 6, 0, TCP_LEN as u8], tcp]);
    tcp[16..18].copy_from_slice(&sum.to_be_bytes());
    f
}

/// Whether a connection outlives the worker it was made under, the Mac now holding `host`.
fn survives(conn: &Conn, host: &HashSet<Ipv4Addr>) -> bool {
    let net = |ip: &Ipv4Addr| {
        let [a, b, c, _] = ip.octets();
        [a, b, c]
    };
    let (guest, peer) = (conn.guest.ip(), conn.peer.ip());
    // Everything netd carries ended with it, the forwards it brings to a guest on vmnet included.
    // vmnet's subnet is a /24 too (`SHARED_SUBNET`).
    net(guest) != NETD_NET
        && net(peer) != NETD_NET
        && (host.contains(peer) || net(guest) == net(peer))
}

/// The Mac's own IPv4 addresses.
fn host_addresses() -> HashSet<Ipv4Addr> {
    let mut found = HashSet::new();
    let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: `list` receives a list that is walked below and then freed once.
    if unsafe { libc::getifaddrs(&mut list) } != 0 {
        log::warn!(
            "network: reading the Mac's addresses: {}",
            io::Error::last_os_error()
        );
        return found;
    }
    let mut at = list;
    while !at.is_null() {
        // SAFETY: `at` is an entry of the list; its address, when it has one, is as long as its
        // family says.
        unsafe {
            let addr = (*at).ifa_addr;
            if !addr.is_null() && i32::from((*addr).sa_family) == libc::AF_INET {
                let sin = std::ptr::read_unaligned(addr.cast::<libc::sockaddr_in>());
                found.insert(Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr)));
            }
            at = (*at).ifa_next;
        }
    }
    // SAFETY: from getifaddrs, and not used after this.
    unsafe { libc::freeifaddrs(list) };
    found
}

struct State {
    open: HashMap<Conn, Open>,
    frames: u64,
    /// What the suspend cut, until the guest has been told.
    cut: HashMap<Conn, Cut>,
    /// When to stop waiting for the guest to be back at an address.
    give_up: Option<Instant>,
    ended: HashSet<Conn>,
    gateway: [u8; 6],
    out: VecDeque<Vec<u8>>,
    lookups: Lookups,
}

impl State {
    fn new() -> Self {
        State {
            open: HashMap::new(),
            frames: 0,
            cut: HashMap::new(),
            give_up: None,
            ended: HashSet::new(),
            gateway: SOME_MAC,
            out: VecDeque::new(),
            lookups: Lookups::default(),
        }
    }

    /// Notes a segment from the guest.
    fn guest_said(&mut self, s: &Segment) {
        let conn = Conn {
            guest: s.src,
            peer: s.dst,
        };
        if s.flags & RST != 0 {
            self.open.remove(&conn);
            return;
        }
        self.frames += 1;
        if s.flags & SYN != 0 || !self.open.contains_key(&conn) {
            if self.open.len() >= MAX_OPEN {
                self.forget_the_idle();
            }
            self.open.insert(conn, Open::default());
        }
        let Some(open) = self.open.get_mut(&conn) else {
            return;
        };
        let next = s.seq.wrapping_add(s.len);
        // A retransmission goes back over what was said before.
        if s.flags & SYN != 0 || open.at == 0 || (next.wrapping_sub(open.said.next) as i32) > 0 {
            open.said.next = next;
        }
        if s.flags & ACK != 0 {
            open.said.ack = s.ack;
        }
        open.guest_closed |= s.flags & FIN != 0;
        open.at = self.frames;
    }

    /// Notes the end of a connection in a segment to the guest.
    fn peer_said(&mut self, s: &Segment) {
        let conn = Conn {
            guest: s.dst,
            peer: s.src,
        };
        if s.flags & RST != 0 {
            self.open.remove(&conn);
        } else if let Some(open) = self.open.get_mut(&conn) {
            open.peer_closed = true;
        }
    }

    /// Makes room: what both ends closed, then the quarter that has been idle the longest.
    fn forget_the_idle(&mut self) {
        self.open.retain(|_, o| !(o.guest_closed && o.peer_closed));
        if self.open.len() >= MAX_OPEN {
            let mut at: Vec<u64> = self.open.values().map(|o| o.at).collect();
            let (_, &mut quarter, _) = at.select_nth_unstable(MAX_OPEN / 4);
            self.open.retain(|_, o| o.at > quarter);
        }
    }

    /// Takes a frame from a guest that still has cut connections; false to keep it from the
    /// network.
    fn guest_sent(
        &mut self,
        frame: &[u8],
        seg: Option<&Segment>,
        mac: [u8; 6],
        now: Instant,
        host: impl Fn() -> HashSet<Ipv4Addr>,
    ) -> bool {
        if let Some(ip) = sender(frame)
            && self
                .cut
                .iter()
                .any(|(c, cut)| cut.due.is_none() && *c.guest.ip() == ip)
        {
            self.back_at(ip, now, &host());
        }
        if let Some(to) = frame.get(0..6)
            && to[0] & 1 == 0
        {
            self.gateway.copy_from_slice(to);
        }
        let Some(s) = seg else { return true };
        let conn = Conn {
            guest: s.src,
            peer: s.dst,
        };
        if !self.cut.contains_key(&conn) {
            return true;
        }
        if s.flags & RST != 0 {
            // It has gone, or never was: nothing to end, and nobody to tell.
            self.cut.remove(&conn);
            self.ended.insert(conn);
            return false;
        }
        if s.flags & (SYN | ACK) == SYN {
            // The guest makes the connection anew, from the same port.
            self.cut.remove(&conn);
            return true;
        }
        if s.flags & ACK != 0 {
            self.ended.insert(conn);
            self.out
                .push_back(from_peer(&conn, mac, self.gateway, RST, s.ack, 0));
        }
        false
    }

    /// The guest is at `ip` again: its connections from there can be asked about, save those the
    /// suspend did not cut.
    fn back_at(&mut self, ip: Ipv4Addr, now: Instant, host: &HashSet<Ipv4Addr>) {
        let here: Vec<Conn> = self
            .cut
            .keys()
            .filter(|c| *c.guest.ip() == ip)
            .copied()
            .collect();
        for conn in here {
            if survives(&conn, host) {
                if let Some(cut) = self.cut.remove(&conn) {
                    let open = Open {
                        said: cut.said,
                        at: self.frames,
                        ..Open::default()
                    };
                    self.open.insert(conn, open);
                }
            } else if let Some(cut) = self.cut.get_mut(&conn) {
                cut.due.get_or_insert(now);
            }
        }
    }

    /// Asks about the connections whose time has come.
    fn ask(&mut self, mac: [u8; 6], now: Instant) {
        let give_up = self.give_up.is_some_and(|t| now >= t);
        let (gateway, out) = (self.gateway, &mut self.out);
        self.cut.retain(|conn, cut| {
            match cut.due {
                None if give_up => return false,
                Some(due) if now >= due => {}
                _ => return true,
            }
            if cut.asked > AGAIN.len() {
                return false;
            }
            out.push_back(from_peer(
                conn,
                mac,
                gateway,
                ACK,
                cut.said.ack.wrapping_sub(1),
                cut.said.next,
            ));
            cut.due = Some(now + AGAIN.get(cut.asked).copied().unwrap_or(AGAIN[0]));
            cut.asked += 1;
            true
        });
    }

    /// The open connections, one a line, for [`State::load`].
    fn save(&self) -> String {
        let mut text = String::new();
        let open = self
            .open
            .iter()
            .filter(|(_, o)| !(o.guest_closed && o.peer_closed))
            .map(|(c, o)| (c, o.said))
            // A resume suspended again before the guest was told has them still to tell.
            .chain(self.cut.iter().map(|(c, cut)| (c, cut.said)));
        for (c, said) in open {
            let _ = writeln!(text, "{} {} {} {}", c.guest, c.peer, said.next, said.ack);
        }
        text
    }

    /// Takes a saved session's connections as cut.
    fn load(&mut self, text: &str, now: Instant) {
        let line = |l: &str| {
            let mut words = l.split(' ');
            let conn = Conn {
                guest: words.next()?.parse().ok()?,
                peer: words.next()?.parse().ok()?,
            };
            let said = Said {
                next: words.next()?.parse().ok()?,
                ack: words.next()?.parse().ok()?,
            };
            Some((conn, said))
        };
        let conns = text.lines().filter_map(line).take(MAX_OPEN);
        self.cut.extend(conns.map(|(conn, said)| {
            let cut = Cut {
                said,
                asked: 0,
                due: None,
            };
            (conn, cut)
        }));
        self.give_up = Some(now + PATIENCE);
    }
}

/// The connections of one NIC.
pub struct Connections {
    mac: [u8; 6],
    state: Mutex<State>,
    /// Something is cut, waiting to go out or to be asked again, so frames and reads have more to do
    /// than note.
    telling: AtomicBool,
    /// Rung to have the net worker read, and so ask, and ask again.
    ring: UnixDatagram,
    rung: UnixDatagram,
}

/// Where the connections of the session at `snapshot` are kept. The snapshot has one name as the
/// worker saves it, one at rest and one as it is restored; this is the same for all three.
fn beside(snapshot: &Path) -> PathBuf {
    let name = snapshot.file_name().unwrap_or_default().to_string_lossy();
    let mut stem = &*name;
    for suffix in [".new", ".consumed", ".bin"] {
        stem = stem.strip_suffix(suffix).unwrap_or(stem);
    }
    snapshot.with_file_name(format!("{stem}.connections"))
}

impl Connections {
    pub fn new(mac: [u8; 6]) -> io::Result<Arc<Self>> {
        let (ring, rung) = UnixDatagram::pair()?;
        ring.set_nonblocking(true)?;
        rung.set_nonblocking(true)?;
        Ok(Arc::new(Connections {
            mac,
            state: Mutex::new(State::new()),
            telling: AtomicBool::new(false),
            ring,
            rung,
        }))
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Writes the open connections beside the snapshot about to be saved.
    pub fn save(&self, snapshot: &Path) {
        use std::os::unix::fs::OpenOptionsExt;
        let text = self.state().save();
        let file = beside(snapshot);
        let written = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&file)
            .and_then(|mut f| io::Write::write_all(&mut f, text.as_bytes()));
        match written {
            Ok(()) => log::info!(
                "network: open connections noted for the resume: {}",
                text.lines().count()
            ),
            Err(e) => log::warn!("network: noting the open connections: {e}"),
        }
    }

    /// Takes the connections of the session about to be restored from `snapshot`, and looks out for
    /// its first lookups.
    pub fn restore(self: &Arc<Self>, snapshot: &Path) {
        let now = Instant::now();
        {
            let mut state = self.state();
            state.lookups = Lookups::after_resume(now, PATIENCE);
            match std::fs::read_to_string(beside(snapshot)) {
                Ok(text) => state.load(&text, now),
                // A session with none, or an older limina's.
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => log::warn!("network: reading the session's connections: {e}"),
            }
        }
        self.telling.store(true, Ordering::Release);
        let conns = self.clone();
        let ringer = std::thread::Builder::new()
            .name("net-connections".into())
            .spawn(move || {
                while conns.telling.load(Ordering::Acquire) {
                    let _ = conns.ring.send(&[1]);
                    std::thread::sleep(Duration::from_millis(100));
                }
            });
        if let Err(e) = ringer {
            log::warn!(
                "network: idle connections the suspend cut are not ended, nor lookups repeated: {e}"
            );
        }
    }

    /// The session is restored: its connections are not to be taken again.
    pub fn restored(&self, snapshot: &Path) {
        match std::fs::remove_file(beside(snapshot)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => {
                log::warn!("network: removing the session's connections: {e}");
            }
            _ => {}
        }
    }

    /// A frame from the guest, `hdr_len` bytes of virtio-net header first; false to keep it from
    /// the network.
    fn guest_sent(&self, buf: &[u8], hdr_len: usize) -> bool {
        let Some(frame) = buf.get(hdr_len..) else {
            return true;
        };
        let telling = self.telling.load(Ordering::Acquire);
        let seg = segment(frame);
        if seg.is_none() && !telling {
            return true;
        }
        let mut state = self.state();
        if telling {
            let now = Instant::now();
            state.lookups.guest_sent(buf, hdr_len, now);
            if !state.guest_sent(frame, seg.as_ref(), self.mac, now, host_addresses) {
                return false;
            }
        }
        if let Some(s) = &seg {
            state.guest_said(s);
        }
        true
    }

    /// A frame to the guest.
    fn guest_gets(&self, frame: &[u8]) {
        if let Some(s) = segment(frame).filter(|s| s.flags & (FIN | RST) != 0) {
            self.state().peer_said(&s);
        }
        if self.telling.load(Ordering::Acquire) {
            self.state().lookups.guest_gets(frame);
        }
    }

    /// The lookups to send to the network again.
    fn lookups_again(&self) -> Vec<Vec<u8>> {
        if !self.telling.load(Ordering::Acquire) {
            return Vec::new();
        }
        self.state().lookups.again(Instant::now())
    }

    /// The next frame made here for the guest.
    fn next(&self) -> Option<Vec<u8>> {
        if !self.telling.load(Ordering::Acquire) {
            return None;
        }
        let mut sink = [0u8; 8];
        while self.rung.recv(&mut sink).is_ok() {}
        let mut state = self.state();
        let now = Instant::now();
        if state.out.is_empty() {
            state.ask(self.mac, now);
        }
        let frame = state.out.pop_front();
        if frame.is_none() && state.cut.is_empty() {
            if !state.ended.is_empty() {
                log::info!(
                    "network: connections the suspend cut, now ended: {}",
                    state.ended.len()
                );
                state.ended.clear();
            }
            if state.lookups.done(now) {
                self.telling.store(false, Ordering::Release);
                if state.lookups.repeated > 0 {
                    log::info!(
                        "network: lookups repeated after the resume: {}",
                        state.lookups.repeated
                    );
                }
            }
        }
        frame
    }
}

/// A backend whose connections are noted, and ended when a suspend cut them, and whose first
/// lookups after it are repeated.
struct Noted {
    inner: Box<dyn NetBackend + Send>,
    conns: Arc<Connections>,
}

impl NetBackend for Noted {
    fn read_frame(&mut self, buf: &mut [u8]) -> Result<usize, ReadError> {
        for mut lookup in self.conns.lookups_again() {
            // One that does not go out now goes out with the next.
            let _ = self.inner.write_frame(VNET_HDR_LEN, &mut lookup);
        }
        if let Some(frame) = self.conns.next() {
            let n = VNET_HDR_LEN + frame.len();
            if let Some(room) = buf.get_mut(..n) {
                // No offload, and the checksums are complete.
                room[..VNET_HDR_LEN].fill(0);
                room[VNET_HDR_LEN..].copy_from_slice(&frame);
                return Ok(n);
            }
        }
        let n = self.inner.read_frame(buf)?;
        if let Some(frame) = buf.get(VNET_HDR_LEN..n) {
            self.conns.guest_gets(frame);
        }
        Ok(n)
    }

    fn write_frame(&mut self, hdr_len: usize, buf: &mut [u8]) -> Result<(), WriteError> {
        if self.conns.guest_sent(buf, hdr_len) {
            self.inner.write_frame(hdr_len, buf)
        } else {
            Ok(())
        }
    }

    fn has_unfinished_write(&self) -> bool {
        self.inner.has_unfinished_write()
    }

    fn try_finish_write(&mut self, hdr_len: usize, buf: &[u8]) -> Result<(), WriteError> {
        self.inner.try_finish_write(hdr_len, buf)
    }

    fn raw_socket_fd(&self) -> RawFd {
        self.inner.raw_socket_fd()
    }

    fn extra_fds(&self) -> Vec<RawFd> {
        let mut fds = self.inner.extra_fds();
        fds.push(self.conns.rung.as_raw_fd());
        fds
    }

    fn synthesizes_vnet_hdr(&self) -> bool {
        self.inner.synthesizes_vnet_hdr()
    }

    fn write_retry_delay_us(&self) -> u64 {
        self.inner.write_retry_delay_us()
    }

    fn reconnect(&mut self) -> Reconnect {
        self.inner.reconnect()
    }
}

/// `build`, with the connections that go through the backend it builds noted in `conns`.
pub fn noted(build: ExternalBackend, conns: Arc<Connections>) -> ExternalBackend {
    Arc::new(move |features| {
        Ok(Box::new(Noted {
            inner: build(features)?,
            conns: conns.clone(),
        }) as Box<dyn NetBackend + Send>)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAC: [u8; 6] = [0x5a, 0x94, 0xef, 1, 2, 3];
    const GUEST: &str = "192.168.223.2:40000";
    const FAR: &str = "93.184.216.34:443";
    const MAC_ITSELF: &str = "192.168.13.5:8080";

    fn conn(guest: &str, peer: &str) -> Conn {
        Conn {
            guest: guest.parse().unwrap(),
            peer: peer.parse().unwrap(),
        }
    }

    /// A segment from the guest on `c`, with `data` bytes.
    fn says(c: &Conn, flags: u8, seq: u32, ack: u32, data: usize) -> Vec<u8> {
        let back = Conn {
            guest: c.peer,
            peer: c.guest,
        };
        let mut f = from_peer(&back, SOME_MAC, MAC, flags, seq, ack);
        f.extend(std::iter::repeat_n(0xaa, data));
        let total = (IP_LEN + TCP_LEN + data) as u16;
        f[ETH_LEN + 2..ETH_LEN + 4].copy_from_slice(&total.to_be_bytes());
        f
    }

    fn host() -> HashSet<Ipv4Addr> {
        HashSet::from([Ipv4Addr::new(192, 168, 13, 5)])
    }

    fn send(s: &mut State, frame: &[u8], now: Instant) -> bool {
        let seg = segment(frame);
        let on = s.guest_sent(frame, seg.as_ref(), MAC, now, host);
        if on && let Some(seg) = &seg {
            s.guest_said(seg);
        }
        on
    }

    fn note(s: &mut State, frame: &[u8]) {
        s.guest_said(&segment(frame).unwrap());
    }

    /// The state after a resume of a session with these connections noted.
    fn resumed(conns: &[Conn], now: Instant) -> State {
        let mut before = State::new();
        for c in conns {
            note(&mut before, &says(c, SYN, 99, 0, 0));
            note(&mut before, &says(c, ACK, 100, 500, 20));
        }
        let mut after = State::new();
        after.load(&before.save(), now);
        after
    }

    fn asked(s: &mut State, now: Instant) -> Vec<Segment> {
        s.ask(MAC, now);
        s.out.drain(..).map(|f| segment(&f).unwrap()).collect()
    }

    #[test]
    fn a_frame_made_here_has_right_checksums() {
        let c = conn(GUEST, FAR);
        let f = from_peer(&c, MAC, SOME_MAC, RST, 7, 0);
        let (ip, tcp) = f[ETH_LEN..].split_at(IP_LEN);
        assert_eq!(checksum(&[ip]), 0);
        assert_eq!(checksum(&[&ip[12..20], &[0, 6, 0, 20], tcp]), 0);
        assert_eq!(f[0..6], MAC);
        let s = segment(&f).unwrap();
        assert_eq!((s.src, s.dst), (c.peer, c.guest));
        assert_eq!((s.flags, s.seq, s.len), (RST, 7, 0));
    }

    #[test]
    fn only_a_whole_first_piece_of_tcp_is_a_segment() {
        let f = says(&conn(GUEST, FAR), ACK, 1, 2, 10);
        assert_eq!(segment(&f).unwrap().len, 10);
        for n in 0..ETH_LEN + IP_LEN + 14 {
            assert_eq!(segment(&f[..n]), None, "{n} bytes");
        }
        let mut udp = f.clone();
        udp[ETH_LEN + 9] = 17;
        assert_eq!(segment(&udp), None);
        let mut later_piece = f.clone();
        later_piece[ETH_LEN + 7] = 8;
        assert_eq!(segment(&later_piece), None);
        let mut v6 = f;
        v6[12..14].copy_from_slice(&[0x86, 0xdd]);
        assert_eq!(segment(&v6), None);
    }

    #[test]
    fn an_idle_connection_is_asked_about_once_the_guest_is_back_and_reset_where_it_stands() {
        let c = conn(GUEST, FAR);
        let t = Instant::now();
        let mut s = resumed(&[c], t);
        // Nothing before the guest has its address: it would drop it.
        assert!(asked(&mut s, t).is_empty());
        let mut dhcp = says(&conn("0.0.0.0:68", "255.255.255.255:67"), 0, 0, 0, 0);
        dhcp[ETH_LEN + 9] = 17;
        assert!(send(&mut s, &dhcp, t));
        assert!(asked(&mut s, t).is_empty());

        // Another connection from the address: the guest is back.
        assert!(send(
            &mut s,
            &says(&conn("192.168.223.2:40001", FAR), SYN, 5, 0, 0),
            t
        ));
        let q = asked(&mut s, t);
        assert_eq!(q.len(), 1);
        assert_eq!((q[0].src, q[0].dst), (c.peer, c.guest));
        assert_eq!((q[0].flags, q[0].seq, q[0].ack), (ACK, 499, 120));

        // It answers with what it expects, further on than it had said; the reset says the same.
        assert!(!send(&mut s, &says(&c, ACK, 120, 777, 0), t));
        let r = segment(&s.out.pop_front().unwrap()).unwrap();
        assert_eq!((r.flags, r.seq), (RST, 777));
        // Asked again, it has nothing left there.
        assert_eq!(asked(&mut s, t + AGAIN[0]).len(), 1);
        assert!(!send(&mut s, &says(&c, RST, 120, 0, 0), t));
        assert!(s.cut.is_empty());
        assert_eq!(s.ended.len(), 1);
    }

    #[test]
    fn what_the_guest_sends_on_a_cut_connection_is_reset_and_goes_nowhere() {
        let c = conn(GUEST, FAR);
        let t = Instant::now();
        let mut s = resumed(&[c], t);
        assert!(!send(&mut s, &says(&c, ACK, 120, 500, 30), t));
        let r = segment(&s.out.pop_front().unwrap()).unwrap();
        assert_eq!((r.flags, r.seq), (RST, 500));
    }

    #[test]
    fn a_connection_to_the_mac_or_a_neighbour_is_left_alone() {
        let far = conn(GUEST, FAR);
        let near = [
            conn(GUEST, MAC_ITSELF),
            conn(GUEST, "192.168.223.1:22"),
            conn("192.168.223.2:22", "192.168.223.3:50000"),
        ];
        let t = Instant::now();
        let mut s = resumed(&[&near[..], &[far]].concat(), t);
        // The first word is on one of them, and it passes.
        assert!(send(&mut s, &says(&near[0], ACK, 120, 500, 5), t));
        let q = asked(&mut s, t);
        assert_eq!(q.len(), 1);
        assert_eq!(q[0].src, far.peer);
        // They are noted again, for the next suspend.
        assert!(near.iter().all(|c| s.open.contains_key(c)));
    }

    #[test]
    fn what_netd_carried_is_cut_whoever_the_peer_is() {
        let host = host();
        for (guest, peer) in [
            ("192.168.127.2:40000", MAC_ITSELF),
            ("192.168.127.2:40000", "192.168.127.1:53"),
            ("192.168.223.2:22", "192.168.127.1:33000"),
        ] {
            assert!(!survives(&conn(guest, peer), &host), "{guest} {peer}");
        }
    }

    #[test]
    fn a_guest_that_connects_anew_from_the_same_port_is_let_through() {
        let c = conn(GUEST, FAR);
        let t = Instant::now();
        let mut s = resumed(&[c], t);
        assert!(send(&mut s, &says(&c, SYN, 9000, 0, 0), t));
        assert!(s.cut.is_empty());
        assert!(asked(&mut s, t).is_empty());
        assert_eq!(s.open[&c].said.next, 9001);
    }

    #[test]
    fn asking_ends_and_so_does_waiting_for_an_address_that_never_comes_back() {
        let there = conn(GUEST, FAR);
        let elsewhere = conn("192.168.127.2:40000", FAR);
        let mut t = Instant::now();
        let mut s = resumed(&[there, elsewhere], t);
        send(
            &mut s,
            &says(&conn("192.168.223.2:1", FAR), SYN, 1, 0, 0),
            t,
        );
        let mut questions = 0;
        for _ in 0..200 {
            questions += asked(&mut s, t).len();
            t += Duration::from_secs(1);
        }
        assert_eq!(questions, AGAIN.len() + 1);
        assert!(s.cut.is_empty());
    }

    #[test]
    fn closed_connections_are_not_kept() {
        let (a, b, c) = (
            conn(GUEST, FAR),
            conn("192.168.223.2:2", FAR),
            conn("192.168.223.2:3", FAR),
        );
        let mut s = State::new();
        for x in [&a, &b, &c] {
            note(&mut s, &says(x, SYN, 1, 0, 0));
        }
        // Both ends of the first closed, in either order, with the guest's last word after them.
        note(&mut s, &says(&a, FIN | ACK, 2, 9, 0));
        s.peer_said(&segment(&from_peer(&a, MAC, SOME_MAC, FIN | ACK, 9, 3)).unwrap());
        note(&mut s, &says(&a, ACK, 3, 10, 0));
        // The peer reset the second.
        s.peer_said(&segment(&from_peer(&b, MAC, SOME_MAC, RST, 9, 0)).unwrap());
        let text = s.save();
        assert_eq!(text, format!("{} {} 2 0\n", c.guest, c.peer));
    }

    #[test]
    fn a_retransmission_does_not_take_back_what_was_said() {
        let c = conn(GUEST, FAR);
        let mut s = State::new();
        note(&mut s, &says(&c, SYN, u32::MAX - 10, 0, 0));
        note(&mut s, &says(&c, ACK, u32::MAX - 9, 5, 100));
        let next = (u32::MAX - 9).wrapping_add(100);
        note(&mut s, &says(&c, ACK, u32::MAX - 9, 6, 50));
        assert_eq!(s.open[&c].said, Said { next, ack: 6 });
    }

    #[test]
    fn past_the_most_kept_the_idle_go_first() {
        let mut s = State::new();
        let nth = |i: usize| conn(&format!("192.168.223.2:{}", 1000 + i), "93.184.216.34:443");
        for i in 0..MAX_OPEN + 1 {
            note(&mut s, &says(&nth(i), SYN, 1, 0, 0));
        }
        assert!(s.open.len() <= MAX_OPEN);
        assert!(!s.open.contains_key(&nth(0)));
        assert!(s.open.contains_key(&nth(MAX_OPEN)));
        assert!(s.open.contains_key(&nth(MAX_OPEN - 1)));
    }

    #[test]
    fn a_suspend_right_after_a_resume_keeps_what_was_not_yet_told() {
        let c = conn(GUEST, FAR);
        let s = resumed(&[c], Instant::now());
        assert_eq!(s.save(), format!("{} {} 120 500\n", c.guest, c.peer));
    }

    #[test]
    fn a_damaged_file_costs_only_its_damaged_lines() {
        let mut s = State::new();
        s.load(
            "nonsense\n192.168.223.2:1 1.2.3.4:5 6\n\n192.168.223.2:1 1.2.3.4:5 6 7\n",
            Instant::now(),
        );
        assert_eq!(s.cut.len(), 1);
    }

    #[test]
    fn the_file_has_one_name_whatever_the_snapshots_is() {
        for name in ["snapshot.bin", "snapshot.bin.new", "snapshot.bin.consumed"] {
            assert_eq!(
                beside(&Path::new("/vm/run").join(name)),
                Path::new("/vm/run/snapshot.connections")
            );
        }
        assert_eq!(
            beside(Path::new("/d/a.raw.limina-suspend.bin.consumed")),
            Path::new("/d/a.raw.limina-suspend.connections")
        );
    }

    #[test]
    fn the_macs_own_addresses_are_read() {
        assert!(host_addresses().contains(&Ipv4Addr::LOCALHOST));
    }
}
