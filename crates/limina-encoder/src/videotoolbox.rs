// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! The Mac's own H.264 encoder.
//!
//! Every property set here is part of [`Setting::H264AverageBitrate`] and was tried as a whole. One
//! that is not here hung the encoder hardware and took the Mac with it, so **a property is never
//! added in passing**: `VariableBitRate` and the `VBV*` keys must not appear in this file, which a
//! test holds it to, and any other goes up in small steps on a Mac that may go down.
//!
//! One frame is in the encoder at a time: [`Session::encode`] returns with its frame coded.

use std::ffi::c_void;
use std::ptr::{NonNull, null, null_mut};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::Duration;

use objc2_core_foundation::{
    CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType, kCFBooleanFalse,
    kCFBooleanTrue,
};
use objc2_io_surface::IOSurfaceRef;

use crate::backend::{Input, Session};
use crate::policy::{Plan, Setting, Target};
use crate::proto::Profile;
use crate::sps;

type OSStatus = i32;

/// `CMTime`.
#[repr(C)]
#[derive(Clone, Copy)]
struct Time {
    value: i64,
    timescale: i32,
    flags: u32,
    epoch: i64,
}

/// `kCMTimeFlags_Valid`.
const VALID: u32 = 1;

impl Time {
    const INVALID: Time = Time {
        value: 0,
        timescale: 0,
        flags: 0,
        epoch: 0,
    };
}

/// A `VTCompressionSessionRef`, `CVPixelBufferRef`, `CMSampleBufferRef` and the like.
type Ref = *mut c_void;

type OutputCallback =
    extern "C" fn(refcon: *mut c_void, frame: *mut c_void, OSStatus, info: u32, sample: Ref);

/// `kCMVideoCodecType_H264`.
const H264: u32 = u32::from_be_bytes(*b"avc1");
/// `kVTEncodeInfo_FrameDropped`.
const DROPPED: u32 = 1 << 1;

#[link(name = "VideoToolbox", kind = "framework")]
unsafe extern "C" {
    static kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder: &'static CFString;
    static kVTCompressionPropertyKey_RealTime: &'static CFString;
    static kVTCompressionPropertyKey_AllowFrameReordering: &'static CFString;
    static kVTCompressionPropertyKey_MaxKeyFrameInterval: &'static CFString;
    static kVTCompressionPropertyKey_ExpectedFrameRate: &'static CFString;
    static kVTCompressionPropertyKey_AverageBitRate: &'static CFString;
    static kVTCompressionPropertyKey_ProfileLevel: &'static CFString;
    static kVTProfileLevel_H264_ConstrainedBaseline_AutoLevel: &'static CFString;
    static kVTProfileLevel_H264_Main_AutoLevel: &'static CFString;
    static kVTProfileLevel_H264_High_AutoLevel: &'static CFString;
    static kVTEncodeFrameOptionKey_ForceKeyFrame: &'static CFString;

    fn VTCompressionSessionCreate(
        allocator: *const c_void,
        width: i32,
        height: i32,
        codec: u32,
        specification: *const CFDictionary,
        source_attributes: *const CFDictionary,
        compressed_allocator: *const c_void,
        callback: OutputCallback,
        refcon: *mut c_void,
        out: *mut Ref,
    ) -> OSStatus;
    fn VTSessionSetProperty(session: Ref, key: &CFString, value: &CFType) -> OSStatus;
    fn VTCompressionSessionPrepareToEncodeFrames(session: Ref) -> OSStatus;
    fn VTCompressionSessionEncodeFrame(
        session: Ref,
        image: Ref,
        at: Time,
        duration: Time,
        properties: *const CFDictionary,
        frame: *mut c_void,
        info: *mut u32,
    ) -> OSStatus;
    fn VTCompressionSessionCompleteFrames(session: Ref, until: Time) -> OSStatus;
    fn VTCompressionSessionInvalidate(session: Ref);
}

#[link(name = "CoreVideo", kind = "framework")]
unsafe extern "C" {
    fn CVPixelBufferCreateWithIOSurface(
        allocator: *const c_void,
        surface: &IOSurfaceRef,
        attributes: *const CFDictionary,
        out: *mut Ref,
    ) -> i32;
}

#[link(name = "CoreMedia", kind = "framework")]
unsafe extern "C" {
    fn CMSampleBufferGetDataBuffer(sample: Ref) -> Ref;
    fn CMSampleBufferGetFormatDescription(sample: Ref) -> Ref;
    fn CMBlockBufferGetDataLength(block: Ref) -> usize;
    fn CMBlockBufferCopyDataBytes(
        block: Ref,
        offset: usize,
        length: usize,
        to: *mut c_void,
    ) -> OSStatus;
    fn CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
        description: Ref,
        index: usize,
        set: *mut *const u8,
        size: *mut usize,
        count: *mut usize,
        length_bytes: *mut i32,
    ) -> OSStatus;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(object: *const c_void);
}

/// A reference this holds and lets go of.
struct Held(NonNull<c_void>);

impl Held {
    /// What a create function left in `out`, which is ours.
    fn new(what: &str, status: i32, out: Ref) -> Result<Held, String> {
        match NonNull::new(out) {
            Some(object) if status == 0 => Ok(Held(object)),
            _ => Err(format!("{what} failed ({status})")),
        }
    }

    fn get(&self) -> Ref {
        self.0.as_ptr()
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        // SAFETY: a CoreFoundation object, whose one reference this is.
        unsafe { CFRelease(self.get()) };
    }
}

/// What the encoder made of a frame.
type Coded = Result<Vec<u8>, String>;

pub struct Encoder {
    session: Held,
    /// What the callback is handed. The encoder has its address until the session is invalidated.
    _say: Box<Sender<Coded>>,
    coded: Receiver<Coded>,
    target: Option<Target>,
    frames: i64,
}

/// How long a frame may take before the encoder is told that no more are coming. Without
/// reordering it should hold none back; one that is, would otherwise never come.
const HELD_BACK: Duration = Duration::from_millis(500);

/// Frames are encoded as they come, so their times only have to go up: a count, at this rate.
const TIMESCALE: i32 = 60;

fn yes() -> &'static CFBoolean {
    // SAFETY: a constant of CoreFoundation's.
    unsafe { kCFBooleanTrue }.expect("CoreFoundation has a true")
}

fn no() -> &'static CFBoolean {
    // SAFETY: as above.
    unsafe { kCFBooleanFalse }.expect("CoreFoundation has a false")
}

fn dictionary(key: &CFString, value: &CFType) -> CFRetained<CFDictionary<CFString, CFType>> {
    CFDictionary::from_slices(&[key], &[value])
}

impl Encoder {
    pub fn open(plan: &Plan) -> Result<Encoder, String> {
        let Setting::H264AverageBitrate = plan.setting();
        let (say, coded) = channel();
        let say = Box::new(say);
        // SAFETY: the key is a constant string of the framework's, as is every key below.
        let specification = dictionary(
            unsafe { kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder },
            yes(),
        );
        let mut out = null_mut();
        // SAFETY: the callback matches the type, and what it is handed is in the returned value,
        // whose `Drop` invalidates the session before letting go of it.
        let status = unsafe {
            VTCompressionSessionCreate(
                null(),
                plan.width() as i32,
                plan.height() as i32,
                H264,
                specification.as_opaque(),
                null(),
                null(),
                finished,
                (&raw const *say).cast_mut().cast(),
                &mut out,
            )
        };
        let session = Held::new("making an encoder session", status, out)?;
        let encoder = Encoder {
            session,
            _say: say,
            coded,
            target: None,
            frames: 0,
        };
        // SAFETY: constants of the framework's.
        unsafe {
            let profile = match plan.profile() {
                Profile::Baseline => kVTProfileLevel_H264_ConstrainedBaseline_AutoLevel,
                Profile::Main => kVTProfileLevel_H264_Main_AutoLevel,
                Profile::High => kVTProfileLevel_H264_High_AutoLevel,
            };
            // In real time the encoder slows down after some 180 frames, to 25 ms for one of 1080p:
            // it counts on being given the next before it is done with the last, and here it is not.
            encoder.set(kVTCompressionPropertyKey_RealTime, no())?;
            encoder.set(kVTCompressionPropertyKey_AllowFrameReordering, no())?;
            // Key frames come when the guest asks for one.
            let never = CFNumber::new_i32(1 << 30);
            encoder.set(kVTCompressionPropertyKey_MaxKeyFrameInterval, &never)?;
            encoder.set(kVTCompressionPropertyKey_ProfileLevel, profile)?;
        }
        Ok(encoder)
    }

    fn set(&self, key: &CFString, value: &CFType) -> Result<(), String> {
        // SAFETY: a live session, and a value of the type its key takes.
        match unsafe { VTSessionSetProperty(self.session.get(), key, value) } {
            0 => Ok(()),
            status => Err(format!("the encoder would not take {key} ({status})")),
        }
    }

    /// Give the encoder the rate this frame asks for, if it is another.
    fn aim(&mut self, target: Target) -> Result<(), String> {
        if self.target == Some(target) {
            return Ok(());
        }
        let bits = CFNumber::new_i32(target.bits_per_second() as i32);
        let frames = CFNumber::new_i32(target.frames_per_second() as i32);
        // SAFETY: constants of the framework's.
        unsafe {
            self.set(kVTCompressionPropertyKey_ExpectedFrameRate, &frames)?;
            self.set(kVTCompressionPropertyKey_AverageBitRate, &bits)?;
        }
        if self.target.replace(target).is_none() {
            // SAFETY: a live session.
            let status = unsafe { VTCompressionSessionPrepareToEncodeFrames(self.session.get()) };
            if status != 0 {
                return Err(format!("the encoder would not get ready ({status})"));
            }
        }
        Ok(())
    }
}

impl Session for Encoder {
    fn encode(&mut self, input: &Input<'_>) -> Result<Vec<u8>, String> {
        self.aim(input.target)?;
        let mut image = null_mut();
        // SAFETY: a live surface, which the buffer holds on to.
        let status =
            unsafe { CVPixelBufferCreateWithIOSurface(null(), input.surface, null(), &mut image) };
        let image = Held::new("wrapping the frame", status, image)?;
        // SAFETY: a constant of the framework's.
        let forced = input
            .key
            .then(|| dictionary(unsafe { kVTEncodeFrameOptionKey_ForceKeyFrame }, yes()));
        let properties = forced
            .as_ref()
            .map_or(null(), |d| d.as_opaque() as *const _);
        let time = |value| Time {
            value,
            timescale: TIMESCALE,
            flags: VALID,
            epoch: 0,
        };
        // SAFETY: a live session and image; the encoder holds on to what it needs.
        let status = unsafe {
            VTCompressionSessionEncodeFrame(
                self.session.get(),
                image.get(),
                time(self.frames),
                time(1),
                properties,
                null_mut(),
                null_mut(),
            )
        };
        self.frames += 1;
        if status != 0 {
            return Err(format!("the encoder would not take the frame ({status})"));
        }
        let coded = match self.coded.recv_timeout(HELD_BACK) {
            Err(RecvTimeoutError::Timeout) => {
                // SAFETY: a live session. Returns with every frame answered, or not at all, which
                // is for the process to find overdue.
                unsafe { VTCompressionSessionCompleteFrames(self.session.get(), Time::INVALID) };
                self.coded.try_recv().ok()
            }
            heard => heard.ok(),
        };
        let coded = coded.ok_or("the encoder said nothing of the frame")??;
        if input.key && coded.get(4).is_none_or(|header| header & 0x1f != SPS) {
            return Err("the encoder made no key frame where one was asked for".into());
        }
        Ok(coded)
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: a live session, which calls back no more after this. `encode` leaves no frame in
        // it, short of one the encoder said nothing about.
        unsafe { VTCompressionSessionInvalidate(self.session.get()) };
    }
}

extern "C" fn finished(say: *mut c_void, _: *mut c_void, status: OSStatus, info: u32, sample: Ref) {
    // SAFETY: what `open` gave, alive for as long as the session is. `Sender` may be used from any
    // thread.
    let say = unsafe { &*say.cast::<Sender<Coded>>() };
    let coded = if status != 0 {
        Err(format!("the encoder failed the frame ({status})"))
    } else if info & DROPPED != 0 || sample.is_null() {
        Err("the encoder dropped the frame".into())
    } else {
        // SAFETY: a sample buffer, alive for this call.
        unsafe { access_unit(sample) }
    };
    // The other end goes only with the session.
    let _ = say.send(coded);
}

/// `nal_unit_type` of a slice of an IDR picture, and of a sequence parameter set.
const IDR: u8 = 5;
const SPS: u8 = 7;

/// The frame in Annex B, with the parameter sets in front if it is an IDR.
///
/// # Safety
/// `sample` is a live `CMSampleBufferRef` of H.264.
unsafe fn access_unit(sample: Ref) -> Coded {
    // SAFETY: as the caller promises. What is got is the sample's, and alive with it.
    let (block, description) = unsafe {
        (
            CMSampleBufferGetDataBuffer(sample),
            CMSampleBufferGetFormatDescription(sample),
        )
    };
    if block.is_null() || description.is_null() {
        return Err("the encoder returned a frame with nothing in it".into());
    }
    // SAFETY: a live block buffer.
    let mut units = vec![0u8; unsafe { CMBlockBufferGetDataLength(block) }];
    // SAFETY: as long as the block's data.
    let status =
        unsafe { CMBlockBufferCopyDataBytes(block, 0, units.len(), units.as_mut_ptr().cast()) };
    if status != 0 {
        return Err(format!("the coded frame could not be read ({status})"));
    }
    let set = |index| {
        let (mut data, mut size, mut count, mut length) = (null(), 0, 0, 0);
        // SAFETY: a live description, and somewhere for each answer.
        let status = unsafe {
            CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                description,
                index,
                &mut data,
                &mut size,
                &mut count,
                &mut length,
            )
        };
        if status != 0 || data.is_null() {
            return Err(format!(
                "parameter set {index} could not be read ({status})"
            ));
        }
        // SAFETY: the description's own bytes, alive with it.
        let data = unsafe { std::slice::from_raw_parts(data, size) }.to_vec();
        Ok((data, count, length))
    };
    let (first, count, length) = set(0)?;
    if length != 4 {
        return Err(format!("the encoder's lengths are {length} bytes long"));
    }
    if !start_codes(&mut units)? {
        return Ok(units);
    }
    let mut out = Vec::with_capacity(units.len() + 256);
    let mut put = |set: &[u8]| {
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(set);
    };
    put(&sps::in_order(&first).unwrap_or(first));
    for index in 1..count {
        put(&set(index)?.0);
    }
    out.extend_from_slice(&units);
    Ok(out)
}

/// Put a start code in place of each unit's length, which is as long, and say whether the units
/// have an IDR among them.
fn start_codes(units: &mut [u8]) -> Result<bool, String> {
    let (mut at, mut idr) = (0, false);
    while at < units.len() {
        let unit = units[at..].first_chunk::<4>().and_then(|length| {
            let end = (at + 4).checked_add(u32::from_be_bytes(*length) as usize)?;
            units.get(at + 4..end)
        });
        let Some([header, rest @ ..]) = unit else {
            return Err("the coded frame is cut short".into());
        };
        idr |= header & 0x1f == IDR;
        let end = at + 5 + rest.len();
        units[at..at + 4].copy_from_slice(&[0, 0, 0, 1]);
        at = end;
    }
    Ok(idr)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lengths_become_start_codes() {
        let mut units = vec![0, 0, 0, 2, 0x06, 9, 0, 0, 0, 1, 0x65];
        assert_eq!(start_codes(&mut units), Ok(true));
        assert_eq!(units, [0, 0, 0, 1, 0x06, 9, 0, 0, 0, 1, 0x65]);
        assert_eq!(start_codes(&mut [0, 0, 0, 2, 0x41, 9]), Ok(false));
        assert_eq!(start_codes(&mut []), Ok(false));
    }

    #[test]
    fn a_unit_that_is_not_all_there_is_an_error() {
        for bad in [
            &[0, 0, 0, 2, 0x65][..],
            &[0, 0, 1],
            &[0, 0, 0, 0],
            &[0xff, 0xff, 0xff, 0xff, 0x65],
        ] {
            assert!(start_codes(&mut bad.to_vec()).is_err(), "{bad:?}");
        }
    }

    /// The combination that hung the encoder, and the Mac with it, is never set.
    #[test]
    fn the_settings_that_hung_the_encoder_are_not_used() {
        let source = include_str!("videotoolbox.rs");
        let keys: Vec<&str> = source
            .lines()
            .filter(|line| {
                line.trim_start()
                    .starts_with("static kVTCompressionPropertyKey_")
            })
            .filter_map(|line| line.split("PropertyKey_").nth(1)?.split(':').next())
            .collect();
        assert_eq!(
            keys,
            [
                "RealTime",
                "AllowFrameReordering",
                "MaxKeyFrameInterval",
                "ExpectedFrameRate",
                "AverageBitRate",
                "ProfileLevel",
            ],
            "a setting is added only once it has been tried on a Mac that may go down"
        );
    }
}
