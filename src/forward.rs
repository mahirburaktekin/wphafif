//! Forwarding messages to other chats (issue #12).
//!
//! Media goes out again with the keys it already has, so nothing is
//! uploaded twice; the copy carries `isForwarded` and a forwarding score one
//! higher than the original's, which makes WhatsApp show "Forwarded" (and
//! "Forwarded many times" from 5 on).

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use slint::{ComponentHandle, Model, ModelRc, VecModel};
use whatsapp_rust::prelude::*;

use crate::backend::media_stem;
use crate::store::{self, Filter, Msg};
use crate::ui::Shared;
use crate::{AppWindow, ForwardState, PickItem};

/// Whether a message can be forwarded: it must exist on the server and have
/// something to send. Polls are left out: their votes belong to the original.
pub fn can_forward(m: &Msg) -> bool {
    !m.deleted
        && m.media != "poll"
        && !m.pending()
        && !m.failed
        && (!m.text.trim().is_empty() || !m.media.is_empty())
}

/// Forwarding score of a copy of `m`.
pub fn next_score(m: &Msg) -> u8 {
    m.forwarded.saturating_add(1)
}

fn context(score: u8) -> wa::ContextInfo {
    let mut ctx = wa::ContextInfo::default();
    ctx.is_forwarded = Some(true);
    ctx.forwarding_score = Some(score as u32);
    ctx
}

/// The message to send for a forward of `m`. `stored` is what was saved of
/// the original when it arrived (or was sent), needed for media. `None` when
/// a media message has no stored keys.
pub fn outgoing(m: &Msg, stored: Option<&wa::Message>, score: u8) -> Option<wa::Message> {
    let ctx = context(score);
    if m.media.is_empty() {
        return Some(wa::Message::text_with_context(m.text.clone(), ctx));
    }
    let base = stored?.get_base_message();
    let mut out = wa::Message::default();
    macro_rules! carry {
        ($field:ident) => {
            if let Some(x) = base.$field.as_option() {
                let mut x = x.clone();
                x.context_info = MessageField::some(ctx);
                out.$field = MessageField::some(x);
                return Some(out);
            }
        };
    }
    carry!(image_message);
    carry!(video_message);
    carry!(audio_message);
    carry!(document_message);
    carry!(sticker_message);
    None
}

/// What the forwarded copy looks like in the target chat.
pub fn local_copy(m: &Msg, id: &str, now: i64, ack: u8) -> Msg {
    Msg {
        id: id.to_string(),
        from_me: true,
        sender: "Sen".into(),
        text: m.text.clone(),
        ts: now,
        ack,
        seen: true,
        media: m.media.clone(),
        has_thumb: m.has_thumb,
        voice: m.voice,
        seconds: m.seconds,
        waveform: m.waveform.clone(),
        mime: m.mime.clone(),
        file_name: m.file_name.clone(),
        size: m.size,
        width: m.width,
        height: m.height,
        forwarded: next_score(m),
        ..Default::default()
    }
}

/// Copies the pictures saved for `from` (thumbnail, preview, sticker, voice
/// note) so the copy shows them too.
fn copy_files(s: &Shared, from: &str, to: &str) {
    let dir = s.media_dir();
    let (a, b) = (media_stem(from), media_stem(to));
    for ext in ["jpg", "webp", "preview.jpg", "ogg"] {
        let src = dir.join(format!("{a}.{ext}"));
        if src.exists() {
            let _ = std::fs::copy(&src, dir.join(format!("{b}.{ext}")));
        }
    }
}

fn originals(s: &Shared, from: &str, ids: &[String]) -> Vec<Msg> {
    let data = s.data.lock().unwrap();
    let Some(chat) = data.chats.get(from) else { return Vec::new() };
    // In the order they were written, whatever order they were picked in.
    chat.msgs.iter().filter(|m| ids.contains(&m.id) && can_forward(m)).cloned().collect()
}

fn stored(s: &Shared, id: &str) -> Option<wa::Message> {
    let raw = std::fs::read(s.media_dir().join(format!("{}.pb", media_stem(id)))).ok()?;
    wa::Message::decode(&mut raw.as_slice()).ok()
}

fn new_id(prefix: &str) -> String {
    format!("{prefix}-{}", chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default())
}

/// Sends the copies, one chat after the other.
pub async fn send(s: Arc<Shared>, client: Arc<Client>, from: String, ids: Vec<String>, to: Vec<String>) {
    let msgs = originals(&s, &from, &ids);
    let mut skipped = 0;
    for chat in &to {
        if chat.parse::<Jid>().is_err() {
            continue;
        }
        for m in &msgs {
            let Some(message) = outgoing(m, stored(&s, &m.id).as_ref(), next_score(m)) else {
                skipped += 1;
                continue;
            };
            let local = new_id("local");
            copy_files(&s, &m.id, &local);
            let now = chrono::Utc::now().timestamp();
            s.data.lock().unwrap().add_msg(chat, local_copy(m, &local, now, store::ACK_PENDING));
            s.changed();
            let result = crate::backend::send_to_chat(&s, &client, chat, message.clone())
                .await
                .map(|r| r.message_id.to_string());
            if let Ok(id) = &result {
                let ogg = s.media_dir().join(format!("{}.ogg", media_stem(&local)));
                if ogg.exists() {
                    let _ = std::fs::rename(&ogg, s.media_dir().join(format!("{}.ogg", media_stem(id))));
                }
            }
            crate::media::finish(&s, chat, &local, result, Some(&message));
        }
    }
    if skipped > 0 {
        s.toast("Bazı medyalar iletilemedi: dosya bilgisi yok");
    }
}

/// Without a connection (demo, tests): the copies appear as sent.
pub fn offline(s: &Arc<Shared>, from: &str, ids: &[String], to: &[String]) {
    let msgs = originals(s, from, ids);
    let now = chrono::Utc::now().timestamp();
    for chat in to {
        for m in &msgs {
            let id = new_id("demo-fwd");
            copy_files(s, &m.id, &id);
            s.data.lock().unwrap().add_msg(chat, local_copy(m, &id, now, store::ACK_SENT));
        }
    }
    s.changed();
}

/// The open picker.
#[derive(Default)]
struct Picker {
    /// Picking people to send as contact cards instead of chats to forward to.
    contacts: bool,
    from: String,
    ids: Vec<String>,
    selected: Vec<String>,
    model: Rc<VecModel<PickItem>>,
}

thread_local! {
    static PICKER: RefCell<Picker> = RefCell::default();
}

/// Opens the picker for messages of the open chat.
pub fn start(app: &AppWindow, s: &Arc<Shared>, from: &str, ids: Vec<String>) {
    let n = originals(s, from, &ids).len();
    if n == 0 {
        crate::ui::show_toast(app, "Bu mesaj iletilemez");
        return;
    }
    PICKER.with_borrow_mut(|p| {
        p.contacts = false;
        p.from = from.to_string();
        p.ids = ids;
        p.selected.clear();
    });
    let g = app.global::<ForwardState>();
    g.set_contacts(false);
    g.set_search("".into());
    g.set_what(format!("{n} mesaj").into());
    fill(app, s);
    g.set_open(true);
}

/// Opens the picker to send people as contact cards into the open chat.
pub fn start_contacts(app: &AppWindow, s: &Arc<Shared>) {
    PICKER.with_borrow_mut(|p| {
        p.contacts = true;
        p.from = app.get_current_chat_id().to_string();
        p.ids.clear();
        p.selected.clear();
    });
    let g = app.global::<ForwardState>();
    g.set_contacts(true);
    g.set_search("".into());
    g.set_what("".into());
    fill(app, s);
    g.set_open(true);
}

/// People that can be sent as a card: first the phone's saved contacts,
/// then other 1:1 chats with a phone number; each part in Turkish
/// alphabetical order, matching `search`.
pub fn people(data: &crate::store::Data, search: &str) -> Vec<(String, String)> {
    let search = search.to_lowercase();
    let mut out: Vec<(String, String, bool)> = Vec::new();
    let mut add = |jid: &str, name: String, saved: bool| {
        if jid.ends_with("@s.whatsapp.net") && !name.trim().is_empty() && !out.iter().any(|(j, _, _)| j == jid) {
            out.push((jid.to_string(), name, saved));
        }
    };
    for (jid, name) in &data.contacts {
        add(jid, name.clone(), true);
    }
    for c in data.chats.values().filter(|c| !c.is_group()) {
        add(&c.id, c.display_name(), false);
    }
    out.retain(|(j, n, _)| search.is_empty() || n.to_lowercase().contains(&search) || j.contains(&search));
    out.sort_by(|a, b| (!a.2, sort_key(&a.1)).cmp(&(!b.2, sort_key(&b.1))));
    out.into_iter().map(|(j, n, _)| (j, n)).collect()
}

/// Key for Turkish alphabetical order (a b c ç d … g ğ h ı i … o ö … s ş … u ü …),
/// ignoring case.
fn sort_key(name: &str) -> Vec<u32> {
    name.trim()
        .chars()
        .map(|c| {
            let c = match c {
                'I' => 'ı',
                'İ' => 'i',
                c => c.to_lowercase().next().unwrap_or(c),
            };
            // Each letter gets twice its code; Turkish letters sit right after their base.
            match c {
                'ç' => 'c' as u32 * 2 + 1,
                'ğ' => 'g' as u32 * 2 + 1,
                'ı' => 'h' as u32 * 2 + 1,
                'ö' => 'o' as u32 * 2 + 1,
                'ş' => 's' as u32 * 2 + 1,
                'ü' => 'u' as u32 * 2 + 1,
                c => c as u32 * 2,
            }
        })
        .collect()
}

fn fill(app: &AppWindow, s: &Shared) {
    let g = app.global::<ForwardState>();
    let search = g.get_search().to_string();
    let now = chrono::Utc::now().timestamp();
    let data = s.data.lock().unwrap();
    let media_dir = s.media_dir();
    PICKER.with_borrow(|p| {
        if p.contacts {
            let items: Vec<PickItem> = people(&data, &search)
                .into_iter()
                .take(300)
                .map(|(jid, name)| {
                    let mut item = crate::ChatItem { id: jid.clone().into(), ..Default::default() };
                    crate::ui::set_photo(&mut item, &data, &media_dir);
                    PickItem {
                        selected: p.selected.contains(&jid),
                        initial: name.chars().next().map(|c| c.to_uppercase().to_string()).unwrap_or_default().into(),
                        tint: crate::ui::tint(&jid),
                        id: jid.into(),
                        name: name.into(),
                        photo: item.photo,
                        has_photo: item.has_photo,
                        group: false,
                    }
                })
                .collect();
            p.model.set_vec(items);
            g.set_chats(ModelRc::from(p.model.clone()));
            g.set_picked(p.selected.len() as i32);
            return;
        }
        let items: Vec<PickItem> = data
            .visible_chats(Filter::All, &search)
            .into_iter()
            .filter(|c| !crate::backend::hidden_chat(&c.id))
            .take(300)
            .map(|c| {
                let mut item = crate::ui::chat_item(&data, c, now);
                crate::ui::set_photo(&mut item, &data, &media_dir);
                PickItem {
                    selected: p.selected.contains(&c.id),
                    id: item.id,
                    name: item.name,
                    initial: item.initial,
                    tint: item.tint,
                    photo: item.photo,
                    has_photo: item.has_photo,
                    group: item.group,
                }
            })
            .collect();
        p.model.set_vec(items);
        g.set_chats(ModelRc::from(p.model.clone()));
        g.set_picked(p.selected.len() as i32);
    });
}

fn toggle(app: &AppWindow, id: &str) {
    PICKER.with_borrow_mut(|p| {
        match p.selected.iter().position(|x| x == id) {
            Some(i) => {
                p.selected.remove(i);
            }
            None => p.selected.push(id.to_string()),
        }
        for row in 0..p.model.row_count() {
            let mut item = p.model.row_data(row).unwrap();
            let on = p.selected.iter().any(|x| x.as_str() == item.id.as_str());
            if item.selected != on {
                item.selected = on;
                p.model.set_row_data(row, item);
            }
        }
        app.global::<ForwardState>().set_picked(p.selected.len() as i32);
    });
}

fn close(app: &AppWindow) {
    PICKER.with_borrow_mut(|p| {
        p.ids.clear();
        p.selected.clear();
        p.model.set_vec(Vec::new());
    });
    app.global::<ForwardState>().set_open(false);
}

pub fn install(app: &AppWindow, shared: &Arc<Shared>) {
    let g = app.global::<ForwardState>();
    let (s, weak) = (shared.clone(), app.as_weak());
    g.on_start_with(move |ids| {
        let Some(app) = weak.upgrade() else { return };
        let from = app.get_current_chat_id().to_string();
        let ids = ids.split('\n').filter(|i| !i.is_empty()).map(str::to_string).collect();
        start(&app, &s, &from, ids);
    });
    let (s, weak) = (shared.clone(), app.as_weak());
    g.on_search_changed(move |_| {
        if let Some(app) = weak.upgrade() {
            fill(&app, &s);
        }
    });
    let weak = app.as_weak();
    g.on_toggle(move |id| {
        if let Some(app) = weak.upgrade() {
            toggle(&app, &id);
        }
    });
    let weak = app.as_weak();
    g.on_cancel(move || {
        if let Some(app) = weak.upgrade() {
            close(&app);
        }
    });
    let (s, weak) = (shared.clone(), app.as_weak());
    g.on_send(move || {
        let Some(app) = weak.upgrade() else { return };
        let (contacts, from, ids, to) =
            PICKER.with_borrow(|p| (p.contacts, p.from.clone(), p.ids.clone(), p.selected.clone()));
        if to.is_empty() {
            return;
        }
        if contacts {
            let people = {
                let data = s.data.lock().unwrap();
                let all = people(&data, "");
                to.iter()
                    .filter_map(|j| all.iter().find(|(x, _)| x == j).cloned())
                    .collect::<Vec<_>>()
            };
            s.send(crate::backend::Cmd::SendContacts { chat: from, people });
            close(&app);
            app.invoke_scroll_to_bottom();
            return;
        }
        let n = to.len();
        s.send(crate::backend::Cmd::Forward { from, ids, to: to.clone() });
        close(&app);
        crate::ui::show_toast(&app, &if n > 1 { format!("{n} sohbete iletildi") } else { "İletildi".into() });
        if to.iter().any(|c| c.as_str() == app.get_current_chat_id().as_str()) {
            app.invoke_scroll_to_bottom();
        }
    });
}

#[cfg(test)]
mod tests {

    #[test]
    fn people_saved_contacts_first_in_turkish_order() {
        let mut d = crate::store::Data::default();
        for (j, n) in [("1@s.whatsapp.net", "Zeynep"), ("2@s.whatsapp.net", "Çağla"), ("3@s.whatsapp.net", "can"), ("4@s.whatsapp.net", "Ilgın"), ("5@s.whatsapp.net", "İrem")] {
            d.contacts.insert(j.into(), n.into());
        }
        d.chats.insert("9@s.whatsapp.net".into(), crate::store::Chat { id: "9@s.whatsapp.net".into(), name: Some("Ahmet".into()), ..Default::default() });
        let names: Vec<String> = people(&d, "").into_iter().map(|(_, n)| n).collect();
        assert_eq!(names, ["can", "Çağla", "Ilgın", "İrem", "Zeynep", "Ahmet"]);
    }
    use super::*;

    fn text(id: &str, t: &str) -> Msg {
        Msg { id: id.into(), text: t.into(), ack: store::ACK_SENT, seen: true, ..Default::default() }
    }

    #[test]
    fn what_can_be_forwarded() {
        assert!(can_forward(&text("a", "selam")));
        assert!(!can_forward(&text("a", "  ")));
        assert!(!can_forward(&Msg { deleted: true, ..text("a", "x") }));
        assert!(!can_forward(&Msg { media: "poll".into(), ..text("a", "📊 Pizza?") }));
        assert!(!can_forward(&Msg { from_me: true, ack: store::ACK_PENDING, ..text("local-1", "x") }));
        assert!(!can_forward(&Msg { from_me: true, failed: true, ..text("a", "x") }));
        assert!(can_forward(&Msg { media: "sticker".into(), ..text("a", "") }));
    }

    #[test]
    fn text_goes_out_marked_forwarded() {
        let out = outgoing(&text("a", "haber"), None, 1).unwrap();
        let ext = out.extended_text_message.as_option().unwrap();
        assert_eq!(ext.text.as_deref(), Some("haber"));
        let ctx = ext.context_info.as_option().unwrap();
        assert_eq!(ctx.is_forwarded, Some(true));
        assert_eq!(ctx.forwarding_score, Some(1));
        // What we send is read back as forwarded.
        assert_eq!(crate::backend::forward_score(&out), 1);
    }

    #[test]
    fn media_reuses_stored_keys_and_drops_the_quote() {
        let mut stored = wa::Message::default();
        let mut img = wa::message::ImageMessage::default();
        img.media_key = Some(vec![1, 2, 3]);
        img.direct_path = Some("/v/t62/abc".into());
        img.caption = Some("tatil".into());
        let mut quote = wa::ContextInfo::default();
        quote.stanza_id = Some("Q".into());
        img.context_info = MessageField::some(quote);
        stored.image_message = MessageField::some(img);

        let m = Msg { media: "image".into(), forwarded: 4, ..text("p", "📷 Fotoğraf tatil") };
        let out = outgoing(&m, Some(&stored), next_score(&m)).unwrap();
        let img = out.image_message.as_option().unwrap();
        assert_eq!(img.media_key.as_deref(), Some(&[1u8, 2, 3][..]));
        assert_eq!(img.caption.as_deref(), Some("tatil"));
        let ctx = img.context_info.as_option().unwrap();
        assert_eq!(ctx.stanza_id, None);
        assert_eq!(ctx.forwarding_score, Some(5));
        assert_eq!(crate::backend::forward_score(&out), crate::backend::FORWARDED_MANY);
        // Media without stored keys cannot go.
        assert!(outgoing(&m, None, 1).is_none());
    }

    #[test]
    fn copy_looks_like_the_original() {
        let m = Msg {
            media: "document".into(),
            file_name: "rapor.pdf".into(),
            size: 1200,
            sender: "Ayşe".into(),
            sender_id: "1@s.whatsapp.net".into(),
            reactions: vec![store::Reaction { by: "x".into(), emoji: "👍".into() }],
            pinned: true,
            ..text("d", "📄 rapor.pdf")
        };
        let c = local_copy(&m, "local-9", 50, store::ACK_PENDING);
        assert!(c.from_me && c.sender == "Sen" && c.sender_id.is_empty());
        assert_eq!((c.file_name.as_str(), c.size, c.forwarded), ("rapor.pdf", 1200, 1));
        assert!(c.reactions.is_empty() && !c.pinned && c.ts == 50);
        assert!(c.pending());
    }
}
