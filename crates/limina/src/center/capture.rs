// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! Test levers for the control center, both off unless their variable is set.
//!
//! `LIMINA_CENTER_CAPTURE=<dir>` writes each visible window of the center (Machines, a
//! Settings window) to `<dir>/<title>.png` about once a second, a sheet to
//! `<title> - sheet.png` and an app-modal alert to `modal.png`, overwriting, each with a `.json`
//! beside it holding the window's frame in the coordinates a
//! synthetic click uses (points, origin at the top left of the main display) and the image's
//! pixels per point. It draws the window's own views, so it needs no Screen Recording
//! permission, and it does not show menus or anything another process draws.
//!
//! `LIMINA_APPEARANCE=light|dark` pins the center's appearance whatever the system's, so
//! both can be checked without changing the Mac's setting.
//!
//! The UI test plan (`docs/ui-test-plan.md`) is written against these.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use objc2::MainThreadMarker;
use objc2_app_kit::{
    NSAppearance, NSAppearanceNameAqua, NSAppearanceNameDarkAqua, NSApplication,
    NSBitmapImageFileType, NSScreen, NSWindow,
};
use objc2_foundation::NSDictionary;

const CAPTURE_EVERY: Duration = Duration::from_secs(1);

/// Apply `LIMINA_APPEARANCE`, if set. Anything but `light` or `dark` is a warning.
pub fn apply_appearance(app: &NSApplication) {
    let Ok(want) = std::env::var("LIMINA_APPEARANCE") else {
        return;
    };
    let name = match want.as_str() {
        "light" => unsafe { NSAppearanceNameAqua },
        "dark" => unsafe { NSAppearanceNameDarkAqua },
        other => {
            log::warn!("LIMINA_APPEARANCE={other:?}: expected light or dark; following the system");
            return;
        }
    };
    let appearance = NSAppearance::appearanceNamed(name);
    app.setAppearance(appearance.as_deref());
}

fn capture_dir() -> Option<&'static Path> {
    static DIR: OnceLock<Option<PathBuf>> = OnceLock::new();
    DIR.get_or_init(|| {
        let dir = PathBuf::from(std::env::var_os("LIMINA_CENTER_CAPTURE")?);
        if let Err(e) = std::fs::create_dir_all(&dir) {
            log::warn!(
                "LIMINA_CENTER_CAPTURE: cannot create {}: {e}",
                dir.display()
            );
            return None;
        }
        Some(dir)
    })
    .as_deref()
}

/// Called from the center's refresh tick; does nothing unless `LIMINA_CENTER_CAPTURE` is set,
/// and at most once per [`CAPTURE_EVERY`].
pub fn tick(mtm: MainThreadMarker) {
    let Some(dir) = capture_dir() else {
        return;
    };
    thread_local! {
        static LAST: std::cell::Cell<Option<Instant>> = const { std::cell::Cell::new(None) };
    }
    let due = LAST.with(|last| {
        let now = Instant::now();
        let due = last
            .get()
            .is_none_or(|t| now.duration_since(t) >= CAPTURE_EVERY);
        if due {
            last.set(Some(now));
        }
        due
    });
    if !due {
        return;
    }
    // Flip window frames into top-left coordinates against the main display, as CGEvent uses.
    let Some(main_height) = NSScreen::screens(mtm)
        .firstObject()
        .map(|s| s.frame().size.height)
    else {
        return;
    };
    let app = NSApplication::sharedApplication(mtm);
    let mut shown = Vec::new();
    for window in app.windows().iter() {
        // The menu-bar icon is a window too ("Item-0"), and not one a test looks at.
        if !window.isVisible() || window.level() != objc2_app_kit::NSNormalWindowLevel {
            continue;
        }
        let title = window.title().to_string();
        if title.is_empty() {
            continue;
        }
        shown.extend(write_window(dir, &window, &title, main_height));
        // A sheet (New Machine, a confirmation) is a window of its own with no title.
        if let Some(sheet) = window.attachedSheet() {
            shown.extend(write_window(
                dir,
                &sheet,
                &format!("{title} - sheet"),
                main_height,
            ));
        }
    }
    // An alert run modally (New Machine, Move to Trash) has no title and no parent.
    if let Some(modal) = app.modalWindow()
        && modal.title().to_string().is_empty()
    {
        shown.extend(write_window(dir, &modal, "modal", main_height));
    }
    // A window that closed takes its files with it, so what is in the directory is what is
    // on screen now and a test never reads a picture of a window that is gone.
    thread_local! {
        static SHOWN: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
    }
    SHOWN.with(|before| {
        for stem in before.borrow().iter().filter(|s| !shown.contains(s)) {
            let _ = std::fs::remove_file(dir.join(format!("{stem}.png")));
            let _ = std::fs::remove_file(dir.join(format!("{stem}.json")));
        }
        *before.borrow_mut() = shown;
    });
}

/// Write one window's picture and frame; the file stem it used, if it wrote them.
fn write_window(dir: &Path, window: &NSWindow, title: &str, main_height: f64) -> Option<String> {
    // The frame view (content view's superview) covers the title bar and toolbar too.
    let content = window.contentView()?;
    let frame_view = (unsafe { content.superview() })?;
    let bounds = frame_view.bounds();
    let rep = frame_view.bitmapImageRepForCachingDisplayInRect(bounds)?;
    frame_view.cacheDisplayInRect_toBitmapImageRep(bounds, &rep);
    let props = NSDictionary::new();
    let png =
        (unsafe { rep.representationUsingType_properties(NSBitmapImageFileType::PNG, &props) })?;
    let f = window.frame();
    let scale = rep.pixelsWide() as f64 / f.size.width.max(1.0);
    let meta = format!(
        "{{\"x\": {:.1}, \"y\": {:.1}, \"width\": {:.1}, \"height\": {:.1}, \"scale\": {:.3}}}\n",
        f.origin.x,
        main_height - (f.origin.y + f.size.height),
        f.size.width,
        f.size.height,
        scale
    );
    let stem = file_stem(title);
    write_atomically(&dir.join(format!("{stem}.png")), &png.to_vec());
    write_atomically(&dir.join(format!("{stem}.json")), meta.as_bytes());
    Some(stem)
}

/// A window title as a file name: path separators and other awkward bytes become `-`.
fn file_stem(title: &str) -> String {
    title
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || matches!(c, ' ' | '.' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .collect()
}

/// Readers poll these files, so they must never see half of one.
fn write_atomically(path: &Path, bytes: &[u8]) {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    if std::fs::write(&tmp, bytes).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_window_title_becomes_a_plain_file_name() {
        assert_eq!(file_stem("Machines"), "Machines");
        assert_eq!(file_stem("Fedora 45 — Settings"), "Fedora 45 - Settings");
        assert_eq!(file_stem("a/b:c"), "a-b-c");
    }
}
