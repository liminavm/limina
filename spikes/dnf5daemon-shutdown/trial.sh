#!/bin/bash
# SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
systemctl stop dnf5daemon-server; rm -rf /var/cache/dnf5daemon-server/* /var/cache/libdnf5/*
systemd-run -u watch1 -p DefaultDependencies=no bash /root/watch.sh
systemd-run -u busy1 python3 /root/busy.py
for k in $(seq 1 100); do sleep 0.1; q=$(systemctl show -P MainPID dnf5daemon-server); ss -tnp state established | grep -q "pid=$q" && break; done
sleep ${1:-0}; systemctl poweroff
