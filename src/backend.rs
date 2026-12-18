//! Talks to WhatsApp on a background Tokio runtime and feeds the UI.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use slint::{Image, Rgba8Pixel, SharedPixelBuffer};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use whatsapp_rust::pair_code::PairCodeOptions;
use whatsapp_rust::prelude::*;
use whatsapp_rust::types::message::MessageSource;
use whatsapp_rust::types::presence::{ChatActivity, PresenceStatus, ReceiptType};
use whatsapp_rust::{PinDuration, SendOptions, SendRequest, SendResult, WAPatchName};

use crate::store::{self, Msg, Quote, Typing};
use crate::ui::Shared;

/// A dropped command (closed channel, missing client or cancelled task)
/// must release its reservation just like a failed network request.
pub struct Delivery(Option<Box<dyn FnOnce(bool) + Send>>);

impl Delivery {
    pub fn new(done: impl FnOnce(bool) + Send + 'static) -> Self {
        Self(Some(Box::new(done)))
    }

    pub fn finish(mut self, ok: bool) {
        if let Some(done) = self.0.take() { done(ok); }
    }
}

impl Drop for Delivery {
    fn drop(&mut self) {
        if let Some(done) = self.0.take() { done(false); }
    }
}

pub enum Cmd {
    Tracked { chat: String, text: String, delivery: Delivery },
    EditedPhoto { chat: String, file: crate::composer::EditedPhoto, caption: String },
    Send { chat: String, text: String, reply_to: Option<String> },
    Edit { chat: String, id: String, text: String },
    Revoke { chat: String, id: String },
    DeleteForMe { chat: String, id: String },
    React { chat: String, id: String, emoji: String },
    PinMsg { chat: String, id: String, pin: bool },
    /// Star sync; `sender` is the author's JID in groups ("" for own).
    Star { chat: String, id: String, from_me: bool, sender: String, on: bool },
    PinChat { chat: String, pin: bool },
    /// Mute until a unix time in seconds; 0 unmutes, `i64::MAX` is "always".
    Mute { chat: String, until: i64 },
    Archive { chat: String, archive: bool },
    MarkUnread { chat: String },
    DeleteChat { chat: String },
    /// Read receipts for (message id, sender JID) pairs.
    Read { chat: String, items: Vec<(String, String)> },
    Typing { chat: String },
    Opened { chat: String },
    /// Ask the phone for messages before the oldest one we have.
    FetchHistory { chat: String, id: String, from_me: bool, ts: i64 },
    OpenMedia { chat: String, id: String },
    /// `kind`: "document", "media", "audio" or "sticker-file".
    /// `caption` goes under a photo, video or document ("" for none).
    SendFile { chat: String, path: PathBuf, kind: String, caption: String },
    SendSticker { chat: String, id: String },
    FetchSticker { chat: String, id: String },
    /// Downloads a photo so its bubble shows it (see `media::download`).
    FetchMedia { chat: String, id: String },
    /// Like `FetchMedia`, but takes the HD copy when there is one: for
    /// opening a photo, not for the bubble.
    FetchBest { chat: String, id: String },
    Poll { chat: String, question: String, options: Vec<String> },
    /// Disappearing-messages timer of a chat in seconds; 0 turns it off.
    SetEphemeral { chat: String, secs: u32 },
    /// Our choice in a poll; empty takes the vote back.
    Vote { chat: String, id: String, options: Vec<String> },
    PairPhone(String),
    /// Voice note: mono samples at `voice::VOICE_RATE`.
    SendVoice { chat: String, pcm: Vec<f32> },
    PlayVoice { chat: String, id: String },
    Transcribe { chat: String, id: String },
    Translate { chat: String, id: String },
    AutoTranslate { chat: String, on: bool },
    /// Stealth mode for one chat.
    Stealth { chat: String, on: bool },
    /// Appear online (true) or offline.
    Presence(bool),
    Block { chat: String, block: bool },
    /// Removes this device from the account; `wipe` also forgets the chats
    /// kept on this computer.
    Logout { wipe: bool },
    /// Copies of messages of `from` (in their order there) to each of `to`.
    Forward { from: String, ids: Vec<String>, to: Vec<String> },
    SendLocation { chat: String, lat: f64, lon: f64, name: String },
    /// Contact cards for (JID, name) pairs.
    SendContacts { chat: String, people: Vec<(String, String)> },
    /// Our status to the given chat ids; `except` marks a "my contacts
    /// except…" audience.
    PostStatus { what: crate::status::Post, to: Vec<String>, except: bool },
    DeleteStatus { id: String },
    /// Downloads a status's photo or video; `open` shows it in the system
    /// viewer afterwards.
    FetchStatus { id: String, open: bool },
    StatusReply { id: String, text: String },
    /// Profile pictures of people with statuses (who may have no chat).
    StatusAvatars { keys: Vec<String> },
    GroupAvatars { keys: Vec<String> },
    /// Something that happens to a call (see `call::step`).
    Call(crate::call::Ev),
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
    fold_stored_hd(&shared);
    let mut handle = start_bot(&shared, &db_path, None).await;
    let mut last_typing: HashMap<String, Instant> = HashMap::new();

    // Write the chat cache to disk every few seconds when something changed.
    let saver = {
        let s = shared.clone();
        tokio::spawn(async move {
            let mut ticks = 0u32;
            loop {
                tokio::time::sleep(Duration::from_secs(3)).await;
                // Disappearing messages are checked every 30 seconds.
                ticks += 1;
                if ticks % 10 == 1 && s.expire_messages(chrono::Utc::now().timestamp()) {
                    s.changed();
                }
                s.save_if_dirty();
                // Chats left behind give their older messages back.
                if ticks % 10 == 5 {
                    let trimmed = s.trim_memory();
                    if !trimmed.is_empty() {
                        s.ui_do(move |_| crate::ui::forget_filled(&trimmed));
                    }
                }
            }
        })
    };

    while let Some(cmd) = rx.recv().await {
        if let Cmd::PairPhone(phone) = cmd {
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
            continue;
        }
        if matches!(cmd, Cmd::Quit) {
            break;
        }
        if let Cmd::Logout { wipe } = cmd {
            let confirmed = match handle.take() {
                Some(h) => {
                    let client = h.client();
                    let release = client.store_release();
                    let report = client.logout().await;
                    let _ = h.shutdown().await;
                    release.wait().await;
                    matches!(report.deregistration, whatsapp_rust::DeregistrationOutcome::Confirmed)
                }
                None => false,
            };
            crate::account::remove_session(&db_path);
            if wipe {
                crate::account::wipe_local(&shared);
            }
            crate::account::show_logged_out(&shared, wipe, confirmed);
            handle = start_bot(&shared, &db_path, None).await;
            continue;
        }
        if crate::stealth::blocks(&cmd, &crate::settings::get(), &shared.data.lock().unwrap()) {
            continue;
        }
        if let Cmd::Typing { chat } = &cmd {
            // WhatsApp shows "typing" for a few seconds per signal.
            let now = Instant::now();
            if last_typing.get(chat).is_some_and(|t| now.duration_since(*t) < Duration::from_secs(4)) {
                continue;
            }
            last_typing.insert(chat.clone(), now);
        }
        // Kept to put the message back if the server refuses the revoke.
        let original = match &cmd {
            Cmd::Revoke { chat, id } => shared.data.lock().unwrap().msg_mut(chat, id).map(|m| m.clone()),
            _ => None,
        };
        apply_local(&shared, &cmd);
        let Some(h) = &handle else { continue };
        let client = h.client();
        let s = shared.clone();
        tokio::spawn(async move {
            match cmd {
                Cmd::Revoke { chat, id } => revoke(s, client, chat, id, original).await,
                cmd => remote(s, client, cmd).await,
            }
        });
    }

    saver.abort();
    if let Some(h) = handle.take() {
        let _ = tokio::time::timeout(Duration::from_secs(3), h.shutdown()).await;
    }
    shared.dirty.store(true, Ordering::Relaxed);
    shared.save_if_dirty();
}

/// Updates the local cache right away, so the UI reacts before the server
/// answers.
pub fn apply_local(s: &Arc<Shared>, cmd: &Cmd) {
    let mut data = s.data.lock().unwrap();
    let changed = match cmd {
        Cmd::Edit { chat, id, text } => data.edit(chat, id, text),
        Cmd::Revoke { chat, id } => data.revoke(chat, id),
        Cmd::DeleteForMe { chat, id } => data.delete_for_me(chat, id),
        Cmd::React { chat, id, emoji } => data.react(chat, id, "", emoji),
        Cmd::PinMsg { chat, id, pin } => data.pin_msg(chat, id, *pin),
        Cmd::Star { chat, id, on, .. } => data.star_msg(chat, id, *on),
        Cmd::PinChat { chat, pin } => {
            data.chat_mut(chat).pinned = *pin;
            true
        }
        Cmd::Mute { chat, until } => {
            data.chat_mut(chat).muted_until = *until;
            true
        }
        Cmd::Archive { chat, archive } => {
            data.chat_mut(chat).archived = *archive;
            true
        }
        Cmd::MarkUnread { chat } => {
            let c = data.chat_mut(chat);
            c.unread = c.unread.max(1);
            true
        }
        Cmd::DeleteChat { chat } => data.delete_chat(chat),
        Cmd::AutoTranslate { chat, on } => {
            data.chat_mut(chat).auto_translate = *on;
            true
        }
        Cmd::Stealth { chat, on } => {
            data.chat_mut(chat).stealth = *on;
            true
        }
        Cmd::Block { chat, block } => data.set_blocked(chat, *block),
        Cmd::Vote { chat, id, options } => data.set_vote(chat, id, "", options.clone()),
        Cmd::SetEphemeral { chat, secs } => {
            data.chat_mut(chat).ephemeral = *secs;
            true
        }
        Cmd::Transcribe { chat, id } => data.set_busy(chat, id, "Yazıya dökülüyor…"),
        Cmd::Translate { chat, id } => data.set_busy(chat, id, "Çevriliyor…"),
        _ => false,
    };
    drop(data);
    if changed {
        s.changed();
    }
}

/// Sends `message` to `chat` with the chat's disappearing-messages timer, so
/// it disappears on the other side too.
pub async fn send_to_chat(s: &Shared, client: &Client, chat: &str, message: wa::Message) -> Result<SendResult, String> {
    let jid: Jid = chat.parse().map_err(|e| format!("{e}"))?;
    let timer = s.data.lock().unwrap().chats.get(chat).map_or(0, |c| c.ephemeral);
    let mut req = SendRequest::new(&jid, message);
    if timer > 0 {
        req = req.with_options(SendOptions::default().with_ephemeral_expiration(timer));
    }
    client.send(req).await.map_err(|e| e.to_string())
}

fn msg_id(id: &str) -> Option<MessageId> {
    MessageId::new(id).ok()
}

/// Looks up what the server needs to address a stored message.
fn msg_addr(s: &Shared, chat: &str, id: &str) -> Option<(bool, Option<Jid>)> {
    let data = s.data.lock().unwrap();
    let m = data.chats.get(chat)?.msgs.iter().find(|m| m.id == id)?;
    let sender = if m.from_me { None } else { m.sender_id.parse::<Jid>().ok() };
    Some((m.from_me, sender))
}

/// The server id to revoke: a message still being sent has only a local id,
/// so wait until the send finishes. None when it never went out.
async fn sent_id(s: &Shared, chat: &str, id: &str) -> Option<String> {
    if !id.starts_with("local-") {
        return Some(id.to_string());
    }
    // Sends with media may take a while to upload.
    for _ in 0..1200 {
        {
            let mut data = s.data.lock().unwrap();
            if let Some(server) = data.revoked_while_sending.remove(id) {
                return Some(server);
            }
            match data.msg_mut(chat, id) {
                Some(m) if m.failed => return None,
                Some(_) => {}
                None => return None,
            }
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    None
}

/// "Delete for everyone". Our own message goes as a sender revoke; someone
/// else's only as a group admin. On failure the message comes back, so it
/// never looks deleted here while the others still see it.
async fn revoke(s: Arc<Shared>, client: Arc<Client>, chat: String, id: String, original: Option<Msg>) {
    let result: Result<(), String> = async {
        let jid: Jid = chat.parse().map_err(|e| format!("{e}"))?;
        let from_me = original.as_ref().map_or(true, |m| m.from_me);
        let kind = if from_me {
            whatsapp_rust::RevokeType::Sender
        } else {
            let sender = original.as_ref().and_then(|m| m.sender_id.parse::<Jid>().ok());
            match sender {
                Some(original_sender) if chat.ends_with("@g.us") => whatsapp_rust::RevokeType::Admin { original_sender },
                _ => return Err("başkasının mesajı herkesten silinemez".into()),
            }
        };
        let Some(server_id) = sent_id(&s, &chat, &id).await else {
            // Never reached anyone: nothing to take back.
            return Ok(());
        };
        client.revoke_message_raw(jid, server_id, kind).await.map(|_| ()).map_err(|e| e.to_string())
    }
    .await;
    if let Err(e) = result {
        log::warn!("revoke failed: {e}");
        if let Some(m) = original {
            s.data.lock().unwrap().restore(&chat, m);
        }
        s.changed();
        s.toast(&format!("Herkesten silinemedi: {e}"));
    }
}

async fn remote(s: Arc<Shared>, client: Arc<Client>, cmd: Cmd) {
    let result: Result<(), String> = async {
        match cmd {
            Cmd::Tracked { chat, text, delivery } => {
                delivery.finish(send_text(s.clone(), client, chat, text, None).await);
                Ok(())
            }
            Cmd::EditedPhoto { chat, file, caption } => {
                crate::media::send_file(s.clone(), client, chat, file.0.clone(), "media".into(), caption).await;
                Ok(())
            }
            Cmd::Send { chat, text, reply_to } => {
                send_text(s.clone(), client, chat, text, reply_to).await;
                Ok(())
            }
            Cmd::Edit { chat, id, text } => {
                let jid: Jid = chat.parse().map_err(|e| format!("{e}"))?;
                let mid = msg_id(&id).ok_or("id")?;
                let target = MessageRef::new(&jid, mid, None, true).map_err(|e| e.to_string())?;
                client
                    .edit_message(EditRequest::new(target, wa::Message::text(text)))
                    .await
                    .map(|_| ())
                    .map_err(|e| e.to_string())
            }
            Cmd::Revoke { .. } => Ok(()), // see revoke()
            Cmd::DeleteForMe { .. } => Ok(()),
            Cmd::React { chat, id, emoji } => {
                let jid: Jid = chat.parse().map_err(|e| format!("{e}"))?;
                // apply_local already ran, so the message must still exist.
                let (from_me, sender) = msg_addr(&s, &chat, &id).ok_or("mesaj yok")?;
                let mid = msg_id(&id).ok_or("id")?;
                let target = MessageRef::new(&jid, mid, sender.as_ref(), from_me)
                    .map_err(|e| e.to_string())?;
                client.send_reaction(&target, &emoji).await.map(|_| ()).map_err(|e| e.to_string())
            }
            Cmd::PinMsg { chat, id, pin } => {
                let jid: Jid = chat.parse().map_err(|e| format!("{e}"))?;
                let (from_me, sender) = msg_addr(&s, &chat, &id).ok_or("mesaj yok")?;
                let mid = msg_id(&id).ok_or("id")?;
                let target = MessageRef::new(&jid, mid, sender.as_ref(), from_me)
                    .map_err(|e| e.to_string())?;
                let r = if pin {
                    client.pin_message(&target, PinDuration::Days7).await
                } else {
                    client.unpin_message(&target).await
                };
                r.map(|_| ()).map_err(|e| e.to_string())
            }
            Cmd::Star { chat, id, from_me, sender, on } => {
                let jid: Jid = chat.parse().map_err(|e| format!("{e}"))?;
                let sender: Option<Jid> = if from_me || sender.is_empty() { None } else { sender.parse().ok() };
                let mid = msg_id(&id).ok_or("id")?;
                let target = MessageRef::new(&jid, mid, sender.as_ref(), from_me).map_err(|e| e.to_string())?;
                let actions = client.chat_actions();
                let r = if on { actions.star_message(&target).await } else { actions.unstar_message(&target).await };
                r.map_err(|e| e.to_string())
            }
            Cmd::PinChat { chat, pin } => {
                let jid: Jid = chat.parse().map_err(|e| format!("{e}"))?;
                let r = if pin { client.chat_actions().pin_chat(&jid).await } else { client.chat_actions().unpin_chat(&jid).await };
                r.map_err(|e| e.to_string())
            }
            Cmd::Mute { chat, until } => {
                let jid: Jid = chat.parse().map_err(|e| format!("{e}"))?;
                let actions = client.chat_actions();
                let r = match until {
                    0 => actions.unmute_chat(&jid).await,
                    i64::MAX => actions.mute_chat(&jid).await,
                    until => actions.mute_chat_until(&jid, until.saturating_mul(1000)).await,
                };
                r.map_err(|e| e.to_string())
            }
            Cmd::Archive { chat, archive } => {
                let jid: Jid = chat.parse().map_err(|e| format!("{e}"))?;
                let r = if archive {
                    client.chat_actions().archive_chat(&jid, None).await
                } else {
                    client.chat_actions().unarchive_chat(&jid, None).await
                };
                r.map_err(|e| e.to_string())
            }
            Cmd::MarkUnread { chat } => {
                let jid: Jid = chat.parse().map_err(|e| format!("{e}"))?;
                client.chat_actions().mark_chat_as_read(&jid, false, None).await.map_err(|e| e.to_string())
            }
            Cmd::DeleteChat { .. } => Ok(()),
            Cmd::Read { chat, items } => {
                let jid: Jid = chat.parse().map_err(|e| format!("{e}"))?;
                // One receipt per sender, as WhatsApp expects in groups.
                let mut by_sender: HashMap<String, Vec<String>> = HashMap::new();
                for (id, sender) in items {
                    // Statuses need their author too.
                    let chat_s = jid.to_string();
                    let key = if chat_s.ends_with("@g.us") || chat_s.ends_with("@broadcast") { sender } else { String::new() };
                    by_sender.entry(key).or_default().push(id);
                }
                for (sender, ids) in by_sender {
                    let sender: Option<Jid> = sender.parse().ok();
                    let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
                    client
                        .mark_as_read(&jid, sender.as_ref(), &ids)
                        .await
                        .map_err(|e| e.to_string())?;
                }
                Ok(())
            }
            Cmd::Typing { chat } => {
                let jid: Jid = chat.parse().map_err(|e| format!("{e}"))?;
                client.chatstate().send_composing(&jid).await.map_err(|e| e.to_string())
            }
            Cmd::FetchHistory { chat, id, from_me, ts } => {
                let jid: Jid = chat.parse().map_err(|e| format!("{e}"))?;
                log::info!("Telefondan eski geçmiş istendi: sohbet={chat} en_eski={id} adet={HISTORY_PAGE}");
                client
                    .fetch_message_history(&jid, &id, from_me, ts * 1000, HISTORY_PAGE)
                    .await
                    .map(|_| ())
                    .map_err(|e| format!("eski geçmiş isteği: {e}"))
            }
            Cmd::Opened { chat } => {
                let jid: Jid = chat.parse().map_err(|e| format!("{e}"))?;
                if jid.to_string().ends_with("@g.us") {
                    learn_members(&s, &client, &jid).await;
                } else {
                    client.presence().subscribe(jid).await.map_err(|e| e.to_string())?;
                }
                for id in crate::media::missing_stickers(&s, &chat, 30) {
                    crate::media::fetch_sticker(s.clone(), client.clone(), chat.clone(), id).await;
                }
                for id in crate::media::auto_downloads(&s, &chat, crate::media::AUTO_DOWNLOAD_RECENT) {
                    if let Err(e) = crate::media::download(&s, &client, &chat, &id).await {
                        log::debug!("photo download failed: {e}");
                    }
                }
                fetch_avatar(&s, &client, &chat, 6 * 3600).await;
                Ok(())
            }
            Cmd::OpenMedia { chat, id } => open_media(&s, &client, &chat, &id).await,
            Cmd::SendFile { chat, path, kind, caption } => {
                crate::media::send_file(s.clone(), client, chat, path, kind, caption).await;
                Ok(())
            }
            Cmd::SendSticker { chat, id } => {
                crate::media::send_sticker(s.clone(), client, chat, id).await;
                Ok(())
            }
            Cmd::FetchSticker { chat, id } => {
                crate::media::fetch_sticker(s.clone(), client, chat, id).await;
                Ok(())
            }
            Cmd::FetchMedia { chat, id } => {
                if let Err(e) = crate::media::download(&s, &client, &chat, &id).await {
                    log::debug!("photo download failed: {e}");
                }
                Ok(())
            }
            Cmd::FetchBest { chat, id } => {
                if let Err(e) = crate::media::download_best(&s, &client, &chat, &id).await {
                    log::debug!("media download failed: {e}");
                }
                Ok(())
            }
            Cmd::Poll { chat, question, options } => {
                crate::media::send_poll(s.clone(), client, chat, question, options).await;
                Ok(())
            }
            Cmd::Vote { chat, id, options } => {
                let poll = {
                    let mut data = s.data.lock().unwrap();
                    data.msg_mut(&chat, &id).and_then(|m| m.poll.as_deref().cloned())
                };
                let poll = poll.ok_or("anket bulunamadı")?;
                if poll.secret.is_empty() {
                    return Err("bu ankete buradan oy verilemiyor, telefonundan ver".into());
                }
                let jid: Jid = chat.parse().map_err(|e| format!("{e}"))?;
                let creator: Jid = poll.creator.parse().map_err(|e| format!("{e}"))?;
                client
                    .polls()
                    .vote_raw(jid, &id, &creator, &poll.secret, &options)
                    .await
                    .map(|_| ())
                    .map_err(|e| e.to_string())
            }
            Cmd::SetEphemeral { chat, secs } => {
                let jid: Jid = chat.parse().map_err(|e| format!("{e}"))?;
                if chat.ends_with("@g.us") {
                    client.groups().set_ephemeral(jid, secs).await.map_err(|e| e.to_string())
                } else {
                    client.set_chat_disappearing_timer(jid, secs).await.map(|_| ()).map_err(|e| e.to_string())
                }
            }
            Cmd::SendVoice { chat, pcm } => {
                send_voice(s.clone(), client, chat, pcm).await;
                Ok(())
            }
            Cmd::PlayVoice { chat, id } => {
                fetch_voice(&s, &client, &id).await?;
                let s2 = s.clone();
                tokio::task::spawn_blocking(move || crate::voice_ui::play_file(&s2, &chat, &id))
                    .await
                    .map_err(|e| e.to_string())?
            }
            Cmd::Transcribe { chat, id } => {
                if let Err(e) = fetch_voice(&s, &client, &id).await {
                    s.data.lock().unwrap().set_busy(&chat, &id, "");
                    s.changed();
                    return Err(e);
                }
                let s2 = s.clone();
                tokio::task::spawn_blocking(move || crate::voice_ui::run_transcribe(&s2, &chat, &id))
                    .await
                    .map_err(|e| e.to_string())?
            }
            Cmd::Translate { chat, id } => {
                let s2 = s.clone();
                tokio::task::spawn_blocking(move || crate::voice_ui::run_translate(&s2, &chat, &id))
                    .await
                    .map_err(|e| e.to_string())?
            }
            Cmd::AutoTranslate { .. } | Cmd::Stealth { .. } => Ok(()),
            Cmd::Presence(online) => set_presence(&client, online).await,
            Cmd::Block { chat, block } => crate::account::block(&s, &client, &chat, block).await,
            Cmd::Logout { .. } => Ok(()),
            Cmd::SendLocation { chat, lat, lon, name } => {
                crate::media::send_location(s.clone(), client, chat, lat, lon, name).await;
                Ok(())
            }
            Cmd::SendContacts { chat, people } => {
                crate::media::send_contacts(s.clone(), client, chat, people).await;
                Ok(())
            }
            Cmd::Forward { from, ids, to } => {
                crate::forward::send(s.clone(), client, from, ids, to).await;
                Ok(())
            }
            Cmd::PostStatus { what, to, except } => {
                crate::status::post(s.clone(), Some(client), what, to, except).await;
                Ok(())
            }
            Cmd::DeleteStatus { id } => {
                crate::status::delete(s.clone(), Some(client), id).await;
                Ok(())
            }
            Cmd::FetchStatus { id, open } => {
                crate::status::fetch(s.clone(), client, id, open).await;
                Ok(())
            }
            Cmd::StatusReply { id, text } => {
                crate::status::reply(s.clone(), Some(client), id, text).await;
                Ok(())
            }
            Cmd::GroupAvatars { keys } => {
                for k in &keys {
                    fetch_avatar(&s, &client, k, 24 * 3600).await;
                }
                Ok(())
            }
            Cmd::StatusAvatars { keys } => {
                for k in &keys {
                    fetch_avatar(&s, &client, k, 24 * 3600).await;
                }
                let s2 = s.clone();
                s.ui_do(move |app| crate::status::refresh(&app, &s2));
                Ok(())
            }
            Cmd::Call(ev) => {
                crate::call::handle(s.clone(), client, ev).await;
                Ok(())
            }
            Cmd::PairPhone(_) | Cmd::Quit => Ok(()),
        }
    }
    .await;
    if let Err(e) = result {
        log::warn!("action failed: {e}");
        s.toast(&format!("İşlem yapılamadı: {e}"));
    }
}

async fn start_bot(shared: &Arc<Shared>, db_path: &Path, phone: Option<String>) -> Option<BotHandle> {
    let db = db_path.to_string_lossy().to_string();
    // With a password, every connection gets the key first (#40).
    let mut config = whatsapp_rust::store::SqliteDatabaseConfig::default();
    if crate::vault::key().is_some() {
        config = config.with_connection_init(|conn| {
            use diesel::RunQueryDsl;
            if let Some(key) = crate::vault::key() {
                diesel::sql_query(key.pragma().as_str()).execute(conn)?;
                diesel::sql_query("SELECT count(*) FROM sqlite_master").execute(conn)?;
            }
            Ok(())
        });
    }
    let store = match whatsapp_rust::store::SqliteDatabase::open(&db, config).await.map(|d| d.store(1)) {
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

async fn send_text(s: Arc<Shared>, client: Arc<Client>, chat: String, text: String, reply_to: Option<String>) -> bool {
    let local_id = format!("local-{}", chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default());
    let quote = reply_to.as_ref().and_then(|rid| {
        let data = s.data.lock().unwrap();
        let m = data.chats.get(&chat)?.msgs.iter().find(|m| &m.id == rid)?;
        Some((
            Quote { id: m.id.clone(), sender: data.sender_name(m).to_string(), text: m.preview() },
            if m.from_me { None } else { Some(m.sender_id.clone()) },
            m.from_me,
        ))
    });
    let mentions = if chat.ends_with("@g.us") {
        let data = s.data.lock().unwrap();
        crate::mentions::outgoing(&text, data.members.get(&chat).map(Vec::as_slice).unwrap_or(&[]))
    } else {
        Vec::new()
    };
    {
        let mut data = s.data.lock().unwrap();
        data.add_msg(
            &chat,
            Msg {
                id: local_id.clone(),
                from_me: true,
                sender: "Sen".into(),
                text: text.clone(),
                ts: chrono::Utc::now().timestamp(),
                ack: store::ACK_PENDING,
                seen: true,
                quote: quote.as_ref().map(|q| q.0.clone()),
                mentions: mentions.clone(),
                ..Default::default()
            },
        );
    }
    s.changed();

    let message = match &quote {
        None if !mentions.is_empty() => {
            let mut ctx = wa::ContextInfo::default();
            ctx.mentioned_jid = mentions;
            wa::Message::text_with_context(text, ctx)
        }
        Some((q, sender, _from_me)) => {
            let mut ctx = wa::ContextInfo::default();
            ctx.mentioned_jid = mentions;
            ctx.stanza_id = Some(q.id.clone());
            ctx.participant = sender.clone().filter(|p| !p.is_empty()).or_else(|| {
                // Quoting ourselves: WhatsApp wants our own JID.
                client.pn().map(|j| j.to_non_ad_string())
            });
            ctx.quoted_message = MessageField::some(wa::Message::text(q.text.clone()));
            wa::Message::text_with_context(text, ctx)
        }
        None => wa::Message::text(text),
    };
    let result = send_to_chat(&s, &client, &chat, message).await;
    let sent = result.is_ok();

    {
        let mut data = s.data.lock().unwrap();
        match result {
            Ok(r) => data.confirm_sent(&chat, &local_id, r.message_id.as_ref()),
            Err(e) => {
                log::warn!("send failed: {e}");
                data.mark_failed(&chat, &local_id);
            }
        }
    }
    s.changed();
    sent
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
            refresh_labels(s, client);
            // Profile pictures do not wait for the syncs below.
            tokio::spawn(load_avatars(s.clone(), client.clone()));
            let s = s.clone();
            let client = client.clone();
            tokio::spawn(async move {
                // Typing and online status only arrive while we are
                // "available"; stealth mode gives that up to look offline.
                if let Err(e) = set_presence(&client, !crate::settings::get().stealth_online).await {
                    log::warn!("presence failed: {e}");
                }
                {
                    let me: Vec<String> = [client.pn(), client.lid()].into_iter().flatten().map(|j| j.to_non_ad_string()).collect();
                    s.data.lock().unwrap().me = me;
                }
                load_groups(s.clone(), client.clone()).await;
                crate::account::load_blocklist(&s, &client).await;
                crate::account::load_privacy(&s, &client).await;
                sync_contacts(s.clone(), client.clone()).await;
                sync_stars(s.clone(), client.clone()).await;
                sync_stickers(s, client).await;
            });
        }
        Event::ContactUpdate(c) => {
            let a = &c.action;
            let jid = c.jid.to_non_ad_string();
            let (lid, pn) = if c.jid.is_lid() {
                (Some(jid.clone()), a.pn_jid.clone())
            } else {
                (a.lid_jid.clone(), Some(jid.clone()))
            };
            let learned = match (lid, pn) {
                (Some(lid), Some(pn)) => s.data.lock().unwrap().learn_lid(&lid, &pn),
                _ => false,
            };
            if learned {
                s.merge_lid_chats();
            }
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
        Event::PinUpdate(p) => {
            let mut data = s.data.lock().unwrap();
            let id = data.chat_id(&p.jid.to_non_ad_string());
            data.chat_mut(&id).pinned = p.action.pinned.unwrap_or(false);
            drop(data);
            s.changed();
        }
        Event::MuteUpdate(m) => {
            let until = mute_until(m.action.muted.unwrap_or(false), m.action.mute_end_timestamp);
            let mut data = s.data.lock().unwrap();
            let id = data.chat_id(&m.jid.to_non_ad_string());
            data.chat_mut(&id).muted_until = until;
            drop(data);
            s.changed();
        }
        Event::LabelEditUpdate(_) | Event::LabelAssociationUpdate(_) => refresh_labels(s, client),
        Event::FavoritesUpdate(f) => {
            let mut data = s.data.lock().unwrap();
            let ids: Vec<String> =
                f.action.favorites.iter().filter_map(|x| x.id.as_deref()).map(|j| data.chat_id(j)).collect();
            log::info!("Favoriler listesi: {} sohbet", ids.len());
            if data.favorite_chats != ids {
                data.favorite_chats = ids;
                drop(data);
                s.changed();
            }
        }
        Event::ArchiveUpdate(a) => {
            let mut data = s.data.lock().unwrap();
            let id = data.chat_id(&a.jid.to_non_ad_string());
            data.chat_mut(&id).archived = a.action.archived.unwrap_or(false);
            drop(data);
            s.changed();
        }
        Event::MarkChatAsReadUpdate(r) => {
            let mut data = s.data.lock().unwrap();
            let id = data.chat_id(&r.jid.to_non_ad_string());
            if r.action.read.unwrap_or(true) {
                // Read on the phone: no receipt needed from us any more.
                data.mark_read(&id);
            } else {
                let c = data.chat_mut(&id);
                c.unread = c.unread.max(1);
            }
            drop(data);
            s.changed();
        }
        // A snapshot replay (star sync) repeats old deletes: never act on them.
        Event::DeleteChatUpdate(d) if d.from_full_sync => {}
        Event::DeleteMessageForMeUpdate(d) if d.from_full_sync => {}
        Event::DeleteChatUpdate(d) => {
            let mut data = s.data.lock().unwrap();
            let id = data.chat_id(&d.jid.to_non_ad_string());
            data.delete_chat(&id);
            drop(data);
            s.changed();
        }
        Event::StarUpdate(u) => {
            let chat = s.data.lock().unwrap().chat_id(&u.chat_jid.to_non_ad_string());
            let on = u.action.starred.unwrap_or(false);
            crate::star::from_phone(s, &chat, &u.message_id, on, u.timestamp.as_secs());
        }
        Event::DeleteMessageForMeUpdate(d) => {
            let mut data = s.data.lock().unwrap();
            let id = data.chat_id(&d.chat_jid.to_non_ad_string());
            data.delete_for_me(&id, &d.message_id);
            drop(data);
            s.changed();
        }
        Event::Receipt(r) => {
            let ack = match r.r#type {
                ReceiptType::Delivered => store::ACK_DELIVERED,
                ReceiptType::Read | ReceiptType::Played => store::ACK_READ,
                ReceiptType::ReadSelf | ReceiptType::PlayedSelf => {
                    // We read these on another device.
                    let mut data = s.data.lock().unwrap();
                    let id = data.chat_id(&chat_key(&r.source));
                    data.mark_read(&id);
                    drop(data);
                    s.changed();
                    return;
                }
                _ => return,
            };
            let ids: Vec<String> = r.message_ids.iter().map(|i| i.to_string()).collect();
            let id = s.data.lock().unwrap().chat_id(&chat_key(&r.source));
            // Not while holding the data: saving locks the database first.
            crate::receipts::record(s, &id, &ids, &r.source.sender.to_non_ad_string(), ack, r.timestamp.as_secs());
            let mut data = s.data.lock().unwrap();
            if data.apply_receipt(&id, &ids, ack) {
                drop(data);
                s.changed();
            }
        }
        Event::ChatPresence(p) => {
            let mut data = s.data.lock().unwrap();
            let chat = data.chat_id(&chat_key(&p.source));
            let who = data.names.get(&p.source.sender.to_non_ad_string()).cloned().unwrap_or_default();
            let who = data.contacts.get(&p.source.sender.to_non_ad_string()).cloned().unwrap_or(who);
            let c = data.chat_mut(&chat);
            c.typing = match p.state {
                ChatActivity::Typing | ChatActivity::RecordingAudio => {
                    Some(Typing { who, until: chrono::Utc::now().timestamp() + 8 })
                }
                _ => None,
            };
            drop(data);
            s.changed();
        }
        Event::Presence(p) => {
            let text = match p.status {
                PresenceStatus::Available => "çevrimiçi".to_string(),
                _ => match p.last_seen {
                    Some(t) => crate::ui::last_seen(t.as_secs()),
                    None => String::new(),
                },
            };
            let from = s.data.lock().unwrap().chat_id(&p.from.to_non_ad_string());
            s.presence.lock().unwrap().insert(from, text);
            s.changed();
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
        Event::Messages(batch) => on_messages(s, batch, client),
        Event::IncomingCall(c) => crate::call::on_incoming(s, client, c),
        Event::MissedCall(m) => crate::call::on_missed(s, client, &m.call_id),
        Event::CallEndedElsewhere(e) => crate::call::on_elsewhere(s, client, &e.call_id),
        Event::FavoriteStickerUpdate(u) => {
            let (s, client) = (s.clone(), client.clone());
            let (hash, action) = (u.filehash.clone(), (*u.action).clone());
            tokio::spawn(async move { crate::media::favorite_sticker(s, client, hash, action).await });
        }
        Event::HistorySync(h) => {
            let Some(hs) = h.get() else { return };
            on_history_sync(s, hs, client.pn().map(|j| j.to_non_ad_string()));
        }
        _ => {}
    }
}

static LABELS_PENDING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Reads the phone's chat lists (labels) and who is in them from the
/// library's synced store. Changes come in bursts, so one read follows
/// a short pause.
fn refresh_labels(s: &Arc<Shared>, client: &Arc<Client>) {
    if LABELS_PENDING.swap(true, Ordering::SeqCst) {
        return;
    }
    let (s, client) = (s.clone(), client.clone());
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(2)).await;
        LABELS_PENDING.store(false, Ordering::SeqCst);
        let view = match client.labels().view().await {
            Ok(v) => v,
            Err(e) => {
                log::warn!("Listeler (etiketler) okunamadı: {e}");
                return;
            }
        };
        let mut labels: Vec<_> = view
            .labels
            .iter()
            .filter(|l| l.is_active != Some(false) && !l.name.trim().is_empty())
            .collect();
        labels.sort_by_key(|l| l.order_index.unwrap_or(i32::MAX));
        let labels: Vec<store::Label> =
            labels.into_iter().map(|l| store::Label { id: l.id.clone(), name: l.name.clone() }).collect();
        let members: Vec<(String, String)> =
            view.memberships.iter().map(|m| (m.label_id.clone(), m.chat_jid.to_non_ad_string())).collect();
        log::info!(
            "Listeler (etiketler): {} liste, {} sohbet bağı, durum={:?}",
            labels.len(),
            members.len(),
            view.sync_state
        );
        if s.data.lock().unwrap().set_labels(labels, &members) {
            s.changed();
        }
    });
}

async fn set_presence(client: &Client, online: bool) -> Result<(), String> {
    let r = if online { client.presence().set_available().await } else { client.presence().set_unavailable().await };
    r.map_err(|e| e.to_string())
}

/// WhatsApp's mute end is in milliseconds; -1 (or 0 while muted) means
/// "always".
pub fn mute_until(muted: bool, end_ms: Option<i64>) -> i64 {
    if !muted {
        return 0;
    }
    match end_ms {
        Some(ms) if ms > 0 => ms / 1000,
        _ => i64::MAX,
    }
}

/// What an incoming message means for the chat.
#[derive(Debug, PartialEq)]
pub enum Inbound {
    /// A message to show.
    Show { text: String, media: &'static str, thumb: Option<Vec<u8>>, quote: Option<(String, String, String)> },
    Reaction { target: String, emoji: String },
    Revoke { target: String },
    Edit { target: String, text: String },
    Pin { target: String, pinned: bool },
    /// The chat's disappearing-messages timer changed (seconds, 0 = off).
    Ephemeral { secs: u32 },
    /// An encrypted poll vote for the poll with id `target`.
    Vote { target: String, payload: Vec<u8>, iv: Vec<u8> },
    Ignore,
}

/// "📷 Tek seferlik fotoğraf" and the like.
pub fn view_once_text(base: &wa::Message) -> String {
    if base.video_message.is_set() {
        "🎥 Tek seferlik video".into()
    } else if base.audio_message.is_set() {
        "🎤 Tek seferlik ses kaydı".into()
    } else {
        "📷 Tek seferlik fotoğraf".into()
    }
}

/// Timer of a disappearing message, from its content (seconds, 0 if none).
pub fn expiration_of(msg: &wa::Message) -> u32 {
    context_info(msg.get_base_message()).and_then(|c| c.expiration).unwrap_or(0)
}

/// The poll in a message, whichever version of the poll message it uses.
pub fn poll_creation(base: &wa::Message) -> Option<&wa::message::PollCreationMessage> {
    [
        &base.poll_creation_message,
        &base.poll_creation_message_v2,
        &base.poll_creation_message_v3,
        &base.poll_creation_message_v5,
        &base.poll_creation_message_v6,
    ]
    .into_iter()
    .find_map(|p| p.as_option())
}

/// Options and secret of a poll message. `creator` is filled in by the caller.
pub fn poll_of(msg: &wa::Message) -> Option<store::Poll> {
    let p = poll_creation(msg.get_base_message())?;
    let secret = [msg, msg.get_base_message()]
        .into_iter()
        .find_map(|m| m.message_context_info.as_option().and_then(|c| c.message_secret.clone()))
        .unwrap_or_default();
    Some(store::Poll {
        options: p.options.iter().filter_map(|o| o.option_name.clone()).collect(),
        selectable: p.selectable_options_count.unwrap_or(0),
        secret,
        ..Default::default()
    })
}

/// Map link for a place. OpenStreetMap, so no account or tracking is needed.
pub fn map_url(lat: f64, lon: f64) -> String {
    format!("https://www.openstreetmap.org/?mlat={lat:.6}&mlon={lon:.6}#map=16/{lat:.6}/{lon:.6}")
}

/// Phone number and WhatsApp JID from a vCard's first TEL line
/// ("TEL;type=CELL;waid=905551112233:+90 555 111 22 33").
pub fn vcard_phone(vcard: &str) -> (String, String) {
    for line in vcard.lines() {
        let line = line.trim();
        if !line.to_ascii_uppercase().starts_with("TEL") && !line.contains(".TEL") {
            continue;
        }
        let Some((params, number)) = line.split_once(':') else { continue };
        let waid = params
            .split(';')
            .find_map(|p| p.trim().strip_prefix("waid=").or_else(|| p.trim().strip_prefix("WAID=")))
            .filter(|w| !w.is_empty() && w.chars().all(|c| c.is_ascii_digit()));
        let jid = waid.map(|w| format!("{w}@s.whatsapp.net")).unwrap_or_default();
        return (number.trim().to_string(), jid);
    }
    (String::new(), String::new())
}

/// Link preview, place or contact in a message, and the small picture that
/// came with it.
pub fn card_of(msg: &wa::Message) -> Option<(store::Card, Option<Vec<u8>>)> {
    let base = msg.get_base_message();
    let s = |v: &Option<String>| v.clone().unwrap_or_default().trim().to_string();
    if let Some(e) = base.extended_text_message.as_option() {
        let url = s(&e.matched_text);
        let title = s(&e.title);
        let thumb = e.jpeg_thumbnail.clone().filter(|t| !t.is_empty());
        if url.is_empty() || (title.is_empty() && thumb.is_none()) {
            return None;
        }
        let url = if url.contains("://") { url } else { format!("https://{url}") };
        return Some((store::Card { kind: "link".into(), title, body: s(&e.description), url, ..Default::default() }, thumb));
    }
    if let Some(l) = base.location_message.as_option() {
        let (lat, lon) = (l.degrees_latitude.unwrap_or(0.0), l.degrees_longitude.unwrap_or(0.0));
        let name = s(&l.name);
        let address = s(&l.address);
        let card = store::Card {
            kind: "location".into(),
            title: if name.is_empty() { "Konum".into() } else { name },
            body: if address.is_empty() { format!("{lat:.5}, {lon:.5}") } else { address },
            url: map_url(lat, lon),
            ..Default::default()
        };
        return Some((card, l.jpeg_thumbnail.clone().filter(|t| !t.is_empty())));
    }
    if let Some(l) = base.live_location_message.as_option() {
        let (lat, lon) = (l.degrees_latitude.unwrap_or(0.0), l.degrees_longitude.unwrap_or(0.0));
        let card = store::Card {
            kind: "location".into(),
            title: "Canlı konum".into(),
            body: s(&l.caption),
            url: map_url(lat, lon),
            ..Default::default()
        };
        return Some((card, l.jpeg_thumbnail.clone().filter(|t| !t.is_empty())));
    }
    let contacts: Vec<&wa::message::ContactMessage> = match (base.contact_message.as_option(), base.contacts_array_message.as_option()) {
        (Some(c), _) => vec![c],
        (None, Some(a)) => a.contacts.iter().collect(),
        _ => Vec::new(),
    };
    let first = contacts.first()?;
    let (phone, jid) = vcard_phone(first.vcard.as_deref().unwrap_or(""));
    Some((
        store::Card {
            kind: "contact".into(),
            title: s(&first.display_name),
            body: phone,
            jid,
            more: contacts.len().saturating_sub(1) as u32,
            ..Default::default()
        },
        None,
    ))
}

/// Option names whose hashes a decrypted vote lists.
pub fn options_for_hashes(options: &[String], hashes: &[Vec<u8>]) -> Vec<String> {
    options
        .iter()
        .filter(|o| {
            let h = whatsapp_rust::wacore::poll::compute_option_hash(o);
            hashes.iter().any(|x| x.as_slice() == h)
        })
        .cloned()
        .collect()
}

pub fn classify(msg: &wa::Message) -> Inbound {
    use wa::message::pin_in_chat_message::Type as PinType;
    use wa::message::protocol_message::Type as ProtoType;

    let base = msg.get_base_message();
    if let Some(r) = base.reaction_message.as_option() {
        let target = r.key.as_option().and_then(|k| k.id.clone()).unwrap_or_default();
        if target.is_empty() {
            return Inbound::Ignore;
        }
        return Inbound::Reaction { target, emoji: r.text.clone().unwrap_or_default() };
    }
    if let Some(p) = base.protocol_message.as_option() {
        let target = p.key.as_option().and_then(|k| k.id.clone()).unwrap_or_default();
        return match p.r#type {
            Some(ProtoType::REVOKE) if !target.is_empty() => Inbound::Revoke { target },
            Some(ProtoType::EPHEMERAL_SETTING) => Inbound::Ephemeral { secs: p.ephemeral_expiration.unwrap_or(0) },
            Some(ProtoType::MESSAGE_EDIT) if !target.is_empty() => {
                match p.edited_message.as_option().and_then(describe) {
                    Some(text) => Inbound::Edit { target, text },
                    None => Inbound::Ignore,
                }
            }
            _ => Inbound::Ignore,
        };
    }
    if let Some(p) = base.pin_in_chat_message.as_option() {
        let target = p.key.as_option().and_then(|k| k.id.clone()).unwrap_or_default();
        return match (p.r#type, target.is_empty()) {
            (Some(PinType::PIN_FOR_ALL), false) => Inbound::Pin { target, pinned: true },
            (Some(PinType::UNPIN_FOR_ALL), false) => Inbound::Pin { target, pinned: false },
            _ => Inbound::Ignore,
        };
    }
    if let Some(u) = base.poll_update_message.as_option() {
        let target = u.poll_creation_message_key.as_option().and_then(|k| k.id.clone()).unwrap_or_default();
        let vote = u.vote.as_option();
        let payload = vote.and_then(|v| v.enc_payload.clone()).unwrap_or_default();
        let iv = vote.and_then(|v| v.enc_iv.clone()).unwrap_or_default();
        if target.is_empty() || payload.is_empty() {
            return Inbound::Ignore;
        }
        return Inbound::Vote { target, payload, iv };
    }
    if msg.is_view_once() {
        // Shown only as a note: the photo itself is for the phone, and
        // nothing of it (not even the preview) is kept here.
        let text = view_once_text(base);
        let quote = context_info(base).and_then(|c| {
            let id = c.stanza_id.clone().filter(|i| !i.is_empty())?;
            let text = c.quoted_message.as_option().and_then(describe).unwrap_or_default();
            Some((id, c.participant.clone().unwrap_or_default(), text))
        });
        return Inbound::Show { text, media: "view-once", thumb: None, quote };
    }
    if is_paired_child(base) {
        return Inbound::Ignore;
    }
    let Some(text) = describe(msg) else { return Inbound::Ignore };
    let (media, thumb) = if let Some(i) = base.image_message.as_option() {
        ("image", i.jpeg_thumbnail.clone())
    } else if let Some(v) = base.video_message.as_option() {
        ("video", v.jpeg_thumbnail.clone())
    } else if base.audio_message.is_set() {
        ("audio", None)
    } else if let Some(d) = base.document_message.as_option() {
        ("document", d.jpeg_thumbnail.clone())
    } else if base.sticker_message.is_set() {
        ("sticker", None)
    } else if poll_creation(base).is_some() {
        ("poll", None)
    } else {
        ("", None)
    };
    let quote = context_info(base).and_then(|c| {
        let id = c.stanza_id.clone().filter(|i| !i.is_empty())?;
        let text = c.quoted_message.as_option().and_then(describe).unwrap_or_default();
        Some((id, c.participant.clone().unwrap_or_default(), text))
    });
    Inbound::Show { text, media, thumb: thumb.filter(|t| !t.is_empty()), quote }
}

/// A photo or video sent in HD goes out twice: a normal-quality parent and,
/// a moment later, the HD copy as its child. WhatsApp shows only the parent,
/// so the child is not shown here either.
pub fn is_paired_child(base: &wa::Message) -> bool {
    use wa::context_info::PairedMediaType as P;
    matches!(
        context_info(base).and_then(|c| c.paired_media_type),
        Some(
            P::HD_VIDEO_CHILD
                | P::HD_IMAGE_CHILD
                | P::MOTION_PHOTO_CHILD
                | P::HEVC_VIDEO_CHILD
                | P::AV1_VIDEO_CHILD
                | P::STREAMED_VIDEO_CHILD
                | P::ORIGINAL_VIDEO_CHILD
                | P::ORIGINAL_IMAGE_CHILD
        )
    )
}

/// The id of the normal-quality message an HD copy belongs to, when the
/// copy names it (in its association, possibly under the child wrapper).
pub fn hd_parent_id(msg: &wa::Message) -> Option<String> {
    let mut current = Some(msg);
    for _ in 0..4 {
        let m = current?;
        let id = m
            .message_context_info
            .as_option()
            .and_then(|c| c.message_association.as_option())
            .and_then(|a| a.parent_message_key.as_option())
            .and_then(|k| k.id.clone())
            .filter(|i| !i.is_empty());
        if id.is_some() {
            return id;
        }
        current = m
            .associated_child_message
            .as_option()
            .and_then(|f| f.message.as_option())
            .or_else(|| m.device_sent_message.as_option().and_then(|d| d.message.as_option()));
    }
    None
}

/// Links the HD copy `msg` of a photo or video to the message it belongs to:
/// its file info is kept as `<parent>.hd.pb`, so the bubble shows the
/// normal one with an "HD" badge and opening it fetches the HD file.
/// Without an association, the nearest same kind of media from the same
/// sender within a minute is taken. Returns false when no parent is known.
#[allow(clippy::too_many_arguments)]
pub fn attach_hd(
    s: &Shared,
    data: &store::Data,
    chat: &str,
    msg: &wa::Message,
    from_me: bool,
    sender: &str,
    ts: i64,
    own_id: &str,
) -> bool {
    let base = msg.get_base_message();
    let kind = if base.image_message.is_set() { "image" } else { "video" };
    let dir = s.media_dir();
    let parent = hd_parent_id(msg).or_else(|| {
        let c = data.chats.get(chat)?;
        c.msgs
            .iter()
            .filter(|m| {
                m.media == kind
                    && m.id != own_id
                    && m.from_me == from_me
                    && (from_me || m.sender_id.is_empty() || m.sender_id == sender)
                    && (m.ts - ts).abs() <= 60
                    && !crate::media::hd_pb(&dir, &m.id).is_file()
            })
            .min_by_key(|m| (m.ts - ts).abs())
            .map(|m| m.id.clone())
    });
    let Some(parent) = parent.filter(|p| !media_stem(p).is_empty()) else { return false };
    let _ = std::fs::create_dir_all(&dir);
    let ok = std::fs::write(crate::media::hd_pb(&dir, &parent), base.encode_to_vec()).is_ok();
    crate::media::HD_LINKED.fetch_add(1, Ordering::Relaxed);
    ok
}

/// HD copies saved as messages of their own by earlier versions: linked to
/// their parents and taken out of the chat.
fn fold_stored_hd(s: &Arc<Shared>) {
    let dir = s.media_dir();
    let mut data = s.data.lock().unwrap();
    let children: Vec<(String, Msg, wa::Message)> = data
        .chats
        .iter()
        .flat_map(|(chat, c)| c.msgs.iter().map(move |m| (chat, m)))
        .filter(|(_, m)| matches!(m.media.as_str(), "image" | "video") && !m.deleted)
        .filter_map(|(chat, m)| {
            let raw = std::fs::read(dir.join(format!("{}.pb", media_stem(&m.id)))).ok()?;
            let msg = wa::Message::decode(&mut raw.as_slice()).ok()?;
            is_paired_child(msg.get_base_message()).then(|| (chat.clone(), m.clone(), msg))
        })
        .collect();
    let mut changed = false;
    for (chat, m, msg) in children {
        if attach_hd(s, &data, &chat, &msg, m.from_me, &m.sender_id, m.ts, &m.id) {
            data.delete_for_me(&chat, &m.id);
            changed = true;
        }
    }
    drop(data);
    if changed {
        s.changed();
    }
}

/// WhatsApp shows "Forwarded many times" from this score on.
pub const FORWARDED_MANY: u8 = 5;

/// How often a message was passed on before it reached us: 0 when it was
/// not forwarded, else WhatsApp's forwarding score (at least 1).
pub fn forward_score(msg: &wa::Message) -> u8 {
    let Some(c) = context_info(msg.get_base_message()) else { return 0 };
    let score = c.forwarding_score.unwrap_or(0);
    if c.is_forwarded.unwrap_or(false) || score > 0 {
        score.clamp(1, u8::MAX as u32) as u8
    } else {
        0
    }
}

pub fn context_info(base: &wa::Message) -> Option<&wa::ContextInfo> {
    let candidates = [
        base.extended_text_message.as_option().and_then(|m| m.context_info.as_option()),
        base.image_message.as_option().and_then(|m| m.context_info.as_option()),
        base.video_message.as_option().and_then(|m| m.context_info.as_option()),
        base.audio_message.as_option().and_then(|m| m.context_info.as_option()),
        base.document_message.as_option().and_then(|m| m.context_info.as_option()),
        base.sticker_message.as_option().and_then(|m| m.context_info.as_option()),
    ];
    candidates.into_iter().flatten().next()
}

/// Turns a message into a line of text for the UI, or `None` for messages
/// that are not shown (reactions, receipts, protocol messages…).
pub fn describe(msg: &wa::Message) -> Option<String> {
    let base = msg.get_base_message();
    if let Some(t) = base.text_content() {
        return Some(t.to_string());
    }
    let caption = base.get_caption().filter(|c| !c.is_empty());
    let with = |label: &str| match caption {
        Some(c) => format!("{label} {c}"),
        None => label.to_string(),
    };
    if base.image_message.is_set() {
        return Some(with("📷 Fotoğraf"));
    }
    if base.video_message.is_set() {
        return Some(with("🎥 Video"));
    }
    if base.audio_message.is_set() {
        return Some("🎤 Ses kaydı".into());
    }
    if let Some(d) = base.document_message.as_option() {
        let name = d.file_name.clone().filter(|n| !n.is_empty()).unwrap_or_else(|| "Belge".into());
        return Some(with(&format!("📄 {name}")));
    }
    if base.sticker_message.is_set() {
        return Some("Çıkartma".into());
    }
    if let Some(l) = base.location_message.as_option() {
        let name = l.name.clone().or_else(|| l.address.clone()).filter(|n| !n.trim().is_empty());
        return Some(name.map_or_else(|| "📍 Konum".into(), |n| format!("📍 {}", n.trim())));
    }
    if base.live_location_message.is_set() {
        return Some("📍 Canlı konum".into());
    }
    if let Some(a) = base.contacts_array_message.as_option() {
        return Some(format!("👤 {} kişi", a.contacts.len()));
    }
    if let Some(c) = base.contact_message.as_option() {
        let name = c.display_name.clone().unwrap_or_default();
        return Some(format!("👤 {name}").trim_end().to_string());
    }
    if let Some(p) = poll_creation(base) {
        return Some(format!("📊 {}", p.name.clone().unwrap_or_default()).trim_end().to_string());
    }
    None
}

pub fn hidden_chat(id: &str) -> bool {
    id.ends_with("@broadcast") || id.ends_with("@newsletter") || id.is_empty()
}

/// Records the phone numbers WhatsApp sends along with LID addresses: of
/// the chat partner and of a group message's sender. Returns whether any
/// was new.
pub fn learn_source(data: &mut store::Data, src: &MessageSource) -> bool {
    let mut learned = false;
    if !src.is_group && src.chat.is_lid() {
        let alt = if src.is_from_me { src.recipient_alt.as_ref() } else { src.sender_alt.as_ref() };
        if let Some(alt) = alt.filter(|j| j.is_pn()) {
            learned |= data.learn_lid(&src.chat.to_non_ad_string(), &alt.to_non_ad_string());
        }
    }
    if src.sender.is_lid()
        && let Some(alt) = src.sender_alt.as_ref().filter(|j| j.is_pn())
    {
        learned |= data.learn_lid(&src.sender.to_non_ad_string(), &alt.to_non_ad_string());
    }
    learned
}

/// Name for someone known only by JID: their number, or for a LID whose
/// number is unknown a short tag that does not look like a phone number.
pub fn fallback_name(data: &store::Data, jid: &str) -> String {
    let resolved = data.resolve(jid);
    let user = resolved.split(['@', ':']).next().unwrap_or("");
    if resolved.ends_with("@lid") {
        format!("Kişi #{}", &user[user.len().saturating_sub(4)..])
    } else {
        format!("+{user}")
    }
}

/// Prefers the phone-number form of a 1:1 chat, so the same person does not
/// show up twice (once by phone number, once by LID). Callers map the result
/// through [`store::Data::chat_id`] for LIDs whose number was learned before.
pub fn chat_key(src: &MessageSource) -> String {
    if !src.is_group && src.chat.is_lid() {
        let alt = if src.is_from_me { src.recipient_alt.as_ref() } else { src.sender_alt.as_ref() };
        if let Some(alt) = alt.filter(|j| j.is_pn()) {
            return alt.to_non_ad_string();
        }
    }
    src.chat.to_non_ad_string()
}

/// File-name-safe form of a message id.
pub fn media_stem(id: &str) -> String {
    id.chars().filter(|c| c.is_ascii_alphanumeric()).take(64).collect()
}

/// The message's card, with its picture saved as `<id>.card.jpg`.
fn card_with_thumb(s: &Shared, id: &str, msg: &wa::Message) -> Option<Box<store::Card>> {
    let (card, thumb) = card_of(msg)?;
    if let Some(t) = thumb {
        let stem = media_stem(id);
        if !stem.is_empty() {
            let dir = s.media_dir();
            let _ = std::fs::create_dir_all(&dir);
            let _ = std::fs::write(dir.join(format!("{stem}.card.jpg")), t);
        }
    }
    Some(Box::new(card))
}

fn save_media(s: &Shared, id: &str, msg: &wa::Message, thumb: Option<&[u8]>) -> bool {
    let stem = media_stem(id);
    if stem.is_empty() {
        return false;
    }
    let dir = s.media_dir();
    let _ = std::fs::create_dir_all(&dir);
    // Kept so the full file can be downloaded later on click.
    let _ = std::fs::write(dir.join(format!("{stem}.pb")), msg.get_base_message().encode_to_vec());
    match thumb {
        Some(t) => std::fs::write(dir.join(format!("{stem}.jpg")), t).is_ok(),
        None => false,
    }
}

async fn open_media(s: &Arc<Shared>, client: &Client, chat: &str, id: &str) -> Result<(), String> {
    // Fetched already (photos arrive by themselves): open that copy.
    let (on_disk, hd) = {
        let mut data = s.data.lock().unwrap();
        let dir = s.media_dir();
        match data.msg_mut(chat, id) {
            Some(m) => (crate::media::view_file(&dir, m), crate::media::has_hd(&dir, m)),
            None => (None, false),
        }
    };
    if let Some(path) = on_disk {
        return opener::open(&path).map_err(|e| e.to_string());
    }
    if hd {
        let path = crate::media::download_best(s, client, chat, id).await?;
        return opener::open(&path).map_err(|e| e.to_string());
    }
    let stem = media_stem(id);
    let raw = std::fs::read(s.media_dir().join(format!("{stem}.pb"))).map_err(|_| "dosya bilgisi yok")?;
    let msg = wa::Message::decode(&mut raw.as_slice()).map_err(|e| e.to_string())?;
    let (bytes, ext, name) = if let Some(i) = msg.image_message.as_option() {
        (client.download(i, Default::default()).await, "jpg", None)
    } else if let Some(v) = msg.video_message.as_option() {
        (client.download(v, Default::default()).await, "mp4", None)
    } else if let Some(a) = msg.audio_message.as_option() {
        (client.download(a, Default::default()).await, "ogg", None)
    } else if let Some(d) = msg.document_message.as_option() {
        (client.download(d, Default::default()).await, "bin", d.file_name.clone())
    } else if let Some(st) = msg.sticker_message.as_option() {
        (client.download(st, Default::default()).await, "webp", None)
    } else {
        return Err("desteklenmeyen medya".into());
    };
    s.toast("İndiriliyor…");
    let bytes = bytes.map_err(|e| e.to_string())?;
    let dir = dirs::download_dir().unwrap_or_else(|| s.media_dir()).join("Hafif");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let file = name
        .map(|n| n.replace(['/', '\\', ':'], "_"))
        .unwrap_or_else(|| format!("{stem}.{ext}"));
    let path = dir.join(file);
    std::fs::write(&path, bytes).map_err(|e| e.to_string())?;
    let _ = chat;
    opener::open(&path).map_err(|e| e.to_string())
}

/// Media details of a message (size, picture shape, document name, voice
/// note), on top of defaults.
pub fn media_fields(msg: &wa::Message) -> Msg {
    let base = msg.get_base_message();
    let s = |v: &Option<String>| v.clone().unwrap_or_default();
    if let Some(a) = base.audio_message.as_option() {
        return Msg {
            voice: a.ptt.unwrap_or(false),
            seconds: a.seconds.unwrap_or(0),
            waveform: a.waveform.clone().unwrap_or_default(),
            mime: s(&a.mimetype),
            size: a.file_length.unwrap_or(0),
            ..Default::default()
        };
    }
    if let Some(i) = base.image_message.as_option() {
        return Msg {
            mime: s(&i.mimetype),
            size: i.file_length.unwrap_or(0),
            width: i.width.unwrap_or(0),
            height: i.height.unwrap_or(0),
            ..Default::default()
        };
    }
    if let Some(v) = base.video_message.as_option() {
        return Msg {
            mime: s(&v.mimetype),
            size: v.file_length.unwrap_or(0),
            width: v.width.unwrap_or(0),
            height: v.height.unwrap_or(0),
            seconds: v.seconds.unwrap_or(0),
            ..Default::default()
        };
    }
    if let Some(d) = base.document_message.as_option() {
        return Msg {
            mime: s(&d.mimetype),
            size: d.file_length.unwrap_or(0),
            file_name: d.file_name.clone().or_else(|| d.title.clone()).unwrap_or_default(),
            ..Default::default()
        };
    }
    if let Some(st) = base.sticker_message.as_option() {
        return Msg {
            sticker_sound: sticker_audio(st).is_some(),
            mime: s(&st.mimetype),
            size: st.file_length.unwrap_or(0),
            width: st.width.unwrap_or(0),
            height: st.height.unwrap_or(0),
            ..Default::default()
        };
    }
    Msg::default()
}

/// The sound of a sticker that has one.
pub fn sticker_audio(st: &wa::message::StickerMessage) -> Option<&wa::message::AudioMessage> {
    match &st.audio {
        Some(wa::message::sticker_message::Audio::AudioMessage(a)) => Some(a),
        _ => None,
    }
}

/// Makes sure the voice note's Ogg file is in the media folder, downloading
/// it the first time.
async fn fetch_voice(s: &Shared, client: &Client, id: &str) -> Result<(), String> {
    let path = crate::voice_ui::ogg_path(s, id);
    if path.is_file() {
        return Ok(());
    }
    let stem = media_stem(id);
    let raw = std::fs::read(s.media_dir().join(format!("{stem}.pb"))).map_err(|_| "Ses kaydı bilgisi yok")?;
    let msg = wa::Message::decode(&mut raw.as_slice()).map_err(|e| e.to_string())?;
    let base = msg.get_base_message();
    let a = base
        .audio_message
        .as_option()
        .or_else(|| base.sticker_message.as_option().and_then(sticker_audio))
        .ok_or("Ses kaydı değil")?;
    let bytes = client.download(a, Default::default()).await.map_err(|e| format!("İndirilemedi: {e}"))?;
    std::fs::write(&path, bytes).map_err(|e| e.to_string())
}

async fn send_voice(s: Arc<Shared>, client: Arc<Client>, chat: String, pcm: Vec<f32>) {
    let local_id = format!("local-{}", chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default());
    let encoded = tokio::task::spawn_blocking(move || crate::voice_ui::encode(&pcm)).await;
    let Ok(Ok(note)) = encoded else {
        s.toast("Ses kaydı hazırlanamadı");
        return;
    };
    let _ = std::fs::create_dir_all(s.media_dir());
    let _ = std::fs::write(crate::voice_ui::ogg_path(&s, &local_id), &note.ogg);
    s.data.lock().unwrap().add_msg(&chat, note.msg(&local_id, store::ACK_PENDING));
    s.changed();

    let result: Result<String, String> = async {
        let _: Jid = chat.parse().map_err(|e| format!("{e}"))?;
        let up = client
            .upload(note.ogg.clone(), whatsapp_rust::download::MediaType::Audio, Default::default())
            .await
            .map_err(|e| e.to_string())?;
        let mut a = wa::message::AudioMessage::default();
        a.url = Some(up.url);
        a.direct_path = Some(up.direct_path);
        a.mimetype = Some(crate::voice::MIME.into());
        a.media_key = Some(up.media_key.to_vec());
        a.file_sha256 = Some(up.file_sha256.to_vec());
        a.file_enc_sha256 = Some(up.file_enc_sha256.to_vec());
        a.file_length = Some(up.file_length);
        a.media_key_timestamp = Some(up.media_key_timestamp);
        a.streaming_sidecar = up.streaming_sidecar;
        a.seconds = Some(note.seconds);
        a.ptt = Some(true);
        a.waveform = Some(note.waveform.clone());
        let mut message = wa::Message::default();
        message.audio_message = MessageField::some(a);
                let r = send_to_chat(&s, &client, &chat, message).await?;
        Ok(r.message_id.to_string())
    }
    .await;

    {
        let mut data = s.data.lock().unwrap();
        match result {
            Ok(id) => {
                data.confirm_sent(&chat, &local_id, &id);
                let _ = std::fs::rename(crate::voice_ui::ogg_path(&s, &local_id), crate::voice_ui::ogg_path(&s, &id));
            }
            Err(e) => {
                log::warn!("voice send failed: {e}");
                data.mark_failed(&chat, &local_id);
            }
        }
    }
    s.changed();
}

fn on_messages(s: &Arc<Shared>, batch: &MessageBatch, client: &Arc<Client>) {
    let live = matches!(batch.origin, BatchOrigin::Live);
    let current = s.current.lock().unwrap().clone();
    let focused = s.focused.load(Ordering::Relaxed);
    let now = chrono::Utc::now().timestamp();
    let mut notify = Vec::new();
    let mut read_now = Vec::new();
    let mut answer = Vec::new();
    let mut translate_now = Vec::new();
    let mut learned = false;
    let mut votes = Vec::new();
    for m in batch.iter() {
        let info = &m.info;
        if info.is_status_stanza {
            let (author, key, from_me) = {
                let mut data = s.data.lock().unwrap();
                learned |= learn_source(&mut data, &info.source);
                let author = info.source.sender.to_non_ad_string();
                let key = match info.source.sender_alt.as_ref().filter(|j| j.is_pn()) {
                    Some(pn) => pn.to_non_ad_string(),
                    None => data.chat_id(&author),
                };
                (author, key, info.source.is_from_me)
            };
            crate::status::incoming(s, &m.message, &info.id.to_string(), &author, &key, &info.push_name.to_string(), from_me, info.timestamp.as_secs());
            continue;
        }
        let chat_id = {
            let mut data = s.data.lock().unwrap();
            learned |= learn_source(&mut data, &info.source);
            data.chat_id(&chat_key(&info.source))
        };
        if hidden_chat(&chat_id) {
            continue;
        }
        let from_me = info.source.is_from_me;
        let sender_id = info.source.sender.to_non_ad_string();
        let by = if from_me { String::new() } else { sender_id.clone() };
        if is_paired_child(m.message.get_base_message()) {
            let data = s.data.lock().unwrap();
            if attach_hd(s, &data, &chat_id, &m.message, from_me, &sender_id, info.timestamp.as_secs() as i64, "") {
                drop(data);
                s.changed();
            }
            continue;
        }
        let inbound = classify(&m.message);
        let mut data = s.data.lock().unwrap();
        match inbound {
            Inbound::Ignore => continue,
            Inbound::Reaction { target, emoji } => {
                data.react(&chat_id, &target, &by, &emoji);
                continue;
            }
            Inbound::Revoke { target } => {
                data.revoke(&chat_id, &target);
                continue;
            }
            Inbound::Edit { target, text } => {
                data.edit(&chat_id, &target, &text);
                continue;
            }
            Inbound::Pin { target, pinned } => {
                data.pin_msg(&chat_id, &target, pinned);
                continue;
            }
            Inbound::Ephemeral { secs } => {
                data.chat_mut(&chat_id).ephemeral = secs;
                continue;
            }
            Inbound::Vote { target, payload, iv } => {
                votes.push(Vote {
                    chat: chat_id.clone(),
                    poll: target,
                    voter_key: by.clone(),
                    voter: info.source.sender.clone(),
                    payload,
                    iv,
                });
                continue;
            }
            Inbound::Show { text, media, thumb, quote } => {
                let push = info.push_name.to_string();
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
                    data.names.get(&sender_id).cloned().unwrap_or_else(|| fallback_name(&data, &sender_id))
                };
                let quote = quote.map(|(id, participant, qtext)| {
                    let qsender = data
                        .contacts
                        .get(&participant)
                        .or_else(|| data.contacts.get(data.resolve(&participant)))
                        .or_else(|| data.names.get(&participant))
                        .cloned()
                        .unwrap_or_else(|| "Mesaj".into());
                    Quote { id, sender: qsender, text: qtext }
                });
                let id = info.id.to_string();
                let has_thumb = if media.is_empty() || media == "view-once" {
                    false
                } else {
                    save_media(s, &id, &m.message, thumb.as_deref())
                };
                let card = card_with_thumb(s, &id, &m.message);
                let timer = m.ephemeral_expiration.filter(|e| *e > 0).unwrap_or_else(|| expiration_of(&m.message));
                if timer > 0 {
                    data.chat_mut(&chat_id).ephemeral = timer;
                }
                let ts = info.timestamp.as_secs();
                let open_and_seen = chat_id == current && focused;
                let mentions = crate::mentions::mentioned(&m.message);
                let for_me = !from_me && crate::mentions::mentions_me(&data, &mentions);
                let shown = if mentions.is_empty() { text.clone() } else { crate::mentions::render(&data, &text, &mentions) };
                let added = data.add_msg(
                    &chat_id,
                    Msg {
                        id: id.clone(),
                        from_me,
                        sender: sender.clone(),
                        sender_id: sender_id.clone(),
                        text: text.clone(),
                        ts,
                        expires: if timer > 0 { ts + timer as i64 } else { 0 },
                        ack: store::ACK_SENT,
                        seen: from_me || !live || open_and_seen,
                        quote,
                        media: media.to_string(),
                        has_thumb,
                        forwarded: forward_score(&m.message),
                        mentions: mentions.clone(),
                        poll: poll_of(&m.message).map(|mut p| {
                            p.creator = sender_id.clone();
                            Box::new(p)
                        }),
                        card,
                        ..if media == "view-once" { Msg::default() } else { media_fields(&m.message) }
                    },
                );
                let chat = data.chat_mut(&chat_id);
                chat.typing = None;
                if !from_me && !info.source.is_group && chat.name.is_none() && !push.is_empty() {
                    chat.name = Some(push.clone());
                }
                if added && !from_me && live && !open_and_seen {
                    chat.unread += 1;
                    chat.mentioned |= for_me;
                }
                if added && media == "sticker" && live {
                    s.send(Cmd::FetchSticker { chat: chat_id.clone(), id: id.clone() });
                }
                if added
                    && live
                    && let Some(m) = chat.msgs.iter().rev().find(|m| m.id == id)
                    && crate::media::wants_auto_download(&s.media_dir(), m)
                {
                    s.send(Cmd::FetchMedia { chat: chat_id.clone(), id: id.clone() });
                }
                if added && !from_me && live && !text.trim().is_empty() && !answer.contains(&chat_id) {
                    answer.push(chat_id.clone());
                }
                if added && !from_me && live && chat.auto_translate && media.is_empty()
                    && crate::translate::worth_translating(&text)
                {
                    translate_now.push((chat_id.clone(), id.clone()));
                }
                if added && !from_me && live && open_and_seen {
                    read_now.push((id, sender_id.clone()));
                }
                // Being mentioned gets through a muted group too.
                if added && !from_me && live && !open_and_seen && (!chat.is_muted(now) || for_me) {
                    let title = if for_me {
                        format!("@ {} · {}", chat.display_name(), sender)
                    } else if chat.is_group() {
                        format!("{} · {}", chat.display_name(), sender)
                    } else {
                        chat.display_name()
                    };
                    // The sender's picture, else the chat's (a group's).
                    let media = s.media_dir();
                    let image = [sender_id.as_str(), chat_id.as_str()]
                        .into_iter()
                        .map(|c| crate::ui::avatar_path(&media, c))
                        .find(|p| p.exists());
                    notify.push((chat_id.clone(), title, shown, image));
                }
            }
        }
    }
    if learned {
        s.merge_lid_chats();
    }
    s.changed();
    for v in votes {
        let s = s.clone();
        let client = client.clone();
        tokio::spawn(async move { apply_vote(&s, &client, v).await });
    }
    if !read_now.is_empty() {
        s.send(Cmd::Read { chat: current, items: read_now });
    }
    for (chat, id) in translate_now {
        s.send(Cmd::Translate { chat, id });
    }
    for (chat, title, text, image) in notify {
        crate::notify::message(&chat, title, &text, image);
    }
    for chat in answer {
        crate::ai::on_incoming(s, &chat);
    }
}

/// A poll vote waiting to be decrypted.
struct Vote {
    chat: String,
    poll: String,
    /// Key in `Poll::votes`: "" for us, else the voter's JID.
    voter_key: String,
    voter: Jid,
    payload: Vec<u8>,
    iv: Vec<u8>,
}

async fn apply_vote(s: &Arc<Shared>, client: &Client, v: Vote) {
    let found = {
        let mut data = s.data.lock().unwrap();
        data.msg_mut(&v.chat, &v.poll).and_then(|m| m.poll.as_deref().cloned())
    };
    let Some(poll) = found else {
        log::debug!("vote for unknown poll {}", v.poll);
        return;
    };
    let Ok(creator) = poll.creator.parse::<Jid>() else { return };
    if poll.secret.is_empty() {
        log::debug!("poll {} has no secret, vote not readable", v.poll);
        return;
    }
    let ct = whatsapp_rust::PollVoteCiphertext { enc_payload: &v.payload, enc_iv: &v.iv };
    match client.polls().decrypt_vote_raw(ct, &poll.secret, &v.poll, &creator, &v.voter).await {
        Ok(hashes) => {
            let choice = options_for_hashes(&poll.options, &hashes);
            if s.data.lock().unwrap().set_vote(&v.chat, &v.poll, &v.voter_key, choice) {
                s.changed();
            }
        }
        Err(e) => log::warn!("poll vote unreadable: {e}"),
    }
}

/// WebMessageInfo.Status to our ack values.
pub fn history_ack(status: Option<i32>) -> u8 {
    match status.unwrap_or(2) {
        0 | 1 => store::ACK_SENT,
        2 => store::ACK_SENT,
        3 => store::ACK_DELIVERED,
        _ => store::ACK_READ,
    }
}

/// Archive, pin, mute and the "unread" mark as the phone had them when
/// it sent this part of the history. Later app-state changes win, since
/// they arrive afterwards.
pub(crate) fn apply_conversation_state(chat: &mut crate::store::Chat, conv: &wa::Conversation) {
    if let Some(a) = conv.archived {
        chat.archived = a;
    }
    if let Some(p) = conv.pinned {
        chat.pinned = p > 0;
    }
    if let Some(end) = conv.mute_end_time {
        let end = end as i64;
        let now = chrono::Utc::now().timestamp();
        // Sent in milliseconds; seconds are accepted too.
        let secs = if end > 100_000_000_000 { end / 1000 } else { end };
        chat.muted_until = match end {
            0 => 0,
            e if e < 0 => i64::MAX,
            _ if secs > now => secs,
            _ => 0,
        };
    }
    if conv.marked_as_unread == Some(true) {
        chat.unread = chat.unread.max(1);
    }
}

/// Messages asked from the phone at a time when scrolling past the start.
const HISTORY_PAGE: i32 = 50;

fn on_history_sync(s: &Arc<Shared>, hs: &wa::HistorySync, own: Option<String>) {
    log::info!(
        "Geçmiş senkronu: tür={:?} parça={:?} sohbet={} mesaj={}",
        hs.sync_type,
        hs.chunk_order,
        hs.conversations.len(),
        hs.conversations.iter().map(|c| c.messages.len()).sum::<usize>()
    );
    crate::status::from_history(s, hs);
    {
        let mut data = s.data.lock().unwrap();
        for m in &hs.phone_number_to_lid_mappings {
            if let (Some(pn), Some(lid)) = (m.pn_jid.as_ref(), m.lid_jid.as_ref()) {
                data.learn_lid(lid, pn);
            }
        }
        for p in &hs.pushnames {
            if let (Some(id), Some(name)) = (p.id.as_ref(), p.pushname.as_ref()) {
                data.names.insert(id.clone(), name.clone());
            }
        }
        for conv in &hs.conversations {
            let id = conv.id.clone();
            if id.ends_with("@lid")
                && let Some(pn) = conv.pn_jid.as_ref().filter(|p| !p.is_empty())
            {
                data.learn_lid(&id, pn);
            } else if let Some(lid) = conv.lid_jid.as_ref().filter(|l| !l.is_empty()) {
                data.learn_lid(lid, &id);
            }
            let id = data.chat_id(&id);
            if hidden_chat(&id) {
                continue;
            }
            let is_group = id.ends_with("@g.us");
            let name = conv
                .name
                .clone()
                .or_else(|| conv.display_name.clone())
                .filter(|n| !n.is_empty());
            let unread = conv.unread_count.unwrap_or(0) as usize;
            let mut incoming_seen = 0usize;
            // HD copies wait until their normal-quality parents are in.
            let mut hd_children = Vec::new();
            // Newest first, so the last `unread` incoming messages stay unseen.
            for hm in conv.messages.iter().rev() {
                let Some(wmi) = hm.message.as_option() else { continue };
                let Some(msg) = wmi.message.as_option() else { continue };
                let from_me = wmi.key.from_me.unwrap_or(false);
                let participant = wmi
                    .participant
                    .clone()
                    .or_else(|| wmi.key.participant.clone())
                    .unwrap_or_else(|| id.clone());
                if is_paired_child(msg.get_base_message()) {
                    let own = wmi.key.id.clone().unwrap_or_default();
                    hd_children.push((msg, from_me, participant, wmi.message_timestamp.unwrap_or(0) as i64, own));
                    continue;
                }
                let by = if from_me { String::new() } else { participant.clone() };
                match classify(msg) {
                    Inbound::Show { text, media, thumb, quote } => {
                        let sender = if from_me {
                            "Sen".to_string()
                        } else {
                            wmi.push_name
                                .clone()
                                .filter(|n| !n.is_empty())
                                .or_else(|| data.names.get(&participant).cloned())
                                .unwrap_or_else(|| fallback_name(&data, &participant))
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
                        let seen = from_me || {
                            incoming_seen += 1;
                            incoming_seen > unread
                        };
                        let has_thumb =
                            !media.is_empty() && media != "view-once" && save_media(s, &msg_id, msg, thumb.as_deref());
                        let timer = expiration_of(msg);
                        let card = card_with_thumb(s, &msg_id, msg);
                        let quote = quote.map(|(qid, p, qtext)| Quote {
                            id: qid,
                            sender: data.names.get(&p).cloned().unwrap_or_else(|| "Mesaj".into()),
                            text: qtext,
                        });
                        let poll = poll_of(msg).map(|mut p| {
                            p.creator = if from_me { own.clone().unwrap_or_default() } else { participant.clone() };
                            if p.secret.is_empty() {
                                p.secret = wmi.message_secret.clone().unwrap_or_default();
                            }
                            // Votes that came with the history are already decrypted.
                            for u in &wmi.poll_updates {
                                let Some(key) = u.poll_update_message_key.as_option() else { continue };
                                let voter = if key.from_me.unwrap_or(false) {
                                    String::new()
                                } else {
                                    let v = key.participant.clone().or_else(|| key.remote_jid.clone()).unwrap_or_default();
                                    data.resolve(&v).to_string()
                                };
                                let hashes =
                                    u.vote.as_option().map(|v| v.selected_options.clone()).unwrap_or_default();
                                let choice = options_for_hashes(&p.options, &hashes);
                                if choice.is_empty() {
                                    p.votes.remove(&voter);
                                } else {
                                    p.votes.insert(voter, choice);
                                }
                            }
                            Box::new(p)
                        });
                        let reactions: Vec<(String, String)> = wmi
                            .reactions
                            .iter()
                            .filter_map(|r| {
                                let key = r.key.as_option()?;
                                let who = if key.from_me.unwrap_or(false) {
                                    String::new()
                                } else {
                                    let v = key.participant.clone().or_else(|| key.remote_jid.clone())?;
                                    data.resolve(&v).to_string()
                                };
                                Some((who, r.text.clone().unwrap_or_default()))
                            })
                            .collect();
                        let target = msg_id.clone();
                        data.add_msg(
                            &id,
                            Msg {
                                id: msg_id,
                                poll,
                                card,
                                expires: if timer > 0 { ts + timer as i64 } else { 0 },
                                from_me,
                                sender,
                                sender_id: participant,
                                text,
                                ts,
                                ack: history_ack(wmi.status.map(|s| s as i32)),
                                seen,
                                quote,
                                media: media.to_string(),
                                has_thumb,
                                forwarded: forward_score(msg),
                                mentions: crate::mentions::mentioned(msg),
                                ..if media == "view-once" { Msg::default() } else { media_fields(msg) }
                            },
                        );
                        for (who, emoji) in reactions {
                            data.react(&id, &target, &who, &emoji);
                        }
                    }
                    Inbound::Reaction { target, emoji } => {
                        data.react(&id, &target, &by, &emoji);
                    }
                    Inbound::Revoke { target } => {
                        data.revoke(&id, &target);
                    }
                    Inbound::Edit { target, text } => {
                        data.edit(&id, &target, &text);
                    }
                    Inbound::Pin { target, pinned } => {
                        data.pin_msg(&id, &target, pinned);
                    }
                    Inbound::Vote { .. } | Inbound::Ephemeral { .. } | Inbound::Ignore => {}
                }
            }
            for (msg, from_me, participant, ts, own) in hd_children {
                if attach_hd(s, &data, &id, msg, from_me, &participant, ts, &own)
                    && !own.is_empty()
                    && data.chats.get(&id).is_some_and(|c| c.msgs.iter().any(|m| m.id == own))
                {
                    // Saved on its own by an earlier version.
                    data.delete_for_me(&id, &own);
                }
            }
            let known_name = data.names.get(&id).cloned();
            let chat = data.chat_mut(&id);
            if let Some(n) = name.or(if is_group { None } else { known_name }) {
                chat.name = Some(n);
            }
            chat.unread = chat.unread.max(unread as u32);
            if let Some(e) = conv.ephemeral_expiration {
                chat.ephemeral = e;
            }
            apply_conversation_state(chat, conv);
            if chat.last_ts == 0 {
                chat.last_ts = conv
                    .conversation_timestamp
                    .or(conv.last_msg_timestamp)
                    .unwrap_or(0) as i64;
            }
        }
    }
    s.merge_lid_chats();
    s.history_gen.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    s.changed();
}

/// WhatsApp sends the address book only once, right after linking. Ask for it
/// again once, so devices linked before this existed get names too.
/// Stars set on the phone before this computer knew about them: the star
/// collection is replayed once from the server's snapshot, which sends a
/// StarUpdate for every star still set. Deletes in that replay are ignored
/// (see `handle_event`).
async fn sync_stars(s: Arc<Shared>, client: Arc<Client>) {
    if s.data.lock().unwrap().stars_synced {
        return;
    }
    log::info!("Yıldız senkronu: telefondaki yıldızlar isteniyor");
    match resync_fully(&client, WAPatchName::RegularHigh, "Yıldız").await.then_some(()).ok_or("yarım") {
        Ok(_) => {
            s.data.lock().unwrap().stars_synced = true;
            s.changed();
            // Events may still be in flight; count a moment later.
            let s = s.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(10)).await;
                let counts = s.db.lock().unwrap().as_ref().and_then(|db| db.star_counts().ok());
                if let Some((all, missing)) = counts {
                    log::info!("Yıldız senkronu bitti: {all} yıldızlı mesaj, {missing} tanesi bu bilgisayarda yok");
                }
            });
        }
        Err(e) => log::warn!("Yıldız senkronu başarısız: {e}"),
    }
}

/// Replays one app-state collection from the start. The call itself
/// succeeds even when the collection did not come in (right after linking
/// the key to read it is often not there yet), so look at the report and
/// try again a few times. True only when it all came in.
async fn resync_fully(client: &Client, name: WAPatchName, what: &str) -> bool {
    for attempt in 1..=4u64 {
        match client.resync_app_state_collection(name).await {
            Ok(r) if r.all_synced() => return true,
            Ok(r) => log::warn!("{what} senkronu yarım kaldı (deneme {attempt}): {r:?}"),
            Err(e) => log::warn!("{what} senkronu olmadı (deneme {attempt}): {e}"),
        }
        tokio::time::sleep(Duration::from_secs(15 * attempt)).await;
    }
    false
}

/// Saved names from the phone's address book. Earlier versions marked this
/// done even when the sync came back incomplete, so `contacts_complete`
/// (not the old `contacts_synced`) says it really finished.
async fn sync_contacts(s: Arc<Shared>, client: Arc<Client>) {
    if s.data.lock().unwrap().contacts_complete {
        return;
    }
    if resync_fully(&client, WAPatchName::CriticalUnblockLow, "Kişi").await {
        let mut data = s.data.lock().unwrap();
        data.contacts_synced = true;
        data.contacts_complete = true;
        log::info!("Kişi senkronu bitti: {} kayıtlı isim", data.contacts.len());
        drop(data);
        s.changed();
    }
}

/// Favourite stickers come with the app state, which the phone sends in full
/// only right after linking. Ask for that part again once, so devices
/// linked before this existed see the favourites too.
async fn sync_stickers(s: Arc<Shared>, client: Arc<Client>) {
    if s.data.lock().unwrap().stickers_synced {
        return;
    }
    if resync_fully(&client, WAPatchName::RegularLow, "Çıkartma").await {
        s.data.lock().unwrap().stickers_synced = true;
        s.changed();
    }
}

/// Group names and which groups belong to which community.
/// Profile pictures for the most recent chats, one at a time so the
/// connection is not flooded. Each picture is asked for at most once a day.
/// Profile pictures of every chat, newest first, a few at a time.
async fn load_avatars(s: Arc<Shared>, client: Arc<Client>) {
    const AT_ONCE: usize = 6;
    let ids: Vec<String> = {
        let data = s.data.lock().unwrap();
        let mut chats: Vec<_> = data.chats.values().collect();
        chats.sort_by_key(|c| std::cmp::Reverse((!c.archived, c.pinned, c.last_ts)));
        chats.into_iter().map(|c| c.id.clone()).collect()
    };
    let queue = Arc::new(std::sync::Mutex::new(ids.into_iter()));
    let workers: Vec<_> = (0..AT_ONCE)
        .map(|_| {
            let (s, client, queue) = (s.clone(), client.clone(), queue.clone());
            tokio::spawn(async move {
                loop {
                    let next = queue.lock().unwrap().next();
                    let Some(id) = next else { break };
                    fetch_avatar(&s, &client, &id, 24 * 3600).await;
                }
            })
        })
        .collect();
    for w in workers {
        let _ = w.await;
    }
}

/// Downloads the small profile picture of a chat into media/avatars when it
/// changed. `max_age` is how long a previous check stays good.
async fn fetch_avatar(s: &Arc<Shared>, client: &Arc<Client>, chat: &str, max_age: i64) {
    use whatsapp_rust::features::ProfilePictureLookup;
    use whatsapp_rust::{ProfilePictureRequest, ProfilePictureTarget, ProfilePictureType};

    let now = chrono::Utc::now().timestamp();
    let (known, checked) = {
        let data = s.data.lock().unwrap();
        (data.avatars.get(chat).cloned(), data.avatar_checked.get(chat).copied().unwrap_or(0))
    };
    let path = crate::ui::avatar_path(&s.media_dir(), chat);
    if now - checked < max_age && (known.as_deref() == Some("") || path.exists()) {
        return;
    }
    let Ok(jid) = chat.parse::<Jid>() else { return };
    let target = if chat.ends_with("@g.us") {
        ProfilePictureTarget::Group(&jid)
    } else {
        ProfilePictureTarget::Contact(&jid)
    };
    let existing = known.as_deref().filter(|k| !k.is_empty() && path.exists());
    let req = ProfilePictureRequest::new(target, ProfilePictureType::Preview).existing_id(existing);
    let found = match client.pictures().lookup(req).await {
        Ok(ProfilePictureLookup::Found(p)) => Some(p),
        Ok(ProfilePictureLookup::Unchanged) => None,
        Ok(_) => {
            // No picture, or hidden by privacy settings.
            let _ = std::fs::remove_file(&path);
            let mut data = s.data.lock().unwrap();
            data.avatars.insert(chat.to_string(), String::new());
            data.avatar_checked.insert(chat.to_string(), now);
            drop(data);
            s.changed();
            return;
        }
        Err(e) => {
            log::debug!("avatar lookup failed for {chat}: {e}");
            return;
        }
    };
    if let Some(p) = found {
        let resp = client.http_client().execute(whatsapp_rust::http::HttpRequest::get(p.url.clone())).await;
        match resp {
            Ok(r) if r.status_code == 200 && !r.body.is_empty() => {
                if let Some(dir) = path.parent() {
                    let _ = std::fs::create_dir_all(dir);
                }
                if std::fs::write(&path, &r.body).is_err() {
                    return;
                }
                s.data.lock().unwrap().avatars.insert(chat.to_string(), p.id.clone());
            }
            Ok(r) => {
                log::debug!("avatar download for {chat} returned {}", r.status_code);
                return;
            }
            Err(e) => {
                log::debug!("avatar download failed for {chat}: {e}");
                return;
            }
        }
    }
    s.data.lock().unwrap().avatar_checked.insert(chat.to_string(), now);
    s.changed();
}

/// Members' phone numbers, so senders known only by LID get a name. Asked
/// once per group and run.
async fn learn_members(s: &Arc<Shared>, client: &Client, group: &Jid) {
    static ASKED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
    {
        let mut asked = ASKED.lock().unwrap();
        let id = group.to_non_ad_string();
        if asked.contains(&id) {
            return;
        }
        asked.push(id);
    }
    let meta = match client.groups().fetch_metadata(group).await {
        Ok(m) => m,
        Err(e) => {
            log::debug!("group members of {group} unavailable: {e}");
            return;
        }
    };
    // Only admins may write in an announcement-mode group.
    let me: Vec<String> = [client.pn(), client.lid()].into_iter().flatten().map(|j| j.user.to_string()).collect();
    let is_me = |j: &Jid| me.iter().any(|m| m.as_str() == j.user.as_str());
    let admin = meta.participants.iter().any(|p| {
        p.is_admin() && (is_me(&p.jid) || p.phone_number.as_ref().is_some_and(is_me) || p.lid.as_ref().is_some_and(is_me))
    });
    let read_only = meta.is_announcement && !admin;
    let mut learned = false;
    let mut changed = false;
    {
        let mut data = s.data.lock().unwrap();
        if let Some(chat) = data.chats.get_mut(&group.to_non_ad_string())
            && chat.read_only != read_only
        {
            chat.read_only = read_only;
            changed = true;
        }
        let members = meta.participants.iter().map(|p| p.jid.to_non_ad_string()).collect();
        data.members.insert(group.to_non_ad_string(), members);
        for p in &meta.participants {
            let lid = p.lid.as_ref().or(Some(&p.jid).filter(|j| j.is_lid()));
            let pn = p.phone_number.as_ref().or(Some(&p.jid).filter(|j| j.is_pn()));
            if let (Some(lid), Some(pn)) = (lid, pn) {
                learned |= data.learn_lid(&lid.to_non_ad_string(), &pn.to_non_ad_string());
            }
        }
    }
    if learned {
        s.merge_lid_chats();
    }
    if changed {
        s.changed();
    }
}

async fn load_groups(s: Arc<Shared>, client: Arc<Client>) {
    let groups = match client.groups().list_participating().await {
        Ok(g) => g,
        Err(e) => {
            log::warn!("group list failed: {e}");
            return;
        }
    };
    {
        let mut data = s.data.lock().unwrap();
        for g in &groups {
            let id = g.id.to_non_ad_string();
            let subject = g.subject.clone().filter(|n| !n.is_empty());
            if g.is_parent_group() {
                if let Some(subject) = subject {
                    data.communities.insert(id, subject);
                }
                continue;
            }
            if let Some(parent) = g.parent_group_jid() {
                data.set_community(&id, &parent.to_non_ad_string(), g.is_default_sub_group());
            }
            if let Some(subject) = subject {
                data.names.insert(id.clone(), subject.clone());
                if let Some(chat) = data.chats.get_mut(&id) {
                    chat.name = Some(subject);
                }
            }
        }
    }
    s.changed();
}

pub fn qr_buffer(code: &str) -> Option<SharedPixelBuffer<Rgba8Pixel>> {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_brings_chat_state() {
        let mut chat = crate::store::Chat::default();
        let mut conv = wa::Conversation::default();
        conv.archived = Some(true);
        conv.pinned = Some(1_700_000_000);
        conv.mute_end_time = Some(((chrono::Utc::now().timestamp() + 3600) * 1000) as u64);
        conv.marked_as_unread = Some(true);
        apply_conversation_state(&mut chat, &conv);
        assert!(chat.archived && chat.pinned && chat.unread == 1);
        assert!(chat.muted_until > chrono::Utc::now().timestamp());
        // An expired mute and missing fields change nothing else.
        let mut conv = wa::Conversation::default();
        conv.mute_end_time = Some(1000);
        apply_conversation_state(&mut chat, &conv);
        assert_eq!(chat.muted_until, 0);
        assert!(chat.archived && chat.pinned);
    }

    fn text(t: &str) -> wa::Message {
        wa::Message::text(t)
    }

    fn key(id: &str) -> MessageField<wa::MessageKey> {
        let mut k = wa::MessageKey::default();
        k.id = Some(id.into());
        MessageField::some(k)
    }

    #[test]
    fn classify_plain_text() {
        assert_eq!(
            classify(&text("merhaba")),
            Inbound::Show { text: "merhaba".into(), media: "", thumb: None, quote: None }
        );
    }

    #[test]
    fn classify_reaction_and_removal() {
        let mut m = wa::Message::default();
        let mut r = wa::message::ReactionMessage::default();
        r.key = key("ABC");
        r.text = Some("👍".into());
        m.reaction_message = MessageField::some(r);
        assert_eq!(classify(&m), Inbound::Reaction { target: "ABC".into(), emoji: "👍".into() });
        m.reaction_message.as_option_mut().unwrap().text = None;
        assert_eq!(classify(&m), Inbound::Reaction { target: "ABC".into(), emoji: String::new() });
    }

    #[test]
    fn classify_revoke() {
        let mut m = wa::Message::default();
        let mut p = wa::message::ProtocolMessage::default();
        p.key = key("DEL1");
        p.r#type = Some(wa::message::protocol_message::Type::REVOKE);
        m.protocol_message = MessageField::some(p);
        assert_eq!(classify(&m), Inbound::Revoke { target: "DEL1".into() });
    }

    #[test]
    fn classify_edit() {
        let mut m = wa::Message::default();
        let mut p = wa::message::ProtocolMessage::default();
        p.key = key("E1");
        p.r#type = Some(wa::message::protocol_message::Type::MESSAGE_EDIT);
        p.edited_message = MessageField::some(text("yeni hali"));
        m.protocol_message = MessageField::some(p);
        assert_eq!(classify(&m), Inbound::Edit { target: "E1".into(), text: "yeni hali".into() });
    }

    #[test]
    fn classify_other_protocol_messages_are_ignored() {
        let mut m = wa::Message::default();
        let mut p = wa::message::ProtocolMessage::default();
        p.r#type = Some(wa::message::protocol_message::Type::HISTORY_SYNC_NOTIFICATION);
        m.protocol_message = MessageField::some(p);
        assert_eq!(classify(&m), Inbound::Ignore);
        assert_eq!(classify(&wa::Message::default()), Inbound::Ignore);
    }

    #[test]
    fn classify_pin_and_unpin() {
        let mut m = wa::Message::default();
        let mut p = wa::message::PinInChatMessage::default();
        p.key = key("P1");
        p.r#type = Some(wa::message::pin_in_chat_message::Type::PIN_FOR_ALL);
        m.pin_in_chat_message = MessageField::some(p);
        assert_eq!(classify(&m), Inbound::Pin { target: "P1".into(), pinned: true });
        m.pin_in_chat_message.as_option_mut().unwrap().r#type =
            Some(wa::message::pin_in_chat_message::Type::UNPIN_FOR_ALL);
        assert_eq!(classify(&m), Inbound::Pin { target: "P1".into(), pinned: false });
    }

    #[test]
    fn classify_image_with_thumbnail_and_caption() {
        let mut m = wa::Message::default();
        let mut i = wa::message::ImageMessage::default();
        i.caption = Some("tatil".into());
        i.jpeg_thumbnail = Some(vec![0xff, 0xd8, 0xff]);
        m.image_message = MessageField::some(i);
        match classify(&m) {
            Inbound::Show { text, media, thumb, .. } => {
                assert_eq!(text, "📷 Fotoğraf tatil");
                assert_eq!(media, "image");
                assert_eq!(thumb.unwrap().len(), 3);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn classify_hides_hd_child_but_keeps_parent() {
        use wa::context_info::PairedMediaType as P;
        let photo = |kind| {
            let mut m = wa::Message::default();
            let mut i = wa::message::ImageMessage::default();
            let mut c = wa::ContextInfo::default();
            c.paired_media_type = Some(kind);
            i.context_info = MessageField::some(c);
            m.image_message = MessageField::some(i);
            m
        };
        assert!(matches!(classify(&photo(P::SD_IMAGE_PARENT)), Inbound::Show { media: "image", .. }));
        assert_eq!(classify(&photo(P::HD_IMAGE_CHILD)), Inbound::Ignore);
    }

    #[test]
    fn hd_parent_from_association_under_child_wrapper() {
        let mut key = wa::MessageKey::default();
        key.id = Some("PARENT1".into());
        let mut assoc = wa::MessageAssociation::default();
        assoc.parent_message_key = MessageField::some(key);
        let mut ctx = wa::MessageContextInfo::default();
        ctx.message_association = MessageField::some(assoc);
        let mut inner = wa::Message::default();
        inner.image_message = MessageField::some(Default::default());
        inner.message_context_info = MessageField::some(ctx);
        let mut fp = wa::message::FutureProofMessage::default();
        fp.message = MessageField::some(inner.clone());
        let mut outer = wa::Message::default();
        outer.associated_child_message = MessageField::some(fp);
        assert_eq!(hd_parent_id(&inner).as_deref(), Some("PARENT1"));
        assert_eq!(hd_parent_id(&outer).as_deref(), Some("PARENT1"));
        assert_eq!(hd_parent_id(&text("x")), None);
    }

    #[test]
    fn classify_reply_keeps_quote() {
        let mut ctx = wa::ContextInfo::default();
        ctx.stanza_id = Some("Q1".into());
        ctx.participant = Some("905551@s.whatsapp.net".into());
        ctx.quoted_message = MessageField::some(text("asıl mesaj"));
        let m = wa::Message::text_with_context("cevap", ctx);
        match classify(&m) {
            Inbound::Show { text, quote, .. } => {
                assert_eq!(text, "cevap");
                assert_eq!(
                    quote,
                    Some(("Q1".into(), "905551@s.whatsapp.net".into(), "asıl mesaj".into()))
                );
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn forward_score_from_context() {
        assert_eq!(forward_score(&text("selam")), 0);
        let mut ctx = wa::ContextInfo::default();
        ctx.is_forwarded = Some(true);
        assert_eq!(forward_score(&wa::Message::text_with_context("selam", ctx.clone())), 1);
        ctx.forwarding_score = Some(7);
        assert_eq!(forward_score(&wa::Message::text_with_context("selam", ctx.clone())), 7);
        ctx.forwarding_score = Some(1000);
        assert_eq!(forward_score(&wa::Message::text_with_context("selam", ctx)), 255);
        // Photos carry it in their own context.
        let mut m = wa::Message::default();
        let mut i = wa::message::ImageMessage::default();
        let mut c = wa::ContextInfo::default();
        c.is_forwarded = Some(true);
        c.forwarding_score = Some(5);
        i.context_info = MessageField::some(c);
        m.image_message = MessageField::some(i);
        assert_eq!(forward_score(&m), FORWARDED_MANY);
    }

    #[test]
    fn describe_media_kinds() {
        let mut m = wa::Message::default();
        m.audio_message = MessageField::some(Default::default());
        assert_eq!(describe(&m).unwrap(), "🎤 Ses kaydı");
        let mut m = wa::Message::default();
        let mut d = wa::message::DocumentMessage::default();
        d.file_name = Some("rapor.pdf".into());
        m.document_message = MessageField::some(d);
        assert_eq!(describe(&m).unwrap(), "📄 rapor.pdf");
        let mut m = wa::Message::default();
        m.location_message = MessageField::some(Default::default());
        assert_eq!(describe(&m).unwrap(), "📍 Konum");
        let mut m = wa::Message::default();
        let mut p = wa::message::PollCreationMessage::default();
        p.name = Some("Pizza mı?".into());
        m.poll_creation_message = MessageField::some(p);
        assert_eq!(describe(&m).unwrap(), "📊 Pizza mı?");
    }

    #[test]
    fn classify_poll_and_vote() {
        let mut m = wa::Message::default();
        let mut p = wa::message::PollCreationMessage::default();
        p.name = Some("Ne yiyelim?".into());
        for o in ["Pizza", "Döner"] {
            let mut opt = wa::message::poll_creation_message::Option::default();
            opt.option_name = Some(o.into());
            p.options.push(opt);
        }
        p.selectable_options_count = Some(1);
        m.poll_creation_message_v3 = MessageField::some(p);
        let mut ctx = wa::MessageContextInfo::default();
        ctx.message_secret = Some(vec![7; 32]);
        m.message_context_info = MessageField::some(ctx);
        match classify(&m) {
            Inbound::Show { text, media, .. } => assert_eq!((text.as_str(), media), ("📊 Ne yiyelim?", "poll")),
            other => panic!("{other:?}"),
        }
        let poll = poll_of(&m).unwrap();
        assert_eq!(poll.options, ["Pizza", "Döner"]);
        assert_eq!(poll.selectable, 1);
        assert_eq!(poll.secret, vec![7; 32]);

        let hashes = vec![whatsapp_rust::wacore::poll::compute_option_hash("Döner").to_vec()];
        assert_eq!(options_for_hashes(&poll.options, &hashes), ["Döner"]);
        assert!(options_for_hashes(&poll.options, &[]).is_empty());

        let mut v = wa::Message::default();
        let mut u = wa::message::PollUpdateMessage::default();
        u.poll_creation_message_key = key("POLL1");
        let mut enc = wa::message::PollEncValue::default();
        enc.enc_payload = Some(vec![1, 2]);
        enc.enc_iv = Some(vec![3]);
        u.vote = MessageField::some(enc);
        v.poll_update_message = MessageField::some(u);
        assert_eq!(classify(&v), Inbound::Vote { target: "POLL1".into(), payload: vec![1, 2], iv: vec![3] });
    }

    #[test]
    fn cards_for_links_places_and_contacts() {
        let mut e = wa::message::ExtendedTextMessage::default();
        e.text = Some("bak github.com/x".into());
        e.matched_text = Some("github.com/x".into());
        e.title = Some("X projesi".into());
        e.description = Some("açıklama".into());
        e.jpeg_thumbnail = Some(vec![1, 2, 3]);
        let mut m = wa::Message::default();
        m.extended_text_message = MessageField::some(e);
        let (card, thumb) = card_of(&m).unwrap();
        assert_eq!((card.kind.as_str(), card.title.as_str(), card.url.as_str()), ("link", "X projesi", "https://github.com/x"));
        assert_eq!(thumb.unwrap(), [1, 2, 3]);
        assert_eq!(describe(&m).unwrap(), "bak github.com/x");
        // Plain text without a preview has no card.
        assert!(card_of(&text("merhaba")).is_none());

        let mut l = wa::message::LocationMessage::default();
        l.degrees_latitude = Some(41.0);
        l.degrees_longitude = Some(29.0);
        l.name = Some("Moda".into());
        let mut m = wa::Message::default();
        m.location_message = MessageField::some(l);
        let (card, _) = card_of(&m).unwrap();
        assert_eq!(card.kind, "location");
        assert_eq!(card.title, "Moda");
        assert!(card.url.starts_with("https://www.openstreetmap.org/?mlat=41.000000&mlon=29.000000"));
        assert_eq!(describe(&m).unwrap(), "📍 Moda");

        let mut c = wa::message::ContactMessage::default();
        c.display_name = Some("Mert".into());
        c.vcard = Some("BEGIN:VCARD\nVERSION:3.0\nFN:Mert\nitem1.TEL;waid=905551234567:+90 555 123 45 67\nEND:VCARD".into());
        let mut m = wa::Message::default();
        m.contact_message = MessageField::some(c.clone());
        let (card, _) = card_of(&m).unwrap();
        assert_eq!(card.title, "Mert");
        assert_eq!(card.body, "+90 555 123 45 67");
        assert_eq!(card.jid, "905551234567@s.whatsapp.net");
        let mut a = wa::message::ContactsArrayMessage::default();
        a.contacts = vec![c.clone(), c];
        let mut m = wa::Message::default();
        m.contacts_array_message = MessageField::some(a);
        assert_eq!(card_of(&m).unwrap().0.more, 1);
        assert_eq!(describe(&m).unwrap(), "👤 2 kişi");
    }

    #[test]
    fn vcard_without_whatsapp_number() {
        assert_eq!(vcard_phone("TEL;TYPE=CELL:+49 151 1234"), ("+49 151 1234".into(), String::new()));
        assert_eq!(vcard_phone("FN:x"), (String::new(), String::new()));
    }

    #[test]
    fn disappearing_timer_changes() {
        let mut m = wa::Message::default();
        let mut p = wa::message::ProtocolMessage::default();
        p.r#type = Some(wa::message::protocol_message::Type::EPHEMERAL_SETTING);
        p.ephemeral_expiration = Some(604_800);
        m.protocol_message = MessageField::some(p);
        assert_eq!(classify(&m), Inbound::Ephemeral { secs: 604_800 });
        m.protocol_message.as_option_mut().unwrap().ephemeral_expiration = None;
        assert_eq!(classify(&m), Inbound::Ephemeral { secs: 0 });

        let mut ctx = wa::ContextInfo::default();
        ctx.expiration = Some(86_400);
        assert_eq!(expiration_of(&wa::Message::text_with_context("x", ctx)), 86_400);
        assert_eq!(expiration_of(&text("x")), 0);
    }

    #[test]
    fn view_once_keeps_nothing_of_the_media() {
        let mut i = wa::message::ImageMessage::default();
        i.view_once = Some(true);
        i.jpeg_thumbnail = Some(vec![9, 9, 9]);
        i.caption = Some("gizli".into());
        let mut m = wa::Message::default();
        m.image_message = MessageField::some(i);
        assert_eq!(
            classify(&m),
            Inbound::Show { text: "📷 Tek seferlik fotoğraf".into(), media: "view-once", thumb: None, quote: None }
        );
        // The older wrapper form, with a video.
        let mut inner = wa::Message::default();
        inner.video_message = MessageField::some(Default::default());
        let mut fp = wa::message::FutureProofMessage::default();
        fp.message = MessageField::some(inner);
        let mut m = wa::Message::default();
        m.view_once_message_v2 = MessageField::some(fp);
        match classify(&m) {
            Inbound::Show { text, media, thumb, .. } => {
                assert_eq!((text.as_str(), media), ("🎥 Tek seferlik video", "view-once"));
                assert!(thumb.is_none());
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn mute_values() {
        assert_eq!(mute_until(false, Some(5_000)), 0);
        assert_eq!(mute_until(true, Some(-1)), i64::MAX);
        assert_eq!(mute_until(true, None), i64::MAX);
        assert_eq!(mute_until(true, Some(1_700_000_000_000)), 1_700_000_000);
    }

    #[test]
    fn history_status_to_ack() {
        assert_eq!(history_ack(Some(2)), store::ACK_SENT);
        assert_eq!(history_ack(Some(3)), store::ACK_DELIVERED);
        assert_eq!(history_ack(Some(4)), store::ACK_READ);
        assert_eq!(history_ack(Some(5)), store::ACK_READ);
        assert_eq!(history_ack(None), store::ACK_SENT);
    }

    #[test]
    fn hidden_chats() {
        assert!(hidden_chat("status@broadcast"));
        assert!(hidden_chat("123@newsletter"));
        assert!(hidden_chat(""));
        assert!(!hidden_chat("905551@s.whatsapp.net"));
    }

    #[test]
    fn chat_key_prefers_phone_number() {
        let mut src = MessageSource::default();
        src.chat = "111@lid".parse().unwrap();
        src.sender = "111@lid".parse().unwrap();
        src.sender_alt = Some("905551@s.whatsapp.net".parse().unwrap());
        assert_eq!(chat_key(&src), "905551@s.whatsapp.net");
        src.is_from_me = true;
        src.recipient_alt = None;
        assert_eq!(chat_key(&src), "111@lid");
        src.is_group = true;
        src.chat = "1203@g.us".parse().unwrap();
        assert_eq!(chat_key(&src), "1203@g.us");
    }

    #[test]
    fn learns_phone_numbers_sent_with_lids() {
        let mut d = store::Data::default();
        let mut src = MessageSource {
            chat: "111@lid".parse().unwrap(),
            sender: "111@lid".parse().unwrap(),
            ..Default::default()
        };
        assert!(!learn_source(&mut d, &src));
        src.sender_alt = Some("905551@s.whatsapp.net".parse().unwrap());
        assert!(learn_source(&mut d, &src));
        assert_eq!(d.chat_id("111@lid"), "905551@s.whatsapp.net");
        // Later messages without the number still find the chat.
        src.sender_alt = None;
        assert_eq!(d.chat_id(&chat_key(&src)), "905551@s.whatsapp.net");
        // Group senders.
        let g = MessageSource {
            is_group: true,
            chat: "1203@g.us".parse().unwrap(),
            sender: "222@lid".parse().unwrap(),
            sender_alt: Some("905552@s.whatsapp.net".parse().unwrap()),
            ..Default::default()
        };
        assert!(learn_source(&mut d, &g));
        assert_eq!(d.resolve("222@lid"), "905552@s.whatsapp.net");
        assert_eq!(d.chat_id(&chat_key(&g)), "1203@g.us");
        assert_eq!(fallback_name(&d, "222@lid"), "+905552");
        assert_eq!(fallback_name(&d, "98761234@lid"), "Kişi #1234");
    }

    #[test]
    fn media_stem_is_file_safe() {
        assert_eq!(media_stem("3EB0/..:AB"), "3EB0AB");
        assert_eq!(media_stem(&"x".repeat(100)).len(), 64);
    }

    #[test]
    fn qr_code_renders_square_image() {
        let buf = qr_buffer("2@abc,def,ghi").unwrap();
        assert_eq!(buf.width(), buf.height());
        assert!(buf.width() > 100);
        let px = buf.as_slice();
        assert!(px.iter().any(|p| p.r == 0x11) && px.iter().any(|p| p.r == 0xff));
    }
}
