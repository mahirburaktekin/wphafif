//! Sample data for `HAFIF_DEMO`, so the UI can be checked without an account.

use std::sync::Arc;
use std::time::Duration;

use slint::ComponentHandle;

use crate::backend::media;
use crate::state::Shared;
use crate::store::{Data, GroupKind, MUTED_FOREVER, Media, MediaKind, Msg};
use crate::{AppWindow, View, ui};

/// (from me, sender, text, seconds ago)
type SampleMsg = (bool, &'static str, &'static str, i64);

pub fn fill(app: &AppWindow, shared: &Arc<Shared>, mode: &str) {
    fake_sending(app, shared);
    if mode == "login" {
        app.set_view(View::Login);
        app.set_pair_code("K7QD-2M9X".into());
        app.set_login_status("Telefonunda: Bağlı cihazlar > Cihaz bağla > Bunun yerine telefon numarasıyla bağla, sonra bu kodu gir.".into());
        app.set_has_qr(false);
        return;
    }
    let now = chrono::Utc::now().timestamp();
    let chats: [(&str, &str, &[SampleMsg]); 5] = [
        (
            "905551112233@s.whatsapp.net",
            "Ayşe",
            &[
                (false, "Ayşe", "Akşam geliyor musun?", 7200),
                (true, "Sen", "Evet 8 gibi oradayım", 7000),
                (
                    false,
                    "Ayşe",
                    "Süper, pizza söyleriz o zaman. Bir de şu Rust projesi ne oldu, uygulama hızlı çalışıyor mu artık?",
                    300,
                ),
            ],
        ),
        (
            "120363000000000001@g.us",
            "Halı saha",
            &[
                (false, "Mert", "Bu hafta kim var?", 90000),
                (false, "Can", "Ben varım", 86000),
                (true, "Sen", "Ben de", 3600),
                (false, "Mert", "Tamam 10 kişi olduk", 1200),
            ],
        ),
        ("905553334455@s.whatsapp.net", "Annem", &[(false, "Annem", "Yemek yedin mi oğlum", 20000)]),
        ("905556667788@s.whatsapp.net", "Emre", &[(true, "Sen", "Dosyayı attım", 200000)]),
        ("905559990011@s.whatsapp.net", "", &[(false, "", "[Fotoğraf]", 400000)]),
    ];
    {
        let mut data = shared.data.lock().unwrap();
        for (i, (id, name, msgs)) in chats.iter().enumerate() {
            for (j, (me, sender, text, ago)) in msgs.iter().enumerate() {
                data.add_msg(
                    id,
                    Msg {
                        id: format!("{i}-{j}"),
                        from_me: *me,
                        sender: sender.to_string(),
                        sender_id: String::new(),
                        text: text.to_string(),
                        ts: now - ago,
                        failed: mode == "extras" && *me && i == 0 && j == 1,
                        media: None,
                        ..Default::default()
                    },
                );
            }
            let chat = data.chat_mut(id);
            if !name.is_empty() {
                chat.name = Some(name.to_string());
            }
            chat.unread = if i == 1 { 3 } else { 0 };
        }
        add_community(&mut data, now);
        // Pinned tiles and an archived chat.
        for (i, id) in
            ["905551112233@s.whatsapp.net", "120363000000000102@g.us", "905553334455@s.whatsapp.net"]
                .iter()
                .enumerate()
        {
            data.chat_mut(id).pinned = now - i as i64;
        }
        data.chat_mut("905556667788@s.whatsapp.net").archived = true;
        if mode == "media" {
            add_media(shared, &mut data, now);
        }
        // Pictures dropped into the demo folder show up as avatars.
        let ids: Vec<String> = data.chats.keys().cloned().collect();
        for id in ids {
            if shared.pic_path(&id).exists() {
                data.chat_mut(&id).pic_id = Some("demo".into());
            }
        }
    }
    if mode == "empty" {
        shared.data.lock().unwrap().chats.clear();
        app.set_connection_status("Bağlantı koptu, tekrar deneniyor…".into());
        app.set_online(false);
        app.set_view(View::Main);
        ui::refresh(app, shared);
        return;
    }
    app.set_connection_status("Çevrimiçi".into());
    app.set_online(true);
    app.set_view(View::Main);
    if mode == "extras" {
        // Shows the jump button and the copy toast together.
        app.set_toast("Kopyalandı".into());
        let weak = app.as_weak();
        slint::Timer::single_shot(Duration::from_millis(300), move || {
            if let Some(app) = weak.upgrade() {
                app.set_show_jump(true);
            }
        });
        app.set_draft("Yarın görüşürüz".into());
    }
    if mode == "community" {
        app.invoke_toggle_community(COMMUNITY.into());
    }
    app.set_show_settings(mode == "settings");
    let open = match mode {
        "group" => "120363000000000001@g.us",
        "community" => "120363000000000101@g.us",
        _ => "905551112233@s.whatsapp.net",
    };
    app.set_current_chat_id(open.into());
    ui::refresh(app, shared);
}

/// Sending in the demo: a message is "sent" after a short wait, or fails
/// when it contains "hata", so both states and retrying can be tried out.
fn fake_sending(app: &AppWindow, shared: &Arc<Shared>) {
    {
        let s = shared.clone();
        app.on_chat_action(move |chat, action| {
            s.apply_action(&chat, ui::chat_action(action));
        });
    }
    fn answer(shared: &Arc<Shared>, chat: String, id: String, ok: bool) {
        let s = shared.clone();
        slint::Timer::single_shot(Duration::from_millis(700), move || {
            let result = if ok { Ok(format!("demo-{id}")) } else { Err("demo".into()) };
            s.finish_outgoing(&chat, &id, result);
        });
    }
    {
        let s = shared.clone();
        app.on_send_text(move |chat, text| {
            let text = text.trim();
            if chat.is_empty() || text.is_empty() {
                return;
            }
            let id = s.add_outgoing(&chat, text);
            answer(&s, chat.into(), id, !text.to_lowercase().contains("hata"));
        });
    }
    {
        let s = shared.clone();
        app.on_retry_send(move |chat, id| {
            // A retry always goes through.
            if s.take_for_retry(&chat, &id).is_some() {
                answer(&s, chat.into(), id.into(), true);
            }
        });
    }
    {
        let s = shared.clone();
        let weak = app.as_weak();
        app.on_open_media(move |chat, id| {
            let file = {
                let data = s.data.lock().unwrap();
                data.chats
                    .get(chat.as_str())
                    .and_then(|c| c.msgs.iter().find(|m| m.id == id.as_str()))
                    .and_then(|m| m.media.as_ref())
                    .and_then(|m| m.file.clone())
            };
            match file.filter(|f| std::path::Path::new(f).exists()) {
                Some(f) => ui::open_file(std::path::Path::new(&f)),
                None => {
                    if let Some(app) = weak.upgrade() {
                        ui::show_toast(&app, "Demoda indirme yok");
                    }
                }
            }
        });
    }
    {
        let s = shared.clone();
        let weak = app.as_weak();
        app.on_attach(move || {
            let Some(app) = weak.upgrade() else { return };
            for (chat, path, caption) in ui::pick_files(&app) {
                let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                let (kind, mimetype) = media::classify(&path, size);
                let preview = (kind == MediaKind::Image)
                    .then(|| std::fs::read(&path).ok())
                    .flatten()
                    .and_then(|b| media::make_jpeg(&b, 720))
                    .and_then(|(jpeg, _, _)| {
                        let p = path.with_extension("hafif-preview.jpg");
                        std::env::temp_dir()
                            .join("hafif-demo")
                            .join(p.file_name()?)
                            .into_os_string()
                            .into_string()
                            .ok()
                            .filter(|p| std::fs::write(p, jpeg).is_ok())
                    });
                let id = s.new_local_id();
                let media = Media {
                    kind,
                    mimetype,
                    size,
                    file_name: path.file_name().map(|n| n.to_string_lossy().into_owned()),
                    file: Some(path.to_string_lossy().into_owned()),
                    preview,
                    ..Default::default()
                };
                s.add_outgoing_media(&chat, &id, &caption, media);
                answer(&s, chat, id, true);
            }
        });
    }
}

/// Photos, a sticker, a video, a file and a voice message in Ayşe's chat,
/// drawn on the spot so nothing has to be shipped.
fn add_media(shared: &Shared, data: &mut Data, now: i64) {
    let chat = "905551112233@s.whatsapp.net";
    let gradient = |w: u32, h: u32, a: [u8; 3], b: [u8; 3]| {
        image::RgbImage::from_fn(w, h, |x, y| {
            let t = (x as f32 / w as f32 + y as f32 / h as f32) / 2.0;
            let mix = |i: usize| (a[i] as f32 * (1.0 - t) + b[i] as f32 * t) as u8;
            image::Rgb([mix(0), mix(1), mix(2)])
        })
    };
    let save = |img: &image::RgbImage, path: &std::path::Path| {
        let _ = std::fs::create_dir_all(path.parent().unwrap());
        let _ = img.save(path);
        path.to_string_lossy().into_owned()
    };

    let photo =
        save(&gradient(1200, 800, [30, 60, 160], [240, 140, 90]), &shared.media_path(chat, "m-photo", "jpg"));
    let preview = save(
        &gradient(720, 480, [30, 60, 160], [240, 140, 90]),
        &shared.media_path(chat, "m-photo", "preview.jpg"),
    );
    let video_thumb =
        save(&gradient(96, 54, [20, 120, 110], [200, 220, 120]), &shared.thumb_path(chat, "m-video"));
    let loading_thumb =
        save(&gradient(80, 100, [120, 50, 160], [250, 180, 220]), &shared.thumb_path(chat, "m-loading"));
    let sticker = shared.media_path(chat, "m-sticker", "webp");
    let disc = image::RgbaImage::from_fn(256, 256, |x, y| {
        let (dx, dy) = (x as f32 - 128.0, y as f32 - 128.0);
        let d = (dx * dx + dy * dy).sqrt();
        if d < 110.0 { image::Rgba([255, 200 - (d as u8), 60, 255]) } else { image::Rgba([0, 0, 0, 0]) }
    });
    let _ = disc.save(&sticker);

    let msgs = [
        (
            false,
            "Dün akşam 🌌",
            50,
            Media {
                kind: MediaKind::Image,
                width: 1200,
                height: 800,
                file: Some(photo),
                preview: Some(preview),
                ..Default::default()
            },
        ),
        (
            true,
            "",
            40,
            Media {
                kind: MediaKind::Sticker,
                mimetype: "image/webp".into(),
                file: Some(sticker.to_string_lossy().into_owned()),
                ..Default::default()
            },
        ),
        (
            false,
            "Konserden kısa bir parça",
            30,
            Media {
                kind: MediaKind::Video,
                width: 1920,
                height: 1080,
                seconds: 42,
                size: 8_400_000,
                thumb: Some(video_thumb),
                ..Default::default()
            },
        ),
        (
            false,
            "",
            20,
            Media {
                kind: MediaKind::Document,
                file_name: Some("Kira sözleşmesi.pdf".into()),
                size: 1_258_291,
                ..Default::default()
            },
        ),
        (true, "", 10, Media { kind: MediaKind::Voice, seconds: 17, size: 30_000, ..Default::default() }),
        (
            false,
            "",
            5,
            Media {
                kind: MediaKind::Image,
                width: 800,
                height: 1000,
                size: 2_100_000,
                thumb: Some(loading_thumb),
                loading: true,
                ..Default::default()
            },
        ),
    ];
    for (i, (me, text, ago, media)) in msgs.into_iter().enumerate() {
        data.add_msg(
            chat,
            Msg {
                id: format!("m-{i}"),
                from_me: me,
                sender: if me { "Sen".into() } else { "Ayşe".into() },
                text: text.into(),
                ts: now - ago,
                media: Some(media),
                ..Default::default()
            },
        );
    }
}

const COMMUNITY: &str = "120363000000000100@g.us";

/// A community with an announcement group only admins write in, a muted
/// group and a few others.
fn add_community(data: &mut Data, now: i64) {
    let community = data.chat_mut(COMMUNITY);
    community.kind = GroupKind::Community;
    community.name = Some("GDGoC DEÜ | Core Team 2026".into());
    let groups: [(&str, &str, GroupKind, &[SampleMsg]); 5] = [
        (
            "120363000000000101@g.us",
            "GDGoC DEÜ | Core Team 2026",
            GroupKind::Announcement,
            &[(false, "avni gdg", "Etkinlik Fikirleri grubu açıldı, katılmayı unutmayın", 21 * 86400)],
        ),
        (
            "120363000000000102@g.us",
            "Core Team | Genel",
            GroupKind::Subgroup,
            &[(false, "Mehmet Hakan", "Mis gibi keşif oldu bugün", 600)],
        ),
        (
            "120363000000000103@g.us",
            "CORE TEAM DUYURU",
            GroupKind::Subgroup,
            &[(false, "avni gdg", "Mailleri kontrol edelim", 86400)],
        ),
        (
            "120363000000000104@g.us",
            "FOUNDRY",
            GroupKind::Subgroup,
            &[(true, "Sen", "rica ederim basarilar", 4 * 86400)],
        ),
        (
            "120363000000000105@g.us",
            "Etkinlik Fikirleri",
            GroupKind::Subgroup,
            &[(false, "avni gdg", "Grubun açıklamasını güncelledim", 9 * 86400)],
        ),
    ];
    for (i, (id, name, kind, msgs)) in groups.iter().enumerate() {
        for (j, (me, sender, text, ago)) in msgs.iter().enumerate() {
            data.add_msg(
                id,
                Msg {
                    id: format!("c{i}-{j}"),
                    from_me: *me,
                    sender: sender.to_string(),
                    sender_id: String::new(),
                    text: text.to_string(),
                    ts: now - ago,
                    failed: false,
                    media: None,
                    ..Default::default()
                },
            );
        }
        let chat = data.chat_mut(id);
        chat.name = Some(name.to_string());
        chat.kind = *kind;
        chat.parent = Some(COMMUNITY.into());
        chat.read_only = *kind == GroupKind::Announcement;
        match i {
            1 => {
                chat.muted_until = MUTED_FOREVER;
                chat.unread = 12;
            }
            2 => chat.unread = 2,
            _ => {}
        }
    }
}
