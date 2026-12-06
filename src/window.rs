//! Files dragged onto the window from Finder or Explorer, whether the
//! window has the keyboard focus, and its rounded corners on Windows 11.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use slint::ComponentHandle;
use slint::winit_030::winit::event::WindowEvent;
use slint::winit_030::{EventResult, WinitWindowAccessor};

use crate::AppWindow;

const MB: u64 = 1024 * 1024;

/// Whether the window is the one in front taking keyboard input. A window
/// can be visible and not minimized while another app covers it; messages
/// arriving then are not seen.
static FOCUSED: AtomicBool = AtomicBool::new(true);

pub fn is_focused() -> bool {
    FOCUSED.load(Ordering::Relaxed)
}

/// Calls `hover` with `true` while files are dragged over the window and
/// `false` when they leave or are dropped, and `dropped` with each dropped
/// file.
pub fn watch(app: &AppWindow, hover: impl Fn(bool) + 'static, dropped: impl Fn(PathBuf) + 'static) {
    app.window().on_winit_window_event(move |_, event| {
        match event {
            // Also fires on maximize and restore.
            WindowEvent::Resized(_) => corners::update(),
            WindowEvent::Focused(f) => FOCUSED.store(*f, Ordering::Relaxed),
            WindowEvent::HoveredFile(_) => hover(true),
            WindowEvent::HoveredFileCancelled => hover(false),
            WindowEvent::DroppedFile(path) => {
                hover(false);
                dropped(path.clone());
            }
            _ => {}
        }
        EventResult::Propagate
    });
}

/// Windows draws a frameless window with square corners and no shadow.
/// On Windows 11 the window manager (DWM) can round it like any other
/// window; maximized it stays square, as Windows does. Windows 10 has no
/// such setting: the call fails quietly and the corners stay square (a
/// clipping region would round them, but with jagged edges). macOS and
/// Linux are left alone.
pub mod corners {
    #[cfg(windows)]
    use slint::ComponentHandle;

    use crate::AppWindow;

    /// Call once the window is on screen.
    pub fn install(app: &AppWindow) {
        #[cfg(windows)]
        {
            use slint::winit_030::WinitWindowAccessor;
            use slint::winit_030::winit::platform::windows::WindowExtWindows;
            use slint::winit_030::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
            app.window().with_winit_window(|w| {
                // DWM's own shadow and thin border around the frameless window.
                w.set_undecorated_shadow(true);
                if let Ok(h) = w.window_handle()
                    && let RawWindowHandle::Win32(h) = h.as_raw()
                {
                    dwm::HWND.store(h.hwnd.get(), std::sync::atomic::Ordering::Relaxed);
                }
            });
            update_with(app.window().is_maximized());
        }
        #[cfg(not(windows))]
        let _ = app;
    }

    /// Re-applies the corner style after a size change.
    pub fn update() {
        #[cfg(windows)]
        dwm::apply(None);
    }

    #[cfg(windows)]
    fn update_with(maximized: bool) {
        dwm::apply(Some(maximized));
    }

    /// The corner style for the window's state.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn preference(maximized: bool) -> u32 {
        const DWMWCP_DONOTROUND: u32 = 1;
        const DWMWCP_ROUND: u32 = 2;
        if maximized { DWMWCP_DONOTROUND } else { DWMWCP_ROUND }
    }

    #[cfg(windows)]
    mod dwm {
        use std::sync::atomic::{AtomicIsize, AtomicU32, Ordering};

        pub static HWND: AtomicIsize = AtomicIsize::new(0);
        /// The last style set, so resizing doesn't call DWM every frame.
        static LAST: AtomicU32 = AtomicU32::new(0);

        const DWMWA_WINDOW_CORNER_PREFERENCE: u32 = 33;

        #[link(name = "dwmapi")]
        unsafe extern "system" {
            fn DwmSetWindowAttribute(hwnd: isize, attr: u32, value: *const core::ffi::c_void, size: u32) -> i32;
        }
        #[link(name = "user32")]
        unsafe extern "system" {
            fn IsZoomed(hwnd: isize) -> i32;
        }

        /// `maximized` comes from the caller or, when `None`, from Windows.
        pub fn apply(maximized: Option<bool>) {
            let hwnd = HWND.load(Ordering::Relaxed);
            if hwnd == 0 {
                return;
            }
            // SAFETY: plain Win32 calls on our own window handle; DWM reads
            // `size` bytes from `pref`, which outlives the call.
            let maximized = maximized.unwrap_or_else(|| unsafe { IsZoomed(hwnd) } != 0);
            let pref = super::preference(maximized);
            if LAST.swap(pref, Ordering::Relaxed) == pref {
                return;
            }
            let hr = unsafe {
                DwmSetWindowAttribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, (&raw const pref).cast(), 4)
            };
            if hr < 0 {
                // Windows 10: no corner setting. Square corners, no error.
                log::info!("rounded corners unavailable (DWM {hr:#x})");
            }
        }
    }
}

/// How a dropped file is sent, as the attach menu names it (see
/// `media::FileKind::detect`): photos and videos WhatsApp takes as such go
/// as "media", sound as "audio", everything else as "document".
pub fn drop_kind(path: &Path, size: u64) -> &'static str {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "jpg" | "jpeg" | "png" | "webp" | "gif" if size <= 16 * MB => "media",
        "mp4" | "mov" | "m4v" | "3gp" | "webm" | "mkv" if size <= 64 * MB => "media",
        "mp3" | "ogg" | "opus" | "m4a" | "aac" | "wav" if size <= 16 * MB => "audio",
        _ => "document",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dropped_files_are_sent_as_the_right_kind() {
        let k = |name: &str, size| drop_kind(Path::new(name), size);
        assert_eq!(k("tatil.JPG", 1000), "media");
        assert_eq!(k("klip.mov", 10 * MB), "media");
        assert_eq!(k("büyük.png", 40 * MB), "document", "too big for a photo");
        assert_eq!(k("uzun.mp4", 200 * MB), "document");
        assert_eq!(k("şarkı.mp3", MB), "audio");
        assert_eq!(k("rapor.pdf", 10), "document");
        assert_eq!(k("foto.heic", 10), "document");
        assert_eq!(k("README", 10), "document");
    }

    #[test]
    fn corners_round_unless_maximized() {
        assert_eq!(corners::preference(false), 2, "DWMWCP_ROUND");
        assert_eq!(corners::preference(true), 1, "DWMWCP_DONOTROUND");
        // Harmless where there is nothing to round.
        corners::update();
    }
}
