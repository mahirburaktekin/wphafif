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
    app.window().on_winit_window_event(move |window, event| {
        // Resized also fires on maximize and restore.
        corners::on_event(window, matches!(event, WindowEvent::Resized(_)));
        match event {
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

/// Windows draws a frameless window with square corners. On Windows 11
/// the window manager (DWM) rounds it, with smooth edges and its shadow,
/// once asked to (`DWMWA_WINDOW_CORNER_PREFERENCE`). Windows 10 has no such
/// setting, so there a rounded clipping region (`SetWindowRgn`) cuts the
/// corners instead; it is also the fallback if DWM refuses. Maximized, the
/// corners are square, as Windows does. macOS and Linux are left alone.
///
/// The window handle is taken from the first winit event, not from a timer:
/// winit makes the window only after the event loop starts, so a timer could
/// find no window yet and the corners stayed square (issue #45).
pub mod corners {
    /// Called with every winit event: sets up the window the first time,
    /// then keeps the corners right as its size or state changes.
    pub fn on_event(window: &slint::Window, resized: bool) {
        #[cfg(windows)]
        imp::on_event(window, resized);
        #[cfg(not(windows))]
        let _ = (window, resized);
    }

    /// The DWM corner style for the window's state.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn preference(maximized: bool) -> u32 {
        const DWMWCP_DONOTROUND: u32 = 1;
        const DWMWCP_ROUND: u32 = 2;
        if maximized { DWMWCP_DONOTROUND } else { DWMWCP_ROUND }
    }

    /// Corner radius in logical pixels, as Windows 11 rounds its windows.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub const RADIUS: f32 = 8.0;

    /// The diameter of the clipping region's corner ellipse for a scale.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn region_diameter(scale: f32) -> i32 {
        (2.0 * RADIUS * scale).round() as i32
    }

    #[cfg(windows)]
    mod imp {
        use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, AtomicU64, Ordering};

        use slint::winit_030::WinitWindowAccessor;
        use slint::winit_030::winit::platform::windows::WindowExtWindows;
        use slint::winit_030::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

        static HWND: AtomicIsize = AtomicIsize::new(0);
        /// Windows 10, or DWM refused: corners come from a window region.
        static USE_REGION: AtomicBool = AtomicBool::new(false);
        /// The last DWM style set, so resizing doesn't call DWM every frame.
        static LAST_PREF: AtomicU32 = AtomicU32::new(0);
        /// The last region size (w << 32 | h, 0 = none), likewise.
        static LAST_RGN: AtomicU64 = AtomicU64::new(u64::MAX);

        const DWMWA_WINDOW_CORNER_PREFERENCE: u32 = 33;

        #[repr(C)]
        struct Rect {
            left: i32,
            top: i32,
            right: i32,
            bottom: i32,
        }

        #[repr(C)]
        struct OsVersionInfo {
            size: u32,
            major: u32,
            minor: u32,
            build: u32,
            platform: u32,
            csd: [u16; 128],
        }

        #[link(name = "dwmapi")]
        unsafe extern "system" {
            fn DwmSetWindowAttribute(
                hwnd: isize,
                attr: u32,
                value: *const core::ffi::c_void,
                size: u32,
            ) -> i32;
        }
        #[link(name = "user32")]
        unsafe extern "system" {
            fn IsZoomed(hwnd: isize) -> i32;
            fn GetWindowRect(hwnd: isize, rect: *mut Rect) -> i32;
            fn SetWindowRgn(hwnd: isize, rgn: isize, redraw: i32) -> i32;
        }
        #[link(name = "gdi32")]
        unsafe extern "system" {
            fn CreateRoundRectRgn(l: i32, t: i32, r: i32, b: i32, w: i32, h: i32) -> isize;
        }
        #[link(name = "ntdll")]
        unsafe extern "system" {
            fn RtlGetVersion(info: *mut OsVersionInfo) -> i32;
        }

        /// Windows 11 is build 22000 and later (it still says 10.0).
        fn is_windows_11() -> bool {
            let mut v = OsVersionInfo {
                size: size_of::<OsVersionInfo>() as u32,
                major: 0,
                minor: 0,
                build: 0,
                platform: 0,
                csd: [0; 128],
            };
            // SAFETY: RtlGetVersion fills the struct whose size we pass.
            (unsafe { RtlGetVersion(&mut v) }) >= 0 && v.build >= 22000
        }

        pub fn on_event(window: &slint::Window, resized: bool) {
            if HWND.load(Ordering::Relaxed) == 0 {
                install(window);
            } else if !resized {
                return;
            }
            apply(window.scale_factor());
        }

        fn install(window: &slint::Window) {
            window.with_winit_window(|w| {
                let Ok(h) = w.window_handle() else { return };
                let RawWindowHandle::Win32(h) = h.as_raw() else { return };
                let win11 = is_windows_11();
                // Windows 11 draws its shadow and thin border around the
                // frameless window; on 10 a region would cut them off.
                if win11 {
                    w.set_undecorated_shadow(true);
                }
                USE_REGION.store(!win11, Ordering::Relaxed);
                HWND.store(h.hwnd.get(), Ordering::Relaxed);
                log::info!("window corners: {}", if win11 { "DWM" } else { "region" });
            });
        }

        fn apply(scale: f32) {
            let hwnd = HWND.load(Ordering::Relaxed);
            if hwnd == 0 {
                return;
            }
            // SAFETY: plain Win32 calls on our own window handle. DWM reads
            // `size` bytes from `pref`, which outlives the call; SetWindowRgn
            // takes ownership of the region it is given.
            let maximized = unsafe { IsZoomed(hwnd) } != 0;
            if !USE_REGION.load(Ordering::Relaxed) {
                let pref = super::preference(maximized);
                if LAST_PREF.swap(pref, Ordering::Relaxed) == pref {
                    return;
                }
                let hr = unsafe {
                    DwmSetWindowAttribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, (&raw const pref).cast(), 4)
                };
                if hr >= 0 {
                    return;
                }
                log::info!("DWM corners refused ({hr:#x}); using a region");
                USE_REGION.store(true, Ordering::Relaxed);
            }
            let mut r = Rect { left: 0, top: 0, right: 0, bottom: 0 };
            if unsafe { GetWindowRect(hwnd, &mut r) } == 0 {
                return;
            }
            let (w, h) = (r.right - r.left, r.bottom - r.top);
            let key = if maximized { 0 } else { ((w as u32 as u64) << 32) | h as u32 as u64 };
            if LAST_RGN.swap(key, Ordering::Relaxed) == key {
                return;
            }
            unsafe {
                if maximized {
                    SetWindowRgn(hwnd, 0, 1);
                } else {
                    let d = super::region_diameter(scale);
                    // The right and bottom edges are exclusive: +1 keeps the
                    // last pixel row and column.
                    let rgn = CreateRoundRectRgn(0, 0, w + 1, h + 1, d, d);
                    if rgn != 0 {
                        SetWindowRgn(hwnd, rgn, 1);
                    }
                }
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
        assert_eq!(corners::region_diameter(1.0), 16);
        assert_eq!(corners::region_diameter(1.5), 24);
    }
}
