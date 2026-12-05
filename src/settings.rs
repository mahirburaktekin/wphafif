//! Appearance settings from the settings panel, kept in `settings.json`.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use slint::{Color, ComponentHandle};

use crate::AppWindow;

#[derive(Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Appearance {
    pub glass: f32,
    pub blur: f32,
    pub dim: f32,
    /// `#rrggbb`
    pub accent: String,
    pub show_background: bool,
    pub notifications: bool,
    /// Show the message in notifications, not only who sent it.
    pub notify_preview: bool,
}

impl Default for Appearance {
    fn default() -> Self {
        Self {
            glass: 0.45,
            blur: 0.45,
            dim: 0.15,
            accent: "#6e9bff".into(),
            show_background: true,
            notifications: true,
            notify_preview: true,
        }
    }
}

impl Appearance {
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

    fn accent_color(&self) -> Color {
        let rgb = self
            .accent
            .strip_prefix('#')
            .and_then(|h| u32::from_str_radix(h, 16).ok())
            .filter(|_| self.accent.len() == 7)
            .unwrap_or(0x6e9bff);
        Color::from_argb_encoded(0xff00_0000 | rgb)
    }

    fn apply(&self, app: &AppWindow) {
        let s = app.global::<crate::Settings>();
        s.set_glass(self.glass.clamp(0.0, 1.0));
        s.set_blur(self.blur.clamp(0.0, 1.0));
        s.set_dim(self.dim.clamp(0.0, 1.0));
        s.set_accent(self.accent_color());
        s.set_show_background(self.show_background);
        s.set_notifications(self.notifications);
        s.set_notify_preview(self.notify_preview);
        self.share();
    }

    /// Makes the notification settings visible to the WhatsApp thread.
    fn share(&self) {
        use std::sync::atomic::Ordering;
        crate::ui::NOTIFY.store(self.notifications, Ordering::Relaxed);
        crate::ui::NOTIFY_PREVIEW.store(self.notify_preview, Ordering::Relaxed);
    }

    fn read(app: &AppWindow) -> Self {
        let s = app.global::<crate::Settings>();
        let c = s.get_accent();
        Self {
            glass: s.get_glass(),
            blur: s.get_blur(),
            dim: s.get_dim(),
            accent: format!("#{:02x}{:02x}{:02x}", c.red(), c.green(), c.blue()),
            show_background: s.get_show_background(),
            notifications: s.get_notifications(),
            notify_preview: s.get_notify_preview(),
        }
    }
}

/// Applies the saved settings and saves every change made in the panel.
pub fn install(app: &AppWindow, path: PathBuf) {
    Appearance::load(&path).apply(app);
    let weak = app.as_weak();
    app.global::<crate::Settings>().on_changed(move || {
        if let Some(app) = weak.upgrade() {
            let settings = Appearance::read(&app);
            settings.share();
            settings.save(&path);
        }
    });
    app.global::<crate::Settings>().on_test_notification(|| {
        crate::ui::show_notification("Hafif".into(), "Bildirimler çalışıyor 🎉".into(), None);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_or_partial_files_fall_back_to_defaults() {
        assert_eq!(Appearance::load(Path::new("/nonexistent/settings.json")), Appearance::default());
        let a: Appearance = serde_json::from_str(r#"{"blur": 0.1}"#).unwrap();
        assert_eq!(a.blur, 0.1);
        assert_eq!(a.accent, "#6e9bff");
    }

    #[test]
    fn accent_parsing() {
        let mut a = Appearance { accent: "#a78bfa".into(), ..Default::default() };
        assert_eq!(a.accent_color(), Color::from_rgb_u8(0xa7, 0x8b, 0xfa));
        a.accent = "mavi".into();
        assert_eq!(a.accent_color(), Color::from_rgb_u8(0x6e, 0x9b, 0xff));
    }
}
