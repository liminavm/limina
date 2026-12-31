// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! The encoder's real process, started through launchd as the worker starts it, with the fake
//! encoder in it. No test here makes an encoder session of the Mac's.
//!
//! Skips where there is no gui domain to load a job into (an ssh session).

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use limina_encoder::backend::Backend;
use limina_encoder::client::{Helper, Lost};
use limina_encoder::lock::Lock;
use limina_encoder::policy::DEADLINE;
use limina_encoder::proto::{Frame, Profile, Rate, StreamSpec};
use limina_mach::Port;
use objc2_core_foundation::{CFDictionary, CFNumber, CFRetained, CFString, CFType};
use objc2_io_surface::{IOSurfaceLockOptions, IOSurfaceRef};

const SPEC: StreamSpec = StreamSpec {
    profile: Profile::Main,
    width: 64,
    height: 32,
};

/// One test's encoder, and its lock.
struct Rig {
    helper: Arc<Helper>,
    lock: PathBuf,
    /// Processes to end, whatever became of them.
    jobs: Vec<(libc::pid_t, String)>,
}

fn has_gui_domain() -> bool {
    // SAFETY: no arguments, no state.
    let domain = format!("gui/{}", unsafe { libc::getuid() });
    let there = Command::new("/bin/launchctl")
        .arg("print")
        .arg(domain)
        .output();
    let there = there.is_ok_and(|o| o.status.success());
    if !there {
        eprintln!("skipping: no gui domain to load a job into");
    }
    there
}

fn helper(does: &str, lock: &Path) -> Arc<Helper> {
    let backend = Backend::Fake {
        how: does.parse().unwrap(),
        lock: lock.to_owned(),
    };
    Helper::new(env!("CARGO_BIN_EXE_limina-encoder").into(), backend)
}

impl Rig {
    fn new(name: &str, does: &str) -> Rig {
        let lock = std::env::temp_dir().join(format!("limina-enc-{}-{name}", std::process::id()));
        Rig {
            helper: helper(does, &lock),
            lock,
            jobs: Vec::new(),
        }
    }

    /// Open a stream, however long a fresh binary takes to be let run.
    fn open(&mut self) -> limina_encoder::client::Stream {
        let stream = open(&self.helper);
        self.jobs
            .push(self.helper.job().expect("there is a process"));
        stream
    }
}

fn open(helper: &Arc<Helper>) -> limina_encoder::client::Stream {
    let deadline = Instant::now() + Duration::from_secs(110);
    loop {
        match helper.open(&SPEC) {
            Ok(stream) => return stream,
            Err(why) if why.contains("still starting") && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(why) => panic!("no stream: {why}"),
        }
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        for (pid, label) in &self.jobs {
            if alive(*pid) {
                // SAFETY: a process of this test's own, with nothing but the fake encoder in it.
                unsafe { libc::kill(*pid, libc::SIGKILL) };
            }
            limina_launch::unload(label);
        }
        let _ = std::fs::remove_file(&self.lock);
    }
}

fn alive(pid: libc::pid_t) -> bool {
    // SAFETY: signal 0 sends nothing.
    unsafe { libc::kill(pid, 0) == 0 }
}

fn ends(pid: libc::pid_t) -> bool {
    let deadline = Instant::now() + Duration::from_secs(20);
    while alive(pid) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    !alive(pid)
}

/// An NV12 surface of one luma and one chroma, and a right to it.
fn picture(width: i32, height: i32, luma: u8, chroma: u8) -> (CFRetained<IOSurfaceRef>, Port) {
    let number = |n: i32| CFNumber::new_i32(n);
    let nv12 = i32::from_be_bytes(*b"420v");
    let plane = |w: i32, h: i32, bytes: i32, offset: i32| {
        CFDictionary::from_slices(
            &[
                &*CFString::from_static_str("IOSurfacePlaneWidth"),
                &*CFString::from_static_str("IOSurfacePlaneHeight"),
                &*CFString::from_static_str("IOSurfacePlaneBytesPerElement"),
                &*CFString::from_static_str("IOSurfacePlaneBytesPerRow"),
                &*CFString::from_static_str("IOSurfacePlaneOffset"),
                &*CFString::from_static_str("IOSurfacePlaneSize"),
            ],
            &[
                &*number(w),
                &*number(h),
                &*number(bytes),
                &*number(width),
                &*number(offset),
                &*number(width * h),
            ],
        )
    };
    let planes = objc2_core_foundation::CFArray::from_retained_objects(&[
        plane(width, height, 1, 0),
        plane(width / 2, height / 2, 2, width * height),
    ]);
    let (w, h, format, size) = (
        number(width),
        number(height),
        number(nv12),
        number(width * height * 3 / 2),
    );
    let values: [&CFType; 5] = [&w, &h, &format, &size, &planes];
    let properties: CFRetained<CFDictionary<CFString, CFType>> = CFDictionary::from_slices(
        &[
            &*CFString::from_static_str("IOSurfaceWidth"),
            &*CFString::from_static_str("IOSurfaceHeight"),
            &*CFString::from_static_str("IOSurfacePixelFormat"),
            &*CFString::from_static_str("IOSurfaceAllocSize"),
            &*CFString::from_static_str("IOSurfacePlaneInfo"),
        ],
        &values,
    );
    // SAFETY: the keys are IOSurface's and the values of the types it documents for them.
    let surface = unsafe { IOSurfaceRef::new(properties.as_opaque()) }.expect("a surface");
    let how = IOSurfaceLockOptions::empty();
    // SAFETY: locked for writing around writes within each plane.
    unsafe {
        assert_eq!(surface.lock(how, std::ptr::null_mut()), 0);
        for (plane, value, rows) in [(0, luma, height), (1, chroma, height / 2)] {
            let base = surface.base_address_of_plane(plane).cast::<u8>().as_ptr();
            base.write_bytes(value, surface.bytes_per_row_of_plane(plane) * rows as usize);
        }
        surface.unlock(how, std::ptr::null_mut());
        let port = Port::from_send(surface.create_mach_port());
        (surface, port)
    }
}

fn frame(key: bool) -> Frame {
    let rate = Rate {
        bits_per_second: 4_000_000,
        frames: (30, 1),
    };
    Frame {
        key,
        rate,
        room: 4096,
    }
}

/// A frame of the stream's shape, as [`limina_encoder::client::Stream::encode`] takes it.
fn encode(stream: &mut limina_encoder::client::Stream) -> Result<Vec<u8>, Lost> {
    let (_surface, port) = picture(64, 32, 0x51, 0x90);
    stream.encode(&frame(true), port)
}

#[test]
fn a_frame_comes_back_as_what_the_encoder_made_of_its_picture() {
    if !has_gui_domain() {
        return;
    }
    let mut rig = Rig::new("succeed", "succeed");
    let mut stream = rig.open();
    let coded = encode(&mut stream).expect("encoded");
    assert_eq!(coded[..5], [0, 0, 0, 1, 0x67], "parameter sets come first");
    let text = String::from_utf8_lossy(&coded).into_owned();
    assert!(
        text.ends_with("frame=1 size=64x32 luma=51 chroma=90 bitrate=4000000"),
        "{text}"
    );
    let (_surface, port) = picture(64, 32, 0x20, 0x90);
    let coded = stream.encode(&frame(false), port).expect("encoded");
    assert_eq!(coded[..5], [0, 0, 0, 1, 0x61]);
    assert!(String::from_utf8_lossy(&coded).contains("frame=2 size=64x32 luma=20"));

    // A picture of another shape is not the stream's, and costs a frame and no more.
    let (_surface, port) = picture(32, 32, 0x20, 0x90);
    assert!(matches!(
        stream.encode(&frame(false), port),
        Err(Lost::Frame(_))
    ));
    encode(&mut stream).expect("the stream goes on");

    // The next stream is another session of the same process.
    let (pid, _) = rig.jobs[0].clone();
    drop(stream);
    let mut stream = rig.open();
    assert_eq!(rig.jobs[1].0, pid);
    let coded = encode(&mut stream).expect("encoded");
    assert!(String::from_utf8_lossy(&coded).contains("frame=1 "));
}

#[test]
fn a_lost_frame_and_one_too_long_leave_the_stream_open() {
    if !has_gui_domain() {
        return;
    }
    // Said by the process: the worker checks a length as well, by when the frame has been copied.
    let reasons = [
        "the fake encoder lost the frame",
        "the frame came to 4097 bytes",
    ];
    for (does, reason) in ["fail:2", "overflow:2"].into_iter().zip(reasons) {
        let mut rig = Rig::new(&does.replace(':', "-"), does);
        let mut stream = rig.open();
        encode(&mut stream).expect("the first is encoded");
        for _ in 0..2 {
            let lost = encode(&mut stream).expect_err("the rest are lost");
            let named = matches!(&lost, Lost::Frame(why) if why.contains(reason));
            assert!(named, "{does}: {lost:?}");
        }
        drop(stream);
        let mut stream = rig.open();
        encode(&mut stream).expect("and the encoder is as good as new");
    }
}

#[test]
fn one_vm_encodes_at_a_time() {
    if !has_gui_domain() {
        return;
    }
    let mut first = Rig::new("shared", "succeed");
    let mut second = Rig {
        helper: helper("succeed", &first.lock),
        lock: first.lock.clone(),
        jobs: vec![],
    };
    let stream = first.open();
    let refused = loop {
        match second.helper.open(&SPEC) {
            Err(why) if why.contains("still starting") => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(why) => break why,
            Ok(_) => panic!("two at once"),
        }
    };
    second
        .jobs
        .push(second.helper.job().expect("a refusal is no reason to go"));
    let (pid, _) = &first.jobs[0];
    assert!(
        refused.contains(&format!("in use by process {pid}")),
        "{refused}"
    );
    drop(stream);
    encode(&mut second.open()).expect("it is free now");
}

/// How long a stream that is refused with `reason` is held up first.
fn refused_after(helper: &Arc<Helper>, reason: &str) -> Duration {
    let asked = Instant::now();
    let why = helper.open(&SPEC).err().expect("there is nothing to open");
    assert!(why.contains(reason), "{why}");
    asked.elapsed()
}

/// Every frame asks for a stream until it gets one, so what each is held up for adds up.
#[test]
fn a_slow_start_holds_up_one_frame_and_no_more() {
    if !has_gui_domain() {
        return;
    }
    let mut rig = Rig::new("slow", "slow:6");
    let first = refused_after(&rig.helper, "still starting");
    assert!(first < Duration::from_secs(3), "{first:?}");
    for _ in 0..3 {
        let next = refused_after(&rig.helper, "still starting");
        assert!(next < Duration::from_millis(500), "{next:?}");
    }
    encode(&mut rig.open()).expect("and it is there in the end");
}

/// The patience runs from the start and not from the first frame, which a guest may ask for hours
/// after its VM was started.
#[test]
fn a_process_started_ahead_has_been_waited_for_by_the_first_frame() {
    if !has_gui_domain() {
        return;
    }
    let mut rig = Rig::new("ahead", "slow:4");
    rig.helper.warm_up();
    std::thread::sleep(Duration::from_millis(2500));
    let first = refused_after(&rig.helper, "still starting");
    assert!(first < Duration::from_millis(500), "{first:?}");
    rig.helper.warm_up();
    encode(&mut rig.open()).expect("and one process is all there is");
}

#[test]
fn a_process_that_ends_before_it_can_be_spoken_to_is_not_waited_for() {
    if !has_gui_domain() {
        return;
    }
    let backend = Backend::Fake {
        how: "succeed".parse().unwrap(),
        lock: "/nonexistent".into(),
    };
    let helper = Helper::new("/usr/bin/false".into(), backend);
    let asked = Instant::now();
    let why = loop {
        let why = helper.open(&SPEC).err().expect("nobody serves it");
        if !why.contains("still starting") {
            break why;
        }
        assert!(
            asked.elapsed() < Duration::from_secs(15),
            "still waited for"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(why.contains("ended"), "{why}");
}

#[test]
fn a_crash_is_forgiven_once() {
    if !has_gui_domain() {
        return;
    }
    let mut rig = Rig::new("crash", "crash:2");
    for _ in 0..2 {
        let mut stream = rig.open();
        encode(&mut stream).expect("the first is encoded");
        let lost = encode(&mut stream).expect_err("the process ended");
        assert!(matches!(lost, Lost::Stream(_)), "{lost:?}");
        let lost = encode(&mut stream).expect_err("and the stream with it");
        assert!(matches!(lost, Lost::Stream(_)), "{lost:?}");
    }
    assert_ne!(rig.jobs[0].0, rig.jobs[1].0, "another process");
    let why = rig.helper.open(&SPEC).err().expect("there is no third");
    assert!(why.contains("not for the first time"), "{why}");
    assert!(rig.helper.job().is_none());
    drop(Lock::take(&rig.lock).expect("a process that ended has no lock"));
}

#[test]
fn an_encoder_that_hangs_is_left_alone_with_its_lock() {
    if !has_gui_domain() {
        return;
    }
    let mut rig = Rig::new("hang", "hang:2");
    let mut stream = rig.open();
    let (pid, _) = rig.jobs[0].clone();
    encode(&mut stream).expect("the first is encoded");
    let asked = Instant::now();
    let lost = encode(&mut stream).expect_err("the second never comes");
    let took = asked.elapsed();
    assert!(
        matches!(&lost, Lost::Stream(why) if why.contains("until the Mac restarts")),
        "{lost:?}"
    );
    assert!(
        took >= DEADLINE && took < DEADLINE + Duration::from_secs(2),
        "{took:?}"
    );
    drop(stream);

    let asked = Instant::now();
    assert!(rig.helper.open(&SPEC).is_err(), "there is no other");
    // The lock would refuse a session, so a refusal alone does not say that none was started.
    assert!(rig.helper.job().is_none(), "another process was started");
    assert!(
        asked.elapsed() < Duration::from_secs(1),
        "and nobody waits for it"
    );

    // SAFETY: a process of this test's own.
    unsafe { libc::kill(pid, libc::SIGTERM) };
    std::thread::sleep(Duration::from_millis(500));
    assert!(alive(pid), "asked to end, it closed a hung session");
    let taken = Lock::take(&rig.lock).expect_err("it has the lock still");
    assert!(taken.contains("stopped answering"), "{taken}");
}

/// Which fake the test below is a worker for, in the process it starts of itself.
const WORKER: &str = "LIMINA_ENCODER_TEST_WORKER";

/// The process outlives nothing but a hang. Runs itself as the worker, which then just exits.
#[test]
fn it_goes_when_its_worker_does_unless_it_is_parked() {
    if !has_gui_domain() {
        return;
    }
    if let Some(does) = std::env::var_os(WORKER) {
        let (does, lock) = does.to_str().unwrap().split_once(' ').unwrap();
        let helper = helper(does, Path::new(lock));
        let mut stream = open(&helper);
        let (pid, label) = helper.job().unwrap();
        println!("JOB {pid} {label}");
        let _ = encode(&mut stream);
        // At once: a worker that is killed closes no stream.
        std::process::exit(0);
    }
    for (does, stays) in [("succeed", false), ("hang", true)] {
        let mut rig = Rig::new(&format!("orphan-{does}"), does);
        let out = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "it_goes_when_its_worker_does_unless_it_is_parked",
                "--nocapture",
            ])
            .env(WORKER, format!("{does} {}", rig.lock.display()))
            .output()
            .expect("run as the worker");
        let out = String::from_utf8_lossy(&out.stdout).into_owned();
        let job = out.split_once("JOB ").expect("it had a process").1;
        let mut words = job.split_whitespace();
        let pid = words.next().unwrap().parse().unwrap();
        rig.jobs.push((pid, words.next().unwrap().into()));
        if stays {
            std::thread::sleep(Duration::from_secs(1));
            assert!(alive(pid), "a hung session was closed");
            Lock::take(&rig.lock).expect_err("it has the lock still");
        } else {
            assert!(ends(pid), "it stayed with nobody to serve");
            Lock::take(&rig.lock).expect("the lock went with it");
        }
    }
}
