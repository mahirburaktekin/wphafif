//! State shared by the UI thread and the WhatsApp thread.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use slint::SharedString;

use crate::AppWindow;
use crate::db::{Db, Op};
use crate::store::{Data, LOCAL_ID_PREFIX, Msg};

/// Chat settings that are changed here and sent to WhatsApp.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChatAction {
    Archive(bool),
    Pin(bool),
    /// Muted until this time (seconds), [`crate::store::MUTED_FOREVER`], or
    /// 0 to unmute.
    Mute(i64),
    /// Read (true) or marked unread (false).
    Read(bool),
}

pub struct Shared {
    pub data: Mutex<Data>,
    /// Id of the chat open in the window, read by the backend for unread
    /// counts and notifications.
    pub current: Mutex<String>,
    dirty: AtomicBool,
    refresh_pending: AtomicBool,
    ui: slint::Weak<AppWindow>,
    /// `None` when nothing is kept (demo mode, tests) or the file could not
    /// be opened.
    db: Mutex<Option<Db>>,
    pic_dir: PathBuf,
    media_dir: PathBuf,
}

impl Shared {
    /// Uses the files in `dir`; with `persist` false nothing is read or
    /// written there except pictures.
    pub fn new(ui: slint::Weak<AppWindow>, dir: &Path, persist: bool) -> Arc<Self> {
        let db = if persist { open_db(dir) } else { None };
        let data = db
            .as_ref()
            .map(|db| {
                db.load().unwrap_or_else(|e| {
                    log::warn!("cache read failed: {e}");
                    Data::default()
                })
            })
            .unwrap_or_default();
        Arc::new(Self {
            data: Mutex::new(data),
            current: Mutex::new(String::new()),
            dirty: AtomicBool::new(false),
            refresh_pending: AtomicBool::new(false),
            ui,
            db: Mutex::new(db),
            pic_dir: dir.join("pics"),
            media_dir: dir.join("media"),
        })
    }

    /// Where the profile picture of `jid` is kept.
    pub fn pic_path(&self, jid: &str) -> PathBuf {
        self.pic_dir.join(format!("{}.jpg", file_safe(jid)))
    }

    /// Where a message's file is kept: `media/<chat>/<message>.<ext>`.
    pub fn media_path(&self, chat: &str, id: &str, ext: &str) -> PathBuf {
        self.media_dir.join(file_safe(chat)).join(format!("{}.{ext}", file_safe(id)))
    }

    /// Where the small preview that comes with a message is kept.
    pub fn thumb_path(&self, chat: &str, id: &str) -> PathBuf {
        self.media_dir.join(file_safe(chat)).join(format!("{}.thumb.jpg", file_safe(id)))
    }

    /// Id for an own message until the server gives it its own.
    pub fn new_local_id(&self) -> String {
        let nanos = chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default();
        format!("{LOCAL_ID_PREFIX}{nanos}")
    }

    pub fn pic_dir(&self) -> &std::path::Path {
        &self.pic_dir
    }

    /// Marks the data as changed: schedules a save and one UI refresh.
    /// Bursts (history sync) collapse into a single refresh.
    pub fn changed(self: &Arc<Self>) {
        self.mark_dirty();
        if self.refresh_pending.swap(true, Ordering::AcqRel) {
            return;
        }
        let s = self.clone();
        let _ = slint::invoke_from_event_loop(move || {
            s.refresh_pending.store(false, Ordering::Release);
            if let Some(app) = s.ui.upgrade() {
                crate::ui::refresh(&app, &s);
            }
        });
    }

    pub fn mark_dirty(&self) {
        self.dirty.store(true, Ordering::Release);
    }

    /// Writes the cache when something changed since the last save. Only the
    /// serialisation happens under the lock, so the UI is not held up by
    /// disk writes.
    pub fn save_if_dirty(&self) {
        if !self.dirty.swap(false, Ordering::AcqRel) {
            return;
        }
        let mut db = self.db.lock().unwrap();
        let Some(db) = db.as_mut() else { return };
        let snap = match self.data.lock().unwrap().snapshot() {
            Ok(s) => s,
            Err(e) => {
                log::warn!("cache encode failed: {e}");
                return;
            }
        };
        if let Err(e) = db.save(&snap) {
            log::warn!("cache save failed: {e}");
            // Keep the changes for the next try, before any newer ones.
            let mut data = self.data.lock().unwrap();
            let newer = std::mem::replace(&mut data.pending, snap.ops);
            data.pending.extend(newer);
            self.mark_dirty();
        }
    }

    /// Adds an own message that is about to be sent and returns its local id.
    pub fn add_outgoing(self: &Arc<Self>, chat: &str, text: &str) -> String {
        let now = chrono::Utc::now();
        let id = self.new_local_id();
        self.data.lock().unwrap().add_msg(
            chat,
            Msg {
                id: id.clone(),
                from_me: true,
                sender: "Sen".into(),
                sender_id: String::new(),
                text: text.into(),
                ts: now.timestamp(),
                failed: false,
                media: None,
                ..Default::default()
            },
        );
        self.changed();
        id
    }

    /// Adds an own photo, file… that is about to be sent.
    pub fn add_outgoing_media(
        self: &Arc<Self>,
        chat: &str,
        id: &str,
        caption: &str,
        media: crate::store::Media,
    ) {
        self.data.lock().unwrap().add_msg(
            chat,
            Msg {
                id: id.to_string(),
                from_me: true,
                sender: "Sen".into(),
                text: caption.to_string(),
                ts: chrono::Utc::now().timestamp(),
                media: Some(media),
                ..Default::default()
            },
        );
        self.changed();
    }

    /// Marks a failed own message as sending again and returns its text
    /// and whether it carries a file.
    pub fn take_for_retry(self: &Arc<Self>, chat: &str, id: &str) -> Option<(String, bool)> {
        let found = {
            let mut data = self.data.lock().unwrap();
            let m = data.chats.get_mut(chat)?.msg_mut(id).filter(|m| m.failed)?;
            m.failed = false;
            let found = (m.text.clone(), m.media.is_some());
            data.touch_msg(chat, id);
            found
        };
        self.changed();
        Some(found)
    }

    /// Records the server's answer for an own message: its real id, or that
    /// it failed.
    pub fn finish_outgoing(self: &Arc<Self>, chat: &str, local_id: &str, result: Result<String, String>) {
        {
            let mut data = self.data.lock().unwrap();
            let Some(m) = data.chats.get_mut(chat).and_then(|c| c.msg_mut(local_id)) else { return };
            let id = match result {
                Ok(server_id) => {
                    m.id = server_id.clone();
                    data.pending.push(Op::Delete(chat.to_string(), local_id.to_string()));
                    server_id
                }
                Err(e) => {
                    log::warn!("send failed: {e}");
                    m.failed = true;
                    local_id.to_string()
                }
            };
            data.touch_msg(chat, &id);
        }
        self.changed();
    }

    /// Applies an action to the local copy, so the UI changes right away.
    /// Returns the previous state, to undo if WhatsApp refuses.
    pub fn apply_action(self: &Arc<Self>, chat: &str, action: ChatAction) -> Option<ChatAction> {
        let previous = {
            let mut data = self.data.lock().unwrap();
            let c = data.chats.get_mut(chat)?;
            let now = chrono::Utc::now().timestamp();
            match action {
                ChatAction::Archive(on) => {
                    let was = std::mem::replace(&mut c.archived, on);
                    // WhatsApp unpins chats it archives.
                    if on {
                        c.pinned = 0;
                    }
                    ChatAction::Archive(was)
                }
                ChatAction::Pin(on) => {
                    let was = c.pinned > 0;
                    c.pinned = if on { now } else { 0 };
                    ChatAction::Pin(was)
                }
                ChatAction::Mute(until) => {
                    let was = if c.muted(now) { c.muted_until } else { 0 };
                    c.muted_until = until;
                    ChatAction::Mute(was)
                }
                ChatAction::Read(read) => {
                    let was = c.unread == 0;
                    c.unread = if read { 0 } else { c.unread.max(1) };
                    ChatAction::Read(was)
                }
            }
        };
        self.changed();
        Some(previous)
    }

    /// Older messages of `chat` from disk, `limit` at most, oldest first.
    pub fn older_msgs(&self, chat: &str, before: i64, limit: usize) -> Vec<Msg> {
        let db = self.db.lock().unwrap();
        let Some(db) = db.as_ref() else { return Vec::new() };
        db.recent(chat, before, limit).unwrap_or_else(|e| {
            log::warn!("reading older messages failed: {e}");
            Vec::new()
        })
    }

    pub fn ui_do(&self, f: impl FnOnce(AppWindow) + Send + 'static) {
        let _ = self.ui.upgrade_in_event_loop(f);
    }

    pub fn set_login_status(&self, text: &str) {
        let text = SharedString::from(text);
        self.ui_do(move |app| app.set_login_status(text));
    }

    /// Shows a short message in the window.
    pub fn toast(&self, text: &str) {
        let text = text.to_string();
        self.ui_do(move |app| crate::ui::show_toast(&app, &text));
    }

    pub fn set_connection_status(&self, text: &str) {
        let text = SharedString::from(text);
        self.ui_do(move |app| app.set_connection_status(text));
    }
}

/// `text` with everything but ASCII letters and digits replaced, for file
/// names.
fn file_safe(text: &str) -> String {
    text.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).collect()
}

/// Opens the database in `dir`, bringing in the JSON cache of older
/// versions the first time.
fn open_db(dir: &Path) -> Option<Db> {
    match Db::open(&dir.join("hafif.db")) {
        Ok(mut db) => {
            db.import_json(&dir.join("chats.json"));
            Some(db)
        }
        Err(e) => {
            log::warn!("cache database could not be opened, nothing will be kept: {e}");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shared() -> Arc<Shared> {
        // No window and no event loop: UI refreshes are skipped.
        Shared::new(slint::Weak::default(), Path::new(""), false)
    }

    fn msg(s: &Shared, chat: &str, id: &str) -> Msg {
        s.data.lock().unwrap().chats[chat].msgs.iter().find(|m| m.id == id).unwrap().clone()
    }

    #[test]
    fn outgoing_message_is_confirmed_with_server_id() {
        let s = shared();
        let id = s.add_outgoing("c", "selam");
        assert!(msg(&s, "c", &id).pending());
        s.finish_outgoing("c", &id, Ok("3EB0".into()));
        let m = msg(&s, "c", "3EB0");
        assert!(!m.pending() && !m.failed);
        assert_eq!(m.text, "selam");
    }

    #[test]
    fn failed_message_can_be_retried_once() {
        let s = shared();
        let id = s.add_outgoing("c", "selam");
        // Not failed yet: nothing to retry.
        assert_eq!(s.take_for_retry("c", &id), None);
        s.finish_outgoing("c", &id, Err("offline".into()));
        assert!(msg(&s, "c", &id).failed);
        assert_eq!(s.take_for_retry("c", &id), Some(("selam".into(), false)));
        assert!(msg(&s, "c", &id).pending());
        assert_eq!(s.take_for_retry("c", &id), None);
        assert_eq!(s.take_for_retry("other", &id), None);
    }

    #[test]
    fn actions_change_the_local_copy_and_report_the_old_state() {
        let s = shared();
        s.add_outgoing("c", "x");
        assert_eq!(s.apply_action("c", ChatAction::Pin(true)), Some(ChatAction::Pin(false)));
        assert_eq!(s.apply_action("c", ChatAction::Archive(true)), Some(ChatAction::Archive(false)));
        assert_eq!(s.data.lock().unwrap().chats["c"].pinned, 0, "archiving unpins");
        let forever = crate::store::MUTED_FOREVER;
        assert_eq!(s.apply_action("c", ChatAction::Mute(forever)), Some(ChatAction::Mute(0)));
        assert!(s.data.lock().unwrap().chats["c"].muted(i64::MAX));
        assert_eq!(s.apply_action("c", ChatAction::Mute(0)), Some(ChatAction::Mute(forever)));
        assert_eq!(s.apply_action("c", ChatAction::Read(false)), Some(ChatAction::Read(true)));
        assert_eq!(s.data.lock().unwrap().chats["c"].unread, 1);
        assert_eq!(s.apply_action("c", ChatAction::Read(true)), Some(ChatAction::Read(false)));
        assert_eq!(s.data.lock().unwrap().chats["c"].unread, 0);
        assert_eq!(s.apply_action("missing", ChatAction::Pin(true)), None);
    }

    #[test]
    fn messages_survive_a_restart() {
        let dir = std::env::temp_dir().join(format!("hafif-state-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        {
            let s = Shared::new(slint::Weak::default(), &dir, true);
            let id = s.add_outgoing("c", "selam");
            s.finish_outgoing("c", &id, Ok("3EB0".into()));
            s.add_outgoing("c", "yarım kaldı");
            s.save_if_dirty();
        }
        let s = Shared::new(slint::Weak::default(), &dir, true);
        let data = s.data.lock().unwrap();
        let msgs = &data.chats["c"].msgs;
        assert_eq!(msgs.len(), 2, "the local id was replaced, not kept twice");
        assert_eq!(msgs[0].id, "3EB0");
        assert!(msgs[1].failed, "a send cut off by closing shows as failed");
        drop(data);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
