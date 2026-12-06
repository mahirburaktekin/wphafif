//! Voice calls (#19). [`step`] is the call's state machine and does no I/O,
//! so it is tested on its own; the rest runs its effects against
//! whatsapp-rust's call engine (`client.voip()`), the sound devices
//! (`call_audio`) and `CallState` in the window.
//!
//! A call is only placed or answered after the user presses a button: an
//! offer arriving here only rings.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use slint::ComponentHandle;
use whatsapp_rust::Client;
use whatsapp_rust::Jid;
use whatsapp_rust::voip::CallHandle;
use whatsapp_rust::wacore::types::call::{CallAction, IncomingCall};

use crate::backend::Cmd;
use crate::call_audio::CallAudio;
use crate::call_video::{self, CallVideo};
use crate::db::CallRow;
use crate::ui::Shared;
use whatsapp_rust::prelude::wa;
use crate::{AppWindow, CallLogItem, CallState};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Phase {
    #[default]
    Idle,
    Incoming,
    /// Our call is ringing on the other side.
    Ringing,
    Connecting,
    Active,
    Ended,
}

impl Phase {
    /// The value of `CallState.phase`.
    pub fn as_str(self) -> &'static str {
        match self {
            Phase::Idle => "",
            Phase::Incoming => "incoming",
            Phase::Ringing => "ringing",
            Phase::Connecting => "connecting",
            Phase::Active => "active",
            Phase::Ended => "ended",
        }
    }

    fn live(self) -> bool {
        !matches!(self, Phase::Idle | Phase::Ended)
    }
}

/// The current (or last) call.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Call {
    pub phase: Phase,
    pub call_id: String,
    pub chat: String,
    pub video: bool,
    pub muted: bool,
    pub outgoing: bool,
    pub started: Option<Instant>,
    pub note: String,
}

impl Call {
    /// "03:12", or "1:02:03" past an hour.
    pub fn duration(&self, now: Instant) -> String {
        let Some(t) = self.started else { return String::new() };
        let s = now.saturating_duration_since(t).as_secs();
        if s >= 3600 {
            format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
        } else {
            format!("{:02}:{:02}", s / 60, s % 60)
        }
    }
}

/// What happens to a call.
#[derive(Clone, Debug, PartialEq)]
pub enum Ev {
    /// The user pressed a call button.
    Start {
        chat: String,
        video: bool,
    },
    /// An offer for a 1:1 call arrived.
    Offer {
        call_id: String,
        chat: String,
        video: bool,
    },
    Accept,
    Reject,
    Hangup,
    ToggleMute,
    /// Our offer went out.
    Placed {
        call_id: String,
    },
    /// The engine's phase of the call.
    Remote(Phase),
    /// The call ended on the other side or in the engine. `None` matches any.
    Ended {
        call_id: Option<String>,
        note: String,
    },
    Failed(String),
    /// The "ended" screen closes.
    Dismiss,
}

/// Effects of a step, run by [`handle`].
#[derive(Clone, Debug, PartialEq)]
pub enum Act {
    Dial {
        chat: String,
        video: bool,
    },
    Answer,
    Decline,
    HangUp,
    Mute(bool),
    /// Free the sound devices and the engine's handle.
    Release,
    /// Close the "ended" screen in a moment.
    DismissLater,
}

/// The state machine. Events that do not fit the current phase are ignored.
pub fn step(c: &mut Call, ev: Ev, now: Instant) -> Vec<Act> {
    use Phase::*;
    match ev {
        Ev::Start { chat, video } if !c.phase.live() && !chat.is_empty() => {
            *c = Call {
                phase: Connecting,
                chat: chat.clone(),
                video,
                outgoing: true,
                note: "Aranıyor…".into(),
                ..Default::default()
            };
            vec![Act::Dial { chat, video }]
        }
        Ev::Offer { call_id, chat, video } if !c.phase.live() => {
            *c = Call { phase: Incoming, call_id, chat, video, ..Default::default() };
            vec![]
        }
        Ev::Accept if c.phase == Incoming => {
            c.phase = Connecting;
            c.note = "Bağlanıyor…".into();
            vec![Act::Answer]
        }
        Ev::Reject | Ev::Hangup if c.phase == Incoming => {
            end(c, "Reddedildi");
            vec![Act::Decline, Act::Release, Act::DismissLater]
        }
        Ev::Hangup if c.phase.live() => {
            end(c, "Arama bitti");
            vec![Act::HangUp, Act::Release, Act::DismissLater]
        }
        Ev::ToggleMute if c.phase.live() && c.phase != Incoming => {
            c.muted = !c.muted;
            vec![Act::Mute(c.muted)]
        }
        Ev::Placed { call_id } if c.outgoing && c.phase.live() => {
            c.call_id = call_id;
            vec![]
        }
        // Our hang-up raced the dial: the handle that just arrived goes too.
        Ev::Placed { .. } => vec![Act::HangUp, Act::Release],
        Ev::Remote(p) if c.phase.live() && c.phase != Incoming && c.phase != p => match p {
            Active => {
                c.phase = Active;
                c.started.get_or_insert(now);
                c.note.clear();
                vec![]
            }
            Ringing if c.outgoing && c.started.is_none() => {
                c.phase = Ringing;
                c.note = "Çalıyor…".into();
                vec![]
            }
            Ended => {
                let note = if c.started.is_none() && c.outgoing { "Cevap verilmedi" } else { "Arama bitti" };
                end(c, note);
                vec![Act::Release, Act::DismissLater]
            }
            _ => vec![],
        },
        Ev::Ended { call_id, note }
            if c.phase.live() && call_id.as_ref().is_none_or(|id| *id == c.call_id) =>
        {
            end(c, &note);
            vec![Act::Release, Act::DismissLater]
        }
        Ev::Failed(msg) if c.phase.live() => {
            end(c, &msg);
            vec![Act::HangUp, Act::Release, Act::DismissLater]
        }
        Ev::Dismiss if c.phase == Ended => {
            *c = Call::default();
            vec![]
        }
        _ => vec![],
    }
}

fn end(c: &mut Call, note: &str) {
    c.phase = Phase::Ended;
    c.note = note.into();
}

/// What lives next to the state machine while a call runs.
#[derive(Default)]
struct Live {
    call: Call,
    offer: Option<Box<IncomingCall>>,
    handle: Option<Arc<CallHandle>>,
    audio: Option<CallAudio>,
    video: Option<Arc<CallVideo>>,
}

static LIVE: Mutex<Option<Live>> = Mutex::new(None);

fn with_live<R>(f: impl FnOnce(&mut Live) -> R) -> R {
    let mut g = LIVE.lock().unwrap();
    f(g.get_or_insert_with(Live::default))
}

/// The engine's handle of the running call, for video (start_video,
/// accept_video and the rest).
#[allow(dead_code)] // used by video calls
pub fn current_handle() -> Option<Arc<CallHandle>> {
    with_live(|l| l.handle.clone())
}

/// Wires `CallState`'s callbacks. Each becomes a `Cmd::Call` for the
/// WhatsApp thread.
pub fn install(app: &AppWindow, s: &Arc<Shared>) {
    let g = app.global::<CallState>();
    let send = |ev: fn() -> Ev| {
        let s = s.clone();
        move || s.send(Cmd::Call(ev()))
    };
    g.on_accept(send(|| Ev::Accept));
    g.on_reject(send(|| Ev::Reject));
    g.on_hangup(send(|| Ev::Hangup));
    g.on_toggle_mute(send(|| Ev::ToggleMute));
    let s2 = s.clone();
    g.on_toggle_camera(move || toggle_camera(&s2));
    let s2 = s.clone();
    g.on_start_call(move |chat| s2.send(Cmd::Call(Ev::Start { chat: chat.into(), video: false })));
    let s2 = s.clone();
    g.on_start_video_call(move |chat| s2.send(Cmd::Call(Ev::Start { chat: chat.into(), video: true })));
    let s2 = s.clone();
    g.on_call_back(move |chat, video| s2.send(Cmd::Call(Ev::Start { chat: chat.into(), video })));
    let w = app.as_weak();
    g.on_toggle_speaker(move || {
        // One output device for now: the switch is only shown.
        if let Some(app) = w.upgrade() {
            let g = app.global::<CallState>();
            g.set_speaker(!g.get_speaker());
        }
    });
    let w = app.as_weak();
    let s3 = s.clone();
    g.on_open_history(move || {
        if let Some(app) = w.upgrade() {
            let g = app.global::<CallState>();
            let items = history_items(&s3);
            g.set_history(slint::ModelRc::new(slint::VecModel::from(items)));
            g.set_missed(0);
            g.set_history_open(true);
        }
    });
    let w = app.as_weak();
    g.on_close_history(move || {
        if let Some(app) = w.upgrade() {
            app.global::<CallState>().set_history_open(false);
        }
    });
}

/// A `<call>` stanza from the server.
pub fn on_incoming(s: &Arc<Shared>, client: &Arc<Client>, inc: &IncomingCall) {
    let ev = match &inc.action {
        // Offline offers are old: the library reports them as missed.
        CallAction::Offer { call_id, call_creator, caller_pn, is_video, group_jid, .. }
            if !inc.offline && group_jid.is_none() && inc.group.is_none() =>
        {
            let chat = caller_pn.as_ref().unwrap_or(call_creator).to_non_ad().to_string();
            if with_live(|l| l.call.phase.live()) {
                // Busy: leave it ringing on the phone.
                return;
            }
            with_live(|l| l.offer = Some(Box::new(inc.clone())));
            crate::notify::show(
                chat_name(s, &chat),
                if *is_video { "Görüntülü arama" } else { "Sesli arama" }.into(),
                Some(chat.clone()),
            );
            Ev::Offer { call_id: call_id.clone(), chat, video: *is_video }
        }
        CallAction::Terminate { call_id, .. } => {
            let note = if with_live(|l| l.call.phase == Phase::Incoming) {
                "Cevapsız arama"
            } else {
                "Arama bitti"
            };
            Ev::Ended { call_id: Some(call_id.clone()), note: note.into() }
        }
        // No reason is the user declining; "busy"/"enc" are single devices.
        CallAction::Reject { call_id, reason: None, .. } => {
            Ev::Ended { call_id: Some(call_id.clone()), note: "Reddedildi".into() }
        }
        _ => return,
    };
    handle_now(s, client, ev);
}

/// The phone (or another device) answered or declined the ringing call.
pub fn on_elsewhere(s: &Arc<Shared>, client: &Arc<Client>, call_id: &str) {
    handle_now(
        s,
        client,
        Ev::Ended { call_id: Some(call_id.into()), note: "Başka cihazda yanıtlandı".into() },
    );
}

pub fn on_missed(s: &Arc<Shared>, client: &Arc<Client>, call_id: &str) {
    handle_now(s, client, Ev::Ended { call_id: Some(call_id.into()), note: "Cevapsız arama".into() });
}

fn handle_now(s: &Arc<Shared>, client: &Arc<Client>, ev: Ev) {
    let (s, client) = (s.clone(), client.clone());
    tokio::spawn(async move { handle(s, client, ev).await });
}

/// Steps the machine and runs what it asks for.
pub fn handle(
    s: Arc<Shared>,
    client: Arc<Client>,
    ev: Ev,
) -> std::pin::Pin<Box<dyn Future<Output = ()> + Send>> {
    Box::pin(handle_inner(s, client, ev))
}

async fn handle_inner(s: Arc<Shared>, client: Arc<Client>, ev: Ev) {
    let (acts, call, ended) = with_live(|l| {
        let was_live = l.call.phase.live();
        let acts = step(&mut l.call, ev, Instant::now());
        (acts, l.call.clone(), was_live && l.call.phase == Phase::Ended)
    });
    show(&s, &call);
    if ended {
        log_call(&s, &call);
    }
    for act in acts {
        if let Err(e) = run(&s, &client, act, &call).await {
            log::warn!("arama: {e}");
            handle(s.clone(), client.clone(), Ev::Failed(e)).await;
            return;
        }
    }
}

async fn run(s: &Arc<Shared>, client: &Arc<Client>, act: Act, call: &Call) -> Result<(), String> {
    match act {
        Act::Dial { chat, video } => {
            let jid: Jid = chat.parse().map_err(|_| "Geçersiz numara".to_string())?;
            let (audio, mic, spk, err) = CallAudio::start(false);
            if let Some(e) = err {
                s.toast(&e);
            }
            let voip = client.voip();
            let mut b = voip.call(&jid).audio_opus(mic, spk);
            let cam = if video { Some(open_video(s).await) } else { None };
            if let Some(v) = &cam {
                let (src, sink) = v.ports();
                b = b.video(src, sink);
            }
            let handle = b.start().await.map_err(|e| format!("Aranamadı: {e}"))?;
            let handle = Arc::new(handle);
            with_live(|l| l.video = cam);
            let call_id = handle.call_id().to_string();
            with_live(|l| {
                l.handle = Some(handle.clone());
                l.audio = Some(audio);
            });
            watch(s.clone(), client.clone(), handle);
            self::handle(s.clone(), client.clone(), Ev::Placed { call_id }).await;
        }
        Act::Answer => {
            let offer = with_live(|l| l.offer.take()).ok_or("Arama artık yok")?;
            let (audio, mic, spk, err) = CallAudio::start(call.muted);
            if let Some(e) = err {
                s.toast(&e);
            }
            let voip = client.voip();
            let mut b = voip.accept(&offer).audio_opus(mic, spk);
            let cam = if call.video { Some(open_video(s).await) } else { None };
            if let Some(v) = &cam {
                let (src, sink) = v.ports();
                b = b.video(src, sink);
            }
            let handle = b.start().await.map_err(|e| format!("Açılamadı: {e}"))?;
            let handle = Arc::new(handle);
            with_live(|l| l.video = cam);
            with_live(|l| {
                l.handle = Some(handle.clone());
                l.audio = Some(audio);
            });
            watch(s.clone(), client.clone(), handle);
        }
        Act::Decline => {
            if let Some(offer) = with_live(|l| l.offer.take()) {
                client.voip().reject(&offer).await.map_err(|e| e.to_string())?;
            }
        }
        Act::HangUp => {
            if let Some(h) = with_live(|l| l.handle.clone()) {
                h.terminate().await;
            }
        }
        Act::Mute(m) => {
            let h = with_live(|l| {
                if let Some(a) = &l.audio {
                    a.set_muted(m);
                }
                l.handle.clone()
            });
            if let Some(h) = h {
                let _ = h.set_muted(m).await;
            }
        }
        Act::Release => {
            let (h, audio, video) = with_live(|l| {
                l.offer = None;
                (l.handle.take(), l.audio.take(), l.video.take())
            });
            drop(audio);
            // Camera, encoder and decoder go on a side thread: joining them
            // must not hold the async runtime.
            if let Some(v) = video {
                std::thread::spawn(move || drop(v));
            }
            if let Some(h) = h {
                h.hangup_local().await;
            }
        }
        Act::DismissLater => {
            let (s, client) = (s.clone(), client.clone());
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(2)).await;
                handle(s, client, Ev::Dismiss).await;
            });
        }
    }
    Ok(())
}

/// Follows the engine's phase and writes the duration every second.
fn watch(s: Arc<Shared>, client: Arc<Client>, h: Arc<CallHandle>) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_millis(500));
        loop {
            tokio::select! {
                _ = h.wait_ended() => break,
                _ = tick.tick() => {}
            }
            // A newer call replaced this one.
            if !with_live(|l| l.handle.as_ref().is_some_and(|x| Arc::ptr_eq(x, &h))) {
                return;
            }
            let p = if h.media_connected() {
                Phase::Active
            } else {
                match h.phase() {
                    Some(whatsapp_rust::wacore::voip_control::CallPhase::Ringing) => Phase::Ringing,
                    Some(whatsapp_rust::wacore::voip_control::CallPhase::Active) => Phase::Active,
                    Some(whatsapp_rust::wacore::voip_control::CallPhase::Ended) => Phase::Ended,
                    _ => Phase::Connecting,
                }
            };
            handle(s.clone(), client.clone(), Ev::Remote(p)).await;
        }
        if with_live(|l| l.handle.as_ref().is_some_and(|x| Arc::ptr_eq(x, &h))) {
            handle(s, client, Ev::Remote(Phase::Ended)).await;
        }
    });
}

/// Whether an ended call is a missed one: an incoming call nobody answered
/// here or elsewhere.
pub fn missed(c: &Call) -> bool {
    !c.outgoing && c.started.is_none() && c.note == "Cevapsız arama"
}

/// How many lines the call list shows.
const HISTORY_SHOWN: i64 = 200;

fn log_call(s: &Arc<Shared>, c: &Call) {
    let miss = missed(c);
    let id = if c.call_id.is_empty() { format!("hafif-{}", chrono::Utc::now().timestamp_millis()) } else { c.call_id.clone() };
    save_call(
        s,
        &CallRow {
            id,
            chat: c.chat.clone(),
            ts: chrono::Utc::now().timestamp(),
            video: c.video,
            incoming: !c.outgoing,
            missed: miss,
        },
    );
    s.ui_do(move |app| {
        let g = app.global::<CallState>();
        g.set_minimized(false);
        g.set_has_remote_frame(false);
        g.set_has_local_frame(false);
        if miss {
            g.set_missed(g.get_missed() + 1);
        }
    });
}

fn save_call(s: &Shared, row: &CallRow) {
    if let Some(db) = s.db.lock().unwrap().as_ref() {
        if let Err(e) = db.call_put(row) {
            log::warn!("Arama kaydı yazılamadı: {e}");
        }
    }
}

/// The call list from the database, newest first.
fn history_items(s: &Shared) -> Vec<CallLogItem> {
    let rows = s.db.lock().unwrap().as_ref().and_then(|db| db.calls_recent(HISTORY_SHOWN).ok()).unwrap_or_default();
    rows.into_iter()
        .map(|r| {
            let name = chat_name(s, &r.chat);
            CallLogItem {
                chat: r.chat.into(),
                initials: initials(&name).into(),
                name: name.into(),
                time: chrono::DateTime::from_timestamp(r.ts, 0)
                    .map(|t| t.with_timezone(&chrono::Local).format("%d.%m %H:%M").to_string())
                    .unwrap_or_default()
                    .into(),
                video: r.video,
                incoming: r.incoming,
                missed: r.missed,
            }
        })
        .collect()
}

/// A call from the phone's call history: `Event::CallLogSync` (app state)
/// or `Event::CallLogHistory` (history sync at linking). Who the call was
/// with comes from the creator, or for our own calls from the participants;
/// `record.is_incoming` is not trusted (see the library's call_log docs).
pub fn from_phone(
    s: &Shared,
    record: &wa::CallLogRecord,
    call_id: Option<&str>,
    creator: Option<&Jid>,
    from_me: Option<bool>,
    ts: Option<i64>,
    own: &[String],
) {
    let Some(mut row) = synced_row(record, call_id, creator, from_me, ts, own) else { return };
    row.chat = s.data.lock().unwrap().chat_id(&row.chat);
    save_call(s, &row);
}

/// The call list line for a synced record; `chat` is still the raw JID.
fn synced_row(
    record: &wa::CallLogRecord,
    call_id: Option<&str>,
    creator: Option<&Jid>,
    from_me: Option<bool>,
    ts: Option<i64>,
    own: &[String],
) -> Option<CallRow> {
    use wa::call_log_record::CallResult;
    let id = record.call_id.as_deref().or(call_id).filter(|i| !i.is_empty())?.to_string();
    let from_me = from_me?;
    let chat = if let Some(g) = record.group_jid.as_deref().filter(|g| !g.is_empty()) {
        g.to_string()
    } else if from_me {
        record
            .participants
            .iter()
            .filter_map(|p| p.user_jid.as_deref()?.parse::<Jid>().ok())
            .find(|j| !own.iter().any(|o| *o == j.user))?
            .to_non_ad_string()
    } else {
        creator?.to_non_ad_string()
    };
    let ts = record.start_time.filter(|t| *t > 0).or(ts)?;
    let incoming = !from_me;
    let missed = incoming && record.call_result == Some(CallResult::MISSED);
    Some(CallRow { id, chat, ts, video: record.is_video.unwrap_or(false), incoming, missed })
}

fn chat_name(s: &Shared, chat: &str) -> String {
    let data = s.data.lock().unwrap();
    data.chats
        .get(chat)
        .map(|c| c.display_name())
        .unwrap_or_else(|| crate::backend::fallback_name(&data, chat))
}

/// Up to two letters for the round picture.
pub fn initials(name: &str) -> String {
    let mut it = name.split_whitespace().filter_map(|w| w.chars().find(|c| c.is_alphanumeric()));
    it.by_ref().take(2).flat_map(|c| c.to_uppercase()).collect()
}

/// Writes the call into `CallState`.
fn show(s: &Arc<Shared>, c: &Call) {
    let name = if c.chat.is_empty() { String::new() } else { chat_name(s, &c.chat) };
    let number = c
        .chat
        .split('@')
        .next()
        .filter(|n| n.chars().all(|d| d.is_ascii_digit()))
        .map(|n| format!("+{n}"))
        .unwrap_or_default();
    let avatar = crate::ui::avatar_path(&s.media_dir(), &c.chat);
    let c = c.clone();
    let duration = c.duration(Instant::now());
    s.ui_do(move |app| {
        let g = app.global::<CallState>();
        if g.get_chat() != c.chat.as_str() {
            let img = slint::Image::load_from_path(&avatar).ok();
            g.set_has_avatar(img.is_some());
            g.set_avatar(img.unwrap_or_default());
        }
        g.set_phase(c.phase.as_str().into());
        g.set_chat(c.chat.as_str().into());
        g.set_initials(initials(&name).into());
        g.set_name(name.into());
        g.set_number(number.into());
        g.set_video(c.video);
        g.set_muted(c.muted);
        g.set_note(c.note.as_str().into());
        g.set_duration(duration.into());
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now() -> Instant {
        Instant::now()
    }

    fn incoming() -> Call {
        let mut c = Call::default();
        step(
            &mut c,
            Ev::Offer { call_id: "C1".into(), chat: "905@s.whatsapp.net".into(), video: false },
            now(),
        );
        c
    }

    fn rec(result: wa::call_log_record::CallResult, peers: &[&str]) -> wa::CallLogRecord {
        let mut r = wa::CallLogRecord::default();
        r.call_id = Some("C1".into());
        r.start_time = Some(1_700_000_000);
        r.call_result = Some(result);
        for p in peers {
            let mut pi = wa::call_log_record::ParticipantInfo::default();
            pi.user_jid = Some((*p).into());
            r.participants.push(pi);
        }
        r
    }

    #[test]
    fn synced_missed_call_from_someone() {
        use wa::call_log_record::CallResult;
        let r = rec(CallResult::MISSED, &[]);
        let them: Jid = "905551112233@s.whatsapp.net".parse().unwrap();
        let row = synced_row(&r, None, Some(&them), Some(false), None, &["905550000000".into()]).unwrap();
        assert_eq!(row.chat, "905551112233@s.whatsapp.net");
        assert!(row.incoming && row.missed);
        assert_eq!((row.id.as_str(), row.ts), ("C1", 1_700_000_000));
    }

    #[test]
    fn synced_own_call_is_with_the_other_participant() {
        use wa::call_log_record::CallResult;
        let r = rec(CallResult::MISSED, &["905550000000@s.whatsapp.net", "905551112233@s.whatsapp.net"]);
        let me: Jid = "905550000000@s.whatsapp.net".parse().unwrap();
        let row = synced_row(&r, None, Some(&me), Some(true), None, &["905550000000".into()]).unwrap();
        assert_eq!(row.chat, "905551112233@s.whatsapp.net");
        // Our own unanswered call is not a missed one.
        assert!(!row.incoming && !row.missed);
        // Without a known direction there is no line.
        assert!(synced_row(&r, None, Some(&me), None, None, &[]).is_none());
    }

    #[test]
    fn outgoing_call_rings_connects_and_ends() {
        let mut c = Call::default();
        let acts = step(&mut c, Ev::Start { chat: "905@s.whatsapp.net".into(), video: false }, now());
        assert_eq!(acts, vec![Act::Dial { chat: "905@s.whatsapp.net".into(), video: false }]);
        assert_eq!(c.phase, Phase::Connecting);
        step(&mut c, Ev::Placed { call_id: "C9".into() }, now());
        step(&mut c, Ev::Remote(Phase::Ringing), now());
        assert_eq!(c.phase, Phase::Ringing);
        step(&mut c, Ev::Remote(Phase::Active), now());
        assert_eq!(c.phase, Phase::Active);
        assert_eq!(c.duration(c.started.unwrap() + Duration::from_secs(192)), "03:12");
        let acts = step(&mut c, Ev::Hangup, now());
        assert_eq!(acts, vec![Act::HangUp, Act::Release, Act::DismissLater]);
        assert_eq!(c.phase, Phase::Ended);
        step(&mut c, Ev::Dismiss, now());
        assert_eq!(c, Call::default());
    }

    #[test]
    fn unanswered_outgoing_call() {
        let mut c = Call::default();
        step(&mut c, Ev::Start { chat: "905@s.whatsapp.net".into(), video: false }, now());
        step(&mut c, Ev::Remote(Phase::Ringing), now());
        let acts = step(&mut c, Ev::Remote(Phase::Ended), now());
        assert_eq!(acts, vec![Act::Release, Act::DismissLater]);
        assert_eq!(c.note, "Cevap verilmedi");
    }

    #[test]
    fn offer_only_rings() {
        let c = incoming();
        assert_eq!(c.phase, Phase::Incoming);
        assert!(!c.outgoing);
    }

    #[test]
    fn accept_and_reject() {
        let mut c = incoming();
        assert_eq!(step(&mut c, Ev::Accept, now()), vec![Act::Answer]);
        assert_eq!(c.phase, Phase::Connecting);
        let mut c = incoming();
        assert_eq!(step(&mut c, Ev::Reject, now()), vec![Act::Decline, Act::Release, Act::DismissLater]);
        assert_eq!(c.note, "Reddedildi");
    }

    #[test]
    fn caller_gives_up_while_ringing() {
        let mut c = incoming();
        step(&mut c, Ev::Ended { call_id: Some("other".into()), note: "x".into() }, now());
        assert_eq!(c.phase, Phase::Incoming);
        step(&mut c, Ev::Ended { call_id: Some("C1".into()), note: "Cevapsız arama".into() }, now());
        assert_eq!((c.phase, c.note.as_str()), (Phase::Ended, "Cevapsız arama"));
    }

    #[test]
    fn second_offer_does_not_replace_the_call() {
        let mut c = incoming();
        step(&mut c, Ev::Accept, now());
        step(
            &mut c,
            Ev::Offer { call_id: "C2".into(), chat: "906@s.whatsapp.net".into(), video: true },
            now(),
        );
        assert_eq!(c.call_id, "C1");
        assert!(
            step(&mut c, Ev::Start { chat: "907@s.whatsapp.net".into(), video: false }, now()).is_empty()
        );
    }

    #[test]
    fn mute_only_in_a_call() {
        let mut c = incoming();
        assert!(step(&mut c, Ev::ToggleMute, now()).is_empty());
        step(&mut c, Ev::Accept, now());
        assert_eq!(step(&mut c, Ev::ToggleMute, now()), vec![Act::Mute(true)]);
        assert_eq!(step(&mut c, Ev::ToggleMute, now()), vec![Act::Mute(false)]);
    }

    #[test]
    fn hangup_during_dial_drops_the_late_handle() {
        let mut c = Call::default();
        step(&mut c, Ev::Start { chat: "905@s.whatsapp.net".into(), video: false }, now());
        step(&mut c, Ev::Hangup, now());
        assert_eq!(step(&mut c, Ev::Placed { call_id: "C9".into() }, now()), vec![Act::HangUp, Act::Release]);
    }

    #[test]
    fn failure_ends_the_call() {
        let mut c = incoming();
        step(&mut c, Ev::Accept, now());
        step(&mut c, Ev::Failed("Açılamadı".into()), now());
        assert_eq!((c.phase, c.note.as_str()), (Phase::Ended, "Açılamadı"));
    }

    #[test]
    fn missed_only_when_unanswered_incoming() {
        let mut c = incoming();
        step(&mut c, Ev::Ended { call_id: None, note: "Cevapsız arama".into() }, now());
        assert!(missed(&c));
        let mut c = incoming();
        step(&mut c, Ev::Reject, now());
        assert!(!missed(&c));
    }

    #[test]
    fn initials_of_names() {
        assert_eq!(initials("ali veli can"), "AV");
        assert_eq!(initials("şule"), "Ş");
        assert_eq!(initials(""), "");
    }
}

// ---------------------------------------------------------------- video

/// Builds the call's video and opens the camera. A missing camera is not
/// fatal: the call still shows the other side.
async fn open_video(s: &Arc<Shared>) -> Arc<CallVideo> {
    let v = Arc::new(CallVideo::new(call_video::webcam()));
    let out = v.out.clone();
    let opened = tokio::task::spawn_blocking(move || out.start_camera())
        .await
        .unwrap_or_else(|e| Err(e.to_string()));
    if let Err(e) = &opened {
        log::warn!("kamera: {e}");
        s.toast("Kamera açılamadı");
    }
    let on = opened.is_ok();
    s.ui_do(move |app| {
        app.global::<CallState>().set_camera_on(on);
        start_frames(&app);
    });
    v
}

fn toggle_camera(s: &Arc<Shared>) {
    let Some(v) = with_live(|l| l.video.clone()) else { return };
    let s = s.clone();
    // Opening a camera can take a second: not on the UI thread.
    std::thread::spawn(move || {
        let on = match v.out.toggle_camera() {
            Ok(on) => on,
            Err(e) => {
                log::warn!("kamera: {e}");
                s.toast("Kamera açılamadı");
                false
            }
        };
        s.ui_do(move |app| app.global::<CallState>().set_camera_on(on));
    });
}

thread_local! {
    static FRAMES: slint::Timer = slint::Timer::default();
}

/// Copies the newest pictures into `CallState` at the call's frame rate,
/// only while the call has video.
fn start_frames(app: &AppWindow) {
    let weak = app.as_weak();
    FRAMES.with(|t| {
        t.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(1000 / call_video::FPS as u64),
            move || {
                let Some(app) = weak.upgrade() else { return };
                let g = app.global::<CallState>();
                let Some(v) = with_live(|l| l.video.clone()) else {
                    g.set_has_remote_frame(false);
                    g.set_has_local_frame(false);
                    FRAMES.with(|t| t.stop());
                    return;
                };
                if let Some(px) = v.inc.take_frame() {
                    g.set_remote_frame(slint::Image::from_rgb8(px));
                    g.set_has_remote_frame(true);
                }
                if let Some(px) = v.out.preview.lock().unwrap().take() {
                    g.set_local_frame(slint::Image::from_rgb8(px));
                    g.set_has_local_frame(true);
                } else if !v.out.camera_on() {
                    g.set_has_local_frame(false);
                }
            },
        )
    });
}
