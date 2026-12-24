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

## Not measured

- **Hardware AV1**: this Mac has no decoder for it (M3 and later).
- Chromium with hardware decode: its runs asked for it and used the software decoder.
- A display's own delay, Bluetooth, and the same clips played by macOS itself.

## Found on the way

- Firefox shows 60 fps VP9 at about 40: 28 to 32 % of the frames never reach the screen at 1080p60 with
  hardware decode. Chromium, in software, shows all of them.
- mpv with `--hwdec=vaapi --vo=gpu --gpu-api=opengl` freezes on its first frames, 3 of 3: virglrs
  refuses `Transfer3d: the format has more than one plane and cannot be transferred as one`.
- Showtime (GStreamer) shows a green picture with hardware decode.
