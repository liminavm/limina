// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! What the tests of the encoder's process share.

use std::process::Command;

use limina_mach::Port;
use objc2_core_foundation::{CFArray, CFDictionary, CFNumber, CFRetained, CFString, CFType};
use objc2_io_surface::{IOSurfaceLockOptions, IOSurfaceRef};

pub fn has_gui_domain() -> bool {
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

/// An NV12 surface, each byte as `draw` says for its plane, column and row, and a right to it. Laid
/// out as CoreVideo does: rows of a multiple of 64 bytes, and planes that start on a page.
pub fn drawn(
    width: u32,
    height: u32,
    draw: impl Fn(usize, usize, usize) -> u8,
) -> (CFRetained<IOSurfaceRef>, Port) {
    const PAGE: u32 = 16384;
    let number = |n: u32| CFNumber::new_i32(n as i32);
    let stride = width.next_multiple_of(64);
    let luma_bytes = (stride * height).next_multiple_of(PAGE);
    let chroma_bytes = (stride * height / 2).next_multiple_of(PAGE);
    let plane = |w: u32, h: u32, bytes: u32, offset: u32, size: u32| {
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
                &*number(stride),
                &*number(offset),
                &*number(size),
            ],
        )
    };
    let planes = CFArray::from_retained_objects(&[
        plane(width, height, 1, 0, luma_bytes),
        plane(width / 2, height / 2, 2, luma_bytes, chroma_bytes),
    ]);
    let (w, h, format, size) = (
        number(width),
        number(height),
        number(u32::from_be_bytes(*b"420v")),
        number(luma_bytes + chroma_bytes),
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
    // SAFETY: locked for writing around writes within each plane, whose rows are `stride` bytes.
    unsafe {
        assert_eq!(surface.lock(how, std::ptr::null_mut()), 0);
        for (plane, rows) in [(0, height), (1, height / 2)] {
            let base = surface.base_address_of_plane(plane).cast::<u8>().as_ptr();
            let stride = surface.bytes_per_row_of_plane(plane);
            for row in 0..rows as usize {
                let out = std::slice::from_raw_parts_mut(base.add(row * stride), width as usize);
                for (column, byte) in out.iter_mut().enumerate() {
                    *byte = draw(plane, column, row);
                }
            }
        }
        surface.unlock(how, std::ptr::null_mut());
        let port = Port::from_send(surface.create_mach_port());
        (surface, port)
    }
}
