// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! What encodes.
//!
//! [`Backend::VideoToolbox`] is a name and no more: no setting of it has been cleared on any Mac, so
//! it is never available and there is no code that would make a session. [`Backend::Fake`] encodes
//! nothing and is what the tests drive, misbehaving in each way the rest has to survive.

use std::path::{Path, PathBuf};
use std::time::Duration;

use objc2_io_surface::{IOSurfaceLockOptions, IOSurfaceRef};

use crate::lock;
use crate::policy::{Plan, Target};

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Backend {
    VideoToolbox,
    Fake {
        how: Fake,
        /// The lock it takes in place of the real encoder's, which is not its to hold.
        lock: PathBuf,
    },
}

/// What the fake does with its frames.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Fake {
    pub does: Act,
    /// The first of a session's frames it does it to, from 1. The ones before are encoded. For
    /// [`Act::Slow`], the seconds the process takes to come up.
    pub from: u32,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Act {
    /// Encode every frame.
    Succeed,
    /// Lose the frame and go on.
    Fail,
    /// Return more than there is room for.
    Overflow,
    /// End the process.
    Crash,
    /// Never return.
    Hang,
    /// Take long to start, as a binary macOS has yet to scan does, and then encode every frame.
    Slow,
}

const ACTS: [(&str, Act); 6] = [
    ("succeed", Act::Succeed),
    ("fail", Act::Fail),
    ("overflow", Act::Overflow),
    ("crash", Act::Crash),
    ("hang", Act::Hang),
    ("slow", Act::Slow),
];

impl std::str::FromStr for Fake {
    type Err = String;

    /// `fail`, or `fail:3` for the third frame on.
    fn from_str(s: &str) -> Result<Fake, String> {
        let (name, from) = s.split_once(':').unwrap_or((s, "1"));
        let does = ACTS.iter().find(|(n, _)| *n == name).map(|(_, act)| *act);
        let from = from.parse().ok().filter(|n| *n > 0);
        match (does, from) {
            (Some(does), Some(from)) => Ok(Fake { does, from }),
            _ => Err(format!(
                "{s:?} is none of {}, with the first frame it happens to (for slow, the \
                 seconds it takes) after a colon",
                ACTS.map(|(n, _)| n).join(", ")
            )),
        }
    }
}

impl std::fmt::Display for Fake {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (name, _) = ACTS
            .iter()
            .find(|(_, act)| *act == self.does)
            .expect("every act is there");
        write!(f, "{name}:{}", self.from)
    }
}

/// How the process is told which: the arguments after the label and the worker.
const REAL_ARG: &str = "videotoolbox";
const FAKE_ARG: &str = "fake";

impl Backend {
    /// Whether a guest may be offered an encoder that this would be. Asked by the worker, before
    /// there is a process.
    pub fn available(&self) -> Result<(), &'static str> {
        match self {
            Backend::VideoToolbox => {
                Err("no encoder setting has been cleared for use on this Mac yet")
            }
            Backend::Fake { .. } => Ok(()),
        }
    }

    pub fn lock(&self) -> &Path {
        match self {
            Backend::VideoToolbox => Path::new(lock::REAL),
            Backend::Fake { lock, .. } => lock,
        }
    }

    pub fn to_args(&self) -> Result<Vec<String>, String> {
        match self {
            Backend::VideoToolbox => Ok(vec![REAL_ARG.into()]),
            Backend::Fake { how, lock } => {
                let lock = lock
                    .to_str()
                    .ok_or("the fake encoder's lock is not UTF-8")?;
                Ok(vec![FAKE_ARG.into(), how.to_string(), lock.into()])
            }
        }
    }

    pub fn from_args(args: &[String]) -> Result<Backend, String> {
        match args {
            [real] if real == REAL_ARG => Ok(Backend::VideoToolbox),
            [fake, how, lock] if fake == FAKE_ARG => Ok(Backend::Fake {
                how: how.parse()?,
                lock: lock.into(),
            }),
            _ => Err(format!("{args:?} names no encoder")),
        }
    }

    /// Called as the process comes up, before it can be spoken to.
    pub fn starting(&self) {
        if let Backend::Fake { how, .. } = self
            && how.does == Act::Slow
        {
            std::thread::sleep(Duration::from_secs(how.from.into()));
        }
    }

    /// Start a session. The caller has the lock.
    pub fn open(&self, plan: &Plan) -> Result<Box<dyn Session>, String> {
        self.available()?;
        match self {
            Backend::VideoToolbox => unreachable!("never available"),
            Backend::Fake { how, .. } => Ok(Box::new(FakeSession {
                how: *how,
                plan: *plan,
                frames: 0,
            })),
        }
    }
}

/// One frame, checked: a surface of the plan's shape.
pub struct Input<'a> {
    pub surface: &'a IOSurfaceRef,
    pub key: bool,
    pub target: Target,
    /// The most bytes there is a use for.
    pub room: usize,
}

/// An encoder session. Made, used and dropped on one thread; dropping it closes it, which after a
/// call that never returned must not happen.
pub trait Session {
    /// Encode one frame, and return its access unit: Annex B, with parameter sets before an IDR.
    fn encode(&mut self, input: &Input<'_>) -> Result<Vec<u8>, String>;
}

struct FakeSession {
    how: Fake,
    plan: Plan,
    frames: u32,
}

impl Session for FakeSession {
    fn encode(&mut self, input: &Input<'_>) -> Result<Vec<u8>, String> {
        self.frames += 1;
        let mut coded = fake_unit(&self.plan, input, self.frames)?;
        if self.frames < self.how.from {
            return Ok(coded);
        }
        match self.how.does {
            Act::Succeed | Act::Slow => {}
            Act::Fail => return Err("the fake encoder lost the frame".into()),
            Act::Overflow => coded.resize(input.room + 1, 0xff),
            // By a signal, as a crash is, but one macOS writes no crash report for.
            // SAFETY: a signal to this process.
            Act::Crash => unsafe {
                libc::kill(libc::getpid(), libc::SIGKILL);
            },
            Act::Hang => loop {
                std::thread::park();
            },
        }
        Ok(coded)
    }
}

/// An access unit that is framed as a real one is and says in plain text what it is of, so that a
/// test at the other end can tell that the right picture went in.
fn fake_unit(plan: &Plan, input: &Input<'_>, frame: u32) -> Result<Vec<u8>, String> {
    let (luma, chroma) = (first_byte(input.surface, 0)?, first_byte(input.surface, 1)?);
    let kinds: &[u8] = if input.key { &[7, 8, 5] } else { &[1] };
    let mut out = Vec::new();
    for kind in kinds {
        out.extend_from_slice(&[0, 0, 0, 1, 0x60 | kind]);
        out.extend_from_slice(b"fake");
    }
    let text = format!(
        " frame={frame} size={}x{} luma={luma:02x} chroma={chroma:02x} bitrate={}",
        plan.width(),
        plan.height(),
        input.target.bits_per_second()
    );
    out.extend_from_slice(text.as_bytes());
    Ok(out)
}

fn first_byte(surface: &IOSurfaceRef, plane: usize) -> Result<u8, String> {
    let how = IOSurfaceLockOptions::ReadOnly;
    // SAFETY: a lock for reading, balanced below; no seed is asked for.
    if unsafe { surface.lock(how, std::ptr::null_mut()) } != 0 {
        return Err("the surface could not be locked".into());
    }
    let base = surface.base_address_of_plane(plane).cast::<u8>();
    // SAFETY: the surface is locked and has the plane, whose first row starts here.
    let byte = unsafe { base.as_ptr().read_volatile() };
    // SAFETY: balances the lock above.
    unsafe { surface.unlock(how, std::ptr::null_mut()) };
    Ok(byte)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake(how: &str) -> Backend {
        Backend::Fake {
            how: how.parse().unwrap(),
            lock: "/tmp/x y".into(),
        }
    }

    #[test]
    fn a_backend_survives_being_passed_to_the_process() {
        for backend in [Backend::VideoToolbox, fake("hang"), fake("crash:3")] {
            let args = backend.to_args().unwrap();
            assert_eq!(Backend::from_args(&args).unwrap(), backend);
        }
        for bad in ["", "succeeds", "fail:0", "fail:x", "fail:"] {
            assert!(bad.parse::<Fake>().is_err(), "{bad:?}");
        }
        let args = |args: &[&str]| Backend::from_args(&args.map_to_strings());
        assert!(args(&[]).is_err());
        assert!(args(&["fake"]).is_err());
        assert!(
            args(&["videotoolbox", "VariableBitRate"]).is_err(),
            "no setting is taken"
        );
    }

    trait MapToStrings {
        fn map_to_strings(&self) -> Vec<String>;
    }

    impl MapToStrings for [&str] {
        fn map_to_strings(&self) -> Vec<String> {
            self.iter().map(|s| s.to_string()).collect()
        }
    }

    /// There is no real encoder. This fails the day somebody makes one available, and whoever does
    /// has read why it was not.
    #[test]
    fn the_real_encoder_is_not_available() {
        assert!(Backend::VideoToolbox.available().is_err());
        let spec = crate::proto::StreamSpec {
            profile: crate::proto::Profile::Main,
            width: 64,
            height: 64,
        };
        let plan = Plan::new(&spec).unwrap();
        assert!(Backend::VideoToolbox.open(&plan).is_err());
    }
}
