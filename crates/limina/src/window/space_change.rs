// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception

//! Which windows are between a fullscreen Space and the desktop right now.
//!
//! Two windows that enter fullscreen at the same time, each on its own display, leave AppKit in a
//! state where the second one's title bar never comes out, for as long as it stays fullscreen:
//! 5 of 9 entries of a plain AppKit app whose windows started 20 ms apart, none of 9 when the
//! second waited for the first to finish (macOS 27.0.1, `spikes/fullscreen-title-bar`). Started the
//! moment the first finishes, the second usually still missed its first push at the top edge; a
//! little later it did not. So one window goes at a time, with a pause between ([`settled`]).
//!
//! Nor does a window closed on its way into fullscreen stay closed: AppKit finishes the change and
//! puts it back on the desktop, on screen and with nothing left to close it
//! (`spikes/fullscreen-title-bar/closing.swift`). So it is closed once the change is over ([`close`]).
//!
//! And AppKit may refuse: a window asked into fullscreen while the Mac was waking, locked and with
//! its display only just back, was returned to the desktop some 20 ms later. Nothing says so, so
//! each window asked is followed until it is seen in its Space, and asked again if it is not
//! ([`Entry`]).

use std::cell::RefCell;
use std::ptr::NonNull;
use std::time::{Duration, Instant};

use block2::RcBlock;
use objc2::rc::Retained;
use objc2_app_kit::{
    NSWindow, NSWindowDidEnterFullScreenNotification, NSWindowDidExitFullScreenNotification,
    NSWindowWillEnterFullScreenNotification, NSWindowWillExitFullScreenNotification,
};
use objc2_foundation::{NSNotification, NSNotificationCenter};

/// How long a change is waited for. The animation takes under a second; AppKit gives no
/// notification for one that failed, and a display must not stay uncovered for it.
const PATIENCE: Duration = Duration::from_secs(3);

/// How long after one change the next may begin.
const PAUSE: Duration = Duration::from_millis(300);

#[derive(Default)]
struct Changes {
    /// The changes under way: a window, and when its change began.
    under_way: Vec<(usize, Instant)>,
    last_end: Option<Instant>,
}

impl Changes {
    fn began(&mut self, window: usize, now: Instant) {
        self.under_way.retain(|&(w, _)| w != window);
        self.under_way.push((window, now));
    }

    fn ended(&mut self, window: usize, now: Instant) {
        self.under_way.retain(|&(w, _)| w != window);
        self.last_end = Some(now);
    }

    /// Whether `window` is still changing, as far as it is waited for.
    fn changing(&self, window: usize, now: Instant) -> bool {
        self.under_way
            .iter()
            .any(|&(w, since)| w == window && now.duration_since(since) < PATIENCE)
    }

    fn settled(&self, now: Instant) -> bool {
        self.under_way.iter().all(|&(w, _)| !self.changing(w, now))
            && self
                .last_end
                .is_none_or(|end| now.duration_since(end) >= PAUSE)
    }
}

/// How long the Mac must have been calm, unlocked and with the same displays, before a window that
/// was refused is asked again.
const CALM: Duration = Duration::from_secs(2);

/// How often one window is asked. A refusal that outlives this many calm moments is not a passing one.
const TRIES: u32 = 5;

/// Since when the Mac has been unlocked with the same displays attached.
#[derive(Default)]
pub(super) struct Calm {
    screens: Vec<u64>,
    since: Option<Instant>,
}

impl Calm {
    /// What is seen now; whether it has been so for [`CALM`].
    pub(super) fn look(&mut self, screens: Vec<u64>, locked: bool, now: Instant) -> bool {
        if locked {
            self.since = None;
        } else if self.since.is_none() || self.screens != screens {
            self.since = Some(now);
        }
        self.screens = screens;
        self.since
            .is_some_and(|since| now.duration_since(since) >= CALM)
    }
}

/// One window's way into fullscreen, from the first ask until it is seen there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Entry {
    /// Asked this many times, and not seen there yet.
    Asked(u32),
    /// Seen there. Where it goes from here is the user's business: it is never asked again.
    Arrived,
    /// Refused [`TRIES`] times.
    GaveUp,
}

impl Entry {
    /// One tick: whether to ask again. `settled` is [`settled`], `calm` is [`Calm::look`].
    pub(super) fn step(&mut self, fullscreen: bool, settled: bool, calm: bool) -> bool {
        let Self::Asked(times) = *self else {
            return false;
        };
        // While the change is under way the window's style says nothing about how it will end.
        if !settled {
            return false;
        }
        if fullscreen {
            *self = Self::Arrived;
            return false;
        }
        if !calm {
            return false;
        }
        if times >= TRIES {
            *self = Self::GaveUp;
            return false;
        }
        *self = Self::Asked(times + 1);
        true
    }
}

/// Ask `window` into fullscreen; [`Entry`] is how the asker learns whether it went.
///
/// `LIMINA_TEST_REFUSE_FULLSCREEN=<n>` makes the process's first `n` asks go nowhere, as AppKit's
/// refusal does, for checking on real displays that a refused window gets there in the end.
pub(super) fn ask(window: &NSWindow) {
    static REFUSE: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    static ASKS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let refuse = *REFUSE.get_or_init(|| {
        std::env::var("LIMINA_TEST_REFUSE_FULLSCREEN")
            .ok()
            .and_then(|n| n.parse().ok())
            .unwrap_or(0)
    });
    asked(window);
    if ASKS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < refuse {
        log::warn!("window: LIMINA_TEST_REFUSE_FULLSCREEN: this ask goes nowhere");
        return;
    }
    window.toggleFullScreen(None);
}

thread_local! {
    static CHANGES: RefCell<Changes> = RefCell::default();
    /// Windows to close when their change is over.
    static CLOSING: RefCell<Vec<Retained<NSWindow>>> = const { RefCell::new(Vec::new()) };
}

fn changing(window: &NSWindow) -> bool {
    let key = window as *const NSWindow as usize;
    CHANGES.with(|c| c.borrow().changing(key, Instant::now()))
}

/// Close `window`: now, or unseen until its change is over and then by [`close_due`].
pub(super) fn close(window: &Retained<NSWindow>) {
    if !changing(window) {
        window.close();
        return;
    }
    window.setAlphaValue(0.0);
    CLOSING.with(|c| {
        let mut closing = c.borrow_mut();
        if !closing.contains(window) {
            log::info!("window: closing once its fullscreen change is over");
            closing.push(window.clone());
        }
    });
}

/// Close the windows whose change is over. Every tick.
pub(super) fn close_due() {
    // Out of the list first: closing one runs the observers below.
    let due: Vec<_> = CLOSING.with(|c| c.borrow_mut().extract_if(.., |w| !changing(w)).collect());
    for window in due {
        window.close();
    }
}

/// Whether the next window may go: none is on its way into or out of fullscreen, nor was just now.
pub(super) fn settled() -> bool {
    CHANGES.with(|c| c.borrow().settled(Instant::now()))
}

/// `window` was just asked to change. Said by whoever asks, because AppKit may announce it only
/// later in the run loop, after the next window was looked at.
fn asked(window: &NSWindow) {
    let key = window as *const NSWindow as usize;
    CHANGES.with(|c| c.borrow_mut().began(key, Instant::now()));
}

/// Follow every window's changes, for the life of the process. Main thread.
pub(super) fn observe() {
    let key = |n: NonNull<NSNotification>| {
        // SAFETY: the center passes a notification that is valid for the call.
        unsafe { n.as_ref() }
            .object()
            .map(|w| Retained::as_ptr(&w) as usize)
    };
    let began = RcBlock::new(move |n: NonNull<NSNotification>| {
        if let Some(w) = key(n) {
            CHANGES.with(|c| c.borrow_mut().began(w, Instant::now()));
        }
    });
    let ended = RcBlock::new(move |n: NonNull<NSNotification>| {
        if let Some(w) = key(n) {
            CHANGES.with(|c| c.borrow_mut().ended(w, Instant::now()));
        }
    });
    let center = NSNotificationCenter::defaultCenter();
    // SAFETY: AppKit's own notification names, and blocks that take what the center passes them.
    // They are never removed: the center keeps them as long as the process lives.
    unsafe {
        for (name, block) in [
            (NSWindowWillEnterFullScreenNotification, &began),
            (NSWindowWillExitFullScreenNotification, &began),
            (NSWindowDidEnterFullScreenNotification, &ended),
            (NSWindowDidExitFullScreenNotification, &ended),
        ] {
            let _ =
                center.addObserverForName_object_queue_usingBlock(Some(name), None, None, block);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_next_window_waits_for_every_change_to_end() {
        let t = Instant::now();
        let mut c = Changes::default();
        assert!(c.settled(t));
        c.began(1, t);
        c.began(2, t);
        assert!(!c.settled(t));
        c.ended(1, t);
        assert!(!c.settled(t + PAUSE));
        c.ended(2, t);
        assert!(!c.settled(t + PAUSE / 2));
        assert!(c.settled(t + PAUSE));
    }

    /// Asked for, then announced: one change, ended once.
    #[test]
    fn a_change_announced_twice_ends_once() {
        let t = Instant::now();
        let mut c = Changes::default();
        c.began(1, t);
        c.began(1, t + Duration::from_millis(20));
        c.ended(1, t + Duration::from_millis(30));
        assert!(c.settled(t + Duration::from_millis(30) + PAUSE));
    }

    #[test]
    fn a_window_is_closed_when_its_own_change_is_over() {
        let t = Instant::now();
        let mut c = Changes::default();
        c.began(1, t);
        c.began(2, t);
        assert!(c.changing(1, t));
        assert!(!c.changing(3, t));
        c.ended(1, t);
        assert!(!c.changing(1, t));
        assert!(c.changing(2, t));
        assert!(!c.changing(2, t + PATIENCE));
    }

    /// The wake that lost a window: refused while locked, and nothing asked again.
    #[test]
    fn a_window_refused_on_wake_is_asked_again_once_the_mac_is_calm() {
        let mut e = Entry::Asked(1);
        assert!(
            !e.step(false, false, false),
            "the change is still under way"
        );
        assert!(!e.step(false, true, false), "refused, but still locked");
        assert!(e.step(false, true, true), "refused, and calm");
        assert_eq!(e, Entry::Asked(2));
        assert!(!e.step(true, false, true));
        assert!(!e.step(true, true, true));
        assert_eq!(e, Entry::Arrived);
    }

    /// The style says fullscreen for the moment a refused change lasts.
    #[test]
    fn a_window_has_arrived_only_once_its_change_is_over() {
        let mut e = Entry::Asked(1);
        assert!(!e.step(true, false, true));
        assert_eq!(e, Entry::Asked(1));
        assert!(e.step(false, true, true));
    }

    #[test]
    fn a_window_the_user_took_out_stays_out() {
        let mut e = Entry::Asked(1);
        e.step(true, true, false);
        assert_eq!(e, Entry::Arrived);
        for _ in 0..10 {
            assert!(!e.step(false, true, true));
        }
    }

    #[test]
    fn a_window_refused_every_time_is_left_alone() {
        let mut e = Entry::Asked(1);
        let asked = (0..50).filter(|_| e.step(false, true, true)).count() as u32;
        assert_eq!(asked, TRIES - 1);
        assert_eq!(e, Entry::GaveUp);
    }

    #[test]
    fn calm_starts_over_when_the_mac_locks_or_a_display_comes_or_goes() {
        let t = Instant::now();
        let mut c = Calm::default();
        assert!(!c.look(vec![1, 2], false, t));
        assert!(c.look(vec![1, 2], false, t + CALM));
        assert!(!c.look(vec![1], false, t + CALM));
        assert!(!c.look(vec![1, 2], false, t + CALM * 2));
        assert!(c.look(vec![1, 2], false, t + CALM * 3));
        assert!(!c.look(vec![1, 2], true, t + CALM * 3));
        assert!(!c.look(vec![1, 2], false, t + CALM * 4));
        assert!(c.look(vec![1, 2], false, t + CALM * 5));
    }

    #[test]
    fn a_change_that_never_ends_is_not_waited_for_forever() {
        let t = Instant::now();
        let mut c = Changes::default();
        c.began(1, t);
        assert!(!c.settled(t + PATIENCE / 2));
        assert!(c.settled(t + PATIENCE));
    }
}
