#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
# Copyright © 2026 Gustavo Noronha Silva
"""Make the A/V sync clips: one picture and one soundtrack, encoded as AV1, VP9 and H.264.

Every frame carries its number as a row of black and white cells, over a moving, detailed
background that is work to decode. A white patch flashes at each whole second, and at that instant a
50 ms beep starts, whose pitch says which second it is (modulo 8).

usage: clips.py <out dir> [--size 1920x1080] [--fps 60] [--secs 40] [--shift-ms 0]

--shift-ms moves the beeps later in the file: a clip that is out of sync by a known amount, to check
the measurement with.
"""
import argparse
import os
import subprocess
import wave

import numpy as np

RATE = 48000
CELLS = 16  # white, black, 12 bits of frame number (high first), 2 bits of check


def cells(n):
    bits = [(n >> (11 - i)) & 1 for i in range(12)]
    ones = sum(bits) + n // 7
    return [1, 0] + bits + [(ones >> 1) & 1, ones & 1]


def pitch(second):
    return 1000 + 250 * (second % 8)


def layout(w, h):
    """(cell size, left, top) of the row of cells, in the middle of the picture."""
    c = w // 32
    return c, (w - CELLS * c) // 2, h // 2 - c // 2


def soundtrack(path, secs, shift_ms):
    s = np.zeros(RATE * secs)
    for k in range(1, secs):
        at = k * RATE + round(shift_ms * RATE / 1000)
        t = np.arange(RATE // 20) / RATE
        beep = 0.5 * np.cos(2 * np.pi * pitch(k) * t) * np.minimum(1, (0.05 - t) / 0.005)
        s[at : at + len(beep)] = beep[: max(0, len(s) - at)]
    pcm = (np.repeat(s[:, None], 2, 1) * 32767).astype("<i2")
    with wave.open(path, "wb") as f:
        f.setnchannels(2)
        f.setsampwidth(2)
        f.setframerate(RATE)
        f.writeframes(pcm.tobytes())


def texture(h, w, seed, lo, hi):
    """Detail at several scales, tiling in both directions."""
    rng = np.random.default_rng(seed)
    out = np.zeros((h, w))
    for step, weight in ((4, 1.0), (16, 1.5), (64, 2.5)):
        out += weight * np.kron(rng.random((h // step, w // step)), np.ones((step, step)))
    out = (out - out.min()) / (out.max() - out.min())
    return (lo + out * (hi - lo)).astype(np.uint8)


def frames(w, h, fps, secs):
    side = 4096
    luma, over = texture(side, side, 1, 40, 200), texture(side, side, 2, 0, 50)
    cb, cr = texture(side, side, 3, 90, 166), texture(side, side, 4, 90, 166)
    luma, over, cb, cr = (np.tile(t, (2, 2)) for t in (luma, over, cb, cr))
    c, left, top = layout(w, h)
    for n in range(fps * secs):
        t = n / fps
        x, y = int(400 * t) % side, int(130 * t) % side
        u, v = int(90 * t) % side, int(260 * t) % side
        pic = luma[y : y + h, x : x + w] + over[v : v + h, u : u + w]
        pic[top - c : top + 2 * c, left - c : left + (CELLS + 1) * c] = 16
        for i, bit in enumerate(cells(n)):
            if bit:
                pic[top : top + c, left + i * c : left + (i + 1) * c] = 235
        flash = n >= fps and n % fps < max(2, fps // 15)
        pic[h // 2 + 3 * c : h // 2 + 7 * c, w // 2 - 4 * c : w // 2 + 4 * c] = 235 if flash else 16
        yield pic.tobytes()
        for plane in (cb, cr):
            yield plane[y // 2 : y // 2 + h // 2, x // 2 : x // 2 + w // 2].tobytes()


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("out")
    ap.add_argument("--size", default="1920x1080")
    ap.add_argument("--fps", type=int, default=60)
    ap.add_argument("--secs", type=int, default=40)
    ap.add_argument("--shift-ms", type=int, default=0)
    ap.add_argument("--codecs", default="av1,vp9,h264")
    a = ap.parse_args()
    w, h = map(int, a.size.split("x"))
    os.makedirs(a.out, exist_ok=True)
    name = f"{h}p{a.fps}" + (f"-late{a.shift_ms}" if a.shift_ms else "")
    wav = f"{a.out}/{name}.wav"
    soundtrack(wav, a.secs, a.shift_ms)
    rate = f"{round(w * h * a.fps * 0.08 / 1e6)}M"
    how = {
        "av1": ["-c:v", "libsvtav1", "-preset", "9", "-g", "240"],
        # Two layers of prediction and hidden frames, as a site's encodes have.
        "vp9": ["-c:v", "libvpx-vp9", "-deadline", "good", "-cpu-used", "5", "-row-mt", "1",
                "-tile-columns", "2", "-lag-in-frames", "19", "-auto-alt-ref", "1", "-g", "240"],
        "h264": ["-c:v", "libx264", "-preset", "veryfast", "-bf", "2", "-g", "240"],
    }
    cmd = ["ffmpeg", "-hide_banner", "-loglevel", "error", "-y",
           "-f", "rawvideo", "-pix_fmt", "yuv420p", "-s", a.size, "-r", str(a.fps), "-i", "-", "-i", wav]
    for codec in a.codecs.split(","):
        cmd += ["-map", "0:v", "-map", "1:a", *how[codec], "-b:v", rate,
                "-color_range", "tv", "-colorspace", "bt709", "-color_primaries", "bt709", "-color_trc", "bt709",
                "-c:a", "libopus", "-b:a", "128k",
                f"{a.out}/{name}-{codec}.{'mp4' if codec == 'h264' else 'webm'}"]
    p = subprocess.Popen(cmd, stdin=subprocess.PIPE)
    for chunk in frames(w, h, a.fps, a.secs):
        p.stdin.write(chunk)
    p.stdin.close()
    if p.wait():
        raise SystemExit("ffmpeg failed")


if __name__ == "__main__":
    main()
