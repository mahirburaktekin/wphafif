//! In-app photo/video viewer (issue #7).
//!
//! Memory: only the open item is decoded large (at most `FULL_SIDE`), the
//! strip shows at most `STRIP` small thumbnails around it, and closing drops
//! every picture. Videos show their cover; "play" downloads the file if
//! needed and plays it in place (src/video.rs).

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use chrono::{Local, TimeZone};
use slint::{ComponentHandle, Image, ModelRc, VecModel};

use crate::backend::{self, Cmd};
use crate::store::Msg;
use crate::ui::Shared;
use crate::{AppWindow, ViewerState, ViewerThumb};

/// Longest side of the open picture, in pixels.
const FULL_SIDE: u32 = 1600;
/// Longest side of a strip thumbnail.
const THUMB_SIDE: u32 = 96;
/// Thumbnails on each side of the open item.
const STRIP: usize = 20;

#[derive(Default)]
struct View {
    chat: String,
    ids: Vec<String>,
    idx: usize,
    /// The open picture is the downloaded file, not a preview.
    full: bool,
    /// Once the open item's download finishes: its id and what to do with
    /// the file ("save", "save-as" or "copy-image").
    pending_save: Option<(String, String)>,
    /// Play the open video once its download finishes.
    pending_play: Option<String>,
    thumbs: HashMap<String, Image>,
}

thread_local! {
    static VIEW: RefCell<Option<View>> = const { RefCell::new(None) };
}

fn is_viewable(m: &Msg) -> bool {
    !m.deleted && (m.media == "image" || m.media == "video")
}

/// Whether `id` opens in the viewer rather than outside.
pub fn handles(s: &Shared, chat: &str, id: &str) -> bool {
    let data = s.data.lock().unwrap();
    data.chats.get(chat).and_then(|c| c.msgs.iter().find(|m| m.id == id)).is_some_and(is_viewable)
}

pub fn open(app: &AppWindow, s: &Arc<Shared>, chat: &str, id: &str) {
    let ids: Vec<String> = {
        let data = s.data.lock().unwrap();
        let Some(c) = data.chats.get(chat) else { return };
        c.msgs.iter().filter(|m| is_viewable(m)).map(|m| m.id.clone()).collect()
    };
    let Some(idx) = ids.iter().position(|x| x == id) else { return };
    VIEW.with_borrow_mut(|v| *v = Some(View { chat: chat.to_string(), ids, idx, ..Default::default() }));
    app.global::<ViewerState>().set_open(true);
    show(app, s);
}

pub fn close(app: &AppWindow) {
    crate::video::stop(app);
    VIEW.with_borrow_mut(|v| *v = None);
    let g = app.global::<ViewerState>();
    g.set_open(false);
    g.set_picture(Image::default());
    g.set_thumbs(ModelRc::default());
    g.set_zoom(1.0);
}

/// Fills ViewerState for the open item.
fn show(app: &AppWindow, s: &Arc<Shared>) {
    crate::video::stop(app);
    let dir = s.media_dir();
    let Some((chat, ids, idx)) = VIEW.with_borrow(|v| v.as_ref().map(|v| (v.chat.clone(), v.ids.clone(), v.idx))) else {
        return;
    };
    let id = &ids[idx];
    let (m, sender, number) = {
        let data = s.data.lock().unwrap();
        let Some(c) = data.chats.get(&chat) else { return };
        let Some(m) = c.msgs.iter().find(|m| &m.id == id).cloned() else { return };
        let sender = if m.from_me || !m.sender_id.is_empty() {
            data.sender_name(&m).to_string()
        } else {
            c.display_name()
        };
        let jid = if m.from_me { String::new() } else if m.sender_id.is_empty() { chat.clone() } else { m.sender_id.clone() };
        let jid = data.resolve(&jid).to_string();
        let number = jid
            .strip_suffix("@s.whatsapp.net")
            .filter(|n| n.chars().all(|c| c.is_ascii_digit()))
            .map(|n| format!("+{n}"))
            .unwrap_or_default();
        (m, sender, number)
    };
    let when = Local
        .timestamp_opt(m.ts, 0)
        .single()
        .map(|d| format!("{}, {}", crate::ui::day_label(d), d.format("%H:%M")))
        .unwrap_or_default();
    let detail = if number.is_empty() || number == sender { when } else { format!("{number} · {when}") };

    let full = (m.media == "image").then(|| crate::media::view_file(&dir, &m)).flatten();
    // Until the HD copy is in, the normal one stands in for it.
    let picture_path = full
        .clone()
        .or_else(|| (m.media == "image").then(|| crate::media::downloaded(&dir, &m)).flatten())
        .or_else(|| crate::media::media_view(&dir, &m).picture);
    let picture = picture_path.as_deref().and_then(|p| crate::ui::load_scaled(p, FULL_SIDE)).unwrap_or_default();
    let size = picture.size();
    let ratio = if size.width > 0 && size.height > 0 {
        size.width as f32 / size.height as f32
    } else {
        crate::media::media_view(&dir, &m).ratio
    };
    if full.is_none() && m.media == "image" && !m.loading {
        s.send(Cmd::FetchBest { chat: chat.clone(), id: m.id.clone() });
    }

    // Strip: thumbnails around the open item, reusing ones already decoded.
    let (from, to) = (idx.saturating_sub(STRIP), (idx + STRIP + 1).min(ids.len()));
    let msgs: Vec<Msg> = {
        let data = s.data.lock().unwrap();
        let c = data.chats.get(&chat);
        ids[from..to]
            .iter()
            .filter_map(|i| c.and_then(|c| c.msgs.iter().find(|m| &m.id == i)).cloned())
            .collect()
    };
    let thumbs = VIEW.with_borrow_mut(|v| {
        let v = v.as_mut()?;
        v.full = full.is_some();
        let mut cache = std::mem::take(&mut v.thumbs);
        let items: Vec<ViewerThumb> = msgs
            .iter()
            .map(|t| {
                let picture = cache.get(&t.id).cloned().or_else(|| {
                    let stem = backend::media_stem(&t.id);
                    let small = dir.join(format!("{stem}.jpg"));
                    let path = if small.is_file() { Some(small) } else { crate::media::media_view(&dir, t).picture };
                    let img = path.and_then(|p| crate::ui::load_scaled(&p, THUMB_SIDE))?;
                    cache.insert(t.id.clone(), img.clone());
                    Some(img)
                });
                ViewerThumb { id: t.id.as_str().into(), picture: picture.unwrap_or_default(), video: t.media == "video" }
            })
            .collect();
        cache.retain(|k, _| msgs.iter().any(|m| &m.id == k));
        v.thumbs = cache;
        Some(items)
    });
    let Some(thumbs) = thumbs else { return };

    let g = app.global::<ViewerState>();
    g.set_sender(sender.into());
    g.set_detail(detail.into());
    g.set_picture(picture);
    g.set_ratio(ratio.clamp(0.1, 10.0));
    g.set_video(m.media == "video");
    g.set_loading(m.loading);
    g.set_pinned(m.pinned);
    g.set_starred(m.starred);
    g.set_current((idx - from) as i32);
    g.set_thumbs(ModelRc::from(Rc::new(VecModel::from(thumbs))));
    g.set_can_prev(idx > 0);
    g.set_can_next(idx + 1 < ids.len());
    g.set_zoom(1.0);
}

/// After a data change: swap in the downloaded file, finish a pending save.
pub fn sync(app: &AppWindow, s: &Arc<Shared>) {
    let Some((chat, id, full, pending, play)) = VIEW.with_borrow(|v| {
        v.as_ref().map(|v| (v.chat.clone(), v.ids[v.idx].clone(), v.full, v.pending_save.clone(), v.pending_play.clone()))
    }) else {
        return;
    };
    let dir = s.media_dir();
    let m = {
        let data = s.data.lock().unwrap();
        data.chats.get(&chat).and_then(|c| c.msgs.iter().find(|m| m.id == id)).cloned()
    };
    let Some(m) = m else { return };
    let on_disk = crate::media::view_file(&dir, &m).is_some();
    if let Some((pid, what)) = pending
        && pid == id
        && on_disk
    {
        VIEW.with_borrow_mut(|v| {
            if let Some(v) = v {
                v.pending_save = None;
            }
        });
        use_file(s, &m, &what);
    }
    if play.as_deref() == Some(id.as_str())
        && let Some(path) = crate::media::view_file(&dir, &m)
    {
        VIEW.with_borrow_mut(|v| {
            if let Some(v) = v {
                v.pending_play = None;
            }
        });
        crate::video::play(app, &path);
    }
    if !full && on_disk && m.media == "image" {
        show(app, s);
    } else {
        app.global::<ViewerState>().set_loading(m.loading);
    }
}

fn step(app: &AppWindow, s: &Arc<Shared>, by: i32) {
    let moved = VIEW.with_borrow_mut(|v| {
        let v = v.as_mut()?;
        let next = v.idx as i64 + by as i64;
        if next < 0 || next >= v.ids.len() as i64 {
            return None;
        }
        v.idx = next as usize;
        Some(())
    });
    if moved.is_some() {
        show(app, s);
    }
}

fn jump(app: &AppWindow, s: &Arc<Shared>, id: &str) {
    let moved = VIEW.with_borrow_mut(|v| {
        let v = v.as_mut()?;
        v.idx = v.ids.iter().position(|x| x == id)?;
        Some(())
    });
    if moved.is_some() {
        show(app, s);
    }
}

/// The name a saved copy of `src` gets: the message id and extension.
fn save_name(src: &std::path::Path) -> String {
    src.file_name()
        .map(|n| n.to_string_lossy().replace(".full.", ".").replace(".hd.", "."))
        .unwrap_or_else(|| "medya".into())
}

/// Does `what` with the downloaded file of `m`: "save" copies it to
/// Downloads/Hafif, "save-as" asks where, "copy-image" puts the picture on
/// the clipboard.
fn use_file(s: &Shared, m: &Msg, what: &str) {
    let dir = s.media_dir();
    let Some(src) = crate::media::view_file(&dir, m) else { return };
    match what {
        "copy-image" => match copy_image(&src) {
            Ok(()) => s.toast("Fotoğraf kopyalandı"),
            Err(e) => s.toast(&format!("Kopyalanamadı: {e}")),
        },
        "save-as" => {
            let ext = src.extension().and_then(|e| e.to_str()).unwrap_or("").to_string();
            let mut dialog = rfd::FileDialog::new().set_file_name(save_name(&src));
            if let Some(d) = dirs::download_dir() {
                dialog = dialog.set_directory(d);
            }
            if !ext.is_empty() {
                dialog = dialog.add_filter(ext.to_uppercase(), &[ext.as_str()]);
            }
            let Some(target) = dialog.save_file() else { return };
            match std::fs::copy(&src, &target) {
                Ok(_) => s.toast("Kaydedildi"),
                Err(e) => s.toast(&format!("Kaydedilemedi: {e}")),
            }
        }
        _ => {
            let out = dirs::download_dir().unwrap_or_else(|| dir.clone()).join("Hafif");
            let target = out.join(save_name(&src));
            match std::fs::create_dir_all(&out).and_then(|_| std::fs::copy(&src, &target)) {
                Ok(_) => s.toast("İndirilenler/Hafif klasörüne kaydedildi"),
                Err(e) => s.toast(&format!("Kaydedilemedi: {e}")),
            }
        }
    }
}

/// Puts the picture in `path` on the clipboard.
fn copy_image(path: &std::path::Path) -> Result<(), String> {
    let img = image::open(path).map_err(|e| e.to_string())?.to_rgba8();
    let (w, h) = img.dimensions();
    let data = arboard::ImageData { width: w as usize, height: h as usize, bytes: img.into_raw().into() };
    arboard::Clipboard::new().and_then(|mut c| c.set_image(data)).map_err(|e| e.to_string())
}

fn action(app: &AppWindow, s: &Arc<Shared>, what: &str) {
    let Some((chat, id)) = VIEW.with_borrow(|v| v.as_ref().map(|v| (v.chat.clone(), v.ids[v.idx].clone()))) else {
        return;
    };
    let m = {
        let data = s.data.lock().unwrap();
        data.chats.get(&chat).and_then(|c| c.msgs.iter().find(|m| m.id == id)).cloned()
    };
    let Some(m) = m else { return };
    match what {
        "reply" => {
            close(app);
            crate::ui::msg_action(app, s, "reply", &id, "");
        }
        "forward" => {
            close(app);
            crate::forward::start(app, s, &chat, vec![id]);
        }
        "pin" => {
            crate::ui::msg_action(app, s, if m.pinned { "unpin" } else { "pin" }, &id, "");
            app.global::<ViewerState>().set_pinned(!m.pinned);
        }
        "star" => {
            crate::star::set(s, &chat, &m, !m.starred);
            app.global::<ViewerState>().set_starred(!m.starred);
        }
        "play" => {
            if let Some(path) = crate::media::view_file(&s.media_dir(), &m) {
                crate::video::play(app, &path);
            } else {
                VIEW.with_borrow_mut(|v| {
                    if let Some(v) = v {
                        v.pending_play = Some(id.clone());
                    }
                });
                crate::ui::show_toast(app, "İndiriliyor…");
                s.send(Cmd::FetchBest { chat, id });
            }
        }
        "save" | "save-as" | "copy-image" => {
            if what == "copy-image" && m.media != "image" {
                return;
            }
            if crate::media::view_file(&s.media_dir(), &m).is_some() {
                use_file(s, &m, what);
            } else {
                VIEW.with_borrow_mut(|v| {
                    if let Some(v) = v {
                        v.pending_save = Some((id.clone(), what.to_string()));
                    }
                });
                crate::ui::show_toast(app, "İndiriliyor…");
                s.send(Cmd::FetchBest { chat, id });
            }
        }
        _ => {}
    }
}

pub fn install(app: &AppWindow, shared: &Arc<Shared>) {
    let g = app.global::<ViewerState>();
    let (w, s) = (app.as_weak(), shared.clone());
    g.on_step(move |by| {
        if let Some(app) = w.upgrade() {
            step(&app, &s, by);
        }
    });
    let (w, s) = (app.as_weak(), shared.clone());
    g.on_show(move |id| {
        if let Some(app) = w.upgrade() {
            jump(&app, &s, &id);
        }
    });
    let (w, s) = (app.as_weak(), shared.clone());
    g.on_action(move |what| {
        if let Some(app) = w.upgrade() {
            action(&app, &s, &what);
        }
    });
    let w = app.as_weak();
    g.on_close(move || {
        if let Some(app) = w.upgrade() {
            close(&app);
        }
    });
}
