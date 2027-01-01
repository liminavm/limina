// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! The guest's cursor echo: where the guest says its pointer is, per scanout — the pointer
//! stack's one external oracle, and what its expectations are asserted against.
//!
//! We tell the guest where its pointer is (the absolute device) and the guest tells us back
//! where it put its cursor plane (`cursormove`/`cursorhide`, one plane enabled on exactly one
//! CRTC). Every host-side decision — which window a press is judged in, where the park sits,
//! where the release warps, which slot's cursor is worn — rests on the two agreeing. They
//! stopped agreeing once before without any host-side check noticing: the host's layout
//! guess put the pointer on one display and the guest on another, so the sprite (which
//! follows the echo) was right while every trigger (which followed the guess) fired on the
//! wrong screen. The checks here compare the two directly and crash on disagreement
//! (`assert!`, by design — the user wants a wrong-screen pointer loud, not logged).
//!
//! What the guest reports is the plane's **origin**, i.e. the pointer minus the hotspot
//! (measured 2026-08-21: a pointer pinned at the left edge with a (4,1) hotspot echoes
//! `x = -4`; `(276.3, 72.1)` sent at 1:1 echoed `(272, 71)`). [`CursorEcho`] stores the
//! pointer, hotspot added back.

use std::sync::Mutex;

pub(crate) use super::present::MAX_SCANOUTS;

/// One scanout's cursor plane as last echoed by the guest.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct CursorEcho {
    /// Whether the guest has its cursor plane enabled on this scanout.
    pub(crate) visible: bool,
    /// The pointer's pixel on this scanout (plane origin plus hotspot).
    pub(crate) x: i32,
    pub(crate) y: i32,
    /// The scanout's size when the echo arrived; zero before the guest brought a mode up.
    pub(crate) w: u32,
    pub(crate) h: u32,
    /// Which of our sends was the latest when this echo arrived ([`note_send`]). An echo
    /// stamped with our send's number answers *that* send: nothing else went out in between.
    /// This is what replaces waiting a fixed settle for the guest to catch up.
    pub(crate) seq: u64,
}

impl CursorEcho {
    const NONE: CursorEcho = CursorEcho {
        visible: false,
        x: 0,
        y: 0,
        w: 0,
        h: 0,
        seq: 0,
    };

    /// Whether this plane says the pointer is on its scanout. A lit plane whose pointer lies
    /// off the scanout is a neighbour's sprite reaching across the seam, not the pointer: a
    /// guest that composites its own cursor on one display and uses the plane on the next
    /// lights the plane while the hotspot is still on the first (issue #21: `(-10,555)` on
    /// slot 1, the pointer held 8 px short of the seam on slot 0). A plane on a scanout with
    /// no mode yet cannot be judged, so it still counts.
    pub(crate) fn shows_pointer(&self) -> bool {
        self.visible
            && (self.w == 0
                || self.h == 0
                || ((0..=self.w as i32).contains(&self.x) && (0..=self.h as i32).contains(&self.y)))
    }
}

/// Written by the control-channel reader thread, read by the main thread.
static ECHO: Mutex<[CursorEcho; MAX_SCANOUTS]> = Mutex::new([CursorEcho::NONE; MAX_SCANOUTS]);

/// How many positions we have put on the absolute device. Bumped by the sender (main thread),
/// read by the echo reader (control-channel thread) to stamp what it publishes.
static SEND_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// We are about to send a position: the number this send will be known by.
pub(crate) fn note_send() -> u64 {
    SEND_SEQ.fetch_add(1, std::sync::atomic::Ordering::AcqRel) + 1
}

/// Where the guest's cursor is, when exactly one plane is showing it — the unambiguous
/// reading. Several planes lit at once is a sprite straddling a seam (or a stale plane) and
/// says nothing definite about where the pointer is, so it is not a point.
pub(crate) fn shown_point(echo: &[CursorEcho; MAX_SCANOUTS]) -> Option<(usize, i32, i32)> {
    let mut shown = echo
        .iter()
        .enumerate()
        .filter(|(_, c)| c.shows_pointer() && c.w > 0 && c.h > 0);
    let (slot, c) = shown.next()?;
    shown.next().is_none().then_some((slot, c.x, c.y))
}

/// Has the guest answered send number `seq` yet?
///
/// The answer is the first echo that is *stamped* with that send — meaning nothing was sent
/// between our position and the guest's reply — and that says something *different* from where
/// the cursor already was. The difference matters: an echo can be in flight from before the
/// send and still be stamped with it, and pairing that stale position with the new send is
/// exactly the kind of sample that teaches a wrong mapping. A send that asks for the pixel the
/// cursor is already on therefore never settles, which is right — it carries no information.
pub(crate) fn settled(
    seq: u64,
    before: Option<(usize, i32, i32)>,
    echo: &[CursorEcho; MAX_SCANOUTS],
) -> Option<(usize, i32, i32)> {
    let point = shown_point(echo)?;
    (echo[point.0].seq == seq && Some(point) != before).then_some(point)
}

/// The guest echoed a cursor state for `slot`: `plane` is the plane origin as reported,
/// `hot` the shape's hotspot, `scanout` that slot's current mode.
pub(crate) fn publish(
    slot: usize,
    visible: bool,
    plane: (i32, i32),
    hot: (u32, u32),
    scanout: (u32, u32),
) {
    let mut all = ECHO.lock().unwrap();
    let Some(e) = all.get_mut(slot) else {
        return;
    };
    *e = CursorEcho {
        visible,
        x: plane.0.saturating_add(hot.0 as i32),
        y: plane.1.saturating_add(hot.1 as i32),
        w: scanout.0,
        h: scanout.1,
        seq: SEND_SEQ.load(std::sync::atomic::Ordering::Acquire),
    };
}

/// The guest is gone (a reboot, a fresh worker): nothing it said still holds.
/// Every slot's scanout size in guest pixels, from the worker's `surface` lines — the mode
/// sizes the captured cursor's range gain is built from (`fit::range_gain`).
static SCANOUT: Mutex<[(u32, u32); MAX_SCANOUTS]> = Mutex::new([(0, 0); MAX_SCANOUTS]);

pub(crate) fn publish_scanout(slot: usize, w: u32, h: u32) {
    let changed = {
        let mut all = SCANOUT.lock().unwrap();
        match all.get_mut(slot) {
            Some(s) if *s != (w, h) => {
                *s = (w, h);
                true
            }
            _ => false,
        }
    };
    // Every slot's share of the absolute device is measured against the desktop this mode is
    // part of, so one slot's modeset invalidates them all (`window/absfit.rs`). The lock is
    // dropped first: the fit reads these sizes.
    if changed {
        super::absfit::forget();
    }
}

pub(crate) fn scanout_sizes() -> [(u32, u32); MAX_SCANOUTS] {
    *SCANOUT.lock().unwrap()
}

pub(crate) fn forget() {
    *SCANOUT.lock().unwrap() = [(0, 0); MAX_SCANOUTS];
    *ECHO.lock().unwrap() = [CursorEcho::NONE; MAX_SCANOUTS];
    super::absfit::forget();
}

/// Every scanout's echo, as of now.
pub(crate) fn snapshot() -> [CursorEcho; MAX_SCANOUTS] {
    *ECHO.lock().unwrap()
}

/// How far the guest's pointer may sit from where we put it, in scanout pixels, before the
/// two are judged to disagree. The guest rounds our `0..=ABS_MAX` position into logical
/// coordinates and the plane into device pixels at its scale (1.25 on the rig's BenQ), so
/// the honest miss is a pixel or two; the faults this catches are a whole display, or the
/// guest's own clamp (whole pixels at the least, and in practice the far side of a seam).
pub(crate) const TOLERANCE_PX: f64 = 3.0;

/// Where the guest's pointer is, relative to where we sent it: the pure verdict.
///
/// `expect` is the pixel we sent on `slot` (a unit position times that scanout's size);
/// `echo` is every slot's plane. `Ok(None)` means the guest is showing no cursor at all —
/// it hid its pointer (mouselook, a pointer-lock game) and where it is is the guest's
/// business. `Ok(Some(miss))` is agreement within [`TOLERANCE_PX`]. `Err` is the fault,
/// spelled out: the cursor on another slot entirely, or on the right slot but elsewhere.
pub(crate) fn verdict(
    slot: usize,
    expect: (f64, f64),
    echo: &[CursorEcho; MAX_SCANOUTS],
) -> Result<Option<f64>, String> {
    let e = echo[slot];
    let elsewhere: Vec<(usize, (i32, i32))> = echo
        .iter()
        .enumerate()
        .filter(|(s, c)| *s != slot && c.shows_pointer())
        .map(|(s, c)| (s, (c.x, c.y)))
        .collect();
    if !e.visible {
        return if elsewhere.is_empty() {
            Ok(None)
        } else {
            Err(format!(
                "we sent the pointer to slot {slot} at ({:.1},{:.1}) but the guest shows its cursor on {elsewhere:?} and none on slot {slot}",
                expect.0, expect.1
            ))
        };
    }
    if e.w == 0 || e.h == 0 {
        return Ok(None);
    }
    let miss = (f64::from(e.x) - expect.0).hypot(f64::from(e.y) - expect.1);
    if miss <= TOLERANCE_PX {
        Ok(Some(miss))
    } else {
        Err(format!(
            "we sent the pointer to slot {slot} at ({:.1},{:.1}) on a {}x{} scanout but the guest's cursor there sits at ({},{}) — {miss:.1} px off{}",
            expect.0,
            expect.1,
            e.w,
            e.h,
            e.x,
            e.y,
            if elsewhere.is_empty() {
                String::new()
            } else {
                format!("; other slots also showing a cursor: {elsewhere:?}")
            }
        ))
    }
}

/// The pixel a unit position names on a scanout of this size — the expectation
/// [`verdict`] judges, computed in one place so the sender and the checker cannot differ.
/// The slot the guest's cursor is on right now: `prefer` when a plane is visible there (a
/// sprite straddling a seam is on two planes, and the one we sent is the one we mean),
/// otherwise the first slot showing one, `None` when the guest shows no cursor at all. Only
/// planes whose pointer is on their own scanout count ([`CursorEcho::shows_pointer`]).
pub(crate) fn shown_slot(prefer: usize, echo: &[CursorEcho; MAX_SCANOUTS]) -> Option<usize> {
    if echo[prefer].shows_pointer() {
        return Some(prefer);
    }
    echo.iter().position(CursorEcho::shows_pointer)
}

/// Where the captured pointer is, as the captured estimate re-bases onto it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Located {
    /// The guest's cursor plane names it: this pixel of this slot's `scanout`.
    Echo {
        slot: usize,
        px: (i32, i32),
        scanout: (u32, u32),
    },
    /// No plane anywhere — the guest draws its own cursor — so the position we sent, read
    /// against the guest's own report of its monitors: this unit position on this slot.
    Sent { slot: usize, unit: (f64, f64) },
}

/// Which display the captured pointer is on, and where.
///
/// The echo is the truth wherever there is one. A guest compositing its own cursor never
/// enables a plane, and then the slot the range position `sent` lands on in the guest's
/// reported `desktop` is: the guest itself said which monitor covers which part of the range.
/// `None` when neither can say — a plane with no scanout size yet, no report, dead space.
pub(crate) fn locate(
    prefer: usize,
    echo: &[CursorEcho; MAX_SCANOUTS],
    desktop: Option<&super::arrangement::Desktop>,
    sent: Option<(f64, f64)>,
) -> Option<Located> {
    let Some(on) = shown_slot(prefer, echo) else {
        let (slot, unit) = desktop?.locate(sent?, prefer)?;
        return Some(Located::Sent { slot, unit });
    };
    let c = echo[on];
    (c.w != 0 && c.h != 0).then_some(Located::Echo {
        slot: on,
        px: (c.x, c.y),
        scanout: (c.w, c.h),
    })
}

/// Where the captured pointer is, for the captured estimate to follow: [`locate`], except
/// that a plane across a seam `holding` holds is not followed — `None`, nothing to re-base.
///
/// The range never goes past a held seam, so a plane beyond one is the sprite reaching
/// across it, not the pointer. [`CursorEcho::shows_pointer`] tells the two apart only while
/// the guest reports its hotspot: a compositor that leaves `HOTSPOT_X/Y` unset still places
/// the plane at pointer minus hotspot (synoik, measured 2026-11-06: `hot=(0,0)`, the plane a
/// steady (4,1)–(9,7) px up-left of where we sent it), so the capture slot's plane reads just
/// off its scanout and the neighbour's reads on it. Following that walked the grab onto a
/// display behind another Space, which drops it with the host pointer left at the park.
///
/// Nor is a plane on a display the position we `sent` is not on: the guest moved that pointer,
/// not the hand. A display joining does it: the guest keeps its pointer's old coordinates in the
/// new arrangement, where they can belong to another display ([`strays`]).
pub(crate) fn follow(
    prefer: usize,
    echo: &[CursorEcho; MAX_SCANOUTS],
    desktop: Option<&super::arrangement::Desktop>,
    sent: Option<(f64, f64)>,
    holding: &super::seams::Holding,
) -> Option<Located> {
    let located = locate(prefer, echo, desktop, sent)?;
    let to = match located {
        Located::Echo { slot, .. } | Located::Sent { slot, .. } => slot,
    };
    if holding.refuses(prefer, to).is_some() || (to != prefer && strays(&located, desktop, sent)) {
        return None;
    }
    Some(located)
}

/// Is the guest's plane on a display that `sent`, read against the guest's reported `desktop`,
/// is not on? The guest rounds what we send, so within [`TOLERANCE_PX`] of the display still
/// counts as on it. Nothing strays without a report or a send: there is nothing to judge by.
fn strays(
    located: &Located,
    desktop: Option<&super::arrangement::Desktop>,
    sent: Option<(f64, f64)>,
) -> bool {
    let (Located::Echo { slot, scanout, .. }, Some(desktop), Some(sent)) = (located, desktop, sent)
    else {
        return false;
    };
    // Not in the report: the guest lit it, and its compositor has not placed it yet.
    let Some(r) = desktop.rect_of(*slot) else {
        return true;
    };
    let slack = (
        TOLERANCE_PX * r.width() / f64::from(scanout.0),
        TOLERANCE_PX * r.height() / f64::from(scanout.1),
    );
    !((r.x0 - slack.0..=r.x1 + slack.0).contains(&sent.0)
        && (r.y0 - slack.1..=r.y1 + slack.1).contains(&sent.1))
}

pub(crate) fn expected_pixel(unit: (f64, f64), scanout: (u32, u32)) -> (f64, f64) {
    (
        unit.0.clamp(0.0, 1.0) * f64::from(scanout.0),
        unit.1.clamp(0.0, 1.0) * f64::from(scanout.1),
    )
}

/// Is the guest's pointer pinned at this edge of `slot`'s scanout? The grab's release
/// presses at an edge for a sustained hold, so at release time the guest's cursor must be
/// at that edge of the scanout the capture window shows — not across a seam on the next
/// one. Same shape of answer as [`verdict`].
pub(crate) fn at_edge_verdict(
    slot: usize,
    edge: super::fit::Edge,
    echo: &[CursorEcho; MAX_SCANOUTS],
) -> Result<Option<f64>, String> {
    let e = echo[slot];
    if !e.visible || e.w == 0 || e.h == 0 {
        // The same hidden/elsewhere distinction as `verdict`, judged at the plane's own pixel.
        return verdict(slot, (f64::from(e.x), f64::from(e.y)), echo);
    }
    let (coord, edge_px, axis) = match edge {
        super::fit::Edge::Left => (e.x, 0, "x"),
        super::fit::Edge::Right => (e.x, e.w as i32, "x"),
        super::fit::Edge::Top => (e.y, 0, "y"),
        super::fit::Edge::Bottom => (e.y, e.h as i32, "y"),
    };
    let miss = f64::from((coord - edge_px).abs());
    if miss <= TOLERANCE_PX {
        Ok(Some(miss))
    } else {
        Err(format!(
            "releasing at the {edge:?} edge of slot {slot} ({}x{}), but the guest's cursor there is at ({},{}) — {axis} is {miss:.0} px from the edge",
            e.w, e.h, e.x, e.y
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rig(slot0: CursorEcho, slot1: CursorEcho) -> [CursorEcho; MAX_SCANOUTS] {
        let mut all = [CursorEcho::NONE; MAX_SCANOUTS];
        all[0] = slot0;
        all[1] = slot1;
        all
    }

    fn shown(x: i32, y: i32, w: u32, h: u32) -> CursorEcho {
        CursorEcho {
            visible: true,
            x,
            y,
            w,
            h,
            seq: 0,
        }
    }

    /// Two displays side by side in range units, the second reaching two thirds down.
    fn reported() -> super::super::arrangement::Desktop {
        use super::super::arrangement::{Desktop, RangeRect};
        Desktop::new(vec![
            (
                0,
                RangeRect {
                    x0: 0.0,
                    y0: 0.0,
                    x1: 21_000.0,
                    y1: 32_767.0,
                },
            ),
            (
                1,
                RangeRect {
                    x0: 21_000.0,
                    y0: 0.0,
                    x1: 32_767.0,
                    y1: 21_000.0,
                },
            ),
        ])
    }

    /// The dogfood's fault: a compositor drawing its own cursor enables no plane anywhere, so
    /// a crossing was never seen — the estimate stayed pinned at the old display's edge until
    /// the grab released, and the re-grab put the guest's pointer where the host's was.
    #[test]
    fn with_no_plane_anywhere_the_sent_position_names_the_display() {
        let none = rig(CursorEcho::NONE, CursorEcho::NONE);
        assert_eq!(
            locate(0, &none, Some(&reported()), Some((26_883.5, 10_500.0))),
            Some(Located::Sent {
                slot: 1,
                unit: (0.5, 0.5)
            })
        );
    }

    /// The echo is the truth wherever there is one: the report is only read when no plane is.
    #[test]
    fn a_plane_wins_over_the_sent_position() {
        let echo = rig(CursorEcho::NONE, shown(10, 20, 2048, 1328));
        assert_eq!(
            locate(0, &echo, Some(&reported()), Some((100.0, 100.0))),
            Some(Located::Echo {
                slot: 1,
                px: (10, 20),
                scanout: (2048, 1328)
            })
        );
    }

    /// Issue #21: the guest draws its own cursor on slot 0 (no plane) and uses the plane on
    /// slot 1, so a sprite pressed against the held seam lights slot 1's plane with the pointer
    /// ten pixels left of its column 0. That pointer is on slot 0: the read must not call it a
    /// crossing, and the position we sent names the display instead.
    #[test]
    fn a_plane_whose_pointer_is_off_its_scanout_is_a_straddle_not_a_crossing() {
        let echo = rig(CursorEcho::NONE, shown(-10, 555, 2048, 1328));
        assert_eq!(shown_slot(0, &echo), None);
        assert_eq!(
            locate(0, &echo, Some(&reported()), Some((20_900.0, 10_500.0))),
            Some(Located::Sent {
                slot: 0,
                unit: (20_900.0 / 21_000.0, 10_500.0 / 32_767.0)
            })
        );
        assert_eq!(shown_point(&echo), None);
        assert_eq!(verdict(0, (3830.0, 1300.0), &echo), Ok(None));
    }

    /// Without a report, or in its dead space, nothing is located rather than something guessed.
    #[test]
    fn with_no_plane_and_no_report_nothing_is_located() {
        let none = rig(CursorEcho::NONE, CursorEcho::NONE);
        assert_eq!(locate(0, &none, None, Some((26_883.5, 10_500.0))), None);
        assert_eq!(
            locate(1, &none, Some(&reported()), Some((30_000.0, 30_000.0))),
            None
        );
    }

    /// The dogfood's 2026-11-06 layout: a 3072x1728-logical display (3840x2160 at 1.25) left
    /// of a 2048x1328 one, as range shares.
    fn dogfood_desktop() -> super::super::arrangement::Desktop {
        use super::super::arrangement::{Desktop, RangeRect};
        let seam = 32_767.0 * 3072.0 / 5120.0;
        Desktop::new(vec![
            (
                0,
                RangeRect {
                    x0: 0.0,
                    y0: 0.0,
                    x1: seam,
                    y1: 32_767.0,
                },
            ),
            (
                1,
                RangeRect {
                    x0: seam,
                    y0: 0.0,
                    x1: 32_767.0,
                    y1: 32_767.0 * 1328.0 / 1728.0,
                },
            ),
        ])
    }

    /// slot 1's left seam held toward slot 0, whose window is on a Space the user swiped away.
    fn holding_left_toward_0() -> super::super::seams::Holding {
        use super::super::seams::{Cover, Holding, Refusal};
        Holding {
            slot: 1,
            why: [
                Some(Refusal::Uncovered {
                    range_to: 0,
                    cover: Cover::OffActiveSpace,
                }),
                None,
                None,
                None,
            ],
        }
    }

    /// THE dogfood pullback (2026-11-06, synoik): a compositor that leaves the plane hotspot
    /// unreported (`hot=(0,0)`) but still places the plane at pointer minus hotspot. With the
    /// range held 8 px inside slot 1, slot 1's plane reads `x = -1` (off its scanout) while the
    /// sprite reaching across lights slot 0's plane at 3838 — which read as a crossing, dropped
    /// the grab onto a display behind another Space, and left the host pointer at the park.
    /// The absolute device cannot put the pointer past a seam we hold, so it is a straddle.
    #[test]
    fn an_echo_across_a_held_seam_is_a_straddle_not_a_crossing() {
        let echo = rig(shown(3838, 1245, 3840, 2160), shown(-1, 995, 2048, 1328));
        let desktop = dogfood_desktop();
        let sent = Some((19_711.0, 19_199.0));
        // The read on its own does call it slot 0 — that part is the echo's honest answer.
        assert!(matches!(
            locate(1, &echo, Some(&desktop), sent),
            Some(Located::Echo { slot: 0, .. })
        ));
        assert_eq!(
            follow(1, &echo, Some(&desktop), sent, &holding_left_toward_0()),
            None
        );
    }

    /// Only the slot the hold refuses is refused: a seam that is not held is crossed as before,
    /// and a plane on the capture slot itself is followed with the hold in place.
    #[test]
    fn a_hold_refuses_only_the_slot_it_holds_against() {
        let desktop = dogfood_desktop();
        let sent = Some((19_500.0, 19_199.0));
        let crossed = rig(shown(3700, 1245, 3840, 2160), CursorEcho::NONE);
        assert!(matches!(
            follow(
                1,
                &crossed,
                Some(&desktop),
                sent,
                &super::super::seams::Holding::default()
            ),
            Some(Located::Echo { slot: 0, .. })
        ));
        let home = rig(CursorEcho::NONE, shown(40, 995, 2048, 1328));
        assert!(matches!(
            follow(1, &home, Some(&desktop), sent, &holding_left_toward_0()),
            Some(Located::Echo { slot: 1, .. })
        ));
        // A hold reported for another slot says nothing about this one.
        let other = super::super::seams::Holding {
            slot: 0,
            ..holding_left_toward_0()
        };
        let echo = rig(shown(3838, 1245, 3840, 2160), shown(-1, 995, 2048, 1328));
        assert!(matches!(
            follow(1, &echo, Some(&desktop), sent, &other),
            Some(Located::Echo { slot: 0, .. })
        ));
    }

    /// The two-display rig as its guest reports it, `slot 1` left of and below `slot 0`.
    fn joined_desktop() -> super::super::arrangement::Desktop {
        use super::super::arrangement::{GuestRect, layout_in_range};
        let rect = |x, y, w, h| GuestRect { x, y, w, h };
        layout_in_range(
            &[(1, rect(0, 747, 1512, 948)), (0, rect(1512, 0, 2048, 1152))],
            32_767.0,
        )
        .unwrap()
    }

    /// The pointer sat at logical (960,560) of the only display when a second one joined on its
    /// left. Those coordinates are just above the newcomer in the new arrangement, so mutter
    /// clamped the pointer to its top edge, (1920,0) in pixels (measured 2026-12-31). The report
    /// naming slot 1 lands on either side of that echo, and neither order is a crossing.
    #[test]
    fn a_pointer_the_guest_moved_while_a_display_joined_is_not_a_crossing() {
        use super::super::arrangement::{GuestRect, layout_in_range};
        let echo = rig(CursorEcho::NONE, shown(1920, 0, 3024, 1896));
        let sent = Some((0.4688 * 32_767.0, 0.4861 * 32_767.0));
        let none = super::super::seams::Holding::default();
        let alone = layout_in_range(
            &[(
                0,
                GuestRect {
                    x: 0,
                    y: 0,
                    w: 2048,
                    h: 1152,
                },
            )],
            32_767.0,
        )
        .unwrap();
        assert_eq!(follow(0, &echo, Some(&alone), sent, &none), None);
        assert_eq!(follow(0, &echo, Some(&joined_desktop()), sent, &none), None);
    }

    /// The hand's own crossing is still followed: the position we sent is on the other display,
    /// or so close to it that the guest rounded it across.
    #[test]
    fn a_crossing_we_sent_is_followed_up_to_the_guests_rounding() {
        let desktop = joined_desktop();
        let none = super::super::seams::Holding::default();
        let seam = 1512.0 / 3560.0 * 32_767.0;
        let y = 900.0 / 1695.0 * 32_767.0;
        let echo = rig(CursorEcho::NONE, shown(3023, 306, 3024, 1896));
        for x in [seam - 200.0, seam + 5.0] {
            assert!(
                matches!(
                    follow(0, &echo, Some(&desktop), Some((x, y)), &none),
                    Some(Located::Echo { slot: 1, .. })
                ),
                "sent x {x}, seam {seam}"
            );
        }
    }

    /// With no report there is nothing to judge a crossing against, so the echo stands.
    #[test]
    fn without_a_report_the_echo_alone_names_the_crossing() {
        let echo = rig(CursorEcho::NONE, shown(1920, 0, 3024, 1896));
        let none = super::super::seams::Holding::default();
        assert!(matches!(
            follow(0, &echo, None, Some((15_000.0, 15_000.0)), &none),
            Some(Located::Echo { slot: 1, .. })
        ));
    }

    /// The echo is the plane origin; the stored pointer adds the hotspot back (the measured
    /// `x = -4` at the left edge with a (4,1) hotspot is the pointer at 0).
    #[test]
    fn the_stored_pointer_is_the_plane_origin_plus_the_hotspot() {
        publish(3, true, (-4, 67), (4, 1), (2560, 1440));
        let e = snapshot()[3];
        assert_eq!((e.x, e.y, e.w, e.h, e.visible), (0, 68, 2560, 1440, true));
        forget();
        assert_eq!(snapshot()[3], CursorEcho::NONE);
    }

    #[test]
    fn agreement_within_a_few_pixels_is_a_hit() {
        let echo = rig(shown(276, 72, 2560, 1440), CursorEcho::NONE);
        let expect = expected_pixel((276.3 / 2560.0, 72.1 / 1440.0), (2560, 1440));
        assert!(matches!(verdict(0, expect, &echo), Ok(Some(m)) if m < 1.0));
        // Just past the tolerance on one axis.
        assert!(verdict(0, (280.0, 72.0), &echo).is_err());
    }

    /// THE fault this exists for: we sent slot 0, the guest put its cursor on slot 1.
    #[test]
    fn a_cursor_on_another_slot_is_the_fault_not_a_hidden_pointer() {
        let echo = rig(CursorEcho::NONE, shown(10, 10, 1512, 980));
        let err = verdict(0, (100.0, 100.0), &echo).unwrap_err();
        assert!(err.contains("on [(1, (10, 10))]"), "{err}");
        assert!(err.contains("none on slot 0"), "{err}");
    }

    /// No cursor anywhere is the guest's own hide (mouselook): not ours to judge.
    #[test]
    fn the_shown_slot_prefers_the_sent_one_and_falls_back_to_any_visible_plane() {
        let both = rig(shown(10, 10, 100, 100), shown(5, 5, 100, 100));
        assert_eq!(shown_slot(0, &both), Some(0));
        assert_eq!(shown_slot(1, &both), Some(1));
        let only_one = rig(CursorEcho::NONE, shown(5, 5, 100, 100));
        assert_eq!(shown_slot(0, &only_one), Some(1));
        assert_eq!(
            shown_slot(0, &rig(CursorEcho::NONE, CursorEcho::NONE)),
            None
        );
    }

    #[test]
    fn a_hidden_pointer_is_skipped() {
        let echo = rig(CursorEcho::NONE, CursorEcho::NONE);
        assert_eq!(verdict(0, (100.0, 100.0), &echo), Ok(None));
        // A visible plane on a scanout with no mode yet cannot be judged either.
        let echo = rig(shown(5, 5, 0, 0), CursorEcho::NONE);
        assert_eq!(verdict(0, (100.0, 100.0), &echo), Ok(None));
    }

    /// A stale plane on another slot beside the right one (mutter's ghost-cursor defect)
    /// is reported in the message but is not itself the fault.
    #[test]
    fn a_stale_plane_elsewhere_does_not_fail_an_agreeing_slot() {
        let echo = rig(shown(100, 100, 2560, 1440), shown(700, 700, 1512, 980));
        assert!(verdict(0, (100.0, 100.0), &echo).is_ok());
        let err = verdict(0, (900.0, 100.0), &echo).unwrap_err();
        assert!(err.contains("other slots also showing"), "{err}");
    }

    #[test]
    fn the_release_edge_is_where_the_guest_cursor_is() {
        use super::super::fit::Edge;
        let echo = rig(shown(0, 500, 2560, 1440), CursorEcho::NONE);
        assert!(at_edge_verdict(0, Edge::Left, &echo).is_ok());
        assert!(at_edge_verdict(0, Edge::Right, &echo).is_err());
        let echo = rig(shown(2559, 1439, 2560, 1440), CursorEcho::NONE);
        assert!(at_edge_verdict(0, Edge::Right, &echo).is_ok());
        assert!(at_edge_verdict(0, Edge::Bottom, &echo).is_ok());
        assert!(at_edge_verdict(0, Edge::Top, &echo).is_err());
        // Pinned at the seam on the WRONG scanout: the pointer crossed where we believed it
        // was pressing — the other-slot branch names it.
        let echo = rig(CursorEcho::NONE, shown(3, 500, 1512, 980));
        assert!(
            at_edge_verdict(0, Edge::Right, &echo)
                .unwrap_err()
                .contains("none on slot 0")
        );
        // Hidden everywhere: skipped.
        assert_eq!(
            at_edge_verdict(0, Edge::Right, &rig(CursorEcho::NONE, CursorEcho::NONE)),
            Ok(None)
        );
    }
}

#[cfg(test)]
mod settle_tests {
    use super::*;

    fn lit(x: i32, y: i32, seq: u64) -> CursorEcho {
        CursorEcho {
            visible: true,
            x,
            y,
            w: 2560,
            h: 1440,
            seq,
        }
    }

    fn board(slots: &[(usize, CursorEcho)]) -> [CursorEcho; MAX_SCANOUTS] {
        let mut b = [CursorEcho::NONE; MAX_SCANOUTS];
        for (s, e) in slots {
            b[*s] = *e;
        }
        b
    }

    #[test]
    fn an_echo_from_before_the_send_is_not_an_answer_to_it() {
        // Stamped with our send (nothing went out in between) but carrying the position the
        // cursor already had: in flight when we sent, and pairing it would teach a wrong slope.
        let before = Some((0usize, 100, 200));
        let b = board(&[(0, lit(100, 200, 7))]);
        assert_eq!(settled(7, before, &b), None);
    }

    #[test]
    fn the_first_moved_echo_stamped_with_the_send_is_the_answer() {
        let before = Some((0usize, 100, 200));
        let b = board(&[(0, lit(940, 530, 7))]);
        assert_eq!(settled(7, before, &b), Some((0, 940, 530)));
        // ...including one that answers on a different display, which is the whole point.
        let b = board(&[(1, lit(30, 44, 7))]);
        assert_eq!(settled(7, before, &b), Some((1, 30, 44)));
    }

    #[test]
    fn an_echo_answering_a_later_send_is_not_ours() {
        let b = board(&[(0, lit(940, 530, 9))]);
        assert_eq!(settled(7, None, &b), None);
    }

    #[test]
    fn two_planes_lit_at_once_is_not_a_position() {
        // A sprite straddling a seam, or a stale plane: nothing definite to measure.
        let b = board(&[(0, lit(2559, 500, 7)), (1, lit(0, 500, 7))]);
        assert_eq!(settled(7, None, &b), None);
        assert_eq!(shown_point(&b), None);
    }

    #[test]
    fn a_guest_showing_no_cursor_has_no_position() {
        assert_eq!(shown_point(&board(&[])), None);
    }
}
