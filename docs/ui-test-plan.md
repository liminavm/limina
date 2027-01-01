# Control center and VM lifecycle: the UI test plan

A plan an agent can run on its own after a change to the control center (`crates/limina/src/center/`),
the VM window's header bar, or anything a VM's lifecycle or configuration goes through. Each check
says what to do, what the window must show, and what the guest or the host must show, because a
card that says "4 vCPU" proves nothing about the guest.

It does not replace the HVF suite (`scripts/run-suite.sh`): the suite has no eyes. Run this plan
once the app bundle is cut, before the suite.

Most checks state what must happen. A check marked **Undecided** names behaviour the user has not
settled yet: record what you see, and put it to the user rather than calling it a pass or a fail.
When the user decides, the check gets an expectation and loses the mark.

To find the cause of what a check shows wrong, read `docs/ui-debugging.md` first.

## Ground rules

- **A scratch library, always.** Every center here runs on a library under the scratchpad
  (`LIMINA_VM_LIBRARY`), never `~/Library/Application Support/Limina/VMs`, and never against the
  dogfood machine. One center runs per library *parent directory* (`center.lock` sits beside the
  library), so give each library its own parent: `<scratch>/a/lib`, `<scratch>/b/lib`.
- **Only stop what you started.** Other sessions run VMs on this host. Match a supervisor by its
  library path (`pgrep -f '[l]imina start .*<scratch>/a/lib'`), and a center by its environment
  (`ps eww -p <pid> | grep -o 'LIMINA_VM_LIBRARY=[^ ]*'`) before any kill.
- **The window is the claim; the guest is the fact.** Every configuration check ends inside the guest.
- **Look at every picture you take.** A capture you didn't open proves nothing.
- Cap waits: SSH through `scripts/wait-guest-ssh.sh` with a timeout, process exits through a
  bounded loop.

## Setup

```bash
cargo xtask build                     # debug build + signed worker; target/firmware/efi.fd must exist
S=<scratchpad>/ui                     # a fresh directory
mkdir -p $S/a/lib
target/debug/limina create "Fedora Test" --dir $S/a/lib \
  --disk <repo>/Fedora-Workstation-45.enhanced.test.raw --cpus 4 --memory 6G
(scripts/ui/center.sh $S/a/lib $S/a/shots > $S/a/center.log 2>&1 &)
```

`limina create` clones the image into the bundle with `cp -c` (instant, no space). The guest is the
enhanced test image: user `claude`, password `claudiusrobotus`, passwordless sudo
(`docs/images.md` §SSH access). For a cheap bundle whose guest never boots, use `--blank 2G`.

`scripts/ui/center.sh <library> <capture-dir> [light|dark]` opens the center from this tree's debug
build with the host GPU environment its VMs need and two test levers on:

- **`LIMINA_CENTER_CAPTURE`**: about once a second, every visible center window is written to
  `<capture-dir>/<window title>.png` (Machines, `Fedora Test - Settings`: the file names use a
  hyphen where the window title, as accessibility reads it, has an em dash), an attached sheet to
  `<title> - sheet.png` and an app-modal alert (New Machine, Discard, Move to Trash) to `modal.png`.
  Each has a `.json` beside it with the window's frame. A closed window's files are removed, so
  the directory lists what is on screen. Menus and other processes' windows (the VM window) are not
  captured. The capture draws the window's views itself, so materials can differ from the screen:
  in light mode, a Settings sidebar row that is selected while a text field has the focus comes out
  as a black bar with its label missing (in dark mode too, label kept). Whether the screen shows that too is not established; a
  person has to look before it is filed as a bug.
- **`LIMINA_APPEARANCE=light|dark`**: pins the center's appearance whatever the Mac's setting is.

### Driving the window

| To | Do |
|---|---|
| Click a point of a captured window | `scripts/ui/click $S/a/shots/Machines <px> <py>` (pixel coordinates in that PNG; `2` after them for a double click, `1 right` for a right click). Make the center frontmost first; with several center windows open, also raise the target (`perform action "AXRaise" of window "<title>"`). |
| Bring the center forward | `osascript -e 'tell application "System Events" to tell (first process whose unix id is <pid>) to set frontmost to true'`. It does not always take, and System Events can name the wrong frontmost app: if a capture shows the window still inactive, click the window (`scripts/ui/click`) instead. |
| Use a menu item | `… to click menu item "Shut Down" of menu "Machine" of menu bar 1` (menus: limina, File, Edit, View, Machine, Window) |
| Read which items are enabled | `… to get {name, enabled} of every menu item of menu "Machine" of menu bar 1` |
| Type into a field | double-click it, then ⌘A, `delay 0.3`, `keystroke "4G"`, `key code 48` (Tab). Without the delay the first character can be lost. |
| Pick from a popup | click it open, then `key code 125`/`126` (down/up) and `key code 36` (Return). Typing a choice's name does not pick it. A disabled popup does not open, and the Return then lands on the default button (Save): check it is enabled first. |
| Resize the Machines window | `… to set size of (first window whose name starts with "Machines") to {620, 700}`: the window's name carries its subtitle, and `window 1` is not always this one. |
| Dismiss a menu or alert | `key code 53` (Escape) |
| The menu-bar icon's menu | `… to click menu bar item 1 of menu bar 2`, then `… get {name, enabled} of every menu item of menu 1 of menu bar item 1 of menu bar 2`. A test center shows the icon only with `LIMINA_MENU_BAR_ICON=1` in `center.sh`'s environment. Captures leave it out. |
| The VM window's Suspend/Resume button | `… to click button 1 of toolbar 1 of window 1` on the **supervisor's** pid. Read its state from `value of every static text of window 1` ("Running · …", "Suspended · …"); the button's accessibility description says "Suspend" in both states. A headless machine's supervisor has no windows and is not an accessibility process at all. |
| Close the VM window | `… to click (first button of window 1 whose description is "close button")` |

Clicks are synthetic HID events, so they need the terminal's Accessibility grant. A main-menu item
that acts on a machine (Machine, and File ▸ Open Machine, Show in Finder, Move to Trash…, Edit ▸
Copy SSH Command) acts on the **selected** card or list row: click its body (not a button) first.
A test center starts in Cards whatever was chosen last, and does not remember a switch.

### Oracles

| What | Where |
|---|---|
| The VM's state | the card; `limina ls` (with `LIMINA_VM_LIBRARY`), which says stopped, suspended, running or shutting down, with the supervisor's pid while there is one (a VM suspended with its window up is "suspended (pid N)"); the bundle's `run/`: a live `supervisor.pid` (the file can outlive its process), `snapshot.bin` + `splash.png` (suspended), `snapshot.bin.consumed` (a resume took it) |
| Why it changed | `<bundle>/logs/supervisor.log`: `VM powered off cleanly (worker exit 0)`, `guest snapshotted (worker exit 126); VM suspended`, `resume pending: restoring from …`, `VM stopped — worker exited with code N`. A refused resume (exit 124) shows as `resume refused:` here and `restore refused:` with the reason in the worker's lines; the code itself is only visible as `$?` of a `limina start` run from the command line |
| The guest | `P=$(scripts/wait-guest-ssh.sh "<bundle>/logs/supervisor.log" 180)` then `ssh -p $P -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null claude@127.0.0.1 …` |
| The live picture | `$TMPDIR/limina-vm-<supervisor pid>.png` |

## The checks

Each check names the state it starts from. Record a pass, or the capture and log lines of a failure.

### A. Window and library

**A1. Empty library.** A center on an empty library.
The summary says "No machines yet", the Machines row counts 0, and every Machine menu item is
disabled while File ▸ New Machine… and Import Disk Image… are enabled. The body is a welcome:
"No machines yet", a line on what to do, and New Machine… (the default button) and Import Disk
Image… buttons; there is no "Double-click a machine…" hint and no Machines heading in the sidebar.
The welcome's New Machine… opens the alert (`modal.png`) with Import a Disk Image…, New Empty VM…
and Cancel; its Import Disk Image… opens the file panel. Creating a machine replaces the welcome
with its card, and the hint and heading come back.

**A2. A machine made outside the center.** With a center open on a library, `limina create` a
machine into it. Its card and sidebar row appear within two seconds, Stopped, with a tinted tile
in a colour no other machine in the library has (its `vm.toml` names it under `[identity]
colour`); `limina rm` it and both go.

**A3. Light and dark.** Run the same library under `light` and under `dark`. In both: all text
readable, the memory bar's segments and legend swatches visible against the box (including the
"free" swatch), the tile colours and icons visible, the selection ring visible. Settings in both,
on every page.

**A4. Selection.** Click a card's body. The card gets an accent ring,
and the card's inside is pixel-identical before and after (crop the card minus a 6 px rim (4 px lets the ring's rounded corners through) from two
captures and diff them). The sidebar's Machines item stays marked: the window still shows the
Machines view. Double-click opens the machine (Show Window when running, Start when stopped).

**A5. Narrow and wide.** Ask for a 620-point-wide window: it stops at its minimum width, the cards
fall to one column, and nothing overlaps or clips. At 1000 points they go back to two, and a
headless machine's lines are whole. The memory bar's legend goes on to another line before any of its
items is cut: with two machines running, look at every 10 points from the narrowest width to 60 above it. Wherever a card cuts a configuration line short, hovering over
it shows the whole line. With more machines than the window shows, go from 740x800 to 740x1000 and
back a few times: the page keeps its top, the memory box whole. The same with a machine's page open,
also after it starts. Scroll a page down and open another: that one starts at its top.

**A6. Menus follow the selection.** For a selected machine in each state, the enabled items of the
Machine menu, File ▸ Open Machine, Show in Finder and Move to Trash…, and Edit ▸ Copy SSH Command
are:

| State | Enabled |
|---|---|
| Stopped | Open Machine, Start, Show Details, Settings…, Show in Finder, Move to Trash… |
| Running (windowed, shared network) | Open Machine, Show Window, Suspend, Shut Down, Force Stop, Reset…, Copy SSH Command, Move SSH…, Show Details, Settings…, Show in Finder |
| Suspended from the window (supervisor still up) | as Running, less Suspend |
| Suspended | Open Machine, Resume (the Start item, retitled), Discard Suspended Session…, Show Details, Settings…, Show in Finder, Move to Trash… |
| Cannot start (a disk is missing) | as Stopped, less Open Machine and Start |
| Cannot be read | Show Details, Show in Finder, Move to Trash… |
| Cannot be read, and running (its vm.toml was spoiled meanwhile) | Open Machine, Show Window, Suspend, Shut Down, Force Stop, Show Details, Show in Finder |

Show Details is disabled while that machine's details are the page on screen.

Copy SSH Command is also enabled at rest when the machine's SSH port is pinned. A disagreement is a
finding either way: either the table or the code (`allowed` in `center/controller.rs`) is wrong, and
the user decides which. With nothing selected (View ▸ Machines, ⌘1) every one of them is disabled.
The card's "…" menu lists the same actions but Open Machine (double-clicking is that), only those
enabled.

**A7. List mode.** View ▸ As List (or the toolbar's list button). The machines become rows in one
box under a header: Machine, State, vCPU, Memory held, CPU, Disk, Network, and a "…" button. A
stopped machine's memory reads "up to N GB"; a running one's "X GB of N GB", its CPU a percentage,
both updated in place; disk reads "X of Y". The View menu ticks As List. Clicking a row selects it
(an accent tint; the sidebar still marks Machines), double-clicking opens it, a right click or "…" gives the
card's menu. A long
name is cut short and nothing else in its row is: the colour square and the state stay, also after
widening the window from its narrowest. Narrowed, the list drops Disk and Network (below a ~1000-point window), then vCPU and
CPU, and the columns stay lined up with the header at every width; the window stops at 740 points.
Light and dark both readable. As Cards brings the cards back.

**A8. Find Machine.** ⌘F (Edit ▸ Find Machine) puts the cursor in the toolbar's search field.
Typing narrows the cards or rows to the machines whose names hold every typed word, case ignored;
the sidebar keeps all of them. No match says "No machines match “…”". An action on a narrowed row
(its "…" menu, or select it and Machine ▸ Settings…) acts on that machine, not on the one at the same
position in the full list. Escape in the field clears it.

**A9. The menu-bar icon.** With `LIMINA_MENU_BAR_ICON=1`, the icon's menu lists the machines under
Running, Suspended and Stopped headers, each with what a click does (Show Window, Resume, Start) and
a running one's memory held; then New Machine…, Open Limina, Show Icon in Menu Bar (ticked) and Quit
Limina. Clicking a machine does what double-clicking its card does. With another application in
front, the machine's window comes forward and has the keyboard, whether the click showed it, started
the machine or resumed it. Open Limina brings the window
back after ⌘W. Show Icon in Menu Bar removes the icon; View ▸ Show Icon in Menu Bar brings it back.
Without the variable a test center shows no icon.

**A10. Machine details.** Click a machine in the sidebar. The body becomes its Overview, and the
sidebar marks that machine instead of Machines, and the window's title becomes the machine's name
(so its capture is `<name>.png`, and the window is found by that name): its picture (176×110: the last frame, or the tinted
tile), a swatch in its colour and its name, its state line, and buttons: the card's main one, then
Suspend and Settings… where they apply and differ from it, and the "…" menu. Under them,
boxes for Memory (held on the Mac, in use by Linux, the most it can take, and a line for its
state), CPU (a percentage of the Mac and its vCPUs), SSH, Configuration (Processors, Memory,
Display, Disk, Network, Microphone, Location), Disks (one line each) and Shared folders (a folder and
Read only or Read and write a line, or None). Running, the memory and CPU figures and
the state line update in place; at rest they read "—". The SSH box's command is a button: a click
puts the command on the clipboard and flips to "Copied ✓" for a moment; without a command it says
why (the port is picked at start, an address is awaited) or, red, why the network failed. A machine
that cannot start says why in red under its state, and its Start is greyed out; one that cannot be
read has Open vm.toml (when there is one) and Show in Finder, a What is wrong box (D2) and only its
Location. Wide, the boxes stand in two
columns; at the narrowest window, one. The buttons act on that machine, and the page follows its
state (Resume → Running with Show Window and Suspend). Opening it from a list at the 740-point
minimum leaves the window at that width. Machine ▸ Show Details (or the card's
"…" menu) shows the selected machine's details. The sidebar's Machines item, ⌘1, the Cards/List
switch, View ▸ As Cards or As List, typing in Find, and Escape (wherever the focus is, the Find field
included) each go back to the Machines view, with the memory bar and the title "Machines"; Escape
keeps Find's text, and the view stays narrowed to it. Opening details keeps Find's text too. Moving
the machine to the Trash from its details goes back too.
Every way back shows the memory box at the top of the page, 20 points under the toolbar, and never
blank space above it. Look for it at 750×800 with another machine running, where a running machine's
details are taller than the window: start and force-stop a machine from its details, pressing Escape
from 0 to 3 seconds after each, eight times over.

**A11. Resources.** The sidebar's Resources item (or ⌘2) shows what the machines took of the Mac:
a Memory chart (0 to the Mac's memory) and a CPU chart (0 to 100%) with the machines stacked in
their colours on one time axis, and a By machine table. The title is Resources, the sidebar marks
Resources, and the toolbar holds only a switch: Last 5 Minutes (what a fresh center starts with),
Last Hour and Last Day. A library whose machines have not run in the range says "Nothing to show"
instead, whole at the narrowest window.
- *Five minutes.* With a machine running, the chart moves every couple of seconds, and a CPU kept
  busy for five seconds is a narrow peak a few seconds later. The chart reaches its right edge at
  every step: it never moves first and fills in after (compare captures a second apart). Close the center and open it again:
  the five minutes are there at once. Leave the page while the machine runs, stop the machine a
  minute later and come back: its run is drawn to its end, and `run/usage` has it to within a few
  seconds, also for a run of ten seconds. The pointer's box gives the time to the second.
- *The record.* Boot a machine, keep one of its CPUs busy for a minute, and read its bundle's
  `run/usage`: a line each 30 seconds (when, seconds covered, MiB held, thousandths of the Mac's
  CPU), agreeing with its card's figures. The page shows the machine from the first seconds. Suspend
  it: the lines end there, the chart too, and its "now" figures read "—". The record survives the
  center being closed and the machine being stopped.
- *History without waiting.* Write a `run/usage` for stopped machines by hand, with gaps and with
  two of them running at once: the bands stand on each other, and a stretch nothing ran in is empty.
- *Pointing.* Over either chart a line stands at that time in both, and a box beside it gives the
  time and, from the top of the stack down, each machine's memory and CPU, and Together with two or
  more. It stays inside the page at both ends of the chart and goes when the pointer leaves.
- *Going away.* Escape, ⌘1, the sidebar's items, View ▸ As Cards or As List and ⌘F each leave it, and
  the Cards/List switch, Find (with its text kept) and New Machine come back; after ⌘F typing goes
  into Find. On this page every Machine menu item is disabled, and right-clicking a machine in the
  sidebar still gives its own menu.
- Light and dark, at 740 points and wide: the narrow table drops the average, the legend moves
  under its heading and breaks into lines rather than cutting a name.

### B. Lifecycle

Start each from Stopped unless it says otherwise. Before any suspend, leave a marker in the guest:
`echo m-$(date +%s) > /tmp/marker` (`/tmp` is tmpfs, so only a real resume keeps it).

**B1. Start from the card.** Click Start. The card goes from Stopped to Running, by way of "Working…" for a second or
so, with a running time once a minute has passed; the sidebar dot goes green; within a minute memory held and CPU show numbers, and the memory
bar gains a segment in the machine's colour with its name in the legend. The guest answers SSH.

**B2. The live picture.** With a machine running and the center frontmost and unobscured, the
card's tile shows the guest's screen and follows it: change something in the guest (open the
overview with `limina input`, or wait for the clock) and the tile follows within ~5 s. With the
center hidden or covered, `$TMPDIR/limina-vm-<pid>.png` stops being renewed.

**B3. Shut Down.** Machine ▸ Shut Down. Within ~30 s the card says Stopped, its figures turn to
dashes, the bar segment goes, and the log ends `VM powered off cleanly (worker exit 0)`; `run/`
holds no snapshot.

**B3a. A guest that will not stop.** Ask a machine with a blank disk (it sits in the firmware) to
stop with `limina stop`. Within a few seconds the card, the list and the Overview say Shutting
down… and offer Force Stop, not Suspend, as `limina ls` says it.

**B4. Force Stop.** Machine ▸ Force Stop on a running machine. It is gone within a few seconds,
and the next start is a cold boot (the guest's `/proc/uptime` is small and the marker is gone).

**B5a. Suspend from the Machine menu.** Machine ▸ Suspend on a running machine: the card says
Working… until the snapshot is written and the machine's process has gone, then Suspended with its
frame, as B5: straight from Working… to Suspended, never back to Running in between. A suspend the
guest refuses ends in an alert naming the machine, and the machine keeps running.

**B5. Suspend from the command line.** `limina suspend "<name>"`. When it returns, `limina ls` no longer says running. The card goes Suspended with the
guest's last frame as its tile (it may land a second after the state), the bar note says the machine
"takes up to N GB on resume", and `run/` holds `snapshot.bin` and a non-empty `splash.png`.

**B6. Resume from the card.** From B5, click Resume. The machine runs again, the marker is still
there, `/proc/uptime` carries on from before the suspend, and `run/` holds
`snapshot.bin.consumed`. Across B5 and B6 the card's memory held stays within about 1 GB of
what it was with the machine running, however full the guest was (graphics memory comes on top of
the machine's maximum).

**B7. Suspend and resume from the VM window.** Click the header bar's button. The window's status
reads "Suspended · …", the card goes Suspended with a frame while its supervisor stays alive, and
memory held goes to a dash. While it is suspended,
`limina suspend "<name>"` says at once that it already is. Click the button again: "Running · …", the
marker survives, and the card's figures come back.

**B8. Close the window.** With `on_window_close = "suspend"` (the default), close the VM window. The
title reads "Suspending", the supervisor exits within ~20 s (writing a 6 GB guest's snapshot takes ~13 s), and the card is Suspended with a frame.

**B9. Discard.** From Suspended, Machine ▸ Discard Suspended Session…: the alert names the machine.
Discard removes `snapshot.bin` and `splash.png`, the card goes Stopped with the tinted tile, and the
next start is a cold boot.

**B10. Reset.** Machine ▸ Reset on a running machine force-stops it and starts it again
(`spawn::reset_vm`) after asking: the item reads "Reset…", and an alert "Reset “<name>”?" offers
Reset and Cancel. Cancel changes nothing (same supervisor pid, marker still there). Reset gives a
new supervisor pid, a cold boot (`/proc/uptime` small, the marker gone), the SSH port back to the
one in `vm.toml` (a Move SSH… does not outlive it), and the card Running again. Holding ⌥ while
choosing the item (`key down option` before the click, `key up option` after) resets without the
alert. Reset a resumed machine too, several times: its worker lets go of the disk later than its
supervisor goes, and the start has to wait for that. Reset one suspended from its window (B7) too: it
cold-boots, and nothing of the session is left. This is not `limina reset`, which keeps the supervisor and needs the lifecycle lever.

**B11. The center is not the VM.** With a machine running, quit the center (`kill <center pid>`).
The machine keeps running (SSH still answers). Open the center again: the card is Running with its
true running time, not the center's.

**B12. Fullscreen on two displays.** With "Displays have separate Spaces" on and Displays ▸ Use Other
Screens When Fullscreen ticked, put the VM window on the display without the camera housing and press
⌃⌘F. The second display goes fullscreen just after the first, and typing reaches the guest without a
click (`limina`'s focused window, `value of attribute "AXFocusedWindow"`, is the VM's, never an unnamed
one 33 points tall). Push the pointer to the top of the second display and ease off: the menu bar and
under it the window's title bar come out, the strip beside the housing (`notch = "extend"` only) stays away until the title bar
is gone, and both go when the pointer comes back down. Do it over three or four entries: a fault here
is per entry. Move a captured pointer by deltas only (`spikes/fullscreen-title-bar`).
The guest's cursor stays where the hand left it on every entry. Enter at least ten times from
different places on the first display, half of them with the guest rearranging late: start `sleep 0.3;
pkill -STOP -x gnome-shell; sleep 2; pkill -CONT -x gnome-shell` over SSH together with the ⌃⌘F. Judge
it by position: with the `edge-trace` lever on, the `guest=` of the last `[ECHO]` line is within a few
pixels of where the pointer was before the ⌃⌘F. The warnings alone do not show it, because a wrong
place sent back to the guest agrees with the guest.
Start once with `LIMINA_TEST_REFUSE_FULLSCREEN=2`, which makes the first two asks go nowhere as AppKit's
refusal on wake does: the second display still gets there within about ten seconds ("is in fullscreen
now" in the log). Then take that window out with its green button: it stays out.

**B12a. No room for the disk.** Put a stopped machine's bundle on a small disk image (`hdiutil create
-size 3g -fs APFS`), start it with a window, and write more in the guest than the volume holds
(`dd if=/dev/urandom of=~/big bs=1M count=3000`). The guest stops rather than erring: the window keeps
its last picture, dimmed, with a pause sign and which disk wants how much, the header bar and the card
say the same, and Suspend is refused for that reason. Free the room (delete another file on the volume):
within seconds it runs on by itself, and the `dd` ends without an error.

**B13. A machine from elsewhere.** Copy a stopped machine's bundle out of the library, give the copy
another `uuid` in its `vm.toml`, `mic = true` under `[hardware]` and a `[[share]]` of a scratch
folder, and open it with `open -a` on the test bundle, or put it in the library and press Start.
Within two seconds a window asks "Start “<name>”?", says it wasn't created on this Mac, and lists the
folder with (read and write) and the microphone. Return and Escape cancel: nothing starts, no
`run/supervisor.pid`. Opening it twice asks once. Start boots it, and the next start does not ask.
Change the share to another folder in a text editor: it asks again, saying it reaches more than was
agreed to. Change a machine made here in Settings (bridged, the colour): it does not ask. Try a long
list (30 shares, one with a very long path): it scrolls, and the buttons stay in view. In a terminal,
`limina start` asks the same with `[y/N]`; with `< /dev/null` it refuses, and names `--approve`.

### C. Configuration

The Settings window opens from Machine ▸ Settings… or the card's "…" menu.

**C1. Settings while running.** On a running machine the window shows a banner (the machine is
running, shut it down to change its settings), every control is disabled, and Save and Revert are
off. On one that is shutting down, or suspended with its window open, the banner says that instead.

**C2. Virtual CPUs.** Stopped, set Virtual CPUs to 2 and Save. `vm.toml` says `cpus = 2`, the card
says "2 vCPU". Start it: in the guest `nproc` is 2 and `/sys/devices/system/cpu/possible` is `0-1`.
Set it back to 4 and check again.

**C3. Memory.** Stopped, set Memory to 4G and Save. `vm.toml` says `memory = "4G"`, the card says
"up to 4.0 GB". Start it and read the ceiling in the guest. It is not `MemTotal`, which the balloon
moves, but what the guest was given, and that depends on the boot's layout, which the supervisor
log names (`elastic_mem.rs`):

| `memory:` line | The setting equals |
|---|---|
| `Whole` | the booted RAM: the `/NNNNK` figure of `sudo dmesg \| grep -m1 'Memory:'` |
| `Probe` | the booted RAM, as `Whole`. The small `virtio_mem` region beside it is a probe and is not counted. |
| `Split { ram_mib, region_mib }` | the booted RAM (`ram_mib`) plus the `virtio_mem` `region size` from `sudo dmesg \| grep virtio_mem` (`region_mib`) |

A machine moves from `Whole`/`Probe` to `Split` once its guest is seen to drive virtio-mem, so the
same machine can boot both ways. Then check the balloon is live: memory held on the card and the
guest's `MemTotal` both settle below the setting once the guest is idle.

**C4. Revert, and edits left unsaved.** Change two settings, click Revert: every control shows the
saved value, and Save is disabled again. An invalid memory value ("lots") disables Save and says
what is wrong. Close the window with an edit pending: it asks Save / Don't Save / Cancel, and Don't
Save writes nothing to `vm.toml`. ⌘Q on the center with an edit pending asks the same, and Cancel
keeps the center open.

**C5. Rename.** General ▸ Name. The card, the sidebar row, the Settings window's title and
`limina ls` all show the new name; the bundle directory keeps its name, and the machine keeps its
colour (the swatch, the tile and its share of the memory bar). General ▸ Colour lists Automatic and
the palette, each with its swatch: picking another machine's colour is allowed and both then show
it; Automatic gives the machine back one no other machine has.

**C6. A machine without a window.** Create one with `limina create --no-window` and add `[boot]
firmware` naming `target/firmware/efi.fd` to its `vm.toml` (Settings has no
switch for it). Its card offers Shut Down where a windowed one offers Show Window, its first config
line ends "headless", and it starts with no window, no tile picture and answers SSH. Added by hand, the
firmware is something the machine did not reach before, so its first start asks (B13). Before the
firmware is added it cannot start: Start is disabled and the card's second line, in red, says
"Cannot start: a headless VM needs an explicit boot.firmware…", as `limina check` does.

**C7. Network.** Pin an SSH port and Save, then Network ▸ None and Save: in `vm.toml` the
`[[network]]` section becomes `[network_off]`, the SSH port field is disabled and still shows the
port, and the card says "no network". Started, the supervisor log has no `virtio-net`
line and no `guest SSH forward ready`. Back to NAT: the card says shared network, the MAC and
the SSH port in `vm.toml` are the ones it had before, `[network_off]` is gone, and SSH answers on
that port.

**C8. SSH.** Pin the SSH port in Settings (Network ▸ SSH port): Copy SSH Command is enabled while
the machine is stopped. Running, Edit ▸ Copy SSH Command (⌥⌘C) puts `ssh -p N 127.0.0.1` on the
pasteboard (`pbpaste`), and that port answers SSH for `claude@`. Move SSH… (an alert with the port in
a field) to another port: `limina ssh-port "<name>"` prints it, the copied command follows, and the
old port refuses connections.

**C9. Settings while suspended.** A saved session pins the hardware it was saved with. On a
suspended machine Virtual CPUs, Memory, Memory pages, Machine, Network, the TPM (Enabled and
Reset TPM…), Nested VMs (on an M3 or later), Sound and the whole Display page (Resolution, Fixed size, Notch, Edge hold, Metal transport)
are disabled, each page with "Locked while the VM is suspended", and show the saved values;
the name, the reclaim settings and the SSH port can still change, and Resume afterwards restores the session (marker check). With a TPM reset armed and
not yet saved (Save carries it out at once), starting the machine disarms it and `tpm.state` survives (a stopped machine cannot be suspended, so
the suspend half of that rule has no UI path).
The Disks page has one notice over its list instead: "Suspended. Shut it down to change its
disks." (a running machine reads "Running.", one on its way down "Shutting down."). Its rows are
dimmed and have no buttons, Add… is gone, and they show the saved disks and drives. Edits made to
the disks before the machine was suspended are dropped, and Save then grows, makes and detaches
nothing: with a Grow waiting in a stopped machine's window, put a `run/snapshot.bin` in the
bundle and Save; `stat -f %z` of the disk is unchanged.

**C10. The list of drives.** Disks shows one card with a row per drive, in the order the machine
tries them at start: its disks, then its CD-ROM drives, until the order is changed (C14). With more
than one drive each row has its place in a circle (the first in the accent colour), the first says
"Starts first" beside its name unless it has something else to say, and under the card is "Starts
from 1. If nothing there can start, it tries the next. Drag to reorder." The pictures are drawn, not
symbols: a light drive with a green light, a disc with coloured segments, a dashed box with a plus
for a new disk, a dashed outline with a red badge for a file that is gone; a filled bar is the same
blue whatever the accent colour. A disk has a drive picture, its name
(`root` for `disks/root.raw`), a bar, and "1.2 of 40 GB · In this machine": what the image takes on
this Mac, of the size the guest sees. The largest disk's bar is the widest and the others are in
proportion, none narrower than a quarter. A disk kept outside the bundle has an arrow badge on its
picture and "Linked from <folder>"; a qcow2 image adds "· qcow2" and shows the size of the disk it
holds, not of its file (a 64 GB image reads "of 64 GB"); a read-only one adds "· Read-only". A CD
row has a disc, the file's name and "CD · <folder>". Every row's tooltip is the full path. A
machine with neither says "No disks or CD-ROM drives." Check the page in light and in dark. Make the
window as narrow as it goes: the list and Add… are still whole. A disk as large as the largest,
kept in a folder with a long name, has a full-width bar, both its buttons at their full width,
and a detail line that ends in "…". Delete a machine that has a disk detached in Settings (its
file is still in the bundle's `disks` folder) with Keep Disks: that file is moved out to the
library with the others, not sent to the Trash.

**C11. CD-ROMs.** Stopped, Disks ▸ Add… opens a sheet, "What do you want to add?", with three
cards (New disk, Disk image, CD or installer) and Cancel; Escape cancels. CD or installer, and pick
an ISO: a CD row names the file, Save is enabled, and Save writes a `[[cdrom]]` with that path to
`vm.toml` and does not ask before the next start (B13: a change made here). Change on the row and
pick another ISO: the same row now names it, and Save replaces the path. Move the ISO away:
reopened, the row's disc is an outline with a red badge and "File not found" in red beside the
name, and the card says "Cannot start: cdrom … is not usable". Eject and Save: the `[[cdrom]]`
section is gone, comments and the other sections of `vm.toml` are as they were, and the machine
starts again. Adding an ISO a drive already has, or one of the VM's disks: an alert says it is
already attached and no row appears. Change on a row with its own ISO again is accepted.

**C12. Grow a disk.** Stopped, on a machine with a raw disk (`--blank 2G` will do): its row has
Grow. The sheet reads "Grow root", "2 → 3 GB" with the 3 in a field, a bar in three parts (filled
on this Mac in blue, not yet filled in grey, new in the accent colour with stripes) with "… filled on this Mac", "… not
yet filled" and "+1 GB new" under it, a slider, and "A disk can't be made smaller again." The
slider ends at the disk's size plus the free space on the volume that holds it (`df -g`); moving
it changes the number, the bar and "+N GB new", and typing a number moves the slider. Type "1",
"2", "lots", or more than the slider's end: Grow is disabled. Cancel changes nothing. Grow with 3:
the row says "Grows to 3 GB when you save" in the accent colour, the status line that the disks are grown when
you save, and `stat -f %z disks/root.raw` is still 2147483648. Save does not ask again: the file
is 3221225472 bytes, `du -h` shows it still sparse, the row reads "of 3 GB" and Save is disabled.
Started, `lsblk` in the guest shows the 3G disk. A qcow2 or read-only disk has no Grow. On a volume
with less than 1 GB free, Grow says there is no room instead of opening the sheet. A disk that
cannot grow leaves the rest unsaved: change the name too, ask for 4 GB, hold the image (`python3
-c 'import fcntl,time; f=open("disks/root.raw"); fcntl.flock(f, fcntl.LOCK_EX); time.sleep(60)'`
in a shell) and Save: the alert says nothing was changed, `vm.toml` still has the old name, and
the window still shows the name and "Grows to 4 GB when you save", with Save enabled for another
try.

**C13. Attach and detach disks.** Stopped, Disks ▸ Add… ▸ New disk: the sheet reads "New disk"
with a number and "GB" beside it (32 where the volume has at least 64 GB free, else half of what
is free), "Free on this Mac" over a bar whose striped part is the new disk, "Up to N GB" and "… left"
under it, and a slider with marks at 16, 32, 64 and doubling as far as the free space goes, the last
one All. The number is whole GB: "32" is 32 GB; "32G", "0", "1.5" and more than is free disable
Add. Add with 10: a row with a dashed-square picture names `data`, "Made when you save" in the accent colour,
"New, 10 GB · In this machine", with Remove. Add… ▸ Disk image, and pick a raw image elsewhere: a
row names it with its bar, "Attached when you save" and Remove; picking it again says it is already
attached, as does picking an ISO that is in a CD-ROM drive, and a qcow2 image's row says "qcow2". A
qcow2 image that names a backing or data file is refused, with the file it names and the `format =
"qcow2"` line to write by hand. Save: `disks/data.raw` exists at 10737418240 bytes and still sparse
(`du -h`), `vm.toml` has a `[[disk]]` for each after the first, none with a `format` (a qcow2 image
chosen here is not vouched for), and the next start does not ask (a change made here). Both rows
now have Detach; the first disk has none. Detach the third: it says "Detached when you save", loses
its Grow, the button reads Keep, and Save takes its `[[disk]]` out while the image stays where it
was. Started, the guest's `lsblk` shows the empty 10G disk. With a `[[disk]]` in `vm.toml` whose
`disks/data.raw` is missing, its row says "File not found" and a new disk is named `data-2`.

**C14. The start order.** Stopped, with a bootable disk and an installer ISO in a CD-ROM drive:
each row has two small buttons, up and down, the first row's up and the last row's down disabled.
Down on the disk, or dragging the CD row above it (a line in the accent colour shows the gap it will
go to while it is dragged; a button is not a handle): the CD is 1 and says "Starts first", Save is
enabled, and Save writes `[boot] order` to `vm.toml` with every drive's path, the CD's first. Start:
the supervisor's log says "start order: the boot entry is now First in efi.vars" and the installer
comes up, not the system on the disk; stop it and start again and it is the installer again. Move
the CD back under the disks and Save: `order` is gone from `vm.toml`, the next start logs "Absent"
and the disk's system starts. With the first disk left first and the others reordered the log says
"First" as well, and the disk's system still starts (through shim's fallback on Fedora). With a
blank first disk, then a CD, then a disk with an installed system, it is the CD that starts.
`efi.vars` keeps its mode (`stat -f %Lp`: 600) across a start that places the entry, and `limina
start --discard-suspend` on a suspended machine places it too. A disk added while the order is the usual one goes
before the CD-ROMs and writes no `order`. Suspended or running, the rows keep their numbers and
have no buttons, the text under the card does not offer dragging, and dragging does nothing; a
suspended machine whose `order` is written or edited by hand is refused at resume as for any held
setting, and `limina check` says so ("the order the drives start in (was the usual one, now …)").
Suspended in light mode, every number is dark on grey.
With one drive there are no numbers and no text under the card. `spikes/start-order/` has the two
relabelled installer images this was first checked with.

### D. Broken machines

Build one library of broken bundles (each a `--blank 2G` machine, then broken by hand), open a
center on it, and enlarge the window so every card is visible:

| Bundle | Break it with |
|---|---|
| Bad Toml | a line `this is [not toml` added to `vm.toml` under `[identity]` |
| Newer | `config_version = 2` in `vm.toml` |
| No Toml | `vm.toml` deleted |
| No Disk | `disks/root.raw` deleted |
| Bad Snapshot | `run/snapshot.bin` replaced by 4 KiB of random bytes, a real `splash.png` beside it |
| Bad Frame | a random `snapshot.bin` and `splash.png` holding a few bytes of text |

**D1. The center opens.** All six cards are there, and none takes the window or the others down.
The summary counts the three that cannot be read by themselves: "3 unreadable · 2 suspended · 1 stopped",
with the first part whole at every width.

**D2. Cannot be read.** Bad Toml, No Toml and Newer say Cannot be read, then why in one red
sentence of at most two lines, without a path: "Line N of vm.toml is not valid: key with no value.",
"vm.toml is missing.", "It was made by a newer Limina." There are no figures under it. The list says
the same on a line under the machine's row, whole at 740 points and at 1000, and the row's own cells stay
in line with each other at both. The card's button is Details, and Move to Trash… is in the "…"
menu. Details, or a double click on the card or the list row, opens the machine's page. Its What is
wrong box has the whole error; for Bad Toml, also the line itself, numbered, with the word at fault
underlined in red. Copy Error puts the raw error, path included, on the clipboard and reads
"Copied ✓" for a moment. Open vm.toml opens the file in the text editor; No Toml has no such button.
Put each file right: within two seconds the page becomes the machine's own, without a click.
In card view with a machine that starts beside them, press Start on its card and force-stop it nine
times over: through all of it each unreadable card keeps its name and state level with its
neighbour's. Starting from the terminal does not test this.

**D3. Cannot start.** No Disk is Stopped with Start disabled, Start's tooltip says why ("Cannot
start: …not found"), and `limina check "No Disk"` exits 1 with the same reason. The card says it
too: its second config line, in red, reads "Cannot start: …", and in the list the same line sits
under the name.

**D4. A saved frame that is not an image.** Bad Frame is Suspended with the tinted tile in place of
a picture.

**D5. A session that cannot be restored.** Resume Bad Snapshot. The worker refuses it (`restore
refused: … bad magic` in the log) and `snapshot.bin` stays where it was. The VM window says
"“Bad Snapshot” can't resume" with the reason and what to do; after OK the control center reports
the same failure under the machine's name (rename it first: the name in Settings, not the bundle's),
in words and with the log's path but none of its lines, and the card is back to Suspended. Discard Suspended Session…, then Start, is a
cold boot.

**D5a. A session that no longer fits its machine.** On a suspended machine, edit `cpus` in `vm.toml`
to another number: within a refresh the card and the list say "Cannot start: the number of
virtual CPUs (was N, now M) changed since it was suspended" and Resume is greyed out. Set it back, then move
`run/resume.toml` away: refused, naming the file. Put it back, delete `state.toml`, and Resume: the session goes on (marker check). After each
refusal the card is Suspended and `run/snapshot.bin` is there. With `run/resume.toml` away, Discard
Suspended Session… and Start is a cold boot. Last, suspend from the window's own button, move
`run/resume.toml` away and click the button again: the window's alert names the file, and so does the
control center's after OK.

**D6. Move to Trash.** Move Bad Toml to the Trash: the alert names it, the bundle leaves the
library for the user's own `~/.Trash`, its card goes, and nothing outside the bundle is touched.
Delete that bundle from `~/.Trash` afterwards (read its `vm.toml` first to be sure it is yours).

## Teardown

Stop every machine you started (`limina stop "<name>"`, then `limina stop --force` after a timeout),
quit each center after confirming its library, and delete the scratch libraries. Nothing of yours
should be left in `pgrep -fl '[l]imina'`.
