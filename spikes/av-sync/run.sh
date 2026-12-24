#!/bin/bash
# SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
# Copyright © 2026 Gustavo Noronha Silva
# Play one clip in a running VM and say how far apart sound and picture were.
# The VM's worker must have been started with LIMINA_SND_TAP=<tap file>.
# LIMINA names the build to ask, the one the VM runs (target/release/limina).
# usage: run.sh <vm: disk path or name> <ssh port> <tap file> <out dir> <player> <clip> hw|sw [secs]
set -u
cd "$(git -C "$(dirname "$0")" rev-parse --show-toplevel)" || exit 1
limina=${LIMINA:-target/release/limina}
vm=$1 port=$2 tap=$3 out=$4 player=$5 clip=$6 how=$7 secs=${8:-32}
[ -e "$out/cap" ] && { echo "$out already holds a run"; exit 1; }
mkdir -p "$out" || exit 1
g() { gtimeout --kill-after=5 30 ssh -p "$port" -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR claude@127.0.0.1 "$@"; }
fps=$(expr "$clip" : '[0-9]*p\([0-9]*\)')
from=$(stat -f %z "$tap" 2>/dev/null || echo 0)
"$limina" debug "$vm" capture start --mode video "$out/cap" > "$out/capture.log" 2>&1 || { /bin/cat "$out/capture.log"; exit 1; }
g "av-sync/guest.sh $player $clip $how"
sleep "$secs"
g "av-sync/guest.sh stop"
"$limina" debug "$vm" capture stop >> "$out/capture.log" 2>&1
g "cat av-sync/player.log* 2>/dev/null" > "$out/player.log"
sleep 1
line=$(python3 spikes/av-sync/measure.py run "$out/cap" "$tap@$from" --keep-tap "$out/tap.bin" --fps "$fps" --json 2>&1)
echo "$line" > "$out/result.json"
echo "$player $clip $how $line"
