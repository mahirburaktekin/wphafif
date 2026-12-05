//! Sending files, stickers and polls, and fetching received stickers.

use std::path::Path;
use std::sync::Arc;

use whatsapp_rust::download::MediaType;
use whatsapp_rust::prelude::*;
use whatsapp_rust::UploadOptions;

use crate::backend::media_stem;
use crate::store::{self, Msg};
use crate::ui::Shared;

/// What kind of message a picked file becomes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileKind {
    Image,
    Video,
    Audio,
    Document,
    Sticker,
}

impl FileKind {
    /// "media" picks image or video from the extension; "document" always
    /// sends as a file.
    pub fn detect(choice: &str, path: &Path) -> FileKind {
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
        match choice {
            "sticker-file" => FileKind::Sticker,
            "audio" => FileKind::Audio,
            "media" if matches!(ext.as_str(), "mp4" | "mov" | "m4v" | "3gp" | "mkv" | "webm") => FileKind::Video,
            "media" => FileKind::Image,
            _ => FileKind::Document,
        }
    }

    fn label(self) -> &'static str {
        match self {
            FileKind::Image => "📷 Fotoğraf",
            FileKind::Video => "🎥 Video",
            FileKind::Audio => "🎵 Ses",
            FileKind::Document => "📄",
            FileKind::Sticker => "Çıkartma",
        }
    }

    fn media_name(self) -> &'static str {
        match self {
            FileKind::Image => "image",
            FileKind::Video => "video",
            FileKind::Audio => "audio",
            FileKind::Document => "document",
            FileKind::Sticker => "sticker",
        }
    }
}

pub fn mime_for(path: &Path) -> &'static str {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "mp4" | "m4v" => "video/mp4",
        "mov" => "video/quicktime",
        "3gp" => "video/3gpp",
        "webm" => "video/webm",
        "mkv" => "video/x-matroska",
        "mp3" => "audio/mpeg",
        "ogg" | "opus" => "audio/ogg; codecs=opus",
        "m4a" | "aac" => "audio/mp4",
        "wav" => "audio/wav",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        "txt" => "text/plain",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "ppt" => "application/vnd.ms-powerpoint",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        _ => "application/octet-stream",
    }
}

/// Small JPEG preview (about 100 px wide), like WhatsApp puts in messages.
pub fn jpeg_thumbnail(bytes: &[u8]) -> Option<(Vec<u8>, u32, u32)> {
    let img = image::load_from_memory(bytes).ok()?;
    let (w, h) = (img.width(), img.height());
    let thumb = img.thumbnail(100, 100).to_rgb8();
    let mut out = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 70)
        .encode_image(&thumb)
        .ok()?;
    Some((out, w, h))
}

/// Turns any picture into a 512×512 WebP sticker, keeping the aspect ratio
/// on a transparent canvas.
pub fn make_sticker(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let img = image::load_from_memory(bytes).map_err(|e| format!("resim okunamadı: {e}"))?;
    let fit = img.resize(512, 512, image::imageops::FilterType::Lanczos3).to_rgba8();
    let mut canvas = image::RgbaImage::new(512, 512);
    let x = (512 - fit.width()) / 2;
    let y = (512 - fit.height()) / 2;
    image::imageops::overlay(&mut canvas, &fit, x as i64, y as i64);
    let mut out = Vec::new();
    image::codecs::webp::WebPEncoder::new_lossless(&mut out)
        .encode(canvas.as_raw(), 512, 512, image::ExtendedColorType::Rgba8)
        .map_err(|e| e.to_string())?;
    Ok(out)
}

fn local_id() -> String {
    format!("local-{}", chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default())
}

/// Adds our own message right away (as "sending") and returns its id.
fn add_pending(s: &Arc<Shared>, chat: &str, text: &str, media: &str, preview: Option<(&[u8], &str)>) -> String {
    let id = local_id();
    let mut has_thumb = false;
    if let Some((bytes, ext)) = preview {
        let dir = s.media_dir();
        let _ = std::fs::create_dir_all(&dir);
        has_thumb = std::fs::write(dir.join(format!("{}.{ext}", media_stem(&id))), bytes).is_ok();
    }
    s.data.lock().unwrap().add_msg(
        chat,
        Msg {
            id: id.clone(),
            from_me: true,
            sender: "Sen".into(),
            text: text.into(),
            ts: chrono::Utc::now().timestamp(),
            ack: store::ACK_PENDING,
            seen: true,
            media: media.into(),
            has_thumb,
            ..Default::default()
        },
    );
    s.changed();
    id
}

/// Moves the files saved under the temporary id to the id the server gave.
fn rename_media(s: &Shared, from: &str, to: &str) {
    let dir = s.media_dir();
    for ext in ["jpg", "webp", "pb"] {
        let a = dir.join(format!("{}.{ext}", media_stem(from)));
        if a.exists() {
            let _ = std::fs::rename(&a, dir.join(format!("{}.{ext}", media_stem(to))));
        }
    }
}

fn finish(s: &Arc<Shared>, chat: &str, local: &str, result: Result<String, String>, sent: Option<&wa::Message>) {
    {
        let mut data = s.data.lock().unwrap();
        match &result {
            Ok(server_id) => {
                data.confirm_sent(chat, local, server_id);
                if let Some(m) = data.msg_mut(chat, server_id)
                    && m.media == "sticker"
                {
                    let id = m.id.clone();
                    data.remember_sticker(&id);
                }
            }
            Err(e) => {
                log::warn!("send failed: {e}");
                data.mark_failed(chat, local);
            }
        }
    }
    if let Ok(server_id) = &result {
        rename_media(s, local, server_id);
        if let Some(m) = sent {
            let _ = std::fs::write(
                s.media_dir().join(format!("{}.pb", media_stem(server_id))),
                prost_encode(m),
            );
        }
    }
    s.changed();
}

fn prost_encode(m: &wa::Message) -> Vec<u8> {
    m.encode_to_vec()
}

macro_rules! fill_upload {
    ($m:expr, $up:expr, $mime:expr) => {{
        $m.url = Some($up.url.clone());
        $m.direct_path = Some($up.direct_path.clone());
        $m.media_key = Some($up.media_key.to_vec());
        $m.file_enc_sha256 = Some($up.file_enc_sha256.to_vec());
        $m.file_sha256 = Some($up.file_sha256.to_vec());
        $m.file_length = Some($up.file_length);
        $m.media_key_timestamp = Some($up.media_key_timestamp);
        $m.mimetype = Some($mime.to_string());
    }};
}

pub async fn send_file(s: Arc<Shared>, client: Arc<Client>, chat: String, path: std::path::PathBuf, choice: String) {
    let kind = FileKind::detect(&choice, &path);
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) => {
            s.toast(&format!("Dosya okunamadı: {e}"));
            return;
        }
    };
    if bytes.len() > 100 * 1024 * 1024 {
        s.toast("Dosya 100 MB'tan büyük");
        return;
    }
    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("dosya").to_string();
    let (bytes, mime) = if kind == FileKind::Sticker {
        match make_sticker(&bytes) {
            Ok(webp) => (webp, "image/webp"),
            Err(e) => {
                s.toast(&e);
                return;
            }
        }
    } else {
        (bytes, mime_for(&path))
    };
    let thumb = match kind {
        FileKind::Image => jpeg_thumbnail(&bytes),
        _ => None,
    };
    let text = match kind {
        FileKind::Document => format!("📄 {file_name}"),
        k => k.label().to_string(),
    };
    let preview = match kind {
        FileKind::Sticker => Some((bytes.as_slice(), "webp")),
        _ => thumb.as_ref().map(|t| (t.0.as_slice(), "jpg")),
    };
    let local = add_pending(&s, &chat, &text, kind.media_name(), preview);

    let media_type = match kind {
        FileKind::Image => MediaType::Image,
        FileKind::Video => MediaType::Video,
        FileKind::Audio => MediaType::Audio,
        FileKind::Document => MediaType::Document,
        FileKind::Sticker => MediaType::Sticker,
    };
    let upload = match client.upload(bytes, media_type, UploadOptions::default()).await {
        Ok(u) => u,
        Err(e) => {
            finish(&s, &chat, &local, Err(format!("yükleme: {e}")), None);
            s.toast("Dosya yüklenemedi");
            return;
        }
    };
    let mut msg = wa::Message::default();
    match kind {
        FileKind::Image => {
            let mut m = wa::message::ImageMessage::default();
            fill_upload!(m, upload, mime);
            if let Some((t, w, h)) = &thumb {
                m.jpeg_thumbnail = Some(t.clone());
                m.width = Some(*w);
                m.height = Some(*h);
            }
            msg.image_message = MessageField::some(m);
        }
        FileKind::Video => {
            let mut m = wa::message::VideoMessage::default();
            fill_upload!(m, upload, mime);
            msg.video_message = MessageField::some(m);
        }
        FileKind::Audio => {
            let mut m = wa::message::AudioMessage::default();
            fill_upload!(m, upload, mime);
            m.ptt = Some(false);
            msg.audio_message = MessageField::some(m);
        }
        FileKind::Document => {
            let mut m = wa::message::DocumentMessage::default();
            fill_upload!(m, upload, mime);
            m.file_name = Some(file_name.clone());
            m.title = Some(file_name.clone());
            msg.document_message = MessageField::some(m);
        }
        FileKind::Sticker => {
            let mut m = wa::message::StickerMessage::default();
            fill_upload!(m, upload, mime);
            m.width = Some(512);
            m.height = Some(512);
            msg.sticker_message = MessageField::some(m);
        }
    }
    let result = match chat.parse::<Jid>() {
        Ok(jid) => client.send_message(jid, msg.clone()).await.map(|r| r.message_id.to_string()).map_err(|e| e.to_string()),
        Err(e) => Err(e.to_string()),
    };
    finish(&s, &chat, &local, result, Some(&msg));
}

/// Sends a sticker we already have (received or sent before) again.
pub async fn send_sticker(s: Arc<Shared>, client: Arc<Client>, chat: String, from_id: String) {
    let dir = s.media_dir();
    let stem = media_stem(&from_id);
    let Ok(raw) = std::fs::read(dir.join(format!("{stem}.pb"))) else {
        s.toast("Çıkartma bulunamadı");
        return;
    };
    let Ok(old) = wa::Message::decode(&mut raw.as_slice()) else { return };
    let Some(sticker) = old.get_base_message().sticker_message.as_option().cloned() else { return };
    let mut sticker = sticker;
    sticker.context_info = MessageField::none();
    let webp = std::fs::read(dir.join(format!("{stem}.webp"))).ok();
    let local = add_pending(&s, &chat, "Çıkartma", "sticker", webp.as_deref().map(|w| (w, "webp")));
    let mut msg = wa::Message::default();
    msg.sticker_message = MessageField::some(sticker);
    let result = match chat.parse::<Jid>() {
        Ok(jid) => client.send_message(jid, msg.clone()).await.map(|r| r.message_id.to_string()).map_err(|e| e.to_string()),
        Err(e) => Err(e.to_string()),
    };
    finish(&s, &chat, &local, result, Some(&msg));
}

pub async fn send_poll(s: Arc<Shared>, client: Arc<Client>, chat: String, question: String, options: Vec<String>) {
    let local = add_pending(&s, &chat, &format!("📊 {question}"), "poll", None);
    let result = match chat.parse::<Jid>() {
        Ok(jid) => client
            .polls()
            .create(jid, &question, &options, 1)
            .await
            .map(|p| p.send_result().message_id.to_string())
            .map_err(|e| e.to_string()),
        Err(e) => Err(e.to_string()),
    };
    finish(&s, &chat, &local, result, None);
}

/// Downloads a received sticker so it can be shown and sent again.
pub async fn fetch_sticker(s: Arc<Shared>, client: Arc<Client>, chat: String, id: String) {
    let dir = s.media_dir();
    let stem = media_stem(&id);
    let webp = dir.join(format!("{stem}.webp"));
    if webp.exists() {
        return;
    }
    let Ok(raw) = std::fs::read(dir.join(format!("{stem}.pb"))) else { return };
    let Ok(msg) = wa::Message::decode(&mut raw.as_slice()) else { return };
    let Some(st) = msg.get_base_message().sticker_message.as_option() else { return };
    if st.is_lottie == Some(true) {
        return;
    }
    match client.download(st, Default::default()).await {
        Ok(bytes) => {
            if std::fs::write(&webp, bytes).is_ok() {
                let mut data = s.data.lock().unwrap();
                if let Some(m) = data.msg_mut(&chat, &id) {
                    m.has_thumb = true;
                }
                data.remember_sticker(&id);
                drop(data);
                s.changed();
            }
        }
        Err(e) => log::debug!("sticker download failed: {e}"),
    }
}

/// Stickers of a chat that are not on disk yet, newest first.
pub fn missing_stickers(s: &Shared, chat: &str, limit: usize) -> Vec<String> {
    let dir = s.media_dir();
    let data = s.data.lock().unwrap();
    let Some(c) = data.chats.get(chat) else { return Vec::new() };
    c.msgs
        .iter()
        .rev()
        .filter(|m| m.media == "sticker" && !m.deleted)
        .filter(|m| !dir.join(format!("{}.webp", media_stem(&m.id))).exists())
        .take(limit)
        .map(|m| m.id.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_follow_choice_and_extension() {
        assert_eq!(FileKind::detect("media", Path::new("a.JPG")), FileKind::Image);
        assert_eq!(FileKind::detect("media", Path::new("a.mp4")), FileKind::Video);
        assert_eq!(FileKind::detect("document", Path::new("a.jpg")), FileKind::Document);
        assert_eq!(FileKind::detect("audio", Path::new("a.mp3")), FileKind::Audio);
        assert_eq!(FileKind::detect("sticker-file", Path::new("a.png")), FileKind::Sticker);
    }

    #[test]
    fn mime_types() {
        assert_eq!(mime_for(Path::new("x.pdf")), "application/pdf");
        assert_eq!(mime_for(Path::new("x.jpeg")), "image/jpeg");
        assert_eq!(mime_for(Path::new("x.unknown")), "application/octet-stream");
    }

    fn png(w: u32, h: u32) -> Vec<u8> {
        let img = image::RgbaImage::from_pixel(w, h, image::Rgba([200, 30, 30, 255]));
        let mut out = std::io::Cursor::new(Vec::new());
        img.write_to(&mut out, image::ImageFormat::Png).unwrap();
        out.into_inner()
    }

    #[test]
    fn sticker_is_512_webp() {
        let webp = make_sticker(&png(300, 150)).unwrap();
        let back = image::load_from_memory(&webp).unwrap();
        assert_eq!((back.width(), back.height()), (512, 512));
        assert_eq!(image::guess_format(&webp).unwrap(), image::ImageFormat::WebP);
        // Padding stays transparent.
        assert_eq!(back.to_rgba8().get_pixel(0, 0)[3], 0);
    }

    #[test]
    fn thumbnail_is_small_jpeg() {
        let (jpg, w, h) = jpeg_thumbnail(&png(800, 400)).unwrap();
        assert_eq!((w, h), (800, 400));
        let t = image::load_from_memory(&jpg).unwrap();
        assert!(t.width() <= 100 && t.height() <= 100);
    }

    #[test]
    fn bad_image_is_an_error() {
        assert!(make_sticker(b"not an image").is_err());
        assert!(jpeg_thumbnail(b"nope").is_none());
    }
}
