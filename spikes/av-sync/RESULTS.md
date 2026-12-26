# How far apart sound and picture are when a guest plays a video

`clips.py` makes clips whose every frame carries its number and whose beeps start exactly on whole
seconds; `run.sh` plays one in a running VM and `measure.py` says how far apart the two came out.
The picture's time is the frame capture's (`limina debug <vm> capture start --mode video`), the
sound's is the render callback's (`LIMINA_SND_TAP=<file>` in the VM's environment, off by default)
plus the latency CoreAudio reports. **Positive is sound late.**

```sh
spikes/av-sync/clips.py <dir> --fps 30
# boot with LIMINA_SND_TAP=<tap> and a release build; copy guest.sh and the clips to ~/av-sync
spikes/av-sync/run.sh <disk or name> <ssh port> <tap> <out dir> firefox 1080p30-vp9.webm hw 29
```

What the number leaves out: a frame is timed when the window puts it on its layer, and is on glass
one or two refreshes later (16 to 33 ms at 60 Hz, not measured). What a person perceives is that
much *less* late than the figures below. A 240 fps video of the screen would settle it.

## Checks on the tool

- The clips themselves decode to 0.0 ms in all three codecs.
- A clip with its beeps 100 ms late reads 100 to 120 ms later than the unshifted one, whose own runs differ by 20.
- The capture is not what costs frames: 41 presented a second with images off, 39 with them on.

## Measured

2026-12-24, M1 Max, built-in speakers, enhanced F45 (PipeWire 1.6.11, Mesa 26.2.7), release build,
1080p clips fullscreen on a 2560x1440 window. `settled` is the median from second 11 on.

| player | clip | decoder | first 8 s, worst | settled | runs |
|---|---|---|---|---|---|
| Firefox 160 | VP9 30 fps | hardware | 107 to 113 | 37 to 43 | 3 |
| Firefox 160 | VP9 30 fps | software | 106 | 43 | 1 |
| Firefox 160 | AV1 30 fps | software | 106 to 113 | 39 to 42 | 3 |
| Firefox 160 | H.264 30 fps | software | 43 | 30 | 1 |
| Firefox 160 | VP9 60 fps | hardware | 101 to 108 | 37 to 39 | 2 |
| Chromium 159 | VP9 30 fps | software | 24 to 48 | -7 to 8 | 4 |
| Chromium 159 | AV1 30 fps | software | 22 to 46 | -20 to 7 | 3 |
| Chromium 159 | VP9 60 fps | software | 33 to 38 | -17 to 3 | 2 |
| mpv 0.41 | VP9 30 fps | software | 24 to 25 | 17 | 3 |

- **The sound does not move.** Beeps leave for the device within 0.2 ms of their schedule over two
  minutes. All of the wander is in when the player shows the picture.
- **The codec and the decoder make no difference in Firefox** that these runs can see.
- **Firefox is the outlier**, about 40 ms late where Chromium is around zero, and it starts every
  playback worse: up to 113 ms late at seconds 4 to 6, settled by second 10 or so.
- Chromium's offset is a sawtooth: it moves by 45 ms over some 35 s and jumps back. It stays bounded.
- PipeWire hiding the device's latency (28 ms here, `spikes/snd-latency-report/`) is common to every
  player, so it does not explain the difference between them.
- In one run of Firefox out of 14 the sound stopped for 96 ms; the picture then ran 155 ms ahead
  of it and took about six seconds to come back.

## With hardware AV1, and over Bluetooth

2026-12-24, M4 Pro, macOS 27.2, the same guest. Settled offset in ms, 30 s a run.

| output | graphics | player | VP9 | AV1 |
|---|---|---|---|---|
| speakers | virgl, hardware decode | Firefox, 1080p30 | 36, 38, 39 | 32, 39, 37 |
| speakers | virgl, hardware decode | Firefox, 1080p60 | 32, 34 | 31, 30 |
| speakers | Metal transport, software decode | Firefox, 1080p60 | 33, 41 | 43, 45 |
| speakers | Metal transport, software decode | Firefox, 2160p60 | 41 | 27 |
| WH-1000XM5 | Metal transport | Firefox, 1080p30 | 207, 203 | 207 |
| WH-1000XM5 | Metal transport | Chromium, 1080p30 | 179 | |
| WH-1000XM5, guest told of 187 ms | Metal transport | Firefox, 1080p30 | 25 | 21 |
| WH-1000XM5, guest told of 187 ms | Metal transport | Chromium, 1080p30 | 3 | |

- **A Bluetooth headset is the large error**, and it is the headset's own delay: macOS reports 187 ms,
  and nothing in the guest above ALSA knows of it (`spikes/snd-latency-report/`).
- **Telling PipeWire removes it for every player**: `pw-cli set-param <sink> ProcessLatency
  "{ ns = 186700000 }"`, while running, no restart.
- AV1 and VP9 do not differ in sync, hardware or software.
- **On the Metal transport Firefox decodes in software.** It opens the VA driver, its import of the
  decoded planes fails (`zink: couldn't allocate memory: heap=0 size=<Y plane>`), and it falls back.
  Its decoding process then takes 1.5 cores for AV1 at 2160p60 and 1 for VP9, against 0.05 with
  hardware. Disabling Firefox's decoder sandbox changes nothing.

## Why Firefox is late

Firefox shows the picture by `pa_stream_get_time`, so its own idea of what is audible can be read in
the guest (`bpftrace` on libpulse) and held against the tap on one clock. Measured 2026-12-24 over
four plays of the 30 fps VP9 clip:

- **The picture follows that call**, a steady 20 ms behind it, through everything below.
- **The call starts wrong.** What the server reports stays 45 to 65 ms ahead of what is heard, and the
  call on top of it climbs to 126 to 135 ms ahead at second 5 and is back by second 10. That climb is
  libpulse's own smoothing of the server's figures (`PA_STREAM_INTERPOLATE_TIMING`), and it is the
  whole of Firefox's bad start.
- **The steady 45 to 65 ms** is latency the guest is not told of. Every player gets it, and Chromium's
  picture is still level with its sound, so taking it out of the server's figure would move the others too.
- The guest hands sound over in steps of 43 ms, and the climb goes with them. Steps of 21 ms take it
  away and the sound stays whole (next section). At 11 ms the sound broke up in both runs.

## Audio steps of 21 ms, and telling the guest the output's delay

Measured 2026-12-25, speakers, Firefox 160 with the 30 fps VP9 clip, hardware decode, PipeWire 1.6.12,
arms interleaved. "Helper" is `limina-agent-session` telling PipeWire the 28 ms the host's output takes;
the step is `pw-metadata -n settings 0 clock.max-quantum <n>`. Ranges are over the runs.

| helper | step | latest sound, first 8 s | settled | runs |
|---|---|---|---|---|
| off | 2048 (43 ms) | 109 to 115 | 37 to 44 | 4 |
| off | 1024 (21 ms) | 46 to 48, once 100 | 23 to 26 | 4 |
| on | 2048 | 62 to 88 | 6 to 15 | 7 |
| on | 1024 | 13 to 18 | -11 to 1 | 4 |

- **No sound was lost** at either step. With all six vCPUs busy, one run of two at 21 ms had one gap,
  0.03 % of the play, and one of the two started 177 ms late; at 43 ms neither had a gap.
- At 21 ms with the helper the start errs the other way, sound 13 to 20 ms early at worst, once 56.
- **Chromium already plays in 21 ms steps**, so the setting changes nothing for it. With the helper on
  its sound settles 27 to 47 ms early (4 runs); without it, it was level.
- Clear the guest's `/tmp` between runs: `guest.sh` leaves a browser profile each time, and a full
  `/tmp` reads as "no sound was played".

## A guest without our tools

A setting reaches a stock guest with nothing installed in it: systemd takes `tmpfiles.extra` as a
credential from an SMBIOS string and writes the files before anyone logs in. Measured 2026-12-25 and
2026-12-26 on clones of the F45 stock image (enforcing, PipeWire 1.6.11), built-in speakers, Firefox
as above, 3 runs each:

| the strings set | latest sound, first 8 s | settled |
|---|---|---|
| nothing | 104 to 110 | 39 to 43 |
| the 21 ms step | 38 to 46 | 21 to 23 |
| the delay (`latency.internal.ns`, a WirePlumber rule on the sink) | 71 to 75 | 13 to 16 |
| the delay and the 21 ms step | 1 to 15 | -7 to -9 |

No sound was lost. The first play after a boot has one early beep (54 to 120 ms) and drops 40 to 60
frames, with or without the strings.

**Managed VMs set the step** (`crates/limina/src/guest_sound.rs`, `hardware.snd_short_steps`), and not
the delay:

- **The delay is the one at boot.** Going to a headset leaves it wrong, and `limina-agent-session`
  yields to a sink whose latency is already set, so the rule must not outlive the tools' arrival.
- **The step cannot be set by the device.** PipeWire caps it at half the guest's buffer, which the
  driver sizes from its own 160 ms and the format; ours is already the smallest format we offer.
- **It lives in `/run`.** PipeWire reads no configuration there, but the user's systemd reads
  drop-ins from `/run/systemd/user`, and one can lower the live setting as PipeWire starts.
- It needs systemd in the guest and an EFI boot. No PCR changes with it.

## Not measured

- Chromium with hardware decode: its runs asked for it and used the software decoder.
- A display's own delay, and the same clips played by macOS itself.

## Found on the way

- Firefox shows 60 fps VP9 at about 40: 28 to 32 % of the frames never reach the screen at 1080p60 with
  hardware decode. Chromium, in software, shows all of them.
- mpv with `--hwdec=vaapi --vo=gpu --gpu-api=opengl` freezes on its first frames, 3 of 3: virglrs
  refuses `Transfer3d: the format has more than one plane and cannot be transferred as one`.
- Showtime (GStreamer) shows a green picture with hardware decode.
