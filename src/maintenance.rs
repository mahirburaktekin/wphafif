//! Log file, crash reports and updates (issue #37).
//!
//! - The log goes to `hafif.log` in the data folder (the Windows build has
//!   no console); its level is chosen in the settings.
//! - A panic writes `crashes/crash-<time>.txt`: version, system, where it
//!   happened and the call stack, without message contents. On the next
//!   start the app offers to open it or to file an issue with it.
//! - Updates come from the GitHub releases of the project: the release
//!   must carry the build for this system and a `SHA256SUMS` file; the
//!   download is checked against it before it replaces the program.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use slint::ComponentHandle;

use crate::ui::Shared;
use crate::{AppWindow, MaintState};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
const REPO: &str = "mahirburaktekin/wphafif";
const LOG_MAX_BYTES: u64 = 5 * 1024 * 1024;

#[derive(Default, Serialize, Deserialize)]
struct Prefs {
    #[serde(default)]
    log_level: String,
    /// Newest crash report already shown.
    #[serde(default)]
    crash_seen: String,
    /// Last automatic update check (unix time).
    #[serde(default)]
    last_check: i64,
}

static DIR: Mutex<Option<PathBuf>> = Mutex::new(None);

fn prefs_path(dir: &Path) -> PathBuf {
    dir.join("maintenance.json")
}

fn load(dir: &Path) -> Prefs {
    std::fs::read(prefs_path(dir)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

fn store(dir: &Path, p: &Prefs) {
    if let Ok(b) = serde_json::to_vec_pretty(p) {
        let _ = std::fs::write(prefs_path(dir), b);
    }
}

pub fn level_of(name: &str) -> log::LevelFilter {
    match name {
        "error" => log::LevelFilter::Error,
        "info" => log::LevelFilter::Info,
        "debug" => log::LevelFilter::Debug,
        _ => log::LevelFilter::Warn,
    }
}

pub fn log_path(dir: &Path) -> PathBuf {
    dir.join("hafif.log")
}

/// Starts logging to the log file (and the console where there is one).
/// `RUST_LOG` still wins when set.
pub fn init_logging(dir: &Path) {
    *DIR.lock().unwrap() = Some(dir.to_path_buf());
    let path = log_path(dir);
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > LOG_MAX_BYTES) {
        let _ = std::fs::rename(&path, dir.join("hafif.old.log"));
    }
    let level = level_of(&load(dir).log_level);
    let mut b = env_logger::Builder::new();
    // Our own messages at any level; the max level below picks how many.
    b.filter_level(log::LevelFilter::Warn).filter_module("hafif", log::LevelFilter::Trace);
    if let Ok(spec) = std::env::var("RUST_LOG") {
        b.parse_filters(&spec);
    }
    if let Ok(file) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        b.target(env_logger::Target::Pipe(Box::new(file)));
    }
    b.format_timestamp_secs();
    let _ = b.try_init();
    log::set_max_level(if std::env::var("RUST_LOG").is_ok() { log::LevelFilter::Trace } else { level });
    log::info!("Hafif {VERSION} started");
}

// ---------------------------------------------------------------- crashes

pub fn crash_dir(dir: &Path) -> PathBuf {
    dir.join("crashes")
}

/// The panic message with anything quoted and long numbers taken out, so
/// no message text or phone number ends up in a report.
pub fn scrub(msg: &str) -> String {
    let mut out = String::new();
    let mut quote: Option<char> = None;
    let mut digits = 0;
    for c in msg.chars().take(400) {
        match quote {
            Some(q) if c == q => {
                quote = None;
                out.push_str("…");
                out.push(c);
            }
            Some(_) => {}
            None if c == '"' || c == '`' => {
                quote = Some(c);
                out.push(c);
            }
            None if c.is_ascii_digit() => {
                digits += 1;
                if digits <= 4 {
                    out.push(c);
                } else if digits == 5 {
                    out.push('#');
                }
            }
            None => {
                digits = 0;
                out.push(c);
            }
        }
    }
    out
}

/// The text of a crash report.
pub fn report(thread: &str, location: &str, msg: &str, backtrace: &str) -> String {
    format!(
        "Hafif {VERSION}\nSistem: {} {}\nZaman: {}\nİş parçacığı: {thread}\nYer: {location}\nHata: {}\n\nÇağrı yığını:\n{backtrace}\n",
        std::env::consts::OS,
        std::env::consts::ARCH,
        chrono::Utc::now().format("%Y-%m-%d %H:%M:%S UTC"),
        scrub(msg),
    )
}

/// Writes a report for every panic, then lets the default handler run.
pub fn install_crash_hook(dir: &Path) {
    let dir = crash_dir(dir);
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let msg = info
            .payload()
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_default();
        let location = info.location().map(|l| format!("{}:{}", l.file(), l.line())).unwrap_or_default();
        let thread = std::thread::current().name().unwrap_or("?").to_string();
        // Only function names and our own file lines: no data.
        let bt = std::backtrace::Backtrace::force_capture().to_string();
        let text = report(&thread, &location, &msg, &bt);
        let _ = std::fs::create_dir_all(&dir);
        let name = format!("crash-{}.txt", chrono::Utc::now().format("%Y%m%d-%H%M%S"));
        let _ = std::fs::write(dir.join(name), text);
        log::error!("panic at {location}");
        default(info);
    }));
}

/// The newest report not shown yet.
fn new_crash(dir: &Path) -> Option<PathBuf> {
    let seen = load(dir).crash_seen;
    let newest = std::fs::read_dir(crash_dir(dir))
        .ok()?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "txt"))
        .max()?;
    let name = newest.file_name()?.to_string_lossy().to_string();
    (name > seen).then_some(newest)
}

fn mark_seen(dir: &Path, report: &Path) {
    let mut p = load(dir);
    p.crash_seen = report.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    store(dir, &p);
}

fn encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// A "new issue" page with the report filled in.
pub fn issue_url(report: &str) -> String {
    let body: String =
        format!("Uygulama çöktü. Rapor:\n\n```\n{}\n```", report.chars().take(5000).collect::<String>());
    format!(
        "https://github.com/{REPO}/issues/new?title={}&body={}",
        encode(&format!("Çökme: Hafif {VERSION}")),
        encode(&body)
    )
}

// ---------------------------------------------------------------- updates

/// Name of the release file for this system.
pub fn asset_name() -> String {
    match std::env::consts::OS {
        "windows" => "hafif-windows-x64.exe".into(),
        "macos" => format!("hafif-macos-{}", std::env::consts::ARCH),
        os => format!("hafif-{os}-{}", std::env::consts::ARCH),
    }
}

/// Whether `tag` ("v0.2.0") is newer than `current` ("0.1.0").
pub fn is_newer(tag: &str, current: &str) -> bool {
    let parse = |v: &str| -> Vec<u64> {
        v.trim()
            .trim_start_matches(['v', 'V'])
            .split(['.', '-', '+'])
            .take(3)
            .map(|p| p.parse().unwrap_or(0))
            .collect()
    };
    parse(tag) > parse(current)
}

/// The hash `SHA256SUMS` lists for `name`.
pub fn sum_for(sums: &str, name: &str) -> Option<String> {
    sums.lines().find_map(|l| {
        let mut it = l.split_whitespace();
        let (hash, file) = (it.next()?, it.next()?.trim_start_matches('*'));
        (file == name).then(|| hash.to_lowercase())
    })
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

#[derive(Clone, Debug, PartialEq)]
pub struct Release {
    pub tag: String,
    pub binary: String,
    pub sums: String,
}

/// Reads the latest release: its tag and the download links this system
/// needs. `None` when it has no build for this system.
pub fn parse_release(json: &str) -> Option<Release> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    let assets = v["assets"].as_array()?;
    let url = |name: &str| {
        assets
            .iter()
            .find(|a| a["name"] == name)
            .and_then(|a| a["browser_download_url"].as_str())
            .map(str::to_string)
    };
    Some(Release {
        tag: v["tag_name"].as_str()?.to_string(),
        binary: url(&asset_name())?,
        sums: url("SHA256SUMS")?,
    })
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(std::time::Duration::from_secs(300)))
        .user_agent("Hafif-updater")
        .build()
        .into()
}

fn get(url: &str, limit: u64) -> Result<Vec<u8>, String> {
    let mut r = agent().get(url).call().map_err(|e| e.to_string())?;
    r.body_mut().with_config().limit(limit).read_to_vec().map_err(|e| e.to_string())
}

/// `Ok(None)`: up to date.
pub fn check() -> Result<Option<Release>, String> {
    let body = get(&format!("https://api.github.com/repos/{REPO}/releases/latest"), 1 << 20)?;
    let text = String::from_utf8_lossy(&body);
    let Some(rel) = parse_release(&text) else { return Ok(None) };
    Ok(is_newer(&rel.tag, VERSION).then_some(rel))
}

/// Downloads, checks and puts the new program in place of this one. The
/// old one stays as `.old` until the next start.
pub fn install(rel: &Release) -> Result<(), String> {
    let sums = String::from_utf8_lossy(&get(&rel.sums, 1 << 16)?).to_string();
    let want = sum_for(&sums, &asset_name()).ok_or("SHA256SUMS içinde bu sistemin dosyası yok")?;
    let bin = get(&rel.binary, 300 << 20)?;
    if sha256_hex(&bin) != want {
        return Err("İndirilen dosyanın özeti tutmuyor, kurulmadı".into());
    }
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    replace_exe(&exe, &bin)
}

pub fn replace_exe(exe: &Path, bin: &[u8]) -> Result<(), String> {
    let new = exe.with_extension("new");
    std::fs::write(&new, bin).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&new, std::fs::Permissions::from_mode(0o755));
    }
    let old = exe.with_extension("old");
    let _ = std::fs::remove_file(&old);
    // A running program can be renamed (even on Windows), not overwritten.
    std::fs::rename(exe, &old).map_err(|e| e.to_string())?;
    if let Err(e) = std::fs::rename(&new, exe) {
        let _ = std::fs::rename(&old, exe);
        return Err(e.to_string());
    }
    Ok(())
}

/// Removes what an update left behind.
pub fn cleanup() {
    if let Ok(exe) = std::env::current_exe() {
        let _ = std::fs::remove_file(exe.with_extension("old"));
    }
}

// ---------------------------------------------------------------- window

static FOUND: Mutex<Option<Release>> = Mutex::new(None);

fn run_check(s: &Arc<Shared>, quiet: bool) {
    let s = s.clone();
    s.ui_do(|app| app.global::<MaintState>().set_update_status("Denetleniyor…".into()));
    std::thread::spawn(move || {
        let r = check();
        let (status, found) = match &r {
            Ok(Some(rel)) => (format!("Yeni sürüm var: {} (şu an {VERSION})", rel.tag), true),
            Ok(None) => (format!("Güncelsin ({VERSION})"), false),
            Err(e) => (format!("Denetlenemedi: {e}"), false),
        };
        if let Ok(Some(rel)) = r {
            *FOUND.lock().unwrap() = Some(rel);
        }
        if quiet && !found {
            s.ui_do(|app| app.global::<MaintState>().set_update_status("".into()));
            return;
        }
        if found && quiet {
            s.toast(&status);
        }
        s.ui_do(move |app| {
            let g = app.global::<MaintState>();
            g.set_update_status(status.into());
            g.set_update_ready(found);
        });
    });
}

pub fn install_ui(app: &AppWindow, s: &Arc<Shared>, dir: &Path, auto_check: bool) {
    let g = app.global::<MaintState>();
    g.set_version(VERSION.into());
    let prefs = load(dir);
    g.set_log_level(if prefs.log_level.is_empty() { "warn".into() } else { prefs.log_level.clone().into() });

    let d = dir.to_path_buf();
    g.on_set_log_level(move |lvl| {
        let mut p = load(&d);
        p.log_level = lvl.to_string();
        store(&d, &p);
        if std::env::var("RUST_LOG").is_err() {
            log::set_max_level(level_of(&lvl));
        }
    });
    let d = dir.to_path_buf();
    g.on_open_log(move || {
        let _ = opener::open(log_path(&d));
    });
    let ss = s.clone();
    g.on_check_update(move || run_check(&ss, false));
    let (ss, weak) = (s.clone(), app.as_weak());
    g.on_install_update(move || {
        let Some(rel) = FOUND.lock().unwrap().clone() else { return };
        if let Some(app) = weak.upgrade() {
            app.global::<MaintState>().set_update_status(format!("{} indiriliyor…", rel.tag).into());
        }
        let s = ss.clone();
        std::thread::spawn(move || {
            let text = match install(&rel) {
                Ok(()) => {
                    s.ui_do(|app| app.global::<MaintState>().set_restart_ready(true));
                    format!("{} kuruldu. Yeniden başlatınca açılır.", rel.tag)
                }
                Err(e) => format!("Kurulamadı: {e}"),
            };
            s.ui_do(move |app| {
                let g = app.global::<MaintState>();
                g.set_update_status(text.into());
                g.set_update_ready(false);
            });
        });
    });
    g.on_restart(move || {
        if let Ok(exe) = std::env::current_exe()
            && std::process::Command::new(exe).spawn().is_ok()
        {
            let _ = slint::quit_event_loop();
        }
    });

    // A crash last time: offer the report.
    if let Some(report) = new_crash(dir) {
        let text = std::fs::read_to_string(&report).unwrap_or_default();
        g.set_crash_text(text.clone().into());
        g.set_crash_open(true);
        let (d, r) = (dir.to_path_buf(), report.clone());
        g.on_crash_view(move || {
            let _ = opener::open(&r);
        });
        let url = issue_url(&text);
        g.on_crash_issue(move || {
            let _ = opener::open(&url);
        });
        let weak = app.as_weak();
        g.on_crash_dismiss(move || {
            mark_seen(&d, &report);
            if let Some(app) = weak.upgrade() {
                app.global::<MaintState>().set_crash_open(false);
            }
        });
    }

    // At most one automatic check a day.
    let now = chrono::Utc::now().timestamp();
    if auto_check && now - prefs.last_check > 24 * 3600 {
        let mut p = load(dir);
        p.last_check = now;
        store(dir, &p);
        run_check(s, true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_compare() {
        assert!(is_newer("v0.2.0", "0.1.0"));
        assert!(is_newer("v0.10.0", "0.9.9"));
        assert!(!is_newer("v0.1.0", "0.1.0"));
        assert!(!is_newer("0.0.9", "0.1.0"));
    }

    #[test]
    fn checksums_are_read_and_checked() {
        let sums = "abc123  other.zip\nDEADBEEF *hafif-windows-x64.exe\n";
        assert_eq!(sum_for(sums, "hafif-windows-x64.exe").as_deref(), Some("deadbeef"));
        assert_eq!(sum_for(sums, "missing"), None);
        assert_eq!(sha256_hex(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }

    #[test]
    fn release_json_gives_this_systems_build() {
        let me = asset_name();
        let json = format!(
            r#"{{"tag_name":"v0.3.0","assets":[{{"name":"{me}","browser_download_url":"https://x/bin"}},{{"name":"SHA256SUMS","browser_download_url":"https://x/sums"}}]}}"#
        );
        let r = parse_release(&json).unwrap();
        assert_eq!(
            (r.tag.as_str(), r.binary.as_str(), r.sums.as_str()),
            ("v0.3.0", "https://x/bin", "https://x/sums")
        );
        assert!(parse_release(r#"{"tag_name":"v1","assets":[]}"#).is_none());
    }

    #[test]
    fn crash_reports_leave_out_contents() {
        let msg =
            r#"index out of bounds: the len is 3 but the index is 7, text "merhaba Ayşe" from 905551112233"#;
        let r = report("main", "src/ui.rs:10", msg, "0: hafif::ui::refresh");
        assert!(!r.contains("merhaba") && !r.contains("905551112233"));
        assert!(r.contains("src/ui.rs:10") && r.contains(VERSION) && r.contains("hafif::ui::refresh"));
        assert!(r.contains("9055#"));
        let url = issue_url(&r);
        assert!(url.starts_with("https://github.com/mahirburaktekin/wphafif/issues/new?title="));
        assert!(!url.contains(' '));
    }

    #[test]
    fn new_crash_is_offered_once() {
        let dir = std::env::temp_dir().join(format!("hafif-crash-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(crash_dir(&dir)).unwrap();
        assert!(new_crash(&dir).is_none());
        std::fs::write(crash_dir(&dir).join("crash-20261205-100000.txt"), "x").unwrap();
        let c = new_crash(&dir).unwrap();
        mark_seen(&dir, &c);
        assert!(new_crash(&dir).is_none());
        std::fs::write(crash_dir(&dir).join("crash-20261206-090000.txt"), "y").unwrap();
        assert!(new_crash(&dir).is_some());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn exe_is_swapped_and_old_one_kept() {
        let dir = std::env::temp_dir().join(format!("hafif-upd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("hafif.exe");
        std::fs::write(&exe, b"eski").unwrap();
        replace_exe(&exe, b"yeni").unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), b"yeni");
        assert_eq!(std::fs::read(exe.with_extension("old")).unwrap(), b"eski");
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// The UI thread's last sign of life (unix milliseconds), for the hang
/// watchdog.
static UI_BEAT: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// Notes where the UI thread is stuck when it stops answering. A timer on
/// the UI thread beats every second; a watcher thread that sees no beat for
/// `HANG_AFTER` writes a `sample` of the process (macOS: every thread's
/// stack, function names only) to `crashes/hang-*.log`, once per hang, so a
/// freeze the user had to force-quit leaves a trace. Elsewhere it only logs.
pub fn watch_hangs(dir: &Path) {
    const HANG_AFTER: i64 = 8_000;
    UI_BEAT.store(now_ms(), std::sync::atomic::Ordering::Relaxed);
    let timer = slint::Timer::default();
    timer.start(slint::TimerMode::Repeated, std::time::Duration::from_secs(1), || {
        UI_BEAT.store(now_ms(), std::sync::atomic::Ordering::Relaxed);
    });
    // Lives as long as the app.
    std::mem::forget(timer);
    let dir = crash_dir(dir);
    std::thread::Builder::new()
        .name("hang-watch".into())
        .spawn(move || {
            let mut reported = false;
            loop {
                std::thread::sleep(std::time::Duration::from_secs(2));
                let quiet = now_ms() - UI_BEAT.load(std::sync::atomic::Ordering::Relaxed);
                if quiet < HANG_AFTER {
                    if reported {
                        log::warn!("UI thread answers again");
                    }
                    reported = false;
                    continue;
                }
                if reported {
                    continue;
                }
                reported = true;
                log::error!("UI thread stuck for {} s", quiet / 1000);
                #[cfg(target_os = "macos")]
                {
                    let _ = std::fs::create_dir_all(&dir);
                    let file = dir.join(format!("hang-{}.log", chrono::Utc::now().format("%Y%m%d-%H%M%S")));
                    let done = std::process::Command::new("/usr/bin/sample")
                        .arg(std::process::id().to_string())
                        .arg("3")
                        .arg("-file")
                        .arg(&file)
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .status();
                    log::error!("hang sample: {} ({done:?})", file.display());
                }
                #[cfg(not(target_os = "macos"))]
                let _ = &dir;
            }
        })
        .ok();
}
