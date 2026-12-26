#!/bin/bash
# SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
# Copyright © 2026 Gustavo Noronha Silva

# Deliver a guest-tools payload to enhanced-tier images, one after another, with the REAL
# installer — the step CLAUDE.md mandates after any guest component changes ("refresh the
# deliverables AND the enhanced images").
#
#   scripts/provision/deliver-payload.sh payload/limina-guest-tools-f44-r15.tar.zst \
#       Fedora-Workstation-44.enhanced.test.raw Fedora-Workstation-44.enhanced.raw ...
#
# Per image, in place:
#   1. refuse if a live limina-vmm has the image open (other sessions run VMs on this host);
#   2. CoW backup `<image>.bak-pre-<rev>.raw` (`<rev>` from the payload's `-rNN` suffix; skipped
#      when it already exists; LIMINA_DELIVER_BACKUP=0 skips it);
#   3. boot the image through the default vehicle (EFI + venus, `boot-enhanced-efi-kk.sh`) and wait
#      for sshd with `scripts/wait-guest-ssh.sh` — the one readiness oracle;
#   4. scp the tarball into the guest's home, extract, run `install-enhanced.sh` (its log lands in
#      LIMINA_DELIVER_LOGDIR, default /tmp);
#   5. verify the installed `limina-agent` / `limina-agent-session` and the PipeWire setting are
#      byte-for-byte the payload's (sha256 on both ends); that the GPU drivers are the payload's (/opt/limina/<wire>/MESA_REV),
#      the distro's mesa serves /usr (no `.limina` mesa RPM, no driver-selection environment file)
#      and the 16k kernel's virtio-gpu module is DKMS's; and print the installer's kernel-default
#      lines — when the permanent default is not the payload's 16k kernel, the image still OWES a
#      trial boot (an EFI boot to the desktop auto-promotes it; see docs/images.md);
#   6. clean poweroff, wait for the supervisor to exit, next image.
#
# Env: LIMINA_GUEST_USER (default claude — the images' autologin user with NOPASSWD sudo),
# LIMINA_DELIVER_SSH_TIMEOUT (seconds to wait for sshd, default 420), plus everything the boot
# vehicle honours (LIMINA_CPUS, LIMINA_RAM_MIB, ...).
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

PAYLOAD="${1:?usage: deliver-payload.sh <payload.tar.zst> <image.raw>...}"
shift
[ "$#" -ge 1 ] || { echo "usage: deliver-payload.sh <payload.tar.zst> <image.raw>..." >&2; exit 2; }
[ -f "$PAYLOAD" ] || { echo "no such payload: $PAYLOAD" >&2; exit 2; }
for img in "$@"; do [ -f "$img" ] || { echo "no such image: $img" >&2; exit 2; }; done

USER_="${LIMINA_GUEST_USER:-claude}"
LOGDIR="${LIMINA_DELIVER_LOGDIR:-/tmp}"
SSH_TIMEOUT="${LIMINA_DELIVER_SSH_TIMEOUT:-420}"
TARBALL="$(basename "$PAYLOAD")"
# `limina-guest-tools-f44-r15.tar.zst` -> `r15`; anything else -> the tarball's stem.
REV="$(printf '%s' "$TARBALL" | sed -nE 's/.*-(r[0-9]+)\.tar\.zst$/\1/p')"
[ -n "$REV" ] || REV="${TARBALL%.tar.zst}"
SSH_OPTS=(-o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR)

# The payload's own agent binaries, hashed on the host: the verification reference.
payload_sha() { tar --zstd -xOf "$PAYLOAD" "limina-guest-tools/$1" | shasum -a 256 | cut -d' ' -f1; }
WANT_AGENT="$(payload_sha limina-agent)"
WANT_SESSION="$(payload_sha limina-agent-session)"
# Payloads before r56 have no PipeWire setting.
WANT_PIPEWIRE=""
if tar --zstd -tf "$PAYLOAD" | grep -x 'limina-guest-tools/pipewire-limina.conf' >/dev/null; then
  WANT_PIPEWIRE="$(payload_sha pipewire-limina.conf)"
fi
# The GPU drivers' trees, each by the Mesa it was built from.
WANT_DRIVERS="$(tar --zstd -tf "$PAYLOAD" | sed -nE 's|^limina-guest-tools/limina-gpu-drivers/drivers/opt/limina/([0-9]+)/MESA_REV$|\1|p')"
[ -n "$WANT_DRIVERS" ] || { echo "no GPU drivers in $PAYLOAD" >&2; exit 2; }
echo "payload $TARBALL ($REV): limina-agent ${WANT_AGENT:0:12}… limina-agent-session ${WANT_SESSION:0:12}…"

deliver() {
  local img="$1" base name log boot port ilog
  base="${img%.raw}"; name="$(basename "$base")"
  log="/tmp/limina-worker-$name.log"
  ilog="$LOGDIR/limina-deliver-$name-$REV.install.log"
  echo "=== $img  $(date '+%F %T')"

  # Never touch an image a running VM has open — match on the disk path, which is unique per run.
  if pgrep -f "limina-vmm.*$(basename "$img")" >/dev/null; then
    echo "!!! a live limina-vmm has $img open — refusing (ps: $(pgrep -f "limina-vmm.*$(basename "$img")" | tr '\n' ' '))" >&2
    return 1
  fi

  if [ "${LIMINA_DELIVER_BACKUP:-1}" != "0" ]; then
    if [ -e "$base.bak-pre-$REV.raw" ]; then
      echo "backup $base.bak-pre-$REV.raw already exists; keeping it"
    else
      cp -c "$img" "$base.bak-pre-$REV.raw"
      echo "backup: $base.bak-pre-$REV.raw"
    fi
  fi

  # Start from an empty worker log. wait-guest-ssh reads the LAST `guest SSH forward ready`
  # line in it, and the boot vehicle truncates the log only once it is well under way -- so a
  # line left by the previous delivery of this same image names a port that some OTHER VM may
  # be answering on right now. That is the wrong-VM trap: the r21 run installed into a poke
  # clone that happened to hold the stale port while the real guest sat untouched.
  rm -f "$log"
  LIMINA_DISK="$img" LIMINA_BOOT_LOG="$log" spikes/venus-draw-probe/boot-enhanced-efi-kk.sh \
    >"$LOGDIR/limina-deliver-$name-$REV.boot.log" 2>&1 &
  boot=$!
  port="$(scripts/wait-guest-ssh.sh "$log" "$SSH_TIMEOUT" "$boot")" || true
  if [ -z "$port" ]; then
    # Carrying on with an empty port does not merely fail the install: every ssh
    # below dies with `Bad port ''`, INCLUDING the poweroff, so `wait "$boot"`
    # never returns and the whole run hangs with the guest still up.
    echo "!!! no SSH port for $img (see $log) — abandoning this image" >&2
    kill "$boot" 2>/dev/null || true
    wait "$boot" 2>/dev/null || true
    return 1
  fi
  echo "guest up: ssh -p $port $USER_@127.0.0.1 (worker log $log)"

  scp -P "$port" "${SSH_OPTS[@]}" "$PAYLOAD" "$USER_@127.0.0.1:"
  if ssh -p "$port" "${SSH_OPTS[@]}" "$USER_@127.0.0.1" \
      "set -e; rm -rf limina-guest-tools; tar --zstd -xf '$TARBALL'; sudo ./limina-guest-tools/install-enhanced.sh \"\$HOME/limina-guest-tools\"" \
      >"$ilog" 2>&1; then
    echo "installer ok (log $ilog)"
  else
    echo "!!! installer FAILED (log $ilog); tail:" >&2; tail -15 "$ilog" >&2
    ssh -p "$port" "${SSH_OPTS[@]}" "$USER_@127.0.0.1" 'sudo systemctl poweroff -i' || true
    wait "$boot" || true
    return 1
  fi
  grep -E "permanent default|one-shot next boot|kernel .* already installed|installing .*kernel" "$ilog" | sed 's/^/   /' || true

  local got_agent got_session
  got_agent="$(ssh -p "$port" "${SSH_OPTS[@]}" "$USER_@127.0.0.1" 'sha256sum /usr/local/bin/limina-agent 2>/dev/null | cut -d" " -f1' || true)"
  got_session="$(ssh -p "$port" "${SSH_OPTS[@]}" "$USER_@127.0.0.1" 'sha256sum /usr/local/bin/limina-agent-session 2>/dev/null | cut -d" " -f1' || true)"
  local ok=1
  [ "$got_agent" = "$WANT_AGENT" ] || { echo "!!! /usr/local/bin/limina-agent is ${got_agent:-absent}, payload has $WANT_AGENT" >&2; ok=0; }
  [ "$got_session" = "$WANT_SESSION" ] || { echo "!!! /usr/local/bin/limina-agent-session is ${got_session:-absent}, payload has $WANT_SESSION" >&2; ok=0; }
  [ "$ok" = 1 ] && echo "verified: both agent binaries match the payload"

  local g=(ssh -p "$port" "${SSH_OPTS[@]}" "$USER_@127.0.0.1") w want have krel mod
  if [ -n "$WANT_PIPEWIRE" ]; then
    have="$("${g[@]}" 'sha256sum /usr/share/pipewire/pipewire.conf.d/90-limina.conf 2>/dev/null | cut -d" " -f1' || true)"
    [ "$have" = "$WANT_PIPEWIRE" ] || { echo "!!! the PipeWire setting is ${have:-absent}, payload has $WANT_PIPEWIRE" >&2; ok=0; }
  fi
  for w in $WANT_DRIVERS; do
    want="$(tar --zstd -xOf "$PAYLOAD" "limina-guest-tools/limina-gpu-drivers/drivers/opt/limina/$w/MESA_REV")"
    have="$("${g[@]}" "cat /opt/limina/$w/MESA_REV 2>/dev/null" || true)"
    [ "$have" = "$want" ] || { echo "!!! /opt/limina/$w is mesa ${have:-absent}, payload has $want" >&2; ok=0; }
  done
  have="$("${g[@]}" "rpm -qa 'mesa-*' --qf '%{NAME}-%{VERSION}-%{RELEASE}\n' | grep limina" || true)"
  [ -z "$have" ] || { echo "!!! limina mesa RPMs still installed: $have" >&2; ok=0; }
  "${g[@]}" 'test ! -e /etc/environment.d/90-limina-zink.conf' ||
    { echo "!!! the retired driver selection is still in /etc/environment.d" >&2; ok=0; }
  # The installer names the 16k kernel it built the module for; the module must resolve to DKMS's
  # there (extra/), not to one in updates/, which depmod ranks above it.
  krel="$(sed -nE 's/.*virtio-gpu module built for ([^:]+):.*/\1/p' "$ilog")"
  if [ -n "$krel" ]; then
    mod="$("${g[@]}" "modinfo -k '$krel' -n virtio_gpu" || true)"
    case "$mod" in
      */extra/virtio-gpu.ko*) echo "verified: GPU drivers $WANT_DRIVERS; the $krel module is DKMS's" ;;
      *) echo "!!! virtio_gpu for $krel resolves to ${mod:-nothing}, not DKMS's" >&2; ok=0 ;;
    esac
  else
    echo "!!! the installer built no virtio-gpu module for the 16k kernel (log $ilog)" >&2; ok=0
  fi

  # Return the blocks the install freed. An upgrade writes the new files and unlinks the
  # old ones, which frees them in the GUEST filesystem while the host image keeps every block
  # it ever allocated — so each delivery leaves the golden a little slacker. That is not just
  # size: `l2_qga_fstrim` asserts a fresh 2048 MiB write GROWS the host file by at least half
  # that, and a slack image absorbs the write into already-allocated blocks instead. r17 pushed
  # `enhanced.test.raw` under the line (grew 990 MiB, needs 1024) and the test failed on a
  # correct tree — proven by the same test passing against the pre-delivery backup.
  ssh -p "$port" "${SSH_OPTS[@]}" "$USER_@127.0.0.1" 'sudo fstrim -av' 2>&1 | sed 's/^/   trim: /' || true

  # The autologin desktop holds a logind block inhibitor (gnome-session, or a screen lock), and a
  # plain `systemctl poweroff` is refused with `Operation denied due to active block inhibitor`
  # -- after which the `wait` below never returns and the run hangs with the guest still up.
  # `-i` ignores inhibitors; there is nothing in this guest worth preserving past the install.
  ssh -p "$port" "${SSH_OPTS[@]}" "$USER_@127.0.0.1" "rm -rf limina-guest-tools '$TARBALL'; sudo systemctl poweroff -i" || true
  wait "$boot" || true
  echo "=== done $img  $(date '+%F %T')"
  [ "$ok" = 1 ]
}

failed=()
for img in "$@"; do
  deliver "$img" || failed+=("$img")
done
if [ "${#failed[@]}" -gt 0 ]; then
  echo "FAILED: ${failed[*]}" >&2
  exit 1
fi
echo "delivered $TARBALL to: $*"
