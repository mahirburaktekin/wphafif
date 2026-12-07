//! Status updates ("Durumlar", issue #18): stories of contacts that vanish
//! after a day, and our own text, photo and video statuses.
//!
//! WhatsApp delivers statuses as messages to `status@broadcast`. They are
//! kept here, apart from the chats, in `statuses.json` next to the chat
//! cache; anything older than a day is dropped. Pictures live in the media
//! folder as `status-<id>.thumb.jpg` (the small one that comes with the
//! message) and `status-<id>.jpg` / `.mp4` once downloaded.
//!
//! Viewing a status sends a read receipt to its author, unless stealth mode
//! hides read receipts (see `stealth::blocks`).

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};

use serde::{Deserialize, Serialize};
use slint::{Color, ComponentHandle, Image, Model, ModelRc, VecModel};
use whatsapp_rust::download::MediaType;
use whatsapp_rust::prelude::*;
use whatsapp_rust::{StatusPrivacySetting, StatusSendOptions, UploadOptions};

use crate::backend::{Cmd, media_stem};
use crate::store::{self, Data, Msg, Quote};
use crate::ui::Shared;
use crate::{AppWindow, PickItem, StatusPerson, StatusState, StoryItem};

/// Statuses vanish after a day.
pub const LIFETIME: i64 = 24 * 3600;
pub const BROADCAST: &str = "status@broadcast";

/// Backgrounds a text status can have, muted to match the glass look. The
/// UI shows the same list (`StatusState.colors`).
pub const COLORS: [u32; 6] = [0xFF54_656F, 0xFF5E_7D9A, 0xFF8A_7A9E, 0xFF5E_8C7A, 0xFFA9_7F6B, 0xFF3B_4A6B];

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Story {
    pub id: String,
    /// Who posted it, as WhatsApp addresses them (may be a LID); read
    /// receipts go to this address.
    pub author: String,
    /// The author's chat id (phone-number form when known): groups their
    /// statuses and is where replies go. Empty for our own.
    pub key: String,
    /// Name the author sent along, for people not in the address book.
    #[serde(default)]
    pub push_name: String,
    pub ts: i64,
    /// "text", "image" or "video".
    pub kind: String,
    /// The text, or a photo's or video's caption.
    #[serde(default)]
    pub text: String,
    /// ARGB background of a text status.
    #[serde(default)]
    pub bg: u32,
    #[serde(default)]
    pub seen: bool,
    #[serde(default)]
    pub mine: bool,
    /// Who our own status was sent to, needed to delete it again.
    #[serde(default)]
    pub sent_to: Vec<String>,
}

/// Everyone's statuses of the last day.
#[derive(Default, Serialize, Deserialize)]
pub struct Book {
    pub stories: Vec<Story>,
    #[serde(skip)]
    loaded: bool,
}

/// One row of the list: someone with statuses.
#[derive(Clone, Debug, PartialEq)]
pub struct Person {
    pub key: String,
    pub count: usize,
    pub unseen: usize,
    pub last: i64,
}

impl Book {
    /// Adds a status; false when it was there already.
    pub fn add(&mut self, story: Story) -> bool {
        if self.stories.iter().any(|s| s.id == story.id) {
            return false;
        }
        self.stories.push(story);
        self.stories.sort_by_key(|s| s.ts);
        true
    }

    pub fn remove(&mut self, id: &str) -> Option<Story> {
        let i = self.stories.iter().position(|s| s.id == id)?;
        Some(self.stories.remove(i))
    }

    /// Drops what is older than a day; returns the ids dropped.
    pub fn prune(&mut self, now: i64) -> Vec<String> {
        let (old, keep): (Vec<Story>, Vec<Story>) =
            std::mem::take(&mut self.stories).into_iter().partition(|s| s.ts + LIFETIME <= now);
        self.stories = keep;
        old.into_iter().map(|s| s.id).collect()
    }

    pub fn mark_seen(&mut self, id: &str) -> bool {
        match self.stories.iter_mut().find(|s| s.id == id) {
            Some(s) if !s.seen => {
                s.seen = true;
                true
            }
            _ => false,
        }
    }

    /// The statuses of one person (`""` for ours), oldest first.
    pub fn of(&self, key: &str) -> Vec<Story> {
        self.stories
            .iter()
            .filter(|s| if key.is_empty() { s.mine } else { !s.mine && s.key == key })
            .cloned()
            .collect()
    }

    /// Others with statuses: those with something new first, then the
    /// most recent.
    pub fn people(&self) -> Vec<Person> {
        let mut out: Vec<Person> = Vec::new();
        for s in self.stories.iter().filter(|s| !s.mine) {
            match out.iter_mut().find(|p| p.key == s.key) {
                Some(p) => {
                    p.count += 1;
                    p.unseen += usize::from(!s.seen);
                    p.last = p.last.max(s.ts);
                }
                None => out.push(Person {
                    key: s.key.clone(),
                    count: 1,
                    unseen: usize::from(!s.seen),
                    last: s.ts,
                }),
            }
        }
        out.sort_by(|a, b| (b.unseen > 0).cmp(&(a.unseen > 0)).then(b.last.cmp(&a.last)));
        out
    }
}

static BOOK: LazyLock<Mutex<Book>> = LazyLock::new(Mutex::default);

fn data_dir(s: &Shared) -> PathBuf {
    s.media_dir().parent().map(Path::to_path_buf).unwrap_or_default()
}

/// The book, read from disk the first time.
fn book(s: &Shared) -> MutexGuard<'static, Book> {
    let mut b = BOOK.lock().unwrap();
    // Only with an account: the demo must not show (or overwrite) real ones.
    if !b.loaded && s.is_linked() {
        b.loaded = true;
        if let Ok(raw) = std::fs::read(data_dir(s).join("statuses.json"))
            && let Ok(read) = serde_json::from_slice::<Book>(&raw)
        {
            for st in read.stories {
                b.add(st);
            }
        }
    }
    b
}

/// Writes the book, only with a real account (not in the demo).
fn save(s: &Shared, b: &Book) {
    if !s.is_linked() {
        return;
    }
    if let Ok(json) = serde_json::to_vec(b) {
        let _ = std::fs::write(data_dir(s).join("statuses.json"), json);
    }
}

pub fn thumb_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("status-{}.thumb.jpg", media_stem(id)))
}

pub fn file_path(dir: &Path, id: &str, kind: &str) -> PathBuf {
    dir.join(format!("status-{}.{}", media_stem(id), if kind == "video" { "mp4" } else { "jpg" }))
}

fn pb_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("status-{}.pb", media_stem(id)))
}

fn remove_files(dir: &Path, id: &str) {
    for p in [thumb_path(dir, id), file_path(dir, id, "image"), file_path(dir, id, "video"), pb_path(dir, id)]
    {
        let _ = std::fs::remove_file(p);
    }
}

/// What a status message holds: (kind, text, background, thumbnail).
pub fn parse(msg: &wa::Message) -> Option<(&'static str, String, u32, Option<Vec<u8>>)> {
    let m = msg.get_base_message();
    if let Some(t) = m.extended_text_message.as_option() {
        let text = t.text.clone().unwrap_or_default();
        return (!text.trim().is_empty())
            .then(|| ("text", text, t.background_argb.unwrap_or(COLORS[0]), None));
    }
    if let Some(t) = m.conversation.as_ref().filter(|t| !t.trim().is_empty()) {
        return Some(("text", t.clone(), COLORS[0], None));
    }
    if let Some(i) = m.image_message.as_option() {
        return Some(("image", i.caption.clone().unwrap_or_default(), 0, i.jpeg_thumbnail.clone()));
    }
    if let Some(v) = m.video_message.as_option() {
        return Some(("video", v.caption.clone().unwrap_or_default(), 0, v.jpeg_thumbnail.clone()));
    }
    None
}

/// Id of the status a revoke takes back.
pub fn revoked(msg: &wa::Message) -> Option<String> {
    let p = msg.get_base_message().protocol_message.as_option()?;
    if p.r#type != Some(wa::message::protocol_message::Type::REVOKE) {
        return None;
    }
    p.key.as_option()?.id.clone()
}

/// A status message from WhatsApp (ours from the phone too).
pub fn incoming(
    s: &Arc<Shared>,
    msg: &wa::Message,
    id: &str,
    author: &str,
    key: &str,
    push_name: &str,
    from_me: bool,
    ts: i64,
) {
    let now = chrono::Utc::now().timestamp();
    if let Some(target) = revoked(msg) {
        let gone = book(s).remove(&target).is_some();
        if gone {
            remove_files(&s.media_dir(), &target);
            after_change(s);
        }
        return;
    }
    if ts + LIFETIME <= now {
        return;
    }
    let Some((kind, text, bg, thumb)) = parse(msg) else {
        log::debug!("status {id}: nothing to show");
        return;
    };
    log::info!("status {id} ({kind}) from {}", if from_me { "me" } else { "a contact" });
    let dir = s.media_dir();
    if kind != "text" {
        let _ = std::fs::create_dir_all(&dir);
        if let Some(t) = &thumb {
            let _ = std::fs::write(thumb_path(&dir, id), t);
        }
        // Kept so the full picture can be downloaded when it is opened.
        let _ = std::fs::write(pb_path(&dir, id), msg.get_base_message().encode_to_vec());
    }
    let story = Story {
        id: id.to_string(),
        author: author.to_string(),
        key: if from_me { String::new() } else { key.to_string() },
        push_name: push_name.to_string(),
        ts,
        kind: kind.to_string(),
        text,
        bg,
        seen: from_me,
        mine: from_me,
        sent_to: Vec::new(),
    };
    if book(s).add(story) {
        after_change(s);
    }
}

/// Statuses in a history sync: WhatsApp sends the ones already up as
/// `statusV3Messages` (and some phones as a `status@broadcast` chat).
pub fn from_history(s: &Arc<Shared>, hs: &wa::HistorySync) {
    let chat_msgs = hs
        .conversations
        .iter()
        .filter(|c| c.id == BROADCAST)
        .flat_map(|c| c.messages.iter().filter_map(|m| m.message.as_option()));
    let all: Vec<&wa::WebMessageInfo> = hs.status_v3_messages.iter().chain(chat_msgs).collect();
    if all.is_empty() {
        return;
    }
    log::info!("history sync: {} statuses", all.len());
    for wmi in all {
        let Some(msg) = wmi.message.as_option() else { continue };
        let Some(id) = wmi.key.id.clone() else { continue };
        let from_me = wmi.key.from_me.unwrap_or(false);
        let author = wmi.participant.clone().or_else(|| wmi.key.participant.clone()).unwrap_or_default();
        if author.is_empty() && !from_me {
            continue;
        }
        let key = s.data.lock().unwrap().chat_id(&author);
        let ts = wmi.message_timestamp.unwrap_or(0) as i64;
        incoming(s, msg, &id, &author, &key, wmi.push_name.as_deref().unwrap_or(""), from_me, ts);
    }
}

fn after_change(s: &Arc<Shared>) {
    {
        let b = book(s);
        save(s, &b);
    }
    let s2 = s.clone();
    s.ui_do(move |app| refresh(&app, &s2));
}

/// Who gets our status: everyone in the address book with a phone number,
/// minus those left out.
pub fn recipients(data: &Data, except: &[String]) -> Vec<String> {
    let mut out: Vec<String> = data
        .contacts
        .keys()
        .map(|j| data.resolve(j).to_string())
        .filter(|j| j.ends_with("@s.whatsapp.net") && !except.contains(j))
        .collect();
    out.sort();
    out.dedup();
    out
}

/// What we post.
#[derive(Clone, Debug, PartialEq)]
pub enum Post {
    Text { text: String, bg: u32 },
    File(PathBuf),
}

fn new_id() -> String {
    format!("local-st-{}", chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default())
}

/// Posts a status to `to` (chat ids). Without a connection it only shows here.
pub async fn post(s: Arc<Shared>, client: Option<Arc<Client>>, what: Post, to: Vec<String>, except: bool) {
    let jids: Vec<Jid> = to.iter().filter_map(|j| j.parse().ok()).collect();
    if client.is_some() && jids.is_empty() {
        s.toast("Durumu görecek kişi yok: rehberin henüz gelmedi");
        return;
    }
    let opts = StatusSendOptions::default().with_privacy(if except {
        StatusPrivacySetting::DenyList
    } else {
        StatusPrivacySetting::Contacts
    });
    let dir = s.media_dir();
    let (kind, text, bg, result) = match what {
        Post::Text { text, bg } => {
            let r = match &client {
                Some(c) => c
                    .status()
                    .send_text(&text, bg, wa::message::extended_text_message::FontType::SYSTEM, &jids, opts)
                    .await
                    .map(|r| r.message_id.to_string())
                    .map_err(|e| e.to_string()),
                None => Ok(new_id()),
            };
            ("text", text, bg, r)
        }
        Post::File(path) => {
            let kind = match crate::media::FileKind::detect("media", &path) {
                crate::media::FileKind::Video => "video",
                crate::media::FileKind::Image => "image",
                _ => {
                    s.toast("Durum olarak yalnızca fotoğraf ve video paylaşılabilir");
                    return;
                }
            };
            let bytes = match std::fs::read(&path) {
                Ok(b) if b.len() <= 64 * 1024 * 1024 => b,
                Ok(_) => {
                    s.toast("Dosya 64 MB'tan büyük");
                    return;
                }
                Err(e) => {
                    s.toast(&format!("Dosya okunamadı: {e}"));
                    return;
                }
            };
            let thumb =
                if kind == "image" { crate::media::jpeg_thumbnail(&bytes).map(|t| t.0) } else { None };
            let id = match &client {
                Some(c) => {
                    s.toast("Durum yükleniyor…");
                    let media_type = if kind == "image" { MediaType::Image } else { MediaType::Video };
                    match c.upload(bytes.clone(), media_type, UploadOptions::default()).await {
                        Ok(up) => {
                            let st = c.status();
                            let r = if kind == "image" {
                                st.send_image(up, thumb.clone().unwrap_or_default(), None, &jids, opts).await
                            } else {
                                st.send_video(up, Vec::new(), 0, None, &jids, opts).await
                            };
                            r.map(|r| r.message_id.to_string()).map_err(|e| e.to_string())
                        }
                        Err(e) => Err(format!("yükleme: {e}")),
                    }
                }
                None => Ok(new_id()),
            };
            if let Ok(id) = &id {
                let _ = std::fs::create_dir_all(&dir);
                let _ = std::fs::write(file_path(&dir, id, kind), &bytes);
                if let Some(t) = &thumb {
                    let _ = std::fs::write(thumb_path(&dir, id), t);
                }
            }
            (kind, String::new(), 0, id)
        }
    };
    match result {
        Ok(id) => {
            let story = Story {
                id,
                ts: chrono::Utc::now().timestamp(),
                kind: kind.into(),
                text,
                bg,
                seen: true,
                mine: true,
                sent_to: to,
                ..Default::default()
            };
            book(&s).add(story);
            after_change(&s);
            s.toast("Durum paylaşıldı");
        }
        Err(e) => {
            log::warn!("status post failed: {e}");
            s.toast("Durum paylaşılamadı");
        }
    }
}

/// Deletes one of our statuses for everyone.
pub async fn delete(s: Arc<Shared>, client: Option<Arc<Client>>, id: String) {
    let Some(story) = book(&s).of("").into_iter().find(|x| x.id == id) else { return };
    if let Some(c) = &client {
        let jids: Vec<Jid> = story.sent_to.iter().filter_map(|j| j.parse().ok()).collect();
        let Ok(mid) = MessageId::new(&id) else { return };
        if let Err(e) = c.status().revoke(mid, &jids, StatusSendOptions::default()).await {
            log::warn!("status revoke failed: {e}");
            s.toast("Durum silinemedi");
            return;
        }
    }
    book(&s).remove(&id);
    remove_files(&s.media_dir(), &id);
    after_change(&s);
    s.toast("Durum silindi");
}

/// Downloads a status's full photo or video.
pub async fn fetch(s: Arc<Shared>, client: Arc<Client>, id: String, open: bool) {
    let dir = s.media_dir();
    let Some(story) = book(&s).stories.iter().find(|x| x.id == id).cloned() else { return };
    let path = file_path(&dir, &id, &story.kind);
    if !path.exists() {
        let fail = |why: &str| {
            log::warn!("status {id} ({}): {why}", story.kind);
            if open {
                s.toast("Durum açılamadı");
            }
        };
        let Ok(raw) = std::fs::read(pb_path(&dir, &id)) else { return fail("no saved message (.pb)") };
        let Ok(msg) = wa::Message::decode(&mut raw.as_slice()) else { return fail("saved message unreadable") };
        if story.kind == "video" {
            log::warn!("status {id}: downloading video");
        }
        let bytes = if let Some(i) = msg.image_message.as_option() {
            client.download(i, Default::default()).await
        } else if let Some(v) = msg.video_message.as_option() {
            client.download(v, Default::default()).await
        } else {
            return fail("no photo or video in message");
        };
        match bytes {
            Ok(b) => {
                if story.kind == "video" {
                    log::warn!("status {id}: downloaded video, {} KB", b.len() / 1024);
                }
                if let Err(e) = std::fs::write(&path, b) {
                    let _ = std::fs::remove_file(&path);
                    return fail(&format!("could not save: {e}"));
                }
            }
            Err(e) => {
                log::warn!("status download failed: {e}");
                s.toast("Durum indirilemedi");
                return;
            }
        }
    }
    let s2 = s.clone();
    s.ui_do(move |app| {
        refresh(&app, &s2);
        show_current(&app, &s2);
        // Plays in the viewer (src/video.rs), only while that status is the
        // one on screen. If the viewer closed or moved on during the download
        // the file just stays cached for next time: the system player is used
        // only when in-app playback itself fails.
        let g = app.global::<StatusState>();
        let i = g.get_index().max(0) as usize;
        let on_screen = g.get_viewing()
            && VIEW.with_borrow(|v| v.stories.get(i).is_some_and(|x| x.id == story.id));
        if open && story.kind == "video" {
            if on_screen {
                crate::video::play(&app, &path);
            } else {
                log::warn!("status {}: video ready, viewer moved on; kept for later", story.id);
            }
        }
    });
}

/// The message a reply to a status sends: it quotes the status, so the
/// author sees which one it answers.
pub fn reply_message(story: &Story, text: &str) -> wa::Message {
    let mut ctx = wa::ContextInfo::default();
    ctx.stanza_id = Some(story.id.clone());
    ctx.participant = Some(story.author.clone());
    ctx.remote_jid = Some(BROADCAST.into());
    let quoted = match story.kind.as_str() {
        "text" => wa::Message::text(story.text.clone()),
        _ => {
            let mut q = wa::Message::default();
            if story.kind == "video" {
                q.video_message = MessageField::some(wa::message::VideoMessage::default());
            } else {
                q.image_message = MessageField::some(wa::message::ImageMessage::default());
            }
            q
        }
    };
    ctx.quoted_message = MessageField::some(quoted);
    wa::Message::text_with_context(text.to_string(), ctx)
}

fn quote_of(story: &Story) -> Quote {
    let text = match story.kind.as_str() {
        "image" => "📷 Durum".to_string(),
        "video" => "🎥 Durum".to_string(),
        _ => format!("Durum: {}", story.text),
    };
    Quote { id: story.id.clone(), sender: "Durum".into(), text }
}

/// Answers a status in the author's chat.
pub async fn reply(s: Arc<Shared>, client: Option<Arc<Client>>, id: String, text: String) {
    let Some(story) = book(&s).stories.iter().find(|x| x.id == id).cloned() else { return };
    let chat = story.key.clone();
    let local = format!("local-{}", chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default());
    s.data.lock().unwrap().add_msg(
        &chat,
        Msg {
            id: local.clone(),
            from_me: true,
            sender: "Sen".into(),
            text: text.clone(),
            ts: chrono::Utc::now().timestamp(),
            ack: if client.is_some() { store::ACK_PENDING } else { store::ACK_SENT },
            seen: true,
            quote: Some(quote_of(&story)),
            ..Default::default()
        },
    );
    s.changed();
    let Some(client) = client else { return };
    let result = crate::backend::send_to_chat(&s, &client, &chat, reply_message(&story, &text)).await;
    {
        let mut data = s.data.lock().unwrap();
        match result {
            Ok(r) => data.confirm_sent(&chat, &local, r.message_id.as_ref()),
            Err(e) => {
                log::warn!("status reply failed: {e}");
                data.mark_failed(&chat, &local);
            }
        }
    }
    s.changed();
}

/// Runs a status command without a connection (demo, tests).
pub fn offline(s: &Arc<Shared>, cmd: Cmd) {
    let s = s.clone();
    let fut: std::pin::Pin<Box<dyn std::future::Future<Output = ()>>> = match cmd {
        Cmd::PostStatus { what, to, except } => Box::pin(post(s.clone(), None, what, to, except)),
        Cmd::DeleteStatus { id } => Box::pin(delete(s.clone(), None, id)),
        Cmd::StatusReply { id, text } => Box::pin(reply(s.clone(), None, id, text)),
        _ => return,
    };
    // Nothing in these awaits without a client.
    futures_lite_block_on(fut);
    // Called on the window's thread: show the change right away.
    if let Some(app) = s.window() {
        refresh(&app, &s);
    }
}

fn futures_lite_block_on<F: std::future::Future>(fut: F) -> F::Output {
    use std::task::{Context, Poll, Waker};
    let mut fut = std::pin::pin!(fut);
    let mut cx = Context::from_waker(Waker::noop());
    loop {
        if let Poll::Ready(v) = fut.as_mut().poll(&mut cx) {
            return v;
        }
    }
}

// ---- window side ----

#[derive(Default)]
struct View {
    /// Whose statuses the viewer shows ("" for ours).
    key: String,
    /// People shown before `key` in this run of the viewer, for going back.
    trail: Vec<String>,
    stories: Vec<Story>,
    people: Rc<VecModel<StatusPerson>>,
    items: Rc<VecModel<StoryItem>>,
    contacts: Rc<VecModel<PickItem>>,
    /// Chat ids left out of the next status.
    except: Vec<String>,
    timer: Option<slint::Timer>,
}

thread_local! {
    static VIEW: RefCell<View> = RefCell::default();
}

fn name_of(data: &Data, story: &Story) -> String {
    data.contacts
        .get(&story.key)
        .or_else(|| data.contacts.get(&story.author))
        .or_else(|| data.chats.get(&story.key).and_then(|c| c.contact_name.as_ref().or(c.name.as_ref())))
        .filter(|n| !n.trim().is_empty())
        .cloned()
        .or_else(|| (!story.push_name.trim().is_empty()).then(|| story.push_name.clone()))
        .unwrap_or_else(|| crate::backend::fallback_name(data, &story.key))
}

/// "az önce", "12 dk önce", "3 sa önce".
pub fn ago(ts: i64, now: i64) -> String {
    let d = (now - ts).max(0);
    if d < 60 {
        "az önce".into()
    } else if d < 3600 {
        format!("{} dk önce", d / 60)
    } else {
        format!("{} sa önce", d / 3600)
    }
}

fn argb(c: u32) -> Color {
    Color::from_argb_encoded(c)
}

fn load(path: &Path) -> Option<Image> {
    path.exists().then(|| Image::load_from_path(path).ok()).flatten()
}

fn story_item(dir: &Path, st: &Story, now: i64) -> StoryItem {
    let full = if st.kind == "image" { load(&file_path(dir, &st.id, "image")) } else { None };
    let img = full.clone().or_else(|| load(&thumb_path(dir, &st.id)));
    StoryItem {
        id: st.id.clone().into(),
        kind: st.kind.clone().into(),
        text: st.text.clone().into(),
        bg: argb(if st.bg == 0 { COLORS[0] } else { st.bg }),
        has_image: img.is_some(),
        image: img.unwrap_or_default(),
        full: full.is_some() || st.kind == "text",
        when: ago(st.ts, now).into(),
    }
}

thread_local! {
    /// Status people whose profile picture was asked for this run.
    static AVATARS_ASKED: RefCell<std::collections::HashSet<String>> = RefCell::default();
}

/// Fills the list of people and the counts on the rail.

pub fn refresh(app: &AppWindow, s: &Arc<Shared>) {
    let now = chrono::Utc::now().timestamp();
    let dropped = book(s).prune(now);
    if !dropped.is_empty() {
        let dir = s.media_dir();
        for id in &dropped {
            remove_files(&dir, id);
        }
        save(s, &book(s));
    }
    let (people, stories, mine) = {
        let b = book(s);
        (b.people(), b.stories.clone(), b.of(""))
    };
    let g = app.global::<StatusState>();
    let media_dir = s.media_dir();
    let rows: Vec<StatusPerson> = {
        let data = s.data.lock().unwrap();
        people
            .iter()
            .filter_map(|p| {
                let last = stories.iter().rev().find(|x| !x.mine && x.key == p.key)?;
                let name = name_of(&data, last);
                let mut item = crate::ChatItem { id: p.key.clone().into(), ..Default::default() };
                crate::ui::set_photo(&mut item, &data, &media_dir);
                Some(StatusPerson {
                    key: p.key.clone().into(),
                    initial: name
                        .trim_start_matches('+')
                        .chars()
                        .next()
                        .map(|c| c.to_uppercase().to_string())
                        .unwrap_or_default()
                        .into(),
                    tint: crate::ui::tint(&p.key),
                    name: name.into(),
                    photo: item.photo,
                    has_photo: item.has_photo,
                    count: p.count as i32,
                    unseen: p.unseen as i32,
                    when: ago(p.last, now).into(),
                })
            })
            .collect()
    };
    // People without a picture yet: ask once per run (the backend skips
    // ones checked in the last day).
    let missing: Vec<String> = AVATARS_ASKED.with_borrow_mut(|asked| {
        rows.iter()
            .filter(|r| !r.has_photo && asked.insert(r.key.to_string()))
            .map(|r| r.key.to_string())
            .collect()
    });
    if !missing.is_empty() && s.is_linked() {
        s.send(Cmd::StatusAvatars { keys: missing });
    }
    let unseen = rows.iter().filter(|r| r.unseen > 0).count();
    VIEW.with_borrow(|v| {
        if !crate::ui::same_items(&v.people, &rows) {
            v.people.set_vec(rows);
        }
        g.set_people(ModelRc::from(v.people.clone()));
    });
    g.set_unseen(unseen as i32);
    g.set_mine_count(mine.len() as i32);
    g.set_mine_when(mine.last().map(|m| ago(m.ts, now)).unwrap_or_default().into());
    let mine_thumb = mine.last().and_then(|m| {
        if m.kind == "text" {
            None
        } else {
            load(&thumb_path(&media_dir, &m.id)).or_else(|| load(&file_path(&media_dir, &m.id, "image")))
        }
    });
    g.set_mine_bg(argb(mine.last().map(|m| if m.bg == 0 { COLORS[0] } else { m.bg }).unwrap_or(COLORS[0])));
    g.set_mine_has_image(mine_thumb.is_some());
    g.set_mine_image(mine_thumb.unwrap_or_default());
    // A status that was revoked or expired leaves the open viewer too.
    if g.get_viewing() {
        let key = VIEW.with_borrow(|v| v.key.clone());
        let now_list = book(s).of(&key);
        let changed =
            VIEW.with_borrow(|v| v.stories.iter().map(|x| &x.id).ne(now_list.iter().map(|x| &x.id)));
        if changed {
            let cur = g.get_index();
            set_stories(app, &media_dir, now_list);
            if g.get_index() != cur {
                g.set_index(cur.min(VIEW.with_borrow(|v| v.stories.len()) as i32 - 1).max(0));
            }
            if VIEW.with_borrow(|v| v.stories.is_empty()) {
                g.set_viewing(false);
            }
        }
    }
}

fn set_stories(app: &AppWindow, dir: &Path, stories: Vec<Story>) {
    let now = chrono::Utc::now().timestamp();
    let items: Vec<StoryItem> = stories.iter().map(|st| story_item(dir, st, now)).collect();
    VIEW.with_borrow_mut(|v| {
        v.stories = stories;
        v.items.set_vec(items);
        app.global::<StatusState>().set_stories(ModelRc::from(v.items.clone()));
    });
}

/// Opens the viewer on someone's statuses, at the first one not seen yet.
pub fn open_person(app: &AppWindow, s: &Arc<Shared>, key: &str) {
    VIEW.with_borrow_mut(|v| v.trail.clear());
    open_person_at(app, s, key, false);
}

/// `at_end`: start at their last status (coming back from the next person).
fn open_person_at(app: &AppWindow, s: &Arc<Shared>, key: &str, at_end: bool) {
    let stories = book(s).of(key);
    if stories.is_empty() {
        return;
    }
    let start = if at_end {
        stories.len() - 1
    } else {
        stories.iter().position(|x| !x.seen).unwrap_or(0)
    };
    let name = if key.is_empty() {
        "Durumum".to_string()
    } else {
        let data = s.data.lock().unwrap();
        name_of(&data, &stories[0])
    };
    VIEW.with_borrow_mut(|v| v.key = key.to_string());
    set_stories(app, &s.media_dir(), stories);
    let g = app.global::<StatusState>();
    let mut item = crate::ChatItem { id: key.into(), ..Default::default() };
    if !key.is_empty() {
        crate::ui::set_photo(&mut item, &s.data.lock().unwrap(), &s.media_dir());
    }
    g.set_viewer_initial(name.trim_start_matches('+').chars().next().map(|c| c.to_uppercase().to_string()).unwrap_or_default().into());
    g.set_viewer_tint(crate::ui::tint(key));
    g.set_viewer_photo(item.photo);
    g.set_viewer_has_photo(item.has_photo);
    g.set_viewer_name(name.into());
    g.set_viewer_mine(key.is_empty());
    g.set_reply("".into());
    g.set_index(start as i32);
    g.set_viewing(true);
    show_current(app, s);
}

/// The viewer moved to `StatusState.index`: mark it seen, fetch its photo.
pub fn show_current(app: &AppWindow, s: &Arc<Shared>) {
    let g = app.global::<StatusState>();
    if !g.get_viewing() {
        return;
    }
    let i = g.get_index().max(0) as usize;
    let Some(st) = VIEW.with_borrow(|v| v.stories.get(i).cloned()) else { return };
    let now = chrono::Utc::now().timestamp();
    let item = story_item(&s.media_dir(), &st, now);
    VIEW.with_borrow(|v| {
        if v.items.row_data(i).is_some_and(|old| old != item) {
            v.items.set_row_data(i, item.clone());
        }
    });
    if st.kind == "image" && !item.full {
        s.send(Cmd::FetchStatus { id: st.id.clone(), open: false });
    }
    if !st.mine && !st.seen {
        let marked = {
            let mut b = book(s);
            let m = b.mark_seen(&st.id);
            if m {
                save(s, &b);
            }
            m
        };
        if marked {
            // Goes through stealth mode like any read receipt.
            s.send(Cmd::Read { chat: BROADCAST.into(), items: vec![(st.id.clone(), st.author.clone())] });
            refresh(app, s);
        }
    }
}

/// After someone's last status: the next person with something new, else
/// the next one in the list; the viewer closes after the last.
fn next_person(app: &AppWindow, s: &Arc<Shared>) {
    let key = VIEW.with_borrow(|v| v.key.clone());
    let people = book(s).people();
    let next = people
        .iter()
        .find(|p| p.unseen > 0 && p.key != key)
        .or_else(|| people.iter().position(|p| p.key == key).and_then(|i| people.get(i + 1)));
    match next {
        Some(p) if !key.is_empty() => {
            let next = p.key.clone();
            VIEW.with_borrow_mut(|v| v.trail.push(key));
            open_person_at(app, s, &next, false);
        }
        _ => app.global::<StatusState>().set_viewing(false),
    }
}

/// Before someone's first status: back to the person shown before them,
/// at their last status. Stays put on the first person.
fn prev_person(app: &AppWindow, s: &Arc<Shared>) {
    match VIEW.with_borrow_mut(|v| v.trail.pop()) {
        Some(prev) => open_person_at(app, s, &prev, true),
        None => {
            let g = app.global::<StatusState>();
            g.set_index(0);
            show_current(app, s);
        }
    }
}

fn fill_contacts(app: &AppWindow, s: &Shared) {
    let g = app.global::<StatusState>();
    let search = g.get_contact_search().to_lowercase();
    let data = s.data.lock().unwrap();
    let media_dir = s.media_dir();
    VIEW.with_borrow(|v| {
        let mut rows: Vec<PickItem> = recipients(&data, &[])
            .into_iter()
            .filter_map(|id| {
                let name = data
                    .contacts
                    .get(&id)
                    .cloned()
                    .unwrap_or_else(|| crate::backend::fallback_name(&data, &id));
                if !search.is_empty() && !name.to_lowercase().contains(&search) {
                    return None;
                }
                let mut item = crate::ChatItem { id: id.clone().into(), ..Default::default() };
                crate::ui::set_photo(&mut item, &data, &media_dir);
                Some(PickItem {
                    selected: v.except.contains(&id),
                    initial: name
                        .chars()
                        .next()
                        .map(|c| c.to_uppercase().to_string())
                        .unwrap_or_default()
                        .into(),
                    tint: crate::ui::tint(&id),
                    id: id.into(),
                    name: name.into(),
                    photo: item.photo,
                    has_photo: item.has_photo,
                    group: false,
                })
            })
            .collect();
        rows.sort_by_key(|r| r.name.to_lowercase());
        rows.truncate(400);
        v.contacts.set_vec(rows);
        g.set_contacts(ModelRc::from(v.contacts.clone()));
        g.set_excluded(v.except.len() as i32);
    });
}

fn audience(s: &Shared, except_on: bool) -> (Vec<String>, bool) {
    let except = if except_on { VIEW.with_borrow(|v| v.except.clone()) } else { Vec::new() };
    let to = recipients(&s.data.lock().unwrap(), &except);
    (to, except_on && !except.is_empty())
}

pub fn install(app: &AppWindow, shared: &Arc<Shared>) {
    let g = app.global::<StatusState>();
    g.set_colors(ModelRc::new(VecModel::from(COLORS.iter().map(|c| argb(*c)).collect::<Vec<_>>())));
    let (s, weak) = (shared.clone(), app.as_weak());
    g.on_open_person(move |key| {
        if let Some(app) = weak.upgrade() {
            open_person(&app, &s, &key);
        }
    });
    let (s, weak) = (shared.clone(), app.as_weak());
    g.on_show(move || {
        if let Some(app) = weak.upgrade() {
            show_current(&app, &s);
        }
    });
    let (s, weak) = (shared.clone(), app.as_weak());
    g.on_next_person(move || {
        if let Some(app) = weak.upgrade() {
            next_person(&app, &s);
        }
    });
    let (s, weak) = (shared.clone(), app.as_weak());
    g.on_prev_person(move || {
        if let Some(app) = weak.upgrade() {
            prev_person(&app, &s);
        }
    });
    let s = shared.clone();
    g.on_send_reply(move |id, text| {
        let text = text.trim().to_string();
        if !text.is_empty() {
            s.send(Cmd::StatusReply { id: id.to_string(), text });
            s.toast("Yanıt gönderildi");
        }
    });
    let s = shared.clone();
    g.on_delete_story(move |id| s.send(Cmd::DeleteStatus { id: id.to_string() }));
    let s = shared.clone();
    g.on_open_video(move |id| s.send(Cmd::FetchStatus { id: id.to_string(), open: true }));
    let (s, weak) = (shared.clone(), app.as_weak());
    g.on_start_compose(move || {
        if let Some(app) = weak.upgrade() {
            let g = app.global::<StatusState>();
            g.set_text("".into());
            g.set_contact_search("".into());
            fill_contacts(&app, &s);
            g.set_composing(true);
        }
    });
    let (s, weak) = (shared.clone(), app.as_weak());
    g.on_contact_search_changed(move |_| {
        if let Some(app) = weak.upgrade() {
            fill_contacts(&app, &s);
        }
    });
    let (s, weak) = (shared.clone(), app.as_weak());
    g.on_toggle_contact(move |id| {
        let Some(app) = weak.upgrade() else { return };
        VIEW.with_borrow_mut(|v| match v.except.iter().position(|x| x.as_str() == id.as_str()) {
            Some(i) => {
                v.except.remove(i);
            }
            None => v.except.push(id.to_string()),
        });
        fill_contacts(&app, &s);
    });
    let (s, weak) = (shared.clone(), app.as_weak());
    g.on_post_text(move || {
        let Some(app) = weak.upgrade() else { return };
        let g = app.global::<StatusState>();
        let text = g.get_text().trim().to_string();
        if text.is_empty() {
            return;
        }
        let bg = COLORS[(g.get_color().max(0) as usize) % COLORS.len()];
        let (to, except) = audience(&s, g.get_privacy() == "except");
        s.send(Cmd::PostStatus { what: Post::Text { text, bg }, to, except });
        g.set_composing(false);
    });
    let (s, weak) = (shared.clone(), app.as_weak());
    g.on_post_media(move || {
        let Some(app) = weak.upgrade() else { return };
        let Some(path) = crate::ui::pick_file("media") else { return };
        let g = app.global::<StatusState>();
        let (to, except) = audience(&s, g.get_privacy() == "except");
        s.send(Cmd::PostStatus { what: Post::File(path), to, except });
        g.set_composing(false);
    });

    // Statuses expire while the window stays open.
    let (s, weak) = (shared.clone(), app.as_weak());
    let timer = slint::Timer::default();
    timer.start(slint::TimerMode::Repeated, std::time::Duration::from_secs(60), move || {
        if let Some(app) = weak.upgrade() {
            refresh(&app, &s);
        }
    });
    VIEW.with_borrow_mut(|v| v.timer = Some(timer));
    refresh(app, shared);
}

/// Sample statuses for `HAFIF_DEMO=status`.
pub fn demo(app: &AppWindow, s: &Arc<Shared>, people: &[(&str, &str)]) {
    let now = chrono::Utc::now().timestamp();
    let mut b = book(s);
    for (i, (key, name)) in people.iter().enumerate() {
        let n = 1 + i % 3;
        for k in 0..n {
            b.add(Story {
                id: format!("demo-st-{i}-{k}"),
                author: key.to_string(),
                key: key.to_string(),
                push_name: name.to_string(),
                ts: now - 600 * (i as i64 + 1) - 300 * k as i64,
                kind: "text".into(),
                text: [
                    "Bugün hava harika ☀️",
                    "Kahve molası ☕",
                    "Yeni projeye başladık 🚀",
                    "Hafta sonu kamp ⛺",
                ][(i + k) % 4]
                    .into(),
                bg: COLORS[(i + k) % COLORS.len()],
                seen: i >= 2,
                ..Default::default()
            });
        }
    }
    b.add(Story {
        id: "demo-st-mine".into(),
        ts: now - 1800,
        kind: "text".into(),
        text: "Hafif'ten ilk durum ✨".into(),
        bg: COLORS[5],
        seen: true,
        mine: true,
        ..Default::default()
    });
    drop(b);
    refresh(app, s);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn st(id: &str, key: &str, ts: i64, seen: bool) -> Story {
        Story {
            id: id.into(),
            author: key.into(),
            key: key.into(),
            ts,
            kind: "text".into(),
            text: "x".into(),
            seen,
            ..Default::default()
        }
    }

    #[test]
    fn people_put_unseen_first_then_recent() {
        let mut b = Book::default();
        b.add(st("1", "a", 100, true));
        b.add(st("2", "b", 50, false));
        b.add(st("3", "a", 200, true));
        b.add(st("4", "c", 300, true));
        assert!(!b.add(st("1", "a", 100, true)));
        let p = b.people();
        assert_eq!(p.iter().map(|p| p.key.as_str()).collect::<Vec<_>>(), ["b", "c", "a"]);
        assert_eq!((p[2].count, p[2].unseen, p[2].last), (2, 0, 200));
        assert_eq!(b.of("a").iter().map(|s| s.id.as_str()).collect::<Vec<_>>(), ["1", "3"]);
    }

    #[test]
    fn old_statuses_are_dropped() {
        let mut b = Book::default();
        let now = 1_000_000;
        b.add(st("old", "a", now - LIFETIME - 1, false));
        b.add(st("new", "a", now - 10, false));
        assert_eq!(b.prune(now), ["old"]);
        assert_eq!(b.stories.len(), 1);
    }

    #[test]
    fn own_statuses_are_kept_apart() {
        let mut b = Book::default();
        b.add(Story { id: "m".into(), mine: true, ts: 5, ..Default::default() });
        b.add(st("o", "a", 6, false));
        assert_eq!(b.of("").len(), 1);
        assert_eq!(b.people().len(), 1);
        assert!(b.mark_seen("o"));
        assert!(!b.mark_seen("o"));
    }

    #[test]
    fn parses_text_photo_and_revoke() {
        let mut m = wa::Message::default();
        let mut t = wa::message::ExtendedTextMessage::default();
        t.text = Some("merhaba".into());
        t.background_argb = Some(0xFF11_2233);
        m.extended_text_message = MessageField::some(t);
        let (kind, text, bg, _) = parse(&m).unwrap();
        assert_eq!((kind, text.as_str(), bg), ("text", "merhaba", 0xFF11_2233));

        let mut m = wa::Message::default();
        let mut i = wa::message::ImageMessage::default();
        i.caption = Some("deniz".into());
        i.jpeg_thumbnail = Some(vec![1, 2]);
        m.image_message = MessageField::some(i);
        let (kind, text, _, thumb) = parse(&m).unwrap();
        assert_eq!((kind, text.as_str(), thumb), ("image", "deniz", Some(vec![1, 2])));

        let mut m = wa::Message::default();
        let mut p = wa::message::ProtocolMessage::default();
        p.r#type = Some(wa::message::protocol_message::Type::REVOKE);
        let mut k = wa::MessageKey::default();
        k.id = Some("S1".into());
        p.key = MessageField::some(k);
        m.protocol_message = MessageField::some(p);
        assert_eq!(revoked(&m).as_deref(), Some("S1"));
        assert!(parse(&wa::Message::default()).is_none());
    }

    #[test]
    fn recipients_are_contacts_with_numbers_minus_excluded() {
        let mut d = Data::default();
        d.contacts.insert("1@s.whatsapp.net".into(), "A".into());
        d.contacts.insert("2@s.whatsapp.net".into(), "B".into());
        d.contacts.insert("9@lid".into(), "B".into());
        d.learn_lid("9@lid", "2@s.whatsapp.net");
        d.contacts.insert("8@lid".into(), "C".into());
        assert_eq!(recipients(&d, &[]), ["1@s.whatsapp.net", "2@s.whatsapp.net"]);
        assert_eq!(recipients(&d, &["2@s.whatsapp.net".into()]), ["1@s.whatsapp.net"]);
    }

    #[test]
    fn reply_quotes_the_status() {
        let s = Story {
            id: "S9".into(),
            author: "77@lid".into(),
            key: "905@s.whatsapp.net".into(),
            kind: "text".into(),
            text: "tatil".into(),
            ..Default::default()
        };
        let m = reply_message(&s, "çok güzel");
        let ext = m.extended_text_message.as_option().unwrap();
        assert_eq!(ext.text.as_deref(), Some("çok güzel"));
        let ctx = ext.context_info.as_option().unwrap();
        assert_eq!(ctx.stanza_id.as_deref(), Some("S9"));
        assert_eq!(ctx.participant.as_deref(), Some("77@lid"));
        assert_eq!(ctx.remote_jid.as_deref(), Some(BROADCAST));
    }

    #[test]
    fn ago_reads_naturally() {
        assert_eq!(ago(100, 110), "az önce");
        assert_eq!(ago(100, 100 + 12 * 60), "12 dk önce");
        assert_eq!(ago(100, 100 + 3 * 3600 + 5), "3 sa önce");
    }
}
