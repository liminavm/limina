# Tracing the control center's layout from inside

`trace.patch` instruments `crates/limina/src/center/controller.rs` (applies to `a83c2c1f`; on a later
tree, take the pieces). It found why the Machines page could sit 133 or 142 points low: AppKit laid
out the page for a shorter document and never wrote the document's own frame. How to use it, and what
it taught, is in `docs/ui-debugging.md`. Never commit it to the center.

| Switch | What it does |
|---|---|
| (always) | `GAP` lines on stderr: the clip view, the document and its subviews, at each tick and around each rebuild, when they change |
| `LIMINA_GAP_SOAK=<n>` | changes page every `n` ticks (250 ms each), alternating Machines and each machine's details |
| `LIMINA_GAP_SCROLL=1` | scrolls the details page before leaving it |
| `LIMINA_GAP_DUMP=1` | the first time the page is low, its constraints and subtree |
| `LIMINA_GAP_SPY=1` | `SPY` lines: every write to the document's frame, with its caller's stack |
| `LIMINA_GAP_FIX=mark\|layout\|flip`, `LIMINA_GAP_FIT=1` | the candidate fixes, side by side in one binary |

Low runs, `LIMINA_GAP_SOAK=3` in a 750×800 window with a second machine running and a third starting
(2026-12-25, macOS 27.0.1). Each candidate ran beside its own control:

| Candidate | Low |
|---|---|
| mark the clip view as needing layout (shipped) | 0 of 8; control 7 of 8 |
| force the window's layout | 6 of 6; control 5 of 6 |
| a flipped clip view | 5 of 6; same control |
| a low-priority constraint that settles the document's height | 6 of 6; control 3 of 6 |
| window capture off (not a fix: is the test tool the cause?) | 5 of 6; capture on 6 of 6 |

`GAP`'s `above` field compares only the document's edge with the clip view's, and reads 0 while the
page is low. The fault is the document's height less the top of its visible subview: 20 when right.
