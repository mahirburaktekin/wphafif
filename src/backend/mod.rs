//! Talks to WhatsApp on a background Tokio runtime and feeds the UI.

mod events;
mod groups;
pub mod media;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use slint::{Rgba8Pixel, SharedPixelBuffer};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use whatsapp_rust::pair_code::PairCodeOptions;
use whatsapp_rust::prelude::*;

use crate::state::{ChatAction, Shared};
use crate::store::MUTED_FOREVER;

/// How often changed chat data is written to disk.
const SAVE_INTERVAL: Duration = Duration::from_secs(3);

pub enum Cmd {
    Send {
        chat: String,
        text: String,
    },
    /// Sends a failed own message again.
    Retry {
        chat: String,
        id: String,
    },
    /// Send a file from disk, with an optional caption.
    SendFile {
        chat: String,
        path: PathBuf,
        caption: String,
    },
    /// Download a message's file; `open` it afterwards.
    Download {
        chat: String,
        id: String,
        open: bool,
    },
    /// The user opened a chat.
    Opened(String),
    /// Archive, pin or mute a chat, here and on the phone.
    Action {
        chat: String,
        action: ChatAction,
    },
    PairPhone(String),
    Quit,
}

/// Starts the WhatsApp side on its own thread. The returned receiver yields
/// once the session has been shut down cleanly after `Cmd::Quit`.
pub fn spawn(shared: Arc<Shared>, db_path: PathBuf) -> (UnboundedSender<Cmd>, std::sync::mpsc::Receiver<()>) {
    let (tx, rx) = unbounded_channel();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("whatsapp".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .expect("Tokio başlatılamadı");
            rt.block_on(run(shared, db_path, rx));
            let _ = done_tx.send(());
        })
        .expect("Arka plan iş parçacığı başlatılamadı");
    (tx, done_rx)
}

async fn run(shared: Arc<Shared>, db_path: PathBuf, mut rx: UnboundedReceiver<Cmd>) {
    let checked = Arc::new(groups::Checked::default());
    let mut handle = start_bot(&shared, &db_path, None, &checked).await;

    // Write the chat cache to disk every few seconds when something changed.
    let saver = {
        let s = shared.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(SAVE_INTERVAL);
            loop {
                tick.tick().await;
                let s = s.clone();
                // Disk I/O off the async workers.
                let _ = tokio::task::spawn_blocking(move || s.save_if_dirty()).await;
            }
        })
    };

    while let Some(cmd) = rx.recv().await {
        match cmd {
            Cmd::Send { chat, text } => {
                // Shown right away, even when there is no connection to send
                // it over: it then turns into a failed message to retry.
                let local_id = shared.add_outgoing(&chat, &text);
                deliver(&shared, handle.as_ref(), chat, local_id, text);
            }
            Cmd::Retry { chat, id } => {
                let Some((text, has_media)) = shared.take_for_retry(&chat, &id) else { continue };
                match (&handle, has_media) {
                    (Some(h), true) => {
                        let (s, client) = (shared.clone(), h.client());
                        tokio::spawn(async move { media::upload_and_send(&s, &client, &chat, &id).await });
                    }
                    _ => deliver(&shared, handle.as_ref(), chat, id, text),
                }
            }
            Cmd::SendFile { chat, path, caption } => {
                let Some(h) = &handle else {
                    shared.toast("Bağlantı yok, dosya gönderilemedi");
                    continue;
                };
                let (s, client) = (shared.clone(), h.client());
                tokio::spawn(async move { media::send_file(&s, &client, &chat, path, caption).await });
            }
            Cmd::Download { chat, id, open } => {
                let Some(h) = &handle else {
                    shared.toast("Bağlantı yok, indirilemedi");
                    continue;
                };
                let (s, client) = (shared.clone(), h.client());
                tokio::spawn(async move { media::download(&s, &client, &chat, &id, open).await });
            }
            Cmd::PairPhone(phone) => {
                let Some(phone) = normalize_phone(&phone) else {
                    shared.set_login_status("Numarayı ülke koduyla yaz, örnek: 905xxxxxxxxx");
                    continue;
                };
                shared.set_login_status("Kod isteniyor…");
                if let Some(h) = handle.take() {
                    let release = h.client().store_release();
                    let _ = h.shutdown().await;
                    release.wait().await;
                }
                handle = start_bot(&shared, &db_path, Some(phone), &checked).await;
            }
            Cmd::Opened(chat) => {
                if let Some(h) = &handle {
                    tokio::spawn(media::fetch_recent(shared.clone(), h.client(), chat.clone()));
                    tokio::spawn(groups::on_opened(shared.clone(), h.client(), checked.clone(), chat));
                }
            }
            Cmd::Action { chat, action } => {
                let Some(previous) = shared.apply_action(&chat, action) else { continue };
                let Some(h) = &handle else {
                    shared.apply_action(&chat, previous);
                    shared.toast("Bağlantı yok, değişiklik yapılamadı");
                    continue;
                };
                let (s, client) = (shared.clone(), h.client());
                tokio::spawn(async move {
                    if let Err(e) = send_action(&client, &chat, action).await {
                        log::warn!("chat action failed: {e}");
                        s.apply_action(&chat, previous);
                        s.toast("WhatsApp değişikliği kabul etmedi");
                    }
                });
            }
            Cmd::Quit => break,
        }
    }

    saver.abort();
    if let Some(h) = handle.take() {
        let _ = tokio::time::timeout(Duration::from_secs(3), h.shutdown()).await;
    }
    shared.mark_dirty();
    shared.save_if_dirty();
}

/// Sends an own message already in the cache under `local_id`.
fn deliver(shared: &Arc<Shared>, handle: Option<&BotHandle>, chat: String, local_id: String, text: String) {
    let Some(h) = handle else {
        shared.finish_outgoing(&chat, &local_id, Err("not connected".into()));
        return;
    };
    let client = h.client();
    let s = shared.clone();
    tokio::spawn(async move {
        let result = match chat.parse::<Jid>() {
            Ok(jid) => {
                client.send_text(jid, text).await.map(|r| r.message_id.to_string()).map_err(|e| e.to_string())
            }
            Err(e) => Err(e.to_string()),
        };
        s.finish_outgoing(&chat, &local_id, result);
    });
}

async fn send_action(client: &Client, chat: &str, action: ChatAction) -> Result<(), String> {
    let jid = chat.parse::<Jid>().map_err(|e| e.to_string())?;
    let actions = client.chat_actions();
    let result = match action {
        ChatAction::Archive(true) => actions.archive_chat(&jid, None).await,
        ChatAction::Archive(false) => actions.unarchive_chat(&jid, None).await,
        ChatAction::Pin(true) => actions.pin_chat(&jid).await,
        ChatAction::Pin(false) => actions.unpin_chat(&jid).await,
        ChatAction::Mute(0) => actions.unmute_chat(&jid).await,
        ChatAction::Mute(MUTED_FOREVER) => actions.mute_chat(&jid).await,
        ChatAction::Mute(until) => actions.mute_chat_until(&jid, until * 1000).await,
        ChatAction::Read(read) => actions.mark_chat_as_read(&jid, read, None).await,
    };
    result.map_err(|e| e.to_string())
}

/// Digits of a phone number typed with its country code, or `None` when it
/// is clearly not one. A leading `00` (international prefix) is dropped.
fn normalize_phone(input: &str) -> Option<String> {
    let digits: String = input.chars().filter(char::is_ascii_digit).collect();
    let digits = digits.strip_prefix("00").unwrap_or(&digits);
    // A local number ("05xx…") has no country code; WhatsApp rejects it.
    if digits.starts_with('0') || !(8..=15).contains(&digits.len()) {
        return None;
    }
    Some(digits.to_string())
}

async fn start_bot(
    shared: &Arc<Shared>,
    db_path: &Path,
    phone: Option<String>,
    checked: &Arc<groups::Checked>,
) -> Option<BotHandle> {
    let db = db_path.to_string_lossy().to_string();
    let store = match SqliteStore::open(&db).await {
        Ok(s) => s,
        Err(e) => {
            shared.set_connection_status(&format!("Veritabanı açılamadı: {e}"));
            return None;
        }
    };
    let s = shared.clone();
    let checked = checked.clone();
    let mut builder = Bot::builder().with_backend(store).on_event(move |event, client| {
        let (s, checked) = (s.clone(), checked.clone());
        async move { events::handle(&s, &event, &client, &checked).await }
    });
    if let Some(phone_number) = phone {
        builder = builder.with_pair_code(PairCodeOptions { phone_number, ..Default::default() });
    }
    match builder.build().await {
        Ok(bot) => Some(bot.spawn()),
        Err(e) => {
            shared.set_connection_status(&format!("Başlatılamadı: {e}"));
            None
        }
    }
}

fn qr_buffer(code: &str) -> Option<SharedPixelBuffer<Rgba8Pixel>> {
    const SCALE: usize = 6;
    let qr = qrcode::QrCode::new(code.as_bytes()).ok()?;
    let modules = qr.width();
    let colors = qr.to_colors();
    let size = modules * SCALE;
    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(size as u32, size as u32);
    for (i, px) in buf.make_mut_slice().iter_mut().enumerate() {
        let (y, x) = (i / size, i % size);
        let dark = colors[(y / SCALE) * modules + x / SCALE] == qrcode::Color::Dark;
        let v = if dark { 0x11 } else { 0xff };
        *px = Rgba8Pixel { r: v, g: v, b: v, a: 255 };
    }
    Some(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phone_numbers() {
        assert_eq!(normalize_phone("905551112233").as_deref(), Some("905551112233"));
        assert_eq!(normalize_phone("+90 555 111 22 33").as_deref(), Some("905551112233"));
        assert_eq!(normalize_phone("0090 (555) 111-2233").as_deref(), Some("905551112233"));
        assert_eq!(normalize_phone("05551112233"), None);
        assert_eq!(normalize_phone("1234"), None);
        assert_eq!(normalize_phone("1234567890123456"), None);
        assert_eq!(normalize_phone(""), None);
    }

    #[test]
    fn qr_is_scaled_and_square() {
        let buf = qr_buffer("hello").unwrap();
        assert_eq!(buf.width(), buf.height());
        assert_eq!(buf.width() % 6, 0);
        // Quiet zone is not added, so the top-left finder pattern is dark.
        assert_eq!(buf.as_slice()[0].r, 0x11);
    }
}
