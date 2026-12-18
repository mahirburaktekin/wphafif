//! The chat cache on disk: an SQLite file that keeps every message seen,
//! while memory holds only the recent ones of each chat.
//!
//! Chats and the other tables of [`Data`] are stored as JSON, so a field
//! added to them needs no migration (serde defaults fill it in). Messages
//! get a row each, so their number is not limited by memory.
//!
//! Saving compares memory with what was written before: every message whose
//! JSON changed is written again, and messages gone from the part of a chat
//! that is in memory are deleted. Removals that cannot be seen that way
//! (a chat deleted, a LID chat moved under its phone number) come as
//! [`DiskOp`]s.

use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::Path;

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::Value;

use crate::store::{Chat, Data, DiskOp, Msg, STARTUP_MESSAGES_PER_CHAT};
#[cfg(test)]
use crate::store::MAX_MESSAGES_PER_CHAT;

/// What was last written, to find what changed since.
#[derive(Default)]
struct Written {
    /// (timestamp, JSON fingerprint) of each message row, by chat and id.
    msgs: HashMap<String, HashMap<String, (i64, u64)>>,
    /// JSON fingerprint of each chat row.
    chats: HashMap<String, u64>,
    meta: u64,
}

/// One message row to write.
struct Row {
    chat: String,
    id: String,
    ts: i64,
    json: String,
    hash: u64,
    /// Folded searchable text and kind of media, for `messages_fts`.
    body: String,
    kind: &'static str,
}

impl Row {
    fn new(chat: &str, m: &Msg, json: String, hash: u64) -> Self {
        let body = crate::search::body(m);
        Row { chat: chat.into(), id: m.id.clone(), ts: m.ts, json, hash, body, kind: crate::search::kind(m) }
    }
}

/// One message found by [`Db::search`].
pub struct Found {
    pub chat: String,
    pub ts: i64,
    pub msg: Msg,
}

/// Everything one save writes.
#[derive(Default)]
pub struct Plan {
    ops: Vec<DiskOp>,
    spill: Vec<(String, Msg)>,
    rows: Vec<Row>,
    deletes: Vec<(String, String)>,
    chats: Vec<(String, String, u64)>,
    gone: Vec<String>,
    meta: Option<(String, u64)>,
}

impl Plan {
    pub fn is_empty(&self) -> bool {
        self.ops.is_empty()
            && self.rows.is_empty()
            && self.deletes.is_empty()
            && self.chats.is_empty()
            && self.gone.is_empty()
            && self.meta.is_none()
    }

    /// Hands the queued changes back to `data` after a failed write, before
    /// any newer ones.
    pub fn requeue(self, data: &mut Data) {
        let newer = std::mem::replace(&mut data.disk_ops, self.ops);
        data.disk_ops.extend(newer);
        let newer = std::mem::replace(&mut data.spill, self.spill);
        data.spill.extend(newer);
    }
}

/// A message planned to go out later (see [`crate::schedule`]).
#[derive(Clone, Debug, PartialEq)]
pub struct Scheduled {
    pub id: i64,
    pub chat: String,
    pub text: String,
    /// Unix seconds.
    pub at: i64,
}

pub struct Db {
    conn: Connection,
    written: Written,
}

fn fingerprint(json: &str) -> u64 {
    let mut h = DefaultHasher::new();
    json.hash(&mut h);
    h.finish()
}

fn sql_err(e: serde_json::Error) -> rusqlite::Error {
    rusqlite::Error::ToSqlConversionFailure(Box::new(e))
}

/// Opens the cache in `dir`, bringing in the JSON cache of older versions the
/// first time. Without a usable database the JSON cache is still read, but
/// nothing will be kept.
pub fn open(dir: &Path) -> (Option<Db>, Data) {
    let json = dir.join("chats.json");
    let mut db = match Db::open(&dir.join("hafif.db")) {
        Ok(db) => db,
        Err(e) => {
            log::warn!("cache database could not be opened, nothing will be kept: {e}");
            return (None, Data::load(&json));
        }
    };
    db.import_json(&json);
    match db.load() {
        Ok(data) => (Some(db), data),
        Err(e) => {
            log::warn!("cache read failed: {e}");
            (Some(db), Data::default())
        }
    }
}

impl Db {
    pub fn open(path: &Path) -> rusqlite::Result<Self> {
        let conn = Connection::open(path)?;
        // With a password, the key comes before anything reads the file.
        crate::vault::key_connection(&conn)?;
        Self::init(conn)
    }

    #[cfg(test)]
    pub fn memory() -> rusqlite::Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> rusqlite::Result<Self> {
        // WAL: reading older messages does not wait for a save.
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
             CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, json TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS receipts (
                 chat TEXT NOT NULL,
                 msg TEXT NOT NULL,
                 who TEXT NOT NULL,
                 kind INTEGER NOT NULL,
                 ts INTEGER NOT NULL,
                 PRIMARY KEY (chat, msg, who, kind)
             );
             CREATE TABLE IF NOT EXISTS scheduled (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 chat TEXT NOT NULL,
                 text TEXT NOT NULL,
                 at INTEGER NOT NULL
             );
             CREATE INDEX IF NOT EXISTS scheduled_at ON scheduled(at);
             CREATE TABLE IF NOT EXISTS stars (
                 chat TEXT NOT NULL,
                 id TEXT NOT NULL,
                 ts INTEGER NOT NULL,
                 PRIMARY KEY (chat, id)
             );
             CREATE INDEX IF NOT EXISTS stars_by_time ON stars (ts);",
        )?;
        let mut db = Self { conn, written: Written::default() };
        db.init_search()?;
        Ok(db)
    }

    /// The search index: a row per message with something to find, under
    /// the message's rowid. Messages saved by versions without it are
    /// indexed once, here.
    fn init_search(&mut self) -> rusqlite::Result<()> {
        let fresh: bool = self.conn.query_row(
            "SELECT NOT EXISTS (SELECT 1 FROM sqlite_master WHERE name = 'messages_fts')",
            [],
            |r| r.get(0),
        )?;
        if !fresh {
            return Ok(());
        }
        let started = std::time::Instant::now();
        let tx = self.conn.transaction()?;
        tx.execute_batch(
            "CREATE VIRTUAL TABLE messages_fts USING fts5(body, kind, tokenize = 'unicode61 remove_diacritics 2')",
        )?;
        let mut count = 0;
        {
            let mut read = tx.prepare("SELECT rowid, json FROM messages")?;
            let mut put = tx.prepare("INSERT INTO messages_fts (rowid, body, kind) VALUES (?1, ?2, ?3)")?;
            let mut rows = read.query([])?;
            while let Some(r) = rows.next()? {
                let Ok(m) = parse_msg(&r.get::<_, String>(1)?) else { continue };
                let (body, kind) = (crate::search::body(&m), crate::search::kind(&m));
                if !body.is_empty() || !kind.is_empty() {
                    put.execute(params![r.get::<_, i64>(0)?, body, kind])?;
                    count += 1;
                }
            }
        }
        tx.commit()?;
        log::info!("search index built: {count} messages in {:?}", started.elapsed());
        Ok(())
    }

    /// Messages matching `query` (every word, as the start of a word, Turkish
    /// letters folded) and of media `kind` ("" for any), in `chat` or in all
    /// chats, newest first.
    pub fn search(&self, query: &str, kind: &str, chat: Option<&str>, offset: usize, limit: usize) -> rusqlite::Result<Vec<Found>> {
        let Some(expr) = crate::search::match_expr(&crate::search::words(query), kind) else { return Ok(Vec::new()) };
        let mut stmt = self.conn.prepare_cached(
            // Only the page that is shown has its JSON read.
            "WITH hits AS (
                 SELECT m.rowid AS r, m.ts AS ts FROM messages_fts f JOIN messages m ON m.rowid = f.rowid
                 WHERE messages_fts MATCH ?1 AND (?2 IS NULL OR m.chat = ?2)
                 ORDER BY m.ts DESC, m.rowid DESC LIMIT ?3 OFFSET ?4)
             SELECT m.chat, m.ts, m.json FROM hits JOIN messages m ON m.rowid = hits.r ORDER BY hits.ts DESC, hits.r DESC",
        )?;
        let rows = stmt.query_map(params![expr, chat, limit as i64, offset as i64], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (chat, ts, json) = row?;
            if let Ok(msg) = parse_msg(&json) {
                out.push(Found { chat, ts, msg });
            }
        }
        Ok(out)
    }

    /// Forgets every chat, message and name (logging out).
    pub fn wipe(&mut self) -> rusqlite::Result<()> {
        self.conn.execute_batch(
            "DELETE FROM messages_fts; DELETE FROM messages; DELETE FROM chats; DELETE FROM meta; DELETE FROM scheduled; DELETE FROM receipts; DELETE FROM stars;",
        )?;
        self.written = Written::default();
        Ok(())
    }

    /// Notes that `who` got (kind [`crate::store::ACK_DELIVERED`]) or read
    /// ([`crate::store::ACK_READ`]) message `msg` at `ts`. The first time
    /// counts.
    pub fn receipt_add(&self, chat: &str, msg: &str, who: &str, kind: u8, ts: i64) -> rusqlite::Result<()> {
        self.conn
            .prepare_cached("INSERT OR IGNORE INTO receipts (chat, msg, who, kind, ts) VALUES (?1, ?2, ?3, ?4, ?5)")?
            .execute(params![chat, msg, who, kind, ts])?;
        Ok(())
    }

    /// (who, kind, ts) of every receipt for one message, oldest first.
    pub fn receipts(&self, chat: &str, msg: &str) -> rusqlite::Result<Vec<(String, u8, i64)>> {
        let mut stmt =
            self.conn.prepare_cached("SELECT who, kind, ts FROM receipts WHERE chat = ?1 AND msg = ?2 ORDER BY ts, who")?;
        let rows = stmt.query_map([chat, msg], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        rows.collect()
    }

    /// Plans a message for `at` (unix seconds). Returns its id.
    pub fn schedule_add(&self, chat: &str, text: &str, at: i64) -> rusqlite::Result<i64> {
        self.conn.execute("INSERT INTO scheduled (chat, text, at) VALUES (?1, ?2, ?3)", params![chat, text, at])?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn schedule_update(&self, id: i64, text: &str, at: i64) -> rusqlite::Result<()> {
        self.conn.execute("UPDATE scheduled SET text = ?2, at = ?3 WHERE id = ?1", params![id, text, at])?;
        Ok(())
    }

    pub fn schedule_remove(&self, id: i64) -> rusqlite::Result<()> {
        self.conn.execute("DELETE FROM scheduled WHERE id = ?1", [id])?;
        Ok(())
    }

    pub fn due_plans(&self, now: i64) -> rusqlite::Result<Vec<Scheduled>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, chat, text, at FROM scheduled WHERE at <= ?1 ORDER BY at, id",
        )?;
        stmt.query_map([now], |r| {
            Ok(Scheduled { id: r.get(0)?, chat: r.get(1)?, text: r.get(2)?, at: r.get(3)? })
        })?.collect()
    }

    /// Planned messages, soonest first; of one chat, or all.
    pub fn scheduled(&self, chat: Option<&str>) -> rusqlite::Result<Vec<Scheduled>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, chat, text, at FROM scheduled WHERE ?1 IS NULL OR chat = ?1 ORDER BY at, id",
        )?;
        let rows = stmt.query_map([chat], |r| {
            Ok(Scheduled { id: r.get(0)?, chat: r.get(1)?, text: r.get(2)?, at: r.get(3)? })
        })?;
        rows.collect()
    }

    /// Stars (`ts`: the message's time) or unstars a message.
    pub fn star_set(&self, chat: &str, id: &str, ts: i64, on: bool) -> rusqlite::Result<()> {
        if on {
            self.conn.execute("INSERT OR IGNORE INTO stars (chat, id, ts) VALUES (?1, ?2, ?3)", params![chat, id, ts])?;
        } else {
            self.conn.execute("DELETE FROM stars WHERE chat = ?1 AND id = ?2", params![chat, id])?;
        }
        Ok(())
    }

    /// One page of starred messages, newest first: (chat, id, time, the
    /// message when it is on disk).
    pub fn starred(&self, offset: usize, limit: usize) -> rusqlite::Result<Vec<(String, String, i64, Option<Msg>)>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT s.chat, s.id, s.ts, m.json FROM stars s LEFT JOIN messages m ON m.chat = s.chat AND m.id = s.id
             ORDER BY s.ts DESC, s.rowid DESC LIMIT ?1 OFFSET ?2",
        )?;
        let rows = stmt.query_map(params![limit as i64, offset as i64], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?, r.get::<_, Option<String>>(3)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (chat, id, ts, json) = row?;
            let msg = json.and_then(|j| parse_msg(&j).ok());
            out.push((chat, id, ts, msg));
        }
        Ok(out)
    }

    /// Starred messages, and how many of them are not on disk.
    pub fn star_counts(&self) -> rusqlite::Result<(i64, i64)> {
        self.conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(NOT EXISTS (SELECT 1 FROM messages m WHERE m.chat = s.chat AND m.id = s.id)), 0) FROM stars s",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
    }

    /// Ids of the starred messages of `chat`.
    fn starred_ids(&self, chat: &str) -> rusqlite::Result<std::collections::HashSet<String>> {
        let mut stmt = self.conn.prepare_cached("SELECT id FROM stars WHERE chat = ?1")?;
        let ids = stmt.query_map([chat], |r| r.get::<_, String>(0))?;
        ids.collect()
    }

    pub fn is_empty(&self) -> rusqlite::Result<bool> {
        let n: i64 = self.conn.query_row("SELECT COUNT(*) FROM chats", [], |r| r.get(0))?;
        Ok(n == 0)
    }

    /// Reads all chats with their most recent messages.
    pub fn load(&mut self) -> rusqlite::Result<Data> {
        self.written = Written::default();
        let meta = self
            .conn
            .query_row("SELECT json FROM meta WHERE key = 'meta'", [], |r| r.get::<_, String>(0))
            .optional()?;
        let mut data = match meta.map(|json| serde_json::from_str::<Data>(&json)) {
            Some(Ok(d)) => d,
            Some(Err(e)) => {
                log::warn!("names in cache unreadable: {e}");
                Data::default()
            }
            None => Data::default(),
        };
        data.chats.clear();

        let mut rows = Vec::new();
        {
            let mut stmt = self.conn.prepare("SELECT id, json FROM chats")?;
            let found = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
            for row in found {
                rows.push(row?);
            }
        }
        for (id, json) in rows {
            let mut value: Value = match serde_json::from_str(&json) {
                Ok(v) => v,
                Err(e) => {
                    log::warn!("chat {id} in cache unreadable: {e}");
                    continue;
                }
            };
            let community = upgrade_chat(&mut value);
            let mut chat = match serde_json::from_value::<Chat>(value) {
                Ok(c) => c,
                Err(e) => {
                    log::warn!("chat {id} in cache unreadable: {e}");
                    continue;
                }
            };
            chat.id = id.clone();
            if community {
                // Communities were kept as chats; the list only needs names.
                if let Some(name) = chat.name.clone().filter(|n| !n.trim().is_empty()) {
                    data.communities.entry(id.clone()).or_insert(name);
                }
            }
            if let Ok(json) = serde_json::to_string(&chat) {
                self.written.chats.insert(id.clone(), fingerprint(&json));
            }
            chat.msgs = self.recent(&id, i64::MAX, STARTUP_MESSAGES_PER_CHAT)?;
            self.remember(&id, &chat.msgs);
            data.chats.insert(id, chat);
        }
        let chats = std::mem::take(&mut data.chats);
        if let Ok(json) = serde_json::to_string(&data) {
            self.written.meta = fingerprint(&json);
        }
        data.chats = chats;
        data.fail_interrupted_sends();
        Ok(data)
    }

    /// Notes messages read from disk as written, so they are not written
    /// again unless they change.
    fn remember(&mut self, chat: &str, msgs: &[Msg]) {
        let known = self.written.msgs.entry(chat.to_string()).or_default();
        for m in msgs {
            if let Ok(json) = serde_json::to_string(m) {
                known.insert(m.id.clone(), (m.ts, fingerprint(&json)));
            }
        }
    }

    /// Up to `limit` messages of `chat` older than `before` (unix seconds),
    /// oldest first.
    pub fn recent(&self, chat: &str, before: i64, limit: usize) -> rusqlite::Result<Vec<Msg>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT json FROM messages WHERE chat = ?1 AND ts < ?2 ORDER BY ts DESC, rowid DESC LIMIT ?3",
        )?;
        let rows = stmt.query_map(params![chat, before, limit as i64], |r| r.get::<_, String>(0))?;
        let mut msgs = Vec::new();
        for json in rows {
            match parse_msg(&json?) {
                Ok(m) => msgs.push(m),
                Err(e) => log::warn!("message in cache unreadable: {e}"),
            }
        }
        msgs.reverse();
        // A star can arrive before its message (sync at linking).
        let stars = self.starred_ids(chat)?;
        if !stars.is_empty() {
            for m in &mut msgs {
                m.starred = stars.contains(&m.id);
            }
        }
        Ok(msgs)
    }

    /// Every message kept for `chat`, oldest first (for exporting it).
    pub fn all(&self, chat: &str) -> rusqlite::Result<Vec<Msg>> {
        let mut stmt = self.conn.prepare("SELECT json FROM messages WHERE chat = ?1 ORDER BY ts, rowid")?;
        let rows = stmt.query_map(params![chat], |r| r.get::<_, String>(0))?;
        let mut msgs = Vec::new();
        for json in rows {
            match parse_msg(&json?) {
                Ok(m) => msgs.push(m),
                Err(e) => log::warn!("message in cache unreadable: {e}"),
            }
        }
        Ok(msgs)
    }

    /// Like [`Self::recent`], for messages that go back into memory.
    pub fn older(&mut self, chat: &str, before: i64, limit: usize) -> rusqlite::Result<Vec<Msg>> {
        let msgs = self.recent(chat, before, limit)?;
        self.remember(chat, &msgs);
        Ok(msgs)
    }

    /// Number of messages kept for `chat`.
    #[cfg(test)]
    pub fn count(&self, chat: &str) -> rusqlite::Result<i64> {
        self.conn.query_row("SELECT COUNT(*) FROM messages WHERE chat = ?1", [chat], |r| r.get(0))
    }

    /// Works out what changed in `data` since the last write and takes its
    /// queued removals. Only serialisation happens here, so `data` can be
    /// locked just for this.
    pub fn plan(&mut self, data: &mut Data) -> serde_json::Result<Plan> {
        let mut plan = Plan {
            ops: std::mem::take(&mut data.disk_ops),
            spill: std::mem::take(&mut data.spill),
            ..Default::default()
        };
        // What is on disk once the removals and moves are done.
        let w = &mut self.written;
        for op in &plan.ops {
            match op {
                DiskOp::DeleteMsg { chat, id } => {
                    if let Some(known) = w.msgs.get_mut(chat) {
                        known.remove(id);
                    }
                }
                DiskOp::DeleteChat(chat) => {
                    w.msgs.remove(chat);
                    w.chats.remove(chat);
                }
                DiskOp::MoveChat { from, to } => {
                    if let Some(moved) = w.msgs.remove(from) {
                        w.msgs.entry(to.clone()).or_default().extend(moved);
                    }
                    w.chats.remove(from);
                }
            }
        }

        let changed = |w: &Written, chat: &str, m: &Msg, json: &str| {
            let hash = fingerprint(json);
            let same = w.msgs.get(chat).and_then(|k| k.get(&m.id)).is_some_and(|(_, h)| *h == hash);
            (!same).then_some(hash)
        };
        for (chat, m) in &plan.spill {
            let json = serde_json::to_string(m)?;
            if let Some(hash) = changed(w, chat, m, &json) {
                plan.rows.push(Row::new(chat, m, json, hash));
            }
        }

        for chat in data.chats.values_mut() {
            let msgs = std::mem::take(&mut chat.msgs);
            let json = serde_json::to_string(chat);
            chat.msgs = msgs;
            let json = json?;
            let hash = fingerprint(&json);
            if w.chats.get(&chat.id) != Some(&hash) {
                plan.chats.push((chat.id.clone(), json, hash));
            }
            for m in &chat.msgs {
                let json = serde_json::to_string(m)?;
                if let Some(hash) = changed(w, &chat.id, m, &json) {
                    plan.rows.push(Row::new(&chat.id, m, json, hash));
                }
            }
            // Gone from the part of the chat that is in memory: deleted. Older
            // rows are simply not loaded.
            let (Some(oldest), Some(known)) = (chat.msgs.first(), w.msgs.get(&chat.id)) else { continue };
            let here: HashSet<&str> = chat.msgs.iter().map(|m| m.id.as_str()).collect();
            for (id, (ts, _)) in known {
                if *ts > oldest.ts && !here.contains(id.as_str()) {
                    plan.deletes.push((chat.id.clone(), id.clone()));
                }
            }
        }
        plan.gone = w.chats.keys().filter(|id| !data.chats.contains_key(*id)).cloned().collect();

        let chats = std::mem::take(&mut data.chats);
        let meta = serde_json::to_string(&*data);
        data.chats = chats;
        let meta = meta?;
        let hash = fingerprint(&meta);
        if hash != w.meta {
            plan.meta = Some((meta, hash));
        }
        Ok(plan)
    }

    /// Writes a plan in one transaction: all of it or nothing. After a
    /// failure the next plan writes everything in memory again.
    pub fn write(&mut self, plan: &Plan) -> rusqlite::Result<()> {
        let result = self.write_rows(plan);
        let w = &mut self.written;
        if result.is_err() {
            *w = Written::default();
            return result;
        }
        for (chat, id) in &plan.deletes {
            if let Some(known) = w.msgs.get_mut(chat) {
                known.remove(id);
            }
        }
        for chat in &plan.gone {
            w.msgs.remove(chat);
            w.chats.remove(chat);
        }
        for r in &plan.rows {
            w.msgs.entry(r.chat.clone()).or_default().insert(r.id.clone(), (r.ts, r.hash));
        }
        for (id, _, hash) in &plan.chats {
            w.chats.insert(id.clone(), *hash);
        }
        if let Some((_, hash)) = &plan.meta {
            w.meta = *hash;
        }
        Ok(())
    }

    fn write_rows(&mut self, plan: &Plan) -> rusqlite::Result<()> {
        let tx = self.conn.transaction()?;
        {
            // The search row goes first, while the message still names it.
            let mut unindex_msg = tx.prepare_cached(
                "DELETE FROM messages_fts WHERE rowid = (SELECT rowid FROM messages WHERE chat = ?1 AND id = ?2)",
            )?;
            let mut unindex_all =
                tx.prepare_cached("DELETE FROM messages_fts WHERE rowid IN (SELECT rowid FROM messages WHERE chat = ?1)")?;
            let mut delete_msg = tx.prepare_cached("DELETE FROM messages WHERE chat = ?1 AND id = ?2")?;
            let mut delete_chat = tx.prepare_cached("DELETE FROM chats WHERE id = ?1")?;
            let mut delete_all = tx.prepare_cached("DELETE FROM messages WHERE chat = ?1")?;
            for op in &plan.ops {
                match op {
                    DiskOp::DeleteMsg { chat, id } => {
                        unindex_msg.execute(params![chat, id])?;
                        delete_msg.execute(params![chat, id])?;
                    }
                    DiskOp::DeleteChat(chat) => {
                        unindex_all.execute([chat])?;
                        delete_all.execute([chat])?;
                        delete_chat.execute([chat])?;
                    }
                    DiskOp::MoveChat { from, to } => {
                        // Rows of `to` that the move replaces.
                        tx.execute(
                            "DELETE FROM messages_fts WHERE rowid IN (SELECT t.rowid FROM messages t
                             JOIN messages f ON f.id = t.id AND f.chat = ?1 WHERE t.chat = ?2)",
                            params![from, to],
                        )?;
                        tx.execute(
                            "UPDATE OR REPLACE messages SET chat = ?2 WHERE chat = ?1",
                            params![from, to],
                        )?;
                        delete_chat.execute([from])?;
                    }
                }
            }
            for chat in &plan.gone {
                unindex_all.execute([chat])?;
                delete_all.execute([chat])?;
                delete_chat.execute([chat])?;
            }
            for (chat, id) in &plan.deletes {
                unindex_msg.execute(params![chat, id])?;
                delete_msg.execute(params![chat, id])?;
            }
            let mut chat = tx.prepare_cached("INSERT OR REPLACE INTO chats (id, json) VALUES (?1, ?2)")?;
            for (id, json, _) in &plan.chats {
                chat.execute(params![id, json])?;
            }
            let mut msg = tx.prepare_cached(
                "INSERT OR REPLACE INTO messages (chat, id, ts, json) VALUES (?1, ?2, ?3, ?4)",
            )?;
            let mut index = tx.prepare_cached("INSERT INTO messages_fts (rowid, body, kind) VALUES (?1, ?2, ?3)")?;
            for r in &plan.rows {
                unindex_msg.execute(params![r.chat, r.id])?;
                msg.execute(params![r.chat, r.id, r.ts, r.json])?;
                if !r.body.is_empty() || !r.kind.is_empty() {
                    index.execute(params![tx.last_insert_rowid(), r.body, r.kind])?;
                }
            }
            if let Some((json, _)) = &plan.meta {
                tx.execute("INSERT OR REPLACE INTO meta (key, json) VALUES ('meta', ?1)", [json])?;
            }
        }
        tx.commit()
    }

    /// Deletes disappearing messages whose time is up, also those no longer
    /// in memory. Returns how many went.
    pub fn purge_expired(&mut self, now: i64) -> rusqlite::Result<usize> {
        let tx = self.conn.transaction()?;
        tx.execute(
            "DELETE FROM messages_fts WHERE rowid IN (SELECT rowid FROM messages
             WHERE json_extract(json, '$.expires') > 0 AND json_extract(json, '$.expires') <= ?1)",
            [now],
        )?;
        let n = tx.execute(
            "DELETE FROM messages WHERE json_extract(json, '$.expires') > 0 AND json_extract(json, '$.expires') <= ?1",
            [now],
        )?;
        tx.commit()?;
        Ok(n)
    }

    /// Plans and writes `data` in one go (tests and the JSON import).
    pub fn save(&mut self, data: &mut Data) -> rusqlite::Result<()> {
        let plan = self.plan(data).map_err(sql_err)?;
        if let Err(e) = self.write(&plan) {
            plan.requeue(data);
            return Err(e);
        }
        Ok(())
    }

    /// Moves the JSON cache of older versions into the database, once.
    pub fn import_json(&mut self, json_path: &Path) {
        if !json_path.exists() || !self.is_empty().unwrap_or(false) {
            return;
        }
        let parsed = std::fs::read(json_path)
            .map_err(|e| e.to_string())
            .and_then(|b| serde_json::from_slice::<Data>(&b).map_err(|e| e.to_string()));
        let mut data = match parsed {
            Ok(d) => d,
            Err(e) => {
                log::warn!("old cache {} unreadable, keeping it: {e}", json_path.display());
                return;
            }
        };
        let n: usize = data.chats.values().map(|c| c.msgs.len()).sum();
        match self.save(&mut data) {
            Ok(()) => {
                log::info!("moved {n} messages from {} into the database", json_path.display());
                // Encrypted (#40): no plain copy is kept.
                if crate::vault::key().is_some() {
                    let _ = std::fs::remove_file(json_path);
                } else {
                    let _ = std::fs::rename(json_path, json_path.with_extension("json.migrated"));
                }
            }
            Err(e) => log::warn!("moving the old cache failed, keeping it: {e}"),
        }
    }
}

/// A message row, from this version or an older one.
fn parse_msg(json: &str) -> serde_json::Result<Msg> {
    let mut value: Value = serde_json::from_str(json)?;
    upgrade_msg(&mut value);
    serde_json::from_value(value)
}

/// Text Hafif shows for media, as `backend::describe` writes it.
fn media_label(kind: &str, file_name: &str) -> String {
    match kind {
        "image" => "📷 Fotoğraf".into(),
        "video" => "🎥 Video".into(),
        "audio" => "🎤 Ses kaydı".into(),
        "document" if file_name.is_empty() => "📄 Belge".into(),
        "document" => format!("📄 {file_name}"),
        "sticker" => "Çıkartma".into(),
        _ => String::new(),
    }
}

/// Turns a message row written by the first SQLite version (media as an
/// object, acks counted from "delivered", reactions by `who`) into the
/// current shape. Rows of this version are left alone; they always carry
/// `seen`.
pub fn upgrade_msg(v: &mut Value) {
    let Some(o) = v.as_object_mut() else { return };
    let media_object = o.get("media").is_some_and(Value::is_object);
    if o.contains_key("seen") && !media_object {
        return;
    }
    // Old: absent = on the server, 1 delivered, 2 read, 3 played.
    let ack = o.get("ack").and_then(Value::as_u64).unwrap_or(0);
    o.insert("ack".into(), (ack + 1).min(crate::store::ACK_READ as u64).into());
    if let Some(Value::Array(reactions)) = o.get_mut("reactions") {
        for r in reactions.iter_mut().filter_map(Value::as_object_mut) {
            if let Some(who) = r.remove("who") {
                r.entry("by").or_insert(who);
            }
        }
    }
    // The sender as WhatsApp addresses them, needed to react and reply.
    if let Some(raw) = o.remove("raw_sender").filter(|r| r.as_str().is_some_and(|r| !r.is_empty())) {
        o.insert("sender_id".into(), raw);
    }
    let Some(Value::Object(media)) = o.remove("media") else { return };
    let str_of = |key: &str| media.get(key).and_then(Value::as_str).unwrap_or("").to_string();
    let num_of = |key: &str| media.get(key).and_then(Value::as_u64).unwrap_or(0);
    let (kind, voice) = match str_of("kind").as_str() {
        "voice" => ("audio".to_string(), true),
        "gif" => ("video".to_string(), false),
        k => (k.to_string(), false),
    };
    let file_name = str_of("file_name");
    // Old rows kept only the caption; the label goes in front like now.
    let caption = o.get("text").and_then(Value::as_str).unwrap_or("").to_string();
    let label = media_label(&kind, &file_name);
    let text = match (label.is_empty(), caption.is_empty()) {
        (true, _) => caption,
        (false, true) => label,
        (false, false) => format!("{label} {caption}"),
    };
    o.insert("text".into(), text.into());
    o.insert("media".into(), kind.into());
    o.insert("voice".into(), voice.into());
    o.insert("seconds".into(), num_of("seconds").into());
    o.insert("mime".into(), str_of("mimetype").into());
    o.insert("file_name".into(), file_name.into());
    o.insert("size".into(), num_of("size").into());
    o.insert("width".into(), num_of("width").into());
    o.insert("height".into(), num_of("height").into());
    o.insert("file".into(), str_of("file").into());
    let preview = Some(str_of("preview")).filter(|p| !p.is_empty()).unwrap_or_else(|| str_of("thumb"));
    o.insert("preview".into(), preview.into());
}

/// Turns a chat row written by the first SQLite version (pin time instead
/// of a flag, -1 for "muted forever", community structure as `kind` and
/// `parent`) into the current shape. Returns whether the row is a community
/// itself.
pub fn upgrade_chat(v: &mut Value) -> bool {
    let Some(o) = v.as_object_mut() else { return false };
    if let Some(pinned) = o.get("pinned").and_then(Value::as_i64) {
        o.insert("pinned".into(), (pinned != 0).into());
    }
    if o.get("muted_until").and_then(Value::as_i64) == Some(-1) {
        o.insert("muted_until".into(), i64::MAX.into());
    }
    if let Some(parent) = o.remove("parent").filter(Value::is_string) {
        o.entry("community").or_insert(parent);
    }
    let kind = o.remove("kind");
    let kind = kind.as_ref().and_then(Value::as_str).unwrap_or("");
    if kind == "announcement" {
        o.insert("announcement".into(), true.into());
    }
    kind == "community"
}

impl crate::ui::Shared {
    /// Writes what changed since the last save. Only working out the changes
    /// holds the data lock; the disk write does not.
    /// Returns whether everything is on disk.
    pub(crate) fn write_cache(&self) -> bool {
        let mut db = self.db.lock().unwrap();
        let Some(db) = db.as_mut() else { return false };
        let plan = match db.plan(&mut self.data.lock().unwrap()) {
            Ok(p) => p,
            Err(e) => {
                log::warn!("cache encode failed: {e}");
                return false;
            }
        };
        if plan.is_empty() {
            return true;
        }
        if let Err(e) = db.write(&plan) {
            log::warn!("cache save failed: {e}");
            plan.requeue(&mut self.data.lock().unwrap());
            self.dirty.store(true, std::sync::atomic::Ordering::Relaxed);
            return false;
        }
        true
    }

    /// Gives back the memory of chats that are not open: each keeps only the
    /// newest messages it had at start, the rest stay on disk and come back
    /// when the chat is opened or scrolled. Saves first, so a chat opened
    /// right after finds every message on disk. Returns the chats trimmed.
    pub fn trim_memory(&self) -> Vec<String> {
        if !self.write_cache() {
            return Vec::new();
        }
        let current = self.current.lock().unwrap().clone();
        let mut data = self.data.lock().unwrap();
        let big: Vec<String> = data
            .chats
            .values()
            .filter(|c| c.id != current && c.msgs.len() > STARTUP_MESSAGES_PER_CHAT)
            .map(|c| c.id.clone())
            .collect();
        for id in &big {
            data.shrink(id, STARTUP_MESSAGES_PER_CHAT);
        }
        drop(data);
        if !big.is_empty() {
            // Changes that came in since the save still get written.
            self.dirty.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        big
    }

    /// Drops disappearing messages whose time is up, in memory and on disk.
    pub fn expire_messages(&self, now: i64) -> bool {
        let changed = self.data.lock().unwrap().expire(now);
        if let Some(db) = self.db.lock().unwrap().as_mut()
            && let Err(e) = db.purge_expired(now)
        {
            log::warn!("removing expired messages failed: {e}");
        }
        changed
    }

    /// Reads up to `limit` messages of `chat` older than `before_ts` (unix
    /// seconds) from disk and puts them into memory, so the chat shows them.
    /// Returns them, oldest first; empty when there is nothing older.
    #[allow(dead_code, reason = "called by the message list when scrolled to the top")]
    pub fn older_msgs(&self, chat: &str, before_ts: i64, limit: usize) -> Vec<Msg> {
        let mut db = self.db.lock().unwrap();
        let Some(db) = db.as_mut() else { return Vec::new() };
        let older = db.older(chat, before_ts, limit).unwrap_or_else(|e| {
            log::warn!("reading older messages failed: {e}");
            Vec::new()
        });
        self.data.lock().unwrap().merge_older(chat, older.clone());
        older
    }

    /// Loads the page of messages before the oldest one of `chat` in memory.
    /// Returns how many were added; 0 when the start of the chat is reached.
    #[allow(dead_code, reason = "called by the message list when scrolled to the top")]
    pub fn load_older(&self, chat: &str, limit: usize) -> usize {
        let count = || self.data.lock().unwrap().chats.get(chat).map_or(0, |c| c.msgs.len());
        let (first, same_second) = {
            let data = self.data.lock().unwrap();
            let Some(c) = data.chats.get(chat) else { return 0 };
            let Some(first) = c.msgs.first().map(|m| m.ts) else { return 0 };
            (first, c.msgs.iter().take_while(|m| m.ts == first).count())
        };
        let before = count();
        // Messages sharing the first one's second are read again and skipped.
        self.older_msgs(chat, first + 1, limit + same_second);
        count().saturating_sub(before)
    }

    /// Folds chats kept under a LID into the chat under its phone number,
    /// once the number is known. The open chat follows along.
    pub fn merge_lid_chats(self: &std::sync::Arc<Self>) {
        let moves = self.data.lock().unwrap().merge_lid_chats();
        if moves.is_empty() {
            return;
        }
        let mut current = self.current.lock().unwrap();
        if let Some((_, to)) = moves.iter().find(|(from, _)| *from == *current) {
            current.clone_from(to);
            let to = slint::SharedString::from(to.as_str());
            self.ui_do(move |app| app.set_current_chat_id(to));
        }
        drop(current);
        self.changed();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::ACK_PENDING;

    fn msg(id: &str, ts: i64) -> Msg {
        Msg {
            id: id.into(),
            sender: "A".into(),
            text: format!("text {id}"),
            ts,
            seen: true,
            ..Default::default()
        }
    }

    fn ids(d: &Data, chat: &str) -> Vec<String> {
        d.chats[chat].msgs.iter().map(|m| m.id.clone()).collect()
    }

    fn reopen(db: &mut Db) -> Data {
        db.load().unwrap()
    }

    #[test]
    fn round_trip_keeps_everything_but_loads_only_recent_messages() {
        let mut db = Db::memory().unwrap();
        let mut d = Data::default();
        d.names.insert("1@s.whatsapp.net".into(), "Ayşe".into());
        d.contacts.insert("1@s.whatsapp.net".into(), "Ayşe Abla".into());
        d.communities.insert("c@g.us".into(), "Site".into());
        d.lid_to_pn.insert("7@lid".into(), "1@s.whatsapp.net".into());
        d.contacts_synced = true;
        let extra = 50;
        // Saved along the way, as the app does, so trimmed ones were written.
        for i in 0..(MAX_MESSAGES_PER_CHAT as i64 + extra) {
            d.add_msg("c", msg(&i.to_string(), 1000 + i));
            if i % 100 == 0 {
                db.save(&mut d).unwrap();
            }
        }
        d.chat_mut("c").pinned = true;
        d.chat_mut("c").muted_until = i64::MAX;
        db.save(&mut d).unwrap();
        assert!(d.spill.is_empty() && d.disk_ops.is_empty());

        assert_eq!(db.count("c").unwrap(), MAX_MESSAGES_PER_CHAT as i64 + extra);
        let loaded = reopen(&mut db);
        let c = &loaded.chats["c"];
        assert_eq!(c.msgs.len(), STARTUP_MESSAGES_PER_CHAT);
        assert_eq!(c.msgs.last().unwrap().id, (MAX_MESSAGES_PER_CHAT as i64 + extra - 1).to_string());
        assert!(c.pinned && c.muted_until == i64::MAX);
        assert_eq!(loaded.contacts["1@s.whatsapp.net"], "Ayşe Abla");
        assert_eq!(loaded.communities["c@g.us"], "Site");
        assert_eq!(loaded.lid_to_pn["7@lid"], "1@s.whatsapp.net");
        assert!(loaded.contacts_synced);

        // Older messages are still there.
        let older = db.recent("c", c.msgs[0].ts, 10).unwrap();
        assert_eq!(older.len(), 10);
        let first_loaded = MAX_MESSAGES_PER_CHAT as i64 + extra - STARTUP_MESSAGES_PER_CHAT as i64;
        assert_eq!(older.last().unwrap().id, (first_loaded - 1).to_string());
    }

    #[test]
    fn forwarded_mark_survives_restart() {
        let mut db = Db::memory().unwrap();
        let mut d = Data::default();
        d.add_msg("c", Msg { forwarded: 6, ..msg("f", 1) });
        d.add_msg("c", msg("plain", 2));
        db.save(&mut d).unwrap();
        let loaded = reopen(&mut db);
        assert_eq!(loaded.chats["c"].msgs[0].forwarded, 6);
        assert_eq!(loaded.chats["c"].msgs[1].forwarded, 0);
    }

    #[test]
    fn wipe_forgets_everything_and_blocked_list_is_kept_until_then() {
        let mut db = Db::memory().unwrap();
        let mut d = Data::default();
        d.add_msg("c", msg("1", 1));
        d.names.insert("c".into(), "Ali".into());
        assert!(d.set_blocked("c", true));
        assert!(!d.set_blocked("c", true));
        db.save(&mut d).unwrap();
        let loaded = reopen(&mut db);
        assert!(loaded.is_blocked("c"));
        db.wipe().unwrap();
        assert_eq!(db.count("c").unwrap(), 0);
        let loaded = reopen(&mut db);
        assert!(loaded.chats.is_empty() && loaded.names.is_empty() && loaded.blocked.is_empty());
    }

    #[test]
    fn expired_messages_are_purged_from_disk() {
        let mut db = Db::memory().unwrap();
        let mut d = Data::default();
        d.add_msg("c", Msg { expires: 100, ..msg("soon", 1) });
        d.add_msg("c", Msg { expires: 900, ..msg("later", 2) });
        d.add_msg("c", msg("keep", 3));
        db.save(&mut d).unwrap();
        assert_eq!(db.purge_expired(500).unwrap(), 1);
        let ids: Vec<String> = db.recent("c", i64::MAX, 10).unwrap().into_iter().map(|m| m.id).collect();
        assert_eq!(ids, ["later", "keep"]);
    }

    #[test]
    fn scheduled_messages_are_kept_edited_and_removed() {
        let mut db = Db::memory().unwrap();
        let a = db.schedule_add("c", "sonra", 200).unwrap();
        let b = db.schedule_add("c", "önce", 100).unwrap();
        db.schedule_add("d", "başka", 150).unwrap();
        let c: Vec<String> = db.scheduled(Some("c")).unwrap().into_iter().map(|s| s.text).collect();
        assert_eq!(c, ["önce", "sonra"]);
        assert_eq!(db.scheduled(None).unwrap().len(), 3);
        db.schedule_update(a, "değişti", 50).unwrap();
        assert_eq!(db.scheduled(Some("c")).unwrap()[0], Scheduled { id: a, chat: "c".into(), text: "değişti".into(), at: 50 });
        db.schedule_remove(b).unwrap();
        assert_eq!(db.scheduled(Some("c")).unwrap().len(), 1);
        db.wipe().unwrap();
        assert!(db.scheduled(None).unwrap().is_empty());
    }

    #[test]
    fn receipts_keep_the_first_time_per_person_and_kind() {
        let mut db = Db::memory().unwrap();
        db.receipt_add("g", "m1", "a", 2, 100).unwrap();
        db.receipt_add("g", "m1", "a", 2, 150).unwrap();
        db.receipt_add("g", "m1", "a", 3, 200).unwrap();
        db.receipt_add("g", "m1", "b", 2, 120).unwrap();
        db.receipt_add("g", "m2", "a", 2, 90).unwrap();
        assert_eq!(
            db.receipts("g", "m1").unwrap(),
            [("a".to_string(), 2, 100), ("b".to_string(), 2, 120), ("a".to_string(), 3, 200)]
        );
        db.wipe().unwrap();
        assert!(db.receipts("g", "m1").unwrap().is_empty());
    }

    #[test]
    fn nothing_changed_writes_nothing() {
        let mut db = Db::memory().unwrap();
        let mut d = Data::default();
        d.add_msg("c", msg("a", 1));
        db.save(&mut d).unwrap();
        assert!(db.plan(&mut d).unwrap().is_empty());
        d.react("c", "a", "", "👍");
        let plan = db.plan(&mut d).unwrap();
        assert_eq!(plan.rows.len(), 1);
        assert!(plan.chats.is_empty() && plan.meta.is_none());
        // After a restart too.
        let mut d = reopen(&mut db);
        assert!(db.plan(&mut d).unwrap().is_empty());
    }

    #[test]
    fn deletes_and_id_swaps_are_written() {
        let mut db = Db::memory().unwrap();
        let mut d = Data::default();
        let mut local = msg("local-1", 5);
        local.from_me = true;
        local.ack = ACK_PENDING;
        d.add_msg("c", msg("a", 1));
        d.add_msg("c", msg("b", 2));
        d.add_msg("c", local);
        d.add_msg("c", msg("z", 9));
        db.save(&mut d).unwrap();

        d.confirm_sent("c", "local-1", "3EB0");
        assert!(d.delete_for_me("c", "b"));
        // Removed some other way: noticed because it is newer than the
        // oldest message in memory.
        d.chats.get_mut("c").unwrap().msgs.retain(|m| m.id != "z");
        db.save(&mut d).unwrap();
        assert_eq!(ids(&reopen(&mut db), "c"), ["a", "3EB0"]);
        assert_eq!(db.count("c").unwrap(), 2);
    }

    #[test]
    fn sends_cut_off_by_closing_load_as_failed() {
        let mut db = Db::memory().unwrap();
        let mut d = Data::default();
        let mut m = msg("local-9", 5);
        m.from_me = true;
        m.ack = ACK_PENDING;
        d.add_msg("c", m);
        db.save(&mut d).unwrap();
        let back = reopen(&mut db);
        assert!(back.chats["c"].msgs[0].failed);
    }

    #[test]
    fn deleted_chat_goes_with_all_its_messages() {
        let mut db = Db::memory().unwrap();
        let mut d = Data::default();
        for i in 0..(MAX_MESSAGES_PER_CHAT as i64 + 5) {
            d.add_msg("c", msg(&i.to_string(), i));
        }
        d.add_msg("keep", msg("k", 1));
        db.save(&mut d).unwrap();
        assert!(d.delete_chat("c"));
        // A message arriving right after makes the chat again.
        d.add_msg("c", msg("new", 10_000));
        db.save(&mut d).unwrap();
        assert_eq!(db.count("c").unwrap(), 1);
        d.chats.remove("keep");
        db.save(&mut d).unwrap();
        let back = reopen(&mut db);
        assert!(!back.chats.contains_key("keep"));
        assert_eq!(db.count("keep").unwrap(), 0);
    }

    #[test]
    fn history_older_than_memory_still_reaches_disk() {
        let mut db = Db::memory().unwrap();
        let mut d = Data::default();
        for i in 0..MAX_MESSAGES_PER_CHAT as i64 {
            d.add_msg("c", msg(&i.to_string(), 100 + i));
        }
        db.save(&mut d).unwrap();
        // Older than everything in memory, as from a history sync.
        d.add_msg("c", msg("ancient", 1));
        assert_eq!(d.chats["c"].msgs.len(), MAX_MESSAGES_PER_CHAT);
        db.save(&mut d).unwrap();
        assert_eq!(db.count("c").unwrap(), MAX_MESSAGES_PER_CHAT as i64 + 1);
        assert_eq!(db.recent("c", 100, 5).unwrap()[0].id, "ancient");
    }

    #[test]
    fn older_messages_come_back_into_memory() {
        let mut db = Db::memory().unwrap();
        let mut d = Data::default();
        let total = MAX_MESSAGES_PER_CHAT as i64 + 30;
        for i in 0..total {
            d.add_msg("c", msg(&i.to_string(), i / 2));
        }
        db.save(&mut d).unwrap();
        let mut d = reopen(&mut db);
        let first = d.chats["c"].msgs[0].ts;
        let older = db.older("c", first + 1, total as usize).unwrap();
        assert_eq!(d.merge_older("c", older), total as usize - STARTUP_MESSAGES_PER_CHAT);
        let msgs = &d.chats["c"].msgs;
        assert_eq!(msgs.len(), total as usize);
        assert!(msgs.windows(2).all(|w| w[0].ts <= w[1].ts));
        assert_eq!(msgs[0].id, "0");
        // Read back, they need no writing.
        assert!(db.plan(&mut d).unwrap().is_empty());
    }

    #[test]
    fn a_merged_chat_takes_its_older_messages_along() {
        let mut db = Db::memory().unwrap();
        let mut d = Data::default();
        d.add_msg("1@lid", msg("a", 1));
        d.add_msg("1@lid", msg("b", 2));
        d.chat_mut("1@lid").unread = 2;
        d.add_msg("9@s.whatsapp.net", msg("b", 2));
        d.add_msg("9@s.whatsapp.net", msg("c", 3));
        d.chat_mut("9@s.whatsapp.net").unread = 1;
        db.save(&mut d).unwrap();
        assert!(d.learn_lid("1@lid", "9@s.whatsapp.net"));
        assert!(!d.learn_lid("1@lid", "9@s.whatsapp.net"));
        assert_eq!(d.merge_lid_chats(), vec![("1@lid".to_string(), "9@s.whatsapp.net".to_string())]);
        assert_eq!(d.chats["9@s.whatsapp.net"].unread, 3);
        db.save(&mut d).unwrap();
        let back = reopen(&mut db);
        assert!(!back.chats.contains_key("1@lid"));
        assert_eq!(ids(&back, "9@s.whatsapp.net"), ["a", "b", "c"]);
        assert_eq!(db.count("1@lid").unwrap(), 0);
        assert_eq!(db.count("9@s.whatsapp.net").unwrap(), 3);
    }

    #[test]
    fn old_json_cache_is_moved_in_once() {
        let dir = std::env::temp_dir().join(format!("hafif-db-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let json = dir.join("chats.json");
        std::fs::write(
            &json,
            r#"{"chats":{"1@g.us":{"id":"1@g.us","name":"Grup","msgs":[{"id":"a","from_me":false,"sender":"A","text":"selam","ts":3,"seen":true,"ack":1}],"unread":2,"last_ts":3,"pinned":true}},"names":{"x":"Mert"},"communities":{"c@g.us":"Site"},"stickers":["s1"]}"#,
        )
        .unwrap();
        let (db, d) = open(&dir);
        assert!(db.is_some());
        assert!(!json.exists());
        assert!(dir.join("chats.json.migrated").exists());
        assert_eq!(d.chats["1@g.us"].msgs[0].text, "selam");
        assert_eq!(d.chats["1@g.us"].unread, 2);
        assert!(d.chats["1@g.us"].pinned);
        assert_eq!(d.names["x"], "Mert");
        assert_eq!(d.communities["c@g.us"], "Site");
        assert_eq!(d.stickers, ["s1"]);
        drop(db);
        // A second start finds the database and leaves a new JSON file alone.
        std::fs::write(&json, "{}").unwrap();
        let (_, d) = open(&dir);
        assert_eq!(d.chats.len(), 1);
        assert!(json.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Rows as the first SQLite version (with the liquid glass UI) wrote them.
    fn old_rows(db: &Db) {
        let chats = [
            (
                "905551@s.whatsapp.net",
                r#"{"archived":false,"id":"905551@s.whatsapp.net","kind":"plain","last_ts":30,"muted_until":-1,"name":"Ali","parent":null,"pic_id":"123","pinned":1712345678,"read_only":false,"unread":1}"#,
            ),
            (
                "100@g.us",
                r#"{"id":"100@g.us","kind":"community","name":"Site Sakinleri","last_ts":0,"pinned":0}"#,
            ),
            (
                "101@g.us",
                r#"{"id":"101@g.us","kind":"announcement","parent":"100@g.us","name":"Site Sakinleri","last_ts":5,"pinned":0,"read_only":true}"#,
            ),
        ];
        for (id, json) in chats {
            db.conn.execute("INSERT INTO chats (id, json) VALUES (?1, ?2)", params![id, json]).unwrap();
        }
        let msgs = [
            (
                "905551@s.whatsapp.net",
                "p1",
                10,
                r#"{"id":"p1","from_me":true,"sender":"Sen","text":"","ts":10,"failed":false,"media":{"kind":"image","mimetype":"image/jpeg","size":87887,"width":900,"height":992,"seconds":0,"animated":false,"thumb":"/x/p1.thumb.jpg","preview":"/x/p1.preview.jpg","file":"/x/p1.jpg","remote":{"direct_path":"/o1","media_key":"c8","file_enc_sha256":"a6","file_sha256":"30","file_length":87887}},"ack":2}"#,
            ),
            (
                "905551@s.whatsapp.net",
                "v1",
                11,
                r#"{"id":"v1","from_me":false,"sender":"Ali","sender_id":"905551@s.whatsapp.net","raw_sender":"777@lid","text":"","ts":11,"failed":false,"media":{"kind":"voice","mimetype":"audio/ogg; codecs=opus","size":11154,"seconds":4,"file":"/x/v1.ogg"},"reactions":[{"who":"","emoji":"👍"}]}"#,
            ),
            (
                "905551@s.whatsapp.net",
                "d1",
                12,
                r#"{"id":"d1","from_me":false,"sender":"Ali","text":"bak","ts":12,"media":{"kind":"document","mimetype":"application/pdf","file_name":"rapor.pdf","size":1258291}}"#,
            ),
            (
                "905551@s.whatsapp.net",
                "t1",
                13,
                r#"{"id":"t1","from_me":true,"sender":"Sen","text":"selam","ts":13,"ack":3,"edited":true,"quote":{"id":"d1","sender":"Ali","sender_jid":"777@lid","from_me":false,"text":"bak"}}"#,
            ),
            (
                "101@g.us",
                "g1",
                5,
                r#"{"id":"g1","from_me":false,"sender":"Yönetim","text":"Duyuru","ts":5,"deleted":false}"#,
            ),
        ];
        for (chat, id, ts, json) in msgs {
            db.conn
                .execute(
                    "INSERT INTO messages (chat, id, ts, json) VALUES (?1, ?2, ?3, ?4)",
                    params![chat, id, ts, json],
                )
                .unwrap();
        }
        db.conn
            .execute(
                "INSERT INTO meta (key, json) VALUES ('meta', ?1)",
                [r#"{"names":{"905551@s.whatsapp.net":"Ali"},"lid_to_pn":{"777@lid":"905551@s.whatsapp.net"},"contacts":{"905551@s.whatsapp.net":"Ali Veli"},"contacts_synced":true}"#],
            )
            .unwrap();
    }

    #[test]
    fn rows_of_the_first_sqlite_version_load() {
        let mut db = Db::memory().unwrap();
        old_rows(&db);
        let mut d = db.load().unwrap();
        assert_eq!(d.chats.len(), 3);
        assert_eq!(d.lid_to_pn["777@lid"], "905551@s.whatsapp.net");
        assert!(d.contacts_synced);
        assert_eq!(d.communities["100@g.us"], "Site Sakinleri");

        let dm = &d.chats["905551@s.whatsapp.net"];
        assert!(dm.pinned);
        assert!(dm.is_muted(i64::MAX - 1));
        assert_eq!(dm.display_name(), "Ali");
        assert_eq!(dm.msgs.len(), 4);
        let photo = &dm.msgs[0];
        assert_eq!((photo.media.as_str(), photo.text.as_str()), ("image", "📷 Fotoğraf"));
        assert_eq!((photo.width, photo.height, photo.size), (900, 992, 87887));
        assert_eq!(photo.mime, "image/jpeg");
        assert_eq!((photo.file.as_str(), photo.preview.as_str()), ("/x/p1.jpg", "/x/p1.preview.jpg"));
        assert_eq!(photo.ack, crate::store::ACK_READ, "old 2 (read) is now 3");
        let voice = &dm.msgs[1];
        assert!(voice.voice && voice.media == "audio" && voice.seconds == 4);
        assert_eq!(voice.sender_id, "777@lid");
        assert_eq!(voice.reactions[0].by, "");
        assert_eq!(d.sender_name(voice), "Ali Veli", "found through the LID's number");
        assert_eq!(voice.preview(), "🎤 Sesli mesaj (0:04)");
        let doc = &dm.msgs[2];
        assert_eq!(doc.text, "📄 rapor.pdf bak");
        assert_eq!(doc.file_name, "rapor.pdf");
        let text = &dm.msgs[3];
        assert_eq!((text.ack, text.edited), (crate::store::ACK_READ, true));
        assert_eq!(text.quote.as_ref().unwrap().text, "bak");

        let ann = &d.chats["101@g.us"];
        assert!(ann.announcement);
        assert_eq!(ann.community.as_deref(), Some("100@g.us"));
        assert_eq!(ann.msgs[0].ack, crate::store::ACK_SENT);

        // Loaded rows are not rewritten until they change; then in the new shape.
        let plan = db.plan(&mut d).unwrap();
        assert!(plan.rows.is_empty() && plan.deletes.is_empty() && plan.gone.is_empty());
        d.edit("905551@s.whatsapp.net", "t1", "selamlar");
        db.save(&mut d).unwrap();
        let back = reopen(&mut db);
        assert_eq!(back.chats["905551@s.whatsapp.net"].msgs[3].text, "selamlar");
        assert_eq!(back.chats["905551@s.whatsapp.net"].msgs[3].ack, crate::store::ACK_READ);
    }

    #[test]
    fn current_rows_are_not_upgraded() {
        let m = Msg { id: "x".into(), ack: crate::store::ACK_DELIVERED, seen: true, ..Default::default() };
        let mut v = serde_json::to_value(&m).unwrap();
        upgrade_msg(&mut v);
        assert_eq!(serde_json::from_value::<Msg>(v).unwrap().ack, crate::store::ACK_DELIVERED);
        let c = Chat { id: "c".into(), pinned: true, muted_until: 77, ..Default::default() };
        let mut v = serde_json::to_value(&c).unwrap();
        assert!(!upgrade_chat(&mut v));
        let back: Chat = serde_json::from_value(v).unwrap();
        assert!(back.pinned && back.muted_until == 77);
    }

    #[test]
    fn shared_saves_loads_older_and_follows_merges() {
        use std::sync::atomic::Ordering;
        let dir = std::env::temp_dir().join(format!("hafif-shared-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let total = MAX_MESSAGES_PER_CHAT + 25;
        {
            let s = crate::ui::Shared::new(slint::Weak::default(), dir.join("chats.json"));
            let mut d = s.data.lock().unwrap();
            for i in 0..total {
                d.add_msg("1@lid", msg(&i.to_string(), i as i64));
            }
            drop(d);
            s.dirty.store(true, Ordering::Relaxed);
            s.save_if_dirty();
        }
        let s = crate::ui::Shared::new(slint::Weak::default(), dir.join("chats.json"));
        assert_eq!(s.data.lock().unwrap().chats["1@lid"].msgs.len(), STARTUP_MESSAGES_PER_CHAT);
        assert_eq!(s.load_older("1@lid", MAX_MESSAGES_PER_CHAT - STARTUP_MESSAGES_PER_CHAT), MAX_MESSAGES_PER_CHAT - STARTUP_MESSAGES_PER_CHAT);
        assert_eq!(s.load_older("1@lid", 10), 10);
        assert_eq!(s.load_older("1@lid", 100), 15);
        assert_eq!(s.load_older("1@lid", 100), 0, "start of the chat");
        assert_eq!(s.data.lock().unwrap().chats["1@lid"].msgs.len(), total);

        *s.current.lock().unwrap() = "1@lid".into();
        s.data.lock().unwrap().learn_lid("1@lid", "9@s.whatsapp.net");
        s.merge_lid_chats();
        assert_eq!(*s.current.lock().unwrap(), "9@s.whatsapp.net");
        s.save_if_dirty();
        drop(s);
        let s = crate::ui::Shared::new(slint::Weak::default(), dir.join("chats.json"));
        let d = s.data.lock().unwrap();
        assert!(!d.chats.contains_key("1@lid"));
        assert_eq!(d.chats["9@s.whatsapp.net"].msgs.len(), STARTUP_MESSAGES_PER_CHAT);
        drop(d);
        drop(s);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn found(db: &Db, q: &str, kind: &str, chat: Option<&str>) -> Vec<String> {
        db.search(q, kind, chat, 0, 50).unwrap().into_iter().map(|f| f.msg.id).collect()
    }

    #[test]
    fn search_follows_every_save() {
        let mut db = Db::memory().unwrap();
        let mut d = Data::default();
        let text = |id: &str, ts, t: &str| Msg { text: t.into(), ..msg(id, ts) };
        d.add_msg("a", text("1", 1, "Yarın IŞIK'ta buluşalım"));
        d.add_msg("a", text("2", 2, "ışıklar yanıyor"));
        d.add_msg("b", text("3", 3, "Isik geldi mi?"));
        d.add_msg("b", Msg { media: "image".into(), file_name: "tatil.jpg".into(), ..msg("4", 4) });
        d.add_msg("b", text("5", 5, "bak https://ornek.com/isik"));
        db.save(&mut d).unwrap();
        // Turkish letters either way, word starts, newest first.
        assert_eq!(found(&db, "ışık", "", None), ["5", "3", "2", "1"]);
        assert_eq!(found(&db, "ISIK bulus", "", None), ["1"]);
        assert_eq!(found(&db, "ışık", "", Some("a")), ["2", "1"]);
        assert_eq!(found(&db, "ık", "", None), Vec::<String>::new(), "not inside a word");
        assert_eq!(found(&db, "", "image", None), ["4"]);
        assert_eq!(found(&db, "tatil", "image", None), ["4"]);
        assert_eq!(found(&db, "isik", "link", None), ["5"]);
        assert!(found(&db, "  ", "", None).is_empty());

        // An edit replaces what is found.
        d.chats.get_mut("a").unwrap().msgs[1].text = "karanlık".into();
        db.save(&mut d).unwrap();
        assert_eq!(found(&db, "ışık", "", Some("a")), ["1"]);
        assert_eq!(found(&db, "karanlik", "", None), ["2"]);
        // Deleted for everyone: nothing left to find.
        d.chats.get_mut("a").unwrap().msgs[0].deleted = true;
        db.save(&mut d).unwrap();
        assert!(found(&db, "bulus", "", None).is_empty());
        // Removed and moved.
        d.delete_for_me("b", "3");
        db.save(&mut d).unwrap();
        assert_eq!(found(&db, "isik", "", None), ["5"]);
        d.delete_chat("b");
        db.save(&mut d).unwrap();
        assert!(found(&db, "", "image", None).is_empty());
        let rows: i64 = db.conn.query_row("SELECT COUNT(*) FROM messages_fts", [], |r| r.get(0)).unwrap();
        assert_eq!(rows, 1, "only karanlık is left");
        db.wipe().unwrap();
        assert!(found(&db, "karanlik", "", None).is_empty());
    }

    #[test]
    fn messages_of_older_versions_get_indexed_once() {
        let mut db = Db::memory().unwrap();
        db.conn
            .execute(
                "INSERT INTO messages (chat, id, ts, json) VALUES ('c', 'old', 1, ?1)",
                [serde_json::to_string(&Msg { text: "çok eski bir mesaj".into(), ..msg("old", 1) }).unwrap()],
            )
            .unwrap();
        db.conn.execute_batch("DROP TABLE messages_fts").unwrap();
        db.init_search().unwrap();
        assert_eq!(found(&db, "cok eski", "", None), ["old"]);
        db.init_search().unwrap();
        let rows: i64 = db.conn.query_row("SELECT COUNT(*) FROM messages_fts", [], |r| r.get(0)).unwrap();
        assert_eq!(rows, 1);
    }

    #[test]
    fn search_in_a_hundred_thousand_messages_is_quick() {
        let mut db = Db::memory().unwrap();
        let words = ["merhaba", "akşam", "toplantı", "yarın", "fatura", "doğum", "günü", "kutlu", "olsun", "çay"];
        let tx = db.conn.transaction().unwrap();
        {
            let mut put = tx.prepare("INSERT INTO messages (chat, id, ts, json) VALUES (?1, ?2, ?3, ?4)").unwrap();
            let mut index = tx.prepare("INSERT INTO messages_fts (rowid, body, kind) VALUES (?1, ?2, ?3)").unwrap();
            for i in 0..100_000usize {
                let text = format!("{} {} {} {i}", words[i % 10], words[(i / 10) % 10], words[(i / 100) % 10]);
                let m = Msg { text, ..msg(&i.to_string(), i as i64) };
                put.execute(params![format!("c{}", i % 300), m.id, m.ts, serde_json::to_string(&m).unwrap()]).unwrap();
                index.execute(params![tx.last_insert_rowid(), crate::search::body(&m), ""]).unwrap();
            }
        }
        tx.commit().unwrap();
        for q in ["fatura", "dogum gunu", "toplanti yarin", "c", "99999"] {
            let started = std::time::Instant::now();
            let hits = db.search(q, "", None, 0, 50).unwrap();
            let took = started.elapsed();
            assert!(!hits.is_empty(), "{q}");
            // Debug build here; release is several times faster.
            assert!(took < std::time::Duration::from_millis(300), "{q}: {took:?}");
            eprintln!("{q}: {} in {took:?}", hits.len());
        }
    }

    #[test]
    fn chats_left_behind_give_their_messages_back() {
        let dir = std::env::temp_dir().join(format!("hafif-trim-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let s = crate::ui::Shared::new(slint::Weak::default(), dir.join("chats.json"));
        {
            let mut d = s.data.lock().unwrap();
            for i in 0..300 {
                d.add_msg("a", msg(&format!("a{i}"), i));
                d.add_msg("b", msg(&format!("b{i}"), i));
            }
            d.add_msg("c", msg("c0", 1));
        }
        *s.current.lock().unwrap() = "b".into();
        // Not yet on disk: saved before anything leaves memory.
        assert_eq!(s.trim_memory(), ["a"]);
        {
            let d = s.data.lock().unwrap();
            assert_eq!(d.chats["a"].msgs.len(), STARTUP_MESSAGES_PER_CHAT);
            assert_eq!(d.chats["a"].msgs[0].id, format!("a{}", 300 - STARTUP_MESSAGES_PER_CHAT));
            assert_eq!(d.chats["b"].msgs.len(), 300, "the open chat keeps its messages");
            assert_eq!(d.chats["c"].msgs.len(), 1);
        }
        // An edit that comes in after the trim to a message that left still
        // reaches the disk.
        s.data.lock().unwrap().spill.iter_mut().find(|(_, m)| m.id == "a5").unwrap().1.text = "düzeltildi".into();
        s.save_if_dirty();
        // Scrolling back brings them all from disk, in order.
        assert_eq!(s.load_older("a", 1000), 300 - STARTUP_MESSAGES_PER_CHAT);
        let d = s.data.lock().unwrap();
        let ids: Vec<String> = d.chats["a"].msgs.iter().map(|m| m.id.clone()).collect();
        assert_eq!(ids, (0..300).map(|i| format!("a{i}")).collect::<Vec<_>>());
        assert_eq!(d.chats["a"].msgs[5].text, "düzeltildi");
        drop(d);
        // Read back and left again: trimmed again.
        assert_eq!(s.trim_memory(), ["a"]);
        drop(s);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Loads a copy of a real cache: `HAFIF_CHECK_DIR=/copy cargo test
    /// real_cache -- --ignored --nocapture`. The copy is written to.
    #[test]
    #[ignore]
    fn real_cache_loads_completely() {
        let Some(dir) = std::env::var_os("HAFIF_CHECK_DIR") else { return };
        let dir = std::path::PathBuf::from(dir);
        let mut db = Db::open(&dir.join("hafif.db")).unwrap();
        let rows: i64 = db.conn.query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0)).unwrap();
        let chat_rows: i64 = db.conn.query_row("SELECT COUNT(*) FROM chats", [], |r| r.get(0)).unwrap();
        let mut unreadable = 0;
        {
            let mut stmt = db.conn.prepare("SELECT json FROM messages").unwrap();
            let all = stmt.query_map([], |r| r.get::<_, String>(0)).unwrap();
            for json in all {
                if parse_msg(&json.unwrap()).is_err() {
                    unreadable += 1;
                }
            }
        }
        let mut d = db.load().unwrap();
        let in_memory: usize = d.chats.values().map(|c| c.msgs.len()).sum();
        let media = d.chats.values().flat_map(|c| &c.msgs).filter(|m| !m.media.is_empty()).count();
        println!(
            "chat rows {chat_rows}, chats loaded {}, message rows {rows}, unreadable {unreadable}, in memory {in_memory}, media {media}, lids known {}",
            d.chats.len(),
            d.lid_to_pn.len()
        );
        let moves = d.merge_lid_chats();
        println!("lid chats merged: {}", moves.len());
        db.save(&mut d).unwrap();
        let rows_after: i64 = db.conn.query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0)).unwrap();
        let orphans: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM messages WHERE chat NOT IN (SELECT id FROM chats)", [], |r| {
                r.get(0)
            })
            .unwrap();
        let back = db.load().unwrap();
        let in_memory_after: usize = back.chats.values().map(|c| c.msgs.len()).sum();
        println!(
            "after merge+save: chats {}, message rows {rows_after}, orphan rows {orphans}, in memory {in_memory_after}",
            back.chats.len()
        );
        assert_eq!(unreadable, 0);
    }
}
