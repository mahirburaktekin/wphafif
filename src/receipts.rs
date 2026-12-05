//! "Bilgi" on an own message (issue #30): who got it and who read it, with
//! times. Each receipt is kept per person in the `receipts` table, so the
//! list survives a restart.

use std::rc::Rc;
use std::sync::Arc;

use chrono::{DateTime, Local, TimeZone};
use slint::{ComponentHandle, ModelRc, VecModel};

use crate::store::{ACK_DELIVERED, ACK_READ, Data};
use crate::ui::Shared;
use crate::{AppWindow, InfoState, ReceiptRow};

/// Keeps a delivery or read receipt per person.
pub fn record(s: &Shared, chat: &str, ids: &[String], who: &str, kind: u8, ts: i64) {
    if who.is_empty() {
        return;
    }
    let db = s.db.lock().unwrap();
    let Some(db) = db.as_ref() else { return };
    for id in ids {
        if let Err(e) = db.receipt_add(chat, id, who, kind, ts) {
            log::debug!("receipt not kept: {e}");
        }
    }
}

/// Who read the message and who only got it, each (person, time), and how
/// many members have neither. A person shows once: as reader if they read
/// it, with the time they did.
#[derive(Debug, Default, PartialEq)]
pub struct Info {
    pub read: Vec<(String, i64)>,
    pub delivered: Vec<(String, i64)>,
    pub waiting: usize,
}

pub fn info(data: &Data, rows: &[(String, u8, i64)], members: &[String]) -> Info {
    let same = |a: &str, b: &str| a == b || data.resolve(a) == data.resolve(b);
    let mut out = Info::default();
    for (who, kind, ts) in rows {
        if *kind >= ACK_READ && !out.read.iter().any(|(w, _)| same(w, who)) {
            out.read.push((who.clone(), *ts));
        }
    }
    for (who, kind, ts) in rows {
        if *kind == ACK_DELIVERED
            && !out.read.iter().any(|(w, _)| same(w, who))
            && !out.delivered.iter().any(|(w, _)| same(w, who))
        {
            out.delivered.push((who.clone(), *ts));
        }
    }
    let me = |m: &String| data.me.iter().any(|x| same(x, m));
    out.waiting = members
        .iter()
        .filter(|m| !me(m))
        .filter(|m| !out.read.iter().chain(&out.delivered).any(|(w, _)| same(w, m)))
        .count();
    out
}

/// "bugün 21:30", "dün 09:05", "03.12 18:00".
pub fn time_label(ts: i64, now: DateTime<Local>) -> String {
    let Some(t) = Local.timestamp_opt(ts, 0).single() else { return String::new() };
    let clock = t.format("%H:%M");
    match (now.date_naive() - t.date_naive()).num_days() {
        0 => format!("bugün {clock}"),
        1 => format!("dün {clock}"),
        _ => format!("{} {clock}", t.format("%d.%m")),
    }
}

fn rows(data: &Data, list: &[(String, i64)], now: DateTime<Local>) -> ModelRc<ReceiptRow> {
    let items: Vec<ReceiptRow> = list
        .iter()
        .map(|(who, ts)| ReceiptRow {
            name: crate::mentions::name_of(data, who).into(),
            time: time_label(*ts, now).into(),
        })
        .collect();
    ModelRc::from(Rc::new(VecModel::from(items)))
}

/// Opens the info of an own message of the open chat.
pub fn show(app: &AppWindow, s: &Arc<Shared>, chat: &str, id: &str) {
    let stored = {
        let db = s.db.lock().unwrap();
        db.as_ref().and_then(|db| db.receipts(chat, id).ok()).unwrap_or_default()
    };
    let data = s.data.lock().unwrap();
    let Some(m) = data.chats.get(chat).and_then(|c| c.msgs.iter().find(|m| m.id == id)) else { return };
    let members = data.members.get(chat).cloned().unwrap_or_default();
    let found = info(&data, &stored, &members);
    let now = Local::now();
    let g = app.global::<InfoState>();
    g.set_text(m.preview().into());
    g.set_sent(time_label(m.ts, now).into());
    g.set_read(rows(&data, &found.read, now));
    g.set_delivered(rows(&data, &found.delivered, now));
    g.set_waiting(found.waiting as i32);
    g.set_open(true);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readers_first_then_the_rest() {
        let mut d = Data::default();
        d.me = vec!["me@s.whatsapp.net".into()];
        d.learn_lid("7@lid", "b@s.whatsapp.net");
        let rows = vec![
            ("a@s.whatsapp.net".to_string(), ACK_DELIVERED, 100),
            ("7@lid".to_string(), ACK_DELIVERED, 110),
            ("a@s.whatsapp.net".to_string(), ACK_READ, 300),
            ("c@s.whatsapp.net".to_string(), ACK_DELIVERED, 120),
        ];
        let members: Vec<String> =
            ["me", "a", "b", "c", "d"].iter().map(|u| format!("{u}@s.whatsapp.net")).collect();
        let i = info(&d, &rows, &members);
        assert_eq!(i.read, [("a@s.whatsapp.net".to_string(), 300)]);
        assert_eq!(i.delivered, [("7@lid".to_string(), 110), ("c@s.whatsapp.net".to_string(), 120)]);
        // d has neither; we do not count.
        assert_eq!(i.waiting, 1);
    }

    #[test]
    fn time_labels() {
        let now = Local.with_ymd_and_hms(2026, 12, 5, 18, 0, 0).unwrap();
        let t = |d, h, m| Local.with_ymd_and_hms(2026, 12, d, h, m, 0).unwrap().timestamp();
        assert_eq!(time_label(t(5, 9, 5), now), "bugün 09:05");
        assert_eq!(time_label(t(4, 21, 30), now), "dün 21:30");
        assert_eq!(time_label(t(1, 8, 0), now), "01.12 08:00");
    }
}
