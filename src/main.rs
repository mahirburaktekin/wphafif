// No console window on Windows release builds.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod backend;
mod chatlist;
mod db;
mod demo;
mod format;
mod settings;
mod state;
mod store;
mod ui;
mod window;

use std::path::PathBuf;
use std::time::Duration;

use backend::Cmd;

slint::include_modules!();

fn data_dir() -> PathBuf {
    dirs::data_local_dir().unwrap_or_else(|| PathBuf::from(".")).join("Hafif")
}

fn main() -> Result<(), slint::PlatformError> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn")).init();

    // Inside Hafif.app notifications come from Hafif, with its icon; run
    // from a terminal they come from Finder instead.
    #[cfg(target_os = "macos")]
    if std::env::current_exe().is_ok_and(|p| p.to_string_lossy().contains(".app/Contents/MacOS")) {
        let _ = notify_rust::set_application("app.hafif.desktop");
    }

    let app = AppWindow::new()?;
    window::install(&app);
    app.set_connection_status("Bağlanıyor…".into());

    // HAFIF_DEMO=main|group|community|settings|extras|empty|login shows the UI with sample data
    // and no network, for working on the design. Pictures put in the demo
    // folder's `pics` (see `Shared::pic_path`) are shown as avatars.
    if let Ok(mode) = std::env::var("HAFIF_DEMO") {
        let dir = std::env::temp_dir().join("hafif-demo");
        let _ = std::fs::create_dir_all(&dir);
        settings::install(&app, dir.join("settings.json"));
        let shared = state::Shared::new(app.as_weak(), &dir, false);
        ui::install(&app, &shared, |_| {});
        demo::fill(&app, &shared, &mode);
        return app.run();
    }

    let dir = data_dir();
    if let Err(e) = std::fs::create_dir_all(&dir) {
        // Without a data folder nothing can be kept; say so instead of
        // closing without a word (release builds have no console).
        app.set_connection_status(format!("Veri klasörü oluşturulamadı ({}): {e}", dir.display()).into());
        return app.run();
    }

    settings::install(&app, dir.join("settings.json"));
    let shared = state::Shared::new(app.as_weak(), &dir, true);
    let (tx, done) = backend::spawn(shared.clone(), dir.join("session.db"));
    {
        let tx = tx.clone();
        ui::install(&app, &shared, move |chat| {
            let _ = tx.send(Cmd::Opened(chat.to_string()));
        });
    }
    ui::refresh(&app, &shared);

    {
        let tx = tx.clone();
        app.on_request_pair_code(move |phone| {
            let _ = tx.send(Cmd::PairPhone(phone.to_string()));
        });
    }
    {
        let tx = tx.clone();
        app.on_send_text(move |chat, text| {
            let text = text.trim().to_string();
            if !chat.is_empty() && !text.is_empty() {
                let _ = tx.send(Cmd::Send { chat: chat.into(), text });
            }
        });
    }
    {
        let tx = tx.clone();
        app.on_chat_action(move |chat, action| {
            let _ = tx.send(Cmd::Action { chat: chat.into(), action: ui::chat_action(action) });
        });
    }
    {
        let tx = tx.clone();
        app.on_retry_send(move |chat, id| {
            let _ = tx.send(Cmd::Retry { chat: chat.into(), id: id.into() });
        });
    }
    {
        let tx = tx.clone();
        app.on_open_media(move |chat, id| {
            let _ = tx.send(Cmd::Download { chat: chat.into(), id: id.into(), open: true });
        });
    }
    {
        let tx = tx.clone();
        let weak = app.as_weak();
        app.on_attach(move || {
            let Some(app) = weak.upgrade() else { return };
            for (chat, path, caption) in ui::pick_files(&app) {
                let _ = tx.send(Cmd::SendFile { chat, path, caption });
            }
        });
    }
    {
        let tx = tx.clone();
        let weak = app.as_weak();
        window::watch(&app, move |path| {
            let Some(app) = weak.upgrade() else { return };
            let chat = app.get_current_chat_id().to_string();
            if chat.is_empty() || app.get_current_read_only() {
                return;
            }
            let _ = tx.send(Cmd::SendFile { chat, path, caption: String::new() });
        });
    }

    app.run()?;

    // Close the WhatsApp session cleanly so the next start is fast.
    let _ = tx.send(Cmd::Quit);
    let _ = done.recv_timeout(Duration::from_secs(5));
    Ok(())
}
