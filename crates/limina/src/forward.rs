// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! The host end of a VM's SSH forward (`127.0.0.1:<port>` → the guest's port 22).
//!
//! The worker binds the forward and limina-netd carries its connections into the guest, on
//! either side of the NIC (`docs/design/multi-vm-networking.md` §3.5). The supervisor picks the
//! port, distinct per VM, explicitly (`--ssh-port`) or as the first free one from
//! [`DEFAULT_SSH_PORT`] up ([`allocate_ssh_port`]), so two VMs that both leave it unset still
//! don't fight over 2222, even started at the same moment ([`Claim`]). It moves while the VM runs ([`SshForward::set`]) over the worker's
//! network control link, and every worker spawned after a move binds the moved port.

use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use limina_launch::connect::Endpoint;

/// The host port the first VM's SSH forward takes, and where the scan for a free one starts.
pub const DEFAULT_SSH_PORT: u16 = 2222;

/// The lowest host port a forward may take: below it are the privileged ports.
pub const SSH_PORT_MIN: u16 = 1024;

/// Where a forward listens.
struct At {
    port: u16,
    /// limina chose the port, so it may choose another: nobody asked for this one.
    chosen: bool,
    /// Keeps another limina from choosing it, also while no worker listens there.
    claim: Option<Claim>,
}

/// The host end of the guest's SSH forward, shared between the run that started the worker and
/// whoever moves it at runtime (the supervisor's runtime socket). Cloning shares the same forward.
#[derive(Clone)]
pub struct SshForward {
    at: Arc<Mutex<At>>,
    /// The worker's network control link; `None` only in tests that never move the forward.
    link: Option<Endpoint>,
}

impl SshForward {
    /// The forward a worker holds, moved over its control `link`. `chosen` says limina picked the
    /// port rather than the user.
    pub fn on_worker(port: u16, chosen: bool, claim: Option<Claim>, link: Endpoint) -> Self {
        SshForward {
            at: Arc::new(Mutex::new(At {
                port,
                chosen,
                claim,
            })),
            link: Some(link),
        }
    }

    /// A forward with no worker behind it, for tests that never move it.
    #[cfg(test)]
    pub(crate) fn for_tests(port: u16) -> Self {
        SshForward {
            at: Arc::new(Mutex::new(At {
                port,
                chosen: false,
                claim: None,
            })),
            link: None,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, At> {
        self.at.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The host port the forward listens on now.
    pub fn port(&self) -> u16 {
        self.lock().port
    }

    /// With no worker holding the forward, take another free port if limina chose this one and
    /// something else has it now. The new port, if it moved. A port the user asked for stays: the
    /// start then fails saying it is in use.
    pub fn repick_if_taken(&self) -> Option<u16> {
        let mut at = self.lock();
        if !at.chosen || port_is_free(at.port) {
            return None;
        }
        let (port, claim) = allocate_ssh_port(None).ok()?;
        log::info!(
            "forward: port {} was taken meanwhile; using {port}",
            at.port
        );
        at.port = port;
        at.claim = claim;
        Some(port)
    }

    /// Move the forward to `port` without disturbing the guest. The new listener opens before the
    /// old one closes, so a refusal (the port is taken, the worker said no) leaves the old forward
    /// working. Moving to the current port is a no-op.
    pub fn set(&self, port: u16) -> Result<()> {
        let mut at = self.lock();
        let current = at.port;
        if current == port {
            at.chosen = false;
            return Ok(());
        }
        anyhow::ensure!(
            port >= SSH_PORT_MIN,
            "the SSH port must be between {SSH_PORT_MIN} and 65535, got {port}"
        );
        anyhow::ensure!(port_is_free(port), "host port {port} is already in use");
        let link = self
            .link
            .as_ref()
            .context("this forward has no worker to move it")?;
        worker_request(link, &format!("forward 127.0.0.1:{port} 22"))
            .with_context(|| format!("opening the SSH forward on port {port}"))?;
        if let Err(e) = worker_request(link, &format!("unforward 127.0.0.1:{current}")) {
            // The guest is reachable on the new port either way; the old one lingering until the
            // worker is next replaced is untidy, not broken.
            log::warn!("forward: could not close the old SSH forward on {current}: {e:#}");
        }
        log::info!("forward: SSH forward moved from {current} to {port}");
        *at = At {
            port,
            chosen: false,
            claim: Claim::take(port),
        };
        Ok(())
    }
}

/// One request on a worker's network control link, answered `ok` or `error: …`.
pub(crate) fn worker_request(link: &Endpoint, request: &str) -> Result<()> {
    use std::io::{BufRead, BufReader};
    let stream = link
        .connect()
        .context("reaching the worker's network control")?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    (&stream).write_all(format!("{request}\n").as_bytes())?;
    let mut reply = String::new();
    BufReader::new(&stream).read_line(&mut reply)?;
    match reply.trim_end() {
        "ok" => Ok(()),
        "" => bail!("the worker closed its network control without answering"),
        other => bail!("{}", other.strip_prefix("error: ").unwrap_or(other)),
    }
}

// Host SSH-forward port allocation — pick a free port when the VM didn't request one, so several
// VMs can run in parallel without the caller hand-picking non-colliding ports.
// ---------------------------------------------------------------------------

/// A port one limina has picked, for as long as it runs. The worker binds the port some time after
/// it is picked, and until then it looks free to the next machine that starts.
///
/// A lock on a file of the port's, which goes with the process. It only keeps liminas of this user
/// from picking the same one: what else is on the Mac shows by the port not being free.
#[derive(Debug)]
pub struct Claim {
    _lock: std::fs::File,
}

impl Claim {
    fn take(port: u16) -> Option<Claim> {
        Self::take_in(&std::env::temp_dir().join("limina-ssh-ports"), port)
    }

    /// `None` when another limina has it, or when nothing can be locked there.
    fn take_in(dir: &std::path::Path, port: u16) -> Option<Claim> {
        use std::os::fd::AsRawFd;
        std::fs::create_dir_all(dir).ok()?;
        let lock = std::fs::File::create(dir.join(port.to_string())).ok()?;
        // SAFETY: a valid fd, held by the value this returns.
        let rc = unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        (rc == 0).then_some(Claim { _lock: lock })
    }
}

/// True if `port` can be bound on loopback right now (nothing else holds it). A transient probe:
/// we bind then immediately drop the listener so the worker can take the port. A [`Claim`] covers
/// the time in between.
pub(crate) fn port_is_free(port: u16) -> bool {
    std::net::TcpListener::bind(("127.0.0.1", port)).is_ok()
}

/// First port at or above `base` (scanning up to 65535) that `take` gets, with what it got.
/// Pure (probe injected) so the scan policy is unit-tested without binding real sockets.
fn first_port<T>(base: u16, take: impl Fn(u16) -> Option<T>) -> Option<(u16, T)> {
    (base..=u16::MAX).find_map(|p| Some((p, take(p)?)))
}

/// Resolve a VM's host SSH-forward port: honor an explicit `requested` port (erroring early
/// if it is already in use, so the user gets a clear message instead of a silently-dead forward),
/// or auto-allocate the first free port from [`DEFAULT_SSH_PORT`] upward when `None` — what lets
/// two VMs that both omit `--ssh-port` run in parallel without colliding on 2222.
pub(crate) fn allocate_ssh_port(requested: Option<u16>) -> Result<(u16, Option<Claim>)> {
    match requested {
        // Asked for, so it is taken whoever has claimed it: a port limina chose can be chosen again.
        Some(p) if port_is_free(p) => Ok((p, Claim::take(p))),
        Some(p) => bail!(
            "host port {p} is already in use; pick another --ssh-port or omit it to auto-allocate"
        ),
        // Claimed first: free and then claimed could be another's that has bound it in between.
        None => first_port(DEFAULT_SSH_PORT, |p| {
            Claim::take(p).filter(|_| port_is_free(p))
        })
        .map(|(p, claim)| (p, Some(claim)))
        .with_context(|| format!("no free host port at or above {DEFAULT_SSH_PORT}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_forward_refuses_a_port_below_the_unprivileged_range() {
        let f = SshForward::for_tests(2222);
        assert!(f.set(80).is_err());
        assert_eq!(f.port(), 2222);
        // Moving to where it already is asks the worker nothing.
        f.set(2222).unwrap();
    }

    /// A VM suspended in its window holds no port, and another VM may take the one it had. The
    /// resume must find another, unless the user asked for that very one.
    #[test]
    fn a_chosen_port_taken_meanwhile_is_picked_again_and_an_asked_one_is_not() {
        let taken = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = taken.local_addr().unwrap().port();
        let forward = SshForward::for_tests(port);
        assert_eq!(forward.repick_if_taken(), None);
        assert_eq!(forward.port(), port, "the user asked for this one");

        forward.lock().chosen = true;
        let moved = forward.repick_if_taken().expect("the port is taken");
        assert_ne!(moved, port);
        assert_eq!(forward.port(), moved);

        drop(taken);
        forward.lock().port = port;
        assert_eq!(forward.repick_if_taken(), None, "free again, so it stays");
    }

    /// Two machines started in the same second both saw 2222 free, and the second one's worker then
    /// found it taken and did not start.
    #[test]
    fn a_port_is_picked_once_before_any_worker_listens_there() {
        let (first, _held) = allocate_ssh_port(None).unwrap();
        let (second, _also) = allocate_ssh_port(None).unwrap();
        assert_ne!(first, second);
        assert!(port_is_free(first) && port_is_free(second));
    }

    #[test]
    fn a_claim_goes_with_its_holder() {
        let dir = std::env::temp_dir().join(format!("limina-port-claims-{}", std::process::id()));
        let held = Claim::take_in(&dir, 2222).expect("nobody has it");
        assert!(Claim::take_in(&dir, 2222).is_none());
        assert!(Claim::take_in(&dir, 2223).is_some());
        drop(held);
        assert!(Claim::take_in(&dir, 2222).is_some());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn first_port_returns_the_first_unused_from_the_base() {
        let first_free_port = |base, free: fn(u16) -> bool| {
            first_port(base, |p| free(p).then_some(())).map(|(p, _)| p)
        };
        // Auto-allocation scans UP from the base, taking the first free port — so the first VM
        // gets the familiar 2222 and each later VM the next slot, with no manual port-picking.
        assert_eq!(
            first_free_port(2222, |_| true),
            Some(2222),
            "all free → base"
        );
        assert_eq!(
            first_free_port(2222, |p| p != 2222),
            Some(2223),
            "base taken → next"
        );
        assert_eq!(
            first_free_port(2222, |p| p >= 2224),
            Some(2224),
            "base + next taken → skip both"
        );
        assert_eq!(
            first_free_port(65535, |_| false),
            None,
            "nothing free in range → None"
        );
    }
}
