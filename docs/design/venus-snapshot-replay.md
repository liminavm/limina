# Venus snapshot & replay — seamless GPU suspend/resume (M9.3+)

Status: DESIGN (2026-07-19). Owner: M9.3 seamless resume.
Prereq reading: `spikes/m9-freeze-trigger/RESULTS.md` rounds 5–10 (the transport fix and the
session-restart discovery this design answers).

## 1. Problem

The M9 snapshot/restore transport layer is done: libkrun 0072 (sticky queue re-arm) revives the
virtio-gpu queues, the VM resumes, rendering works. But the **GNOME session restarts** instead of
being preserved: ~17 s after restore the pre-suspend gnome-shell aborts in mesa venus
(`abort ← vn_relax ← vn_ring_submit_locked ← vn_CreateImage` — the dead-ring abort threshold),
every Wayland client dies, and GNOME starts a fresh session.

Root cause: **the host GPU world does not survive restore.** The worker process restarts with an
empty virglrenderer (`rutabaga: 0 contexts, 0 resources`, vkr uninitialized), while the guest's
mesa — whose state lives in snapshotted guest RAM — still believes in its venus context, rings,
and ~1100 Vulkan objects. Its first submission after thaw spins on a ring nobody services.

Goal: **the guest never notices.** Same gnome-shell PID across restore, apps alive, no coredump.

## 2. Constraints

- **Must survive a host reboot.** The snapshot artifact on disk must contain everything needed to
  rebuild the host GPU world in a fresh worker on a freshly booted host. "Keep the host objects
  alive in memory" is not an architecture (though the journal lives in worker memory *while
  recording*, and phase 1 leans on that — see §8).
- **No guest modification required** (two-tier guarantee): stock mesa venus must be preserved as-is.
  Guest-side improvements (e.g. virtio-gpu PM ops, device-lost robustness) are enhanced-tier
  extras, never the entry fee.
- **Mechanism in virglrenderer/libkrun, policy in limina**, and upstreamable: venus VM migration is
  a known upstream want; the recording/replay mechanism should be shaped as a virglrenderer API,
  not a limina hack.
- **Fail closed to today's behavior.** If replay cannot be performed faithfully (host driver
  changed across reboot, unsupported feature in the journal), fall back to the current
  fresh-renderer restore: the session restarts, which is degraded but correct.

## 3. Core idea: a totally-ordered two-layer re-creation journal + content capture

Venus hands us the key: **object IDs are guest-assigned**, and every state-building operation
arrives as a self-contained wire command. So we don't serialize Vulkan objects — we **retain the
original wire bytes that built them** and replay those bytes through the existing decoder at
restore. The guest's IDs come back automatically; host handles are new but the guest never sees
host handles.

Two layers build the world, and their operations interleave in dependency order:

1. **rutabaga/virtio-gpu layer** (owned by libkrun): context create, `CREATE_BLOB`
   (which references vkr memory objects), blob map into guest PA, set_scanout.
2. **vkr wire layer** (owned by virglrenderer): every venus command — instance/device/ring
   creation, `vkCreate*`/`vkAllocate*`, binds, descriptor updates, command-buffer recordings.

A `CREATE_BLOB(blob_id=X)` needs vkr object X to already exist; a ring create references a blob
resource. So the journal is **one totally-ordered log with entries of both kinds**, recorded at
execution time under a shared sequence counter. libkrun owns the merged journal and the snapshot
file section; virglrenderer provides the record tee and the replay entry point.

Replay is then: walk the journal in order, dispatching rutabaga entries to the device layer and
wire entries to `vkr_context_submit_cmd()` (`third_party/virglrs/third_party/virglrenderer/src/venus/vkr_context.c:243`)
— the same funnel live traffic uses, bypassing the ring.

## 4. Inventory: what must be reconstructed

Measured bill of materials for a healthy seated GNOME (probe 4, RESULTS.md): 1 vkr context,
3 rings, 1 sync queue, 18 resources, **1137 objects** (dset=770, buffer=93, image=62,
image_view=43, memory=29, cmd_buf=26, pipeline=19, cmd_pool=17, shader=16, dpool=14, …).

| State | Where it lives | How it comes back |
|---|---|---|
| Guest mesa's world-view | guest RAM | already snapshotted (M9) |
| rutabaga context/resource tables | worker memory | journal (rutabaga entries) |
| vkr objects (the 1137) | worker + KK/Metal | journal (wire entries) replayed |
| Ring cursors (head/tail/status) + buffer | **guest-visible blob resource** (`vkr_ring.h:76` — control/buffer point into `ring->resource`) | blob **content capture**; host `vkr_ring` recreated by replaying its create command, then synced to the in-memory cursors |
| VkDeviceMemory contents | host allocations (vkMapMemory ptrs), some mapped into guest PA windows | content capture (§6) — **not** covered by the guest-RAM dump |
| Blob→GPA mappings | HVF mapping state | recorded map ops replayed (`hv_vm_map` fresh host ptr at the same GPA) |
| Pipeline cache | KK | `vkGetPipelineCacheData` at snapshot, seeded at replay (also speeds up pipeline recreation) |
| Scanout binding + IOSurface | worker/WindowServer | re-issued at restore; IOSurface IDs are host-private, free to change |
| In-flight work (submits, unretired fences) | GPU | **none by construction** — quiesce drains to zero (§6) |

## 5. Recording (always-on, cheap)

Tee point: the command dispatch path, where the command type and its exact wire span are known
(decoder cursor before/after). Every command is classified by a generated table over
`VK_COMMAND_TYPE` (the venus protocol is generated code; the table is maintainable alongside it):

- **CREATE** (`vkCreate*`, `vkAllocate*`, ring/sync-queue create): retain the wire bytes, keyed by
  the new object ID(s).
- **DESTROY**: drop every entry keyed to that object (tombstone; the log is pruned, not grown).
- **MUTATE** (`vkBind*Memory`, `vkUpdateDescriptorSets`, `vkBeginCommandBuffer` + `vkCmd*` +
  `vkEndCommandBuffer`, `vkResetCommandBuffer/Pool`): retained keyed to the target object.
  `Begin`/`Reset` clears that object's mutation list first — so a per-frame re-recorded command
  buffer costs a bounded window, not unbounded growth. Descriptor updates append (v1); per-binding
  replace-compaction is a later optimization if dset-heavy apps make journals fat.
- **TRANSIENT** (`vkQueueSubmit*`, waits, fence/semaphore ops, query readbacks, feedback ops):
  not retained. After quiesce there is no in-flight work to replay.
- **Special**: `vkAllocateMemory` also flags the object for content capture; `vkCreatePipelineCache`
  flags for `GetPipelineCacheData` at snapshot.

rutabaga-layer recording (libkrun): context create/destroy, `CREATE_BLOB`/unref (params + blob id),
`resource_map_blob`/unmap (GPA), `set_scanout` — same tombstone pruning, same sequence counter.

Cost when not snapshotting: a classification lookup per command + memcpy of retained spans.
Steady-state GNOME is GPU-quiet (probes: idle ≈ 0 submits); the retained set is bounded by live
objects, and destroy prunes. The existing GPUTRACE reporter grows journal-size / entry-count
counters so we can watch it on real workloads. Estimated journal for seated GNOME: a few MB
(dominated by 16 shader modules' SPIR-V and 770 dset updates).

## 6. Snapshot-time: quiesce, then capture

Order matters; all of this happens after vCPUs pause (existing M9 machinery) and before the RAM
dump is finalized:

1. **Drain the rings**: let ring threads consume until `cur == tail` for every ring.
2. **Retire all fences**: wait until the fence ledger reads `outstanding=0` (probe 2 gives us this
   for free) and `vkDeviceWaitIdle` per device returns.
3. **Capture memory contents**: for each live `VkDeviceMemory` — map (or use the existing mapping)
   and memcpy. On KK/Apple UMA the observed allocations are host-visible (`host-visible blob via
   vkMapMemory` throughout the worker logs); a probe asserts this at snapshot time. Non-host-visible
   memory (if KK ever reports it) is a phase-3 GPU-copy path; v1 fails closed to fresh-renderer
   restore and logs.
4. **Pipeline cache**: `vkGetPipelineCacheData` per live cache.
5. **Serialize**: journal + contents + pipeline caches into the snapshot file (§7).

The guest may be parked mid-`vn_relax` on a submission — that's fine: its command bytes are already
in the ring buffer blob (captured as content), and the recreated ring resumes at the same cursors,
consumes it, and advances seqno as if nothing happened.

## 7. File format

The GPU section is written and read by `third_party/libkrun/src/devices/src/virtio/gpu_snapshot.rs`,
whose version notes are the format's record. Each context's state is a list of parts that virglrs
names and libkrun does not interpret (`context_snapshot` in virglrs's `snapshot.rs`); a section
written before that, with one list per kind of part, is still read. The plan it started from:

```
[gpu section]
  presence byte (0 = no venus state; stock/2D guests pay nothing)
  host fingerprint: KK deviceUUID, driverVersion, virglrenderer patch level
  journal: entry count, then (seq, layer, object-key, len, bytes)*
  memory contents: count, then (memory object id, size, bytes)*      — zstd later
  pipeline caches: count, then (cache object id, len, bytes)*
```

The **host fingerprint fails the seamless path closed**: on restore, if KK's deviceUUID or driver
version differs from snapshot time (host OS update across the reboot), skip replay, restore
fresh-renderer, log why. The session restarts — today's behavior as the graceful floor.

## 8. Restore-time replay (before vCPUs resume)

1. Verify fingerprint; on mismatch → fresh-renderer fallback.
2. Initialize virglrenderer as today.
3. Walk the journal in sequence order:
   - rutabaga entries → recreate contexts, blobs (fresh host allocations), remap at the recorded
     GPAs, re-issue scanout binding;
   - wire entries → `vkr_context_submit_cmd()` on the recreated context.
   Memory contents are restored immediately after each `vkAllocateMemory`+map replays (so ring
   creates later in the journal read live control words from the blob).
4. Recreated rings sync `buffer.cur` to the restored tail and start their threads.
5. Resume vCPUs (existing 0072 transport re-arm runs as-is). The guest's parked submission is
   consumed; seqno advances; `vn_relax` wakes; **nobody aborts**.

**When replay runs (learned in P1, 2026-07-19): at the guest thaw's re-activation, not before
`gate.open()`.** The payload is *staged* on the device during `build_microvm` and the GPU worker
replays it when the guest's `DRIVER_OK` re-activates the device. Replaying before the vCPUs run
is doubly wrong: (a) the thaw resets the GPU (0072's bus fallback `reset → features → DRIVER_OK`),
and the host-side `reset_session`/`reset_session_state` would wipe the just-replayed world; (b) the
`GpuAddMapping` messages replay emits are serviced by a VMM thread that only starts *after*
`build_microvm` returns — a deadlock. At activation both hazards are gone, no queue command has
run yet, and the guest kernel is still mid-thaw so userspace can't touch mapped blobs before the
mappings are re-established. `replay_begin/end` run only for contexts that own a vkr wire journal
(the kernel's ctx 1 is virgl/none — no host venus state). On success the device journal adopts the
payload's op list (warm baseline for the next suspend); `reset_session` clears the journal.

Three more P1 lessons, each worth its scar:

- **Stale references are normal; context-FATAL must not be sticky during replay.** A retained
  `vkUpdateDescriptorSets` can reference an object destroyed pre-snapshot (its create was pruned);
  the lookup miss trips the context-wide FATAL and, left sticky, early-bails every later entry
  (one stale descriptor write killed 4k+ entries). The write is semantically droppable (dangling
  reference before, unwritten slot after — garbage-if-accessed either way): virgl clears the FATAL
  after a failed replay entry while `ctx->replaying`, libkrun counts it as a *recoverable* wire
  failure. Only structural rutabaga failures (context/blob/map) fail the replay. A seated GNOME
  snapshot replays with ~150–190 dropped stale entries out of ~4k.
- **`replay_begin` must poll: context creation is asynchronous.** The proxied create goes to the
  same-process render-server *thread*; the direct `limina_*` calls overtake it. libkrun retries
  `replay_begin` (1 ms × 2000) — each FFI call re-takes the renderer lock, letting the server in.
- **Pin the guest MAC across the restore.** The resumed guest keeps the NIC identity it read at
  boot, and gvproxy's config statically binds IP↔MAC — a fresh random MAC on the restore worker
  orphans the guest's cached one and the network never comes back (production restore keeps
  gvproxy alive across the worker swap; the L2 test pins `--net-mac` on both legs instead).

**P1 gate GREEN (2026-07-19):** `venus_session_preserved` passes — same boot_id, same gnome-shell
pid across suspend → snapshot → fresh-worker restore, zero new coredumps through the 35 s abort
window, and the gvproxy packet log showed a pre-suspend HTTPS connection *continuing* post-restore.

**First eyeball on a lived-in session (2026-07-19, F44 enhanced, user-driven apps): NOT ship-ready —
black window, and three concrete P2 work items.** The session core held (same boot_id, gnome-shell
same pid, zero coredumps, most of the world replayed), but:

1. **In-flight sync fd wedge (the black window).** gnome-shell resumed alive but wedged:
   `eu-stack` showed the main thread in `zink_flush → util_queue_fence` waiting on mesa's submit
   thread, which sat in `vn_GetSemaphoreFdKHR → vn_wsi_sync_wait → poll()` — a `sync_file` backed
   by a pre-suspend virtio-gpu fence that the new epoch never signals. The guest froze mid-frame;
   the fence's completion either raced the RAM dump or was never re-emitted. Fix shape: in
   `save_snapshot`, after the vCPUs park, wait (bounded) for the GPU **fence ledger** (0071 probe)
   to drain before `dump_ram` — the guest is frozen so no new submissions arrive, completions land
   in guest RAM/GIC before capture, and restored waiters see signaled fences. (The v4-era
   "worker-quiesce during the dump" open item, now with a body attached.)
2. **Descriptor-write journal bloat + stale storm.** A lived-in session retained **11,279** stale
   `vkUpdateDescriptorSets` entries (all referencing destroyed `VkImageView`s) vs ~150 on the idle
   test desktop. Recovery dropped them all correctly, but dset compaction (latest-wins per binding,
   deferred to P3) must move up to P2 — the journal is mostly garbage without it.
3. **Multi-context structural failure.** ctx 15 (a user-launched app) failed CREATE_BLOB res 144:
   `blob_id 51 is not a live VkDeviceMemory` — its backing alloc wasn't there despite the fence.
   The single-context L2 test never exercises this; needs a repro with `RUST_LOG=info` (the replay
   diagnostics are INFO-level and the default `warn` run captured nothing). Repro pair kept:
   `eyeball-m93.{raw,snap}` at the repo root (gitignored; ~49 GB — delete after P2).

**P2 progress (2026-07-19):** item 1 is FIXED — the worker drains the fence ledger to zero before
capture (libkrun 0075; `save_snapshot` reordered so GPU capture precedes the GIC save, letting
drain-time completion IRQs latch). The ~50% SSH-after-restore flake alongside it was a *double
suspend trigger* (the test's in-guest `systemctl suspend` + the bracket's button pulse; whichever
lands post-freeze replays on resume and re-suspends the restored guest unwakeable) — fixed with
`LIMINA_BRACKET_NO_BUTTON`. One open intermittent remains: run 12 resumed, then live ring traffic
hit `vn_cs_decoder_set_fatal` (ctx 3) ~1 s later → vn_relax abort → shell core. Run 13 (identical
build) was fully green, and its drop census (libkrun 0076: per-class histogram + cmd_type) showed
all 167 replay drops were **NOTED-class stale dset/bind writes** — the benign kind — with **zero
RING-class drops**, so the "dropped reply-position entry skews the ring" theory is unconfirmed.

**ROOT-CAUSED + FIXED (2026-07-19, libkrun 0077): the resumed guest raced the staged replay.**
Run 14's red log was decisive: the first *live* ring command after replay-complete was a genuine
`vkExecuteCommandStreamsMESA` (valid resource id, in-bounds offset/size — not framing garbage)
whose **nested stream** decoded as `vkCreateInstance` nonsense, i.e. the host read stale bytes
where the guest had just written its post-resume command stream. The staged replay runs
asynchronously at the thaw's DRIVER_OK re-activation while the vCPUs are already running; when
guest userspace thawed before the replay had re-established the blob GPA mappings, mesa's writes
landed in not-yet-remapped shmem and were lost. Fix: `Gpu::activate` blocks the guest's DRIVER_OK
write — a vCPU MMIO exit during `dpm_resume`, while guest userspace is still frozen — on a
`restore_done` condvar the worker flips after the staged replay completes (~360 ms observed;
120 s timeout escape hatch). Deadlock-free: the replay's `GpuAddMapping` messages are serviced by
the VMM worker thread, which needs nothing the blocked vCPU holds. Validated 5/5 green
(`venus-sess-loop.sh` runs 15–19) vs ~50% red before, barrier engaged every run.

**Eyeball item 2 FIXED (2026-07-19, virglrenderer 0036): the dset stale storm dies at record
time.** A `vkUpdateDescriptorSets` journal entry was keyed only by the touched set, so a
referenced view/sampler/buffer dying never pruned it — the 11k stale writes were entries whose
references died pre-snapshot. Now every referenced object is also a key; a NOTED entry dies with
its first dead key, which is behavior-equivalent to the replay-time drop (one dead reference
drops the whole entry there too). Run 20: NOTED drops 112–170 → **0**, total drops 700+ → 31
(all RECORDING-class `vkCmd*` stale refs — same treatment is possible later; much smaller storm,
still recoverable). Full HVF suite green on 0075+0076+0077.

**Eyeball item 3 FIXED (2026-07-19, virglrenderer 0037 + libkrun 0078): the ctx-15 structural
CREATE_BLOB failure was a pruned blob-backing allocation.** Root-caused with a new in-test
reproducer (`vkfdhold.py`, now part of the gate test): a cross-context dmabuf export whose
exporting memory is freed and dedicated buffer destroyed while the import keeps the resource
attached — Xwayland's window-buffer flow. Three prunes had to be tamed: (1) the guest's free of
an exported memory (pin + defer + retain the freeing command, which replays after the blob create
by seq order); (2) the destroy of the alloc's **dedicated** buffer/image (the pin covers the
closure — a surviving alloc entry is useless if its dedicated-info lookup fails at replay); and
(3) the exporter's **per-context detach**, which must NOT release the pin — the release belongs
to the **global** resource unref, driven by the libkrun rutabaga journal through the new
`limina_journal_unpin` FFI. Oracle lesson (runs 21–25): liveness checks must **use the parked
object** — a sleeping holder survives a partial replay, and fresh allocs beat on a healthy ring
while the parked import is broken; the honest heartbeat is a host round-trip naming the parked
memory (`vn_GetDeviceMemoryCommitment`). RED/GREEN: run 24 red on pre-pin virgl with the wild
signature; runs 30/31 green.

**The vkmark-on-resume crash FIXED (2026-07-20, virglrenderer 0040): the journal is now
transitively closed over create-argument references.** Dogfood crash, root-caused entirely from
the saved resume log (`spikes/m9-vkmark-resume-crash/RESULTS.md`): a destroyed object's prune
killed its create entry even when a retained CREATE still *referenced* the id in its wire args
— and the canonical case is legal, universal Vulkan: create shader modules → create pipeline →
destroy the modules (+ layout). At replay the pipeline's create failed its module lookups and
dropped (the histogram's exactly-2 "create" drops); once `replay_end` flipped FATAL back to
sticky, the first parked ring command referencing the guest-live pipeline killed the ring
thread, which set the guest-visible `VK_RING_STATUS_FATAL_BIT_MESA`, and vkmark abort()ed in
`vn_ring_submit_locked` the same second. (The FATAL arithmetic closed exactly: 3608 log lines =
3607 replay drops + the 1 lethal live failure. The drop mass — thousands of firefox/gnome-shell
recordings referencing destroyed buffers/images — is the benign flavor of the same non-closure.)
The fix generalizes eyeball-item-3's pin machinery to *every* CREATE: `vkr_cs_decoder_lookup_object`
notes each successful decode-time handle lookup on the TLS dispatch frame, the CREATE entry pins
those ids (dedup'd, self-creates skipped), the referenced object's destroy defers + retains as
before, and the pins drop when the CREATE entry dies (unpin-drained prunes run on an iterative
fire-worklist under the journal mutex — never recursive). Re-baselining is self-sustaining: the
replayed pipeline create re-pins during replay recording, so generation N+1 retains the same
closure. RED/GREEN: the gate test's new `vkpipeline.py` leg (live compute pipeline, module+layout
destroyed at create, heartbeating dispatches) SIGABRTs at the first post-restore beat on pre-fix
virgl and survives both restore generations post-fix (225 s green run, 2026-07-20).

**Operational lesson (2026-07-19): a snapshot is SINGLE-USE against its exact post-suspend
disk.** The `eyeball-m93` repro pair was destroyed by restoring the same snapshot twice: the
second resume wrote stale btrfs metadata over the disk the first resume had advanced (`parent
transid verify failed — wanted 196 found 206` → unbootable). M9.4's persisted
`Suspended{snapshot}` status must invalidate the snapshot on first resume (or restore onto a
copy-on-write clone).

Image layouts: after replay, images are in `UNDEFINED` while the guest believes otherwise. v1
transitions every replayed image to `GENERAL` after content restore (correct if conservative on
UMA/KK); v3 tracks last-known layout by watching barriers/renderpass final layouts at record time.

**P2 SHIPPED (2026-07-19, virglrenderer 0038 + libkrun 0079): full VkDeviceMemory content
capture.** Three premises were verified in source before writing a line, and each is
load-bearing:

1. **vn defers blob creation until `vkMapMemory`** (`vn_device_memory.c`: "By deferring bo
   creation until now"), so a never-mapped VkDeviceMemory is a plain host allocation — in
   neither the guest-RAM dump nor the P1 mapped-blob capture. Textures, render targets and
   non-staging buffers are exactly this class; it is why a P1 restore replayed the object
   graph but the pixels were garbage.
2. **KK advertises exactly ONE memory type** (`kk_physical_device.c`: HOST_VISIBLE |
   HOST_COHERENT | HOST_CACHED | DEVICE_LOCAL) — every allocation is host-mappable by
   construction; the design's "non-host-visible fails closed" branch is dead on KK.
3. **`kk_bo.c` maps the WHOLE placement heap** (a buffer at offset 0 spanning it, `bo->cpu =
   contents`), and `kk_image_plane_create_texture` places textures in that heap at bind
   offsets — so `vkMapMemory` bytes ARE the raw (tiled) texture storage, and a byte-copy
   restore is faithful on the same device+driver (the snapshot fingerprint's job).

Mechanism: `virgl_renderer_limina_memory_census(ctx)` returns (object id, allocation size)
pairs for every live **capturable** memory; read/write copy bytes through a
`vkMapMemory`/`vkUnmapMemory` round-trip. *Capturable* excludes (a) `exported && !mtl_shm`
map_ptr blobs — already host-mapped by the export (second map invalid) and captured by the
P1 blob path — and (b) imports (`VkImportMemoryResourceInfoMESA` → new `gkvm_res_imported`
flag, plus cross-context `imported_iosurface`) — they alias another storage, captured at its
source. The KK scanout host-pointer import of a memory's *own* dedicated image's IOSurface
stays capturable: that is how the framebuffer pixels survive. libkrun: payload v2 grows a
`memory_contents` (ctx, mem id, bytes) section; capture runs per venus context after its
journal export; restore writes after the context's wire drain (allocs exist) and **before**
`replay_end` (rings consume parked commands the moment they start).

RED/GREEN: `vkcontent.py` (now a gate-test client) stages a pattern in a never-mapped device
buffer via GPU copy, zeroes the staging blob, and copy-backs after restore — run 32 red
(1044480/1048576 bytes wrong: fresh zeroed heap), runs 33/34/36/37/38 green. Seated-desktop
capture: 22 memories / 117 MiB across 4 venus contexts; DRIVER_OK held ~330–400 ms total.

Deferred out of P2 deliberately: **pipeline-cache seeding** (perf-only — the pipelines
themselves are CREATE-class and replay; seeding only speeds the replay) and the **GENERAL
layout transition pass** (KK lowers to Metal where layouts are no-ops; five green runs and
the earlier eyeball showed no layout-class corruption — revisit if one does). Known-lost:
contents of a `private_bo` tiled image bound to venus host-pointer-imported memory (the
wgpu-only KK path) — the texture lives in a side heap the memory bytes don't alias.

**OPEN intermittent (run 35, 1-in-6): post-restore heartbeat stall.** The fd-hold beat due
*exactly at the snapshot quiesce* never completed after restore (holder alive, zero beats,
gnome-shell fine, replay clean — 32 recoverable drops). Candidate mechanism: §6's "drain
rings to `cur == tail`" step is **not implemented** (only the fence ledger drains), so a
ring command mid-execution at capture can tear across the ring/reply blobs. Unconfirmed —
the window ought to be µs-scale. The test now (a) gates the suspend on an advancing
heartbeat and (b) dumps `vkfdhold.out` + a guest `eu-stack` of the live holder on the next
stall, which will separate dead-ring (vn_relax spin) from lost-reply (poll/futex) from
innocent (nanosleep). P3 item. **UPDATE (same day): almost certainly the sync-epoch wedge
below** — a wedged ctx-3 ring thread blocks the context worker's proxy socket, and ALL
contexts' virtqueue traffic queues behind it on the one gpu worker thread; the L2 greens
were runs where mutter had no frame in flight at the freeze.

**P2.1 ROOT-CAUSED + FIXED (2026-07-19, virglrenderer 0039 + libkrun 0080): the windowed
black-screen wedge was pre-suspend-epoch SYNC-OBJECT state.** The headless L2 gate went
green while the real windowed eyeball stayed black — the pixel path only fails where
frames flow. Host thread sampling (`sample` of the live worker; lldb can't attach
non-interactively) told the whole story in three stacks: the gpu worker stuck in
`proxy_socket_receive_reply_internal ← CREATE_BLOB` (every context's control-queue traffic
queues behind ONE stuck proxy), the ctx-3 context worker stuck in
`vkr_dispatch_vkWaitRingSeqnoMESA → cond_wait` (guest wants head ≥ N; tail ≥ N but head
stalled), and the ctx-3 ring thread stuck INSIDE a consumed command:
`vkWaitSemaphoreResourceMESA → KK GetSemaphoreFdKHR → kk_timeline_wait →
MTLSharedEvent waitUntilSignaledValue` — waiting on a signal that belonged to the
pre-suspend epoch. Signal ops are queue submits (TRANSIENT, never journaled), so every
replayed VkFence/VkSemaphore is freshly-created while the resumed guest's belief (guest
RAM) is the quiesced pre-suspend epoch where everything had retired.

Fix: **sync fast-forward at restore, after the wire drain, before `replay_end`** (rings
consume immediately on start). vkr_fence/vkr_semaphore now carry their owning device
(+ `is_timeline` from `VkSemaphoreTypeCreateInfo`) captured at create;
`vkr_renderer_sync_export` captures fence signaled-status + timeline counter values
(opaque blob, payload v3 `sync_states` section); `vkr_renderer_sync_restore` re-applies
them — timelines via `vkSignalSemaphore`, captured-signaled fences and ALL binary
semaphores via empty queue submits (the submit's execution flips the underlying KK
timeline exactly like a real signal; every replayed binary is unsignaled so the extra
signal is valid) — then drains the queue so nothing races the thawing guest. Result:
desktop restores visually (user-confirmed; a WebGL demo's textures came back intact —
the P2 content capture proving itself end-to-end).

Two operational scars from the same session: (a) **never log on the venus hot path** — the
first wedge diagnostic logged every `wait_ring_seqno` entry, and that dispatch runs per
exported frame sync fd (`vn_create_sync_file`), ~424/s under a WebGL load → visible frame
stutter; the log now fires only after a wait blocks >500 ms (the wedge case it exists
for). (b) The **suspend-button pulse is latched by a suspended guest** — bracketing an
already-asleep guest without `LIMINA_BRACKET_NO_BUTTON` re-delivered the pulse at resume
and re-suspended the restored guest into an unwakeable sleep (run-11 class, reproduced
operationally). Known cosmetic follow-up: the guest cursor comes back as a small dot
(cursor plane/resource state is not journaled) — P3.

**P2.1 closed out (2026-07-20).** Full HVF suite green (32/32) on the final stack. A scripted
windowed re-measure (WebGL blobs demo launched into the seated session, suspend → restore)
retired the eyeball round's CPU/FPS observation: post-restore worker CPU matches the
pre-suspend baseline (62.6% avg vs ~67%), the demo animates at 50–60 fps with no present-cadence
gap over 3 s, and zero >500 ms ring-wait stalls logged — the stutter the eyeball round saw was
entirely the unconditional hot-path log, not a restore defect. Confirmed by human eyeball on
the committed stack: a fresh cold boot and a live suspend→restore cycle were both judged
smooth, with no stutter, FPS instability, or compositor hangs. The re-measure also flushed out a
real bracket bug, fixed RED-first (limina c3c9f22): the SIGTSTP suspend-bracket thread was
one-shot — after an aborted suspend (quiesce timeout or failed save) it died and every later
SIGTSTP was silently swallowed, so a VM whose first suspend failed could never be suspended
again. The bracket now loops and re-arms on both abort paths;
`l2_suspend_bracket_aborts_when_guest_cannot_quiesce` fires it twice and asserts one abort per
trigger.

## 9. Phasing

- **P0 — recording infrastructure.** Classification table, journal + tombstones in vkr, rutabaga
  recording in libkrun, GPUTRACE journal metrics. No behavior change. Validate: journal object
  census matches the probe-4 dump (`virgl_renderer_limina_dump_state`) on a seated desktop.
- **P1 — replay, no content capture.** Serialize the journal (v5 section), replay object graph +
  ring recreation on restore; memory contents garbage except ring blobs (P1 captures **blob
  resources only** — small, and they carry the ring cursors + parked commands). Success = the RED
  L2 test goes half-green: same gnome-shell PID, no vn_relax abort, session survives; visuals may
  glitch (stale textures redraw within frames on a compositor).
- **P2 — full content capture.** All VkDeviceMemory captured/restored; pipeline cache seeding.
  Success = visually clean seamless resume, eyeball-verified. This is the ship gate for M9.3.
- **P3 — hardening.** Ring drain-to-tail before capture + the run-35 heartbeat-stall
  intermittent (forensics armed in the gate test), layout tracking, journal compaction (dset
  replace semantics; RECORDING-class closure noting), zstd for contents, pipeline-cache
  seeding, `private_bo` tiled-image contents (wgpu path), multi-context/app-diversity soak
  (games, video players, Firefox), host-reboot L2 (restore from file with caches cleared /
  worker cold-started), and the upstream conversation (venus migration RFC with the
  classification table). (The "device-local GPU-copy path" is dead on KK — one memory type,
  all host-visible.)

## 10. Testing

- **The RED test exists in spirit already** and gets formalized as L2 `venus_session_preserved`:
  boot seated GNOME (enhanced image), record gnome-shell PID, inject gnome-calculator, snapshot,
  restore in a **fresh worker process**, assert: same boot_id, same gnome-shell PID, calculator
  alive, `coredumpctl` empty, GPUTRACE steady-state error counters zero. This is RED today (we
  watched it fail with a coredump).
- The fresh-worker-process requirement **is** the host-reboot simulation: nothing survives but the
  file. A periodic manual test does a literal host reboot between snapshot and restore.
- P0 gets a unit-level journal test (record a synthetic command stream, prune, assert retained
  set) and the census cross-check against the vkr state dump.
- Fallback path test: corrupt the fingerprint, assert fresh-renderer restore + session-restart
  behavior (never a wedge).

## 11. Risks / open questions

- **Layout tracking** (P3) is the known-hairy part; `GENERAL`-everything is the v1 answer and may
  cost performance until then.
- **KK memory model**: design assumes UMA host-visible allocations (all observations agree). The
  snapshot-time probe turns a wrong assumption into a clean fallback, not corruption.
- **Command-buffer replay fidelity**: buffers recorded pre-suspend and resubmitted post-restore
  must replay their recordings exactly; the Begin/Cmd*/End retention covers it, but interactions
  with pools (`vkResetCommandPool`) need care.
- **Cross-context/shm imports** (the 0032 SCM_RIGHTS path) and multi-context apps: P3 soak
  territory; the journal's total order should handle it, but it's unproven.
- **vrend (GL tier) contexts**: out of scope — tier-1 guests fall back to fresh-renderer restore
  (session restart), which is the documented degraded floor. venus is the enhanced tier and the
  M9.3 target.
- **Journal growth on churny apps** (games creating/destroying per-frame): tombstones bound live
  size, but record-side overhead needs the GPUTRACE metrics before we trust it everywhere.
