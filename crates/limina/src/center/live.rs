// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! What the control center knows about running VMs, from their supervisors.
//!
//! One `watch` connection per running supervisor (`runtime_ctl`), held on its own thread for the
//! supervisor's life: the supervisor pushes every change, and the 1 s refresh only reads the
//! latest report — it never waits on a socket, so a wedged supervisor cannot freeze the window.
//!
//! Pictures for the cards come the same way round: while the window wants them, a short-lived
//! thread asks each running supervisor for one every [`PICTURE_EVERY`], and the refresh only
//! looks at the file the last answer left.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::runtime_ctl::{self, Info};
use crate::vmlib::usage::Sample;

/// How long to keep trying a supervisor that has not answered yet. A fresh one binds its socket
/// within its first moments; one that never does is a build from before the socket.
const CONNECT_PATIENCE: Duration = Duration::from_secs(30);
const CONNECT_RETRY: Duration = Duration::from_millis(250);

enum Link {
    /// A thread is trying to reach it.
    Connecting,
    /// Its latest report.
    Up(Info),
    /// Unreachable, or its connection ended. Not retried: the row falls back to what the VM's
    /// definition says.
    Gone,
}

static LINKS: Mutex<Option<HashMap<i32, Link>>> = Mutex::new(None);

fn with_links<T>(f: impl FnOnce(&mut HashMap<i32, Link>) -> T) -> T {
    let mut guard = LINKS.lock().unwrap_or_else(|p| p.into_inner());
    f(guard.get_or_insert_with(HashMap::new))
}

/// The supervisor's latest report, following it if nobody does yet. `None` until its first
/// report arrives, and for a supervisor that cannot be reached.
pub fn info(pid: i32) -> Option<Info> {
    if pid <= 0 {
        return None;
    }
    let start = with_links(|links| match links.get(&pid) {
        Some(Link::Up(info)) => Some(Some(info.clone())),
        Some(_) => Some(None),
        None => {
            links.insert(pid, Link::Connecting);
            None
        }
    });
    match start {
        Some(known) => known,
        None => {
            let spawned = std::thread::Builder::new()
                .name(format!("center-live-{pid}"))
                .spawn(move || follow(pid));
            if spawned.is_err() {
                update(pid, Link::Gone);
            }
            None
        }
    }
}

/// Forget every supervisor not in `running`. Their threads end on their own when the
/// connection closes, and find nothing left to update.
pub fn retain(running: &[i32]) {
    with_links(|links| links.retain(|pid, _| running.contains(pid)));
    let mut guard = PICTURES.lock().unwrap_or_else(|p| p.into_inner());
    guard
        .get_or_insert_with(HashMap::new)
        .retain(|pid, _| running.contains(pid));
}

/// Replace what is known about `pid`, unless it was forgotten meanwhile.
fn update(pid: i32, link: Link) {
    with_links(|links| {
        if let Some(l) = links.get_mut(&pid) {
            *l = link;
        }
    });
}

/// How often a running VM's card picture is renewed.
const PICTURE_EVERY: Duration = Duration::from_secs(3);

/// Whether anyone is looking: a hidden or covered window asks no supervisor for pictures.
static WANTED: AtomicBool = AtomicBool::new(false);

/// Per supervisor: when its picture was last asked for, and whether that ask is still out.
static PICTURES: Mutex<Option<HashMap<i32, (Instant, bool)>>> = Mutex::new(None);

/// Whether the window can be seen, so its cards want pictures.
pub fn want_pictures(on: bool) {
    WANTED.store(on, Ordering::Relaxed);
}

/// The supervisor's latest picture of its main display, asking for a newer one when it is due.
/// `None` until one has been written (and for a VM with no display to take one from).
pub fn picture(pid: i32) -> Option<PathBuf> {
    if pid <= 0 {
        return None;
    }
    let ask = WANTED.load(Ordering::Relaxed) && {
        let mut guard = PICTURES.lock().unwrap_or_else(|p| p.into_inner());
        let all = guard.get_or_insert_with(HashMap::new);
        let now = Instant::now();
        match all.get(&pid) {
            Some((at, out)) if *out || now - *at < PICTURE_EVERY => false,
            _ => {
                all.insert(pid, (now, true));
                true
            }
        }
    };
    if ask {
        let spawned = std::thread::Builder::new()
            .name(format!("center-picture-{pid}"))
            .spawn(move || {
                if let Err(e) = runtime_ctl::request(pid as u32, runtime_ctl::Request::Picture) {
                    log::debug!("control center: no picture from supervisor {pid}: {e:#}");
                }
                let mut guard = PICTURES.lock().unwrap_or_else(|p| p.into_inner());
                if let Some((_, out)) = guard.get_or_insert_with(HashMap::new).get_mut(&pid) {
                    *out = false;
                }
            });
        if spawned.is_err() {
            let mut guard = PICTURES.lock().unwrap_or_else(|p| p.into_inner());
            guard.get_or_insert_with(HashMap::new).remove(&pid);
        }
    }
    Some(runtime_ctl::picture_path(pid as u32)).filter(|p| p.is_file())
}

/// What a machine cost the Mac.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct History {
    /// Over the last day, half a minute to a sample.
    pub day: Arc<Vec<Sample>>,
    /// Over its last minutes of running, a sample per reading.
    pub recent: Arc<Vec<Sample>>,
}

/// Whether the Resources page is on screen, so the machines' usage histories are wanted.
static HISTORIES_WANTED: AtomicBool = AtomicBool::new(false);

pub fn want_histories(on: bool) {
    HISTORIES_WANTED.store(on, Ordering::Relaxed);
}

/// A history file as it was last read: when it was written and how long it was then.
type Read = (Option<std::time::SystemTime>, u64, Arc<Vec<Sample>>);
static HISTORIES: Mutex<Option<HashMap<PathBuf, Read>>> = Mutex::new(None);

/// Each machine's last minutes, by its history's path, as its supervisor last told them. Kept
/// when it stops, so that its last moments do not turn coarse on screen.
static RECENT: Mutex<Option<HashMap<PathBuf, Arc<Vec<Sample>>>>> = Mutex::new(None);

/// The supervisors that have been asked for them and have not answered.
static RECENT_ASKED: Mutex<Vec<i32>> = Mutex::new(Vec::new());

/// How long a snapshot waits for one's answer, which takes a millisecond. One that is stuck costs
/// one snapshot this; it is not asked again until it has answered.
const RECENT_PATIENCE: Duration = Duration::from_millis(300);

/// What the machine whose history is at `path` cost, by its file and, running, by its supervisor
/// `pid`. `None` while nobody wants it. Not on the main thread.
pub fn history(path: PathBuf, pid: Option<i32>) -> Option<History> {
    if !HISTORIES_WANTED.load(Ordering::Relaxed) {
        return None;
    }
    if let Some(pid) = pid {
        ask_recent(&path, pid);
    }
    let recent = RECENT
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
        .and_then(|all| all.get(&path).cloned())
        .unwrap_or_default();
    Some(History {
        day: read_history(path),
        recent,
    })
}

fn ask_recent(path: &Path, pid: i32) {
    let asked = || RECENT_ASKED.lock().unwrap_or_else(|p| p.into_inner());
    if asked().contains(&pid) {
        return;
    }
    asked().push(pid);
    let (done, answered) = std::sync::mpsc::channel();
    let path = path.to_path_buf();
    let spawned = std::thread::Builder::new()
        .name(format!("center-recent-{pid}"))
        .spawn(move || {
            match runtime_ctl::recent(pid as u32) {
                Ok(samples) => {
                    RECENT
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .get_or_insert_with(HashMap::new)
                        .insert(path, Arc::new(samples));
                }
                // One started by an older Limina does not know the request.
                Err(e) => log::debug!("control center: no readings from supervisor {pid}: {e:#}"),
            }
            asked().retain(|p| *p != pid);
            let _ = done.send(());
        });
    if spawned.is_err() {
        asked().retain(|p| *p != pid);
        return;
    }
    let _ = answered.recv_timeout(RECENT_PATIENCE);
}

/// The file at `path`, read again only when it has changed.
fn read_history(path: PathBuf) -> Arc<Vec<Sample>> {
    let (written, len) =
        std::fs::metadata(&path).map_or((None, 0), |m| (m.modified().ok(), m.len()));
    let mut guard = HISTORIES.lock().unwrap_or_else(|p| p.into_inner());
    let all = guard.get_or_insert_with(HashMap::new);
    if let Some((w, l, samples)) = all.get(&path)
        && (*w, *l) == (written, len)
    {
        return samples.clone();
    }
    let samples = Arc::new(crate::vmlib::usage::load(&path));
    all.insert(path, (written, len, samples.clone()));
    samples
}

fn alive(pid: i32) -> bool {
    unsafe { libc::kill(pid, 0) == 0 }
}

fn follow(pid: i32) {
    let deadline = Instant::now() + CONNECT_PATIENCE;
    loop {
        let mut heard = false;
        let result = runtime_ctl::watch(pid as u32, |info| {
            heard = true;
            update(pid, Link::Up(info));
        });
        if heard {
            // It answered and then went away: the VM stopped (or the link broke, which the
            // next refresh cannot tell apart from that and need not).
            if let Err(e) = result {
                log::info!("control center: lost supervisor {pid}: {e:#}");
            }
            break;
        }
        if !alive(pid) || Instant::now() >= deadline {
            if let Err(e) = result {
                log::info!("control center: supervisor {pid} not reachable: {e:#}");
            }
            break;
        }
        std::thread::sleep(CONNECT_RETRY);
    }
    update(pid, Link::Gone);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// End to end against this process's own runtime socket: the center hears the supervisor's
    /// state without asking again, and hears it change.
    #[test]
    fn the_center_follows_a_supervisor_through_a_change() {
        let _serial = runtime_ctl::tests::FORWARD_TESTS
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let me = std::process::id() as i32;
        runtime_ctl::set_forward(None);
        runtime_ctl::serve().unwrap();

        let until = |want: Option<u16>| {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                if info(me).map(|i| i.ssh_port) == Some(want) {
                    return;
                }
                assert!(Instant::now() < deadline, "never saw ssh-port {want:?}");
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        until(None);
        runtime_ctl::set_forward(Some(crate::forward::SshForward::for_tests(2299)));
        until(Some(2299));

        retain(&[]);
        runtime_ctl::set_forward(None);
        runtime_ctl::cleanup();
    }
}
