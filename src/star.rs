//! Starred messages (#110). A star is synced with the phone through app
//! state and kept in the `stars` table, so the "Yıldızlı mesajlar" list is
//! read a page at a time from disk and nothing of it stays in memory once
//! the list is closed.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use slint::{ComponentHandle, ModelRc, VecModel};

use crate::backend::Cmd;
use crate::store::{Data, Msg};
use crate::ui::Shared;
use crate::{AppWindow, StarItem, StarState};

/// Rows read from disk per page of the list.
pub const PAGE: usize = 50;

/// What a row needs to be opened or unstarred.
struct Row {
    chat: String,
    id: String,
    ts: i64,
    from_me: bool,
    sender: String,
}

#[derive(Default)]
struct List {
    /// Rows read from disk so far, shown or not.
    read: usize,
    rows: Vec<Row>,
    items: Rc<VecModel<StarItem>>,
}

thread_local! {
    static LIST: RefCell<Option<List>> = const { RefCell::new(None) };
}

/// Stars or unstars a message here and on the phone.
pub fn set(s: &Arc<Shared>, chat: &str, m: &Msg, on: bool) {
    keep(s, chat, &m.id, m.ts, on);
    s.send(Cmd::Star { chat: chat.into(), id: m.id.clone(), from_me: m.from_me, sender: m.sender_id.clone(), on });
}

/// A star set or removed on another device.
pub fn from_phone(s: &Arc<Shared>, chat: &str, id: &str, on: bool, action_ts: i64) {
    let ts = {
        let mut data = s.data.lock().unwrap();
        data.star_msg(chat, id, on);
        data.chats.get(chat).and_then(|c| c.msgs.iter().find(|m| m.id == id)).map(|m| m.ts)
    };
    keep(s, chat, id, ts.unwrap_or(action_ts), on);
    if ts.is_some() {
        s.changed();
    }
}

/// Writes the star to disk. Never with the data locked (see `write_cache`).
fn keep(s: &Shared, chat: &str, id: &str, ts: i64, on: bool) {
    if let Some(db) = s.db.lock().unwrap().as_ref()
        && let Err(e) = db.star_set(chat, id, ts, on)
    {
        log::warn!("star not kept: {e}");
    }
}

/// "Ayşe", or "Can · Aile" for someone else's message in a group.
pub fn title(data: &Data, chat: &str, m: Option<&Msg>) -> String {
    let name = data.chats.get(chat).map(|c| c.display_name()).unwrap_or_else(|| chat.split('@').next().unwrap_or(chat).to_string());
    match m {
        Some(m) if m.from_me => format!("Sen · {name}"),
        Some(m) if chat.ends_with("@g.us") => format!("{} · {name}", data.sender_name(m)),
        _ => name,
    }
}

/// Reads the next page into the open list.
fn load_page(app: &AppWindow, s: &Shared) {
    let offset = LIST.with_borrow(|l| l.as_ref().map_or(0, |l| l.read));
    let page = match s.db.lock().unwrap().as_ref().map(|db| db.starred(offset, PAGE + 1)) {
        Some(Ok(p)) => p,
        Some(Err(e)) => {
            log::warn!("starred messages not read: {e}");
            Vec::new()
        }
        None => Vec::new(),
    };
    let more = page.len() > PAGE;
    let read = page.len().min(PAGE);
    let now = chrono::Local::now();
    let data = s.data.lock().unwrap();
    let mut rows = Vec::new();
    let mut items = Vec::new();
    for (chat, id, ts, disk) in page.into_iter().take(PAGE) {
        // Not on disk yet (starred within the last seconds): from memory.
        let m = disk.or_else(|| data.chats.get(&chat)?.msgs.iter().find(|m| m.id == id).cloned());
        // Starred on the phone, but the message never reached this
        // computer: counted in the note under the list instead.
        let Some(m) = m else { continue };
        let text = m.preview();
        items.push(StarItem {
            chat: chat.clone().into(),
            id: id.clone().into(),
            title: title(&data, &chat, Some(&m)).into(),
            text: text.into(),
            time: crate::receipts::time_label(ts, now).into(),
        });
        rows.push(Row {
            from_me: m.from_me,
            sender: m.sender_id,
            chat,
            id,
            ts,
        });
    }
    drop(data);
    LIST.with_borrow_mut(|l| {
        let l = l.get_or_insert_with(List::default);
        l.read += read;
        l.rows.extend(rows);
        for it in items {
            l.items.push(it);
        }
        app.global::<StarState>().set_items(ModelRc::from(l.items.clone()));
    });
    app.global::<StarState>().set_more(more);
}

fn close(app: &AppWindow) {
    LIST.with_borrow_mut(|l| *l = None);
    let g = app.global::<StarState>();
    g.set_open(false);
    g.set_items(ModelRc::default());
    g.set_more(false);
}

pub fn install(app: &AppWindow, shared: &Arc<Shared>) {
    let g = app.global::<StarState>();
    let (weak, s) = (app.as_weak(), shared.clone());
    g.on_opened(move || {
        let Some(app) = weak.upgrade() else { return };
        LIST.with_borrow_mut(|l| *l = Some(List::default()));
        let missing = s.db.lock().unwrap().as_ref().and_then(|db| db.star_counts().ok()).map_or(0, |c| c.1);
        app.global::<StarState>().set_missing(missing.clamp(0, i32::MAX as i64) as i32);
        load_page(&app, &s);
    });
    let (weak, s) = (app.as_weak(), shared.clone());
    g.on_load_more(move || {
        if let Some(app) = weak.upgrade() {
            load_page(&app, &s);
        }
    });
    let weak = app.as_weak();
    g.on_close(move || {
        if let Some(app) = weak.upgrade() {
            close(&app);
        }
    });
    let (weak, s) = (app.as_weak(), shared.clone());
    g.on_go(move |chat, id| {
        let Some(app) = weak.upgrade() else { return };
        let ts = LIST.with_borrow(|l| l.as_ref()?.rows.iter().find(|r| r.chat == chat.as_str() && r.id == id.as_str()).map(|r| r.ts));
        close(&app);
        app.invoke_open_page("chats".into());
        if !crate::ui::show_message(&app, &s, &chat, &id, ts.unwrap_or(0)) {
            crate::ui::show_toast(&app, "Mesaj bu bilgisayarda yok");
        }
    });
    let (weak, s) = (app.as_weak(), shared.clone());
    g.on_unstar(move |chat, id| {
        let Some(app) = weak.upgrade() else { return };
        let row = LIST.with_borrow_mut(|l| {
            let l = l.as_mut()?;
            let i = l.rows.iter().position(|r| r.chat == chat.as_str() && r.id == id.as_str())?;
            l.items.remove(i);
            Some(l.rows.remove(i))
        });
        let Some(r) = row else { return };
        let m = Msg { id: r.id, ts: r.ts, from_me: r.from_me, sender_id: r.sender, ..Default::default() };
        set(&s, &r.chat, &m, false);
        let _ = app;
    });
}

#[cfg(test)]
mod tests {
    use crate::db::Db;
    use crate::store::{Data, Msg};

    fn msg(id: &str, ts: i64) -> Msg {
        Msg { id: id.into(), ts, text: id.into(), ..Default::default() }
    }

    #[test]
    fn stars_are_listed_newest_first_a_page_at_a_time_and_marked_on_load() {
        let mut db = Db::memory().unwrap();
        let mut data = Data::default();
        for (i, id) in ["a", "b", "c"].iter().enumerate() {
            data.add_msg("1@s.whatsapp.net", msg(id, 10 + i as i64));
        }
        db.save(&mut data).unwrap();
        db.star_set("1@s.whatsapp.net", "a", 10, true).unwrap();
        db.star_set("1@s.whatsapp.net", "c", 12, true).unwrap();
        // Starred on the phone, message never reached this computer.
        db.star_set("2@s.whatsapp.net", "x", 5, true).unwrap();

        let first = db.starred(0, 2).unwrap();
        assert_eq!(first.iter().map(|r| r.1.as_str()).collect::<Vec<_>>(), ["c", "a"]);
        assert_eq!(first[0].3.as_ref().map(|m| m.text.as_str()), Some("c"));
        let rest = db.starred(2, 2).unwrap();
        assert_eq!(rest.len(), 1);
        assert!(rest[0].3.is_none());
        assert_eq!(db.star_counts().unwrap(), (3, 1));

        let loaded = db.recent("1@s.whatsapp.net", i64::MAX, 10).unwrap();
        let starred: Vec<_> = loaded.iter().filter(|m| m.starred).map(|m| m.id.as_str()).collect();
        assert_eq!(starred, ["a", "c"]);

        db.star_set("1@s.whatsapp.net", "a", 10, false).unwrap();
        assert_eq!(db.starred(0, 10).unwrap().len(), 2);
        db.wipe().unwrap();
        assert!(db.starred(0, 10).unwrap().is_empty());
    }

    #[test]
    fn starring_in_memory() {
        let mut data = Data::default();
        data.add_msg("1@s.whatsapp.net", msg("a", 1));
        assert!(data.star_msg("1@s.whatsapp.net", "a", true));
        assert!(!data.star_msg("1@s.whatsapp.net", "a", true));
        assert!(!data.star_msg("1@s.whatsapp.net", "zz", true));
        assert!(data.chats["1@s.whatsapp.net"].msgs[0].starred);
    }
}
