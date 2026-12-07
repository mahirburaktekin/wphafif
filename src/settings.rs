//! Window and notification settings, kept in `settings.json`. The Gemini
//! assistant keeps its own in `ai.json` (see [`crate::ai`]).

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use slint::Color;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub glass: f32,
    pub blur: f32,
    pub dim: f32,
    /// `#rrggbb`
    pub accent: String,
    pub show_background: bool,
    /// Name of the photo picked as background (see [`crate::background`]);
    /// "" for the built-in one.
    pub background: String,
    /// Desktop notifications for new messages.
    pub notifications: bool,
    /// Show the message in notifications, not only who sent it.
    pub notify_preview: bool,
    /// Stealth mode (see [`crate::stealth`]): no read receipts, no
    /// "typing…", and appear offline.
    pub stealth_read: bool,
    pub stealth_typing: bool,
    pub stealth_online: bool,
    /// Privacy mode: a frosted veil over the chats so nobody looking at the
    /// screen can read them. Not the same as stealth mode, which hides
    /// what others see of us.
    pub privacy: bool,
    /// Turn privacy mode on by itself when the window loses the focus.
    pub privacy_auto: bool,
    /// Play moving stickers (off saves a little CPU).
    pub animate_stickers: bool,
    /// Emoji picked last in the emoji picker, newest first.
    pub recent_emoji: Vec<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            glass: 0.45,
            blur: 0.45,
            dim: 0.15,
            accent: "#6e9bff".into(),
            show_background: true,
            background: String::new(),
            notifications: true,
            notify_preview: true,
            stealth_read: false,
            stealth_typing: false,
            stealth_online: false,
            privacy: false,
            privacy_auto: false,
            animate_stickers: true,
            recent_emoji: Vec::new(),
        }
    }
}

impl Settings {
    /// The saved settings; defaults for anything missing or unreadable.
    pub fn load(path: &Path) -> Self {
        std::fs::read(path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
    }

    pub fn save(&self, path: &Path) {
        let written = serde_json::to_vec_pretty(self)
            .map_err(std::io::Error::other)
            .and_then(|b| std::fs::write(path, b));
        if let Err(e) = written {
            log::warn!("settings save failed: {e}");
        }
    }

    pub fn accent_color(&self) -> Color {
        let rgb = self
            .accent
            .strip_prefix('#')
            .and_then(|h| u32::from_str_radix(h, 16).ok())
            .filter(|_| self.accent.len() == 7)
            .unwrap_or(0x6e9bff);
        Color::from_argb_encoded(0xff00_0000 | rgb)
    }

    /// Whether white text on the accent is hard to read.
    pub fn accent_light(&self) -> bool {
        is_light(self.accent_color())
    }

    /// Makes the notification settings visible to the WhatsApp thread.
    fn share(&self) {
        // Under the privacy veil notifications name only the sender.
        crate::notify::configure(self.notifications, self.notify_preview && !self.privacy);
    }
}

/// The settings in use and the file they are saved to.
static CURRENT: Mutex<Option<(PathBuf, Settings)>> = Mutex::new(None);

/// Reads the settings saved at `path`, puts them in effect and returns them.
/// Later changes are saved there.
pub fn init(path: PathBuf) -> Settings {
    let settings = Settings::load(&path);
    settings.share();
    *CURRENT.lock().unwrap() = Some((path, settings.clone()));
    settings
}

/// The folder the settings file is in, where the app keeps its data.
pub fn data_dir() -> Option<PathBuf> {
    let current = CURRENT.lock().unwrap();
    let (path, _) = current.as_ref()?;
    path.parent().filter(|p| !p.as_os_str().is_empty()).map(Path::to_path_buf)
}

/// The settings in use.
#[allow(dead_code, reason = "for the settings page")]
pub fn get() -> Settings {
    CURRENT.lock().unwrap().as_ref().map(|(_, s)| s.clone()).unwrap_or_default()
}

/// Changes the settings, puts them in effect and saves them.
pub fn update(change: impl FnOnce(&mut Settings)) -> Settings {
    let mut current = CURRENT.lock().unwrap();
    let (path, settings) = current.get_or_insert_with(Default::default);
    change(settings);
    settings.share();
    if !path.as_os_str().is_empty() {
        settings.save(path);
    }
    settings.clone()
}

#[allow(dead_code, reason = "for the settings page")]
pub fn set_notifications(on: bool) {
    update(|s| s.notifications = on);
}

#[allow(dead_code, reason = "for the settings page")]
pub fn set_notify_preview(on: bool) {
    update(|s| s.notify_preview = on);
}

/// "#6e9bff" for a colour typed as "6E9BFF", "#6e9bff" or "#69f"; None
/// when it is not a colour.
pub fn parse_hex(text: &str) -> Option<String> {
    let h = text.trim().trim_start_matches('#');
    if !h.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let full: String = match h.len() {
        3 => h.chars().flat_map(|c| [c, c]).collect(),
        6 => h.to_string(),
        _ => return None,
    };
    Some(format!("#{}", full.to_ascii_lowercase()))
}

pub fn hex(c: Color) -> String {
    format!("#{:02x}{:02x}{:02x}", c.red(), c.green(), c.blue())
}

/// Relative luminance above which dark text reads better than white.
pub fn is_light(c: Color) -> bool {
    let lin = |v: u8| {
        let v = v as f32 / 255.0;
        if v <= 0.04045 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) }
    };
    let l = 0.2126 * lin(c.red()) + 0.7152 * lin(c.green()) + 0.0722 * lin(c.blue());
    l > 0.45
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_or_partial_files_fall_back_to_defaults() {
        assert_eq!(Settings::load(Path::new("/nonexistent/settings.json")), Settings::default());
        let a: Settings = serde_json::from_str(r#"{"blur": 0.1, "notify_preview": false}"#).unwrap();
        assert_eq!(a.blur, 0.1);
        assert!(a.notifications && !a.notify_preview);
        assert_eq!(a.accent, "#6e9bff");
    }

    #[test]
    fn file_of_the_first_version_loads() {
        let json = r##"{"glass":0.43,"blur":0.47,"dim":0.49,"accent":"#a78bfa","show_background":true,"notifications":false,"notify_preview":true}"##;
        let a: Settings = serde_json::from_str(json).unwrap();
        assert!(!a.notifications);
        assert_eq!(a.accent_color(), Color::from_rgb_u8(0xa7, 0x8b, 0xfa));
    }

    #[test]
    fn hex_input_and_lightness() {
        assert_eq!(parse_hex("6E9BFF").as_deref(), Some("#6e9bff"));
        assert_eq!(parse_hex(" #69f ").as_deref(), Some("#6699ff"));
        assert_eq!(parse_hex("#12345"), None);
        assert_eq!(parse_hex("#gggggg"), None);
        assert!(is_light(Color::from_rgb_u8(0xff, 0xf0, 0x80)));
        assert!(is_light(Color::from_rgb_u8(0xff, 0xff, 0xff)));
        assert!(!is_light(Color::from_rgb_u8(0x6e, 0x9b, 0xff)));
        assert!(!is_light(Color::from_rgb_u8(0x10, 0x10, 0x10)));
        assert_eq!(hex(Color::from_rgb_u8(0xa7, 0x8b, 0xfa)), "#a78bfa");
    }

    #[test]
    fn accent_parsing() {
        let mut a = Settings { accent: "#a78bfa".into(), ..Default::default() };
        assert_eq!(a.accent_color(), Color::from_rgb_u8(0xa7, 0x8b, 0xfa));
        a.accent = "mavi".into();
        assert_eq!(a.accent_color(), Color::from_rgb_u8(0x6e, 0x9b, 0xff));
    }

    #[test]
    fn changes_are_saved_and_shared() {
        let dir = std::env::temp_dir().join(format!("hafif-settings-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("settings.json");
        let _ = std::fs::remove_file(&path);
        assert!(init(path.clone()).notifications);
        set_notify_preview(false);
        assert!(!get().notify_preview);
        assert!(!Settings::load(&path).notify_preview);
        assert_eq!(crate::notify::body("selam"), "Yeni mesaj");
        set_notify_preview(true);
        assert_eq!(crate::notify::body("selam"), "selam");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
