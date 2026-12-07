//! Searching messages (#16). Every saved message also goes into the FTS5
//! table `messages_fts` (see `db.rs`), as text folded so that Turkish
//! letters match their plain forms ("ışık" finds "isik" and "IŞIK"), with
//! its kind of media. This module holds the folding, what of a message is
//! searchable, and turning a query and a hit into what the UI shows.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use slint::{ComponentHandle, ModelRc, VecModel};

use crate::ui::Shared;
use crate::{AppWindow, FoundItem, SearchState};

/// One character, folded: lower case, Turkish and other accented letters
/// to their plain Latin form. Always exactly one character, so positions
/// in folded text are positions in the original.
pub fn fold_char(c: char) -> char {
    match c {
        'I' | 'İ' | 'ı' | 'î' | 'Î' | 'í' | 'ì' | 'ï' => 'i',
        'Ş' | 'ş' => 's',
        'Ç' | 'ç' => 'c',
        'Ğ' | 'ğ' => 'g',
        'Ö' | 'ö' | 'ó' | 'ò' | 'ô' => 'o',
        'Ü' | 'ü' | 'û' | 'Û' | 'ú' | 'ù' => 'u',
        'Â' | 'â' | 'á' | 'à' | 'ä' => 'a',
        'é' | 'è' | 'ê' | 'ë' => 'e',
        _ => c.to_lowercase().next().unwrap_or(c),
    }
}

pub fn fold(s: &str) -> String {
    s.chars().map(fold_char).collect()
}

/// The words of a query, folded.
pub fn words(query: &str) -> Vec<String> {
    fold(query).split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(str::to_string).collect()
}

/// FTS5 MATCH expression: every word, as the start of a word, in the text;
/// and the kind of media, when one is picked. None when there is nothing
/// to look for.
pub fn match_expr(words: &[String], kind: &str) -> Option<String> {
    let mut parts: Vec<String> = words.iter().map(|w| format!("body:\"{w}\"*")).collect();
    if !kind.is_empty() && kind.chars().all(|c| c.is_ascii_lowercase()) {
        parts.insert(0, format!("kind:\"{kind}\""));
    }
    (!parts.is_empty()).then(|| parts.join(" AND "))
}

/// "image", "video", "document", "audio" or "link" for the media filter;
/// "" for anything else.
pub fn kind(m: &crate::store::Msg) -> &'static str {
    if m.deleted {
        return "";
    }
    match m.media.as_str() {
        "image" => return "image",
        "video" => return "video",
        "document" => return "document",
        "audio" => return "audio",
        _ => {}
    }
    let card_link = m.card.as_ref().is_some_and(|c| c.kind == "link");
    if card_link || has_link(&m.text) { "link" } else { "" }
}

fn has_link(text: &str) -> bool {
    text.contains("http://") || text.contains("https://") || text.contains("www.")
}

/// The searchable parts of a message, in the order a hit is looked for.
fn parts(m: &crate::store::Msg) -> Vec<&str> {
    if m.deleted {
        return Vec::new();
    }
    let mut out = vec![m.text.as_str(), m.file_name.as_str(), m.transcript.as_str()];
    if let Some(c) = &m.card {
        out.extend([c.title.as_str(), c.body.as_str()]);
    }
    if let Some(p) = &m.poll {
        out.extend(p.options.iter().map(String::as_str));
    }
    out.retain(|p| !p.trim().is_empty());
    out
}

/// What goes into the index for a message: its searchable text, folded.
pub fn body(m: &crate::store::Msg) -> String {
    fold(&parts(m).join("\n"))
}

/// A line of the message around the first word of the query found in it:
/// the text before (short), the found word, and the rest.
pub fn snippet(m: &crate::store::Msg, words: &[String]) -> (String, String, String) {
    const BEFORE: usize = 24;
    const AFTER: usize = 140;
    for part in parts(m) {
        let chars: Vec<char> = part.chars().map(|c| if c.is_whitespace() { ' ' } else { c }).collect();
        let folded: Vec<char> = chars.iter().map(|&c| fold_char(c)).collect();
        let hit = words.iter().filter_map(|w| {
            let w: Vec<char> = w.chars().collect();
            find_word(&folded, &w).map(|at| (at, w.len()))
        });
        let Some((at, len)) = hit.min() else { continue };
        let start = at.saturating_sub(BEFORE);
        // Start the shown text at a word, unless that leaves nothing.
        let start = (start..at).find(|&i| i == 0 || chars[i - 1] == ' ').unwrap_or(start);
        let mut pre: String = chars[start..at].iter().collect();
        if start > 0 {
            pre.insert(0, '…');
        }
        let found: String = chars[at..at + len].iter().collect();
        let end = (at + len + AFTER).min(chars.len());
        let mut post: String = chars[at + len..end].iter().collect();
        if end < chars.len() {
            post.push('…');
        }
        return (pre, found, post);
    }
    (String::new(), String::new(), m.preview())
}

/// First place where `w` starts a word of `text`, else anywhere.
fn find_word(text: &[char], w: &[char]) -> Option<usize> {
    if w.is_empty() || w.len() > text.len() {
        return None;
    }
    let at = |i: usize| text[i..i + w.len()] == *w;
    let all = 0..=text.len() - w.len();
    all.clone()
        .find(|&i| at(i) && (i == 0 || !text[i - 1].is_alphanumeric()))
        .or_else(|| all.into_iter().find(|&i| at(i)))
}

// ---- The search box of the chat list and the search bar of a chat ----

/// Messages found per page of the chat list.
pub const PAGE: usize = 30;
/// Hits of the open chat stepped through with the arrows.
const CHAT_HITS: usize = 1000;
/// Typing pause before a search runs.
const PAUSE: Duration = Duration::from_millis(150);

#[derive(Default)]
struct Found {
    query: String,
    kind: String,
    /// Hits read so far, and their times for the jump.
    read: usize,
    times: Vec<(String, String, i64)>,
    items: Rc<VecModel<FoundItem>>,
}

#[derive(Default)]
struct InChat {
    chat: String,
    /// (id, time) of the hits, newest first.
    hits: Vec<(String, i64)>,
    /// Index of the shown hit, from 1; 0 for none.
    at: usize,
}

thread_local! {
    static FOUND: RefCell<Found> = RefCell::default();
    static IN_CHAT: RefCell<InChat> = RefCell::default();
    static GLOBAL_TIMER: slint::Timer = slint::Timer::default();
    static CHAT_TIMER: slint::Timer = slint::Timer::default();
}

fn run_later(timer: &'static std::thread::LocalKey<slint::Timer>, app: &AppWindow, s: &Arc<Shared>, f: fn(&AppWindow, &Arc<Shared>)) {
    let (weak, s) = (app.as_weak(), s.clone());
    timer.with(|t| {
        t.start(slint::TimerMode::SingleShot, PAUSE, move || {
            if let Some(app) = weak.upgrade() {
                f(&app, &s);
            }
        })
    });
}

/// The chat list's search text changed: messages are looked for once the
/// typing pauses.
pub fn query_changed(app: &AppWindow, s: &Arc<Shared>) {
    run_later(&GLOBAL_TIMER, app, s, search_all);
}

/// Runs the chat list's search from the first page.
pub fn search_all(app: &AppWindow, s: &Arc<Shared>) {
    let query = app.get_search().to_string();
    let kind = app.global::<SearchState>().get_kind().to_string();
    FOUND.with_borrow_mut(|f| *f = Found { query, kind, ..Default::default() });
    load_page(app, s);
}

fn load_page(app: &AppWindow, s: &Arc<Shared>) {
    let (query, kind, offset) = FOUND.with_borrow(|f| (f.query.clone(), f.kind.clone(), f.read));
    let g = app.global::<SearchState>();
    if words(&query).is_empty() && kind.is_empty() {
        g.set_found(ModelRc::default());
        g.set_more(false);
        return;
    }
    // What came in during the last seconds is on disk too.
    s.save_if_dirty();
    let page = match s.db.lock().unwrap().as_ref().map(|db| db.search(&query, &kind, None, offset, PAGE + 1)) {
        Some(Ok(p)) => p,
        Some(Err(e)) => {
            log::warn!("search failed: {e}");
            Vec::new()
        }
        None => Vec::new(),
    };
    let more = page.len() > PAGE;
    let ws = words(&query);
    let now = chrono::Local::now();
    let data = s.data.lock().unwrap();
    let mut rows = Vec::new();
    let items: Vec<FoundItem> = page
        .into_iter()
        .take(PAGE)
        .map(|f| {
            let (pre, hit, post) = snippet(&f.msg, &ws);
            rows.push((f.chat.clone(), f.msg.id.clone(), f.ts));
            FoundItem {
                title: crate::star::title(&data, &f.chat, Some(&f.msg)).into(),
                chat: f.chat.into(),
                id: f.msg.id.into(),
                pre: pre.into(),
                hit: hit.into(),
                post: post.into(),
                time: crate::receipts::time_label(f.ts, now).into(),
            }
        })
        .collect();
    drop(data);
    FOUND.with_borrow_mut(|f| {
        f.read += rows.len();
        f.times.extend(rows);
        for it in items {
            f.items.push(it);
        }
        g.set_found(ModelRc::from(f.items.clone()));
    });
    g.set_more(more);
}

/// The search bar of the open chat: hits newest first, the newest shown.
fn search_chat(app: &AppWindow, s: &Arc<Shared>) {
    let chat = app.get_current_chat_id().to_string();
    let text = CHAT_QUERY.with_borrow(|q| q.clone());
    let hits = if words(&text).is_empty() || chat.is_empty() {
        Vec::new()
    } else {
        s.save_if_dirty();
        match s.db.lock().unwrap().as_ref().map(|db| db.search(&text, "", Some(&chat), 0, CHAT_HITS)) {
            Some(Ok(found)) => found.into_iter().map(|f| (f.msg.id, f.ts)).collect(),
            Some(Err(e)) => {
                log::warn!("search in chat failed: {e}");
                Vec::new()
            }
            None => Vec::new(),
        }
    };
    let any = !hits.is_empty();
    IN_CHAT.with_borrow_mut(|c| *c = InChat { chat, hits, at: 0 });
    let g = app.global::<SearchState>();
    g.set_chat_count(IN_CHAT.with_borrow(|c| c.hits.len()) as i32);
    g.set_chat_index(0);
    if any {
        step(app, s, 1);
    } else {
        app.set_picked_id("".into());
    }
}

thread_local! {
    static CHAT_QUERY: RefCell<String> = RefCell::default();
}

/// Shows the next older (+1) or newer (-1) hit of the chat.
fn step(app: &AppWindow, s: &Arc<Shared>, by: i32) {
    let Some((chat, id, ts, at)) = IN_CHAT.with_borrow_mut(|c| {
        if c.hits.is_empty() {
            return None;
        }
        c.at = (c.at as i64 + by as i64).clamp(1, c.hits.len() as i64) as usize;
        let (id, ts) = c.hits[c.at - 1].clone();
        Some((c.chat.clone(), id, ts, c.at))
    }) else {
        return;
    };
    let g = app.global::<SearchState>();
    g.set_chat_index(at as i32);
    crate::ui::show_message(app, s, &chat, &id, ts);
    // Opening the message hands the keyboard to the composer; take it back.
    g.set_refocus(g.get_refocus() + 1);
}

fn close_chat_search(app: &AppWindow) {
    CHAT_TIMER.with(|t| t.stop());
    IN_CHAT.with_borrow_mut(|c| *c = InChat::default());
    CHAT_QUERY.with_borrow_mut(String::clear);
    let g = app.global::<SearchState>();
    g.set_chat_open(false);
    g.set_chat_count(0);
    g.set_chat_index(0);
}

/// Another chat was opened: its search bar closes.
pub fn chat_left(app: &AppWindow) {
    if app.global::<SearchState>().get_chat_open() {
        close_chat_search(app);
    }
}

pub fn install(app: &AppWindow, shared: &Arc<Shared>) {
    let g = app.global::<SearchState>();
    let (weak, s) = (app.as_weak(), shared.clone());
    g.on_set_kind(move |kind| {
        let Some(app) = weak.upgrade() else { return };
        app.global::<SearchState>().set_kind(kind);
        search_all(&app, &s);
    });
    let (weak, s) = (app.as_weak(), shared.clone());
    g.on_load_more(move || {
        if let Some(app) = weak.upgrade() {
            load_page(&app, &s);
        }
    });
    let (weak, s) = (app.as_weak(), shared.clone());
    g.on_go(move |chat, id| {
        let Some(app) = weak.upgrade() else { return };
        let ts = FOUND.with_borrow(|f| f.times.iter().find(|(c, i, _)| *c == chat.as_str() && *i == id.as_str()).map(|r| r.2));
        if !crate::ui::show_message(&app, &s, &chat, &id, ts.unwrap_or(0)) {
            crate::ui::show_toast(&app, "Mesaj bu bilgisayarda yok");
        }
    });
    let (weak, s) = (app.as_weak(), shared.clone());
    g.on_chat_edited(move |text| {
        let Some(app) = weak.upgrade() else { return };
        CHAT_QUERY.with_borrow_mut(|q| *q = text.to_string());
        run_later(&CHAT_TIMER, &app, &s, search_chat);
    });
    let (weak, s) = (app.as_weak(), shared.clone());
    g.on_chat_step(move |by| {
        let Some(app) = weak.upgrade() else { return };
        // Enter right after typing: search first.
        if CHAT_TIMER.with(|t| t.running()) {
            CHAT_TIMER.with(|t| t.stop());
            search_chat(&app, &s);
            return;
        }
        step(&app, &s, by);
    });
    let weak = app.as_weak();
    g.on_chat_close(move || {
        if let Some(app) = weak.upgrade() {
            close_chat_search(&app);
            app.set_picked_id("".into());
            app.invoke_focus_input();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Msg;

    #[test]
    fn turkish_letters_fold_to_plain_ones() {
        assert_eq!(fold("IŞIK ışık İstanbul Çağrı Öğün Üzüm"), "isik isik istanbul cagri ogun uzum");
        assert_eq!(fold("ışık").chars().count(), "ışık".chars().count());
        assert_eq!(words("  Çay, şeker! "), ["cay", "seker"]);
    }

    #[test]
    fn query_becomes_word_prefixes_and_kind() {
        assert_eq!(match_expr(&words("Güneş doğ"), ""), Some("body:\"gunes\"* AND body:\"dog\"*".into()));
        assert_eq!(match_expr(&[], "image"), Some("kind:\"image\"".into()));
        assert_eq!(match_expr(&words("\" OR x"), "image"), Some("kind:\"image\" AND body:\"or\"* AND body:\"x\"*".into()));
        assert_eq!(match_expr(&[], ""), None);
        assert_eq!(match_expr(&[], "x\" OR"), None);
    }

    #[test]
    fn snippet_shows_the_found_word_in_its_own_letters() {
        let m = Msg {
            text: "Yarın akşam maça gidiyoruz, sonra da ISKENDER yemeye gideriz herhalde".into(),
            ..Default::default()
        };
        let (pre, hit, post) = snippet(&m, &words("iskender"));
        assert_eq!(hit, "ISKENDER");
        assert!(pre.starts_with('…') && pre.ends_with("da "), "{pre}");
        assert_eq!(post, " yemeye gideriz herhalde");
        let (_, hit, _) = snippet(&m, &words("aksam"));
        assert_eq!(hit, "akşam");
    }

    #[test]
    fn kinds_for_the_filter() {
        let photo = Msg { media: "image".into(), ..Default::default() };
        assert_eq!(kind(&photo), "image");
        let link = Msg { text: "bak https://ornek.com".into(), ..Default::default() };
        assert_eq!(kind(&link), "link");
        let gone = Msg { media: "image".into(), deleted: true, text: "x".into(), ..Default::default() };
        assert_eq!((kind(&gone), body(&gone).as_str()), ("", ""));
    }
}
