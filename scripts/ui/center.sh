#!/bin/bash
# SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
#
# Open the control center from this tree's debug build, on a library of your choosing, with the
# host GPU environment the VMs it starts need, and with the test levers on:
#
#   scripts/ui/center.sh <library-dir> <capture-dir> [light|dark]
#
# The capture dir receives `<window title>.png` + `.json` about once a second
# (LIMINA_CENTER_CAPTURE); the appearance pins light or dark mode (LIMINA_APPEARANCE). VMs the
# center starts are its children's children and inherit all of it. It runs in the foreground:
# background it, and quit it with `kill <pid>` (running VMs survive the center, by design).
#
# Only one center runs per library (a second one shows the first and exits), so give each test
# its own library. docs/ui-test-plan.md is written against this script.
set -euo pipefail

if [ $# -lt 2 ]; then
  echo "usage: $0 <library-dir> <capture-dir> [light|dark]" >&2
  exit 2
fi
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
LIB="$1"
SHOTS="$2"
mkdir -p "$LIB" "$SHOTS"
# A previous center's pictures would read as this one's windows.
find "$SHOTS" -maxdepth 1 -type f \( -name '*.png' -o -name '*.json' \) -delete

[ -x "$ROOT/target/debug/limina" ] || { echo "no $ROOT/target/debug/limina: run cargo xtask build" >&2; exit 1; }
[ -f "$ROOT/target/firmware/efi.fd" ] || { echo "no firmware: run cargo xtask firmware" >&2; exit 1; }
"$ROOT/scripts/ensure-mesa-cs.sh" >/dev/null

ICD="$(ls /Volumes/mesa-cs/build-kk/src/kosmickrisp/vulkan/kosmickrisp_mesa_devenv_icd.*.json 2>/dev/null | sed -n 1p)"
[ -n "$ICD" ] || { echo "no KosmicKrisp ICD under /Volumes/mesa-cs/build-kk" >&2; exit 1; }
# The same host KK + zink-on-KK environment as spikes/venus-draw-probe/boot-enhanced-efi-kk.sh,
# which explains each line.
MESA_PREFIX=/Volumes/mesa-cs/zink-kk-prefix
mkdir -p "$MESA_PREFIX/vulkan-rpath"
ln -sf /opt/homebrew/lib/libvulkan.1.dylib "$MESA_PREFIX/vulkan-rpath/libvulkan.1.dylib"
export VK_ICD_FILENAMES="$ICD" VK_DRIVER_FILES="$ICD"
export DYLD_FALLBACK_LIBRARY_PATH="$MESA_PREFIX/lib:$ROOT/third_party/epoxy-egl-prefix/lib:/opt/homebrew/lib"
export DYLD_LIBRARY_PATH="$MESA_PREFIX/vulkan-rpath"
export MESA_LOADER_DRIVER_OVERRIDE=zink GALLIUM_DRIVER=zink LIBGL_DRIVERS_PATH="$MESA_PREFIX/lib"
export EGL_PLATFORM=surfaceless

export LIMINA_VM_LIBRARY="$LIB"
export LIMINA_FIRMWARE="$ROOT/target/firmware/efi.fd"
export LIMINA_CENTER_CAPTURE="$SHOTS"
[ -n "${3:-}" ] && export LIMINA_APPEARANCE="$3"
export RUST_LOG="${RUST_LOG:-warn,limina=info,krun::vmm=info,krun_devices=info}"
exec "$ROOT/target/debug/limina" center
