#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
# Copyright © 2026 Gustavo Noronha Silva

# Build + codesign the limina binaries, then run the HVF-gated boot tests.
#
# The boot tests drive Hypervisor.framework, so the worker must be codesigned with
# com.apple.security.hypervisor and the gate (LIMINA_HVF_TESTS) must be on. Plain
# `cargo test` skips them; this is the recipe that actually runs them.
#
# Usage: scripts/test-boot.sh [debug|release] [extra cargo test args...]
#   LIMINA_TEST_DISK=/path/to.raw  scripts/test-boot.sh        # override the guest image
set -euo pipefail
cd "$(dirname "$0")/.."

PROFILE="${1:-debug}"
[ $# -gt 0 ] && shift || true

# Refuse up front, before ~40 minutes of a run whose kernel or firmware is not the one meant: both
# come from builds nothing runs implicitly, so a stale one fails tests that then read like
# regressions (scripts/lib/test-artifacts.sh).
# shellcheck source=scripts/lib/manifest.sh
. scripts/lib/manifest.sh
# shellcheck source=scripts/lib/test-artifacts.sh
. scripts/lib/test-artifacts.sh
test_artifacts_check "$(pwd)" "$(pin_build_rev cardea)" || exit 1

# This script runs `cargo build`/`cargo test` itself rather than going through
# `cargo xtask build`, so it needs the same two things that command arranges, or the compile
# dies in virglrs's build script:
#   - the repo venv on PATH, because the venus/vrend generators shell out to a bare `python3`;
#   - the host Mesa volume mounted, because virglrs links libEGL out of its prefix (macOS drops
#     the mount on every reboot).
# shellcheck source=scripts/ensure-venv-mesa.sh
. scripts/ensure-venv-mesa.sh
# shellcheck source=scripts/ensure-mesa-cs.sh
. scripts/ensure-mesa-cs.sh

CARGO_PROFILE_FLAG=()
[ "$PROFILE" = "release" ] && CARGO_PROFILE_FLAG=(--release)

# The worker starts limina-gpu-host from its own directory when a test turns the native-context
# transport on (LIMINA_GPU_METAL=1), limina-netd for a NIC on it, and limina-encoder for a VM that
# is offered video encoding, so all have to be as fresh as the worker beside them.
echo "==> building limina + limina-vmm + limina-gpu-host + limina-netd + limina-encoder ($PROFILE)"
cargo build ${CARGO_PROFILE_FLAG[@]+"${CARGO_PROFILE_FLAG[@]}"} -p limina -p limina-vmm -p limina-gpu-host -p limina-netd -p limina-encoder

echo "==> codesigning the worker (hypervisor entitlement)"
crates/limina-vmm/sign.sh "$PROFILE"

echo "==> building the L1 test guest (kernel + rootfs)"
scripts/build-test-guest.sh >/dev/null

echo "==> building the hvf-trap-probe (bare-metal PSCI probe for hvf_graceful)"
scripts/build-hvf-trap-probe.sh >/dev/null

echo "==> running boot tests (LIMINA_HVF_TESTS=1)"
# Build the test crate with the same profile; limina-test doesn't depend on the worker so
# this won't rebuild/unsign it. --test-threads=1: one VM at a time.
# `--tests` runs EVERY test target in the crate — cargo discovers them, so a new
# `tests/*.rs` file is picked up with no edit here. This replaced an explicit
# `--test a --test b …` list that had to be hand-maintained and silently skipped whatever
# wasn't on it (two regression tests, l1_port_reopen and l1_clipboard_multi_session, were
# added and never ran in the suite until this changed — the failure mode is invisible:
# a green run that simply didn't execute your test). It also picks up the harness crate's
# own unit tests, which the old list excluded. Targets run in cargo's order, not ours.
#
# Several tests SKIP themselves instead of failing when their fixture is absent, so a
# machine without them still gets a green, honest run:
# - `venus` is the enhanced-tier (16 KiB kernel) 3D test; it SKIPs instantly unless
#   `Image-16k` exists (build with `scripts/build-test-kernel.sh PAGESIZE=16k`), and when it
#   does it runs a full Fedora-on-custom-kernel boot (~10 s to sshd) to confirm venus enumerates.
# - `venus_replay` is the tier-2 RENDERING test (seated dev-enh boot + GL trace replay,
#   venus vs llvmpipe pixel compare); it SKIPs without the dev-enh golden, the KK ICD, or
#   the trace fixture (fixtures/traces/ — regenerate via spikes/trace-replay/).
# - `l2_share_71` is the ≥7.1-kernel virtiofs --share guard (libkrun 0090); it EFI-boots the
#   enhanced golden on its own ≥7.1 kernel and SKIPs only when that image or the GOP firmware is
#   missing.
#
# --no-fail-fast is load-bearing: cargo test fail-fasts ACROSS test binaries, so without it the
# first failing binary (e.g. boot) silently stops the run and every later binary (net, venus,
# venus_replay, …) never executes — masking their status. With it, every binary runs and reports.
# nextest when available (the default): per-test process isolation + real parallelism — 3
# boot-wait-dominated tests at once, with the timing/pressure-sensitive set serialized via the
# `serial` test-group (.config/nextest.toml). Parallel safety is by construction: per-guest
# scratch, APFS-cloned rw disks/rootfs, PID-suffixed sockets, SSH-port allocation retry.
# Output is captured per test and replayed for failures (that's what makes parallel output
# readable); `--no-fail-fast` keeps every binary reporting, same as the cargo-test path.
if command -v cargo-nextest >/dev/null 2>&1; then
    LIMINA_HVF_TESTS=1 cargo nextest run --no-fail-fast ${CARGO_PROFILE_FLAG[@]+"${CARGO_PROFILE_FLAG[@]}"} \
        -p limina-test "$@"
else
    echo "==> cargo-nextest not found (brew install cargo-nextest) — serial cargo test fallback"
    LIMINA_HVF_TESTS=1 cargo test --no-fail-fast ${CARGO_PROFILE_FLAG[@]+"${CARGO_PROFILE_FLAG[@]}"} -p limina-test \
        --tests \
        -- --nocapture --test-threads=1 "$@"
fi
