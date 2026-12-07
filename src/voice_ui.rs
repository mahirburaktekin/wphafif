//! Voice notes, transcription and translation as the window sees them:
//! the recorder, the one player that may be playing, and the workers that
//! fill in transcripts and translations.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use slint::{ComponentHandle, ModelRc, VecModel};

use crate::audio_io::{self, Playback, Recording};
use crate::backend::{Cmd, media_stem};
use crate::store::{self, Msg};
use crate::ui::Shared;
use crate::voice::{self, VOICE_RATE};
use crate::{AppWindow, VoiceState};

/// Notes shorter than this are treated as a slip of the mouse.
pub const MIN_NOTE_SECS: f32 = 0.6;
/// Bars in the live recording meter.
const LIVE_BARS: usize = 40;
/// How often the player and the recording meter move.
const TICK_MS: u64 = 50;
/// While recording, the aurora is drawn this often (30 frames a second)
/// rather than at the screen's rate: its lights drift slowly, and every
/// frame repaints the whole chat window (issue #39).
const AURORA_TICK_MS: u64 = 33;

static PLAYER: Mutex<Option<(String, Playback)>> = Mutex::new(None);
/// The chat, the recording, the meter's recent bars and when the last bar
/// was added.
static RECORDER: Mutex<Option<(String, Recording, Vec<f32>, std::time::Instant)>> = Mutex::new(None);

/// An encoded voice note ready to send.
pub struct Note {
    pub ogg: Vec<u8>,
    pub waveform: Vec<u8>,
    pub seconds: u32,
}

impl Note {
    pub fn msg(&self, id: &str, ack: u8) -> Msg {
        Msg {
            id: id.to_string(),
            from_me: true,
            sender: "Sen".into(),
            text: "🎤 Ses kaydı".into(),
            ts: chrono::Utc::now().timestamp(),
            ack,
            seen: true,
            media: "audio".into(),
            voice: true,
            seconds: self.seconds,
            waveform: self.waveform.clone(),
            ..Default::default()
        }
    }
}

pub fn encode(pcm: &[f32]) -> Result<Note, String> {
    Ok(Note {
        ogg: voice::encode_ogg(pcm)?,
        waveform: voice::waveform(pcm),
        seconds: ((pcm.len() as f32 / VOICE_RATE as f32).round() as u32).max(1),
    })
}

pub fn ogg_path(s: &Shared, id: &str) -> PathBuf {
    s.media_dir().join(format!("{}.ogg", media_stem(id)))
}

fn data_dir(s: &Shared) -> PathBuf {
    s.media_dir().parent().map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."))
}

fn decode_file(s: &Shared, id: &str) -> Result<voice::Pcm, String> {
    let bytes = std::fs::read(ogg_path(s, id)).map_err(|_| "Ses dosyası yok".to_string())?;
    voice::decode_ogg(&bytes)
}

/// Starts playing a note whose file is already downloaded. Blocking (decodes
/// the file), so the backend calls it on a worker.
pub fn play_file(s: &Arc<Shared>, _chat: &str, id: &str) -> Result<(), String> {
    let result = decode_file(s, id).and_then(|pcm| audio_io::play(&pcm, 0.0));
    let id_s = id.to_string();
    match result {
        Ok(pb) => {
            *PLAYER.lock().unwrap() = Some((id.to_string(), pb));
            s.ui_do(move |app| {
                let v = app.global::<VoiceState>();
                v.set_loading_id("".into());
                v.set_playing_id(id_s.into());
                v.set_paused(false);
                v.set_progress(0.0);
                v.set_elapsed("0:00".into());
                start_ticker(&app);
            });
            Ok(())
        }
        Err(e) => {
            s.ui_do(|app| app.global::<VoiceState>().set_loading_id("".into()));
            Err(e)
        }
    }
}

/// Play / pause button of a voice note.
pub fn toggle(app: &AppWindow, s: &Arc<Shared>, id: &str) {
    {
        let mut player = PLAYER.lock().unwrap();
        if let Some((pid, pb)) = player.as_ref()
            && pid == id
            && !pb.done()
        {
            pb.set_paused(!pb.paused());
            app.global::<VoiceState>().set_paused(pb.paused());
            return;
        }
        *player = None;
    }
    let v = app.global::<VoiceState>();
    v.set_playing_id("".into());
    v.set_loading_id(id.into());
    let chat = app.get_current_chat_id().to_string();
    s.send(Cmd::PlayVoice { chat, id: id.to_string() });
}

pub fn seek(id: &str, frac: f32) {
    if let Some((pid, pb)) = PLAYER.lock().unwrap().as_ref()
        && pid == id
    {
        pb.seek(frac);
    }
}

pub fn stop_playback(app: &AppWindow) {
    *PLAYER.lock().unwrap() = None;
    app.global::<VoiceState>().set_playing_id("".into());
}

fn start_recording(app: &AppWindow) {
    stop_playback(app);
    let chat = app.get_current_chat_id().to_string();
    if chat.is_empty() {
        return;
    }
    match audio_io::record() {
        Ok(r) => {
            *RECORDER.lock().unwrap() = Some((chat, r, Vec::new(), std::time::Instant::now()));
            let v = app.global::<VoiceState>();
            v.set_recording(true);
            v.set_rec_time("0:00".into());
            v.set_level(0.0);
            v.set_phase(0.0);
            v.set_rec_bars(ModelRc::new(VecModel::from(vec![0.05f32; LIVE_BARS])));
            start_ticker(app);
        }
        Err(e) => crate::ui::show_toast(app, &e),
    }
}

fn finish_recording(app: &AppWindow, s: &Arc<Shared>, send: bool) {
    app.global::<VoiceState>().set_recording(false);
    let Some((chat, rec, _, _)) = RECORDER.lock().unwrap().take() else { return };
    let pcm = rec.finish();
    if !send {
        return;
    }
    if (pcm.len() as f32) < MIN_NOTE_SECS * VOICE_RATE as f32 {
        crate::ui::show_toast(app, "Kayıt çok kısa");
        return;
    }
    s.send(Cmd::SendVoice { chat, pcm });
}

thread_local! {
    /// Runs `tick` only while a note plays or records, so an idle window
    /// isn't woken 20 times a second.
    static TICKER: slint::Timer = slint::Timer::default();
    static TICK_EVERY: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

fn start_ticker(app: &AppWindow) {
    let every = if RECORDER.lock().unwrap().is_some() { AURORA_TICK_MS } else { TICK_MS };
    TICKER.with(|t| {
        if t.running() && TICK_EVERY.get() == every {
            return;
        }
        TICK_EVERY.set(every);
        let weak = app.as_weak();
        t.start(slint::TimerMode::Repeated, Duration::from_millis(every), move || {
            let active = weak.upgrade().is_some_and(|app| {
                tick(&app);
                PLAYER.lock().unwrap().is_some() || RECORDER.lock().unwrap().is_some()
            });
            if !active {
                TICKER.with(|t| t.stop());
            }
        });
    });
}

/// Called every 50 ms while playing or recording: moves the progress bar
/// and the recording meter.
fn tick(app: &AppWindow) {
    let v = app.global::<VoiceState>();
    {
        let mut player = PLAYER.lock().unwrap();
        if let Some((_, pb)) = player.as_ref() {
            if pb.done() {
                *player = None;
                v.set_playing_id("".into());
                v.set_progress(0.0);
            } else {
                v.set_progress(pb.progress());
                v.set_elapsed(voice::clock(pb.position_secs()).into());
            }
        }
    }
    let mut rec = RECORDER.lock().unwrap();
    if let Some((_, r, history, last_bar)) = rec.as_mut() {
        let level = r.level();
        v.set_level(level.clamp(0.0, 1.0));
        // The aurora's clock: its lights move only when this changes.
        v.set_phase(r.elapsed().as_secs_f32());
        if last_bar.elapsed() >= Duration::from_millis(TICK_MS) {
            *last_bar = std::time::Instant::now();
            history.push(level.max(0.05));
            if history.len() > LIVE_BARS {
                history.remove(0);
            }
            let mut shown = vec![0.05f32; LIVE_BARS - history.len()];
            shown.extend_from_slice(history);
            v.set_rec_bars(ModelRc::new(VecModel::from(shown)));
        }
        v.set_rec_time(voice::clock(r.elapsed().as_secs() as u32).into());
        if r.elapsed().as_secs() >= audio_io::MAX_RECORD_SECS {
            drop(rec);
            crate::ui::show_toast(app, "Kayıt süresi doldu");
            v.set_recording(false);
            RECORDER.lock().unwrap().take();
        }
    }
}

pub fn install(app: &AppWindow, s: &Arc<Shared>) {
    let v = app.global::<VoiceState>();
    {
        let (weak, s) = (app.as_weak(), s.clone());
        v.on_toggle_play(move |id| {
            if let Some(app) = weak.upgrade() {
                toggle(&app, &s, &id);
            }
        });
    }
    v.on_seek(|id, frac| seek(&id, frac));
    {
        let weak = app.as_weak();
        v.on_start_record(move || {
            if let Some(app) = weak.upgrade() {
                start_recording(&app);
            }
        });
    }
    app.set_show_mic(true);
    {
        let weak = app.as_weak();
        app.on_mic_pressed(move || {
            if let Some(app) = weak.upgrade() {
                start_recording(&app);
            }
        });
    }
    {
        let (weak, s) = (app.as_weak(), s.clone());
        v.on_set_auto_translate(move |on| {
            if let Some(app) = weak.upgrade() {
                let chat = app.get_current_chat_id().to_string();
                if !chat.is_empty() {
                    crate::ui::chat_action(&app, &s, if on { "translate-on" } else { "translate-off" }, &chat);
                }
            }
        });
    }
    {
        let (weak, s) = (app.as_weak(), s.clone());
        v.on_stop_record(move |send| {
            if let Some(app) = weak.upgrade() {
                finish_recording(&app, &s, send);
            }
        });
    }
}

fn finish(s: &Arc<Shared>, chat: &str, id: &str, result: &Result<(), String>) {
    if let Err(e) = result {
        s.data.lock().unwrap().set_busy(chat, id, "");
        s.toast(e);
    }
    s.changed();
}

/// Transcribes a downloaded voice note into its message. Blocking.
pub fn run_transcribe(s: &Arc<Shared>, chat: &str, id: &str) -> Result<(), String> {
    let result = (|| {
        let pcm = decode_file(s, id)?;
        let progress = |line: String| {
            if s.data.lock().unwrap().set_busy(chat, id, &line) {
                s.changed();
            }
        };
        let text = crate::transcribe::transcribe(&pcm, &data_dir(s), &progress)?;
        let text = if text.is_empty() { "(konuşma yok)".to_string() } else { text };
        s.data.lock().unwrap().set_transcript(chat, id, &text);
        Ok(())
    })();
    finish(s, chat, id, &result);
    Ok(())
}

/// Translates a message's text into Turkish. Blocking.
pub fn run_translate(s: &Arc<Shared>, chat: &str, id: &str) -> Result<(), String> {
    let text = {
        let data = s.data.lock().unwrap();
        data.chats.get(chat).and_then(|c| c.msgs.iter().find(|m| m.id == id)).map(|m| {
            if m.voice && !m.transcript.is_empty() { m.transcript.clone() } else { m.text.clone() }
        })
    };
    let Some(text) = text else { return Ok(()) };
    let result = (|| {
        if !crate::translate::worth_translating(&text) {
            s.data.lock().unwrap().set_busy(chat, id, "");
            return Ok(());
        }
        let t = crate::translate::translate(&text, &data_dir(s))?;
        let mut data = s.data.lock().unwrap();
        if crate::translate::useful(&text, &t) {
            data.set_translation(chat, id, &t.text, &t.from);
        } else {
            // Already Turkish: remember that, so it is not asked again.
            data.set_translation(chat, id, "", crate::translate::TARGET);
        }
        Ok(())
    })();
    finish(s, chat, id, &result);
    Ok(())
}

/// Voice commands without a WhatsApp connection (demo and tests).
pub fn offline(s: &Arc<Shared>, cmd: Cmd) {
    match cmd {
        Cmd::SendVoice { chat, pcm } => match encode(&pcm) {
            Ok(note) => {
                let id = format!("demo-voice-{}", chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default());
                let _ = std::fs::create_dir_all(s.media_dir());
                let _ = std::fs::write(ogg_path(s, &id), &note.ogg);
                s.data.lock().unwrap().add_msg(&chat, note.msg(&id, store::ACK_SENT));
                s.changed();
            }
            Err(e) => s.toast(&e),
        },
        Cmd::PlayVoice { chat, id } => {
            let s = s.clone();
            std::thread::spawn(move || {
                if let Err(e) = play_file(&s, &chat, &id) {
                    s.toast(&e);
                }
            });
        }
        Cmd::Transcribe { chat, id } => {
            crate::backend::apply_local(s, &Cmd::Transcribe { chat: chat.clone(), id: id.clone() });
            let s = s.clone();
            std::thread::spawn(move || run_transcribe(&s, &chat, &id));
        }
        Cmd::Translate { chat, id } => {
            crate::backend::apply_local(s, &Cmd::Translate { chat: chat.clone(), id: id.clone() });
            let s = s.clone();
            std::thread::spawn(move || run_translate(&s, &chat, &id));
        }
        other => crate::backend::apply_local(s, &other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn note_from_samples() {
        let pcm: Vec<f32> = (0..24_000).map(|i| (i as f32 * 0.05).sin() * 0.3).collect();
        let n = encode(&pcm).unwrap();
        assert_eq!(n.seconds, 2); // 1.5 s rounds up
        assert_eq!(n.waveform.len(), voice::WAVE_BARS);
        let m = n.msg("x", store::ACK_PENDING);
        assert!(m.voice && m.from_me && m.media == "audio");
        assert_eq!(m.preview(), "🎤 Sesli mesaj (0:02)");
        assert_eq!(encode(&[]).unwrap().seconds, 1);
    }
}
