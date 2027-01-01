#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
# Copyright © 2026 Gustavo Noronha Silva

# Assemble a self-contained Limina.app.
#
# Bundles the entire host venus/GL dylib closure into Contents/Frameworks, relocated
# to @rpath so it resolves relative to the app (no /Volumes/mesa-cs, no third_party
# prefixes, no Homebrew). Generates a relative-path KosmicKrisp ICD, copies the
# firmware, writes Info.plist, codesigns inside-out (hardened runtime + secure timestamp) with an
# Apple Development identity from
# the keychain (keeps TCC grants stable across redeploys; ad-hoc only by explicit
# opt-in — LIMINA_SIGN_IDENTITY="-" or LIMINA_ALLOW_ADHOC=1 — otherwise abort). The
# supervisor sets the
# remaining bundle-relative venus env (VK_ICD_FILENAMES + the zink-on-KK Mesa selectors)
# when it detects it's running from the bundle — see crates/limina/src/venus_env.rs.
#
# Always produces target/Limina.dmg alongside the bundle — the shareable container, and
# the thing notarization would staple a ticket to.
#
# Usage: scripts/build-app.sh [release|debug]
#
# LIMINA_RELEASE_BUILD=1 in the environment marks a build for release: its processes log at
# `warn` unless RUST_LOG says otherwise. Every other build, dogfood included, logs at `info`.
#
# DEFAULT IS RELEASE: the .app is the deployable artifact, and a debug default once
# shipped a debug build to the dogfood Mac (2026-07-20) — debug assertions + unoptimized
# lz4 made suspend/resume look 5-10x slower than the product actually is. Pass `debug`
# explicitly only when you need a debuggable bundle.
set -euo pipefail
cd "$(dirname "$0")/.."
ROOT="$(pwd)"
PROFILE="${1:-release}"

APP="$ROOT/target/Limina.app"
MACOS="$APP/Contents/MacOS"
FW="$APP/Contents/Frameworks"
RES="$APP/Contents/Resources"

CARGO_FLAGS=()
[ "$PROFILE" = "release" ] && CARGO_FLAGS=(--release)

# ---- dev source locations (the things we vendor into the bundle) -----------------
# The renderer is virglrs, a Rust crate compiled into the worker: there is no dylib to
# choose, to bundle, or to get wrong. Its own dependencies (Mesa's libEGL, the Vulkan
# loader) are in the worker's link closure and are bundled with it below.
KK_BUILD="${LIMINA_KK_BUILD:-/Volumes/mesa-cs/build-kk/src/kosmickrisp/vulkan}"
# LIMINA_ZINK_LIB bundles another zink-on-KK prefix's lib dir. Build with MESA_PREFIX set to the
# same prefix, so the worker links that prefix's libEGL too: the bundle takes Mesa from both.
ZINK="${LIMINA_ZINK_LIB:-/Volumes/mesa-cs/zink-kk-prefix/lib}"
KK_DRIVER="$KK_BUILD/libvulkan_kosmickrisp.dylib"
# dlopen'd-by-env roots (not in the worker's link closure). The gallium dylib joins the
# list below, AFTER ensure-mesa-cs mounts the volume — its leaf name carries the Mesa
# version (26.2.0 → 26.3.0 at the 2026-08-05 MTL4 rebase broke a name hardcoded here).
DLOPEN_ROOTS=(
  "$KK_DRIVER"
  "$ZINK/libEGL.dylib"
  "$ZINK/libGLESv2.dylib"
)
FIRMWARE="$ROOT/target/firmware/efi.fd"

# KK/zink live on a case-sensitive sparse image whose mount macOS drops on reboot.
. "$ROOT/scripts/ensure-mesa-cs.sh"

# Resolve the versioned gallium dylib now that the volume is mounted. Exactly one may
# exist: a stale second copy silently shipped is the same provenance trap the KK
# tripwire below guards against.
ZINK_GALLIUM=("$ZINK"/libgallium-*-devel.dylib)
if [ "${#ZINK_GALLIUM[@]}" -ne 1 ] || [ ! -e "${ZINK_GALLIUM[0]}" ]; then
  echo "expected exactly ONE $ZINK/libgallium-*-devel.dylib, found: ${ZINK_GALLIUM[*]}" >&2
  echo "(rebuild zink-on-KK into the prefix, or prune stale versions from it)" >&2
  exit 1
fi
DLOPEN_ROOTS+=("${ZINK_GALLIUM[0]}")

for f in "$KK_DRIVER" "${DLOPEN_ROOTS[@]}" "$FIRMWARE"; do
  [ -e "$f" ] || { echo "MISSING required input: $f" >&2; echo "(build KK/zink on the mesa-cs volume, or the firmware with scripts/build-firmware.sh)" >&2; exit 1; }
done

# The firmware is built only when asked for, so target/ can hold one from another Cardea
# revision, or an edk2 build from before Cardea. Its recorded revision must be the pin's; a
# build of the pin with local changes says "(modified)" and ships, like a dirty tree does.
# shellcheck source=scripts/lib/manifest.sh
. "$ROOT/scripts/lib/manifest.sh"
FIRMWARE_REV="$(cat "$FIRMWARE.rev" 2>/dev/null || true)"
if [ "${FIRMWARE_REV%% *}" != "$(pin_build_rev cardea)" ]; then
  echo "target/firmware/efi.fd was built from ${FIRMWARE_REV:-an unrecorded rev}, not the Cardea pin" \
       "$(pin_build_rev cardea): rebuild it with scripts/build-firmware.sh" >&2
  exit 1
fi

# ---- KK provenance tripwire (2026-07-29): a bundle silently shipped whatever ------
#      dylib sat in build-kk — once with a day of uncommitted instrumentation,
#      once with the 0017 threaded submit before its fence fix existed
#      (early-signaling fences → dogfood tearing). Print what we ship, and
#      refuse known-bad combinations.
kk_git="$(strings "$KK_DRIVER" | grep -m1 'git-' || true)"
echo "KK driver: $KK_DRIVER"
echo "KK version: ${kk_git:-<no git stamp>}"
# 0017 threaded submit is deployable ONLY together with the 0018 recycled-fence
# fix (validated 2026-07-30: bridge test, crossmark hashes, drawstorm, suite,
# seated eyeball). 0018's LIMINA_KK_SYNCTRACE gate is the marker: a dylib with
# SUBMIT_THREAD but no SYNCTRACE is the exact build that tore on dogfood.
if strings "$KK_DRIVER" | grep -q "LIMINA_KK_SUBMIT_THREAD" &&
   ! strings "$KK_DRIVER" | grep -q "LIMINA_KK_SYNCTRACE"; then
  echo "REFUSING to bundle: KK dylib carries kk 0017 threaded submit WITHOUT the kk 0018" >&2
  echo "recycled-fence fix (no LIMINA_KK_SYNCTRACE marker) — that exact build caused the" >&2
  echo "2026-07-29 dogfood tearing. Rebuild KK at or past the 0018 commit." >&2
  exit 1
fi
if strings "$KK_DRIVER" | grep -qE "LIMINA_KK_DRAWPROBE|KKTRACE"; then
  echo "REFUSING to bundle: KK dylib carries debug instrumentation (LIMINA_KK_DRAWPROBE/KKTRACE)." >&2
  exit 1
fi
# Asserts must be compiled OUT of EVERY shipped Mesa dylib (2026-08-07). Mesa's common
# Vulkan runtime and KK together carry ~820 assert()s, and zink adds its own on state a
# guest's GL stream drives; an assert anywhere in that stack SIGABRTs the worker, so a guest
# app's own bug kills the whole VM. Five such incidents so far (see the
# limina-kk-empty-clear-rect memory) — the fifth was zink's
# `assert(!pStencilAttachment || stencilAttachmentFormat)` in begin_rendering, which is why
# this covers the gallium/EGL roots and not just KK: guarding one dylib of a stack proves
# nothing about the others, and the one left unguarded is the one that shipped asserts.
# The build option is `-Db_ndebug=true` on EVERY build dir (keep buildtype=debugoptimized:
# -O2 and -g stay, so crash reports still symbolicate). This is a TRIPWIRE, not the fix —
# invalid guest input is rejected at the vkr trust boundary; asserts-off is the backstop for
# the ones we have not found yet. It lives here because the option is meson state on the
# sparse image, NOT anything this repo pins: a fresh `meson setup` silently restores asserts,
# and nothing else would notice.
for f in "${DLOPEN_ROOTS[@]}"; do
  nm -u "$f" 2>/dev/null | grep -q "assert_rtn" || continue
  echo "REFUSING to bundle: $(basename "$f") still references __assert_rtn — it was built" >&2
  echo "with asserts ON, so any guest can abort the worker and take the VM down. Rebuild the" >&2
  echo "build dir that produced it with asserts off, e.g.:" >&2
  echo "  meson configure /Volumes/mesa-cs/build-kk -Db_ndebug=true && ninja -C /Volumes/mesa-cs/build-kk" >&2
  echo "  meson configure /Volumes/mesa-cs/build-zink-kk -Db_ndebug=true &&" >&2
  echo "    ninja -C /Volumes/mesa-cs/build-zink-kk && meson install -C /Volumes/mesa-cs/build-zink-kk" >&2
  exit 1
done

# ---- signing identity (resolved FIRST so a locked keychain fails in seconds, ------
#      not after the whole build) ---------------------------------------------------
# Prefer a REAL identity over ad-hoc: TCC pins an ad-hoc app's Accessibility grant to
# the build's CDHash, so key-combo capture silently breaks on EVERY redeploy (System
# Settings keeps showing the checkbox ON). With an identity we additionally pin the
# app's designated requirement to identifier+team (subject.OU) instead of codesign's
# default leaf-CN pin, so grants also survive certificate reissue.
# LIMINA_SIGN_IDENTITY overrides autodetection; set it to "-" to force ad-hoc.
# Ad-hoc is NEVER a silent fallback: without an explicit "-" (or LIMINA_ALLOW_ADHOC=1)
# a missing/unusable identity ABORTS the build — a warning that scrolls past has
# already shipped an undeployable bundle once.
SIGN_ID="${LIMINA_SIGN_IDENTITY:-}"
if [ -z "$SIGN_ID" ]; then
  SIGN_ID="$(security find-identity -v -p codesigning 2>/dev/null \
             | sed -n 's/.*\([0-9A-F]\{40\}\) "Apple Development.*/\1/p' | head -1)"
fi
if [ -n "$SIGN_ID" ] && [ "$SIGN_ID" != "-" ]; then
  # Probe the identity before committing to it: keychain signing is context-dependent —
  # the usual failure is a LOCKED login keychain in this security session (fresh ssh
  # logins start locked; sessions descending from an unlocked one — GUI login, a
  # long-lived mux server — keep working). Session type alone doesn't matter: a
  # Background session with the keychain unlocked signs fine (verified 2026-07-27).
  PROBE="$(mktemp)" && cp /bin/ls "$PROBE"
  if ! codesign -s "$SIGN_ID" --force "$PROBE" >/dev/null 2>&1; then
    echo "==> WARNING: identity '$SIGN_ID' found but UNUSABLE from this shell —" >&2
    echo "    most likely the login keychain is LOCKED in this session. Try:" >&2
    echo "      security unlock-keychain ~/Library/Keychains/login.keychain-db" >&2
    echo "    (key-ACL denial is the rarer cause; see security set-key-partition-list)." >&2
    SIGN_ID=""
  else
    # Read the team (cert subject.OU) off the probe now — the worker signature needs
    # the team-pinned DR, and computing it here avoids a chicken-and-egg re-sign of
    # the sealed bundle.
    TEAM="$(codesign -dvv "$PROBE" 2>&1 | sed -n 's/^TeamIdentifier=//p')"
  fi
  rm -f "$PROBE"
fi

# The team-pinned designated requirement, shared by the app AND the worker so both satisfy
# the same TCC grants (see the codesign section below). Empty when signing ad-hoc.
DR=""
if [ "$SIGN_ID" != "-" ] && [ -n "${TEAM:-}" ] && [ "$TEAM" != "not set" ]; then
  DR="designated => identifier \"eti.noronha.limina\" and anchor apple generic and certificate leaf[subject.OU] = \"$TEAM\""
fi
if [ -z "$SIGN_ID" ]; then
  if [ "${LIMINA_ALLOW_ADHOC:-0}" != "1" ]; then
    echo "==> ERROR: no usable signing identity, refusing to build an AD-HOC bundle." >&2
    echo "    Ad-hoc TCC grants pin to the CDHash, so key-combo capture (and the mic" >&2
    echo "    grant) break on EVERY redeploy — an ad-hoc bundle must never reach the" >&2
    echo "    dogfood Mac. Fix the identity (unlock the keychain, or Xcode → Settings →" >&2
    echo "    Accounts → Manage Certificates), or explicitly opt in to ad-hoc with" >&2
    echo "    LIMINA_ALLOW_ADHOC=1 (or LIMINA_SIGN_IDENTITY='-')." >&2
    exit 1
  fi
  SIGN_ID="-"
  echo "==> WARNING: signing AD-HOC (LIMINA_ALLOW_ADHOC=1). The Accessibility grant" >&2
  echo "    (key-combo capture) will break on every redeploy (TCC pins the CDHash)." >&2
  echo "    DO NOT deploy this bundle to the dogfood Mac." >&2
fi

# Hardened runtime + a secure timestamp on every signature. Both are prerequisites for
# notarization (Apple rejects an un-hardened or un-timestamped upload), and the hardened
# runtime is what the worker's entitlements are written against: it already carries
# `allow-dyld-environment-variables` and `disable-library-validation`, the two the bundled
# venus/zink stack needs (the supervisor sets VK_ICD_FILENAMES + the Mesa selectors, and
# the dylibs under Frameworks are signed by us, not by the loading binary's team).
#
# --timestamp contacts Apple's timestamp server, so signing now needs NETWORK. Offline
# (or when the service is down) it fails the whole build; LIMINA_NO_TIMESTAMP=1 drops it
# for a local iteration, at the cost of a bundle that cannot be notarized.
# Ad-hoc signatures take neither: they cannot be timestamped, and an ad-hoc bundle is a
# dev-only opt-in that is never notarized anyway.
TS=(--timestamp)
[ "${LIMINA_NO_TIMESTAMP:-0}" = "1" ] && TS=(--timestamp=none)
[ "$SIGN_ID" = "-" ] && TS=()
HARDEN=(${TS[@]+"${TS[@]}"} --options runtime)
[ "$SIGN_ID" = "-" ] && HARDEN=()

echo "==> building limina + limina-vmm + limina-gpu-host + limina-netd + limina-encoder ($PROFILE)"
# Stamp the bundle with the moment it was cut (the About menu shows it). Without this the
# date would be whenever crates/limina/build.rs last happened to rerun, which on an
# incremental tree can be days stale; the env var is a rerun-if-env-changed input, so a
# new value re-bakes it.
export LIMINA_BUILD_STAMP="$(date -u '+%Y-%m-%d %H:%M UTC')"
# virglrs's build script runs its generators through a bare `python3` that must import mako and
# yaml; `cargo xtask build` puts the repo venv first on PATH for that, and so must this build.
[ -d "$ROOT/third_party/venv-mesa/bin" ] && export PATH="$ROOT/third_party/venv-mesa/bin:$PATH"
cargo build ${CARGO_FLAGS[@]+"${CARGO_FLAGS[@]}"} -p limina -p limina-vmm -p limina-gpu-host -p limina-netd -p limina-encoder

echo "==> assembling $APP"
rm -rf "$APP"
mkdir -p "$MACOS" "$FW" "$RES/vulkan"
cp "$ROOT/target/$PROFILE/limina" "$MACOS/limina"
cp "$ROOT/target/$PROFILE/limina-vmm" "$MACOS/limina-vmm"
# The worker starts the native-context transport's GPU host from its own directory.
cp "$ROOT/target/$PROFILE/limina-gpu-host" "$MACOS/limina-gpu-host"
# ...and the user-mode NAT its NIC falls back on.
cp "$ROOT/target/$PROFILE/limina-netd" "$MACOS/limina-netd"
# ...and the video encoder's own process, which launchd runs for it.
cp "$ROOT/target/$PROFILE/limina-encoder" "$MACOS/limina-encoder"

# ---- recursive dylib bundler -----------------------------------------------------
# Copy a dylib into Frameworks, set its id to @rpath/<leaf>, then for every non-system
# dependency: resolve it on disk, recurse, and rewrite the reference to @rpath/<leaf>.
bundle_dylib() {
  local src="$1" leaf
  leaf="$(basename "$src")"
  # Dedup (and break dependency cycles) by presence in Frameworks: we copy first,
  # then process, so a re-entry for an in-progress lib short-circuits here.
  [ -e "$FW/$leaf" ] && return
  cp -f "$src" "$FW/$leaf"
  chmod u+w "$FW/$leaf"
  install_name_tool -id "@rpath/$leaf" "$FW/$leaf"
  # @loader_path lets @rpath/<sibling> resolve within Frameworks.
  install_name_tool -add_rpath "@loader_path" "$FW/$leaf" 2>/dev/null || true

  local dep deppath depleaf
  while read -r dep; do
    case "$dep" in
      ""|/usr/lib/*|/System/*) continue ;;
      @rpath/*|@loader_path/*|@executable_path/*) continue ;;
    esac
    deppath="$dep"
    # Homebrew opt/ symlinks and friends resolve straight through.
    [ -e "$deppath" ] || { echo "  WARN unresolved dep $dep (of $leaf)"; continue; }
    depleaf="$(basename "$dep")"
    bundle_dylib "$deppath"
    install_name_tool -change "$dep" "@rpath/$depleaf" "$FW/$leaf"
  done < <(otool -L "$FW/$leaf" | tail -n +2 | awk '{print $1}')
}

echo "==> bundling dylib closure into Frameworks"
for r in "${DLOPEN_ROOTS[@]}"; do bundle_dylib "$r"; done

# The M14 FIDO Secure-Enclave shim: the supervisor links liblimina_sep.dylib (built by
# crates/limina/build.rs into its OUT_DIR). Dev/test bakes an rpath to that OUT_DIR; in the
# bundle we ship the dylib in Frameworks and add the Frameworks rpath to the supervisor
# below. Its Swift-runtime deps live in /usr/lib/swift (an rpath build.rs already baked).
# Cargo up to 1.98 lays out build-script outputs as build/<pkg>-<hash>/out, later releases as
# build/<pkg>/<hash>/out: look in both. `|| true`: under pipefail a pattern that matches nothing
# fails the pipeline, which would end the script before the warning below can say so.
SEP_DYLIB="$(ls -t "$ROOT"/target/$PROFILE/build/limina-*/out/liblimina_sep.dylib \
  "$ROOT"/target/$PROFILE/build/limina/*/out/liblimina_sep.dylib 2>/dev/null | head -1 || true)"
if [ -n "$SEP_DYLIB" ] && [ -e "$SEP_DYLIB" ]; then
  bundle_dylib "$SEP_DYLIB"
else
  echo "==> WARNING: liblimina_sep.dylib not found under target/$PROFILE/build — FIDO/Touch ID" >&2
  echo "    will fail to load in the bundle. Did 'cargo build --release -p limina' run?" >&2
fi

# ---- relocate the supervisor's SEP-dylib link ------------------------------------
# The supervisor links @rpath/liblimina_sep.dylib (install_name set by build.rs). Add the
# Frameworks rpath so it resolves inside the bundle (the OUT_DIR rpath build.rs baked points
# at the build tree, absent on a user's Mac — harmless, dyld just tries the next rpath).
echo "==> adding Frameworks rpath to the supervisor (FIDO SEP dylib)"
install_name_tool -add_rpath "@loader_path/../Frameworks" "$MACOS/limina"
# Drop the dev-only OUT_DIR rpath build.rs baked (points into target/.../build/); it exists
# on THIS machine so dyld would resolve the SEP dylib from the build tree, not the bundle.
# Removing it makes the .app truly self-contained (Frameworks + /usr/lib/swift only).
otool -l "$MACOS/limina" | awk '/LC_RPATH/{g=1;next} g&&/ path /{print $2;g=0}' | while read -r rp; do
  case "$rp" in
    */target/*/build/*) install_name_tool -delete_rpath "$rp" "$MACOS/limina" || true ;;
  esac
done

# ---- relocate the worker binary's own links --------------------------------------
echo "==> relocating limina-vmm links to @rpath"
install_name_tool -add_rpath "@loader_path/../Frameworks" "$MACOS/limina-vmm"
while read -r dep; do
  case "$dep" in
    ""|/usr/lib/*|/System/*|@*) continue ;;
  esac
  depleaf="$(basename "$dep")"
  # The worker links the renderer's dependencies itself (virglrs is compiled into it), so its
  # own closure is the root: bundle what is not already there rather than skipping it, or the
  # app ships a binary pointing at this machine's absolute paths.
  [ -e "$FW/$depleaf" ] || { [ -e "$dep" ] || { echo "  WARN unresolved dep $dep (of limina-vmm)"; continue; }; bundle_dylib "$dep"; }
  install_name_tool -change "$dep" "@rpath/$depleaf" "$MACOS/limina-vmm"
done < <(otool -L "$MACOS/limina-vmm" | tail -n +2 | awk '{print $1}')

# ---- relative KosmicKrisp ICD ----------------------------------------------------
echo "==> writing relative KK ICD"
cat > "$RES/vulkan/kosmickrisp_icd.json" <<'JSON'
{
    "ICD": {
        "api_version": "1.4.358",
        "library_path": "../../Frameworks/libvulkan_kosmickrisp.dylib"
    },
    "file_format_version": "1.0.1"
}
JSON

# ---- firmware (Cardea) -----------------------------------------------------------
cp "$FIRMWARE" "$RES/efi.fd"

# ---- app icon (source + prep tool in assets/icon/) --------------------------------
cp "$ROOT/assets/icon/Limina.icns" "$RES/Limina.icns"

# ---- third-party notices ---------------------------------------------------------
# What About → Licenses shows. Generated now, from the bundle as assembled: the run refuses a
# Frameworks library or executable no entry in assets/third-party/components.toml claims,
# since bundle_dylib above pulls in whatever the link closure names, attributed or not.
echo "==> writing third-party notices"
python3 "$ROOT/scripts/gen-third-party-notices.py" --out "$RES/THIRD-PARTY-NOTICES.txt" \
  --check-bundle "$APP" || { echo "REFUSING to bundle: third-party notices incomplete (above)" >&2; exit 1; }

# ---- parking-lot name ------------------------------------------------------------
# The name this bundle will be parked under, stamped into Resources so the running app can say
# which dmg it is (the identity's `limina_bundle`; crates/limina/src/bundle_id.rs reads it). It
# has to be written now: the signature below seals Resources, and the dmg that gets the name is
# only made after that. park-bundle.sh reserves it atomically, so two concurrent builds never
# stamp the same one. A build that dies before its bundle is sealed gives the name back; once
# sealed, the name is spent whatever happens to the dmg, so no other bundle can ever carry it.
# Not fatal: without a reservation the bundle says `unparked` and is parked under a fresh name.
PARK_NAME="$("$ROOT/scripts/park-bundle.sh" --reserve)" || PARK_NAME=""
if [ -n "$PARK_NAME" ]; then
  printf '%s\n' "$PARK_NAME" > "$RES/bundle-id"
  echo "==> parking-lot name: $PARK_NAME"
  release_park_name() { [ -z "$PARK_NAME" ] || "$ROOT/scripts/park-bundle.sh" --release "$PARK_NAME"; }
  trap release_park_name EXIT
else
  echo "==> WARNING: could not reserve a parking-lot name; this bundle will report limina_bundle=unparked" >&2
fi

# ---- Info.plist ------------------------------------------------------------------
cat > "$APP/Contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>Limina</string>
  <key>CFBundleDisplayName</key><string>Limina</string>
  <key>CFBundleIdentifier</key><string>eti.noronha.limina</string>
  <key>CFBundleExecutable</key><string>limina</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleVersion</key><string>0.1.0</string>
  <key>CFBundleShortVersionString</key><string>0.1.0</string>
  <key>LSMinimumSystemVersion</key><string>26.0</string>
  <key>LSArchitecturePriority</key><array><string>arm64</string></array>
  <key>NSHighResolutionCapable</key><true/>
  <!-- FALSE, and deliberately present rather than omitted.
       "Set the value of the key to true to always run your app in compatibility mode, and set
       it to false to never run your app in compatibility mode." Compatibility mode is the
       system "changing the active area of the display to avoid the camera housing", and it is
       activated "when an app that requires it places a window behind the camera housing" —
       which is exactly what `[display] notch = "extend"` does. Omitting the key leaves that
       decision to a Finder Get Info checkbox we do not control; false removes the checkbox and
       guarantees the strip is never masked out from under us.
       It is NOT a fullscreen lever, whatever the name suggests. Setting it true gives a
       fullscreen window a frame covering the whole panel and zeroes safeAreaInsets while the
       compositor masks the strip regardless — no pixels gained, and the only signal that would
       have said so destroyed. Reaching the strip needs a window that is not a Space; Apple says
       the same thing from the other direction ("the system automatically positions the window's
       contents within the safe area" when you use toggleFullScreen:, NSScreen.safeAreaInsets).
       Measured four ways on two Macs: spikes/notch-fullscreen/RESULTS.md, round 2. -->
  <key>NSPrefersDisplaySafeAreaCompatibilityMode</key><false/>
  <key>CFBundleIconFile</key><string>Limina</string>
  <!-- Mic capture (opt-in `--mic` / `[hardware] mic`): the guest's virtio-snd input
       stream records the host microphone via CoreAudio. macOS gates that behind the
       mic TCC prompt, which only appears from an app-bundle (LaunchServices) context —
       this usage string is what the prompt shows. The worker inherits the grant as the
       app's child (responsible process). No prompt unless a guest actually opens the
       capture stream. -->
  <key>NSMicrophoneUsageDescription</key><string>Limina lets a virtual machine capture your microphone when you enable mic sharing for it.</string>
  <!-- .liminavm bundles: a package (the directory shows as one Finder item) owned
       by Limina; opening one routes to application:openURLs: in the control
       center, which starts the VM. -->
  <key>CFBundleDocumentTypes</key>
  <array>
    <dict>
      <key>CFBundleTypeName</key><string>Limina Virtual Machine</string>
      <key>LSItemContentTypes</key><array><string>eti.noronha.limina.vm</string></array>
      <key>CFBundleTypeRole</key><string>Editor</string>
      <key>CFBundleTypeIconFile</key><string>Limina</string>
      <key>LSHandlerRank</key><string>Owner</string>
      <key>LSTypeIsPackage</key><true/>
    </dict>
  </array>
  <key>UTExportedTypeDeclarations</key>
  <array>
    <dict>
      <key>UTTypeIdentifier</key><string>eti.noronha.limina.vm</string>
      <key>UTTypeDescription</key><string>Limina Virtual Machine</string>
      <key>UTTypeConformsTo</key>
      <array>
        <string>com.apple.package</string>
        <string>public.data</string>
      </array>
      <key>UTTypeTagSpecification</key>
      <dict>
        <key>public.filename-extension</key><array><string>liminavm</string></array>
      </dict>
    </dict>
  </array>
</dict>
</plist>
PLIST

# ---- codesign inside-out ----------------------------------------------------------
# $SIGN_ID and $DR were resolved (and the identity probed) at the top of the script,
# before the build — see "signing identity" up there for the TCC rationale.
echo "==> codesigning as '$SIGN_ID' (dylibs → worker → supervisor → app)"
find "$FW" -type f -name '*.dylib' -exec codesign -s "$SIGN_ID" ${TS[@]+"${TS[@]}"} --force {} \;
# The worker (limina-vmm), not the app main, is the process that opens CoreAudio for `--mic`.
# TCC records the mic grant under the responsible app (eti.noronha.limina) but validates the
# ACCESSING binary against the grant's csreq (identifier "eti.noronha.limina" + team OU), so
# the worker must sign with the app's identifier and the same team-pinned DR — otherwise its
# `.vmm` identity fails the csreq and CoreAudio delivers silence despite an allowed grant.
if [ -n "$DR" ]; then
  codesign -s "$SIGN_ID" ${HARDEN[@]+"${HARDEN[@]}"} --force -i "eti.noronha.limina" -r="$DR" \
    --entitlements "$ROOT/crates/limina-vmm/hvf-entitlements.plist" "$MACOS/limina-vmm"
else
  codesign -s "$SIGN_ID" ${HARDEN[@]+"${HARDEN[@]}"} --force \
    --entitlements "$ROOT/crates/limina-vmm/hvf-entitlements.plist" "$MACOS/limina-vmm"
fi
codesign -s "$SIGN_ID" ${HARDEN[@]+"${HARDEN[@]}"} --force "$MACOS/limina-gpu-host"
codesign -s "$SIGN_ID" ${HARDEN[@]+"${HARDEN[@]}"} --force "$MACOS/limina-netd"
codesign -s "$SIGN_ID" ${HARDEN[@]+"${HARDEN[@]}"} --force "$MACOS/limina-encoder"
codesign -s "$SIGN_ID" ${HARDEN[@]+"${HARDEN[@]}"} --force "$MACOS/limina"
# Seal the app (outer) LAST, after the nested worker is in its final form, with the same
# team-pinned DR so the app grant (Accessibility, etc.) also survives rebuilds/cert reissue.
if [ -n "$DR" ]; then
  codesign -s "$SIGN_ID" ${HARDEN[@]+"${HARDEN[@]}"} --force -r="$DR" "$APP"
  echo "    designated requirement pinned to team $TEAM (app + worker; TCC grants incl. mic reach the worker and survive rebuilds)"
else
  codesign -s "$SIGN_ID" ${HARDEN[@]+"${HARDEN[@]}"} --force "$APP"
fi
# Sealed with its name: from here the name belongs to this bundle (see "parking-lot name").
trap - EXIT

# ---- disk image ------------------------------------------------------------------
# The .dmg is the shareable form: a plain tarball/zip of a .app round-trips through
# whatever the recipient's unarchiver does to symlinks and xattrs, and a broken symlink
# inside Frameworks breaks the seal — an image is a byte-exact copy of the bundle. It is
# built unconditionally so the deployable artifact and its container never drift apart,
# and signed too (Gatekeeper evaluates the container the user actually double-clicks, and
# notarization staples its ticket to the image).
#
# It opens as the usual install window: the app beside an Applications link, to drag one onto
# the other. The window's size and the icons' places are Finder's `.DS_Store`, laid out once in
# Finder and kept as `assets/dmg/DS_Store` (it names the icons by file name and holds no path),
# so a build needs no Finder scripting.
DMG="$ROOT/target/Limina.dmg"
STAGE="$ROOT/target/dmg-stage"
echo "==> packaging $DMG"
rm -rf "$STAGE"
mkdir -p "$STAGE"
cp -cR "$APP" "$STAGE/"
ln -s /Applications "$STAGE/Applications"
cp "$ROOT/assets/dmg/DS_Store" "$STAGE/.DS_Store"
rm -f "$DMG"
hdiutil create -volname Limina -srcfolder "$STAGE" -format UDZO -fs HFS+ -ov -quiet "$DMG"
rm -rf "$STAGE"
if [ "$SIGN_ID" != "-" ]; then
  codesign -s "$SIGN_ID" ${TS[@]+"${TS[@]}"} --force "$DMG"
fi

# ---- parking lot -----------------------------------------------------------------
# Park the image with its provenance. This is here rather than left to whoever runs the build
# because a bundle without an index entry is worse than no bundle: the lot looks complete and
# is not, and the one moment the revisions are knowable has passed. Never fatal — a failure to
# record provenance must not destroy a build that succeeded.
"$ROOT/scripts/park-bundle.sh" "$DMG" "$PROFILE" "$PARK_NAME" "$APP" || echo "WARNING: could not park $DMG" >&2

echo "==> done: $APP"
du -sh "$APP" | awk '{print "    bundle size: " $1}'
echo "    dmg:         $(du -sh "$DMG" | awk '{print $1}')  $DMG"
echo "    verify venus link:"
otool -L "$MACOS/limina-vmm" | grep -iE 'virgl|epoxy|vulkan' | sed 's/^/      /'
