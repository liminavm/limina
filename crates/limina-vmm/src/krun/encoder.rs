// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! Hardware video encoding for the guest: the renderer's [`Encoders`] over the encoder's own
//! process (`limina-encoder`), and whether there is any.
//!
//! The renderer checks what the guest asked and holds its fences; the process picks the settings
//! and talks to the encoder. What is decided here is only whether the guest is told of one.

use std::ffi::OsStr;
use std::path::PathBuf;
use std::sync::Arc;

use limina_encoder::backend::{Backend, Fake};
use limina_encoder::client::{self, Helper};
use limina_encoder::policy;
use limina_encoder::proto::{Frame, Profile, Rate, StreamSpec};
use limina_mach::Port;
use virglrenderer::vrend::video::encoder::{
    Encoder, Encoders, Lost, Offer, Picture, Stream, Unavailable,
};
use virglrenderer::vrend::video::h264::H264Profile;

/// Puts the fake encoder where a real one would go, for a test: what it does, as
/// [`Fake`] reads it (`succeed`, `fail:3`, `hang`). Of no effect unless the VM's encoding is on.
const FAKE_ENV: &str = "LIMINA_VIDEO_ENCODE_FAKE";

/// `--video-encode`: what a guest is given.
#[derive(Clone, Copy, PartialEq, Eq, Debug, clap::ValueEnum)]
pub enum VideoEncode {
    /// An encoder, where this Mac has one.
    On,
    /// The offer of one, and a failure for every frame: for a session that was suspended with an
    /// encoder, whose VM has it turned off since. The guest was told of it and is not told again.
    Refuse,
}

/// The renderer's encoders for `asked`. `None` tells the guest of nothing.
pub fn encoders(asked: Option<VideoEncode>) -> Option<Arc<dyn Encoders>> {
    let backend = match asked? {
        VideoEncode::Refuse => {
            log::info!(
                "video encoding is off: the guest was told of an encoder before, and its frames fail"
            );
            return Some(Arc::new(Refusing));
        }
        VideoEncode::On => backend(std::env::var_os(FAKE_ENV).as_deref()),
    };
    if let Err(why) = backend.available() {
        log::warn!("video encoding is on for this VM, and there is none: {why}");
        return None;
    }
    let exe = encoder_exe()?;
    log::info!("video encoding is offered to the guest ({backend:?})");
    Some(Arc::new(Offered(Helper::new(exe, backend))))
}

/// Which encoder: the Mac's, unless a test asked for the fake.
fn backend(fake: Option<&OsStr>) -> Backend {
    let Some(fake) = fake else {
        return Backend::VideoToolbox;
    };
    match fake.to_str().unwrap_or_default().parse::<Fake>() {
        Ok(how) => {
            // One for all of this user's VMs, as the real one is.
            let lock = std::env::temp_dir().join("limina-video-encoder-fake.lock");
            Backend::Fake { how, lock }
        }
        Err(why) => {
            log::error!("{FAKE_ENV}: {why}");
            Backend::VideoToolbox
        }
    }
}

/// The encoder's binary, beside this one.
fn encoder_exe() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let exe = exe.parent()?.join("limina-encoder");
    if !exe.exists() {
        log::error!(
            "video encoding is on for this VM, and {} is not there",
            exe.display()
        );
        return None;
    }
    Some(exe)
}

const OFFER: Offer = Offer {
    max_width: policy::MAX_WIDTH,
    max_height: policy::MAX_HEIGHT,
};

struct Refusing;

impl Encoders for Refusing {
    fn offer(&self) -> Option<Offer> {
        Some(OFFER)
    }

    fn open(&self, _: &Stream) -> Result<Box<dyn Encoder>, Unavailable> {
        Err(Unavailable(
            "video encoding is turned off for this VM".into(),
        ))
    }
}

struct Offered(Arc<Helper>);

impl Encoders for Offered {
    fn offer(&self) -> Option<Offer> {
        Some(OFFER)
    }

    fn open(&self, stream: &Stream) -> Result<Box<dyn Encoder>, Unavailable> {
        let profile = match stream.profile {
            H264Profile::Baseline => Profile::Baseline,
            H264Profile::Main => Profile::Main,
            H264Profile::High => Profile::High,
        };
        let spec = StreamSpec {
            profile,
            width: stream.width,
            height: stream.height,
        };
        let stream = self.0.open(&spec).map_err(Unavailable)?;
        Ok(Box::new(Remote(stream)))
    }
}

struct Remote(client::Stream);

impl Encoder for Remote {
    fn encode(&mut self, picture: &Picture<'_>) -> Result<Vec<u8>, Lost> {
        let port = picture
            .surface
            .port()
            .ok_or_else(|| Lost::Frame("no Mach port for the frame's surface".into()))?;
        // SAFETY: `into_raw` gives up one send right, which this takes.
        let port = unsafe { Port::from_send(port.into_raw()) };
        let (num, den) = picture.rate.frames;
        let rate = Rate {
            bits_per_second: picture.rate.bits_per_second.get(),
            frames: (num.get(), den.get()),
        };
        let room = u32::try_from(picture.room).unwrap_or(u32::MAX);
        self.0
            .encode(
                &Frame {
                    key: picture.key,
                    rate,
                    room,
                },
                port,
            )
            .map_err(|lost| match lost {
                client::Lost::Frame(why) => Lost::Frame(why),
                client::Lost::Stream(why) => Lost::Stream(why),
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_vm_that_did_not_ask_offers_nothing() {
        assert!(encoders(None).is_none());
    }

    /// On, and still nothing: the Mac's encoder is not one to be used yet.
    #[test]
    fn without_the_fake_there_is_no_encoder_to_offer() {
        assert_eq!(backend(None), Backend::VideoToolbox);
        assert!(backend(None).available().is_err());
        assert_eq!(backend(Some(OsStr::new("sucede"))), Backend::VideoToolbox);
        let fake = backend(Some(OsStr::new("fail:3")));
        assert!(matches!(fake, Backend::Fake { how, .. } if how == "fail:3".parse().unwrap()));
    }

    #[test]
    fn a_vm_turned_off_since_it_was_suspended_offers_and_refuses() {
        let encoders = encoders(Some(VideoEncode::Refuse)).expect("the guest has seen the offer");
        assert_eq!(encoders.offer(), Some(OFFER));
        let stream = Stream {
            profile: H264Profile::Main,
            width: 64,
            height: 64,
        };
        assert!(encoders.open(&stream).is_err());
    }
}
