//! Drives the real window with Slint's headless testing backend: clicks
//! chats and chips, types, sends, and checks what ends up on screen.

use std::sync::Arc;

use i_slint_backend_testing::ElementHandle;
use slint::{ComponentHandle, Model};

use crate::demo::{self, ANNOUNCE, BLOCK, DM, GROUP};
use crate::store;
use crate::ui::{self, Shared};
use crate::AppWindow;

thread_local! {
    static INIT: () = i_slint_backend_testing::init_no_event_loop();
}

struct Ui {
    app: AppWindow,
    s: Arc<Shared>,
    _dir: std::path::PathBuf,
}

fn setup(mode: &str) -> Ui {
    INIT.with(|_| {});
    let dir = std::env::temp_dir().join(format!(
        "hafif-ui-{}-{}",
        std::process::id(),
        std::thread::current().name().unwrap_or("t").replace("::", "-")
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let app = AppWindow::new().unwrap();
    app.window().set_size(slint::LogicalSize::new(1200., 780.));
    app.show().unwrap();
    let s = Shared::new(app.as_weak(), dir.join("chats.json"));
    ui::install(&app, &s);
    demo::fill(&app, &s, mode);
    Ui { app, s, _dir: dir }
}

impl Ui {
    fn refresh(&self) {
        ui::refresh(&self.app, &self.s);
    }
    fn by_label(&self, label: &str) -> Vec<ElementHandle> {
        ElementHandle::find_by_accessible_label(&self.app, label).collect()
    }
    fn click(&self, label: &str) {
        let found = self.by_label(label);
        assert!(!found.is_empty(), "nothing labelled {label:?}");
        found[0].invoke_accessible_default_action();
    }
    fn input(&self, placeholder: &str) -> ElementHandle {
        i_slint_backend_testing::ElementQuery::from_root(&self.app)
            .match_descendants()
            .match_accessible_role(i_slint_backend_testing::AccessibleRole::TextInput)
            .find_all()
            .into_iter()
            .find(|e| e.accessible_placeholder_text().as_deref() == Some(placeholder))
            .unwrap_or_else(|| panic!("no input {placeholder:?}"))
    }
    /// Presses `key` while holding `mods`, as the keyboard would.
    fn keys(&self, mods: &[slint::platform::Key], key: impl Into<slint::SharedString>) {
        use slint::platform::WindowEvent;
        let w = self.app.window();
        for m in mods {
            w.dispatch_event(WindowEvent::KeyPressed { text: (*m).into() });
        }
        let key = key.into();
        w.dispatch_event(WindowEvent::KeyPressed { text: key.clone() });
        w.dispatch_event(WindowEvent::KeyReleased { text: key });
        for m in mods.iter().rev() {
            w.dispatch_event(WindowEvent::KeyReleased { text: (*m).into() });
        }
    }
    fn chat_names(&self) -> Vec<String> {
        self.app.get_chats().iter().map(|c| c.name.to_string()).collect()
    }
    fn texts(&self) -> Vec<String> {
        self.app.get_messages().iter().map(|m| m.text.to_string()).collect()
    }
    fn msg(&self, id: &str) -> crate::MsgItem {
        self.app.get_messages().iter().find(|m| m.id == id).expect("message on screen")
    }
}

#[test]
fn opens_dm_with_messages_and_presence() {
    let t = setup("main");
    assert_eq!(t.app.get_current_chat_id(), DM);
    assert_eq!(t.app.get_current_chat().name, "Ayşe");
    assert_eq!(t.app.get_current_subtitle(), "çevrimiçi");
    assert!(t.app.get_current_subtitle_live());
    assert_eq!(t.texts().last().unwrap(), "Yolda");
    // Message bubbles are on screen with their tick state.
    let bubble = t.by_label("Evet 8 gibi oradayım");
    assert!(bubble.iter().any(|e| e.accessible_description().as_deref() == Some("read")));
}

#[test]
fn chat_list_order_pins_first() {
    let t = setup("main");
    let names = t.chat_names();
    assert_eq!(names[0], "Ayşe", "pinned chat first: {names:?}");
    assert!(!names.contains(&"Kargo".to_string()), "archived chat hidden");
}

#[test]
fn clicking_group_opens_it_and_clears_unread() {
    let t = setup("main");
    t.click("Halı saha");
    assert_eq!(t.app.get_current_chat_id(), GROUP);
    assert_eq!(t.s.data.lock().unwrap().chats[GROUP].unread, 0);
    assert_eq!(t.app.get_current_subtitle(), "Mert yazıyor…");
    let msgs = t.app.get_messages();
    let first = msgs.row_data(0).unwrap();
    assert!(first.show_sender && first.sender == "Mert");
}

#[test]
fn unread_separator_marks_first_unread_until_leaving() {
    let t = setup("main");
    let (first, n) = {
        let data = t.s.data.lock().unwrap();
        crate::ui::first_unread(&data.chats[GROUP]).expect("demo group has unread messages")
    };
    t.click("Halı saha");
    let labels: Vec<_> = t.app.get_messages().iter().filter(|m| !m.unread_label.is_empty()).collect();
    assert_eq!(labels.len(), 1);
    assert_eq!(labels[0].id, first.as_str());
    assert_eq!(labels[0].unread_label, format!("{n} okunmamış mesaj").as_str());
    // Still there while the chat stays open, gone after switching away and back.
    t.refresh();
    assert!(t.app.get_messages().iter().any(|m| !m.unread_label.is_empty()));
    t.click("Ayşe");
    t.click("Halı saha");
    assert!(t.app.get_messages().iter().all(|m| m.unread_label.is_empty()));
}

#[test]
fn filter_chips_narrow_the_list() {
    let t = setup("main");
    t.click("Gruplar");
    t.refresh();
    let names = t.chat_names();
    assert!(names.iter().all(|n| ["Halı saha", "B Blok", "Duyurular"].contains(&n.as_str())), "{names:?}");
    t.click("Okunmamış");
    t.refresh();
    let names = t.chat_names();
    assert!(names.contains(&"B Blok".to_string()));
    t.click("Arşiv");
    t.refresh();
    assert_eq!(t.chat_names(), vec!["Kargo"]);
    t.click("Topluluklar");
    t.refresh();
    // The community's header, closed; opened, its groups, announcements first.
    assert_eq!(t.chat_names(), vec!["Site Sakinleri"]);
    let id = t.app.get_chats().row_data(0).unwrap().id;
    t.app.invoke_chat_action("toggle-community".into(), id);
    assert_eq!(t.chat_names(), vec!["Site Sakinleri", "Duyurular", "B Blok"]);
    t.click("Tümü");
    t.refresh();
    assert!(t.chat_names().len() >= 6);
}

#[test]
fn phone_lists_in_the_rail_narrow_the_list() {
    let t = setup("main");
    t.click("Liste: İş");
    t.refresh();
    assert_eq!(t.chat_names(), vec!["Halı saha"]);
    assert_eq!(t.app.get_list_name(), "İş");
    t.click("Liste: Favoriler");
    t.refresh();
    assert_eq!(t.chat_names(), vec!["Ayşe"]);
    t.click("Tümü");
    t.refresh();
    assert_eq!(t.app.get_list_name(), "");
}

#[test]
fn keyboard_shortcuts_move_between_chats_and_pages() {
    use slint::platform::Key;
    let t = setup("main");
    let ids: Vec<String> = t.app.get_chats().iter().filter(|c| !c.header).map(|c| c.id.to_string()).collect();
    let at = |id: &str| ids.iter().position(|x| x == id).unwrap();
    let start = t.app.get_current_chat_id().to_string();
    // Ctrl+Tab and Alt+↓ go down the list, Ctrl+Shift+Tab and Alt+↑ back up.
    t.keys(&[Key::Control], Key::Tab);
    assert_eq!(at(&t.app.get_current_chat_id()), at(&start) + 1);
    t.keys(&[Key::Alt], Key::DownArrow);
    assert_eq!(at(&t.app.get_current_chat_id()), at(&start) + 2);
    t.keys(&[Key::Alt], Key::UpArrow);
    t.keys(&[Key::Control, Key::Shift], Key::Tab);
    assert_eq!(t.app.get_current_chat_id(), start.as_str());
    // ⌘/Ctrl+1: the first pinned chat.
    t.keys(&[Key::Alt], Key::DownArrow);
    let first_pinned = t.app.get_pinned().row_data(0).unwrap().id;
    t.keys(&[Key::Control], "1");
    assert_eq!(t.app.get_current_chat_id(), first_pinned);
    // ⌘/Ctrl+, opens the settings; Esc closes them.
    t.keys(&[Key::Control], ",");
    assert!(t.app.get_show_settings());
    t.keys(&[], Key::Escape);
    assert!(!t.app.get_show_settings());
}

#[test]
fn keyboard_shortcuts_reply_to_and_edit_the_last_message() {
    use slint::platform::Key;
    let t = setup("main");
    let msgs = t.app.get_messages();
    let last = msgs.iter().filter(|m| !m.deleted && !m.id.is_empty()).last().unwrap();
    t.keys(&[Key::Control], "r");
    assert_eq!(t.app.get_reply_id(), last.id);
    // Esc drops the reply.
    t.keys(&[], Key::Escape);
    assert_eq!(t.app.get_reply_id(), "");
    match msgs.iter().filter(|m| !m.deleted && m.can_edit).last() {
        Some(own) => {
            t.keys(&[Key::Control], "e");
            assert_eq!(t.app.get_editing_id(), own.id);
            assert_eq!(t.app.get_draft(), own.text);
        }
        None => {
            t.keys(&[Key::Control], "e");
            assert_eq!(t.app.get_editing_id(), "");
        }
    }
}

#[test]
fn community_header_opens_its_groups() {
    let t = setup("main");
    t.click("Topluluklar");
    t.refresh();
    // Closed at first: only the header.
    assert_eq!(t.chat_names(), vec!["Site Sakinleri"]);
    let header = t.app.get_chats().row_data(0).unwrap();
    assert!(header.header && header.folded);
    assert_eq!(header.preview, "2 grup");
    // A click opens its groups below it, and it stays open.
    t.app.invoke_chat_action("toggle-community".into(), header.id.clone());
    assert_eq!(t.chat_names().len(), 3);
    assert!(!t.app.get_chats().row_data(0).unwrap().folded);
    assert!(t.app.get_chats().iter().skip(1).all(|c| c.nested && c.community.is_empty()));
    assert_eq!(t.s.data.lock().unwrap().open_communities, vec![demo::COMMUNITY.to_string()]);
    t.app.invoke_chat_action("toggle-community".into(), header.id);
    assert_eq!(t.chat_names(), vec!["Site Sakinleri"]);
    assert_eq!(t.app.get_current_chat_id(), DM);
}

#[test]
fn full_list_groups_communities_under_one_row() {
    let t = setup("main");
    let names = t.chat_names();
    assert!(names.contains(&"Site Sakinleri".to_string()), "{names:?}");
    assert!(!names.contains(&"B Blok".to_string()) && !names.contains(&"Duyurular".to_string()), "{names:?}");
    // The community sits where its newest group would be.
    let rows: Vec<_> = t.app.get_chats().iter().collect();
    let at = rows.iter().position(|c| c.header).unwrap();
    assert!(rows[at].folded);
    let id = rows[at].id.clone();
    t.app.invoke_chat_action("toggle-community".into(), id.clone());
    let names = t.chat_names();
    assert_eq!(&names[at + 1..at + 3], ["Duyurular", "B Blok"], "{names:?}");
    // Opening a group from it works like any chat.
    t.click("B Blok");
    assert_eq!(t.app.get_current_chat_id(), demo::BLOCK);
    // A search lists the groups by themselves.
    t.app.invoke_chat_action("toggle-community".into(), id);
    t.app.set_search("blok".into());
    t.refresh();
    assert_eq!(t.chat_names(), ["B Blok"]);
}

#[test]
fn mute_for_a_while_or_always() {
    let t = setup("main");
    let until = || t.s.data.lock().unwrap().chats[GROUP].muted_until;
    let now = chrono::Utc::now().timestamp();
    t.app.invoke_chat_action("mute-8h".into(), GROUP.into());
    assert!((until() - (now + 8 * 3600)).abs() < 5);
    t.app.invoke_chat_action("mute-1w".into(), GROUP.into());
    assert!((until() - (now + 7 * 24 * 3600)).abs() < 5);
    t.app.invoke_chat_action("mute".into(), GROUP.into());
    assert_eq!(until(), i64::MAX);
    t.app.invoke_chat_action("unmute".into(), GROUP.into());
    assert_eq!(until(), 0);
}

#[test]
fn failed_text_is_sent_again() {
    let t = setup("extras");
    assert_eq!(t.msg("a9").status, "failed");
    let text = t.msg("a9").text.to_string();
    t.app.invoke_msg_action("retry".into(), "a9".into(), "".into());
    t.refresh();
    let msgs = t.app.get_messages();
    assert!(!msgs.iter().any(|m| m.id == "a9"));
    let last = msgs.iter().filter(|m| m.mine).last().unwrap();
    assert_eq!(last.text, text.as_str());
    assert_ne!(last.status, "failed");
}

#[test]
fn sender_numbers_come_from_pn_or_lid() {
    let mut d = crate::store::Data::default();
    d.lid_to_pn.insert("123@lid".into(), "905551112233@s.whatsapp.net".into());
    assert_eq!(ui::sender_number(&d, "905554443322@s.whatsapp.net").as_deref(), Some("+905554443322"));
    assert_eq!(ui::sender_number(&d, "905554443322:7@s.whatsapp.net").as_deref(), Some("+905554443322"));
    assert_eq!(ui::sender_number(&d, "123@lid").as_deref(), Some("+905551112233"));
    assert_eq!(ui::sender_number(&d, "999@lid"), None);
}

#[test]
fn admins_only_group_shows_a_note_instead_of_the_input() {
    let t = setup("community");
    assert!(!t.by_label("Mesaj yaz").is_empty());
    t.s.data.lock().unwrap().chat_mut(BLOCK).read_only = true;
    t.refresh();
    assert!(t.app.get_current_chat().read_only);
    assert!(!t.by_label("Yalnızca yöneticiler mesaj gönderebilir").is_empty());
}

#[test]
fn community_chats_show_community_name() {
    let t = setup("community");
    assert_eq!(t.app.get_current_chat_id(), BLOCK);
    assert_eq!(t.app.get_current_subtitle(), "Site Sakinleri topluluğu");
    // Under a header the name is on the header row; in search results each
    // group carries it as a tag.
    let chats = t.app.get_chats();
    assert!(chats.row_data(0).is_some_and(|h| h.header && h.name == "Site Sakinleri"));
    t.click("Tümü");
    t.app.set_search("duyuru".into());
    t.refresh();
    let ann = t.app.get_chats().iter().find(|c| c.id == ANNOUNCE).unwrap();
    assert_eq!(ann.community, "Site Sakinleri");
}

#[test]
fn search_box_filters_chats() {
    let t = setup("main");
    t.input("Ara").set_accessible_value("ann");
    t.refresh();
    assert_eq!(t.chat_names(), vec!["Annem"]);
    t.input("Ara").set_accessible_value("");
    t.refresh();
    assert!(t.chat_names().len() > 1);
}

#[test]
fn typing_and_sending_a_message() {
    let t = setup("main");
    t.input("Mesaj yaz").set_accessible_value("Test mesajı");
    assert_eq!(t.app.get_draft(), "Test mesajı");
    t.click("Gönder");
    t.refresh();
    assert_eq!(t.texts().last().unwrap(), "Test mesajı");
    assert_eq!(t.app.get_draft(), "");
    assert_eq!(t.app.get_chats().row_data(0).unwrap().preview, "Test mesajı");
}

#[test]
fn reply_attaches_quote() {
    let t = setup("main");
    ui::msg_action(&t.app, &t.s, "reply", "a1", "");
    assert_eq!(t.app.get_reply_sender(), "Ayşe");
    assert_eq!(t.app.get_reply_text(), "Akşam geliyor musun?");
    t.input("Mesaj yaz").set_accessible_value("Geliyorum");
    t.click("Gönder");
    t.refresh();
    let last = t.app.get_messages().iter().last().unwrap();
    assert!(last.has_quote);
    assert_eq!(last.quote_text, "Akşam geliyor musun?");
    assert_eq!(t.app.get_reply_id(), "");
}

#[test]
fn edit_replaces_text() {
    let t = setup("main");
    // Fresh own message so it is inside the edit window.
    t.app.invoke_send_text(DM.into(), "yanlış yazdım".into());
    t.refresh();
    let id = t.app.get_messages().iter().last().unwrap().id.to_string();
    assert!(t.msg(&id).can_edit);
    ui::msg_action(&t.app, &t.s, "edit", &id, "");
    assert_eq!(t.app.get_draft(), "yanlış yazdım");
    assert_eq!(t.app.get_editing_id(), id.as_str());
    t.app.invoke_send_text(DM.into(), "doğru yazdım".into());
    t.refresh();
    let m = t.msg(&id);
    assert_eq!(m.text, "doğru yazdım");
    assert!(m.edited);
    assert_eq!(t.app.get_editing_id(), "");
}

#[test]
fn cancel_edit_clears_draft() {
    let t = setup("main");
    t.app.invoke_send_text(DM.into(), "abc".into());
    t.refresh();
    let id = t.app.get_messages().iter().last().unwrap().id.to_string();
    ui::msg_action(&t.app, &t.s, "edit", &id, "");
    t.app.invoke_cancel_compose();
    assert_eq!(t.app.get_editing_id(), "");
    assert_eq!(t.app.get_draft(), "");
}

#[test]
fn delete_for_everyone_and_for_me() {
    let t = setup("main");
    ui::msg_action(&t.app, &t.s, "revoke", "a2", "");
    t.refresh();
    assert!(t.msg("a2").deleted);
    ui::msg_action(&t.app, &t.s, "delete-me", "a1", "");
    t.refresh();
    assert!(!t.texts().contains(&"Akşam geliyor musun?".to_string()));
}

#[test]
fn react_and_remove_reaction() {
    let t = setup("main");
    ui::msg_action(&t.app, &t.s, "react", "a1", "👍");
    t.refresh();
    assert_eq!(t.msg("a1").reactions, "👍");
    ui::msg_action(&t.app, &t.s, "react", "a1", "");
    t.refresh();
    assert_eq!(t.msg("a1").reactions, "");
}

#[test]
fn pin_message_updates_banner() {
    let t = setup("main");
    assert_eq!(t.app.get_pinned_count(), 1);
    assert_eq!(t.app.get_pinned_text(), "Adres: Moda Cad. No 12, zil 3");
    ui::msg_action(&t.app, &t.s, "pin", "a1", "");
    t.refresh();
    assert_eq!(t.app.get_pinned_count(), 2);
    ui::msg_action(&t.app, &t.s, "unpin", "a3", "");
    ui::msg_action(&t.app, &t.s, "unpin", "a1", "");
    t.refresh();
    assert_eq!(t.app.get_pinned_count(), 0);
    assert_eq!(t.app.get_pinned_text(), "");
}

#[test]
fn chat_menu_pin_mute_archive() {
    let t = setup("main");
    t.app.invoke_chat_action("pin".into(), "905553334455@s.whatsapp.net".into());
    let annem = t.app.get_chats().iter().find(|c| c.name == "Annem").unwrap();
    assert!(annem.pinned);
    t.app.invoke_chat_action("mute".into(), "905553334455@s.whatsapp.net".into());
    let annem = t.app.get_chats().iter().find(|c| c.name == "Annem").unwrap();
    assert!(annem.muted);
    t.app.invoke_chat_action("archive".into(), "905553334455@s.whatsapp.net".into());
    assert!(!t.chat_names().contains(&"Annem".to_string()));
    t.app.set_filter("archived".into());
    t.refresh();
    assert!(t.chat_names().contains(&"Annem".to_string()));
}

#[test]
fn mark_unread_then_read() {
    let t = setup("main");
    let id = "905553334455@s.whatsapp.net";
    t.app.invoke_chat_action("unread".into(), id.into());
    assert_eq!(t.app.get_chats().iter().find(|c| c.id == id).unwrap().unread, 1);
    t.app.invoke_chat_action("read".into(), id.into());
    assert_eq!(t.app.get_chats().iter().find(|c| c.id == id).unwrap().unread, 0);
}

#[test]
fn deleting_open_chat_closes_it() {
    let t = setup("main");
    t.app.invoke_chat_action("delete".into(), DM.into());
    assert_eq!(t.app.get_current_chat_id(), "");
    assert!(!t.chat_names().contains(&"Ayşe".to_string()));
    assert_eq!(t.app.get_messages().row_count(), 0);
}

#[test]
fn drafts_follow_their_chat() {
    let t = setup("main");
    t.input("Mesaj yaz").set_accessible_value("Ayşe'ye taslak");
    t.click("Halı saha");
    assert_eq!(t.app.get_draft(), "");
    t.click("Ayşe");
    assert_eq!(t.app.get_draft(), "Ayşe'ye taslak");
}

#[test]
fn typing_does_not_save_the_cache() {
    let t = setup("main");
    t.s.dirty.store(false, std::sync::atomic::Ordering::Relaxed);
    t.input("Mesaj yaz").set_accessible_value("yazıyorum");
    // A save encodes the whole cache; key presses must not ask for one.
    assert!(!t.s.dirty.load(std::sync::atomic::Ordering::Relaxed));
    // Quitting keeps the open chat's draft.
    crate::ui::flush_draft(&t.app, &t.s);
    assert!(t.s.dirty.load(std::sync::atomic::Ordering::Relaxed));
    assert_eq!(t.s.data.lock().unwrap().drafts.get(DM).map(String::as_str), Some("yazıyorum"));
}

#[test]
fn drafts_survive_restart_and_show_in_list() {
    let t = setup("main");
    t.input("Mesaj yaz").set_accessible_value("yarın ararım");
    t.click("Halı saha");
    t.refresh();
    let row = t.app.get_chats().iter().find(|c| c.id == DM).unwrap();
    assert_eq!(row.preview, "Taslak: yarın ararım");
    t.s.save_if_dirty();
    let back = crate::db::Db::open(&t._dir.join("hafif.db")).unwrap().load().unwrap();
    assert_eq!(back.drafts.get(DM).map(String::as_str), Some("yarın ararım"));

    // Sending the text forgets the draft.
    t.click("Ayşe");
    assert_eq!(t.app.get_draft(), "yarın ararım");
    t.app.invoke_send_text(DM.into(), "yarın ararım".into());
    assert!(!t.s.data.lock().unwrap().drafts.contains_key(DM));
}

#[test]
fn read_receipts_show_ticks() {
    let t = setup("main");
    assert_eq!(t.msg("a2").status, "read");
    assert_eq!(t.msg("a5").status, "delivered");
    assert_eq!(t.msg("a9").status, "sent");
    assert_eq!(t.msg("a1").status, "");
    t.s.data.lock().unwrap().apply_receipt(DM, &["a9".to_string()], store::ACK_READ);
    t.refresh();
    assert_eq!(t.msg("a9").status, "read");
    assert_eq!(t.app.get_chats().row_data(0).unwrap().last_ack, 3);
}

#[test]
fn failed_message_is_marked() {
    let t = setup("extras");
    assert_eq!(t.msg("a9").status, "failed");
    assert_eq!(t.app.get_reply_sender(), "Ayşe");
    assert_eq!(t.app.get_draft(), "Yarın görüşürüz");
}

#[test]
fn empty_mode_shows_no_chats() {
    let t = setup("empty");
    assert_eq!(t.app.get_chats().row_count(), 0);
    assert!(!t.app.get_online());
}

#[test]
fn login_mode_shows_pair_code() {
    let t = setup("login");
    assert_eq!(t.app.get_view(), "login");
    assert_eq!(t.app.get_pair_code(), "K7QD-2M9X");
}

#[test]
fn long_chat_keeps_all_messages() {
    let t = setup("long");
    assert!(t.app.get_messages().row_count() >= 49);
}

#[test]
fn cache_survives_restart() {
    let t = setup("main");
    t.app.invoke_send_text(DM.into(), "kalıcı".into());
    t.s.save_if_dirty();
    let back = crate::db::Db::open(&t._dir.join("hafif.db")).unwrap().load().unwrap();
    assert!(back.chats[DM].msgs.iter().any(|m| m.text == "kalıcı"));
    assert_eq!(back.communities.get(demo::COMMUNITY).map(String::as_str), Some("Site Sakinleri"));
}

#[test]
fn sticker_picker_lists_and_sends() {
    let t = setup("main");
    assert_eq!(t.app.get_stickers().row_count(), 5);
    let first = t.app.get_stickers().row_data(0).unwrap();
    assert_eq!((first.id.as_str(), first.favorite), ("fav-demo", true), "phone favourites come first");
    assert!(first.image.size().width <= 112 && first.image.size().height <= 112);
    t.app.invoke_send_sticker("st1".into());
    t.refresh();
    let last = t.app.get_messages().iter().last().unwrap();
    assert_eq!(last.media, "sticker");
    assert!(last.has_thumb, "sent sticker shows its picture");
    assert_eq!(t.app.get_stickers().row_data(1).unwrap().id, "st1", "used sticker moves to the front of the recent ones");
}

#[test]
fn group_photo_only_on_first_message_per_sender() {
    let t = setup("group");
    let dir = t.s.media_dir();
    std::fs::create_dir_all(dir.join("avatars")).unwrap();
    let id = "123@s.whatsapp.net";
    image::RgbImage::new(48, 48).save(ui::avatar_path(&dir, id)).unwrap();
    {
        let mut d = t.s.data.lock().unwrap();
        d.avatars.insert(id.into(), "pic".into());
        let now = chrono::Utc::now().timestamp();
        for (i, sender) in [id, id, "456@s.whatsapp.net", id].iter().enumerate() {
            d.add_msg(GROUP, store::Msg {
                id: format!("avatar-{i}"), sender_id: sender.to_string(), sender: "Ali".into(),
                text: "test".into(), ts: now + 100 + i as i64, ..Default::default()
            });
        }
    }
    t.refresh();
    assert_eq!(t.msg("avatar-0").sender_photo.size().width, 48);
    assert!(!t.msg("avatar-1").show_sender);
    assert_eq!(t.msg("avatar-1").sender_photo.size().width, 0);
    assert!(t.msg("avatar-2").show_sender);
    assert_eq!(t.msg("avatar-2").sender_initial, "A");
    assert_eq!(t.msg("avatar-3").sender_photo.size().width, 48);
}

#[test]
fn received_sticker_shows_picture() {
    let t = setup("group");
    let st = t.msg("st0");
    assert_eq!(st.media, "sticker");
    assert!(st.has_thumb);
    // Decoded no larger than a bubble needs.
    assert_eq!(st.thumb.size().width, 224);
}

#[test]
fn poll_is_sent_with_options() {
    let t = setup("main");
    t.app.invoke_send_poll("Nerede?".into(), "Kadıköy".into(), "Beşiktaş".into(), "".into(), "".into());
    t.refresh();
    let last = t.app.get_messages().iter().last().unwrap();
    assert_eq!(last.text, "Nerede?");
    assert_eq!(last.media, "poll");
    let names: Vec<String> = last.poll_options.iter().map(|o| o.name.to_string()).collect();
    assert_eq!(names, ["Kadıköy", "Beşiktaş"]);
    // A poll needs a question and two options.
    let before = t.app.get_messages().row_count();
    t.app.invoke_send_poll("Tek".into(), "a".into(), "".into(), "".into(), "".into());
    t.refresh();
    assert_eq!(t.app.get_messages().row_count(), before);
}

#[test]
fn poll_shows_votes_and_takes_ours() {
    let t = setup("group");
    let p = t.msg("g-poll");
    assert_eq!(p.text, "Maç hangi gün olsun?");
    assert!(!p.poll_multi);
    assert_eq!(p.poll_summary, "3 kişi oy verdi");
    let salı = p.poll_options.row_data(0).unwrap();
    assert_eq!((salı.count, salı.mine), (2, true));
    assert_eq!(salı.voters, "Sen, Mert");
    // Clicking another option moves our vote there.
    // Clicking an option (the testing backend cannot reach rows of a
    // nested repeater reliably, so through the bubble's action).
    ui::msg_action(&t.app, &t.s, "vote", "g-poll", "Perşembe");
    t.refresh();
    let p = t.msg("g-poll");
    let counts: Vec<(i32, bool)> = p.poll_options.iter().map(|o| (o.count, o.mine)).collect();
    assert_eq!(counts, [(1, false), (1, false), (1, true)]);
    // Clicking it again takes the vote back.
    ui::msg_action(&t.app, &t.s, "vote", "g-poll", "Perşembe");
    t.refresh();
    assert_eq!(t.msg("g-poll").poll_summary, "2 kişi oy verdi");
    assert!(t.msg("g-poll").poll_options.iter().all(|o| !o.mine));
}

#[test]
fn cards_show_link_place_and_contact() {
    let t = setup("cards");
    let link = t.msg("k1");
    assert_eq!(link.card_kind, "link");
    assert_eq!(link.card_title, "wphafif: Hafif WhatsApp istemcisi");
    // The previewed link is not repeated as a chip; the other one is.
    let chips: Vec<String> = link.links.iter().map(|l| l.to_string()).collect();
    assert_eq!(chips, ["example.org"]);
    let place = t.msg("k2");
    assert_eq!(place.card_kind, "location");
    assert_eq!(place.text, "", "the card says it all");
    assert!(place.card_url.contains("openstreetmap.org"));
    // "Sohbet başlat" opens a chat with the person on the card.
    ui::msg_action(&t.app, &t.s, "start-chat", "k3", "");
    assert_eq!(t.app.get_current_chat_id(), "905551234567@s.whatsapp.net");
    t.refresh();
    assert_eq!(t.app.get_current_chat().name, "Mert Kaya");
    assert!(t.chat_names().contains(&"Mert Kaya".to_string()));
}

#[test]
fn view_once_and_disappearing_messages() {
    let t = setup("vanish");
    let once = t.msg("v-once");
    assert_eq!((once.media.as_str(), once.text.as_str(), once.has_thumb), ("view-once", "Tek seferlik fotoğraf", false));
    assert!(t.app.get_messages().iter().all(|m| m.id != "v-gone"), "expired message is gone");
    assert_eq!(t.app.get_current_chat().ephemeral, "7 gün");
    assert!(!t.by_label("Süreli mesajlar: 7 gün").is_empty());
    // Turning the timer off from the chat menu.
    ui::chat_action(&t.app, &t.s, "ephemeral-0", DM);
    t.refresh();
    assert_eq!(t.app.get_current_chat().ephemeral, "");
    ui::chat_action(&t.app, &t.s, "ephemeral-86400", DM);
    t.refresh();
    assert_eq!(t.app.get_current_chat().ephemeral, "24 saat");
    // What we send now disappears after a day.
    let now = chrono::Utc::now().timestamp();
    let mut data = t.s.data.lock().unwrap();
    data.add_msg(DM, store::Msg { id: "local-x".into(), from_me: true, ts: now, ack: store::ACK_PENDING, ..Default::default() });
    let last = data.chats[DM].msgs.last().unwrap();
    assert_eq!(last.expires, now + 86_400);
}

#[test]
fn moving_sticker_is_marked_and_plays() {
    let t = setup("group");
    let m = t.msg("st-anim");
    assert!(m.animated && m.sticker_sound);
    assert!(!t.msg("st0").animated, "still sticker stays still");
    // Frames come from a helper thread; until then the still picture shows.
    let dir = t.s.media_dir();
    let first = crate::sticker_anim::frame(&dir, "st-anim", 0);
    assert_eq!(first.size().width, 0);
}

#[test]
fn contact_picker_lists_people() {
    let t = setup("main");
    t.app.invoke_attach("contact".into());
    let g = t.app.global::<crate::ForwardState>();
    assert!(g.get_open() && g.get_contacts());
    let names: Vec<String> = g.get_chats().iter().map(|c| c.name.to_string()).collect();
    assert!(names.contains(&"Annem".to_string()) && !names.contains(&"Halı saha".to_string()), "{names:?}");
    g.invoke_search_changed("ann".into());
    g.set_search("ann".into());
    g.invoke_search_changed("ann".into());
    assert_eq!(g.get_chats().row_count(), 1);
}

#[test]
fn compose_bar_has_tools_and_title_bar_controls() {
    let t = setup("main");
    for label in ["Ekle", "Çıkartmalar", "Gönder", "Küçült", "Büyüt", "Kapat"] {
        assert!(!t.by_label(label).is_empty(), "missing {label}");
    }
    // Voice messages are on: the mic shows while the draft is empty.
    assert!(!t.by_label("Sesli mesaj").is_empty());
    t.app.set_draft("x".into());
    assert!(t.by_label("Sesli mesaj").is_empty());
}

#[test]
fn attach_without_file_does_nothing() {
    let t = setup("main");
    let before = t.app.get_messages().row_count();
    t.app.invoke_attach("document".into());
    t.refresh();
    assert_eq!(t.app.get_messages().row_count(), before);
}

#[test]
fn hover_menu_button_is_reachable() {
    let t = setup("main");
    assert!(!t.by_label("Seçenekler").is_empty());
}

// ---------------------------------------------------------------- Gemini

use crate::ai::{self, Mode, tests::FakeLlm};
use crate::AiState;

impl Ui {
    fn ai(&self) -> AiState<'_> {
        self.app.global::<AiState>()
    }
    fn fake(&self, answers: &[&str]) -> Arc<FakeLlm> {
        let f = FakeLlm::with(answers);
        *self.s.ai.llm_override.lock().unwrap() = Some(f.clone());
        self.s.ai.simulate_typing.store(false, std::sync::atomic::Ordering::Relaxed);
        f
    }
    fn incoming(&self, chat: &str, id: &str, text: &str, now: i64) {
        self.s.data.lock().unwrap().add_msg(
            chat,
            store::Msg { id: id.into(), sender: "Ayşe".into(), text: text.into(), ts: now, ..Default::default() },
        );
    }
    /// Local sends use the wall clock; move the newest own message to the
    /// test's clock so the order stays right.
    fn sent_at(&self, chat: &str, ts: i64) {
        let mut data = self.s.data.lock().unwrap();
        let c = data.chats.get_mut(chat).unwrap();
        let m = c.msgs.iter_mut().filter(|m| m.id.starts_with("demo-")).max_by_key(|m| m.id.clone()).unwrap();
        m.ts = ts;
        c.msgs.sort_by_key(|m| m.ts);
    }
    /// Waits for a background Gemini call to finish.
    fn wait(&self, done: impl Fn() -> bool) {
        for _ in 0..200 {
            if done() {
                self.refresh();
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("timed out");
    }
}

/// Streams "Akşam" and then keeps going until it is cancelled.
struct EndlessLlm;

impl ai::Llm for EndlessLlm {
    fn generate(&self, _: &ai::Prompt) -> Result<String, String> {
        Err("unused".into())
    }
    fn stream(&self, _: &ai::Prompt, on_text: &mut dyn FnMut(&str) -> bool) -> Result<String, String> {
        for _ in 0..500 {
            if !on_text("Akşam") {
                return Err(ai::CANCELLED.into());
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        Ok("Akşam".into())
    }
}

#[test]
fn ai_answer_streams_in_and_can_be_cancelled() {
    let t = setup("main");
    t.fake(&[]);
    *t.s.ai.llm_override.lock().unwrap() = Some(Arc::new(EndlessLlm));
    t.ai().set_panel_open(true);
    t.refresh();
    t.ai().invoke_quick("summary".into());
    // Part of the answer shows while the request still runs.
    t.wait(|| t.s.ai.notes.lock().unwrap().get(DM).is_some_and(|n| n.len() == 2));
    assert!(t.ai().get_busy());
    assert_eq!(t.ai().get_notes().row_data(1).unwrap().text, "Akşam");
    assert!(!t.by_label("İptal").is_empty());
    t.click("İptal");
    assert!(!t.ai().get_busy());
    std::thread::sleep(std::time::Duration::from_millis(100));
    t.refresh();
    let notes: Vec<String> = t.ai().get_notes().iter().map(|n| format!("{}:{}", n.role, n.text)).collect();
    assert_eq!(notes, vec!["you:Sohbeti özetle", "ai:Akşam", "info:İptal edildi"]);
    // A new question works after cancelling.
    t.fake(&["• Akşam 8"]);
    t.ai().invoke_quick("summary".into());
    t.wait(|| t.s.ai.busy.lock().unwrap().is_none() && t.s.ai.notes.lock().unwrap()[DM].len() == 5);
    assert_eq!(t.ai().get_notes().row_data(4).unwrap().text, "• Akşam 8");
}

#[test]
fn ai_panel_opens_and_summarises_chat() {
    let t = setup("main");
    let fake = t.fake(&["• Akşam 8'de buluşma"]);
    t.refresh();
    assert!(t.by_label("Asistan paneli").is_empty());
    t.click("Asistan");
    assert!(t.ai().get_panel_open());
    assert!(!t.by_label("Asistan paneli").is_empty());
    t.click("Özetle");
    t.wait(|| t.s.ai.busy.lock().unwrap().is_none() && t.s.ai.notes.lock().unwrap()[DM].len() == 2);
    let notes: Vec<String> = t.ai().get_notes().iter().map(|n| format!("{}:{}", n.role, n.text)).collect();
    assert_eq!(notes, vec!["you:Sohbeti özetle", "ai:• Akşam 8'de buluşma"]);
    // The model saw the chat.
    assert!(fake.prompts.lock().unwrap()[0].user.contains("Ayşe: Akşam geliyor musun?"));
    // An answer can go into the message box.
    t.click("Mesaja koy");
    assert_eq!(t.app.get_draft(), "• Akşam 8'de buluşma");
    // Notes belong to their chat.
    t.click("Halı saha");
    assert_eq!(t.ai().get_notes().row_count(), 0);
}

#[test]
fn ai_free_question_and_errors_show_in_panel() {
    let t = setup("main");
    let fake = t.fake(&[]);
    fake.answers.lock().unwrap().push(Err("Gemini kotası doldu, biraz sonra tekrar dene".into()));
    t.ai().set_panel_open(true);
    t.refresh();
    t.ai().invoke_ask("Ne zaman buluşuyoruz?".into());
    t.wait(|| t.s.ai.busy.lock().unwrap().is_none());
    let last = t.ai().get_notes().row_data(1).unwrap();
    assert_eq!(last.role, "error");
    assert!(fake.prompts.lock().unwrap()[0].user.ends_with("İstek: Ne zaman buluşuyoruz?"));
}

#[test]
fn ai_suggest_mode_waits_for_approval() {
    let t = setup("main");
    let fake = t.fake(&["8'de oradayım 👍"]);
    t.ai().set_panel_open(true);
    t.refresh();
    t.click("Öner, ben onaylayayım");
    assert_eq!(t.s.ai.cfg.lock().unwrap().mode(DM), Mode::Suggest);
    assert_eq!(t.ai().get_mode(), "suggest");
    assert!(!t.by_label("Oto-yanıt durumu").is_empty(), "header shows the mode");
    t.incoming(DM, "in1", "akşam geliyor musun?", chrono::Utc::now().timestamp());
    let now = chrono::Utc::now().timestamp();
    // The user wrote a minute ago in the sample chat: nothing happens.
    assert!(ai::auto_reply(&t.s, DM, now).is_err());
    assert!(fake.prompts.lock().unwrap().is_empty());
    // Later, with the user away, a suggestion appears but nothing is sent.
    ai::auto_reply(&t.s, DM, now + 200).unwrap();
    t.refresh();
    assert_eq!(t.ai().get_suggestion(), "8'de oradayım 👍");
    assert_ne!(t.texts().last().unwrap(), "8'de oradayım 👍");
    assert!(fake.prompts.lock().unwrap()[0].system.contains("ağzından"));
    t.click("Yanıtı gönder");
    t.refresh();
    assert_eq!(t.texts().last().unwrap(), "8'de oradayım 👍");
    assert_eq!(t.ai().get_suggestion(), "");
}

#[test]
fn ai_discards_obsolete_replies_and_releases_failed_quota() {
    struct Interrupt(std::sync::Weak<Shared>, bool);
    impl ai::Llm for Interrupt {
        fn generate(&self, _: &ai::Prompt) -> Result<String, String> {
            let s = self.0.upgrade().unwrap();
            if self.1 {
                s.ai.cfg.lock().unwrap().set_mode(DM, Mode::Off);
            } else {
                let mut data = s.data.lock().unwrap();
                let chat = data.chats.get_mut(DM).unwrap();
                chat.msgs.last_mut().unwrap().id = "newer".into();
            }
            Ok("stale".into())
        }
    }
    let t = setup("main");
    let now = chrono::Utc::now().timestamp() + 200;
    t.incoming(DM, "old", "naber", now - 10);
    for disable in [true, false] {
        t.s.ai.cfg.lock().unwrap().set_mode(DM, Mode::Auto);
        *t.s.ai.llm_override.lock().unwrap() = Some(Arc::new(Interrupt(Arc::downgrade(&t.s), disable)));
        assert!(ai::auto_reply(&t.s, DM, now).is_err());
        assert_eq!(t.s.ai.cfg.lock().unwrap().sent_today(now), 0);
    }
    t.fake(&["deneme"]);
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    drop(rx);
    t.s.connect(tx);
    ai::auto_reply(&t.s, DM, now).unwrap();
    assert_eq!(t.s.ai.cfg.lock().unwrap().sent_today(now), 0);
}

#[test]
fn ai_auto_mode_sends_within_limits() {
    let t = setup("main");
    t.fake(&["tamamdır 😂", "olur", "[SKIP]"]);
    t.ai().set_panel_open(true);
    t.refresh();
    t.click("Otomatik");
    assert_eq!(t.ai().get_mode(), "auto");
    t.s.ai.cfg.lock().unwrap().min_gap_secs = 600;
    let now = chrono::Utc::now().timestamp() + 200;
    t.incoming(DM, "in1", "naber", now - 10);
    ai::auto_reply(&t.s, DM, now).unwrap();
    t.sent_at(DM, now + 5);
    t.refresh();
    assert_eq!(t.texts().last().unwrap(), "tamamdır 😂");
    assert_eq!(t.s.ai.cfg.lock().unwrap().sent_today(now), 1);
    // A new message right away: the per-chat wait holds it back.
    t.incoming(DM, "in2", "orada mısın", now + 190);
    let err = ai::auto_reply(&t.s, DM, now + 200).unwrap_err();
    assert!(err.contains("bekleme"), "{err}");
    // The limits survive a restart: they are in ai.json.
    let saved = std::fs::read_to_string(t._dir.join("ai.json")).unwrap();
    assert!(saved.contains(DM));
    // Later it answers again.
    t.incoming(DM, "in3", "geliyor musun", now + 3590);
    ai::auto_reply(&t.s, DM, now + 3600).unwrap();
    t.sent_at(DM, now + 3605);
    t.refresh();
    assert_eq!(t.texts().last().unwrap(), "olur");
    // Nothing new from Ayşe: no reply to our own message.
    assert_eq!(ai::auto_reply(&t.s, DM, now + 7200), Err("yanıt gerekmiyor".into()));
    // The model may decline to answer (e.g. "are you a bot?").
    t.incoming(DM, "in4", "bot musun?", now + 7190);
    assert_eq!(ai::auto_reply(&t.s, DM, now + 7200), Err("model yanıtlamamayı seçti".into()));
    t.refresh();
    assert_eq!(t.texts().last().unwrap(), "bot musun?");
}

#[test]
fn ai_groups_only_get_suggestions() {
    let t = setup("main");
    t.fake(&["selam"]);
    t.click("Halı saha");
    t.ai().set_panel_open(true);
    t.refresh();
    assert!(t.ai().get_is_group());
    t.ai().invoke_set_mode("auto".into());
    assert_eq!(t.s.ai.cfg.lock().unwrap().mode(GROUP), Mode::Suggest);
    t.click("Kapalı");
    assert_eq!(t.s.ai.cfg.lock().unwrap().mode(GROUP), Mode::Off);
    assert!(t.by_label("Oto-yanıt durumu").is_empty());
}

#[test]
fn ai_settings_save_key_and_build_persona() {
    let t = setup("main");
    // Tall enough that the settings page needs no scrolling.
    t.app.window().set_size(slint::LogicalSize::new(1200., 1300.));
    t.click("Asistan ayarları aç");
    t.refresh();
    assert!(!t.by_label("Asistan ayarları").is_empty());
    t.ai().set_api_key("  AIza-test  ".into());
    t.click("2 dk");
    t.click("10 yanıt");
    let fake = t.fake(&["Genel ton: samimi"]);
    t.click("Mesajlarımı tara ve oluştur");
    t.wait(|| !t.s.ai.persona_busy.load(std::sync::atomic::Ordering::Relaxed) && !t.s.ai.cfg.lock().unwrap().persona.is_empty());
    let prompt = fake.prompts.lock().unwrap()[0].clone();
    // Only own messages go to Gemini.
    assert!(prompt.user.contains("Uçuyor 🚀 RAM 30 MB"));
    assert!(!prompt.user.contains("Akşam geliyor musun?"));
    t.click("Kaydet");
    assert!(!t.ai().get_settings_open());
    let cfg = crate::ai::Config::load(&t._dir.join("ai.json"));
    // The key is in the credential store, not in the file.
    assert_eq!(cfg.api_key, "");
    assert!(!std::fs::read_to_string(t._dir.join("ai.json")).unwrap().contains("AIza-test"));
    assert_eq!(t.s.ai.keys.get(crate::providers::Provider::Gemini).unwrap().as_deref(), Some("AIza-test"));
    assert_eq!(cfg.persona, "Genel ton: samimi");
    assert_eq!(cfg.daily_cap, 10);
    assert_eq!(cfg.min_gap_secs, 120);
}

#[test]
fn ai_context_counts_are_chosen_clamped_and_saved() {
    let t = setup("main");
    t.app.window().set_size(slint::LogicalSize::new(1200., 1300.));
    t.click("Asistan ayarları aç");
    t.refresh();
    assert_eq!(t.ai().get_reply_context(), "30");
    assert_eq!(t.ai().get_assistant_context(), "80");
    assert!(!t.by_label("Öneri / oto-yanıt").is_empty());
    t.click("Tam metin");
    t.ai().set_reply_context("1000".into());
    t.ai().set_assistant_context("abc".into());
    t.ai().set_persona_msgs("500".into());
    t.click("Kaydet");
    let cfg = t.s.ai.cfg.lock().unwrap().clone();
    assert_eq!(cfg.reply_context, 500);
    assert_eq!(cfg.assistant_context, 80);
    assert_eq!(cfg.persona_msgs, 500);
    assert!(cfg.full_text);
    // The field shows the value that was kept.
    assert_eq!(t.ai().get_reply_context(), "500");
    let saved = crate::ai::Config::load(&t._dir.join("ai.json"));
    assert_eq!((saved.reply_context, saved.full_text), (500, true));
}

#[test]
fn ai_demo_mode_shows_panel() {
    let t = setup("ai");
    assert!(t.ai().get_panel_open());
    assert_eq!(t.ai().get_mode(), "suggest");
    assert!(!t.ai().get_suggestion().is_empty());
    assert_eq!(t.ai().get_notes().row_count(), 2);
}

#[test]
fn ai_working_key_is_saved_by_test_button() {
    let t = setup("main");
    t.fake(&["tamam"]);
    t.click("Asistan ayarları aç");
    t.refresh();
    t.ai().set_api_key(" AIza-yeni ".into());
    t.ai().set_model("gemini-3.5-flash-lite".into());
    t.click("Dene");
    let path = t._dir.join("ai.json");
    t.wait(|| path.exists());
    let cfg = crate::ai::Config::load(&path);
    assert_eq!(t.s.ai.keys.get(crate::providers::Provider::Gemini).unwrap().as_deref(), Some("AIza-yeni"));
    assert_eq!(cfg.model, "gemini-3.5-flash-lite");
}

#[test]
fn ai_provider_switch_keeps_keys_models_and_persona() {
    use crate::providers::Provider;
    let t = setup("main");
    t.click("Asistan ayarları aç");
    t.refresh();
    t.ai().set_api_key("AIza-g".into());
    t.ai().set_persona("Samimi".into());
    t.click("Kaydet");
    t.click("Asistan ayarları aç");
    t.refresh();
    t.ai().invoke_provider_changed("claude".into());
    assert_eq!(t.ai().get_provider(), "claude");
    assert_eq!(t.ai().get_api_key(), "");
    assert_eq!(t.ai().get_model(), crate::providers::CLAUDE_DEFAULT_MODEL);
    t.ai().set_api_key("sk-ant-x".into());
    t.ai().set_model("claude-haiku-5-5".into());
    t.click("Kaydet");
    t.ai().invoke_provider_changed("gemini".into());
    assert_eq!(t.ai().get_api_key(), "AIza-g");
    assert_eq!(t.ai().get_model(), "gemini-3.5-flash");
    t.ai().invoke_provider_changed("claude".into());
    assert_eq!(t.ai().get_api_key(), "sk-ant-x");
    assert_eq!(t.ai().get_model(), "claude-haiku-5-5");
    assert_eq!(t.s.ai.cfg.lock().unwrap().persona, "Samimi");
    assert_eq!(t.s.ai.keys.get(Provider::Claude).unwrap().as_deref(), Some("sk-ant-x"));
    let file = std::fs::read_to_string(t._dir.join("ai.json")).unwrap();
    assert!(!file.contains("sk-ant-x") && !file.contains("AIza-g"));
    assert!(file.contains("\"provider\": \"claude\""));
}

#[test]
fn old_key_in_file_moves_to_the_credential_store() {
    use crate::providers::{MemKeys, Provider};
    let dir = std::env::temp_dir().join(format!("hafif-keymove-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("ai.json"), r#"{"api_key":"AIza-eski","model":"gemini-3.5-flash"}"#).unwrap();
    let ai = crate::ai::Ai::with_keys(&dir, Box::new(MemKeys::default()));
    assert_eq!(ai.cfg.lock().unwrap().api_key, "AIza-eski");
    assert_eq!(ai.keys.get(Provider::Gemini).unwrap().as_deref(), Some("AIza-eski"));
    assert!(!std::fs::read_to_string(dir.join("ai.json")).unwrap().contains("AIza-eski"));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn voice_notes_show_player_transcript_and_translation() {
    let t = setup("voice");
    assert_eq!(t.app.get_current_chat_id(), demo::FRIEND);
    assert_eq!(t.by_label("Sesli mesajı oynat").len(), 3);
    let msgs = t.app.get_messages();
    let v1 = msgs.iter().find(|m| m.id == "v1").unwrap();
    assert!(v1.voice);
    assert_eq!(v1.duration, "0:12");
    assert_eq!(v1.wave.row_count(), crate::voice::WAVE_BARS);
    assert!(v1.transcript.starts_with("Hallo"));
    assert_eq!(v1.translation_label, "Almanca dilinden çevrildi");
    let v3 = msgs.iter().find(|m| m.id == "v3").unwrap();
    assert_eq!(v3.busy, "Yazıya dökülüyor…");
    // Only the own note without transcript offers the button.
    assert_eq!(t.by_label("Yazıya dök").len(), 1);
    // A refresh with nothing changed keeps the same rows (waveform models
    // are reused), so the list is not rebuilt.
    let before = t.app.get_messages().row_data(0).unwrap();
    t.refresh();
    assert!(before == t.app.get_messages().row_data(0).unwrap());
}

#[test]
fn recorded_note_is_sent_offline() {
    let t = setup("voice");
    let n = t.app.get_messages().row_count();
    let pcm = demo::sample_speech(2.0, 5);
    t.s.send(crate::backend::Cmd::SendVoice { chat: demo::FRIEND.into(), pcm });
    t.refresh();
    let msgs = t.app.get_messages();
    assert_eq!(msgs.row_count(), n + 1);
    let last = msgs.row_data(n).unwrap();
    assert!(last.voice && last.mine);
    assert_eq!(last.duration, "0:02");
    let ogg = std::fs::read(crate::voice_ui::ogg_path(&t.s, &last.id)).unwrap();
    assert!((crate::voice::decode_ogg(&ogg).unwrap().seconds() - 2.0).abs() < 0.05);
    let chat = t.s.data.lock().unwrap().chats[demo::FRIEND].clone();
    assert_eq!(chat.msgs.last().unwrap().preview(), "🎤 Sesli mesaj (0:02)");
}

#[test]
fn recording_bar_cancel_and_send_buttons() {
    let t = setup("voice");
    assert!(t.by_label("Kaydı sil").is_empty());
    let v = t.app.global::<crate::VoiceState>();
    v.set_recording(true);
    assert!(!t.by_label("Kaydı sil").is_empty());
    assert!(!t.by_label("Sesli mesajı gönder").is_empty());
    t.click("Kaydı sil");
    assert!(!v.get_recording());
    let n = t.app.get_messages().row_count();
    v.set_recording(true);
    t.click("Sesli mesajı gönder");
    t.refresh();
    // Nothing was recording, so nothing is sent.
    assert!(!v.get_recording());
    assert_eq!(t.app.get_messages().row_count(), n);
}

#[test]
fn auto_translate_toggle_in_header() {
    let t = setup("voice");
    t.click("Otomatik çeviriyi kapat");
    t.refresh();
    assert!(!t.s.data.lock().unwrap().chats[demo::FRIEND].auto_translate);
    assert!(!t.app.get_current_chat().auto_translate);
    t.click("Otomatik çeviriyi aç");
    t.refresh();
    assert!(t.s.data.lock().unwrap().chats[demo::FRIEND].auto_translate);
}

#[test]
fn transcribe_action_marks_note_busy() {
    let t = setup("voice");
    // Without whisper set up the worker fails; the note must not stay busy.
    unsafe { std::env::set_var("HAFIF_WHISPER", "/nonexistent/whisper-cli") };
    ui::msg_action(&t.app, &t.s, "transcribe", "v2", "");
    for _ in 0..100 {
        if t.s.data.lock().unwrap().chats[demo::FRIEND].msgs.iter().find(|m| m.id == "v2").unwrap().busy.is_empty() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    panic!("note stayed busy");
}


#[test]
fn paging_keeps_the_same_bubble_at_the_same_height() {
    use i_slint_backend_testing::mock_elapsed_time;
    use std::time::Duration;
    let t = setup("long");
    ui::open_chat(&t.app, &t.s, DM);
    let visible = || {
        i_slint_backend_testing::ElementQuery::from_root(&t.app)
            .match_descendants()
            .match_accessible_role(i_slint_backend_testing::AccessibleRole::TextInput)
            .find_all().into_iter()
            .filter_map(|e| {
                let value = e.accessible_value()?.to_string();
                value.starts_with("Uzun sohbet").then(|| (value, e.absolute_position().y))
            }).collect::<Vec<_>>()
    };
    let settle = || {
        for _ in 0..4 { mock_elapsed_time(Duration::from_millis(20)); }
    };
    settle();
    let center = || visible().into_iter().min_by_key(|(_, y)| (y - 390.).abs() as i32).expect("visible bubble");
    let check = |text: String, before: f32| {
        let rows = visible();
        assert!(rows.iter().any(|(id, y)| *id == text && (before - y).abs() < 2.),
            "{text} at {before} moved: {rows:?}");
    };
    let (first, before) = center();
    t.app.invoke_load_older();
    settle();
    check(first, before);
    t.app.invoke_load_older();
    settle();
    let (last, before) = center();
    t.app.invoke_load_newer();
    settle();
    check(last, before);
}

#[test]
fn long_chat_shows_one_page_and_grows_when_scrolled_up() {
    let t = setup("long");
    t.app.set_current_chat_id(DM.into());
    t.refresh();
    let total = t.s.data.lock().unwrap().chats[DM].msgs.len();
    assert!(total > 2 * ui::PAGE, "{total}");
    assert_eq!(t.app.get_messages().row_count(), ui::PAGE);
    let last = t.app.get_messages().row_data(ui::PAGE - 1).unwrap();
    assert_eq!(last.id, t.s.data.lock().unwrap().chats[DM].msgs.last().unwrap().id.as_str());
    t.app.invoke_load_older();
    assert_eq!(t.app.get_messages().row_count(), 2 * ui::PAGE);
    let first_page = t.app.get_messages().iter().map(|m| m.id).collect::<Vec<_>>();
    t.app.invoke_load_older();
    let older = t.app.get_messages().iter().map(|m| m.id).collect::<Vec<_>>();
    assert!(t.app.get_windowed());
    assert!(!t.app.invoke_at_bottom());
    assert!(older.len() <= ui::MAX_SHOWN);
    let overlap = older.iter().position(|id| *id == first_page[0]).unwrap();
    assert_eq!(&older[overlap..], &first_page[..older.len() - overlap]);
    t.app.invoke_load_newer();
    assert_eq!(t.app.get_messages().iter().map(|m| m.id).collect::<Vec<_>>(), first_page);
    assert!(!t.app.get_windowed());
    // Another chat starts again from one page.
    t.click("Halı saha");
    t.click("Ayşe");
    assert_eq!(t.app.get_messages().row_count(), ui::PAGE);
}

#[test]
fn forward_a_message_to_two_chats() {
    let t = setup("main");
    let fs = t.app.global::<crate::ForwardState>();
    t.app.invoke_msg_action("forward".into(), "a3".into(), "".into());
    assert!(fs.get_open());
    assert_eq!(fs.get_what(), "1 mesaj");
    // Search narrows the list; picking needs at least one chat.
    fs.set_search("hal".into());
    fs.invoke_search_changed("hal".into());
    let names: Vec<String> = fs.get_chats().iter().map(|c| c.name.to_string()).collect();
    assert_eq!(names, ["Halı saha"]);
    let row = t
        .by_label("Halı saha")
        .into_iter()
        .find(|e| e.accessible_role() == Some(i_slint_backend_testing::AccessibleRole::Checkbox))
        .expect("picker row");
    row.invoke_accessible_default_action();
    assert_eq!(fs.get_picked(), 1);
    assert_eq!(row.accessible_checked(), Some(true));
    fs.set_search("".into());
    fs.invoke_search_changed("".into());
    assert!(fs.get_chats().iter().any(|c| c.id == GROUP && c.selected));
    fs.invoke_toggle("905553334455@s.whatsapp.net".into());
    assert_eq!(fs.get_picked(), 2);
    fs.invoke_send();
    assert!(!fs.get_open());

    let data = t.s.data.lock().unwrap();
    for chat in [GROUP, "905553334455@s.whatsapp.net"] {
        let last = data.chats[chat].msgs.last().unwrap();
        assert!(last.from_me);
        assert_eq!(last.text, "Adres: Moda Cad. No 12, zil 3");
        // a3 was itself forwarded once in the sample.
        assert_eq!(last.forwarded, 2);
    }
    drop(data);
    t.app.invoke_open_chat(GROUP.into());
    t.app.set_current_chat_id(GROUP.into());
    t.refresh();
    assert_eq!(t.app.get_messages().iter().last().unwrap().forwarded, "İletildi");
}

#[test]
fn deleted_message_cannot_be_forwarded() {
    let t = setup("main");
    t.app.invoke_msg_action("forward".into(), "a8".into(), "".into());
    assert!(!t.app.global::<crate::ForwardState>().get_open());
}

#[test]
fn stealth_mode_per_chat_from_the_menu() {
    let t = setup("main");
    assert!(!t.app.get_current_chat().stealth);
    t.app.invoke_chat_action("stealth-on".into(), DM.into());
    assert!(t.s.data.lock().unwrap().chats[DM].stealth);
    assert!(t.app.get_current_chat().stealth);
    assert!(!t.by_label("Gizli mod").is_empty());
    // Read receipts and typing for this chat are held back; others still go.
    let st = crate::settings::Settings::default();
    let data = t.s.data.lock().unwrap();
    assert!(crate::stealth::blocks(&crate::backend::Cmd::Typing { chat: DM.into() }, &st, &data));
    assert!(!crate::stealth::blocks(&crate::backend::Cmd::Typing { chat: GROUP.into() }, &st, &data));
    drop(data);
    t.app.invoke_chat_action("stealth-off".into(), DM.into());
    assert!(!t.app.get_current_chat().stealth);
    assert!(t.by_label("Gizli mod").is_empty());
}

#[test]
fn block_from_chat_menu_and_unblock_from_settings() {
    let t = setup("main");
    let acc = t.app.global::<crate::AccountState>();
    assert_eq!(acc.get_blocked().row_count(), 0);
    t.app.invoke_chat_action("block".into(), DM.into());
    assert!(t.app.get_current_chat().blocked);
    let blocked: Vec<String> = acc.get_blocked().iter().map(|b| b.name.to_string()).collect();
    assert_eq!(blocked, ["Ayşe"]);
    acc.invoke_unblock(DM.into());
    t.refresh();
    assert!(!t.app.get_current_chat().blocked);
    assert_eq!(acc.get_blocked().row_count(), 0);
}

#[test]
fn own_accent_colour_from_hex_and_switches_use_it() {
    let t = setup("main");
    t.app.set_show_settings(true);
    // Tall enough that the whole page is on screen.
    t.app.window().set_size(slint::LogicalSize::new(1200., 2400.));
    let g = t.app.global::<crate::Settings>();
    // Not a colour: nothing changes.
    g.invoke_hex_entered("#12zz45".into());
    let before = g.get_accent();
    assert_eq!(g.get_accent_hex(), crate::settings::hex(before).as_str());
    // A light yellow: taken, written out, and marked light for dark text.
    g.invoke_hex_entered("FFE066".into());
    assert_eq!(g.get_accent(), slint::Color::from_rgb_u8(0xff, 0xe0, 0x66));
    assert_eq!(g.get_accent_hex(), "#ffe066");
    assert!(g.get_accent_light());
    // The page's switches are ours and still toggle by their name.
    let role = |label: &str, role| {
        t.by_label(label).into_iter().find(|e| e.accessible_role() == Some(role)).expect(label)
    };
    use i_slint_backend_testing::AccessibleRole;
    let was = g.get_notifications();
    let sw = role("Yeni mesajlarda bildirim göster", AccessibleRole::Switch);
    sw.invoke_accessible_default_action();
    assert_eq!(g.get_notifications(), !was);
    assert_eq!(sw.accessible_checked(), Some(!was));
    // Sliders take a value through accessibility too.
    role("Bulanıklık", AccessibleRole::Slider).set_accessible_value("0.2");
    assert!((g.get_blur() - 0.2).abs() < 1e-4);
}

#[test]
fn picked_background_replaces_the_built_in_one() {
    let t = setup("main");
    let g = t.app.global::<crate::Settings>();
    let data = t._dir.join("bg-data");
    let src = t._dir.join("photo.png");
    image::RgbImage::from_fn(64, 40, |x, y| image::Rgb([x as u8 * 3, y as u8 * 5, 90])).save(&src).unwrap();
    let name = crate::background::import(&data, &src).unwrap();
    assert!(ui::show_background(&t.app, &data, &name));
    assert!(g.get_custom_background());
    assert_eq!(g.get_background_id(), name.as_str());
    assert_eq!(g.get_background_image().size().width, 64);
    assert_eq!(g.get_backgrounds().row_count(), 1);
    // Back to the built-in photo; the picked one stays in the recent row.
    assert!(!ui::show_background(&t.app, &data, ""));
    assert!(!g.get_custom_background());
    assert_eq!(g.get_backgrounds().row_count(), 1);
    // A photo whose files are gone falls back to the built-in one.
    std::fs::remove_dir_all(crate::background::dir(&data)).unwrap();
    assert!(!ui::show_background(&t.app, &data, &name));
    assert_eq!(g.get_backgrounds().row_count(), 0);
}

#[test]
fn logout_with_wipe_returns_to_login_without_chats() {
    let t = setup("main");
    t.app.set_show_settings(true);
    // Tall enough that the account part of the page is not scrolled away.
    t.app.window().set_size(slint::LogicalSize::new(1200., 2600.));
    t.click("Çıkış yap");
    // Asks first; the switch chooses whether local data goes too.
    assert_eq!(t.app.get_view(), "main");
    t.click("Yerel verileri sil");
    t.click("Çıkış yap ve sil");
    assert!(t.s.data.lock().unwrap().chats.is_empty());
    assert!(t.s.current.lock().unwrap().is_empty());
    t.refresh();
    assert_eq!(t.app.get_chats().row_count(), 0);
}

fn planned(t: &Ui) -> Vec<crate::db::Scheduled> {
    t.s.db.lock().unwrap().as_ref().unwrap().scheduled(None).unwrap()
}

#[test]
fn scheduled_send_waits_for_confirmation_and_survives_failure() {
    let t = setup("main");
    let id = t.s.db.lock().unwrap().as_ref().unwrap().schedule_add(DM, "deneme", 1).unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    t.s.connect(tx);
    crate::schedule::tick_now(&t.app, &t.s);
    crate::schedule::tick_now(&t.app, &t.s);
    assert_eq!(planned(&t).len(), 1);
    let crate::backend::Cmd::Tracked { delivery, .. } = rx.try_recv().unwrap() else { panic!() };
    delivery.finish(false);
    crate::schedule::tick_now(&t.app, &t.s);
    assert!(rx.try_recv().is_err());
    assert_eq!(planned(&t).len(), 1);
    t.app.global::<crate::ScheduleState>().invoke_action("now".into(), id as i32);
    let crate::backend::Cmd::Tracked { delivery, .. } = rx.try_recv().unwrap() else { panic!() };
    delivery.finish(true);
    assert!(planned(&t).is_empty());
}

#[test]
fn plan_a_message_edit_it_and_let_it_go() {
    let t = setup("main");
    let g = t.app.global::<crate::ScheduleState>();
    t.app.set_draft("Doğum günün kutlu olsun!".into());
    g.invoke_open_new();
    assert!(g.get_open());
    assert_eq!(g.get_text(), "Doğum günün kutlu olsun!");
    // A time in the past is refused.
    g.set_date("01.01.2020".into());
    g.set_time("10:00".into());
    g.invoke_save();
    assert!(g.get_open());
    assert_eq!(g.get_error(), "Gelecekte bir zaman seç");
    g.invoke_preset("morning".into());
    g.invoke_save();
    assert!(!g.get_open());
    assert_eq!(t.app.get_draft(), "");
    assert_eq!(crate::schedule::planned_count(), 1);
    let p = &planned(&t)[0];
    assert_eq!((p.chat.as_str(), p.text.as_str()), (DM, "Doğum günün kutlu olsun!"));
    assert_eq!(g.get_items().row_data(0).unwrap().when.split(' ').next(), Some("yarın"));

    // Edit the text; then nothing goes out before its time.
    g.invoke_action("edit".into(), p.id as i32);
    assert!(g.get_editing());
    g.set_text("İyi ki doğdun!".into());
    g.invoke_save();
    assert_eq!(planned(&t)[0].text, "İyi ki doğdun!");
    let before = t.s.data.lock().unwrap().chats[DM].msgs.len();
    crate::schedule::tick_now(&t.app, &t.s);
    assert_eq!(t.s.data.lock().unwrap().chats[DM].msgs.len(), before);

    // Once due, it is sent and leaves the plan.
    let id = planned(&t)[0].id;
    t.s.db.lock().unwrap().as_ref().unwrap().schedule_update(id, "İyi ki doğdun!", 1).unwrap();
    crate::schedule::tick_now(&t.app, &t.s);
    assert_eq!(t.s.data.lock().unwrap().chats[DM].msgs.last().unwrap().text, "İyi ki doğdun!");
    assert!(planned(&t).is_empty());
    t.refresh();
    assert_eq!(crate::schedule::planned_count(), 0);
}

#[test]
fn cancel_a_planned_message() {
    let t = setup("main");
    let g = t.app.global::<crate::ScheduleState>();
    let id = t.s.db.lock().unwrap().as_ref().unwrap().schedule_add(DM, "belki", i64::MAX / 2).unwrap();
    t.refresh();
    assert_eq!(crate::schedule::planned_count(), 1);
    g.invoke_action("cancel".into(), id as i32);
    assert!(planned(&t).is_empty());
    assert_eq!(crate::schedule::planned_count(), 0);
}

#[test]
fn missed_plans_wait_for_the_user() {
    let t = setup("main");
    let g = t.app.global::<crate::ScheduleState>();
    let db = || t.s.db.lock();
    db().unwrap().as_ref().unwrap().schedule_add(DM, "kaçtı 1", 10).unwrap();
    db().unwrap().as_ref().unwrap().schedule_add(GROUP, "kaçtı 2", 20).unwrap();
    // As on start: they are found, but the timer leaves them alone.
    crate::schedule::check_missed_now(&t.app, &t.s);
    assert!(g.get_missed_open());
    assert_eq!(g.get_missed().row_count(), 2);
    assert_eq!(g.get_missed().row_data(1).unwrap().chat, "Halı saha");
    let before = t.s.data.lock().unwrap().chats[DM].msgs.len();
    crate::schedule::tick_now(&t.app, &t.s);
    assert_eq!(t.s.data.lock().unwrap().chats[DM].msgs.len(), before);
    assert_eq!(planned(&t).len(), 2);
    // Sending them is the user's choice.
    g.invoke_send_missed();
    assert!(!g.get_missed_open());
    assert!(planned(&t).is_empty());
    assert_eq!(t.s.data.lock().unwrap().chats[DM].msgs.last().unwrap().text, "kaçtı 1");

    // Dropping them sends nothing.
    db().unwrap().as_ref().unwrap().schedule_add(DM, "kaçtı 3", 30).unwrap();
    crate::schedule::check_missed_now(&t.app, &t.s);
    g.invoke_drop_missed();
    assert!(planned(&t).is_empty());
    assert_ne!(t.s.data.lock().unwrap().chats[DM].msgs.last().unwrap().text, "kaçtı 3");
}

#[test]
fn mentions_show_names_and_mark_the_chat() {
    let t = setup("group");
    let m = t.msg("g8");
    assert_eq!(m.text, "@Sen sen kaleye geç, @Can forvet");
    assert!(m.mentions_me);
    assert!(!t.msg("g6").mentions_me);
    // Opening the group read it, so the "@" is gone; it shows on others.
    let item = |id: &str| t.app.get_chats().iter().find(|c| c.id == id).unwrap();
    assert!(!item(GROUP).mention);
    t.s.data.lock().unwrap().chat_mut(BLOCK).mentioned = true;
    t.refresh();
    // B Blok sits in its closed community, whose header shows the "@".
    assert!(item(&format!("community:{}", demo::COMMUNITY)).mention);
    t.click("Topluluklar");
    t.app.invoke_chat_action("toggle-community".into(), format!("community:{}", demo::COMMUNITY).into());
    assert!(item(BLOCK).mention);
}

#[test]
fn typing_at_picks_a_member_and_sends_the_mention() {
    let t = setup("group");
    let ms = t.app.global::<crate::MentionState>();
    t.app.set_draft("Bence @me".into());
    t.app.invoke_typed(GROUP.into());
    assert!(ms.get_open());
    let names: Vec<String> = ms.get_items().iter().map(|i| i.name.to_string()).collect();
    assert_eq!(names, ["Mert"]);
    t.click("@Mert");
    assert!(!ms.get_open());
    assert_eq!(t.app.get_draft(), "Bence @Mert ");
    t.app.set_draft("Bence @Mert gelir".into());
    t.app.invoke_send_text(GROUP.into(), "Bence @Mert gelir".into());
    let data = t.s.data.lock().unwrap();
    let last = data.chats[GROUP].msgs.last().unwrap();
    assert_eq!(last.text, "Bence @mert gelir");
    assert_eq!(last.mentions, ["mert@s.whatsapp.net"]);
    drop(data);
    t.refresh();
    assert_eq!(t.app.get_messages().iter().last().unwrap().text, "Bence @Mert gelir");
    // Not in direct chats.
    t.app.invoke_open_chat(DM.into());
    t.app.set_current_chat_id(DM.into());
    t.app.set_draft("@".into());
    t.app.invoke_typed(DM.into());
    assert!(!ms.get_open());
}

#[test]
fn message_info_lists_readers_and_who_it_reached() {
    let t = setup("group");
    let g = t.app.global::<crate::InfoState>();
    t.app.invoke_msg_action("info".into(), "g3".into(), "".into());
    assert!(g.get_open());
    assert_eq!(g.get_text(), "Ben de");
    let names = |m: slint::ModelRc<crate::ReceiptRow>| m.iter().map(|r| r.name.to_string()).collect::<Vec<_>>();
    assert_eq!(names(g.get_read()), ["Mert"]);
    assert_eq!(names(g.get_delivered()), ["Can"]);
    assert_eq!(g.get_waiting(), 1);
    assert!(g.get_read().row_data(0).unwrap().time.starts_with("bugün") || g.get_read().row_data(0).unwrap().time.starts_with("dün"));
    // A new receipt shows the next time.
    crate::receipts::record(&t.s, GROUP, &["g3".into()], "selin@s.whatsapp.net", store::ACK_READ, chrono::Utc::now().timestamp());
    t.app.invoke_msg_action("info".into(), "g3".into(), "".into());
    assert_eq!(names(g.get_read()), ["Mert", "Selin"]);
    assert_eq!(g.get_waiting(), 0);
}

#[test]
fn statuses_view_reply_post_and_delete() {
    let t = setup("status");
    let g = t.app.global::<crate::StatusState>();
    assert!(g.get_open());
    // Ayşe and Lena have something new, Mert and Can were seen.
    assert_eq!(g.get_unseen(), 2);
    assert_eq!(g.get_people().row_count(), 4);
    assert_eq!(g.get_people().row_data(0).unwrap().unseen, 1);
    assert_eq!(g.get_mine_count(), 1);

    t.click("Durum: Ayşe");
    assert!(g.get_viewing());
    assert_eq!(g.get_viewer_name().as_str(), "Ayşe");
    assert!(!g.get_viewer_mine());
    // Viewing marks it seen.
    assert_eq!(g.get_unseen(), 1);

    let before = t.s.data.lock().unwrap().chats.get(DM).map(|c| c.msgs.len()).unwrap_or(0);
    let id = g.get_stories().row_data(0).unwrap().id;
    g.invoke_send_reply(id, "Çok güzel!".into());
    {
        let data = t.s.data.lock().unwrap();
        let msgs = &data.chats.get(DM).unwrap().msgs;
        assert_eq!(msgs.len(), before + 1);
        let last = msgs.last().unwrap();
        assert_eq!(last.text, "Çok güzel!");
        assert!(last.quote.as_ref().unwrap().text.starts_with("Durum: "));
    }

    // Past her last status the next person with something new opens.
    g.invoke_next_person();
    assert!(g.get_viewing());
    assert_eq!(g.get_viewer_name().as_str(), "Lena");
    t.click("Durumu kapat");
    assert!(!g.get_viewing());

    // A text status of our own, then deleted again.
    t.click("Yeni durum");
    assert!(g.get_composing());
    g.set_text("Selam dünya".into());
    g.invoke_post_text();
    assert!(!g.get_composing());
    assert_eq!(g.get_mine_count(), 2);
    g.invoke_open_person("".into());
    assert!(g.get_viewer_mine());
    let last = g.get_stories().row_count() - 1;
    let mine = g.get_stories().row_data(last).unwrap();
    assert_eq!(mine.text.as_str(), "Selam dünya");
    g.invoke_delete_story(mine.id);
    assert_eq!(g.get_mine_count(), 1);
}

fn press(t: &Ui, key: impl Into<slint::SharedString>) {
    let text = key.into();
    t.app.window().dispatch_event(slint::platform::WindowEvent::KeyPressed { text: text.clone() });
    t.app.window().dispatch_event(slint::platform::WindowEvent::KeyReleased { text });
}

fn press_with(t: &Ui, modifier: slint::platform::Key, key: slint::platform::Key) {
    let m: slint::SharedString = modifier.into();
    t.app.window().dispatch_event(slint::platform::WindowEvent::KeyPressed { text: m.clone() });
    press(t, key);
    t.app.window().dispatch_event(slint::platform::WindowEvent::KeyReleased { text: m });
}

#[test]
fn shift_enter_adds_a_line_enter_sends() {
    use slint::platform::Key;
    let t = setup("main");
    t.app.invoke_focus_input();
    press(&t, "a");
    press_with(&t, Key::Shift, Key::Return);
    press(&t, "b");
    assert_eq!(t.app.get_draft(), "a\nb");
    press(&t, Key::Return);
    t.refresh();
    assert_eq!(t.texts().last().unwrap(), "a\nb");
    assert_eq!(t.app.get_draft(), "");
}

#[test]
fn arrows_pick_a_message_to_reply_to() {
    use slint::platform::Key;
    let t = setup("main");
    t.app.invoke_focus_input();
    let ids: Vec<String> = t.app.get_messages().iter().filter(|m| !m.deleted).map(|m| m.id.to_string()).collect();
    let n = ids.len();
    assert!(n >= 3);
    // Up with an empty box picks the newest as the reply target at once.
    press(&t, Key::UpArrow);
    assert_eq!(t.by_label("Seçili mesaj").len(), 1);
    assert_eq!(t.app.get_reply_id(), ids[n - 1].as_str());
    press(&t, Key::UpArrow);
    press(&t, Key::DownArrow);
    press(&t, Key::UpArrow);
    assert_eq!(t.app.get_reply_id(), ids[n - 2].as_str());
    // Typing keeps the target; Enter sends the reply.
    press(&t, "x");
    assert_eq!(t.app.get_reply_id(), ids[n - 2].as_str());
    press(&t, Key::Return);
    t.refresh();
    let last = t.app.get_messages().iter().last().unwrap();
    assert!(last.has_quote);
    assert_eq!(t.app.get_reply_id(), "");
    assert!(t.by_label("Seçili mesaj").is_empty());

    // Esc lets go; Down past the newest too.
    press_with(&t, Key::Shift, Key::UpArrow);
    assert_eq!(t.by_label("Seçili mesaj").len(), 1);
    press(&t, Key::Escape);
    assert!(t.by_label("Seçili mesaj").is_empty());
    assert_eq!(t.app.get_reply_id(), "");
    press_with(&t, Key::Control, Key::UpArrow);
    press(&t, Key::DownArrow);
    assert!(t.by_label("Seçili mesaj").is_empty());
    assert_eq!(t.app.get_reply_id(), "");

    // While typing, plain arrows stay in the text; Shift+Up still picks.
    press(&t, "y");
    press(&t, Key::UpArrow);
    assert!(t.by_label("Seçili mesaj").is_empty());
    press_with(&t, Key::Shift, Key::UpArrow);
    assert_eq!(t.app.get_reply_id(), t.app.get_messages().iter().last().unwrap().id);
    assert_eq!(t.app.get_draft(), "y");
}

#[test]
fn e_edits_a_picked_own_message() {
    use slint::platform::Key;
    let t = setup("main");
    t.app.invoke_send_text(DM.into(), "yanlış yazdım".into());
    t.refresh();
    let id = t.app.get_messages().iter().last().unwrap().id.to_string();
    t.app.invoke_focus_input();
    press(&t, Key::UpArrow);
    press(&t, "e");
    assert_eq!(t.app.get_editing_id(), id.as_str());
    assert_eq!(t.app.get_draft(), "yanlış yazdım");
}

#[test]
fn msg_step_walks_messages() {
    let t = setup("main");
    let msgs = t.app.get_messages();
    let ids: Vec<String> = msgs.iter().filter(|m| !m.deleted).map(|m| m.id.to_string()).collect();
    let n = ids.len();
    assert_eq!(ui::msg_step(&msgs, "", -1), ids[n - 1]);
    assert_eq!(ui::msg_step(&msgs, "", 1), "");
    assert_eq!(ui::msg_step(&msgs, &ids[n - 1], 1), "");
    assert_eq!(ui::msg_step(&msgs, &ids[n - 1], -1), ids[n - 2]);
    assert_eq!(ui::msg_step(&msgs, &ids[0], -1), ids[0]);
}

#[test]
fn ctrl_v_asks_for_a_clipboard_picture() {
    use std::cell::Cell;
    use std::rc::Rc;
    let t = setup("main");
    let asked = Rc::new(Cell::new(0));
    let a = asked.clone();
    t.app.on_paste_image(move || {
        a.set(a.get() + 1);
        false
    });
    t.app.invoke_focus_input();
    t.keys(&[slint::platform::Key::Control], "v");
    assert_eq!(asked.get(), 1);
    // No picture: the box keeps the key, nothing was typed or sent.
    assert_eq!(t.app.get_draft(), "");
}

#[test]
fn clipboard_picture_becomes_a_jpeg() {
    let dir = std::env::temp_dir().join(format!("hafif-pano-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("p.jpg");
    let rgba = [255u8, 0, 0, 255].repeat(4 * 3);
    assert!(crate::ui::save_clipboard_jpeg(4, 3, &rgba, &path).is_some());
    let img = image::open(&path).unwrap();
    assert_eq!((img.width(), img.height()), (4, 3));
    assert!(crate::ui::save_clipboard_jpeg(4, 3, &rgba[..8], &path).is_none());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn media_viewer_opens_steps_and_frees_pictures() {
    use crate::{ViewerState, viewer};
    let t = setup("photos");
    let chat = DM.to_string();
    assert!(viewer::handles(&t.s, &chat, "photo-370"));
    viewer::open(&t.app, &t.s, &chat, "photo-370");
    let g = t.app.global::<ViewerState>();
    assert!(g.get_open());
    assert_eq!(g.get_sender(), "Sen");
    // Only a window of small thumbnails around the open photo.
    assert_eq!(g.get_thumbs().row_count(), 41);
    assert_eq!(g.get_current(), 20);
    assert!(g.get_picture().size().width > 0);
    assert!(g.get_thumbs().row_data(0).unwrap().picture.size().width <= 96);
    g.invoke_step(1);
    assert_eq!(g.get_thumbs().row_data(g.get_current() as usize).unwrap().id, "photo-371");
    g.invoke_show("photo-369".into());
    assert_eq!(g.get_thumbs().row_data(g.get_current() as usize).unwrap().id, "photo-369");
    // The newest photo has nothing after it.
    viewer::open(&t.app, &t.s, &chat, "photo-399");
    assert!(g.get_can_prev() && !g.get_can_next());
    assert_eq!(g.get_current(), 20);
    g.invoke_close();
    assert!(!g.get_open());
    assert_eq!(g.get_thumbs().row_count(), 0);
    assert_eq!(g.get_picture().size().width, 0);
}

#[test]
fn select_several_messages_then_forward_and_delete() {
    let t = setup("main");
    let sel = t.app.global::<crate::SelectState>();
    let act = |what: &str, id: &str| sel.invoke_action(what.into(), id.into());

    act("start", "a2");
    act("toggle", "a7");
    assert!(sel.get_active() && crate::select::active());
    assert_eq!(sel.get_count(), 2);
    assert!(sel.get_can_revoke(), "both are own, recent messages");
    assert!(t.msg("a2").selected && t.msg("a7").selected && !t.msg("a6").selected);
    // The bar takes the title bar's place.
    assert!(!t.by_label("Kopyala").is_empty());

    // Someone else's message: only "delete for me" stays possible.
    act("toggle", "a6");
    assert_eq!(sel.get_count(), 3);
    assert!(!sel.get_can_revoke());
    act("revoke", "");
    assert!(sel.get_active(), "refused, the selection stays");
    assert!(!t.msg("a6").deleted);
    act("toggle", "a6");

    // A refresh (new data) keeps the check marks.
    t.refresh();
    assert!(t.msg("a7").selected && !t.msg("a6").selected);

    act("revoke", "");
    t.refresh();
    assert!(!sel.get_active() && !crate::select::active());
    assert!(t.msg("a2").deleted && t.msg("a7").deleted);
    assert!(!t.msg("a7").selected);

    // Forward two at once.
    act("start", "a1");
    act("toggle", "a3");
    act("forward", "");
    let fs = t.app.global::<crate::ForwardState>();
    assert!(fs.get_open());
    assert_eq!(fs.get_what(), "2 mesaj");
    assert!(!sel.get_active());
    fs.set_open(false);

    // Delete for me; dropping the last pick ends the mode.
    act("start", "a1");
    act("toggle", "a3");
    act("delete-me", "");
    t.refresh();
    let texts = t.texts();
    assert!(!texts.contains(&"Akşam geliyor musun?".to_string()));
    assert!(!texts.contains(&"Adres: Moda Cad. No 12, zil 3".to_string()));
    act("start", "a5");
    act("toggle", "a5");
    assert!(!sel.get_active());
}

#[test]
fn selection_ends_with_escape_and_on_another_chat() {
    let t = setup("main");
    let sel = t.app.global::<crate::SelectState>();
    sel.invoke_action("start".into(), "a1".into());
    t.keys(&[], slint::platform::Key::Escape);
    assert!(!sel.get_active());
    assert!(!t.msg("a1").selected);

    sel.invoke_action("start".into(), "a1".into());
    t.click("Halı saha");
    assert_eq!(t.app.get_current_chat_id(), GROUP);
    assert!(!sel.get_active());
}

#[test]
fn export_chat_from_the_menu_with_full_history() {
    let t = setup("main");
    let ex = t.app.global::<crate::ExportState>();
    // Messages only on disk (scrolled out of memory) are exported too.
    t.s.write_cache();
    let first = t.s.data.lock().unwrap().chats.get_mut(DM).unwrap().msgs.remove(0);
    assert_eq!(first.text, "Akşam geliyor musun?");

    t.app.invoke_chat_action("export".into(), DM.into());
    assert!(ex.get_open());
    assert_eq!(ex.get_chat_name(), "Ayşe");
    let total = ex.get_count();
    assert!(total >= 9, "whole history: {total}");
    assert!(ex.get_media_total() >= 1, "the sample has a photo");

    let dir = t._dir.join("out");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("ayse.txt");
    crate::export::export_to(&t.s, DM, "Ayşe", crate::export::Format::Txt, false, &path).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains(" - Ayşe: Akşam geliyor musun?\n"), "{text}");
    assert!(text.contains(" - Sen: Yolda\n"));
    assert!(text.contains("<Medya dahil edilmedi>"));
    assert_eq!(text.lines().filter(|l| l.contains(" - ")).count() as i32, total);

    // Esc closes the dialog.
    t.keys(&[], slint::platform::Key::Escape);
    assert!(!ex.get_open());
}

#[test]
fn aurora_opens_and_closes_with_an_animation() {
    let t = setup("voice");
    let v = t.app.global::<crate::VoiceState>();
    v.set_recording(true);
    assert!(!t.by_label("Kayıt süresi").is_empty(), "shown at once");
    i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(500));
    v.set_recording(false);
    // Still on screen while it sinks away, without working buttons…
    assert!(!t.by_label("Kayıt süresi").is_empty());
    t.click("Kaydı sil");
    assert!(!v.get_recording());
    // …and gone once the closing animation is over.
    i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(500));
    assert!(t.by_label("Kayıt süresi").is_empty());
}

#[test]
fn starring_shows_on_the_bubble_and_in_the_starred_list() {
    let t = setup("main");
    let id = t.app.get_messages().iter().find(|m| m.text == "Yolda").unwrap().id.to_string();
    ui::msg_action(&t.app, &t.s, "star", &id, "");
    t.refresh();
    assert!(t.msg(&id).starred);

    // The list from the rail, read from disk.
    t.click("Halı saha");
    t.click("Yıldızlı mesajlar");
    let g = t.app.global::<crate::StarState>();
    assert!(g.get_open());
    let items: Vec<_> = g.get_items().iter().collect();
    assert_eq!(items.len(), 1, "{items:?}");
    assert_eq!(items[0].text, "Yolda");
    assert_eq!(items[0].title, "Sen · Ayşe");

    // Opening it goes to the chat and highlights the message.
    g.invoke_go(items[0].chat.clone(), items[0].id.clone());
    assert!(!g.get_open());
    assert_eq!(t.app.get_current_chat_id(), DM);

    // Unstarring from the list removes it everywhere.
    t.click("Yıldızlı mesajlar");
    g.invoke_unstar(items[0].chat.clone(), items[0].id.clone());
    assert_eq!(g.get_items().row_count(), 0);
    t.refresh();
    assert!(!t.msg(&id).starred);
    g.invoke_close();
    g.invoke_opened();
    assert_eq!(g.get_items().row_count(), 0);
}

#[test]
fn call_screens_follow_call_state() {
    let t = setup("call-incoming");
    let g = t.app.global::<crate::CallState>();
    assert_eq!(g.get_phase(), "incoming");
    t.click("Kabul et");
    assert_eq!(g.get_phase(), "active");
    t.click("Mikrofonu sessize al");
    assert!(g.get_muted());
    t.click("Küçült");
    assert!(g.get_minimized());
    t.click("Aramayı kapat");
    assert_eq!(g.get_phase(), "");
    // Header buttons only on direct chats, and they start a call to it.
    t.click("Görüntülü ara");
    assert_eq!(g.get_phase(), "ringing");
    assert!(g.get_video());
}

#[test]
fn emoji_picker_types_into_the_box_and_reacts() {
    use crate::EmojiState;
    let t = setup("main");
    t.input("Mesaj yaz").set_accessible_value("Merhaba ");
    t.click("Emoji");
    let g = t.app.global::<EmojiState>();
    assert!(g.get_open());
    // Opens on a category with emoji in it, in rows of eight.
    assert!(g.get_rows().row_count() > 5);
    assert_eq!(g.get_rows().row_data(0).unwrap().cells.row_count(), crate::emoji::COLS);
    t.input("Emoji ara").set_accessible_value("gul cicek");
    assert_eq!(g.get_rows().row_count(), 1);
    t.click("🌹");
    assert_eq!(t.app.get_draft(), "Merhaba 🌹");
    // Stays open for more; the emoji is now among the recent ones.
    assert!(g.get_open());
    assert!(crate::settings::get().recent_emoji.contains(&"🌹".to_string()));
    g.invoke_close();
    assert_eq!(g.get_rows().row_count(), 0, "rows are freed on close");

    // "+" of the reaction bar: the picked emoji is the reaction.
    g.invoke_open_for("a1".into());
    t.input("Emoji ara").set_accessible_value("roket");
    t.click("🚀");
    assert!(!g.get_open());
    t.refresh();
    assert_eq!(t.msg("a1").reactions, "🚀");
}

#[test]
fn password_is_set_and_changed_from_the_settings() {
    use crate::LockState;
    let t = setup("main");
    crate::vault::install_ui(&t.app, &t._dir);
    let g = t.app.global::<LockState>();
    assert!(!g.get_enabled());
    g.invoke_set_password("kısa".into(), "kısa".into());
    assert_eq!(g.get_status(), "Parola en az 6 karakter olmalı.");
    g.invoke_set_password("uzun parola".into(), "uzun parolo".into());
    assert_eq!(g.get_status(), "Parolalar aynı değil.");
    assert!(!crate::vault::exists(&t._dir));
    g.invoke_set_password("uzun parola".into(), "uzun parola".into());
    assert!(g.get_enabled() && g.get_pending());
    assert!(crate::vault::exists(&t._dir));
    // Still plain until the next start, which asks for the password.
    assert!(crate::vault::unlock(&t._dir, "uzun parola").is_ok());

    g.invoke_change_password("yanlış".into(), "yeni parola".into(), "yeni parola".into());
    assert_eq!(g.get_status(), "Şu anki parola yanlış.");
    g.invoke_change_password("uzun parola".into(), "yeni parola".into(), "yeni parola".into());
    assert_eq!(g.get_status(), "Parola değiştirildi.");
    assert!(crate::vault::unlock(&t._dir, "yeni parola").is_ok());
}

#[test]
fn search_box_finds_messages_and_opens_them() {
    use crate::SearchState;
    let t = setup("main");
    let g = t.app.global::<SearchState>();
    // Folded either way: "PİZZA" finds "pizza"; the chats found come first.
    t.input("Ara").set_accessible_value("PİZZA söyler");
    i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(300));
    let found: Vec<_> = g.get_found().iter().collect();
    assert_eq!(found.len(), 1, "{:?}", found.iter().map(|f| f.id.to_string()).collect::<Vec<_>>());
    assert_eq!(found[0].id, "a6");
    assert_eq!(found[0].hit, "pizza");
    assert!(found[0].post.starts_with(" söyleriz"));
    // A click opens the chat at the message.
    t.click(&format!("{}: {}{}{}", found[0].title, found[0].pre, found[0].hit, found[0].post));
    assert_eq!(t.app.get_current_chat_id(), DM);
    i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(100));
    assert_eq!(t.app.get_picked_id(), "a6");

    // Only photos, without words.
    t.input("Ara").set_accessible_value("");
    // The chips show while the field has the keyboard.
    g.invoke_set_kind("image".into());
    let ids: Vec<String> = g.get_found().iter().map(|f| f.id.to_string()).collect();
    assert!(!ids.is_empty() && ids.iter().all(|id| t.s.data.lock().unwrap().chats.values().flat_map(|c| &c.msgs).any(|m| m.id == *id && m.media == "image")), "{ids:?}");
    assert_eq!(g.get_kind(), "image");
    // A picked kind keeps the chips shown.
    assert!(!t.by_label("Video").is_empty());
    g.invoke_set_kind("".into());
    assert_eq!(g.get_kind(), "");
    assert_eq!(g.get_found().row_count(), 0);
}

#[test]
fn search_in_the_open_chat_steps_through_hits() {
    use crate::SearchState;
    let t = setup("main");
    let g = t.app.global::<SearchState>();
    t.click("Sohbette ara");
    assert!(g.get_chat_open());
    t.input("Sohbette ara").set_accessible_value("PIZZA");
    i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(300));
    assert_eq!(g.get_chat_count(), 1);
    assert_eq!(g.get_chat_index(), 1);
    i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(100));
    assert_eq!(t.app.get_picked_id(), "a6");
    // Past the last hit it stays there.
    g.invoke_chat_step(1);
    assert_eq!(g.get_chat_index(), 1);
    t.input("Sohbette ara").set_accessible_value("yokboylebirsey");
    i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(300));
    assert_eq!(g.get_chat_count(), 0);
    assert!(!t.by_label("Sohbet seçenekleri").is_empty());
    // Esc closes it; so does opening another chat.
    t.keys(&[], slint::platform::Key::Escape);
    assert!(!g.get_chat_open());
    t.keys(&[slint::platform::Key::Control], "f");
    assert!(g.get_chat_open());
    ui::open_chat(&t.app, &t.s, GROUP);
    assert!(!g.get_chat_open());
}

/// A status video kept stopping as soon as it started: its row is rewritten
/// when the download finishes, and the viewer closed the video on any change
/// of the shown status. Now only moving to another status closes it.
#[test]
fn status_video_keeps_playing_when_its_row_is_rewritten() {
    let t = setup("status");
    let g = t.app.global::<crate::StatusState>();
    let v = t.app.global::<crate::VideoState>();
    // Mert was seen already: the status book is shared between tests, and
    // opening an unseen one would change the counts another test checks.
    let seen = g.get_people().iter().find(|p| p.unseen == 0).unwrap();
    g.invoke_open_person(seen.key);
    assert!(g.get_viewing());
    let stories = g.get_stories();
    let mut row = stories.row_data(0).unwrap();
    row.kind = "video".into();
    stories.set_row_data(0, row.clone());
    i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(50));

    v.set_active(true);
    // Same status, new row (as after its download).
    row.has_image = !row.has_image;
    stories.set_row_data(0, row.clone());
    i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(50));
    assert!(t.by_label("Videoyu oynat").is_empty(), "play button back: video was closed");
    assert!(v.get_active(), "video closed by a rewrite of the same status");

    // Another status on screen still closes it.
    row.id = "başka".into();
    stories.set_row_data(0, row);
    i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(50));
    assert!(!v.get_active(), "video kept playing on another status");
}

#[test]
fn privacy_mode_veils_the_chats_and_is_saved() {
    use slint::platform::Key;
    let t = setup("main");
    assert!(t.by_label("Mahremiyet modu açık").is_empty());
    t.click("Mahremiyet modunu aç");
    assert!(t.app.global::<crate::Settings>().get_privacy());
    assert!(!t.by_label("Mahremiyet modu açık").is_empty());
    assert!(crate::settings::get().privacy);
    // Ctrl+Shift+P toggles it too.
    t.keys(&[Key::Control, Key::Shift], "P");
    assert!(!t.app.global::<crate::Settings>().get_privacy());
    assert!(t.by_label("Mahremiyet modu açık").is_empty());
    assert!(!crate::settings::get().privacy);
}

#[test]
fn clicking_a_quote_goes_to_the_replied_message() {
    let t = setup("main");
    ui::msg_action(&t.app, &t.s, "reply", "a1", "");
    t.input("Mesaj yaz").set_accessible_value("Geliyorum");
    t.click("Gönder");
    t.refresh();
    let last = t.app.get_messages().iter().last().unwrap();
    assert!(last.has_quote);
    assert!(!t.by_label("Yanıtlanan mesaja git").is_empty());
    // Sending dropped the reply bar; let that settle first.
    i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(100));
    ui::msg_action(&t.app, &t.s, "goto-quote", &last.id, "");
    i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(100));
    assert_eq!(t.app.get_picked_id(), "a1");
    assert_eq!(t.app.get_toast(), "");
    // Only for a moment.
    i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(2000));
    assert_eq!(t.app.get_picked_id(), "");

    // The original is gone: a short note instead.
    {
        let mut data = t.s.data.lock().unwrap();
        let chat = t.app.get_current_chat_id().to_string();
        let m = data.chats.get_mut(&chat).unwrap().msgs.iter_mut().find(|m| m.id == last.id.as_str()).unwrap();
        m.quote.as_mut().unwrap().id = "yok".into();
    }
    ui::msg_action(&t.app, &t.s, "goto-quote", &last.id, "");
    assert_eq!(t.app.get_toast(), "Mesaj bulunamadı");
}


/// Presses and releases the left button at `(x, y)`, `times` in a row.
fn click_at(t: &Ui, x: f32, y: f32, times: usize) {
    use slint::platform::{PointerEventButton, WindowEvent};
    let w = t.app.window();
    let position = slint::LogicalPosition::new(x, y);
    w.dispatch_event(WindowEvent::PointerMoved { position });
    for _ in 0..times {
        w.dispatch_event(WindowEvent::PointerPressed { position, button: PointerEventButton::Left });
        w.dispatch_event(WindowEvent::PointerReleased { position, button: PointerEventButton::Left });
    }
}

#[test]
fn double_click_beside_a_message_replies_to_it() {
    let t = setup("main");
    // Down the empty middle of the message list (left of the outgoing
    // bubbles, right of the incoming ones): a single click does nothing, a
    // double click answers the message on that row, top to bottom.
    let order: Vec<String> = t.app.get_messages().iter().map(|m| m.id.to_string()).collect();
    let mut hit: Vec<String> = Vec::new();
    for y in (120..780).step_by(10) {
        t.app.set_reply_id("".into());
        click_at(&t, 560.0, y as f32, 1);
        assert_eq!(t.app.get_reply_id(), "", "single click at y={y}");
        click_at(&t, 560.0, y as f32, 2);
        let id = t.app.get_reply_id().to_string();
        if !id.is_empty() && hit.last() != Some(&id) {
            hit.push(id);
        }
    }
    assert!(hit.len() >= 4, "rows answered: {hit:?}");
    let pos: Vec<usize> = hit.iter().map(|id| order.iter().position(|o| o == id).expect("a listed message")).collect();
    assert!(pos.windows(2).all(|w| w[0] < w[1]), "in list order: {hit:?}");
}

#[test]
fn message_text_can_be_selected_with_the_mouse() {
    use slint::platform::{PointerEventButton, WindowEvent};
    let t = setup("main");
    let text = "Evet 8 gibi oradayım";
    let field = i_slint_backend_testing::ElementQuery::from_root(&t.app)
        .match_descendants()
        .match_accessible_role(i_slint_backend_testing::AccessibleRole::TextInput)
        .find_all()
        .into_iter()
        .find(|e| e.accessible_value().as_deref() == Some(text))
        .expect("message text is a selectable field");
    let (p, sz) = (field.absolute_position(), field.size());
    let w = t.app.window();
    let y = p.y + sz.height / 2.0;
    let start = slint::LogicalPosition::new(p.x + 1.0, y);
    let end = slint::LogicalPosition::new(p.x + sz.width - 1.0, y);
    w.dispatch_event(WindowEvent::PointerMoved { position: start });
    w.dispatch_event(WindowEvent::PointerPressed { position: start, button: PointerEventButton::Left });
    w.dispatch_event(WindowEvent::PointerMoved { position: end });
    w.dispatch_event(WindowEvent::PointerReleased { position: end, button: PointerEventButton::Left });
    // Dragging over the text selects it (the field takes the mouse), it is
    // not a click on the bubble: no reply, no menu.
    assert_eq!(t.app.get_reply_id(), "");
}

#[test]
fn failed_edit_keeps_composer_and_sends_nothing() {
    let t = setup("main");
    let pic = t._dir.join("edit.png");
    image::RgbaImage::new(40, 30).save(&pic).unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    t.s.connect(tx);
    crate::composer::add(&t.app, DM, vec![(pic.clone(), "media".into())]);
    let g = t.app.global::<crate::ComposerState>();
    g.invoke_rotate();
    std::fs::remove_file(&pic).unwrap();
    g.invoke_send();
    assert!(g.get_open());
    assert!(rx.try_recv().is_err());
    image::RgbaImage::new(40, 30).save(&pic).unwrap();
    g.invoke_send();
    let crate::backend::Cmd::EditedPhoto { file, .. } = rx.try_recv().unwrap() else { panic!() };
    let path = file.0.clone();
    assert_eq!(image::image_dimensions(&path).unwrap(), (30, 40));
    drop(file);
    assert!(!path.exists());
    assert!(pic.exists());
}

#[test]
fn opening_another_chat_while_the_composer_is_open() {
    use slint::platform::Key;
    let t = setup("main");
    let pic = t._dir.join("p.png");
    image::RgbaImage::from_pixel(40, 30, image::Rgba([200, 10, 10, 255])).save(&pic).unwrap();
    crate::composer::add(&t.app, DM, vec![(pic, "media".into())]);
    let g = t.app.global::<crate::ComposerState>();
    assert!(g.get_open());
    // A notification click opens another chat under the screen.
    ui::open_chat(&t.app, &t.s, GROUP);
    t.refresh();
    assert_eq!(t.app.get_current_chat_id(), GROUP);
    // The screen was for the chat left: it closes, as in WhatsApp.
    assert!(!g.get_open(), "composer still open for the chat left");
    // Reopening the same chat keeps it.
    let pic = t._dir.join("q.png");
    image::RgbaImage::from_pixel(40, 30, image::Rgba([10, 200, 10, 255])).save(&pic).unwrap();
    crate::composer::add(&t.app, GROUP, vec![(pic, "media".into())]);
    ui::open_chat(&t.app, &t.s, GROUP);
    assert!(g.get_open());
    t.keys(&[], Key::Escape);
    assert!(!g.get_open(), "Esc closes it");
}

#[test]
fn new_messages_keep_a_scrolled_back_view_in_place() {
    let t = setup("long");
    ui::open_chat(&t.app, &t.s, DM);
    let first = |t: &Ui| t.app.get_messages().row_data(0).unwrap().id.to_string();
    let oldest = t.s.data.lock().unwrap().chats[DM].msgs[0].id.clone();
    // Rapid paging must not skip the beginning.
    for _ in 0..12 {
        if first(&t) == oldest {
            break;
        }
        t.app.invoke_load_older();
    }
    assert_eq!(first(&t), oldest);
    assert!(t.app.get_windowed(), "the window slid back");
    let shown = t.app.get_messages().row_count();
    // A busy chat: more new messages than a chat keeps in memory.
    let now = chrono::Utc::now().timestamp();
    for k in 0..300 {
        let m = store::Msg { id: format!("new-{k}"), text: format!("yeni {k}"), ts: now + k, ..Default::default() };
        t.s.data.lock().unwrap().add_msg(DM, m);
    }
    t.refresh();
    assert_eq!(first(&t), oldest, "the view stays where it was");
    assert_eq!(t.app.get_messages().row_count(), shown);
    assert!(t.app.get_windowed());
}
