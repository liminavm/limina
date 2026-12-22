// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! Worker-side virtio-input backends (keyboard, absolute and relative pointers, touchpad).
//!
//! Each device is one [`Device`], libkrun's `InputBackend`: a [`DeviceConfig`] that advertises its
//! name/ids/capabilities to the guest, and the socket its events arrive on. libkrun creates the
//! device's event source ([`FdEvents`]), which hands the guest the
//! [`InputEvent`](crate::InputEvent)s the supervisor writes — as 8-byte datagrams — to an
//! inherited socket fd. The fd the worker epolls *is* that socket: it's readable exactly while
//! events are queued.
//!
//! [`FdEvents`] is also the **activation oracle** for the keyboard. libkrun creates the event
//! source when the device is activated (the guest driver reached DRIVER_OK) and drops it
//! when the device is reset, so that object's lifetime *is* the window in which the guest has
//! a working virtio keyboard — which is exactly what [`crate::router`] needs in order to send
//! keys somewhere else outside it. No libkrun-side query is involved.

use std::os::fd::{BorrowedFd, RawFd};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use krun_input::{
    EventRx, InputAbsInfo, InputBackend, InputBackendError, InputDeviceIds,
    InputEvent as KrunInputEvent, InputEventSource, write_bitmap,
};

use crate::WIRE_LEN;
use crate::constants::*;
use crate::router::{self, HidReportSink};
use crate::touchpad::{MAX_SLOTS, MAX_TRACKING_ID, TOUCHPAD_FUZZ, TOUCHPAD_RES, TouchpadGeometry};

/// What a device tells the guest about itself.
trait DeviceConfig: Send + 'static {
    const NAME: &'static [u8];
    const SERIAL: &'static [u8];
    const PRODUCT_ID: u16;

    /// The codes of `event_type` the device can send.
    fn codes(&self, event_type: u16) -> &'static [u16];

    /// The range of an axis in `codes(EV_ABS)`.
    fn abs_info(&self, _axis: u16) -> Option<InputAbsInfo> {
        None
    }

    fn properties(&self) -> &'static [u16] {
        &[]
    }
}

/// A virtio-input device: `config` describes it, and its events arrive on `fd`.
pub struct Device<C> {
    config: C,
    /// The worker's read end of the device's event socket, inherited from the supervisor or, for
    /// a routed keyboard, handed over by the router.
    fd: RawFd,
    /// Published while the guest holds the device (the keyboard's router reads it).
    activated: Option<Arc<AtomicBool>>,
}

impl<C> Device<C> {
    fn new(config: C, fd: RawFd) -> Self {
        Self {
            config,
            fd,
            activated: None,
        }
    }
}

impl<C: DeviceConfig> InputBackend for Device<C> {
    type EventSource = FdEvents;

    fn device_name(&self, name_buf: &mut [u8]) -> Result<u8, InputBackendError> {
        Ok(copy_name(C::NAME, name_buf))
    }

    fn serial_number(&self, name_buf: &mut [u8]) -> Result<u8, InputBackendError> {
        Ok(copy_name(C::SERIAL, name_buf))
    }

    fn device_ids(&self, ids: &mut InputDeviceIds) -> Result<(), InputBackendError> {
        *ids = InputDeviceIds {
            bustype: BUS_VIRTUAL,
            vendor: LIMINA_VENDOR_ID,
            product: C::PRODUCT_ID,
            version: 1,
        };
        Ok(())
    }

    fn event_capabilities(
        &self,
        event_type: u8,
        bitmap_buf: &mut [u8],
    ) -> Result<u8, InputBackendError> {
        Ok(bitmap(bitmap_buf, self.config.codes(event_type.into())))
    }

    fn abs_info(&self, abs_axis: u8, abs_info: &mut InputAbsInfo) -> Result<(), InputBackendError> {
        if let Some(info) = self.config.abs_info(abs_axis.into()) {
            *abs_info = info;
        }
        Ok(())
    }

    fn properties(&self, properties: &mut [u8]) -> Result<u8, InputBackendError> {
        Ok(bitmap(properties, self.config.properties()))
    }

    fn create_event_source(&mut self) -> Result<FdEvents, InputBackendError> {
        Ok(FdEvents::new(self.fd, self.activated.clone()))
    }
}

/// The set bits, or nothing at all when there are none: `write_bitmap` would report one byte,
/// and the guest reads a non-empty bitmap as an event type the device has.
fn bitmap(buf: &mut [u8], codes: &[u16]) -> u8 {
    if codes.is_empty() {
        0
    } else {
        write_bitmap(buf, codes)
    }
}

/// Drains evdev triples from a device's socket. Created in the input worker by libkrun on
/// activation, and dropped when the device is reset — see the module docs: that bracket is what
/// publishes `activated`.
pub struct FdEvents {
    fd: RawFd,
    activated: Option<Arc<AtomicBool>>,
}

impl FdEvents {
    fn new(fd: RawFd, activated: Option<Arc<AtomicBool>>) -> Self {
        // The worker epolls the fd and drains until empty, so reads must not block.
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFL);
            if flags >= 0 {
                libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
            }
        }
        if let Some(flag) = &activated {
            flag.store(true, Ordering::Release);
        }
        Self { fd, activated }
    }
}

impl Drop for FdEvents {
    fn drop(&mut self) {
        // The device was reset — by the firmware on its way out of ExitBootServices, or by a
        // guest reboot. Whatever was reading this device is gone until it activates again.
        if let Some(flag) = &self.activated {
            flag.store(false, Ordering::Release);
        }
    }
}

impl InputEventSource for FdEvents {
    fn notification_event(&self) -> Result<EventRx<'_>, InputBackendError> {
        // SAFETY: `fd` is owned by the worker process for its lifetime (inherited at spawn).
        let fd = unsafe { BorrowedFd::borrow_raw(self.fd) };
        Ok(EventRx::from_fd(fd, 0, 0))
    }

    fn next_event(&mut self) -> Result<Option<KrunInputEvent>, InputBackendError> {
        let mut buf = [0u8; WIRE_LEN];
        // One datagram = one event; recv won't straddle records (SOCK_DGRAM).
        let n = unsafe { libc::recv(self.fd, buf.as_mut_ptr() as *mut libc::c_void, WIRE_LEN, 0) };
        if n < 0 {
            let err = std::io::Error::last_os_error();
            // EAGAIN == EWOULDBLOCK on macOS/Linux: no datagram queued right now.
            return match err.raw_os_error() {
                Some(libc::EAGAIN) => Ok(None),
                _ => Err(InputBackendError::UnspecifiedError),
            };
        }
        if n as usize != WIRE_LEN {
            // A short/empty datagram is malformed; skip it rather than desync.
            return Ok(None);
        }
        let ev = crate::InputEvent::from_bytes(&buf);
        Ok(Some(KrunInputEvent {
            type_: ev.type_,
            code: ev.code,
            value: ev.value,
        }))
    }
}

/// Keyboard config: a plain `EV_KEY`/`EV_SYN` keyboard advertising every key limina can emit.
pub struct KeyboardConfig;

impl DeviceConfig for KeyboardConfig {
    const NAME: &'static [u8] = KEYBOARD_DEVICE_NAME;
    const SERIAL: &'static [u8] = KEYBOARD_SERIAL_NAME;
    const PRODUCT_ID: u16 = KEYBOARD_PRODUCT_ID;

    fn codes(&self, event_type: u16) -> &'static [u16] {
        match event_type {
            EV_KEY => SUPPORTED_KEYBOARD_KEYS,
            _ => &[],
        }
    }
}

/// Absolute-pointer config: `ABS_X`/`ABS_Y` in `0..=ABS_MAX` with `INPUT_PROP_POINTER`
/// (cursor follows it, not a touchscreen), plus the three mouse buttons and the wheels.
pub struct PointerConfig;

impl DeviceConfig for PointerConfig {
    const NAME: &'static [u8] = POINTER_DEVICE_NAME;
    const SERIAL: &'static [u8] = POINTER_SERIAL_NAME;
    const PRODUCT_ID: u16 = POINTER_PRODUCT_ID;

    fn codes(&self, event_type: u16) -> &'static [u16] {
        match event_type {
            EV_KEY => &[BTN_LEFT, BTN_RIGHT, BTN_MIDDLE],
            EV_ABS => &[ABS_X, ABS_Y],
            EV_REL => &[REL_WHEEL, REL_HWHEEL, REL_WHEEL_HI_RES, REL_HWHEEL_HI_RES],
            _ => &[],
        }
    }

    fn abs_info(&self, axis: u16) -> Option<InputAbsInfo> {
        matches!(axis, ABS_X | ABS_Y).then(|| range(ABS_MAX as i32))
    }

    fn properties(&self) -> &'static [u16] {
        &[INPUT_PROP_POINTER]
    }
}

/// Relative-pointer config: a plain mouse — `REL_X`/`REL_Y` motion + wheels + the three
/// buttons, **no** `ABS`/`INPUT_PROP_POINTER`. A SEPARATE device from the absolute pointer
/// (matching the QEMU virtio-tablet + virtio-mouse split) so adding relative capture never
/// reclassifies the shipped absolute device in the guest's libinput. Used only in pointer
/// *capture* mode (mouselook / guest-warped cursors); the supervisor routes events here while
/// captured and to the absolute device otherwise.
pub struct RelPointerConfig;

impl DeviceConfig for RelPointerConfig {
    const NAME: &'static [u8] = REL_POINTER_DEVICE_NAME;
    const SERIAL: &'static [u8] = REL_POINTER_SERIAL_NAME;
    const PRODUCT_ID: u16 = REL_POINTER_PRODUCT_ID;

    fn codes(&self, event_type: u16) -> &'static [u16] {
        match event_type {
            EV_KEY => &[BTN_LEFT, BTN_RIGHT, BTN_MIDDLE],
            EV_REL => &[
                REL_X,
                REL_Y,
                REL_WHEEL,
                REL_HWHEEL,
                REL_WHEEL_HI_RES,
                REL_HWHEEL_HI_RES,
            ],
            _ => &[],
        }
    }
}

/// Touchpad config: a multitouch clickpad (protocol B, [`MAX_SLOTS`] slots) that the guest's
/// libinput classifies as a touchpad and runs its own gestures on. `abs_info.res` is set on
/// every position axis — libinput needs the physical size to classify and tune a touchpad.
/// The host-side encoder is [`crate::touchpad::Touchpad`].
pub struct TouchpadConfig {
    geometry: TouchpadGeometry,
}

impl DeviceConfig for TouchpadConfig {
    const NAME: &'static [u8] = TOUCHPAD_DEVICE_NAME;
    const SERIAL: &'static [u8] = TOUCHPAD_SERIAL_NAME;
    const PRODUCT_ID: u16 = TOUCHPAD_PRODUCT_ID;

    fn codes(&self, event_type: u16) -> &'static [u16] {
        match event_type {
            EV_KEY => &[
                BTN_LEFT,
                BTN_TOOL_FINGER,
                BTN_TOUCH,
                BTN_TOOL_DOUBLETAP,
                BTN_TOOL_TRIPLETAP,
            ],
            EV_ABS => &[
                ABS_X,
                ABS_Y,
                ABS_MT_SLOT,
                ABS_MT_POSITION_X,
                ABS_MT_POSITION_Y,
                ABS_MT_TRACKING_ID,
            ],
            _ => &[],
        }
    }

    fn abs_info(&self, axis: u16) -> Option<InputAbsInfo> {
        let position = |max: u32| InputAbsInfo {
            fuzz: TOUCHPAD_FUZZ as i32,
            res: TOUCHPAD_RES as i32,
            ..range(max as i32)
        };
        Some(match axis {
            ABS_X | ABS_MT_POSITION_X => position(self.geometry.width),
            ABS_Y | ABS_MT_POSITION_Y => position(self.geometry.height),
            ABS_MT_SLOT => range(MAX_SLOTS as i32 - 1),
            ABS_MT_TRACKING_ID => range(MAX_TRACKING_ID),
            _ => return None,
        })
    }

    fn properties(&self) -> &'static [u16] {
        &[INPUT_PROP_POINTER, INPUT_PROP_BUTTONPAD]
    }
}

/// An axis from 0 to `max` with no noise margin and no physical size.
fn range(max: i32) -> InputAbsInfo {
    InputAbsInfo {
        max,
        ..InputAbsInfo::default()
    }
}

fn copy_name(name: &[u8], buf: &mut [u8]) -> u8 {
    let n = name.len().min(buf.len());
    buf[..n].copy_from_slice(&name[..n]);
    n as u8
}

/// The keyboard. `fd` is the worker's read end of the keyboard event socket (inherited from the
/// supervisor).
///
/// With `hid_sink`, the [`router`](crate::router) is interposed on that socket: keys go to the
/// USB HID keyboard gadget (the sink) whenever the guest is not holding the virtio device, and
/// the virtio backend reads a socket the router forwards into rather than the supervisor's
/// directly. Without it — no USB controller — the backend reads the supervisor's socket as
/// before and the pre-driver window stays keyboard-less.
pub fn keyboard(fd: RawFd, hid_sink: Option<HidReportSink>) -> Device<KeyboardConfig> {
    let mut device = Device::new(KeyboardConfig, fd);
    if let Some(sink) = hid_sink {
        match router::interpose(fd, sink) {
            Ok((backend_fd, flag)) => {
                device.fd = backend_fd;
                device.activated = Some(flag);
            }
            // The virtio keyboard still works; only the pre-driver window is lost.
            Err(e) => {
                log::warn!("keyboard: no USB fallback (the key router did not start: {e})")
            }
        }
    }
    device
}

/// The absolute pointer. `fd` is the worker's read end of the pointer event socket (inherited
/// from the supervisor).
pub fn pointer(fd: RawFd) -> Device<PointerConfig> {
    Device::new(PointerConfig, fd)
}

/// The relative pointer (mouse) for pointer-capture mode. `fd` is the worker's read end of the
/// relative-pointer event socket (inherited from the supervisor).
pub fn rel_pointer(fd: RawFd) -> Device<RelPointerConfig> {
    Device::new(RelPointerConfig, fd)
}

/// The multitouch touchpad. `fd` is the worker's read end of the touchpad event socket
/// (inherited from the supervisor); `geometry` is the host trackpad's surface.
pub fn touchpad(fd: RawFd, geometry: TouchpadGeometry) -> Device<TouchpadConfig> {
    Device::new(TouchpadConfig { geometry }, fd)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fuzz on the positions only: libinput reads it as the touchpad's hysteresis margin.
    #[test]
    fn the_touchpad_declares_its_finger_noise_on_the_position_axes() {
        let device = touchpad(-1, TouchpadGeometry::BUILT_IN);
        let fuzz = |axis: u16| {
            let mut info = InputAbsInfo {
                min: 0,
                max: 0,
                fuzz: i32::MAX,
                flat: 0,
                res: 0,
            };
            device.abs_info(axis as u8, &mut info).unwrap();
            info.fuzz
        };
        for axis in [ABS_X, ABS_Y, ABS_MT_POSITION_X, ABS_MT_POSITION_Y] {
            assert_eq!(fuzz(axis), TOUCHPAD_FUZZ as i32, "axis {axis:#x}");
        }
        assert_eq!(fuzz(ABS_MT_SLOT), 0);
        assert_eq!(fuzz(ABS_MT_TRACKING_ID), 0);
    }

    /// A guest takes a non-empty bitmap for an event type or property the device has, so what a
    /// device lacks is answered with length zero.
    #[test]
    fn a_device_answers_length_zero_for_what_it_lacks() {
        let mut buf = [0u8; 128];
        let (kbd, mouse) = (keyboard(-1, None), rel_pointer(-1));
        assert_eq!(kbd.event_capabilities(EV_REL as u8, &mut buf).unwrap(), 0);
        assert_eq!(kbd.properties(&mut buf).unwrap(), 0);
        assert_eq!(mouse.event_capabilities(EV_ABS as u8, &mut buf).unwrap(), 0);
        assert_eq!(buf, [0u8; 128]);
        assert_ne!(mouse.event_capabilities(EV_REL as u8, &mut buf).unwrap(), 0);
    }

    /// The router sends keys to the USB keyboard exactly while this flag is down.
    #[test]
    fn the_activation_flag_follows_the_event_source() {
        let flag = Arc::new(AtomicBool::new(false));
        let mut device = keyboard(-1, None);
        device.activated = Some(flag.clone());
        let source = device.create_event_source().unwrap();
        assert!(flag.load(Ordering::Acquire));
        drop(source);
        assert!(!flag.load(Ordering::Acquire));
    }
}
