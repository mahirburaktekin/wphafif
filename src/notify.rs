//! Desktop notifications. A click on a message notification opens its chat
//! and brings the window forward; text typed into it (Windows, macOS) is
//! sent as a reply. Messages from one chat are gathered in one notification
//! until the chat is opened.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use slint::ComponentHandle;

use crate::AppWindow;
use crate::ui::Shared;

/// Settings, read from the WhatsApp thread (see [`crate::settings`]).
static ENABLED: AtomicBool = AtomicBool::new(true);
static PREVIEW: AtomicBool = AtomicBool::new(true);

type ClickHandler = Box<dyn Fn(String) + Send + Sync>;
static ON_CLICK: OnceLock<ClickHandler> = OnceLock::new();
type ReplyHandler = Box<dyn Fn(String, String) + Send + Sync>;
static ON_REPLY: OnceLock<ReplyHandler> = OnceLock::new();

/// Lines not yet seen, per chat, gathered into its notification.
static PENDING: Mutex<Option<HashMap<String, Pending>>> = Mutex::new(None);
/// Lines shown in a gathered notification; older ones are only counted.
const MAX_LINES: usize = 4;

#[derive(Default)]
struct Pending {
    lines: Vec<String>,
    count: usize,
    /// The desktop's id of the chat's notification, so a new one replaces it.
    #[cfg_attr(not(all(unix, not(target_os = "macos"))), allow(dead_code))]
    id: Option<u32>,
}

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
    let s = shared.clone();
    let _ = ON_REPLY.set(Box::new(move |chat, text| {
        let text = text.trim().to_string();
        if text.is_empty() {
            return;
        }
        let chat = s.data.lock().unwrap().chat_id(&chat);
        log::info!("notification reply to {chat}");
        s.send(crate::backend::Cmd::Send { chat, text, reply_to: None });
    }));
}

/// The chat was opened: its gathered lines start over and its notification
/// leaves the notification centre.
pub fn seen(chat: &str) {
    let had = PENDING.lock().unwrap().as_mut().and_then(|p| p.remove(chat)).is_some();
    if had {
        #[cfg(windows)]
        crate::toast::remove(crate::platform::APP_ID, &tag(chat));
    }
}

/// Adds `line` to what `chat`'s notification gathers and returns its title
/// suffix and body.
fn gather(pending: &mut HashMap<String, Pending>, chat: &str, line: String) -> (usize, String) {
    let p = pending.entry(chat.to_string()).or_default();
    p.count += 1;
    p.lines.push(line);
    if p.lines.len() > MAX_LINES {
        p.lines.remove(0);
    }
    let mut body = String::new();
    let hidden = p.count - p.lines.len();
    if hidden > 0 {
        body.push_str(&format!("+{hidden} mesaj daha\n"));
    }
    body.push_str(&p.lines.join("\n"));
    (p.count, body)
}

/// Windows' tag for a chat's toast: at most 64 characters.
#[cfg(any(windows, test))]
fn tag(chat: &str) -> String {
    // FNV-1a, stable across runs.
    let mut h: u64 = 0xcbf29ce484222325;
    for b in chat.bytes() {
        h = (h ^ b as u64).wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")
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
/// `image` is the sender's picture, when there is one.
pub fn message(chat: &str, title: String, text: &str, image: Option<PathBuf>) {
    if !ENABLED.load(Ordering::Relaxed) {
        return;
    }
    let (count, body) = {
        let mut pending = PENDING.lock().unwrap();
        gather(pending.get_or_insert_with(HashMap::new), chat, body(text))
    };
    let title = if count > 1 { format!("{title} ({count})") } else { title };
    show_message(chat.to_string(), title, body, image);
}

/// Shows a chat's notification, replacing the one shown before for it,
/// and waits on its own thread for a click or a reply.
fn show_message(chat: String, title: String, body: String, image: Option<PathBuf>) {
    std::thread::spawn(move || {
        if WAITING.fetch_add(1, Ordering::AcqRel) >= MAX_WAITING {
            WAITING.fetch_sub(1, Ordering::AcqRel);
            // Too many waiting: shown without click or reply.
            return show(title, body, None);
        }
        show_and_wait(chat, title, body, image);
        WAITING.fetch_sub(1, Ordering::AcqRel);
    });
}

#[cfg(windows)]
fn show_and_wait(chat: String, title: String, body: String, image: Option<PathBuf>) {
    use crate::toast::Response;
    let shown = match crate::toast::show(crate::platform::APP_ID, &tag(&chat), &title, &body, image.as_deref()) {
        Ok(s) => s,
        Err(e) => {
            log::warn!("toast failed: {e}");
            return show(title, body, None);
        }
    };
    match shown.wait() {
        Response::Click => clicked(chat),
        Response::Reply(text) => replied(chat, text),
        Response::Closed => {}
    }
}

#[cfg(not(windows))]
fn show_and_wait(chat: String, title: String, body: String, image: Option<PathBuf>) {
    let mut n = notify_rust::Notification::new();
    n.appname("Hafif").summary(&title).body(&body);
    if let Some(image) = image.as_deref().and_then(|p| p.to_str()) {
        n.image_path(image);
    }
    #[cfg(target_os = "macos")]
    n.reply("Yanıt yaz…");
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        n.action("default", "Aç");
        if let Some(id) = PENDING.lock().unwrap().as_ref().and_then(|p| p.get(&chat)?.id) {
            n.id(id);
        }
    }
    let handle = match n.show() {
        Ok(h) => h,
        Err(e) => return log::warn!("notification failed: {e}"),
    };
    #[cfg(all(unix, not(target_os = "macos")))]
    if let Some(p) = PENDING.lock().unwrap().as_mut().and_then(|p| p.get_mut(&chat)) {
        p.id = Some(handle.id());
    }
    wait_for_click(handle, chat);
}

fn clicked(chat: String) {
    if let Some(f) = ON_CLICK.get() {
        f(chat);
    }
}

#[cfg_attr(all(unix, not(target_os = "macos")), allow(dead_code, reason = "Linux notifications have no reply box"))]
fn replied(chat: String, text: String) {
    if let Some(f) = ON_REPLY.get() {
        f(chat, text);
    }
}

/// A notification of its own for `chat`, outside its gathered messages,
/// unless notifications are off.
pub fn single(chat: &str, title: String, text: &str) {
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

/// Blocks until the notification is clicked, answered or dismissed.
#[cfg(any(target_os = "macos", windows))]
fn wait_for_click(handle: notify_rust::NotificationHandle, chat: String) {
    let on = |r: &notify_rust::NotificationResponse| match r {
        notify_rust::NotificationResponse::Default => clicked(chat),
        notify_rust::NotificationResponse::Reply(text) => replied(chat, text.clone()),
        _ => {}
    };
    if let Err(e) = handle.wait_for_response(on) {
        log::debug!("notification response lost: {e}");
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
fn wait_for_click(handle: notify_rust::NotificationHandle, chat: String) {
    handle.wait_for_action(|action| {
        if action == "default" {
            clicked(chat);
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
    fn messages_of_a_chat_are_gathered() {
        let mut p = HashMap::new();
        assert_eq!(gather(&mut p, "a", "1".into()), (1, "1".into()));
        assert_eq!(gather(&mut p, "b", "x".into()), (1, "x".into()));
        assert_eq!(gather(&mut p, "a", "2".into()), (2, "1\n2".into()));
        for i in 3..=6 {
            gather(&mut p, "a", i.to_string());
        }
        assert_eq!(gather(&mut p, "a", "7".into()), (7, "+3 mesaj daha\n4\n5\n6\n7".into()));
        p.remove("a");
        assert_eq!(gather(&mut p, "a", "8".into()), (1, "8".into()));
    }

    #[test]
    fn toast_tag_is_short_and_stable() {
        let t = tag("905551112233@s.whatsapp.net");
        assert_eq!(t.len(), 16);
        assert_eq!(t, tag("905551112233@s.whatsapp.net"));
        assert_ne!(t, tag("120363000000000000@g.us"));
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
