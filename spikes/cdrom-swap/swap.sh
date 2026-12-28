#!/usr/bin/env bash
# Change the disc of a running Debian guest and read what the guest sees. Uses the throwaway
# guest of spikes/growfs-guest (its RESULTS.md says how target/growfs-guest is made).
set -u
cd "$(git -C "$(dirname "$0")" rev-parse --show-toplevel)" || exit 1
G=target/growfs-guest; M=$PWD/$G/media
rm -rf "$M"; mkdir -p "$M/a" "$M/b"
echo "disc A" > "$M/a/WHO.TXT"; echo "disc B" > "$M/b/WHO.TXT"
dd if=/dev/urandom of="$M/b/BIG.BIN" bs=1m count=24 2>/dev/null
hdiutil makehybrid -quiet -iso -joliet -default-volume-name DISCA -o "$M/a.iso" "$M/a"
hdiutil makehybrid -quiet -iso -joliet -default-volume-name DISCB -o "$M/b.iso" "$M/b"
echo "host sha256 of BIG.BIN: $(shasum -a 256 "$M/b/BIG.BIN" | cut -c1-16)"
cp -c $G/prepared-agent.raw $G/work.raw
CDROM=$M/a.iso spikes/growfs-guest/cycle.sh up || exit 1
P=$(cat $G/pid); s() { $G/ssh.sh "$@"; }
look() { s 'lsblk -b -n -o SIZE,LABEL /dev/vdb; sudo mount -o ro /dev/vdb /mnt 2>&1 | tail -1; cat /mnt/who.txt 2>/dev/null; sha256sum /mnt/big.bin 2>/dev/null | cut -c1-16; sudo umount /mnt 2>/dev/null'; }
echo "== as booted"; look
echo "== insert B"; target/debug/limina cdrom "$P" --insert "$M/b.iso"; sleep 1; look
echo "== eject"; target/debug/limina cdrom "$P" --eject; sleep 1; look
echo "== refused"; target/debug/limina cdrom "$P" --insert "$PWD/$G/work.raw"; target/debug/limina cdrom "$P" --drive 2 --eject
echo "== guest reboot with the drive empty"; s 'sudo reboot' 2>/dev/null; sleep 25
for _ in $(seq 1 30); do s true 2>/dev/null && break; sleep 3; done
look; target/debug/limina cdrom "$P"
echo "== insert A"; target/debug/limina cdrom "$P" --insert "$M/a.iso"; sleep 1; look
spikes/growfs-guest/cycle.sh down
