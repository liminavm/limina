// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! What a running VM is like right now, and the knobs that change it: the supervisor's half.
//!
//! The supervisor binds `$TMPDIR/limina-vm-<pid>.sock` and answers a line protocol there, framed
//! like the debug socket's (`limina_debug::wire`): report lines, then `ok` or `err <why>`.
//!
//! ```text
//! > info
//! < ssh-port 2223
//! < parked no
//! < stopping no
//! < window yes
//! < address 192.168.64.7
//! < ok
//! > ssh-port 2300
//! < ssh-port 2300
//! < ok
//! > watch
//! < ssh-port 2300
//! < ok
//! < ssh-port 2301        (pushed whenever it changes, for as long as the client stays)
//! ```
//!
//! `address` is the address the guest's NIC holds, as the worker learns it from the DHCP
//! acknowledgement that reaches the guest (`limina-vmm`'s `krun::lease`): `address none` before
//! one (or without a NIC), `address failed <why>` when the NIC would not start — a bridged NIC on
//! an interface vmnet will not take, say. It is the one way to reach a bridged guest, whose address
//! the LAN's DHCP server hands out; `limina address` is its command-line client.
//!
//! `mem-held-mib`, `mem-in-use-mib` and `cpu-permille` say what the VM costs the Mac right now,
//! sampled every [`USAGE_EVERY`]: the physical footprint of the worker and its helpers (a Metal
//! transport's GPU host) — what Activity Monitor bills them —
//! the memory Linux says it is using (`none` until a guest reports it), and their CPU in
//! thousandths of the whole Mac. While there is no worker (parked, or between a reset's two
//! workers) the report says `mem-held-mib none` and leaves the other two out: a watcher folds
//! pushes into what it already has, so usage that ends has to be said to have ended. A supervisor
//! too old to report usage sends none of the three.
//!
//! `picture` writes a small PNG of the main display's frame to [`picture_path`] and answers the
//! report; it fails with the reason when there is no frame (a headless run, a window not yet
//! up). The control center asks for one every few seconds while it shows the VM's card.
//!
//! `recent` answers with the usage of the last five minutes, a line per sample taken, as
//! `vmlib::usage` writes them (`<when> <seconds covered> <MiB held> <CPU in thousandths>`). The
//! control center's Resources page asks for it every second while it is on screen.
//!
//! `show` brings the VM's window to the front and answers the report; a run without a window
//! refuses it. The control center asks for it because macOS lets it bring another process's window
//! forward only while it is the active application, which choosing from its menu-bar icon does not
//! make it.
//!
//! `ssh-port none` means the VM has no network with a forward, or it is not up yet. `parked yes`
//! means the guest is suspended and its window is waiting for a play click: the supervisor is
//! still up, but there is no worker behind it. `window` says whether the run has one at all. After `watch`
//! the connection carries only those pushed lines, so a watcher that also wants to change
//! something opens a second connection. The control center keeps one watch open per running VM
//! (`center::live`); `limina ssh-port` is the command-line client.
//!
//! `input <verb…>` lines inject keyboard and pointer events into the guest's virtio-input
//! devices (`crate::inject`, whose `HELP` lists the verbs); `limina input` is their client.
//! They are refused unless the VM's `input-inject` lever is on (`debug_ctl::INPUT_INJECT`, off
//! by default, read per request). With it on, any process of the same user can type into the
//! guest through this socket, with none of the Accessibility (TCC) grant that osascript-driven
//! input needs.
//!
//! `reset` kills the VM's worker and cold-boots a fresh one behind the same supervisor, window,
//! and SSH port (`supervisor::request_reset`); `limina reset` is its client. The answer
//! comes once the fresh worker is running (`worker-pid <pid>`). It is refused unless the VM's
//! `lifecycle-control` lever is on (`debug_ctl::LIFECYCLE_CONTROL`, off by default, read per
//! request). Stopping a VM needs no lever and no socket: it is a signal to the supervisor, which
//! any process of the same user can already send (`limina stop`).
//!
//! `net-switch vmnet|netd` moves a `--net-auto` NIC to that side (`limina net-switch`). It is
//! answered once the worker has taken the request; the move itself takes seconds and the VM log
//! says when it is done. It is refused unless the VM's `net-switch` lever is on
//! (`debug_ctl::NET_SWITCH`, off by default, read per request).
//!
//! `console` turns the connection into the guest's serial line, raw bytes both ways, for as long
//! as the client stays (`crate::serial_console`; `limina console` is its client): the recent
//! output, then everything as it arrives, across reboots. Watching is free; typing reaches the
//! guest only while the VM's `console-input` lever is on (`debug_ctl::CONSOLE_INPUT`).
//!
//! Like the debug socket it is reachable by any process of the same user. Moving the SSH forward
//! binds a different loopback port on the host; the guest and its network are untouched.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::Ipv4Addr;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context, Result};
use limina_debug::wire;

use crate::forward::SshForward;
use limina_launch::connect::Endpoint;

/// How long a client waits for an answer. A move asks the worker, which answers in milliseconds.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a push may block on a watcher that stopped reading before it is dropped.
const PUSH_TIMEOUT: Duration = Duration::from_secs(1);

/// How often the usage lines are sampled. Matches the control center's own refresh pace.
pub const USAGE_EVERY: Duration = Duration::from_secs(2);

/// How long the guest's own memory reading stays good: a few of its reports, which come every
/// couple of seconds while a memory policy runs. An older one is from a guest that stopped.
const GUEST_MEM_FRESH: Duration = Duration::from_secs(30);

/// The VM's SSH forward, once `run_vm` has started one.
static FORWARD: Mutex<Option<SshForward>> = Mutex::new(None);

/// The worker's network control link, on a NIC that switches sides.
static NET_CONTROL: Mutex<Option<Endpoint>> = Mutex::new(None);

/// The window is parked on a suspended guest (no worker until the play click).
static PARKED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether this run has a window.
static WINDOWED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The address the guest's NIC holds, as the worker last reported it.
static ADDRESS: Mutex<GuestAddress> = Mutex::new(GuestAddress::None);

/// The run's boot disk, canonicalized: what `limina <verb> <disk>` matches a run by.
static DISK: Mutex<Option<PathBuf>> = Mutex::new(None);

/// What writes a managed VM's last day of usage; the sampler feeds it, and [`cleanup`] ends it.
static HISTORY: Mutex<Option<crate::vmlib::usage::Recorder>> = Mutex::new(None);

/// The sampler's last few minutes.
static RECENT: Mutex<crate::vmlib::usage::Recent> = Mutex::new(crate::vmlib::usage::Recent::new());

/// What the VM costs the Mac, as the sampler last saw it.
static USAGE: Mutex<Option<Usage>> = Mutex::new(None);

/// The memory the guest last said it uses, in KiB, and when.
static GUEST_MEM: Mutex<Option<(std::time::Instant, u64)>> = Mutex::new(None);

/// Connections that sent `watch`, each owed every change.
static WATCHERS: Mutex<Vec<UnixStream>> = Mutex::new(Vec::new());

/// Socket path to remove on exit (see `control::cleanup` for why this is a static).
static CLEANUP_PATH: Mutex<Option<PathBuf>> = Mutex::new(None);

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// One request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Request {
    /// Report the VM's runtime state.
    Info,
    /// Report it, then push every change until the client leaves.
    Watch,
    /// Move the SSH forward to this host port.
    SshPort(u16),
    /// Kill the worker and cold-boot a fresh one (`lifecycle-control` lever).
    Reset,
    /// Move a `--net-auto` NIC to this side (`net-switch` lever).
    NetSwitch(NetSide),
    /// Write a small picture of the main display's frame to [`picture_path`] (the control
    /// center's card).
    Picture,
    /// Bring the VM's window in front of every other application's.
    Show,
    /// Report the last minutes' usage samples (the control center's Resources page).
    Recent,
}

/// A side a `--net-auto` NIC can be on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetSide {
    Vmnet,
    Netd,
}

impl NetSide {
    fn word(self) -> &'static str {
        match self {
            NetSide::Vmnet => "vmnet",
            NetSide::Netd => "netd",
        }
    }
}

impl std::str::FromStr for NetSide {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "vmnet" => Ok(NetSide::Vmnet),
            "netd" => Ok(NetSide::Netd),
            _ => Err(format!("{s:?} is not a side (vmnet or netd)")),
        }
    }
}

impl Request {
    pub fn parse(line: &str) -> Result<Self, String> {
        let mut words = line.split_whitespace();
        let req = match words.next() {
            Some("info") => Request::Info,
            Some("watch") => Request::Watch,
            Some("reset") => Request::Reset,
            Some("picture") => Request::Picture,
            Some("show") => Request::Show,
            Some("recent") => Request::Recent,
            Some("net-switch") => {
                Request::NetSwitch(words.next().ok_or("net-switch needs a side")?.parse()?)
            }
            Some("ssh-port") => {
                let port = words.next().ok_or("ssh-port needs a port")?;
                Request::SshPort(
                    port.parse()
                        .map_err(|_| format!("{port:?} is not a port number"))?,
                )
            }
            Some(other) => return Err(format!("unknown request {other}")),
            None => return Err("empty request".into()),
        };
        if let Some(extra) = words.next() {
            return Err(format!("unexpected {extra:?} after the request"));
        }
        Ok(req)
    }

    pub fn to_line(self) -> String {
        match self {
            Request::Info => "info".into(),
            Request::Watch => "watch".into(),
            Request::SshPort(p) => format!("ssh-port {p}"),
            Request::Reset => "reset".into(),
            Request::NetSwitch(side) => format!("net-switch {}", side.word()),
            Request::Picture => "picture".into(),
            Request::Show => "show".into(),
            Request::Recent => "recent".into(),
        }
    }
}

/// The address the guest's NIC holds.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum GuestAddress {
    /// No DHCP acknowledgement yet, or no NIC.
    #[default]
    None,
    At(Ipv4Addr),
    /// The NIC would not start, and why.
    Failed(String),
}

impl GuestAddress {
    /// The value of an `address` line, as the worker and the supervisor both write it.
    pub fn word(&self) -> String {
        match self {
            GuestAddress::None => "none".into(),
            GuestAddress::At(ip) => ip.to_string(),
            GuestAddress::Failed(why) => format!("failed {why}"),
        }
    }

    pub fn parse(word: &str) -> Self {
        let word = word.trim();
        if let Some(why) = word.strip_prefix("failed ") {
            return GuestAddress::Failed(why.to_string());
        }
        word.parse().map_or(GuestAddress::None, GuestAddress::At)
    }
}

/// What a running VM costs the Mac.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    /// The worker's physical footprint, MiB.
    pub held_mib: u64,
    /// What Linux says it is using, MiB; `None` until a guest reports it.
    pub in_use_mib: Option<u64>,
    /// The worker's CPU since the previous sample, in thousandths of the whole Mac.
    pub cpu_permille: u32,
}

/// A running VM as its supervisor reports it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Info {
    /// The host port of the guest's SSH forward; `None` without a network that has one (or before
    /// it is up).
    pub ssh_port: Option<u16>,
    /// The guest is suspended and the supervisor's window is parked on it. A supervisor too old
    /// to say reads as not parked.
    pub parked: bool,
    /// The VM was asked to stop, which is not taken back. A supervisor too old to say reads as not.
    pub stopping: bool,
    /// The guest is paused because the Mac has no room for its disk ([`DiskFull`]).
    pub disk_full: bool,
    /// A suspend was asked for and is under way. A supervisor too old to say reads as not.
    pub suspending: bool,
    /// Whether the run has a window. A supervisor too old to say reads as none.
    pub windowed: bool,
    /// The address the guest's NIC holds. A supervisor too old to say reads as none.
    pub address: GuestAddress,
    /// What it costs the Mac; `None` without a worker, or from a supervisor too old to say.
    pub usage: Option<Usage>,
}

impl Info {
    fn current() -> Self {
        Info {
            ssh_port: lock(&FORWARD).as_ref().map(SshForward::port),
            parked: PARKED.load(std::sync::atomic::Ordering::SeqCst),
            stopping: crate::supervisor::stop_requested(),
            disk_full: disk_full().is_some(),
            suspending: crate::supervisor::suspend_requested(),
            windowed: WINDOWED.load(std::sync::atomic::Ordering::SeqCst),
            address: lock(&ADDRESS).clone(),
            usage: *lock(&USAGE),
        }
    }

    fn to_lines(&self) -> Vec<String> {
        let mut lines = vec![
            match self.ssh_port {
                Some(p) => format!("ssh-port {p}"),
                None => "ssh-port none".into(),
            },
            format!("parked {}", if self.parked { "yes" } else { "no" }),
            format!("stopping {}", if self.stopping { "yes" } else { "no" }),
            format!("disk-full {}", if self.disk_full { "yes" } else { "no" }),
            format!("suspending {}", if self.suspending { "yes" } else { "no" }),
            format!("window {}", if self.windowed { "yes" } else { "no" }),
            format!("address {}", self.address.word()),
        ];
        if let Some(u) = self.usage {
            lines.push(format!("mem-held-mib {}", u.held_mib));
            lines.push(match u.in_use_mib {
                Some(m) => format!("mem-in-use-mib {m}"),
                None => "mem-in-use-mib none".into(),
            });
            lines.push(format!("cpu-permille {}", u.cpu_permille));
        } else {
            lines.push("mem-held-mib none".into());
        }
        lines
    }

    /// Fold one report line in. Lines this build does not know are skipped, so a newer
    /// supervisor can report more without breaking an older client.
    fn apply(&mut self, line: &str) {
        if let Some(v) = line.strip_prefix("ssh-port ") {
            self.ssh_port = v.trim().parse().ok();
        } else if let Some(v) = line.strip_prefix("parked ") {
            self.parked = v.trim() == "yes";
        } else if let Some(v) = line.strip_prefix("stopping ") {
            self.stopping = v.trim() == "yes";
        } else if let Some(v) = line.strip_prefix("disk-full ") {
            self.disk_full = v.trim() == "yes";
        } else if let Some(v) = line.strip_prefix("suspending ") {
            self.suspending = v.trim() == "yes";
        } else if let Some(v) = line.strip_prefix("window ") {
            self.windowed = v.trim() == "yes";
        } else if let Some(v) = line.strip_prefix("address ") {
            self.address = GuestAddress::parse(v);
        } else if let Some(v) = line.strip_prefix("mem-held-mib ") {
            // `none`: the worker is gone, and with it whatever usage a watcher last folded in.
            match v.trim().parse() {
                Ok(held) => self.usage.get_or_insert_with(Usage::default).held_mib = held,
                Err(_) => self.usage = None,
            }
        } else if let Some(v) = line.strip_prefix("mem-in-use-mib ") {
            self.usage.get_or_insert_with(Usage::default).in_use_mib = v.trim().parse().ok();
        } else if let Some(v) = line.strip_prefix("cpu-permille ") {
            self.usage.get_or_insert_with(Usage::default).cpu_permille =
                v.trim().parse().unwrap_or(0);
        }
    }

    fn from_lines<'a>(lines: impl IntoIterator<Item = &'a str>) -> Self {
        let mut info = Info::default();
        for l in lines {
            info.apply(l);
        }
        info
    }
}

/// Where the supervisor with this pid answers.
pub fn socket_path(pid: u32) -> PathBuf {
    std::env::temp_dir().join(format!("limina-vm-{pid}.sock"))
}

/// Where the supervisor with this pid writes the picture a `picture` request asks for: beside
/// its socket, private to the user like it, and gone with it.
pub fn picture_path(pid: u32) -> PathBuf {
    std::env::temp_dir().join(format!("limina-vm-{pid}.png"))
}

/// The picture's width in pixels: twice a card's thumbnail, for a Retina screen.
const PICTURE_WIDTH: usize = 256;

/// Publish the VM's SSH forward (and tell every watcher).
pub fn set_forward(forward: Option<SshForward>) {
    *lock(&FORWARD) = forward;
    push();
}

/// The host port a worker about to be spawned is to hold the SSH forward on, if the VM has one:
/// where it was, unless limina chose that one and another process has taken it since. Nothing
/// holds the port while a VM sits suspended in its window.
pub fn forward_port_for_spawn() -> Option<u16> {
    let forward = lock(&FORWARD).clone()?;
    if let Some(port) = forward.repick_if_taken() {
        println!("guest SSH forward ready: ssh -p {port} <user>@127.0.0.1");
        push();
    }
    Some(forward.port())
}

/// Publish the address the guest's NIC holds (and tell every watcher). A change is printed too, as
/// the SSH forward's port is: the VM log then says it without asking.
pub fn set_address(address: GuestAddress) {
    let mut now = lock(&ADDRESS);
    if *now == address {
        return;
    }
    match &address {
        GuestAddress::At(ip) => println!("guest address: {ip}"),
        GuestAddress::Failed(why) => println!("guest network failed: {why}"),
        GuestAddress::None => {}
    }
    *now = address;
    drop(now);
    push();
}

/// How long to wait before asking a worker for its NIC's address again.
const ADDRESS_RETRY: Duration = Duration::from_millis(500);

/// Follow the address the guest's NIC holds, over the worker's network control link, for the
/// rest of the run: each worker the supervisor starts behind the link is followed in turn, and the
/// address is none between them.
pub fn follow_address(link: Endpoint) {
    let spawned = std::thread::Builder::new()
        .name("guest-address".into())
        .spawn(move || {
            loop {
                if let Ok(stream) = link.connect() {
                    let _ = follow_worker(&stream);
                    set_address(GuestAddress::None);
                }
                std::thread::sleep(ADDRESS_RETRY);
            }
        });
    if let Err(e) = spawned {
        log::error!("runtime: cannot follow the guest's address: {e}");
    }
}

/// Watch one worker's NIC until the worker goes away.
fn follow_worker(stream: &UnixStream) -> std::io::Result<()> {
    (&*stream).write_all(b"watch\n")?;
    for line in BufReader::new(stream).lines() {
        if let Some(v) = line?.strip_prefix("address ") {
            set_address(GuestAddress::parse(v));
        }
    }
    Ok(())
}

/// Publish the worker's network control link, on a NIC that switches sides.
pub fn set_net_control(link: Option<Endpoint>) {
    *lock(&NET_CONTROL) = link;
}

/// The answer to `net-switch` while the `net-switch` lever is off.
pub fn net_switch_refusal() -> String {
    format!(
        "network switching is off for this VM; to allow `limina net-switch`, {}",
        crate::debug_ctl::how_to_enable(&crate::debug_ctl::NET_SWITCH)
    )
}

/// Hand a move to the worker, which carries it out on its own time.
fn net_switch(side: NetSide) -> Result<Vec<String>, String> {
    if !crate::debug_ctl::NET_SWITCH.on() {
        return Err(net_switch_refusal());
    }
    let link = lock(&NET_CONTROL)
        .clone()
        .ok_or("this VM's NIC does not switch sides (it needs --net-auto)")?;
    crate::forward::worker_request(&link, &format!("switch {}", side.word()))
        .map_err(|e| format!("{e:#}"))?;
    Ok(report())
}

/// Publish the run's boot disk (canonical), reported as `disk <path>` after the state lines. It
/// never changes during a run, so it is set once, before the socket is bound.
pub fn set_disk(disk: Option<PathBuf>) {
    *lock(&DISK) = disk;
}

/// Every line an `info` answers with: the state, then the run's identity.
fn report() -> Vec<String> {
    let mut lines = Info::current().to_lines();
    if let Some(disk) = lock(&DISK).as_ref() {
        lines.push(format!("disk {}", disk.display()));
    }
    lines
}

/// Note the memory the guest says it uses (total less available).
pub fn note_guest_mem_in_use(kib: u64) {
    *lock(&GUEST_MEM) = Some((std::time::Instant::now(), kib));
}

/// The memory the guest is using, in KiB, if it said so recently.
pub fn guest_mem_in_use_kib() -> Option<u64> {
    lock(&GUEST_MEM)
        .filter(|(at, _)| at.elapsed() < GUEST_MEM_FRESH)
        .map(|(_, kib)| kib)
}

/// The direct children of `pid`.
fn child_pids(pid: i32) -> Vec<i32> {
    let mut pids = vec![0 as libc::pid_t; 64];
    // SAFETY: the buffer is as large as we say; the call fills at most that many pids.
    let n = unsafe {
        libc::proc_listchildpids(
            pid,
            pids.as_mut_ptr().cast(),
            (pids.len() * std::mem::size_of::<libc::pid_t>()) as libc::c_int,
        )
    };
    // Counts pids on macOS, despite the man page's bytes.
    pids.truncate(usize::try_from(n).unwrap_or(0).min(pids.len()));
    pids.retain(|&p| p > 0);
    pids
}

/// Whether a report differs from the last one the sampler saw, which it becomes.
fn is_news(told: &mut Option<Info>, now: Info) -> bool {
    let news = told.as_ref() != Some(&now);
    *told = Some(now);
    news
}

/// Keep this run's usage in `path` (`vmlib::usage`). Before [`sample_usage`].
pub fn keep_history(path: PathBuf) {
    *lock(&HISTORY) = Some(crate::vmlib::usage::Recorder::new(path));
}

/// Sample what the VM costs the Mac every [`USAGE_EVERY`], on a thread for the process's
/// lifetime, telling every watcher when anything in the report changes.
pub fn sample_usage() {
    let spawned = std::thread::Builder::new()
        .name("runtime-usage".into())
        .spawn(|| {
            let cores = std::thread::available_parallelism().map_or(1, |n| n.get() as u32);
            // Each process's CPU time at the last sample: one that appears between two counts
            // only from its first sample, not with all it used before.
            let mut last: Option<(std::time::Instant, HashMap<i32, Duration>)> = None;
            let mut told = None;
            loop {
                let pid = crate::supervisor::worker_pid();
                let now = std::time::Instant::now();
                // What the CPU figure is about; the first sample of a worker has none.
                let took = last.as_ref().map(|(at, _)| now - *at);
                let usage = (pid > 0)
                    .then(|| {
                        let held = crate::vcpu_policy::process_footprint(pid)?;
                        crate::vcpu_policy::process_cpu_time(pid)?;
                        // The worker's helpers (a Metal transport's GPU host) are this VM's too.
                        let procs: Vec<i32> = std::iter::once(pid).chain(child_pids(pid)).collect();
                        let held = held
                            + procs[1..]
                                .iter()
                                .filter_map(|&c| crate::vcpu_policy::process_footprint(c))
                                .sum::<u64>();
                        let times: HashMap<i32, Duration> = procs
                            .iter()
                            .filter_map(|&p| Some((p, crate::vcpu_policy::process_cpu_time(p)?)))
                            .collect();
                        let permille = match &last {
                            Some((at, was)) => {
                                let used = times
                                    .iter()
                                    .filter_map(|(p, t)| Some(t.saturating_sub(*was.get(p)?)))
                                    .sum();
                                cpu_permille(used, now - *at, cores)
                            }
                            None => 0,
                        };
                        last = Some((now, times));
                        let in_use = guest_mem_in_use_kib().map(|kib| kib / 1024);
                        Some(Usage {
                            held_mib: held / (1024 * 1024),
                            in_use_mib: in_use,
                            cpu_permille: permille,
                        })
                    })
                    .flatten();
                if usage.is_none() {
                    last = None;
                }
                // A worker's first sample has no CPU figure yet, so it is not one to keep.
                if usage.is_none() || took.is_some() {
                    let wall = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |d| d.as_secs() as i64);
                    lock(&RECENT).note(usage.zip(took), wall);
                    if let Some(history) = lock(&HISTORY).as_mut() {
                        history.note(usage.zip(took), wall);
                    }
                }
                *lock(&USAGE) = usage;
                // The whole report, not the usage alone: nothing pushes when the VM is asked to
                // stop, since a signal handler cannot, and an idle guest's usage may not move.
                if is_news(&mut told, Info::current()) {
                    push();
                }
                std::thread::sleep(USAGE_EVERY);
            }
        });
    if let Err(e) = spawned {
        log::warn!("runtime: no usage reports for this run: {e}");
    }
}

/// `used` CPU over `over` wall time, in thousandths of `cores` cores.
fn cpu_permille(used: Duration, over: Duration, cores: u32) -> u32 {
    let wall = over.as_secs_f64() * f64::from(cores.max(1));
    if wall <= 0.0 {
        return 0;
    }
    ((used.as_secs_f64() / wall) * 1000.0)
        .round()
        .clamp(0.0, 1000.0) as u32
}

/// Say that this run has a window. Before anything can ask.
pub fn set_windowed() {
    WINDOWED.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// The guest is paused: the volume its disk is on has no room for what it writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskFull {
    /// What has to be free before it runs on.
    pub need_mib: u64,
    /// The volume's name; empty for the Mac's own disk.
    pub volume: String,
}

impl DiskFull {
    /// The worker's words after `diskfull`: `<MiB> <volume>`.
    pub fn parse(words: &str) -> Option<Self> {
        let (need, volume) = words.split_once(' ').unwrap_or((words, ""));
        Some(Self {
            need_mib: need.parse().ok()?,
            volume: volume.to_string(),
        })
    }

    /// What is wrong, and what ends it.
    pub fn say(&self) -> [String; 2] {
        let full = if self.volume.is_empty() {
            "The Mac's disk is full".to_string()
        } else {
            format!("The disk “{}” is full", self.volume)
        };
        [
            full,
            format!(
                "The machine is paused until {} is free. Nothing is lost.",
                crate::center::cards::mib(self.need_mib)
            ),
        ]
    }
}

static DISK_FULL: Mutex<Option<DiskFull>> = Mutex::new(None);

/// Publish that the guest is paused for want of disk space, or no longer is.
pub fn set_disk_full(full: Option<DiskFull>) {
    if std::mem::replace(&mut *lock(&DISK_FULL), full.clone()) != full {
        push();
    }
}

pub fn disk_full() -> Option<DiskFull> {
    lock(&DISK_FULL).clone()
}

/// Publish whether the window is parked on a suspended guest (and tell every watcher).
pub fn set_parked(parked: bool) {
    PARKED.store(parked, std::sync::atomic::Ordering::SeqCst);
    push();
}

/// How long a `reset` answer waits for the fresh worker. Its spawn goes through launchd, which
/// takes about a second.
const RESET_TIMEOUT: Duration = Duration::from_secs(60);

/// The answer to `reset` while the `lifecycle-control` lever is off.
pub fn reset_refusal() -> String {
    format!(
        "lifecycle control is off for this VM; to allow `limina reset`, {}",
        crate::debug_ctl::how_to_enable(&crate::debug_ctl::LIFECYCLE_CONTROL)
    )
}

/// Reset the VM and wait for the fresh worker: the request is answered once it can be relied on.
fn reset() -> Result<Vec<String>, String> {
    if !crate::debug_ctl::LIFECYCLE_CONTROL.on() {
        return Err(reset_refusal());
    }
    if PARKED.load(std::sync::atomic::Ordering::SeqCst) {
        return Err("the guest is suspended: there is no worker to reset".into());
    }
    let old = crate::supervisor::request_reset()?;
    log::warn!("runtime: reset requested (worker {old})");
    let deadline = std::time::Instant::now() + RESET_TIMEOUT;
    loop {
        let now = crate::supervisor::worker_pid();
        if now > 0 && now != old {
            return Ok(vec![format!("worker-pid {now}")]);
        }
        if crate::supervisor::stop_requested() {
            return Err("the VM stopped instead of relaunching".into());
        }
        if crate::supervisor::reset_skipped() {
            return Err("not reset: a stop or suspend of this VM got there first".into());
        }
        if std::time::Instant::now() >= deadline {
            return Err(format!(
                "no fresh worker within {RESET_TIMEOUT:?} of the reset; the VM log says why"
            ));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Answer one request (`watch` is answered in `serve_client`, which also keeps the client).
fn handle(req: Request) -> Result<Vec<String>, String> {
    match req {
        Request::Reset => reset(),
        Request::NetSwitch(side) => net_switch(side),
        Request::Info | Request::Watch => Ok(report()),
        Request::Recent => Ok(lock(&RECENT)
            .samples()
            .map(|s| s.line().trim_end().to_string())
            .collect()),
        Request::Picture => {
            crate::window::still::picture(&picture_path(std::process::id()), PICTURE_WIDTH)?;
            Ok(report())
        }
        Request::Show => {
            crate::window::show()?;
            Ok(report())
        }
        Request::SshPort(port) => {
            let forward = lock(&FORWARD)
                .clone()
                .ok_or("this VM has no NAT network to forward SSH through")?;
            forward.set(port).map_err(|e| format!("{e:#}"))?;
            // The same line the boot printed: scripts that read the log take the last one.
            println!("guest SSH forward ready: ssh -p {port} <user>@127.0.0.1");
            push();
            Ok(report())
        }
    }
}

/// Send the current state to every watcher, dropping the ones that are gone.
fn push() {
    let mut text = report().join("\n");
    text.push('\n');
    lock(&WATCHERS).retain_mut(|w| w.write_all(text.as_bytes()).is_ok());
}

/// Bind the socket and answer it on a thread for the process's lifetime.
pub fn serve() -> Result<()> {
    let path = socket_path(std::process::id());
    serve_at(&path)?;
    *lock(&CLEANUP_PATH) = Some(path);
    Ok(())
}

fn serve_at(path: &Path) -> Result<()> {
    // A SIGKILLed run with a recycled pid leaves its socket behind; bind over it.
    let _ = std::fs::remove_file(path);
    let listener = UnixListener::bind(path)
        .with_context(|| format!("binding the runtime socket at {}", path.display()))?;
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    log::info!("runtime: answering at {}", path.display());
    std::thread::Builder::new()
        .name("runtime-socket".into())
        .spawn(move || {
            for stream in listener.incoming() {
                match stream {
                    // One thread per client: a watcher holds its connection for the VM's life.
                    Ok(s) => {
                        let _ = std::thread::Builder::new()
                            .name("runtime-client".into())
                            .spawn(move || serve_client(s));
                    }
                    Err(e) => log::warn!("runtime: accept failed: {e}"),
                }
            }
        })
        .context("spawning the runtime socket thread")?;
    Ok(())
}

/// The longest request line a client may send. Generous for a `type` line, and what keeps a
/// client that never sends a newline from growing the supervisor's buffer without bound.
const MAX_LINE: u64 = 64 * 1024;

/// A reader's lines, ending (with an error) at the first one longer than [`MAX_LINE`].
fn capped_lines<R: BufRead>(mut reader: R) -> impl Iterator<Item = std::io::Result<String>> {
    use std::io::Read;
    std::iter::from_fn(move || {
        let mut buf = String::new();
        match reader.by_ref().take(MAX_LINE + 1).read_line(&mut buf) {
            Ok(0) => None,
            Ok(_) if !buf.ends_with('\n') && buf.len() as u64 > MAX_LINE => Some(Err(
                std::io::Error::new(std::io::ErrorKind::InvalidData, "request line too long"),
            )),
            Ok(_) => {
                let line = buf.strip_suffix('\n').unwrap_or(&buf);
                Some(Ok(line.strip_suffix('\r').unwrap_or(line).to_string()))
            }
            Err(e) => Some(Err(e)),
        }
    })
}

pub(crate) fn serve_client(stream: UnixStream) {
    let Ok(mut out) = stream.try_clone() else {
        return;
    };
    let mut lines = capped_lines(BufReader::new(stream));
    // This connection's injected input: what it holds is released when it drops, on every way
    // out of this function (`inject::Session`).
    let mut input = crate::inject::Session::default();
    while let Some(Ok(line)) = lines.next() {
        if let Some(verb) = line
            .strip_prefix(crate::inject::PREFIX)
            .filter(|rest| rest.is_empty() || rest.starts_with(' '))
        {
            // The lever's refusal comes first: `run` answers it, parked or not.
            let result = if crate::debug_ctl::INPUT_INJECT.on()
                && PARKED.load(std::sync::atomic::Ordering::SeqCst)
            {
                Err("the guest is suspended: there is no worker to take input".to_string())
            } else {
                input.run(verb)
            };
            if out.write_all(answer(result).as_bytes()).is_err() {
                return;
            }
            continue;
        }
        if line.trim() == CONSOLE {
            let refused = crate::serial_console::refusal().map(str::to_string);
            let failed = refused.is_some();
            if out
                .write_all(answer(refused.map_or(Ok(vec![]), Err)).as_bytes())
                .is_err()
                || failed
            {
                return;
            }
            // The client sends nothing until it has read the `ok`, so the reader holds no
            // buffered byte of its typing: the line is the connection's from here.
            crate::serial_console::attach(out);
            return;
        }
        let req = Request::parse(&line);
        if req == Ok(Request::Watch) {
            // Answer and register under the lock the pushes take, so no change slips between
            // the state this client is told and the first push it gets.
            let mut watchers = lock(&WATCHERS);
            if out.write_all(answer(Ok(report())).as_bytes()).is_err() {
                return;
            }
            let _ = out.set_write_timeout(Some(PUSH_TIMEOUT));
            watchers.push(out);
            drop(watchers);
            // Nothing more is read; the connection ends when the client closes it, and the next
            // push drops it then.
            for _ in lines {}
            return;
        }
        if out
            .write_all(answer(req.and_then(handle)).as_bytes())
            .is_err()
        {
            return;
        }
    }
}

/// One answer on the wire: the report lines and `ok`, or the one `err` line.
fn answer(result: Result<Vec<String>, String>) -> String {
    match result {
        Ok(report) => {
            let mut s = String::new();
            for l in report {
                s.push_str(&l);
                s.push('\n');
            }
            s.push_str(wire::OK);
            s.push('\n');
            s
        }
        Err(why) => format!("{}\n", wire::err_line(&why)),
    }
}

/// Remove the socket (idempotent; safe from any exit path).
pub fn cleanup() {
    if let Some(path) = lock(&CLEANUP_PATH).take() {
        let _ = std::fs::remove_file(path);
    }
    let _ = std::fs::remove_file(picture_path(std::process::id()));
    // The run's last seconds: the process usually goes before the sampler's next look would find
    // the worker gone. Taken, so that a look after this one writes nothing.
    if let Some(mut history) = lock(&HISTORY).take() {
        history.finish();
    }
}

// ---------------------------------------------------------------------------
// Clients: the control center and `limina ssh-port`.
// ---------------------------------------------------------------------------

/// The request that turns a connection into the serial line.
const CONSOLE: &str = "console";

/// Attach to the VM's serial line: the stream, past the `ok`, carries raw bytes both ways.
pub fn console(pid: u32) -> Result<UnixStream> {
    console_on(connect(pid)?)
}

fn console_on(stream: UnixStream) -> Result<UnixStream> {
    (&stream).write_all(format!("{CONSOLE}\n").as_bytes())?;
    // One byte at a time: the backlog follows the answer at once, and a buffered reader would
    // take it along with the answer and drop it.
    let mut first = Vec::new();
    let mut byte = [0u8; 1];
    while first.len() < 4096 {
        if (&stream).read(&mut byte)? == 0 {
            anyhow::bail!("the supervisor closed the connection");
        }
        if byte[0] == b'\n' {
            break;
        }
        first.push(byte[0]);
    }
    let first = String::from_utf8_lossy(&first);
    let first = first.trim_end();
    if first != wire::OK {
        anyhow::bail!(
            "{}",
            first
                .strip_prefix("err ")
                .unwrap_or("the supervisor has no console (an older build?)")
        );
    }
    stream.set_read_timeout(None)?;
    stream.set_write_timeout(None)?;
    Ok(stream)
}

fn connect(pid: u32) -> Result<UnixStream> {
    connect_at(&socket_path(pid))
        .with_context(|| format!("reaching supervisor {pid} (a build with the runtime socket?)"))
}

fn connect_at(path: &Path) -> Result<UnixStream> {
    let stream =
        UnixStream::connect(path).with_context(|| format!("connecting to {}", path.display()))?;
    stream.set_read_timeout(Some(ANSWER_TIMEOUT))?;
    stream.set_write_timeout(Some(ANSWER_TIMEOUT))?;
    Ok(stream)
}

fn ask(stream: &UnixStream, req: Request) -> Result<Info> {
    (&*stream)
        .write_all(format!("{}\n", req.to_line()).as_bytes())
        .context("sending the request")?;
    let lines = wire::read_answer(&mut BufReader::new(stream))
        .map_err(|why| anyhow::anyhow!("{}: {why}", req.to_line()))?;
    Ok(Info::from_lines(lines.iter().map(String::as_str)))
}

/// Who a supervisor says it is: its run's boot disk (canonical; `None` from a run without one, or
/// a build too old to say) and what its VM is doing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub disk: Option<PathBuf>,
    pub parked: bool,
    pub stopping: bool,
    pub disk_full: bool,
    pub suspending: bool,
}

impl Identity {
    fn from_lines<'a>(lines: impl IntoIterator<Item = &'a str> + Clone) -> Self {
        let disk = lines
            .clone()
            .into_iter()
            .find_map(|l| l.strip_prefix("disk "))
            .map(PathBuf::from);
        let info = Info::from_lines(lines);
        Identity {
            disk,
            parked: info.parked,
            stopping: info.stopping,
            disk_full: info.disk_full,
            suspending: info.suspending,
        }
    }
}

/// Ask the supervisor with this pid who it is. An error means nothing answers there: no
/// supervisor, whatever the pid is now.
pub fn identity(pid: u32) -> Result<Identity> {
    let stream = connect(pid)?;
    (&stream)
        .write_all(format!("{}\n", Request::Info.to_line()).as_bytes())
        .context("sending the request")?;
    let lines = wire::read_answer(&mut BufReader::new(&stream))
        .map_err(|why| anyhow::anyhow!("info: {why}"))?;
    Ok(Identity::from_lines(lines.iter().map(String::as_str)))
}

/// The pids whose runtime socket exists in this user's temp dir: every supervisor that might be
/// running. A socket left by a SIGKILLed run is among them, which is why a caller asks each
/// ([`identity`]) before believing it.
pub fn socket_pids() -> Vec<u32> {
    let Ok(dir) = std::fs::read_dir(std::env::temp_dir()) else {
        return Vec::new();
    };
    dir.filter_map(|e| {
        let name = e.ok()?.file_name();
        name.to_str()?
            .strip_prefix("limina-vm-")?
            .strip_suffix(".sock")?
            .parse()
            .ok()
    })
    .collect()
}

/// `limina reset`: ask the supervisor with this pid to power-cycle its VM, and return the fresh
/// worker's pid once it is running.
pub fn request_reset(pid: u32) -> Result<u32> {
    let stream = connect(pid)?;
    stream.set_read_timeout(Some(RESET_TIMEOUT + ANSWER_TIMEOUT))?;
    (&stream)
        .write_all(format!("{}\n", Request::Reset.to_line()).as_bytes())
        .context("sending the request")?;
    let lines = wire::read_answer(&mut BufReader::new(&stream))
        .map_err(|why| anyhow::anyhow!("reset: {why}"))?;
    lines
        .iter()
        .find_map(|l| l.strip_prefix("worker-pid ")?.trim().parse().ok())
        .with_context(|| format!("reset: no worker pid in the answer {lines:?}"))
}

/// Ask the supervisor with this pid one question (`info` or `ssh-port N`).
pub fn request(pid: u32, req: Request) -> Result<Info> {
    ask(&connect(pid)?, req)
}

/// The last minutes' usage samples of the supervisor with this pid, oldest first.
pub fn recent(pid: u32) -> Result<Vec<crate::vmlib::usage::Sample>> {
    recent_on(&connect(pid)?)
}

fn recent_on(stream: &UnixStream) -> Result<Vec<crate::vmlib::usage::Sample>> {
    let mut to = stream;
    to.write_all(format!("{}\n", Request::Recent.to_line()).as_bytes())
        .context("sending the request")?;
    let lines = wire::read_answer(&mut BufReader::new(stream))
        .map_err(|why| anyhow::anyhow!("recent: {why}"))?;
    Ok(lines
        .iter()
        .filter_map(|l| crate::vmlib::usage::Sample::parse(l))
        .collect())
}

/// Follow the supervisor with this pid: `on_change` gets its state now and after every change,
/// until the supervisor exits (`Ok`) or the link fails.
pub fn watch(pid: u32, on_change: impl FnMut(Info)) -> Result<()> {
    watch_stream(connect(pid)?, on_change)
}

fn watch_stream(stream: UnixStream, mut on_change: impl FnMut(Info)) -> Result<()> {
    let mut reader = BufReader::new(&stream);
    (&stream)
        .write_all(b"watch\n")
        .context("sending the watch")?;
    let lines = wire::read_answer(&mut reader).map_err(|why| anyhow::anyhow!("watch: {why}"))?;
    let mut info = Info::from_lines(lines.iter().map(String::as_str));
    on_change(info.clone());
    // Pushes come only on change, which may be never.
    stream.set_read_timeout(None)?;
    // A push repeats every line of the report; only the lines that differ are news.
    for line in reader.lines() {
        let before = info.clone();
        info.apply(&line.context("reading the watch")?);
        if info != before {
            on_change(info.clone());
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// The tests that publish a forward, which is process-global.
    pub(crate) static FORWARD_TESTS: Mutex<()> = Mutex::new(());

    #[test]
    fn a_full_disk_says_which_and_how_much_is_wanted() {
        let own = DiskFull::parse("1024 ").expect("the Mac's own disk has no name");
        assert_eq!(own.say()[0], "The Mac's disk is full");
        assert!(own.say()[1].contains("until 1.0 GB is free"), "{own:?}");
        let other = DiskFull::parse("300 My Disk").expect("a name may have spaces");
        assert_eq!(other.say()[0], "The disk “My Disk” is full");
        assert!(other.say()[1].contains("300 MB"), "{other:?}");
        assert_eq!(DiskFull::parse("much"), None);
    }

    #[test]
    fn the_console_backlog_sent_with_the_answer_reaches_the_client() {
        let (client, server) = UnixStream::pair().unwrap();
        let t = std::thread::spawn(move || {
            let mut asked = [0u8; 8];
            (&server).read_exact(&mut asked).unwrap();
            assert_eq!(&asked, b"console\n");
            // The answer and the backlog in one write, as a busy supervisor's may arrive.
            (&server).write_all(b"ok\nCardea UEFI firmware\n").unwrap();
            server
        });
        let mut line = console_on(client).unwrap();
        let _server = t.join().unwrap();
        let mut got = [0u8; 21];
        line.read_exact(&mut got).unwrap();
        assert_eq!(&got, b"Cardea UEFI firmware\n");
    }

    #[test]
    fn requests_round_trip() {
        for r in [
            Request::Info,
            Request::Watch,
            Request::SshPort(2300),
            Request::Reset,
            Request::Picture,
            Request::Show,
            Request::Recent,
        ] {
            assert_eq!(Request::parse(&r.to_line()), Ok(r));
        }
    }

    /// A run shorter than a line of its history, or a longer one's end, is written as it exits.
    #[test]
    fn the_end_of_a_run_reaches_its_history() {
        let _serial = FORWARD_TESTS.lock().unwrap_or_else(|p| p.into_inner());
        let path = std::env::temp_dir().join(format!("limina-run-end-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        keep_history(path.clone());
        if let Some(h) = lock(&HISTORY).as_mut() {
            h.note(
                Some((Usage::default(), Duration::from_secs(2))),
                1_800_000_000,
            );
        }
        cleanup();
        assert_eq!(crate::vmlib::usage::load(&path).len(), 1);
        let _ = std::fs::remove_file(&path);
    }

    /// Five minutes of readings go over the socket whole.
    #[test]
    fn the_recent_readings_reach_the_page() {
        let usage = Usage {
            held_mib: 4096,
            in_use_mib: None,
            cpu_permille: 125,
        };
        let sent: Vec<_> = {
            let mut recent = lock(&RECENT);
            for i in 1..=150 {
                recent.note(Some((usage, Duration::from_secs(2))), 1_800_000_000 + 2 * i);
            }
            recent.samples().copied().collect()
        };
        assert_eq!(sent.len(), 150);
        let (client, server) = UnixStream::pair().unwrap();
        std::thread::spawn(move || serve_client(server));
        assert_eq!(recent_on(&client).unwrap(), sent);
    }

    #[test]
    fn an_endless_request_line_ends_the_connection() {
        let long = "x".repeat(MAX_LINE as usize + 10);
        let input = format!("info\r\nwatch\n{long}\ninfo\n");
        let got: Vec<_> = capped_lines(input.as_bytes()).collect();
        assert_eq!(got[0].as_deref().ok(), Some("info"));
        assert_eq!(got[1].as_deref().ok(), Some("watch"));
        assert!(got[2].is_err(), "the oversized line is refused");
        let ok = format!("{}\n", "y".repeat(MAX_LINE as usize - 1));
        assert_eq!(capped_lines(ok.as_bytes()).count(), 1);
    }

    #[test]
    fn malformed_requests_say_what_is_wrong() {
        assert!(Request::parse("").is_err());
        assert!(Request::parse("ssh-port").is_err());
        assert!(Request::parse("ssh-port 70000").is_err());
        assert!(Request::parse("ssh-port 2300 2301").is_err());
        assert!(Request::parse("info please").is_err());
        assert!(Request::parse("reboot").is_err());
        assert!(Request::parse("reset now").is_err());
    }

    /// `reset` is refused while the lever is off, with the way to turn it on, and only `reset`
    /// is; with the lever on it gets as far as asking for a worker, which a unit test has none
    /// of. The lever is read per request, so a toggle applies to the next line.
    #[test]
    fn reset_follows_the_lifecycle_lever_and_nothing_else_does() {
        let _levers = lock(&crate::debug_ctl::ACCESS_LEVER_TESTS);
        let _forward = lock(&FORWARD_TESTS);
        let dir = std::env::temp_dir().join(format!("limina-rt-reset-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("r.sock");
        set_forward(None);
        serve_at(&path).unwrap();
        let stream = connect_at(&path).unwrap();
        let mut reader = BufReader::new(&stream);
        let mut say = |line: &str| {
            (&stream).write_all(format!("{line}\n").as_bytes()).unwrap();
            wire::read_answer(&mut reader)
        };
        let lever = |on| {
            crate::debug_ctl::handle(&limina_debug::wire::Request::Lever {
                name: "lifecycle-control".into(),
                on,
            })
            .unwrap()
        };

        let refused = say("reset").unwrap_err();
        assert_eq!(refused, reset_refusal());
        assert!(
            refused.contains("LIMINA_LIFECYCLE_CONTROL=1")
                && refused.contains("limina debug <vm> lever lifecycle-control on"),
            "{refused}"
        );
        assert!(say("info").is_ok(), "info is not gated");
        lever(true);
        let past_the_gate = say("reset").unwrap_err();
        assert!(past_the_gate.contains("no worker"), "{past_the_gate}");
        lever(false);
        assert_eq!(say("reset"), Err(reset_refusal()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn info_survives_the_wire_and_ignores_what_it_does_not_know() {
        for info in [
            Info {
                ssh_port: Some(2223),
                parked: false,
                stopping: true,
                disk_full: false,
                suspending: true,
                windowed: false,
                address: GuestAddress::At(Ipv4Addr::new(192, 168, 13, 77)),
                usage: None,
            },
            Info {
                ssh_port: None,
                parked: true,
                stopping: false,
                disk_full: false,
                suspending: true,
                windowed: true,
                address: GuestAddress::None,
                usage: None,
            },
            Info {
                ssh_port: None,
                parked: false,
                stopping: false,
                disk_full: false,
                suspending: true,
                windowed: false,
                address: GuestAddress::Failed(
                    "vmnet_start_interface failed with VMNET_NOT_AUTHORIZED (1010)".into(),
                ),
                usage: None,
            },
        ] {
            let lines = info.to_lines();
            assert_eq!(Info::from_lines(lines.iter().map(String::as_str)), info);
        }
        let id = Identity::from_lines(["ssh-port none", "parked yes", "disk /v/a b.raw"]);
        assert_eq!(id.disk, Some(PathBuf::from("/v/a b.raw")));
        assert!(id.parked);
        assert_eq!(Identity::from_lines(["parked no"]).disk, None);
        let newer = ["vcpus 4", "ssh-port 2400"];
        assert_eq!(Info::from_lines(newer).ssh_port, Some(2400));
        assert_eq!(
            Info::from_lines(newer).usage,
            None,
            "no usage lines, no usage"
        );
    }

    #[test]
    fn usage_survives_the_wire() {
        for usage in [
            Usage {
                held_mib: 5222,
                in_use_mib: Some(3400),
                cpu_permille: 70,
            },
            Usage {
                held_mib: 812,
                in_use_mib: None,
                cpu_permille: 0,
            },
        ] {
            let info = Info {
                usage: Some(usage),
                ..Info::default()
            };
            let lines = info.to_lines();
            assert_eq!(Info::from_lines(lines.iter().map(String::as_str)), info);
        }
    }

    /// A watcher folds each push into the report it already holds, so a VM that parks must
    /// lose its usage there too, not keep the last figures the worker gave.
    #[test]
    fn a_watcher_forgets_usage_when_the_worker_goes() {
        let running = Info {
            usage: Some(Usage {
                held_mib: 5222,
                in_use_mib: Some(3400),
                cpu_permille: 70,
            }),
            ..Info::default()
        };
        let parked = Info {
            parked: true,
            ..Info::default()
        };
        let mut held = Info::from_lines(running.to_lines().iter().map(String::as_str));
        for line in parked.to_lines() {
            held.apply(&line);
        }
        assert_eq!(held, parked);
    }

    /// A guest that ignores the request to stop can sit at the same usage throughout.
    #[test]
    fn a_stop_is_news_with_the_usage_unchanged() {
        let running = Info {
            usage: Some(Usage {
                held_mib: 812,
                in_use_mib: None,
                cpu_permille: 0,
            }),
            ..Info::default()
        };
        let stopping = Info {
            stopping: true,
            ..running.clone()
        };
        let mut told = None;
        assert!(is_news(&mut told, running.clone()));
        assert!(!is_news(&mut told, running));
        assert!(is_news(&mut told, stopping.clone()));
        assert!(!is_news(&mut told, stopping));
    }

    #[test]
    fn cpu_is_a_share_of_the_whole_mac() {
        let s = Duration::from_secs;
        assert_eq!(cpu_permille(s(2), s(2), 10), 100, "one core of ten");
        assert_eq!(cpu_permille(s(20), s(2), 10), 1000, "every core");
        assert_eq!(cpu_permille(s(0), s(2), 10), 0);
        assert_eq!(
            cpu_permille(s(1), Duration::ZERO, 10),
            0,
            "no time, no reading"
        );
    }

    #[test]
    fn moving_ssh_without_a_network_is_refused() {
        let _serial = lock(&FORWARD_TESTS);
        set_forward(None);
        let err = handle(Request::SshPort(2300)).unwrap_err();
        assert!(err.contains("no NAT network"), "{err}");
    }

    /// `input …` is refused while the lever is off, and only `input …`; the lever is read per
    /// request, so a toggle applies to the next line on the same connection.
    #[test]
    fn input_requests_follow_the_lever_and_nothing_else_does() {
        let _levers = lock(&crate::debug_ctl::ACCESS_LEVER_TESTS);
        let _forward = lock(&FORWARD_TESTS);
        let dir = std::env::temp_dir().join(format!("limina-rt-gate-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("g.sock");
        set_forward(None);
        serve_at(&path).unwrap();
        let stream = connect_at(&path).unwrap();
        let mut reader = BufReader::new(&stream);
        let mut say = |line: &str| {
            (&stream).write_all(format!("{line}\n").as_bytes()).unwrap();
            wire::read_answer(&mut reader)
        };
        let lever = |on| {
            crate::debug_ctl::handle(&limina_debug::wire::Request::Lever {
                name: "input-inject".into(),
                on,
            })
            .unwrap()
        };

        assert_eq!(say("input info"), Err(crate::inject::refusal()));
        assert_eq!(say("input"), Err(crate::inject::refusal()));
        assert!(say("info").is_ok(), "info is not gated");
        lever(true);
        let report = say("input info").expect("allowed once the lever is on");
        assert!(
            report.iter().any(|l| l.starts_with("abs-max ")),
            "{report:?}"
        );
        lever(false);
        assert_eq!(say("input info"), Err(crate::inject::refusal()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_watcher_hears_the_current_state_and_every_change() {
        let _serial = lock(&FORWARD_TESTS);
        let dir = std::env::temp_dir().join(format!("limina-rt-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("w.sock");
        set_forward(None);
        serve_at(&path).unwrap();

        // A plain question first, on its own connection.
        let info = ask(&connect_at(&path).unwrap(), Request::Info).unwrap();
        assert_eq!(info.ssh_port, None);

        let (tx, rx) = std::sync::mpsc::channel();
        let stream = connect_at(&path).unwrap();
        std::thread::spawn(move || {
            let _ = watch_stream(stream, |i| {
                let _ = tx.send(i);
            });
        });
        let wait = |want: Option<u16>| {
            let got = rx.recv_timeout(Duration::from_secs(5)).expect("a report");
            assert_eq!(got.ssh_port, want);
        };
        wait(None);

        // The forward coming up is a change: one with no worker behind it is enough, since
        // publishing it asks the worker nothing.
        let forward = crate::forward::SshForward::for_tests(2299);
        set_forward(Some(forward));
        wait(Some(2299));

        set_forward(None);
        wait(None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
