//! Exporting a chat (issue #17): its whole history as WhatsApp-style text,
//! an HTML page or JSON; with media, everything goes into one `.zip` with
//! the files next to the chat, and media not on this computer is noted.
//!
//! The history comes from the database (not only the messages in memory),
//! with what memory holds on top, as that may not be written yet. Rendering
//! is plain functions over [`Line`]s, so tests need no window.

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{Local, TimeZone};
use serde_json::{Value, json};
use slint::ComponentHandle;

use crate::store::Msg;
use crate::ui::Shared;
use crate::{AppWindow, ExportState};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Txt,
    Html,
    Json,
}

impl Format {
    pub fn parse(s: &str) -> Self {
        match s {
            "html" => Format::Html,
            "json" => Format::Json,
            _ => Format::Txt,
        }
    }

    fn ext(self) -> &'static str {
        match self {
            Format::Txt => "txt",
            Format::Html => "html",
            Format::Json => "json",
        }
    }
}

/// Where a message's file stands in the export.
#[derive(Clone, Debug, PartialEq)]
pub enum File {
    /// Not a media message.
    None,
    /// Media left out on purpose.
    Omitted,
    /// In the zip under this name.
    Attached(String),
    /// Wanted, but never downloaded to this computer.
    Missing(String),
}

/// One message ready to write: the message, who sent it, its file.
pub struct Line {
    pub msg: Msg,
    pub sender: String,
    pub file: File,
    /// The file on disk, for `File::Attached`.
    pub path: Option<PathBuf>,
}

/// Messages that carry a file of their own.
pub fn has_file(m: &Msg) -> bool {
    !m.deleted && matches!(m.media.as_str(), "image" | "video" | "audio" | "document" | "sticker")
}

/// Name of a message's file in the export, unique by message id:
/// "IMG-20261206-3EB0ABC.jpg", documents keep their own name after it.
pub fn file_name(m: &Msg) -> String {
    let stem = crate::backend::media_stem(&m.id);
    let ext = crate::media::extension(&m.mime, &m.file_name, &m.media);
    let day = Local.timestamp_opt(m.ts, 0).single().map(|d| d.format("%Y%m%d").to_string()).unwrap_or_default();
    let kind = match m.media.as_str() {
        "image" => "IMG",
        "video" => "VID",
        "audio" if m.voice => "PTT",
        "audio" => "AUD",
        "sticker" => "STK",
        _ => "DOC",
    };
    if m.media == "document" && !m.file_name.trim().is_empty() {
        return format!("{kind}-{day}-{stem}-{}", safe_name(m.file_name.trim()));
    }
    format!("{kind}-{day}-{stem}.{ext}")
}

/// `name` without characters file systems refuse.
pub fn safe_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| if matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || c.is_control() { '_' } else { c })
        .collect();
    let cleaned = cleaned.trim().trim_matches('.').to_string();
    if cleaned.is_empty() { "sohbet".into() } else { cleaned }
}

/// The whole history of `chat`, oldest first: the database, then what
/// memory holds on top of it (newer state wins).
pub fn history(s: &Shared, chat: &str) -> Vec<Msg> {
    // Pending removals (deleted for me) reach the disk first.
    s.write_cache();
    let mut msgs = {
        let db = s.db.lock().unwrap();
        db.as_ref().and_then(|db| db.all(chat).map_err(|e| log::warn!("export: reading history failed: {e}")).ok())
    }
    .unwrap_or_default();
    let data = s.data.lock().unwrap();
    if let Some(c) = data.chats.get(chat) {
        let at: HashMap<String, usize> = msgs.iter().enumerate().map(|(i, m)| (m.id.clone(), i)).collect();
        for m in &c.msgs {
            match at.get(&m.id) {
                Some(&i) => msgs[i] = m.clone(),
                None => msgs.push(m.clone()),
            }
        }
    }
    msgs.sort_by_key(|m| m.ts);
    msgs
}

/// Pairs each message with its sender and file.
pub fn lines(data: &crate::store::Data, msgs: Vec<Msg>, media: bool, media_dir: &Path) -> Vec<Line> {
    msgs.into_iter()
        .map(|m| {
            let sender = data.sender_name(&m).to_string();
            let (file, path) = if !has_file(&m) {
                (File::None, None)
            } else if !media {
                (File::Omitted, None)
            } else {
                match crate::media::downloaded(media_dir, &m) {
                    Some(p) => (File::Attached(file_name(&m)), Some(p)),
                    None => (File::Missing(file_name(&m)), None),
                }
            };
            Line { msg: m, sender, file, path }
        })
        .collect()
}

/// The text of a message without the "📷 Fotoğraf" label its media adds.
fn body(m: &Msg) -> String {
    if m.deleted {
        return "Bu mesaj silindi".into();
    }
    let (label, text) = crate::ui::media_text(&m.media, &m.text);
    match m.media.as_str() {
        "document" if text.is_empty() => label.to_string(),
        "audio" | "sticker" if has_file(m) => String::new(),
        _ => text.to_string(),
    }
}

/// What stands for a file in the text: the WhatsApp phrases.
fn file_note(file: &File) -> Option<String> {
    match file {
        File::None => None,
        File::Omitted => Some("<Medya dahil edilmedi>".into()),
        File::Attached(name) => Some(format!("{name} (dosya ekli)")),
        File::Missing(name) => Some(format!("{name} (indirilmemiş)")),
    }
}

fn time(ts: i64, format: &str) -> String {
    Local.timestamp_opt(ts, 0).single().map(|d| d.format(format).to_string()).unwrap_or_default()
}

/// WhatsApp's own export format: "06.12.2026 12:04 - Ayşe: Selam".
pub fn render_txt(lines: &[Line]) -> String {
    let mut out = String::new();
    for l in lines {
        let mut text = String::new();
        if let Some(note) = file_note(&l.file) {
            text.push_str(&note);
        }
        let b = body(&l.msg);
        if !b.is_empty() {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&b);
        }
        if l.msg.edited && !l.msg.deleted {
            text.push_str(" <Bu mesaj düzenlendi>");
        }
        out.push_str(&format!("{} - {}: {}\n", time(l.msg.ts, "%d.%m.%Y %H:%M"), l.sender, text));
    }
    out
}

fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

/// A page that reads like the chat: day headings, bubbles, own messages on
/// the right; attached pictures, videos and sounds play in the browser.
pub fn render_html(title: &str, lines: &[Line]) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "<!DOCTYPE html>\n<html lang=\"tr\">\n<head>\n<meta charset=\"utf-8\">\n<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n<title>{}</title>\n<style>\n{}\n</style>\n</head>\n<body>\n<h1>{}</h1>\n",
        escape(title),
        "body{margin:0 auto;max-width:760px;padding:16px;background:#0b1433;color:#fff;font:15px/1.4 system-ui,sans-serif}\
h1{font-size:20px}.day{text-align:center;color:#ffffffa8;font-size:12px;margin:18px 0 8px}\
.m{max-width:75%;margin:4px 0;padding:8px 12px;border-radius:14px;background:#ffffff24;white-space:pre-wrap;word-wrap:break-word}\
.me{margin-left:auto;background:#3d5fb5}.s{color:#a9c2ff;font-size:12px;font-weight:600}\
.t{color:#ffffffa8;font-size:11px;text-align:right}.n{color:#ffffffa8;font-style:italic}\
.q{border-left:3px solid #6e9bff;padding-left:8px;color:#ffffffc0;font-size:13px;margin-bottom:4px}\
img,video{max-width:100%;border-radius:10px;display:block}audio{width:100%}a{color:#8fd3ff}",
        escape(title)
    ));
    let mut day = String::new();
    for l in lines {
        let m = &l.msg;
        let d = time(m.ts, "%d.%m.%Y");
        if d != day {
            out.push_str(&format!("<div class=\"day\">{}</div>\n", escape(&d)));
            day = d;
        }
        out.push_str(&format!("<div class=\"m{}\">", if m.from_me { " me" } else { "" }));
        if !m.from_me {
            out.push_str(&format!("<div class=\"s\">{}</div>", escape(&l.sender)));
        }
        if let Some(q) = m.quote.as_ref().filter(|_| !m.deleted) {
            out.push_str(&format!("<div class=\"q\">{}: {}</div>", escape(&q.sender), escape(&q.text)));
        }
        match &l.file {
            File::Attached(name) => {
                let src = escape(name);
                out.push_str(&match m.media.as_str() {
                    "image" | "sticker" => format!("<img src=\"{src}\" alt=\"{src}\" loading=\"lazy\">"),
                    "video" => format!("<video src=\"{src}\" controls preload=\"metadata\"></video>"),
                    "audio" => format!("<audio src=\"{src}\" controls preload=\"none\"></audio>"),
                    _ => format!("<a href=\"{src}\">📄 {src}</a>"),
                });
            }
            other => {
                if let Some(note) = file_note(other) {
                    out.push_str(&format!("<div class=\"n\">{}</div>", escape(&note)));
                }
            }
        }
        let b = body(m);
        if !b.is_empty() {
            let class = if m.deleted { " class=\"n\"" } else { "" };
            out.push_str(&format!("<div{class}>{}</div>", escape(&b)));
        }
        let edited = if m.edited && !m.deleted { "düzenlendi · " } else { "" };
        out.push_str(&format!("<div class=\"t\">{edited}{}</div></div>\n", time(m.ts, "%H:%M")));
    }
    out.push_str("</body>\n</html>\n");
    out
}

/// Every message with its details, for other programs.
pub fn render_json(chat_id: &str, chat_name: &str, lines: &[Line]) -> String {
    let messages: Vec<Value> = lines
        .iter()
        .map(|l| {
            let m = &l.msg;
            let (file, missing) = match &l.file {
                File::Attached(n) => (Some(n.as_str()), false),
                File::Missing(n) => (Some(n.as_str()), true),
                _ => (None, false),
            };
            json!({
                "id": m.id,
                "time": Local.timestamp_opt(m.ts, 0).single().map(|d| d.to_rfc3339()),
                "ts": m.ts,
                "from_me": m.from_me,
                "sender": l.sender,
                "text": body(m),
                "media": if m.media.is_empty() { None } else { Some(m.media.as_str()) },
                "file": file,
                "file_missing": missing,
                "deleted": m.deleted,
                "edited": m.edited,
                "forwarded": m.forwarded > 0,
                "quote": m.quote.as_ref().map(|q| json!({ "id": q.id, "sender": q.sender, "text": q.text })),
                "reactions": m.reactions.iter().map(|r| json!({ "by": r.by, "emoji": r.emoji })).collect::<Vec<_>>(),
            })
        })
        .collect();
    let doc = json!({
        "chat": { "id": chat_id, "name": chat_name },
        "exported_at": Local::now().to_rfc3339(),
        "count": lines.len(),
        "messages": messages,
    });
    serde_json::to_string_pretty(&doc).unwrap_or_default()
}

/// File name offered in the save dialog.
pub fn default_name(chat_name: &str, format: Format, zip: bool) -> String {
    format!("WhatsApp Sohbeti - {}.{}", safe_name(chat_name), if zip { "zip" } else { format.ext() })
}

/// Writes the export to `path`: the chat file alone, or a zip with the
/// chat file and every attached media file next to it. Returns how many
/// files went into the zip.
pub fn write(path: &Path, chat_id: &str, chat_name: &str, format: Format, lines: &[Line]) -> Result<usize, String> {
    let text = match format {
        Format::Txt => render_txt(lines),
        Format::Html => render_html(chat_name, lines),
        Format::Json => render_json(chat_id, chat_name, lines),
    };
    let attached: Vec<(&str, &Path)> = lines
        .iter()
        .filter_map(|l| match (&l.file, &l.path) {
            (File::Attached(n), Some(p)) => Some((n.as_str(), p.as_path())),
            _ => None,
        })
        .collect();
    let zip = lines.iter().any(|l| !matches!(l.file, File::None | File::Omitted));
    let tmp = path.with_extension("part");
    let result = (|| -> Result<usize, String> {
        let out = std::fs::File::create(&tmp).map_err(|e| e.to_string())?;
        if !zip {
            let mut out = std::io::BufWriter::new(out);
            out.write_all(text.as_bytes()).map_err(|e| e.to_string())?;
            out.flush().map_err(|e| e.to_string())?;
            return Ok(0);
        }
        let mut z = zip::ZipWriter::new(std::io::BufWriter::new(out));
        let deflate = zip::write::SimpleFileOptions::default();
        // Pictures and videos are compressed already.
        let stored = deflate.compression_method(zip::CompressionMethod::Stored).large_file(true);
        z.start_file(default_name(chat_name, format, false), deflate).map_err(|e| e.to_string())?;
        z.write_all(text.as_bytes()).map_err(|e| e.to_string())?;
        for (name, src) in &attached {
            let mut f = std::fs::File::open(src).map_err(|e| format!("{name}: {e}"))?;
            z.start_file(*name, stored).map_err(|e| e.to_string())?;
            std::io::copy(&mut f, &mut z).map_err(|e| e.to_string())?;
        }
        z.finish().map_err(|e| e.to_string())?.flush().map_err(|e| e.to_string())?;
        Ok(attached.len())
    })();
    match result {
        Ok(n) => {
            std::fs::rename(&tmp, path).map_err(|e| e.to_string())?;
            Ok(n)
        }
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(e)
        }
    }
}

/// Opens the dialog for `chat`.
pub fn open(app: &AppWindow, s: &Arc<Shared>, chat: &str) {
    let msgs = history(s, chat);
    let media_dir = s.media_dir();
    let total = msgs.iter().filter(|m| has_file(m)).count();
    let local = msgs.iter().filter(|m| has_file(m) && crate::media::downloaded(&media_dir, m).is_some()).count();
    let name = s.data.lock().unwrap().chats.get(chat).map(|c| c.display_name()).unwrap_or_default();
    EXPORTING.with_borrow_mut(|c| *c = chat.to_string());
    let g = app.global::<ExportState>();
    g.set_chat_name(name.into());
    g.set_count(msgs.len() as i32);
    g.set_media_total(total as i32);
    g.set_media_local(local as i32);
    g.set_media(false);
    g.set_busy(false);
    g.set_open(true);
}

thread_local! {
    static EXPORTING: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
}

/// Asks where to save. `HAFIF_SAVE` names the file instead, for demos;
/// tests never open a dialog.
fn pick_target(name: &str) -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("HAFIF_SAVE") {
        return Some(PathBuf::from(path));
    }
    if cfg!(test) {
        return None;
    }
    let ext = Path::new(name).extension().and_then(|e| e.to_str()).unwrap_or("txt").to_string();
    rfd::FileDialog::new()
        .set_file_name(name)
        .add_filter(ext.to_uppercase(), &[ext.as_str()])
        .set_directory(dirs::document_dir().or_else(dirs::home_dir).unwrap_or_default())
        .save_file()
}

/// Asks for the target and writes the export in the background.
pub fn start(app: &AppWindow, s: &Arc<Shared>) {
    let chat = EXPORTING.with_borrow(|c| c.clone());
    if chat.is_empty() {
        return;
    }
    let g = app.global::<ExportState>();
    let format = Format::parse(&g.get_format());
    let media = g.get_media() && g.get_media_total() > 0;
    let name = g.get_chat_name().to_string();
    let Some(path) = pick_target(&default_name(&name, format, media)) else { return };
    g.set_busy(true);
    let s = s.clone();
    std::thread::spawn(move || {
        let r = export_to(&s, &chat, &name, format, media, &path);
        s.ui_do(move |app| {
            let g = app.global::<ExportState>();
            g.set_busy(false);
            match r {
                Ok(_) => {
                    g.set_open(false);
                    crate::ui::show_toast(&app, "Sohbet dışa aktarıldı");
                }
                Err(e) => crate::ui::show_toast(&app, &format!("Dışa aktarılamadı: {e}")),
            }
        });
    });
}

/// The whole export of `chat` into `path`; returns the number of media files.
pub fn export_to(s: &Shared, chat: &str, name: &str, format: Format, media: bool, path: &Path) -> Result<usize, String> {
    let msgs = history(s, chat);
    let lines = {
        let data = s.data.lock().unwrap();
        lines(&data, msgs, media, &s.media_dir())
    };
    let n = write(path, chat, name, format, &lines)?;
    log::info!("exported {} messages ({n} files)", lines.len());
    Ok(n)
}

pub fn install(app: &AppWindow, shared: &Arc<Shared>) {
    let (w, s) = (app.as_weak(), shared.clone());
    app.global::<ExportState>().on_export(move || {
        if let Some(app) = w.upgrade() {
            start(&app, &s);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{Data, Quote};

    fn msg(id: &str, me: bool, text: &str, ts: i64) -> Msg {
        Msg { id: id.into(), from_me: me, sender: "Ayşe".into(), text: text.into(), ts, ..Default::default() }
    }

    fn at(h: u32, m: u32) -> i64 {
        Local.with_ymd_and_hms(2026, 12, 6, h, m, 0).unwrap().timestamp()
    }

    fn photo(id: &str, text: &str, ts: i64) -> Msg {
        Msg { media: "image".into(), mime: "image/jpeg".into(), ..msg(id, false, text, ts) }
    }

    #[test]
    fn txt_reads_like_whatsapp() {
        let mut edited = msg("b", true, "Geliyorum", at(12, 5));
        edited.edited = true;
        let mut gone = msg("c", false, "x", at(12, 6));
        gone.deleted = true;
        let msgs = vec![msg("a", false, "Selam\nnasılsın", at(12, 4)), edited, gone, photo("p", "📷 Fotoğraf deniz", at(12, 7))];
        let lines = lines(&Data::default(), msgs, false, Path::new("/yok"));
        assert_eq!(
            render_txt(&lines),
            "06.12.2026 12:04 - Ayşe: Selam\nnasılsın\n\
             06.12.2026 12:05 - Sen: Geliyorum <Bu mesaj düzenlendi>\n\
             06.12.2026 12:06 - Ayşe: Bu mesaj silindi\n\
             06.12.2026 12:07 - Ayşe: <Medya dahil edilmedi>\ndeniz\n"
        );
    }

    #[test]
    fn media_is_attached_or_noted_as_not_downloaded() {
        let dir = std::env::temp_dir().join(format!("hafif-export-media-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let have = photo("3EB0HAVE", "📷 Fotoğraf", at(9, 0));
        std::fs::write(crate::media::file_path(&dir, &have), b"jpeg").unwrap();
        let lines = lines(&Data::default(), vec![have, photo("3EB0GONE", "📷 Fotoğraf", at(9, 1))], true, &dir);
        assert_eq!(lines[0].file, File::Attached("IMG-20261206-3EB0HAVE.jpg".into()));
        assert_eq!(lines[1].file, File::Missing("IMG-20261206-3EB0GONE.jpg".into()));
        let txt = render_txt(&lines);
        assert!(txt.contains("IMG-20261206-3EB0HAVE.jpg (dosya ekli)"));
        assert!(txt.contains("IMG-20261206-3EB0GONE.jpg (indirilmemiş)"));

        // The zip holds the chat and the one file that is on disk.
        let out = dir.join("out.zip");
        assert_eq!(write(&out, "c", "Ayşe", Format::Html, &lines).unwrap(), 1);
        let mut z = zip::ZipArchive::new(std::fs::File::open(&out).unwrap()).unwrap();
        let mut names: Vec<String> = z.file_names().map(|n| n.unwrap().to_string()).collect();
        names.sort();
        assert_eq!(names, ["IMG-20261206-3EB0HAVE.jpg", "WhatsApp Sohbeti - Ayşe.html"]);
        let mut pic = Vec::new();
        std::io::Read::read_to_end(&mut z.by_name("IMG-20261206-3EB0HAVE.jpg").unwrap(), &mut pic).unwrap();
        assert_eq!(pic, b"jpeg");
        let mut page = String::new();
        std::io::Read::read_to_string(&mut z.by_name("WhatsApp Sohbeti - Ayşe.html").unwrap(), &mut page).unwrap();
        assert!(page.contains("<img src=\"IMG-20261206-3EB0HAVE.jpg\""));
        assert!(page.contains("(indirilmemiş)"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn html_escapes_text_and_shows_quotes() {
        let mut m = msg("a", false, "<script>alert(1)</script> & \"x\"", at(10, 0));
        m.quote = Some(Quote { id: "q".into(), sender: "Mert".into(), text: "<b>".into() });
        let page = render_html("A <B>", &lines(&Data::default(), vec![m], false, Path::new("/yok")));
        assert!(page.contains("&lt;script&gt;alert(1)&lt;/script&gt; &amp; &quot;x&quot;"));
        assert!(page.contains("<title>A &lt;B&gt;</title>"));
        assert!(page.contains("Mert: &lt;b&gt;"));
        assert!(!page.contains("<script>"));
    }

    #[test]
    fn json_lists_every_message_with_details() {
        let mut doc = msg("d", false, "📄 rapor.pdf", at(11, 0));
        doc.media = "document".into();
        doc.file_name = "rapor.pdf".into();
        let lines = lines(&Data::default(), vec![msg("a", true, "Selam", at(10, 59)), doc], true, Path::new("/yok"));
        let v: Value = serde_json::from_str(&render_json("c@s.whatsapp.net", "Ayşe", &lines)).unwrap();
        assert_eq!(v["chat"]["name"], "Ayşe");
        assert_eq!(v["count"], 2);
        assert_eq!(v["messages"][0]["sender"], "Sen");
        assert_eq!(v["messages"][0]["text"], "Selam");
        assert_eq!(v["messages"][0]["media"], Value::Null);
        assert_eq!(v["messages"][1]["text"], "rapor.pdf");
        assert_eq!(v["messages"][1]["file"], "DOC-20261206-d-rapor.pdf");
        assert_eq!(v["messages"][1]["file_missing"], true);
    }

    #[test]
    fn names_are_safe_for_files() {
        assert_eq!(safe_name("a/b:c*?"), "a_b_c__");
        assert_eq!(safe_name(" .. "), "sohbet");
        assert_eq!(default_name("Halı saha", Format::Json, false), "WhatsApp Sohbeti - Halı saha.json");
        assert_eq!(default_name("Halı saha", Format::Json, true), "WhatsApp Sohbeti - Halı saha.zip");
    }
}
