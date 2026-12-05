//! Local chat cache. WhatsApp only sends history once (right after linking),
//! so every message we see is kept here and written to disk as JSON.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Messages kept per chat. Older ones are dropped to keep memory and the
/// cache file small.
const MAX_MESSAGES_PER_CHAT: usize = 400;

#[derive(Clone, Debug, Serialize, Deserialize)]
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
}

impl Msg {
    /// Own message still on its way to the server.
    pub fn pending(&self) -> bool {
        self.from_me && !self.failed && self.id.starts_with("local-")
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Chat {
    pub id: String,
    pub name: Option<String>,
    pub msgs: Vec<Msg>,
    pub unread: u32,
    pub last_ts: i64,
    /// Name saved in the phone's address book; wins over the push name.
    #[serde(default)]
    pub contact_name: Option<String>,
}

impl Chat {
    pub fn is_group(&self) -> bool {
        self.id.ends_with("@g.us")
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
}

#[derive(Default, Serialize, Deserialize)]
pub struct Data {
    pub chats: HashMap<String, Chat>,
    /// Push names learned from history sync and incoming messages, by JID.
    #[serde(default)]
    pub names: HashMap<String, String>,
    /// Address book names by JID (both phone-number and LID forms).
    #[serde(default)]
    pub contacts: HashMap<String, String>,
    /// Whether the address book was fetched once after linking.
    #[serde(default)]
    pub contacts_synced: bool,
}

impl Data {
    pub fn load(path: &Path) -> Self {
        std::fs::read(path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        let tmp: PathBuf = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec(self)?)?;
        std::fs::rename(tmp, path)
    }

    pub fn chat_mut(&mut self, id: &str) -> &mut Chat {
        let names = &self.names;
        let contacts = &self.contacts;
        self.chats.entry(id.to_string()).or_insert_with(|| Chat {
            id: id.to_string(),
            name: names.get(id).cloned(),
            contact_name: contacts.get(id).cloned(),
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

    /// Name to show for the sender of a group message.
    pub fn sender_name<'a>(&'a self, msg: &'a Msg) -> &'a str {
        if msg.from_me {
            return "Sen";
        }
        self.contacts.get(&msg.sender_id).map(String::as_str).unwrap_or(&msg.sender)
    }

    /// Adds a message unless a message with the same id is already there.
    /// Returns whether it was new.
    pub fn add_msg(&mut self, chat_id: &str, msg: Msg) -> bool {
        let chat = self.chat_mut(chat_id);
        if chat.msgs.iter().rev().take(200).any(|m| m.id == msg.id) {
            return false;
        }
        chat.last_ts = chat.last_ts.max(msg.ts);
        let out_of_order = chat.msgs.last().is_some_and(|l| l.ts > msg.ts);
        chat.msgs.push(msg);
        if out_of_order {
            chat.msgs.sort_by_key(|m| m.ts);
        }
        if chat.msgs.len() > MAX_MESSAGES_PER_CHAT {
            let extra = chat.msgs.len() - MAX_MESSAGES_PER_CHAT;
            chat.msgs.drain(..extra);
        }
        true
    }
}
