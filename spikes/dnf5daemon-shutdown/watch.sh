#!/bin/bash
# SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
# Logs, until the disk goes, what the daemon and the network look like during a shutdown.
exec >/root/watch.log 2>&1
while :; do pid=$(pgrep -x dnf5daemon-serv | head -1); echo "== $(cut -d' ' -f1 /proc/uptime) pid=$pid jobs: $(systemctl list-jobs --no-legend | grep running | awk '{print $2}' | tr '\n' ' ')"
ip -br addr show scope global; ip route show default; cat /etc/resolv.conf | grep -c ^nameserver; systemctl is-active systemd-resolved NetworkManager firewalld | tr '\n' ' '; echo; [ -n "$pid" ] && ss -tnpo | grep "pid=$pid"; nft list ruleset 2>/dev/null | wc -l; sync /root/watch.log; sleep 1; done
