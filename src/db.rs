//! The chat cache on disk: an SQLite file that keeps every message seen,
//! while memory holds only the recent ones of each chat.
//!
//! Chats and the name tables are stored as JSON blobs, so a field added to
//! [`Chat`] needs no migration (serde defaults fill it in). Messages get a
//! row each, so their number is not limited by memory.

use std::path::Path;

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::store::{Chat, Data, MAX_MESSAGES_PER_CHAT, Msg};

/// A change to a message waiting to be written.
#[derive(Clone, Debug, PartialEq)]
pub enum Op {
    Upsert(String, Box<Msg>),
    Delete(String, String),
    /// Every message of the first chat now belongs to the second, which
    /// replaces it.
    MoveChat(String, String),
}

/// What [`Data`] hands over to be written: every chat, the name tables,
/// and the message changes since the last save.
pub struct Snapshot {
    chats: Vec<(String, String)>,
    meta: String,
    pub ops: Vec<Op>,
}

/// The parts of [`Data`] that are not chats.
#[derive(Default, Serialize, Deserialize)]
struct Meta {
    #[serde(default)]
    names: std::collections::HashMap<String, String>,
    #[serde(default)]
    lid_to_pn: std::collections::HashMap<String, String>,
    #[serde(default)]
    contacts: std::collections::HashMap<String, String>,
    #[serde(default)]
    contacts_synced: bool,
}

impl Data {
    /// Takes the pending message changes and serialises the rest.
    pub fn snapshot(&mut self) -> serde_json::Result<Snapshot> {
        let mut chats = Vec::with_capacity(self.chats.len());
        for chat in self.chats.values() {
            let mut value = serde_json::to_value(chat)?;
            if let Some(obj) = value.as_object_mut() {
                obj.remove("msgs");
            }
            chats.push((chat.id.clone(), value.to_string()));
        }
        let meta = serde_json::to_string(&serde_json::json!({
            "names": self.names,
            "lid_to_pn": self.lid_to_pn,
            "contacts": self.contacts,
            "contacts_synced": self.contacts_synced,
        }))?;
        Ok(Snapshot { chats, meta, ops: std::mem::take(&mut self.pending) })
    }
}

pub struct Db {
    conn: Connection,
}

impl Db {
    pub fn open(path: &Path) -> rusqlite::Result<Self> {
        let conn = Connection::open(path)?;
        Self::init(conn)
    }

    #[cfg(test)]
    pub fn memory() -> rusqlite::Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> rusqlite::Result<Self> {
        // WAL: the UI thread can read while the saver writes.
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS chats (id TEXT PRIMARY KEY, json TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS messages (
                 chat TEXT NOT NULL,
                 id TEXT NOT NULL,
                 ts INTEGER NOT NULL,
                 json TEXT NOT NULL,
                 PRIMARY KEY (chat, id)
             );
             CREATE INDEX IF NOT EXISTS messages_by_time ON messages (chat, ts);
             CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, json TEXT NOT NULL);",
        )?;
        Ok(Self { conn })
    }

    pub fn is_empty(&self) -> rusqlite::Result<bool> {
        let n: i64 = self.conn.query_row("SELECT COUNT(*) FROM chats", [], |r| r.get(0))?;
        Ok(n == 0)
    }

    /// Reads all chats with their most recent messages.
    pub fn load(&self) -> rusqlite::Result<Data> {
        let mut data = Data::default();
        if let Some(json) = self
            .conn
            .query_row("SELECT json FROM meta WHERE key = 'meta'", [], |r| r.get::<_, String>(0))
            .optional()?
        {
            let meta: Meta = serde_json::from_str(&json).unwrap_or_else(|e| {
                log::warn!("names in cache unreadable: {e}");
                Meta::default()
            });
            data.names = meta.names;
            data.lid_to_pn = meta.lid_to_pn;
            data.contacts = meta.contacts;
            data.contacts_synced = meta.contacts_synced;
        }

        let mut chats = self.conn.prepare("SELECT id, json FROM chats")?;
        let rows = chats.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        for row in rows {
            let (id, json) = row?;
            match serde_json::from_str::<Chat>(&json) {
                Ok(mut chat) => {
                    chat.id = id.clone();
                    data.chats.insert(id, chat);
                }
                Err(e) => log::warn!("chat {id} in cache unreadable: {e}"),
            }
        }

        let ids: Vec<String> = data.chats.keys().cloned().collect();
        for id in ids {
            let msgs = self.recent(&id, i64::MAX, MAX_MESSAGES_PER_CHAT)?;
            if let Some(chat) = data.chats.get_mut(&id) {
                chat.msgs = msgs;
            }
        }
        data.fail_interrupted_sends();
        Ok(data)
    }

    /// Up to `limit` messages of `chat` older than `before`, oldest first.
    pub fn recent(&self, chat: &str, before: i64, limit: usize) -> rusqlite::Result<Vec<Msg>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT json FROM messages WHERE chat = ?1 AND ts < ?2 ORDER BY ts DESC, rowid DESC LIMIT ?3",
        )?;
        let rows = stmt.query_map(params![chat, before, limit as i64], |r| r.get::<_, String>(0))?;
        let mut msgs = Vec::new();
        for json in rows {
            match serde_json::from_str::<Msg>(&json?) {
                Ok(m) => msgs.push(m),
                Err(e) => log::warn!("message in cache unreadable: {e}"),
            }
        }
        msgs.reverse();
        Ok(msgs)
    }

    /// Number of messages kept for `chat`.
    #[cfg(test)]
    pub fn count(&self, chat: &str) -> rusqlite::Result<i64> {
        self.conn.query_row("SELECT COUNT(*) FROM messages WHERE chat = ?1", [chat], |r| r.get(0))
    }

    /// Writes a snapshot in one transaction: all of it or nothing.
    pub fn save(&mut self, snap: &Snapshot) -> rusqlite::Result<()> {
        let tx = self.conn.transaction()?;
        {
            let mut chat = tx.prepare_cached("INSERT OR REPLACE INTO chats (id, json) VALUES (?1, ?2)")?;
            for (id, json) in &snap.chats {
                chat.execute(params![id, json])?;
            }
            tx.execute("INSERT OR REPLACE INTO meta (key, json) VALUES ('meta', ?1)", [&snap.meta])?;
            let mut upsert = tx.prepare_cached(
                "INSERT OR REPLACE INTO messages (chat, id, ts, json) VALUES (?1, ?2, ?3, ?4)",
            )?;
            let mut delete = tx.prepare_cached("DELETE FROM messages WHERE chat = ?1 AND id = ?2")?;
            for op in &snap.ops {
                match op {
                    Op::Upsert(chat, m) => {
                        let json = serde_json::to_string(m)
                            .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
                        upsert.execute(params![chat, m.id, m.ts, json])?;
                    }
                    Op::Delete(chat, id) => {
                        delete.execute(params![chat, id])?;
                    }
                    Op::MoveChat(from, to) => {
                        tx.execute("UPDATE OR REPLACE messages SET chat = ?2 WHERE chat = ?1", params![from, to])?;
                        tx.execute("DELETE FROM chats WHERE id = ?1", [from])?;
                    }
                }
            }
        }
        tx.commit()
    }

    /// Moves the old JSON cache next to `db` into the database, once.
    pub fn import_json(&mut self, json_path: &Path) {
        if !json_path.exists() || !self.is_empty().unwrap_or(false) {
            return;
        }
        let mut data = Data::load_json(json_path);
        for chat in data.chats.values() {
            for m in &chat.msgs {
                data.pending.push(Op::Upsert(chat.id.clone(), Box::new(m.clone())));
            }
        }
        let saved = data.snapshot().map_err(|e| e.to_string()).and_then(|snap| {
            let n = snap.ops.len();
            self.save(&snap).map(|_| n).map_err(|e| e.to_string())
        });
        match saved {
            Ok(n) => {
                log::info!("moved {n} messages from {} into the database", json_path.display());
                let _ = std::fs::rename(json_path, json_path.with_extension("json.migrated"));
            }
            Err(e) => log::warn!("moving the old cache failed, keeping it: {e}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(id: &str, ts: i64) -> Msg {
        Msg { id: id.into(), sender: "A".into(), text: format!("text {id}"), ts, ..Default::default() }
    }

    #[test]
    fn round_trip_keeps_everything_but_loads_only_recent_messages() {
        let mut db = Db::memory().unwrap();
        let mut d = Data::default();
        d.names.insert("1@s.whatsapp.net".into(), "Ayşe".into());
        d.contacts.insert("1@s.whatsapp.net".into(), "Ayşe Abla".into());
        d.contacts_synced = true;
        let extra = 50;
        for i in 0..(MAX_MESSAGES_PER_CHAT as i64 + extra) {
            d.add_msg("c", msg(&i.to_string(), 1000 + i));
        }
        d.chat_mut("c").pinned = 7;
        db.save(&d.snapshot().unwrap()).unwrap();
        assert!(d.pending.is_empty());

        assert_eq!(db.count("c").unwrap(), MAX_MESSAGES_PER_CHAT as i64 + extra);
        let loaded = db.load().unwrap();
        let c = &loaded.chats["c"];
        assert_eq!(c.msgs.len(), MAX_MESSAGES_PER_CHAT);
        assert_eq!(c.msgs.last().unwrap().id, (MAX_MESSAGES_PER_CHAT as i64 + extra - 1).to_string());
        assert_eq!(c.pinned, 7);
        assert_eq!(loaded.contacts["1@s.whatsapp.net"], "Ayşe Abla");
        assert!(loaded.contacts_synced);

        // Older messages are still there.
        let older = db.recent("c", c.msgs[0].ts, 10).unwrap();
        assert_eq!(older.len(), 10);
        assert_eq!(older.last().unwrap().id, (extra - 1).to_string());
    }

    #[test]
    fn deletes_and_updates_are_written() {
        let mut db = Db::memory().unwrap();
        let mut d = Data::default();
        d.add_msg("c", msg("local-1", 5));
        db.save(&d.snapshot().unwrap()).unwrap();
        d.pending.push(Op::Delete("c".into(), "local-1".into()));
        d.pending.push(Op::Upsert("c".into(), Box::new(msg("3EB0", 5))));
        db.save(&d.snapshot().unwrap()).unwrap();
        let ids: Vec<String> = db.load().unwrap().chats["c"].msgs.iter().map(|m| m.id.clone()).collect();
        assert_eq!(ids, ["3EB0"]);
    }

    #[test]
    fn a_moved_chat_takes_its_older_messages_along() {
        let mut db = Db::memory().unwrap();
        let mut d = Data::default();
        d.add_msg("1@lid", msg("a", 1));
        d.add_msg("1@lid", msg("b", 2));
        d.add_msg("9@s.whatsapp.net", msg("b", 2));
        d.add_msg("9@s.whatsapp.net", msg("c", 3));
        db.save(&d.snapshot().unwrap()).unwrap();
        d.lid_to_pn.insert("1@lid".into(), "9@s.whatsapp.net".into());
        assert_eq!(d.merge_lid_chats(), vec![("1@lid".to_string(), "9@s.whatsapp.net".to_string())]);
        db.save(&d.snapshot().unwrap()).unwrap();
        let loaded = db.load().unwrap();
        assert!(!loaded.chats.contains_key("1@lid"));
        let ids: Vec<&str> = loaded.chats["9@s.whatsapp.net"].msgs.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["a", "b", "c"]);
        assert_eq!(db.count("1@lid").unwrap(), 0);
    }

    #[test]
    fn old_json_cache_is_moved_in_once() {
        let dir = std::env::temp_dir().join(format!("hafif-db-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let json = dir.join("chats.json");
        std::fs::write(
            &json,
            r#"{"chats":{"1@g.us":{"id":"1@g.us","name":"Grup","msgs":[{"id":"a","from_me":false,"sender":"A","text":"selam","ts":3}],"unread":2,"last_ts":3}},"names":{"x":"Mert"}}"#,
        )
        .unwrap();
        let mut db = Db::open(&dir.join("hafif.db")).unwrap();
        db.import_json(&json);
        assert!(!json.exists());
        assert!(dir.join("chats.json.migrated").exists());
        let d = db.load().unwrap();
        assert_eq!(d.chats["1@g.us"].msgs[0].text, "selam");
        assert_eq!(d.chats["1@g.us"].unread, 2);
        assert_eq!(d.names["x"], "Mert");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
