//! Files dragged onto the window from Finder or Explorer.

use std::path::{Path, PathBuf};

use slint::ComponentHandle;
use slint::winit_030::winit::event::WindowEvent;
use slint::winit_030::{EventResult, WinitWindowAccessor};

use crate::AppWindow;

const MB: u64 = 1024 * 1024;

/// Calls `hover` with `true` while files are dragged over the window and
/// `false` when they leave or are dropped, and `dropped` with each dropped
/// file.
pub fn watch(app: &AppWindow, hover: impl Fn(bool) + 'static, dropped: impl Fn(PathBuf) + 'static) {
    app.window().on_winit_window_event(move |_, event| {
        match event {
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
}
