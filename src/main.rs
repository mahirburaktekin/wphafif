// No console window on Windows release builds.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod account;
mod ai;
mod background;
mod call;
mod call_audio;
mod backend;
#[allow(dead_code)] // wired into calls once the call backend lands
mod call_video;
mod composer;
mod db;
mod demo;
mod emoji;
mod export;
mod forward;
mod maintenance;
mod memreport;
mod perf;
mod media;
mod mentions;
mod notify;
#[cfg(windows)]
mod toast;
mod platform;
mod providers;
mod receipts;
mod schedule;
mod search;
mod select;
mod settings;
mod star;
mod stealth;
mod status;
mod sticker_anim;
mod store;
mod ui;
mod vault;
mod voice;
mod audio_io;
mod transcribe;
mod translate;
mod video;
mod viewer;
mod voice_ui;
mod window;
#[cfg(test)]
mod ui_tests;

use std::time::Duration;

use slint::ComponentHandle;

slint::include_modules!();

fn main() -> Result<(), slint::PlatformError> {
    let dir = dirs::data_local_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join("Hafif");
    std::fs::create_dir_all(&dir).expect("Veri klasörü oluşturulamadı");
    maintenance::init_logging(&dir);
    maintenance::install_crash_hook(&dir);
    maintenance::cleanup();
    platform::register(&dir);
    notify::init();
    settings::init(dir.join("settings.json"));

    let app = AppWindow::new()?;
    maintenance::watch_hangs(&dir);
    app.set_connection_status("Bağlanıyor…".into());

    let running = std::rc::Rc::new(std::cell::RefCell::new(None));
    vault::install_ui(&app, &dir);
    if vault::exists(&dir) && std::env::var("HAFIF_DEMO").is_err() {
        unlock_then_start(&app, &dir, running.clone());
    } else {
        *running.borrow_mut() = Some(start(&app, &dir));
    }

    app.run()?;
    let Some(Running { shared, backend }) = running.borrow_mut().take() else { return Ok(()) };
    ui::flush_draft(&app, &shared);

    // Close the WhatsApp session cleanly so the next start is fast.
    if let Some((tx, done)) = backend {
        let _ = tx.send(backend::Cmd::Quit);
        let _ = done.recv_timeout(Duration::from_secs(5));
    }
    drop(shared);
    vault::restart_if_asked();
    Ok(())
}

/// What runs once the data can be opened.
struct Running {
    shared: std::sync::Arc<ui::Shared>,
    backend: Option<(tokio::sync::mpsc::UnboundedSender<backend::Cmd>, std::sync::mpsc::Receiver<()>)>,
}

/// Opens the data in `dir` and starts everything: the chat list, the
/// WhatsApp connection, the timers.
fn start(app: &AppWindow, dir: &std::path::Path) -> Running {
    let shared = ui::Shared::new(app.as_weak(), dir.join("chats.json"));
    ui::install(app, &shared);
    maintenance::install_ui(app, &shared, &dir, std::env::var("HAFIF_DEMO").is_err());
    notify::install(app, &shared);
    {
        // Files dropped on the window are sent to the open chat.
        let weak = app.as_weak();
        window::watch(
            app,
            {
                let weak = app.as_weak();
                move |hovering| {
                    if let Some(app) = weak.upgrade() {
                        app.set_drop_hover(hovering);
                    }
                }
            },
            move |path| {
                let Some(app) = weak.upgrade() else { return };
                let chat = app.get_current_chat_id().to_string();
                let Ok(meta) = std::fs::metadata(&path) else { return };
                if chat.is_empty() || !meta.is_file() {
                    return;
                }
                // Gathered on the screen before sending, as in WhatsApp.
                let kind = window::drop_kind(&path, meta.len()).to_string();
                composer::add(&app, &chat, vec![(path, kind)]);
            },
        );
    }
    ui::refresh(app, &shared);
    // HAFIF_DEMO=login|main shows the UI with sample data and no network,
    // for working on the design.
    if let Ok(mode) = std::env::var("HAFIF_DEMO") {
        demo::fill(app, &shared, &mode);
        return Running { shared, backend: None };
    }

    let (tx, done) = backend::spawn(shared.clone(), dir.join("session.db"));
    shared.connect(tx.clone());
    {
        let s = shared.clone();
        app.on_request_pair_code(move |phone| s.send(backend::Cmd::PairPhone(phone.to_string())));
    }
    {
        // Read receipts only go out (not under the privacy veil), and notifications for the open chat stay
        // quiet, while the window is in front with the keyboard focus.
        let s = shared.clone();
        let weak = app.as_weak();
        let timer = slint::Timer::default();
        let mut focus_was = true;
        timer.start(slint::TimerMode::Repeated, Duration::from_millis(700), move || {
            if let Some(app) = weak.upgrade() {
                let shown = app.window().is_visible() && !app.window().is_minimized();
                // Behind another app the window is shown but nobody reads it.
                let focused = window::is_focused();
                let privacy = app.global::<Settings>();
                // Privacy mode may turn itself on as the window loses the focus.
                if !focused && focus_was && privacy.get_privacy_auto() {
                    app.invoke_set_privacy(true);
                }
                focus_was = focused;
                // Under the privacy veil nothing is read either.
                let active = shown && focused && !privacy.get_privacy();
                // Snap and Win+Up change this without our buttons.
                app.set_is_maximized(app.window().is_maximized());
                app.global::<StickerAnim>().set_playing(shown);
                let was = s.focused.swap(active, std::sync::atomic::Ordering::Relaxed);
                if active && !was {
                    let chat = app.get_current_chat_id().to_string();
                    if !chat.is_empty() {
                        ui::open_chat(&app, &s, &chat);
                    }
                    let viewer = app.global::<ViewerState>();
                    if viewer.get_open() {
                        viewer.set_refocus(viewer.get_refocus() + 1);
                    }
                }
            }
        });
        std::mem::forget(timer);
    }

    Running { shared, backend: Some((tx, done)) }
}

/// With a password set (#40), asks for it before any data is opened, then
/// encrypts what is still plain and starts.
fn unlock_then_start(app: &AppWindow, dir: &std::path::Path, running: std::rc::Rc<std::cell::RefCell<Option<Running>>>) {
    app.set_view("locked".into());
    let weak = app.as_weak();
    let dir = dir.to_path_buf();
    app.global::<LockState>().on_unlock(move |password| {
        let Some(app) = weak.upgrade() else { return };
        let lock = app.global::<LockState>();
        if lock.get_busy() {
            return;
        }
        lock.set_busy(true);
        lock.set_error("".into());
        // A frame with "Açılıyor…" first: deriving the key takes a moment.
        let (weak, dir, running) = (app.as_weak(), dir.clone(), running.clone());
        slint::Timer::single_shot(Duration::from_millis(30), move || {
            let Some(app) = weak.upgrade() else { return };
            let lock = app.global::<LockState>();
            match vault::unlock(&dir, &password) {
                Ok(key) => {
                    let encrypted = vault::encrypt_databases(&dir, &key);
                    vault::install(key);
                    if let Err(e) = encrypted {
                        log::warn!("encrypting the data failed: {e}");
                        lock.set_busy(false);
                        lock.set_error(format!("Veriler şifrelenemedi: {e}").into());
                        return;
                    }
                    lock.set_busy(false);
                    app.set_view("connecting".into());
                    *running.borrow_mut() = Some(start(&app, &dir));
                }
                Err(e) => {
                    lock.set_busy(false);
                    lock.set_error(e.to_string().into());
                }
            }
        });
    });
}
