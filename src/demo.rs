//! Sample data for `HAFIF_DEMO`, so the UI can be checked without an account.

use std::sync::Arc;

use slint::ComponentHandle;

use crate::AppWindow;
use crate::store::Msg;
use crate::ui::{self, Shared};

pub fn fill(app: &AppWindow, shared: &Arc<Shared>, mode: &str) {
    if mode == "login" {
        app.set_view("login".into());
        app.set_pair_code("K7QD-2M9X".into());
        app.set_login_status("Telefonunda: Bağlı cihazlar > Cihaz bağla > Bunun yerine telefon numarasıyla bağla, sonra bu kodu gir.".into());
        app.set_has_qr(false);
        return;
    }
    let now = chrono::Utc::now().timestamp();
    let chats: [(&str, &str, &[(bool, &str, &str, i64)]); 5] = [
        ("905551112233@s.whatsapp.net", "Ayşe", &[
            (false, "Ayşe", "Akşam geliyor musun?", 7200),
            (true, "Sen", "Evet 8 gibi oradayım", 7000),
            (false, "Ayşe", "Süper, pizza söyleriz o zaman. Bir de şu Rust projesi ne oldu, uygulama hızlı çalışıyor mu artık?", 300),
        ]),
        ("120363000000000001@g.us", "Halı saha", &[
            (false, "Mert", "Bu hafta kim var?", 90000),
            (false, "Can", "Ben varım", 86000),
            (true, "Sen", "Ben de", 3600),
            (false, "Mert", "Tamam 10 kişi olduk", 1200),
        ]),
        ("905553334455@s.whatsapp.net", "Annem", &[(false, "Annem", "Yemek yedin mi oğlum", 20000)]),
        ("905556667788@s.whatsapp.net", "Emre", &[(true, "Sen", "Dosyayı attım", 200000)]),
        ("905559990011@s.whatsapp.net", "", &[(false, "", "[Fotoğraf]", 400000)]),
    ];
    {
        let mut data = shared.data.lock().unwrap();
        for (i, (id, name, msgs)) in chats.iter().enumerate() {
            for (j, (me, sender, text, ago)) in msgs.iter().enumerate() {
                data.add_msg(id, Msg {
                    id: format!("{i}-{j}"),
                    from_me: *me,
                    sender: sender.to_string(),
                    sender_id: String::new(),
                    text: text.to_string(),
                    ts: now - ago,
                    failed: mode == "extras" && *me && i == 0 && j == 1,
                });
            }
            if mode == "long" && i == 0 {
                for k in 0..40 {
                    data.add_msg(id, Msg {
                        id: format!("long-{k}"),
                        from_me: k % 3 == 0,
                        sender: "Ayşe".into(),
                        sender_id: String::new(),
                        text: format!("Uzun sohbet mesajı {k}"),
                        ts: now - 9000 + k * 60,
                        failed: false,
                    });
                }
            }
            let chat = data.chat_mut(id);
            if !name.is_empty() {
                chat.name = Some(name.to_string());
            }
            chat.unread = if i == 1 { 3 } else { 0 };
        }
    }
    if mode == "empty" {
        shared.data.lock().unwrap().chats.clear();
        app.set_connection_status("Bağlantı koptu, tekrar deneniyor…".into());
        app.set_online(false);
        app.set_view("main".into());
        ui::refresh(app, shared);
        return;
    }
    app.set_connection_status("Çevrimiçi".into());
    app.set_online(true);
    app.set_view("main".into());
    if mode == "extras" {
        // Shows the jump button and the copy toast together.
        app.set_toast("Kopyalandı".into());
        let weak = app.as_weak();
        slint::Timer::single_shot(std::time::Duration::from_millis(300), move || {
            if let Some(app) = weak.upgrade() {
                app.set_show_jump(true);
            }
        });
        app.set_draft("Yarın görüşürüz".into());
    }
    let open = if mode == "group" { "120363000000000001@g.us" } else { "905551112233@s.whatsapp.net" };
    app.set_current_chat_id(open.into());
    ui::refresh(app, shared);
}
