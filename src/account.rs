//! Logging out and blocking contacts (issue #33).

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use slint::{ComponentHandle, ModelRc, VecModel};
use whatsapp_rust::prelude::*;

use crate::backend::Cmd;
use crate::store::Data;
use crate::ui::Shared;
use crate::{AccountState, AppWindow, BlockedItem};

/// The WhatsApp session database and the files SQLite keeps next to it.
pub fn session_files(db_path: &Path) -> Vec<PathBuf> {
    let name = db_path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    ["", "-wal", "-shm", "-journal"]
        .iter()
        .map(|suffix| db_path.with_file_name(format!("{name}{suffix}")))
        .collect()
}

/// Deletes the session, so the next start shows the QR code.
pub fn remove_session(db_path: &Path) {
    for f in session_files(db_path) {
        if f.exists()
            && let Err(e) = std::fs::remove_file(&f)
        {
            log::warn!("could not remove {}: {e}", f.display());
        }
    }
}

/// Forgets all chats, names and downloaded media on this computer. Settings
/// and the Gemini key stay.
pub fn wipe_local(s: &Arc<Shared>) {
    *s.data.lock().unwrap() = Data::default();
    if let Some(db) = s.db.lock().unwrap().as_mut()
        && let Err(e) = db.wipe()
    {
        log::warn!("cache wipe failed: {e}");
    }
    let media = s.media_dir();
    if media.exists() {
        let _ = std::fs::remove_dir_all(&media);
    }
    if let Some(dir) = media.parent() {
        let _ = std::fs::remove_file(dir.join("chats.json"));
    }
    s.presence.lock().unwrap().clear();
    s.changed();
}

/// Back to the login screen after logging out.
pub fn show_logged_out(s: &Shared, wiped: bool, confirmed: bool) {
    let text = match (confirmed, wiped) {
        (true, true) => "Çıkış yapıldı, bu bilgisayardaki sohbetler silindi. Yeniden bağlamak için kodu okut.",
        (true, false) => "Çıkış yapıldı. Yeniden bağlamak için kodu okut.",
        (false, _) => {
            "Çıkış yapıldı, ama telefona ulaşılamadı: Bağlı cihazlar listesinden Hafif'i telefondan da kaldır."
        }
    };
    *s.current.lock().unwrap() = String::new();
    s.ui_do(move |app| {
        app.set_current_chat_id("".into());
        app.set_show_settings(false);
        app.set_has_qr(false);
        app.set_pair_code("".into());
        app.set_online(false);
        app.set_login_status(text.into());
        app.set_view("login".into());
    });
}

/// Asks WhatsApp for the blocked contacts and keeps them by chat id.
pub async fn load_blocklist(s: &Arc<Shared>, client: &Client) {
    let entries = match client.blocking().get_blocklist().await {
        Ok(e) => e,
        Err(e) => {
            log::warn!("blocklist failed: {e}");
            return;
        }
    };
    let mut data = s.data.lock().unwrap();
    let mut ids: Vec<String> = entries.iter().map(|e| data.chat_id(&e.jid.to_non_ad_string())).collect();
    ids.sort();
    ids.dedup();
    if data.blocked != ids {
        data.blocked = ids;
        drop(data);
        s.changed();
    }
}

pub async fn block(s: &Arc<Shared>, client: &Client, chat: &str, on: bool) -> Result<(), String> {
    let jid: Jid = chat.parse().map_err(|e| format!("{e}"))?;
    let r = if on { client.blocking().block(&jid).await } else { client.blocking().unblock(&jid).await };
    if let Err(e) = r {
        // Undo what apply_local showed.
        s.data.lock().unwrap().set_blocked(chat, !on);
        s.changed();
        return Err(e.to_string());
    }
    s.toast(if on { "Engellendi" } else { "Engel kaldırıldı" });
    Ok(())
}

thread_local! {
    static BLOCKED: RefCell<(Vec<String>, Rc<VecModel<BlockedItem>>)> = RefCell::default();
}

/// Fills the blocked list on the settings page when it changed.
pub fn sync_ui(app: &AppWindow, data: &Data) {
    BLOCKED.with_borrow_mut(|(shown, model)| {
        if *shown == data.blocked {
            return;
        }
        shown.clone_from(&data.blocked);
        let now = chrono::Utc::now().timestamp();
        let items: Vec<BlockedItem> = data
            .blocked
            .iter()
            .map(|id| {
                let name = match data.chats.get(id) {
                    Some(c) => crate::ui::chat_item(data, c, now).name.to_string(),
                    None => crate::backend::fallback_name(data, id),
                };
                BlockedItem { id: id.into(), name: name.into() }
            })
            .collect();
        model.set_vec(items);
        app.global::<AccountState>().set_blocked(ModelRc::from(model.clone()));
    });
}

pub fn install(app: &AppWindow, shared: &Arc<Shared>) {
    let g = app.global::<AccountState>();
    let s = shared.clone();
    g.on_unblock(move |id| s.send(Cmd::Block { chat: id.to_string(), block: false }));
    let s = shared.clone();
    g.on_logout(move |wipe| s.send(Cmd::Logout { wipe }));
}

/// Without a connection (demo, tests): only the local part.
pub fn offline_logout(s: &Arc<Shared>, wipe: bool) {
    if wipe {
        wipe_local(s);
    }
    show_logged_out(s, wipe, true);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_files_include_sqlite_side_files() {
        let files = session_files(Path::new("/x/Hafif/session.db"));
        let names: Vec<String> = files.iter().map(|f| f.file_name().unwrap().to_string_lossy().to_string()).collect();
        assert_eq!(names, ["session.db", "session.db-wal", "session.db-shm", "session.db-journal"]);
        assert!(files.iter().all(|f| f.parent() == Some(Path::new("/x/Hafif"))));
    }

    #[test]
    fn remove_session_deletes_only_the_session() {
        let dir = std::env::temp_dir().join(format!("hafif-acc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for f in ["session.db", "session.db-wal", "hafif.db", "settings.json"] {
            std::fs::write(dir.join(f), b"x").unwrap();
        }
        remove_session(&dir.join("session.db"));
        assert!(!dir.join("session.db").exists() && !dir.join("session.db-wal").exists());
        assert!(dir.join("hafif.db").exists() && dir.join("settings.json").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
