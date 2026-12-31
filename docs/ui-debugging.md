# Debugging the control center's UI

For a fault in what the center shows: something misplaced, cut, stale or blank. `docs/ui-test-plan.md`
says how to open a test center and drive it; `spikes/center-layout-trace/` has the instrumentation.

## Before instrumenting

- **Prove the measurement sees the fault.** Run the measurement on a known bad picture or trace first.
  A number that reads "fine" while a person sees the fault is measuring something else: the low
  Machines page had its document's edge exactly on the window's edge, and its contents 133 points
  below. Judge by where the visible content is, in the picture, and treat a person's sighting as
  outranking a clean log.
- **Say what is wrong in the picture's own numbers.** The size of a gap is a clue: 133 and 142 points
  were exactly how far two machines' details pages overhung the window, which named the page the
  height came from.
- **Copy the failing setup, then subtract.** Window size, how many machines run, which page came
  before. A copy of the view hierarchy in a small Swift program never showed the fault; the real
  center did. Do not reason from the copy's silence.

## Reproducing

- **Drive from inside the app.** A page change every few ticks from the refresh timer needs no mouse,
  takes no focus, and gives dozens of tries a minute. Confirm the result with real clicks at the end.
- **Sweep the cadence.** A timing fault can fail at one period every run and at its neighbours never:
  every third tick failed, every second and every fifth did not. No failures at one cadence say nothing.
- **Start things the way a person does.** A machine started from its card passes through "Working…" and
  rebuilds the page at other moments than one started by `limina start`: a card went wrong in most
  rounds of the first and none of the second. Press the button through accessibility (`AXPress`), which
  needs no mouse.
- **Count the tries.** Print how many transitions of the failing kind ran beside how many failed.

## Finding the cause

- **Watch the frame being written, not only its value.** Subclass the view at run time
  (`AnyObject::set_class`) and log `setFrameSize:` and `setFrameOrigin:` with the caller's stack. A
  wrong write names its caller; *no* write means the view that places it was never laid out.
- **Know who places whom.** A view's `layout` applies its subviews' frames. A wrong frame is its
  superview's missed layout, so mark the superview (`setNeedsLayout`). `layoutIfNeeded` does nothing
  for a view that is not marked.
- **Frames and constraints can disagree.** Dump both. Constraints that add up to the right height, with
  a frame that does not match and nothing marked for layout, mean a missed layout, not a bad constraint.
- **Ask whether more than one layout fits.** `exerciseAmbiguityInLayout` on a view and everything in it
  moves each to another place its constraints allow. A height that then changes is one AppKit may place
  the contents by and draw the box without. `crates/limina/tests/center_layout.rs` asks this without a
  window, on the main thread; put the view beside the neighbours it has in the page, or it settles.
- **Queries can cure the fault.** With `hasAmbiguousLayout` called at every tick it never happened. Ask
  such questions once, after the fault, and rerun without them before believing a clean run.

## Judging a fix

- **Always run a control.** Alternate runs with and without the fix, in one binary, switched by an
  environment variable. If the control does not fail, the comparison says nothing: change the setup
  until it does.
- **A real defect is not yet the cause.** The document's height *was* ambiguous, a one-line constraint
  settled it, and the page still sat low in every run.
- **Suspect the test tool, by test.** `LIMINA_CENTER_CAPTURE` draws the window itself, so rerun with it
  off before blaming the app, or it.
- **Then look for what the fix disturbs.** One that runs at every refresh must leave a scrolled page
  where it was, and an open menu, tooltip or text selection alone.
- **Remove the instrumentation, rebuild, and check the pictures again** on what will be committed.
