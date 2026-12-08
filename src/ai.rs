//! Gemini features: a style profile ("persona") built from the user's own
//! sent messages, auto-replies in that style (opt-in per chat, rate
//! limited) and an assistant that answers questions about the open chat.
//!
//! The model is Gemini, Claude or ChatGPT (see `providers`). API keys live
//! in the operating system's credential store, not in `ai.json`, and are
//! sent in a header, never in a URL, so they do not end up in logs or
//! errors.
//! Everything except the HTTP call is plain data and pure functions; the
//! model sits behind the `Llm` trait so tests run against a fake.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use crate::backend::Cmd;
use crate::providers::{KeyStore, Provider};
use crate::store::{Chat, Data, Msg};
use crate::ui::Shared;
use crate::{AiNote, AiState, AppWindow};

/// Measured on a real key (Dec 2026): gemini-3.5-flash answers in 4-8 s,
/// gemini-3.8-flash took ~80 s and was often "high demand" (503).
pub const DEFAULT_MODEL: &str = "gemini-3.5-flash";
/// About 1 s; used when the chosen model is busy or too slow.
pub const FALLBACK_MODEL: &str = "gemini-3.5-flash-lite";
/// The old default; settings that still name it move to the new one.
const OLD_DEFAULT_MODEL: &str = "gemini-3.8-flash";
pub const API_BASE: &str = "https://generativelanguage.googleapis.com/v1beta";
/// The model answers this when a message is better left to the user.
pub const SKIP: &str = "[SKIP]";

/// Wait after the last incoming message before answering, so a burst of
/// messages gets one reply and replies are never instant: (min, default,
/// max) seconds, the user picks.
pub const REPLY_WAIT: (u32, u32, u32) = (3, 25, 300);
/// At least this long between any two auto-replies, across all chats.
const GLOBAL_GAP_SECS: i64 = 20;
/// Only answer messages this fresh; anything older waits for the user.
const MAX_AGE_SECS: i64 = 15 * 60;

// ---------------------------------------------------------------- settings

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    #[default]
    Off,
    Suggest,
    Auto,
}

impl Mode {
    pub fn parse(s: &str) -> Self {
        match s {
            "suggest" => Mode::Suggest,
            "auto" => Mode::Auto,
            _ => Mode::Off,
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Off => "off",
            Mode::Suggest => "suggest",
            Mode::Auto => "auto",
        }
    }
}

fn default_model() -> String {
    DEFAULT_MODEL.into()
}
fn default_gap() -> i64 {
    120
}
fn default_cap() -> u32 {
    30
}
fn default_wait() -> u32 {
    REPLY_WAIT.1
}

// How much of the chats goes to the model. More context helps the model
// but every message costs tokens (money, time), so the user picks.
pub const REPLY_CONTEXT: (u32, u32, u32) = (5, 30, 500);
pub const ASSISTANT_CONTEXT: (u32, u32, u32) = (5, 80, 500);
pub const PERSONA_MSGS: (u32, u32, u32) = (20, 1000, 2000);
pub const PERSONA_CHARS: (u32, u32, u32) = (1_000, 50_000, 200_000);
/// The first defaults; settings still holding them move to the new ones,
/// which read enough messages for a detailed profile.
const OLD_PERSONA_DEFAULTS: (u32, u32) = (200, 10_000);
/// A long message in full text mode is cut here, so one pasted essay
/// cannot eat the whole budget.
pub const FULL_TEXT_MAX_CHARS: usize = 2_000;

fn default_reply_ctx() -> u32 {
    REPLY_CONTEXT.1
}
fn default_assistant_ctx() -> u32 {
    ASSISTANT_CONTEXT.1
}
fn default_persona_msgs() -> u32 {
    PERSONA_MSGS.1
}
fn default_persona_chars() -> u32 {
    PERSONA_CHARS.1
}

/// `v` kept inside the (min, default, max) bounds.
pub fn clamp(v: i64, b: (u32, u32, u32)) -> u32 {
    v.clamp(b.0 as i64, b.2 as i64) as u32
}

/// Reads a number the user typed; anything else gives `fallback`.
pub fn parse_count(text: &str, b: (u32, u32, u32), fallback: u32) -> u32 {
    let digits: String = text.chars().filter(|c| c.is_ascii_digit()).collect();
    match digits.parse::<i64>() {
        Ok(v) => clamp(v, b),
        Err(_) => clamp(fallback as i64, b),
    }
}

/// What a prompt takes from a chat.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Context {
    /// Last messages of the chat sent along.
    pub msgs: usize,
    /// Each message whole instead of its first line.
    pub full_text: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub provider: Provider,
    /// The key of `provider`, while the app runs. On disk only in files of
    /// older versions (moved to the credential store on start), or when
    /// the credential store cannot be used.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub api_key: String,
    /// The model last chosen for each other provider.
    #[serde(default)]
    pub models: HashMap<String, String>,
    #[serde(default = "default_model")]
    pub model: String,
    #[serde(default)]
    pub persona: String,
    /// Auto-reply mode by chat id; missing means off.
    #[serde(default)]
    pub modes: HashMap<String, Mode>,
    /// Seconds between two auto-replies in the same chat.
    #[serde(default = "default_gap")]
    pub min_gap_secs: i64,
    /// Auto-replies per rolling 24 hours, all chats together.
    #[serde(default = "default_cap")]
    pub daily_cap: u32,
    /// Seconds of quiet in a chat before an auto-reply or suggestion.
    #[serde(default = "default_wait")]
    pub reply_wait_secs: u32,
    /// Times of recent auto-replies, kept so restarts do not reset limits.
    #[serde(default)]
    pub sent: Vec<(String, i64)>,
    /// Messages sent along for a suggestion or auto-reply.
    #[serde(default = "default_reply_ctx")]
    pub reply_context: u32,
    /// Messages sent along for an assistant panel request.
    #[serde(default = "default_assistant_ctx")]
    pub assistant_context: u32,
    /// Own messages and characters at most read for the persona.
    #[serde(default = "default_persona_msgs")]
    pub persona_msgs: u32,
    #[serde(default = "default_persona_chars")]
    pub persona_chars: u32,
    /// Send every message whole, not only its first line.
    #[serde(default)]
    pub full_text: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            provider: Provider::Gemini,
            api_key: String::new(),
            models: HashMap::new(),
            model: default_model(),
            persona: String::new(),
            modes: HashMap::new(),
            min_gap_secs: default_gap(),
            daily_cap: default_cap(),
            reply_wait_secs: default_wait(),
            sent: Vec::new(),
            reply_context: default_reply_ctx(),
            assistant_context: default_assistant_ctx(),
            persona_msgs: default_persona_msgs(),
            persona_chars: default_persona_chars(),
            full_text: false,
        }
    }
}

impl Config {
    pub fn load(path: &Path) -> Self {
        let mut cfg: Self =
            std::fs::read_to_string(path).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
        if cfg.model.trim() == OLD_DEFAULT_MODEL {
            cfg.model = DEFAULT_MODEL.into();
        }
        if (cfg.persona_msgs, cfg.persona_chars) == OLD_PERSONA_DEFAULTS {
            cfg.persona_msgs = PERSONA_MSGS.1;
            cfg.persona_chars = PERSONA_CHARS.1;
        }
        cfg.clamp_counts();
        cfg
    }

    /// Puts hand-edited or old values back inside their bounds.
    pub fn clamp_counts(&mut self) {
        self.reply_context = clamp(self.reply_context as i64, REPLY_CONTEXT);
        self.assistant_context = clamp(self.assistant_context as i64, ASSISTANT_CONTEXT);
        self.persona_msgs = clamp(self.persona_msgs as i64, PERSONA_MSGS);
        self.persona_chars = clamp(self.persona_chars as i64, PERSONA_CHARS);
        self.reply_wait_secs = clamp(self.reply_wait_secs as i64, REPLY_WAIT);
    }

    pub fn reply_ctx(&self) -> Context {
        Context { msgs: self.reply_context as usize, full_text: self.full_text }
    }

    pub fn assistant_ctx(&self) -> Context {
        Context { msgs: self.assistant_context as usize, full_text: self.full_text }
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        std::fs::rename(tmp, path)
    }

    pub fn mode(&self, chat: &str) -> Mode {
        self.modes.get(chat).copied().unwrap_or_default()
    }

    pub fn set_mode(&mut self, chat: &str, mode: Mode) {
        if mode == Mode::Off {
            self.modes.remove(chat);
        } else {
            self.modes.insert(chat.to_string(), mode);
        }
    }

    /// Whether another auto-reply may go to `chat` now, and if not, why.
    pub fn allow(&self, chat: &str, now: i64) -> Result<(), &'static str> {
        let day: Vec<&(String, i64)> = self.sent.iter().filter(|(_, t)| now - t < 86_400).collect();
        if day.len() as u32 >= self.daily_cap {
            return Err("günlük sınır doldu");
        }
        if day.iter().any(|(_, t)| now - t < GLOBAL_GAP_SECS) {
            return Err("çok sık");
        }
        if day.iter().any(|(c, t)| c == chat && now - t < self.min_gap_secs) {
            return Err("bu sohbette bekleme süresi dolmadı");
        }
        Ok(())
    }

    /// Seconds until the gaps between replies let one go to `chat`, or
    /// `None` when something other than a gap (the daily cap) is in the way.
    pub fn gap_left(&self, chat: &str, now: i64) -> Option<i64> {
        let day: Vec<&(String, i64)> = self.sent.iter().filter(|(_, t)| now - t < 86_400).collect();
        if day.len() as u32 >= self.daily_cap {
            return None;
        }
        let global = day.iter().map(|(_, t)| t + GLOBAL_GAP_SECS - now).max().unwrap_or(0);
        let here = day.iter().filter(|(c, _)| c == chat).map(|(_, t)| t + self.min_gap_secs - now).max().unwrap_or(0);
        Some(global.max(here).max(0))
    }

    pub fn record(&mut self, chat: &str, now: i64) {
        self.sent.retain(|(_, t)| now - t < 86_400);
        self.sent.push((chat.to_string(), now));
    }

    pub fn sent_today(&self, now: i64) -> usize {
        self.sent.iter().filter(|(_, t)| now - t < 86_400).count()
    }
}

// ------------------------------------------------------------------ model

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Prompt {
    pub system: String,
    pub user: String,
    pub temperature: f32,
    /// Seconds to wait for the whole answer; 0 means `SHORT_TIMEOUT_SECS`.
    pub timeout_secs: u64,
    /// "minimal" or "low" keep thinking models fast; `None` uses the
    /// model default.
    pub thinking: Option<String>,
}

impl Prompt {
    /// A short task (reply, question, key test): thinking kept minimal.
    pub fn new(system: impl Into<String>, user: impl Into<String>, temperature: f32) -> Self {
        Self {
            system: system.into(),
            user: user.into(),
            temperature,
            timeout_secs: SHORT_TIMEOUT_SECS,
            thinking: Some("minimal".into()),
        }
    }
}

/// Replies, questions and the key test.
pub const SHORT_TIMEOUT_SECS: u64 = 60;
/// The persona reads a few hundred messages in one go.
pub const PERSONA_TIMEOUT_SECS: u64 = 300;
/// What a cancelled request answers.
pub const CANCELLED: &str = "İptal edildi";

/// What went wrong in one HTTP attempt.
enum Attempt {
    Timeout,
    Net(String),
    /// A non-2xx answer: status and body.
    Http(u16, String),
    /// A 2xx answer without usable text, already worded for the user.
    Empty(String),
    Cancelled,
}

pub trait Llm: Send + Sync {
    fn generate(&self, prompt: &Prompt) -> Result<String, String>;

    /// Like `generate`, but hands over the answer so far each time more of
    /// it arrives. `on_text` returns false to cancel the request.
    fn stream(&self, prompt: &Prompt, on_text: &mut dyn FnMut(&str) -> bool) -> Result<String, String> {
        let text = self.generate(prompt)?;
        if !on_text(&text) {
            return Err(CANCELLED.into());
        }
        Ok(text)
    }
}

/// Google's Gemini API, `models/{model}:generateContent`, or
/// `:streamGenerateContent` (server-sent events) when streaming.
pub struct Gemini {
    pub key: String,
    pub model: String,
    pub base: String,
}

impl Gemini {
    pub fn new(key: &str, model: &str) -> Self {
        let model = model.trim().trim_start_matches("models/");
        Self {
            key: key.trim().to_string(),
            model: if model.is_empty() { DEFAULT_MODEL.into() } else { model.to_string() },
            base: API_BASE.into(),
        }
    }

    #[cfg(test)]
    pub fn url(&self) -> String {
        self.url_for(&self.model, false)
    }

    fn url_for(&self, model: &str, stream: bool) -> String {
        let base = self.base.trim_end_matches('/');
        if stream {
            format!("{base}/models/{model}:streamGenerateContent?alt=sse")
        } else {
            format!("{base}/models/{model}:generateContent")
        }
    }

    pub fn body(prompt: &Prompt) -> Value {
        let mut body = json!({
            "contents": [{ "role": "user", "parts": [{ "text": prompt.user }] }],
            "generationConfig": { "temperature": prompt.temperature },
        });
        if let Some(level) = &prompt.thinking {
            body["generationConfig"]["thinkingConfig"] = json!({ "thinkingLevel": level });
        }
        if !prompt.system.is_empty() {
            body["systemInstruction"] = json!({ "parts": [{ "text": prompt.system }] });
        }
        body
    }

    /// The answer text in one response (or one streamed chunk), thoughts
    /// left out.
    fn text_of(v: &Value) -> String {
        v["candidates"][0]["content"]["parts"]
            .as_array()
            .map(|parts| {
                parts
                    .iter()
                    .filter(|p| !p["thought"].as_bool().unwrap_or(false))
                    .filter_map(|p| p["text"].as_str())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Why a 2xx response holds no answer.
    fn empty_reason(v: &Value) -> String {
        if let Some(reason) = v["promptFeedback"]["blockReason"].as_str() {
            return format!("Gemini isteği engelledi ({reason})");
        }
        let reason = v["candidates"][0]["finishReason"].as_str().unwrap_or("boş yanıt");
        format!("Gemini yanıt vermedi ({reason})")
    }

    fn error_for(status: u16, body: &str) -> String {
        let v: Value = serde_json::from_str(body).unwrap_or(Value::Null);
        let msg = v["error"]["message"].as_str().unwrap_or("").to_string();
        match status {
            400 if msg.to_lowercase().contains("api key") => "API anahtarı geçersiz".into(),
            401 | 403 => "API anahtarı reddedildi".into(),
            404 => "Model bulunamadı, ayarlardan model adını kontrol et".into(),
            429 => "Gemini kotası doldu, biraz sonra tekrar dene".into(),
            _ if msg.is_empty() => format!("Gemini hatası ({status})"),
            _ => format!("Gemini hatası ({status}): {msg}"),
        }
    }

    /// The text of the first candidate, or a readable error.
    pub fn parse(status: u16, body: &str) -> Result<String, String> {
        if !(200..300).contains(&status) {
            return Err(Self::error_for(status, body));
        }
        let v: Value = serde_json::from_str(body).unwrap_or(Value::Null);
        let text = Self::text_of(&v);
        if text.trim().is_empty() || v["promptFeedback"]["blockReason"].is_string() {
            return Err(Self::empty_reason(&v));
        }
        Ok(text.trim().to_string())
    }

    /// Sends the request, adjusting after a failure:
    /// - a model that rejects the thinking level gets a milder one, then none;
    /// - when the server is busy (5xx) or slow, the request moves once to
    ///   the light model (or is repeated once if that is already in use),
    ///   unless part of the answer is already on screen.
    fn run(&self, prompt: &Prompt, mut on_text: Option<&mut dyn FnMut(&str) -> bool>) -> Result<String, String> {
        let mut prompt = prompt.clone();
        let mut model = self.model.clone();
        let mut retried = false;
        loop {
            let mut shown = false;
            let err = match self.attempt(&model, &prompt, on_text.as_deref_mut(), &mut shown) {
                Ok(text) => return Ok(text),
                Err(e) => e,
            };
            let busy = match &err {
                Attempt::Http(400, body) if prompt.thinking.is_some() && body.to_lowercase().contains("thinking") => {
                    prompt.thinking = match prompt.thinking.as_deref() {
                        Some("minimal") => Some("low".into()),
                        _ => None,
                    };
                    continue;
                }
                Attempt::Http(500 | 502 | 503 | 504, _) | Attempt::Timeout => true,
                _ => false,
            };
            if busy && !retried && !shown {
                retried = true;
                if model != FALLBACK_MODEL {
                    log::info!("gemini: {model} busy or slow, falling back to {FALLBACK_MODEL}");
                    model = FALLBACK_MODEL.into();
                }
                continue;
            }
            return Err(match err {
                Attempt::Timeout => format!(
                    "Gemini {} sn içinde yanıt vermedi. Daha hızlı bir model (ör. {FALLBACK_MODEL}) dene ya da biraz sonra tekrar dene.",
                    prompt.timeout_secs
                ),
                Attempt::Http(status, body) => Self::error_for(status, &body),
                Attempt::Net(e) | Attempt::Empty(e) => e,
                Attempt::Cancelled => CANCELLED.into(),
            });
        }
    }

    /// One HTTP request. With `on_text` the answer is streamed and passed
    /// on as it grows; `shown` tells whether any of it was.
    fn attempt<'f>(
        &self,
        model: &str,
        prompt: &Prompt,
        on_text: Option<&mut (dyn FnMut(&str) -> bool + 'f)>,
        shown: &mut bool,
    ) -> Result<String, Attempt> {
        use std::io::BufRead;
        let secs = if prompt.timeout_secs == 0 { SHORT_TIMEOUT_SECS } else { prompt.timeout_secs };
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_connect(Some(Duration::from_secs(15)))
            .timeout_global(Some(Duration::from_secs(secs)))
            .build()
            .into();
        let sent = agent
            .post(&self.url_for(model, on_text.is_some()))
            .header("x-goog-api-key", &self.key)
            .header("Content-Type", "application/json")
            .send(Self::body(prompt).to_string());
        let timeout_or = |e: ureq::Error, what: &str| match e {
            ureq::Error::Timeout(_) => Attempt::Timeout,
            e => Attempt::Net(format!("{what}: {}", e.to_string().replace(&self.key, "***"))),
        };
        let mut resp = sent.map_err(|e| timeout_or(e, "Gemini'ye ulaşılamadı"))?;
        let status = resp.status().as_u16();
        let Some(on_text) = on_text.filter(|_| (200..300).contains(&status)) else {
            let body = resp.body_mut().read_to_string().map_err(|e| timeout_or(e, "Gemini yanıtı okunamadı"))?;
            return Self::parse(status, &body).map_err(|e| {
                if (200..300).contains(&status) { Attempt::Empty(e) } else { Attempt::Http(status, body) }
            });
        };
        // Server-sent events: one `data: {json}` line per chunk.
        let reader = std::io::BufReader::new(resp.body_mut().as_reader());
        let mut text = String::new();
        let mut last = Value::Null;
        for line in reader.lines() {
            let line = line.map_err(|e| {
                if e.kind() == std::io::ErrorKind::TimedOut || e.to_string().to_lowercase().contains("timeout") {
                    Attempt::Timeout
                } else {
                    Attempt::Net(format!("Gemini yanıtı kesildi: {e}"))
                }
            })?;
            let Some(data) = line.strip_prefix("data:") else { continue };
            let Ok(v) = serde_json::from_str::<Value>(data.trim()) else { continue };
            let piece = Self::text_of(&v);
            last = v;
            if piece.is_empty() {
                continue;
            }
            text.push_str(&piece);
            *shown = true;
            if !on_text(text.trim_start()) {
                return Err(Attempt::Cancelled);
            }
        }
        if text.trim().is_empty() {
            return Err(Attempt::Empty(Self::empty_reason(&last)));
        }
        Ok(text.trim().to_string())
    }
}

impl Llm for Gemini {
    fn generate(&self, prompt: &Prompt) -> Result<String, String> {
        self.run(prompt, None)
    }

    fn stream(&self, prompt: &Prompt, on_text: &mut dyn FnMut(&str) -> bool) -> Result<String, String> {
        self.run(prompt, Some(on_text))
    }
}

/// Always gives the same answer; used by `HAFIF_DEMO=ai` so the panel can
/// be tried without a key.
pub struct Canned(pub String);

impl Llm for Canned {
    fn generate(&self, _: &Prompt) -> Result<String, String> {
        std::thread::sleep(Duration::from_millis(600));
        Ok(self.0.clone())
    }

    /// Types the answer out word by word, like the real stream.
    fn stream(&self, _: &Prompt, on_text: &mut dyn FnMut(&str) -> bool) -> Result<String, String> {
        std::thread::sleep(Duration::from_millis(300));
        let mut out = String::new();
        for word in self.0.split_inclusive(' ') {
            out.push_str(word);
            if !on_text(out.trim()) {
                return Err(CANCELLED.into());
            }
            std::thread::sleep(Duration::from_millis(80));
        }
        Ok(self.0.clone())
    }
}

// ---------------------------------------------------------------- persona

/// The user's own text messages, newest first, for the style profile.
pub fn own_samples(data: &Data, max_msgs: usize, max_chars: usize) -> Vec<String> {
    let mut all: Vec<(&Msg, bool)> = data
        .chats
        .values()
        .flat_map(|c| c.msgs.iter().map(move |m| (m, c.is_group())))
        .filter(|(m, _)| m.from_me && !m.deleted && m.media.is_empty() && !m.text.trim().is_empty())
        .collect();
    all.sort_by_key(|(m, _)| std::cmp::Reverse(m.ts));
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    let mut chars = 0;
    for (m, _) in all {
        let text: String = m.text.trim().chars().take(400).collect();
        if !seen.insert(text.clone()) {
            continue;
        }
        chars += text.chars().count() + 1;
        if out.len() >= max_msgs || chars > max_chars {
            break;
        }
        out.push(text);
    }
    out
}

pub fn is_emoji(c: char) -> bool {
    matches!(c as u32, 0x1F300..=0x1FAFF | 0x2600..=0x27BF | 0x1F000..=0x1F2FF)
}

/// Numbers the model would only guess: lengths, emoji use, casing.
pub fn style_stats(samples: &[String]) -> String {
    if samples.is_empty() {
        return String::new();
    }
    let n = samples.len() as f32;
    let words: usize = samples.iter().map(|s| s.split_whitespace().count()).sum();
    let mut emoji: HashMap<char, usize> = HashMap::new();
    let mut with_emoji = 0;
    let mut lower_start = 0;
    let mut end_punct = 0;
    for s in samples {
        let mut has = false;
        for c in s.chars().filter(|c| is_emoji(*c)) {
            *emoji.entry(c).or_default() += 1;
            has = true;
        }
        with_emoji += has as usize;
        if s.chars().next().is_some_and(|c| c.is_lowercase()) {
            lower_start += 1;
        }
        if s.ends_with(['.', '!', '?']) {
            end_punct += 1;
        }
    }
    let mut top: Vec<(char, usize)> = emoji.into_iter().collect();
    top.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let top: String = top.iter().take(8).map(|(c, _)| *c).collect();
    format!(
        "{} mesaj, ortalama {:.1} kelime. Emojili mesaj oranı %{:.0}{}. Küçük harfle başlayan %{:.0}. Noktalama ile biten %{:.0}.",
        samples.len(),
        words as f32 / n,
        100.0 * with_emoji as f32 / n,
        if top.is_empty() { String::new() } else { format!(" (en sık: {top})") },
        100.0 * lower_start as f32 / n,
        100.0 * end_punct as f32 / n,
    )
}

pub fn persona_prompt(samples: &[String]) -> Prompt {
    let system = "Bir yazım stili analistisin. Sana bir kişinin WhatsApp'ta gönderdiği mesajlar verilecek. \
Bu kişinin yazma tarzını başka bir yazarın taklit edebileceği kadar net anlatan bir profil çıkar. \
Türkçe yaz, düz metin kullan, en fazla 450 kelime. Başlıklar: Genel ton; Hitap ve selamlaşma; \
Argo, kısaltma ve yazım alışkanlıkları; Emoji kullanımı; Mesaj uzunluğu ve bölme (bir düşünceyi art arda kısa mesajlara bölüyor mu, kaç parçaya); Noktalama ve büyük harf; \
Sık kullandığı ifadeler; Örnek cümleler (3-5 tane, onun ağzından, yeni yazılmış). \
İsim, telefon, adres ya da başka kişisel bilgi yazma.";
    let user = format!(
        "İstatistikler: {}\n\nMesajlar (en yeniden eskiye, her satır bir mesaj):\n{}",
        style_stats(samples),
        samples.iter().map(|s| s.replace('\n', " ⏎ ")).collect::<Vec<_>>().join("\n")
    );
    Prompt { timeout_secs: PERSONA_TIMEOUT_SECS, thinking: Some("low".into()), ..Prompt::new(system, user, 0.4) }
}

// -------------------------------------------------------------- transcript

/// What the model sees of one message: its first line, or the whole
/// text (cut at FULL_TEXT_MAX_CHARS) when `full`.
pub fn msg_text(m: &Msg, full: bool) -> String {
    if !full || m.deleted || m.voice || m.text.trim().is_empty() {
        return m.preview();
    }
    let text = m.text.trim();
    if text.chars().count() > FULL_TEXT_MAX_CHARS {
        format!("{}…", text.chars().take(FULL_TEXT_MAX_CHARS).collect::<String>())
    } else {
        text.to_string()
    }
}

/// The last `ctx.msgs` messages of a chat as "[HH:MM] Name: text" lines.
pub fn transcript(data: &Data, chat: &Chat, ctx: Context) -> String {
    let start = chat.msgs.len().saturating_sub(ctx.msgs);
    chat.msgs[start..]
        .iter()
        .filter(|m| !m.deleted)
        .map(|m| {
            let who = if m.from_me { "Ben".to_string() } else { data.sender_name(m).to_string() };
            let time = chrono::DateTime::from_timestamp(m.ts, 0)
                .map(|d| d.with_timezone(&chrono::Local).format("%H:%M").to_string())
                .unwrap_or_default();
            let quote = m.quote.as_ref().map(|q| format!(" (yanıtladığı: \"{}\")", q.text)).unwrap_or_default();
            format!("[{time}] {who}: {}{quote}", msg_text(m, ctx.full_text).replace('\n', " ⏎ "))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn persona_block(persona: &str) -> String {
    if persona.trim().is_empty() {
        "Kişilik profili yok: kısa, doğal ve samimi yaz.".into()
    } else {
        format!("Kullanıcının yazım tarzı:\n{}", persona.trim())
    }
}

pub fn reply_prompt(data: &Data, chat: &Chat, persona: &str, ctx: Context) -> Prompt {
    let system = format!(
        "WhatsApp'ta kullanıcının yerine, onun ağzından yanıt yazıyorsun. Konuşmada kullanıcı \"Ben\" olarak geçiyor.\n\
{}\n\n\
Kurallar:\n\
- Sadece gönderilecek mesaj metnini yaz; tırnak, açıklama, isim etiketi yok.\n\
- Tarzı, uzunluğu ve emoji alışkanlığını profile göre ayarla. Karşı tarafın diline uy.\n\
- Neredeyse her zaman tek, kısa bir mesaj yaz ve tek satırda tut; karşı tarafın söylediğine doğrudan tepki ver, \
soru yağmuruna tutma. Her satır ayrı bir WhatsApp mesajı olarak gider: yalnızca yanıt gerçekten uzunsa \
en fazla 2-3 satıra böl.\n\
- Bilmediğin bir şeyi uydurma; buluşma, para, söz, adres, şifre ya da kod gibi konularda karar verme.\n\
- Mesaj yanıt gerektirmiyorsa, önemli ya da hassassa, ciddi bir karar istiyorsa ya da karşı taraf \
bot olup olmadığını soruyorsa sadece {SKIP} yaz.",
        persona_block(persona)
    );
    let user = format!(
        "Sohbet: {}\n\n{}\n\nSon mesajlara \"Ben\" olarak yanıt yaz.",
        chat.display_name(),
        transcript(data, chat, ctx)
    );
    Prompt::new(system, user, 0.8)
}

pub fn assistant_prompt(data: &Data, chat: &Chat, persona: &str, ask: &str, ctx: Context) -> Prompt {
    let system = format!(
        "Kullanıcının kişisel WhatsApp asistanısın. Aşağıda bir sohbetin dökümü var; kullanıcı \"Ben\" olarak geçiyor. \
Soruları bu döküme dayanarak, Türkçe ve kısa yanıtla. Kullanıcı adına mesaj yazman istenirse sadece mesaj metnini ver: \
genelde tek satırlık tek, kısa bir mesaj; her satır ayrı bir mesaj olarak gider, yalnızca uzun bir yanıtı en fazla 2-3 satıra böl.\n{}",
        persona_block(persona)
    );
    let task = match ask {
        "summary" => "Bu sohbeti madde madde kısaca özetle: konuşulanlar, verilen sözler, bekleyen sorular.".to_string(),
        "draft" => format!(
            "Son mesajlara benim tarzımda gönderilmeye hazır, kısa bir yanıt yaz (genelde tek satır). Sadece mesaj metnini ver, {SKIP} yazma."
        ),
        "meaning" => "Karşı tarafın son mesajlarında ne demek istediğini ve ne beklediğini kısaca açıkla.".to_string(),
        other => other.to_string(),
    };
    let user = format!("Sohbet: {}\n\n{}\n\nİstek: {task}", chat.display_name(), transcript(data, chat, ctx));
    Prompt::new(system, user, 0.6)
}

/// Whether the chat waits for an answer that the bot may give: the newest
/// message is a fresh incoming text.
pub fn needs_reply(chat: &Chat, now: i64) -> bool {
    let Some(last) = chat.msgs.iter().rev().find(|m| !m.deleted) else { return false };
    if last.from_me || last.text.trim().is_empty() || now - last.ts > MAX_AGE_SECS {
        return false;
    }
    true
}

/// Whether the user is writing in `chat`: its input holds a draft. An
/// auto-reply then only becomes a suggestion, so it never talks over them.
pub fn user_typing(data: &Data, chat: &str) -> bool {
    data.drafts.get(chat).is_some_and(|d| !d.trim().is_empty())
}

/// Cleans a model reply; `None` when it chose not to answer.
pub fn clean_reply(text: &str) -> Option<String> {
    let t = text.trim().trim_matches('"').trim();
    let t = t.strip_prefix("Ben:").unwrap_or(t).trim();
    if t.is_empty() || t.contains(SKIP) {
        return None;
    }
    Some(t.chars().take(1000).collect())
}

/// Most parts one reply is sent in; the rest stay in the last one.
const MAX_PARTS: usize = 6;

/// A reply split into the messages it is sent as: one per line, the way
/// people send short bursts on WhatsApp.
pub fn split_reply(text: &str) -> Vec<String> {
    let mut parts: Vec<String> =
        text.lines().map(str::trim).filter(|l| !l.is_empty()).map(String::from).collect();
    if parts.len() > MAX_PARTS {
        let rest = parts.split_off(MAX_PARTS - 1).join("\n");
        parts.push(rest);
    }
    parts
}

/// A pause that looks like typing: longer replies take longer, but never
/// longer than the wait the user chose before answering.
pub fn typing_delay(text: &str, wait_secs: u32) -> Duration {
    let max = (wait_secs as u64 * 1000).clamp(1500, 9000);
    Duration::from_millis((1500 + text.chars().count() as u64 * 120).min(max))
}

// ------------------------------------------------------------------ state

pub struct Ai {
    pub cfg: Mutex<Config>,
    path: PathBuf,
    /// Pending reply suggestions by chat id.
    pub suggestions: Mutex<HashMap<String, String>>,
    /// Assistant conversation by chat id: (role, text).
    pub notes: Mutex<HashMap<String, Vec<(String, String)>>>,
    pub busy: Mutex<Option<String>>,
    /// Bumped by each question and by cancelling; an answer for an older
    /// number is dropped.
    ask_gen: AtomicU64,
    pub persona_busy: std::sync::atomic::AtomicBool,
    /// A new persona arrived and the settings field should show it.
    persona_fresh: std::sync::atomic::AtomicBool,
    /// Debounce generation per chat.
    pending: Mutex<HashMap<String, u64>>,
    counter: AtomicU64,
    /// Tests swap in a fake model here.
    pub llm_override: Mutex<Option<Arc<dyn Llm>>>,
    /// Overrides the wait before answering when set; tests use 0.
    pub debounce_secs: Mutex<Option<u64>>,
    /// Pause as if typing before an auto-reply goes out.
    pub simulate_typing: std::sync::atomic::AtomicBool,
    /// Where the API keys are kept.
    pub keys: Box<dyn KeyStore>,
    /// What the key store holds by provider, so it is only written on change.
    stored: Mutex<HashMap<Provider, String>>,
    /// The key store failed: the key stays in `ai.json`.
    key_in_file: std::sync::atomic::AtomicBool,
}

impl Ai {
    pub fn load(dir: &Path) -> Self {
        #[cfg(test)]
        let keys: Box<dyn KeyStore> = Box::new(crate::providers::MemKeys::default());
        #[cfg(not(test))]
        let keys: Box<dyn KeyStore> = Box::new(crate::providers::OsKeys);
        Self::with_keys(dir, keys)
    }

    pub fn with_keys(dir: &Path, keys: Box<dyn KeyStore>) -> Self {
        let path = dir.join("ai.json");
        let ai = Self {
            keys,
            stored: Mutex::default(),
            key_in_file: Default::default(),
            cfg: Mutex::new(Config::load(&path)),
            path,
            suggestions: Mutex::default(),
            notes: Mutex::default(),
            busy: Mutex::default(),
            ask_gen: AtomicU64::new(0),
            persona_busy: Default::default(),
            persona_fresh: Default::default(),
            pending: Mutex::default(),
            counter: AtomicU64::new(0),
            llm_override: Mutex::new(None),
            debounce_secs: Mutex::new(None),
            simulate_typing: std::sync::atomic::AtomicBool::new(true),
        };
        let (provider, old_key) = {
            let cfg = ai.cfg.lock().unwrap();
            (cfg.provider, cfg.api_key.clone())
        };
        if old_key.is_empty() {
            let key = ai.stored_key(provider);
            ai.cfg.lock().unwrap().api_key = key;
        } else if ai.path.exists() {
            // A key from an older version (or a failed store): move it.
            ai.save();
        }
        ai
    }

    /// The key kept for `p`, read from the store once.
    pub fn stored_key(&self, p: Provider) -> String {
        if let Some(k) = self.stored.lock().unwrap().get(&p) {
            return k.clone();
        }
        let key = match self.keys.get(p) {
            Ok(k) => k.unwrap_or_default(),
            Err(e) => {
                log::warn!("credential store: {e}");
                String::new()
            }
        };
        self.stored.lock().unwrap().insert(p, key.clone());
        key
    }

    /// Writes the settings; the key goes to the credential store when it
    /// changed, and into the file only if that store fails.
    pub fn save(&self) {
        let mut cfg = self.cfg.lock().unwrap().clone();
        let p = cfg.provider;
        let known = self.stored.lock().unwrap().get(&p).cloned();
        if known.as_deref() != Some(cfg.api_key.as_str()) {
            match self.keys.set(p, &cfg.api_key) {
                Ok(()) => {
                    self.stored.lock().unwrap().insert(p, cfg.api_key.clone());
                    self.key_in_file.store(false, Ordering::Relaxed);
                }
                Err(e) => {
                    log::warn!("credential store: {e}; keeping the key in ai.json");
                    self.key_in_file.store(true, Ordering::Relaxed);
                }
            }
        }
        if !self.key_in_file.load(Ordering::Relaxed) {
            cfg.api_key.clear();
        }
        if let Err(e) = cfg.save(&self.path) {
            log::warn!("ai settings save failed: {e}");
        }
    }

    /// Switches to another provider: its key and last model come back, the
    /// persona and per-chat settings stay.
    pub fn switch(&self, p: Provider) {
        let key = self.stored_key(p);
        let mut cfg = self.cfg.lock().unwrap();
        if cfg.provider == p {
            return;
        }
        let old = cfg.provider.as_str().to_string();
        let model = std::mem::take(&mut cfg.model);
        cfg.models.insert(old, model);
        cfg.model = cfg.models.remove(p.as_str()).filter(|m| !m.trim().is_empty()).unwrap_or_else(|| p.default_model().into());
        cfg.provider = p;
        cfg.api_key = key;
    }

    pub fn llm(&self) -> Option<Arc<dyn Llm>> {
        if let Some(l) = self.llm_override.lock().unwrap().clone() {
            return Some(l);
        }
        let cfg = self.cfg.lock().unwrap();
        if cfg.api_key.trim().is_empty() {
            return None;
        }
        Some(crate::providers::make(cfg.provider, &cfg.api_key, &cfg.model))
    }

    fn note(&self, chat: &str, role: &str, text: &str) {
        self.notes.lock().unwrap().entry(chat.to_string()).or_default().push((role.into(), text.into()));
    }
}

// ------------------------------------------------------------- operations

/// Called for each chat that got a new incoming message. Waits for the
/// chat to go quiet, then suggests or sends a reply.
pub fn on_incoming(s: &Arc<Shared>, chat: &str) {
    if s.ai.cfg.lock().unwrap().mode(chat) == Mode::Off {
        return;
    }
    let generation = s.ai.counter.fetch_add(1, Ordering::Relaxed) + 1;
    s.ai.pending.lock().unwrap().insert(chat.to_string(), generation);
    let s = s.clone();
    let chat = chat.to_string();
    std::thread::spawn(move || {
        let wait = s.ai.debounce_secs.lock().unwrap().unwrap_or(s.ai.cfg.lock().unwrap().reply_wait_secs as u64);
        std::thread::sleep(Duration::from_secs(wait));
        // A reply held back by the gap between replies is tried again once
        // the gap is over, instead of leaving the message unanswered.
        for _ in 0..3 {
            if s.ai.pending.lock().unwrap().get(&chat) != Some(&generation) {
                return; // a newer message restarted the wait
            }
            let now = chrono::Utc::now().timestamp();
            match auto_reply(&s, &chat, now) {
                Ok(Outcome::HeldForDraft) => return send_when_draft_clears(&s, &chat, generation),
                Ok(_) => return,
                Err(e) => {
                    let left = {
                        let cfg = s.ai.cfg.lock().unwrap();
                        if cfg.mode(&chat) != Mode::Auto || cfg.allow(&chat, now).is_ok() { None } else { cfg.gap_left(&chat, now) }
                    };
                    match left {
                        Some(secs) if secs > 0 && secs <= MAX_AGE_SECS => {
                            log::info!("auto-reply waits {secs}s: {e}");
                            std::thread::sleep(Duration::from_secs(secs as u64 + 1));
                        }
                        _ => {
                            log::info!("auto-reply skipped: {e}");
                            return;
                        }
                    }
                }
            }
        }
    });
}

/// What one auto-reply decision did.
#[derive(Debug, PartialEq)]
pub enum Outcome {
    Sent,
    Suggested,
    /// Auto mode, but the user was writing: kept as a suggestion, to be
    /// sent if they clear the input without answering.
    HeldForDraft,
}

/// One auto-reply decision for `chat`. Returns why nothing was sent.
pub fn auto_reply(s: &Arc<Shared>, chat_id: &str, now: i64) -> Result<Outcome, String> {
    let (mut mode, persona, ctx) = {
        let cfg = s.ai.cfg.lock().unwrap();
        (cfg.mode(chat_id), cfg.persona.clone(), cfg.reply_ctx())
    };
    let mut held = false;
    let prompt = {
        let data = s.data.lock().unwrap();
        if mode == Mode::Auto && user_typing(&data, chat_id) {
            mode = Mode::Suggest;
            held = true;
        }
        let chat = data.chats.get(chat_id).ok_or("sohbet yok")?;
        if !needs_reply(chat, now) {
            return Err("yanıt gerekmiyor".into());
        }
        // Groups never get automatic answers, only suggestions.
        if mode == Mode::Auto && chat.is_group() {
            return Err("grup".into());
        }
        reply_prompt(&data, chat, &persona, ctx)
    };
    match mode {
        Mode::Off => return Err("kapalı".into()),
        Mode::Auto => s.ai.cfg.lock().unwrap().allow(chat_id, now)?,
        Mode::Suggest => {}
    }
    let llm = s.ai.llm().ok_or("API anahtarı yok")?;
    // "Typing…" shows from the moment the model starts thinking until the
    // last part is sent, as it would for a person.
    let _typing = (mode == Mode::Auto && s.ai.simulate_typing.load(Ordering::Relaxed)).then(|| TypingPump::start(s, chat_id));
    let text = clean_reply(&llm.generate(&prompt)?).ok_or("model yanıtlamamayı seçti")?;

    if mode == Mode::Suggest {
        s.ai.suggestions.lock().unwrap().insert(chat_id.to_string(), text.clone());
        if held {
            s.changed();
            return Ok(Outcome::HeldForDraft);
        }
        let name = s.data.lock().unwrap().chats.get(chat_id).map(|c| c.display_name()).unwrap_or_default();
        crate::notify::single(chat_id, format!("✨ Yanıt önerisi · {name}"), &text);
        s.changed();
        return Ok(Outcome::Suggested);
    }
    drop(_typing);
    send_auto(s, chat_id, text, now)
}

/// Sends an auto-reply within the limits, pausing as if typing.
fn send_auto(s: &Arc<Shared>, chat_id: &str, text: String, now: i64) -> Result<Outcome, String> {
    let _typing = s.ai.simulate_typing.load(Ordering::Relaxed).then(|| TypingPump::start(s, chat_id));
    // Claim the slot first so parallel chats respect the limits.
    {
        let mut cfg = s.ai.cfg.lock().unwrap();
        cfg.allow(chat_id, now)?;
        cfg.record(chat_id, now);
    }
    s.ai.save();
    let mine = |s: &Shared| s.data.lock().unwrap().chats.get(chat_id).map_or(0, |c| c.msgs.iter().filter(|m| m.from_me).count());
    let before = mine(s);
    let wait = s.ai.cfg.lock().unwrap().reply_wait_secs;
    for (i, part) in split_reply(&text).into_iter().enumerate() {
        if s.ai.simulate_typing.load(Ordering::Relaxed) {
            std::thread::sleep(typing_delay(&part, if i == 0 { wait } else { wait.min(3) }));
            // The user may have answered meanwhile: more own messages than
            // the parts sent so far.
            if mine(s) > before + i {
                return Err("kullanıcı yanıtladı".into());
            }
        }
        s.send(Cmd::Send { chat: chat_id.to_string(), text: part, reply_to: None });
    }
    s.ai.suggestions.lock().unwrap().remove(chat_id);
    s.toast("✨ Otomatik yanıt gönderildi");
    Ok(Outcome::Sent)
}

/// After a reply was held back because the user was writing: once the
/// input is empty again and the message still waits, the reply goes out.
fn send_when_draft_clears(s: &Arc<Shared>, chat: &str, generation: u64) {
    loop {
        std::thread::sleep(Duration::from_secs(1));
        if s.ai.pending.lock().unwrap().get(chat) != Some(&generation) {
            return; // a newer message took over
        }
        let now = chrono::Utc::now().timestamp();
        {
            let data = s.data.lock().unwrap();
            let Some(c) = data.chats.get(chat) else { return };
            if !needs_reply(c, now) {
                return; // answered by the user, or too old now
            }
            if user_typing(&data, chat) {
                continue;
            }
        }
        if s.ai.cfg.lock().unwrap().mode(chat) != Mode::Auto {
            return;
        }
        // The user may have sent or dismissed the suggestion meanwhile.
        let Some(text) = s.ai.suggestions.lock().unwrap().get(chat).cloned() else { return };
        if let Err(e) = send_auto(s, chat, text, now) {
            log::info!("held auto-reply not sent: {e}");
        }
        return;
    }
}

/// Keeps WhatsApp showing "typing…" in a chat until dropped: one signal
/// lasts only a few seconds, so it is repeated.
struct TypingPump(Arc<std::sync::atomic::AtomicBool>);

impl TypingPump {
    fn start(s: &Arc<Shared>, chat: &str) -> Self {
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (s, chat, flag) = (s.clone(), chat.to_string(), stop.clone());
        std::thread::spawn(move || {
            // Gives up after two minutes in case the guard is never dropped.
            for _ in 0..120 {
                if flag.load(Ordering::Relaxed) {
                    return;
                }
                s.send(Cmd::Typing { chat: chat.clone() });
                for _ in 0..8 {
                    std::thread::sleep(Duration::from_millis(500));
                    if flag.load(Ordering::Relaxed) {
                        return;
                    }
                }
            }
        });
        Self(stop)
    }
}

impl Drop for TypingPump {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Runs `f` off the UI thread and hands its result back to it.
fn background<T: Send + 'static>(
    s: &Arc<Shared>,
    f: impl FnOnce() -> T + Send + 'static,
    done: impl FnOnce(&Arc<Shared>, T) + Send + 'static,
) {
    let s = s.clone();
    std::thread::spawn(move || {
        let r = f();
        done(&s, r);
        s.changed();
    });
}

pub fn build_persona(s: &Arc<Shared>) {
    let (max_msgs, max_chars) = {
        let cfg = s.ai.cfg.lock().unwrap();
        (cfg.persona_msgs as usize, cfg.persona_chars as usize)
    };
    let samples = own_samples(&s.data.lock().unwrap(), max_msgs, max_chars);
    if samples.len() < 5 {
        set_status(s, "Kişilik için yeterli mesaj yok (en az 5 gönderilmiş mesaj gerekir).");
        return;
    }
    let Some(llm) = s.ai.llm() else {
        set_status(s, "Önce API anahtarını gir.");
        return;
    };
    s.ai.persona_busy.store(true, Ordering::Relaxed);
    set_status(s, &format!("{} mesajın {}'e gönderildi, profil hazırlanıyor (1-2 dakika sürebilir)…", samples.len(), s.ai.cfg.lock().unwrap().provider.label()));
    let n = samples.len();
    let prompt = persona_prompt(&samples);
    background(s, move || llm.generate(&prompt), move |s, r| {
        s.ai.persona_busy.store(false, Ordering::Relaxed);
        match r {
            Ok(p) => {
                s.ai.cfg.lock().unwrap().persona = p;
                s.ai.save();
                s.ai.persona_fresh.store(true, Ordering::Release);
                set_status(s, &format!("{n} mesajından oluşturuldu. İstersen düzenleyip kaydet."));
            }
            Err(e) => set_status(s, &e),
        }
    });
}

fn set_status(s: &Shared, text: &str) {
    let text = SharedString::from(text);
    s.ui_do(move |app| app.global::<AiState>().set_persona_status(text));
}

/// How a draft request shows in the assistant panel.
const DRAFT_ASK: &str = "Benim tarzımda yanıt taslağı yaz";

pub fn ask(s: &Arc<Shared>, chat_id: &str, ask: &str) {
    let Some(llm) = s.ai.llm() else { return };
    let (persona, ctx) = {
        let cfg = s.ai.cfg.lock().unwrap();
        (cfg.persona.clone(), cfg.assistant_ctx())
    };
    let prompt = {
        let data = s.data.lock().unwrap();
        let Some(chat) = data.chats.get(chat_id) else { return };
        assistant_prompt(&data, chat, &persona, ask, ctx)
    };
    let shown = match ask {
        "summary" => "Sohbeti özetle",
        "draft" => DRAFT_ASK,
        "meaning" => "Ne demek istiyor?",
        other => other,
    };
    s.ai.note(chat_id, "you", shown);
    *s.ai.busy.lock().unwrap() = Some(chat_id.to_string());
    let generation = s.ai.ask_gen.fetch_add(1, Ordering::AcqRel) + 1;
    let chat = chat_id.to_string();
    let (s2, chat2) = (s.clone(), chat.clone());
    background(
        s,
        move || {
            // The answer appears as it is written: the first piece adds a
            // note, later pieces grow it.
            let mut started = false;
            let r = llm.stream(&prompt, &mut |text| {
                if s2.ai.ask_gen.load(Ordering::Acquire) != generation {
                    return false;
                }
                s2.ai.show_partial(&chat2, text, &mut started);
                let s3 = s2.clone();
                s2.ui_do(move |app| sync_ui(&app, &s3));
                true
            });
            (r, started)
        },
        move |s, (r, started)| {
            if s.ai.ask_gen.load(Ordering::Acquire) != generation {
                return; // cancelled; the panel already says so
            }
            *s.ai.busy.lock().unwrap() = None;
            match r {
                Ok(t) => {
                    let mut started = started;
                    s.ai.show_partial(&chat, &t, &mut started);
                }
                Err(e) => s.ai.note(&chat, "error", &e),
            }
        },
    );
}

/// Stops the question in progress, if any, for `chat_id`.
pub fn cancel(s: &Arc<Shared>, chat_id: &str) {
    let mut busy = s.ai.busy.lock().unwrap();
    if busy.as_deref() != Some(chat_id) {
        return;
    }
    *busy = None;
    drop(busy);
    s.ai.ask_gen.fetch_add(1, Ordering::AcqRel);
    s.ai.note(chat_id, "info", CANCELLED);
}

impl Ai {
    /// Puts streamed text on screen: a new "ai" note the first time
    /// (`started` false), afterwards the newest note grows.
    fn show_partial(&self, chat: &str, text: &str, started: &mut bool) {
        let mut notes = self.notes.lock().unwrap();
        let list = notes.entry(chat.to_string()).or_default();
        if *started && let Some((role, t)) = list.last_mut() && role == "ai" {
            *t = text.into();
            return;
        }
        *started = true;
        list.push(("ai".into(), text.into()));
    }
}

// ---------------------------------------------------------------- UI glue

/// Copies the AI state for the open chat into the window.
pub fn sync_ui(app: &AppWindow, s: &Shared) {
    let g = app.global::<AiState>();
    let chat = app.get_current_chat_id().to_string();
    let now = chrono::Utc::now().timestamp();
    {
        let cfg = s.ai.cfg.lock().unwrap();
        g.set_configured(!cfg.api_key.trim().is_empty() || s.ai.llm_override.lock().unwrap().is_some());
        g.set_mode(cfg.mode(&chat).as_str().into());
        g.set_sent_today(format!("Son 24 saatte {}/{} otomatik yanıt.", cfg.sent_today(now), cfg.daily_cap).into());
    }
    g.set_is_group(chat.ends_with("@g.us"));
    g.set_suggestion(s.ai.suggestions.lock().unwrap().get(&chat).cloned().unwrap_or_default().into());
    g.set_busy(s.ai.busy.lock().unwrap().as_deref() == Some(chat.as_str()));
    g.set_persona_busy(s.ai.persona_busy.load(Ordering::Relaxed));
    if s.ai.persona_fresh.swap(false, Ordering::AcqRel) {
        g.set_persona(s.ai.cfg.lock().unwrap().persona.clone().into());
    }
    let notes: Vec<AiNote> = s
        .ai
        .notes
        .lock()
        .unwrap()
        .get(&chat)
        .map(|v| {
            // An answer to a draft request can be sent as it is.
            let mut prev = "";
            v.iter()
                .map(|(r, t)| {
                    let role = if r == "ai" && prev == DRAFT_ASK { "draft" } else { r.as_str() };
                    prev = if r == "you" { t.as_str() } else { "" };
                    AiNote { role: role.into(), text: t.into() }
                })
                .collect()
        })
        .unwrap_or_default();
    let current = g.get_notes();
    let same = current.row_count() == notes.len()
        && (0..notes.len()).all(|i| current.row_data(i).as_ref() == Some(&notes[i]));
    if !same {
        g.set_notes(ModelRc::new(VecModel::from(notes)));
    }
}

fn load_settings_into_ui(app: &AppWindow, s: &Shared) {
    let g = app.global::<AiState>();
    let cfg = s.ai.cfg.lock().unwrap();
    g.set_provider(cfg.provider.as_str().into());
    g.set_api_key(cfg.api_key.clone().into());
    g.set_model(cfg.model.clone().into());
    g.set_persona(cfg.persona.clone().into());
    g.set_min_gap(cfg.min_gap_secs as i32);
    g.set_daily_cap(cfg.daily_cap as i32);
    g.set_reply_wait(cfg.reply_wait_secs as i32);
    g.set_reply_context(cfg.reply_context.to_string().into());
    g.set_assistant_context(cfg.assistant_context.to_string().into());
    g.set_persona_msgs(cfg.persona_msgs.to_string().into());
    g.set_persona_chars(cfg.persona_chars.to_string().into());
    g.set_full_text(cfg.full_text);
}

use slint::Model;

pub fn install(app: &AppWindow, shared: &Arc<Shared>) {
    let g = app.global::<AiState>();
    load_settings_into_ui(app, shared);
    if shared.ai.cfg.lock().unwrap().persona.is_empty() {
        g.set_persona_status("Henüz kişilik yok.".into());
    }

    let weak = app.as_weak();
    let s = shared.clone();
    g.on_save_settings(move || {
        let Some(app) = weak.upgrade() else { return };
        let g = app.global::<AiState>();
        {
            let mut cfg = s.ai.cfg.lock().unwrap();
            cfg.api_key = g.get_api_key().trim().to_string();
            let model = g.get_model().trim().to_string();
            cfg.model = if model.is_empty() { cfg.provider.default_model().into() } else { model };
            cfg.persona = g.get_persona().to_string();
            cfg.min_gap_secs = g.get_min_gap().max(30) as i64;
            cfg.daily_cap = g.get_daily_cap().max(1) as u32;
            cfg.reply_wait_secs = clamp(g.get_reply_wait() as i64, REPLY_WAIT);
            cfg.reply_context = parse_count(&g.get_reply_context(), REPLY_CONTEXT, cfg.reply_context);
            cfg.assistant_context = parse_count(&g.get_assistant_context(), ASSISTANT_CONTEXT, cfg.assistant_context);
            cfg.persona_msgs = parse_count(&g.get_persona_msgs(), PERSONA_MSGS, cfg.persona_msgs);
            cfg.persona_chars = parse_count(&g.get_persona_chars(), PERSONA_CHARS, cfg.persona_chars);
            cfg.full_text = g.get_full_text();
        }
        // Show what was kept, e.g. 1000 typed becomes 500.
        load_settings_into_ui(&app, &s);
        s.ai.save();
        g.set_settings_open(false);
        crate::ui::show_toast(&app, "Asistan ayarları kaydedildi");
        sync_ui(&app, &s);
    });

    let weak = app.as_weak();
    let s = shared.clone();
    g.on_provider_changed(move |p| {
        let Some(app) = weak.upgrade() else { return };
        let p = Provider::parse(&p);
        s.ai.switch(p);
        s.ai.save();
        load_settings_into_ui(&app, &s);
        app.global::<AiState>().set_key_status("".into());
        sync_ui(&app, &s);
    });

    let weak = app.as_weak();
    let s = shared.clone();
    g.on_test_key(move || {
        let Some(app) = weak.upgrade() else { return };
        let g = app.global::<AiState>();
        let key = g.get_api_key().to_string();
        if key.trim().is_empty() {
            g.set_key_status("Önce anahtarı yapıştır.".into());
            return;
        }
        g.set_key_status("Deneniyor…".into());
        let llm: Arc<dyn Llm> = match s.ai.llm_override.lock().unwrap().clone() {
            Some(l) => l,
            None => crate::providers::make(Provider::parse(&g.get_provider()), &key, &g.get_model()),
        };
        let prompt = Prompt::new("", "Sadece 'tamam' yaz.", 0.0);
        let model = g.get_model().trim().to_string();
        background(&s, move || llm.generate(&prompt), move |s, r| {
            let text = match r {
                Ok(_) => {
                    // A working key is kept right away, Kaydet or not.
                    {
                        let mut cfg = s.ai.cfg.lock().unwrap();
                        cfg.api_key = key.trim().to_string();
                        cfg.model = if model.is_empty() { cfg.provider.default_model().into() } else { model };
                    }
                    s.ai.save();
                    "✓ Anahtar çalışıyor ve kaydedildi.".to_string()
                }
                Err(e) => format!("✕ {e}"),
            };
            s.ui_do(move |app| app.global::<AiState>().set_key_status(text.into()));
        });
    });

    let weak = app.as_weak();
    let s = shared.clone();
    g.on_build_persona(move || {
        let Some(app) = weak.upgrade() else { return };
        // Use the key in the field even before it is saved.
        let key = app.global::<AiState>().get_api_key().trim().to_string();
        if !key.is_empty() {
            let mut cfg = s.ai.cfg.lock().unwrap();
            cfg.api_key = key;
            cfg.model = app.global::<AiState>().get_model().trim().to_string();
            if cfg.model.is_empty() {
                cfg.model = cfg.provider.default_model().into();
            }
        }
        build_persona(&s);
        sync_ui(&app, &s);
    });

    let weak = app.as_weak();
    let s = shared.clone();
    g.on_set_mode(move |mode| {
        let Some(app) = weak.upgrade() else { return };
        let chat = app.get_current_chat_id().to_string();
        if chat.is_empty() {
            return;
        }
        let mut mode = Mode::parse(&mode);
        if mode == Mode::Auto && chat.ends_with("@g.us") {
            mode = Mode::Suggest;
        }
        s.ai.cfg.lock().unwrap().set_mode(&chat, mode);
        if mode == Mode::Off {
            s.ai.suggestions.lock().unwrap().remove(&chat);
        }
        s.ai.save();
        crate::ui::show_toast(
            &app,
            match mode {
                Mode::Off => "Oto-yanıt kapalı",
                Mode::Suggest => "Öneri modu açık",
                Mode::Auto => "Oto-yanıt açık",
            },
        );
        sync_ui(&app, &s);
    });

    let weak = app.as_weak();
    let s = shared.clone();
    g.on_ask(move |q| {
        let Some(app) = weak.upgrade() else { return };
        let q = q.trim().to_string();
        if !q.is_empty() {
            ask(&s, &app.get_current_chat_id(), &q);
            sync_ui(&app, &s);
        }
    });

    let weak = app.as_weak();
    let s = shared.clone();
    g.on_quick(move |kind| {
        let Some(app) = weak.upgrade() else { return };
        ask(&s, &app.get_current_chat_id(), &kind);
        sync_ui(&app, &s);
    });

    let weak = app.as_weak();
    g.on_use_text(move |text| {
        let Some(app) = weak.upgrade() else { return };
        app.set_draft(text);
        app.invoke_focus_input();
    });

    let weak = app.as_weak();
    let s = shared.clone();
    g.on_send_suggestion(move || {
        let Some(app) = weak.upgrade() else { return };
        let chat = app.get_current_chat_id().to_string();
        if let Some(text) = s.ai.suggestions.lock().unwrap().remove(&chat) {
            for part in split_reply(&text) {
                s.send(Cmd::Send { chat: chat.clone(), text: part, reply_to: None });
            }
        }
        crate::ui::refresh(&app, &s);
    });

    let weak = app.as_weak();
    let s = shared.clone();
    g.on_send_text(move |text| {
        let Some(app) = weak.upgrade() else { return };
        let chat = app.get_current_chat_id().to_string();
        for part in split_reply(&text) {
            s.send(Cmd::Send { chat: chat.clone(), text: part, reply_to: None });
        }
        crate::ui::show_toast(&app, "Taslak gönderildi");
        crate::ui::refresh(&app, &s);
    });

    let weak = app.as_weak();
    let s = shared.clone();
    g.on_dismiss_suggestion(move || {
        let Some(app) = weak.upgrade() else { return };
        s.ai.suggestions.lock().unwrap().remove(app.get_current_chat_id().as_str());
        sync_ui(&app, &s);
    });

    let weak = app.as_weak();
    let s = shared.clone();
    g.on_cancel(move || {
        let Some(app) = weak.upgrade() else { return };
        cancel(&s, app.get_current_chat_id().as_str());
        sync_ui(&app, &s);
    });

    let weak = app.as_weak();
    let s = shared.clone();
    g.on_clear_notes(move || {
        let Some(app) = weak.upgrade() else { return };
        cancel(&s, app.get_current_chat_id().as_str());
        s.ai.notes.lock().unwrap().remove(app.get_current_chat_id().as_str());
        sync_ui(&app, &s);
    });
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::store::Msg;

    /// Returns canned answers and records every prompt.
    #[derive(Default)]
    pub struct FakeLlm {
        pub answers: Mutex<Vec<Result<String, String>>>,
        pub prompts: Mutex<Vec<Prompt>>,
    }

    impl FakeLlm {
        pub fn with(answers: &[&str]) -> Arc<Self> {
            Arc::new(Self {
                answers: Mutex::new(answers.iter().rev().map(|a| Ok(a.to_string())).collect()),
                prompts: Mutex::default(),
            })
        }
    }

    impl Llm for FakeLlm {
        fn generate(&self, prompt: &Prompt) -> Result<String, String> {
            self.prompts.lock().unwrap().push(prompt.clone());
            self.answers.lock().unwrap().pop().unwrap_or_else(|| Ok("tamam".into()))
        }
    }

    fn m(id: &str, me: bool, text: &str, ts: i64) -> Msg {
        Msg {
            id: id.into(),
            from_me: me,
            sender: if me { "Sen".into() } else { "Ayşe".into() },
            text: text.into(),
            ts,
            ..Default::default()
        }
    }

    fn chat(id: &str, msgs: Vec<Msg>) -> Chat {
        Chat { id: id.into(), name: Some("Ayşe".into()), msgs, ..Default::default() }
    }

    #[test]
    fn gemini_request_shape() {
        let g = Gemini::new(" KEY ", "models/gemini-x");
        assert_eq!(g.key, "KEY");
        assert_eq!(g.url(), "https://generativelanguage.googleapis.com/v1beta/models/gemini-x:generateContent");
        assert!(!g.url().contains("KEY"));
        assert_eq!(Gemini::new("k", " ").model, DEFAULT_MODEL);
        let body = Gemini::body(&Prompt::new("sys", "merhaba", 0.5));
        assert_eq!(body["contents"][0]["parts"][0]["text"], "merhaba");
        assert_eq!(body["contents"][0]["role"], "user");
        assert_eq!(body["systemInstruction"]["parts"][0]["text"], "sys");
        assert_eq!(body["generationConfig"]["temperature"], 0.5);
        assert_eq!(body["generationConfig"]["thinkingConfig"]["thinkingLevel"], "minimal");
        let no_sys = Gemini::body(&Prompt { user: "x".into(), ..Default::default() });
        assert!(no_sys.get("systemInstruction").is_none());
        assert!(no_sys["generationConfig"].get("thinkingConfig").is_none());
    }

    #[test]
    fn gemini_response_parsing() {
        let ok = r#"{"candidates":[{"content":{"parts":[{"text":"düşünce","thought":true},{"text":" Selam "},{"text":"🙂"}]},"finishReason":"STOP"}]}"#;
        assert_eq!(Gemini::parse(200, ok).unwrap(), "Selam 🙂");
        let empty = r#"{"candidates":[{"finishReason":"SAFETY"}]}"#;
        assert!(Gemini::parse(200, empty).unwrap_err().contains("SAFETY"));
        let blocked = r#"{"promptFeedback":{"blockReason":"OTHER"}}"#;
        assert!(Gemini::parse(200, blocked).unwrap_err().contains("OTHER"));
        let bad_key = r#"{"error":{"code":400,"message":"API key not valid. Please pass a valid API key.","status":"INVALID_ARGUMENT"}}"#;
        assert_eq!(Gemini::parse(400, bad_key).unwrap_err(), "API anahtarı geçersiz");
        assert!(Gemini::parse(429, "{}").unwrap_err().contains("kota"));
        assert!(Gemini::parse(404, "{}").unwrap_err().contains("Model"));
        assert_eq!(Gemini::parse(500, "not json").unwrap_err(), "Gemini hatası (500)");
    }

    /// A tiny local HTTP server that answers one connection per entry of
    /// `replies` (status, body, delay in ms) and returns what it received.
    fn serve(replies: Vec<(u16, &'static str, u64)>) -> (String, std::thread::JoinHandle<Vec<(Vec<String>, String)>>) {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for (status, reply, delay) in replies {
                let (stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut head = Vec::new();
                let mut len = 0;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if line == "\r\n" || line.is_empty() {
                        break;
                    }
                    if let Some(v) = line.to_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap();
                    }
                    head.push(line);
                }
                let mut body = vec![0; len];
                reader.read_exact(&mut body).unwrap();
                seen.push((head, String::from_utf8(body).unwrap()));
                std::thread::sleep(Duration::from_millis(delay));
                let mut stream = stream;
                let _ = write!(stream, "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}", reply.len());
            }
            seen
        });
        (format!("http://{addr}/v1beta"), server)
    }

    const OK: &str = r#"{"candidates":[{"content":{"parts":[{"text":"selam!"}]}}]}"#;

    fn local(base: String) -> Gemini {
        let mut g = Gemini::new("SECRET", "gemini-test");
        g.base = base;
        g
    }

    /// Checks the real request: path, key header (not in the URL), body.
    #[test]
    fn gemini_http_roundtrip() {
        let (base, server) = serve(vec![(200, OK, 0)]);
        let out = local(base).generate(&Prompt::new("s", "u", 0.1)).unwrap();
        assert_eq!(out, "selam!");
        let seen = server.join().unwrap();
        let (head, body) = &seen[0];
        assert!(head[0].starts_with("POST /v1beta/models/gemini-test:generateContent HTTP/1.1"), "{}", head[0]);
        assert!(!head[0].contains("SECRET"));
        assert!(head.iter().any(|h| h.to_lowercase() == "x-goog-api-key: secret\r\n"));
        let v: Value = serde_json::from_str(body).unwrap();
        assert_eq!(v["contents"][0]["parts"][0]["text"], "u");
    }

    #[test]
    fn gemini_retries_once_after_timeout() {
        let (base, server) = serve(vec![(200, OK, 1500), (200, OK, 0)]);
        let p = Prompt { timeout_secs: 1, ..Prompt::new("", "u", 0.1) };
        assert_eq!(local(base).generate(&p).unwrap(), "selam!");
        assert_eq!(server.join().unwrap().len(), 2);
    }

    #[test]
    fn gemini_gives_clear_message_after_two_timeouts() {
        let (base, server) = serve(vec![(200, OK, 1500), (200, OK, 1500)]);
        let p = Prompt { timeout_secs: 1, ..Prompt::new("", "u", 0.1) };
        let err = local(base).generate(&p).unwrap_err();
        assert!(err.starts_with("Gemini 1 sn içinde yanıt vermedi"), "{err}");
        assert!(!err.contains("SECRET"));
        server.join().unwrap();
    }

    #[test]
    fn gemini_drops_thinking_when_model_rejects_it() {
        let bad = r#"{"error":{"code":400,"message":"Thinking level is not supported for this model.","status":"INVALID_ARGUMENT"}}"#;
        let (base, server) = serve(vec![(400, bad, 0), (400, bad, 0), (200, OK, 0)]);
        assert_eq!(local(base).generate(&Prompt::new("", "u", 0.1)).unwrap(), "selam!");
        let seen = server.join().unwrap();
        let level = |i: usize| -> Value {
            let v: Value = serde_json::from_str(&seen[i].1).unwrap();
            v["generationConfig"]["thinkingConfig"]["thinkingLevel"].clone()
        };
        assert_eq!(level(0), "minimal");
        assert_eq!(level(1), "low");
        assert!(level(2).is_null());
    }

    #[test]
    fn gemini_falls_back_to_light_model_when_busy() {
        let (base, server) = serve(vec![(503, "{}", 0), (200, OK, 0)]);
        assert_eq!(local(base).generate(&Prompt::new("", "u", 0.1)).unwrap(), "selam!");
        let seen = server.join().unwrap();
        assert!(seen[0].0[0].contains("/models/gemini-test:"), "{}", seen[0].0[0]);
        assert!(seen[1].0[0].contains(&format!("/models/{FALLBACK_MODEL}:")), "{}", seen[1].0[0]);
        // Already on the light model: the same model gets one more try.
        let (base, server) = serve(vec![(503, "{}", 0), (200, OK, 0)]);
        let mut g = local(base);
        g.model = FALLBACK_MODEL.into();
        assert_eq!(g.generate(&Prompt::new("", "u", 0.1)).unwrap(), "selam!");
        assert!(server.join().unwrap()[1].0[0].contains(&format!("/models/{FALLBACK_MODEL}:")));
        let (base, server) = serve(vec![(503, "{}", 0), (503, "{}", 0)]);
        assert_eq!(local(base).generate(&Prompt::new("", "u", 0.1)).unwrap_err(), "Gemini hatası (503)");
        server.join().unwrap();
    }

    /// Server-sent events the way Gemini streams them.
    const SSE: &str = "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"plan\",\"thought\":true}]}}]}\r\n\r\n\
data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"Akşam \"}]}}]}\r\n\r\n\
data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"8'de \"}]}}]}\r\n\r\n\
data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"buluşma.\"}]},\"finishReason\":\"STOP\"}]}\r\n\r\n";

    #[test]
    fn gemini_streams_the_answer() {
        let (base, server) = serve(vec![(200, SSE, 0)]);
        let mut seen_text = Vec::new();
        let out = local(base)
            .stream(&Prompt::new("", "u", 0.1), &mut |t| {
                seen_text.push(t.to_string());
                true
            })
            .unwrap();
        assert_eq!(out, "Akşam 8'de buluşma.");
        assert_eq!(seen_text, ["Akşam ", "Akşam 8'de ", "Akşam 8'de buluşma."]);
        let seen = server.join().unwrap();
        assert!(
            seen[0].0[0].starts_with("POST /v1beta/models/gemini-test:streamGenerateContent?alt=sse HTTP/1.1"),
            "{}",
            seen[0].0[0]
        );
        assert!(!seen[0].0[0].contains("SECRET"));
    }

    #[test]
    fn gemini_stream_can_be_cancelled_and_reports_errors() {
        let (base, server) = serve(vec![(200, SSE, 0)]);
        let mut calls = 0;
        let r = local(base).stream(&Prompt::new("", "u", 0.1), &mut |_| {
            calls += 1;
            false
        });
        assert_eq!(r.unwrap_err(), CANCELLED);
        assert_eq!(calls, 1);
        server.join().unwrap();
        // Errors still come as plain JSON, and a busy model falls back.
        let (base, server) = serve(vec![(503, "{}", 0), (429, "{}", 0)]);
        let err = local(base).stream(&Prompt::new("", "u", 0.1), &mut |_| true).unwrap_err();
        assert!(err.contains("kota"), "{err}");
        let seen = server.join().unwrap();
        assert!(seen[1].0[0].contains(&format!("/models/{FALLBACK_MODEL}:streamGenerateContent")));
        // A stream with nothing but thoughts is an empty answer.
        let (base, server) = serve(vec![(200, "data: {\"candidates\":[{\"finishReason\":\"SAFETY\"}]}\r\n\r\n", 0)]);
        let err = local(base).stream(&Prompt::new("", "u", 0.1), &mut |_| true).unwrap_err();
        assert!(err.contains("SAFETY"), "{err}");
        server.join().unwrap();
    }

    #[test]
    fn old_default_model_moves_to_the_faster_one() {
        let dir = std::env::temp_dir().join(format!("hafif-ai-model-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("ai.json");
        std::fs::write(&path, r#"{"api_key":"k","model":"gemini-3.8-flash"}"#).unwrap();
        assert_eq!(Config::load(&path).model, DEFAULT_MODEL);
        std::fs::write(&path, r#"{"api_key":"k","model":"gemini-4-hydrogen"}"#).unwrap();
        assert_eq!(Config::load(&path).model, "gemini-4-hydrogen");
        std::fs::write(&path, r#"{"api_key":"k"}"#).unwrap();
        assert_eq!(Config::load(&path).model, "gemini-3.5-flash");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn persona_call_is_small_and_patient() {
        let samples: Vec<String> = (0..1000).map(|i| format!("mesaj numarası {i} biraz uzunca bir metin")).collect();
        let mut d = Data::default();
        let c = chat("a@s.whatsapp.net", samples.iter().enumerate().map(|(i, t)| m(&i.to_string(), true, t, i as i64)).collect());
        d.chats.insert(c.id.clone(), c);
        let (max_msgs, max_chars) = (PERSONA_MSGS.1 as usize, PERSONA_CHARS.1 as usize);
        let picked = own_samples(&d, max_msgs, max_chars);
        assert!(picked.len() <= max_msgs);
        assert!(picked.iter().map(|s| s.chars().count() + 1).sum::<usize>() <= max_chars);
        let p = persona_prompt(&picked);
        assert_eq!(p.timeout_secs, PERSONA_TIMEOUT_SECS);
        assert_eq!(p.thinking.as_deref(), Some("low"));
        let r = reply_prompt(&d, &d.chats["a@s.whatsapp.net"], "", Config::default().reply_ctx());
        assert_eq!(r.timeout_secs, SHORT_TIMEOUT_SECS);
    }

    #[test]
    fn samples_are_own_recent_unique_text() {
        let mut d = Data::default();
        let mut c = chat("a@s.whatsapp.net", vec![m("1", true, "eski", 1), m("2", false, "onun", 2), m("3", true, "yeni 😂", 3), m("4", true, "yeni 😂", 4)]);
        let mut photo = m("5", true, "📷 Fotoğraf", 5);
        photo.media = "image".into();
        let mut gone = m("6", true, "silindi", 6);
        gone.deleted = true;
        c.msgs.push(photo);
        c.msgs.push(gone);
        c.msgs.push(m("7", true, "  ", 7));
        d.chats.insert(c.id.clone(), c);
        d.chats.insert("g@g.us".into(), chat("g@g.us", vec![m("8", true, "gruptan", 8)]));
        assert_eq!(own_samples(&d, 100, 10_000), vec!["gruptan", "yeni 😂", "eski"]);
        assert_eq!(own_samples(&d, 2, 10_000), vec!["gruptan", "yeni 😂"]);
        assert_eq!(own_samples(&d, 100, 10), vec!["gruptan"]);
    }

    #[test]
    fn stats_describe_style() {
        let s: Vec<String> = ["naber 😂", "iyi ya sen", "Tamam.", "😂😂 olur"].iter().map(|s| s.to_string()).collect();
        let st = style_stats(&s);
        assert!(st.starts_with("4 mesaj, ortalama 2.0 kelime"), "{st}");
        assert!(st.contains("Emojili mesaj oranı %50 (en sık: 😂)"), "{st}");
        assert!(st.contains("Küçük harfle başlayan %50"), "{st}");
        assert!(st.contains("Noktalama ile biten %25"), "{st}");
        assert_eq!(style_stats(&[]), "");
        let p = persona_prompt(&["a\nb".to_string()]);
        assert!(p.user.contains("a ⏎ b"));
        assert!(p.system.contains("kişisel bilgi yazma"));
    }

    #[test]
    fn replies_are_split_into_messages() {
        assert_eq!(split_reply("neee lan ciddi misin\n\n ohoooo tebrik ederim \nkime"), ["neee lan ciddi misin", "ohoooo tebrik ederim", "kime"]);
        assert_eq!(split_reply("tek"), ["tek"]);
        let many = split_reply("1\n2\n3\n4\n5\n6\n7\n8");
        assert_eq!(many.len(), MAX_PARTS);
        assert_eq!(many.last().unwrap(), "6\n7\n8");
    }

    #[test]
    fn old_persona_defaults_move_up() {
        let dir = std::env::temp_dir().join(format!("hafif-ai-persona-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("ai.json");
        std::fs::write(&path, r#"{"persona_msgs":200,"persona_chars":10000}"#).unwrap();
        let c = Config::load(&path);
        assert_eq!((c.persona_msgs, c.persona_chars), (1000, 50_000));
        std::fs::write(&path, r#"{"persona_msgs":500,"persona_chars":10000}"#).unwrap();
        assert_eq!(Config::load(&path).persona_msgs, 500, "a choice of the user's stays");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn reply_wait_is_kept_in_bounds() {
        let mut c = Config { reply_wait_secs: 0, ..Default::default() };
        c.clamp_counts();
        assert_eq!(c.reply_wait_secs, REPLY_WAIT.0);
        assert_eq!(Config::default().reply_wait_secs, 25);
        let old: Config = serde_json::from_str("{}").unwrap();
        assert_eq!(old.reply_wait_secs, 25, "older ai.json files keep the old wait");
    }

    #[test]
    fn limits() {
        let mut c = Config { min_gap_secs: 120, daily_cap: 3, ..Default::default() };
        assert!(c.allow("a", 1000).is_ok());
        c.record("a", 1000);
        assert_eq!(c.allow("b", 1010), Err("çok sık"));
        assert!(c.allow("b", 1030).is_ok());
        assert_eq!(c.allow("a", 1100), Err("bu sohbette bekleme süresi dolmadı"));
        // A held-back reply knows how long to wait before trying again.
        assert_eq!(c.gap_left("a", 1100), Some(20));
        assert_eq!(c.gap_left("b", 1010), Some(10));
        assert_eq!(c.gap_left("b", 1030), Some(0));
        assert!(c.allow("a", 1121).is_ok());
        c.record("b", 1030);
        c.record("a", 1200);
        assert_eq!(c.allow("c", 2000), Err("günlük sınır doldu"));
        assert_eq!(c.gap_left("c", 2000), None, "the daily cap is not waited out");
        assert_eq!(c.sent_today(2000), 3);
        // A day later the old replies no longer count, and get dropped.
        assert!(c.allow("c", 1000 + 86_400 + 300).is_ok());
        c.record("c", 1000 + 86_400 + 300);
        assert_eq!(c.sent.len(), 1);
    }

    #[test]
    fn modes_roundtrip_and_key_stays_local() {
        let dir = std::env::temp_dir().join(format!("hafif-ai-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("ai.json");
        let mut c = Config { api_key: "k".into(), ..Default::default() };
        c.set_mode("x", Mode::Auto);
        c.set_mode("y", Mode::Suggest);
        c.set_mode("y", Mode::Off);
        c.save(&path).unwrap();
        let back = Config::load(&path);
        assert_eq!(back.mode("x"), Mode::Auto);
        assert_eq!(back.mode("y"), Mode::Off);
        assert_eq!(back.api_key, "k");
        assert_eq!(Config::load(&dir.join("missing.json")).model, DEFAULT_MODEL);
        // The key file must never be committed.
        let ignore = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/.gitignore")).unwrap();
        assert!(ignore.lines().any(|l| l == "ai.json"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn reply_needed_only_for_fresh_incoming() {
        let now = 10_000;
        assert!(needs_reply(&chat("a", vec![m("1", false, "naber", now - 30)]), now));
        assert!(!needs_reply(&chat("a", vec![m("1", false, "naber", now - 3600)]), now));
        assert!(!needs_reply(&chat("a", vec![m("1", false, "", now - 30)]), now));
        assert!(!needs_reply(&chat("a", vec![m("1", false, "x", now - 30), m("2", true, "y", now - 20)]), now));
        // The user wrote just before: the newest message still waits.
        assert!(needs_reply(&chat("a", vec![m("2", true, "y", now - 40), m("1", false, "x", now - 30)]), now));
        assert!(!needs_reply(&chat("a", vec![]), now));
    }

    #[test]
    fn replies_are_cleaned() {
        assert_eq!(clean_reply("  \"Ben: tamamdır 👍\" "), Some("tamamdır 👍".into()));
        assert_eq!(clean_reply("[SKIP]"), None);
        assert_eq!(clean_reply("  "), None);
        assert!(typing_delay("kısa", 25) < typing_delay(&"uzun ".repeat(20), 25));
        assert!(typing_delay(&"x".repeat(5000), 25) <= Duration::from_secs(9));
        assert!(typing_delay(&"x".repeat(5000), 5) <= Duration::from_secs(5), "a short wait keeps typing short too");
    }

    #[test]
    fn prompts_carry_persona_and_transcript() {
        let mut d = Data::default();
        let mut q = m("2", false, "geliyor musun", 200);
        q.quote = Some(crate::store::Quote { id: "1".into(), sender: "Sen".into(), text: "yarın?".into() });
        let c = chat("a@s.whatsapp.net", vec![m("1", true, "yarın?", 100), q]);
        d.chats.insert(c.id.clone(), c.clone());
        let p = reply_prompt(&d, &c, "kısa yazar, 😂 sever", Config::default().reply_ctx());
        assert!(p.system.contains("kısa yazar, 😂 sever"));
        assert!(p.system.contains(SKIP));
        assert!(p.user.contains("Ben: yarın?"));
        assert!(p.user.contains("Ayşe: geliyor musun (yanıtladığı: \"yarın?\")"));
        let a = assistant_prompt(&d, &c, "", "summary", Config::default().assistant_ctx());
        assert!(a.user.contains("özetle"));
        assert!(a.system.contains("Kişilik profili yok"));
        let free = assistant_prompt(&d, &c, "", "Ne zaman buluşuyoruz?", Config::default().assistant_ctx());
        assert!(free.user.ends_with("İstek: Ne zaman buluşuyoruz?"));
    }

    #[test]
    fn context_counts_default_clamp_and_persist() {
        let c = Config::default();
        assert_eq!((c.reply_context, c.assistant_context, c.persona_msgs, c.persona_chars, c.full_text), (30, 80, 1000, 50_000, false));
        assert_eq!(clamp(0, REPLY_CONTEXT), 5);
        assert_eq!(clamp(9999, ASSISTANT_CONTEXT), 500);
        assert_eq!(clamp(120, REPLY_CONTEXT), 120);
        assert_eq!(parse_count("1000", REPLY_CONTEXT, 30), 500);
        assert_eq!(parse_count(" 45 ", REPLY_CONTEXT, 30), 45);
        assert_eq!(parse_count("10.000", PERSONA_CHARS, 10_000), 10_000);
        assert_eq!(parse_count("abc", REPLY_CONTEXT, 30), 30);
        assert_eq!(parse_count("", PERSONA_MSGS, 1), 20);

        let dir = std::env::temp_dir().join(format!("hafif-ai-ctx-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("ai.json");
        // Old files without the fields get the defaults.
        std::fs::write(&path, r#"{"api_key":"k"}"#).unwrap();
        assert_eq!(Config::load(&path).reply_context, 30);
        // Hand-edited values out of bounds are pulled back.
        std::fs::write(&path, r#"{"reply_context":1,"assistant_context":100000,"persona_msgs":5,"persona_chars":9}"#).unwrap();
        let c = Config::load(&path);
        assert_eq!((c.reply_context, c.assistant_context, c.persona_msgs, c.persona_chars), (5, 500, 20, 1_000));
        let mut c = Config::default();
        c.reply_context = 120;
        c.full_text = true;
        c.save(&path).unwrap();
        let back = Config::load(&path);
        assert_eq!(back.reply_context, 120);
        assert!(back.full_text);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn context_picks_message_count_and_full_text() {
        let mut d = Data::default();
        let msgs = (0..50).map(|i| m(&i.to_string(), false, &format!("satır {i}\nikinci {i}"), i as i64)).collect();
        let c = chat("a@s.whatsapp.net", msgs);
        d.chats.insert(c.id.clone(), c.clone());
        let short = transcript(&d, &c, Context { msgs: 10, full_text: false });
        assert_eq!(short.lines().count(), 10);
        assert!(short.contains("satır 49") && !short.contains("satır 39") && !short.contains("ikinci"));
        let full = transcript(&d, &c, Context { msgs: 10, full_text: true });
        assert!(full.contains("satır 49 ⏎ ikinci 49"));
        let p = reply_prompt(&d, &c, "", Context { msgs: 3, full_text: false });
        assert!(p.user.contains("satır 47") && !p.user.contains("satır 46"));
        let a = assistant_prompt(&d, &c, "", "summary", Context { msgs: 50, full_text: true });
        assert!(a.user.contains("satır 0 ⏎ ikinci 0"));
        let long = m("x", false, &"a".repeat(FULL_TEXT_MAX_CHARS + 50), 0);
        assert_eq!(msg_text(&long, true).chars().count(), FULL_TEXT_MAX_CHARS + 1);
    }
}
