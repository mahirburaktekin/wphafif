//! Local chat cache. WhatsApp only sends history once (right after linking),
//! so every message we see is kept: the recent ones here in memory, all of
//! them on disk (see [`crate::db`]).
//!
//! Everything in this module is plain data plus pure functions, so the
//! behaviour of receipts, deletes, edits, pins and so on is unit tested
//! without a network connection.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use serde::{Deserialize, Serialize};

/// Messages kept in memory per chat. Older ones stay only on disk.
pub const MAX_MESSAGES_PER_CHAT: usize = 400;
/// Messages per chat read at start. A chat gets up to
/// `MAX_MESSAGES_PER_CHAT` once it is opened; the rest only need their
/// newest messages for the list, notifications and the assistant.
pub const STARTUP_MESSAGES_PER_CHAT: usize = 40;

/// Delivery state of an own message. Values only ever go up.
pub const ACK_PENDING: u8 = 0;
pub const ACK_SENT: u8 = 1;
pub const ACK_DELIVERED: u8 = 2;
pub const ACK_READ: u8 = 3;

fn ack_sent() -> u8 {
    ACK_SENT
}

fn yes() -> bool {
    true
}

fn is_zero_u32(n: &u32) -> bool {
    *n == 0
}

fn is_zero_u64(n: &u64) -> bool {
    *n == 0
}

fn is_zero_i64(n: &i64) -> bool {
    *n == 0
}

/// "24 saat", "7 gün", "90 gün" or "" for off.
pub fn ephemeral_label(secs: u32) -> String {
    match secs {
        0 => String::new(),
        s if s % 86_400 == 0 && s >= 2 * 86_400 => format!("{} gün", s / 86_400),
        s if s % 3600 == 0 => format!("{} saat", s / 3600),
        s => format!("{} dk", s.div_ceil(60)),
    }
}

fn is_zero_u8(n: &u8) -> bool {
    *n == 0
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Reaction {
    /// JID of whoever reacted ("" for us).
    pub by: String,
    pub emoji: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Quote {
    pub id: String,
    pub sender: String,
    pub text: String,
}

/// A poll and everyone's latest vote on it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Poll {
    pub options: Vec<String>,
    /// How many options one person may pick; 0 means any number.
    #[serde(default)]
    pub selectable: u32,
    /// The poll message's secret, which votes are encrypted with.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub secret: Vec<u8>,
    /// JID of whoever created the poll.
    #[serde(default)]
    pub creator: String,
    /// Each voter's current choice by JID ("" for us).
    #[serde(default)]
    pub votes: BTreeMap<String, Vec<String>>,
}

/// One option of a poll as the bubble shows it.
#[derive(Clone, Debug, PartialEq)]
pub struct PollTally {
    pub name: String,
    pub voters: Vec<String>,
    pub mine: bool,
}

impl Poll {
    pub fn multi(&self) -> bool {
        self.selectable != 1
    }

    pub fn mine(&self) -> &[String] {
        self.votes.get("").map(Vec::as_slice).unwrap_or(&[])
    }

    /// Number of people who voted.
    pub fn voters(&self) -> usize {
        self.votes.values().filter(|v| !v.is_empty()).count()
    }

    /// Per option: who picked it (JIDs, "" for us) and whether we did.
    pub fn tally(&self) -> Vec<PollTally> {
        self.options
            .iter()
            .map(|o| PollTally {
                name: o.clone(),
                voters: self.votes.iter().filter(|(_, v)| v.contains(o)).map(|(k, _)| k.clone()).collect(),
                mine: self.mine().contains(o),
            })
            .collect()
    }

    /// Our choice after clicking an option: toggles it in multi-choice polls,
    /// replaces (or clears) the choice in single-choice ones.
    pub fn toggled(&self, option: &str) -> Vec<String> {
        let mine = self.mine();
        let picked = mine.iter().any(|o| o == option);
        if !self.multi() {
            return if picked { Vec::new() } else { vec![option.to_string()] };
        }
        let mut next: Vec<String> = mine.iter().filter(|o| *o != option).cloned().collect();
        if !picked {
            next.push(option.to_string());
        }
        // Keep the poll's order.
        next.sort_by_key(|o| self.options.iter().position(|x| x == o));
        if self.selectable > 1 && next.len() > self.selectable as usize {
            return mine.to_vec();
        }
        next
    }
}

/// A link preview, a location or a contact card shown under the text.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Card {
    /// "link", "location" or "contact".
    pub kind: String,
    #[serde(default)]
    pub title: String,
    /// Link description, address, or the contact's phone number.
    #[serde(default)]
    pub body: String,
    /// What a click opens: the link, or the location on a map.
    #[serde(default)]
    pub url: String,
    /// Contact cards: WhatsApp JID of the person, when the card has one.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub jid: String,
    /// Contact cards holding several people: how many more.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub more: u32,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Msg {
    pub id: String,
    pub from_me: bool,
    pub sender: String,
    pub text: String,
    pub ts: i64,
    /// JID of the sender in group chats, used to show saved contact names.
    #[serde(default)]
    pub sender_id: String,
    /// Own message the server did not accept.
    #[serde(default)]
    pub failed: bool,
    /// Own messages: one of the `ACK_*` values.
    #[serde(default = "ack_sent")]
    pub ack: u8,
    /// Incoming messages: whether we already sent a read receipt.
    #[serde(default = "yes")]
    pub seen: bool,
    /// Deleted for everyone by its sender (or a group admin).
    #[serde(default)]
    pub deleted: bool,
    #[serde(default)]
    pub edited: bool,
    #[serde(default)]
    pub pinned: bool,
    /// Starred (synced with the phone); also kept in the `stars` table.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub starred: bool,
    #[serde(default)]
    pub reactions: Vec<Reaction>,
    #[serde(default)]
    pub quote: Option<Quote>,
    /// "image", "video", "audio", "document", "sticker" or "" for text.
    #[serde(default)]
    pub media: String,
    /// A small preview picture was saved next to the cache.
    #[serde(default)]
    pub has_thumb: bool,
    /// Voice note ("push to talk") rather than an audio file.
    #[serde(default)]
    pub voice: bool,
    /// Length of audio in seconds.
    #[serde(default)]
    pub seconds: u32,
    /// WhatsApp waveform: 64 values from 0 to 100.
    #[serde(default)]
    pub waveform: Vec<u8>,
    /// Text of a voice note, once transcribed.
    #[serde(default)]
    pub transcript: String,
    /// Translation of the text, and the language it came from.
    #[serde(default)]
    pub translation: String,
    #[serde(default)]
    pub translated_from: String,
    /// Media details WhatsApp sends along: mimetype, document name, size in
    /// bytes, picture size in pixels.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub mime: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub file_name: String,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub size: u64,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub width: u32,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub height: u32,
    /// Downloaded file and screen-sized preview, for caches of older versions
    /// that kept them somewhere else; new ones are found by message id (see
    /// `crate::media`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub file: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub preview: String,
    /// Forwarded to us: WhatsApp's forwarding score (how many times it was
    /// passed on), at least 1; 0 when it was written by its sender.
    #[serde(default, skip_serializing_if = "is_zero_u8")]
    pub forwarded: u8,
    /// People mentioned with "@" (JIDs); the text holds their numbers.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mentions: Vec<String>,
    /// Sticker that comes with a sound.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub sticker_sound: bool,
    /// Disappearing message: when it goes away (unix seconds), 0 for never.
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub expires: i64,
    /// Link preview, location or contact card.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub card: Option<Box<Card>>,
    /// Options and votes of a poll.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub poll: Option<Box<Poll>>,
    /// Work in progress on this message ("Yazıya dökülüyor…"); not saved.
    #[serde(skip)]
    pub busy: String,
    /// Its file is being downloaded right now; not saved.
    #[serde(skip)]
    pub loading: bool,
}

impl Msg {
    /// Own message still on its way to the server.
    pub fn pending(&self) -> bool {
        self.from_me && !self.failed && (self.ack == ACK_PENDING || self.id.starts_with("local-"))
    }

    /// Reactions grouped as "👍 2  ❤️" for display.
    pub fn reaction_summary(&self) -> String {
        let mut counts: Vec<(&str, usize)> = Vec::new();
        for r in &self.reactions {
            match counts.iter_mut().find(|(e, _)| *e == r.emoji) {
                Some((_, n)) => *n += 1,
                None => counts.push((&r.emoji, 1)),
            }
        }
        counts
            .iter()
            .map(|(e, n)| if *n > 1 { format!("{e} {n}") } else { (*e).to_string() })
            .collect::<Vec<_>>()
            .join("  ")
    }

    /// One line describing the message, for chat previews and quotes.
    pub fn preview(&self) -> String {
        if self.deleted {
            return "Bu mesaj silindi".into();
        }
        if self.voice {
            return format!("🎤 Sesli mesaj ({})", crate::voice::clock(self.seconds));
        }
        self.text.lines().next().unwrap_or("").to_string()
    }
}

/// Someone typing in a chat; never written to disk.
#[derive(Clone, Debug)]
pub struct Typing {
    pub who: String,
    pub until: i64,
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
    /// Name saved in the phone's address book; wins over the push name.
    #[serde(default)]
    pub contact_name: Option<String>,
    #[serde(default)]
    pub pinned: bool,
    /// Unix seconds until which the chat is muted; `i64::MAX` is "always".
    #[serde(default)]
    pub muted_until: i64,
    /// Only admins may write here and we are not one.
    #[serde(default)]
    pub read_only: bool,
    #[serde(default)]
    pub archived: bool,
    /// JID of the community this group belongs to.
    #[serde(default)]
    pub community: Option<String>,
    /// This group is the community's announcement group.
    #[serde(default)]
    pub announcement: bool,
    /// Incoming messages are translated as they arrive.
    #[serde(default)]
    pub auto_translate: bool,
    /// An unread message here mentions the user.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub mentioned: bool,
    /// Stealth mode for this chat only: no read receipts, no "typing…".
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stealth: bool,
    /// Disappearing messages timer in seconds, 0 when off.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub ephemeral: u32,
    /// Ids of the phone's chat lists (labels) this chat is in.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub labels: Vec<String>,
    #[serde(skip)]
    pub typing: Option<Typing>,
}

impl Chat {
    pub fn is_group(&self) -> bool {
        self.id.ends_with("@g.us")
    }

    pub fn is_muted(&self, now: i64) -> bool {
        self.muted_until > now
    }

    pub fn display_name(&self) -> String {
        let saved = if self.is_group() { None } else { self.contact_name.as_deref() };
        if let Some(n) = saved.or(self.name.as_deref()).filter(|n| !n.trim().is_empty()) {
            return n.to_string();
        }
        let user = self.id.split('@').next().unwrap_or(&self.id);
        if self.id.ends_with("@s.whatsapp.net") {
            format!("+{user}")
        } else if self.is_group() {
            "Grup".to_string()
        } else {
            user.to_string()
        }
    }

    pub fn typing_now(&self, now: i64) -> Option<&str> {
        self.typing.as_ref().filter(|t| t.until > now).map(|t| t.who.as_str())
    }

    fn find_mut(&mut self, id: &str) -> Option<&mut Msg> {
        self.msgs.iter_mut().rev().find(|m| m.id == id)
    }
}

/// One of the phone's chat lists (WhatsApp labels).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Label {
    pub id: String,
    pub name: String,
}

/// Which chats the list shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Filter {
    All,
    Unread,
    Groups,
    Communities,
    Archived,
}

impl Filter {
    pub fn parse(s: &str) -> Self {
        match s {
            "unread" => Self::Unread,
            "groups" => Self::Groups,
            "communities" => Self::Communities,
            "archived" => Self::Archived,
            _ => Self::All,
        }
    }

    fn accepts(self, c: &Chat) -> bool {
        match self {
            Self::All => !c.archived,
            Self::Unread => !c.archived && c.unread > 0,
            Self::Groups => !c.archived && c.is_group(),
            Self::Communities => !c.archived && c.community.is_some(),
            Self::Archived => c.archived,
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
pub struct Data {
    /// Stored apart on disk; see [`crate::db`].
    #[serde(default)]
    pub chats: HashMap<String, Chat>,
    /// The chat open on screen. [`Self::add_msg`] never trims it: the user
    /// may have scrolled far back, and dropping the rows on screen threw
    /// the view thousands of messages away. `trim_memory` shrinks it once
    /// another chat is open.
    #[serde(skip)]
    pub open: String,
    /// Push names learned from history sync and incoming messages, by JID.
    #[serde(default)]
    pub names: HashMap<String, String>,
    /// Address book names by JID (both phone-number and LID forms).
    #[serde(default)]
    pub contacts: HashMap<String, String>,
    /// Whether the address book was fetched once after linking.
    #[serde(default)]
    pub contacts_synced: bool,
    /// The address book sync came back complete (see `backend::sync_contacts`).
    #[serde(default)]
    pub contacts_complete: bool,
    /// Whether stars set before Hafif knew them were fetched once (#115).
    #[serde(default)]
    pub stars_synced: bool,
    /// Community names by community JID.
    #[serde(default)]
    pub communities: HashMap<String, String>,
    /// Communities opened in the list: their groups show under the header.
    /// The rest start closed, like in WhatsApp.
    #[serde(default)]
    pub open_communities: Vec<String>,
    /// Community JID by group JID, for groups whose chat does not exist yet.
    #[serde(default)]
    pub group_parent: HashMap<String, String>,
    /// Profile picture id by chat JID ("" when the chat has none).
    #[serde(default)]
    pub avatars: HashMap<String, String>,
    /// When each chat's picture was last asked for (unix seconds).
    #[serde(default)]
    pub avatar_checked: HashMap<String, i64>,
    /// Ids of messages whose sticker is on disk, newest first.
    #[serde(default)]
    pub stickers: Vec<String>,
    /// Stickers favourited on the phone ("fav-…" ids), newest first.
    #[serde(default)]
    pub favorite_stickers: Vec<String>,
    /// The phone's chat lists ("Listeler", labels), in the phone's order.
    #[serde(default)]
    pub labels: Vec<Label>,
    /// The phone's "Favoriler" list, chat ids in its order.
    #[serde(default)]
    pub favorite_chats: Vec<String>,
    /// Unsent text per chat, kept across restarts.
    #[serde(default)]
    pub drafts: HashMap<String, String>,
    /// Whether the favourites were asked for once after linking.
    #[serde(default)]
    pub stickers_synced: bool,
    /// Phone-number JID for each LID JID seen. WhatsApp addresses a person
    /// by either, so chats are kept under the phone number.
    #[serde(default)]
    pub lid_to_pn: HashMap<String, String>,
    /// The user's own JIDs (phone number and LID), for mentions.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub me: Vec<String>,
    /// Members of each group, as the group addresses them.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub members: HashMap<String, Vec<String>>,
    /// Chats (phone-number JIDs where known) the user blocked.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocked: Vec<String>,
    /// Privacy settings as WhatsApp has them: (what, who), in Turkish.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub privacy: Vec<(String, String)>,
    /// Removals and moves not yet written to disk.
    #[serde(skip)]
    pub disk_ops: Vec<DiskOp>,
    /// Messages pushed out of memory by newer ones, to be written to disk
    /// in case they never were.
    #[serde(skip)]
    pub spill: Vec<(String, Msg)>,
    /// Server ids of own messages deleted for everyone while still being
    /// sent, by their local id: the revoke waits for the id to go out.
    #[serde(skip)]
    pub revoked_while_sending: HashMap<String, String>,
}

/// A change to the cache on disk that the next save cannot see by comparing
/// memory with what it wrote before.
#[derive(Clone, Debug, PartialEq)]
pub enum DiskOp {
    DeleteMsg {
        chat: String,
        id: String,
    },
    DeleteChat(String),
    /// Every message of `from` now belongs to `to`.
    MoveChat {
        from: String,
        to: String,
    },
}

impl Data {
    pub fn load(path: &Path) -> Self {
        std::fs::read(path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    /// The JSON cache of older versions; only tests still write one.
    #[cfg(test)]
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec(self)?)?;
        std::fs::rename(tmp, path)
    }

    pub fn chat_mut(&mut self, id: &str) -> &mut Chat {
        let names = &self.names;
        let contacts = &self.contacts;
        let parent = self.group_parent.get(id).cloned();
        self.chats.entry(id.to_string()).or_insert_with(|| Chat {
            id: id.to_string(),
            name: names.get(id).cloned(),
            contact_name: contacts.get(id).cloned(),
            community: parent,
            ..Default::default()
        })
    }

    /// Saves an address book name under every JID the contact is known by.
    pub fn set_contact(&mut self, jids: &[String], name: &str) {
        for jid in jids.iter().filter(|j| !j.is_empty()) {
            self.contacts.insert(jid.clone(), name.to_string());
            if let Some(chat) = self.chats.get_mut(jid) {
                chat.contact_name = Some(name.to_string());
            }
        }
    }

    /// Records that `lid` is the same person as the phone-number JID `pn`.
    /// Returns whether this was new.
    pub fn learn_lid(&mut self, lid: &str, pn: &str) -> bool {
        if !lid.ends_with("@lid") || !pn.ends_with("@s.whatsapp.net") {
            return false;
        }
        if self.lid_to_pn.get(lid).is_some_and(|p| p == pn) {
            return false;
        }
        self.lid_to_pn.insert(lid.to_string(), pn.to_string());
        // A saved name known under one form is valid for the other too.
        if let Some(name) = self.contacts.get(pn).or_else(|| self.contacts.get(lid)).cloned() {
            self.set_contact(&[lid.to_string(), pn.to_string()], &name);
        }
        true
    }

    /// LID form of a phone-number `jid` when it is known, else `jid` itself.
    pub fn lid_of(&self, jid: &str) -> String {
        if !jid.ends_with("@s.whatsapp.net") {
            return jid.to_string();
        }
        self.lid_to_pn.iter().find(|(_, pn)| pn.as_str() == jid).map_or_else(|| jid.to_string(), |(lid, _)| lid.clone())
    }

    /// Phone-number form of `jid` when it is a known LID, else `jid` itself.
    pub fn resolve<'a>(&'a self, jid: &'a str) -> &'a str {
        self.lid_to_pn.get(jid).map_or(jid, String::as_str)
    }

    /// Key of the chat with `jid`: for a person known by both, the phone
    /// number, so they get one chat however a message is addressed.
    pub fn chat_id(&self, jid: &str) -> String {
        self.resolve(jid).to_string()
    }

    /// Folds each chat kept under a LID whose phone number is now known into
    /// the chat under that number. Returns the (old, new) ids.
    pub fn merge_lid_chats(&mut self) -> Vec<(String, String)> {
        let mut moves: Vec<(String, String)> = self
            .chats
            .keys()
            .filter_map(|id| self.lid_to_pn.get(id).map(|pn| (id.clone(), pn.clone())))
            .filter(|(lid, pn)| lid != pn)
            .collect();
        moves.sort();
        for (lid, pn) in &moves {
            let Some(old) = self.chats.remove(lid) else { continue };
            self.disk_ops.push(DiskOp::MoveChat { from: lid.clone(), to: pn.clone() });
            for (chat, _) in self.spill.iter_mut().filter(|(c, _)| c == lid) {
                chat.clone_from(pn);
            }
            let chat = self.chat_mut(pn);
            for m in old.msgs {
                if !chat.msgs.iter().any(|k| k.id == m.id) {
                    let pos = chat.msgs.partition_point(|k| k.ts <= m.ts);
                    chat.msgs.insert(pos, m);
                }
            }
            chat.last_ts = chat.last_ts.max(old.last_ts);
            chat.unread += old.unread;
            if chat.name.is_none() {
                chat.name = old.name;
            }
            if chat.contact_name.is_none() {
                chat.contact_name = old.contact_name;
            }
            chat.pinned |= old.pinned;
            chat.archived &= old.archived;
            chat.auto_translate |= old.auto_translate;
            chat.muted_until = chat.muted_until.max(old.muted_until);
            if chat.typing.is_none() {
                chat.typing = old.typing;
            }
            let extra = chat.msgs.len().saturating_sub(MAX_MESSAGES_PER_CHAT);
            let dropped: Vec<Msg> = chat.msgs.drain(..extra).collect();
            self.spill.extend(dropped.into_iter().map(|m| (pn.clone(), m)));
            if let Some(pic) = self.avatars.remove(lid) {
                self.avatars.entry(pn.clone()).or_insert(pic);
            }
            self.avatar_checked.remove(lid);
        }
        moves
    }

    /// Records that `group` belongs to `community` (named `community_name`
    /// when known).
    pub fn set_community(&mut self, group: &str, community: &str, announcement: bool) {
        self.group_parent.insert(group.to_string(), community.to_string());
        if let Some(chat) = self.chats.get_mut(group) {
            chat.community = Some(community.to_string());
            chat.announcement = announcement;
        }
    }

    pub fn community_name(&self, chat: &Chat) -> Option<&str> {
        chat.community.as_ref().and_then(|c| self.communities.get(c)).map(String::as_str)
    }

    /// Name to show for the sender of a group message.
    pub fn sender_name<'a>(&'a self, msg: &'a Msg) -> &'a str {
        if msg.from_me {
            return "Sen";
        }
        self.contacts
            .get(&msg.sender_id)
            .or_else(|| self.contacts.get(self.resolve(&msg.sender_id)))
            .map(String::as_str)
            .unwrap_or(&msg.sender)
    }

    /// Adds a message unless a message with the same id is already there.
    /// Returns whether it was new.
    pub fn add_msg(&mut self, chat_id: &str, mut msg: Msg) -> bool {
        let chat = self.chat_mut(chat_id);
        // What we write in a chat with a timer disappears like the rest.
        if msg.from_me && msg.expires == 0 && chat.ephemeral > 0 && msg.id.starts_with("local-") {
            msg.expires = msg.ts + chat.ephemeral as i64;
        }
        let out_of_order = chat.msgs.last().is_some_and(|l| l.ts > msg.ts);
        // New messages are checked against the newest; older ones (history
        // from the phone) against the whole chat, scrolled-back part too.
        let dup = if out_of_order {
            chat.msgs.iter().any(|m| m.id == msg.id)
        } else {
            chat.msgs.iter().rev().take(200).any(|m| m.id == msg.id)
        };
        if dup {
            return false;
        }
        chat.last_ts = chat.last_ts.max(msg.ts);
        chat.msgs.push(msg);
        if out_of_order {
            chat.msgs.sort_by_key(|m| m.ts);
        }
        if chat.msgs.len() > MAX_MESSAGES_PER_CHAT && chat_id != self.open {
            let chat = self.chats.get_mut(chat_id).expect("just added");
            let extra = chat.msgs.len() - MAX_MESSAGES_PER_CHAT;
            let dropped: Vec<Msg> = chat.msgs.drain(..extra).collect();
            self.spill.extend(dropped.into_iter().map(|m| (chat_id.to_string(), m)));
        }
        true
    }

    /// Keeps only the newest `keep` messages of `chat_id` in memory. The
    /// older ones go out through `spill`, which skips what is already on
    /// disk unchanged, and can be read back with `merge_older`. Returns how
    /// many were dropped.
    pub fn shrink(&mut self, chat_id: &str, keep: usize) -> usize {
        let Some(chat) = self.chats.get_mut(chat_id) else { return 0 };
        let extra = chat.msgs.len().saturating_sub(keep);
        if extra == 0 {
            return 0;
        }
        let dropped: Vec<Msg> = chat.msgs.drain(..extra).collect();
        self.spill.extend(dropped.into_iter().map(|m| (chat_id.to_string(), m)));
        extra
    }

    /// Puts messages read back from disk into the chat in time order,
    /// skipping any already in memory. Unlike [`Self::add_msg`] nothing is
    /// trimmed, so the user can scroll back. Returns how many were added.
    pub fn merge_older(&mut self, chat_id: &str, older: Vec<Msg>) -> usize {
        let Some(chat) = self.chats.get_mut(chat_id) else { return 0 };
        let mut added = 0;
        let now = chrono::Utc::now().timestamp();
        for m in older.into_iter().rev() {
            if chat.msgs.iter().any(|k| k.id == m.id) || (m.expires > 0 && m.expires <= now) {
                continue;
            }
            // Newest first, each before messages of the same second, so ties
            // keep the order they were read in.
            let pos = chat.msgs.partition_point(|k| k.ts < m.ts);
            chat.msgs.insert(pos, m);
            added += 1;
        }
        added
    }

    /// Own messages that were still sending when the app closed will never
    /// get an answer; show them as failed.
    pub fn fail_interrupted_sends(&mut self) {
        for m in self.chats.values_mut().flat_map(|c| c.msgs.iter_mut()) {
            if m.pending() {
                m.failed = true;
            }
        }
    }

    /// Id of the chat holding message `id`: `chat_id` itself or, like
    /// [`Self::msg_mut`], any other.
    fn chat_of(&self, chat_id: &str, id: &str) -> Option<String> {
        if self.chats.get(chat_id).is_some_and(|c| c.msgs.iter().any(|m| m.id == id)) {
            return Some(chat_id.to_string());
        }
        self.chats.values().find(|c| c.msgs.iter().any(|m| m.id == id)).map(|c| c.id.clone())
    }

    /// Finds a message by id, first in `chat_id`, then in every chat (a
    /// receipt or reaction may name the chat by its other JID form).
    pub fn msg_mut(&mut self, chat_id: &str, id: &str) -> Option<&mut Msg> {
        let in_chat = self.chats.get(chat_id).is_some_and(|c| c.msgs.iter().any(|m| m.id == id));
        if in_chat {
            return self.chats.get_mut(chat_id).and_then(|c| c.find_mut(id));
        }
        self.chats.values_mut().find_map(|c| c.find_mut(id))
    }

    /// Raises the delivery state of own messages. Returns whether anything
    /// changed.
    pub fn apply_receipt(&mut self, chat_id: &str, ids: &[String], ack: u8) -> bool {
        let mut changed = false;
        for id in ids {
            if let Some(m) = self.msg_mut(chat_id, id).filter(|m| m.from_me)
                && m.ack < ack {
                    m.ack = ack;
                    m.failed = false;
                    changed = true;
                }
        }
        changed
    }

    /// Replaces a local placeholder id with the server's id after sending.
    pub fn confirm_sent(&mut self, chat_id: &str, local_id: &str, server_id: &str) {
        let Some(chat) = self.chat_of(chat_id, local_id) else { return };
        if let Some(m) = self.chats.get_mut(&chat).and_then(|c| c.find_mut(local_id)) {
            m.id = server_id.to_string();
            m.ack = m.ack.max(ACK_SENT);
            if m.deleted {
                self.revoked_while_sending.insert(local_id.to_string(), server_id.to_string());
            }
        }
        if local_id != server_id {
            self.disk_ops.push(DiskOp::DeleteMsg { chat, id: local_id.to_string() });
        }
    }

    /// Sets the transcript of a voice note. Returns whether it was found.
    pub fn set_transcript(&mut self, chat_id: &str, id: &str, text: &str) -> bool {
        let Some(m) = self.msg_mut(chat_id, id).filter(|m| !m.deleted) else { return false };
        m.transcript = text.to_string();
        m.busy.clear();
        true
    }

    pub fn set_translation(&mut self, chat_id: &str, id: &str, text: &str, from: &str) -> bool {
        let Some(m) = self.msg_mut(chat_id, id).filter(|m| !m.deleted) else { return false };
        m.translation = text.to_string();
        m.translated_from = from.to_string();
        m.busy.clear();
        true
    }

    pub fn set_busy(&mut self, chat_id: &str, id: &str, what: &str) -> bool {
        let Some(m) = self.msg_mut(chat_id, id) else { return false };
        m.busy = what.to_string();
        true
    }

    /// Incoming text messages of a chat that have no translation yet, newest
    /// last, at most `limit`.
    pub fn untranslated(&self, chat_id: &str, limit: usize) -> Vec<String> {
        let Some(c) = self.chats.get(chat_id) else { return Vec::new() };
        let mut ids: Vec<String> = c
            .msgs
            .iter()
            .rev()
            .filter(|m| !m.from_me && !m.deleted && m.translation.is_empty() && m.media.is_empty())
            .filter(|m| crate::translate::worth_translating(&m.text))
            .take(limit)
            .map(|m| m.id.clone())
            .collect();
        ids.reverse();
        ids
    }

    pub fn mark_failed(&mut self, chat_id: &str, id: &str) {
        if let Some(m) = self.msg_mut(chat_id, id) {
            m.failed = true;
        }
    }

    /// "Delete for everyone": keeps a placeholder, like WhatsApp.
    pub fn revoke(&mut self, chat_id: &str, id: &str) -> bool {
        let Some(m) = self.msg_mut(chat_id, id) else { return false };
        m.deleted = true;
        m.text.clear();
        m.reactions.clear();
        m.quote = None;
        m.pinned = false;
        m.media.clear();
        m.has_thumb = false;
        m.voice = false;
        m.waveform.clear();
        m.transcript.clear();
        m.translation.clear();
        true
    }

    /// Puts back a message whose "delete for everyone" the server refused.
    pub fn restore(&mut self, chat_id: &str, original: Msg) -> bool {
        let Some(m) = self.msg_mut(chat_id, &original.id) else { return false };
        *m = original;
        true
    }

    /// "Delete for me": the message is gone from this device.
    pub fn delete_for_me(&mut self, chat_id: &str, id: &str) -> bool {
        let Some(chat) = self.chats.get_mut(chat_id) else { return false };
        let before = chat.msgs.len();
        chat.msgs.retain(|m| m.id != id);
        let removed = before != chat.msgs.len();
        self.disk_ops.push(DiskOp::DeleteMsg { chat: chat_id.to_string(), id: id.to_string() });
        removed
    }

    pub fn edit(&mut self, chat_id: &str, id: &str, text: &str) -> bool {
        match self.msg_mut(chat_id, id) {
            Some(m) if !m.deleted => {
                m.text = text.to_string();
                m.edited = true;
                m.translation.clear();
                true
            }
            _ => false,
        }
    }

    /// Sets or (with an empty emoji) removes `by`'s reaction.
    pub fn react(&mut self, chat_id: &str, id: &str, by: &str, emoji: &str) -> bool {
        let Some(m) = self.msg_mut(chat_id, id).filter(|m| !m.deleted) else { return false };
        m.reactions.retain(|r| r.by != by);
        if !emoji.is_empty() {
            m.reactions.push(Reaction { by: by.to_string(), emoji: emoji.to_string() });
        }
        true
    }

    pub fn pin_msg(&mut self, chat_id: &str, id: &str, pinned: bool) -> bool {
        match self.msg_mut(chat_id, id) {
            Some(m) if !m.deleted || !pinned => {
                m.pinned = pinned;
                true
            }
            _ => false,
        }
    }

    /// Stars or unstars a message in memory; false when it is not here.
    pub fn star_msg(&mut self, chat_id: &str, id: &str, starred: bool) -> bool {
        match self.msg_mut(chat_id, id) {
            Some(m) if m.starred != starred => {
                m.starred = starred;
                true
            }
            _ => false,
        }
    }

    /// Clears the unread state and returns the incoming messages that still
    /// need a read receipt, as (message id, sender JID) pairs.
    pub fn mark_read(&mut self, chat_id: &str) -> Vec<(String, String)> {
        let Some(chat) = self.chats.get_mut(chat_id) else { return Vec::new() };
        chat.unread = 0;
        chat.mentioned = false;
        chat.msgs
            .iter_mut()
            .filter(|m| !m.from_me && !m.seen)
            .map(|m| {
                m.seen = true;
                (m.id.clone(), m.sender_id.clone())
            })
            .collect()
    }

    pub fn is_blocked(&self, chat_id: &str) -> bool {
        self.blocked.iter().any(|b| b == chat_id)
    }

    /// Adds or removes a chat from the blocked list. Returns whether it
    /// changed.
    pub fn set_blocked(&mut self, chat_id: &str, blocked: bool) -> bool {
        match (blocked, self.is_blocked(chat_id)) {
            (true, false) => {
                self.blocked.push(chat_id.to_string());
                true
            }
            (false, true) => {
                self.blocked.retain(|b| b != chat_id);
                true
            }
            _ => false,
        }
    }

    pub fn delete_chat(&mut self, chat_id: &str) -> bool {
        self.disk_ops.push(DiskOp::DeleteChat(chat_id.to_string()));
        self.spill.retain(|(c, _)| c != chat_id);
        self.chats.remove(chat_id).is_some()
    }

    /// Chats for the list: pinned first, then newest first.
    /// Replaces the chat lists and who is in them with the phone's.
    /// `members` pairs a label id with a chat JID. Returns whether
    /// anything changed.
    pub fn set_labels(&mut self, labels: Vec<Label>, members: &[(String, String)]) -> bool {
        let mut by_chat: HashMap<String, Vec<String>> = HashMap::new();
        for (label, jid) in members {
            if labels.iter().any(|l| &l.id == label) {
                by_chat.entry(self.chat_id(jid)).or_default().push(label.clone());
            }
        }
        let mut changed = self.labels != labels;
        self.labels = labels;
        for c in self.chats.values_mut() {
            let mut now = by_chat.remove(&c.id).unwrap_or_default();
            now.sort();
            now.dedup();
            if c.labels != now {
                c.labels = now;
                changed = true;
            }
        }
        changed
    }

    /// The lists the rail offers: favourites first when there are any,
    /// then the phone's labels. Keys are "favorites" or the label id.
    pub fn chat_lists(&self) -> Vec<Label> {
        let fav = (!self.favorite_chats.is_empty()).then(|| Label { id: "favorites".into(), name: "Favoriler".into() });
        fav.into_iter().chain(self.labels.iter().cloned()).collect()
    }

    /// Whether a chat is in the list `key` (see [`Self::chat_lists`]).
    pub fn in_list(&self, key: &str, c: &Chat) -> bool {
        if key == "favorites" {
            self.favorite_chats.iter().any(|f| *f == c.id)
        } else {
            c.labels.iter().any(|l| l == key)
        }
    }

    /// Whether `id` is a community's own (parent) group. WhatsApp never
    /// lists it as a chat: the community's header stands for it, and
    /// listing it too showed the community twice.
    pub fn is_community_parent(&self, id: &str) -> bool {
        self.communities.contains_key(id) || self.group_parent.values().any(|p| p == id)
    }

    pub fn visible_chats(&self, filter: Filter, search: &str) -> Vec<&Chat> {
        let search = search.to_lowercase();
        let mut out: Vec<&Chat> = self
            .chats
            .values()
            .filter(|c| !c.msgs.is_empty() || c.last_ts > 0)
            .filter(|c| !self.is_community_parent(&c.id))
            .filter(|c| filter.accepts(c))
            .filter(|c| {
                search.is_empty()
                    || c.display_name().to_lowercase().contains(&search)
                    || self
                        .community_name(c)
                        .is_some_and(|n| n.to_lowercase().contains(&search))
            })
            .collect();
        out.sort_by(|a, b| b.pinned.cmp(&a.pinned).then(b.last_ts.cmp(&a.last_ts)).then(a.id.cmp(&b.id)));
        out
    }

    /// Removes disappearing messages whose time is up. Returns whether any
    /// went.
    pub fn expire(&mut self, now: i64) -> bool {
        let mut gone = Vec::new();
        for c in self.chats.values_mut() {
            let chat = c.id.clone();
            c.msgs.retain(|m| {
                let keep = m.expires == 0 || m.expires > now;
                if !keep {
                    gone.push((chat.clone(), m.id.clone()));
                }
                keep
            });
        }
        let any = !gone.is_empty();
        for (chat, id) in gone {
            self.disk_ops.push(DiskOp::DeleteMsg { chat, id });
        }
        any
    }

    /// Records someone's vote ("" for us); an empty choice takes it back.
    /// Voters known by LID and by phone number count once.
    pub fn set_vote(&mut self, chat_id: &str, poll_id: &str, voter: &str, choice: Vec<String>) -> bool {
        let voter = self.resolve(voter).to_string();
        let Some(m) = self.msg_mut(chat_id, poll_id) else { return false };
        let Some(poll) = m.poll.as_mut() else { return false };
        let choice: Vec<String> = choice.into_iter().filter(|c| poll.options.contains(c)).collect();
        let before = poll.votes.get(&voter).cloned();
        if choice.is_empty() {
            poll.votes.remove(&voter);
        } else {
            poll.votes.insert(voter.clone(), choice);
        }
        before != poll.votes.get(&voter).cloned()
    }

    /// Adds or removes a favourite sticker. Returns whether the list changed.
    pub fn set_favorite_sticker(&mut self, id: &str, favorite: bool) -> bool {
        let had = self.favorite_stickers.iter().any(|x| x == id);
        if favorite {
            self.favorite_stickers.retain(|x| x != id);
            self.favorite_stickers.insert(0, id.to_string());
            self.favorite_stickers.truncate(200);
        } else {
            self.favorite_stickers.retain(|x| x != id);
        }
        had != favorite || (favorite && had)
    }

    /// What the sticker picker lists: favourites first, then recent ones.
    pub fn picker_stickers(&self) -> Vec<String> {
        let mut out = self.favorite_stickers.clone();
        out.extend(self.stickers.iter().filter(|s| !self.favorite_stickers.contains(s)).cloned());
        out
    }

    /// Puts a sticker at the front of the picker (at most 48 kept).
    pub fn remember_sticker(&mut self, id: &str) {
        self.stickers.retain(|x| x != id);
        self.stickers.insert(0, id.to_string());
        self.stickers.truncate(48);
    }

    /// Number of chats with unread messages, like WhatsApp's own badge.
    /// Archived and muted chats do not count.
    pub fn total_unread(&self, now: i64) -> u32 {
        self.chats
            .values()
            .filter(|c| c.unread > 0 && !c.archived && !c.is_muted(now) && !self.is_community_parent(&c.id))
            .count() as u32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(id: &str, from_me: bool, ts: i64) -> Msg {
        Msg {
            id: id.into(),
            from_me,
            sender: if from_me { "Sen".into() } else { "Ali".into() },
            sender_id: if from_me { String::new() } else { "905551@s.whatsapp.net".into() },
            text: format!("text {id}"),
            ts,
            ack: ACK_SENT,
            seen: true,
            ..Default::default()
        }
    }

    const DM: &str = "905551@s.whatsapp.net";
    const GROUP: &str = "1203@g.us";

    fn poll(selectable: u32) -> Msg {
        let mut m = msg("p", false, 1);
        m.poll = Some(Box::new(Poll {
            options: vec!["a".into(), "b".into(), "c".into()],
            selectable,
            ..Default::default()
        }));
        m
    }

    #[test]
    fn single_choice_poll_votes() {
        let mut d = Data::default();
        d.add_msg(GROUP, poll(1));
        assert!(d.set_vote(GROUP, "p", "x@s.whatsapp.net", vec!["a".into()]));
        assert!(!d.set_vote(GROUP, "p", "x@s.whatsapp.net", vec!["a".into()]));
        // The same person by LID replaces, not adds.
        d.lid_to_pn.insert("9@lid".into(), "x@s.whatsapp.net".into());
        assert!(d.set_vote(GROUP, "p", "9@lid", vec!["b".into(), "zzz".into()]));
        let p = d.chats[GROUP].msgs[0].poll.clone().unwrap();
        assert_eq!(p.voters(), 1);
        assert_eq!(p.votes["x@s.whatsapp.net"], ["b"]);
        assert_eq!(p.toggled("a"), ["a"]);
        assert!(d.set_vote(GROUP, "p", "", vec!["a".into()]));
        let p = d.chats[GROUP].msgs[0].poll.clone().unwrap();
        assert!(p.toggled("a").is_empty());
        assert_eq!(p.toggled("c"), ["c"]);
        let t = p.tally();
        assert_eq!((t[0].voters.len(), t[0].mine), (1, true));
        assert_eq!(t[1].voters, ["x@s.whatsapp.net"]);
        // An empty vote takes it back.
        assert!(d.set_vote(GROUP, "p", "x@s.whatsapp.net", vec![]));
        assert_eq!(d.chats[GROUP].msgs[0].poll.as_ref().unwrap().voters(), 1);
        assert!(!d.set_vote(GROUP, "nope", "", vec!["a".into()]));
    }

    #[test]
    fn multi_choice_poll_toggles() {
        let mut p = *poll(0).poll.unwrap();
        assert!(p.multi());
        p.votes.insert(String::new(), vec!["c".into()]);
        assert_eq!(p.toggled("a"), ["a", "c"]);
        assert_eq!(p.toggled("c"), Vec::<String>::new());
        p.selectable = 2;
        p.votes.insert(String::new(), vec!["a".into(), "c".into()]);
        // At most two: a third pick is refused.
        assert_eq!(p.toggled("b"), ["a", "c"]);
        assert_eq!(p.toggled("a"), ["c"]);
    }

    #[test]
    fn poll_survives_json() {
        let mut m = poll(1);
        m.poll.as_mut().unwrap().votes.insert(String::new(), vec!["b".into()]);
        let back: Msg = serde_json::from_str(&serde_json::to_string(&m).unwrap()).unwrap();
        assert_eq!(back.poll, m.poll);
        let plain: Msg = serde_json::from_str(&serde_json::to_string(&msg("t", true, 1)).unwrap()).unwrap();
        assert!(plain.poll.is_none());
    }

    #[test]
    fn disappearing_messages_expire() {
        let mut d = Data::default();
        d.chat_mut(DM).ephemeral = 86_400;
        // Our own new message gets the chat's timer; history does not.
        let mut mine = msg("local-1", true, 1000);
        mine.ack = ACK_PENDING;
        d.add_msg(DM, mine);
        d.add_msg(DM, msg("old", true, 900));
        d.add_msg(DM, Msg { expires: 2000, ..msg("theirs", false, 1100) });
        assert_eq!(d.chats[DM].msgs.iter().find(|m| m.id == "local-1").unwrap().expires, 1000 + 86_400);
        assert_eq!(d.chats[DM].msgs.iter().find(|m| m.id == "old").unwrap().expires, 0);
        assert!(!d.expire(1999));
        assert!(d.expire(2000));
        let ids: Vec<&str> = d.chats[DM].msgs.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["old", "local-1"]);
        assert!(d.disk_ops.contains(&DiskOp::DeleteMsg { chat: DM.into(), id: "theirs".into() }));
        // Expired messages read back from disk are dropped too.
        assert_eq!(d.merge_older(DM, vec![Msg { expires: 1, ..msg("ancient", false, 5) }]), 0);
    }

    #[test]
    fn phone_lists_pick_their_chats() {
        let mut d = Data::default();
        d.chat_mut("a@s.whatsapp.net");
        d.chat_mut("b@g.us");
        let labels = vec![Label { id: "1".into(), name: "İş".into() }];
        assert!(d.set_labels(labels.clone(), &[("1".into(), "b@g.us".into()), ("9".into(), "a@s.whatsapp.net".into())]));
        assert!(!d.set_labels(labels, &[("1".into(), "b@g.us".into())]), "same again changes nothing");
        assert!(d.in_list("1", &d.chats["b@g.us"]) && !d.in_list("1", &d.chats["a@s.whatsapp.net"]));
        assert_eq!(d.chat_lists().len(), 1);
        d.favorite_chats = vec!["a@s.whatsapp.net".into()];
        assert_eq!(d.chat_lists()[0].name, "Favoriler");
        assert!(d.in_list("favorites", &d.chats["a@s.whatsapp.net"]));
        assert!(d.set_labels(Vec::new(), &[]));
        assert!(d.chats["b@g.us"].labels.is_empty());
    }

    #[test]
    fn ephemeral_labels() {
        assert_eq!(ephemeral_label(0), "");
        assert_eq!(ephemeral_label(86_400), "24 saat");
        assert_eq!(ephemeral_label(604_800), "7 gün");
        assert_eq!(ephemeral_label(7_776_000), "90 gün");
    }

    #[test]
    fn favourite_stickers_lead_the_picker() {
        let mut d = Data::default();
        d.remember_sticker("a");
        d.remember_sticker("b");
        assert!(d.set_favorite_sticker("fav-1", true));
        assert!(d.set_favorite_sticker("a", true));
        assert_eq!(d.picker_stickers(), ["a", "fav-1", "b"]);
        assert!(d.set_favorite_sticker("a", false));
        assert!(!d.set_favorite_sticker("a", false));
        assert_eq!(d.picker_stickers(), ["fav-1", "b", "a"]);
    }

    #[test]
    fn add_msg_ignores_duplicates() {
        let mut d = Data::default();
        assert!(d.add_msg(DM, msg("a", false, 1)));
        assert!(!d.add_msg(DM, msg("a", false, 1)));
        assert_eq!(d.chats[DM].msgs.len(), 1);
    }

    #[test]
    fn add_msg_keeps_time_order() {
        let mut d = Data::default();
        d.add_msg(DM, msg("b", false, 20));
        d.add_msg(DM, msg("a", false, 10));
        d.add_msg(DM, msg("c", false, 30));
        let ids: Vec<_> = d.chats[DM].msgs.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["a", "b", "c"]);
        assert_eq!(d.chats[DM].last_ts, 30);
    }

    #[test]
    fn add_msg_caps_history() {
        let mut d = Data::default();
        for i in 0..(MAX_MESSAGES_PER_CHAT + 25) {
            d.add_msg(DM, msg(&i.to_string(), false, i as i64));
        }
        let msgs = &d.chats[DM].msgs;
        assert_eq!(msgs.len(), MAX_MESSAGES_PER_CHAT);
        assert_eq!(msgs[0].id, "25");
    }

    #[test]
    fn new_chat_picks_up_known_names() {
        let mut d = Data::default();
        d.names.insert(DM.into(), "Push".into());
        d.contacts.insert(DM.into(), "Rehber".into());
        let c = d.chat_mut(DM);
        assert_eq!(c.display_name(), "Rehber");
    }

    #[test]
    fn lid_of_maps_known_numbers_only() {
        let mut d = Data::default();
        d.learn_lid("777@lid", "905551@s.whatsapp.net");
        assert_eq!(d.lid_of("905551@s.whatsapp.net"), "777@lid");
        assert_eq!(d.lid_of("905552@s.whatsapp.net"), "905552@s.whatsapp.net");
        assert_eq!(d.lid_of("777@lid"), "777@lid");
    }

    #[test]
    fn display_name_fallbacks() {
        let pn = Chat { id: "905551@s.whatsapp.net".into(), ..Default::default() };
        assert_eq!(pn.display_name(), "+905551");
        let g = Chat { id: GROUP.into(), ..Default::default() };
        assert_eq!(g.display_name(), "Grup");
        let lid = Chat { id: "12345@lid".into(), ..Default::default() };
        assert_eq!(lid.display_name(), "12345");
        let blank = Chat { id: DM.into(), name: Some("  ".into()), ..Default::default() };
        assert_eq!(blank.display_name(), "+905551");
    }

    #[test]
    fn groups_ignore_contact_name() {
        let g = Chat {
            id: GROUP.into(),
            name: Some("Halı saha".into()),
            contact_name: Some("yanlış".into()),
            ..Default::default()
        };
        assert_eq!(g.display_name(), "Halı saha");
    }

    #[test]
    fn set_contact_updates_all_jid_forms() {
        let mut d = Data::default();
        d.add_msg(DM, msg("a", false, 1));
        d.add_msg("777@lid", msg("b", false, 1));
        d.set_contact(&[DM.into(), "777@lid".into(), String::new()], "Ayşe");
        assert_eq!(d.chats[DM].display_name(), "Ayşe");
        assert_eq!(d.chats["777@lid"].display_name(), "Ayşe");
        assert!(!d.contacts.contains_key(""));
    }

    #[test]
    fn sender_name_prefers_contacts() {
        let mut d = Data::default();
        let m = msg("a", false, 1);
        assert_eq!(d.sender_name(&m), "Ali");
        d.contacts.insert(m.sender_id.clone(), "Ali Veli".into());
        assert_eq!(d.sender_name(&m), "Ali Veli");
        assert_eq!(d.sender_name(&msg("b", true, 1)), "Sen");
    }

    #[test]
    fn receipts_only_raise_own_messages() {
        let mut d = Data::default();
        d.add_msg(DM, msg("mine", true, 1));
        d.add_msg(DM, msg("theirs", false, 2));
        assert!(d.apply_receipt(DM, &["mine".into(), "theirs".into()], ACK_READ));
        assert_eq!(d.chats[DM].msgs[0].ack, ACK_READ);
        assert_eq!(d.chats[DM].msgs[1].ack, ACK_SENT);
        // A late "delivered" must not downgrade "read".
        assert!(!d.apply_receipt(DM, &["mine".into()], ACK_DELIVERED));
        assert_eq!(d.chats[DM].msgs[0].ack, ACK_READ);
    }

    #[test]
    fn receipt_finds_message_in_other_jid_form() {
        let mut d = Data::default();
        d.add_msg(DM, msg("x", true, 1));
        assert!(d.apply_receipt("777@lid", &["x".into()], ACK_DELIVERED));
        assert_eq!(d.chats[DM].msgs[0].ack, ACK_DELIVERED);
    }

    #[test]
    fn confirm_and_fail_sent_messages() {
        let mut d = Data::default();
        let mut m = msg("local-1", true, 1);
        m.ack = ACK_PENDING;
        d.add_msg(DM, m);
        assert!(d.chats[DM].msgs[0].pending());
        d.confirm_sent(DM, "local-1", "3EB0AA");
        let m = &d.chats[DM].msgs[0];
        assert_eq!(m.id, "3EB0AA");
        assert_eq!(m.ack, ACK_SENT);
        assert!(!m.pending());
        d.mark_failed(DM, "3EB0AA");
        assert!(d.chats[DM].msgs[0].failed);
        assert!(!d.chats[DM].msgs[0].pending());
    }

    #[test]
    fn revoke_while_sending_remembers_server_id() {
        let mut d = Data::default();
        d.add_msg(DM, msg("local-1", true, 1));
        assert!(d.revoke(DM, "local-1"));
        d.confirm_sent(DM, "local-1", "3EB0FF");
        assert_eq!(d.revoked_while_sending.get("local-1").map(String::as_str), Some("3EB0FF"));
        assert!(d.chats[DM].msgs.iter().any(|m| m.id == "3EB0FF" && m.deleted));
        // An ordinary send leaves nothing behind.
        d.add_msg(DM, msg("local-2", true, 2));
        d.confirm_sent(DM, "local-2", "3EB0AB");
        assert!(!d.revoked_while_sending.contains_key("local-2"));
    }

    #[test]
    fn refused_revoke_restores_message() {
        let mut d = Data::default();
        d.add_msg(DM, msg("a", true, 1));
        let before = d.chats[DM].msgs[0].clone();
        d.revoke(DM, "a");
        assert!(d.restore(DM, before.clone()));
        let m = &d.chats[DM].msgs[0];
        assert!(!m.deleted);
        assert_eq!(m.text, before.text);
    }

    #[test]
    fn revoke_leaves_placeholder() {
        let mut d = Data::default();
        let mut m = msg("a", false, 1);
        m.reactions.push(Reaction { by: "x".into(), emoji: "👍".into() });
        m.pinned = true;
        m.media = "image".into();
        d.add_msg(DM, m);
        assert!(d.revoke(DM, "a"));
        let m = &d.chats[DM].msgs[0];
        assert!(m.deleted && m.text.is_empty() && m.reactions.is_empty() && !m.pinned);
        assert!(m.media.is_empty());
        assert_eq!(m.preview(), "Bu mesaj silindi");
        assert!(!d.revoke(DM, "missing"));
    }

    #[test]
    fn delete_for_me_removes_message() {
        let mut d = Data::default();
        d.add_msg(DM, msg("a", false, 1));
        d.add_msg(DM, msg("b", false, 2));
        assert!(d.delete_for_me(DM, "a"));
        assert!(!d.delete_for_me(DM, "a"));
        assert_eq!(d.chats[DM].msgs.len(), 1);
    }

    #[test]
    fn edit_updates_text_but_not_deleted() {
        let mut d = Data::default();
        d.add_msg(DM, msg("a", true, 1));
        assert!(d.edit(DM, "a", "düzeltildi"));
        assert_eq!(d.chats[DM].msgs[0].text, "düzeltildi");
        assert!(d.chats[DM].msgs[0].edited);
        d.revoke(DM, "a");
        assert!(!d.edit(DM, "a", "geri gel"));
    }

    #[test]
    fn reactions_replace_and_remove() {
        let mut d = Data::default();
        d.add_msg(GROUP, msg("a", false, 1));
        d.react(GROUP, "a", "u1", "👍");
        d.react(GROUP, "a", "u2", "👍");
        d.react(GROUP, "a", "u3", "❤️");
        assert_eq!(d.chats[GROUP].msgs[0].reaction_summary(), "👍 2  ❤️");
        d.react(GROUP, "a", "u1", "😂");
        assert_eq!(d.chats[GROUP].msgs[0].reactions.len(), 3);
        d.react(GROUP, "a", "u3", "");
        d.react(GROUP, "a", "u2", "");
        assert_eq!(d.chats[GROUP].msgs[0].reaction_summary(), "😂");
    }

    #[test]
    fn pins_messages() {
        let mut d = Data::default();
        d.add_msg(DM, msg("a", false, 1));
        assert!(d.pin_msg(DM, "a", true));
        assert!(d.chats[DM].msgs[0].pinned);
        assert!(d.pin_msg(DM, "a", false));
        assert!(!d.chats[DM].msgs[0].pinned);
        assert!(!d.pin_msg(DM, "zzz", true));
    }

    #[test]
    fn mark_read_returns_unseen_once() {
        let mut d = Data::default();
        let mut a = msg("a", false, 1);
        a.seen = false;
        let mut b = msg("b", false, 2);
        b.seen = false;
        d.add_msg(GROUP, a);
        d.add_msg(GROUP, b);
        d.add_msg(GROUP, msg("c", true, 3));
        d.chat_mut(GROUP).unread = 2;
        let r = d.mark_read(GROUP);
        assert_eq!(r.len(), 2);
        assert_eq!(r[0].1, "905551@s.whatsapp.net");
        assert_eq!(d.chats[GROUP].unread, 0);
        assert!(d.mark_read(GROUP).is_empty());
        assert!(d.mark_read("nope@g.us").is_empty());
    }

    #[test]
    fn list_puts_pinned_first_then_newest() {
        let mut d = Data::default();
        d.add_msg("a@s.whatsapp.net", msg("1", false, 10));
        d.add_msg("b@s.whatsapp.net", msg("2", false, 30));
        d.add_msg("c@s.whatsapp.net", msg("3", false, 20));
        d.chat_mut("a@s.whatsapp.net").pinned = true;
        let ids: Vec<_> = d.visible_chats(Filter::All, "").iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["a@s.whatsapp.net", "b@s.whatsapp.net", "c@s.whatsapp.net"]);
    }

    #[test]
    fn filters_select_the_right_chats() {
        let mut d = Data::default();
        d.add_msg(DM, msg("1", false, 1));
        d.add_msg(GROUP, msg("2", false, 2));
        d.add_msg("arch@s.whatsapp.net", msg("3", false, 3));
        d.add_msg("sub@g.us", msg("4", false, 4));
        d.chat_mut("arch@s.whatsapp.net").archived = true;
        d.chat_mut(DM).unread = 3;
        d.set_community("sub@g.us", "comm@g.us", false);
        let ids = |f| -> Vec<String> {
            let mut v: Vec<String> = d.visible_chats(f, "").iter().map(|c| c.id.clone()).collect();
            v.sort();
            v
        };
        assert_eq!(ids(Filter::All).len(), 3);
        assert_eq!(ids(Filter::Unread), [DM]);
        assert_eq!(ids(Filter::Groups), [GROUP, "sub@g.us"]);
        assert_eq!(ids(Filter::Communities), ["sub@g.us"]);
        assert_eq!(ids(Filter::Archived), ["arch@s.whatsapp.net"]);
    }

    #[test]
    fn search_matches_names_and_communities() {
        let mut d = Data::default();
        d.add_msg(DM, msg("1", false, 1));
        d.chat_mut(DM).contact_name = Some("Ayşe Yılmaz".into());
        d.add_msg("sub@g.us", msg("2", false, 2));
        d.communities.insert("comm@g.us".into(), "Mahalle".into());
        d.set_community("sub@g.us", "comm@g.us", true);
        assert_eq!(d.visible_chats(Filter::All, "ayşe").len(), 1);
        assert_eq!(d.visible_chats(Filter::All, "MAHALLE")[0].id, "sub@g.us");
        assert!(d.visible_chats(Filter::All, "yok").is_empty());
    }

    #[test]
    fn community_parent_is_not_a_chat_of_its_own() {
        let mut d = Data::default();
        d.add_msg("comm@g.us", msg("p", false, 50));
        d.add_msg("sub@g.us", msg("s", false, 60));
        d.add_msg("other@g.us", msg("o", false, 70));
        d.communities.insert("comm@g.us".into(), "Topluluk".into());
        d.set_community("sub@g.us", "comm@g.us", true);
        let ids: Vec<&str> = d.visible_chats(Filter::All, "").iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["other@g.us", "sub@g.us"]);
        // Known only as a parent (no name yet): still hidden.
        let mut d = Data::default();
        d.add_msg("comm@g.us", msg("p", false, 50));
        d.set_community("sub@g.us", "comm@g.us", false);
        assert!(d.visible_chats(Filter::All, "").is_empty());
    }

    #[test]
    fn community_known_before_chat_exists() {
        let mut d = Data::default();
        d.set_community("sub@g.us", "comm@g.us", false);
        d.add_msg("sub@g.us", msg("1", false, 1));
        assert_eq!(d.chats["sub@g.us"].community.as_deref(), Some("comm@g.us"));
    }

    #[test]
    fn recent_stickers_dedupe_and_cap() {
        let mut d = Data::default();
        for i in 0..60 {
            d.remember_sticker(&i.to_string());
        }
        d.remember_sticker("30");
        assert_eq!(d.stickers.len(), 48);
        assert_eq!(d.stickers[0], "30");
        assert_eq!(d.stickers.iter().filter(|x| *x == "30").count(), 1);
    }

    #[test]
    fn total_unread_skips_archived() {
        let mut d = Data::default();
        d.chat_mut(DM).unread = 2;
        d.chat_mut(GROUP).unread = 5;
        d.chat_mut(GROUP).archived = true;
        assert_eq!(d.total_unread(0), 1);
        d.chat_mut(GROUP).archived = false;
        assert_eq!(d.total_unread(0), 2);
        d.chat_mut(GROUP).muted_until = i64::MAX;
        assert_eq!(d.total_unread(0), 1);
    }

    #[test]
    fn mute_and_typing_expire() {
        let mut c = Chat { muted_until: 100, ..Default::default() };
        assert!(c.is_muted(99));
        assert!(!c.is_muted(100));
        c.typing = Some(Typing { who: "Ali".into(), until: 50 });
        assert_eq!(c.typing_now(49), Some("Ali"));
        assert_eq!(c.typing_now(50), None);
    }

    #[test]
    fn filter_parse() {
        assert_eq!(Filter::parse("unread"), Filter::Unread);
        assert_eq!(Filter::parse("communities"), Filter::Communities);
        assert_eq!(Filter::parse("whatever"), Filter::All);
    }

    #[test]
    fn save_and_load_roundtrip() {
        let dir = std::env::temp_dir().join(format!("hafif-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("chats.json");
        let mut d = Data::default();
        let mut m = msg("a", true, 5);
        m.quote = Some(Quote { id: "q".into(), sender: "Ali".into(), text: "selam".into() });
        d.add_msg(DM, m);
        d.chat_mut(DM).pinned = true;
        d.save(&path).unwrap();
        let back = Data::load(&path);
        assert!(back.chats[DM].pinned);
        assert_eq!(back.chats[DM].msgs[0].quote.as_ref().unwrap().text, "selam");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn loads_cache_written_by_older_versions() {
        // Shape of chats.json before receipts, pins and reactions existed.
        let old = r#"{"chats":{"905551@s.whatsapp.net":{"id":"905551@s.whatsapp.net","name":"Ali",
            "msgs":[{"id":"a","from_me":true,"sender":"Sen","text":"hi","ts":1}],
            "unread":0,"last_ts":1}},"names":{}}"#;
        let d: Data = serde_json::from_str(old).unwrap();
        let m = &d.chats[DM].msgs[0];
        assert_eq!(m.ack, ACK_SENT);
        assert!(m.seen && !m.deleted && m.reactions.is_empty());
        assert!(!d.contacts_synced);
    }

    #[test]
    fn corrupt_cache_starts_empty() {
        let dir = std::env::temp_dir().join(format!("hafif-bad-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("chats.json");
        std::fs::write(&path, b"{not json").unwrap();
        assert!(Data::load(&path).chats.is_empty());
        assert!(Data::load(&dir.join("missing.json")).chats.is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn voice_preview_and_revoke() {
        let mut d = Data::default();
        let mut v = msg("v", false, 1);
        v.media = "audio".into();
        v.voice = true;
        v.seconds = 65;
        v.waveform = vec![10; 64];
        v.transcript = "selam".into();
        assert_eq!(v.preview(), "🎤 Sesli mesaj (1:05)");
        d.add_msg(DM, v);
        assert!(d.revoke(DM, "v"));
        let m = &d.chats[DM].msgs[0];
        assert!(!m.voice && m.waveform.is_empty() && m.transcript.is_empty());
        assert_eq!(m.preview(), "Bu mesaj silindi");
    }

    #[test]
    fn transcript_translation_and_busy() {
        let mut d = Data::default();
        d.add_msg(DM, msg("a", false, 1));
        assert!(d.set_busy(DM, "a", "Çevriliyor…"));
        assert!(d.set_translation(DM, "a", "metin a", "en"));
        let m = &d.chats[DM].msgs[0];
        assert_eq!((m.translation.as_str(), m.translated_from.as_str(), m.busy.as_str()), ("metin a", "en", ""));
        assert!(d.set_transcript(DM, "a", "merhaba"));
        assert!(!d.set_translation(DM, "nope", "x", "en"));
        // An edit makes the old translation wrong.
        assert!(d.edit(DM, "a", "new text"));
        assert!(d.chats[DM].msgs[0].translation.is_empty());
    }

    #[test]
    fn untranslated_picks_recent_incoming_text() {
        let mut d = Data::default();
        for (i, from_me) in [false, true, false, false].into_iter().enumerate() {
            d.add_msg(DM, msg(&i.to_string(), from_me, i as i64));
        }
        let mut emoji = msg("e", false, 9);
        emoji.text = "😂".into();
        d.add_msg(DM, emoji);
        d.set_translation(DM, "2", "x", "en");
        assert_eq!(d.untranslated(DM, 10), ["0", "3"]);
        assert_eq!(d.untranslated(DM, 1), ["3"]);
        assert!(d.untranslated("none", 5).is_empty());
    }

    #[test]
    fn lid_chat_merges_into_phone_number_chat() {
        let mut d = Data::default();
        let lid = "777@lid";
        let mut a = msg("a", false, 1);
        a.sender_id = lid.into();
        d.add_msg(lid, a);
        d.add_msg(lid, msg("b", false, 2));
        {
            let c = d.chat_mut(lid);
            c.unread = 2;
            c.name = Some("Ayşe push".into());
            c.pinned = true;
            c.muted_until = 50;
        }
        d.add_msg(DM, msg("b", false, 2));
        d.add_msg(DM, msg("c", true, 3));
        d.chat_mut(DM).unread = 1;
        d.contacts.insert(DM.into(), "Ayşe".into());
        assert!(d.merge_lid_chats().is_empty(), "nothing known yet");
        assert_eq!(d.chat_id(lid), lid);

        assert!(d.learn_lid(lid, DM));
        assert!(!d.learn_lid(lid, DM), "already known");
        assert!(!d.learn_lid(DM, lid), "wrong way round");
        assert_eq!(d.chat_id(lid), DM);
        assert_eq!(d.chat_id(GROUP), GROUP);
        assert_eq!(d.contacts[lid], "Ayşe", "saved name learned for the LID too");
        assert_eq!(d.merge_lid_chats(), vec![(lid.to_string(), DM.to_string())]);
        assert!(!d.chats.contains_key(lid));
        let c = &d.chats[DM];
        let ids: Vec<_> = c.msgs.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["a", "b", "c"]);
        assert_eq!(c.unread, 3);
        assert!(c.pinned && c.muted_until == 50);
        assert_eq!(c.display_name(), "Ayşe");
        assert_eq!(d.sender_name(&c.msgs[0]), "Ayşe");
        assert_eq!(d.disk_ops, vec![DiskOp::MoveChat { from: lid.into(), to: DM.into() }]);
        assert!(d.merge_lid_chats().is_empty());
    }

    #[test]
    fn sender_names_follow_the_lid_mapping() {
        let mut d = Data::default();
        let mut m = msg("a", false, 1);
        m.sender_id = "55@lid".into();
        d.contacts.insert(DM.into(), "Ali Veli".into());
        assert_eq!(d.sender_name(&m), "Ali");
        d.lid_to_pn.insert("55@lid".into(), DM.into());
        assert_eq!(d.sender_name(&m), "Ali Veli");
    }

    #[test]
    fn removals_are_queued_for_disk() {
        let mut d = Data::default();
        let mut m = msg("local-1", true, 1);
        m.ack = ACK_PENDING;
        d.add_msg(DM, m);
        d.add_msg(DM, msg("x", false, 2));
        d.confirm_sent("777@lid", "local-1", "3EB0");
        d.delete_for_me(DM, "x");
        d.delete_chat(GROUP);
        assert_eq!(
            d.disk_ops,
            vec![
                DiskOp::DeleteMsg { chat: DM.into(), id: "local-1".into() },
                DiskOp::DeleteMsg { chat: DM.into(), id: "x".into() },
                DiskOp::DeleteChat(GROUP.into()),
            ]
        );
    }

    #[test]
    fn trimmed_messages_are_kept_for_disk() {
        let mut d = Data::default();
        for i in 0..(MAX_MESSAGES_PER_CHAT + 3) {
            d.add_msg(DM, msg(&i.to_string(), false, i as i64));
        }
        let spilled: Vec<_> = d.spill.iter().map(|(c, m)| (c.as_str(), m.id.as_str())).collect();
        assert_eq!(spilled, [(DM, "0"), (DM, "1"), (DM, "2")]);
        // Read back from disk later, they go in front again.
        let back: Vec<Msg> = d.spill.drain(..).map(|(_, m)| m).collect();
        assert_eq!(d.merge_older(DM, back), 3);
        assert_eq!(d.chats[DM].msgs.len(), MAX_MESSAGES_PER_CHAT + 3);
        assert_eq!(d.chats[DM].msgs[0].id, "0");
    }

    #[test]
    fn old_cache_files_still_load() {
        let json = r#"{"chats":{"a@s.whatsapp.net":{"id":"a@s.whatsapp.net","name":null,"unread":0,"last_ts":1,
            "msgs":[{"id":"x","from_me":false,"sender":"A","text":"hi","ts":1}]}}}"#;
        let d: Data = serde_json::from_str(json).unwrap();
        let c = &d.chats["a@s.whatsapp.net"];
        assert!(!c.auto_translate);
        assert!(!c.msgs[0].voice && c.msgs[0].transcript.is_empty());
    }
}
