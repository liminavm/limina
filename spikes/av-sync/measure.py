#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
# Copyright © 2026 Gustavo Noronha Silva
"""How far apart sound and picture are when a clip from clips.py plays, in milliseconds.

usage: measure.py file <clip>                     the clip itself, to know it is in sync
       measure.py run <capture dir> <tap file>    a playback: a `--mode video` frame capture and
                                                  the worker's LIMINA_SND_TAP
       ... --json                                 one line of JSON

Positive is sound late. The picture's time is when the window put the frame on its layer; it is on
glass one or two refreshes of the Mac's display later. The sound's time is when CoreAudio gives the
samples to the device plus the latency the device reports. Both are on one clock.
"""
import argparse
import json
import subprocess
import sys

import numpy as np

from clips import CELLS, cells, layout, pitch

HEADER = 9


def gray_frames(path, vf, w, h):
    cmd = ["ffmpeg", "-hide_banner", "-loglevel", "fatal", "-i", path, "-map", "0:v:0", "-vf", vf,
           "-fps_mode", "passthrough", "-f", "rawvideo", "-pix_fmt", "gray", "-"]
    p = subprocess.Popen(cmd, stdout=subprocess.PIPE)
    while len(b := p.stdout.read(w * h)) == w * h:
        yield np.frombuffer(b, np.uint8).reshape(h, w)
    if p.wait():
        raise SystemExit(f"ffmpeg could not read {path}")


def read_numbers(path):
    """The clip's frame number on each frame of `path`; None where the cells are not all there."""
    size = subprocess.check_output(["ffprobe", "-v", "error", "-select_streams", "v:0", "-show_entries",
                                    "stream=width,height", "-of", "csv=p=0", path], text=True)
    w, h = (int(x) for x in size.strip().split(",")[:2])
    # The clip fills the picture's width, whatever the bars above and below it.
    c, left, _ = layout(w, h)
    half = c // 4
    vf = f"crop={CELLS * c}:{2 * half}:{left}:{h // 2 - half}"
    out = []
    for f in gray_frames(path, vf, CELLS * c, 2 * half):
        level = f.reshape(2 * half, CELLS, c)[:, :, c // 4 : -(c // 4)].mean((0, 2))
        if level[0] - level[1] < 120:
            out.append(None)
            continue
        bits = [int(x > (level[0] + level[1]) / 2) for x in level]
        n = int("".join(map(str, bits[2:14])), 2)
        out.append(n if cells(n) == bits else None)
    return out


def beeps(s, rate):
    """[(sample the beep starts at, which second it is, modulo 8)]"""
    # Against the loudest beep: the guest's volume may be turned down.
    top = np.percentile(np.abs(s)[np.abs(s) > 0.00001], 99) if (np.abs(s) > 0.00001).any() else 1
    loud = np.abs(s) > 0.2 * top
    starts = np.flatnonzero(loud)
    if not len(starts):
        return []
    starts = starts[np.diff(starts, prepend=-rate) > rate // 5]
    found = []
    for at in starts:
        piece = s[at : at + rate // 25]
        if len(piece) < rate // 25:
            continue
        power = [abs(np.dot(piece, np.exp(-2j * np.pi * pitch(k) * np.arange(len(piece)) / rate)))
                 for k in range(8)]
        found.append((int(at), int(np.argmax(power))))
    return found


def of_file(path):
    rate = 48000
    raw = subprocess.check_output(["ffmpeg", "-loglevel", "error", "-i", path, "-map", "0:a", "-af",
                                   "aresample=async=1:first_pts=0", "-ac", "1", "-ar", str(rate), "-f", "f32le", "-"])
    pts = subprocess.check_output(["ffprobe", "-v", "error", "-select_streams", "v:0", "-show_entries",
                                   "frame=best_effort_timestamp_time", "-of", "csv=p=0", path], text=True)
    pts = [float(x.strip(",")) for x in pts.split()]
    shown = list(zip(pts, read_numbers(path)))
    heard = [(at / rate, k) for at, k in beeps(np.frombuffer(raw, "<f4"), rate)]
    return shown, heard, {}


def read_tap(path, keep=None):
    """The samples and the times of a tap. `path@N` starts at the first block after byte N."""
    path, _, start = path.partition("@")
    words = np.fromfile(path, "<u4", offset=int(start or 0) // 4 * 4)
    magic = int.from_bytes(b"STAP", "little")
    head = [i for i in np.flatnonzero(words == magic) if i + 1 < len(words) and words[i + 1] in (1, 2)]
    words = words[head[0] :] if head else words[:0]
    if keep:
        words.tofile(keep)
    samples, times, at, i, silent, lat = [], [], 0, 0, 0, set()
    while i + HEADER <= len(words) and words[i] == magic:
        ch, n, guest, latency = (int(x) for x in words[i + 1 : i + 5])
        play = int(words[i + 5]) | int(words[i + 6]) << 32
        if i + HEADER + ch * n > len(words):
            break
        s = words[i + HEADER : i + HEADER + ch * n].view("<f4").reshape(n, ch).mean(1)
        samples.append(s)
        times.append((at, play, latency))
        lat.add(latency)
        silent += n - guest
        at += n
        i += HEADER + ch * n
    if not samples:
        raise SystemExit(f"{path}: no sound was played")
    return np.concatenate(samples), times, silent, sorted(lat)


def of_run(capture, tap, keep=None):
    rate = 48000
    recs = [json.loads(l) for l in open(f"{capture}/frames.jsonl")]
    recs = [r for r in recs if r.get("file") and r.get("pts_ns") is not None]
    shown = []
    for file in sorted({r["file"] for r in recs}):
        mine = [r for r in recs if r["file"] == file]
        numbers = read_numbers(f"{capture}/{file}")
        if len(mine) != len(numbers):
            print(f"{file}: {len(mine)} records, {len(numbers)} frames", file=sys.stderr)
        shown += [(r["t_monotonic_raw_ns"] / 1e9, n) for r, n in zip(mine, numbers)]
    s, times, silent, lat = read_tap(tap, keep)
    starts = np.array([t[0] for t in times])
    heard = []
    for at, k in beeps(s, rate):
        first, play, latency = times[np.searchsorted(starts, at, "right") - 1]
        if play:
            heard.append((play / 1e9 + (at - first + latency) / rate, k))
    return shown, heard, {"device_latency_ms": [round(x / rate * 1000, 1) for x in lat]}


def compare(shown, heard, fps):
    # While the window opens, what is where the cells will be can pass for a number.
    usual = np.median([t - n / fps for t, n in shown if n is not None] or [0])
    first = {}
    for t, n in shown:
        if n is not None and abs(t - n / fps - usual) < 1.5:
            first.setdefault(n, t)
    # When the clip's zero was on screen, by each frame.
    zero = {n: t - n / fps for n, t in first.items()}
    rows = []
    for t, k in heard:
        # The second this beep is, by the picture around it.
        near = [n for n, at in first.items() if abs(at - t) < 2]
        if not near:
            continue
        guess = np.median([n / fps + (t - first[n]) for n in near])
        sec = min((s for s in range(1, 4096 // fps) if s % 8 == k), key=lambda s: abs(s - guess), default=None)
        if sec is None or abs(sec - guess) > 1.5:
            continue
        flash = next((first[n] for n in range(sec * fps, sec * fps + 3) if n in first), None)
        around = [z for n, z in zero.items() if abs(n - sec * fps) <= fps // 2]
        if flash is None or len(around) < fps // 4:
            continue
        rows.append({"second": sec, "flash_ms": (t - flash) * 1000,
                     "offset_ms": (t - sec - float(np.median(around))) * 1000,
                     "sound": t - sec, "picture": float(np.median(around))})
    return rows, first, zero


def spread(zeros):
    """10th to 90th percentile of when the clip's zero was, in ms."""
    return round(float(np.percentile(zeros, 90) - np.percentile(zeros, 10)) * 1000, 1) if zeros else None


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("what", choices=["file", "run"])
    ap.add_argument("paths", nargs="+")
    ap.add_argument("--fps", type=int, default=60)
    ap.add_argument("--json", action="store_true")
    ap.add_argument("--keep-tap", help="copy the part of the tap that was read here")
    ap.add_argument("--rows", action="store_true")
    a = ap.parse_args()
    shown, heard, extra = of_file(*a.paths) if a.what == "file" else of_run(*a.paths, a.keep_tap)
    rows, first, zero = compare(shown, heard, a.fps)
    if a.rows:
        for r in rows:
            print(f"{r['second']:4d}  {r['offset_ms']:7.1f}  flash {r['flash_ms']:7.1f}")
    if len(rows) < 2:
        raise SystemExit(f"nothing to compare: {len(first)} clip frames seen, {len(heard)} beeps heard")
    # A number misread now and then would not matter; mostly misread means the clip is not
    # filling the screen.
    whole = [n is not None for _, n in shown[len(shown) // 4 : -len(shown) // 4]]
    if np.mean(whole) < 0.9:
        raise SystemExit(f"only {np.mean(whole):.0%} of the frames shown carry a number: is it fullscreen?")
    off = np.array([r["offset_ms"] for r in rows])
    sec = np.array([r["second"] for r in rows])
    lo, hi = min(first), max(first)
    out = {
        "beeps": len(rows),
        "sound_late_ms": round(float(np.median(off)), 1),
        # Players take some seconds to settle.
        "first_8s": [round(float(f(off[sec <= 8])), 1) for f in (np.min, np.max)] if (sec <= 8).any() else None,
        "settled": [round(float(np.percentile(off[sec > 10], q)), 1) for q in (10, 50, 90)] if (sec > 10).any() else None,
        # How much each side strays from its own steady rate, seconds 11 on.
        "sound_wander_ms": spread([r["sound"] for r in rows if r["second"] > 10]),
        "picture_wander_ms": spread([r["picture"] for r in rows if r["second"] > 10]),
        "frames_missed": hi - lo + 1 - len(first),
        "of": hi - lo + 1,
        **extra,
    }
    print(json.dumps(out) if a.json else "\n".join(f"{k:18} {v}" for k, v in out.items()))


if __name__ == "__main__":
    main()
