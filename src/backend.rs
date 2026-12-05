//! Talks to WhatsApp on a background Tokio runtime and feeds the UI.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use slint::{Image, Rgba8Pixel, SharedPixelBuffer};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use whatsapp_rust::pair_code::PairCodeOptions;
use whatsapp_rust::prelude::*;
use whatsapp_rust::types::message::MessageSource;

use crate::store::Msg;
use crate::ui::Shared;

pub enum Cmd {
    Send { chat: String, text: String },
    PairPhone(String),
    Quit,
}

/// Starts the WhatsApp side on its own thread. The returned receiver yields
/// once the session has been shut down cleanly after `Cmd::Quit`.
pub fn spawn(
    shared: Arc<Shared>,
    db_path: PathBuf,
) -> (UnboundedSender<Cmd>, std::sync::mpsc::Receiver<()>) {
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
    let mut handle = start_bot(&shared, &db_path, None).await;

    // Write the chat cache to disk every few seconds when something changed.
    let saver = {
        let s = shared.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(3)).await;
                s.save_if_dirty();
            }
        })
    };

    while let Some(cmd) = rx.recv().await {
        match cmd {
            Cmd::Send { chat, text } => {
                let Some(h) = &handle else { continue };
                let client = h.client();
                let s = shared.clone();
                tokio::spawn(async move { send_text(s, client, chat, text).await });
            }
            Cmd::PairPhone(phone) => {
                let phone: String = phone.chars().filter(|c| c.is_ascii_digit()).collect();
                if phone.len() < 8 {
                    shared.set_login_status("Numarayı ülke koduyla yaz, örnek: 905xxxxxxxxx");
                    continue;
                }
                shared.set_login_status("Kod isteniyor…");
                if let Some(h) = handle.take() {
                    let release = h.client().store_release();
                    let _ = h.shutdown().await;
                    release.wait().await;
                }
                handle = start_bot(&shared, &db_path, Some(phone)).await;
            }
            Cmd::Quit => break,
        }
    }

    saver.abort();
    if let Some(h) = handle.take() {
        let _ = tokio::time::timeout(Duration::from_secs(3), h.shutdown()).await;
    }
    shared.dirty.store(true, Ordering::Relaxed);
    shared.save_if_dirty();
}

async fn start_bot(shared: &Arc<Shared>, db_path: &PathBuf, phone: Option<String>) -> Option<BotHandle> {
    let db = db_path.to_string_lossy().to_string();
    let store = match SqliteStore::open(&db).await {
        Ok(s) => s,
        Err(e) => {
            shared.set_connection_status(&format!("Veritabanı açılamadı: {e}"));
            return None;
        }
    };
    let s = shared.clone();
    let mut builder = Bot::builder()
        .with_backend(store)
        .on_event(move |event, client| {
            let s = s.clone();
            async move { handle_event(&s, &event, &client).await }
        });
    if let Some(phone_number) = phone {
        builder = builder.with_pair_code(PairCodeOptions {
            phone_number,
            ..Default::default()
        });
    }
    match builder.build().await {
        Ok(bot) => Some(bot.spawn()),
        Err(e) => {
            shared.set_connection_status(&format!("Başlatılamadı: {e}"));
            None
        }
    }
}

async fn send_text(s: Arc<Shared>, client: Arc<Client>, chat: String, text: String) {
    let local_id = format!("local-{}", chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default());
    {
        let mut data = s.data.lock().unwrap();
        data.add_msg(
            &chat,
            Msg {
                id: local_id.clone(),
                from_me: true,
                sender: "Sen".into(),
                sender_id: String::new(),
                text: text.clone(),
                ts: chrono::Utc::now().timestamp(),
                failed: false,
            },
        );
    }
    s.changed();

    let result = match chat.parse::<Jid>() {
        Ok(jid) => client.send_text(jid, text).await.map_err(|e| e.to_string()),
        Err(e) => Err(e.to_string()),
    };

    let mut data = s.data.lock().unwrap();
    if let Some(m) = data
        .chats
        .get_mut(&chat)
        .and_then(|c| c.msgs.iter_mut().rev().find(|m| m.id == local_id))
    {
        match result {
            Ok(r) => m.id = r.message_id.to_string(),
            Err(e) => {
                log::warn!("send failed: {e}");
                m.failed = true;
            }
        }
    }
    drop(data);
    s.changed();
}

async fn handle_event(s: &Arc<Shared>, event: &Event, client: &Arc<Client>) {
    match event {
        Event::PairingQrCode(qr) => {
            let Some(buf) = qr_buffer(&qr.code) else { return };
            s.ui_do(move |app| {
                app.set_qr(Image::from_rgba8(buf));
                app.set_has_qr(true);
                app.set_view("login".into());
            });
        }
        Event::PairingCode(pc) => {
            let code = pc.code.clone();
            s.ui_do(move |app| {
                app.set_pair_code(code.into());
                app.set_login_status(
                    "Telefonunda: Bağlı cihazlar > Cihaz bağla > Bunun yerine telefon numarasıyla bağla, sonra bu kodu gir."
                        .into(),
                );
                app.set_view("login".into());
            });
        }
        Event::PairingCodeError(e) => {
            s.set_login_status(&format!("Kod alınamadı: {:?}", e.rejection));
        }
        Event::PairError(e) => {
            s.set_login_status(&format!("Bağlanamadı: {}", e.error));
        }
        Event::PairSuccess(_) => {
            s.ui_do(|app| {
                app.set_connection_status("Bağlandı, sohbetler yükleniyor…".into());
                app.set_view("connecting".into());
            });
        }
        Event::Connected(_) => {
            s.ui_do(|app| {
                app.set_connection_status("Çevrimiçi".into());
                app.set_online(true);
                app.set_view("main".into());
            });
            let s = s.clone();
            let client = client.clone();
            tokio::spawn(async move {
                load_group_names(s.clone(), client.clone()).await;
                sync_contacts(s, client).await;
            });
        }
        Event::ContactUpdate(c) => {
            let a = &c.action;
            let name = a
                .full_name
                .as_deref()
                .or(a.first_name.as_deref())
                .map(str::trim)
                .filter(|n| !n.is_empty());
            if let Some(name) = name {
                let mut jids = vec![c.jid.to_non_ad_string()];
                jids.extend(a.pn_jid.clone());
                jids.extend(a.lid_jid.clone());
                s.data.lock().unwrap().set_contact(&jids, name);
                s.changed();
            }
        }
        Event::Disconnected(_) => {
            s.ui_do(|app| {
                app.set_online(false);
                app.set_connection_status("Bağlantı koptu, tekrar deneniyor…".into());
            });
        }
        Event::LoggedOut(_) => {
            s.ui_do(|app| {
                app.set_has_qr(false);
                app.set_pair_code("".into());
                app.set_login_status(
                    "Oturum kapandı. Uygulamayı kapatıp açarak tekrar bağlayabilirsin.".into(),
                );
                app.set_view("login".into());
            });
        }
        Event::TemporaryBan(b) => {
            s.set_connection_status(&format!("WhatsApp hesabı geçici olarak kısıtladı ({:?})", b.code));
        }
        Event::Messages(batch) => on_messages(s, batch),
        Event::HistorySync(h) => {
            let Some(hs) = h.get() else { return };
            on_history_sync(s, hs);
        }
        _ => {}
    }
}

/// Turns a message into a line of text for the UI, or `None` for messages
/// that are not shown (reactions, receipts, protocol messages…).
pub fn describe(msg: &wa::Message) -> Option<String> {
    let base = msg.get_base_message();
    if let Some(t) = base.text_content() {
        return Some(t.to_string());
    }
    let caption = base.get_caption().map(|c| format!(" {c}")).unwrap_or_default();
    if base.image_message.is_set() {
        return Some(format!("[Fotoğraf]{caption}"));
    }
    if base.video_message.is_set() {
        return Some(format!("[Video]{caption}"));
    }
    if base.audio_message.is_set() {
        return Some("[Ses kaydı]".into());
    }
    if base.document_message.is_set() {
        return Some(format!("[Belge]{caption}"));
    }
    if base.sticker_message.is_set() {
        return Some("[Çıkartma]".into());
    }
    if base.location_message.is_set() {
        return Some("[Konum]".into());
    }
    if base.contact_message.is_set() {
        return Some("[Kişi]".into());
    }
    None
}

fn hidden_chat(id: &str) -> bool {
    id.ends_with("@broadcast") || id.ends_with("@newsletter") || id.is_empty()
}

/// Prefers the phone-number form of a 1:1 chat, so the same person does not
/// show up twice (once by phone number, once by LID).
fn chat_key(src: &MessageSource) -> String {
    if !src.is_group && src.chat.is_lid() {
        let alt = if src.is_from_me { src.recipient_alt.as_ref() } else { src.sender_alt.as_ref() };
        if let Some(alt) = alt.filter(|j| j.is_pn()) {
            return alt.to_non_ad_string();
        }
    }
    src.chat.to_non_ad_string()
}

fn on_messages(s: &Arc<Shared>, batch: &MessageBatch) {
    let live = matches!(batch.origin, BatchOrigin::Live);
    let current = s.current.lock().unwrap().clone();
    let mut notify = Vec::new();
    {
        let mut data = s.data.lock().unwrap();
        for m in batch.iter() {
            let info = &m.info;
            if info.is_status_stanza {
                continue;
            }
            let Some(text) = describe(&m.message) else { continue };
            let chat_id = chat_key(&info.source);
            if hidden_chat(&chat_id) {
                continue;
            }
            let from_me = info.source.is_from_me;
            let push = info.push_name.to_string();
            let sender_id = info.source.sender.to_non_ad_string();
            if !from_me && !push.is_empty() {
                data.names.insert(sender_id.clone(), push.clone());
            }
            let sender = if from_me {
                "Sen".to_string()
            } else if let Some(saved) = data.contacts.get(&sender_id) {
                saved.clone()
            } else if !push.is_empty() {
                push.clone()
            } else {
                data.names.get(&sender_id).cloned().unwrap_or_else(|| {
                    format!("+{}", info.source.sender.user)
                })
            };
            let added = data.add_msg(
                &chat_id,
                Msg {
                    id: info.id.to_string(),
                    from_me,
                    sender: sender.clone(),
                    sender_id: sender_id.clone(),
                    text: text.clone(),
                    ts: info.timestamp.as_secs(),
                    failed: false,
                },
            );
            let chat = data.chat_mut(&chat_id);
            if !from_me && !info.source.is_group && chat.name.is_none() && !push.is_empty() {
                chat.name = Some(push.clone());
            }
            if added && !from_me && chat_id != current {
                chat.unread += 1;
            }
            if added && !from_me && live {
                let title = if chat.is_group() {
                    format!("{} · {}", chat.display_name(), sender)
                } else {
                    chat.display_name()
                };
                notify.push((title, text));
            }
        }
    }
    s.changed();
    for (title, body) in notify {
        crate::ui::notify(title, body);
    }
}

fn on_history_sync(s: &Arc<Shared>, hs: &wa::HistorySync) {
    {
        let mut data = s.data.lock().unwrap();
        for p in &hs.pushnames {
            if let (Some(id), Some(name)) = (p.id.as_ref(), p.pushname.as_ref()) {
                data.names.insert(id.clone(), name.clone());
            }
        }
        for conv in &hs.conversations {
            let mut id = conv.id.clone();
            if id.ends_with("@lid") {
                if let Some(pn) = conv.pn_jid.as_ref().filter(|p| !p.is_empty()) {
                    id = pn.clone();
                }
            }
            if hidden_chat(&id) {
                continue;
            }
            let is_group = id.ends_with("@g.us");
            let name = conv
                .name
                .clone()
                .or_else(|| conv.display_name.clone())
                .filter(|n| !n.is_empty());
            for hm in &conv.messages {
                let Some(wmi) = hm.message.as_option() else { continue };
                let Some(msg) = wmi.message.as_option() else { continue };
                let Some(text) = describe(msg) else { continue };
                let from_me = wmi.key.from_me.unwrap_or(false);
                let participant = wmi
                    .participant
                    .clone()
                    .or_else(|| wmi.key.participant.clone())
                    .unwrap_or_else(|| id.clone());
                let sender = if from_me {
                    "Sen".to_string()
                } else {
                    wmi.push_name
                        .clone()
                        .filter(|n| !n.is_empty())
                        .or_else(|| data.names.get(&participant).cloned())
                        .unwrap_or_else(|| {
                            format!("+{}", participant.split(['@', ':']).next().unwrap_or(""))
                        })
                };
                let ts = wmi.message_timestamp.unwrap_or(0) as i64;
                // Without an id the message could not be told apart from
                // others, so derive a stable one.
                let msg_id = wmi
                    .key
                    .id
                    .clone()
                    .filter(|i| !i.is_empty())
                    .unwrap_or_else(|| format!("hs-{ts}-{}-{}", from_me as u8, text.len()));
                data.add_msg(
                    &id,
                    Msg {
                        id: msg_id,
                        from_me,
                        sender,
                        sender_id: participant,
                        text,
                        ts,
                        failed: false,
                    },
                );
            }
            let known_name = data.names.get(&id).cloned();
            let chat = data.chat_mut(&id);
            if let Some(n) = name.or(if is_group { None } else { known_name }) {
                chat.name = Some(n);
            }
            chat.unread = chat.unread.max(conv.unread_count.unwrap_or(0));
            if chat.last_ts == 0 {
                chat.last_ts = conv
                    .conversation_timestamp
                    .or(conv.last_msg_timestamp)
                    .unwrap_or(0) as i64;
            }
        }
    }
    s.changed();
}

/// WhatsApp sends the address book only once, right after linking. Ask for it
/// again once, so devices linked before this existed get names too.
async fn sync_contacts(s: Arc<Shared>, client: Arc<Client>) {
    if s.data.lock().unwrap().contacts_synced {
        return;
    }
    match client
        .resync_app_state_collection(whatsapp_rust::WAPatchName::CriticalUnblockLow)
        .await
    {
        Ok(_) => {
            s.data.lock().unwrap().contacts_synced = true;
            s.changed();
        }
        Err(e) => log::warn!("contact sync failed: {e}"),
    }
}

async fn load_group_names(s: Arc<Shared>, client: Arc<Client>) {
    let groups = match client.groups().list_participating().await {
        Ok(g) => g,
        Err(e) => {
            log::warn!("group list failed: {e}");
            return;
        }
    };
    {
        let mut data = s.data.lock().unwrap();
        for g in groups {
            let Some(subject) = g.subject.filter(|n| !n.is_empty()) else { continue };
            let id = g.id.to_non_ad_string();
            data.names.insert(id.clone(), subject.clone());
            if let Some(chat) = data.chats.get_mut(&id) {
                chat.name = Some(subject);
            }
        }
    }
    s.changed();
}

fn qr_buffer(code: &str) -> Option<SharedPixelBuffer<Rgba8Pixel>> {
    let qr = qrcode::QrCode::new(code.as_bytes()).ok()?;
    let modules = qr.width();
    let colors = qr.to_colors();
    const SCALE: usize = 6;
    let size = modules * SCALE;
    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(size as u32, size as u32);
    let pixels = buf.make_mut_slice();
    for y in 0..size {
        for x in 0..size {
            let dark = colors[(y / SCALE) * modules + x / SCALE] == qrcode::Color::Dark;
            let v = if dark { 0x11 } else { 0xff };
            pixels[y * size + x] = Rgba8Pixel { r: v, g: v, b: v, a: 255 };
        }
    }
    Some(buf)
}
