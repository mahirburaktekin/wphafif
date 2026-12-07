//! Sending files, stickers and polls, fetching received stickers and
//! photos, and what message bubbles show of media.

use std::path::{Path, PathBuf};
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
    for ext in ["jpg", "webp", "pb", "preview.jpg"] {
        let a = dir.join(format!("{}.{ext}", media_stem(from)));
        if a.exists() {
            let _ = std::fs::rename(&a, dir.join(format!("{}.{ext}", media_stem(to))));
        }
    }
}

pub(crate) fn finish(s: &Arc<Shared>, chat: &str, local: &str, result: Result<String, String>, sent: Option<&wa::Message>) {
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

pub async fn send_file(
    s: Arc<Shared>,
    client: Arc<Client>,
    chat: String,
    path: std::path::PathBuf,
    choice: String,
    caption: String,
) {
    let caption = caption.trim().to_string();
    // View once: a photo or video the other side can open a single time.
    // We keep no preview of it either.
    let view_once = choice == "view-once";
    let kind = FileKind::detect(if view_once { "media" } else { &choice }, &path);
    if view_once && !matches!(kind, FileKind::Image | FileKind::Video) {
        s.toast("Tek seferlik olarak yalnızca fotoğraf ve video gönderilebilir");
        return;
    }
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
        _ if view_once => None,
        FileKind::Sticker => Some((bytes.as_slice(), "webp")),
        _ => thumb.as_ref().map(|t| (t.0.as_slice(), "jpg")),
    };
    let (text, media) = match kind {
        FileKind::Video if view_once => ("🎥 Tek seferlik video".to_string(), "view-once"),
        _ if view_once => ("📷 Tek seferlik fotoğraf".to_string(), "view-once"),
        _ => (text, kind.media_name()),
    };
    // The same line `backend::describe` makes of it when it comes back.
    let captioned = matches!(kind, FileKind::Image | FileKind::Video | FileKind::Document);
    let text = if captioned && !caption.is_empty() { format!("{text} {caption}") } else { text };
    let caption = captioned.then_some(caption).filter(|c| !c.is_empty());
    let local = add_pending(&s, &chat, &text, media, preview);
    if !view_once {
        // Details the bubble shows: size, name, the photo's shape.
        let photo = if kind == FileKind::Image { save_preview(&s.media_dir(), &local, &bytes) } else { None };
        let mut data = s.data.lock().unwrap();
        if let Some(m) = data.msg_mut(&chat, &local) {
            m.mime = mime.to_string();
            m.size = bytes.len() as u64;
            if kind == FileKind::Document || kind == FileKind::Audio {
                m.file_name = file_name.clone();
            }
            if let Some((w, h)) = photo.or(thumb.as_ref().map(|t| (t.1, t.2))) {
                (m.width, m.height) = (w, h);
            }
        }
        drop(data);
        s.changed();
    }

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
            if view_once {
                m.view_once = Some(true);
            }
            m.caption = caption.clone();
            msg.image_message = MessageField::some(m);
        }
        FileKind::Video => {
            let mut m = wa::message::VideoMessage::default();
            fill_upload!(m, upload, mime);
            if view_once {
                m.view_once = Some(true);
            }
            m.caption = caption.clone();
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
            m.caption = caption.clone();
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
        Ok(_) => crate::backend::send_to_chat(&s, &client, &chat, msg.clone()).await.map(|r| r.message_id.to_string()),
        Err(e) => Err(e.to_string()),
    };
    finish(&s, &chat, &local, result, if view_once { None } else { Some(&msg) });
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
        Ok(_) => crate::backend::send_to_chat(&s, &client, &chat, msg.clone()).await.map(|r| r.message_id.to_string()),
        Err(e) => Err(e.to_string()),
    };
    finish(&s, &chat, &local, result, Some(&msg));
}

pub async fn send_poll(s: Arc<Shared>, client: Arc<Client>, chat: String, question: String, options: Vec<String>) {
    let local = add_pending(&s, &chat, &format!("📊 {question}"), "poll", None);
    if let Some(m) = s.data.lock().unwrap().msg_mut(&chat, &local) {
        m.poll = Some(Box::new(store::Poll { options: options.clone(), selectable: 1, ..Default::default() }));
    }
    let result = match chat.parse::<Jid>() {
        Ok(jid) => client
            .polls()
            .create(jid, &question, &options, 1)
            .await
            .map(|p| {
                // Kept so votes can be read and cast later.
                if let Some(m) = s.data.lock().unwrap().msg_mut(&chat, &local)
                    && let Some(poll) = m.poll.as_mut()
                {
                    poll.secret = p.secret().as_bytes().to_vec();
                    poll.creator = p.creator().to_non_ad_string();
                }
                p.send_result().message_id.to_string()
            })
            .map_err(|e| e.to_string()),
        Err(e) => Err(e.to_string()),
    };
    finish(&s, &chat, &local, result, None);
}

/// vCard for a WhatsApp user, as WhatsApp itself writes it.
pub fn vcard(name: &str, jid: &str) -> String {
    let num = jid.split('@').next().unwrap_or("");
    let name = name.replace(['\n', '\r', ';'], " ");
    format!("BEGIN:VCARD\nVERSION:3.0\nN:;{name};;;\nFN:{name}\nitem1.TEL;waid={num}:+{num}\nitem1.X-ABLabel:Cep\nEND:VCARD")
}

/// The message for one or more contact cards.
pub fn contacts_message(people: &[(String, String)]) -> wa::Message {
    let cards: Vec<wa::message::ContactMessage> = people
        .iter()
        .map(|(jid, name)| {
            let mut c = wa::message::ContactMessage::default();
            c.display_name = Some(name.clone());
            c.vcard = Some(vcard(name, jid));
            c
        })
        .collect();
    let mut msg = wa::Message::default();
    if cards.len() == 1 {
        msg.contact_message = MessageField::some(cards.into_iter().next().unwrap());
    } else {
        let mut a = wa::message::ContactsArrayMessage::default();
        a.display_name = Some(format!("{} kişi", cards.len()));
        a.contacts = cards;
        msg.contacts_array_message = MessageField::some(a);
    }
    msg
}

/// Adds our own message for `msg` (text and card as a received one would
/// get) right away and returns its id.
pub fn add_pending_card(s: &Arc<Shared>, chat: &str, msg: &wa::Message) -> String {
    let local = add_pending(s, chat, &crate::backend::describe(msg).unwrap_or_default(), "", None);
    if let Some(m) = s.data.lock().unwrap().msg_mut(chat, &local) {
        m.card = crate::backend::card_of(msg).map(|c| Box::new(c.0));
    }
    s.changed();
    local
}

pub async fn send_contacts(s: Arc<Shared>, client: Arc<Client>, chat: String, people: Vec<(String, String)>) {
    if people.is_empty() {
        return;
    }
    let msg = contacts_message(&people);
    let local = add_pending_card(&s, &chat, &msg);
    let result = crate::backend::send_to_chat(&s, &client, &chat, msg.clone()).await.map(|r| r.message_id.to_string());
    finish(&s, &chat, &local, result, None);
}

/// Latitude and longitude from what the user typed: "41.03, 29.02", or a
/// map link (OpenStreetMap "mlat=…&mlon=…" or "#map=z/lat/lon", Google Maps
/// "@lat,lon" or "q=lat,lon").
pub fn parse_location(text: &str) -> Option<(f64, f64)> {
    let t = text.trim();
    let num = |s: &str| s.trim().parse::<f64>().ok();
    let valid = |la: f64, lo: f64| ((-90.0..=90.0).contains(&la) && (-180.0..=180.0).contains(&lo)).then_some((la, lo));
    let param = |key: &str| {
        t.split(['?', '&', '#']).find_map(|p| p.strip_prefix(key)).map(|v| v.split(['&', '#']).next().unwrap_or(""))
    };
    if let (Some(la), Some(lo)) = (param("mlat=").and_then(num), param("mlon=").and_then(num)) {
        return valid(la, lo);
    }
    if let Some(m) = param("map=") {
        let parts: Vec<&str> = m.split('/').collect();
        if parts.len() >= 3 {
            return valid(num(parts[1])?, num(parts[2])?);
        }
    }
    let pair = |s: &str| {
        let mut it = s.split(',');
        Some((num(it.next()?)?, num(it.next()?.split(['&', '/', 'z']).next()?)?))
    };
    if let Some(i) = t.find('@')
        && let Some((la, lo)) = pair(&t[i + 1..])
    {
        return valid(la, lo);
    }
    for key in ["q=", "query=", "ll="] {
        if let Some((la, lo)) = param(key).and_then(|v| pair(&v.replace("%2C", ","))) {
            return valid(la, lo);
        }
    }
    let (la, lo) = pair(&t.replace(';', ","))?;
    valid(la, lo)
}

pub async fn send_location(s: Arc<Shared>, client: Arc<Client>, chat: String, lat: f64, lon: f64, name: String) {
    let mut l = wa::message::LocationMessage::default();
    l.degrees_latitude = Some(lat);
    l.degrees_longitude = Some(lon);
    if !name.trim().is_empty() {
        l.name = Some(name.trim().to_string());
    }
    let mut msg = wa::Message::default();
    msg.location_message = MessageField::some(l);
    let local = add_pending_card(&s, &chat, &msg);
    let result = crate::backend::send_to_chat(&s, &client, &chat, msg.clone()).await.map(|r| r.message_id.to_string());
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
        // Lottie animations need a vector renderer; show the still picture
        // that comes with them instead.
        let still = st.png_thumbnail.as_deref().and_then(|p| make_sticker(p).ok());
        if let Some(w) = still
            && std::fs::write(&webp, w).is_ok()
        {
            let mut data = s.data.lock().unwrap();
            if let Some(m) = data.msg_mut(&chat, &id) {
                m.has_thumb = true;
            }
            drop(data);
            s.changed();
        }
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

/// Decodes standard or URL-safe base64 (padding optional).
pub fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0u32);
    for c in s.bytes().filter(|c| !c.is_ascii_whitespace() && *c != b'=') {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => return None,
        } as u32;
        acc = (acc << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

/// Id under which a favourite sticker is kept, from its file hash.
pub fn favorite_id(filehash: &str) -> String {
    let stem: String = filehash.chars().filter(|c| c.is_ascii_alphanumeric()).take(40).collect();
    format!("fav-{stem}")
}

/// A sticker message that can be sent again, built from the phone's
/// favourite-sticker entry.
pub fn sticker_from_favorite(filehash: &str, a: &wa::sync_action_value::StickerAction) -> wa::Message {
    let mut st = wa::message::StickerMessage::default();
    st.url = a.url.clone();
    st.direct_path = a.direct_path.clone();
    st.media_key = a.media_key.clone();
    st.file_enc_sha256 = a.file_enc_sha256.clone();
    st.file_sha256 = base64_decode(filehash).filter(|h| h.len() == 32);
    st.mimetype = a.mimetype.clone().or_else(|| Some("image/webp".into()));
    st.width = a.width;
    st.height = a.height;
    st.file_length = a.file_length;
    st.is_lottie = a.is_lottie;
    st.is_avatar = a.is_avatar_sticker;
    let mut msg = wa::Message::default();
    msg.sticker_message = MessageField::some(st);
    msg
}

/// A sticker was (un)favourited on the phone: keep its message and picture
/// so the picker shows it and can send it.
pub async fn favorite_sticker(
    s: Arc<Shared>,
    client: Arc<Client>,
    filehash: String,
    action: wa::sync_action_value::StickerAction,
) {
    let id = favorite_id(&filehash);
    if action.is_favorite != Some(true) {
        if s.data.lock().unwrap().set_favorite_sticker(&id, false) {
            s.changed();
        }
        return;
    }
    let dir = s.media_dir();
    let _ = std::fs::create_dir_all(&dir);
    let stem = media_stem(&id);
    let msg = sticker_from_favorite(&filehash, &action);
    let _ = std::fs::write(dir.join(format!("{stem}.pb")), prost_encode(&msg));
    let webp = dir.join(format!("{stem}.webp"));
    if !webp.exists() {
        if action.is_lottie == Some(true) {
            log::debug!("favourite sticker {id} is a Lottie animation, not shown");
            return;
        }
        let Some(st) = msg.sticker_message.as_option() else { return };
        match client.download(st, Default::default()).await {
            Ok(bytes) => {
                if std::fs::write(&webp, bytes).is_err() {
                    return;
                }
            }
            Err(e) => {
                log::debug!("favourite sticker download failed: {e}");
                return;
            }
        }
    }
    s.data.lock().unwrap().set_favorite_sticker(&id, true);
    s.changed();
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

/// Photos up to this size are fetched as soon as they arrive, and among the
/// latest messages of a chat when it is opened.
pub const AUTO_DOWNLOAD_BYTES: u64 = 6 * 1024 * 1024;
/// Largest side of the preview made from a downloaded photo.
const PREVIEW_SIDE: u32 = 720;
/// Latest messages of an opened chat whose photos are fetched.
pub const AUTO_DOWNLOAD_RECENT: usize = 40;

/// Screen-sized JPEG of a photo, shown in its bubble.
pub fn preview_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{}.preview.jpg", media_stem(id)))
}

/// Where a downloaded file of a message is kept.
pub fn file_path(dir: &Path, m: &Msg) -> PathBuf {
    dir.join(format!("{}.full.{}", media_stem(&m.id), extension(&m.mime, &m.file_name, &m.media)))
}

/// Bumped whenever an HD copy is linked, so cached bubble views look again.
pub static HD_LINKED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// File info of the HD copy of a photo or video (see `backend::attach_hd`).
pub fn hd_pb(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{}.hd.pb", media_stem(id)))
}

/// The message has an HD copy to fetch when it is opened.
pub fn has_hd(dir: &Path, m: &Msg) -> bool {
    !m.deleted && hd_pb(dir, &m.id).is_file()
}

/// Where the HD copy of a message is kept once fetched.
pub fn hd_path(dir: &Path, m: &Msg) -> PathBuf {
    dir.join(format!("{}.hd.{}", media_stem(&m.id), extension(&m.mime, &m.file_name, &m.media)))
}

/// The best file of a message to open, view or save: its HD copy when it has
/// one (None until that is fetched), else the normal file.
pub fn view_file(dir: &Path, m: &Msg) -> Option<PathBuf> {
    if has_hd(dir, m) {
        let p = hd_path(dir, m);
        return p.is_file().then_some(p);
    }
    downloaded(dir, m)
}

/// The message's file when it is on disk already.
pub fn downloaded(dir: &Path, m: &Msg) -> Option<PathBuf> {
    let legacy = (!m.file.is_empty()).then(|| PathBuf::from(&m.file));
    legacy.into_iter().chain([file_path(dir, m)]).find(|p| p.is_file())
}

/// File name extension for saving a file, from its name or mimetype.
pub fn extension(mime: &str, file_name: &str, kind: &str) -> String {
    if let Some(ext) = Path::new(file_name).extension().and_then(|e| e.to_str()).filter(|e| e.len() <= 8) {
        return ext.to_lowercase();
    }
    let base = mime.split(';').next().unwrap_or("").trim();
    let ext = match base {
        "image/jpeg" => "jpg",
        "image/png" => "png",
        "image/webp" => "webp",
        "image/gif" => "gif",
        "video/mp4" => "mp4",
        "video/quicktime" => "mov",
        "audio/ogg" => "ogg",
        "audio/mpeg" => "mp3",
        "audio/mp4" | "audio/aac" => "m4a",
        "application/pdf" => "pdf",
        "" => match kind {
            "image" => "jpg",
            "video" => "mp4",
            "audio" => "ogg",
            "sticker" => "webp",
            _ => "bin",
        },
        _ => base
            .rsplit('/')
            .next()
            .filter(|e| e.len() <= 5 && e.chars().all(|c| c.is_ascii_alphanumeric()))
            .unwrap_or("bin"),
    };
    ext.to_string()
}

/// A JPEG of the picture no larger than `side`, with the original size.
pub fn make_jpeg(bytes: &[u8], side: u32) -> Option<(Vec<u8>, u32, u32)> {
    let img = image::load_from_memory(bytes).ok()?;
    let (w, h) = (img.width(), img.height());
    let small = if w > side || h > side { img.thumbnail(side, side) } else { img };
    let mut out = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 82).encode_image(&small.to_rgb8()).ok()?;
    Some((out, w, h))
}

/// Writes the screen-sized preview of a photo. Returns its pixel size.
fn save_preview(dir: &Path, id: &str, bytes: &[u8]) -> Option<(u32, u32)> {
    let (jpeg, w, h) = make_jpeg(bytes, PREVIEW_SIDE)?;
    let _ = std::fs::create_dir_all(dir);
    std::fs::write(preview_path(dir, id), jpeg).ok()?;
    Some((w, h))
}

/// Whether the photo of `m` is fetched without a click.
pub fn wants_auto_download(dir: &Path, m: &Msg) -> bool {
    m.media == "image"
        && !m.deleted
        && !m.loading
        && m.size <= AUTO_DOWNLOAD_BYTES
        && !preview_path(dir, &m.id).is_file()
        && downloaded(dir, m).is_none()
        && dir.join(format!("{}.pb", media_stem(&m.id))).is_file()
}

/// Messages among the last `n` of `chat` whose photo is fetched by itself.
pub fn auto_downloads(s: &Shared, chat: &str, n: usize) -> Vec<String> {
    let dir = s.media_dir();
    let data = s.data.lock().unwrap();
    let Some(c) = data.chats.get(chat) else { return Vec::new() };
    c.msgs.iter().rev().take(n).filter(|m| wants_auto_download(&dir, m)).map(|m| m.id.clone()).collect()
}

/// Downloads the file of a received message into the media folder and, for
/// photos, makes the preview shown in the bubble. Returns the file.
pub async fn download(s: &Arc<Shared>, client: &Client, chat: &str, id: &str) -> Result<PathBuf, String> {
    download_as(s, client, chat, id, false).await
}

/// Fetches the HD copy of a photo or video, or its normal file when it has
/// none. The bubble keeps showing the normal one either way.
pub async fn download_best(s: &Arc<Shared>, client: &Client, chat: &str, id: &str) -> Result<PathBuf, String> {
    download_as(s, client, chat, id, true).await
}

async fn download_as(s: &Arc<Shared>, client: &Client, chat: &str, id: &str, best: bool) -> Result<PathBuf, String> {
    let dir = s.media_dir();
    let m = {
        let mut data = s.data.lock().unwrap();
        let m = data.msg_mut(chat, id).ok_or("mesaj yok")?;
        let hd = best && has_hd(&dir, m);
        let on_disk = if hd { view_file(&dir, m) } else { downloaded(&dir, m) };
        if let Some(path) = on_disk {
            return Ok(path);
        }
        if m.loading {
            return Err("zaten indiriliyor".into());
        }
        m.loading = true;
        m.clone()
    };
    s.changed();
    let hd = best && has_hd(&dir, &m);
    let result = fetch(&dir, client, &m, hd).await;
    {
        let mut data = s.data.lock().unwrap();
        if let Some(msg) = data.msg_mut(chat, id) {
            msg.loading = false;
            if let Ok((_, Some((w, h)))) = &result
                && msg.width == 0
                && !hd
            {
                msg.width = *w;
                msg.height = *h;
            }
        }
    }
    s.changed();
    result.map(|(path, _)| path)
}

async fn fetch(dir: &Path, client: &Client, m: &Msg, hd: bool) -> Result<(PathBuf, Option<(u32, u32)>), String> {
    let info = if hd { hd_pb(dir, &m.id) } else { dir.join(format!("{}.pb", media_stem(&m.id))) };
    let raw = std::fs::read(info).map_err(|_| "dosya bilgisi yok")?;
    let msg = wa::Message::decode(&mut raw.as_slice()).map_err(|e| e.to_string())?;
    let msg = msg.get_base_message();
    let bytes = if let Some(i) = msg.image_message.as_option() {
        client.download(i, Default::default()).await
    } else if let Some(v) = msg.video_message.as_option() {
        client.download(v, Default::default()).await
    } else if let Some(a) = msg.audio_message.as_option() {
        client.download(a, Default::default()).await
    } else if let Some(d) = msg.document_message.as_option() {
        client.download(d, Default::default()).await
    } else if let Some(st) = msg.sticker_message.as_option() {
        client.download(st, Default::default()).await
    } else {
        return Err("desteklenmeyen medya".into());
    };
    let bytes = bytes.map_err(|e| e.to_string())?;
    let path = if hd { hd_path(dir, m) } else { file_path(dir, m) };
    // The bubble's preview stays the normal-quality one.
    let (dir, id, is_image) = (dir.to_path_buf(), m.id.clone(), m.media == "image" && !hd);
    let (path2, size) = (path.clone(), bytes.len());
    let saved = tokio::task::spawn_blocking(move || {
        let _ = std::fs::create_dir_all(&dir);
        std::fs::write(&path2, &bytes).map_err(|e| e.to_string())?;
        Ok::<_, String>(if is_image { save_preview(&dir, &id, &bytes) } else { None })
    })
    .await
    .map_err(|e| e.to_string())??;
    log::debug!("downloaded {size} bytes to {}", path.display());
    Ok((path, saved))
}

/// What a message bubble shows of the media of a message.
#[derive(Clone, Debug, Default, PartialEq)]
#[allow(dead_code, reason = "for the message bubbles")]
pub struct MediaView {
    /// "image", "video", "audio", "voice", "document", "sticker", "poll", or
    /// "" for text and deleted messages.
    pub kind: String,
    /// The best picture on disk: the screen-sized preview of a photo, else
    /// the small thumbnail (or the sticker itself).
    pub picture: Option<PathBuf>,
    /// Width divided by height of the picture, to size the bubble before it
    /// loads; 1.0 when unknown, kept between 0.25 and 4.
    pub ratio: f32,
    /// The file is being downloaded.
    pub loading: bool,
    /// The file is on disk, so opening it needs no download.
    pub downloaded: bool,
    /// Sent in HD: the bubble shows an "HD" badge, opening fetches the HD copy.
    pub hd: bool,
    /// Documents and audio files: the file's name.
    pub file_label: String,
    /// Documents and audio files: type and size, like "PDF · 1,2 MB".
    pub file_info: String,
}

/// Everything a bubble needs to show the media of `m`, with the media folder
/// `dir` (`Shared::media_dir`).
#[allow(dead_code, reason = "for the message bubbles")]
pub fn media_view(dir: &Path, m: &Msg) -> MediaView {
    if m.deleted || m.media.is_empty() {
        return MediaView { ratio: 1.0, ..Default::default() };
    }
    let kind = if m.voice { "voice" } else { m.media.as_str() };
    let stem = media_stem(&m.id);
    let candidates = [
        (!m.preview.is_empty()).then(|| PathBuf::from(&m.preview)),
        Some(preview_path(dir, &m.id)),
        Some(dir.join(format!("{stem}.jpg"))),
        Some(dir.join(format!("{stem}.webp"))),
    ];
    let picture = match kind {
        "image" | "video" | "sticker" | "document" => candidates.into_iter().flatten().find(|p| p.is_file()),
        _ => None,
    };
    let ratio = match (m.width, m.height) {
        (w, h) if w > 0 && h > 0 => ratio_of(w, h),
        _ if kind == "sticker" => 1.0,
        _ => picture
            .as_deref()
            .and_then(|p| image::image_dimensions(p).ok())
            .map_or(1.0, |(w, h)| ratio_of(w, h)),
    };
    let (file_label, file_info) = match kind {
        "document" | "audio" => (file_label(m), file_info(m)),
        _ => (String::new(), String::new()),
    };
    MediaView {
        kind: kind.to_string(),
        picture,
        ratio,
        loading: m.loading,
        downloaded: downloaded(dir, m).is_some(),
        hd: matches!(kind, "image" | "video") && has_hd(dir, m),
        file_label,
        file_info,
    }
}

#[allow(dead_code, reason = "for the message bubbles")]
fn ratio_of(w: u32, h: u32) -> f32 {
    if w == 0 || h == 0 { 1.0 } else { (w as f32 / h as f32).clamp(0.25, 4.0) }
}

/// Name shown on a document or audio file.
#[allow(dead_code, reason = "for the message bubbles")]
pub fn file_label(m: &Msg) -> String {
    if !m.file_name.trim().is_empty() {
        return m.file_name.trim().to_string();
    }
    // Messages from before names were kept: "📄 rapor.pdf caption".
    let from_text = m.text.strip_prefix("📄 ").map(str::trim).filter(|t| !t.is_empty());
    match (m.media.as_str(), from_text) {
        ("document", Some(t)) => t.to_string(),
        ("document", None) => "Belge".into(),
        _ => "Ses".into(),
    }
}

/// "PDF · 1,2 MB": the file type and size, as far as known.
#[allow(dead_code, reason = "for the message bubbles")]
pub fn file_info(m: &Msg) -> String {
    let ext = Path::new(&m.file_name)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_string)
        .unwrap_or_else(|| {
            let base = m.mime.split(';').next().unwrap_or("").trim();
            match base {
                "" | "application/octet-stream" => String::new(),
                _ => extension(base, "", &m.media),
            }
        })
        .to_uppercase();
    let mut parts = Vec::new();
    if !ext.is_empty() && ext != "BIN" {
        parts.push(ext);
    }
    if m.seconds > 0 {
        parts.push(crate::voice::clock(m.seconds));
    }
    if m.size > 0 {
        parts.push(human_size(m.size));
    }
    parts.join(" · ")
}

/// Size in Turkish notation: "512 B", "34 KB", "1,2 MB", "2,5 GB".
#[allow(dead_code, reason = "for the message bubbles")]
pub fn human_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    let b = bytes as f64;
    let one_decimal = |v: f64, unit: &str| {
        let text = if v >= 100.0 { format!("{v:.0}") } else { format!("{v:.1}") };
        format!("{} {unit}", text.replace('.', ","))
    };
    if b < KB {
        format!("{bytes} B")
    } else if b < KB * KB {
        format!("{:.0} KB", b / KB)
    } else if b < KB * KB * KB {
        one_decimal(b / (KB * KB), "MB")
    } else {
        one_decimal(b / (KB * KB * KB), "GB")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contact_cards_round_trip() {
        let one = contacts_message(&[("905551234567@s.whatsapp.net".into(), "Mert Kaya".into())]);
        let (card, _) = crate::backend::card_of(&one).unwrap();
        assert_eq!((card.title.as_str(), card.body.as_str()), ("Mert Kaya", "+905551234567"));
        assert_eq!(card.jid, "905551234567@s.whatsapp.net");
        let two = contacts_message(&[("1@s.whatsapp.net".into(), "A".into()), ("2@s.whatsapp.net".into(), "B".into())]);
        assert_eq!(crate::backend::describe(&two).unwrap(), "👤 2 kişi");
        assert_eq!(crate::backend::card_of(&two).unwrap().0.more, 1);
    }

    #[test]
    fn locations_from_text_and_links() {
        assert_eq!(parse_location("41.037, 28.985"), Some((41.037, 28.985)));
        assert_eq!(parse_location(" -33.86;151.2 "), Some((-33.86, 151.2)));
        assert_eq!(parse_location("https://www.openstreetmap.org/?mlat=40.98&mlon=29.02#map=16/40.98/29.02"), Some((40.98, 29.02)));
        assert_eq!(parse_location("https://www.openstreetmap.org/#map=15/41.0082/28.9784"), Some((41.0082, 28.9784)));
        assert_eq!(parse_location("https://www.google.com/maps/@41.0082,28.9784,15z"), Some((41.0082, 28.9784)));
        assert_eq!(parse_location("https://maps.google.com/?q=41.01,28.97"), Some((41.01, 28.97)));
        assert_eq!(parse_location("95, 10"), None);
        assert_eq!(parse_location("Kadıköy"), None);
    }

    #[test]
    fn base64_both_alphabets() {
        assert_eq!(base64_decode("aGFmaWY=").unwrap(), b"hafif");
        assert_eq!(base64_decode("aGFmaWY").unwrap(), b"hafif");
        assert_eq!(base64_decode("-_8").unwrap(), base64_decode("+/8=").unwrap());
        assert!(base64_decode("a*b").is_none());
    }

    #[test]
    fn favourite_becomes_sendable_sticker() {
        let hash = "n4bQgYhMfWWaL+qgxVrQFaO/TxsrC4Is0V1sFbDwCgg=";
        let mut a = wa::sync_action_value::StickerAction::default();
        a.direct_path = Some("/v/t62/abc".into());
        a.media_key = Some(vec![1; 32]);
        a.file_enc_sha256 = Some(vec![2; 32]);
        a.width = Some(512);
        a.is_favorite = Some(true);
        let m = sticker_from_favorite(hash, &a);
        let st = m.sticker_message.as_option().unwrap();
        assert_eq!(st.direct_path.as_deref(), Some("/v/t62/abc"));
        assert_eq!(st.file_sha256.as_ref().unwrap().len(), 32);
        assert_eq!(st.mimetype.as_deref(), Some("image/webp"));
        let id = favorite_id(hash);
        assert!(id.starts_with("fav-n4bQ") && media_stem(&id).len() <= 64);
    }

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
    fn sizes_in_turkish() {
        assert_eq!(human_size(512), "512 B");
        assert_eq!(human_size(34 * 1024 + 100), "34 KB");
        assert_eq!(human_size(1_258_291), "1,2 MB");
        assert_eq!(human_size(150 * 1024 * 1024), "150 MB");
        assert_eq!(human_size(5 * 1024 * 1024 * 1024 / 2), "2,5 GB");
    }

    fn doc(name: &str, mime: &str, size: u64) -> Msg {
        Msg {
            id: "D1".into(),
            text: format!("📄 {name}"),
            media: "document".into(),
            file_name: name.into(),
            mime: mime.into(),
            size,
            ..Default::default()
        }
    }

    #[test]
    fn file_labels_and_info() {
        let d = doc("rapor.pdf", "application/pdf", 1_258_291);
        assert_eq!((file_label(&d), file_info(&d)), ("rapor.pdf".into(), "PDF · 1,2 MB".into()));
        let d = doc("", "application/pdf", 0);
        assert_eq!((file_label(&d), file_info(&d)), ("Belge".into(), "PDF".into()));
        // Cached before names were kept: the name is in the text.
        let mut d = doc("", "", 2048);
        d.text = "📄 notlar.txt".into();
        assert_eq!((file_label(&d), file_info(&d)), ("notlar.txt".into(), "2 KB".into()));
        let a = Msg { media: "audio".into(), mime: "audio/mpeg".into(), seconds: 65, size: 3 << 20, ..Default::default() };
        assert_eq!((file_label(&a), file_info(&a)), ("Ses".into(), "MP3 · 1:05 · 3,0 MB".into()));
    }

    #[test]
    fn extensions() {
        assert_eq!(extension("image/jpeg", "", "image"), "jpg");
        assert_eq!(extension("audio/ogg; codecs=opus", "", "audio"), "ogg");
        assert_eq!(extension("application/x-whatever", "Rapor.PDF", "document"), "pdf");
        assert_eq!(extension("application/vnd.something-very-long", "", "document"), "bin");
        assert_eq!(extension("", "", "video"), "mp4");
    }

    #[test]
    fn previews_are_small_jpegs() {
        let (jpeg, w, h) = make_jpeg(&png(1600, 900), 720).unwrap();
        assert_eq!((w, h), (1600, 900));
        let small = image::load_from_memory(&jpeg).unwrap();
        assert_eq!((small.width(), small.height()), (720, 405));
    }

    #[test]
    fn media_view_picks_picture_and_shape() {
        let dir = std::env::temp_dir().join(format!("hafif-media-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut m = Msg { id: "3EB0PIC".into(), media: "image".into(), size: 1000, ..Default::default() };

        // Nothing on disk yet.
        let v = media_view(&dir, &m);
        assert_eq!((v.kind.as_str(), v.picture.as_ref(), v.ratio, v.downloaded), ("image", None, 1.0, false));

        // Only the thumbnail: its shape is used.
        let (thumb, _, _) = make_jpeg(&png(200, 100), 100).unwrap();
        std::fs::write(dir.join("3EB0PIC.jpg"), thumb).unwrap();
        let v = media_view(&dir, &m);
        assert_eq!(v.picture, Some(dir.join("3EB0PIC.jpg")));
        assert_eq!(v.ratio, 2.0);
        assert!(!wants_auto_download(&dir, &m), "no message info saved to download with");
        std::fs::write(dir.join("3EB0PIC.pb"), b"").unwrap();
        assert!(wants_auto_download(&dir, &m));
        m.size = AUTO_DOWNLOAD_BYTES + 1;
        assert!(!wants_auto_download(&dir, &m), "too big to fetch unasked");

        // The preview wins, and the size WhatsApp sent decides the shape.
        save_preview(&dir, &m.id, &png(900, 1200)).unwrap();
        (m.width, m.height) = (900, 1200);
        m.loading = true;
        let v = media_view(&dir, &m);
        assert_eq!(v.picture, Some(preview_path(&dir, &m.id)));
        assert_eq!(v.ratio, 0.75);
        assert!(v.loading);

        // Voice notes, text and deleted messages show no picture.
        let voice = Msg { id: "V".into(), media: "audio".into(), voice: true, ..Default::default() };
        assert_eq!(media_view(&dir, &voice).kind, "voice");
        assert_eq!(media_view(&dir, &Msg::default()).kind, "");
        m.deleted = true;
        assert_eq!(media_view(&dir, &m), MediaView { ratio: 1.0, ..Default::default() });

        // Files of older versions are found where they were kept.
        let old = dir.join("old.pdf");
        std::fs::write(&old, b"%PDF").unwrap();
        let mut d = doc("old.pdf", "application/pdf", 4);
        assert_eq!(downloaded(&dir, &d), None);
        d.file = old.to_string_lossy().into_owned();
        assert_eq!(downloaded(&dir, &d), Some(old));
        assert!(media_view(&dir, &d).downloaded);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn bad_image_is_an_error() {
        assert!(make_sticker(b"not an image").is_err());
        assert!(jpeg_thumbnail(b"nope").is_none());
    }
}
