//! Turns WhatsApp events into chat cache updates and UI changes.

use std::sync::Arc;

use slint::Image;
use whatsapp_rust::prelude::*;
use whatsapp_rust::types::events::GroupUpdate;
use whatsapp_rust::types::message::MessageSource;

use super::groups::{self, Checked};
use super::media;
use crate::View;
use crate::state::Shared;
use crate::store::{Data, GroupKind, Media, Msg, mute_end};

const PAIR_CODE_HELP: &str =
    "Telefonunda: Bağlı cihazlar > Cihaz bağla > Bunun yerine telefon numarasıyla bağla, sonra bu kodu gir.";

pub async fn handle(s: &Arc<Shared>, event: &Event, client: &Arc<Client>, checked: &Arc<Checked>) {
    match event {
        Event::PairingQrCode(qr) => {
            let Some(buf) = super::qr_buffer(&qr.code) else { return };
            s.ui_do(move |app| {
                app.set_qr(Image::from_rgba8(buf));
                app.set_has_qr(true);
                app.set_view(View::Login);
            });
        }
        Event::PairingCode(pc) => {
            let code = pc.code.clone();
            s.ui_do(move |app| {
                app.set_pair_code(code.into());
                app.set_login_status(PAIR_CODE_HELP.into());
                app.set_view(View::Login);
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
                app.set_view(View::Connecting);
            });
        }
        Event::Connected(_) => {
            s.ui_do(|app| {
                app.set_connection_status("Çevrimiçi".into());
                app.set_online(true);
                app.set_view(View::Main);
            });
            tokio::spawn(groups::on_connected(s.clone(), client.clone(), checked.clone()));
        }
        Event::MuteUpdate(m) => {
            let until =
                if m.action.muted.unwrap_or(false) { mute_end(m.action.mute_end_timestamp) } else { 0 };
            let id = m.jid.to_non_ad_string();
            s.data.lock().unwrap().chat_mut(&id).muted_until = until;
            s.changed();
        }
        Event::ArchiveUpdate(a) => {
            let id = a.jid.to_non_ad_string();
            s.data.lock().unwrap().chat_mut(&id).archived = a.action.archived.unwrap_or(false);
            s.changed();
        }
        Event::MarkChatAsReadUpdate(m) => {
            let read = m.action.read.unwrap_or(true);
            let id = m.jid.to_non_ad_string();
            let mut data = s.data.lock().unwrap();
            let unread = &mut data.chat_mut(&id).unread;
            *unread = if read { 0 } else { (*unread).max(1) };
            drop(data);
            s.changed();
        }
        Event::PinUpdate(p) => {
            let pinned = if p.action.pinned.unwrap_or(false) { p.timestamp.as_secs().max(1) } else { 0 };
            let id = p.jid.to_non_ad_string();
            s.data.lock().unwrap().chat_mut(&id).pinned = pinned;
            s.changed();
        }
        Event::ContactUpdate(c) => {
            let a = &c.action;
            let name = a.full_name.clone().or_else(|| a.first_name.clone()).filter(|n| !n.trim().is_empty());
            let jid = c.jid.to_non_ad_string();
            // The contact is named by phone number; the LID may come along.
            let (pn, lid) = if c.jid.is_lid() {
                match a.pn_jid.clone().filter(|p| !p.is_empty()) {
                    Some(pn) => (pn, Some(jid)),
                    None => (jid, None),
                }
            } else {
                (jid, a.lid_jid.clone().filter(|l| !l.is_empty()))
            };
            s.data.lock().unwrap().set_contact(&pn, lid.as_deref(), name);
            s.changed();
        }
        Event::ContactRemoved(c) => {
            let jid = c.jid.to_non_ad_string();
            s.data.lock().unwrap().set_contact(&jid, None, None);
            s.changed();
        }
        Event::GroupUpdate(g) => on_group_update(s, client, checked, g),
        Event::PictureUpdate(p) => {
            let id = p.jid.to_non_ad_string();
            if p.removed {
                groups::set_picture(s, &id, None);
            } else {
                let (s, client) = (s.clone(), client.clone());
                tokio::spawn(async move { groups::update_picture(&s, &client, &id).await });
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
                app.set_online(false);
                app.set_has_qr(false);
                app.set_pair_code("".into());
                app.set_login_status(
                    "Oturum kapandı. Uygulamayı kapatıp açarak tekrar bağlayabilirsin.".into(),
                );
                app.set_view(View::Login);
            });
        }
        Event::TemporaryBan(b) => {
            s.set_connection_status(&format!("WhatsApp hesabı geçici olarak kısıtladı ({:?})", b.code));
        }
        Event::Messages(batch) => on_messages(s, client, batch),
        Event::HistorySync(h) => {
            let Some(hs) = h.get() else { return };
            on_history_sync(s, hs);
        }
        _ => {}
    }
}

/// Turns a message into a line of text for the UI, or `None` for messages
/// that are not shown (reactions, receipts, protocol messages…).
fn describe(msg: &wa::Message) -> Option<String> {
    let base = msg.get_base_message();
    if let Some(t) = base.text_content() {
        return Some(t.to_string());
    }
    let caption = base.get_caption().map(|c| format!(" {c}")).unwrap_or_default();
    let label = if base.image_message.is_set() {
        "[Fotoğraf]"
    } else if base.video_message.is_set() {
        "[Video]"
    } else if base.document_message.is_set() {
        "[Belge]"
    } else if base.audio_message.is_set() {
        return Some("[Ses kaydı]".into());
    } else if base.sticker_message.is_set() {
        return Some("[Çıkartma]".into());
    } else if base.location_message.is_set() {
        return Some("[Konum]".into());
    } else if base.contact_message.is_set() {
        return Some("[Kişi]".into());
    } else {
        return None;
    };
    Some(format!("{label}{caption}"))
}

/// Chats that are not conversations: status updates, channels, broadcast lists.
fn hidden_chat(id: &str) -> bool {
    id.is_empty() || id.ends_with("@broadcast") || id.ends_with("@newsletter")
}

/// Prefers the phone-number form of a 1:1 chat, so the same person does not
/// show up twice (once by phone number, once by LID).
/// The number comes with the message when WhatsApp sends it, else from
/// what was learned before.
fn chat_key(data: &mut Data, src: &MessageSource) -> String {
    let chat = src.chat.to_non_ad_string();
    if !src.is_group && src.chat.is_lid() {
        let alt = if src.is_from_me { src.recipient_alt.as_ref() } else { src.sender_alt.as_ref() };
        if let Some(alt) = alt.filter(|j| j.is_pn()) {
            let pn = alt.to_non_ad_string();
            data.lid_to_pn.insert(chat, pn.clone());
            return pn;
        }
    }
    data.chat_id(&chat)
}

/// Name for a sender: the name saved in the address book, their push name,
/// a name learned earlier, or the number.
fn sender_name(data: &Data, push: Option<&str>, jid: &str) -> String {
    if let Some(saved) = data.saved_name(jid) {
        return saved.to_string();
    }
    push.filter(|n| !n.is_empty()).map(str::to_string).unwrap_or_else(|| data.person_name(jid))
}

/// Who sent a message, preferring the phone-number JID: in groups that
/// address members by LID, WhatsApp sends the number alongside.
fn sender_key(data: &mut Data, src: &MessageSource) -> String {
    let sender = src.sender.to_non_ad_string();
    if src.sender.is_lid()
        && let Some(pn) = src.sender_alt.as_ref().filter(|j| j.is_pn())
    {
        let pn = pn.to_non_ad_string();
        data.lid_to_pn.insert(sender, pn.clone());
        return pn;
    }
    data.resolve(&sender).to_string()
}

/// Notification title: the chat, its community and, in groups, the sender.
fn notification_title(data: &Data, chat_id: &str, sender: &str) -> String {
    let Some(chat) = data.chats.get(chat_id) else { return sender.to_string() };
    let mut title = chat.display_name();
    if let Some(community) = data.community_name(chat) {
        title = format!("{community} › {title}");
    }
    if chat.is_group() {
        title = format!("{title} · {sender}");
    }
    title
}

fn on_group_update(s: &Arc<Shared>, client: &Arc<Client>, checked: &Arc<Checked>, g: &GroupUpdate) {
    use whatsapp_rust::wacore::stanza::groups::GroupNotificationAction as A;
    let id = g.group_jid.to_non_ad_string();
    match g.action.as_ref() {
        A::Subject { subject, .. } => {
            let mut data = s.data.lock().unwrap();
            data.names.insert(id.clone(), subject.clone());
            data.chat_mut(&id).name = Some(subject.clone());
            drop(data);
            s.changed();
        }
        // Who may write changed: ask again.
        A::Announce | A::NotAnnounce | A::Promote { .. } | A::Demote { .. } => {
            checked.forget(&id);
            let (s, client) = (s.clone(), client.clone());
            tokio::spawn(async move { groups::check_write_access(&s, &client, &id).await });
        }
        _ => {}
    }
}

/// Text and media of a message (for media the caption), or `None` for
/// messages that are not shown.
fn content(s: &Shared, msg: &wa::Message, chat: &str, id: &str) -> Option<(String, Option<Media>)> {
    if let Some((media, caption)) = media::extract(msg.get_base_message(), &s.thumb_path(chat, id)) {
        return Some((caption, Some(media)));
    }
    describe(msg).map(|text| (text, None))
}

fn on_messages(s: &Arc<Shared>, client: &Arc<Client>, batch: &MessageBatch) {
    let live = matches!(batch.origin, BatchOrigin::Live);
    let current = s.current.lock().unwrap().clone();
    let mut notify = Vec::new();
    let mut fetch = Vec::new();
    {
        let mut data = s.data.lock().unwrap();
        for m in batch.iter() {
            let info = &m.info;
            if info.is_status_stanza {
                continue;
            }
            let chat_id = chat_key(&mut data, &info.source);
            if hidden_chat(&chat_id) {
                continue;
            }
            let msg_id = info.id.to_string();
            let Some((text, media)) = content(s, &m.message, &chat_id, &msg_id) else { continue };
            if live && media.as_ref().is_some_and(media::wants_auto_download) {
                fetch.push((chat_id.clone(), msg_id.clone()));
            }
            let from_me = info.source.is_from_me;
            let push = info.push_name.to_string();
            let sender_id = sender_key(&mut data, &info.source);
            if !from_me && !push.is_empty() {
                data.names.insert(sender_id.clone(), push.clone());
            }
            let sender =
                if from_me { "Sen".to_string() } else { sender_name(&data, Some(&push), &sender_id) };
            let msg = Msg {
                id: msg_id,
                from_me,
                sender: sender.clone(),
                sender_id: if from_me { String::new() } else { sender_id.clone() },
                text,
                ts: info.timestamp.as_secs(),
                failed: false,
                media,
                ..Default::default()
            };
            let summary = msg.summary();
            let added = data.add_msg(&chat_id, msg);
            let now = info.timestamp.as_secs();
            let chat = data.chat_mut(&chat_id);
            if !from_me && !info.source.is_group && chat.name.is_none() && !push.is_empty() {
                chat.name = Some(push);
            }
            if !added || from_me {
                continue;
            }
            if chat_id != current {
                chat.unread += 1;
            }
            if live && !chat.muted(now) {
                notify.push((chat_id.clone(), notification_title(&data, &chat_id, &sender), summary, chat_id == current));
            }
        }
    }
    s.changed();
    for (chat, title, body, open) in notify {
        crate::ui::notify(chat, title, body, open);
    }
    if !fetch.is_empty() {
        let (s, client) = (s.clone(), client.clone());
        tokio::spawn(async move {
            for (chat, id) in fetch {
                media::download(&s, &client, &chat, &id, false).await;
            }
        });
    }
}

fn on_history_sync(s: &Arc<Shared>, hs: &wa::HistorySync) {
    {
        let mut data = s.data.lock().unwrap();
        for m in &hs.phone_number_to_lid_mappings {
            if let (Some(pn), Some(lid)) = (m.pn_jid.as_ref(), m.lid_jid.as_ref()) {
                data.lid_to_pn.insert(lid.clone(), pn.clone());
            }
        }
        for p in &hs.pushnames {
            if let (Some(id), Some(name)) = (p.id.as_ref(), p.pushname.as_ref()) {
                let id = data.resolve(id).to_string();
                data.names.insert(id, name.clone());
            }
        }
        for conv in &hs.conversations {
            let mut id = conv.id.clone();
            if id.ends_with("@lid")
                && let Some(pn) = conv.pn_jid.as_ref().filter(|p| !p.is_empty())
            {
                data.lid_to_pn.insert(id.clone(), pn.clone());
                id = pn.clone();
            }
            let id = data.chat_id(&id);
            if hidden_chat(&id) {
                continue;
            }
            let is_group = id.ends_with("@g.us");
            let name = conv.name.clone().or_else(|| conv.display_name.clone()).filter(|n| !n.is_empty());
            for (n, hm) in conv.messages.iter().enumerate() {
                let Some(wmi) = hm.message.as_option() else { continue };
                let Some(msg) = wmi.message.as_option() else { continue };
                let from_me = wmi.key.from_me.unwrap_or(false);
                let ts = wmi.message_timestamp.unwrap_or(0) as i64;
                // Without an id the message could not be told apart from
                // others, so derive a stable one.
                let msg_id = wmi
                    .key
                    .id
                    .clone()
                    .filter(|i| !i.is_empty())
                    .unwrap_or_else(|| format!("hs-{ts}-{}-{n}", from_me as u8));
                let Some((text, media)) = content(s, msg, &id, &msg_id) else { continue };
                let (sender, sender_id) = if from_me {
                    ("Sen".to_string(), String::new())
                } else {
                    let participant = wmi
                        .participant
                        .clone()
                        .or_else(|| wmi.key.participant.clone())
                        .unwrap_or_else(|| id.clone());
                    let participant = data.resolve(&participant).to_string();
                    (sender_name(&data, wmi.push_name.as_deref(), &participant), participant)
                };
                data.add_msg(
                    &id,
                    Msg { id: msg_id, from_me, sender, sender_id, text, ts, media, ..Default::default() },
                );
            }
            let known_name = data.contacts.get(&id).or_else(|| data.names.get(&id)).cloned();
            let saved = if is_group { None } else { data.contacts.get(&id).cloned() };
            let chat = data.chat_mut(&id);
            if let Some(n) = saved.or(name).or(if is_group { None } else { known_name }) {
                chat.name = Some(n);
            }
            chat.unread = chat.unread.max(conv.unread_count.unwrap_or(0));
            if let Some(end) = conv.mute_end_time.filter(|t| *t != 0) {
                // Stored as unsigned; "always" arrives as -1 cast to u64.
                chat.muted_until = mute_end(Some(end as i64));
            }
            if conv.archived == Some(true) {
                chat.archived = true;
            }
            if let Some(pinned) = conv.pinned.filter(|p| *p > 0) {
                chat.pinned = pinned as i64;
            }
            if conv.is_parent_group == Some(true) {
                chat.kind = GroupKind::Community;
            }
            let parent = conv.parent_group_id.clone().filter(|p| !p.is_empty());
            if let Some(parent) = &parent {
                chat.kind = if conv.is_default_subgroup == Some(true) {
                    GroupKind::Announcement
                } else {
                    GroupKind::Subgroup
                };
                chat.parent = Some(parent.clone());
            }
            if chat.last_ts == 0 {
                chat.last_ts = conv.conversation_timestamp.or(conv.last_msg_timestamp).unwrap_or(0) as i64;
            }
            if let Some(parent) = parent {
                data.chat_mut(&parent).kind = GroupKind::Community;
            }
        }
    }
    s.changed();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hides_non_conversations() {
        assert!(hidden_chat(""));
        assert!(hidden_chat("status@broadcast"));
        assert!(hidden_chat("1203@newsletter"));
        assert!(!hidden_chat("905551112233@s.whatsapp.net"));
        assert!(!hidden_chat("1203@g.us"));
    }

    #[test]
    fn sender_name_fallbacks() {
        let mut d = Data::default();
        d.names.insert("905@s.whatsapp.net".into(), "Ayşe".into());
        assert_eq!(sender_name(&d, Some("Ali"), "905@s.whatsapp.net"), "Ali");
        assert_eq!(sender_name(&d, Some(""), "905@s.whatsapp.net"), "Ayşe");
        assert_eq!(sender_name(&d, None, "905@s.whatsapp.net"), "Ayşe");
        assert_eq!(sender_name(&d, None, "906:12@s.whatsapp.net"), "+906");
        assert_eq!(sender_name(&d, None, "12345678@lid"), "Kişi #5678");
    }
}
