// No console window on Windows release builds.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod backend;
mod demo;
mod platform;
mod store;
mod ui;

use std::time::Duration;

slint::include_modules!();

fn main() -> Result<(), slint::PlatformError> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn")).init();

    let dir = dirs::data_local_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join("Hafif");
    std::fs::create_dir_all(&dir).expect("Veri klasörü oluşturulamadı");
    platform::register(&dir);

    let app = AppWindow::new()?;
    app.set_connection_status("Bağlanıyor…".into());

    let shared = ui::Shared::new(app.as_weak(), dir.join("chats.json"));
    ui::install(&app, &shared);
    ui::refresh(&app, &shared);

    // HAFIF_DEMO=login|main shows the UI with sample data and no network,
    // for working on the design.
    if let Ok(mode) = std::env::var("HAFIF_DEMO") {
        demo::fill(&app, &shared, &mode);
        return app.run();
    }

    let (tx, done) = backend::spawn(shared.clone(), dir.join("session.db"));
    {
        let tx = tx.clone();
        app.on_request_pair_code(move |phone| {
            let _ = tx.send(backend::Cmd::PairPhone(phone.to_string()));
        });
    }
    {
        let tx = tx.clone();
        app.on_send_text(move |chat, text| {
            let text = text.trim().to_string();
            if !chat.is_empty() && !text.is_empty() {
                let _ = tx.send(backend::Cmd::Send { chat: chat.to_string(), text });
            }
        });
    }

    app.run()?;

    // Close the WhatsApp session cleanly so the next start is fast.
    let _ = tx.send(backend::Cmd::Quit);
    let _ = done.recv_timeout(Duration::from_secs(5));
    Ok(())
}
