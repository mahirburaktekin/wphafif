//! Messages planned for later (issue #14). WhatsApp has no such thing, so
//! the plan lives here, in the `scheduled` table of the cache database, and
//! a timer sends each message once its time comes and we are connected.
//!
//! Plans whose time passed while the app was closed are never sent on their
//! own: on start the user is asked what to do with them.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use chrono::{DateTime, Datelike, Duration, Local, NaiveDate, NaiveTime, TimeZone, Timelike};
use slint::{ComponentHandle, ModelRc, VecModel};
#[cfg(test)]
use slint::Model;

use crate::backend::Cmd;
use crate::db::Scheduled;
use crate::ui::{Shared, show_toast};
use crate::{AppWindow, SchedItem, ScheduleState};

/// How often the timer looks for messages that are due.
const TICK: std::time::Duration = std::time::Duration::from_secs(5);

/// Reads "05.12.2026" and "21:30" as a local time. Also takes "5.12.26" and
/// "21.30".
pub fn parse_when(date: &str, time: &str) -> Result<DateTime<Local>, &'static str> {
    let date = date.trim();
    let d = NaiveDate::parse_from_str(date, "%d.%m.%Y")
        .ok()
        .filter(|d| d.year_ce().1 >= 1000)
        .or_else(|| NaiveDate::parse_from_str(date, "%d.%m.%y").ok())
        .or_else(|| NaiveDate::parse_from_str(date, "%Y-%m-%d").ok())
        .ok_or("Tarihi GG.AA.YYYY olarak yaz")?;
    let time = time.trim().replace('.', ":");
    let t = NaiveTime::parse_from_str(&time, "%H:%M").map_err(|_| "Saati SS:DD olarak yaz")?;
    // At a clock change, take the earlier of two, or skip a missing hour.
    Local
        .from_local_datetime(&d.and_time(t))
        .earliest()
        .or_else(|| Local.from_local_datetime(&(d.and_time(t) + Duration::hours(1))).earliest())
        .ok_or("Bu saat bu tarihte yok")
}


/// The date and time fields for a moment.
pub fn fields(at: DateTime<Local>) -> (String, String) {
    (at.format("%d.%m.%Y").to_string(), at.format("%H:%M").to_string())
}

/// Ready-made choices: "in an hour", "this evening", "tomorrow morning".
pub fn preset(name: &str, now: DateTime<Local>) -> Option<DateTime<Local>> {
    let at_hour = |day: DateTime<Local>, h: u32| {
        let t = NaiveTime::from_hms_opt(h, 0, 0)?;
        Local.from_local_datetime(&day.date_naive().and_time(t)).earliest()
    };
    match name {
        "hour" => {
            let t = now + Duration::hours(1);
            t.with_second(0).and_then(|t| t.with_nanosecond(0))
        }
        // 20:00 today, or tomorrow when it is already later.
        "evening" => {
            let today = at_hour(now, 20)?;
            if today > now { Some(today) } else { at_hour(now + Duration::days(1), 20) }
        }
        "morning" => at_hour(now + Duration::days(1), 9),
        _ => None,
    }
}

/// "bugün 21:30", "yarın 09:00", "07.12.2026 10:15".
pub fn when_label(at: i64, now: DateTime<Local>) -> String {
    let Some(t) = Local.timestamp_opt(at, 0).single() else { return String::new() };
    let days = (t.date_naive() - now.date_naive()).num_days();
    let clock = t.format("%H:%M");
    match days {
        0 => format!("bugün {clock}"),
        1 => format!("yarın {clock}"),
        _ => format!("{} {clock}", t.format("%d.%m.%Y")),
    }
}

/// Which plans go now: due, and not among those the user still has to
/// decide about.
pub fn due<'a>(items: &'a [Scheduled], now: i64, held: &[i64]) -> Vec<&'a Scheduled> {
    items.iter().filter(|s| s.at <= now && !held.contains(&s.id)).collect()
}

#[derive(Default)]
struct State {
    /// Plans missed while the app was closed, waiting for the user.
    held: Vec<i64>,
    in_flight: std::collections::HashSet<i64>,
    failed: std::collections::HashSet<i64>,
    /// The plan being edited; 0 for a new one.
    editing: i64,
    items: Rc<VecModel<SchedItem>>,
    missed: Rc<VecModel<SchedItem>>,
    shown: Vec<Scheduled>,
    timer: Option<slint::Timer>,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::default();
}

fn all(s: &Shared, chat: Option<&str>) -> Vec<Scheduled> {
    let db = s.db.lock().unwrap();
    db.as_ref().and_then(|db| db.scheduled(chat).ok()).unwrap_or_default()
}

fn with_db<T>(s: &Shared, f: impl FnOnce(&crate::db::Db) -> rusqlite::Result<T>) -> Option<T> {
    let db = s.db.lock().unwrap();
    match db.as_ref().map(f) {
        Some(Ok(v)) => Some(v),
        Some(Err(e)) => {
            log::warn!("scheduled message: {e}");
            None
        }
        None => None,
    }
}

fn item(sc: &Scheduled, now: DateTime<Local>, name: String) -> SchedItem {
    SchedItem { id: sc.id as i32, text: sc.text.clone().into(), when: when_label(sc.at, now).into(), chat: name.into() }
}

/// Shows the open chat's plans under its messages, when they changed.
pub fn sync_ui(app: &AppWindow, s: &Shared) {
    let chat = app.get_current_chat_id().to_string();
    let list = if chat.is_empty() { Vec::new() } else { all(s, Some(&chat)) };
    STATE.with_borrow_mut(|st| {
        if st.shown == list {
            return;
        }
        let now = Local::now();
        st.items.set_vec(list.iter().map(|sc| item(sc, now, String::new())).collect::<Vec<_>>());
        st.shown = list;
    });
}

fn chat_name(s: &Shared, chat: &str) -> String {
    let data = s.data.lock().unwrap();
    data.chats.get(chat).map(|c| c.display_name()).unwrap_or_else(|| crate::backend::fallback_name(&data, chat))
}

/// Sends what is due. Waits while there is no connection.
fn tick(app: &AppWindow, s: &Arc<Shared>) {
    if !app.get_online() {
        return;
    }
    let now = chrono::Utc::now().timestamp();
    // A cache write can hold this lock for a while. Retry next tick
    // instead of blocking the UI during a scroll.
    let items = {
        let Ok(db) = s.db.try_lock() else { return };
        let Some(db) = db.as_ref() else { return };
        match db.due_plans(now) {
            Ok(items) => items,
            Err(e) => {
                log::warn!("due plans: {e}");
                return;
            }
        }
    };
    let held = STATE.with_borrow(|st| st.held.clone());
    let editing = app.global::<ScheduleState>().get_open();
    for sc in due(&items, now, &held) {
        if !STATE.with_borrow(|st| st.failed.contains(&sc.id) || (editing && st.editing == sc.id)) {
            dispatch(s, sc);
        }
    }
}

fn dispatch(s: &Arc<Shared>, sc: &Scheduled) {
    let id = sc.id;
    if !STATE.with_borrow_mut(|st| st.in_flight.insert(id)) { return; }
    let weak = Arc::downgrade(s);
    let delivery = crate::backend::Delivery::new(move |sent| {
        let Some(s) = weak.upgrade() else { return };
        let removed = sent && with_db(&s, |db| db.schedule_remove(id)).is_some();
        let shared = s.clone();
        let finish = move |app: AppWindow| {
            STATE.with_borrow_mut(|st| {
                st.in_flight.remove(&id);
                if removed { st.failed.remove(&id); } else { st.failed.insert(id); }
            });
            show_toast(&app, if removed { "Planlı mesaj gönderildi" }
                else if sent { "Mesaj gönderildi ama plan silinemedi. Tekrar göndermeyin." }
                else { "Mesaj gönderilemedi. Planı düzenleyin veya yeniden gönderin." });
            sync_ui(&app, &shared);
        };
        if let Some(app) = s.window() { finish(app); } else { s.ui_do(finish); }
    });
    s.send(Cmd::Tracked { chat: sc.chat.clone(), text: sc.text.clone(), delivery });
}

/// Opens the planning dialog, for a new message or one already planned.
fn open_dialog(app: &AppWindow, editing: i64, text: &str, at: DateTime<Local>) {
    STATE.with_borrow_mut(|st| st.editing = editing);
    let g = app.global::<ScheduleState>();
    let (d, t) = fields(at);
    g.set_text(text.into());
    g.set_date(d.into());
    g.set_time(t.into());
    g.set_error("".into());
    g.set_editing(editing != 0);
    g.set_open(true);
}

fn save(app: &AppWindow, s: &Arc<Shared>) {
    let g = app.global::<ScheduleState>();
    let text = g.get_text().trim().to_string();
    if text.is_empty() {
        g.set_error("Mesaj boş olamaz".into());
        return;
    }
    let at = match parse_when(&g.get_date(), &g.get_time()) {
        Ok(at) => at,
        Err(e) => {
            g.set_error(e.into());
            return;
        }
    };
    if at <= Local::now() {
        g.set_error("Gelecekte bir zaman seç".into());
        return;
    }
    let chat = app.get_current_chat_id().to_string();
    let editing = STATE.with_borrow(|st| st.editing);
    let ok = if editing != 0 {
        with_db(s, |db| db.schedule_update(editing, &text, at.timestamp())).is_some()
    } else {
        !chat.is_empty() && with_db(s, |db| db.schedule_add(&chat, &text, at.timestamp())).is_some()
    };
    if !ok {
        g.set_error("Kaydedilemedi".into());
        return;
    }
    g.set_open(false);
    STATE.with_borrow_mut(|st| { st.failed.remove(&editing); });
    if editing == 0 {
        app.set_draft("".into());
    }
    show_toast(app, &format!("Planlandı: {}", when_label(at.timestamp(), Local::now())));
    sync_ui(app, s);
    app.invoke_scroll_to_bottom();
}

/// Asks about plans whose time passed while the app was closed.
fn check_missed(app: &AppWindow, s: &Shared) {
    let now = chrono::Utc::now().timestamp();
    let missed: Vec<Scheduled> = all(s, None).into_iter().filter(|sc| sc.at <= now).collect();
    if missed.is_empty() {
        return;
    }
    let local_now = Local::now();
    let items: Vec<SchedItem> = missed.iter().map(|sc| item(sc, local_now, chat_name(s, &sc.chat))).collect();
    STATE.with_borrow_mut(|st| {
        st.held = missed.iter().map(|sc| sc.id).collect();
        st.missed.set_vec(items);
    });
    app.global::<ScheduleState>().set_missed_open(true);
}

/// The missed plans: sent now (`send`) or dropped.
fn settle_missed(app: &AppWindow, s: &Arc<Shared>, send: bool) {
    let held = STATE.with_borrow_mut(|st| {
        st.missed.set_vec(Vec::new());
        std::mem::take(&mut st.held)
    });
    if !send {
        for id in held {
            with_db(s, |db| db.schedule_remove(id));
        }
    }
    // Sent ones are due already: the next tick takes them once connected.
    app.global::<ScheduleState>().set_missed_open(false);
    sync_ui(app, s);
    if send {
        tick(app, s);
    }
}

pub fn install(app: &AppWindow, shared: &Arc<Shared>) {
    let g = app.global::<ScheduleState>();
    STATE.with_borrow(|st| {
        g.set_items(ModelRc::from(st.items.clone()));
        g.set_missed(ModelRc::from(st.missed.clone()));
    });

    let weak = app.as_weak();
    g.on_open_new(move || {
        let Some(app) = weak.upgrade() else { return };
        if app.get_current_chat_id().is_empty() {
            return;
        }
        let at = preset("hour", Local::now()).unwrap_or_else(Local::now);
        open_dialog(&app, 0, &app.get_draft(), at);
    });
    let weak = app.as_weak();
    g.on_preset(move |name| {
        let Some(app) = weak.upgrade() else { return };
        if let Some(at) = preset(&name, Local::now()) {
            let (d, t) = fields(at);
            let g = app.global::<ScheduleState>();
            g.set_date(d.into());
            g.set_time(t.into());
            g.set_error("".into());
        }
    });
    let (s, weak) = (shared.clone(), app.as_weak());
    g.on_save(move || {
        if let Some(app) = weak.upgrade() {
            save(&app, &s);
        }
    });
    let (s, weak) = (shared.clone(), app.as_weak());
    g.on_action(move |action, id| {
        let Some(app) = weak.upgrade() else { return };
        let id = id as i64;
        if STATE.with_borrow(|st| st.in_flight.contains(&id)) {
            show_toast(&app, "Mesaj gönderiliyor");
            return;
        }
        let Some(sc) = all(&s, None).into_iter().find(|sc| sc.id == id) else { return };
        match action.as_str() {
            "edit" => {
                let at = Local.timestamp_opt(sc.at, 0).single().unwrap_or_else(Local::now);
                open_dialog(&app, id, &sc.text, at);
            }
            "now" => {
                dispatch(&s, &sc);
            }
            "cancel" => {
                if with_db(&s, |db| db.schedule_remove(id)).is_some() {
                    STATE.with_borrow_mut(|st| { st.failed.remove(&id); });
                    show_toast(&app, "Planlı mesaj iptal edildi");
                }
            }
            _ => {}
        }
        sync_ui(&app, &s);
    });
    let (s, weak) = (shared.clone(), app.as_weak());
    g.on_send_missed(move || {
        if let Some(app) = weak.upgrade() {
            settle_missed(&app, &s, true);
        }
    });
    let (s, weak) = (shared.clone(), app.as_weak());
    g.on_drop_missed(move || {
        if let Some(app) = weak.upgrade() {
            settle_missed(&app, &s, false);
        }
    });

    check_missed(app, shared);
    let (s, weak) = (shared.clone(), app.as_weak());
    let timer = slint::Timer::default();
    timer.start(slint::TimerMode::Repeated, TICK, move || {
        if let Some(app) = weak.upgrade() {
            tick(&app, &s);
        }
    });
    STATE.with_borrow_mut(|st| st.timer = Some(timer));
}

/// For tests: what the timer would do now.
#[cfg(test)]
pub fn tick_now(app: &AppWindow, s: &Arc<Shared>) {
    tick(app, s);
}

#[cfg(test)]
pub fn check_missed_now(app: &AppWindow, s: &Shared) {
    check_missed(app, s);
}

#[cfg(test)]
pub fn planned_count() -> usize {
    STATE.with_borrow(|st| st.items.row_count())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> DateTime<Local> {
        Local.with_ymd_and_hms(y, mo, d, h, mi, 0).single().unwrap()
    }

    #[test]
    fn parses_turkish_dates_and_times() {
        assert_eq!(parse_when("07.12.2026", "21:30").unwrap(), at(2026, 12, 7, 21, 30));
        assert_eq!(parse_when("7.12.26", "9.05").unwrap(), at(2026, 12, 7, 9, 5));
        assert_eq!(parse_when(" 2026-12-07 ", " 09:05 ").unwrap(), at(2026, 12, 7, 9, 5));
        assert!(parse_when("32.12.2026", "10:00").is_err());
        assert!(parse_when("07.12.2026", "25:00").is_err());
        assert!(parse_when("yarın", "10:00").is_err());
        let (d, t) = fields(at(2026, 1, 2, 3, 4));
        assert_eq!((d.as_str(), t.as_str()), ("02.01.2026", "03:04"));
    }

    #[test]
    fn presets() {
        let now = at(2026, 12, 5, 18, 10);
        assert_eq!(preset("hour", now).unwrap(), at(2026, 12, 5, 19, 10));
        assert_eq!(preset("evening", now).unwrap(), at(2026, 12, 5, 20, 0));
        assert_eq!(preset("evening", at(2026, 12, 5, 21, 0)).unwrap(), at(2026, 12, 6, 20, 0));
        assert_eq!(preset("morning", now).unwrap(), at(2026, 12, 6, 9, 0));
        assert!(preset("?", now).is_none());
    }

    #[test]
    fn labels() {
        let now = at(2026, 12, 5, 18, 0);
        assert_eq!(when_label(at(2026, 12, 5, 21, 30).timestamp(), now), "bugün 21:30");
        assert_eq!(when_label(at(2026, 12, 6, 9, 0).timestamp(), now), "yarın 09:00");
        assert_eq!(when_label(at(2026, 12, 24, 9, 0).timestamp(), now), "24.12.2026 09:00");
    }

    #[test]
    fn only_due_and_not_held() {
        let sc = |id, at| Scheduled { id, chat: "c".into(), text: "x".into(), at };
        let items = [sc(1, 100), sc(2, 200), sc(3, 300)];
        let ids = |v: Vec<&Scheduled>| v.iter().map(|s| s.id).collect::<Vec<_>>();
        assert_eq!(ids(due(&items, 250, &[])), [1, 2]);
        assert_eq!(ids(due(&items, 250, &[1])), [2]);
        assert!(due(&items, 50, &[]).is_empty());
    }
}
