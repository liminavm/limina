#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
# Copyright © 2026 Gustavo Noronha Silva
#
# What macOS does with writes to a volume that has run out of room (RESULTS.md). About 20 s, on a
# 200 MB volume of its own in a temporary folder, which is left for macOS to clear.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
work="$(mktemp -d)"
echo "working in $work"
mkdir "$work/mnt"
trap 'hdiutil detach -quiet -force "$work/mnt" 2>/dev/null || true' EXIT
cc -O1 "$here/write.c" -o "$work/write"
cc -O1 "$here/check.c" -o "$work/check"
hdiutil create -quiet -size 200m -fs APFS -volname limina-full -type SPARSE "$work/img"
attach() { hdiutil attach -quiet -nobrowse -mountpoint "$work/mnt" "$work/img.sparseimage"; }
attach
for run in "4096 0" "4096 64" "1048576 0"; do
  read -r size every <<<"$run"
  echo "== $size bytes a write, full sync every $every"
  dd if=/dev/urandom of="$work/mnt/ballast" bs=1m count=40 2>/dev/null
  "$work/write" "$work/mnt/disk" "$size" "$every" "$work/mnt/ballast"
  hdiutil detach -quiet "$work/mnt"
  attach
  "$work/check" "$work/mnt/disk" "$size"
done
