//! Picking several messages for one action (issue #10): copy them as one
//! text, forward them, or delete them for the user or for everyone.
//!
//! The picked ids live here, on the UI thread; each bubble learns whether
//! it is picked through `MsgItem.selected`, set when the list is built
//! (`mark`) and when the choice changes (`sync`).

use std::cell::RefCell;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use chrono::{Local, TimeZone};
use slint::{ComponentHandle, Model};

use crate::backend::Cmd;
use crate::store::Data;
use crate::ui::Shared;
use crate::{AppWindow, MsgItem, SelectState};

#[derive(Default)]
struct Picked {
    chat: String,
    ids: Vec<String>,
}

thread_local! {
    static PICKED: RefCell<Option<Picked>> = const { RefCell::new(None) };
}

/// Whether selection mode is on.
#[cfg(test)]
pub fn active() -> bool {
    PICKED.with_borrow(Option::is_some)
}

/// Sets `selected` on the bubbles of `chat` that are picked.
pub fn mark(chat: &str, items: &mut [MsgItem]) {
    PICKED.with_borrow(|p| {
        let Some(p) = p.as_ref().filter(|p| p.chat == chat) else { return };
        for item in items.iter_mut() {
            item.selected = p.ids.iter().any(|id| id == item.id.as_str());
        }
    });
}

/// Ends selection mode, e.g. when another chat opens.
pub fn clear(app: &AppWindow) {
    if PICKED.with_borrow_mut(Option::take).is_some() {
        sync(app, None);
    }
}

/// The picked messages as one text: "[12:04] Sen: metin" a line each, in
/// the chat's order; the date is added when they span more than one day.
pub fn copy_text(data: &Data, chat: &str, ids: &[String]) -> String {
    let Some(c) = data.chats.get(chat) else { return String::new() };
    let msgs: Vec<_> = c.msgs.iter().filter(|m| !m.deleted && ids.contains(&m.id)).collect();
    let local = |ts: i64| Local.timestamp_opt(ts, 0).single();
    let days: std::collections::HashSet<_> = msgs.iter().filter_map(|m| local(m.ts).map(|d| d.date_naive())).collect();
    let format = if days.len() > 1 { "%d.%m.%Y %H:%M" } else { "%H:%M" };
    msgs.iter()
        .map(|m| {
            let when = local(m.ts).map(|d| d.format(format).to_string()).unwrap_or_default();
            let text = if m.voice { m.preview() } else { m.text.clone() };
            format!("[{when}] {}: {text}", data.sender_name(m))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Whether every picked message may still be deleted for everyone.
pub fn can_revoke_all(data: &Data, chat: &str, ids: &[String], now: i64) -> bool {
    let Some(c) = data.chats.get(chat) else { return false };
    !ids.is_empty()
        && ids.iter().all(|id| c.msgs.iter().find(|m| &m.id == id).is_some_and(|m| crate::ui::can_revoke(m, now)))
}

/// Shows the picked state: the bar, the count and the check boxes.
fn sync(app: &AppWindow, s: Option<&Shared>) {
    let (chat, ids) = PICKED.with_borrow(|p| match p {
        Some(p) => (p.chat.clone(), p.ids.clone()),
        None => (String::new(), Vec::new()),
    });
    let g = app.global::<SelectState>();
    let on = !chat.is_empty();
    g.set_active(on);
    g.set_count(ids.len() as i32);
    let revoke = on
        && s.is_some_and(|s| {
            let data = s.data.lock().unwrap();
            can_revoke_all(&data, &chat, &ids, chrono::Utc::now().timestamp())
        });
    g.set_can_revoke(revoke);
    let model = app.get_messages();
    for row in 0..model.row_count() {
        let Some(mut item) = model.row_data(row) else { continue };
        let picked = on && ids.iter().any(|id| id == item.id.as_str());
        if item.selected != picked {
            item.selected = picked;
            model.set_row_data(row, item);
        }
    }
}

fn start(app: &AppWindow, s: &Shared, id: &str) {
    let chat = app.get_current_chat_id().to_string();
    if chat.is_empty() {
        return;
    }
    PICKED.with_borrow_mut(|p| *p = Some(Picked { chat, ids: vec![id.to_string()] }));
    sync(app, Some(s));
}

fn toggle(app: &AppWindow, s: &Shared, id: &str) {
    let empty = PICKED.with_borrow_mut(|p| {
        let Some(p) = p.as_mut() else { return false };
        match p.ids.iter().position(|x| x == id) {
            Some(i) => {
                p.ids.remove(i);
            }
            None => p.ids.push(id.to_string()),
        }
        p.ids.is_empty()
    });
    if empty {
        clear(app);
    } else {
        sync(app, Some(s));
    }
}

/// The picked messages of the open chat that still exist, oldest first.
fn picked(s: &Shared) -> Option<(String, Vec<String>)> {
    let (chat, ids) = PICKED.with_borrow(|p| p.as_ref().map(|p| (p.chat.clone(), p.ids.clone())))?;
    let data = s.data.lock().unwrap();
    let c = data.chats.get(&chat)?;
    let ordered: Vec<String> = c.msgs.iter().filter(|m| ids.contains(&m.id)).map(|m| m.id.clone()).collect();
    Some((chat, ordered))
}

fn act(app: &AppWindow, s: &Arc<Shared>, what: &str) {
    let Some((chat, ids)) = picked(s) else { return };
    if ids.is_empty() {
        clear(app);
        return;
    }
    match what {
        "copy" => {
            let text = copy_text(&s.data.lock().unwrap(), &chat, &ids);
            let ok = !text.is_empty() && arboard::Clipboard::new().and_then(|mut c| c.set_text(text)).is_ok();
            crate::ui::show_toast(app, if ok { "Kopyalandı" } else { "Kopyalanamadı" });
        }
        "forward" => crate::forward::start(app, s, &chat, ids),
        "delete-me" | "revoke" => {
            if what == "revoke"
                && !can_revoke_all(&s.data.lock().unwrap(), &chat, &ids, chrono::Utc::now().timestamp())
            {
                crate::ui::show_toast(app, "Bu mesajların hepsi herkesten silinemez");
                return;
            }
            if ids.iter().any(|id| app.get_reply_id() == id.as_str() || app.get_editing_id() == id.as_str()) {
                crate::ui::clear_compose(app);
            }
            let n = ids.len();
            for id in ids {
                let chat = chat.clone();
                s.send(if what == "revoke" { Cmd::Revoke { chat, id } } else { Cmd::DeleteForMe { chat, id } });
            }
            s.dirty.store(true, Ordering::Relaxed);
            crate::ui::show_toast(app, &format!("{n} mesaj silindi"));
        }
        _ => return,
    }
    clear(app);
}

pub fn install(app: &AppWindow, shared: &Arc<Shared>) {
    let (w, s) = (app.as_weak(), shared.clone());
    app.global::<SelectState>().on_action(move |what, id| {
        let Some(app) = w.upgrade() else { return };
        match what.as_str() {
            "start" => start(&app, &s, &id),
            "toggle" => toggle(&app, &s, &id),
            "cancel" => clear(&app),
            other => act(&app, &s, other),
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{Chat, Msg};

    fn msg(id: &str, me: bool, text: &str, ts: i64) -> Msg {
        Msg { id: id.into(), from_me: me, sender: "Ayşe".into(), text: text.into(), ts, ..Default::default() }
    }

    fn data(msgs: Vec<Msg>) -> Data {
        let mut d = Data::default();
        d.chats.insert("c".into(), Chat { id: "c".into(), msgs, ..Default::default() });
        d
    }

    fn noon() -> i64 {
        Local.with_ymd_and_hms(2026, 12, 6, 12, 4, 0).unwrap().timestamp()
    }

    #[test]
    fn copies_in_chat_order_with_time_and_sender() {
        let t = noon();
        let d = data(vec![msg("a", false, "Selam", t), msg("b", true, "Merhaba", t + 60), msg("c", false, "x", t)]);
        let text = copy_text(&d, "c", &["b".into(), "a".into()]);
        assert_eq!(text, "[12:04] Ayşe: Selam\n[12:05] Sen: Merhaba");
    }

    #[test]
    fn copy_adds_the_date_across_days_and_skips_deleted() {
        let t = noon();
        let mut gone = msg("g", false, "silinen", t);
        gone.deleted = true;
        let d = data(vec![msg("a", false, "dün", t - 86_400), gone, msg("b", true, "bugün", t)]);
        let text = copy_text(&d, "c", &["a".into(), "g".into(), "b".into()]);
        assert_eq!(text, "[05.12.2026 12:04] Ayşe: dün\n[06.12.2026 12:04] Sen: bugün");
    }

    #[test]
    fn revoke_for_all_only_when_every_message_allows_it() {
        let now = noon();
        let mut own = msg("a", true, "benim", now - 60);
        own.ack = crate::store::ACK_SENT;
        let d = data(vec![own, msg("b", false, "onun", now - 60)]);
        assert!(can_revoke_all(&d, "c", &["a".into()], now));
        assert!(!can_revoke_all(&d, "c", &["a".into(), "b".into()], now));
        assert!(!can_revoke_all(&d, "c", &[], now));
    }
}
