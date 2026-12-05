//! Local chat cache. WhatsApp only sends history once (right after linking),
//! so every message we see is kept: the recent ones here in memory, all of
//! them on disk (see [`crate::db`]).

use std::collections::HashMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::db::Op;

/// Messages kept in memory per chat. Older ones stay only on disk.
pub const MAX_MESSAGES_PER_CHAT: usize = 400;

/// Shown in place of a message its sender deleted.
pub const DELETED_TEXT: &str = "🚫 Bu mesaj silindi";

/// Prefix of ids given to own messages before the server confirms them.
pub const LOCAL_ID_PREFIX: &str = "local-";

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Msg {
    pub id: String,
    pub from_me: bool,
    pub sender: String,
    /// JID of the sender, so a name saved in the address book later can
    /// replace the one known when the message arrived.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub sender_id: String,
    /// The text, or for media its caption.
    pub text: String,
    pub ts: i64,
    /// Own message the server did not accept.
    #[serde(default)]
    pub failed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media: Option<Media>,
    /// Emoji reactions, one per person.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reactions: Vec<Reaction>,
    /// The message this one answers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quote: Option<Box<Quote>>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub edited: bool,
    /// Deleted for everyone by its sender.
    #[serde(default, skip_serializing_if = "is_false")]
    pub deleted: bool,
    /// How far an own message got: [`ACK_DELIVERED`], [`ACK_READ`],
    /// [`ACK_PLAYED`], 0 while only the server has it.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub ack: u8,
    /// The sender as WhatsApp addresses them (often a LID in groups), to
    /// refer to the message in reactions, replies and read receipts.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub raw_sender: String,
}

pub const ACK_DELIVERED: u8 = 1;
pub const ACK_READ: u8 = 2;
pub const ACK_PLAYED: u8 = 3;

fn is_false(b: &bool) -> bool {
    !*b
}

fn is_zero(n: &u8) -> bool {
    *n == 0
}

/// Who reacted with what. `who` is empty for our own reaction.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Reaction {
    pub who: String,
    pub emoji: String,
}

/// What a reply shows of the message it answers.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Quote {
    pub id: String,
    /// Name shown above the quoted text.
    pub sender: String,
    /// The quoted message's sender as WhatsApp addresses them.
    #[serde(default)]
    pub sender_jid: String,
    pub from_me: bool,
    pub text: String,
}

impl Msg {
    /// Own message still on its way to the server.
    pub fn pending(&self) -> bool {
        self.from_me && !self.failed && self.id.starts_with(LOCAL_ID_PREFIX)
    }

    /// One line for previews and notifications: the text, with what kind
    /// of media it is in front.
    pub fn summary(&self) -> String {
        if self.deleted {
            return DELETED_TEXT.to_string();
        }
        let Some(media) = &self.media else { return self.text.clone() };
        let label = media.kind.label();
        let detail = match media.kind {
            MediaKind::Document => media.file_name.clone().unwrap_or_default(),
            _ => self.text.clone(),
        };
        if detail.is_empty() { label.to_string() } else { format!("{label} {detail}") }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaKind {
    #[default]
    Image,
    Video,
    /// A looping video without sound, shown like an image.
    Gif,
    Audio,
    /// Voice message recorded in the app.
    Voice,
    Document,
    Sticker,
}

impl MediaKind {
    pub fn label(self) -> &'static str {
        match self {
            MediaKind::Image => "📷 Fotoğraf",
            MediaKind::Video => "🎥 Video",
            MediaKind::Gif => "GIF",
            MediaKind::Audio => "🎵 Ses",
            MediaKind::Voice => "🎤 Sesli mesaj",
            MediaKind::Document => "📄",
            MediaKind::Sticker => "Çıkartma",
        }
    }
}

/// A photo, video, file, voice message or sticker.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Media {
    pub kind: MediaKind,
    #[serde(default)]
    pub mimetype: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_name: Option<String>,
    /// Bytes.
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub width: u32,
    #[serde(default)]
    pub height: u32,
    /// Length of audio and video.
    #[serde(default)]
    pub seconds: u32,
    /// Animated sticker.
    #[serde(default)]
    pub animated: bool,
    /// Tiny blurred preview sent along with the message, saved on arrival.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thumb: Option<String>,
    /// Screen-sized preview made from the downloaded file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
    /// The file on disk, once downloaded or when sent from here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    /// Where WhatsApp keeps it, to download it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<Remote>,
    /// The sound of a sticker with sound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sound: Option<Box<Media>>,
    /// Being downloaded right now.
    #[serde(skip)]
    pub loading: bool,
    /// The last download failed.
    #[serde(skip)]
    pub broken: bool,
}

/// Everything needed to download and decrypt media from WhatsApp's servers.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Remote {
    pub direct_path: String,
    #[serde(with = "hex")]
    pub media_key: Vec<u8>,
    #[serde(with = "hex")]
    pub file_enc_sha256: Vec<u8>,
    #[serde(with = "hex")]
    pub file_sha256: Vec<u8>,
    pub file_length: u64,
}

/// Bytes as a hex string, shorter in JSON than a list of numbers.
mod hex {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(bytes: &[u8], s: S) -> Result<S::Ok, S::Error> {
        let text: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        s.serialize_str(&text)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        let text = String::deserialize(d)?;
        (0..text.len())
            .step_by(2)
            .map(|i| text.get(i..i + 2).and_then(|h| u8::from_str_radix(h, 16).ok()))
            .collect::<Option<Vec<u8>>>()
            .ok_or_else(|| serde::de::Error::custom("bad hex"))
    }
}

/// Where a group sits in WhatsApp's community structure.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GroupKind {
    /// A 1:1 chat or an ordinary group.
    #[default]
    Plain,
    /// The community itself. It has no messages of its own and is not listed.
    Community,
    /// The community's announcement group, where usually only admins write.
    Announcement,
    /// Any other group inside a community.
    Subgroup,
}

/// `muted_until` value WhatsApp uses for "always".
pub const MUTED_FOREVER: i64 = -1;

/// Mute end as WhatsApp sends it (milliseconds, sometimes seconds; -1 or
/// nothing for "always") turned into `muted_until` seconds.
pub fn mute_end(raw: Option<i64>) -> i64 {
    match raw {
        None | Some(i64::MIN..=0) => MUTED_FOREVER,
        Some(t) if t > 100_000_000_000 => t / 1000,
        Some(t) => t,
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Chat {
    pub id: String,
    pub name: Option<String>,
    /// Recent messages, oldest first. Stored apart from the chat on disk.
    #[serde(default)]
    pub msgs: Vec<Msg>,
    #[serde(default)]
    pub unread: u32,
    #[serde(default)]
    pub last_ts: i64,
    #[serde(default)]
    pub kind: GroupKind,
    /// Community this group belongs to.
    #[serde(default)]
    pub parent: Option<String>,
    /// Only admins may write here and we are not one.
    #[serde(default)]
    pub read_only: bool,
    /// Unix time the mute ends, 0 when not muted, [`MUTED_FOREVER`].
    #[serde(default)]
    pub muted_until: i64,
    /// Id of the profile picture saved on disk, to ask WhatsApp only for
    /// changes.
    #[serde(default)]
    pub pic_id: Option<String>,
    /// When the chat was pinned (Unix time), 0 when not pinned.
    #[serde(default)]
    pub pinned: i64,
    /// Moved to the archive: left out of the main list.
    #[serde(default)]
    pub archived: bool,
}

impl Chat {
    pub fn is_group(&self) -> bool {
        self.id.ends_with("@g.us")
    }

    /// Phone number of a 1:1 chat, like `+905551112233`.
    pub fn phone(&self) -> Option<String> {
        self.id.strip_suffix("@s.whatsapp.net").map(|user| format!("+{user}"))
    }

    pub fn display_name(&self) -> String {
        // The announcement group carries the community's name; WhatsApp
        // calls it "Announcements" and shows the community next to it.
        if self.kind == GroupKind::Announcement {
            return "Duyurular".to_string();
        }
        if let Some(n) = self.name.as_deref().filter(|n| !n.trim().is_empty()) {
            return n.to_string();
        }
        if let Some(phone) = self.phone() {
            phone
        } else if self.is_group() {
            "Grup".to_string()
        } else {
            self.id.split('@').next().unwrap_or(&self.id).to_string()
        }
    }

    /// Whether the chat has anything worth listing.
    pub fn visible(&self) -> bool {
        self.kind != GroupKind::Community && (!self.msgs.is_empty() || self.last_ts > 0)
    }

    pub fn muted(&self, now: i64) -> bool {
        self.muted_until == MUTED_FOREVER || self.muted_until > now
    }

    pub fn msg_mut(&mut self, id: &str) -> Option<&mut Msg> {
        self.msgs.iter_mut().rev().find(|m| m.id == id)
    }
}

#[derive(Default, Serialize, Deserialize)]
pub struct Data {
    pub chats: HashMap<String, Chat>,
    /// Push names learned from history sync and incoming messages, by JID.
    #[serde(default)]
    pub names: HashMap<String, String>,
    /// Phone-number JID for each LID JID seen. Groups often name senders
    /// only by LID, which is not a phone number.
    #[serde(default)]
    pub lid_to_pn: HashMap<String, String>,
    /// Names saved in the phone's address book, by phone-number JID. They
    /// win over push names, like in WhatsApp.
    #[serde(default)]
    pub contacts: HashMap<String, String>,
    /// The address book was fetched once; after that changes come by
    /// themselves.
    #[serde(default)]
    pub contacts_synced: bool,
    /// Message changes not yet written to disk.
    #[serde(skip)]
    pub pending: Vec<Op>,
}

impl Data {
    /// Reads the JSON cache of older versions. A file that cannot be parsed
    /// is moved aside instead of being lost silently.
    pub fn load_json(path: &Path) -> Self {
        let bytes = match std::fs::read(path) {
            Ok(b) => b,
            Err(e) => {
                if e.kind() != std::io::ErrorKind::NotFound {
                    log::warn!("cache read failed: {e}");
                }
                return Self::default();
            }
        };
        match serde_json::from_slice::<Self>(&bytes) {
            Ok(mut data) => {
                data.fail_interrupted_sends();
                data
            }
            Err(e) => {
                let backup = path.with_extension("json.bad");
                log::warn!("cache is damaged ({e}), moved to {}", backup.display());
                let _ = std::fs::rename(path, backup);
                Self::default()
            }
        }
    }

    /// Own messages that were still sending when the app closed will never
    /// get an answer; show them as failed so they can be retried.
    pub fn fail_interrupted_sends(&mut self) {
        for chat in self.chats.values_mut() {
            for m in chat.msgs.iter_mut().filter(|m| m.pending()) {
                m.failed = true;
                self.pending.push(Op::Upsert(chat.id.clone(), Box::new(m.clone())));
            }
        }
    }

    /// Changes a message kept in memory and queues it for writing. Returns
    /// false when the message is not (or no longer) in memory.
    pub fn update_msg(&mut self, chat: &str, id: &str, change: impl FnOnce(&mut Msg)) -> bool {
        let Some(m) = self.chats.get_mut(chat).and_then(|c| c.msg_mut(id)) else { return false };
        change(m);
        self.touch_msg(chat, id);
        true
    }

    /// Sets `who`'s reaction (empty `emoji` removes it).
    pub fn react(&mut self, chat: &str, id: &str, who: &str, emoji: &str) -> bool {
        self.update_msg(chat, id, |m| {
            m.reactions.retain(|r| r.who != who);
            if !emoji.is_empty() {
                m.reactions.push(Reaction { who: who.to_string(), emoji: emoji.to_string() });
            }
        })
    }

    /// The sender deleted the message for everyone.
    pub fn revoke(&mut self, chat: &str, id: &str) -> bool {
        self.update_msg(chat, id, |m| {
            m.deleted = true;
            m.text.clear();
            m.media = None;
            m.reactions.clear();
            m.quote = None;
        })
    }

    pub fn edit(&mut self, chat: &str, id: &str, text: &str) -> bool {
        self.update_msg(chat, id, |m| {
            m.text = text.to_string();
            m.edited = true;
        })
    }

    /// Records a delivery or read receipt for own messages; never goes back.
    pub fn ack(&mut self, chat: &str, ids: &[String], level: u8) -> bool {
        let mut any = false;
        for id in ids {
            let raise = self
                .chats
                .get(chat)
                .and_then(|c| c.msgs.iter().rev().find(|m| &m.id == id))
                .is_some_and(|m| m.from_me && m.ack < level);
            if raise {
                any |= self.update_msg(chat, id, |m| m.ack = level);
            }
        }
        any
    }

    /// Removes a message here and on disk.
    pub fn remove_msg(&mut self, chat: &str, id: &str) -> bool {
        let Some(c) = self.chats.get_mut(chat) else { return false };
        let before = c.msgs.len();
        c.msgs.retain(|m| m.id != id);
        self.pending.push(Op::Delete(chat.to_string(), id.to_string()));
        c.msgs.len() != before
    }

    /// Queues the current state of a changed message for writing.
    pub fn touch_msg(&mut self, chat: &str, id: &str) {
        if let Some(m) = self.chats.get(chat).and_then(|c| c.msgs.iter().rev().find(|m| m.id == id)) {
            self.pending.push(Op::Upsert(chat.to_string(), Box::new(m.clone())));
        }
    }

    /// Key of the chat with `jid`: for a person known by both, the phone
    /// number, so they get one chat however a message is addressed.
    pub fn chat_id(&self, jid: &str) -> String {
        if jid.ends_with("@lid") { self.resolve(jid).to_string() } else { jid.to_string() }
    }

    /// Folds each chat kept under a LID whose phone number is now known
    /// into the chat under that number. Returns the (old, new) ids.
    pub fn merge_lid_chats(&mut self) -> Vec<(String, String)> {
        let moves: Vec<(String, String)> = self
            .chats
            .keys()
            .filter(|id| id.ends_with("@lid"))
            .filter_map(|id| self.lid_to_pn.get(id).map(|pn| (id.clone(), pn.clone())))
            .filter(|(lid, pn)| lid != pn)
            .collect();
        for (lid, pn) in &moves {
            let Some(old) = self.chats.remove(lid) else { continue };
            self.pending.push(Op::MoveChat(lid.clone(), pn.clone()));
            let chat = self.chat_mut(pn);
            for m in old.msgs {
                if !chat.msgs.iter().any(|k| k.id == m.id) {
                    let pos = chat.msgs.partition_point(|k| k.ts <= m.ts);
                    chat.msgs.insert(pos, m);
                }
            }
            if chat.msgs.len() > MAX_MESSAGES_PER_CHAT {
                let extra = chat.msgs.len() - MAX_MESSAGES_PER_CHAT;
                chat.msgs.drain(..extra);
            }
            chat.last_ts = chat.last_ts.max(old.last_ts);
            chat.unread += old.unread;
            chat.name = chat.name.take().or(old.name);
            chat.pic_id = chat.pic_id.take().or(old.pic_id);
            chat.pinned = chat.pinned.max(old.pinned);
            chat.muted_until = chat.muted_until.max(old.muted_until);
        }
        moves
    }

    /// Phone-number form of `jid` when it is a known LID, else `jid` itself.
    pub fn resolve<'a>(&'a self, jid: &'a str) -> &'a str {
        self.lid_to_pn.get(jid).map_or(jid, String::as_str)
    }

    /// Name to show for a group member or contact: a known name, the phone
    /// number, or for an unknown LID a short tag that does not look like a
    /// phone number.
    pub fn person_name(&self, jid: &str) -> String {
        if let Some(n) = self.saved_name(jid) {
            return n.to_string();
        }
        let jid = self.resolve(jid);
        if let Some(n) = self.names.get(jid).filter(|n| !n.trim().is_empty()) {
            return n.clone();
        }
        let user = jid.split(['@', ':']).next().unwrap_or("");
        if jid.ends_with("@lid") {
            let tail = &user[user.len().saturating_sub(4)..];
            format!("Kişi #{tail}")
        } else {
            format!("+{user}")
        }
    }

    /// Name saved in the address book for `jid` (phone number or LID).
    pub fn saved_name(&self, jid: &str) -> Option<&str> {
        self.contacts.get(self.resolve(jid)).map(String::as_str).filter(|n| !n.trim().is_empty())
    }

    /// Name to show above a message: the saved name of its sender when
    /// there is one, else the name known when it arrived. Messages cached
    /// before senders were recorded still find a saved name by number.
    pub fn sender_label<'a>(&'a self, m: &'a Msg) -> &'a str {
        if m.from_me {
            return &m.sender;
        }
        let saved = if m.sender_id.is_empty() {
            m.sender
                .strip_prefix('+')
                .filter(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()))
                .and_then(|d| self.contacts.get(&format!("{d}@s.whatsapp.net")))
                .map(String::as_str)
        } else {
            self.saved_name(&m.sender_id)
        };
        saved.unwrap_or(&m.sender)
    }

    /// Records a contact saved in (or, with `name` `None`, removed from) the
    /// address book and renames its chats.
    pub fn set_contact(&mut self, pn: &str, lid: Option<&str>, name: Option<String>) {
        if let Some(lid) = lid.filter(|l| !l.is_empty() && *l != pn) {
            self.lid_to_pn.insert(lid.to_string(), pn.to_string());
        }
        match &name {
            Some(n) => self.contacts.insert(pn.to_string(), n.clone()),
            None => self.contacts.remove(pn),
        };
        let shown = name.or_else(|| self.names.get(pn).cloned());
        for id in [Some(pn), lid].into_iter().flatten() {
            if let Some(chat) = self.chats.get_mut(id) {
                chat.name = shown.clone();
            }
        }
    }

    /// Name of the community `chat` belongs to, if any.
    pub fn community_name(&self, chat: &Chat) -> Option<String> {
        let parent = chat.parent.as_deref()?;
        let name = self
            .chats
            .get(parent)
            .and_then(|c| c.name.clone())
            .or_else(|| self.names.get(parent).cloned())
            .filter(|n| !n.trim().is_empty())
            // An announcement group is named after its community.
            .or_else(|| {
                self.chats
                    .values()
                    .find(|c| c.kind == GroupKind::Announcement && c.parent.as_deref() == Some(parent))
                    .and_then(|c| c.name.clone())
            });
        Some(name.unwrap_or_else(|| "Topluluk".to_string()))
    }

    pub fn chat_mut(&mut self, id: &str) -> &mut Chat {
        let name = self.contacts.get(id).or_else(|| self.names.get(id)).cloned();
        self.chats.entry(id.to_string()).or_insert_with(|| Chat {
            id: id.to_string(),
            name,
            ..Default::default()
        })
    }

    /// Adds a message in timestamp order unless a message with the same id
    /// is already there. Returns whether it was new and kept.
    pub fn add_msg(&mut self, chat_id: &str, msg: Msg) -> bool {
        if self.chats.get(chat_id).is_some_and(|c| c.msgs.iter().any(|m| m.id == msg.id)) {
            return false;
        }
        // Kept on disk even when it is too old to stay in memory.
        self.pending.push(Op::Upsert(chat_id.to_string(), Box::new(msg.clone())));
        let chat = self.chat_mut(chat_id);
        chat.last_ts = chat.last_ts.max(msg.ts);
        // After any message with the same timestamp, so arrival order is kept.
        let pos = chat.msgs.partition_point(|m| m.ts <= msg.ts);
        chat.msgs.insert(pos, msg);
        if chat.msgs.len() > MAX_MESSAGES_PER_CHAT {
            let extra = chat.msgs.len() - MAX_MESSAGES_PER_CHAT;
            chat.msgs.drain(..extra);
            // An old message that arrives when the chat is full is dropped
            // straight away.
            return pos >= extra;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(id: &str, ts: i64) -> Msg {
        Msg {
            id: id.into(),
            from_me: false,
            sender: "A".into(),
            text: format!("text {id}"),
            ts,
            ..Default::default()
        }
    }

    fn ids(data: &Data, chat: &str) -> Vec<String> {
        data.chats[chat].msgs.iter().map(|m| m.id.clone()).collect()
    }

    #[test]
    fn keeps_messages_sorted_by_time() {
        let mut d = Data::default();
        assert!(d.add_msg("c", msg("b", 20)));
        assert!(d.add_msg("c", msg("c", 30)));
        assert!(d.add_msg("c", msg("a", 10)));
        assert!(d.add_msg("c", msg("b2", 20)));
        assert_eq!(ids(&d, "c"), ["a", "b", "b2", "c"]);
        assert_eq!(d.chats["c"].last_ts, 30);
    }

    #[test]
    fn ignores_duplicates_anywhere_in_the_chat() {
        let mut d = Data::default();
        d.add_msg("c", msg("old", 1));
        for i in 0..300 {
            d.add_msg("c", msg(&i.to_string(), 10 + i));
        }
        assert!(!d.add_msg("c", msg("old", 1)));
        assert_eq!(d.chats["c"].msgs.len(), 301);
    }

    #[test]
    fn trims_oldest_messages() {
        let mut d = Data::default();
        let max = MAX_MESSAGES_PER_CHAT as i64;
        for i in 0..max + 5 {
            d.add_msg("c", msg(&i.to_string(), 100 + i));
        }
        let msgs = &d.chats["c"].msgs;
        assert_eq!(msgs.len(), MAX_MESSAGES_PER_CHAT);
        assert_eq!(msgs[0].id, "5");
        // Older than everything kept: not stored, not reported as new.
        assert!(!d.add_msg("c", msg("ancient", 1)));
        assert_eq!(d.chats["c"].msgs[0].id, "5");
    }

    #[test]
    fn new_chat_takes_known_name() {
        let mut d = Data::default();
        d.names.insert("1@s.whatsapp.net".into(), "Ayşe".into());
        assert_eq!(d.chat_mut("1@s.whatsapp.net").display_name(), "Ayşe");
    }

    #[test]
    fn display_name_fallbacks() {
        let chat = |id: &str, name: Option<&str>| Chat {
            id: id.into(),
            name: name.map(Into::into),
            ..Default::default()
        };
        assert_eq!(chat("905@s.whatsapp.net", None).display_name(), "+905");
        assert_eq!(chat("905@s.whatsapp.net", Some("  ")).display_name(), "+905");
        assert_eq!(chat("123@g.us", None).display_name(), "Grup");
        assert_eq!(chat("777@lid", None).display_name(), "777");
        assert_eq!(chat("123@g.us", Some("Halı saha")).display_name(), "Halı saha");
        assert_eq!(chat("123@g.us", None).phone(), None);
    }

    #[test]
    fn community_structure() {
        let mut d = Data::default();
        let parent = d.chat_mut("100@g.us");
        parent.kind = GroupKind::Community;
        parent.last_ts = 5;
        let ann = d.chat_mut("101@g.us");
        ann.kind = GroupKind::Announcement;
        ann.parent = Some("100@g.us".into());
        ann.name = Some("GDGoC DEÜ".into());
        let sub = d.chat_mut("102@g.us");
        sub.kind = GroupKind::Subgroup;
        sub.parent = Some("100@g.us".into());
        sub.name = Some("Genel".into());
        sub.last_ts = 5;

        assert!(!d.chats["100@g.us"].visible());
        assert!(d.chats["102@g.us"].visible());
        assert_eq!(d.chats["101@g.us"].display_name(), "Duyurular");
        // Parent has no name yet: taken from the announcement group.
        assert_eq!(d.community_name(&d.chats["102@g.us"]).as_deref(), Some("GDGoC DEÜ"));
        d.chat_mut("100@g.us").name = Some("GDGoC DEÜ | Core Team".into());
        assert_eq!(d.community_name(&d.chats["102@g.us"]).as_deref(), Some("GDGoC DEÜ | Core Team"));
        assert_eq!(d.community_name(&d.chats["100@g.us"]), None);
    }

    #[test]
    fn mute_end_units() {
        assert_eq!(mute_end(None), MUTED_FOREVER);
        assert_eq!(mute_end(Some(-1)), MUTED_FOREVER);
        assert_eq!(mute_end(Some(1_780_000_000_000)), 1_780_000_000);
        assert_eq!(mute_end(Some(1_780_000_000)), 1_780_000_000);
    }

    #[test]
    fn mute_states() {
        let mut c = Chat::default();
        assert!(!c.muted(100));
        c.muted_until = 200;
        assert!(c.muted(100));
        assert!(!c.muted(300));
        c.muted_until = MUTED_FOREVER;
        assert!(c.muted(i64::MAX));
    }

    #[test]
    fn person_names_prefer_known_names_and_hide_lids() {
        let mut d = Data::default();
        d.lid_to_pn.insert("777123@lid".into(), "905551112233@s.whatsapp.net".into());
        d.names.insert("905551112233@s.whatsapp.net".into(), "Ayşe".into());
        assert_eq!(d.person_name("777123@lid"), "Ayşe");
        assert_eq!(d.person_name("905551112233@s.whatsapp.net"), "Ayşe");
        assert_eq!(d.person_name("905000000000:3@s.whatsapp.net"), "+905000000000");
        assert_eq!(d.person_name("98765432@lid"), "Kişi #5432");
    }

    #[test]
    fn reactions_edits_deletes_and_receipts() {
        let mut d = Data::default();
        d.add_msg("c", msg("a", 1));
        let mut own = msg("b", 2);
        own.from_me = true;
        d.add_msg("c", own);
        d.pending.clear();

        assert!(d.react("c", "a", "1@lid", "👍"));
        assert!(d.react("c", "a", "", "❤️"));
        assert!(d.react("c", "a", "1@lid", "😂"), "a new reaction replaces the old one");
        let emojis: Vec<&str> = d.chats["c"].msgs[0].reactions.iter().map(|r| r.emoji.as_str()).collect();
        assert_eq!(emojis, ["❤️", "😂"]);
        assert!(d.react("c", "a", "", ""));
        assert_eq!(d.chats["c"].msgs[0].reactions.len(), 1);
        assert!(!d.react("c", "missing", "", "👍"));

        assert!(d.edit("c", "b", "düzeltildi"));
        assert!(d.chats["c"].msgs[1].edited);

        assert!(d.ack("c", &["b".into(), "a".into()], ACK_READ));
        assert!(!d.ack("c", &["b".into()], ACK_DELIVERED), "a late delivery receipt does not undo read");
        assert_eq!(d.chats["c"].msgs[1].ack, ACK_READ);
        assert_eq!(d.chats["c"].msgs[0].ack, 0, "only own messages get receipts");

        assert!(d.revoke("c", "a"));
        let a = &d.chats["c"].msgs[0];
        assert!(a.deleted && a.text.is_empty() && a.reactions.is_empty());
        assert_eq!(a.summary(), DELETED_TEXT);

        assert!(d.remove_msg("c", "b"));
        assert_eq!(ids(&d, "c"), ["a"]);
        assert!(d.pending.contains(&Op::Delete("c".into(), "b".into())));
    }

    #[test]
    fn media_round_trips_and_summarises() {
        let m = Msg {
            text: "tatil".into(),
            media: Some(Media {
                kind: MediaKind::Image,
                remote: Some(Remote { media_key: vec![0, 15, 255], ..Default::default() }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let json = serde_json::to_string(&m).unwrap();
        assert!(json.contains("\"000fff\""));
        assert_eq!(serde_json::from_str::<Msg>(&json).unwrap(), m);
        assert_eq!(m.summary(), "📷 Fotoğraf tatil");
        let doc = Msg {
            media: Some(Media {
                kind: MediaKind::Document,
                file_name: Some("rapor.pdf".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(doc.summary(), "📄 rapor.pdf");
    }

    #[test]
    fn saved_contacts_win_over_push_names() {
        let mut d = Data::default();
        let pn = "905551112233@s.whatsapp.net";
        d.names.insert(pn.into(), "ayse_99".into());
        d.chat_mut(pn).name = Some("ayse_99".into());
        d.set_contact(pn, Some("777123@lid"), Some("Ayşe Abla".into()));
        assert_eq!(d.chats[pn].display_name(), "Ayşe Abla");
        assert_eq!(d.person_name("777123@lid"), "Ayşe Abla");
        // New chats start with the saved name.
        d.set_contact("905000000001@s.whatsapp.net", None, Some("Mert".into()));
        assert_eq!(d.chat_mut("905000000001@s.whatsapp.net").display_name(), "Mert");
        // Messages show the saved name, also old ones cached by number.
        let by_id = Msg { sender: "ayse_99".into(), sender_id: "777123@lid".into(), ..Default::default() };
        let by_number = Msg { sender: "+905551112233".into(), ..Default::default() };
        assert_eq!(d.sender_label(&by_id), "Ayşe Abla");
        assert_eq!(d.sender_label(&by_number), "Ayşe Abla");
        // Removed from the address book: back to the push name.
        d.set_contact(pn, None, None);
        assert_eq!(d.chats[pn].display_name(), "ayse_99");
        assert_eq!(d.sender_label(&by_id), "ayse_99");
    }

    #[test]
    fn old_cache_files_still_load() {
        let json = r#"{"chats":{"1@g.us":{"id":"1@g.us","name":null,"msgs":[],"unread":2,"last_ts":9}}}"#;
        let d: Data = serde_json::from_str(json).unwrap();
        let c = &d.chats["1@g.us"];
        assert_eq!((c.kind, c.unread, c.muted_until), (GroupKind::Plain, 2, 0));
    }

    #[test]
    fn pending_only_for_own_unconfirmed_messages() {
        let mut m = msg("local-1", 1);
        assert!(!m.pending());
        m.from_me = true;
        assert!(m.pending());
        m.failed = true;
        assert!(!m.pending());
        m.failed = false;
        m.id = "3EB0ABC".into();
        assert!(!m.pending());
    }

    #[test]
    fn old_json_cache_loads_and_damaged_one_is_kept_aside() {
        let dir = std::env::temp_dir().join(format!("hafif-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("chats.json");

        let json = r#"{"chats":{"c":{"id":"c","name":null,"msgs":[
            {"id":"a","from_me":false,"sender":"A","text":"x","ts":1},
            {"id":"local-9","from_me":true,"sender":"Sen","text":"y","ts":2}],"unread":0,"last_ts":2}}}"#;
        std::fs::write(&path, json).unwrap();
        let loaded = Data::load_json(&path);
        assert_eq!(ids(&loaded, "c"), ["a", "local-9"]);
        // A send that never finished comes back as failed, and is queued
        // for writing.
        assert!(loaded.chats["c"].msgs[1].failed);
        assert_eq!(loaded.pending.len(), 1);

        // A damaged file is moved aside, not silently replaced.
        std::fs::write(&path, b"{not json").unwrap();
        assert!(Data::load_json(&path).chats.is_empty());
        assert!(!path.exists());
        assert!(path.with_extension("json.bad").exists());

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn new_messages_are_queued_for_disk_even_when_too_old_for_memory() {
        let mut d = Data::default();
        let max = MAX_MESSAGES_PER_CHAT as i64;
        for i in 0..max {
            d.add_msg("c", msg(&i.to_string(), 100 + i));
        }
        d.pending.clear();
        assert!(!d.add_msg("c", msg("old", 1)));
        assert_eq!(d.pending.len(), 1);
        // A duplicate is not queued again.
        assert!(!d.add_msg("c", msg("5", 105)));
        assert_eq!(d.pending.len(), 1);
    }
}
