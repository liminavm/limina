#!/bin/bash
# cycle.sh <bundle.liminavm> <out dir>: boot a VM, fill its RAM with data that does not compress,
# suspend, resume and stop it, sampling the worker's phys_footprint throughout (footprint.py), then
# print each phase's peak (phases.py) and whether what the guest had in RAM came back as it was.
#
# The bundle must be a throwaway: a 6 GB one of an enhanced test image was measured here. The host
# GPU environment is set below, not by the caller: macOS strips DYLD_* from a script's environment,
# and without it the guest has no GPU and nothing here is measured.
W=$(cd "$(dirname "$0")/../.." && pwd); L=$W/target/debug/limina; S=$W/spikes/snapshot-memory
B=$1; O=$2; N=$(basename "$B" .liminavm); mkdir -p "$O"
export LIMINA_VM_LIBRARY=$(dirname "$B") RUST_LOG=warn,limina=info,krun::vmm=info,krun_devices=info
ICD=$(ls /Volumes/mesa-cs/build-kk/src/kosmickrisp/vulkan/kosmickrisp_mesa_devenv_icd.*.json)
MP=/Volumes/mesa-cs/zink-kk-prefix
export VK_ICD_FILENAMES="$ICD" VK_DRIVER_FILES="$ICD" DYLD_FALLBACK_LIBRARY_PATH="$MP/lib:$W/third_party/epoxy-egl-prefix/lib:/opt/homebrew/lib" DYLD_LIBRARY_PATH="$MP/vulkan-rpath"
export MESA_LOADER_DRIVER_OVERRIDE=zink GALLIUM_DRIVER=zink LIBGL_DRIVERS_PATH="$MP/lib" EGL_PLATFORM=surfaceless LIMINA_FIRMWARE="$W/target/firmware/efi.fd"
/usr/bin/sed -i '' 's/^window = false/window = true/' "$B/vm.toml"
python3 "$S/footprint.py" "$N.liminavm" "$O/foot" & SP=$!
g(){ gtimeout -k 5 $1 ssh -p $P -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR -o BatchMode=yes claude@127.0.0.1 "$2"; }
m(){ echo "$(perl -MTime::HiRes=time -e 'printf "%.2f",time') $1" | tee -a "$O/marks"; }
up(){ "$L" start "$B" > "$O/$1.log" 2>&1 & 
 P=$(gtimeout -k 5 200 $W/scripts/wait-guest-ssh.sh "$O/$1.log" 150); echo "port $P"; }
m boot; up boot; m up
g 200 'sudo mount -t tmpfs -o size=2g,mode=1777 kept /mnt; head -c 1500000000 /dev/urandom > /mnt/kept; head -c 3000000000 /dev/urandom > ~/fill.bin; cat ~/fill.bin > /dev/null; sync'
SUM=$(g 60 'sha256sum < /mnt/kept')
sleep 45; m filled
m suspend; gtimeout 90 "$L" suspend "$N"; R=$?; echo "suspend exit $R"; m suspended; [ $R = 0 ] || { kill $SP; exit 1; }
sleep 3
m resume; up resume; m resumed; sleep 15; m settled
NOW=$(g 60 'sha256sum < /mnt/kept; rm ~/fill.bin')
[ -n "$SUM" ] && [ "$SUM" = "$NOW" ] && echo "guest RAM: same" || echo "guest RAM: DIFFERENT ($SUM / $NOW)"
gtimeout 90 "$L" stop "$N"; sleep 12; m stopped
kill $SP
grep -q "no 3D" "$O"/*.log && echo "NO GPU: these numbers mean nothing"
grep -hE "snapshot write|snapshot written|restore: |guest RAM|Probe|Split" "$O/boot.log" "$O/resume.log"
python3 "$S/phases.py" "$O"
