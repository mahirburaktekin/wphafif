//! @mentions in groups (issue #29).
//!
//! On the wire a mention is "@<number>" in the text plus the person's JID in
//! `contextInfo.mentionedJid`. Here the number is shown as the person's
//! name, a message that mentions the user is marked, and in the input box
//! typing "@" offers the group's members.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use slint::{ComponentHandle, Model, ModelRc, VecModel};
use whatsapp_rust::prelude::*;

use crate::store::Data;
use crate::ui::Shared;
use crate::{AppWindow, MentionItem, MentionState};

/// The JIDs a message mentions.
pub fn mentioned(msg: &wa::Message) -> Vec<String> {
    crate::backend::context_info(msg.get_base_message())
        .map(|c| c.mentioned_jid.iter().filter(|j| !j.is_empty()).cloned().collect())
        .unwrap_or_default()
}

/// "905551234567" of "905551234567@s.whatsapp.net".
pub fn user_of(jid: &str) -> &str {
    jid.split(['@', ':']).next().unwrap_or("")
}

/// A person's name for a mention: address book, push name, else the number.
pub fn name_of(data: &Data, jid: &str) -> String {
    let resolved = data.resolve(jid);
    if data.me.iter().any(|m| m == jid || data.resolve(m) == resolved) {
        return "Sen".into();
    }
    data.contacts
        .get(jid)
        .or_else(|| data.contacts.get(resolved))
        .or_else(|| data.names.get(jid))
        .or_else(|| data.names.get(resolved))
        .cloned()
        .unwrap_or_else(|| crate::backend::fallback_name(data, jid))
}

/// Replaces "@<number>" of each mentioned person with "@Name".
pub fn render(data: &Data, text: &str, mentions: &[String]) -> String {
    let mut out = text.to_string();
    for jid in mentions {
        let user = user_of(jid);
        if user.is_empty() {
            continue;
        }
        let token = format!("@{user}");
        if out.contains(&token) {
            out = replace_token(&out, &token, &format!("@{}", name_of(data, jid)));
        }
    }
    out
}

/// Replaces `token` only where it is not followed by more digits, so "@90555"
/// does not eat into "@905551".
fn replace_token(text: &str, token: &str, with: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find(token) {
        let after = &rest[i + token.len()..];
        out.push_str(&rest[..i]);
        if after.chars().next().is_some_and(|c| c.is_ascii_digit()) {
            out.push_str(token);
        } else {
            out.push_str(with);
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

/// Whether one of `mentions` is the user (by phone number or LID).
pub fn mentions_me(data: &Data, mentions: &[String]) -> bool {
    mentions.iter().any(|m| {
        let r = data.resolve(m);
        data.me.iter().any(|me| me == m || me == r || data.resolve(me) == r)
    })
}

/// The words written as "@<word>" in a text, after a space or at the start
/// (so e-mail addresses are left out).
pub fn tokens(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for (i, _) in text.match_indices('@') {
        if text[..i].chars().next_back().is_some_and(|c| !c.is_whitespace()) {
            continue;
        }
        let word: String = text[i + 1..].chars().take_while(|c| c.is_ascii_alphanumeric()).collect();
        if !word.is_empty() && !out.contains(&word) {
            out.push(word);
        }
    }
    out
}

/// `mentionedJid` for an outgoing text: each "@<number>" that is a member
/// of the group (as the group knows them), or else a phone number.
pub fn outgoing(text: &str, members: &[String]) -> Vec<String> {
    tokens(text)
        .into_iter()
        .filter_map(|t| {
            let member = members.iter().find(|m| user_of(m) == t).cloned();
            let number = t.len() >= 8 && t.chars().all(|c| c.is_ascii_digit());
            member.or_else(|| number.then(|| format!("{t}@s.whatsapp.net")))
        })
        .collect()
}

/// The word being typed when it starts with "@": "@ay" gives "ay".
pub fn query(draft: &str) -> Option<&str> {
    let start = draft.rfind(|c: char| c.is_whitespace()).map(|i| i + 1).unwrap_or(0);
    let word = &draft[start..];
    let q = word.strip_prefix('@')?;
    (!q.contains('@')).then_some(q)
}

/// Members of `group` (not the user) whose name contains `q`, by name.
pub fn suggestions(data: &Data, group: &str, q: &str) -> Vec<(String, String)> {
    let q = q.to_lowercase();
    let mut out: Vec<(String, String)> = data
        .members
        .get(group)
        .into_iter()
        .flatten()
        .filter(|m| !mentions_me(data, std::slice::from_ref(m)))
        .map(|m| (m.clone(), name_of(data, m)))
        .filter(|(m, name)| q.is_empty() || name.to_lowercase().contains(&q) || user_of(m).starts_with(&q))
        .collect();
    out.sort_by(|a, b| a.1.to_lowercase().cmp(&b.1.to_lowercase()));
    out.truncate(8);
    out
}

/// Names picked in the input box, turned back into numbers on send.
#[derive(Default)]
struct Picks {
    list: Vec<(String, String)>,
    model: Rc<VecModel<MentionItem>>,
}

thread_local! {
    static PICKS: RefCell<Picks> = RefCell::default();
}

/// "@Ayşe" → "@905551234567" for the people picked from the list.
pub fn encode(text: &str, picks: &[(String, String)]) -> String {
    let mut out = text.to_string();
    // Longest names first, so "Ali Can" is not cut short by "Ali".
    let mut picks: Vec<&(String, String)> = picks.iter().collect();
    picks.sort_by_key(|(name, _)| std::cmp::Reverse(name.len()));
    for (name, jid) in picks {
        out = out.replace(&format!("@{name}"), &format!("@{}", user_of(jid)));
    }
    out
}

/// The text to send for what is in the input box.
pub fn take_encoded(text: &str) -> String {
    PICKS.with_borrow_mut(|p| {
        let out = encode(text, &p.list);
        p.list.clear();
        out
    })
}

/// Called as the draft changes: shows or hides the member list.
pub fn on_draft(app: &AppWindow, s: &Shared) {
    let g = app.global::<MentionState>();
    let chat = app.get_current_chat_id().to_string();
    let draft = app.get_draft().to_string();
    let found = match query(&draft) {
        Some(q) if chat.ends_with("@g.us") && app.get_editing_id().is_empty() => {
            suggestions(&s.data.lock().unwrap(), &chat, q)
        }
        _ => Vec::new(),
    };
    // Most key presses have no "@": leave the empty list and closed popup alone.
    if found.is_empty() && !g.get_open() && PICKS.with_borrow(|p| p.model.row_count() == 0) {
        return;
    }
    PICKS.with_borrow(|p| {
        p.model.set_vec(
            found.iter().map(|(jid, name)| MentionItem { jid: jid.into(), name: name.into() }).collect::<Vec<_>>(),
        );
    });
    g.set_open(!found.is_empty());
}

fn pick(app: &AppWindow, jid: &str, name: &str) {
    let draft = app.get_draft().to_string();
    let Some(q) = query(&draft) else { return };
    let start = draft.len() - q.len() - 1;
    app.set_draft(format!("{}@{name} ", &draft[..start]).into());
    PICKS.with_borrow_mut(|p| {
        if !p.list.iter().any(|(n, _)| n == name) {
            p.list.push((name.to_string(), jid.to_string()));
        }
    });
    app.global::<MentionState>().set_open(false);
    app.invoke_focus_input();
}

pub fn install(app: &AppWindow, shared: &Arc<Shared>) {
    let g = app.global::<MentionState>();
    PICKS.with_borrow(|p| g.set_items(ModelRc::from(p.model.clone())));
    let weak = app.as_weak();
    g.on_pick(move |jid, name| {
        if let Some(app) = weak.upgrade() {
            pick(&app, &jid, &name);
        }
    });
    let _ = shared;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data() -> Data {
        let mut d = Data::default();
        d.contacts.insert("905551@s.whatsapp.net".into(), "Ayşe".into());
        d.names.insert("777@lid".into(), "Mert".into());
        d.me = vec!["905550@s.whatsapp.net".into(), "999@lid".into()];
        d.members.insert(
            "g@g.us".into(),
            vec!["905551@s.whatsapp.net".into(), "777@lid".into(), "999@lid".into(), "905553@s.whatsapp.net".into()],
        );
        d
    }

    #[test]
    fn reads_mentions_from_context() {
        let mut ctx = wa::ContextInfo::default();
        ctx.mentioned_jid = vec!["905551@s.whatsapp.net".into(), String::new()];
        let m = wa::Message::text_with_context("@905551 bak", ctx);
        assert_eq!(mentioned(&m), ["905551@s.whatsapp.net"]);
        assert!(mentioned(&wa::Message::text("x")).is_empty());
    }

    #[test]
    fn numbers_become_names() {
        let d = data();
        let m = vec!["905551@s.whatsapp.net".to_string(), "777@lid".into(), "905553@s.whatsapp.net".into()];
        assert_eq!(render(&d, "@905551 ve @777 gelsin, @905553?", &m), "@Ayşe ve @Mert gelsin, @+905553?");
        // A longer number that starts the same stays.
        assert_eq!(render(&d, "@9055512 @905551", &m[..1]), "@9055512 @Ayşe");
        assert_eq!(render(&d, "e-posta a@b.com", &m), "e-posta a@b.com");
    }

    #[test]
    fn knows_when_it_is_me() {
        let mut d = data();
        assert!(mentions_me(&d, &["999@lid".into()]));
        assert!(!mentions_me(&d, &["905551@s.whatsapp.net".into()]));
        // By LID, once its number is known.
        d.learn_lid("4242@lid", "905550@s.whatsapp.net");
        assert!(mentions_me(&d, &["4242@lid".into()]));
    }

    #[test]
    fn outgoing_mentions_use_the_groups_addresses() {
        let d = data();
        let members = &d.members["g@g.us"];
        assert_eq!(outgoing("@777 ve @905551 ve @12345678", members), ["777@lid", "905551@s.whatsapp.net", "12345678@s.whatsapp.net"]);
        assert!(outgoing("mail@x.com @12 @ali", members).is_empty());
    }

    #[test]
    fn typing_at_offers_members() {
        assert_eq!(query("merhaba @ay"), Some("ay"));
        assert_eq!(query("@"), Some(""));
        assert_eq!(query("merhaba @ay "), None);
        assert_eq!(query("a@b"), None);
        let d = data();
        let names: Vec<String> = suggestions(&d, "g@g.us", "").into_iter().map(|(_, n)| n).collect();
        // Not the user; sorted by name.
        assert_eq!(names, ["+905553", "Ayşe", "Mert"]);
        let found = suggestions(&d, "g@g.us", "me");
        assert_eq!(found, [("777@lid".to_string(), "Mert".to_string())]);
        assert!(suggestions(&d, "other@g.us", "").is_empty());
    }

    #[test]
    fn picked_names_go_out_as_numbers() {
        let picks = vec![("Ali".to_string(), "1@s.whatsapp.net".to_string()), ("Ali Can".to_string(), "2@lid".to_string())];
        assert_eq!(encode("@Ali Can ve @Ali selam", &picks), "@2 ve @1 selam");
    }
}
