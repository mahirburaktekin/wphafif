//! Windows integration: makes notifications show "Hafif" and its icon
//! instead of "Windows PowerShell".

use std::path::Path;

/// Identity Windows uses for our notifications.
#[cfg_attr(not(windows), allow(dead_code))]
pub const APP_ID: &str = "Hafif.Desktop";

const ICON_PNG: &[u8] = include_bytes!("../assets/icon.png");

/// Registers the app's name and icon for notifications. Safe to call on every
/// start; failures only mean plainer notifications.
pub fn register(data_dir: &Path) {
    let icon = data_dir.join("icon.png");
    if std::fs::read(&icon).ok().as_deref() != Some(ICON_PNG) {
        if let Err(e) = std::fs::write(&icon, ICON_PNG) {
            log::warn!("icon write failed: {e}");
        }
    }
    #[cfg(windows)]
    register_aumid(&icon);
}

#[cfg(windows)]
fn register_aumid(icon: &Path) {
    use winreg::RegKey;
    use winreg::enums::HKEY_CURRENT_USER;

    let path = format!(r"Software\Classes\AppUserModelId\{APP_ID}");
    match RegKey::predef(HKEY_CURRENT_USER).create_subkey(&path) {
        Ok((key, _)) => {
            let _ = key.set_value("DisplayName", &"Hafif");
            let _ = key.set_value("IconUri", &icon.to_string_lossy().to_string());
            let _ = key.set_value("IconBackgroundColor", &"0");
        }
        Err(e) => log::warn!("notification registration failed: {e}"),
    }
}
