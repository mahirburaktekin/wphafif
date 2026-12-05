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
    let mut names = t.chat_names();
    names.sort();
    assert_eq!(names, vec!["B Blok", "Duyurular"]);
    t.click("Tümü");
    t.refresh();
    assert!(t.chat_names().len() >= 6);
}

#[test]
fn community_chats_show_community_name() {
    let t = setup("community");
    assert_eq!(t.app.get_current_chat_id(), BLOCK);
    assert_eq!(t.app.get_current_subtitle(), "Site Sakinleri topluluğu");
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
    let path = t._dir.join("chats.json");
    let back = store::Data::load(&path);
    assert!(back.chats[DM].msgs.iter().any(|m| m.text == "kalıcı"));
    assert_eq!(back.communities.get(demo::COMMUNITY).map(String::as_str), Some("Site Sakinleri"));
}

#[test]
fn sticker_picker_lists_and_sends() {
    let t = setup("main");
    assert_eq!(t.app.get_stickers().row_count(), 4);
    t.app.invoke_send_sticker("st1".into());
    t.refresh();
    let last = t.app.get_messages().iter().last().unwrap();
    assert_eq!(last.media, "sticker");
    assert!(last.has_thumb, "sent sticker shows its picture");
    assert_eq!(t.app.get_stickers().row_data(0).unwrap().id, "st1", "used sticker moves to the front");
}

#[test]
fn received_sticker_shows_picture() {
    let t = setup("group");
    let st = t.msg("st0");
    assert_eq!(st.media, "sticker");
    assert!(st.has_thumb);
    assert_eq!(st.thumb.size().width, 512);
}

#[test]
fn poll_is_sent_with_options() {
    let t = setup("main");
    t.app.invoke_send_poll("Nerede?".into(), "Kadıköy".into(), "Beşiktaş".into(), "".into(), "".into());
    t.refresh();
    let last = t.app.get_messages().iter().last().unwrap();
    assert!(last.text.starts_with("📊 Nerede?"));
    assert!(last.text.contains("○ Beşiktaş"));
    // A poll needs a question and two options.
    let before = t.app.get_messages().row_count();
    t.app.invoke_send_poll("Tek".into(), "a".into(), "".into(), "".into(), "".into());
    t.refresh();
    assert_eq!(t.app.get_messages().row_count(), before);
}

#[test]
fn compose_bar_has_tools_and_title_bar_controls() {
    let t = setup("main");
    for label in ["Ekle", "Çıkartmalar", "Gönder", "Küçült", "Büyüt", "Kapat"] {
        assert!(!t.by_label(label).is_empty(), "missing {label}");
    }
    // The mic slot stays hidden until voice messages are switched on.
    assert!(t.by_label("Sesli mesaj").is_empty());
    t.app.set_show_mic(true);
    assert!(!t.by_label("Sesli mesaj").is_empty());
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
