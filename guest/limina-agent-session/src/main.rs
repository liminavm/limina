// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! limina-agent-session — the per-session guest helper: the guest side of the M5
//! clipboard bridge.
//!
//! Why a separate binary from `limina-agent`: the clipboard is session state — it lives
//! in the user's compositor, which the root limina-agent cannot reach. So this runs as
//! a systemd *user* unit inside the graphical session and holds its own vsock
//! connection to the host control plane (no root needed), advertising the `clipboard`
//! capability.
//!
//! It is the *second* clipboard transport, not the only one: stock `spice-vdagent` is
//! preferred wherever it works, and this helper covers the sessions it cannot serve.
//! The two are arbitrated at capability negotiation — see [`vdagent`] and the
//! `yield_phase`/`claim_phase` pair below — never downstream, because two selection
//! owners in one session fight through mutter's X11↔Wayland bridging.
//!
//! Two backends, probed in tier order (see [`wayland_clip`]):
//! - **ext-data-control-v1** Wayland client — focusless selection management with no
//!   side effects, on compositors that ship the protocol (KDE, wlroots; GNOME
//!   upstream declines it, mutter#524).
//! - **Opt-in fallback** (`LIMINA_CLIPBOARD_RD=1`): mutter's private RemoteDesktop
//!   D-Bus API on the session bus (the clipboard spike,
//!   `spikes/clipboard-remotedesktop/`, proved a background session-bus client can
//!   drive it — and that nothing else on stock mutter 49.5 can). Cosmetic cost: GNOME
//!   shows the screen-share indicator while the RemoteDesktop session exists, which is
//!   why it is off by default.
//!
//! A third tier used to sit between them — the `clipboard@limina` gnome-shell extension,
//! which scripted Meta.Selection inside the compositor — and it was GNOME's only *quiet*
//! backend, since mutter declines ext-data-control. It was deleted with #37 step 4: on
//! GNOME, `spice-vdagent` is the clipboard now, and this helper yields to it. The
//! consequence is deliberate and worth knowing: on a GNOME session where vdagent is dead
//! and `LIMINA_CLIPBOARD_RD` is unset, there is no clipboard until vdagent returns — at
//! which point [`vdagent`] hands it straight back.
//!
//! Bridge shape (see `crates/limina/src/clipboard.rs` for the host side and the protocol
//! rules — symmetric eager-pull, newest serial wins):
//! - guest copy → mutter emits SelectionOwnerChanged (not session-is-owner — that's our
//!   own echo, the loop-prevention rule) → CLIP_OFFER to the host; its CLIP_REQUEST is
//!   answered by SelectionRead → CLIP_DATA.
//! - host copy → CLIP_OFFER from the host → CLIP_REQUEST → CLIP_DATA → cache the text +
//!   SetSelection; guest apps pasting trigger SelectionTransfer → SelectionWrite(fd) from
//!   the cache → SelectionWriteDone.
//!
//! Spike-earned details encoded here: the RemoteDesktop session must stay resident to
//! service transfers; the transfer fds arrive O_NONBLOCK; EnableClipboard immediately
//! replays the current owner (skip it if it's us).

use std::collections::HashMap;
use std::fs::File;
use std::io::{ErrorKind, Read, Write};
use std::os::fd::FromRawFd;
use std::pin::Pin;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use zbus::export::futures_core::Stream;

use limina_proto::{
    CHANNEL_CLIPBOARD, CHANNEL_CONTROL, CONTROL_PORT, ClipData, ClipOffer, ClipRequest, Heartbeat,
    Hello, IdleInhibit, Message, read_message, write_message,
};

mod idle_inhibit;
mod idle_notify;
mod layout_gate;
mod sound_delay;
mod vdagent;
mod wayland_clip;
mod wayland_outputs;
use wayland_clip::WaylandClip;

const TEXT_MIME: &str = "text/plain;charset=utf-8";
const OFFER_MIMES: [&str; 2] = [TEXT_MIME, "text/plain"];
/// Idle heartbeat cadence on the vsock channel.
const HEARTBEAT_EVERY: Duration = Duration::from_secs(1);
/// Backoff between vsock reconnect attempts.
const RECONNECT_EVERY: Duration = Duration::from_secs(2);
/// A channel the host closes sooner than this was refused, not served: reconnecting at
/// once would only be refused again, as fast as the two sides can loop.
const REFUSED_WITHIN: Duration = Duration::from_secs(5);

/// How long to wait before reconnecting, given how long the last channel lived.
fn reconnect_delay(lived: Duration) -> Duration {
    if lived < REFUSED_WITHIN {
        RECONNECT_EVERY
    } else {
        Duration::ZERO
    }
}
/// Quiet-tier probe attempts before the RemoteDesktop fallback is taken (× RECONNECT_EVERY
/// ≈ 20 s). A session that is merely still coming up grows its ext-data-control backend
/// well inside this, so the loud tier is a last resort rather than a race winner. Only
/// meaningful when the fallback is enabled at all ([`rd_enabled`]).
const RD_GRACE_ATTEMPTS: u32 = 10;
/// Once the quiet-tier probes have failed this many times (~1 min) with no fallback to
/// take, slow the retry cadence and stop logging every attempt — a session that never
/// grows a backend (GNOME with RD opted out, say) must not spam the journal every 2 s
/// forever.
const QUIET_RETRY_AFTER: u32 = 30;
/// Retry cadence after [`QUIET_RETRY_AFTER`] unanswered probes.
const QUIET_RETRY_EVERY: Duration = Duration::from_secs(10);
/// Cadence of the [`vdagent`] arbitration probe, in both phases.
const VDAGENT_PROBE_EVERY: Duration = Duration::from_secs(1);
/// How long we wait at startup for a stock `spice-vdagent` to show up before claiming
/// the clipboard ourselves. Both are user units racing at `graphical-session.target`,
/// and claim-then-yield would put two selection owners in one session — so we yield
/// first and only claim once the window closes. The cost is a few clipboard-less
/// seconds at login on sessions that have no vdagent (GNOME pays nothing: its vdagent
/// is up well inside the window).
const VDAGENT_SETTLE_ROUNDS: u32 = 10;
/// Consecutive absent probes before we take the clipboard over from a vdagent that WAS
/// serving. A vdagent restart (or a session switch) must not hand the selection back
/// and forth; ~5 s of continuous absence means it is really gone.
const VDAGENT_GONE_ROUNDS: u32 = 5;

/// The RemoteDesktop fallback is OPT-IN (`LIMINA_CLIPBOARD_RD=1`): a resident
/// RemoteDesktop session lights GNOME's screen-share indicator for the whole session,
/// which is too loud a cost to pay by default. On GNOME the clipboard now rides
/// `spice-vdagent` (see [`vdagent`]), so this rung is for the odd session where neither
/// vdagent nor ext-data-control is available and the user would rather have a clipboard
/// than a quiet indicator — and for the L1 mock-mutter tests, whose init opts in.
fn rd_enabled() -> bool {
    std::env::var("LIMINA_CLIPBOARD_RD").is_ok_and(|v| v == "1")
}

/// Everything the main loop reacts to, funneled into one mpsc queue.
enum Event {
    /// A frame from the host control plane.
    Host(Message),
    /// The vsock channel died (reconnect).
    HostGone,
    /// The compositor selection changed owner.
    OwnerChanged { has_text: bool, is_owner: bool },
    /// A guest app wants our selection content (serial namespace is the backend's:
    /// mutter's on the D-Bus path, our own on the Wayland path).
    Transfer { serial: u32 },
    /// The session (compositor / D-Bus) is gone: exit, systemd restarts us.
    SessionGone,
    /// The compositor's monitor arrangement changed (or was seen for the first time).
    Layout(limina_proto::DisplayLayout),
}

fn main() {
    if let Some(code) = handle_cli(std::env::args().skip(1)) {
        std::process::exit(code);
    }

    let port = std::env::var("LIMINA_AGENT_PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(CONTROL_PORT);
    eprintln!("limina-agent-session {}: starting", version());

    // Arbitration with the stock SPICE agent (see [`vdagent`]): where spice-vdagent
    // serves this user, it owns the clipboard and we announce no `clipboard`
    // capability, so the host simply never routes clipboard traffic our way. The two
    // phases alternate for the life of the session — a vdagent that dies hands us the
    // clipboard, and one that comes back takes it away again.
    // One watcher for the process, started before the clipboard question is settled and
    // outliving the alternation: the arrangement is needed whichever phase we are in, and a
    // guest running spice-vdagent never leaves the yield phase at all.
    let (layout_tx, layout_rx) = mpsc::channel();
    spawn_output_watcher(layout_tx);
    sound_delay::spawn();
    // One gate for the process, like the watcher: the layout learned in one phase must
    // still be there for the other phase's (re)connects, and the active-session
    // arbitration (see [`layout_gate`]) has to survive the alternation too.
    let mut gate = layout_gate::LayoutGate::new();
    // The session's idle inhibitors, for the host's keep-the-display-awake policy. Process-wide
    // for the same reason as the watcher above, and read once before the first HELLO so the
    // capability it announces is already right.
    let inhibitors = idle_inhibit::Inhibitors::watch();
    loop {
        yield_phase(port, &layout_rx, &mut gate, &inhibitors);
        claim_phase(port, &layout_rx, &mut gate, &inhibitors);
    }
}

/// Stay out of the way while a `spice-vdagent` serves this user. Returns once none has
/// been seen for long enough to claim: immediately at startup if the settle window
/// closes with no vdagent, or after [`VDAGENT_GONE_ROUNDS`] once one has been serving.
///
/// We stay *connected* throughout (heartbeats, no `clipboard` capability) so the host
/// still sees a live session helper — only the clipboard is withheld.
fn yield_phase(
    port: u32,
    layouts: &mpsc::Receiver<limina_proto::DisplayLayout>,
    gate: &mut layout_gate::LayoutGate,
    inhibitors: &idle_inhibit::Inhibitors,
) {
    // No agent installed, no reason to wait for one: claim straight away.
    if !vdagent::installed() {
        return;
    }
    let mut host: Option<File> = None;
    let mut idle = IdleChannel::new();
    let mut seq: u64 = 0;
    let mut absent: u32 = 0;
    let mut ever_seen = false;
    let mut logged = false;
    // Before any vdagent has been seen this phase, the bar is the (longer) startup
    // settle window; after one has served, a shorter continuous absence suffices.
    loop {
        if vdagent::serving() {
            if !ever_seen {
                eprintln!(
                    "limina-agent-session: spice-vdagent is serving this session; \
                     yielding the clipboard to it"
                );
            }
            ever_seen = true;
            absent = 0;
        } else {
            absent += 1;
            let bar = if ever_seen {
                VDAGENT_GONE_ROUNDS
            } else {
                VDAGENT_SETTLE_ROUNDS
            };
            if absent >= bar {
                if ever_seen {
                    eprintln!(
                        "limina-agent-session: spice-vdagent gone for {absent} probes; \
                         claiming the clipboard"
                    );
                }
                return;
            }
        }

        // The arrangement is reported in this phase too. It has nothing to do with the
        // clipboard, and a guest running spice-vdagent stays here for the whole session — so
        // gating it on winning the clipboard would mean never reporting at all on exactly the
        // guests that have an agent installed. Whether it goes out NOW is the gate's call
        // (only the active seat session writes); a send lost to a dead channel is fine — the
        // reconnect below re-seeds from the gate.
        let active = layout_gate::seat_active();
        if let Some(layout) = gate.poll_seat(layouts.try_iter())
            && let Some(mut h) = host.take()
            && write_message(&mut h, CHANNEL_CONTROL, &Message::DisplayLayout(layout)).is_ok()
        {
            host = Some(h);
        }
        // A channel whose HELLO no longer says whether we report idle inhibitors is reopened
        // with one that does.
        if host.is_some() && idle.stale(inhibitors) {
            host = None;
        }
        // Keep the control channel alive without the clipboard capability. A fresh channel
        // is seeded with the arrangement (if we may write it): the host's copy died with
        // the old one and the compositor will not repeat itself.
        if host.is_none() {
            host = vsock_connect(port).and_then(|mut s| {
                let hello = hello_msg(&idle.caps(inhibitors, &[]));
                open_channel(&mut s, &hello, gate.for_new_channel(active)).ok()?;
                if !logged {
                    eprintln!("limina-agent-session: connected to host (clipboard withheld)");
                    logged = true;
                }
                Some(s)
            });
        }
        if let Some(stream) = host.as_mut() {
            seq += 1;
            let beat = Message::Heartbeat(Heartbeat { seq });
            let report = idle.due(inhibitors, active);
            if write_message(stream, CHANNEL_CONTROL, &beat).is_err()
                || report.is_some_and(|m| write_message(stream, CHANNEL_CONTROL, &m).is_err())
            {
                host = None;
                logged = false;
            }
        }
        std::thread::sleep(VDAGENT_PROBE_EVERY);
    }
}

/// One host channel's share of the idle-inhibit relay ([`idle_inhibit`]): whether its HELLO
/// announced the capability, and what it has been told since.
struct IdleChannel {
    announced: bool,
    reporter: idle_inhibit::Reporter,
}

impl IdleChannel {
    fn new() -> Self {
        IdleChannel {
            announced: false,
            reporter: idle_inhibit::Reporter::new(),
        }
    }

    /// The capabilities for a new channel's HELLO: `base`, plus `idleinhibit` when the session's
    /// inhibitors can be read. Starts this channel's reporting afresh.
    fn caps<'a>(
        &mut self,
        inhibitors: &idle_inhibit::Inhibitors,
        base: &[&'a str],
    ) -> Vec<&'a str> {
        self.announced = inhibitors.current().is_some();
        self.reporter = idle_inhibit::Reporter::new();
        let mut caps = base.to_vec();
        if self.announced {
            caps.push("idleinhibit");
        }
        caps
    }

    /// Whether the channel's HELLO is out of date: the inhibitors became readable, or stopped
    /// being, since it went out. The capability can only change by reconnecting.
    fn stale(&self, inhibitors: &idle_inhibit::Inhibitors) -> bool {
        self.announced != inhibitors.current().is_some()
    }

    /// The report to send on this channel now, if any.
    fn due(&mut self, inhibitors: &idle_inhibit::Inhibitors, seat_active: bool) -> Option<Message> {
        if !self.announced {
            return None;
        }
        let now = idle_inhibit::effective(inhibitors.current(), seat_active);
        self.reporter.due(now).map(|inhibited| {
            eprintln!(
                "limina-agent-session: telling the host idle is {}",
                if inhibited {
                    "inhibited"
                } else {
                    "not inhibited"
                }
            );
            Message::IdleInhibit(IdleInhibit { inhibited })
        })
    }
}

/// The HELLO we introduce ourselves with. `caps` is the arbitration seam: empty while a
/// vdagent serves, `["clipboard"]` when we carry it.
fn hello_msg(caps: &[&str]) -> Message {
    let pagesize = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as u64;
    Message::Hello(Hello {
        agent: format!("limina-agent-session/{}", version()),
        caps: caps.iter().map(|c| c.to_string()).collect(),
        pagesize,
    })
}

/// Introduce ourselves on a fresh channel. HELLO goes first — the host drops a peer whose
/// first message is anything else, and a dropped channel is reconnected at once, so a seed
/// written ahead of the HELLO is not a lost report but a connect storm (it once exhausted the
/// worker's descriptors in 150 s). The arrangement seed follows when the gate lets it out.
fn open_channel(
    stream: &mut impl std::io::Write,
    hello: &Message,
    seed: Option<limina_proto::DisplayLayout>,
) -> std::io::Result<()> {
    write_message(stream, CHANNEL_CONTROL, hello)?;
    if let Some(layout) = seed {
        write_message(stream, CHANNEL_CONTROL, &Message::DisplayLayout(layout))?;
    }
    Ok(())
}

/// Carry the clipboard: acquire a backend, announce the capability, run the bridge.
/// Returns if a `spice-vdagent` appears — dropping the bridge releases both the backend
/// and the vsock channel, so the host sees the capability withdrawn by reconnection.
fn claim_phase(
    port: u32,
    layouts: &mpsc::Receiver<limina_proto::DisplayLayout>,
    gate: &mut layout_gate::LayoutGate,
    inhibitors: &idle_inhibit::Inhibitors,
) {
    // Pick a clipboard backend (retry: the compositor may still be coming up when the
    // user unit starts). Tier order: ext-data-control → mutter's RemoteDesktop D-Bus API
    // (OPT-IN only, see [`rd_enabled`]). A failure falls through to the next probe —
    // environments with no Wayland display at all (the L1 mock guest) must still reach
    // the fallback, and in a real session that's still coming up both probes fail and we
    // retry the set. The loud tier waits out [`RD_GRACE_ATTEMPTS`] so a session that is
    // merely slow lands on the quiet one; with the fallback disabled (the production
    // default) the quiet tier is simply retried, at a slowed cadence after ~1 min. If the
    // session dies later we exit and systemd restarts us into the (new) graphical session.
    let (tx, rx) = mpsc::channel::<Event>();
    let mut attempts: u32 = 0;
    let clip = loop {
        attempts += 1;
        // A vdagent that turns up while we are still hunting for a backend takes the
        // clipboard back before we ever grab a selection.
        if vdagent::serving() {
            return;
        }
        let wl_err = match WaylandClip::connect(tx.clone()) {
            Ok(w) => {
                eprintln!("limina-agent-session: ext-data-control backend up (enhanced tier)");
                break Clip::Wayland(w);
            }
            Err(e) => e,
        };
        if rd_enabled() && attempts > RD_GRACE_ATTEMPTS {
            match ClipSession::connect() {
                Ok(c) => {
                    eprintln!("limina-agent-session: RemoteDesktop backend up (wayland: {wl_err})");
                    c.spawn_signal_threads(tx.clone());
                    break Clip::RemoteDesktop(c);
                }
                Err(e) => {
                    eprintln!(
                        "limina-agent-session: no backend yet (wayland: {wl_err}; remotedesktop: {e}); retrying"
                    );
                }
            }
        } else if attempts <= QUIET_RETRY_AFTER {
            let rd_note = if rd_enabled() {
                "parking the RemoteDesktop fallback"
            } else {
                "RemoteDesktop fallback disabled (LIMINA_CLIPBOARD_RD unset)"
            };
            eprintln!(
                "limina-agent-session: waiting for a quiet backend; {rd_note} (wayland: {wl_err})"
            );
            if attempts == QUIET_RETRY_AFTER {
                eprintln!(
                    "limina-agent-session: still no backend after {QUIET_RETRY_AFTER} probes; retrying every {QUIET_RETRY_EVERY:?} (further attempts unlogged)"
                );
            }
        }
        std::thread::sleep(if attempts >= QUIET_RETRY_AFTER {
            QUIET_RETRY_EVERY
        } else {
            RECONNECT_EVERY
        });
    };

    let mut bridge = Bridge {
        clip,
        host: None,
        seq: 0,
        guest_serial: 0,
        host_serial: 0,
        cached_host_text: None,
        logged_waiting: false,
        connected_at: None,
        retry_after: None,
        idle: IdleChannel::new(),
    };

    loop {
        if bridge.idle.stale(inhibitors)
            && let Some(stale) = bridge.host.take()
        {
            close_channel(stale);
            bridge.connected_at = None;
        }
        if bridge.host.is_none() {
            bridge.try_connect(port, &tx, gate, inhibitors);
        }
        if let Some(report) = bridge.idle.due(inhibitors, layout_gate::seat_active()) {
            bridge.send(CHANNEL_CONTROL, &report);
        }
        if let Some(layout) = gate.poll_seat(layouts.try_iter()) {
            bridge.handle(Event::Layout(layout));
        }
        match rx.recv_timeout(HEARTBEAT_EVERY) {
            Ok(ev) => bridge.handle(ev),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                // A vdagent appearing mid-session (its daemon came back, XWayland
                // started) takes the clipboard back: hand it over rather than fight
                // for the selection. Dropping `bridge` closes the channel, so the
                // capability is withdrawn the only way the protocol allows — by
                // reconnecting without it.
                if vdagent::serving() {
                    eprintln!(
                        "limina-agent-session: spice-vdagent appeared; handing the clipboard back"
                    );
                    return;
                }
                bridge.heartbeat();
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                // All signal threads died — the D-Bus session is gone. Let systemd
                // restart us into a live session.
                eprintln!("limina-agent-session: D-Bus session lost; exiting");
                std::process::exit(0);
            }
        }
    }
}

fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

const USAGE: &str = "\
Usage: limina-agent-session [--version|--help]

The per-session guest clipboard helper. Takes no arguments — it is run by the
limina-agent-session.service user unit and configured through the environment:

  LIMINA_AGENT_PORT   host vsock control port (default: the well-known port)
  LIMINA_CLIPBOARD_RD =1 opts into the RemoteDesktop fallback tier (screen-share
                      indicator); unset keeps the quiet tiers only
  LIMINA_CLIPBOARD_IGNORE_VDAGENT
                      =1 claims the clipboard even where a stock spice-vdagent is
                      serving this session (default: yield to it)
";

/// Handle `--version`/`--help`; reject anything else. `Some(code)` means exit now.
///
/// Same contract as `limina-agent`'s: an unrecognized argument EXITS rather than
/// falling through into the daemon, so a deploy-audit probe can never accidentally
/// start a second helper (see that binary's `handle_cli` for the incident).
fn handle_cli<I: Iterator<Item = String>>(args: I) -> Option<i32> {
    let args: Vec<String> = args.collect();
    match args
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        [] => None,
        ["--version"] | ["-V"] => {
            println!("limina-agent-session {}", version());
            Some(0)
        }
        ["--help"] | ["-h"] => {
            print!("{USAGE}");
            Some(0)
        }
        other => {
            eprintln!(
                "limina-agent-session: unrecognized arguments: {}",
                other.join(" ")
            );
            eprint!("{USAGE}");
            Some(2)
        }
    }
}

/// The clipboard backend behind the bridge: same [`Event`] vocabulary each way.
enum Clip {
    /// ext-data-control-v1, on compositors that ship the protocol.
    Wayland(WaylandClip),
    /// Last resort: mutter's RemoteDesktop D-Bus API (screen-share indicator).
    RemoteDesktop(ClipSession),
}

impl Clip {
    fn selection_read(&self, mime: &str) -> Result<Vec<u8>, String> {
        match self {
            Clip::Wayland(w) => w.selection_read(mime),
            Clip::RemoteDesktop(c) => c.selection_read(mime).map_err(|e| e.to_string()),
        }
    }

    /// Own the guest selection with the host's content. Both backends announce the
    /// formats now and serve the bytes later, per transfer, so the cached `data` the
    /// caller holds is not needed here.
    fn set_selection(&self) -> Result<(), String> {
        match self {
            Clip::Wayland(w) => w.set_selection(),
            Clip::RemoteDesktop(c) => c.set_selection().map_err(|e| e.to_string()),
        }
    }

    fn selection_write(&self, serial: u32, data: &[u8]) -> Result<(), String> {
        match self {
            Clip::Wayland(w) => w.selection_write(serial, data),
            Clip::RemoteDesktop(c) => c.selection_write(serial, data).map_err(|e| e.to_string()),
        }
    }

    /// Transfer postlude: only the RemoteDesktop path has an explicit done call (on the
    /// Wayland path closing the fd IS the completion).
    fn selection_write_done(&self, serial: u32, success: bool) -> Result<(), String> {
        match self {
            Clip::Wayland(_) => Ok(()),
            Clip::RemoteDesktop(c) => c
                .selection_write_done(serial, success)
                .map_err(|e| e.to_string()),
        }
    }
}

/// Watch `wl_output` and report the arrangement whenever it settles.
///
/// Failing to connect is not an error worth retrying loudly: a session without a Wayland
/// display (or a compositor whose `wl_output` predates connector names) simply produces no
/// layout, and the host stays on its own assumption — the documented degraded floor.
fn spawn_output_watcher(tx: mpsc::Sender<limina_proto::DisplayLayout>) {
    std::thread::spawn(move || {
        let Ok(conn) = wayland_client::Connection::connect_to_env() else {
            eprintln!("limina-agent-session: no Wayland display; not reporting the arrangement");
            return;
        };
        let Ok((globals, mut queue)) =
            wayland_client::globals::registry_queue_init::<wayland_outputs::Outputs>(&conn)
        else {
            eprintln!("limina-agent-session: could not read the Wayland registry");
            return;
        };
        let mut outputs = wayland_outputs::Outputs::new();
        // Bind the outputs that ALREADY exist. `registry_queue_init` swallows the initial
        // global burst into the returned list, so the registry Dispatch below only ever sees
        // later arrivals — relying on it alone found no monitors at all on a session that was
        // already running, which is every session we attach to.
        outputs.bind_existing(&globals, &queue.handle());
        let mut sent: Option<limina_proto::DisplayLayout> = None;
        loop {
            if queue.blocking_dispatch(&mut outputs).is_err() {
                return; // the compositor went away; the session is ending
            }
            if !outputs.take_dirty() {
                continue;
            }
            // Only on a real change: `done` also fires for things the host does not care about
            // (a refresh-rate switch, a mode list), and re-sending an identical arrangement
            // would make the host re-plan its pointer mapping for nothing.
            let Some(layout) = outputs.layout() else {
                continue;
            };
            if sent.as_ref() == Some(&layout) {
                continue;
            }
            eprintln!(
                "limina-agent-session: reporting arrangement {:?}",
                layout
                    .monitors
                    .iter()
                    .map(|m| (m.connector.as_str(), m.x))
                    .collect::<Vec<_>>()
            );
            sent = Some(layout.clone());
            if tx.send(layout).is_err() {
                return;
            }
        }
    });
}

/// The bridge state machine (single-threaded: everything arrives as an [`Event`]).
struct Bridge {
    clip: Clip,
    /// Write half of the live vsock channel.
    host: Option<File>,
    /// Heartbeat sequence.
    seq: u64,
    /// Serial of OUR newest offer to the host (guest→host direction).
    guest_serial: u64,
    /// Newest host offer serial we've requested (host→guest direction).
    host_serial: u64,
    /// Host clipboard content we own the guest selection with, served on transfers.
    cached_host_text: Option<Vec<u8>>,
    logged_waiting: bool,
    /// When the live channel was opened, to tell a refused channel from a served one.
    connected_at: Option<Instant>,
    /// No reconnect attempt before this.
    retry_after: Option<Instant>,
    /// This channel's share of the idle-inhibit relay.
    idle: IdleChannel,
}

impl Drop for Bridge {
    /// Leaving the claim phase hands the clipboard back by reconnecting without the capability,
    /// which only works if this channel really ends (see [`close_channel`]).
    fn drop(&mut self) {
        if let Some(host) = self.host.take() {
            close_channel(host);
        }
    }
}

impl Bridge {
    /// One vsock connect + HELLO attempt; spawns the reader thread on success.
    fn try_connect(
        &mut self,
        port: u32,
        tx: &mpsc::Sender<Event>,
        gate: &layout_gate::LayoutGate,
        inhibitors: &idle_inhibit::Inhibitors,
    ) {
        if self.retry_after.is_some_and(|t| Instant::now() < t) {
            return;
        }
        let Some(mut stream) = vsock_connect(port) else {
            if !self.logged_waiting {
                eprintln!("limina-agent-session: host not reachable yet; retrying quietly");
                self.logged_waiting = true;
            }
            std::thread::sleep(RECONNECT_EVERY);
            return;
        };
        // We only ever reach here in the claim phase, so the capability is announced.
        let hello = hello_msg(&self.idle.caps(inhibitors, &["clipboard"]));
        let seed = gate.for_new_channel(layout_gate::seat_active());
        if open_channel(&mut stream, &hello, seed).is_err() {
            self.back_off(Duration::ZERO);
            return;
        }
        let Ok(reader) = stream.try_clone() else {
            self.back_off(Duration::ZERO);
            return;
        };
        let tx = tx.clone();
        std::thread::spawn(move || {
            let mut reader = reader;
            loop {
                match read_message(&mut reader) {
                    Ok((_, msg)) => {
                        if tx.send(Event::Host(msg)).is_err() {
                            return;
                        }
                    }
                    Err(_) => {
                        let _ = tx.send(Event::HostGone);
                        return;
                    }
                }
            }
        });
        eprintln!("limina-agent-session: connected to host");
        self.logged_waiting = false;
        self.host = Some(stream);
        self.connected_at = Some(Instant::now());
        self.retry_after = None;
    }

    /// Drop the channel, holding off the next attempt if it lived only `lived`.
    fn back_off(&mut self, lived: Duration) {
        self.host = None;
        self.connected_at = None;
        self.retry_after = Some(Instant::now() + reconnect_delay(lived));
    }

    /// The channel died: back off if the host dropped it before serving it.
    fn channel_lost(&mut self) {
        let lived = self.connected_at.map_or(Duration::ZERO, |t| t.elapsed());
        self.back_off(lived);
    }

    fn send(&mut self, channel: u32, msg: &Message) {
        if let Some(stream) = self.host.as_mut()
            && write_message(stream, channel, msg).is_err()
        {
            self.channel_lost();
        }
    }

    fn heartbeat(&mut self) {
        if self.host.is_some() {
            self.seq += 1;
            let beat = Message::Heartbeat(Heartbeat { seq: self.seq });
            self.send(CHANNEL_CONTROL, &beat);
        }
    }

    fn handle(&mut self, ev: Event) {
        match ev {
            Event::HostGone => self.channel_lost(),
            Event::Layout(layout) => {
                // Storage and arbitration live in the [`layout_gate`]; by the time a
                // layout reaches the bridge it has already been cleared to go out.
                self.send(CHANNEL_CONTROL, &Message::DisplayLayout(layout));
            }
            // --- guest→host -----------------------------------------------------
            Event::OwnerChanged { has_text, is_owner } => {
                // Our own SetSelection echoes back with session-is-owner: ignore it,
                // or we'd offer the host its own clipboard (the loop).
                if is_owner || !has_text {
                    return;
                }
                self.guest_serial += 1;
                let offer = Message::ClipOffer(ClipOffer {
                    serial: self.guest_serial,
                    mime_types: OFFER_MIMES.iter().map(|m| m.to_string()).collect(),
                });
                self.send(CHANNEL_CLIPBOARD, &offer);
            }
            Event::Host(Message::ClipRequest(r)) => {
                if r.serial != self.guest_serial {
                    return; // stale: a newer offer is already on its way
                }
                match self.clip.selection_read(&r.mime_type) {
                    // Content a frame can't carry gets an explicit error — a doomed
                    // write_message would error and tear the channel down instead.
                    Ok(data) if data.len() > limina_proto::MAX_CLIP_DATA => {
                        eprintln!(
                            "limina-agent-session: selection is {} bytes (> {} max); TOO_LARGE",
                            data.len(),
                            limina_proto::MAX_CLIP_DATA
                        );
                        let err = Message::Error(limina_proto::ErrorMsg {
                            code: limina_proto::ERR_TOO_LARGE,
                            ref_type: limina_proto::msg_type::CLIP_REQUEST,
                            detail: format!("guest selection is {} bytes", data.len()),
                        });
                        self.send(CHANNEL_CLIPBOARD, &err);
                    }
                    Ok(data) => {
                        let msg = Message::ClipData(ClipData {
                            serial: r.serial,
                            mime_type: r.mime_type,
                            data,
                        });
                        self.send(CHANNEL_CLIPBOARD, &msg);
                    }
                    Err(e) => eprintln!("limina-agent-session: SelectionRead failed: {e}"),
                }
            }
            // --- host→guest -----------------------------------------------------
            Event::Host(Message::ClipOffer(o)) => {
                if !o.mime_types.iter().any(|m| m == TEXT_MIME) {
                    return;
                }
                if o.serial < self.host_serial {
                    return; // stale offer
                }
                self.host_serial = o.serial;
                let req = Message::ClipRequest(ClipRequest {
                    serial: o.serial,
                    mime_type: TEXT_MIME.to_string(),
                });
                self.send(CHANNEL_CLIPBOARD, &req);
            }
            Event::Host(Message::ClipData(d)) => {
                if d.serial != self.host_serial {
                    return; // superseded by a newer host offer
                }
                // Cache first: owning the selection can bring a transfer straight back.
                self.cached_host_text = Some(d.data);
                if let Err(e) = self.clip.set_selection() {
                    eprintln!("limina-agent-session: SetSelection failed: {e}");
                }
            }
            Event::Transfer { serial } => {
                // A guest app is pasting the selection we own: serve from the cache.
                let data = self.cached_host_text.clone().unwrap_or_default();
                let ok = self.clip.selection_write(serial, &data).is_ok();
                if let Err(e) = self.clip.selection_write_done(serial, ok) {
                    eprintln!("limina-agent-session: SelectionWriteDone failed: {e}");
                }
            }
            Event::SessionGone => {
                eprintln!("limina-agent-session: session gone; exiting for restart");
                std::process::exit(0);
            }
            // Control-channel frames we don't act on (SHUTDOWN is the root agent's
            // job; unknown types get the protocol's standard non-fatal reply).
            Event::Host(Message::Unknown { msg_type, .. }) => {
                let reply = Message::unsupported(msg_type);
                self.send(CHANNEL_CONTROL, &reply);
            }
            Event::Host(_) => {}
        }
    }
}

/// Close a host channel for real. The claim phase's reader thread holds a `try_clone` of the
/// same socket, so dropping this half alone leaves the connection open: the host would keep a
/// peer with the old HELLO's capabilities and whatever it last reported. Shutting the socket down
/// ends it for both halves, and the reader exits on the EOF.
fn close_channel(stream: File) {
    use std::os::fd::AsRawFd;
    // SAFETY: a live descriptor this function owns until the drop below.
    unsafe { libc::shutdown(stream.as_raw_fd(), libc::SHUT_RDWR) };
}

/// One vsock connect attempt to `CID_HOST:port`.
fn vsock_connect(port: u32) -> Option<File> {
    unsafe {
        let fd = libc::socket(libc::AF_VSOCK, libc::SOCK_STREAM, 0);
        if fd < 0 {
            return None;
        }
        let mut addr: libc::sockaddr_vm = std::mem::zeroed();
        addr.svm_family = libc::AF_VSOCK as libc::sa_family_t;
        addr.svm_port = port;
        addr.svm_cid = libc::VMADDR_CID_HOST;
        let r = libc::connect(
            fd,
            &addr as *const _ as *const libc::sockaddr,
            std::mem::size_of::<libc::sockaddr_vm>() as libc::socklen_t,
        );
        if r == 0 {
            Some(File::from_raw_fd(fd))
        } else {
            libc::close(fd);
            None
        }
    }
}

// --- the mutter RemoteDesktop client (what rdclip.py prototyped) ----------------------

const RD_BUS: &str = "org.gnome.Mutter.RemoteDesktop";
const RD_PATH: &str = "/org/gnome/Mutter/RemoteDesktop";
const RD_IFACE: &str = "org.gnome.Mutter.RemoteDesktop";
const SESSION_IFACE: &str = "org.gnome.Mutter.RemoteDesktop.Session";

/// The next item of a zbus stream, waiting on this thread. zbus 6 has no blocking API: the wait
/// runs in `zbus::block_on`, which drives the stream's connection on this thread meanwhile (and
/// hands it to a helper thread of zbus's between calls).
fn next_blocking<S: Stream + Unpin>(stream: &mut S) -> Option<S::Item> {
    zbus::block_on(std::future::poll_fn(|cx| {
        Pin::new(&mut *stream).poll_next(cx)
    }))
}

struct ClipSession {
    session: zbus::Proxy<'static>,
}

impl ClipSession {
    /// Create + start a RemoteDesktop session and enable the clipboard (monitor mode:
    /// no mime-types — SetSelection comes later, per host offer).
    fn connect() -> zbus::Result<ClipSession> {
        zbus::block_on(async {
            let conn = zbus::Connection::session().await?;
            let rd = zbus::Proxy::new(&conn, RD_BUS, RD_PATH, RD_IFACE).await?;
            let session_path: zbus::OwnedObjectPath = rd.call("CreateSession", &()).await?;
            let session =
                zbus::Proxy::new(&conn, RD_BUS, session_path.clone(), SESSION_IFACE).await?;
            session.call::<_, _, ()>("Start", &()).await?;
            let no_options: HashMap<&str, zbus::Variant> = HashMap::new();
            session
                .call::<_, _, ()>("EnableClipboard", &(no_options,))
                .await?;
            Ok(ClipSession { session })
        })
    }

    /// Subscribe SelectionOwnerChanged + SelectionTransfer, each pumped into the main
    /// event queue from its own thread.
    fn spawn_signal_threads(&self, tx: mpsc::Sender<Event>) {
        let mut owner = zbus::block_on(self.session.receive_signal("SelectionOwnerChanged"))
            .expect("subscribing SelectionOwnerChanged");
        let tx_owner = tx.clone();
        std::thread::spawn(move || {
            while let Some(msg) = next_blocking(&mut owner) {
                type Options = HashMap<String, zbus::OwnedVariant>;
                let (options,) = match msg.body().deserialize::<(Options,)>() {
                    Ok(o) => o,
                    Err(e) => {
                        eprintln!("limina-agent-session: bad SelectionOwnerChanged body: {e}");
                        continue;
                    }
                };
                let has_text = options
                    .get("mime-types")
                    .map(value_to_strings)
                    .is_some_and(|m| m.iter().any(|m| m == TEXT_MIME));
                let is_owner = options
                    .get("session-is-owner")
                    .map(value_to_bool)
                    .unwrap_or(false);
                eprintln!(
                    "limina-agent-session: selection owner changed (has_text={has_text} is_owner={is_owner})"
                );
                if tx_owner
                    .send(Event::OwnerChanged { has_text, is_owner })
                    .is_err()
                {
                    return;
                }
            }
        });

        let mut transfers = zbus::block_on(self.session.receive_signal("SelectionTransfer"))
            .expect("subscribing SelectionTransfer");
        std::thread::spawn(move || {
            while let Some(msg) = next_blocking(&mut transfers) {
                let Ok((_mime, serial)) = msg.body().deserialize::<(String, u32)>() else {
                    continue;
                };
                if tx.send(Event::Transfer { serial }).is_err() {
                    return;
                }
            }
        });
    }

    /// Read the current guest selection content for `mime` (the spike: the fd arrives
    /// O_NONBLOCK — make it blocking and read to EOF).
    fn selection_read(&self, mime: &str) -> zbus::Result<Vec<u8>> {
        let fd: zbus::OwnedFd = zbus::block_on(self.session.call("SelectionRead", &(mime,)))?;
        let mut file = File::from(std::os::fd::OwnedFd::from(fd));
        set_blocking(&file);
        let mut data = Vec::new();
        file.read_to_end(&mut data)
            .map_err(|e| zbus::Error::InputOutput(std::sync::Arc::new(e)))?;
        Ok(data)
    }

    /// Own the guest selection with our text formats (content served on transfers).
    fn set_selection(&self) -> zbus::Result<()> {
        let mimes: Vec<String> = OFFER_MIMES.iter().map(|m| m.to_string()).collect();
        let mut options: HashMap<&str, zbus::Variant> = HashMap::new();
        options.insert("mime-types", mimes.into());
        zbus::block_on(self.session.call("SetSelection", &(options,)))
    }

    /// Answer a SelectionTransfer: get the write fd and push the content through it.
    fn selection_write(&self, serial: u32, data: &[u8]) -> zbus::Result<()> {
        let fd: zbus::OwnedFd = zbus::block_on(self.session.call("SelectionWrite", &(serial,)))?;
        let mut file = File::from(std::os::fd::OwnedFd::from(fd));
        set_blocking(&file);
        write_ignoring_epipe(&mut file, data)
            .map_err(|e| zbus::Error::InputOutput(std::sync::Arc::new(e)))
    }

    fn selection_write_done(&self, serial: u32, success: bool) -> zbus::Result<()> {
        zbus::block_on(self.session.call("SelectionWriteDone", &(serial, success)))
    }
}

/// Strip the wrapping layers mutter's GVariant marshalling puts around `a{sv}` values:
/// variant nesting AND a single-field tuple (the same `(['…'],)` shape the Python spike
/// saw — the value of `mime-types` arrives as a Structure holding the array).
fn unwrap_value<'a>(mut val: &'a zbus::Variant<'a>) -> &'a zbus::Variant<'a> {
    use zbus::Variant;
    loop {
        match val {
            Variant::Variant(inner) => val = inner,
            Variant::Structure(s) if s.fields().len() == 1 => val = &s.fields()[0],
            _ => return val,
        }
    }
}

/// Pull a `Vec<String>` out of an `a{sv}` option value (see [`unwrap_value`]).
fn value_to_strings(v: &zbus::OwnedVariant) -> Vec<String> {
    use zbus::Variant;
    match unwrap_value(v) {
        Variant::Array(arr) => arr
            .iter()
            .filter_map(|item| match unwrap_value(item) {
                Variant::Str(s) => Some(s.to_string()),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// Pull a bool out of an `a{sv}` option value (see [`unwrap_value`]).
fn value_to_bool(v: &zbus::OwnedVariant) -> bool {
    matches!(unwrap_value(v), zbus::Variant::Bool(true))
}

/// Clear O_NONBLOCK (mutter hands out non-blocking pipe ends; see the spike notes).
fn set_blocking(file: &File) {
    use std::os::fd::AsRawFd;
    unsafe {
        let flags = libc::fcntl(file.as_raw_fd(), libc::F_GETFL);
        if flags >= 0 {
            libc::fcntl(file.as_raw_fd(), libc::F_SETFL, flags & !libc::O_NONBLOCK);
        }
    }
}

/// A pasting app may close its read end early (e.g. it only wanted a prefix) — EPIPE
/// there is a successful transfer, not an error.
fn write_ignoring_epipe(file: &mut File, data: &[u8]) -> std::io::Result<()> {
    match file.write_all(data) {
        Err(e) if e.kind() == ErrorKind::BrokenPipe => Ok(()),
        other => other,
    }
}

#[cfg(test)]
mod channel_tests {
    use super::{hello_msg, open_channel};
    use limina_proto::{DisplayLayout, GuestMonitor, Message, read_message};

    fn seed() -> DisplayLayout {
        DisplayLayout {
            monitors: vec![GuestMonitor {
                connector: "Virtual-1".into(),
                x: 0,
                y: 0,
                width: 960,
                height: 600,
            }],
        }
    }

    /// The host's contract: the first frame on a channel is the HELLO, or the peer is
    /// dropped. The arrangement seed rides second.
    #[test]
    fn the_hello_goes_on_the_wire_before_the_arrangement_seed() {
        let mut wire = Vec::new();
        open_channel(&mut wire, &hello_msg(&["clipboard"]), Some(seed())).unwrap();
        let mut r = std::io::Cursor::new(wire);
        let (_, first) = read_message(&mut r).unwrap();
        let (_, second) = read_message(&mut r).unwrap();
        assert!(
            matches!(first, Message::Hello(_)),
            "first frame was {first:?}"
        );
        assert_eq!(second, Message::DisplayLayout(seed()));
        assert!(read_message(&mut r).is_err(), "exactly two frames");
    }

    /// The claim phase's reader thread holds a clone of the channel, so dropping the bridge's
    /// half alone would leave the connection open — and the host would keep a peer with the
    /// old HELLO's capabilities and its last idle-inhibit report.
    #[test]
    fn closing_a_channel_ends_it_even_while_the_reader_holds_a_clone() {
        use std::io::Read;
        use std::os::fd::OwnedFd;
        let (ours, mut host) = std::os::unix::net::UnixStream::pair().unwrap();
        let ours = std::fs::File::from(OwnedFd::from(ours));
        let _reader = ours.try_clone().unwrap();
        super::close_channel(ours);
        host.set_read_timeout(Some(std::time::Duration::from_secs(2)))
            .unwrap();
        let mut buf = [0u8; 1];
        assert_eq!(
            host.read(&mut buf)
                .expect("the host sees the end, not a timeout"),
            0
        );
    }

    #[test]
    fn without_a_seed_the_hello_is_the_only_frame() {
        let mut wire = Vec::new();
        open_channel(&mut wire, &hello_msg(&[]), None).unwrap();
        let mut r = std::io::Cursor::new(wire);
        let (_, first) = read_message(&mut r).unwrap();
        assert!(matches!(first, Message::Hello(_)));
        assert!(read_message(&mut r).is_err());
    }
}

#[cfg(test)]
mod cli_tests {
    use super::handle_cli;

    fn run(args: &[&str]) -> Option<i32> {
        handle_cli(args.iter().map(|s| s.to_string()))
    }

    #[test]
    fn no_arguments_runs_the_helper() {
        assert_eq!(run(&[]), None);
    }

    #[test]
    fn version_and_help_exit_zero() {
        assert_eq!(run(&["--version"]), Some(0));
        assert_eq!(run(&["-V"]), Some(0));
        assert_eq!(run(&["--help"]), Some(0));
        assert_eq!(run(&["-h"]), Some(0));
    }

    /// THE regression: an unknown argument must exit, never start the helper.
    #[test]
    fn unknown_arguments_exit_nonzero_instead_of_daemonizing() {
        assert_eq!(run(&["--nope"]), Some(2));
        assert_eq!(run(&["serve"]), Some(2));
    }
}

#[cfg(test)]
mod reconnect_tests {
    use super::{RECONNECT_EVERY, reconnect_delay};
    use std::time::Duration;

    /// A host that accepts and then drops the channel must not be reconnected to at once:
    /// that loop once made 396,747 connects in 150 s and killed the worker.
    #[test]
    fn a_channel_the_host_drops_at_once_waits_before_reconnecting() {
        assert_eq!(reconnect_delay(Duration::ZERO), RECONNECT_EVERY);
        assert_eq!(reconnect_delay(Duration::from_millis(500)), RECONNECT_EVERY);
    }

    #[test]
    fn a_channel_that_served_for_a_while_reconnects_at_once() {
        assert_eq!(reconnect_delay(Duration::from_secs(60)), Duration::ZERO);
    }
}
