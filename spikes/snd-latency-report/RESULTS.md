# What virtio-snd never told the guest

`devlatency.swift` prints the CoreAudio output latency that sits *downstream of our render
callback* — the part of the audio path the guest cannot infer for itself.

## The gap

The guest driver feeds `virtio_snd_pcm_status.latency_bytes` straight into `runtime->delay`
(`sound/virtio/virtio_pcm_msg.c`, in every kernel since 5.13), and that is what
`snd_pcm_delay` — and so PipeWire, and so every player's A/V sync — is built on. The device
wrote `latency_bytes: 0` in every status word, so `runtime->delay` was pinned at zero and
applications believed audio was audible the instant CoreAudio's callback consumed it.

Frames still in our SPSC ring or the virtqueue are **not** part of this figure. A tx
descriptor is completed only once the callback has consumed its frames, so the guest's own
`appl_ptr - hw_ptr` already covers them; counting them again would double the delay.

## Measured

MacBook Pro (M1 Max, macOS 26.5), built-in speakers, 48 kHz, 2026-09-03:

| term | frames |
| --- | --- |
| device latency (`kAudioDevicePropertyLatency`) | 70 |
| stream latency (`kAudioStreamPropertyLatency`) | 690 |
| safety offset | 74 |
| IO buffer | 512 |
| **total** | **1346 (28.0 ms)** |

The stream term dominates and is not folded into the device term — query both.

Bluetooth output is the case that hurts: the link latency lands in the same device property
and runs to a couple of hundred milliseconds. Reported as zero, it is a lipsync error the
user sees as sound trailing the lips.

## It reaches ALSA and stops there

Reporting `latency_bytes` is necessary but, on a PipeWire guest, not sufficient. Measured on
F44 (PipeWire 1.6.2) with `paplay --latency-msec=50`, the two arms selected by
`LIMINA_SND_ZERO_LATENCY=1`:

| device reports | ALSA `delay` − (appl−hw) | app-visible `pa_stream_get_latency` |
| --- | --- | --- |
| 1346 frames | 1346 | 78 190 µs |
| 0 (old behaviour) | 0 | 78 267 µs |

The kernel side moves by exactly the reported amount. The figure an application sees does not
move at all — 77 µs against the 28 000 µs it should have gained.

The drop is in PipeWire's ALSA sink, not in its PulseAudio compatibility layer: the sink node's
`Latency` param reads 512 frames — its own period — in **both** arms, so the device's
`snd_pcm_delay` component is never folded into the graph latency. Clients that call
`snd_pcm_delay` directly do see it; anything going through PipeWire does not.

So a player on a stock PipeWire guest still schedules video against an audio clock that is short
by the whole device latency. Closing that needs a guest-side change, and the two-tier guarantee
says a stock guest must keep working without one.

## Oracle

In the guest, while audio plays:

```
grep -E '^delay|^hw_ptr|^appl_ptr' /proc/asound/card0/pcm0p/sub0/status
```

`delay - (appl_ptr - hw_ptr)` is the frames the device claims to hold. It must equal the
figure the worker logs as `snd: host output latency N frames`. It was 0 on every sample
before the fix and 1346 on every sample after.

## PipeWire never asks for it

`alsa-pcm.c` calls `snd_pcm_avail` and never `snd_pcm_delay`, for every ALSA card, in 1.6.11 and on
master (2026-12-24). PulseAudio did ask, and its function for it (`pa_alsa_safe_delay`) is still in
PipeWire's tree with no caller. Bluetooth sinks of the guest's own and the JACK tunnel do count the
device's delay; FireWire gets an estimate.

## Holding completions back instead does not work

`hold-completions.patch` completes each tx buffer one output delay late, so that `hw_ptr` is what is
heard and the delay sits in the queue PipeWire does count. Measured 2026-12-24, PipeWire 1.6.12:

| held | Firefox: sound late, settled | silence | Chromium: silence |
|---|---|---|---|
| nothing | 42 ms | 0 % | 0 % |
| 28 ms (the speakers) | 9 ms | 0 % | 4.7 %, 116 gaps in 29 s |
| 187 ms (a headset) | none to measure | 60 % | 72 % |

PipeWire keeps its queue at a fixed fill, a period or two; what the device holds comes out of that.
The guest driver's whole buffer is 8192 frames, 171 ms, less than the headset's delay.

## What carries it

`pipewire-driver-delay.patch` (against master `3181412573`) adds the driver's figure to the sink's
latency. `limina-agent-session` copies it into the sink's `ProcessLatency` where PipeWire does not.
WH-1000XM5 on an M4 Pro, 197 ms by macOS, 1080p30 VP9, sound late once settled, 2026-12-24:

| | Firefox | Chromium |
|---|---|---|
| neither | 204 ms | 179 ms |
| the session agent (PipeWire 1.6.11) | -8, 14 | -10 |
| the patch on 1.6.12 | -6, 5 | 18 |

On master itself, without a session manager (WirePlumber 0.5.19 finds no usable format for the card
there, patched or not): 0 ms without the patch, 28.04 with it, 0 with `api.alsa.driver-delay = false`,
for a driver delay of 1346 frames. Upstream's 80 tests pass.

Nobody had reported it (searched 2026-12-24). Closest: #4785 (FireWire, answered with an estimate),
and !3101, where the maintainer asks that `clock.delay` "includes the internal device delay".
