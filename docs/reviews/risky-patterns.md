# Risky patterns

Shapes of code that have cost limina real bugs. Each entry says how the shape goes wrong, where it
did, and what closes it. Use the list when designing a change, and as the checklist of a
[design review](README.md).

A hash is a limina commit; a quoted title is a commit on the libkrun fork's `limina` branch, whose
hashes change with each rebase. virglrs, Cardea and janus keep lists of their own in `REVIEW.md`.

## One fact, held twice

Two places hold the same fact, and one is updated without the other.

- `limina ssh-port` moved the forward in the running worker. The next worker started with the port
  the VM had booted with, while the supervisor reported the new one (66d9d342).
- Six places park a vCPU, each with its own match over the same events. Two had fallen out of step
  and lost a snapshot request ("vstate: every park site answers a Snapshot").
- The memory legend's line breaking added up widths that the layout then spaced differently, so a
  line that just fitted was cut (e0c31c29).

**Closes it:** one owner, with everything else asking it. For a decision taken in several places, one
table or function that all of them call.

## An answer that outlives what it was true of

An id, a pid, a cached value or a queued reply is used after the thing it described has gone, or has
been replaced by another with the same name.

- A call to the GPU host that timed out left its reply on a shared port. The next call read it, and
  could give the guest another arena's address (692a8bed).
- `limina stop <pid>` checked only that the process was a `limina`, which the control center is too
  (c73bd2c8).
- An old DHCP lease for a recurring MAC ended the wait before the guest had booted (060ebc95).

**Closes it:** a channel, a key or a generation for each use, so that a late answer reaches nobody.
Ask for the state where it is needed rather than remembering it.

## "Done", said too early

Success is reported when the request was accepted, or when one of several owners has let go.

- `suspend_and_wait` returned when the record landed, while the supervisor still held the VM's lock.
  The card showed Running, and a start straight after it failed (77695909).
- A machine counted as stopped once its supervisor had gone, but the killed worker held the disks for
  15 to 50 ms more (5aac0333).
- A held flush's fence was retired ahead of an older one, so a compositor sampled a buffer that was
  not drawn yet ("virtio/gpu: never retire a guest fence ahead of an older one on its ring").

**Closes it:** wait for the last thing the next step depends on, and name it. Completions leave in
the order their protocol promises.

## A wake that nobody receives

A thread or a guest decides to sleep, and the wake lands between the decision and the sleep.

- A guest restored in PSCI SYSTEM_SUSPEND sometimes never came back: the wake arrived before the vCPU
  had registered as parked ("vmm: hold a SYSTEM_SUSPEND wake that arrives before the park waits").
- An export queued commands and waited for the answer without notifying the device: up to a minute on
  a quiet desktop (4e3c01ab).
- A restored queue resumed past the guest's `used_event`, so no later completion interrupted
  ("virtio/mmio: interrupt once when a re-armed queue holds unseen completions").

**Closes it:** check and sleep in one locked step, and hold a wake for a sleeper that is not there
yet. A loom model finds what is left.

## Memory reused while someone still reads it

The host, the guest and the display take turns with one buffer, and somebody moves early.

- An arena was freed although the hypervisor had refused to unmap it, leaving the guest a mapping of
  freed host memory ("limina ext: never free an arena the hypervisor would not unmap").
- Nothing kept a compositor off the buffer on glass when it used the Metal transport (747e5049).
- When no copy surface was free, the frame fell back to the guest's own surface, which the guest was
  drawing into ("virtio/gpu: drop a frame rather than show a scanout the guest can reach").

**Closes it:** ownership that ends only on a confirmed release. A fallback keeps the guarantee, or it
drops the work.

## A suspend that leaves something out

State that shapes the machine is missing from the snapshot, or the restore does not compare it.

- A guest came back believing in memory that the snapshot had not taken ("vmm: carry virtio-mem's
  plugged blocks across a snapshot").
- One device more or fewer moved every later one, and the guest's drivers were left talking to the
  wrong slots ("vmm: refuse to restore a snapshot into a machine whose devices moved").
- A replay that dropped commands was reported as a complete restore, and the session broke a frame
  later ("virtio-gpu: fail a restore whose replay dropped commands").
- Settings edited while a machine ran could be saved under it once it was suspended (7e606809).
- Only one exit code kept the snapshot, so a resume that failed before the guest had run, over an SSH
  port in use, deleted the session (c9ee02c2).

**Closes it:** a new piece of device state names its place in the snapshot in the same change, and a
restore compares what the guest was offered and refuses by name.

## A failure that leaves things half done

An early return skips the bookkeeping that the rest of the function would have done, or the
bookkeeping was done before the step that failed.

- When one vCPU's save failed, the VM was never marked paused, so the path that resumes the others
  did nothing and the guest stayed frozen ("vmm: resume the vCPUs of a snapshot whose vCPU save
  failed").
- An unref dropped the surface's holders and was then refused ("virtio-gpu: an unref keeps the
  extension's holds until it succeeds, and a blob that would not unmap").

**Closes it:** do the step that can fail first, and change state through what it returns. Test the
failure with a knob that forces it.

## The guest decides how much

A count, a size or a rate from the guest, or from a file, decides how much we allocate, keep or wait.

- A context that never committed grew the GPU host until it aborted, and every context went with it
  (41b1754b).
- One client's fences on a value that never came held every descriptor of the control queue, the
  display's included (9af4f500).
- A damaged snapshot could ask for 38.8 GB before any entry was read ("virtio/gpu: bound a
  snapshot payload's counts and lengths by its bytes").

**Closes it:** a cap next to the first use, checked against the bytes that are there. Past it, one
client or one context loses, never the VM.

## One failure that takes too much, or that nobody hears

A guest reaches a panic; or a thread dies alone and everything that waited for it hangs.

- A ring address outside guest memory hit an `unwrap` and killed the worker ("virtio: read an
  unreadable avail ring as empty instead of panicking").
- A ring thread in the GPU host panicked by itself. Its context looked alive, and its fences waited
  for good (83d1be59).

**Closes it:** guest input returns an error by name. For each thread, decide what its death ends, and
make that happen.

## A file written from what we know of it

A file that others write too is read into our types and written back whole, so what the types do not
hold is gone, or what changed meanwhile is.

- Saving Settings dropped a newer limina's keys, every comment, and an edit made in a text editor
  while the window was open (b40ca8cc).
- A resume took the disks for the ones the guest had left, and nothing had looked (c95d7be2).

**Closes it:** write only what changed, into the file as it is. Record what must not have changed, and
compare it before relying on it.

## Another actor's doing, taken for ours

We assert, or act on, a state that macOS, the guest or another process can change too.

- Every pointer warp was checked by reading the position back, and a mismatch panicked. A
  remote-desktop client moving the pointer at that moment ended the VM (580811cf).
- A pointer position left over from a warp was sent on as the guest's own motion. This is the one
  fault behind most of the rules in `docs/input-and-windows.md`.

**Closes it:** assert what we asked for, observe what happened, and correct it at the next event. Mark
our own events so that we recognise them when they come back.

## A bare number with a hidden unit or space

The value is right, in other units or in another coordinate space.

- CPU time in Mach ticks was read as nanoseconds, 41.7 times too low, so the vCPU policy never saw a
  busy host (78e69a93).
- A budget meant as CPU time was judged in wall time, so the real-time band was given back at once
  ("vcpu_sched: spend the disarm budget in CPU time, not wall time").
- A step was confined to the desktop first and held at a seam afterwards, which left the pointer on
  no monitor (97f3c98c).

**Closes it:** a type for each unit and each space, converted once where the value enters.

## Waiting in the wrong place

Something slow runs on the main thread, on the virtio-gpu thread, or under a lock that others need.

- The control center read every VM's disks on the main thread, so a dead network mount could freeze
  it (3cf55915).
- A driver wait ran under the renderer's lock and blocked every ring ("rutabaga: run a suspended
  driver wait outside the renderer lock").

**Closes it:** these threads hand slow work off and take back a finished result. A wait never holds a
lock its own answer needs.

## A little more with each event

Something small is kept for each frame, command or restart, for as long as the process lives.

- Three autoreleased objects a frame, on a thread that never drains a pool, came to 2.36 GB in 16.5
  hours (3c92f5e8).
- A reset kept the dead worker's surfaces, and a headless run queued released ids that no one read
  (569db38f).

**Closes it:** a pool around each unit of work on a thread that calls Metal or AppKit. Every queue has
a reader in every mode, and every relaunch path clears the same things.

## One, where there can be several

Code written for one display, one window or one VM meets a second.

- With two displays, a suspend put the first one's picture on the second (facea72e).
- Two windows entering fullscreen together left the second without its title bar (4565d252).

**Closes it:** state is keyed by its slot, window or VM from the start, and a check runs with two.

## An error that has lost its reason

Causes collapse into one code on the way up, and the reader is sent the wrong way.

- venus reports `VK_ERROR_OUT_OF_HOST_MEMORY` for every buffer it could not get. None of the
  incidents behind it was a shortage of memory (`CLAUDE.md`, *Debugging discipline*).
- A snapshot that could not be restored ended the worker like a crash (f6f4230b).

**Closes it:** the side that refuses says why, by name, in its log. A refusal has a result of its own,
apart from a crash.

## Sweeping for them

Searches worth running over a tree, whether or not a bug was reported:

- `unwrap`, `expect`, `assert!`, indexing and unchecked arithmetic in code that a guest's bytes reach;
- `let _ =`, `.ok()` and `unwrap_or_default()` on a hypervisor, Metal, Mach or file result;
- `with_capacity` and `reserve` fed by a value that was read;
- a comment saying "keep in step with", "must match" or "synced by hand";
- a `bool` or an id stored beside the thing it describes;
- a `Relaxed` store that another thread's decision depends on;
- a wait without a timeout, and a timeout whose late answer still has somewhere to land;
- a new field on a virtio device that no snapshot names.
