//! Sample data for `HAFIF_DEMO`, so the UI can be checked without an account.
//! Modes: login, main, group, community, long, extras, empty, ai, ai-settings,
//! voice, voice-live, forward, account, schedule, mention, info, status,
//! status-view, status-new, call-incoming, call-ringing, call-connecting,
//! call-active, call-video, call-ended, call-mini, call-history.

use std::sync::Arc;

use slint::ComponentHandle;

use crate::AppWindow;
use crate::store::{self, Data, Msg, Quote, Reaction, Typing};
use crate::ui::{self, Shared};

pub const DM: &str = "905551112233@s.whatsapp.net";
pub const GROUP: &str = "120363000000000001@g.us";
pub const COMMUNITY: &str = "120363000000000099@g.us";
pub const ANNOUNCE: &str = "120363000000000100@g.us";
pub const BLOCK: &str = "120363000000000101@g.us";
/// The user's own number in the samples.
pub const ME: &str = "905550000000@s.whatsapp.net";
pub const FRIEND: &str = "4915112345678@s.whatsapp.net";

fn msg(id: &str, me: bool, sender: &str, text: &str, ts: i64) -> Msg {
    Msg {
        id: id.into(),
        from_me: me,
        sender: if me { "Sen".into() } else { sender.into() },
        sender_id: if me { String::new() } else { format!("{}@s.whatsapp.net", sender.to_lowercase()) },
        text: text.into(),
        ts,
        ack: store::ACK_READ,
        seen: true,
        ..Default::default()
    }
}

/// Fills `data` with chats that show every kind of message and chat state.
pub fn sample(data: &mut Data, now: i64, mode: &str) {
    // Direct chat: ticks, reply, reaction, pinned and deleted messages.
    let mut m = vec![
        msg("a1", false, "Ayşe", "Akşam geliyor musun?", now - 7200),
        msg("a2", true, "", "Evet 8 gibi oradayım", now - 7000),
        msg("a3", false, "Ayşe", "Adres: Moda Cad. No 12, zil 3", now - 6800),
        msg("a4", false, "Ayşe", "", now - 6000),
        msg("a5", true, "", "Bu fotoğraf nerede çekildi?", now - 5000),
        msg("a6", false, "Ayşe", "Süper, pizza söyleriz o zaman. Bir de şu Rust projesi ne oldu, uygulama hızlı çalışıyor mu artık?", now - 300),
        msg("a7", true, "", "Uçuyor 🚀 RAM 30 MB", now - 240),
        msg("a8", true, "", "Bir de mesaj silme geldi", now - 120),
        msg("a9", true, "", "Yolda", now - 60),
    ];
    m[2].pinned = true;
    m[2].forwarded = 1;
    m[3].media = "image".into();
    m[3].text = "📷 Fotoğraf".into();
    m[4].quote = Some(Quote { id: "a4".into(), sender: "Ayşe".into(), text: "📷 Fotoğraf".into() });
    m[4].ack = store::ACK_DELIVERED;
    m[5].reactions = vec![Reaction { by: String::new(), emoji: "❤️".into() }];
    m[6].reactions = vec![
        Reaction { by: "ayse@s.whatsapp.net".into(), emoji: "😂".into() },
        Reaction { by: String::new(), emoji: "😂".into() },
    ];
    m[6].edited = true;
    m[7].deleted = true;
    m[8].ack = store::ACK_SENT;
    if mode == "extras" {
        m[8].failed = true;
    }
    for x in m {
        data.add_msg(DM, x);
    }
    if mode == "vanish" {
        let mut once = msg("v-once", false, "Ayşe", "📷 Tek seferlik fotoğraf", now - 50);
        once.media = "view-once".into();
        let mut mine = msg("v-mine", true, "", "🎥 Tek seferlik video", now - 40);
        mine.media = "view-once".into();
        let soon = Msg { expires: now + 3600, ..msg("v-soon", false, "Ayşe", "Bu mesaj 7 gün sonra kaybolacak", now - 30) };
        let gone = Msg { expires: now - 5, ..msg("v-gone", false, "Ayşe", "Süresi dolmuş mesaj", now - 20) };
        for x in [once, mine, soon, gone] {
            data.add_msg(DM, x);
        }
        data.chat_mut(DM).ephemeral = 604_800;
        data.expire(now);
    }
    if mode == "cards" {
        let mut link = msg("k1", false, "Ayşe", "Şuna bak: https://github.com/mahirburaktekin/wphafif çok hafif bir istemci, bir de www.example.org var", now - 50);
        link.card = Some(Box::new(store::Card {
            kind: "link".into(),
            title: "wphafif: Hafif WhatsApp istemcisi".into(),
            body: "Rust ve Slint ile yazılmış, hızlı ve az bellek kullanan masaüstü WhatsApp.".into(),
            url: "https://github.com/mahirburaktekin/wphafif".into(),
            ..Default::default()
        }));
        let mut place = msg("k2", true, "", "📍 Moda Sahili", now - 40);
        place.card = Some(Box::new(store::Card {
            kind: "location".into(),
            title: "Moda Sahili".into(),
            body: "Caferağa, Moda Cd., 34710 Kadıköy/İstanbul".into(),
            url: crate::backend::map_url(40.9812, 29.0257),
            ..Default::default()
        }));
        let mut person = msg("k3", false, "Ayşe", "👤 Mert Kaya", now - 30);
        person.card = Some(Box::new(store::Card {
            kind: "contact".into(),
            title: "Mert Kaya".into(),
            body: "+90 555 123 45 67".into(),
            jid: "905551234567@s.whatsapp.net".into(),
            ..Default::default()
        }));
        for x in [link, place, person] {
            data.add_msg(DM, x);
        }
    }
    if mode == "long" {
        // More than one page, so paging can be tried.
        for k in 0..300 {
            data.add_msg(DM, msg(&format!("long-{k}"), k % 3 == 0, "Ayşe", &format!("Uzun sohbet mesajı {k}"), now - 300 + k));
        }
    }
    let c = data.chat_mut(DM);
    c.name = Some("Ayşe".into());
    c.pinned = true;

    // Group with several senders and unread messages.
    for x in [
        msg("g1", false, "Mert", "Bu hafta kim var?", now - 90000),
        msg("g2", false, "Can", "Ben varım", now - 86000),
        msg("g3", true, "", "Ben de", now - 3600),
        msg("g4", false, "Mert", "Tamam 10 kişi olduk", now - 1300),
        msg("g5", false, "Can", "Kaleci kim?", now - 1250),
        msg("g6", false, "Mert", "Saat 21:00, sahayı ayırttım", now - 1200),
        Msg { forwarded: 9, ..msg("g7", false, "Can", "Yarın yağmur bekleniyor, şemsiyesiz çıkmayın!", now - 1100) },
    ] {
        data.add_msg(GROUP, x);
    }
    let mut poll = msg("g-poll", false, "Mert", "📊 Maç hangi gün olsun?", now - 1000);
    poll.media = "poll".into();
    poll.poll = Some(Box::new(store::Poll {
        options: vec!["Salı".into(), "Çarşamba".into(), "Perşembe".into()],
        selectable: 1,
        creator: "mert@s.whatsapp.net".into(),
        votes: [
            ("mert@s.whatsapp.net".to_string(), vec!["Salı".to_string()]),
            ("can@s.whatsapp.net".to_string(), vec!["Çarşamba".to_string()]),
            (String::new(), vec!["Salı".to_string()]),
        ]
        .into(),
        ..Default::default()
    }));
    data.add_msg(GROUP, poll);
    data.names.insert("mert@s.whatsapp.net".into(), "Mert".into());
    data.names.insert("can@s.whatsapp.net".into(), "Can".into());
    data.names.insert("selin@s.whatsapp.net".into(), "Selin".into());
    // Mentions: the user is mentioned once, Can too.
    data.me = vec![ME.into()];
    data.members.insert(
        GROUP.into(),
        vec!["mert@s.whatsapp.net".into(), "can@s.whatsapp.net".into(), "selin@s.whatsapp.net".into(), ME.into()],
    );
    data.names.insert("mert@s.whatsapp.net".into(), "Mert".into());
    data.names.insert("can@s.whatsapp.net".into(), "Can".into());
    data.add_msg(
        GROUP,
        Msg {
            mentions: vec![ME.into(), "can@s.whatsapp.net".into()],
            ..msg("g8", false, "Mert", "@905550000000 sen kaleye geç, @can forvet", now - 1000)
        },
    );
    let g = data.chat_mut(GROUP);
    g.mentioned = true;
    g.name = Some("Halı saha".into());
    g.unread = 3;
    g.typing = Some(Typing { who: "Mert".into(), until: i64::MAX });

    // A community with its announcement group and one more group.
    data.communities.insert(COMMUNITY.into(), "Site Sakinleri".into());
    data.add_msg(ANNOUNCE, msg("c1", false, "Yönetim", "Yarın 10:00-12:00 arası su kesintisi var.", now - 20000));
    data.add_msg(BLOCK, msg("c2", false, "Selin", "Otopark kapısı yine bozuk", now - 15000));
    data.chat_mut(ANNOUNCE).name = Some("Duyurular".into());
    data.chat_mut(BLOCK).name = Some("B Blok".into());
    data.chat_mut(BLOCK).unread = 1;
    data.set_community(ANNOUNCE, COMMUNITY, true);
    data.set_community(BLOCK, COMMUNITY, false);

    data.add_msg("905553334455@s.whatsapp.net", msg("m1", false, "Annem", "Yemek yedin mi oğlum", now - 20000));
    data.chat_mut("905553334455@s.whatsapp.net").name = Some("Annem".into());

    data.add_msg("905556667788@s.whatsapp.net", msg("e1", true, "", "Dosyayı attım", now - 200000));
    let e = data.chat_mut("905556667788@s.whatsapp.net");
    e.name = Some("Emre".into());
    e.muted_until = i64::MAX;

    let mut photo = msg("p1", false, "", "📷 Fotoğraf", now - 400000);
    photo.media = "image".into();
    data.add_msg("905559990011@s.whatsapp.net", photo);

    data.add_msg("905557778899@s.whatsapp.net", msg("o1", false, "Kargo", "Siparişiniz yola çıktı", now - 900000));
    let o = data.chat_mut("905557778899@s.whatsapp.net");
    o.name = Some("Kargo".into());
    o.archived = true;

    // The phone's chat lists.
    data.favorite_chats = vec![DM.into()];
    data.set_labels(
        vec![
            store::Label { id: "1".into(), name: "İş".into() },
            store::Label { id: "2".into(), name: "Aile".into() },
        ],
        &[("1".into(), GROUP.into()), ("2".into(), DM.into())],
    );

    if mode.starts_with("voice") {
        voice_sample(data, now);
    }
}

/// Speech-like sample audio (syllables of a few tones) for the voice demo.
pub fn sample_speech(secs: f32, seed: u32) -> Vec<f32> {
    let rate = crate::voice::VOICE_RATE as f32;
    (0..(secs * rate) as usize)
        .map(|i| {
            let t = i as f32 / rate;
            let syllable = ((t * 3.1 + seed as f32).sin() * (t * 1.3).cos()).abs();
            let pitch = 140.0 + 40.0 * (t * 0.8 + seed as f32).sin();
            0.5 * syllable * (t * pitch * std::f32::consts::TAU).sin()
        })
        .collect()
}

fn voice_sample(data: &mut Data, now: i64) {
    let voice = |id: &str, me: bool, secs: u32, seed: u32, ts: i64| {
        let mut m = msg(id, me, "Lena", "🎤 Ses kaydı", ts);
        m.media = "audio".into();
        m.voice = true;
        m.seconds = secs;
        m.waveform = crate::voice::waveform(&sample_speech(secs as f32, seed));
        m
    };
    let mut v1 = voice("v1", false, 12, 1, now - 900);
    v1.transcript = "Hallo! Ich komme morgen gegen acht nach Istanbul, kannst du mich am Flughafen abholen?".into();
    v1.translation = "Merhaba! Yarın saat sekiz civarı İstanbul'a geliyorum, beni havalimanından alabilir misin?".into();
    v1.translated_from = "de".into();
    let mut t1 = msg("t1", false, "Lena", "See you tomorrow, I can't wait!", now - 600);
    t1.translation = "Yarın görüşürüz, sabırsızlanıyorum!".into();
    t1.translated_from = "en".into();
    let v2 = voice("v2", true, 7, 2, now - 300);
    let mut v3 = voice("v3", false, 23, 3, now - 60);
    v3.busy = "Yazıya dökülüyor…".into();
    for m in [v1, t1, v2, v3] {
        data.add_msg(FRIEND, m);
    }
    let f = data.chat_mut(FRIEND);
    f.name = Some("Lena".into());
    f.auto_translate = true;
}

pub fn fill(app: &AppWindow, shared: &Arc<Shared>, mode: &str) {
    if mode == "login" {
        app.set_view("login".into());
        app.set_pair_code("K7QD-2M9X".into());
        app.set_login_status("Telefonunda: Bağlı cihazlar > Cihaz bağla > Bunun yerine telefon numarasıyla bağla, sonra bu kodu gir.".into());
        app.set_has_qr(false);
        return;
    }
    let now = chrono::Utc::now().timestamp();
    {
        let mut data = shared.data.lock().unwrap();
        *data = Data::default();
        if mode != "empty" {
            sample(&mut data, now, mode);
        }
    }
    if mode != "empty" {
        demo_stickers(shared, now);
    }
    shared.presence.lock().unwrap().insert(DM.into(), "çevrimiçi".into());
    app.set_view("main".into());
    if mode == "empty" {
        app.set_connection_status("Bağlantı koptu, tekrar deneniyor…".into());
        app.set_online(false);
        ui::refresh(app, shared);
        return;
    }
    app.set_connection_status("Çevrimiçi".into());
    app.set_online(true);
    if mode.starts_with("call") {
        fill_call(app, mode);
    }
    if mode == "stars" {
        // A few starred messages, with the list open (HAFIF_DEMO=stars).
        let picks: Vec<(String, String, i64)> = {
            let data = shared.data.lock().unwrap();
            [DM, GROUP]
                .iter()
                .flat_map(|c| data.chats.get(*c).into_iter().flat_map(|ch| ch.msgs.iter().rev().take(2).map(|m| (c.to_string(), m.id.clone(), m.ts))))
                .collect()
        };
        for (chat, id, ts) in picks {
            crate::star::from_phone(shared, &chat, &id, true, ts);
        }
        shared.save_if_dirty();
        let weak = app.as_weak();
        slint::Timer::single_shot(std::time::Duration::from_millis(300), move || {
            if let Some(app) = weak.upgrade() {
                let g = app.global::<crate::StarState>();
                g.set_open(true);
                g.invoke_opened();
            }
        });
    }
    if mode == "extras" {
        // Shows the jump button, a reply bar and the copy toast together.
        app.set_toast("Kopyalandı".into());
        let weak = app.as_weak();
        slint::Timer::single_shot(std::time::Duration::from_millis(300), move || {
            if let Some(app) = weak.upgrade() {
                app.set_show_jump(true);
            }
        });
    }
    if mode == "photos" || mode == "viewer" {
        // A long chat of photos, to try scrolling and memory.
        let dir = shared.media_dir();
        let _ = std::fs::create_dir_all(&dir);
        let now = chrono::Utc::now().timestamp();
        let big = image::RgbImage::from_fn(720, 960, |x, y| image::Rgb([(x / 3) as u8, (y / 4) as u8, ((x + y) / 7) as u8]));
        let small = image::imageops::thumbnail(&big, 75, 100);
        let mut data = shared.data.lock().unwrap();
        for k in 0..400 {
            let id = format!("photo-{k}");
            let stem = crate::backend::media_stem(&id);
            let _ = big.save(crate::media::preview_path(&dir, &id));
            let _ = small.save(dir.join(format!("{stem}.jpg")));
            let mut m = msg(&id, k % 2 == 0, "Ayşe", "", now - 4000 + k as i64 * 10);
            m.media = "image".into();
            m.has_thumb = true;
            m.width = 720;
            m.height = 960;
            data.add_msg(DM, m);
        }
    }
    if mode.starts_with("voice") {
        // Real files, so the notes play in the demo.
        let _ = std::fs::create_dir_all(shared.media_dir());
        for (id, secs, seed) in [("v1", 12.0, 1), ("v2", 7.0, 2), ("v3", 23.0, 3)] {
            if let Ok(ogg) = crate::voice::encode_ogg(&sample_speech(secs, seed)) {
                let _ = std::fs::write(crate::voice_ui::ogg_path(shared, id), ogg);
            }
        }
    }
    let open = match mode {
        "voice" | "voice-live" => FRIEND,
        "group" | "mention" | "info" => GROUP,
        "community" => BLOCK,
        _ => DM,
    };
    if mode == "community" {
        app.set_filter("communities".into());
    }
    ui::open_chat(app, shared, open);
    if mode == "viewer" {
        crate::viewer::open(app, shared, DM, "photo-397");
    }
    if mode == "voice-live" {
        // A note half played and a recording in progress, for the design.
        let v = app.global::<crate::VoiceState>();
        v.set_playing_id("v1".into());
        v.set_progress(0.42);
        v.set_elapsed("0:05".into());
        v.set_recording(true);
        v.set_rec_time("0:14".into());
        v.set_level(0.55);
        let bars: Vec<f32> = crate::voice::bars(&crate::voice::waveform(&sample_speech(4.0, 9))).into_iter().take(40).collect();
        v.set_rec_bars(slint::ModelRc::new(slint::VecModel::from(bars)));
        // The aurora moves as during a real recording: the same clock and a
        // voice that speaks in bursts, through the real meter.
        let weak = app.as_weak();
        let mut meter = crate::audio_io::Meter::default();
        let started = std::time::Instant::now();
        let timer = slint::Timer::default();
        timer.start(slint::TimerMode::Repeated, std::time::Duration::from_millis(33), move || {
            let Some(app) = weak.upgrade() else { return };
            let t = started.elapsed().as_secs_f32();
            let speaking = (t * 0.9).sin() > -0.2;
            let db = if speaking { -24.0 + 8.0 * (t * 7.0).sin() } else { -65.0 };
            let v = app.global::<crate::VoiceState>();
            v.set_level(meter.feed(10f32.powf(db / 20.0), 0.033));
            v.set_phase(t);
        });
        std::mem::forget(timer);
    }
    if mode == "settings" || mode == "account" {
        app.set_show_settings(true);
    }
    if mode == "account" {
        // Tall, so the blocked list and logout at the end of the page show.
        shared.data.lock().unwrap().set_blocked("905556667788@s.whatsapp.net", true);
        app.window().set_size(slint::LogicalSize::new(1280., 1500.));
        ui::refresh(app, shared);
    }
    if mode == "schedule" {
        // One plan under the chat, and the dialog open for another.
        let at = chrono::Local::now() + chrono::Duration::days(1);
        if let Some(db) = shared.db.lock().unwrap().as_ref() {
            let _ = db.schedule_add(DM, "Doğum günün kutlu olsun! 🎂", at.timestamp());
        }
        ui::refresh(app, shared);
        app.set_draft("Toplantıyı unutma, 10'da".into());
        app.global::<crate::ScheduleState>().invoke_open_new();
    }
    if mode == "group" || mode == "info" {
        // Who got and read "Ben de".
        if let Some(db) = shared.db.lock().unwrap().as_ref() {
            let _ = db.receipt_add(GROUP, "g3", "mert@s.whatsapp.net", store::ACK_DELIVERED, now - 3500);
            let _ = db.receipt_add(GROUP, "g3", "mert@s.whatsapp.net", store::ACK_READ, now - 3000);
            let _ = db.receipt_add(GROUP, "g3", "can@s.whatsapp.net", store::ACK_DELIVERED, now - 3400);
        }
    }
    if mode == "info" {
        ui::msg_action(app, shared, "info", "g3", "");
    }
    if mode == "mention" {
        app.set_draft("Maçtan sonra @".into());
        crate::mentions::on_draft(app, shared);
    }
    if mode.starts_with("status") {
        crate::status::demo(app, shared, &[(DM, "Ayşe"), (FRIEND, "Lena"), ("905557778899@s.whatsapp.net", "Mert"), ("905554443322@s.whatsapp.net", "Can")]);
        app.global::<crate::StatusState>().set_open(true);
        match mode {
            "status-view" => app.global::<crate::StatusState>().invoke_open_person(DM.into()),
            "status-new" => {
                let g = app.global::<crate::StatusState>();
                g.invoke_start_compose();
                g.set_text("Kahve molası ☕".into());
                g.set_color(2);
            }
            _ => {}
        }
    }
    if mode == "forward" {
        ui::msg_action(app, shared, "forward", "a3", "");
        app.global::<crate::ForwardState>().invoke_toggle(GROUP.into());
    }
    if mode == "select" {
        let g = app.global::<crate::SelectState>();
        for (what, id) in [("start", "a5"), ("toggle", "a6"), ("toggle", "a7")] {
            g.invoke_action(what.into(), id.into());
        }
    }
    if mode == "search" {
        // Messages found from the chat list's search box (HAFIF_DEMO=search).
        app.set_search("ak".into());
        ui::refresh(app, shared);
        crate::search::search_all(app, shared);
    }
    if mode == "chat-search" {
        let g = app.global::<crate::SearchState>();
        g.set_chat_open(true);
        g.invoke_chat_edited("pizza".into());
    }
    if mode == "export" {
        ui::chat_action(app, shared, "export", DM);
    }
    if mode == "emoji" || mode == "emoji-search" {
        // The emoji picker open over the chat (HAFIF_DEMO=emoji|emoji-search).
        app.set_draft("Çok güzel ".into());
        let g = app.global::<crate::EmojiState>();
        g.invoke_open_for("".into());
        if mode == "emoji-search" {
            g.set_query("kalp".into());
            g.invoke_search("kalp".into());
        }
    }
    if mode == "extras" {
        ui::msg_action(app, shared, "reply", "a6", "");
        app.set_draft("Yarın görüşürüz".into());
    }
    if mode.starts_with("ai") {
        fill_ai(app, shared);
        if mode == "ai-settings" {
            app.global::<crate::AiState>().set_settings_open(true);
        }
    }
}

/// Assistant panel with a suggestion and an answer, using a canned model.
/// Nothing here is written to the real settings file.
/// Call screens with sample data (`HAFIF_DEMO=call-incoming|call-ringing|
/// call-active|call-video|call-ended|call-mini|call-history`). The buttons
/// only change the screen here; the real calls are wired in by the backend.
fn fill_call(app: &AppWindow, mode: &str) {
    use crate::{CallLogItem, CallState};
    let g = app.global::<CallState>();
    g.set_chat(DM.into());
    g.set_name("Ayşe".into());
    g.set_number("+90 555 111 22 33".into());
    g.set_initials("A".into());
    g.set_speaker(false);
    let phase = mode.strip_prefix("call-").unwrap_or("incoming");
    match phase {
        "video" => {
            g.set_video(true);
            g.set_camera_on(true);
            let far = image::RgbaImage::from_fn(480, 640, |x, y| image::Rgba([60 + (x / 6) as u8, 70 + (y / 8) as u8, 110, 255]));
            let near = image::RgbaImage::from_fn(120, 160, |x, y| image::Rgba([180, 120 + (y / 2) as u8, 90 + (x / 2) as u8, 255]));
            let img = |i: image::RgbaImage| {
                let (w, h) = i.dimensions();
                slint::Image::from_rgba8(slint::SharedPixelBuffer::clone_from_slice(i.as_raw(), w, h))
            };
            g.set_remote_frame(img(far));
            g.set_has_remote_frame(true);
            g.set_local_frame(img(near));
            g.set_has_local_frame(true);
        }
        "mini" => g.set_minimized(true),
        _ => {}
    }
    g.set_phase(match phase {
        "video" | "mini" => "active",
        "history" => "",
        p => p,
    }
    .into());
    g.set_duration("03:12".into());
    if phase == "history" {
        let row = |name: &str, time: &str, video, incoming, missed| CallLogItem {
            chat: DM.into(),
            name: name.into(),
            initials: name.chars().next().unwrap_or('?').to_string().into(),
            time: time.into(),
            video,
            incoming,
            missed,
        };
        let items = vec![
            row("Ayşe", "Bugün 14:05", false, true, true),
            row("Lena", "Bugün 11:20", true, false, false),
            row("Annem", "Dün 21:47", false, true, false),
            row("Can", "3 Ara", true, true, true),
        ];
        g.set_history(std::rc::Rc::new(slint::VecModel::from(items)).into());
        g.set_missed(2);
        g.set_history_open(true);
    }
    let w = app.as_weak();
    let with = move |f: fn(&CallState)| {
        let w = w.clone();
        move || {
            if let Some(app) = w.upgrade() {
                f(&app.global::<CallState>());
            }
        }
    };
    g.on_accept(with(|g| g.set_phase("active".into())));
    g.on_reject(with(|g| g.set_phase("".into())));
    g.on_hangup(with(|g| {
        g.set_phase("".into());
        g.set_minimized(false);
    }));
    g.on_toggle_mute(with(|g| g.set_muted(!g.get_muted())));
    g.on_toggle_speaker(with(|g| g.set_speaker(!g.get_speaker())));
    g.on_toggle_camera(with(|g| g.set_camera_on(!g.get_camera_on())));
    g.on_close_history(with(|g| g.set_history_open(false)));
    let w = app.as_weak();
    let start = move |video: bool| {
        let w = w.clone();
        move |_chat: slint::SharedString| {
            if let Some(app) = w.upgrade() {
                let g = app.global::<CallState>();
                g.set_video(video);
                g.set_camera_on(video);
                g.set_history_open(false);
                g.set_phase("ringing".into());
            }
        }
    };
    g.on_start_call(start(false));
    g.on_start_video_call(start(true));
    let sc = start(false);
    let vc = start(true);
    g.on_call_back(move |chat, video| if video { vc(chat) } else { sc(chat) });
}

fn fill_ai(app: &AppWindow, shared: &Arc<Shared>) {
    let ai = &shared.ai;
    *ai.llm_override.lock().unwrap() = Some(Arc::new(crate::ai::Canned("8 gibi oradayım, pizza bende 🍕".into())));
    {
        let mut cfg = ai.cfg.lock().unwrap();
        cfg.set_mode(DM, crate::ai::Mode::Suggest);
        if cfg.persona.is_empty() {
            cfg.persona = "Genel ton: samimi, rahat, esprili.\nHitap: \"kanka\", \"ya\" sık; selamlaşmayı atlar.\n\
Argo ve yazım: küçük harfle başlar, \"tmm\", \"olur\" gibi kısaltmalar.\nEmoji: az ama yerinde; 😂 ve 🚀 favori.\n\
Uzunluk: kısa, 3-6 kelime; uzun şeyleri birkaç mesaja böler.\nÖrnek: \"yolda 5 dk\", \"uçuyor 🚀\""
                .into();
        }
    }
    ai.suggestions.lock().unwrap().insert(DM.into(), "8 gibi oradayım, pizza bende 🍕".into());
    ai.notes.lock().unwrap().insert(
        DM.into(),
        vec![
            ("you".into(), "Sohbeti özetle".into()),
            (
                "ai".into(),
                "• Akşam 8'de Ayşe'de buluşuyorsunuz, adres sabitlendi.\n• Pizza söylenecek.\n• Ayşe Rust projesinin hızını sordu, sen \"30 MB RAM\" dedin.".into(),
            ),
        ],
    );
    let g = app.global::<crate::AiState>();
    g.set_persona(ai.cfg.lock().unwrap().persona.clone().into());
    g.set_api_key("demo-anahtar".into());
    g.set_persona_status("142 mesajından oluşturuldu. İstersen düzenleyip kaydet.".into());
    g.set_panel_open(true);
    ui::refresh(app, shared);
}

/// Draws a few simple stickers so the picker and sticker messages have
/// something to show without an account.
fn demo_stickers(shared: &Arc<Shared>, now: i64) {
    let dir = shared.media_dir();
    let _ = std::fs::create_dir_all(&dir);
    let colors = [[245, 196, 80], [120, 190, 240], [240, 130, 150], [150, 220, 170]];
    let mut ids = Vec::new();
    for (i, c) in colors.iter().enumerate() {
        let mut img = image::RgbaImage::new(256, 256);
        for (x, y, p) in img.enumerate_pixels_mut() {
            let (dx, dy) = (x as f32 - 128.0, y as f32 - 128.0);
            let d = (dx * dx + dy * dy).sqrt();
            let eye = ((dx - 40.0).powi(2) + (dy + 25.0).powi(2)).sqrt() < 14.0
                || ((dx + 40.0).powi(2) + (dy + 25.0).powi(2)).sqrt() < 14.0;
            let smile = (d - 62.0).abs() < 7.0 && dy > 15.0;
            *p = if d > 118.0 {
                image::Rgba([0, 0, 0, 0])
            } else if eye || smile {
                image::Rgba([40, 40, 48, 255])
            } else if d > 110.0 {
                image::Rgba([255, 255, 255, 255])
            } else {
                image::Rgba([c[0], c[1], c[2], 255])
            };
        }
        let mut png = std::io::Cursor::new(Vec::new());
        if img.write_to(&mut png, image::ImageFormat::Png).is_err() {
            return;
        }
        let Ok(webp) = crate::media::make_sticker(png.get_ref()) else { return };
        let id = format!("st{i}");
        let _ = std::fs::write(dir.join(format!("{id}.webp")), webp);
        ids.push(id);
    }
    // One favourited on the phone, which the picker lists first.
    let _ = std::fs::copy(dir.join("st2.webp"), dir.join("favdemo.webp"));
    let mut data = shared.data.lock().unwrap();
    for id in ids.iter().rev() {
        data.remember_sticker(id);
    }
    data.set_favorite_sticker("fav-demo", true);
    let mut m = msg("st0", false, "Can", "Çıkartma", now - 1100);
    m.media = "sticker".into();
    m.has_thumb = true;
    data.add_msg(GROUP, m);
    // A moving sticker with a sound, as the newest message of the group.
    let _ = std::fs::write(dir.join("stanim.webp"), include_bytes!("../assets/demo-anim.webp"));
    let mut m = msg("st-anim", false, "Mert", "Çıkartma", now - 900);
    m.media = "sticker".into();
    m.has_thumb = true;
    m.sticker_sound = true;
    data.add_msg(GROUP, m);
}
