//! Glue between the shared chat data and the Slint window.

use std::cell::RefCell;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Datelike, Local, TimeZone};
use slint::{Color, ComponentHandle, Image, Model, ModelRc, SharedString, VecModel};
use tokio::sync::mpsc::UnboundedSender;

use crate::backend::{self, Cmd};
use crate::store::{self, Chat, Data, Filter, Msg, Quote};
use crate::{AppWindow, ChatItem, ListItem, MsgItem, PollOption, StickerItem};

/// Own text messages can be edited for this long, like in WhatsApp.
const EDIT_WINDOW_SECS: i64 = 15 * 60;
/// WhatsApp takes "delete for everyone" only this long after sending; later
/// revokes are accepted by the server but ignored by the other phones.
pub const REVOKE_WINDOW_SECS: i64 = 60 * 60 * 60;

/// State shared by the UI thread and the WhatsApp thread.
pub struct Shared {
    pub data: Mutex<Data>,
    /// Id of the chat open in the window, read by the backend for unread
    /// counts and notifications.
    pub current: Mutex<String>,
    /// "çevrimiçi" / "son görülme …" by JID; never written to disk.
    pub presence: Mutex<HashMap<String, String>>,
    /// Whether incoming messages in the open chat count as read.
    pub focused: AtomicBool,
    pub dirty: AtomicBool,
    /// Bumped after each part of history from the phone, so a chat whose
    /// start was reached is read again.
    pub history_gen: std::sync::atomic::AtomicU64,
    /// Gemini settings, suggestions and assistant notes.
    pub ai: crate::ai::Ai,
    refresh_pending: AtomicBool,
    tx: Mutex<Option<UnboundedSender<Cmd>>>,
    ui: slint::Weak<AppWindow>,
    cache_path: PathBuf,
    /// The chat cache on disk; `None` when it could not be opened.
    pub(crate) db: Mutex<Option<crate::db::Db>>,
}

impl Shared {
    /// `cache_path` names the JSON cache of older versions; the database
    /// and media live in the same folder.
    pub fn new(ui: slint::Weak<AppWindow>, cache_path: PathBuf) -> Arc<Self> {
        let (db, mut data) = crate::db::open(cache_path.parent().unwrap_or(std::path::Path::new(".")));
        let merged = !data.merge_lid_chats().is_empty();
        Arc::new(Self {
            data: Mutex::new(data),
            current: Mutex::new(String::new()),
            presence: Mutex::new(HashMap::new()),
            focused: AtomicBool::new(true),
            dirty: AtomicBool::new(merged),
            history_gen: Default::default(),
            ai: crate::ai::Ai::load(cache_path.parent().unwrap_or(std::path::Path::new("."))),
            refresh_pending: AtomicBool::new(false),
            tx: Mutex::new(None),
            ui,
            cache_path,
            db: Mutex::new(db),
        })
    }

    pub fn connect(&self, tx: UnboundedSender<Cmd>) {
        *self.tx.lock().unwrap() = Some(tx);
    }

    /// Hands an action to the WhatsApp side. Without a connection (demo and
    /// tests) the action is applied to the local data only.
    pub fn send(self: &Arc<Self>, cmd: Cmd) {
        let tx = self.tx.lock().unwrap().clone();
        if let Some(tx) = tx {
            if tx.send(cmd).is_err() {
                log::warn!("WhatsApp command channel closed");
                self.toast("Bağlantı kapalı, işlem tamamlanamadı");
            }
            return;
        }
        match cmd {
            Cmd::Tracked { chat, text, delivery } => {
                self.send(Cmd::Send { chat, text, reply_to: None });
                delivery.finish(true);
            }
            Cmd::EditedPhoto { .. } => self.toast("Bunun için bağlantı gerekiyor"),
            Cmd::Send { chat, text, reply_to } => {
                let mut data = self.data.lock().unwrap();
                let quote = reply_to.and_then(|rid| {
                    let m = data.chats.get(&chat)?.msgs.iter().find(|m| m.id == rid)?;
                    Some(Quote { id: m.id.clone(), sender: data.sender_name(m).into(), text: m.preview() })
                });
                let now = chrono::Utc::now();
                let mentions = if chat.ends_with("@g.us") {
                    crate::mentions::outgoing(&text, data.members.get(&chat).map(Vec::as_slice).unwrap_or(&[]))
                } else {
                    Vec::new()
                };
                data.add_msg(
                    &chat,
                    Msg {
                        mentions,
                        id: format!("demo-{}", now.timestamp_nanos_opt().unwrap_or_default()),
                        from_me: true,
                        sender: "Sen".into(),
                        text,
                        ts: now.timestamp(),
                        ack: store::ACK_SENT,
                        seen: true,
                        quote,
                        ..Default::default()
                    },
                );
                drop(data);
                self.changed();
            }
            Cmd::OpenMedia { .. } | Cmd::SendFile { .. } => self.toast("Bunun için bağlantı gerekiyor"),
            Cmd::SendSticker { chat, id } => {
                let dir = self.media_dir();
                let new_id = format!("demo-st-{}", chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default());
                let from = dir.join(format!("{}.webp", backend::media_stem(&id)));
                let has_thumb = std::fs::copy(&from, dir.join(format!("{}.webp", backend::media_stem(&new_id)))).is_ok();
                let mut data = self.data.lock().unwrap();
                data.add_msg(
                    &chat,
                    Msg {
                        id: new_id,
                        from_me: true,
                        sender: "Sen".into(),
                        text: "Çıkartma".into(),
                        ts: chrono::Utc::now().timestamp(),
                        ack: store::ACK_SENT,
                        seen: true,
                        media: "sticker".into(),
                        has_thumb,
                        ..Default::default()
                    },
                );
                data.remember_sticker(&id);
                drop(data);
                self.changed();
            }
            Cmd::Poll { chat, question, options } => {
                let mut data = self.data.lock().unwrap();
                data.add_msg(
                    &chat,
                    Msg {
                        id: format!("demo-poll-{}", chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()),
                        from_me: true,
                        sender: "Sen".into(),
                        text: format!("📊 {question}"),
                        ts: chrono::Utc::now().timestamp(),
                        ack: store::ACK_SENT,
                        seen: true,
                        media: "poll".into(),
                        poll: Some(Box::new(store::Poll { options, selectable: 1, ..Default::default() })),
                        ..Default::default()
                    },
                );
                drop(data);
                self.changed();
            }
            Cmd::Forward { from, ids, to } => crate::forward::offline(self, &from, &ids, &to),
            c @ (Cmd::PostStatus { .. } | Cmd::DeleteStatus { .. } | Cmd::StatusReply { .. }) => crate::status::offline(self, c),
            Cmd::FetchStatus { .. } | Cmd::StatusAvatars { .. } => {}
            Cmd::Logout { wipe } => crate::account::offline_logout(self, wipe),
            c @ (Cmd::SendVoice { .. } | Cmd::PlayVoice { .. } | Cmd::Transcribe { .. } | Cmd::Translate { .. }) => {
                crate::voice_ui::offline(self, c)
            }
            other => backend::apply_local(self, &other),
        }
    }

    /// Whether a WhatsApp session is behind this (not the demo or tests).
    pub fn is_linked(&self) -> bool {
        self.tx.lock().unwrap().is_some()
    }

    pub fn media_dir(&self) -> PathBuf {
        self.cache_path.parent().map(|p| p.join("media")).unwrap_or_else(|| PathBuf::from("media"))
    }

    /// Marks the data as changed: schedules a save and one UI refresh.
    /// Bursts (history sync) collapse into a single refresh.
    pub fn changed(self: &Arc<Self>) {
        self.dirty.store(true, Ordering::Relaxed);
        if self.refresh_pending.swap(true, Ordering::AcqRel) {
            return;
        }
        let s = self.clone();
        let queued = slint::invoke_from_event_loop(move || {
            s.refresh_pending.store(false, Ordering::Release);
            if let Some(app) = s.ui.upgrade() {
                refresh(&app, &s);
                crate::viewer::sync(&app, &s);
            }
        });
        if queued.is_err() {
            // No event loop (tests): the next direct refresh picks it up.
            self.refresh_pending.store(false, Ordering::Release);
        }
    }

    pub fn save_if_dirty(&self) {
        if !self.dirty.swap(false, Ordering::AcqRel) {
            return;
        }
        self.write_cache();
    }

    /// The window, from the window's own thread only.
    pub fn window(&self) -> Option<AppWindow> {
        self.ui.upgrade()
    }

    pub fn ui_do(&self, f: impl FnOnce(AppWindow) + Send + 'static) {
        let _ = self.ui.upgrade_in_event_loop(f);
    }

    pub fn toast(&self, text: &str) {
        let text = text.to_string();
        self.ui_do(move |app| show_toast(&app, &text));
    }

    pub fn set_login_status(&self, text: &str) {
        let text = SharedString::from(text);
        self.ui_do(move |app| app.set_login_status(text));
    }

    pub fn set_connection_status(&self, text: &str) {
        let text = SharedString::from(text);
        self.ui_do(move |app| app.set_connection_status(text));
    }
}

/// One past the newest message of the window (`to_id`), by id, else by
/// its time when the message is no longer there; the whole chat without a
/// window.
fn window_end(m: &Models, msgs: &[store::Msg]) -> usize {
    let Some(id) = m.to_id.as_ref() else { return msgs.len() };
    if let Some(i) = msgs.iter().rposition(|x| x.id == *id) {
        return i + 1;
    }
    match msgs.iter().rposition(|x| x.ts <= m.to_ts) {
        Some(i) => i + 1,
        None => msgs.len().min(1),
    }
}

#[derive(Default)]
struct Models {
    chats: Rc<VecModel<ChatItem>>,
    /// Pinned chats shown as tiles above the list.
    pinned: Rc<VecModel<ChatItem>>,
    messages: Rc<VecModel<MsgItem>>,
    /// (chat id, message count, last message id) of what is on screen.
    shown: (String, usize, String),
    /// How many of the open chat's newest messages are on screen. Every
    /// bubble is a live UI element, so a chat opens with one page and grows
    /// a page at a time when scrolled to the top.
    limit: usize,
    /// The newest message on screen when the window was slid up past
    /// `MAX_SHOWN` rows; None shows the chat up to its newest message.
    to_id: Option<String>,
    /// The time of `to_id`'s message: if that message leaves memory (or is
    /// deleted), the window stays at that time instead of jumping to the
    /// newest messages.
    to_ts: i64,
    toast_timer: Option<slint::Timer>,
    typing_timer: Option<slint::Timer>,
    draft_timer: Option<slint::Timer>,
    /// Picture messages recently scrolled near the view, newest first.
    hot: std::collections::VecDeque<String>,
    /// What the files of each shown media message looked like, by id.
    views: HashMap<String, (String, crate::media::MediaView)>,
    /// The open chat whose first message is on screen: nothing older to read.
    chat_start: Option<String>,
    /// `Shared::history_gen` when `chat_start` was set.
    start_gen: u64,
    /// Oldest message id we asked the phone to go back from, by chat.
    phone_asked: HashMap<String, String>,
    /// Chats already read up to `MAX_MESSAGES_PER_CHAT` this session.
    filled: std::collections::HashSet<String>,
    /// Chat, first unread message and how many were unread when the chat
    /// was opened; drawn as a separator until another chat is opened.
    unread_mark: Option<(String, String, u32)>,
    thumbs: HashMap<String, Image>,
    stickers: Rc<VecModel<StickerItem>>,
    sticker_ids: Vec<String>,
    requested_avatars: std::collections::HashSet<String>,
}

thread_local! {
    static MODELS: RefCell<Models> = RefCell::default();
    /// Refreshes the window (set in `install`), for `refresh_soon`.
    static REFRESH_HOOK: RefCell<Option<Rc<dyn Fn()>>> = RefCell::new(None);
    /// Set by `refresh_messages`: `refresh` leaves the chat list alone.
    static MESSAGES_ONLY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static REFRESH_PENDING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Full pictures being decoded on a worker thread, by cache key.
    static DECODING: RefCell<std::collections::HashSet<String>> = RefCell::default();
    static BAD_PICTURES: RefCell<std::collections::HashSet<String>> = RefCell::default();
    /// Waveform bars per message, reused so an unchanged message compares
    /// equal and the list is not rebuilt.
    static WAVES: RefCell<HashMap<String, (Vec<u8>, ModelRc<f32>)>> = RefCell::default();
    /// Poll options per message, kept for the same reason.
    static POLLS: RefCell<HashMap<String, (Vec<PollOption>, ModelRc<PollOption>)>> = RefCell::default();
    /// Links found in each message's text.
    static LINKS: RefCell<HashMap<String, (Vec<SharedString>, ModelRc<SharedString>)>> = RefCell::default();
}

/// Web addresses in a message ("https://…", "http://…", "www.…"), at most
/// three, without trailing punctuation, made openable.
pub fn find_links(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for word in text.split(|c: char| c.is_whitespace() || c == '<' || c == '>' || c == '"') {
        let lower = word.to_ascii_lowercase();
        let start = ["https://", "http://", "www."].iter().filter_map(|p| lower.find(p)).min();
        let Some(start) = start else { continue };
        let url = word[start..].trim_end_matches(['.', ',', ';', ':', '!', '?', ')', ']', '}', '\'', '*', '_', '~']);
        if url.len() < 8 || !url[url.find("://").map_or(0, |i| i + 3)..].contains('.') {
            continue;
        }
        let url = if url.to_ascii_lowercase().starts_with("www.") { format!("https://{url}") } else { url.to_string() };
        if !out.contains(&url) {
            out.push(url);
        }
        if out.len() == 3 {
            break;
        }
    }
    out
}

/// "github.com/foo" for a chip: the address without scheme or "www.".
pub fn short_link(url: &str) -> String {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let rest = rest.strip_prefix("www.").unwrap_or(rest).trim_end_matches('/');
    if rest.chars().count() > 40 { format!("{}…", rest.chars().take(39).collect::<String>()) } else { rest.to_string() }
}

/// Only web and map links are handed to the system; nothing that could run
/// a program.
pub fn safe_to_open(url: &str) -> bool {
    let l = url.to_ascii_lowercase();
    (l.starts_with("https://") || l.starts_with("http://")) && !url.chars().any(|c| c.is_control() || c == ' ')
}

fn links_model(id: &str, items: Vec<SharedString>) -> ModelRc<SharedString> {
    if items.is_empty() {
        return ModelRc::default();
    }
    LINKS.with_borrow_mut(|p| {
        if let Some((src, model)) = p.get(id)
            && *src == items
        {
            return model.clone();
        }
        let model = ModelRc::new(VecModel::from(items.clone()));
        p.insert(id.to_string(), (items, model.clone()));
        model
    })
}

/// Name of a voter or other person known by JID ("" is us).
pub fn person_name(data: &Data, jid: &str) -> String {
    if jid.is_empty() {
        return "Sen".into();
    }
    data.contacts
        .get(jid)
        .or_else(|| data.contacts.get(data.resolve(jid)))
        .or_else(|| data.names.get(jid))
        .or_else(|| data.names.get(data.resolve(jid)))
        .cloned()
        .unwrap_or_else(|| backend::fallback_name(data, jid))
}

pub fn poll_options(data: &Data, poll: &store::Poll) -> Vec<PollOption> {
    let total = poll.voters().max(1) as f32;
    poll.tally()
        .into_iter()
        .map(|t| PollOption {
            name: t.name.into(),
            count: t.voters.len() as i32,
            share: t.voters.len() as f32 / total,
            mine: t.mine,
            voters: t.voters.iter().map(|v| person_name(data, v)).collect::<Vec<_>>().join(", ").into(),
        })
        .collect()
}

fn poll_model(id: &str, items: Vec<PollOption>) -> ModelRc<PollOption> {
    POLLS.with_borrow_mut(|p| {
        if let Some((src, model)) = p.get(id)
            && *src == items
        {
            return model.clone();
        }
        let model = ModelRc::new(VecModel::from(items.clone()));
        p.insert(id.to_string(), (items, model.clone()));
        model
    })
}

pub fn poll_summary(poll: &store::Poll) -> String {
    match poll.voters() {
        0 => "Henüz oy yok".into(),
        n => format!("{n} kişi oy verdi"),
    }
}

fn wave_model(id: &str, waveform: &[u8]) -> ModelRc<f32> {
    WAVES.with_borrow_mut(|w| {
        if let Some((src, model)) = w.get(id)
            && src == waveform
        {
            return model.clone();
        }
        let model = ModelRc::new(VecModel::from(crate::voice::bars(waveform)));
        w.insert(id.to_string(), (waveform.to_vec(), model.clone()));
        model
    })
}

/// Remembers the unsent text of a chat; it is written to disk with the
/// rest of the cache, so it survives a restart. Typing alone does not ask for
/// a save (a save encodes the whole cache); leaving the chat, sending and
/// quitting do.
fn keep_draft(s: &Shared, chat: &str, text: &str) {
    if keep_draft_in_memory(s, chat, text) {
        s.dirty.store(true, Ordering::Relaxed);
    }
}

/// Puts the open chat's draft into the cache (for "Taslak: …" and the next
/// save) without asking for a save. Called on quit too.
pub fn flush_draft(app: &AppWindow, s: &Shared) {
    if app.get_editing_id().is_empty() && keep_draft_in_memory(s, &app.get_current_chat_id(), &app.get_draft()) {
        s.dirty.store(true, Ordering::Relaxed);
    }
}

/// Returns whether the stored draft changed.
fn keep_draft_in_memory(s: &Shared, chat: &str, text: &str) -> bool {
    if chat.is_empty() {
        return false;
    }
    let mut data = s.data.lock().unwrap();
    if text.trim().is_empty() {
        data.drafts.remove(chat).is_some()
    } else if data.drafts.get(chat).map(String::as_str) != Some(text) {
        data.drafts.insert(chat.to_string(), text.to_string());
        true
    } else {
        false
    }
}

/// The first of a chat's unread messages and how many there are: the
/// newest `unread` messages from others.
pub fn first_unread(c: &Chat) -> Option<(String, u32)> {
    let n = c.unread;
    if n == 0 {
        return None;
    }
    let first = c.msgs.iter().rev().filter(|m| !m.from_me).nth(n as usize - 1).or_else(|| c.msgs.iter().find(|m| !m.from_me))?;
    Some((first.id.clone(), n))
}

/// "Taslak: …" in place of the last message, for chats other than the open one.
pub fn draft_preview(data: &Data, chat: &str) -> Option<String> {
    let text = data.drafts.get(chat)?;
    let line = text.lines().find(|l| !l.trim().is_empty())?.trim();
    Some(format!("Taslak: {line}"))
}

pub(crate) fn clear_compose(app: &AppWindow) {
    if !app.get_editing_id().is_empty() {
        app.set_draft("".into());
    }
    app.set_reply_id("".into());
    app.set_reply_sender("".into());
    app.set_reply_text("".into());
    app.set_editing_id("".into());
}

/// Binds the settings page to the saved settings.
fn install_settings(app: &AppWindow, shared: &Arc<Shared>) {
    use crate::Settings as Look;
    let st = crate::settings::get();
    let g = app.global::<Look>();
    g.set_glass(st.glass);
    g.set_blur(st.blur);
    g.set_dim(st.dim);
    g.set_accent(st.accent_color());
    g.set_mod_key(if cfg!(target_os = "macos") { "⌘" } else { "Ctrl" }.into());
    g.set_accent_hex(crate::settings::hex(st.accent_color()).into());
    g.set_accent_light(st.accent_light());
    g.set_show_background(st.show_background);
    g.set_notifications(st.notifications);
    g.set_notify_preview(st.notify_preview);
    g.set_stealth_read(st.stealth_read);
    g.set_stealth_typing(st.stealth_typing);
    g.set_stealth_online(st.stealth_online);
    g.set_privacy(st.privacy);
    g.set_privacy_auto(st.privacy_auto);
    g.set_animate_stickers(st.animate_stickers);
    let weak = app.as_weak();
    let shared = shared.clone();
    g.on_changed(move || {
        let Some(app) = weak.upgrade() else { return };
        let g = app.global::<Look>();
        let c = g.get_accent();
        let hex = crate::settings::hex(c);
        if g.get_accent_hex() != hex.as_str() {
            g.set_accent_hex(hex.clone().into());
        }
        g.set_accent_light(crate::settings::is_light(c));
        let was_online = !crate::settings::get().stealth_online;
        let now = crate::settings::update(|s| {
            s.glass = g.get_glass();
            s.blur = g.get_blur();
            s.dim = g.get_dim();
            s.accent = hex.clone();
            s.show_background = g.get_show_background();
            s.notifications = g.get_notifications();
            s.notify_preview = g.get_notify_preview();
            s.stealth_read = g.get_stealth_read();
            s.stealth_typing = g.get_stealth_typing();
            s.stealth_online = g.get_stealth_online();
            s.privacy = g.get_privacy();
            s.privacy_auto = g.get_privacy_auto();
            s.animate_stickers = g.get_animate_stickers();
        });
        if was_online == now.stealth_online {
            shared.send(Cmd::Presence(!now.stealth_online));
        }
    });
    g.on_test_notification(crate::notify::test_notification);
    install_background(app, &st.background);
    let weak = app.as_weak();
    g.on_hex_entered(move |text| {
        let Some(app) = weak.upgrade() else { return };
        let Some(hex) = crate::settings::parse_hex(&text) else { return };
        let c = crate::settings::Settings { accent: hex, ..Default::default() }.accent_color();
        let g = app.global::<Look>();
        if g.get_accent() != c {
            g.set_accent(c);
            g.invoke_changed();
        }
    });
}

/// Shows the background photo `name` ("" or a missing one: the built-in
/// photo) and the row of recently picked ones on the settings page.
/// Returns whether `name` is shown.
pub fn show_background(app: &AppWindow, data: &std::path::Path, name: &str) -> bool {
    use crate::background::{exists, files, recent};
    let g = app.global::<crate::Settings>();
    let f = files(data, name);
    let custom = exists(data, name)
        && match (Image::load_from_path(&f.full), Image::load_from_path(&f.blur)) {
            (Ok(full), Ok(blur)) => {
                g.set_background_image(full);
                g.set_background_blur(blur);
                true
            }
            _ => false,
        };
    if !custom {
        // Let go of the old photo's memory.
        g.set_background_image(Image::default());
        g.set_background_blur(Image::default());
    }
    g.set_custom_background(custom);
    g.set_background_id(if custom { name } else { "" }.into());
    let items: Vec<crate::BackgroundItem> = recent(data)
        .into_iter()
        .filter_map(|n| {
            let thumb = Image::load_from_path(&files(data, &n).thumb).ok()?;
            Some(crate::BackgroundItem { id: n.into(), thumb })
        })
        .collect();
    g.set_backgrounds(ModelRc::new(VecModel::from(items)));
    custom
}

fn install_background(app: &AppWindow, saved: &str) {
    let g = app.global::<crate::Settings>();
    if let Some(data) = crate::settings::data_dir() {
        show_background(app, &data, saved);
    }
    let weak = app.as_weak();
    g.on_use_background(move |id| {
        let (Some(app), Some(data)) = (weak.upgrade(), crate::settings::data_dir()) else { return };
        let shown = show_background(&app, &data, &id);
        crate::settings::update(|s| s.background = if shown { id.to_string() } else { String::new() });
        app.global::<crate::Settings>().set_background_status("".into());
    });
    let weak = app.as_weak();
    g.on_pick_background(move || {
        let Some(app) = weak.upgrade() else { return };
        let g = app.global::<crate::Settings>();
        if g.get_background_status() == "Hazırlanıyor…" {
            return;
        }
        let (Some(path), Some(data)) = (pick_file("background"), crate::settings::data_dir()) else { return };
        g.set_background_status("Hazırlanıyor…".into());
        let weak = app.as_weak();
        // Decoding and scaling a large photo takes a moment; the window
        // stays responsive meanwhile.
        std::thread::spawn(move || {
            let result = crate::background::import(&data, &path);
            let _ = weak.upgrade_in_event_loop(move |app| {
                let g = app.global::<crate::Settings>();
                match result {
                    Ok(name) => {
                        show_background(&app, &data, &name);
                        crate::settings::update(|s| s.background = name.clone());
                        g.set_show_background(true);
                        g.set_background_status("".into());
                        g.invoke_changed();
                    }
                    Err(e) => g.set_background_status(e.into()),
                }
            });
        });
    });
}

/// Bubbles added to the open chat at a time.
pub const PAGE: usize = 60;
/// The most bubbles on screen at once. Scrolling further up drops the
/// newest ones from the bottom, and scrolling back down brings them back,
/// so a long scroll never holds more than this many live rows.
pub const MAX_SHOWN: usize = 2 * PAGE;

/// Keys of `Models::thumbs` that are photo files (the others are profile
/// pictures and stickers).
fn is_media_key(key: &str) -> bool {
    key.contains('/') || key.contains('\\')
}

/// Shows the page of messages before the oldest one on screen, from memory
/// or else from the database, keeping the view where it was.
fn load_older(app: &AppWindow, s: &Arc<Shared>) {
    let _t = crate::perf::span("eski sayfa");
    let chat = app.get_current_chat_id().to_string();
    if chat.is_empty() {
        return;
    }
    // Every scroll step near the top asks again; one page at a time, and no
    // more database reads once the start of the chat was reached.
    let busy = MODELS.with_borrow(|m| {
        m.chat_start.as_deref() == Some(chat.as_str()) && m.start_gen == s.history_gen.load(Ordering::Relaxed)
    });
    if busy {
        return;
    }
    // Messages above the first one on screen.
    let hidden = {
        let data = s.data.lock().unwrap();
        let Some(c) = data.chats.get(&chat) else { return };
        MODELS.with_borrow(|m| {
            let end = m
                .to_id
                .as_ref()
                .and_then(|id| c.msgs.iter().rposition(|x| x.id == *id))
                .map_or(c.msgs.len(), |i| i + 1);
            end.saturating_sub(m.limit)
        })
    };
    if hidden == 0 && s.load_older(&chat, 200) == 0 {
        ask_phone_for_older(s, &chat);
        let generation = s.history_gen.load(Ordering::Relaxed);
        MODELS.with_borrow_mut(|m| {
            m.chat_start = Some(chat);
            m.start_gen = generation;
        });
        return;
    }
    page_messages(app, s, &chat, false);
}

/// Past the oldest message on this computer, asks the phone for older
/// ones, once per oldest message. They arrive later as a history part.
fn ask_phone_for_older(s: &Arc<Shared>, chat: &str) {
    let oldest = {
        let data = s.data.lock().unwrap();
        let Some(c) = data.chats.get(chat) else { return };
        let Some(m) = c.msgs.iter().find(|m| !m.id.starts_with("hs-") && !m.id.starts_with("local-")) else {
            return;
        };
        (m.id.clone(), m.from_me, m.ts)
    };
    let fresh = MODELS.with_borrow_mut(|m| {
        if m.phone_asked.get(chat) == Some(&oldest.0) {
            return false;
        }
        m.phone_asked.insert(chat.to_string(), oldest.0.clone());
        true
    });
    if fresh {
        let (id, from_me, ts) = oldest;
        s.send(Cmd::FetchHistory { chat: chat.to_string(), id, from_me, ts });
    }
}

/// Compute both edges before publishing a single model change. At the
/// beginning/end of history the last page may be shorter than PAGE.
fn page_messages(app: &AppWindow, s: &Arc<Shared>, chat: &str, newer: bool) {
    let data = s.data.lock().unwrap();
    let Some(c) = data.chats.get(chat) else { return };
    let anchor = MODELS.with_borrow_mut(|m| {
        let end = window_end(m, &c.msgs);
        let start = end.saturating_sub(m.limit);
        let (first, new_end) = if newer {
            let next = (end + PAGE).min(c.msgs.len());
            (start.max(next.saturating_sub(MAX_SHOWN)), next)
        } else {
            let first = start.saturating_sub(PAGE);
            (first, end.min(first + MAX_SHOWN))
        };
        if new_end <= first { return None; }
        let edge = if newer { m.messages.row_count().saturating_sub(1) } else { 0 };
        let anchor = m.messages.row_data(edge).filter(|row|
            c.msgs[first..new_end].iter().any(|msg| msg.id == row.id.as_str()));
        m.to_id = (new_end < c.msgs.len()).then(|| c.msgs[new_end - 1].id.clone());
        m.to_ts = c.msgs[new_end - 1].ts;
        m.limit = new_end - first;
        m.chat_start = None;
        anchor
    });
    drop(data);
    if let Some(row) = anchor { app.invoke_anchor_page(row.id, newer); }
    refresh_messages(app, s);
}

/// Scrolled to the bottom of a window slid up: brings back a page of newer
/// messages below and drops as many from the top, keeping the view.
fn load_newer(app: &AppWindow, s: &Arc<Shared>) {
    let _t = crate::perf::span("yeni sayfa");
    let chat = app.get_current_chat_id().to_string();
    if chat.is_empty() || MODELS.with_borrow(|m| m.to_id.is_none()) {
        return;
    }
    page_messages(app, s, &chat, true);
}

/// The jump button: back to the newest messages.
fn load_newest(app: &AppWindow, s: &Arc<Shared>) {
    let windowed = MODELS.with_borrow_mut(|m| {
        let was = m.to_id.take().is_some();
        if was {
            m.limit = PAGE;
            m.chat_start = None;
        }
        was
    });
    if windowed {
        refresh(app, s);
    }
    app.invoke_scroll_to_bottom();
}

pub fn install(app: &AppWindow, shared: &Arc<Shared>) {
    install_settings(app, shared);
    crate::perf::watch_frames(app.window());
    {
        let s = shared.clone();
        let weak = app.as_weak();
        REFRESH_HOOK.with_borrow_mut(|h| {
            *h = Some(Rc::new(move || {
                if let Some(app) = weak.upgrade() {
                    refresh_messages(&app, &s);
                }
            }))
        });
    }
    {
        // Memory by category in the log every 30 seconds (see memreport).
        let s = shared.clone();
        let weak = app.as_weak();
        let timer = slint::Timer::default();
        let tick = move || {
            if let Some(app) = weak.upgrade() {
                log::warn!("{}", memory_report(&app, &s));
            }
        };
        timer.start(slint::TimerMode::Repeated, std::time::Duration::from_secs(30), tick);
        std::mem::forget(timer);
    }
    {
        let weak = app.as_weak();
        app.on_msg_step(move |id, step| {
            let Some(app) = weak.upgrade() else { return "".into() };
            msg_step(&app.get_messages(), &id, step).into()
        });
    }
    {
        let s = shared.clone();
        let weak = app.as_weak();
        app.on_load_older(move || {
            if let Some(app) = weak.upgrade() {
                load_older(&app, &s);
            }
        });
        let s = shared.clone();
        let weak = app.as_weak();
        app.on_load_newer(move || {
            if let Some(app) = weak.upgrade() {
                load_newer(&app, &s);
            }
        });
        let s = shared.clone();
        let weak = app.as_weak();
        app.on_load_newest(move || {
            if let Some(app) = weak.upgrade() {
                load_newest(&app, &s);
            }
        });
    }
    MODELS.with_borrow(|m| {
        app.set_chats(ModelRc::from(m.chats.clone()));
        app.set_pinned(ModelRc::from(m.pinned.clone()));
        app.set_messages(ModelRc::from(m.messages.clone()));
        app.set_stickers(ModelRc::from(m.stickers.clone()));
    });
    let dir = shared.media_dir();
    app.global::<crate::StickerAnim>()
        .on_frame(move |id, ms| crate::sticker_anim::frame(&dir, &id, ms as i64));
    crate::ai::install(app, shared);

    {
        let s = shared.clone();
        let weak = app.as_weak();
        app.on_open_chat(move |id| {
            let Some(app) = weak.upgrade() else { return };
            open_chat(&app, &s, &id);
        });
    }
    {
        let s = shared.clone();
        let weak = app.as_weak();
        app.on_send_text(move |chat, text| {
            let Some(app) = weak.upgrade() else { return };
            let text = text.trim().to_string();
            if chat.is_empty() || text.is_empty() {
                return;
            }
            let editing = app.get_editing_id().to_string();
            let reply = app.get_reply_id().to_string();
            if editing.is_empty() {
                keep_draft(&s, &chat, "");
            }
            if !editing.is_empty() {
                s.send(Cmd::Edit { chat: chat.to_string(), id: editing, text });
            } else {
                app.global::<crate::MentionState>().set_open(false);
                s.send(Cmd::Send {
                    chat: chat.to_string(),
                    text: crate::mentions::take_encoded(&text),
                    reply_to: (!reply.is_empty()).then_some(reply),
                });
            }
            app.set_reply_id("".into());
            app.set_reply_sender("".into());
            app.set_reply_text("".into());
            app.set_editing_id("".into());
        });
    }
    {
        let s = shared.clone();
        let weak = app.as_weak();
        app.on_shortcut(move |what| {
            if let Some(app) = weak.upgrade() {
                shortcut(&app, &s, &what);
            }
        });
    }
    {
        let weak = app.as_weak();
        app.on_cancel_compose(move || {
            if let Some(app) = weak.upgrade() {
                clear_compose(&app);
            }
        });
    }
    {
        let s = shared.clone();
        let weak = app.as_weak();
        app.on_typed(move |chat| {
            if let Some(app) = weak.upgrade() {
                crate::mentions::on_draft(&app, &s);
                keep_draft_after_pause(&app, &s);
            }
            if !chat.is_empty() {
                s.send(Cmd::Typing { chat: chat.to_string() });
            }
        });
    }
    {
        let s = shared.clone();
        let weak = app.as_weak();
        app.on_msg_action(move |action, id, extra| {
            let Some(app) = weak.upgrade() else { return };
            msg_action(&app, &s, &action, &id, &extra);
        });
    }
    {
        let s = shared.clone();
        let weak = app.as_weak();
        app.on_chat_action(move |action, id| {
            let Some(app) = weak.upgrade() else { return };
            chat_action(&app, &s, &action, &id);
        });
    }
    for_each_refresh_trigger(app, shared);
    install_window_controls(app);
    install_compose_extras(app, shared);
    crate::voice_ui::install(app, shared);
    crate::forward::install(app, shared);
    crate::account::install(app, shared);
    crate::schedule::install(app, shared);
    crate::mentions::install(app, shared);
    crate::status::install(app, shared);
    crate::viewer::install(app, shared);
    crate::composer::install(app, shared);
    crate::select::install(app, shared);
    crate::export::install(app, shared);
    crate::star::install(app, shared);
    crate::search::install(app, shared);
    crate::emoji::install(app, shared);
    crate::video::install(app);
    crate::call::install(app, shared);

    // "typing…" fades out by itself after a few seconds.
    let s = shared.clone();
    let weak = app.as_weak();
    let timer = slint::Timer::default();
    timer.start(slint::TimerMode::Repeated, std::time::Duration::from_secs(2), move || {
        let now = chrono::Utc::now().timestamp();
        let mut expired = false;
        for c in s.data.lock().unwrap().chats.values_mut() {
            if c.typing.as_ref().is_some_and(|t| t.until <= now) {
                c.typing = None;
                expired = true;
            }
        }
        if expired && let Some(app) = weak.upgrade() {
            refresh(&app, &s);
        }
    });
    MODELS.with_borrow_mut(|m| m.typing_timer = Some(timer));
}

/// How long typing must pause before the draft is put into the cache.
const DRAFT_PAUSE_MS: u64 = 800;

/// Keeps the draft once typing pauses, so a key press never waits for the
/// cache lock (a background save may hold it while encoding).
fn keep_draft_after_pause(app: &AppWindow, s: &Arc<Shared>) {
    let pending = MODELS.with_borrow(|m| m.draft_timer.as_ref().is_some_and(|t| t.running()));
    if pending {
        MODELS.with_borrow(|m| {
            if let Some(t) = &m.draft_timer {
                t.restart();
            }
        });
        return;
    }
    let weak = app.as_weak();
    let s = s.clone();
    let timer = slint::Timer::default();
    timer.start(slint::TimerMode::SingleShot, std::time::Duration::from_millis(DRAFT_PAUSE_MS), move || {
        if let Some(app) = weak.upgrade()
            && app.get_editing_id().is_empty()
        {
            keep_draft_in_memory(&s, &app.get_current_chat_id(), &app.get_draft());
        }
    });
    MODELS.with_borrow_mut(|m| m.draft_timer = Some(timer));
}

/// Attach menu, sticker picker and poll composer.
fn install_compose_extras(app: &AppWindow, shared: &Arc<Shared>) {
    let s = shared.clone();
    let weak = app.as_weak();
    app.on_attach(move |kind| {
        let Some(app) = weak.upgrade() else { return };
        let chat = app.get_current_chat_id().to_string();
        if chat.is_empty() {
            return;
        }
        if kind == "contact" {
            crate::forward::start_contacts(&app, &s);
            return;
        }
        // Photos, videos and documents go to the screen before sending.
        if kind == "media" || kind == "document" {
            let files = crate::composer::pick_files_as(&kind);
            crate::composer::add(&app, &chat, files);
            return;
        }
        if let Some(path) = pick_file(&kind) {
            s.send(Cmd::SendFile { chat, path, kind: kind.to_string(), caption: String::new() });
        }
    });
    let weak = app.as_weak();
    app.on_paste_image(move || {
        let Some(app) = weak.upgrade() else { return false };
        let chat = app.get_current_chat_id().to_string();
        if chat.is_empty() {
            return false;
        }
        let Some(path) = clipboard_image() else { return false };
        crate::composer::add(&app, &chat, vec![(path, "media".into())]);
        true
    });
    let s = shared.clone();
    let weak = app.as_weak();
    app.on_send_sticker(move |id| {
        let Some(app) = weak.upgrade() else { return };
        let chat = app.get_current_chat_id().to_string();
        if !chat.is_empty() {
            s.send(Cmd::SendSticker { chat, id: id.to_string() });
            app.invoke_scroll_to_bottom();
        }
    });
    let s = shared.clone();
    let weak = app.as_weak();
    app.on_send_location(move |place, name| {
        let Some(app) = weak.upgrade() else { return false };
        let chat = app.get_current_chat_id().to_string();
        let Some((lat, lon)) = crate::media::parse_location(&place) else {
            show_toast(&app, "Konum anlaşılamadı: '41.03, 29.02' ya da harita bağlantısı yapıştır");
            return false;
        };
        if !chat.is_empty() {
            s.send(Cmd::SendLocation { chat, lat, lon, name: name.to_string() });
            app.invoke_scroll_to_bottom();
        }
        true
    });
    app.on_open_map(|| {
        let _ = opener::open_browser("https://www.openstreetmap.org/");
    });
    let s = shared.clone();
    let weak = app.as_weak();
    app.on_send_poll(move |q, a, b, c, d| {
        let Some(app) = weak.upgrade() else { return };
        let chat = app.get_current_chat_id().to_string();
        let options: Vec<String> =
            [a, b, c, d].iter().map(|o| o.trim().to_string()).filter(|o| !o.is_empty()).collect();
        if chat.is_empty() || q.trim().is_empty() || options.len() < 2 {
            return;
        }
        s.send(Cmd::Poll { chat, question: q.trim().to_string(), options });
    });
}

/// A picture on the clipboard (screenshot tool, "Copy image"), saved as a
/// JPEG in the temp folder; None when the clipboard holds no picture.
fn clipboard_image() -> Option<PathBuf> {
    if cfg!(test) {
        return None;
    }
    let img = arboard::Clipboard::new().ok()?.get_image().ok()?;
    let path = std::env::temp_dir().join(format!("hafif-pano-{}.jpg", chrono::Utc::now().timestamp_millis()));
    save_clipboard_jpeg(img.width, img.height, &img.bytes, &path)?;
    Some(path)
}

/// Writes RGBA pixels as a JPEG (alpha dropped onto white).
pub(crate) fn save_clipboard_jpeg(width: usize, height: usize, rgba: &[u8], path: &std::path::Path) -> Option<()> {
    if width == 0 || height == 0 || rgba.len() < width * height * 4 {
        return None;
    }
    let rgb: Vec<u8> = rgba[..width * height * 4]
        .chunks_exact(4)
        .flat_map(|p| {
            let a = p[3] as u32;
            [0, 1, 2].map(|i| ((p[i] as u32 * a + 255 * (255 - a)) / 255) as u8)
        })
        .collect();
    let img = image::RgbImage::from_raw(width as u32, height as u32, rgb)?;
    let mut out = std::io::BufWriter::new(std::fs::File::create(path).ok()?);
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 90).encode_image(&img).ok()
}

/// Opens the system file dialog for the attach menu entry. HAFIF_PICK
/// chooses the file instead, for tests and demos; tests never open a dialog.
pub(crate) fn pick_file(kind: &str) -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("HAFIF_PICK") {
        return Some(PathBuf::from(path));
    }
    if cfg!(test) {
        return None;
    }
    let dialog = rfd::FileDialog::new();
    let dialog = match kind {
        "media" | "view-once" => dialog.add_filter("Fotoğraf ve video", &["jpg", "jpeg", "png", "gif", "webp", "mp4", "mov", "m4v", "3gp", "webm"]),
        "audio" => dialog.add_filter("Ses", &["mp3", "ogg", "opus", "m4a", "aac", "wav"]),
        "sticker-file" => dialog.add_filter("Resim", &["png", "jpg", "jpeg", "webp", "gif"]),
        "background" => dialog.add_filter("Fotoğraf", crate::background::EXTENSIONS),
        _ => dialog,
    };
    dialog.pick_file()
}

/// Buttons and drag handling of the custom title bar.
fn install_window_controls(app: &AppWindow) {
    use slint::winit_030::WinitWindowAccessor;
    use slint::winit_030::winit::window::ResizeDirection;

    let weak = app.as_weak();
    app.on_drag_window(move || {
        if let Some(app) = weak.upgrade() {
            app.window().with_winit_window(|w| {
                let _ = w.drag_window();
            });
        }
    });
    let weak = app.as_weak();
    app.on_resize_window(move |edge| {
        let dir = match edge.as_str() {
            "n" => ResizeDirection::North,
            "s" => ResizeDirection::South,
            "e" => ResizeDirection::East,
            "w" => ResizeDirection::West,
            "ne" => ResizeDirection::NorthEast,
            "nw" => ResizeDirection::NorthWest,
            "se" => ResizeDirection::SouthEast,
            _ => ResizeDirection::SouthWest,
        };
        if let Some(app) = weak.upgrade() {
            app.window().with_winit_window(|w| {
                let _ = w.drag_resize_window(dir);
            });
        }
    });
    let weak = app.as_weak();
    app.on_toggle_maximize(move || {
        if let Some(app) = weak.upgrade() {
            let max = !app.window().is_maximized();
            app.window().set_maximized(max);
            app.set_is_maximized(max);
        }
    });
    let weak = app.as_weak();
    app.on_minimize(move || {
        if let Some(app) = weak.upgrade() {
            app.window().set_minimized(true);
        }
    });
    app.on_close_window(|| {
        let _ = slint::quit_event_loop();
    });
}

fn for_each_refresh_trigger(app: &AppWindow, shared: &Arc<Shared>) {
    let s = shared.clone();
    let weak = app.as_weak();
    app.on_search_changed(move |_| {
        if let Some(app) = weak.upgrade() {
            refresh(&app, &s);
            crate::search::query_changed(&app, &s);
        }
    });
    let s = shared.clone();
    let weak = app.as_weak();
    app.on_filter_changed(move |_| {
        if let Some(app) = weak.upgrade() {
            refresh(&app, &s);
        }
    });
}

pub fn open_chat(app: &AppWindow, s: &Arc<Shared>, id: &str) {
    if MODELS.with_borrow(|m| m.shown.0 != id) {
        crate::select::clear(app);
        crate::search::chat_left(app);
    }
    // Another chat (a notification click): the send screen was for the
    // one left, so it goes, as in WhatsApp.
    crate::composer::chat_opened(app, id);
    *s.current.lock().unwrap() = id.to_string();
    s.data.lock().unwrap().open = id.to_string();
    crate::notify::seen(id);
    app.set_current_chat_id(id.into());
    MODELS.with_borrow_mut(|m| {
        // The chat whose messages are on screen owns the draft.
        let previous = m.shown.0.clone();
        if previous != id {
            if !app.get_editing_id().is_empty() {
                app.set_draft("".into());
            }
            keep_draft(s, &previous, &app.get_draft());
            m.unread_mark = s.data.lock().unwrap().chats.get(id).and_then(first_unread).map(|(msg, n)| (id.to_string(), msg, n));
            let draft = s.data.lock().unwrap().drafts.get(id).cloned().unwrap_or_default();
            app.set_draft(draft.into());
            app.set_reply_id("".into());
            app.set_reply_sender("".into());
            app.set_reply_text("".into());
            app.set_editing_id("".into());
        }
    });
    // Only the newest messages of each chat are read at start; an opened
    // chat gets the rest of its page from the database once.
    if MODELS.with_borrow_mut(|m| m.filled.insert(id.to_string())) {
        let have = s.data.lock().unwrap().chats.get(id).map_or(0, |c| c.msgs.len());
        let want = crate::store::MAX_MESSAGES_PER_CHAT.saturating_sub(have);
        if want > 0 {
            s.load_older(id, want);
        }
    }
    let unread = s.data.lock().unwrap().mark_read(id);
    s.dirty.store(true, Ordering::Relaxed);
    if !unread.is_empty() {
        s.send(Cmd::Read { chat: id.to_string(), items: unread });
    }
    s.send(Cmd::Opened { chat: id.to_string() });
    refresh(app, s);
    app.invoke_focus_input();
}

/// Chats whose older messages left memory (see `Shared::trim_memory`) get
/// their page from disk again when opened.
pub fn forget_filled(chats: &[String]) {
    MODELS.with_borrow_mut(|m| {
        for c in chats {
            m.filled.remove(c);
        }
    });
}

/// Opens `chat` at message `id` (e.g. from the starred list), reading older
/// messages from disk until it is in memory, and highlights it. False when
/// the message is not kept on this computer.
pub fn show_message(app: &AppWindow, s: &Arc<Shared>, chat: &str, id: &str, ts: i64) -> bool {
    open_chat(app, s, chat);
    let find = || {
        let data = s.data.lock().unwrap();
        let c = data.chats.get(chat)?;
        Some((c.msgs.iter().position(|m| m.id == id), c.msgs.first().map_or(0, |m| m.ts)))
    };
    let mut found = find();
    // A page at a time, up to a few thousand messages back, and not past
    // the message's own time.
    for _ in 0..20 {
        let Some((None, oldest)) = found else { break };
        if oldest < ts || s.load_older(chat, 200) == 0 {
            break;
        }
        found = find();
    }
    let Some((Some(idx), _)) = found else { return false };
    {
        let data = s.data.lock().unwrap();
        let Some(c) = data.chats.get(chat) else { return false };
        // The message in the middle of a window of shown messages.
        let end = (idx + PAGE / 2).min(c.msgs.len() - 1);
        MODELS.with_borrow_mut(|m| {
            m.to_id = (end + 1 < c.msgs.len()).then(|| c.msgs[end].id.clone());
            m.to_ts = c.msgs[end].ts;
            m.limit = PAGE;
            m.chat_start = None;
        });
    }
    refresh(app, s);
    let weak = app.as_weak();
    let id = SharedString::from(id);
    slint::Timer::single_shot(std::time::Duration::from_millis(80), move || {
        if let Some(app) = weak.upgrade() {
            app.set_picked_id("".into());
            app.set_picked_id(id);
        }
    });
    true
}

/// Scrolls to the message that `id` replies to and highlights it for a
/// moment, loading older messages from disk when needed.
fn goto_quote(app: &AppWindow, s: &Arc<Shared>, chat: &str, id: &str) {
    let quoted = {
        let data = s.data.lock().unwrap();
        data.chats.get(chat).and_then(|c| c.msgs.iter().find(|m| m.id == id)).and_then(|m| m.quote.as_ref()).map(|q| q.id.clone())
    };
    let Some(quoted) = quoted.filter(|q| !q.is_empty()) else { return };
    if !show_message(app, s, chat, &quoted, 0) {
        show_toast(app, "Mesaj bulunamadı");
        return;
    }
    let weak = app.as_weak();
    slint::Timer::single_shot(std::time::Duration::from_millis(1800), move || {
        if let Some(app) = weak.upgrade() {
            if app.get_picked_id() == quoted.as_str() {
                app.set_picked_id("".into());
            }
        }
    });
}

/// The message `step` places after `id` (-1: the one before), skipping
/// deleted ones. "" past the newest; going up from "" picks the newest.
pub fn msg_step(msgs: &ModelRc<MsgItem>, id: &str, step: i32) -> String {
    let ids: Vec<_> = msgs.iter().filter(|m| !m.deleted && !m.id.is_empty()).map(|m| m.id.to_string()).collect();
    let Some(last) = ids.len().checked_sub(1) else { return String::new() };
    match ids.iter().position(|m| m == id) {
        None if step < 0 => ids[last].clone(),
        None => String::new(),
        Some(i) if step < 0 => ids[i.saturating_sub(1)].clone(),
        Some(i) => ids.get(i + 1).cloned().unwrap_or_default(),
    }
}

pub fn msg_action(app: &AppWindow, s: &Arc<Shared>, action: &str, id: &str, extra: &str) {
    let chat = app.get_current_chat_id().to_string();
    if chat.is_empty() {
        return;
    }
    let (chat, id) = (chat, id.to_string());
    match action {
        "reply" | "edit" | "copy" => {
            // E on a picked message: only where the edit menu would offer it.
            if action == "edit" && extra == "key" && !app.get_messages().iter().any(|m| m.id == id.as_str() && m.can_edit) {
                return;
            }
            let data = s.data.lock().unwrap();
            let Some(m) = data.chats.get(&chat).and_then(|c| c.msgs.iter().find(|m| m.id == id)) else { return };
            let (sender, preview, text) = (data.sender_name(m).to_string(), m.preview(), m.text.clone());
            drop(data);
            match action {
                "reply" => {
                    if !app.get_editing_id().is_empty() {
                        app.set_draft("".into());
                    }
                    app.set_editing_id("".into());
                    app.set_reply_id(id.into());
                    app.set_reply_sender(sender.into());
                    app.set_reply_text(preview.into());
                }
                "edit" => {
                    app.set_reply_id("".into());
                    app.set_reply_sender("".into());
                    app.set_editing_id(id.into());
                    app.set_reply_text(preview.into());
                    app.set_draft(text.into());
                }
                _ => {
                    let ok = arboard::Clipboard::new().and_then(|mut c| c.set_text(text)).is_ok();
                    show_toast(app, if ok { "Kopyalandı" } else { "Kopyalanamadı" });
                    return;
                }
            }
            app.invoke_focus_input();
        }
        "revoke" => {
            if app.get_reply_id() == id.as_str() || app.get_editing_id() == id.as_str() {
                clear_compose(app);
            }
            s.send(Cmd::Revoke { chat, id });
        }
        "delete-me" => {
            if app.get_reply_id() == id.as_str() || app.get_editing_id() == id.as_str() {
                clear_compose(app);
            }
            s.send(Cmd::DeleteForMe { chat, id });
        }
        "star" | "unstar" => {
            let m = s.data.lock().unwrap().chats.get(&chat).and_then(|c| c.msgs.iter().find(|m| m.id == id)).cloned();
            if let Some(m) = m {
                crate::star::set(s, &chat, &m, action == "star");
            }
        }
        "pin" => s.send(Cmd::PinMsg { chat, id, pin: true }),
        "unpin" => s.send(Cmd::PinMsg { chat, id, pin: false }),
        "react" => s.send(Cmd::React { chat, id, emoji: extra.to_string() }),
        "near" => picture_near(&id),
        "goto-quote" => goto_quote(app, s, &chat, &id),
        "open" if crate::viewer::handles(s, &chat, &id) => crate::viewer::open(app, s, &chat, &id),
        "open" => {
            show_toast(app, "Açılıyor…");
            s.send(Cmd::OpenMedia { chat, id });
        }
        "play" => crate::voice_ui::toggle(app, s, &id),
        "transcribe" => {
            if !crate::transcribe::ready(&s.media_dir().parent().unwrap_or(std::path::Path::new("."))) {
                show_toast(app, "İlk seferde konuşma modeli indirilecek (~190 MB)");
            }
            s.send(Cmd::Transcribe { chat, id });
        }
        "translate" => s.send(Cmd::Translate { chat, id }),
        "open-url" | "open-link" => {
            let url = {
                let data = s.data.lock().unwrap();
                let Some(m) = data.chats.get(&chat).and_then(|c| c.msgs.iter().find(|m| m.id == id)) else { return };
                if action == "open-url" {
                    m.card.as_ref().map(|c| c.url.clone())
                } else {
                    let card_url = m.card.as_ref().map(|c| c.url.clone()).unwrap_or_default();
                    let links: Vec<String> = find_links(&m.text).into_iter().filter(|l| *l != card_url).collect();
                    extra.parse::<usize>().ok().and_then(|i| links.get(i).cloned())
                }
            };
            match url.filter(|u| safe_to_open(u)) {
                Some(u) => {
                    if opener::open_browser(&u).is_err() {
                        show_toast(app, "Bağlantı açılamadı");
                    }
                }
                None => show_toast(app, "Bağlantı açılamadı"),
            }
        }
        "start-chat" => {
            let card = {
                let data = s.data.lock().unwrap();
                data.chats.get(&chat).and_then(|c| c.msgs.iter().find(|m| m.id == id)).and_then(|m| m.card.clone())
            };
            let Some(card) = card.filter(|c| !c.jid.is_empty()) else {
                show_toast(app, "Bu kişinin WhatsApp numarası kartta yok");
                return;
            };
            {
                let mut data = s.data.lock().unwrap();
                let target = data.chat_id(&card.jid);
                let c = data.chat_mut(&target);
                if c.name.is_none() && !card.title.is_empty() {
                    c.name = Some(card.title.clone());
                }
                if c.last_ts == 0 {
                    c.last_ts = chrono::Utc::now().timestamp();
                }
            }
            let target = s.data.lock().unwrap().chat_id(&card.jid);
            open_chat(app, s, &target);
        }
        "vote" => {
            let next = {
                let mut data = s.data.lock().unwrap();
                data.msg_mut(&chat, &id).and_then(|m| m.poll.as_ref()).map(|p| p.toggled(extra))
            };
            if let Some(options) = next {
                s.send(Cmd::Vote { chat, id, options });
            }
        }
        "forward" => crate::forward::start(app, s, &chat, vec![id]),
        "info" => crate::receipts::show(app, s, &chat, &id),
        "retry" => {
            // A failed text goes out again as a new message in its place.
            let mut data = s.data.lock().unwrap();
            let Some(m) = data.chats.get(&chat).and_then(|c| c.msgs.iter().find(|m| m.id == id)) else { return };
            if !(m.from_me && m.failed && m.media.is_empty() && !m.text.is_empty()) {
                return;
            }
            let (text, reply_to) = (m.text.clone(), m.quote.as_ref().map(|q| q.id.clone()));
            data.delete_for_me(&chat, &id);
            drop(data);
            s.dirty.store(true, Ordering::Relaxed);
            s.send(Cmd::Send { chat, text, reply_to });
        }
        "copy-name" | "copy-number" => {
            let data = s.data.lock().unwrap();
            let Some(m) = data.chats.get(&chat).and_then(|c| c.msgs.iter().find(|m| m.id == id)) else { return };
            let text = if action == "copy-name" { Some(data.sender_name(m).to_string()) } else { sender_number(&data, &m.sender_id) };
            drop(data);
            let Some(text) = text else {
                show_toast(app, "Bu kişinin numarası bilinmiyor");
                return;
            };
            let ok = arboard::Clipboard::new().and_then(|mut c| c.set_text(text)).is_ok();
            show_toast(app, if ok { "Kopyalandı" } else { "Kopyalanamadı" });
        }
        _ => log::warn!("unknown message action {action}"),
    }
}

/// Keyboard shortcuts the window passes on (see `shortcut-key` in
/// app.slint).
pub fn shortcut(app: &AppWindow, s: &Arc<Shared>, what: &str) {
    match what {
        "next-chat" | "prev-chat" => {
            let ids: Vec<SharedString> = app.get_chats().iter().filter(|c| !c.header).map(|c| c.id).collect();
            if ids.is_empty() {
                return;
            }
            let current = app.get_current_chat_id();
            let next = match ids.iter().position(|id| *id == current) {
                None => 0,
                Some(i) if what == "next-chat" => (i + 1).min(ids.len() - 1),
                Some(i) => i.saturating_sub(1),
            };
            if ids[next] != current {
                open_chat(app, s, &ids[next]);
            }
        }
        "edit-last" | "reply-last" => {
            let edit = what == "edit-last";
            let last = app
                .get_messages()
                .iter()
                .filter(|m| !m.id.is_empty() && !m.deleted && (!edit || m.can_edit))
                .last()
                .map(|m| m.id);
            match last {
                Some(id) => {
                    msg_action(app, s, if edit { "edit" } else { "reply" }, &id, "");
                    app.invoke_focus_input();
                }
                None if edit => show_toast(app, "Düzenlenebilir mesajın yok"),
                None => {}
            }
        }
        _ => {
            let Some(n) = what.strip_prefix("pinned-").and_then(|n| n.parse::<usize>().ok()) else { return };
            if let Some(c) = n.checked_sub(1).and_then(|i| app.get_pinned().row_data(i)) {
                open_chat(app, s, &c.id);
            }
        }
    }
}

/// A row of the chat list when communities are grouped.
pub enum CommunityRow<'a> {
    /// A chat outside any community (or pinned), as usual.
    Plain(&'a Chat),
    /// A community: its name, how many groups, their unread count.
    Header(ChatItem),
    /// One of its groups, shown under the header while it is open.
    Group(&'a Chat),
}

/// Groups the chats of each community under one header, placed where its
/// most recent group would be (`chats` is newest first). A header starts
/// closed; a click opens its groups below it (`open_communities`).
/// Pinned groups stay where pinning put them.
pub fn community_rows<'a>(data: &Data, chats: &[&'a Chat], now: i64) -> Vec<CommunityRow<'a>> {
    enum Slot<'a> {
        Plain(&'a Chat),
        Community(&'a str),
    }
    let mut slots: Vec<Slot<'a>> = Vec::new();
    let mut groups: HashMap<&'a str, Vec<&'a Chat>> = HashMap::new();
    for c in chats {
        match c.community.as_deref().filter(|_| !c.pinned) {
            Some(k) => {
                if !groups.contains_key(k) {
                    slots.push(Slot::Community(k));
                }
                groups.entry(k).or_default().push(c);
            }
            None => slots.push(Slot::Plain(c)),
        }
    }
    let mut out = Vec::new();
    for slot in slots {
        let k = match slot {
            Slot::Plain(c) => {
                out.push(CommunityRow::Plain(c));
                continue;
            }
            Slot::Community(k) => k,
        };
        let mut list = groups.remove(k).unwrap_or_default();
        let open = data.open_communities.iter().any(|f| f == k);
        let name = data.communities.get(k).cloned().unwrap_or_else(|| "Topluluk".into());
        let newest = list.iter().map(|c| c.last_ts).max().unwrap_or(0);
        let unread: u32 = list.iter().filter(|c| !c.is_muted(now)).map(|c| c.unread).sum();
        out.push(CommunityRow::Header(ChatItem {
            id: format!("community:{k}").into(),
            initial: initial(&name).into(),
            preview: format!("{} grup", list.len()).into(),
            name: name.into(),
            time: if newest > 0 { short_time(newest) } else { String::new() }.into(),
            unread: unread.min(i32::MAX as u32) as i32,
            tint: tint(k),
            group: true,
            header: true,
            folded: !open,
            mention: list.iter().any(|c| c.mentioned),
            ..Default::default()
        }));
        if open {
            list.sort_by(|a, b| b.announcement.cmp(&a.announcement).then(b.last_ts.cmp(&a.last_ts)).then(a.id.cmp(&b.id)));
            out.extend(list.into_iter().map(CommunityRow::Group));
        }
    }
    out
}

/// "+905551234567" for a sender's JID, through the LID map when WhatsApp
/// only gave the LID.
pub fn sender_number(data: &Data, sender: &str) -> Option<String> {
    let pn = if sender.ends_with("@lid") { data.lid_to_pn.get(sender).map(String::as_str)? } else { sender };
    let user = pn.strip_suffix("@s.whatsapp.net")?.split(':').next()?;
    (!user.is_empty() && user.chars().all(|c| c.is_ascii_digit())).then(|| format!("+{user}"))
}

pub fn chat_action(app: &AppWindow, s: &Arc<Shared>, action: &str, id: &str) {
    let chat = id.to_string();
    match action {
        "pin" => s.send(Cmd::PinChat { chat, pin: true }),
        "unpin" => s.send(Cmd::PinChat { chat, pin: false }),
        "mute" => s.send(Cmd::Mute { chat, until: i64::MAX }),
        "mute-8h" => s.send(Cmd::Mute { chat, until: chrono::Utc::now().timestamp() + 8 * 3600 }),
        "mute-1w" => s.send(Cmd::Mute { chat, until: chrono::Utc::now().timestamp() + 7 * 24 * 3600 }),
        "unmute" => s.send(Cmd::Mute { chat, until: 0 }),
        "archive" => s.send(Cmd::Archive { chat, archive: true }),
        "unarchive" => s.send(Cmd::Archive { chat, archive: false }),
        "unread" => s.send(Cmd::MarkUnread { chat }),
        "toggle-community" => {
            let Some(k) = chat.strip_prefix("community:") else { return };
            let mut data = s.data.lock().unwrap();
            match data.open_communities.iter().position(|f| f == k) {
                Some(i) => {
                    data.open_communities.remove(i);
                }
                None => data.open_communities.push(k.to_string()),
            }
            drop(data);
            s.dirty.store(true, Ordering::Relaxed);
            refresh(app, s);
        }
        "translate-on" => {
            s.send(Cmd::AutoTranslate { chat: chat.clone(), on: true });
            // Also translate what is already on screen.
            let recent = s.data.lock().unwrap().untranslated(&chat, 20);
            for id in recent {
                s.send(Cmd::Translate { chat: chat.clone(), id });
            }
            show_toast(app, "Otomatik çeviri açık");
        }
        "block" | "unblock" => s.send(Cmd::Block { chat, block: action == "block" }),
        a if a.starts_with("ephemeral-") => {
            let secs: u32 = a.trim_start_matches("ephemeral-").parse().unwrap_or(0);
            s.send(Cmd::SetEphemeral { chat, secs });
            show_toast(
                app,
                &if secs == 0 {
                    "Süreli mesajlar kapalı".to_string()
                } else {
                    format!("Yeni mesajlar {} sonra kaybolacak", store::ephemeral_label(secs))
                },
            );
        }
        "stealth-on" | "stealth-off" => {
            let on = action == "stealth-on";
            s.send(Cmd::Stealth { chat, on });
            show_toast(app, if on { "Bu sohbette gizli mod açık" } else { "Gizli mod kapalı" });
        }
        "translate-off" => {
            s.send(Cmd::AutoTranslate { chat, on: false });
            show_toast(app, "Otomatik çeviri kapalı");
        }
        "read" => {
            let items = s.data.lock().unwrap().mark_read(&chat);
            s.send(Cmd::Read { chat, items });
            s.changed();
        }
        "export" => {
            crate::export::open(app, s, &chat);
            return;
        }
        "delete" => {
            if app.get_current_chat_id() == id {
                app.set_current_chat_id("".into());
                *s.current.lock().unwrap() = String::new();
                s.data.lock().unwrap().open.clear();
                clear_compose(app);
            }
            s.send(Cmd::DeleteChat { chat });
        }
        _ => log::warn!("unknown chat action {action}"),
    }
    refresh(app, s);
}

/// Rebuilds the chat list and, when the open chat changed, its messages.
pub fn refresh(app: &AppWindow, s: &Shared) {
    let _t = crate::perf::span("liste yenileme");
    let now = chrono::Utc::now().timestamp();
    let data = s.data.lock().unwrap();
    let presence = s.presence.lock().unwrap();
    let current = app.get_current_chat_id().to_string();
    let filter = Filter::parse(&app.get_filter());
    let media_dir = s.media_dir();

    // Paging and pictures while scrolling change only the messages: the
    // chat list (a thousand chats) is left as it is.
    let lists = (!MESSAGES_ONLY.get()).then(|| {
        let _t = crate::perf::span("sohbet listesi");
        let row = |c: &Chat| {
            let mut item = chat_item(&data, c, now);
            if c.id != current
                && let Some(p) = draft_preview(&data, &c.id)
            {
                item.preview = p.into();
            }
            set_photo(&mut item, &data, &media_dir);
            item
        };
        let filter_key = app.get_filter();
        let list = filter_key.strip_prefix("label:");
        let mut visible = data.visible_chats(filter, &app.get_search());
        if let Some(key) = list {
            visible.retain(|c| data.in_list(key, c));
        }
        let lists = data.chat_lists();
        app.set_list_name(list.and_then(|k| lists.iter().find(|l| l.id == k)).map(|l| l.name.as_str()).unwrap_or("").into());
        // The rail has room for a few; the rest stay reachable on the phone.
        let list_items: Vec<ListItem> = lists
            .iter()
            .take(6)
            .map(|l| ListItem {
                id: l.id.as_str().into(),
                name: l.name.as_str().into(),
                letter: if l.id == "favorites" {
                    "★".into()
                } else {
                    l.name.chars().next().map(|c| c.to_uppercase().to_string()).unwrap_or_default().into()
                },
            })
            .collect();
        if app.get_chat_lists().iter().ne(list_items.iter().cloned()) {
            app.set_chat_lists(std::rc::Rc::new(slint::VecModel::from(list_items)).into());
        }
        // Communities are grouped in the full list and their own view; a
        // search, another filter or a chat list shows every group by itself.
        let grouped = matches!(filter, store::Filter::Communities)
            || (filter == store::Filter::All && list.is_none() && app.get_search().trim().is_empty());
        let items: Vec<ChatItem> = if grouped {
            community_rows(&data, &visible, now)
                .into_iter()
                .take(600)
                .map(|r| match r {
                    CommunityRow::Header(mut item) => {
                        // The community's picture is stored under its own JID.
                        let jid: SharedString = item.id.trim_start_matches("community:").into();
                        let id = std::mem::replace(&mut item.id, jid);
                        set_photo(&mut item, &data, &media_dir);
                        item.id = id;
                        item
                    }
                    CommunityRow::Plain(c) => row(c),
                    CommunityRow::Group(c) => {
                        let mut item = row(c);
                        item.nested = true;
                        item.community = Default::default();
                        item
                    }
                })
                .collect()
        } else {
            visible.into_iter().take(600).map(row).collect()
        };
        app.set_total_unread(data.total_unread(now).min(i32::MAX as u32) as i32);

        // Tiles of the pinned chats, and the counts on the rail.
        let mut pinned: Vec<&Chat> = data.chats.values().filter(|c| c.pinned && !c.archived).collect();
        pinned.sort_by(|a, b| b.last_ts.cmp(&a.last_ts).then_with(|| a.id.cmp(&b.id)));
        let tiles: Vec<ChatItem> = pinned
            .into_iter()
            .take(6)
            .map(|c| {
                let mut item = chat_item(&data, c, now);
                set_photo(&mut item, &data, &media_dir);
                item
            })
            .collect();
        let unread_chats = data.chats.values().filter(|c| !c.archived && c.unread > 0 && !c.is_muted(now)).count();
        let archived_chats = data.chats.values().filter(|c| c.archived).count();
        app.set_unread_chats(unread_chats.min(i32::MAX as usize) as i32);
        app.set_archived_chats(archived_chats.min(i32::MAX as usize) as i32);
        (items, tiles)
    });
    let open = data.chats.get(&current);
    // Read before the message list changes: were we following the newest?
    let was_at_bottom = app.invoke_at_bottom();
    let mut to_unread = None;
    let mut avatars = Vec::new();
    let msgs_t = crate::perf::span("mesaj satırları");
    let scroll = MODELS.with_borrow_mut(|m| {
        if let Some((items, tiles)) = lists {
            if !same_items(&m.chats, &items) {
                m.chats.set_vec(items);
            }
            if !same_items(&m.pinned, &tiles) {
                m.pinned.set_vec(tiles);
            }
        }
        let Some(chat) = open else {
            if m.messages.row_count() > 0 {
                m.messages.set_vec(Vec::new());
            }
            m.shown = Default::default();
            return false;
        };
        let key = (
            chat.id.clone(),
            chat.msgs.len(),
            chat.msgs.last().map(|x| x.id.clone()).unwrap_or_default(),
        );
        if m.shown.0 != key.0 || m.limit == 0 {
            m.limit = PAGE;
            m.chat_start = None;
            m.to_id = None;
        }
        // Own new message: back to the newest.
        // (Older messages read from the database change the count, not the
        // newest message: that must not move the view.)
        if m.shown.0 == key.0 && m.shown.2 != key.2 && chat.msgs.last().is_some_and(|x| x.from_me) {
            m.to_id = None;
        } else if m.shown.0 == key.0 && !was_at_bottom && m.to_id.is_none() && key.1 > m.limit
            && key.2 != m.shown.2 && key.1 >= m.shown.1
            && let Some(last) = chat.msgs.iter().rev().find(|x| x.id == m.shown.2)
        {
            // Incoming messages must not evict the top row while reading.
            m.to_id = Some(last.id.clone());
            m.to_ts = last.ts;
        }
        let end = window_end(m, &chat.msgs);
        if end == chat.msgs.len() {
            m.to_id = None;
        } else if m.to_id.as_ref().is_some_and(|id| chat.msgs[end - 1].id != *id) {
            // Its message is gone: the window holds on to the one shown
            // in its place.
            m.to_id = Some(chat.msgs[end - 1].id.clone());
        }
        app.set_windowed(m.to_id.is_some());
        // The first unread message and a few before it are on screen.
        let mark = m.unread_mark.clone().filter(|(c, _, _)| *c == chat.id);
        let mark_at = mark.as_ref().and_then(|(_, id, _)| chat.msgs.iter().position(|x| x.id == *id));
        // Only for the first page: once older pages were added, growing it
        // again on every refresh slid rows in above the view and pushed it
        // up by ~30 messages a page.
        if let Some(i) = mark_at.filter(|_| m.to_id.is_none() && m.limit <= PAGE) {
            m.limit = m.limit.max((chat.msgs.len() - i + 3).min(UNREAD_PAGE_MAX));
        }
        let from = end.saturating_sub(m.limit);
        // Full pictures for the newest media and those scrolled near the
        // view; the rest show their small thumbnail until they come near.
        let mut sharp: std::collections::HashSet<String> = m.hot.iter().cloned().collect();
        sharp.extend(
            chat.msgs[from..end]
                .iter()
                .rev()
                .filter(|x| !x.media.is_empty() && !x.deleted)
                .take(SHARP_NEWEST)
                .map(|x| x.id.clone()),
        );
        let views = RefCell::new(std::mem::take(&mut m.views));
        let used = RefCell::new(std::collections::HashSet::new());
        let thumbs = RefCell::new(std::mem::take(&mut m.thumbs));
        let mut msgs = message_items_from(
            &data,
            chat,
            from..end,
            now,
            |msg| {
                let shown = shown_media(
                    &mut thumbs.borrow_mut(),
                    &mut views.borrow_mut(),
                    &media_dir,
                    msg,
                    sharp.contains(&msg.id),
                );
                used.borrow_mut().insert(shown.key.clone());
                used.borrow_mut().insert(msg.id.clone());
                shown
            },
            |msg| {
                used.borrow_mut().insert(format!("card:{}", msg.id));
                card_picture(&mut thumbs.borrow_mut(), &media_dir, &msg.id)
            },
            |msg| crate::sticker_anim::animated(&media_dir, &msg.id),
        );
        m.thumbs = thumbs.into_inner();
        if chat.is_group() {
            for (row, msg) in msgs.iter_mut().zip(&chat.msgs[from..end]) {
                if !row.show_sender || msg.sender_id.is_empty() { continue; }
                let id = data.resolve(&msg.sender_id);
                let mut photo = cached_photo(&mut m.thumbs, &data, &media_dir, id);
                if photo.is_none() && id != msg.sender_id && !data.avatars.contains_key(id) {
                    photo = cached_photo(&mut m.thumbs, &data, &media_dir, &msg.sender_id);
                }
                if let Some(photo) = photo {
                    row.sender_photo = photo;
                } else if app.get_online() && m.requested_avatars.insert(id.to_owned()) {
                    avatars.push(id.to_owned());
                }
            }
        }
        crate::select::mark(&chat.id, &mut msgs);
        if let Some((_, id, n)) = &mark
            && let Some(item) = msgs.iter_mut().find(|x| x.id == id.as_str())
        {
            item.unread_label = format!("{n} okunmamış mesaj").into();
        }
        // Decoded photos stay in memory only while their bubble is shown;
        // profile pictures and picker stickers are reused across chats.
        let used = used.into_inner();
        m.thumbs.retain(|k, _| used.contains(k) || (!is_media_key(k) && !k.starts_with("card:")));
        m.views = views.into_inner();
        m.views.retain(|k, _| used.contains(k));
        update_items(&m.messages, msgs);
        if m.shown == key {
            return false;
        }
        let switched = m.shown.0 != key.0;
        // Only a new newest message counts: a page of older ones read from
        // the database while scrolling up must leave the view where it is.
        let newest = !switched && key.2 != m.shown.2;
        let grew = newest && key.1 >= m.shown.1;
        let own_last = newest && chat.msgs.last().is_some_and(|x| x.from_me);
        m.shown = key;
        if switched {
            to_unread = mark.as_ref().map(|(_, _, n)| *n as i32);
        }
        if switched || own_last || (newest && was_at_bottom && m.to_id.is_none()) {
            true
        } else {
            // Something arrived while the user reads older messages: leave
            // the position alone and offer the jump button instead.
            if grew {
                app.set_show_jump(true);
            }
            false
        }
    });
    drop(msgs_t);

    if !MESSAGES_ONLY.get() {
        let picker = data.picker_stickers();
        MODELS.with_borrow_mut(|m| {
            if m.sticker_ids == picker { return; }
            for id in std::mem::take(&mut m.sticker_ids) {
                if !picker.contains(&id) { m.thumbs.remove(&id); }
            }
            let items: Vec<StickerItem> = picker.iter().filter_map(|id| {
                let image = thumb_for(&mut m.thumbs, &media_dir, id)?;
                Some(StickerItem { id: id.clone().into(), image, favorite: data.favorite_stickers.contains(id) })
            }).collect();
            m.stickers.set_vec(items);
            m.sticker_ids = picker;
        });
    }

    match open {
        Some(chat) => {
            let mut item = chat_item(&data, chat, now);
            set_photo(&mut item, &data, &media_dir);
            app.set_current_chat(item);
            let (sub, live) = subtitle(&data, chat, presence.get(&chat.id).map(String::as_str), now);
            app.set_current_subtitle(sub.into());
            app.set_current_subtitle_live(live);
            let pinned: Vec<&Msg> = chat.msgs.iter().filter(|m| m.pinned && !m.deleted).collect();
            app.set_pinned_count(pinned.len() as i32);
            app.set_pinned_text(
                pinned
                    .last()
                    .map(|m| {
                        if chat.is_group() {
                            format!("{}: {}", data.sender_name(m), m.preview())
                        } else {
                            m.preview()
                        }
                    })
                    .unwrap_or_default()
                    .into(),
            );
        }
        None => {
            app.set_pinned_text("".into());
            app.set_pinned_count(0);
        }
    }
    crate::account::sync_ui(app, &data);
    drop(presence);
    drop(data);
    if !avatars.is_empty() && let Some(tx) = s.tx.lock().unwrap().as_ref() {
        if tx.send(Cmd::GroupAvatars { keys: avatars }).is_err() {
            log::debug!("avatar request channel closed");
        }
    }
    if !MESSAGES_ONLY.get() {
        crate::schedule::sync_ui(app, s);
        crate::ai::sync_ui(app, s);
    }

    if scroll {
        // Let the layout pick up the new content height first.
        let chat = app.get_current_chat_id();
        let weak = app.as_weak();
        slint::Timer::single_shot(std::time::Duration::from_millis(16), move || {
            if let Some(app) = weak.upgrade() {
                if app.get_current_chat_id() != chat || app.get_windowed() { return; }
                match to_unread {
                    Some(n) => app.invoke_scroll_to_unread(n),
                    None => app.invoke_scroll_to_bottom(),
                }
            }
        });
    }
}

/// What a bubble shows for a message's media.
#[derive(Clone, Default)]
pub struct MediaShown {
    pub picture: Option<Image>,
    /// Height divided by width, 0 when unknown.
    pub ratio: f32,
    pub file_label: String,
    pub file_info: String,
    pub loading: bool,
    /// Sent in HD: the bubble shows an "HD" badge.
    pub hd: bool,
    /// The picture's key in the image cache.
    pub key: String,
}

/// The picture (720 px preview, else the small thumbnail), its shape and
/// the file's name and size. Pictures are cached by path, so a preview that
/// arrives later replaces the thumbnail.
/// `sharp`: show the preview; otherwise the small thumbnail when there is
/// one. Looking at the files is remembered per message state, so a refresh
/// does not touch the disk for every bubble.
fn shown_media(
    cache: &mut HashMap<String, Image>,
    views: &mut HashMap<String, (String, crate::media::MediaView)>,
    dir: &std::path::Path,
    m: &Msg,
    sharp: bool,
) -> MediaShown {
    let stamp = format!(
        "{}|{}|{}|{}|{}x{}|{}",
        m.media,
        m.preview,
        m.loading,
        m.has_thumb,
        m.width,
        m.height,
        crate::media::HD_LINKED.load(std::sync::atomic::Ordering::Relaxed)
    );
    let view = match views.get(&m.id) {
        Some((st, v)) if *st == stamp => v.clone(),
        _ => {
            let v = crate::media::media_view(dir, m);
            views.insert(m.id.clone(), (stamp, v.clone()));
            v
        }
    };
    let small = dir.join(format!("{}.jpg", backend::media_stem(&m.id)));
    let path = match &view.picture {
        Some(p) if !sharp && matches!(m.media.as_str(), "image" | "video") && *p != small && small.is_file() => {
            Some(small.clone())
        }
        other => other.clone(),
    };
    let key = path.as_ref().map(|p| p.to_string_lossy().to_string()).unwrap_or_default();
    // A full picture not decoded yet: its small thumbnail for now.
    let (path, key) = match &path {
        Some(p) if !cfg!(test) && *p != small && !cache.contains_key(&key) && small.is_file() => {
            decode_later(p.clone(), key);
            (Some(small.clone()), small.to_string_lossy().to_string())
        }
        _ => (path, key),
    };
    let picture = path.as_ref().and_then(|p| {
        if let Some(img) = cache.get(&key) {
            return Some(img.clone());
        }
        let side = if m.media == "sticker" { 224 } else { PICTURE_SIDE };
        let img = load_scaled(p, side)?;
        cache.insert(key.clone(), img.clone());
        Some(img)
    });
    let ratio = match &picture {
        Some(_) if view.ratio > 0.0 => 1.0 / view.ratio,
        _ => 0.0,
    };
    MediaShown { picture, ratio, file_label: view.file_label, file_info: view.file_info, loading: view.loading, hd: view.hd, key }
}

/// Longest side, in pixels, of a picture in a bubble (300 logical pixels
/// wide at most, so this is sharp up to 150 % scaling).
const PICTURE_SIDE: u32 = 480;
/// Media messages at the bottom of the open chat that always get their
/// full picture.
const SHARP_NEWEST: usize = 4;
/// Media scrolled near the view that keep their full picture.
const HOT: usize = 8;
/// Bubbles the unread separator may add to the first page.
const UNREAD_PAGE_MAX: usize = 150;

/// Decodes a picture no larger than `side` pixels: a 720 px preview takes
/// 2.6 MB decoded, 1 MB at 480.
pub(crate) fn load_scaled(path: &std::path::Path, side: u32) -> Option<Image> {
    decode_scaled(path, side).map(Image::from_rgba8)
}

/// The pixels of `load_scaled`; works on any thread.
fn decode_scaled(path: &std::path::Path, side: u32) -> Option<slint::SharedPixelBuffer<slint::Rgba8Pixel>> {
    let img = image::ImageReader::open(path).ok()?.with_guessed_format().ok()?.decode().ok()?;
    let img = if img.width() > side || img.height() > side { img.thumbnail(side, side) } else { img };
    let rgba = img.into_rgba8();
    Some(slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(rgba.as_raw(), rgba.width(), rgba.height()))
}

/// A picture bubble came near the view: give it its full picture.
fn picture_near(id: &str) {
    let fresh = MODELS.with_borrow_mut(|m| {
        if m.hot.front().is_some_and(|x| x == id) {
            return false;
        }
        m.hot.retain(|x| x != id);
        m.hot.push_front(id.to_string());
        m.hot.truncate(HOT);
        true
    });
    if fresh {
        // A fast scroll brings many pictures near in the same frame: one
        // refresh for all of them, not one each.
        refresh_soon();
    }
}

/// `refresh` for the open chat's messages only.
fn refresh_messages(app: &AppWindow, s: &Shared) {
    let was = MESSAGES_ONLY.replace(true);
    refresh(app, s);
    MESSAGES_ONLY.set(was);
}

/// Refreshes the window once, shortly, however often it is asked meanwhile.
fn refresh_soon() {
    if REFRESH_PENDING.replace(true) {
        return;
    }
    slint::Timer::single_shot(std::time::Duration::from_millis(40), || {
        REFRESH_PENDING.set(false);
        if let Some(hook) = REFRESH_HOOK.with_borrow(|h| h.clone()) {
            hook();
        }
    });
}

/// Decodes a full bubble picture on a worker thread; the bubble shows its
/// small thumbnail until it is ready. Decoding a photo takes tens of
/// milliseconds: on the UI thread that stalls scrolling.
fn decode_later(path: PathBuf, key: String) {
    // Only two full-size source images at once. Completion refreshes the
    // current page, so fast scrolling never builds up a queue of old pages.
    if BAD_PICTURES.with_borrow(|bad| bad.contains(&key))
        || !DECODING.with_borrow_mut(|d| d.len() < 2 && d.insert(key.clone())) {
        return;
    }
    std::thread::spawn(move || {
        let pixels = decode_scaled(&path, PICTURE_SIDE);
        let _ = slint::invoke_from_event_loop(move || {
            DECODING.with_borrow_mut(|d| d.remove(&key));
            if let Some(buf) = pixels {
                MODELS.with_borrow_mut(|m| m.thumbs.insert(key, Image::from_rgba8(buf)));
            } else {
                BAD_PICTURES.with_borrow_mut(|bad| {
                    if bad.len() >= 256 { bad.clear(); }
                    bad.insert(key);
                });
            }
            refresh_soon();
        });
    });
}

/// Picture of a link preview or map, saved as `<id>.card.jpg`.
fn card_picture(cache: &mut HashMap<String, Image>, dir: &std::path::Path, id: &str) -> Option<Image> {
    let key = format!("card:{id}");
    if let Some(img) = cache.get(&key) {
        return Some(img.clone());
    }
    let path = dir.join(format!("{}.card.jpg", backend::media_stem(id)));
    if !path.is_file() {
        return None;
    }
    let img = load_scaled(&path, 360)?;
    cache.insert(key, img.clone());
    Some(img)
}

fn thumb_for(cache: &mut HashMap<String, Image>, dir: &std::path::Path, id: &str) -> Option<Image> {
    if let Some(img) = cache.get(id) {
        return Some(img.clone());
    }
    let stem = backend::media_stem(id);
    let img = ["jpg", "webp"]
        .iter()
        .map(|ext| dir.join(format!("{stem}.{ext}")))
        .filter(|p| p.exists())
        .find_map(|p| load_scaled(&p, 112))?;
    cache.insert(id.to_string(), img.clone());
    Some(img)
}

/// Fills in the profile picture the WhatsApp side saved for this chat.
pub(crate) fn set_photo(item: &mut ChatItem, data: &Data, media_dir: &std::path::Path) {
    let img = MODELS.with_borrow_mut(|m| cached_photo(&mut m.thumbs, data, media_dir, &item.id));
    if let Some(img) = img {
        item.photo = img;
        item.has_photo = true;
    }
}

fn cached_photo(cache: &mut HashMap<String, Image>, data: &Data, dir: &std::path::Path, id: &str) -> Option<Image> {
    let pic = data.avatars.get(id).filter(|p| !p.is_empty())?;
    let key = format!("avatar:{id}:{pic}");
    if let Some(img) = cache.get(&key) { return Some(img.clone()); }
    let img = load_scaled(&avatar_path(dir, id), 96)?;
    cache.insert(key, img.clone());
    Some(img)
}

pub fn avatar_path(media_dir: &std::path::Path, chat: &str) -> PathBuf {
    media_dir.join("avatars").join(format!("{}.jpg", backend::media_stem(chat)))
}

/// Makes `model` equal to `items`, touching only the rows that differ: the
/// rows kept at the start and the end stay as they are, so their bubbles
/// are not rebuilt when older messages are added on top or a new one at the
/// bottom.
pub(crate) fn update_items<T: Clone + PartialEq + 'static>(model: &VecModel<T>, items: Vec<T>) {
    let old = model.row_count();
    let new = items.len();
    let prefix = (0..old.min(new)).take_while(|&i| model.row_data(i).as_ref() == Some(&items[i])).count();
    if prefix == old && prefix == new {
        return;
    }
    let suffix = (0..old.min(new) - prefix)
        .take_while(|&i| model.row_data(old - 1 - i).as_ref() == Some(&items[new - 1 - i]))
        .count();
    let (remove, insert) = (old - prefix - suffix, new - prefix - suffix);
    // Mostly different (another chat): one swap is cheaper.
    if remove + insert > (old.max(new) * 3) / 4 + 8 {
        model.set_vec(items);
        return;
    }
    let shared = remove.min(insert);
    for i in 0..shared {
        model.set_row_data(prefix + i, items[prefix + i].clone());
    }
    for _ in shared..remove {
        model.remove(prefix + shared);
    }
    for i in shared..insert {
        model.insert(prefix + i, items[prefix + i].clone());
    }
}

pub(crate) fn same_items<T: Clone + PartialEq + 'static>(model: &VecModel<T>, items: &[T]) -> bool {
    model.row_count() == items.len() && model.iter().zip(items).all(|(a, b)| &a == b)
}

fn initial(name: &str) -> String {
    name.trim_start_matches('+')
        .chars()
        .next()
        .map(|ch| ch.to_uppercase().to_string())
        .unwrap_or_default()
}

fn ack_level(m: &Msg) -> i32 {
    if !m.from_me || m.failed || m.pending() || m.deleted {
        0
    } else {
        m.ack.max(store::ACK_SENT) as i32
    }
}

pub fn chat_item(data: &Data, c: &Chat, now: i64) -> ChatItem {
    let name = c.display_name();
    let last = c.msgs.last();
    let preview = last
        .map(|m| {
            let line = m.preview();
            let line = if m.mentions.is_empty() || m.deleted { line } else { crate::mentions::render(data, &line, &m.mentions) };
            if c.is_group() && !m.from_me && !m.deleted {
                format!("{}: {line}", data.sender_name(m))
            } else {
                line
            }
        })
        .unwrap_or_default();
    ChatItem {
        id: c.id.clone().into(),
        initial: initial(&name).into(),
        name: name.into(),
        preview: preview.into(),
        time: if c.last_ts > 0 { short_time(c.last_ts) } else { String::new() }.into(),
        unread: c.unread.min(i32::MAX as u32) as i32,
        tint: tint(&c.id),
        pinned: c.pinned,
        muted: c.is_muted(now),
        archived: c.archived,
        group: c.is_group(),
        community: data.community_name(c).unwrap_or_default().into(),
        typing: c.typing_now(now).is_some(),
        last_ack: last.map(ack_level).unwrap_or(0),
        auto_translate: c.auto_translate,
        read_only: c.read_only,
        stealth: c.stealth,
        mention: c.mentioned && c.unread > 0,
        blocked: data.is_blocked(&c.id),
        ephemeral: store::ephemeral_label(c.ephemeral).into(),
        ..Default::default()
    }
}

/// Header line under the chat name, and whether it is "live" (typing or
/// online, shown in green).
pub fn subtitle(data: &Data, c: &Chat, presence: Option<&str>, now: i64) -> (String, bool) {
    if let Some(who) = c.typing_now(now) {
        return if c.is_group() && !who.is_empty() {
            (format!("{who} yazıyor…"), true)
        } else {
            ("yazıyor…".into(), true)
        };
    }
    if c.is_group() {
        return match data.community_name(c) {
            Some(n) if c.announcement => (format!("{n} · Duyurular"), false),
            Some(n) => (format!("{n} topluluğu"), false),
            None => ("Grup".into(), false),
        };
    }
    match presence.filter(|p| !p.is_empty()) {
        Some(p) => (p.to_string(), p == "çevrimiçi"),
        None if c.id.ends_with("@s.whatsapp.net") => {
            (format!("+{}", c.id.split('@').next().unwrap_or("")), false)
        }
        None => (String::new(), false),
    }
}

#[cfg(test)]
pub fn message_items(
    data: &Data,
    c: &Chat,
    now: i64,
    media: impl FnMut(&Msg) -> MediaShown,
    card_thumb: impl FnMut(&Msg) -> Option<Image>,
    is_animated: impl Fn(&Msg) -> bool,
) -> Vec<MsgItem> {
    message_items_from(data, c, 0..c.msgs.len(), now, media, card_thumb, is_animated)
}

/// The bubbles for `c`'s messages in `range`.
pub fn message_items_from(
    data: &Data,
    c: &Chat,
    range: std::ops::Range<usize>,
    now: i64,
    mut media: impl FnMut(&Msg) -> MediaShown,
    mut card_thumb: impl FnMut(&Msg) -> Option<Image>,
    is_animated: impl Fn(&Msg) -> bool,
) -> Vec<MsgItem> {
    let group = c.is_group();
    let end = range.end.min(c.msgs.len());
    let msgs = &c.msgs[range.start.min(end)..end];
    let mut out = Vec::with_capacity(msgs.len());
    let mut prev_day = None;
    let mut prev_sender: Option<&str> = None;
    for m in msgs {
        let dt = local(m.ts);
        let day = dt.map(|d| d.date_naive());
        let day_label = if day != prev_day {
            prev_sender = None;
            dt.map(day_label).unwrap_or_default()
        } else {
            String::new()
        };
        prev_day = day;
        let sender = data.sender_name(m);
        let identity = if m.sender_id.is_empty() { sender } else { data.resolve(&m.sender_id) };
        let show_sender = group && !m.from_me && prev_sender != Some(identity);
        prev_sender = (!m.from_me).then_some(identity);
        let shown = if m.deleted || m.media.is_empty() { MediaShown::default() } else { media(m) };
        let image = shown.picture.clone();
        let quote = m.quote.as_ref().filter(|_| !m.deleted);
        let (label, text) = media_text(&m.media, &m.text);
        let rendered;
        let text = if m.mentions.is_empty() {
            text
        } else {
            rendered = crate::mentions::render(data, text, &m.mentions);
            rendered.as_str()
        };
        let file_label = if shown.file_label.is_empty() { label.to_string() } else { shown.file_label.clone() };
        let card = m.card.as_deref().filter(|_| !m.deleted);
        let card_pic = card.and_then(|_| card_thumb(m));
        // Places and contacts are all card; their text only repeats it.
        let text = if card.is_some_and(|c| c.kind != "link") { "" } else { text };
        let card_url = card.map(|c| c.url.as_str()).unwrap_or("");
        let links: Vec<SharedString> = if m.deleted || !m.media.is_empty() {
            Vec::new()
        } else {
            find_links(text).into_iter().filter(|l| l != card_url).map(|l| short_link(&l).into()).collect()
        };
        out.push(MsgItem {
            id: m.id.clone().into(),
            text: text.into(),
            mentions_me: !m.from_me && !m.deleted && crate::mentions::mentions_me(data, &m.mentions),
            time: dt.map(|d| d.format("%H:%M").to_string()).unwrap_or_default().into(),
            mine: m.from_me,
            sender: sender.into(),
            show_sender,
            sender_initial: if show_sender { initial(sender).into() } else { Default::default() },
            sender_photo: Image::default(),
            day_label: day_label.into(),
            status: status_name(m).into(),
            deleted: m.deleted,
            edited: m.edited,
            pinned: m.pinned,
            starred: m.starred,
            reactions: m.reaction_summary().into(),
            has_quote: quote.is_some(),
            quote_sender: quote.map(|q| q.sender.clone()).unwrap_or_default().into(),
            quote_text: quote.map(|q| q.text.clone()).unwrap_or_default().into(),
            media: m.media.clone().into(),
            has_thumb: image.is_some(),
            ratio: shown.ratio,
            thumb: image.unwrap_or_default(),
            file_label: file_label.into(),
            file_info: shown.file_info.clone().into(),
            loading: shown.loading,
            hd: shown.hd,
            can_edit: can_edit(m, now),
            can_revoke: can_revoke(m, now),
            voice: m.voice && !m.deleted,
            duration: crate::voice::clock(m.seconds).into(),
            wave: if m.voice { wave_model(&m.id, &m.waveform) } else { ModelRc::default() },
            transcript: m.transcript.clone().into(),
            translation: m.translation.clone().into(),
            translation_label: crate::translate::label(&m.translated_from).into(),
            busy: m.busy.clone().into(),
            forwarded: forward_label(m).into(),
            poll_options: match m.poll.as_deref().filter(|_| !m.deleted) {
                Some(p) => poll_model(&m.id, poll_options(data, p)),
                None => ModelRc::default(),
            },
            poll_multi: m.poll.as_ref().is_some_and(|p| p.multi()),
            poll_summary: m.poll.as_deref().map(poll_summary).unwrap_or_default().into(),
            card_kind: card.map(|c| c.kind.clone()).unwrap_or_default().into(),
            card_title: card.map(|c| c.title.clone()).unwrap_or_default().into(),
            card_body: card.map(|c| c.body.clone()).unwrap_or_default().into(),
            card_url: card.map(|c| c.url.clone()).unwrap_or_default().into(),
            card_jid: card.map(|c| c.jid.clone()).unwrap_or_default().into(),
            card_more: card.filter(|c| c.more > 0).map(|c| format!("+{} kişi daha", c.more)).unwrap_or_default().into(),
            has_card_thumb: card_pic.is_some(),
            card_thumb: card_pic.unwrap_or_default(),
            links: links_model(&m.id, links),
            selected: false,
            animated: m.media == "sticker" && !m.deleted && shown.picture.is_some() && is_animated(m),
            sticker_sound: m.sticker_sound && !m.deleted,
            unread_label: Default::default(),
        });
    }
    out
}

/// Splits the text stored for a media message ("📷 Fotoğraf caption",
/// "📄 rapor.pdf") into the file's name and the caption under it, since the
/// bubble already shows what kind of file it is. A document's text is all
/// name: a caption cannot be told apart from a name with spaces.
pub fn media_text<'a>(media: &str, text: &'a str) -> (&'a str, &'a str) {
    let label = match media {
        "image" => "📷 Fotoğraf",
        "video" => "🎥 Video",
        "audio" => "🎤 Ses kaydı",
        "poll" => "📊",
        // The bubble draws its own "1" badge in place of the emoji.
        "view-once" => return ("", text.split_once(' ').map_or(text, |x| x.1)),
        "document" => return text.strip_prefix("📄 ").map_or(("", text), |name| (name, "")),
        _ => return ("", text),
    };
    text.strip_prefix(label).map_or(("", text), |rest| ("", rest.trim_start()))
}

/// "İletildi" line above a forwarded message's text.
pub fn forward_label(m: &Msg) -> &'static str {
    match m.forwarded {
        _ if m.deleted => "",
        0 => "",
        n if n >= backend::FORWARDED_MANY => "Çok kez iletildi",
        _ => "İletildi",
    }
}

pub fn status_name(m: &Msg) -> &'static str {
    if !m.from_me {
        ""
    } else if m.failed {
        "failed"
    } else if m.pending() {
        "pending"
    } else {
        match m.ack {
            store::ACK_READ => "read",
            store::ACK_DELIVERED => "delivered",
            _ => "sent",
        }
    }
}

pub fn can_edit(m: &Msg, now: i64) -> bool {
    m.from_me && !m.deleted && !m.pending() && !m.failed && m.media.is_empty() && now - m.ts < EDIT_WINDOW_SECS
}

/// Whether "delete for everyone" is offered: own, not yet deleted, not
/// failed and still inside WhatsApp's window. A message still being sent is
/// fine: the revoke waits for its server id.
pub fn can_revoke(m: &Msg, now: i64) -> bool {
    m.from_me && !m.deleted && !m.failed && now - m.ts < REVOKE_WINDOW_SECS
}

fn local(ts: i64) -> Option<DateTime<Local>> {
    Local.timestamp_opt(ts, 0).single()
}

const DAYS: [&str; 7] = ["Pazartesi", "Salı", "Çarşamba", "Perşembe", "Cuma", "Cumartesi", "Pazar"];

pub fn day_label(d: DateTime<Local>) -> String {
    day_label_at(d, Local::now())
}

fn day_label_at(d: DateTime<Local>, now: DateTime<Local>) -> String {
    let date = d.date_naive();
    match (now.date_naive() - date).num_days() {
        0 => "Bugün".into(),
        1 => "Dün".into(),
        2..=6 => DAYS[date.weekday().num_days_from_monday() as usize].into(),
        _ => d.format("%d.%m.%Y").to_string(),
    }
}

pub fn short_time(ts: i64) -> String {
    match local(ts) {
        Some(d) => short_time_at(d, Local::now()),
        None => String::new(),
    }
}

fn short_time_at(d: DateTime<Local>, now: DateTime<Local>) -> String {
    match (now.date_naive() - d.date_naive()).num_days() {
        0 => d.format("%H:%M").to_string(),
        1 => "Dün".into(),
        2..=6 => DAYS[d.weekday().num_days_from_monday() as usize].into(),
        _ => d.format("%d.%m.%y").to_string(),
    }
}

/// "son görülme bugün 14:20" and friends.
pub fn last_seen(ts: i64) -> String {
    match local(ts) {
        Some(d) => last_seen_at(d, Local::now()),
        None => String::new(),
    }
}

fn last_seen_at(d: DateTime<Local>, now: DateTime<Local>) -> String {
    let time = d.format("%H:%M");
    match (now.date_naive() - d.date_naive()).num_days() {
        0 => format!("son görülme bugün {time}"),
        1 => format!("son görülme dün {time}"),
        _ => format!("son görülme {} {time}", d.format("%d.%m.%Y")),
    }
}

pub(crate) fn tint(id: &str) -> Color {
    const PALETTE: [u32; 8] = [
        0x7d8aa8, 0xa8848f, 0x7fa092, 0xb09a78, 0x9288ad, 0x7c9fb0, 0xa98f80, 0x8a96a0,
    ];
    let mut h = std::collections::hash_map::DefaultHasher::new();
    id.hash(&mut h);
    Color::from_argb_encoded(0xff00_0000 | PALETTE[(h.finish() % 8) as usize])
}

/// Shows a short message above the messages for a moment.
pub fn show_toast(app: &AppWindow, text: &str) {
    app.set_toast(text.into());
    let weak = app.as_weak();
    let timer = slint::Timer::default();
    timer.start(slint::TimerMode::SingleShot, std::time::Duration::from_millis(1600), move || {
        if let Some(app) = weak.upgrade() {
            app.set_toast("".into());
        }
    });
    // Replacing the previous timer cancels it, so quick repeats stay visible.
    MODELS.with_borrow_mut(|m| m.toast_timer = Some(timer));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_items_touches_only_changed_rows() {
        use std::rc::Rc;
        let model = Rc::new(VecModel::from((10..20).collect::<Vec<i32>>()));
        // Older rows on top.
        update_items(&model, (5..20).collect());
        assert_eq!(model.iter().collect::<Vec<_>>(), (5..20).collect::<Vec<_>>());
        // A new one at the end, and the first one changed.
        let mut v: Vec<i32> = (5..21).collect();
        v[0] = 99;
        update_items(&model, v.clone());
        assert_eq!(model.iter().collect::<Vec<_>>(), v);
        // One in the middle removed.
        v.remove(7);
        update_items(&model, v.clone());
        assert_eq!(model.iter().collect::<Vec<_>>(), v);
        // Something else entirely.
        update_items(&model, vec![1, 2]);
        assert_eq!(model.iter().collect::<Vec<_>>(), vec![1, 2]);
        update_items(&model, vec![]);
        assert_eq!(model.row_count(), 0);
    }
    use chrono::Duration;

    fn at(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> DateTime<Local> {
        Local.with_ymd_and_hms(y, mo, d, h, mi, 0).single().unwrap()
    }

    #[test]
    fn day_labels() {
        let now = at(2026, 12, 5, 18, 0);
        assert_eq!(day_label_at(at(2026, 12, 5, 9, 0), now), "Bugün");
        assert_eq!(day_label_at(at(2026, 12, 4, 23, 0), now), "Dün");
        // 2026-12-01 is a Tuesday.
        assert_eq!(day_label_at(at(2026, 12, 1, 12, 0), now), "Salı");
        assert_eq!(day_label_at(at(2026, 11, 20, 12, 0), now), "20.11.2026");
    }

    #[test]
    fn short_times() {
        let now = at(2026, 12, 5, 18, 0);
        assert_eq!(short_time_at(at(2026, 12, 5, 7, 5), now), "07:05");
        assert_eq!(short_time_at(now - Duration::days(1), now), "Dün");
        assert_eq!(short_time_at(at(2025, 1, 2, 7, 5), now), "02.01.25");
    }

    #[test]
    fn last_seen_text() {
        let now = at(2026, 12, 5, 18, 0);
        assert_eq!(last_seen_at(at(2026, 12, 5, 14, 20), now), "son görülme bugün 14:20");
        assert_eq!(last_seen_at(at(2026, 12, 4, 9, 0), now), "son görülme dün 09:00");
        assert_eq!(last_seen_at(at(2026, 10, 1, 9, 0), now), "son görülme 01.10.2026 09:00");
    }

    fn own(id: &str, ack: u8, ts: i64) -> Msg {
        Msg { id: id.into(), from_me: true, sender: "Sen".into(), text: "x".into(), ts, ack, seen: true, ..Default::default() }
    }

    #[test]
    fn status_names_follow_ack() {
        assert_eq!(status_name(&own("a", store::ACK_SENT, 0)), "sent");
        assert_eq!(status_name(&own("a", store::ACK_DELIVERED, 0)), "delivered");
        assert_eq!(status_name(&own("a", store::ACK_READ, 0)), "read");
        assert_eq!(status_name(&own("local-1", store::ACK_PENDING, 0)), "pending");
        let mut f = own("a", store::ACK_SENT, 0);
        f.failed = true;
        assert_eq!(status_name(&f), "failed");
        let theirs = Msg { from_me: false, ..own("b", store::ACK_READ, 0) };
        assert_eq!(status_name(&theirs), "");
    }

    #[test]
    fn forwarded_labels() {
        let mut m = own("a", store::ACK_SENT, 0);
        assert_eq!(forward_label(&m), "");
        m.forwarded = 1;
        assert_eq!(forward_label(&m), "İletildi");
        m.forwarded = backend::FORWARDED_MANY;
        assert_eq!(forward_label(&m), "Çok kez iletildi");
        m.deleted = true;
        assert_eq!(forward_label(&m), "");
    }

    #[test]
    fn edit_only_recent_own_text() {
        let now = 10_000;
        assert!(can_edit(&own("a", store::ACK_SENT, now - 60), now));
        assert!(!can_edit(&own("a", store::ACK_SENT, now - EDIT_WINDOW_SECS - 1), now));
        let mut media = own("a", store::ACK_SENT, now);
        media.media = "image".into();
        assert!(!can_edit(&media, now));
        let mut deleted = own("a", store::ACK_SENT, now);
        deleted.deleted = true;
        assert!(!can_edit(&deleted, now));
        assert!(!can_edit(&own("local-9", store::ACK_PENDING, now), now));
        let theirs = Msg { from_me: false, ..own("b", store::ACK_SENT, now) };
        assert!(!can_edit(&theirs, now));
    }

    #[test]
    fn revoke_offered_only_for_own_recent_messages() {
        let now = 10_000_000;
        assert!(can_revoke(&own("a", store::ACK_READ, now - 3600), now));
        assert!(can_revoke(&own("local-1", store::ACK_PENDING, now), now), "pending waits for its id");
        assert!(!can_revoke(&own("a", store::ACK_SENT, now - REVOKE_WINDOW_SECS - 1), now));
        assert!(!can_revoke(&Msg { from_me: false, ..own("b", store::ACK_SENT, now) }, now));
        assert!(!can_revoke(&Msg { deleted: true, ..own("c", store::ACK_SENT, now) }, now));
        assert!(!can_revoke(&Msg { failed: true, ..own("d", store::ACK_PENDING, now) }, now));
    }

    #[test]
    fn subtitles() {
        let mut d = Data::default();
        let mut dm = Chat { id: "905551@s.whatsapp.net".into(), ..Default::default() };
        assert_eq!(subtitle(&d, &dm, None, 0), ("+905551".into(), false));
        assert_eq!(subtitle(&d, &dm, Some("çevrimiçi"), 0), ("çevrimiçi".into(), true));
        dm.typing = Some(store::Typing { who: "Ali".into(), until: 10 });
        assert_eq!(subtitle(&d, &dm, Some("çevrimiçi"), 5), ("yazıyor…".into(), true));
        let mut g = Chat { id: "1@g.us".into(), ..Default::default() };
        assert_eq!(subtitle(&d, &g, None, 0).0, "Grup");
        g.typing = Some(store::Typing { who: "Ali".into(), until: 10 });
        assert_eq!(subtitle(&d, &g, None, 5).0, "Ali yazıyor…");
        g.typing = None;
        d.communities.insert("c@g.us".into(), "Site".into());
        g.community = Some("c@g.us".into());
        assert_eq!(subtitle(&d, &g, None, 0).0, "Site topluluğu");
        g.announcement = true;
        assert_eq!(subtitle(&d, &g, None, 0).0, "Site · Duyurular");
    }

    #[test]
    fn chat_items_show_state() {
        let mut d = Data::default();
        let g = "1@g.us";
        let mut m = own("a", store::ACK_READ, 100);
        m.text = "selam".into();
        d.add_msg(g, m);
        d.chat_mut(g).name = Some("Ekip".into());
        d.chat_mut(g).pinned = true;
        d.chat_mut(g).muted_until = i64::MAX;
        let item = chat_item(&d, &d.chats[g], 0);
        assert_eq!(item.name, "Ekip");
        assert_eq!(item.initial, "E");
        assert_eq!(item.preview, "selam");
        assert_eq!(item.last_ack, 3);
        assert!(item.pinned && item.muted && item.group);

        let mut theirs = own("b", store::ACK_SENT, 200);
        theirs.from_me = false;
        theirs.sender = "Veli".into();
        theirs.text = "naber\nikinci satır".into();
        d.add_msg(g, theirs);
        let item = chat_item(&d, &d.chats[g], 0);
        assert_eq!(item.preview, "Veli: naber");
        assert_eq!(item.last_ack, 0);
    }

    #[test]
    fn message_items_group_senders_and_days() {
        let mut d = Data::default();
        let g = "1@g.us";
        let base = at(2026, 12, 5, 10, 0).timestamp();
        for (i, (who, off)) in [("Ali", 0), ("Ali", 60), ("Veli", 120)].iter().enumerate() {
            let m = Msg {
                id: i.to_string(),
                sender: (*who).into(),
                sender_id: format!("{who}@s.whatsapp.net"),
                text: "t".into(),
                ts: base + off,
                seen: true,
                ..Default::default()
            };
            d.add_msg(g, m);
        }
        let items = message_items(&d, &d.chats[g], base, |_| MediaShown::default(), |_| None, |_| false);
        assert_eq!(items.len(), 3);
        assert!(items[0].show_sender && !items[1].show_sender && items[2].show_sender);
        assert!(!items[0].day_label.is_empty() && items[1].day_label.is_empty() && items[2].day_label.is_empty());
    }

    #[test]
    fn message_items_hide_quote_of_deleted() {
        let mut d = Data::default();
        let mut m = own("a", store::ACK_SENT, 0);
        m.quote = Some(Quote { id: "q".into(), sender: "Ali".into(), text: "eski".into() });
        d.add_msg("x@s.whatsapp.net", m);
        let items = message_items(&d, &d.chats["x@s.whatsapp.net"], 0, |_| MediaShown::default(), |_| None, |_| false);
        assert!(items[0].has_quote);
        assert_eq!(items[0].quote_text, "eski");
        d.revoke("x@s.whatsapp.net", "a");
        let items = message_items(&d, &d.chats["x@s.whatsapp.net"], 0, |_| MediaShown::default(), |_| None, |_| false);
        assert!(!items[0].has_quote && items[0].deleted);
    }

    #[test]
    fn links_in_text() {
        assert_eq!(
            find_links("bak: https://a.com/x?y=1, sonra www.b.org. ve http://c"),
            ["https://a.com/x?y=1", "https://www.b.org"]
        );
        assert!(find_links("hiç bağlantı yok").is_empty());
        assert_eq!(find_links("(https://a.com/b)"), ["https://a.com/b"]);
        assert_eq!(find_links("x https://a.io https://a.io https://b.io https://c.io https://d.io").len(), 3);
        assert_eq!(short_link("https://www.github.com/foo/"), "github.com/foo");
        assert!(safe_to_open("https://a.com"));
        assert!(!safe_to_open("file:///etc/passwd"));
        assert!(!safe_to_open("javascript:alert(1)"));
    }

    #[test]
    fn tint_is_stable() {
        assert_eq!(tint("a@s.whatsapp.net"), tint("a@s.whatsapp.net"));
    }
}

/// One line: what the app holds in memory, by category.
pub fn memory_report(app: &AppWindow, s: &Arc<Shared>) -> String {
    use crate::memreport::mb;
    let px = |i: &Image| i.size().width as u64 * i.size().height as u64 * 4;
    let (chats, msgs, open_msgs) = {
        let data = s.data.lock().unwrap();
        let open = app.get_current_chat_id().to_string();
        (
            data.chats.len(),
            data.chats.values().map(|c| c.msgs.len()).sum::<usize>(),
            data.chats.get(&open).map_or(0, |c| c.msgs.len()),
        )
    };
    let (rows, windowed, thumbs, thumb_bytes, views) = MODELS.with_borrow(|m| {
        (
            m.messages.row_count(),
            m.to_id.is_some(),
            m.thumbs.len(),
            m.thumbs.values().map(px).sum::<u64>(),
            m.views.len(),
        )
    });
    let pictures: u64 = (0..rows)
        .filter_map(|i| MODELS.with_borrow(|m| m.messages.row_data(i)))
        .map(|r| px(&r.thumb) + px(&r.card_thumb))
        .sum();
    let (stickers, frames, frame_bytes) = crate::sticker_anim::stats();
    let (rss, peak) = crate::memreport::process_memory().unwrap_or_default();
    format!(
        "Bellek raporu: süreç {} (tepe {}) | sohbet {chats}, bellekte mesaj {msgs} (açık sohbet {open_msgs}) | \
         ekranda satır {rows}{} | satır resimleri {} | küçük resim önbelleği {thumbs} adet {} | medya görünümü {views} | \
         hareketli çıkartma {stickers} adet {frames} kare {}",
        mb(rss),
        mb(peak),
        if windowed { " (pencereli)" } else { "" },
        mb(pictures),
        mb(thumb_bytes),
        mb(frame_bytes as u64),
    )
}
