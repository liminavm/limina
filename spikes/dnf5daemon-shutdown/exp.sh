#!/bin/bash
# SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
# exp.sh <idle|busy|cut> : how long does stopping the daemon take?
mode=$1; out=/root/exp-$mode.log; exec >$out 2>&1
systemctl stop dnf5daemon-server; rm -rf /var/cache/dnf5daemon-server/* /var/cache/libdnf5/*
if [ $mode = idle ]; then systemctl start dnf5daemon-server; sleep 2
else python3 /root/busy.py & for k in $(seq 1 100); do sleep 0.1; q=$(systemctl show -P MainPID dnf5daemon-server); ss -tnp state established | grep -q "pid=$q" && break; done; fi
pid=$(systemctl show -P MainPID dnf5daemon-server)
echo "pid $pid sockets: $(ss -tnp | grep -c "pid=$pid")"
[ $mode = cut ] && nft add table inet cut && nft 'add chain inet cut o { type filter hook output priority 0; policy drop; }' && nft 'add chain inet cut i { type filter hook input priority 0; policy drop; }'
s=$(date +%s%N); systemctl stop dnf5daemon-server --no-block
for i in $(seq 1 330); do
  st=$(systemctl show -P ActiveState dnf5daemon-server); [ "$st" = inactive ] || [ "$st" = failed ] && break
  if [ $i = 6 ] || [ $i = 30 ]; then echo "== t=$i"; for t in /proc/$pid/task/*; do echo "$(cat $t/comm) $(cat $t/wchan)"; done; ss -tnpo | grep "pid=$pid"; fi
  sleep 1; done
echo "$mode stop took $(( ($(date +%s%N) - s) / 1000000 )) ms, state $st"
nft delete table inet cut 2>/dev/null
journalctl -u dnf5daemon-server _PID=$pid + UNIT=dnf5daemon-server.service --since -6min --no-pager | grep -v DEBUG
echo done
