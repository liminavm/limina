# What holds up a Fedora guest's shutdown

`dnf5daemon-server` 5.4.8.0-2.fc45 on a clone of `Fedora-Workstation-45.stock.test.raw`, windowless,
4 vCPUs, 4 GiB, vmnet. Measured 2026-12-26 on an M1 Max.

| Stopping the daemon (`exp.sh`) | Time | Runs |
|---|---|---|
| idle | 1 s | 1 |
| fetching metadata | 7 s | 1 |
| fetching, with the guest's network cut by nftables | 301 s, then SIGABRT | 1 |

| Powering off during a fetch (`trial.sh`) | Time |
|---|---|
| 0, 1, 2, 3 s into it | 7 to 8 s (5 runs) |
| suspended 1.5 s after the fetch was asked for, resumed after 0, 5 or 20 s, then powered off | 27, 29, 35 s |
| the same, with the worker ending the connections the suspend cut | 11, 12, 3 s |

Without that, `watch.sh` shows the connections of before the suspend still ESTAB after the resume, one
retransmitting, until the daemon drops one about 30 s later and opens new ones, which work at once.
`dnf5daemon-server.service` is the only job left in that time.

All four scripts run as root in the guest, from `/root`; `busy.py` holds the daemon's session open and
asks for every repository's metadata, with both package caches emptied first.
