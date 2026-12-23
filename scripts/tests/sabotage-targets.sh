#!/bin/bash
# SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
#
# Every sabotage entry still names something in the tree. The sweep itself takes hours and runs by
# hand, so without this a refactor strands an entry until somebody does.
set -euo pipefail
cd "$(dirname "$0")/../.."

if [ ! -d third_party/libkrun/src ]; then
    echo "SKIP sabotage-targets: third_party/libkrun is not here (cargo xtask vendor)"
    exit 0
fi
python3 scripts/sabotage-sweep.py --check-targets
