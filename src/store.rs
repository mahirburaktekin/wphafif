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
}

impl Chat {
    pub fn is_group(&self) -> bool {
        self.id.ends_with("@g.us")
    }

    pub fn display_name(&self) -> String {
        if let Some(n) = self.name.as_deref().filter(|n| !n.trim().is_empty()) {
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
        self.chats.entry(id.to_string()).or_insert_with(|| Chat {
            id: id.to_string(),
            name: names.get(id).cloned(),
            ..Default::default()
        })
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
