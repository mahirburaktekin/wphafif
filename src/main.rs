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
mod db;
mod demo;
mod emoji;
mod export;
mod forward;
mod maintenance;
mod memreport;
mod media;
mod mentions;
mod notify;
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
    app.set_connection_status("Bağlanıyor…".into());

    let shared = ui::Shared::new(app.as_weak(), dir.join("chats.json"));
    ui::install(&app, &shared);
    maintenance::install_ui(&app, &shared, &dir, std::env::var("HAFIF_DEMO").is_err());
    notify::install(&app, &shared);
    {
        // Files dropped on the window are sent to the open chat.
        let s = shared.clone();
        let weak = app.as_weak();
        window::watch(
            &app,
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
                let kind = window::drop_kind(&path, meta.len()).to_string();
                s.send(backend::Cmd::SendFile { chat, path, kind });
            },
        );
    }
    ui::refresh(&app, &shared);
    // HAFIF_DEMO=login|main shows the UI with sample data and no network,
    // for working on the design.
    if let Ok(mode) = std::env::var("HAFIF_DEMO") {
        demo::fill(&app, &shared, &mode);
        return app.run();
    }

    let (tx, done) = backend::spawn(shared.clone(), dir.join("session.db"));
    shared.connect(tx.clone());
    {
        let s = shared.clone();
        app.on_request_pair_code(move |phone| s.send(backend::Cmd::PairPhone(phone.to_string())));
    }
    {
        // Read receipts only go out, and notifications for the open chat stay
        // quiet, while the window is in front with the keyboard focus.
        let s = shared.clone();
        let weak = app.as_weak();
        let timer = slint::Timer::default();
        timer.start(slint::TimerMode::Repeated, Duration::from_millis(700), move || {
            if let Some(app) = weak.upgrade() {
                let shown = app.window().is_visible() && !app.window().is_minimized();
                // Behind another app the window is shown but nobody reads it.
                let active = shown && window::is_focused();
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

    app.run()?;
    ui::flush_draft(&app, &shared);

    // Close the WhatsApp session cleanly so the next start is fast.
    let _ = tx.send(backend::Cmd::Quit);
    let _ = done.recv_timeout(Duration::from_secs(5));
    Ok(())
}
