#!/usr/bin/env bash
# Boot a throwaway VM with a blank disk and two copies of one installer ISO, the second relabelled,
# under several start orders, and say which copy the firmware started each time.
#
#   spikes/start-order/order.sh <an EFI-bootable aarch64 Debian installer .iso>
#
# Needs the debug binaries built and the worker signed (`cargo build -p limina -p limina-vmm`,
# `crates/limina-vmm/sign.sh debug`) and `target/firmware/efi.fd`. Everything it makes is under
# target/start-order/.
set -euo pipefail
cd "$(git -C "$(dirname "$0")" rev-parse --show-toplevel)"
ISO=${1:?the installer ISO}
O=$PWD/target/start-order
rm -rf "$O"; mkdir -p "$O/lib" "$O/isos"
cp -c "$ISO" "$O/isos/a.iso"; cp -c "$ISO" "$O/isos/b.iso"
# Copy B: one GRUB menu line renamed in place, so its menu can be told from A's on the console.
python3 - "$O/isos/b.iso" <<'PY'
import sys, mmap
f = open(sys.argv[1], "r+b"); m = mmap.mmap(f.fileno(), 0)
old, new = b"menuentry 'Graphical install' {", b"menuentry 'THIS-IS-DISC-B...' {"
assert len(old) == len(new)
i = m.find(old); assert i != -1, "this ISO's menu has no 'Graphical install' line to rename"
while i != -1:
    m[i:i + len(old)] = new; i = m.find(old, i + 1)
m.flush()
PY
export LIMINA_VM_LIBRARY=$O/lib
B="$O/lib/Order.liminavm"
target/debug/limina create Order --dir "$O/lib" --blank 1G --no-window --cpus 2 --memory 2G > /dev/null
printf '\n[[cdrom]]\npath = "%s"\n\n[[cdrom]]\npath = "%s"\n' "$O/isos/a.iso" "$O/isos/b.iso" >> "$B/vm.toml"

arm() { # <name> <order: comma-separated paths, or empty>
  python3 - "$B/vm.toml" "$2" <<'PY'
import sys, re
p, order = sys.argv[1], sys.argv[2]
s = re.sub(r'\norder = \[[^\]]*\]\n', '\n', open(p).read())
if order:
    s = s.replace('[boot]\n', '[boot]\norder = [%s]\n' % ', '.join('"%s"' % x for x in order.split(',')), 1)
open(p, 'w').write(s)
PY
  : > "$O/console-$1.log"
  RUST_LOG=warn,limina=info target/debug/limina start Order --approve --no-window \
    --vmm-bin "$PWD/target/debug/limina-vmm" --firmware "$PWD/target/firmware/efi.fd" \
    --console "$O/console-$1.log" > "$O/sup-$1.log" 2>&1 &
  local sup=$!
  for _ in $(seq 1 45); do
    sleep 1
    grep -a -q "Graphical install\|THIS-IS-DISC-B" "$O/console-$1.log" 2>/dev/null && break
  done
  sleep 1
  echo "== $1: order=[$(echo "$2" | sed "s|$O/isos/||g")]"
  { grep -a "start order" "$O/sup-$1.log" || true; } | sed 's/^.*limina\] /   /'
  tr -d '\r' < "$O/console-$1.log" | sed 's/\x1b\[[0-9;?]*[A-Za-z]//g' \
    | { grep -a -o "THIS-IS-DISC-B\|Graphical install" || true; } | sort | uniq -c
  target/debug/limina stop Order --force > /dev/null 2>&1 || true
  wait $sup 2>/dev/null || true
}

arm usual ""
arm b-first "$O/isos/b.iso,disks/root.raw,$O/isos/a.iso"
arm a-first "$O/isos/a.iso"
arm usual-again ""
