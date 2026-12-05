//! Glue between the shared chat data and the Slint window.

use std::cell::RefCell;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Datelike, Local, TimeZone};
use slint::{Color, ComponentHandle, Model, ModelRc, SharedString, VecModel};

use crate::store::{Chat, Data};
use crate::{AppWindow, ChatItem, MsgItem};

/// State shared by the UI thread and the WhatsApp thread.
pub struct Shared {
    pub data: Mutex<Data>,
    /// Id of the chat open in the window, read by the backend for unread
    /// counts and notifications.
    pub current: Mutex<String>,
    pub dirty: AtomicBool,
    refresh_pending: AtomicBool,
    ui: slint::Weak<AppWindow>,
    cache_path: PathBuf,
}

impl Shared {
    pub fn new(ui: slint::Weak<AppWindow>, cache_path: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            data: Mutex::new(Data::load(&cache_path)),
            current: Mutex::new(String::new()),
            dirty: AtomicBool::new(false),
            refresh_pending: AtomicBool::new(false),
            ui,
            cache_path,
        })
    }

    /// Marks the data as changed: schedules a save and one UI refresh.
    /// Bursts (history sync) collapse into a single refresh.
    pub fn changed(self: &Arc<Self>) {
        self.dirty.store(true, Ordering::Relaxed);
        if self.refresh_pending.swap(true, Ordering::AcqRel) {
            return;
        }
        let s = self.clone();
        let _ = slint::invoke_from_event_loop(move || {
            s.refresh_pending.store(false, Ordering::Release);
            if let Some(app) = s.ui.upgrade() {
                refresh(&app, &s);
            }
        });
    }

    pub fn save_if_dirty(&self) {
        if !self.dirty.swap(false, Ordering::AcqRel) {
            return;
        }
        let data = self.data.lock().unwrap();
        if let Err(e) = data.save(&self.cache_path) {
            log::warn!("cache save failed: {e}");
        }
    }

    pub fn ui_do(&self, f: impl FnOnce(AppWindow) + Send + 'static) {
        let _ = self.ui.upgrade_in_event_loop(f);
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

#[derive(Default)]
struct Models {
    chats: Rc<VecModel<ChatItem>>,
    messages: Rc<VecModel<MsgItem>>,
    /// (chat id, message count, last message id, known contacts) of what is on screen.
    shown: (String, usize, String, usize),
    /// Unsent text per chat, kept while switching between chats.
    drafts: HashMap<String, SharedString>,
    toast_timer: Option<slint::Timer>,
}

thread_local! {
    static MODELS: RefCell<Models> = RefCell::default();
}

pub fn install(app: &AppWindow, shared: &Arc<Shared>) {
    MODELS.with_borrow(|m| {
        app.set_chats(ModelRc::from(m.chats.clone()));
        app.set_messages(ModelRc::from(m.messages.clone()));
    });

    {
        let s = shared.clone();
        let weak = app.as_weak();
        app.on_open_chat(move |id| {
            *s.current.lock().unwrap() = id.to_string();
            if let Some(app) = weak.upgrade() {
                MODELS.with_borrow_mut(|m| {
                    // The chat whose messages are on screen owns the draft.
                    let previous = m.shown.0.clone();
                    if previous != id.as_str() {
                        let draft = app.get_draft();
                        if draft.is_empty() {
                            m.drafts.remove(&previous);
                        } else {
                            m.drafts.insert(previous, draft);
                        }
                        app.set_draft(m.drafts.remove(id.as_str()).unwrap_or_default());
                    }
                });
            }
            if let Some(chat) = s.data.lock().unwrap().chats.get_mut(id.as_str()) {
                chat.unread = 0;
            }
            s.dirty.store(true, Ordering::Relaxed);
            if let Some(app) = weak.upgrade() {
                refresh(&app, &s);
                app.invoke_focus_input();
            }
        });
    }
    {
        let weak = app.as_weak();
        app.on_copy_text(move |text| {
            let Some(app) = weak.upgrade() else { return };
            let ok = arboard::Clipboard::new()
                .and_then(|mut c| c.set_text(text.to_string()))
                .is_ok();
            show_toast(&app, if ok { "Kopyalandı" } else { "Kopyalanamadı" });
        });
    }
    {
        let s = shared.clone();
        let weak = app.as_weak();
        app.on_search_changed(move |_| {
            if let Some(app) = weak.upgrade() {
                refresh(&app, &s);
            }
        });
    }
}

/// Rebuilds the chat list and, when the open chat changed, its messages.
pub fn refresh(app: &AppWindow, s: &Shared) {
    let data = s.data.lock().unwrap();
    let filter = app.get_search().to_lowercase();
    let current = app.get_current_chat_id().to_string();

    let mut chats: Vec<&Chat> = data
        .chats
        .values()
        .filter(|c| !c.msgs.is_empty() || c.last_ts > 0)
        .filter(|c| filter.is_empty() || c.display_name().to_lowercase().contains(&filter))
        .collect();
    chats.sort_by(|a, b| b.last_ts.cmp(&a.last_ts));
    let items: Vec<ChatItem> = chats.iter().take(600).map(|c| chat_item(&data, c)).collect();
    let total_unread: u32 = data.chats.values().map(|c| c.unread).sum();
    app.set_total_unread(total_unread.min(i32::MAX as u32) as i32);

    let open = data.chats.get(&current);
    // Read before the message list changes: were we following the newest?
    let was_at_bottom = app.invoke_at_bottom();
    let scroll = MODELS.with_borrow_mut(|m| {
        if !same_items(&m.chats, &items) {
            m.chats.set_vec(items);
        }
        let Some(chat) = open else {
            m.messages.set_vec(Vec::new());
            m.shown = Default::default();
            return false;
        };
        let key = (
            chat.id.clone(),
            chat.msgs.len(),
            chat.msgs.last().map(|x| x.id.clone()).unwrap_or_default(),
            data.contacts.len(),
        );
        if m.shown == key {
            return false;
        }
        let switched = m.shown.0 != key.0;
        let grew = !switched && key.1 >= m.shown.1;
        let own_last = chat.msgs.last().is_some_and(|x| x.from_me);
        m.messages.set_vec(message_items(&data, chat));
        m.shown = key;
        if switched || own_last || was_at_bottom {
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

    if let Some(chat) = open {
        app.set_current_chat(chat_item(&data, chat));
        app.set_current_subtitle(subtitle(chat).into());
    }
    drop(data);

    if scroll {
        // Let the layout pick up the new content height first.
        let weak = app.as_weak();
        slint::Timer::single_shot(std::time::Duration::from_millis(16), move || {
            if let Some(app) = weak.upgrade() {
                app.invoke_scroll_to_bottom();
            }
        });
    }
}

fn same_items(model: &VecModel<ChatItem>, items: &[ChatItem]) -> bool {
    model.row_count() == items.len() && model.iter().zip(items).all(|(a, b)| &a == b)
}

fn chat_item(data: &Data, c: &Chat) -> ChatItem {
    let name = c.display_name();
    let preview = c
        .msgs
        .last()
        .map(|m| {
            let line = m.text.lines().next().unwrap_or("");
            if m.from_me {
                format!("Sen: {line}")
            } else if c.is_group() {
                format!("{}: {line}", data.sender_name(m))
            } else {
                line.to_string()
            }
        })
        .unwrap_or_default();
    ChatItem {
        id: c.id.clone().into(),
        initial: name
            .trim_start_matches('+')
            .chars()
            .next()
            .map(|ch| ch.to_uppercase().to_string())
            .unwrap_or_default()
            .into(),
        name: name.into(),
        preview: preview.into(),
        time: if c.last_ts > 0 { short_time(c.last_ts) } else { String::new() }.into(),
        unread: c.unread as i32,
        tint: tint(&c.id),
    }
}

fn subtitle(c: &Chat) -> String {
    if c.is_group() {
        "Grup".into()
    } else if c.id.ends_with("@s.whatsapp.net") {
        format!("+{}", c.id.split('@').next().unwrap_or(""))
    } else {
        String::new()
    }
}

fn message_items(data: &Data, c: &Chat) -> Vec<MsgItem> {
    let group = c.is_group();
    let mut out = Vec::with_capacity(c.msgs.len());
    let mut prev_day = None;
    let mut prev_sender: Option<&str> = None;
    for m in &c.msgs {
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
        let show_sender = group && !m.from_me && prev_sender != Some(sender);
        prev_sender = Some(sender);
        out.push(MsgItem {
            text: m.text.clone().into(),
            time: dt.map(|d| d.format("%H:%M").to_string()).unwrap_or_default().into(),
            mine: m.from_me,
            sender: sender.into(),
            show_sender,
            day_label: day_label.into(),
            status: if m.failed {
                "failed"
            } else if m.pending() {
                "pending"
            } else {
                ""
            }
            .into(),
        });
    }
    out
}

fn local(ts: i64) -> Option<DateTime<Local>> {
    Local.timestamp_opt(ts, 0).single()
}

const DAYS: [&str; 7] = ["Pazartesi", "Salı", "Çarşamba", "Perşembe", "Cuma", "Cumartesi", "Pazar"];

fn day_label(d: DateTime<Local>) -> String {
    let today = Local::now().date_naive();
    let date = d.date_naive();
    match (today - date).num_days() {
        0 => "Bugün".into(),
        1 => "Dün".into(),
        2..=6 => DAYS[date.weekday().num_days_from_monday() as usize].into(),
        _ => d.format("%d.%m.%Y").to_string(),
    }
}

fn short_time(ts: i64) -> String {
    let Some(d) = local(ts) else { return String::new() };
    let today = Local::now().date_naive();
    match (today - d.date_naive()).num_days() {
        0 => d.format("%H:%M").to_string(),
        1 => "Dün".into(),
        2..=6 => DAYS[d.weekday().num_days_from_monday() as usize].into(),
        _ => d.format("%d.%m.%y").to_string(),
    }
}

fn tint(id: &str) -> Color {
    const PALETTE: [u32; 8] = [
        0x5b8cff, 0xe0607e, 0x3fb68b, 0xe39b3b, 0x9a6bf0, 0x38a9c9, 0xd9734e, 0x6c8a9c,
    ];
    let mut h = std::collections::hash_map::DefaultHasher::new();
    id.hash(&mut h);
    Color::from_argb_encoded(0xff00_0000 | PALETTE[(h.finish() % 8) as usize])
}

/// Shows a short message above the input box for a moment.
fn show_toast(app: &AppWindow, text: &str) {
    app.set_toast(text.into());
    let weak = app.as_weak();
    let timer = slint::Timer::default();
    timer.start(slint::TimerMode::SingleShot, std::time::Duration::from_millis(1400), move || {
        if let Some(app) = weak.upgrade() {
            app.set_toast("".into());
        }
    });
    // Replacing the previous timer cancels it, so quick repeats stay visible.
    MODELS.with_borrow_mut(|m| m.toast_timer = Some(timer));
}

/// Shows a desktop notification without blocking the caller.
pub fn notify(title: String, body: String) {
    std::thread::spawn(move || {
        let body: String = body.chars().take(140).collect();
        let mut n = notify_rust::Notification::new();
        n.appname("Hafif").summary(&title).body(&body);
        #[cfg(windows)]
        n.app_id(crate::platform::APP_ID);
        if let Err(e) = n.show() {
            log::warn!("notification failed: {e}");
        }
    });
}
