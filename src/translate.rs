//! Message translation.
//!
//! By default this uses Google Translate's free web endpoint (the one the
//! browser extension uses): no account and no key, but unofficial, so it may
//! rate-limit heavy use. With a DeepL API key (free plan: 500 000
//! characters a month) DeepL is used instead. The key is read from the
//! `HAFIF_DEEPL_KEY` environment variable or from `deepl-key.txt` in the
//! Hafif data folder.

use std::path::Path;
use std::time::Duration;

/// Language messages are translated into.
pub const TARGET: &str = "tr";

#[derive(Debug, PartialEq)]
pub struct Translation {
    pub text: String,
    /// Detected source language code, lower case ("en").
    pub from: String,
}

/// Whether a message is worth sending to a translator at all: it needs some
/// words, not only emoji, numbers or a link.
pub fn worth_translating(text: &str) -> bool {
    let words = text
        .split_whitespace()
        .filter(|w| !w.starts_with("http://") && !w.starts_with("https://") && !w.starts_with('@'))
        .filter(|w| w.chars().filter(|c| c.is_alphabetic()).count() >= 2)
        .count();
    words >= 1 && text.chars().count() <= 4000
}

pub fn deepl_key(data_dir: &Path) -> Option<String> {
    std::env::var("HAFIF_DEEPL_KEY")
        .ok()
        .or_else(|| std::fs::read_to_string(data_dir.join("deepl-key.txt")).ok())
        .map(|k| k.trim().to_string())
        .filter(|k| !k.is_empty())
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(15)))
        .build()
        .into()
}

/// Translates `text` into [`TARGET`]. Blocking; call it off the UI thread.
pub fn translate(text: &str, data_dir: &Path) -> Result<Translation, String> {
    match deepl_key(data_dir) {
        Some(key) => deepl(text, &key),
        None => google(text),
    }
}

fn google(text: &str) -> Result<Translation, String> {
    let body = agent()
        .get("https://translate.googleapis.com/translate_a/single")
        .query("client", "gtx")
        .query("sl", "auto")
        .query("tl", TARGET)
        .query("dt", "t")
        .query("q", text)
        .call()
        .map_err(|e| format!("Çeviri yapılamadı: {e}"))?
        .body_mut()
        .read_to_string()
        .map_err(|e| e.to_string())?;
    parse_google(&body)
}

/// `[[["Merhaba","Hello",…],…],null,"en",…]`
pub fn parse_google(body: &str) -> Result<Translation, String> {
    let v: serde_json::Value = serde_json::from_str(body).map_err(|_| "Çeviri yanıtı okunamadı")?;
    let parts = v.get(0).and_then(|p| p.as_array()).ok_or("Çeviri yanıtı boş")?;
    let text: String = parts.iter().filter_map(|p| p.get(0).and_then(|t| t.as_str())).collect();
    if text.is_empty() {
        return Err("Çeviri yanıtı boş".into());
    }
    let from = v.get(2).and_then(|l| l.as_str()).unwrap_or("").to_lowercase();
    Ok(Translation { text, from })
}

fn deepl(text: &str, key: &str) -> Result<Translation, String> {
    // Free-plan keys end in ":fx" and use their own host.
    let host = if key.ends_with(":fx") { "api-free.deepl.com" } else { "api.deepl.com" };
    let body = agent()
        .post(&format!("https://{host}/v2/translate"))
        .header("Authorization", &format!("DeepL-Auth-Key {key}"))
        .send_form([("text", text), ("target_lang", &TARGET.to_uppercase())])
        .map_err(|e| format!("DeepL çevirisi yapılamadı: {e}"))?
        .body_mut()
        .read_to_string()
        .map_err(|e| e.to_string())?;
    parse_deepl(&body)
}

/// `{"translations":[{"detected_source_language":"EN","text":"Merhaba"}]}`
pub fn parse_deepl(body: &str) -> Result<Translation, String> {
    let v: serde_json::Value = serde_json::from_str(body).map_err(|_| "Çeviri yanıtı okunamadı")?;
    let t = v.get("translations").and_then(|t| t.get(0)).ok_or("Çeviri yanıtı boş")?;
    Ok(Translation {
        text: t.get("text").and_then(|x| x.as_str()).unwrap_or_default().to_string(),
        from: t
            .get("detected_source_language")
            .and_then(|x| x.as_str())
            .unwrap_or_default()
            .to_lowercase(),
    })
}

/// Whether a translation adds anything: not when the message already was in
/// the target language, or came back unchanged.
pub fn useful(original: &str, t: &Translation) -> bool {
    let base = t.from.split('-').next().unwrap_or("");
    base != TARGET && !t.text.trim().is_empty() && t.text.trim() != original.trim()
}

/// Turkish name of a language code, for the "İngilizce'den çevrildi" label.
pub fn language_name(code: &str) -> &'static str {
    match code.split('-').next().unwrap_or("") {
        "en" => "İngilizce",
        "de" => "Almanca",
        "fr" => "Fransızca",
        "es" => "İspanyolca",
        "it" => "İtalyanca",
        "pt" => "Portekizce",
        "nl" => "Felemenkçe",
        "ru" => "Rusça",
        "uk" => "Ukraynaca",
        "ar" => "Arapça",
        "fa" => "Farsça",
        "az" => "Azerice",
        "ku" => "Kürtçe",
        "el" => "Yunanca",
        "bg" => "Bulgarca",
        "pl" => "Lehçe",
        "ro" => "Romence",
        "sv" => "İsveççe",
        "ja" => "Japonca",
        "ko" => "Korece",
        "zh" => "Çince",
        "hi" => "Hintçe",
        "id" => "Endonezce",
        _ => "",
    }
}

/// Label shown above a translation.
pub fn label(from: &str) -> String {
    match language_name(from) {
        "" => "Çeviri".into(),
        name => format!("{name} dilinden çevrildi"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn google_response() {
        let body = r#"[[["Merhaba, ","Hello, ",null,null,10],["nasılsın?","how are you?",null,null,10]],null,"en",null,null,null,1,[],[["en"],null,[1],["en"]]]"#;
        let t = parse_google(body).unwrap();
        assert_eq!(t, Translation { text: "Merhaba, nasılsın?".into(), from: "en".into() });
        assert!(parse_google("[]").is_err());
        assert!(parse_google("<html>").is_err());
    }

    #[test]
    fn deepl_response() {
        let t = parse_deepl(r#"{"translations":[{"detected_source_language":"DE","text":"Günaydın"}]}"#).unwrap();
        assert_eq!(t, Translation { text: "Günaydın".into(), from: "de".into() });
        assert!(parse_deepl("{}").is_err());
    }

    #[test]
    fn what_is_worth_translating() {
        assert!(worth_translating("See you tomorrow"));
        assert!(worth_translating("ok"));
        assert!(!worth_translating("😂😂"));
        assert!(!worth_translating("12:30"));
        assert!(!worth_translating("https://example.com/abc"));
        assert!(!worth_translating("  "));
    }

    #[test]
    fn usefulness_and_labels() {
        let tr = Translation { text: "Selam".into(), from: "tr".into() };
        assert!(!useful("Selam", &tr));
        let en = Translation { text: "Merhaba".into(), from: "en".into() };
        assert!(useful("Hello", &en));
        assert!(!useful("Merhaba", &Translation { text: "Merhaba".into(), from: "en".into() }));
        assert_eq!(label("en"), "İngilizce dilinden çevrildi");
        assert_eq!(label("xx"), "Çeviri");
    }

    #[test]
    fn deepl_key_from_file() {
        let dir = std::env::temp_dir().join(format!("hafif-dk-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        if std::env::var("HAFIF_DEEPL_KEY").is_err() {
            assert_eq!(deepl_key(&dir), None);
            std::fs::write(dir.join("deepl-key.txt"), " abc:fx \n").unwrap();
            assert_eq!(deepl_key(&dir).as_deref(), Some("abc:fx"));
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Real request; run with `cargo test -- --ignored` where the network
    /// allows it.
    #[test]
    #[ignore]
    fn live_google() {
        let t = google("Good morning, how are you?").unwrap();
        assert_eq!(t.from, "en");
        assert!(t.text.to_lowercase().contains("günaydın"), "{}", t.text);
    }
}
