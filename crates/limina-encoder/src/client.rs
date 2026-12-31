// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! The worker's side: start the encoder's process, ask it for frames, and decide when to stop
//! asking.
//!
//! The process is started by [`Helper::warm_up`], or by the first stream, as a launchd job outside
//! this process's tree, and nothing here ever ends it: it goes by itself when this process does,
//! unless it is parked.
//!
//! **When it fails.** A process that ended took nothing with it that is still at work, so another is
//! started, once. One that is late may still have an encoder at work behind it: it is left alone and
//! none is started after it. Both hold for the life of the VM.

use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use limina_mach::{self as mach, Anonymous, MSG_TYPE_COPY_SEND, Message, Port, mach_port_t};

use crate::backend::Backend;
use crate::policy;
use crate::proto::{self, Answer, Frame, OUTPUT_BYTES, StreamSpec};
use crate::server::SERVE;

/// Labels (and Mach service names) of encoder jobs: this prefix, the worker's pid, a dot and a
/// count.
pub const JOB_PREFIX: &str = "eti.noronha.limina.encoder.";

/// How long a request may take. Longer than the process gives its encoder, so that it is the one to
/// say that an encoder hung.
const PATIENCE: Duration = Duration::from_secs(policy::DEADLINE.as_secs() + 2);

/// How long streams wait for a process to come up, all of them together, from when it was started.
/// It takes a fraction of a second, or a minute and more for a binary macOS has yet to scan, and a
/// guest's fences wait meanwhile, and what waits for those: past this its frames fail at once until
/// the process is there.
const START_PATIENCE: Duration = Duration::from_secs(2);

/// How long the process has to say hello, whoever is still waiting for it: so many times so many
/// ms, and between two of them it is asked whether there is still a process.
const HELLO: (u32, u32) = (120, 1_000);

/// How many more are started after one ended by itself.
const RESTARTS: u32 = 1;

/// The encoder's process, from the worker's side.
pub struct Helper {
    exe: PathBuf,
    backend: Backend,
    state: Mutex<State>,
}

struct State {
    process: Process,
    restarts: u32,
    /// Which process a [`Stream`] was opened on.
    generation: u32,
}

enum Process {
    /// None yet, or the last one ended.
    None,
    Starting {
        came: Receiver<io::Result<Up>>,
        /// Until when a stream waits for it.
        until: Instant,
    },
    Up(Up),
    /// There will be no other, for this reason.
    GivenUp(String),
}

struct Up {
    label: String,
    pid: libc::pid_t,
    service: Port,
}

/// Why a frame has no bytes.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Lost {
    /// The stream goes on, and may still be reading nothing of the frame's.
    Frame(String),
    /// The stream is over. The frame's surface may be read for as long as the Mac runs.
    Stream(String),
}

impl Helper {
    /// `exe` is the `limina-encoder` binary. Nothing is started yet.
    pub fn new(exe: PathBuf, backend: Backend) -> Arc<Helper> {
        let process = Process::None;
        let state = State {
            process,
            restarts: RESTARTS,
            generation: 0,
        };
        Arc::new(Helper {
            exe,
            backend,
            state: Mutex::new(state),
        })
    }

    /// Start the process now, and wait for nothing. The first stream then finds it there.
    pub fn warm_up(&self) {
        let mut state = self.lock();
        if let Process::None = state.process {
            state.process = self.start();
        }
    }

    /// The process there is, and the name of its launchd job: for a test or a log.
    pub fn job(&self) -> Option<(libc::pid_t, String)> {
        match &self.lock().process {
            Process::Up(up) => Some((up.pid, up.label.clone())),
            _ => None,
        }
    }

    /// Start a stream. One at a time, on the whole Mac.
    pub fn open(self: &Arc<Self>, spec: &StreamSpec) -> Result<Stream, String> {
        let mut state = self.lock();
        self.bring_up(&mut state)?;
        let shared = |e: io::Error| format!("no memory to share with the encoder: {e}");
        let output = Anonymous::new(OUTPUT_BYTES as u64).map_err(shared)?;
        let (entry, size) =
            mach::make_memory_entry(output.addr(), output.size()).map_err(shared)?;
        if size < OUTPUT_BYTES as u64 {
            return Err(shared(io::Error::other("the entry is short")));
        }
        match ask(&mut state, proto::OPEN, &spec.encode(), Some(entry.name())) {
            Ok(Answer::Done(_)) => {
                let generation = state.generation;
                drop(state);
                Ok(Stream {
                    helper: Arc::clone(self),
                    generation,
                    output,
                })
            }
            Ok(Answer::Lost(why) | Answer::Refused(why) | Answer::Hung(why)) | Err(why) => Err(why),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Have a process to talk to, or say why there is none.
    fn bring_up(&self, state: &mut State) -> Result<(), String> {
        if let Process::None = state.process {
            state.process = self.start();
        }
        let (started, until) = match &state.process {
            Process::Up(_) => return Ok(()),
            Process::GivenUp(why) => return Err(why.clone()),
            Process::Starting { came, until } => (came, *until),
            Process::None => unreachable!("started above"),
        };
        let came = loop {
            match started.try_recv() {
                Ok(came) => break came,
                Err(TryRecvError::Disconnected) => {
                    break Err(io::Error::other("the thread that starts it is gone"));
                }
                Err(TryRecvError::Empty) if Instant::now() >= until => {
                    return Err("the video encoder is still starting".into());
                }
                Err(TryRecvError::Empty) => std::thread::sleep(Duration::from_millis(5)),
            }
        };
        match came {
            Ok(up) => {
                log::info!("video encoder: process {} started ({})", up.pid, up.label);
                state.generation += 1;
                state.process = Process::Up(up);
                Ok(())
            }
            Err(e) => {
                let why = format!("the video encoder's process did not start: {e}");
                log::error!("{why}; this VM encodes no video");
                state.process = Process::GivenUp(why.clone());
                Err(why)
            }
        }
    }

    fn start(&self) -> Process {
        static STARTED: AtomicU32 = AtomicU32::new(0);
        let n = STARTED.fetch_add(1, Ordering::Relaxed);
        let label = format!("{JOB_PREFIX}{}.{n}", std::process::id());
        let (exe, backend) = (self.exe.clone(), self.backend.clone());
        let (say, came) = channel();
        let begin = move || {
            // Refused only when the VM is on its way out, and then the process sees it go.
            let _ = say.send(start(&exe, &backend, label));
        };
        // Without a thread there is nobody to say so either, and the channel is closed.
        let _ = std::thread::Builder::new()
            .name("encoder-start".into())
            .spawn(begin);
        Process::Starting {
            came,
            until: Instant::now() + START_PATIENCE,
        }
    }
}

fn start(exe: &std::path::Path, backend: &Backend, label: String) -> io::Result<Up> {
    let mut args = vec![
        SERVE.to_string(),
        label.clone(),
        std::process::id().to_string(),
    ];
    args.extend(backend.to_args().map_err(io::Error::other)?);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let plists = std::env::temp_dir().join("limina-launch");
    limina_launch::start_job(&label, exe, &args, &plists)?;
    let hello = || -> io::Result<Up> {
        let public = mach::look_up(&label)?;
        let hello = Message::new(proto::HELLO, &proto::encode_hello());
        let mut answer = mach::call_while(&public, &hello, &[], HELLO, || {
            if limina_launch::has_ended(&label) {
                return Err(io::Error::other("it ended before it said hello"));
            }
            Ok(())
        })?;
        match (Answer::decode(&answer.data)?, answer.ports.pop()) {
            (Answer::Done(pid), Some(service)) => Ok(Up {
                label: label.clone(),
                pid: pid as libc::pid_t,
                service,
            }),
            (Answer::Done(_), None) => Err(io::Error::other("it gave no port")),
            (Answer::Lost(why) | Answer::Refused(why) | Answer::Hung(why), _) => {
                Err(io::Error::other(why))
            }
        }
    };
    // One that never answered has no session: nothing was asked of it, and unloading it is safe.
    hello().inspect_err(|_| limina_launch::unload(&label))
}

/// Ask the process for something, and draw the conclusions when it does not answer. The error is
/// why there is no answer; the state then says what comes next.
fn ask(
    state: &mut State,
    id: i32,
    data: &[u8],
    port: Option<mach_port_t>,
) -> Result<Answer, String> {
    let Process::Up(up) = &state.process else {
        return Err("there is no encoder process".into());
    };
    let ports: Vec<_> = port
        .map(|port| (port, MSG_TYPE_COPY_SEND))
        .into_iter()
        .collect();
    let patience = PATIENCE.as_millis() as u32;
    let answer = mach::call(&up.service, &Message::new(id, data), &ports, patience)
        .and_then(|answer| Answer::decode(&answer.data));
    let e = match answer {
        Ok(Answer::Hung(why)) => {
            log::error!("video encoder (process {}): {why}", up.pid);
            state.process = Process::GivenUp(why.clone());
            return Ok(Answer::Hung(why));
        }
        Ok(answer) => return Ok(answer),
        Err(e) => e,
    };
    let (pid, label) = (up.pid, up.label.clone());
    let late = e.kind() == io::ErrorKind::TimedOut;
    if late || !gone(pid) {
        let why = "the video encoder's process stopped answering; it is left alone until the Mac \
                   restarts"
            .to_string();
        log::error!("video encoder: process {pid}: {e}; {why}");
        state.process = Process::GivenUp(why.clone());
        return Err(why);
    }
    // It ended in the middle, so it did not unload its job. There is no process left to end.
    limina_launch::unload(&label);
    let why = format!("the video encoder's process ({pid}) ended");
    if state.restarts > 0 {
        log::error!("{why}; the next frame starts another");
        state.restarts -= 1;
        state.process = Process::None;
    } else {
        log::error!("{why} again; this VM encodes no more video");
        state.process = Process::GivenUp(format!("{why}, not for the first time"));
    }
    Err(why)
}

/// Whether the process is gone, giving it a moment to be: its ports go before it does.
fn gone(pid: libc::pid_t) -> bool {
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        // SAFETY: signal 0 sends nothing.
        let there = unsafe { libc::kill(pid, 0) } == 0;
        if !there {
            return io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A stream being encoded. Dropping it closes it, and leaves the encoder to the next.
pub struct Stream {
    helper: Arc<Helper>,
    generation: u32,
    /// Where the coded frames come back.
    output: Anonymous,
}

impl Stream {
    /// Encode the frame on `surface`, a right this takes.
    pub fn encode(&mut self, frame: &Frame, surface: Port) -> Result<Vec<u8>, Lost> {
        let mut state = self.helper.lock();
        if state.generation != self.generation || !matches!(state.process, Process::Up(_)) {
            return Err(Lost::Stream("its encoder is gone".into()));
        }
        let room = frame.room.min(OUTPUT_BYTES as u32);
        let frame = Frame { room, ..*frame };
        let answer = ask(
            &mut state,
            proto::ENCODE,
            &frame.encode(),
            Some(surface.name()),
        );
        match answer {
            Ok(Answer::Done(len)) if len <= room => {
                let mut coded = vec![0; len as usize];
                // SAFETY: `len` is within the memory this owns, which the encoder's process writes
                // only while it is asked for a frame.
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        self.output.as_ptr(),
                        coded.as_mut_ptr(),
                        coded.len(),
                    );
                }
                Ok(coded)
            }
            Ok(Answer::Done(len)) => Err(Lost::Frame(format!("{len} bytes, for {room} of room"))),
            Ok(Answer::Lost(why)) => Err(Lost::Frame(why)),
            Ok(Answer::Refused(why) | Answer::Hung(why)) | Err(why) => Err(Lost::Stream(why)),
        }
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        let mut state = self.helper.lock();
        if state.generation == self.generation
            && matches!(state.process, Process::Up(_))
            && let Err(why) = ask(&mut state, proto::CLOSE, &[], None)
        {
            log::warn!("video encoder: a stream could not be closed: {why}");
        }
    }
}
