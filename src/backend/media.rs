//! Photos, videos, files, voice messages and stickers: reading them from
//! messages, downloading them, and sending files.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use whatsapp_rust::UploadOptions;
use whatsapp_rust::download::{Downloadable, MediaType};
use whatsapp_rust::media::{AudioOptions, DocumentOptions, ImageOptions, VideoOptions};
use whatsapp_rust::prelude::*;

use crate::state::Shared;
use crate::store::{Media, MediaKind, Remote};

/// Largest side of the preview made from a downloaded photo.
const PREVIEW_SIDE: u32 = 720;
/// Largest side of the thumbnail sent along with a photo.
const THUMB_SIDE: u32 = 96;
/// Photos and stickers up to this size are fetched as soon as they arrive.
pub const AUTO_DOWNLOAD_BYTES: u64 = 6 * 1024 * 1024;

/// Media in a message (after `get_base_message`), with its caption. The
/// little preview that comes with the message is saved to `thumb_path`.
pub fn extract(base: &wa::Message, thumb_path: &Path) -> Option<(Media, String)> {
    let mut caption = String::new();
    let mut thumb_bytes: Option<&[u8]> = None;
    let media = if let Some(m) = base.image_message.as_option() {
        caption = m.caption.clone().unwrap_or_default();
        thumb_bytes = m.jpeg_thumbnail.as_deref();
        Media {
            kind: MediaKind::Image,
            mimetype: m.mimetype.clone().unwrap_or_else(|| "image/jpeg".into()),
            size: m.file_length.unwrap_or(0),
            width: m.width.unwrap_or(0),
            height: m.height.unwrap_or(0),
            remote: remote(&m.direct_path, &m.media_key, &m.file_enc_sha256, &m.file_sha256, m.file_length),
            ..Default::default()
        }
    } else if let Some(m) = base.video_message.as_option() {
        caption = m.caption.clone().unwrap_or_default();
        thumb_bytes = m.jpeg_thumbnail.as_deref();
        Media {
            kind: if m.gif_playback == Some(true) { MediaKind::Gif } else { MediaKind::Video },
            mimetype: m.mimetype.clone().unwrap_or_else(|| "video/mp4".into()),
            size: m.file_length.unwrap_or(0),
            width: m.width.unwrap_or(0),
            height: m.height.unwrap_or(0),
            seconds: m.seconds.unwrap_or(0),
            remote: remote(&m.direct_path, &m.media_key, &m.file_enc_sha256, &m.file_sha256, m.file_length),
            ..Default::default()
        }
    } else if let Some(m) = base.document_message.as_option() {
        caption = m.caption.clone().unwrap_or_default();
        thumb_bytes = m.jpeg_thumbnail.as_deref();
        Media {
            kind: MediaKind::Document,
            mimetype: m.mimetype.clone().unwrap_or_else(|| "application/octet-stream".into()),
            file_name: m.file_name.clone().or_else(|| m.title.clone()),
            size: m.file_length.unwrap_or(0),
            remote: remote(&m.direct_path, &m.media_key, &m.file_enc_sha256, &m.file_sha256, m.file_length),
            ..Default::default()
        }
    } else if let Some(m) = base.audio_message.as_option() {
        audio(m)
    } else {
        let m = base.sticker_message.as_option()?;
        thumb_bytes = m.png_thumbnail.as_deref();
        let sound = match &m.audio {
            Some(wa::message::sticker_message::Audio::AudioMessage(a)) => Some(Box::new(audio(a))),
            _ => None,
        };
        Media {
            kind: MediaKind::Sticker,
            mimetype: m.mimetype.clone().unwrap_or_else(|| "image/webp".into()),
            size: m.file_length.unwrap_or(0),
            width: m.width.unwrap_or(0),
            height: m.height.unwrap_or(0),
            animated: m.is_animated.unwrap_or(false),
            remote: remote(&m.direct_path, &m.media_key, &m.file_enc_sha256, &m.file_sha256, m.file_length),
            sound,
            ..Default::default()
        }
    };
    let mut media = media;
    if let Some(bytes) = thumb_bytes.filter(|b| !b.is_empty()) {
        let saved = thumb_path
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|_| std::fs::write(thumb_path, bytes));
        match saved {
            Ok(()) => media.thumb = Some(thumb_path.to_string_lossy().into_owned()),
            Err(e) => log::debug!("saving thumbnail failed: {e}"),
        }
    }
    Some((media, caption))
}

fn audio(m: &wa::message::AudioMessage) -> Media {
    Media {
        kind: if m.ptt == Some(true) { MediaKind::Voice } else { MediaKind::Audio },
        mimetype: m.mimetype.clone().unwrap_or_else(|| "audio/ogg; codecs=opus".into()),
        size: m.file_length.unwrap_or(0),
        seconds: m.seconds.unwrap_or(0),
        remote: remote(&m.direct_path, &m.media_key, &m.file_enc_sha256, &m.file_sha256, m.file_length),
        ..Default::default()
    }
}

fn remote(
    direct_path: &Option<String>,
    media_key: &Option<Vec<u8>>,
    enc: &Option<Vec<u8>>,
    sha: &Option<Vec<u8>>,
    length: Option<u64>,
) -> Option<Remote> {
    Some(Remote {
        direct_path: direct_path.clone().filter(|p| !p.is_empty())?,
        media_key: media_key.clone()?,
        file_enc_sha256: enc.clone()?,
        file_sha256: sha.clone().unwrap_or_default(),
        file_length: length.unwrap_or(0),
    })
}

fn media_type(kind: MediaKind) -> MediaType {
    match kind {
        MediaKind::Image => MediaType::Image,
        MediaKind::Video | MediaKind::Gif => MediaType::Video,
        MediaKind::Audio | MediaKind::Voice => MediaType::Audio,
        MediaKind::Document => MediaType::Document,
        MediaKind::Sticker => MediaType::Sticker,
    }
}

/// A saved [`Remote`] in the form the download needs.
struct Fetch<'a> {
    remote: &'a Remote,
    kind: MediaKind,
}

impl Downloadable for Fetch<'_> {
    fn direct_path(&self) -> Option<&str> {
        Some(&self.remote.direct_path)
    }
    fn media_key(&self) -> Option<&[u8]> {
        Some(&self.remote.media_key)
    }
    fn file_enc_sha256(&self) -> Option<&[u8]> {
        Some(&self.remote.file_enc_sha256)
    }
    fn file_sha256(&self) -> Option<&[u8]> {
        Some(&self.remote.file_sha256).filter(|h| !h.is_empty()).map(Vec::as_slice)
    }
    fn file_length(&self) -> Option<u64> {
        Some(self.remote.file_length).filter(|n| *n > 0)
    }
    fn app_info(&self) -> MediaType {
        media_type(self.kind)
    }
}

/// File name extension for a mimetype, for files saved to disk.
pub fn extension(mimetype: &str, file_name: Option<&str>) -> String {
    if let Some(ext) = file_name.and_then(|n| Path::new(n).extension()).and_then(|e| e.to_str()) {
        return ext.to_lowercase();
    }
    let base = mimetype.split(';').next().unwrap_or("").trim();
    match base {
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
        _ => base
            .rsplit('/')
            .next()
            .filter(|e| e.len() <= 5 && e.chars().all(char::is_alphanumeric))
            .unwrap_or("bin"),
    }
    .to_string()
}

/// Downloads the media of a message, makes a preview for photos and, with
/// `open`, opens the file afterwards.
pub async fn download(s: &Arc<Shared>, client: &Arc<Client>, chat: &str, id: &str, open: bool) {
    let (media, remote) = {
        let mut data = s.data.lock().unwrap();
        let Some(media) = data.chats.get_mut(chat).and_then(|c| c.msg_mut(id)).and_then(|m| m.media.as_mut())
        else {
            return;
        };
        if let Some(file) = media.file.as_ref().filter(|f| Path::new(f).exists()) {
            if open {
                crate::ui::open_file(Path::new(file));
            }
            return;
        }
        if media.loading {
            return;
        }
        let Some(remote) = media.remote.clone() else {
            drop(data);
            s.toast("Bu dosya indirilemiyor");
            return;
        };
        media.loading = true;
        media.broken = false;
        (media.clone(), remote)
    };
    s.changed();

    let fetched = client.download(&Fetch { remote: &remote, kind: media.kind }, Default::default()).await;
    let path = s.media_path(chat, id, &extension(&media.mimetype, media.file_name.as_deref()));
    let saved = match fetched {
        Ok(bytes) => {
            let path = path.clone();
            let kind = media.kind;
            tokio::task::spawn_blocking(move || save_with_preview(&path, &bytes, kind))
                .await
                .unwrap_or_else(|e| Err(e.to_string()))
        }
        Err(e) => Err(e.to_string()),
    };

    {
        let mut data = s.data.lock().unwrap();
        let Some(m) = data.chats.get_mut(chat).and_then(|c| c.msg_mut(id)).and_then(|m| m.media.as_mut())
        else {
            return;
        };
        m.loading = false;
        match &saved {
            Ok(preview) => {
                m.file = Some(path.to_string_lossy().into_owned());
                m.preview = preview.as_ref().map(|p| p.to_string_lossy().into_owned());
            }
            Err(e) => {
                log::warn!("download failed: {e}");
                m.broken = true;
            }
        }
        data.touch_msg(chat, id);
    }
    s.changed();
    match saved {
        Ok(_) if open => crate::ui::open_file(&path),
        Ok(_) => {}
        Err(_) if open => s.toast("İndirilemedi"),
        Err(_) => {}
    }
}

/// Writes the file and, for photos, a smaller copy to show in the chat.
/// Returns the preview's path.
fn save_with_preview(path: &Path, bytes: &[u8], kind: MediaKind) -> Result<Option<PathBuf>, String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    std::fs::write(path, bytes).map_err(|e| e.to_string())?;
    if kind != MediaKind::Image {
        return Ok(None);
    }
    let preview = path.with_extension("preview.jpg");
    match make_jpeg(bytes, PREVIEW_SIDE) {
        Some((jpeg, _, _)) => {
            std::fs::write(&preview, jpeg).map_err(|e| e.to_string())?;
            Ok(Some(preview))
        }
        None => Ok(None),
    }
}

/// A JPEG of the picture no larger than `side`, with the original size.
pub fn make_jpeg(bytes: &[u8], side: u32) -> Option<(Vec<u8>, u32, u32)> {
    let img = image::load_from_memory(bytes).ok()?;
    let (w, h) = (img.width(), img.height());
    let small = if w > side || h > side { img.thumbnail(side, side) } else { img };
    let mut out = std::io::Cursor::new(Vec::new());
    small.to_rgb8().write_to(&mut out, image::ImageFormat::Jpeg).ok()?;
    Some((out.into_inner(), w, h))
}

/// What a file is sent as, from its name and size.
pub fn classify(path: &Path, size: u64) -> (MediaKind, String) {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_lowercase();
    const MB: u64 = 1024 * 1024;
    let (kind, mime) = match ext.as_str() {
        "jpg" | "jpeg" if size <= 16 * MB => (MediaKind::Image, "image/jpeg"),
        "png" if size <= 16 * MB => (MediaKind::Image, "image/png"),
        "mp4" | "m4v" if size <= 64 * MB => (MediaKind::Video, "video/mp4"),
        "webp" if size <= MB => (MediaKind::Sticker, "image/webp"),
        "mp3" => (MediaKind::Audio, "audio/mpeg"),
        "m4a" | "aac" => (MediaKind::Audio, "audio/mp4"),
        "ogg" | "opus" => (MediaKind::Audio, "audio/ogg; codecs=opus"),
        _ => (MediaKind::Document, document_mime(&ext)),
    };
    (kind, mime.to_string())
}

fn document_mime(ext: &str) -> &'static str {
    match ext {
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        "txt" => "text/plain",
        "csv" => "text/csv",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "ppt" => "application/vnd.ms-powerpoint",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "heic" => "image/heic",
        "mov" => "video/quicktime",
        "mp4" => "video/mp4",
        _ => "application/octet-stream",
    }
}

/// Fetches photos and stickers among the latest messages of a chat the
/// user opened, so they show without a click.
pub async fn fetch_recent(s: Arc<Shared>, client: Arc<Client>, chat: String) {
    for id in auto_downloads(&s, &chat, 40) {
        download(&s, &client, &chat, &id, false).await;
    }
}

/// Messages among the last `n` of `chat` whose media is fetched by itself.
pub fn auto_downloads(s: &Shared, chat: &str, n: usize) -> Vec<String> {
    let data = s.data.lock().unwrap();
    let Some(c) = data.chats.get(chat) else { return Vec::new() };
    c.msgs
        .iter()
        .rev()
        .take(n)
        .filter(|m| m.media.as_ref().is_some_and(wants_auto_download))
        .map(|m| m.id.clone())
        .collect()
}

pub fn wants_auto_download(m: &Media) -> bool {
    matches!(m.kind, MediaKind::Image | MediaKind::Sticker)
        && m.size <= AUTO_DOWNLOAD_BYTES
        && m.remote.is_some()
        && !m.loading
        && !m.broken
        && m.file.as_ref().is_none_or(|f| !Path::new(f).exists())
}

/// Copies a file into the app, shows it in the chat at once and sends it.
pub async fn send_file(s: &Arc<Shared>, client: &Arc<Client>, chat: &str, path: PathBuf, caption: String) {
    let bytes = match tokio::fs::read(&path).await {
        Ok(b) => b,
        Err(e) => {
            s.toast(&format!("Dosya okunamadı: {e}"));
            return;
        }
    };
    let (kind, mimetype) = classify(&path, bytes.len() as u64);
    let file_name = path.file_name().map(|n| n.to_string_lossy().into_owned());
    let mut media = Media {
        kind,
        mimetype,
        file_name: file_name.clone(),
        size: bytes.len() as u64,
        ..Default::default()
    };
    let local_id = s.new_local_id();
    let copy = s.media_path(chat, &local_id, &extension(&media.mimetype, file_name.as_deref()));
    let preview = {
        let (copy, bytes) = (copy.clone(), bytes.clone());
        tokio::task::spawn_blocking(move || save_with_preview(&copy, &bytes, kind)).await
    };
    match preview {
        Ok(Ok(preview)) => {
            media.file = Some(copy.to_string_lossy().into_owned());
            media.preview = preview.map(|p| p.to_string_lossy().into_owned());
        }
        Ok(Err(e)) => {
            log::warn!("copying {} failed: {e}", path.display());
            s.toast("Dosya kopyalanamadı");
            return;
        }
        Err(e) => {
            log::warn!("copying {} failed: {e}", path.display());
            s.toast("Dosya kopyalanamadı");
            return;
        }
    }
    s.add_outgoing_media(chat, &local_id, &caption, media);
    upload_and_send(s, client, chat, &local_id).await;
}

/// Uploads the file of an own message waiting to be sent and sends it.
/// Also used to retry.
pub async fn upload_and_send(s: &Arc<Shared>, client: &Arc<Client>, chat: &str, local_id: &str) {
    let result = try_send(s, client, chat, local_id).await;
    s.finish_outgoing(chat, local_id, result);
}

async fn try_send(
    s: &Arc<Shared>,
    client: &Arc<Client>,
    chat: &str,
    local_id: &str,
) -> Result<String, String> {
    let (media, caption) = {
        let data = s.data.lock().unwrap();
        let m = data.chats.get(chat).and_then(|c| c.msgs.iter().find(|m| m.id == local_id));
        let m = m.ok_or("message gone")?;
        (m.media.clone().ok_or("no media")?, m.text.clone())
    };
    let file = media.file.clone().ok_or("no file")?;
    let bytes = tokio::fs::read(&file).await.map_err(|e| e.to_string())?;
    let jid: Jid = chat.parse().map_err(|e| format!("{e}"))?;

    let (thumb, width, height) = if media.kind == MediaKind::Image {
        let b = bytes.clone();
        tokio::task::spawn_blocking(move || make_jpeg(&b, THUMB_SIDE))
            .await
            .ok()
            .flatten()
            .unwrap_or_default()
    } else {
        Default::default()
    };
    let up = client
        .upload(bytes.clone(), media_type(media.kind), UploadOptions::default())
        .await
        .map_err(|e| e.to_string())?;
    let mut msg = match media.kind {
        MediaKind::Image => {
            let mut opts = ImageOptions::default().with_mimetype(media.mimetype.clone());
            if !caption.is_empty() {
                opts = opts.with_caption(caption);
            }
            if !thumb.is_empty() {
                opts = opts.with_jpeg_thumbnail(thumb);
            }
            whatsapp_rust::media::image_message(up, opts)
        }
        MediaKind::Video | MediaKind::Gif => {
            let mut opts = VideoOptions::default()
                .with_mimetype(media.mimetype.clone())
                .with_gif_playback(media.kind == MediaKind::Gif);
            if !caption.is_empty() {
                opts = opts.with_caption(caption);
            }
            whatsapp_rust::media::video_message(up, opts)
        }
        MediaKind::Audio | MediaKind::Voice => whatsapp_rust::media::audio_message(
            up,
            AudioOptions::default()
                .with_mimetype(media.mimetype.clone())
                .with_ptt(media.kind == MediaKind::Voice)
                .with_duration_seconds(media.seconds),
        ),
        MediaKind::Document => {
            let mut opts = DocumentOptions::default().with_mimetype(media.mimetype.clone());
            if let Some(name) = &media.file_name {
                opts = opts.with_file_name(name.clone()).with_title(name.clone());
            }
            if !caption.is_empty() {
                opts = opts.with_caption(caption);
            }
            whatsapp_rust::media::document_message(up, opts)
        }
        MediaKind::Sticker => {
            let mut st = wa::message::StickerMessage::default();
            st.url = Some(up.url.clone());
            st.direct_path = Some(up.direct_path.clone());
            st.media_key = Some(up.media_key.to_vec());
            st.file_sha256 = Some(up.file_sha256.to_vec());
            st.file_enc_sha256 = Some(up.file_enc_sha256.to_vec());
            st.file_length = Some(up.file_length);
            st.media_key_timestamp = Some(up.media_key_timestamp);
            st.mimetype = Some("image/webp".into());
            st.width = Some(512);
            st.height = Some(512);
            st.is_animated = Some(whatsapp_rust::webp::is_animated(&bytes));
            let mut m = wa::Message::default();
            m.sticker_message = st.into();
            m
        }
    };
    if let Some(img) = msg.image_message.as_option_mut().filter(|_| width > 0) {
        img.width = Some(width);
        img.height = Some(height);
    }
    let sent = client.send_message(jid, msg).await.map_err(|e| e.to_string())?;
    Ok(sent.message_id.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_are_sent_as_the_right_kind() {
        let k = |name: &str, size| classify(Path::new(name), size).0;
        assert_eq!(k("tatil.JPG", 1000), MediaKind::Image);
        assert_eq!(k("dev.png", 40 * 1024 * 1024), MediaKind::Document, "too big for a photo");
        assert_eq!(k("klip.mp4", 1000), MediaKind::Video);
        assert_eq!(k("kedi.webp", 30_000), MediaKind::Sticker);
        assert_eq!(k("şarkı.mp3", 1000), MediaKind::Audio);
        assert_eq!(classify(Path::new("rapor.pdf"), 10), (MediaKind::Document, "application/pdf".into()));
        assert_eq!(k("foto.heic", 10), MediaKind::Document);
    }

    #[test]
    fn extensions() {
        assert_eq!(extension("image/jpeg", None), "jpg");
        assert_eq!(extension("audio/ogg; codecs=opus", None), "ogg");
        assert_eq!(extension("application/x-whatever", Some("Rapor.PDF")), "pdf");
        assert_eq!(extension("application/vnd.something-very-long", None), "bin");
    }

    #[test]
    fn previews_are_small_jpegs() {
        let img = image::RgbImage::from_pixel(1600, 900, image::Rgb([200, 30, 30]));
        let mut png = std::io::Cursor::new(Vec::new());
        img.write_to(&mut png, image::ImageFormat::Png).unwrap();
        let (jpeg, w, h) = make_jpeg(png.get_ref(), 96).unwrap();
        assert_eq!((w, h), (1600, 900));
        let small = image::load_from_memory(&jpeg).unwrap();
        assert_eq!((small.width(), small.height()), (96, 54));
    }
}
