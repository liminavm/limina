// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! The encoder's process.
//!
//! `limina-encoder --serve <label> <worker pid> <backend...>` is a launchd job named `<label>`. It
//! answers one worker, on one thread, and gives every session a thread of its own, so that an
//! encoder that never returns holds up nothing but its session.
//!
//! **Parking.** Whatever a session is asked has [`policy::DEADLINE`]. Past it the session is
//! *parked*: its thread, its surfaces and its lock stay exactly as they are, the worker is told, and
//! every later request gets the same answer. A parked process does not end when its worker does, nor
//! when it is asked to. Closing a hung session is what is to be avoided, and there is no telling
//! that it has come back to its senses.

use std::any::Any;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::process::ExitCode;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::Instant;

use limina_mach::{self as mach, MSG_TYPE_COPY_SEND, Mapping, Message, Port, ReceivePort};
use objc2_io_surface::IOSurfaceRef;

use crate::backend::{Backend, Input};
use crate::lock::Lock;
use crate::policy::{self, Openings, Plan, Target};
use crate::proto::{self, Answer, Frame, StreamSpec};

/// The first argument, without which this is somebody running the binary by hand.
pub const SERVE: &str = "--serve";

/// How long to wait for the worker that started this to say hello.
const HELLO_MS: u32 = 60_000;

/// `kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange`: two planes, limited range.
const NV12: u32 = u32::from_be_bytes(*b"420v");

pub fn main() -> ExitCode {
    // A panic in a session's thread must not close the session as it unwinds, and one anywhere else
    // must not leave half a process: it is a crash, and the worker sees one.
    std::panic::set_hook(Box::new(|_| std::process::abort()));
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (label, worker, backend) = match args.as_slice() {
        [serve, label, worker, backend @ ..] if serve == SERVE => {
            match (worker.parse::<libc::pid_t>(), Backend::from_args(backend)) {
                (Ok(worker), Ok(backend)) => (label, worker, backend),
                _ => return usage(),
            }
        }
        _ => return usage(),
    };
    let ended = serve(label, worker, backend);
    // Unloading the job ends its process, so it is the last thing done. By now nothing is open.
    // SAFETY: back to the default, for the signal launchd is about to send.
    unsafe { libc::signal(libc::SIGTERM, libc::SIG_DFL) };
    limina_launch::unload(label);
    match ended {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}

fn usage() -> ExitCode {
    eprintln!("limina-encoder is started by limina; it is of no use by hand");
    ExitCode::from(2)
}

/// Serve `worker` until it is gone. Returns only with no session open.
fn serve(label: &str, worker: libc::pid_t, backend: Backend) -> io::Result<()> {
    let private = ReceivePort::new()?;
    let to_self = private.make_send()?;
    // Before anything is said, so that a worker that died meanwhile is noticed too.
    watch(worker, to_self)?;
    backend.starting();
    let public = ReceivePort::check_in(label)?;
    welcome(&public, &private, worker, HELLO_MS)?;
    let mut server = Server {
        backend,
        slot: Slot::Empty,
        openings: Openings::new(Instant::now()),
    };
    // The public port is held to the end: a message to a name nobody serves starts the job again.
    server.attend(|| private.receive(None))
}

/// Take the worker's hello and give it the private port. Anyone may send to the public one.
fn welcome(
    public: &ReceivePort,
    private: &ReceivePort,
    worker: libc::pid_t,
    patience_ms: u32,
) -> io::Result<()> {
    loop {
        let Some((mut hello, sender)) = public.receive_from(Some(patience_ms))? else {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "nobody said hello"));
        };
        if sender != worker || hello.id != proto::HELLO {
            continue;
        }
        let Some(to) = hello.reply.take() else {
            continue;
        };
        let id = hello.id + mach::REPLY_ID_OFFSET;
        let answer = match proto::decode_hello(&hello.data) {
            Ok(proto::VERSION) => Answer::Done(std::process::id()),
            _ => Answer::Refused("it speaks another version of the protocol".into()),
        };
        let service = private.make_send()?;
        let ports = [(service.name(), MSG_TYPE_COPY_SEND)];
        return mach::reply(to, &Message::new(id, &answer.encode()), &ports);
    }
}

/// Have [`proto::QUIT`] sent to `to` when `worker` is gone, and when this process is told to end:
/// a signal has to wait for the frame that is being encoded, and a parked process ignores it.
fn watch(worker: libc::pid_t, to: Port) -> io::Result<()> {
    const SIGNALS: [i32; 3] = [libc::SIGTERM, libc::SIGINT, libc::SIGHUP];
    // SAFETY: plain syscalls; `kqueue` returns a descriptor nothing else owns.
    let queue = unsafe {
        let queue = libc::kqueue();
        if queue < 0 {
            return Err(io::Error::last_os_error());
        }
        OwnedFd::from_raw_fd(queue)
    };
    let event = |ident: usize, filter, fflags| libc::kevent {
        ident,
        filter,
        flags: libc::EV_ADD,
        fflags,
        data: 0,
        udata: std::ptr::null_mut(),
    };
    let add = |change: libc::kevent| {
        // SAFETY: one change, and no events asked for.
        let rc = unsafe {
            libc::kevent(
                queue.as_raw_fd(),
                &change,
                1,
                std::ptr::null_mut(),
                0,
                std::ptr::null(),
            )
        };
        if rc < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    };
    for signal in SIGNALS {
        // SAFETY: ignoring a signal, which is how kqueue gets to report it instead.
        unsafe { libc::signal(signal, libc::SIG_IGN) };
        add(event(signal as usize, libc::EVFILT_SIGNAL, 0))?;
    }
    let gone = match add(event(worker as usize, libc::EVFILT_PROC, libc::NOTE_EXIT)) {
        Ok(()) => false,
        Err(e) if e.raw_os_error() == Some(libc::ESRCH) => true,
        Err(e) => return Err(e),
    };
    std::thread::Builder::new()
        .name("encoder-watch".into())
        .spawn(move || {
            let quit = || {
                // The main thread serves the port for as long as there is a process.
                let _ = mach::send(&to, &Message::new(proto::QUIT, &[]), &[]);
            };
            if gone {
                quit();
            }
            loop {
                // SAFETY: an all-zero kevent is a valid buffer for one event.
                let mut got: libc::kevent = unsafe { std::mem::zeroed() };
                // SAFETY: waits for one event into `got`, with no timeout.
                let n = unsafe {
                    libc::kevent(
                        queue.as_raw_fd(),
                        std::ptr::null(),
                        0,
                        &mut got,
                        1,
                        std::ptr::null(),
                    )
                };
                if n > 0 {
                    quit();
                }
            }
        })?;
    Ok(())
}

struct Server {
    backend: Backend,
    slot: Slot,
    openings: Openings,
}

enum Slot {
    Empty,
    Open(Running),
    Parked {
        why: String,
        /// Everything the session had, kept as it is.
        _kept: Box<dyn Any + Send>,
    },
}

/// A session, on its thread.
struct Running {
    /// Dropped to have the session closed.
    work: Option<Sender<Job>>,
    done: Receiver<Answer>,
    lock: Lock,
}

struct Job {
    surface: Port,
    frame: Frame,
}

/// What came of waiting for a session.
enum Waited {
    Answered(Answer),
    /// It is parked, for this reason.
    Overdue(String),
}

impl Server {
    /// Answer what `receive` brings until the worker is gone or nothing more can come. A parked
    /// session has this go on for good.
    fn attend(
        &mut self,
        mut receive: impl FnMut() -> io::Result<Option<Message>>,
    ) -> io::Result<()> {
        loop {
            let mut message = match receive() {
                Ok(Some(message)) => message,
                Ok(None) => continue,
                // Without its port there is nothing to serve, and a parked process stays all the same.
                Err(e) if self.end() => return Err(e),
                Err(_) => {
                    std::thread::sleep(policy::DEADLINE);
                    continue;
                }
            };
            if message.id == proto::QUIT {
                if self.end() {
                    return Ok(());
                }
                continue;
            }
            let answer = self.answer(&mut message);
            if let Some(to) = message.reply.take() {
                let id = message.id + mach::REPLY_ID_OFFSET;
                // A worker that gave up, or went, is not there to hear it.
                let _ = mach::reply(to, &Message::new(id, &answer.encode()), &[]);
            }
        }
    }

    /// The worker is gone, or somebody asked. Whether this may end: not while parked.
    fn end(&mut self) -> bool {
        self.close();
        matches!(self.slot, Slot::Empty)
    }

    fn answer(&mut self, message: &mut Message) -> Answer {
        if let Slot::Parked { why, .. } = &self.slot {
            return Answer::Hung(why.clone());
        }
        let refused = |e: io::Error| Answer::Refused(e.to_string());
        match message.id {
            proto::OPEN => match (StreamSpec::decode(&message.data), message.ports.pop()) {
                (Ok(spec), Some(output)) => self.open(&spec, output),
                (Err(e), _) => refused(e),
                (_, None) => refused(io::Error::other("no memory to answer in")),
            },
            proto::ENCODE => match (Frame::decode(&message.data), message.ports.pop()) {
                (Ok(frame), Some(surface)) => self.encode(Job { surface, frame }),
                (Err(e), _) => refused(e),
                (_, None) => refused(io::Error::other("no surface to encode")),
            },
            proto::CLOSE => {
                self.close();
                match &self.slot {
                    Slot::Parked { why, .. } => Answer::Hung(why.clone()),
                    _ => Answer::Done(0),
                }
            }
            id => refused(io::Error::other(format!("no such request {id:#x}"))),
        }
    }

    fn open(&mut self, spec: &StreamSpec, output: Port) -> Answer {
        if matches!(self.slot, Slot::Open(_)) {
            return Answer::Refused("this VM is already encoding a video".into());
        }
        let plan = match Plan::new(spec) {
            Ok(plan) => plan,
            Err(why) => return Answer::Refused(why.into()),
        };
        // Before the lock and the count: neither is spent on what could not be had anyway.
        if let Err(why) = self.backend.available() {
            return Answer::Refused(why.into());
        }
        if !self.openings.take(Instant::now()) {
            return Answer::Refused("too many videos were started in a short time".into());
        }
        let lock = match Lock::take(self.backend.lock()) {
            Ok(lock) => lock,
            Err(why) => return Answer::Refused(why),
        };
        let output = match Mapping::map(&output, proto::OUTPUT_BYTES as u64) {
            Ok(output) => output,
            Err(e) => return Answer::Refused(format!("the memory to answer in: {e}")),
        };
        let (work, jobs) = channel();
        let (say, done) = channel();
        let backend = self.backend.clone();
        let started = std::thread::Builder::new()
            .name("encoder-session".into())
            .spawn(move || session(&backend, plan, &output, &jobs, &say));
        if let Err(e) = started {
            return Answer::Refused(format!("no thread for the session: {e}"));
        }
        self.slot = Slot::Open(Running {
            work: Some(work),
            done,
            lock,
        });
        match self.wait("starting a session") {
            Waited::Answered(Answer::Done(n)) => Answer::Done(n),
            Waited::Answered(other) => {
                // Its thread is over, and the lock goes with this.
                self.slot = Slot::Empty;
                other
            }
            Waited::Overdue(why) => Answer::Hung(why),
        }
    }

    fn encode(&mut self, job: Job) -> Answer {
        let Slot::Open(Running {
            work: Some(work), ..
        }) = &self.slot
        else {
            return Answer::Refused("no video is being encoded".into());
        };
        // Refused only if the thread is gone, and a thread that is gone took the process with it.
        let _ = work.send(job);
        match self.wait("encoding a frame") {
            Waited::Answered(answer) => answer,
            Waited::Overdue(why) => Answer::Hung(why),
        }
    }

    fn close(&mut self) {
        if let Slot::Open(running) = &mut self.slot {
            running.work = None;
            if let Waited::Answered(_) = self.wait("closing a session") {
                self.slot = Slot::Empty;
            }
        }
    }

    /// Wait for the session to answer, and park it if it does not.
    fn wait(&mut self, doing: &str) -> Waited {
        let Slot::Open(running) = &self.slot else {
            unreachable!("only an open session is waited for");
        };
        match running.done.recv_timeout(policy::DEADLINE) {
            Ok(answer) => Waited::Answered(answer),
            Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => {
                let why = format!(
                    "the video encoder stopped answering while {doing}; it is left alone until the \
                     Mac restarts"
                );
                let Slot::Open(mut running) = std::mem::replace(&mut self.slot, Slot::Empty) else {
                    unreachable!("it was open above");
                };
                running.lock.note(&format!(
                    "process {}, whose encoder stopped answering: it is left alone until the Mac \
                     restarts",
                    std::process::id()
                ));
                self.slot = Slot::Parked {
                    why: why.clone(),
                    _kept: Box::new(running),
                };
                Waited::Overdue(why)
            }
        }
    }
}

/// The session's thread: open, encode, close, each answered with one [`Answer`].
fn session(
    backend: &Backend,
    plan: Plan,
    output: &Mapping,
    jobs: &Receiver<Job>,
    say: &Sender<Answer>,
) {
    // The one that waits for these is the main thread, for as long as there is a process.
    let answer = |answer| {
        let _ = say.send(answer);
    };
    let mut session = match backend.open(&plan) {
        Ok(session) => session,
        Err(why) => return answer(Answer::Refused(why)),
    };
    answer(Answer::Done(0));
    while let Ok(Job { surface, frame }) = jobs.recv() {
        answer(match one(&mut *session, &plan, &surface, &frame) {
            Ok(coded) => {
                // SAFETY: `one` held the frame to the size of the mapping, which nothing else in
                // this process writes and the worker reads only once it is told of the frame.
                unsafe {
                    std::ptr::copy_nonoverlapping(coded.as_ptr(), output.as_ptr(), coded.len());
                }
                Answer::Done(coded.len() as u32)
            }
            Err(why) => Answer::Lost(why),
        });
    }
    drop(session);
    answer(Answer::Done(0));
}

fn one(
    session: &mut dyn crate::backend::Session,
    plan: &Plan,
    surface: &Port,
    frame: &Frame,
) -> Result<Vec<u8>, String> {
    let surface = IOSurfaceRef::lookup_from_mach_port(surface.name())
        .ok_or("what came with the frame is no surface")?;
    let shape = (
        surface.width(),
        surface.height(),
        surface.plane_count(),
        surface.pixel_format(),
    );
    if shape != (plan.width() as usize, plan.height() as usize, 2, NV12) {
        return Err("the frame is not of the stream's shape".into());
    }
    let room = (frame.room as usize).min(proto::OUTPUT_BYTES);
    let target = Target::new(&frame.rate);
    let coded = session.encode(&Input {
        surface: &surface,
        key: frame.key,
        target,
        room,
    })?;
    if coded.len() > room {
        return Err(format!(
            "the frame came to {} bytes, for {room} of room",
            coded.len()
        ));
    }
    Ok(coded)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Says hello as this process and returns what the server made of it, and what was heard.
    fn hello_to_one_serving(worker: libc::pid_t) -> (io::Result<()>, io::Result<Message>) {
        let (public, private) = (ReceivePort::new().unwrap(), ReceivePort::new().unwrap());
        let to = public.make_send().unwrap();
        let serving = std::thread::spawn(move || welcome(&public, &private, worker, 300));
        let hello = Message::new(proto::HELLO, &proto::encode_hello());
        let heard = mach::call(&to, &hello, &[], 1000);
        (serving.join().unwrap(), heard)
    }

    #[test]
    fn only_the_worker_that_started_it_is_given_the_port() {
        let me = std::process::id() as libc::pid_t;
        let (welcomed, heard) = hello_to_one_serving(me);
        welcomed.expect("the worker is welcome");
        assert_eq!(heard.expect("an answer").ports.len(), 1);

        let (welcomed, heard) = hello_to_one_serving(1);
        assert_eq!(welcomed.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert!(heard.is_err(), "somebody else was given the port");
    }

    /// A server whose port fails: how it ends, or `None` if it has not by the time it was asked
    /// for a message three times.
    fn with_a_broken_port(slot: Slot) -> Option<io::Result<()>> {
        let mut server = Server {
            backend: Backend::VideoToolbox,
            slot,
            openings: Openings::new(Instant::now()),
        };
        let mut asked = 0;
        let (tell, done) = channel::<Option<io::Result<()>>>();
        let ended = tell.clone();
        // Left behind when it does not end, as the process would be.
        std::thread::spawn(move || {
            let how = server.attend(|| {
                asked += 1;
                if asked == 3 {
                    let _ = tell.send(None);
                    loop {
                        std::thread::park();
                    }
                }
                Err(io::Error::other("a message too large"))
            });
            let _ = ended.send(Some(how));
        });
        done.recv_timeout(policy::DEADLINE * 4).expect("either")
    }

    #[test]
    fn a_port_that_fails_ends_the_process_unless_it_is_parked() {
        assert!(matches!(with_a_broken_port(Slot::Empty), Some(Err(_))));
        let parked = Slot::Parked {
            why: "it hung".into(),
            _kept: Box::new(()),
        };
        assert!(
            with_a_broken_port(parked).is_none(),
            "a hung session was closed"
        );
    }
}
