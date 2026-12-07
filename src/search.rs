//! Message search over the whole cache with an SQLite FTS5 index.
//!
//! `msg_fts` holds one row per message row (same rowid) with the words of
//! its text, voice-note transcript and document name. Triggers on
//! `messages` keep it in step with every insert, edit and delete, so no
//! code path that writes messages has to remember it. The first start of a
//! version with search fills it from the messages already kept.
//!
//! Matching ignores case and accents, Turkish ones included: the tokenizer
//! (`unicode61 remove_diacritics 2`) folds ş/ç/ğ/ö/ü and case, and the
//! dotless ı, which has no accent to take off, is written as i on both
//! sides. So "ışık", "IŞIK", "isik" and "İşık" all find each other. Every
//! word typed is a prefix: "kah tok" finds "kahve, tokyo'da".

use rusqlite::{Connection, params};

use crate::store::Msg;

/// The words of a message that are searched, from its JSON row. Deleted
/// messages are left out.
const BODY: &str = "replace(replace(trim(coalesce(json_extract(new.json, '$.text'), '') || ' ' || coalesce(json_extract(new.json, '$.transcript'), '') || ' ' || coalesce(json_extract(new.json, '$.file_name'), '')), 'ı', 'i'), 'İ', 'i')";
const SEARCHABLE: &str = "coalesce(json_extract(new.json, '$.deleted'), 0) = 0";

/// Creates the index and its triggers, and fills it the first time.
pub fn init(conn: &Connection) -> rusqlite::Result<()> {
    // An INSERT OR REPLACE that replaces a row must run the delete trigger
    // for the row it replaces.
    conn.pragma_update(None, "recursive_triggers", "ON")?;
    let existed: bool = conn.query_row(
        "SELECT COUNT(*) > 0 FROM sqlite_master WHERE type = 'table' AND name = 'msg_fts'",
        [],
        |r| r.get(0),
    )?;
    let body = BODY;
    let when = SEARCHABLE;
    conn.execute_batch(&format!(
        "CREATE VIRTUAL TABLE IF NOT EXISTS msg_fts USING fts5(
             body, ts UNINDEXED, tokenize = 'unicode61 remove_diacritics 2'
         );
         CREATE TRIGGER IF NOT EXISTS msg_fts_insert AFTER INSERT ON messages WHEN {when} BEGIN
             INSERT INTO msg_fts (rowid, body, ts) VALUES (new.rowid, {body}, new.ts);
         END;
         CREATE TRIGGER IF NOT EXISTS msg_fts_delete AFTER DELETE ON messages BEGIN
             DELETE FROM msg_fts WHERE rowid = old.rowid;
         END;
         CREATE TRIGGER IF NOT EXISTS msg_fts_update AFTER UPDATE OF json, ts ON messages BEGIN
             DELETE FROM msg_fts WHERE rowid = old.rowid;
             INSERT INTO msg_fts (rowid, body, ts) SELECT new.rowid, {body}, new.ts WHERE {when};
         END;"
    ))?;
    if !existed {
        let started = std::time::Instant::now();
        let body = BODY.replace("new.", "");
        let when = SEARCHABLE.replace("new.", "");
        let n = conn.execute(
            &format!("INSERT INTO msg_fts (rowid, body, ts) SELECT rowid, {body}, ts FROM messages WHERE {when}"),
            [],
        )?;
        log::info!("Arama dizini kuruldu: {n} mesaj, {} ms", started.elapsed().as_millis());
    }
    Ok(())
}

/// One message found.
#[derive(Clone, Debug)]
pub struct Hit {
    pub chat: String,
    pub msg: Msg,
}

/// Lower case with Turkish rules, and the accents of Latin letters taken
/// off, one character for one: what both the index and the query see.
pub fn fold_char(c: char) -> char {
    match c {
        'I' | 'İ' | 'ı' | 'i' | 'î' | 'Î' | 'ï' | 'Ï' | 'í' | 'Í' | 'ì' | 'Ì' => 'i',
        'ş' | 'Ş' | 'ś' | 'Ś' | 'š' | 'Š' => 's',
        'ç' | 'Ç' | 'ć' | 'Ć' | 'č' | 'Č' => 'c',
        'ğ' | 'Ğ' => 'g',
        'ö' | 'Ö' | 'ô' | 'Ô' | 'ó' | 'Ó' | 'ò' | 'Ò' | 'õ' | 'Õ' => 'o',
        'ü' | 'Ü' | 'û' | 'Û' | 'ú' | 'Ú' | 'ù' | 'Ù' => 'u',
        'â' | 'Â' | 'á' | 'Á' | 'à' | 'À' | 'ä' | 'Ä' | 'ã' | 'Ã' | 'å' | 'Å' => 'a',
        'é' | 'É' | 'è' | 'È' | 'ê' | 'Ê' | 'ë' | 'Ë' => 'e',
        'ñ' | 'Ñ' => 'n',
        _ => c.to_lowercase().next().unwrap_or(c),
    }
}

/// The words of a query, folded.
pub fn words(query: &str) -> Vec<String> {
    query
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(|w| w.chars().map(fold_char).collect())
        .collect()
}

/// FTS5 query: every word as a prefix, all of them needed.
fn fts_query(words: &[String]) -> String {
    words.iter().map(|w| format!("\"{w}\"*")).collect::<Vec<_>>().join(" ")
}

/// Messages matching `query`, best first: how well the words match, a bit
/// less for each month of age. A query without a word of two letters finds
/// nothing (one letter would match half of everything).
pub fn run(conn: &Connection, query: &str, limit: usize) -> rusqlite::Result<Vec<Hit>> {
    let words = words(query);
    if words.iter().map(|w| w.chars().count()).max().unwrap_or(0) < 2 {
        return Ok(Vec::new());
    }
    let now = chrono::Utc::now().timestamp();
    let mut stmt = conn.prepare_cached(
        "SELECT m.chat, m.json FROM (
             SELECT rowid AS r, bm25(msg_fts) + (?2 - ts) / 10368000.0 AS score
             FROM msg_fts WHERE msg_fts MATCH ?1 ORDER BY score LIMIT ?3
         ) AS f JOIN messages AS m ON m.rowid = f.r ORDER BY f.score",
    )?;
    let rows = stmt.query_map(params![fts_query(&words), now, limit as i64], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (chat, json) = row?;
        match serde_json::from_str::<Msg>(&json) {
            Ok(msg) => out.push(Hit { chat, msg }),
            Err(e) => log::warn!("message in cache unreadable: {e}"),
        }
    }
    Ok(out)
}

/// A piece of `text` around the first word that starts with one of
/// `words`: the part before it (shortened, with "…"), the matched part and
/// the rest. `None` when no word matches.
pub fn snippet(text: &str, words: &[String]) -> Option<(String, String, String)> {
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let folded: Vec<char> = chars.iter().map(|&(_, c)| fold_char(c)).collect();
    let mut best: Option<(usize, usize)> = None;
    for w in words {
        let w: Vec<char> = w.chars().collect();
        if w.is_empty() {
            continue;
        }
        let found = (0..folded.len().saturating_sub(w.len() - 1)).find(|&i| {
            (i == 0 || !folded[i - 1].is_alphanumeric()) && folded[i..i + w.len()] == w[..]
        });
        if let Some(i) = found {
            if best.is_none_or(|(b, _)| i < b) {
                best = Some((i, w.len()));
            }
        }
    }
    let (start, len) = best?;
    let byte = |i: usize| chars.get(i).map_or(text.len(), |&(b, _)| b);
    let flat = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut before = flat(&text[..byte(start)]);
    const KEEP: usize = 24;
    if before.chars().count() > KEEP {
        let tail: String = before.chars().rev().take(KEEP).collect::<Vec<_>>().into_iter().rev().collect();
        // Start at a word rather than in the middle of one.
        let tail = match tail.find(' ') {
            Some(i) if i + 1 < tail.len() => tail[i + 1..].to_string(),
            _ => tail,
        };
        before = format!("…{tail}");
    }
    if !before.is_empty() && text[..byte(start)].ends_with(char::is_whitespace) {
        before.push(' ');
    }
    let hit = text[byte(start)..byte(start + len)].to_string();
    let rest = &text[byte(start + len)..];
    let mut after: String = flat(rest).chars().take(160).collect();
    if rest.starts_with(char::is_whitespace) && !after.is_empty() {
        after.insert(0, ' ');
    }
    Some((before, hit, after))
}

/// Which text of a message matched, and the snippet of it; the plain text
/// cut short when no word is found in any (a match in the middle of a
/// word the tokenizer split differently).
pub fn msg_snippet(m: &Msg, words: &[String]) -> (String, String, String) {
    for text in [&m.text, &m.transcript, &m.file_name] {
        if let Some(s) = snippet(text, words) {
            return s;
        }
    }
    let text = if m.text.is_empty() { &m.file_name } else { &m.text };
    (String::new(), String::new(), text.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(160).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;
    use crate::store::{Chat, Data};

    fn msg(id: &str, ts: i64, text: &str) -> Msg {
        Msg { id: id.into(), ts, text: text.into(), sender: "A".into(), ..Default::default() }
    }

    fn db_with(msgs: &[(&str, Msg)]) -> (Db, Data) {
        let mut db = Db::memory().unwrap();
        let mut data = Data::default();
        for (chat, m) in msgs {
            let c = data.chats.entry(chat.to_string()).or_insert_with(|| Chat { id: chat.to_string(), ..Default::default() });
            c.last_ts = c.last_ts.max(m.ts);
            c.msgs.push(m.clone());
        }
        db.save(&mut data).unwrap();
        (db, data)
    }

    fn ids(db: &Db, q: &str) -> Vec<String> {
        let mut v: Vec<String> = db.search(q, 50).unwrap().into_iter().map(|h| h.msg.id).collect();
        v.sort();
        v
    }

    #[test]
    fn turkish_letters_and_case_do_not_matter() {
        let (db, _) = db_with(&[
            ("a", msg("1", 10, "Işık yandı mı?")),
            ("a", msg("2", 20, "İstanbul'a gidiyoruz")),
            ("b", msg("3", 30, "şeker ÇİÇEK göl")),
            ("b", msg("4", 40, "başka bir şey")),
        ]);
        assert_eq!(ids(&db, "isik"), ["1"]);
        assert_eq!(ids(&db, "IŞIK"), ["1"]);
        assert_eq!(ids(&db, "ışık"), ["1"]);
        assert_eq!(ids(&db, "istanbul"), ["2"]);
        assert_eq!(ids(&db, "ıstanbul"), ["2"]);
        assert_eq!(ids(&db, "cicek"), ["3"]);
        assert_eq!(ids(&db, "Seker gol"), ["3"]);
    }

    #[test]
    fn words_are_prefixes_and_all_needed() {
        let (db, _) = db_with(&[
            ("a", msg("1", 10, "kahve içelim mi yarın")),
            ("a", msg("2", 20, "kahvaltı hazır")),
            ("a", msg("3", 30, "yarın görüşürüz")),
        ]);
        assert_eq!(ids(&db, "kahv"), ["1", "2"]);
        assert_eq!(ids(&db, "kah yar"), ["1"]);
        assert_eq!(ids(&db, "k"), Vec::<String>::new());
        assert_eq!(ids(&db, "\"*) OR ("), Vec::<String>::new());
    }

    #[test]
    fn index_follows_edits_deletes_and_new_messages() {
        let (mut db, mut data) = db_with(&[("a", msg("1", 10, "eski metin")), ("a", msg("2", 20, "ikinci"))]);
        assert_eq!(ids(&db, "eski"), ["1"]);

        // Edited.
        data.chats.get_mut("a").unwrap().msgs[0].text = "yeni metin".into();
        db.save(&mut data).unwrap();
        assert!(ids(&db, "eski").is_empty());
        assert_eq!(ids(&db, "yeni"), ["1"]);

        // Deleted for everyone: still a row, no longer found.
        data.chats.get_mut("a").unwrap().msgs[0].deleted = true;
        db.save(&mut data).unwrap();
        assert!(ids(&db, "yeni").is_empty());

        // New one, and one removed from memory.
        data.chats.get_mut("a").unwrap().msgs.push(msg("3", 30, "üçüncü mesaj"));
        db.save(&mut data).unwrap();
        assert_eq!(ids(&db, "ucuncu"), ["3"]);
        data.chats.get_mut("a").unwrap().msgs.retain(|m| m.id != "3");
        db.save(&mut data).unwrap();
        assert!(ids(&db, "ucuncu").is_empty());

        // Whole chat gone.
        data.chats.remove("a");
        db.save(&mut data).unwrap();
        assert!(ids(&db, "ikinci").is_empty());
    }

    #[test]
    fn transcripts_and_document_names_are_found() {
        let mut voice = msg("1", 10, "");
        voice.media = "audio".into();
        voice.transcript = "toplantı saat üçte".into();
        let mut doc = msg("2", 20, "");
        doc.media = "document".into();
        doc.file_name = "Fatura_Aralık.pdf".into();
        let (db, _) = db_with(&[("a", voice), ("a", doc)]);
        assert_eq!(ids(&db, "toplanti"), ["1"]);
        assert_eq!(ids(&db, "aralik"), ["2"]);
    }

    #[test]
    fn existing_messages_are_indexed_once_on_upgrade() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hafif.db");
        {
            let mut db = Db::open(&path).unwrap();
            let mut data = Data::default();
            data.chats.insert("a".into(), Chat { id: "a".into(), last_ts: 10, msgs: vec![msg("1", 10, "merhaba dünya")], ..Default::default() });
            db.save(&mut data).unwrap();
        }
        // As an older version left it: no index.
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("DROP TRIGGER msg_fts_insert; DROP TRIGGER msg_fts_delete; DROP TRIGGER msg_fts_update; DROP TABLE msg_fts;").unwrap();
        drop(conn);
        let db = Db::open(&path).unwrap();
        assert_eq!(ids(&db, "dunya"), ["1"]);
    }

    #[test]
    fn better_and_newer_matches_come_first() {
        let day = 86_400;
        let now = chrono::Utc::now().timestamp();
        let (db, _) = db_with(&[
            ("a", msg("old", now - 400 * day, "tatil planı")),
            ("a", msg("new", now - day, "tatil planı")),
        ]);
        let order: Vec<String> = db.search("tatil", 10).unwrap().into_iter().map(|h| h.msg.id).collect();
        assert_eq!(order, ["new", "old"]);
    }

    #[test]
    fn snippets_mark_the_matched_word() {
        let w = words("ISIK");
        assert_eq!(snippet("Bu akşam ışıklar yanacak", &w), Some(("Bu akşam ".into(), "ışık".into(), "lar yanacak".into())));
        let w = words("son");
        let long = "bir iki üç dört beş altı yedi sekiz dokuz on on bir on iki ve son olarak";
        let (before, hit, after) = snippet(long, &w).unwrap();
        assert!(before.starts_with('…') && before.chars().count() <= 26, "{before}");
        assert_eq!(hit, "son");
        assert_eq!(after, " olarak");
        // Only at the start of a word.
        assert_eq!(snippet("reason", &words("son")), None);
        assert_eq!(snippet("satır\nsonu", &words("son")), Some(("satır ".into(), "son".into(), "u".into())));
    }

    #[test]
    #[ignore = "timing; run with --ignored --release"]
    fn hundred_thousand_messages_search_fast() {
        let mut db = Db::memory().unwrap();
        let mut data = Data::default();
        let words = ["merhaba", "nasılsın", "yarın", "toplantı", "kahve", "akşam", "işte", "görüşürüz", "tamam", "şimdi"];
        for c in 0..100 {
            let id = format!("c{c}");
            let msgs = (0..1000)
                .map(|i| msg(&format!("{c}-{i}"), i, &format!("{} {} {} {i}", words[i as usize % 10], words[(i as usize / 10) % 10], words[(i as usize * 7 + c) % 10])))
                .collect();
            data.chats.insert(id.clone(), Chat { id, last_ts: 1000, msgs, ..Default::default() });
        }
        db.save(&mut data).unwrap();
        for q in ["kahve", "to", "görüş akş", "merhaba tamam şimdi"] {
            let t = std::time::Instant::now();
            let n = db.search(q, 50).unwrap().len();
            let ms = t.elapsed().as_millis();
            println!("{q}: {n} sonuç, {ms} ms");
            assert!(ms < 100, "{q}: {ms} ms");
        }
    }
}
