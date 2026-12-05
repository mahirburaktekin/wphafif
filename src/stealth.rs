//! Stealth mode (issue #15): read receipts, "typing…" and online presence
//! are not sent. It only hides the user's own signals; others' ticks and
//! typing still show. Messages read meanwhile count as read here, and no
//! receipts are sent for them later when the mode is turned off.

use crate::backend::Cmd;
use crate::settings::Settings;
use crate::store::Data;

/// Whether `cmd` must not reach WhatsApp. `chat_stealth` is the chat's own
/// switch, which hides both receipts and typing there.
pub fn blocks(cmd: &Cmd, st: &Settings, data: &Data) -> bool {
    let chat_on = |chat: &str| data.chats.get(chat).is_some_and(|c| c.stealth);
    match cmd {
        Cmd::Read { chat, .. } => st.stealth_read || chat_on(chat),
        Cmd::Typing { chat } => st.stealth_typing || chat_on(chat),
        _ => false,
    }
}

/// Whether any of the switches for all chats is on, for the title bar.
#[cfg(test)]
pub fn any_global(st: &Settings) -> bool {
    st.stealth_read || st.stealth_typing || st.stealth_online
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(chat: &str) -> Cmd {
        Cmd::Read { chat: chat.into(), items: vec![("A".into(), String::new())] }
    }

    fn typing(chat: &str) -> Cmd {
        Cmd::Typing { chat: chat.into() }
    }

    #[test]
    fn off_by_default() {
        let st = Settings::default();
        let d = Data::default();
        assert!(!any_global(&st));
        assert!(!blocks(&read("x"), &st, &d));
        assert!(!blocks(&typing("x"), &st, &d));
    }

    #[test]
    fn global_switches_are_separate() {
        let d = Data::default();
        let st = Settings { stealth_read: true, ..Default::default() };
        assert!(blocks(&read("x"), &st, &d));
        assert!(!blocks(&typing("x"), &st, &d));
        let st = Settings { stealth_typing: true, ..Default::default() };
        assert!(!blocks(&read("x"), &st, &d));
        assert!(blocks(&typing("x"), &st, &d));
        // Other actions always go.
        let st = Settings { stealth_read: true, stealth_typing: true, stealth_online: true, ..Default::default() };
        assert!(any_global(&st));
        assert!(!blocks(&Cmd::Send { chat: "x".into(), text: "a".into(), reply_to: None }, &st, &d));
    }

    #[test]
    fn status_views_follow_the_read_switch() {
        let d = Data::default();
        let seen = Cmd::Read { chat: crate::status::BROADCAST.into(), items: vec![("S".into(), "1@lid".into())] };
        assert!(!blocks(&seen, &Settings::default(), &d));
        assert!(blocks(&seen, &Settings { stealth_read: true, ..Default::default() }, &d));
    }

    #[test]
    fn per_chat_switch_hides_both_there_only() {
        let st = Settings::default();
        let mut d = Data::default();
        d.chat_mut("gizli").stealth = true;
        d.chat_mut("acik");
        assert!(blocks(&read("gizli"), &st, &d));
        assert!(blocks(&typing("gizli"), &st, &d));
        assert!(!blocks(&read("acik"), &st, &d));
        assert!(!blocks(&typing("acik"), &st, &d));
    }
}
