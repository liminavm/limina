// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! Tier-2 rendering regression tests: replay captured traces on venus and compare frames
//! against a same-boot software-rasterizer replay (the reference — no stored golden
//! images, so intentional mesa/KK changes never invalidate fixtures). Two layers:
//! `venus_replay_matches_llvmpipe_reference` exercises GL through the full
//! zink→venus→host stack (apitrace/eglretrace vs llvmpipe);
//! `venus_vk_replay_matches_lavapipe_reference` exercises native Vulkan on venus
//! (gfxreconstruct vs lavapipe), skipping zink.
//!
//! This is phases 1+2 of the trace-replay plan (memory `limina-trace-replay-plan`,
//! `spikes/trace-replay/RESULTS.md`): every historical venus rendering bug (all-zero vertex
//! buffer, #32 stencil clip, u8 sentinel...) rendered *wrong pixels* while exit codes and
//! FPS counters looked fine — these tests mechanize the pixel-verify discipline.
//!
//! Vehicle: the seated dev-enh golden (gdm autologin → gnome-shell on venus → Xwayland;
//! `apitrace`/`eglretrace` is X11-only). The pre-replay `glmark2-es2` probe doubles as the
//! regression test for the X11-EGL-on-zink crash (mesa patch 0006 + the x11-enabled venus
//! ICD — commit 14cf463): before the fix that exact invocation segfaulted in eglMakeCurrent.
//!
//! SKIPs cleanly without: LIMINA_HVF_TESTS, the 16 KiB kernel, the dev-enh disk, the
//! KosmicKrisp host ICD (machine-local /Volumes/mesa-cs build), or the trace fixture
//! (`fixtures/traces/glmark2-build.trace`, regenerate via
//! `spikes/trace-replay/capture-replay.sh`). Heavy: full seated desktop boot + a ~90 s
//! venus replay (the known X11-present slowness; see the tier-2 ledger).

use limina_test::VENUS_ICD;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use limina_test::{Guest, GuestConfig};

/// The session GL environment (zink→venus) for the RPM-enhanced image
/// (`Fedora-Workstation-43.enhanced.test.raw`): mesa lives at `/usr` and zink is selected via
/// `/etc/environment.d`. SSH shells do NOT inherit environment.d, so without this the GL stack
/// silently falls back to llvmpipe — the classic ENV TRAP (spikes/trace-replay/RESULTS.md). The
/// GL_RENDERER probe below is the guard that proves the env actually took. (The retired source-built
/// dev-enh golden instead kept mesa under `/opt/mesa-zink` + its loader paths; see
/// `images-staging-delete/README.md`.)
const ZINK_ENV: &str = concat!(
    "MESA_LOADER_DRIVER_OVERRIDE=zink GALLIUM_DRIVER=zink VK_DRIVER_FILES=",
    limina_test::venus_icd!(),
    " VN_PERF=no_semaphore_feedback,no_fence_feedback,no_event_feedback,no_query_feedback \
     VK_LOADER_DISABLE_DYNAMIC_LIBRARY_UNLOADING=1"
);

/// Per-frame tolerance: fraction of pixels allowed to differ by more than
/// `CHANNEL_TOLERANCE` in any channel. Measured headroom is enormous: venus-vs-llvmpipe
/// pairs of this trace differ by ~0% of pixels, while a single wrong frame (content vs
/// black, or frame N vs N+100) differs by >20%.
const MAX_BAD_PIXEL_FRACTION: f64 = 0.01;
const CHANNEL_TOLERANCE: u8 = 8;

fn trace_fixture(env_override: &str, name: &str) -> PathBuf {
    match std::env::var(env_override) {
        Ok(p) => PathBuf::from(p),
        Err(_) => {
            Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("../../fixtures/traces/{name}"))
        }
    }
}

/// Boot the seated dev-enh golden with the canonical worker environment
/// (boot-seated-kk.sh: KK as the host Vulkan driver, present-copy on) and wait for the
/// autologin session's Xwayland. Returns `None` (after printing a SKIPPED line) when a
/// machine-local prerequisite is missing.
fn boot_seated(test_name: &str) -> Option<Guest> {
    let cfg = match GuestConfig::seated_efi_fedora_from_env() {
        Ok(cfg) => cfg,
        Err(e) => {
            eprintln!("SKIPPED {test_name}: {e}");
            return None;
        }
    };
    // venus REQUIRES KosmicKrisp; SKIP up front if it isn't built (else Guest::boot would
    // silently degrade this to the software-2D fallback and the pixel compare would be moot).
    let Some(icd) = limina_test::kosmickrisp_icd() else {
        eprintln!(
            "SKIPPED {test_name}: no KosmicKrisp ICD under /Volumes/mesa-cs/build-kk \
             (mount third_party/mesa-cs.sparseimage and ninja)"
        );
        return None;
    };
    // Guest::boot wires KK for the coexist display automatically; we only add present-copy.
    let cfg = cfg
        .with_coexist_display(1280, 800)
        .with_net()
        // The renderer's refusal marker lands on the worker's stderr and nowhere else, so
        // without this capture `assert_renderer_served` below has nothing to read and a
        // poisoned context is invisible to every check in this file. See `renderer.rs`.
        .with_supervisor_log()
        .with_env("LIMINA_PRESENT_COPY", "1");
    eprintln!("booting the seated dev-enh golden (KK ICD {icd:?})");
    let mut guest = Guest::boot(&cfg).expect("spawning the limina supervisor");

    let banner = guest
        .wait_for_ssh(Duration::from_secs(240))
        .expect("guest sshd never became reachable through the forward");
    eprintln!("guest SSH up: {banner}");

    // The autologin graphical session (and its Xwayland) comes up well after sshd.
    guest
        .ssh_poll(
            "ls /run/user/1000/.mutter-Xwaylandauth.*",
            Duration::from_secs(180),
        )
        .expect("the autologin session's Xwayland never came up");
    Some(guest)
}

/// What a guest-side GL probe gets before it is called wedged.
///
/// `glmark2-es2 -b build:duration=1` is a two-second benchmark; a hundred and twenty seconds is
/// the difference between "the host is loaded" and "this is never coming back".
const PROBE_DEADLINE: Duration = Duration::from_secs(120);

/// What one replay leg gets. Measured ~80 s for either backend on this trace; the ceiling is
/// wide because X11 present on this stack is known-slow, not because a replay might legitimately
/// take five minutes.
const REPLAY_DEADLINE: Duration = Duration::from_secs(300);

/// Run a command in the guest under `deadline`, and when it fails say what the RENDERER was
/// doing — which is the only place the real cause is ever written.
///
/// A poisoned venus context does not fail here in any way that names itself. The guest's driver
/// reports the refusal in its own vocabulary (zink turns an unserved `vkQueueSubmit2` into
/// `VK_ERROR_OUT_OF_HOST_MEMORY`, then a heap allocation failure, then a deadlock in `futex_wait`
/// on a fence nothing will signal), so what a test sees is a timeout with no exit code and no
/// crash. Folding [`renderer::refusals`] into the panic turns that into the name of the command.
///
/// `process` is the guest process the command runs, by name: on failure its threads' stacks are
/// recorded (see [`Guest::forensics`]) before the panic tears the VM down, because a stall's cause
/// is in the guest and in the worker at that moment and in neither a minute later.
fn run_in_guest(guest: &Guest, cmd: &str, deadline: Duration, when: &str, process: &str) -> String {
    let mut kept = None;
    match guest.ssh_exec_timeout_or(cmd, deadline, || {
        kept = Some(guest.forensics(when, process))
    }) {
        Ok(out) => out,
        Err(e) => {
            let kept = kept.unwrap_or_else(|| guest.forensics(when, process));
            let log = guest.supervisor_log();
            let refused = limina_test::renderer::refusals(&log);
            let why = if refused.is_empty() {
                "the renderer refused nothing, so this is the guest's own fault".to_string()
            } else {
                format!(
                    "the renderer REFUSED {} time(s) — this is why:\n{}",
                    refused.len(),
                    refused
                        .iter()
                        .take(8)
                        .map(|l| format!("  {}\n", l.trim()))
                        .collect::<String>()
                )
            };
            panic!("{when} failed: {e}\n{why}\nforensics: {}", kept.display());
        }
    }
}

/// The X11 backend guard: an EGL client must come up on real venus AND draw with it.
///
/// `GL_RENDERER` alone is not that. It is printed during context creation, before a single frame,
/// so it answers "was the venus ICD selected" — and it went on answering yes through a boot whose
/// every submit was being refused, letting the 90-second replay below run into the ssh cap
/// instead of failing here in two minutes. glmark2's score is written only after frames were
/// rendered and timed, so it is the half of this probe that a dead stack cannot fake.
///
/// Doubles as the regression test for the X11-EGL-on-zink crash (mesa patch 0006 + the
/// x11-enabled venus ICD, commit 14cf463): before the fix this exact invocation segfaulted in
/// `eglMakeCurrent`.
fn assert_gl_probe_rendered(guest: &Guest, x11: &str) {
    let probe = run_in_guest(
        guest,
        &format!(
            "env {x11} {ZINK_ENV} glmark2-es2 -b build:duration=1 --size 256x256 2>&1 \
             | grep -E 'GL_RENDERER|glmark2 Score'"
        ),
        PROBE_DEADLINE,
        "the X11 GL probe",
        "glmark2-es2",
    );
    eprintln!("X11 GL probe:\n{}", probe.trim());
    assert!(
        probe.contains("Virtio-GPU Venus"),
        "X11 GL stack is not on venus (env trap / venus regression?): {probe}"
    );
    // Before the score, because this is the half that can say WHY. A poisoned context does not
    // hang glmark2 reliably -- measured against a renderer with `vkQueueSubmit2` unserved, it
    // exited cleanly having printed its renderer string and no score at all, so `run_in_guest`
    // saw a success and the failure below would have read "it drew nothing" with no cause. The
    // log names the command.
    limina_test::renderer::assert_renderer_served(&guest.supervisor_log(), "during the GL probe");
    let score: u32 = probe
        .lines()
        .find_map(|l| l.split_once("glmark2 Score:"))
        .map(|(_, n)| n.trim())
        .unwrap_or_else(|| {
            panic!("the probe printed no glmark2 score, so it drew nothing:\n{probe}")
        })
        .parse()
        .unwrap_or_else(|e| panic!("unreadable glmark2 score ({e}):\n{probe}"));
    assert!(
        score > 0,
        "the probe scored zero: the venus ICD was selected and then rendered no frames\n{probe}"
    );
}

/// Compare same-named snapshot PNGs between `venus_dir` and `ref_dir` with the tolerance
/// gate, asserting at least `min_frames` pairs and a non-blank reference (a both-blank
/// pass proves nothing).
fn compare_snapshot_dirs(venus_dir: &Path, ref_dir: &Path, min_frames: usize) {
    let frames: BTreeSet<String> = std::fs::read_dir(venus_dir)
        .expect("reading venus snapshot dir")
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".png"))
        .collect();
    assert!(
        frames.len() >= min_frames,
        "expected a healthy snapshot set (>= {min_frames}), got {} frames",
        frames.len()
    );

    let mut reference_has_content = false;
    for name in &frames {
        let (vw, vh, venus) = load_png_rgb(&venus_dir.join(name)).expect("decoding venus frame");
        let (rw, rh, reference) =
            load_png_rgb(&ref_dir.join(name)).expect("decoding reference frame (set mismatch?)");
        assert_eq!((vw, vh), (rw, rh), "frame {name}: size mismatch");

        if reference
            .as_chunks::<3>()
            .0
            .iter()
            .any(|p| p.iter().any(|&c| c > 32))
        {
            reference_has_content = true;
        }

        let bad = venus
            .as_chunks::<3>()
            .0
            .iter()
            .zip(reference.as_chunks::<3>().0)
            .filter(|(a, b)| {
                a.iter()
                    .zip(b.iter())
                    .any(|(&x, &y)| x.abs_diff(y) > CHANNEL_TOLERANCE)
            })
            .count();
        let frac = bad as f64 / (vw as f64 * vh as f64);
        eprintln!(
            "frame {name}: {bad} pixels off (>{CHANNEL_TOLERANCE}), {:.4}%",
            frac * 100.0
        );
        assert!(
            frac <= MAX_BAD_PIXEL_FRACTION,
            "frame {name}: venus diverges from the software reference on {:.2}% of pixels \
             (tolerance {:.2}%) — venus rendered wrong pixels",
            frac * 100.0,
            MAX_BAD_PIXEL_FRACTION * 100.0
        );
    }
    assert!(
        reference_has_content,
        "the software-reference frames are all blank — the fixture/replay is broken, \
         the comparison proved nothing"
    );
    eprintln!(
        "compared {} frame pairs: venus matches the software reference",
        frames.len()
    );
}

/// Decode a PNG into (width, height, RGB8 pixels). Handles the RGB and RGBA layouts
/// eglretrace snapshots use.
fn load_png_rgb(path: &Path) -> anyhow::Result<(u32, u32, Vec<u8>)> {
    let decoder = png::Decoder::new(std::io::BufReader::new(std::fs::File::open(path)?));
    let mut reader = decoder.read_info()?;
    let mut buf = vec![
        0u8;
        reader
            .output_buffer_size()
            .expect("the image fits in memory")
    ];
    let info = reader.next_frame(&mut buf)?;
    buf.truncate(info.buffer_size());
    let rgb = match info.color_type {
        png::ColorType::Rgb => buf,
        png::ColorType::Rgba => buf
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|p| [p[0], p[1], p[2]])
            .collect(),
        other => anyhow::bail!("unexpected PNG color type {other:?} in {path:?}"),
    };
    anyhow::ensure!(info.bit_depth == png::BitDepth::Eight, "expected 8-bit PNG");
    Ok((info.width, info.height, rgb))
}

#[test]
fn venus_replay_matches_llvmpipe_reference() {
    if !limina_test::require_hvf_or_skip("venus_replay_matches_llvmpipe_reference") {
        return;
    }
    let trace = trace_fixture("LIMINA_TEST_TRACE", "glmark2-build.trace");
    if !trace.exists() {
        eprintln!(
            "SKIPPED venus_replay_matches_llvmpipe_reference: trace fixture missing at \
             {trace:?}; regenerate with spikes/trace-replay/capture-replay.sh (or set \
             LIMINA_TEST_TRACE)"
        );
        return;
    }
    let Some(guest) = boot_seated("venus_replay_matches_llvmpipe_reference") else {
        return;
    };
    let x11 = "DISPLAY=:0 XAUTHORITY=$(ls /run/user/1000/.mutter-Xwaylandauth.* | head -1) \
               XDG_RUNTIME_DIR=/run/user/1000";

    assert_gl_probe_rendered(&guest, x11);

    guest
        .scp_to_guest(&trace, "/tmp/replay.trace")
        .expect("pushing the trace fixture into the guest");

    // Replay on both backends, snapshotting every 100th frame. eglretrace exits non-zero
    // on a crashed replay, which ssh_exec turns into a failure.
    // The enhanced image's environment.d FORCES GL/Vulkan selectors (since the
    // drop-guest-zink flip: MESA_LOADER_DRIVER_OVERRIDE=virtio_gpu, VK_DRIVER_FILES=venus) into
    // every shell, so the llvmpipe REFERENCE leg must `-u` them or eglretrace picks the accelerated
    // driver and the reference isn't a reference (originally: zink-on-venus died "unable to
    // initialize EGL display" — the same env trap perf-ledger.sh dodges). The venus leg sets its
    // own explicit ZINK_ENV, overriding the session default — zink here is a test *vehicle* for
    // driving venus offscreen, not the (dropped) session GL config.
    for (name, unset, env) in [
        ("venus", "", ZINK_ENV),
        (
            "llvmpipe",
            "-u MESA_LOADER_DRIVER_OVERRIDE -u VK_DRIVER_FILES",
            "GALLIUM_DRIVER=llvmpipe LIBGL_ALWAYS_SOFTWARE=1",
        ),
    ] {
        let out = run_in_guest(
            &guest,
            &format!(
                "mkdir -p /tmp/snap-{name} && env {unset} {x11} {env} eglretrace --headless \
                 --snapshot-interval=100 -s /tmp/snap-{name}/ /tmp/replay.trace 2>&1 \
                 | tail -2"
            ),
            REPLAY_DEADLINE,
            &format!("the {name} replay"),
            "eglretrace",
        );
        eprintln!("{name} replay: {}", out.trim());
        assert!(
            out.contains("Rendered") && out.contains("frames"),
            "{name} replay did not report rendered frames:\n{out}"
        );
        limina_test::renderer::assert_renderer_served(
            &guest.supervisor_log(),
            &format!("after the {name} replay"),
        );
    }

    // Pull both snapshot sets and compare frame-by-frame on the host.
    let venus_dir = guest.scratch_dir().join("snap-venus");
    let ref_dir = guest.scratch_dir().join("snap-llvmpipe");
    guest
        .scp_from_guest("/tmp/snap-venus/*.png", &venus_dir)
        .expect("pulling venus snapshots");
    guest
        .scp_from_guest("/tmp/snap-llvmpipe/*.png", &ref_dir)
        .expect("pulling llvmpipe snapshots");
    compare_snapshot_dirs(&venus_dir, &ref_dir, 10);

    limina_test::renderer::assert_renderer_served(&guest.supervisor_log(), "at teardown");
    let outcome = guest
        .shutdown(Duration::from_secs(20))
        .expect("shutting down the guest");
    eprintln!("teardown outcome: {outcome:?}");
}

/// Phase 4 — the prize: GNOME SHELL ITSELF (mutter compositing, captured from the real
/// seated session via an LD_PRELOAD=egltrace.so systemd drop-in; fixture protocol in
/// spikes/trace-replay/capture-replay-shell.sh). The shell's own render graph (StWidget
/// shaders, rounded-corner stencil clips — the #32 bug class, text, blur) reproduces
/// PIXEL-EXACT across venus and llvmpipe on the idle-overview protocol. The first
/// snapshot pair is dropped: the startup fade samples uninitialized textures, which is
/// undefined (backend-divergent) content by spec, not a rendering bug.
#[test]
fn venus_shell_replay_matches_llvmpipe_reference() {
    if !limina_test::require_hvf_or_skip("venus_shell_replay_matches_llvmpipe_reference") {
        return;
    }
    let trace = trace_fixture("LIMINA_TEST_SHELL_TRACE", "gnome-shell-seated.trace");
    if !trace.exists() {
        eprintln!(
            "SKIPPED venus_shell_replay_matches_llvmpipe_reference: trace fixture missing at \
             {trace:?}; regenerate with spikes/trace-replay/capture-replay-shell.sh (or set \
             LIMINA_TEST_SHELL_TRACE)"
        );
        return;
    }
    let Some(guest) = boot_seated("venus_shell_replay_matches_llvmpipe_reference") else {
        return;
    };
    let x11 = "DISPLAY=:0 XAUTHORITY=$(ls /run/user/1000/.mutter-Xwaylandauth.* | head -1) \
               XDG_RUNTIME_DIR=/run/user/1000";

    assert_gl_probe_rendered(&guest, x11);

    guest
        .scp_to_guest(&trace, "/tmp/shell.trace")
        .expect("pushing the shell trace fixture into the guest");

    // The idle-overview capture is short (~74 frames), so snapshot densely. As in the GL replay,
    // the llvmpipe REFERENCE leg must `-u` the zink selectors environment.d forces into every shell,
    // or eglretrace tries zink-on-venus and dies "unable to initialize EGL display".
    for (name, unset, env) in [
        ("venus", "", ZINK_ENV),
        (
            "llvmpipe",
            "-u MESA_LOADER_DRIVER_OVERRIDE -u VK_DRIVER_FILES",
            "GALLIUM_DRIVER=llvmpipe LIBGL_ALWAYS_SOFTWARE=1",
        ),
    ] {
        let out = run_in_guest(
            &guest,
            &format!(
                "mkdir -p /tmp/shellsnap-{name} && env {unset} {x11} {env} eglretrace --headless \
                 --snapshot-interval=10 -s /tmp/shellsnap-{name}/ /tmp/shell.trace 2>&1 \
                 | grep Rendered"
            ),
            REPLAY_DEADLINE,
            &format!("the {name} shell replay"),
            "eglretrace",
        );
        eprintln!("{name} shell replay: {}", out.trim());
        assert!(
            out.contains("Rendered") && out.contains("frames"),
            "{name} shell replay did not report rendered frames:\n{out}"
        );
        limina_test::renderer::assert_renderer_served(
            &guest.supervisor_log(),
            &format!("after the {name} shell replay"),
        );
    }

    let venus_dir = guest.scratch_dir().join("shellsnap-venus");
    let ref_dir = guest.scratch_dir().join("shellsnap-llvmpipe");
    guest
        .scp_from_guest("/tmp/shellsnap-venus/*.png", &venus_dir)
        .expect("pulling venus shell snapshots");
    guest
        .scp_from_guest("/tmp/shellsnap-llvmpipe/*.png", &ref_dir)
        .expect("pulling llvmpipe shell snapshots");

    // Drop the first snapshot pair (startup-fade undefined content) from both sets.
    for dir in [&venus_dir, &ref_dir] {
        let first = std::fs::read_dir(dir)
            .expect("reading snapshot dir")
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "png"))
            .min()
            .expect("no snapshots to drop");
        eprintln!("dropping startup frame {first:?}");
        std::fs::remove_file(first).expect("removing startup frame");
    }
    compare_snapshot_dirs(&venus_dir, &ref_dir, 3);

    limina_test::renderer::assert_renderer_served(&guest.supervisor_log(), "at teardown");
    let outcome = guest
        .shutdown(Duration::from_secs(20))
        .expect("shutting down the guest");
    eprintln!("teardown outcome: {outcome:?}");
}

/// Phase 2: native Vulkan (no zink) — replay a gfxreconstruct capture of vkcube on venus
/// and on lavapipe (the Vulkan software reference), compare screenshots. The lavapipe leg
/// needs `--remove-unsupported` (the venus capture records instance extensions lavapipe
/// lacks; vkCreateInstance hard-fails the replay otherwise); the venus leg stays strict.
/// /opt/gfxreconstruct is baked into the dev-enh golden (scripts/build-gfxreconstruct.sh).
#[test]
fn venus_vk_replay_matches_lavapipe_reference() {
    if !limina_test::require_hvf_or_skip("venus_vk_replay_matches_lavapipe_reference") {
        return;
    }
    let trace = trace_fixture("LIMINA_TEST_VK_TRACE", "vkcube.gfxr");
    if !trace.exists() {
        eprintln!(
            "SKIPPED venus_vk_replay_matches_lavapipe_reference: trace fixture missing at \
             {trace:?}; regenerate with spikes/trace-replay/capture-replay-vk.sh (or set \
             LIMINA_TEST_VK_TRACE)"
        );
        return;
    }
    let Some(guest) = boot_seated("venus_vk_replay_matches_lavapipe_reference") else {
        return;
    };
    let base = "XDG_RUNTIME_DIR=/run/user/1000 WAYLAND_DISPLAY=wayland-0 \
                VK_LOADER_DISABLE_DYNAMIC_LIBRARY_UNLOADING=1";

    // Backend guard: venus must enumerate the real host GPU before the replay means anything.
    // Enumeration only: vulkaninfo draws nothing, so there is no rendering half to assert here
    // the way the GL probe has one. The replay leg below is this test's first real work, and the
    // renderer check after it is what names a refusal.
    let probe = run_in_guest(
        &guest,
        &format!(
            "VK_DRIVER_FILES={VENUS_ICD} \
             vulkaninfo --summary 2>/dev/null | grep deviceName | head -1"
        ),
        PROBE_DEADLINE,
        "the venus enumeration probe",
        "vulkaninfo",
    );
    eprintln!("venus probe: {}", probe.trim());
    assert!(
        probe.contains("Virtio-GPU Venus"),
        "venus did not enumerate: {probe}"
    );

    guest
        .scp_to_guest(&trace, "/tmp/replay.gfxr")
        .expect("pushing the gfxr fixture into the guest");

    for (name, icd, extra) in [
        ("venus", VENUS_ICD, ""),
        (
            "lavapipe",
            "/usr/share/vulkan/icd.d/lvp_icd.aarch64.json",
            "--remove-unsupported",
        ),
    ] {
        // gfxrecon-replay runs surfaceless over SSH (no reachable Wayland surface, so it auto-selects
        // VK_EXT_headless_surface) and never presents — the `present_surface -2` noise during this is
        // the seated DESKTOP compositor, unrelated. We grep its summary for the FPS line — gfxrecon
        // prints "Measured FPS", NOT "Replay FPS" (the old string was version-skewed and silently
        // failed the test, masked until --no-fail-fast actually ran it) — plus the device-mismatch
        // banner used just below.
        let out = run_in_guest(
            &guest,
            &format!(
                "mkdir -p /tmp/vksnap-{name} && env {base} \
                 VK_DRIVER_FILES={icd} \
                 /opt/gfxreconstruct/bin/gfxrecon-replay {extra} \
                 --screenshots 10,50,100,150,190 --screenshot-format png \
                 --screenshot-dir /tmp/vksnap-{name} /tmp/replay.gfxr 2>&1 \
                 | grep -E 'Measured FPS|Replay device info'"
            ),
            REPLAY_DEADLINE,
            &format!("the {name} vk replay"),
            "gfxrecon-replay",
        );
        eprintln!("{name} vk replay: {}", out.trim());
        assert!(
            out.contains("Measured FPS"),
            "{name} vk replay did not complete:\n{out}"
        );
        limina_test::renderer::assert_renderer_served(
            &guest.supervisor_log(),
            &format!("after the {name} vk replay"),
        );
        // The capture is from venus, so gfxrecon warns with the replay device info iff
        // the replay device differs. The reference leg MUST be on llvmpipe — a vacuous
        // venus-vs-venus comparison would pass while proving nothing (and FPS alone
        // can't tell: both legs are vsync-capped through the session's Wayland WSI).
        if name == "lavapipe" {
            assert!(
                out.contains("llvmpipe"),
                "the reference replay did not run on lavapipe (no device-mismatch info):\n{out}"
            );
        } else {
            assert!(
                !out.contains("Replay device info"),
                "the venus replay ran on a different device than the capture:\n{out}"
            );
        }
    }

    let venus_dir = guest.scratch_dir().join("vksnap-venus");
    let ref_dir = guest.scratch_dir().join("vksnap-lavapipe");
    guest
        .scp_from_guest("/tmp/vksnap-venus/*.png", &venus_dir)
        .expect("pulling venus vk snapshots");
    guest
        .scp_from_guest("/tmp/vksnap-lavapipe/*.png", &ref_dir)
        .expect("pulling lavapipe vk snapshots");
    compare_snapshot_dirs(&venus_dir, &ref_dir, 5);

    limina_test::renderer::assert_renderer_served(&guest.supervisor_log(), "at teardown");
    let outcome = guest
        .shutdown(Duration::from_secs(20))
        .expect("shutting down the guest");
    eprintln!("teardown outcome: {outcome:?}");
}
