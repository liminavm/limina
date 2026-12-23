// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception

//! Which windows are between a fullscreen Space and the desktop right now.
//!
//! Two windows that enter fullscreen at the same time, each on its own display, leave AppKit in a
//! state where the second one's title bar never comes out, for as long as it stays fullscreen:
//! 5 of 9 entries of a plain AppKit app whose windows started 20 ms apart, none of 9 when the
//! second waited for the first to finish (macOS 27.0.1, `spikes/fullscreen-title-bar`). Started the
//! moment the first finishes, the second usually still missed its first push at the top edge; a
//! little later it did not. So one window goes at a time, with a pause between ([`settled`]).

use std::cell::RefCell;
use std::ptr::NonNull;
use std::time::{Duration, Instant};

use block2::RcBlock;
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

    fn settled(&self, now: Instant) -> bool {
        self.under_way
            .iter()
            .all(|&(_, since)| now.duration_since(since) >= PATIENCE)
            && self
                .last_end
                .is_none_or(|end| now.duration_since(end) >= PAUSE)
    }
}

thread_local! {
    static CHANGES: RefCell<Changes> = RefCell::default();
}

/// Whether the next window may go: none is on its way into or out of fullscreen, nor was just now.
pub(super) fn settled() -> bool {
    CHANGES.with(|c| c.borrow().settled(Instant::now()))
}

/// `window` was just asked to change. Said by whoever asks, because AppKit may announce it only
/// later in the run loop, after the next window was looked at.
pub(super) fn asked(window: &NSWindow) {
    let key = window as *const NSWindow as usize;
    CHANGES.with(|c| c.borrow_mut().began(key, Instant::now()));
}

/// Follow every window's changes, for the life of the process. Main thread.
pub(super) fn observe() {
    let key = |n: NonNull<NSNotification>| {
        // SAFETY: the center passes a notification that is valid for the call.
        unsafe { n.as_ref() }
            .object()
            .map(|w| objc2::rc::Retained::as_ptr(&w) as usize)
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
    fn a_change_that_never_ends_is_not_waited_for_forever() {
        let t = Instant::now();
        let mut c = Changes::default();
        c.began(1, t);
        assert!(!c.settled(t + PATIENCE / 2));
        assert!(c.settled(t + PATIENCE));
    }
}
