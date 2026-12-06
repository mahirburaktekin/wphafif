//! Assistant providers besides Gemini (issue #20): Claude (Anthropic
//! Messages API) and ChatGPT (OpenAI Chat Completions), and where their API
//! keys live: the operating system's credential store (Windows Credential
//! Manager, macOS Keychain, Secret Service on Linux), never `ai.json`.
//!
//! Like Gemini, keys go in headers only, so they never show up in URLs,
//! logs or error messages.

#[cfg(test)]
use std::collections::HashMap;
use std::io::BufRead;
#[cfg(test)]
use std::sync::Mutex;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::ai::{CANCELLED, Llm, Prompt, SHORT_TIMEOUT_SECS};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    #[default]
    Gemini,
    Claude,
    #[serde(rename = "openai")]
    OpenAi,
}

impl Provider {
    #[cfg(test)]
    pub const ALL: [Provider; 3] = [Provider::Gemini, Provider::Claude, Provider::OpenAi];

    pub fn parse(s: &str) -> Self {
        match s {
            "claude" => Provider::Claude,
            "openai" => Provider::OpenAi,
            _ => Provider::Gemini,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Provider::Gemini => "gemini",
            Provider::Claude => "claude",
            Provider::OpenAi => "openai",
        }
    }

    /// Name shown to the user.
    pub fn label(self) -> &'static str {
        match self {
            Provider::Gemini => "Gemini",
            Provider::Claude => "Claude",
            Provider::OpenAi => "ChatGPT",
        }
    }

    pub fn default_model(self) -> &'static str {
        match self {
            Provider::Gemini => crate::ai::DEFAULT_MODEL,
            Provider::Claude => CLAUDE_DEFAULT_MODEL,
            Provider::OpenAi => OPENAI_DEFAULT_MODEL,
        }
    }
}

// ------------------------------------------------------------------ keys

/// Where API keys are kept.
pub trait KeyStore: Send + Sync {
    fn get(&self, p: Provider) -> Result<Option<String>, String>;
    /// An empty key removes the stored one.
    fn set(&self, p: Provider, key: &str) -> Result<(), String>;
}

/// The operating system's credential store.
#[cfg_attr(test, allow(dead_code))]
pub struct OsKeys;

#[cfg_attr(test, allow(dead_code))]
const SERVICE: &str = "Hafif";

#[cfg_attr(test, allow(dead_code))]
fn entry(p: Provider) -> Result<keyring::Entry, String> {
    keyring::Entry::new(SERVICE, &format!("{}-api-key", p.as_str())).map_err(|e| e.to_string())
}

impl KeyStore for OsKeys {
    fn get(&self, p: Provider) -> Result<Option<String>, String> {
        match entry(p)?.get_password() {
            Ok(k) => Ok(Some(k)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(e.to_string()),
        }
    }

    fn set(&self, p: Provider, key: &str) -> Result<(), String> {
        let e = entry(p)?;
        if key.is_empty() {
            return match e.delete_credential() {
                Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
                Err(err) => Err(err.to_string()),
            };
        }
        e.set_password(key).map_err(|e| e.to_string())
    }
}

/// Keys in memory only, for tests.
#[cfg(test)]
#[derive(Default)]
pub struct MemKeys(pub Mutex<HashMap<Provider, String>>);

#[cfg(test)]
impl KeyStore for MemKeys {
    fn get(&self, p: Provider) -> Result<Option<String>, String> {
        Ok(self.0.lock().unwrap().get(&p).cloned())
    }

    fn set(&self, p: Provider, key: &str) -> Result<(), String> {
        let mut m = self.0.lock().unwrap();
        if key.is_empty() {
            m.remove(&p);
        } else {
            m.insert(p, key.to_string());
        }
        Ok(())
    }
}

// ------------------------------------------------------------------ HTTP

/// What went wrong in one request.
enum Fail {
    Timeout,
    Net(String),
    Http(u16, String),
    /// Already worded for the user.
    Other(String),
}

/// One POST; streams server-sent events through `chunk` when `on_text` is
/// given. `chunk` turns one event's JSON into (new text, error).
fn post<'f>(
    url: &str,
    headers: &[(&str, &str)],
    secret: &str,
    body: &Value,
    timeout_secs: u64,
    who: &str,
    on_text: Option<&mut (dyn FnMut(&str) -> bool + 'f)>,
    chunk: &dyn Fn(&Value) -> Result<String, String>,
    full: &dyn Fn(&str) -> Result<String, String>,
) -> Result<String, Fail> {
    let secs = if timeout_secs == 0 { SHORT_TIMEOUT_SECS } else { timeout_secs };
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_global(Some(Duration::from_secs(secs)))
        .build()
        .into();
    let mut req = agent.post(url).header("Content-Type", "application/json");
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let hide = |s: String| if secret.is_empty() { s } else { s.replace(secret, "***") };
    let net = |e: ureq::Error, what: &str| match e {
        ureq::Error::Timeout(_) => Fail::Timeout,
        e => Fail::Net(format!("{who} {what}: {}", hide(e.to_string()))),
    };
    let mut resp = req.send(body.to_string()).map_err(|e| net(e, "ulaşılamadı"))?;
    let status = resp.status().as_u16();
    let ok = (200..300).contains(&status);
    let Some(on_text) = on_text.filter(|_| ok) else {
        let text = resp.body_mut().read_to_string().map_err(|e| net(e, "yanıtı okunamadı"))?;
        if !ok {
            return Err(Fail::Http(status, text));
        }
        return full(&text).map_err(Fail::Other);
    };
    let reader = std::io::BufReader::new(resp.body_mut().as_reader());
    let mut text = String::new();
    for line in reader.lines() {
        let line = line.map_err(|e| {
            if e.kind() == std::io::ErrorKind::TimedOut || e.to_string().to_lowercase().contains("timeout") {
                Fail::Timeout
            } else {
                Fail::Net(format!("{who} yanıtı kesildi: {}", hide(e.to_string())))
            }
        })?;
        let Some(data) = line.strip_prefix("data:") else { continue };
        let Ok(v) = serde_json::from_str::<Value>(data.trim()) else { continue };
        let piece = chunk(&v).map_err(Fail::Other)?;
        if piece.is_empty() {
            continue;
        }
        text.push_str(&piece);
        if !on_text(text.trim_start()) {
            return Err(Fail::Other(CANCELLED.into()));
        }
    }
    if text.trim().is_empty() {
        return Err(Fail::Other(format!("{who} boş yanıt verdi")));
    }
    Ok(text.trim().to_string())
}

/// Common wording for HTTP errors.
fn http_error(who: &str, status: u16, msg: &str) -> String {
    match status {
        401 | 403 => "API anahtarı reddedildi".into(),
        404 => "Model bulunamadı, ayarlardan model adını kontrol et".into(),
        429 => format!("{who} kotası ya da hız sınırı doldu, biraz sonra tekrar dene"),
        _ if msg.is_empty() => format!("{who} hatası ({status})"),
        _ => format!("{who} hatası ({status}): {msg}"),
    }
}

fn timeout_text(who: &str, secs: u64) -> String {
    format!(
        "{who} {} sn içinde yanıt vermedi, biraz sonra tekrar dene.",
        if secs == 0 { SHORT_TIMEOUT_SECS } else { secs }
    )
}

/// Whether a failed request is worth sending once more (busy or slow).
fn retryable(f: &Fail) -> bool {
    matches!(f, Fail::Timeout | Fail::Http(500 | 502 | 503 | 504 | 529, _))
}

/// The final error message for a failure.
fn finish(who: &str, prompt: &Prompt, f: Fail, error_for: impl Fn(u16, &str) -> String) -> String {
    match f {
        Fail::Timeout => timeout_text(who, prompt.timeout_secs),
        Fail::Http(status, body) => error_for(status, &body),
        Fail::Net(e) | Fail::Other(e) => e,
    }
}

// ---------------------------------------------------------------- Claude

/// Anthropic's default; Sonnet and Haiku are faster and cheaper choices.
pub const CLAUDE_DEFAULT_MODEL: &str = "claude-opus-5-5";
pub const CLAUDE_API: &str = "https://api.anthropic.com/v1";
const ANTHROPIC_VERSION: &str = "2026-10-21";
/// Lets the API answer on another model when a safety check declines.
const FALLBACK_BETA: &str = "server-side-fallback-2026-07-01";

pub struct Claude {
    pub key: String,
    pub model: String,
    pub base: String,
}

impl Claude {
    pub fn new(key: &str, model: &str) -> Self {
        let model = model.trim();
        Self {
            key: key.trim().to_string(),
            model: if model.is_empty() { CLAUDE_DEFAULT_MODEL.into() } else { model.to_string() },
            base: CLAUDE_API.into(),
        }
    }

    pub fn url(&self) -> String {
        format!("{}/messages", self.base.trim_end_matches('/'))
    }

    /// Models that take the `fallbacks` parameter.
    fn has_fallbacks(model: &str) -> bool {
        ["claude-opus-5-5", "claude-opus-5", "claude-sonnet-5-5", "claude-fable-5"]
            .iter()
            .any(|m| model.starts_with(m))
    }

    pub fn headers(&self) -> Vec<(&'static str, String)> {
        let mut h =
            vec![("x-api-key", self.key.clone()), ("anthropic-version", ANTHROPIC_VERSION.to_string())];
        if Self::has_fallbacks(&self.model) {
            h.push(("anthropic-beta", FALLBACK_BETA.to_string()));
        }
        h
    }

    /// Sampling settings are not sent: current models reject them. Short
    /// tasks ask for little thinking, so answers come quickly.
    pub fn body(&self, prompt: &Prompt, stream: bool) -> Value {
        let mut body = json!({
            "model": self.model,
            "max_tokens": if stream { 16000 } else { 8000 },
            "messages": [{ "role": "user", "content": prompt.user }],
        });
        if !prompt.system.is_empty() {
            body["system"] = json!(prompt.system);
        }
        if stream {
            body["stream"] = json!(true);
        }
        if prompt.thinking.is_some() && !self.model.starts_with("claude-haiku-4") {
            body["output_config"] = json!({ "effort": "low" });
        }
        if Self::has_fallbacks(&self.model) {
            body["fallbacks"] = json!("default");
        }
        body
    }

    fn error_for(status: u16, body: &str) -> String {
        let v: Value = serde_json::from_str(body).unwrap_or(Value::Null);
        let kind = v["error"]["type"].as_str().unwrap_or("");
        let msg = v["error"]["message"].as_str().unwrap_or("");
        match (status, kind) {
            (_, "authentication_error") => "API anahtarı geçersiz".into(),
            (_, "overloaded_error") => "Claude şu an çok yoğun, biraz sonra tekrar dene".into(),
            _ => http_error("Claude", status, msg),
        }
    }

    /// The text of a whole (not streamed) answer.
    pub fn parse(status: u16, body: &str) -> Result<String, String> {
        if !(200..300).contains(&status) {
            return Err(Self::error_for(status, body));
        }
        let v: Value = serde_json::from_str(body).unwrap_or(Value::Null);
        if v["stop_reason"] == "refusal" {
            return Err("Claude bu isteği yanıtlamadı".into());
        }
        let text: String = v["content"]
            .as_array()
            .map(|blocks| {
                blocks.iter().filter(|b| b["type"] == "text").filter_map(|b| b["text"].as_str()).collect()
            })
            .unwrap_or_default();
        if text.trim().is_empty() {
            return Err("Claude boş yanıt verdi".into());
        }
        Ok(text.trim().to_string())
    }

    /// New text in one streamed event; thinking is left out.
    pub fn chunk(v: &Value) -> Result<String, String> {
        match v["type"].as_str() {
            Some("content_block_delta") if v["delta"]["type"] == "text_delta" => {
                Ok(v["delta"]["text"].as_str().unwrap_or("").to_string())
            }
            Some("message_delta") if v["delta"]["stop_reason"] == "refusal" => {
                Err("Claude bu isteği yanıtlamadı".into())
            }
            Some("error") => Err(Self::error_for(500, &v.to_string())),
            _ => Ok(String::new()),
        }
    }

    fn run(
        &self,
        prompt: &Prompt,
        mut on_text: Option<&mut dyn FnMut(&str) -> bool>,
    ) -> Result<String, String> {
        let headers = self.headers();
        let hs: Vec<(&str, &str)> = headers.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let body = self.body(prompt, on_text.is_some());
        let mut retried = false;
        loop {
            let r = post(
                &self.url(),
                &hs,
                &self.key,
                &body,
                prompt.timeout_secs,
                "Claude",
                on_text.as_deref_mut(),
                &Self::chunk,
                &|b| Self::parse(200, b),
            );
            match r {
                Ok(t) => return Ok(t),
                Err(f) if retryable(&f) && !retried => retried = true,
                Err(f) => return Err(finish("Claude", prompt, f, Self::error_for)),
            }
        }
    }
}

impl Llm for Claude {
    fn generate(&self, prompt: &Prompt) -> Result<String, String> {
        self.run(prompt, None)
    }

    fn stream(&self, prompt: &Prompt, on_text: &mut dyn FnMut(&str) -> bool) -> Result<String, String> {
        self.run(prompt, Some(on_text))
    }
}

// ---------------------------------------------------------------- OpenAI

/// For everyday work (Dec 2026); Astra is the stronger, slower one.
pub const OPENAI_DEFAULT_MODEL: &str = "gpt-6.2-sol";
pub const OPENAI_API: &str = "https://api.openai.com/v1";

pub struct OpenAi {
    pub key: String,
    pub model: String,
    pub base: String,
}

impl OpenAi {
    pub fn new(key: &str, model: &str) -> Self {
        let model = model.trim();
        Self {
            key: key.trim().to_string(),
            model: if model.is_empty() { OPENAI_DEFAULT_MODEL.into() } else { model.to_string() },
            base: OPENAI_API.into(),
        }
    }

    pub fn url(&self) -> String {
        format!("{}/chat/completions", self.base.trim_end_matches('/'))
    }

    /// `effort`: ask for little reasoning on short tasks; dropped again for
    /// models that do not take it. Temperature is left out: newer models
    /// accept only their default.
    pub fn body(&self, prompt: &Prompt, stream: bool, effort: bool) -> Value {
        let mut messages = Vec::new();
        if !prompt.system.is_empty() {
            messages.push(json!({ "role": "developer", "content": prompt.system }));
        }
        messages.push(json!({ "role": "user", "content": prompt.user }));
        let mut body = json!({ "model": self.model, "messages": messages });
        if stream {
            body["stream"] = json!(true);
        }
        if effort && prompt.thinking.is_some() {
            body["reasoning_effort"] = json!("low");
        }
        body
    }

    fn error_for(status: u16, body: &str) -> String {
        let v: Value = serde_json::from_str(body).unwrap_or(Value::Null);
        let code = v["error"]["code"].as_str().unwrap_or("");
        let msg = v["error"]["message"].as_str().unwrap_or("");
        match code {
            "invalid_api_key" => "API anahtarı geçersiz".into(),
            "insufficient_quota" => "OpenAI hesabında kredi kalmamış".into(),
            "model_not_found" => "Model bulunamadı, ayarlardan model adını kontrol et".into(),
            _ => http_error("ChatGPT", status, msg),
        }
    }

    pub fn parse(status: u16, body: &str) -> Result<String, String> {
        if !(200..300).contains(&status) {
            return Err(Self::error_for(status, body));
        }
        let v: Value = serde_json::from_str(body).unwrap_or(Value::Null);
        let msg = &v["choices"][0]["message"];
        if let Some(r) = msg["refusal"].as_str().filter(|r| !r.is_empty()) {
            return Err(format!("ChatGPT yanıtlamadı: {r}"));
        }
        let text = msg["content"].as_str().unwrap_or("");
        if text.trim().is_empty() {
            return Err("ChatGPT boş yanıt verdi".into());
        }
        Ok(text.trim().to_string())
    }

    pub fn chunk(v: &Value) -> Result<String, String> {
        if v["error"].is_object() {
            return Err(Self::error_for(500, &v.to_string()));
        }
        Ok(v["choices"][0]["delta"]["content"].as_str().unwrap_or("").to_string())
    }

    fn run(
        &self,
        prompt: &Prompt,
        mut on_text: Option<&mut dyn FnMut(&str) -> bool>,
    ) -> Result<String, String> {
        let auth = format!("Bearer {}", self.key);
        let hs = [("Authorization", auth.as_str())];
        let (mut effort, mut retried, streaming) = (true, false, on_text.is_some());
        loop {
            let body = self.body(prompt, streaming, effort);
            let r = post(
                &self.url(),
                &hs,
                &self.key,
                &body,
                prompt.timeout_secs,
                "ChatGPT",
                on_text.as_deref_mut(),
                &Self::chunk,
                &|b| Self::parse(200, b),
            );
            match r {
                Ok(t) => return Ok(t),
                // Models without reasoning settings: ask again without.
                Err(Fail::Http(400, b)) if effort && b.contains("reasoning_effort") => effort = false,
                Err(f) if retryable(&f) && !retried => retried = true,
                Err(f) => return Err(finish("ChatGPT", prompt, f, Self::error_for)),
            }
        }
    }
}

impl Llm for OpenAi {
    fn generate(&self, prompt: &Prompt) -> Result<String, String> {
        self.run(prompt, None)
    }

    fn stream(&self, prompt: &Prompt, on_text: &mut dyn FnMut(&str) -> bool) -> Result<String, String> {
        self.run(prompt, Some(on_text))
    }
}

/// The model for `p`.
pub fn make(p: Provider, key: &str, model: &str) -> std::sync::Arc<dyn Llm> {
    match p {
        Provider::Gemini => std::sync::Arc::new(crate::ai::Gemini::new(key, model)),
        Provider::Claude => std::sync::Arc::new(Claude::new(key, model)),
        Provider::OpenAi => std::sync::Arc::new(OpenAi::new(key, model)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Answers each connection with the next reply and records requests.
    fn serve(replies: Vec<(u16, String)>) -> (String, std::thread::JoinHandle<Vec<(String, String)>>) {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let h = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for (status, reply) in replies {
                let (stream, _) = listener.accept().unwrap();
                let mut r = BufReader::new(stream.try_clone().unwrap());
                let (mut head, mut len) = (String::new(), 0);
                loop {
                    let mut line = String::new();
                    r.read_line(&mut line).unwrap();
                    if line == "\r\n" || line.is_empty() {
                        break;
                    }
                    if let Some(v) = line.to_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap();
                    }
                    head.push_str(&line);
                }
                let mut body = vec![0; len];
                r.read_exact(&mut body).unwrap();
                seen.push((head, String::from_utf8(body).unwrap()));
                let mut s = stream;
                let _ = write!(
                    s,
                    "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                    reply.len()
                );
            }
            seen
        });
        (format!("http://{addr}/v1"), h)
    }

    #[test]
    fn provider_names_roundtrip() {
        for p in Provider::ALL {
            assert_eq!(Provider::parse(p.as_str()), p);
            assert!(!p.default_model().is_empty());
        }
        assert_eq!(serde_json::to_string(&Provider::OpenAi).unwrap(), "\"openai\"");
        assert_eq!(Provider::parse("başka"), Provider::Gemini);
    }

    #[test]
    fn claude_request_shape() {
        let c = Claude::new(" sk-ant-KEY ", "");
        assert_eq!(c.model, CLAUDE_DEFAULT_MODEL);
        assert_eq!(c.url(), "https://api.anthropic.com/v1/messages");
        assert!(!c.url().contains("KEY"));
        let h = c.headers();
        assert!(h.contains(&("x-api-key", "sk-ant-KEY".into())));
        assert!(h.contains(&("anthropic-version", ANTHROPIC_VERSION.into())));
        let b = c.body(&Prompt::new("sys", "merhaba", 0.7), true);
        assert_eq!(b["model"], CLAUDE_DEFAULT_MODEL);
        assert_eq!(b["system"], "sys");
        assert_eq!(b["messages"][0]["role"], "user");
        assert_eq!(b["messages"][0]["content"], "merhaba");
        assert_eq!(b["stream"], true);
        assert_eq!(b["output_config"]["effort"], "low");
        assert_eq!(b["fallbacks"], "default");
        assert!(b.get("temperature").is_none());
        let plain = Claude::new("k", "claude-haiku-5-5")
            .body(&Prompt { user: "x".into(), ..Default::default() }, false);
        assert!(
            plain.get("system").is_none()
                && plain.get("stream").is_none()
                && plain.get("fallbacks").is_none()
        );
    }

    #[test]
    fn claude_responses_and_errors() {
        let ok = r#"{"content":[{"type":"thinking","thinking":""},{"type":"text","text":" Selam "}],"stop_reason":"end_turn"}"#;
        assert_eq!(Claude::parse(200, ok).unwrap(), "Selam");
        assert!(Claude::parse(200, r#"{"content":[],"stop_reason":"refusal"}"#).is_err());
        let bad = r#"{"type":"error","error":{"type":"authentication_error","message":"invalid x-api-key"}}"#;
        assert_eq!(Claude::parse(401, bad).unwrap_err(), "API anahtarı geçersiz");
        assert!(Claude::parse(429, "{}").unwrap_err().contains("sınır"));
        let d: Value = serde_json::from_str(
            r#"{"type":"content_block_delta","delta":{"type":"text_delta","text":"ab"}}"#,
        )
        .unwrap();
        assert_eq!(Claude::chunk(&d).unwrap(), "ab");
        let t: Value = serde_json::from_str(
            r#"{"type":"content_block_delta","delta":{"type":"thinking_delta","thinking":"x"}}"#,
        )
        .unwrap();
        assert_eq!(Claude::chunk(&t).unwrap(), "");
    }

    #[test]
    fn claude_http_roundtrip_streams_and_hides_key() {
        let sse = "event: message_start\ndata: {\"type\":\"message_start\"}\n\n\
event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Mer\"}}\n\n\
data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"haba\"}}\n\n\
data: {\"type\":\"message_stop\"}\n\n"
            .to_string();
        let (base, server) = serve(vec![(503, "{}".into()), (200, sse)]);
        let mut c = Claude::new("SECRET", "claude-sonnet-5-5");
        c.base = base;
        let mut seen = Vec::new();
        let out = c.stream(&Prompt::new("", "selam", 0.0), &mut |t| {
            seen.push(t.to_string());
            true
        });
        assert_eq!(out.unwrap(), "Merhaba");
        assert_eq!(seen.last().unwrap(), "Merhaba");
        let reqs = server.join().unwrap();
        // Busy once, then the same request again.
        assert_eq!(reqs.len(), 2);
        let (head, body) = &reqs[1];
        assert!(head.starts_with("POST /v1/messages "));
        assert!(head.to_lowercase().contains("x-api-key: secret"));
        assert!(!head.lines().next().unwrap().contains("SECRET"));
        assert!(body.contains("\"stream\":true"));
    }

    #[test]
    fn openai_request_shape() {
        let o = OpenAi::new(" sk-KEY ", " ");
        assert_eq!(o.model, OPENAI_DEFAULT_MODEL);
        assert_eq!(o.url(), "https://api.openai.com/v1/chat/completions");
        let b = o.body(&Prompt::new("sys", "merhaba", 0.7), false, true);
        assert_eq!(b["messages"][0]["role"], "developer");
        assert_eq!(b["messages"][0]["content"], "sys");
        assert_eq!(b["messages"][1]["role"], "user");
        assert_eq!(b["reasoning_effort"], "low");
        assert!(b.get("temperature").is_none() && b.get("stream").is_none());
        assert!(o.body(&Prompt::new("", "x", 0.0), true, false).get("reasoning_effort").is_none());
    }

    #[test]
    fn openai_responses_and_errors() {
        let ok = r#"{"choices":[{"message":{"role":"assistant","content":" tamam "}}]}"#;
        assert_eq!(OpenAi::parse(200, ok).unwrap(), "tamam");
        let refused = r#"{"choices":[{"message":{"content":null,"refusal":"yapamam"}}]}"#;
        assert!(OpenAi::parse(200, refused).unwrap_err().contains("yapamam"));
        let bad = r#"{"error":{"message":"Incorrect API key provided: sk-...","type":"invalid_request_error","code":"invalid_api_key"}}"#;
        assert_eq!(OpenAi::parse(401, bad).unwrap_err(), "API anahtarı geçersiz");
        let d: Value = serde_json::from_str(r#"{"choices":[{"delta":{"content":"ab"}}]}"#).unwrap();
        assert_eq!(OpenAi::chunk(&d).unwrap(), "ab");
    }

    #[test]
    fn openai_drops_reasoning_effort_when_rejected() {
        let no = r#"{"error":{"message":"Unsupported parameter: 'reasoning_effort' is not supported with this model.","type":"invalid_request_error","code":"unsupported_parameter"}}"#;
        let ok = r#"{"choices":[{"message":{"content":"selam"}}]}"#;
        let (base, server) = serve(vec![(400, no.into()), (200, ok.into())]);
        let mut o = OpenAi::new("SECRET", "gpt-6-luna");
        o.base = base;
        assert_eq!(o.generate(&Prompt::new("", "x", 0.0)).unwrap(), "selam");
        let reqs = server.join().unwrap();
        assert!(reqs[0].1.contains("reasoning_effort"));
        assert!(!reqs[1].1.contains("reasoning_effort"));
        assert!(reqs[1].0.to_lowercase().contains("authorization: bearer secret"));
        assert!(reqs[1].0.starts_with("POST /v1/chat/completions "));
    }

    #[test]
    fn mem_keys_set_get_delete() {
        let k = MemKeys::default();
        assert_eq!(k.get(Provider::Claude).unwrap(), None);
        k.set(Provider::Claude, "a").unwrap();
        assert_eq!(k.get(Provider::Claude).unwrap().as_deref(), Some("a"));
        assert_eq!(k.get(Provider::OpenAi).unwrap(), None);
        k.set(Provider::Claude, "").unwrap();
        assert_eq!(k.get(Provider::Claude).unwrap(), None);
    }
}
