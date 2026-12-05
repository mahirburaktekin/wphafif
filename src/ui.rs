//! Glue between the shared chat data and the Slint window.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use slint::{Color, ComponentHandle, Image, Model, ModelRc, SharedString, VecModel};

use crate::chatlist::{self, Filter, Row, RowKind};
use crate::format::{self, SendState};
use crate::state::Shared;
use crate::store::{Chat, Data, GroupKind, Media, MediaKind};
use crate::{AppWindow, ChatItem, ListFilter, MsgItem, MsgStatus};

/// Chats put in the list at most; the rest are reachable through search.
const MAX_LISTED_CHATS: usize = 600;

#[derive(Default)]
struct Models {
    chats: Rc<VecModel<ChatItem>>,
    pinned: Rc<VecModel<ChatItem>>,
    messages: Rc<VecModel<MsgItem>>,
    /// What is on screen, to skip rebuilding the messages when nothing changed.
    shown: Option<ShownKey>,
    /// Unsent text per chat, kept while switching between chats.
    drafts: HashMap<String, SharedString>,
    toast_timer: Option<slint::Timer>,
    /// Communities folded open in the chat list.
    expanded: HashSet<String>,
    /// Decoded profile pictures by chat id, with the picture id they show.
    avatars: HashMap<String, (String, Option<Image>)>,
    /// Chats whose oldest message on disk is already shown.
    fully_loaded: HashSet<String>,
    /// Decoded photos, previews and stickers by file path.
    pictures: HashMap<String, Option<Image>>,
}

/// Messages read from disk each time the user reaches the top of a chat.
const OLDER_PAGE: usize = 200;

thread_local! {
    static MODELS: RefCell<Models> = RefCell::default();
}

/// Connects the window's models and the callbacks that only touch local
/// state. Sending goes through the backend and is wired in `main`.
/// `on_open` hears about every chat the user opens.
pub fn install(app: &AppWindow, shared: &Arc<Shared>, on_open: impl Fn(&str) + 'static) {
    MODELS.with_borrow(|m| {
        app.set_chats(ModelRc::from(m.chats.clone()));
        app.set_pinned(ModelRc::from(m.pinned.clone()));
        app.set_messages(ModelRc::from(m.messages.clone()));
    });

    {
        let weak = app.as_weak();
        on_notification_click(move |chat| {
            let _ = weak.upgrade_in_event_loop(move |app| show_chat(&app, &chat));
        });
    }
    {
        let s = shared.clone();
        let weak = app.as_weak();
        app.on_open_chat(move |id| {
            let Some(app) = weak.upgrade() else { return };
            open_chat(&app, &s, id.as_str());
            on_open(id.as_str());
        });
    }
    {
        let s = shared.clone();
        let weak = app.as_weak();
        app.on_toggle_community(move |id| {
            let Some(app) = weak.upgrade() else { return };
            MODELS.with_borrow_mut(|m| {
                if !m.expanded.remove(id.as_str()) {
                    m.expanded.insert(id.to_string());
                }
            });
            refresh(&app, &s);
        });
    }
    {
        let s = shared.clone();
        let weak = app.as_weak();
        app.on_filter_changed(move || {
            if let Some(app) = weak.upgrade() {
                refresh(&app, &s);
            }
        });
    }
    {
        let weak = app.as_weak();
        app.on_copy_text(move |text| {
            let Some(app) = weak.upgrade() else { return };
            let ok = arboard::Clipboard::new().and_then(|mut c| c.set_text(text.to_string())).is_ok();
            show_toast(&app, if ok { "Kopyalandı" } else { "Kopyalanamadı" });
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

/// Asks which files to send to the open chat. A single file takes the
/// typed text as its caption.
pub fn pick_files(app: &AppWindow) -> Vec<(String, std::path::PathBuf, String)> {
    let chat = app.get_current_chat_id().to_string();
    if chat.is_empty() || app.get_current_read_only() {
        return Vec::new();
    }
    let Some(files) = rfd::FileDialog::new().set_title("Gönderilecek dosyaları seç").pick_files() else {
        return Vec::new();
    };
    let caption = if files.len() == 1 {
        let draft = app.get_draft().trim().to_string();
        app.set_draft("".into());
        draft
    } else {
        String::new()
    };
    files.into_iter().map(|path| (chat.clone(), path, caption.clone())).collect()
}

/// Opens a file with the program the system uses for it.
pub fn open_file(path: &std::path::Path) {
    #[cfg(target_os = "macos")]
    let result = std::process::Command::new("open").arg(path).spawn();
    #[cfg(target_os = "windows")]
    let result = std::process::Command::new("explorer").arg(path).spawn();
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let result = std::process::Command::new("xdg-open").arg(path).spawn();
    if let Err(e) = result {
        log::warn!("opening {} failed: {e}", path.display());
    }
}

/// Adds a page of older messages from disk above the open chat's first one.
fn load_older(app: &AppWindow, s: &Arc<Shared>) {
    let chat = s.current.lock().unwrap().clone();
    if chat.is_empty() || MODELS.with_borrow(|m| m.fully_loaded.contains(&chat)) {
        return;
    }
    let first = s.data.lock().unwrap().chats.get(&chat).and_then(|c| c.msgs.first().map(|m| m.ts));
    let Some(first) = first else { return };
    // Messages sharing the first one's second are read again and skipped.
    let older = s.older_msgs(&chat, first + 1, OLDER_PAGE);
    let added = {
        let mut data = s.data.lock().unwrap();
        let Some(c) = data.chats.get_mut(&chat) else { return };
        let known: HashSet<&str> = c.msgs.iter().map(|m| m.id.as_str()).collect();
        let fresh: Vec<_> = older.into_iter().filter(|m| !known.contains(m.id.as_str())).collect();
        let n = fresh.len();
        c.msgs.splice(0..0, fresh);
        n
    };
    if added == 0 {
        MODELS.with_borrow_mut(|m| m.fully_loaded.insert(chat));
        return;
    }
    let offset = app.invoke_bottom_offset();
    refresh(app, s);
    app.invoke_keep_bottom_offset(offset);
}

/// Brings the window forward with `chat` open, as after a notification click.
fn show_chat(app: &AppWindow, chat: &str) {
    use slint::winit_030::WinitWindowAccessor;
    app.set_show_settings(false);
    app.set_search("".into());
    app.set_current_chat_id(chat.into());
    app.invoke_open_chat(chat.into());
    let _ = app.show();
    app.window().with_winit_window(|w| {
        w.set_minimized(false);
        w.focus_window();
    });
}

fn open_chat(app: &AppWindow, s: &Arc<Shared>, id: &str) {
    *s.current.lock().unwrap() = id.to_string();
    MODELS.with_borrow_mut(|m| {
        // Messages may have been trimmed from memory since: look again.
        m.fully_loaded.remove(id);
        // The chat whose messages are on screen owns the draft.
        let previous = m.shown.as_ref().map(|k| k.chat.clone()).unwrap_or_default();
        if previous != id {
            let draft = app.get_draft();
            if draft.is_empty() {
                m.drafts.remove(&previous);
            } else {
                m.drafts.insert(previous, draft);
            }
            app.set_draft(m.drafts.remove(id).unwrap_or_default());
        }
    });
    let had_unread =
        s.data.lock().unwrap().chats.get_mut(id).is_some_and(|chat| std::mem::take(&mut chat.unread) > 0);
    if had_unread {
        s.mark_dirty();
    }
    refresh(app, s);
    app.invoke_focus_input();
}

/// Rebuilds the chat list and, when the open chat changed, its messages.
pub fn refresh(app: &AppWindow, s: &Shared) {
    let mut data = s.data.lock().unwrap();
    let query = format::fold(&app.get_search());
    let mut current = app.get_current_chat_id();
    // A number learned for a LID: its chat joins the one under the number.
    let merged = data.merge_lid_chats();
    for (old, new) in &merged {
        if current.as_str() == old {
            current = new.as_str().into();
            app.set_current_chat_id(current.clone());
            new.clone_into(&mut s.current.lock().unwrap());
        }
    }
    if !merged.is_empty() {
        s.mark_dirty();
    }
    let data = data;
    let today = format::today();

    let now = chrono::Utc::now().timestamp();
    let filter = match app.get_list_filter() {
        ListFilter::All => Filter::All,
        ListFilter::Unread => Filter::Unread,
        ListFilter::Groups => Filter::Groups,
        ListFilter::Archived => Filter::Archived,
    };
    let (items, pinned): (Vec<ChatItem>, Vec<ChatItem>) = MODELS.with_borrow_mut(|m| {
        let rows = chatlist::build(&data, &query, filter, &m.expanded, now);
        let items = rows
            .iter()
            .take(MAX_LISTED_CHATS)
            .map(|r| row_item(&data, r, today, s, &mut m.avatars))
            .collect();
        let pinned = chatlist::pinned(&data)
            .into_iter()
            .take(6)
            .map(|c| row_item(&data, &Row::single(c, now), today, s, &mut m.avatars))
            .collect();
        (items, pinned)
    });
    let listed = data.chats.values().filter(|c| c.visible());
    let (mut unread_chats, mut archived_chats) = (0, 0);
    for c in listed {
        if c.archived {
            archived_chats += 1;
        } else if c.unread > 0 && !c.muted(now) {
            unread_chats += 1;
        }
    }
    app.set_unread_chats(unread_chats);
    app.set_archived_chats(archived_chats);
    // Like WhatsApp, muted chats do not count towards the window title.
    let total_unread: u32 = data.chats.values().filter(|c| !c.muted(now)).map(|c| c.unread).sum();
    app.set_total_unread(total_unread.min(i32::MAX as u32) as i32);

    let open = data.chats.get(current.as_str());
    // Read before the message list changes: were we following the newest?
    let was_at_bottom = app.invoke_at_bottom();
    let scroll = MODELS.with_borrow_mut(|m| {
        if !same_items(&m.chats, &items) {
            m.chats.set_vec(items);
        }
        if !same_items(&m.pinned, &pinned) {
            m.pinned.set_vec(pinned);
        }
        let Some(chat) = open else {
            m.messages.set_vec(Vec::new());
            m.shown = None;
            return false;
        };
        let key = shown_key(chat);
        if m.shown.as_ref() == Some(&key) {
            return false;
        }
        let previous = m.shown.replace(key);
        let switched = previous.as_ref().is_none_or(|p| p.chat != chat.id);
        // Only a new last message counts: older ones loaded above do not.
        let grew = previous.is_some_and(|p| {
            let last_id = chat.msgs.last().map(|x| x.id.as_str()).unwrap_or_default();
            last_id != p.last_id
        });
        let own_last = chat.msgs.last().is_some_and(|x| x.from_me);
        m.messages.set_vec(message_items(&data, chat, today, &mut m.pictures));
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
        let item = MODELS.with_borrow_mut(|m| {
            let row = Row::single(chat, now);
            row_item(&data, &row, today, s, &mut m.avatars)
        });
        app.set_current_chat(item);
        app.set_current_subtitle(subtitle(&data, chat).into());
        app.set_current_read_only(chat.read_only);
        app.set_current_pinned(chat.pinned > 0);
        app.set_current_muted(chat.muted(now));
        app.set_current_archived(chat.archived);
    }
    drop(data);

    if scroll {
        // Let the layout pick up the new content height first.
        let weak = app.as_weak();
        slint::Timer::single_shot(Duration::from_millis(16), move || {
            if let Some(app) = weak.upgrade() {
                app.invoke_scroll_to_bottom();
            }
        });
    }
}

/// Changes whenever anything visible about the open chat's messages does.
/// Count and last id catch new messages; the pending and failed counts catch
/// a send finishing or failing, which keeps both the same.
#[derive(PartialEq)]
struct ShownKey {
    chat: String,
    len: usize,
    last_id: String,
    pending: usize,
    failed: usize,
    /// Changes when a download starts, ends or fails.
    media: usize,
}

fn shown_key(chat: &Chat) -> ShownKey {
    ShownKey {
        chat: chat.id.clone(),
        len: chat.msgs.len(),
        last_id: chat.msgs.last().map(|x| x.id.clone()).unwrap_or_default(),
        pending: chat.msgs.iter().filter(|m| m.pending()).count(),
        failed: chat.msgs.iter().filter(|m| m.failed).count(),
        media: chat
            .msgs
            .iter()
            .filter_map(|m| m.media.as_ref())
            .map(|m| m.loading as usize + 2 * m.file.is_some() as usize + 4 * m.broken as usize)
            .sum(),
    }
}

fn same_items(model: &VecModel<ChatItem>, items: &[ChatItem]) -> bool {
    model.row_count() == items.len() && model.iter().zip(items).all(|(a, b)| &a == b)
}

/// One line of the chat list.
fn row_item(
    data: &Data,
    row: &Row,
    today: chrono::NaiveDate,
    s: &Shared,
    avatars: &mut HashMap<String, (String, Option<Image>)>,
) -> ChatItem {
    let c = row.chat;
    let name = match row.kind {
        RowKind::Community => {
            data.community_name(row.latest.unwrap_or(c)).unwrap_or_else(|| c.display_name())
        }
        _ => c.display_name(),
    };
    let preview = match (row.kind, row.latest) {
        (RowKind::Community, Some(latest)) if !row.expanded => {
            format!("{}: {}", latest.display_name(), format::preview(latest, data))
        }
        (RowKind::Community, _) => format!("{} grup", row.members),
        _ => format::preview(c, data),
    };
    let time = (row.last_ts > 0)
        .then(|| format::local(row.last_ts))
        .flatten()
        .map(|dt| format::short_time(dt, today))
        .unwrap_or_default();
    let avatar = avatar(s, c, avatars);
    ChatItem {
        id: c.id.as_str().into(),
        initial: format::initial(&name).into(),
        preview: preview.into(),
        name: name.into(),
        time: time.into(),
        unread: row.unread.min(i32::MAX as u32) as i32,
        tint: tint(&c.id),
        has_avatar: avatar.is_some(),
        avatar: avatar.unwrap_or_default(),
        kind: match row.kind {
            RowKind::Chat => crate::RowKind::Chat,
            RowKind::Community => crate::RowKind::Community,
            RowKind::Member => crate::RowKind::Member,
        },
        expanded: row.expanded,
        muted: row.muted,
        pinned: c.pinned > 0,
        archived: c.archived,
        phone: c.phone().unwrap_or_default().into(),
    }
}

/// The chat's profile picture from disk, decoded once per picture id.
fn avatar(s: &Shared, c: &Chat, cache: &mut HashMap<String, (String, Option<Image>)>) -> Option<Image> {
    let pic_id = c.pic_id.as_deref()?;
    if let Some((_, image)) = cache.get(&c.id).filter(|(id, _)| id == pic_id) {
        return image.clone();
    }
    let image = Image::load_from_path(&s.pic_path(&c.id)).ok();
    cache.insert(c.id.clone(), (pic_id.to_string(), image.clone()));
    image
}

/// Line under the chat title.
fn subtitle(data: &Data, c: &Chat) -> String {
    match (c.kind, data.community_name(c)) {
        (GroupKind::Announcement, Some(community)) => format!("{community} topluluğunun duyuruları"),
        (_, Some(community)) => format!("{community} topluluğunda grup"),
        _ => format::subtitle(c),
    }
}

fn message_items(
    data: &Data,
    c: &Chat,
    today: chrono::NaiveDate,
    pictures: &mut HashMap<String, Option<Image>>,
) -> Vec<MsgItem> {
    let group = c.is_group();
    let mut out = Vec::with_capacity(c.msgs.len());
    let mut prev_day = None;
    let mut prev_sender: Option<&str> = None;
    for m in &c.msgs {
        let dt = format::local(m.ts);
        let day = dt.map(|d| d.date_naive());
        let day_label = if day != prev_day {
            prev_sender = None;
            day.map(|d| format::day_label(d, today)).unwrap_or_default()
        } else {
            String::new()
        };
        prev_day = day;
        let sender = data.sender_label(m);
        let show_sender = group && !m.from_me && prev_sender != Some(sender);
        prev_sender = Some(sender);
        let media = media_fields(m.media.as_ref(), pictures);
        out.push(MsgItem {
            media: media.kind,
            media_state: media.state,
            has_picture: media.picture.is_some(),
            picture: media.picture.unwrap_or_default(),
            ratio: media.ratio,
            file_label: media.label.into(),
            file_info: media.info.into(),
            sound: media.sound,
            id: m.id.as_str().into(),
            text: m.text.as_str().into(),
            time: dt.map(|d| d.format("%H:%M").to_string()).unwrap_or_default().into(),
            mine: m.from_me,
            sender: sender.into(),
            show_sender,
            day_label: day_label.into(),
            stamp: dt.map(|d| d.format("%d.%m.%Y %H:%M").to_string()).unwrap_or_default().into(),
            status: match format::send_state(m) {
                SendState::Sent => MsgStatus::Sent,
                SendState::Pending => MsgStatus::Pending,
                SendState::Failed => MsgStatus::Failed,
            },
        });
    }
    out
}

/// How a message's media is shown.
struct MediaFields {
    kind: crate::MediaKind,
    state: crate::MediaState,
    picture: Option<Image>,
    ratio: f32,
    label: String,
    info: String,
    sound: bool,
}

fn media_fields(media: Option<&Media>, pictures: &mut HashMap<String, Option<Image>>) -> MediaFields {
    use crate::MediaKind as K;
    let Some(m) = media else {
        return MediaFields {
            kind: K::None,
            state: crate::MediaState::Ready,
            picture: None,
            ratio: 0.0,
            label: String::new(),
            info: String::new(),
            sound: false,
        };
    };
    let on_disk = m.file.as_deref().is_some_and(|f| std::path::Path::new(f).exists());
    let state = if m.loading {
        crate::MediaState::Loading
    } else if on_disk {
        crate::MediaState::Ready
    } else if m.broken {
        crate::MediaState::Failed
    } else {
        crate::MediaState::Remote
    };
    // The sharpest picture there is: the preview of a downloaded photo, the
    // sticker itself, else the blurred one that came with the message.
    let shown = match m.kind {
        MediaKind::Image => m.preview.as_deref().or(m.thumb.as_deref()),
        MediaKind::Sticker => m.file.as_deref().filter(|_| on_disk).or(m.thumb.as_deref()),
        MediaKind::Video | MediaKind::Gif => m.thumb.as_deref(),
        _ => None,
    };
    let picture = shown.and_then(|path| {
        pictures.entry(path.to_string()).or_insert_with(|| Image::load_from_path(path.as_ref()).ok()).clone()
    });
    let ratio = if m.width > 0 && m.height > 0 {
        m.height as f32 / m.width as f32
    } else {
        picture
            .as_ref()
            .map(|p| p.size())
            .filter(|s| s.width > 0)
            .map_or(0.75, |s| s.height as f32 / s.width as f32)
    };
    let duration = (m.seconds > 0).then(|| format!("{}:{:02}", m.seconds / 60, m.seconds % 60));
    let (kind, label, info) = match m.kind {
        MediaKind::Image => {
            let info = if on_disk { String::new() } else { format::file_size(m.size) };
            (K::Image, String::new(), info)
        }
        MediaKind::Video => (K::Video, String::new(), duration.unwrap_or_default()),
        MediaKind::Gif => (K::Gif, String::new(), "GIF".into()),
        MediaKind::Sticker => (K::Sticker, String::new(), String::new()),
        MediaKind::Document => {
            let name = m.file_name.clone().unwrap_or_else(|| "Belge".into());
            let ext = std::path::Path::new(&name)
                .extension()
                .map(|e| e.to_string_lossy().to_uppercase())
                .unwrap_or_default();
            let size = format::file_size(m.size);
            let info = if ext.is_empty() { size } else { format!("{ext} · {size}") };
            (K::Document, name, info)
        }
        MediaKind::Audio => {
            let name = m.file_name.clone().unwrap_or_else(|| "Ses dosyası".into());
            (K::Audio, name, duration.unwrap_or_else(|| format::file_size(m.size)))
        }
        MediaKind::Voice => (K::Voice, "Sesli mesaj".into(), duration.unwrap_or_default()),
    };
    MediaFields { kind, state, picture, ratio, label, info, sound: m.sound.is_some() }
}

fn tint(id: &str) -> Color {
    const PALETTE: [u32; 8] =
        [0x5b8cff, 0xe0607e, 0x3fb68b, 0xe39b3b, 0x9a6bf0, 0x38a9c9, 0xd9734e, 0x6c8a9c];
    Color::from_argb_encoded(0xff00_0000 | PALETTE[format::tint_index(id, PALETTE.len())])
}

/// Shows a short message above the messages for a moment.
pub fn show_toast(app: &AppWindow, text: &str) {
    app.set_toast(text.into());
    let weak = app.as_weak();
    let timer = slint::Timer::default();
    timer.start(slint::TimerMode::SingleShot, Duration::from_millis(1400), move || {
        if let Some(app) = weak.upgrade() {
            app.set_toast("".into());
        }
    });
    // Replacing the previous timer cancels it, so quick repeats stay visible.
    MODELS.with_borrow_mut(|m| m.toast_timer = Some(timer));
}

/// Shows a desktop notification without blocking the caller.
/// Notification settings, read from the WhatsApp thread.
pub static NOTIFY: AtomicBool = AtomicBool::new(true);
pub static NOTIFY_PREVIEW: AtomicBool = AtomicBool::new(true);
/// The window is in front, so the open chat needs no notification.
pub static FOCUSED: AtomicBool = AtomicBool::new(false);

/// Shows a system notification for a new message in `chat`. `in_open_chat`:
/// it came into the chat on screen, which needs none while the window is in
/// front. Clicking it opens the chat.
pub fn notify(chat: String, title: String, body: String, in_open_chat: bool) {
    if !NOTIFY.load(Ordering::Relaxed) || (in_open_chat && FOCUSED.load(Ordering::Relaxed)) {
        return;
    }
    let body = if NOTIFY_PREVIEW.load(Ordering::Relaxed) {
        body.chars().take(140).collect()
    } else {
        "Yeni mesaj".to_string()
    };
    show_notification(title, body, Some(chat));
}

type ClickHandler = Box<dyn Fn(String) + Send + Sync>;
static ON_CLICK: OnceLock<ClickHandler> = OnceLock::new();
/// Notifications whose click is being waited for, each on its own thread
/// until it is clicked or dismissed.
static WAITING: AtomicUsize = AtomicUsize::new(0);
const MAX_WAITING: usize = 64;

/// What a click on a message notification does: open the chat it names.
pub fn on_notification_click(f: impl Fn(String) + Send + Sync + 'static) {
    let _ = ON_CLICK.set(Box::new(f));
}

/// Shows a notification without blocking the caller. With `chat`, a click
/// on it is handed to [`on_notification_click`].
pub fn show_notification(title: String, body: String, chat: Option<String>) {
    std::thread::spawn(move || {
        let mut n = notify_rust::Notification::new();
        n.appname("Hafif").summary(&title).body(&body);
        let handle = match n.show() {
            Ok(h) => h,
            Err(e) => return log::warn!("notification failed: {e}"),
        };
        // Past the limit, older ones still sit in the notification centre:
        // new ones are shown without waiting rather than piling up threads.
        let Some(chat) = chat.filter(|_| WAITING.fetch_add(1, Ordering::AcqRel) < MAX_WAITING) else {
            WAITING.fetch_sub(1, Ordering::AcqRel);
            return drop(handle);
        };
        handle.wait_for_action(|action| {
            if action == "default"
                && let Some(f) = ON_CLICK.get()
            {
                f(chat);
            }
        });
        WAITING.fetch_sub(1, Ordering::AcqRel);
    });
}

/// The window's chat action as the state's.
pub fn chat_action(a: crate::ChatAction) -> crate::state::ChatAction {
    use crate::ChatAction as A;
    use crate::state::ChatAction as S;
    match a {
        A::Archive => S::Archive(true),
        A::Unarchive => S::Archive(false),
        A::Pin => S::Pin(true),
        A::Unpin => S::Pin(false),
        A::Mute => S::Mute(crate::store::MUTED_FOREVER),
        A::Mute8h => S::Mute(chrono::Utc::now().timestamp() + 8 * 3600),
        A::MuteWeek => S::Mute(chrono::Utc::now().timestamp() + 7 * 24 * 3600),
        A::Unmute => S::Mute(0),
        A::MarkRead => S::Read(true),
        A::MarkUnread => S::Read(false),
    }
}
