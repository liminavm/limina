# The second window's title bar in fullscreen

With "Displays have separate Spaces" on, each guest window has a fullscreen Space of its own, and
pushing the pointer to the top of its display brings its title bar out under the menu bar.

`probe.swift` (`swiftc -O probe.swift && ./probe 0.02`, `./probe 0.3 chain`) does it with two plain
AppKit windows. Measured 2026-12-23 on macOS 27.0.1, launches in which the title bar came out:

| The second window starts | first push | second push |
|---|---|---|
| 20 ms after the first starts | 4 of 9 | 4 of 9 |
| when the first has finished | 1 of 9 | 9 of 9 |
| 0.3 s after the first has finished | 5 of 6 | 6 of 6 |

- **Two entries that overlap can leave the second window without a title bar for as long as it
  stays fullscreen.** Raising it, making it main or giving it the keyboard does not bring it back.
  limina therefore sends one window at a time (`window/space_change.rs`).
- `NSMenu.menuBarVisible` speaks only for the display of the key window: in every push above the
  second window's title bar was out while it said false.
- A captured pointer moves by deltas only. A test that posts absolute positions on the other display
  releases the capture on the display the guest's pointer is really on, and reads as this fault.

## A window closed on its way into fullscreen

`closing.swift` (`swiftc -O closing.swift && ./closing`, on an unlocked screen: a locked one never
finishes the change) closes a window some time after asking it to enter fullscreen and lists what the
window server still has of it. Measured 2026-12-30 on macOS 27.0.1:

- **Closed during the change, the window can come back**: AppKit finishes the change, leaves
  fullscreen again and puts the window on the desktop at its old size, `isVisible`, with nothing left
  to close it. Hiding it first (`orderOut`) does not prevent it. Closed after
  `NSWindowDidEnterFullScreen`, it stays closed.
- limina's own extra display windows, dropped at various points of the change: 5 of 6 stayed on
  screen when closed at once, none of 6 when closed after the change (`window/space_change.rs`).
