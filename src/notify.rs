//! Desktop notifications. A click on a message notification opens its chat
//! and brings the window forward.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use slint::ComponentHandle;

use crate::AppWindow;
use crate::ui::Shared;

/// Settings, read from the WhatsApp thread (see [`crate::settings`]).
static ENABLED: AtomicBool = AtomicBool::new(true);
static PREVIEW: AtomicBool = AtomicBool::new(true);

type ClickHandler = Box<dyn Fn(String) + Send + Sync>;
static ON_CLICK: OnceLock<ClickHandler> = OnceLock::new();

/// Notifications whose click is being waited for, each on its own thread
/// until it is clicked or dismissed.
static WAITING: AtomicUsize = AtomicUsize::new(0);
const MAX_WAITING: usize = 64;

/// Longest message text shown in a notification.
const MAX_BODY: usize = 140;

pub fn configure(enabled: bool, preview: bool) {
    ENABLED.store(enabled, Ordering::Relaxed);
    PREVIEW.store(preview, Ordering::Relaxed);
}

/// Notifications come from Hafif (with its name and icon) when the app runs
/// from its bundle. Call once at startup.
pub fn init() {
    #[cfg(target_os = "macos")]
    {
        let bundled = std::env::current_exe().is_ok_and(|p| p.to_string_lossy().contains(".app/Contents/MacOS"));
        let _ = notify_rust::set_application(&sender(bundled, std::env::var("__CFBundleIdentifier").ok()));
    }
}

/// The app notifications are sent as. Outside the bundle one must be set
/// too: otherwise the notification library looks up an app named
/// "use_default" with AppleScript and macOS asks the user where it is.
/// The app that started Hafif (Terminal, …) is used, else Finder.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn sender(bundled: bool, launcher: Option<String>) -> String {
    if bundled {
        return "app.hafif.desktop".into();
    }
    launcher
        .filter(|id| !id.is_empty() && id.as_str() != "app.hafif.desktop")
        .unwrap_or_else(|| "com.apple.Finder".into())
}

/// Opens the chat of a clicked notification in `app`.
pub fn install(app: &AppWindow, shared: &Arc<Shared>) {
    let weak = app.as_weak();
    let s = shared.clone();
    let _ = ON_CLICK.set(Box::new(move |chat| {
        let s = s.clone();
        let _ = weak.upgrade_in_event_loop(move |app| bring_forward(&app, &s, &chat));
    }));
}

/// Shows `chat` in the window and puts the window in front.
fn bring_forward(app: &AppWindow, s: &Arc<Shared>, chat: &str) {
    use slint::winit_030::WinitWindowAccessor;
    // The chat may have moved under its phone number since.
    let chat = {
        let data = s.data.lock().unwrap();
        Some(data.chat_id(chat)).filter(|c| data.chats.contains_key(c))
    };
    if let Some(chat) = chat {
        app.set_current_chat_id(chat.as_str().into());
        crate::ui::open_chat(app, s, &chat);
    }
    let _ = app.show();
    app.window().with_winit_window(|w| {
        w.set_minimized(false);
        w.focus_window();
    });
}

/// What a message notification says: the text, or only that something came
/// when previews are off.
pub fn body(text: &str) -> String {
    body_for(text, PREVIEW.load(Ordering::Relaxed))
}

fn body_for(text: &str, preview: bool) -> String {
    let text = text.trim();
    if !preview || text.is_empty() {
        return "Yeni mesaj".into();
    }
    let mut short: String = text.chars().take(MAX_BODY).collect();
    if short.len() < text.len() {
        short.push('…');
    }
    short
}

/// Notification about something new in `chat`, unless notifications are
/// off. A click opens the chat. Muted chats and the chat on screen are
/// left out by the caller.
pub fn message(chat: &str, title: String, text: &str) {
    if ENABLED.load(Ordering::Relaxed) {
        show(title, body(text), Some(chat.to_string()));
    }
}

/// Shows that notifications work, whatever the settings say.
#[allow(dead_code, reason = "for the settings page")]
pub fn test_notification() {
    show("Hafif".into(), "Bildirimler çalışıyor 🎉".into(), None);
}

/// Shows a notification without blocking the caller. With `chat`, a click
/// on it opens that chat.
pub fn show(title: String, body: String, chat: Option<String>) {
    std::thread::spawn(move || {
        let mut n = notify_rust::Notification::new();
        n.appname("Hafif").summary(&title).body(&body);
        #[cfg(windows)]
        n.app_id(crate::platform::APP_ID);
        #[cfg(all(unix, not(target_os = "macos")))]
        n.action("default", "Aç");
        let handle = match n.show() {
            Ok(h) => h,
            Err(e) => return log::warn!("notification failed: {e}"),
        };
        // Past the limit, older ones still sit in the notification centre:
        // new ones are shown without waiting rather than piling up threads.
        let Some(chat) = chat else { return drop(handle) };
        if WAITING.fetch_add(1, Ordering::AcqRel) >= MAX_WAITING {
            WAITING.fetch_sub(1, Ordering::AcqRel);
            return drop(handle);
        }
        wait_for_click(handle, chat);
        WAITING.fetch_sub(1, Ordering::AcqRel);
    });
}

/// Blocks until the notification is clicked or dismissed.
#[cfg(any(target_os = "macos", windows))]
fn wait_for_click(handle: notify_rust::NotificationHandle, chat: String) {
    let clicked = |r: &notify_rust::NotificationResponse| {
        if matches!(r, notify_rust::NotificationResponse::Default)
            && let Some(f) = ON_CLICK.get()
        {
            f(chat);
        }
    };
    if let Err(e) = handle.wait_for_response(clicked) {
        log::debug!("notification response lost: {e}");
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
fn wait_for_click(handle: notify_rust::NotificationHandle, chat: String) {
    handle.wait_for_action(|action| {
        if action == "default"
            && let Some(f) = ON_CLICK.get()
        {
            f(chat);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn body_respects_preview_setting_and_length() {
        assert_eq!(body_for("  selam  ", true), "selam");
        assert_eq!(body_for("selam", false), "Yeni mesaj");
        assert_eq!(body_for("", true), "Yeni mesaj");
        let long = "ğ".repeat(MAX_BODY + 10);
        let b = body_for(&long, true);
        assert_eq!(b.chars().count(), MAX_BODY + 1);
        assert!(b.ends_with('…'));
    }

    #[test]
    fn sender_is_always_a_real_app() {
        assert_eq!(sender(true, Some("com.apple.Terminal".into())), "app.hafif.desktop");
        assert_eq!(sender(false, Some("com.apple.Terminal".into())), "com.apple.Terminal");
        assert_eq!(sender(false, None), "com.apple.Finder");
        assert_eq!(sender(false, Some(String::new())), "com.apple.Finder");
        // Hafif's own id is only there inside the bundle.
        assert_eq!(sender(false, Some("app.hafif.desktop".into())), "com.apple.Finder");
    }
}
