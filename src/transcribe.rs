//! Voice note transcription with whisper.cpp, run locally.
//!
//! Nothing is added to the app itself: the first time a note is
//! transcribed, the multilingual "small" model (about 190 MB, good at
//! Turkish) is downloaded into the Hafif data folder. On Windows the official
//! whisper.cpp build (a few MB) is downloaded too; it is pinned to one
//! release and checked against its SHA-256, like the model. On macOS and
//! Linux whisper.cpp has no prebuilt download, so an installed `whisper-cli`
//! is used (Homebrew: `brew install whisper-cpp`). After that everything
//! runs offline.
//!
//! Overrides: `HAFIF_WHISPER` (path to whisper-cli), `HAFIF_WHISPER_MODEL`
//! (path to a ggml model), `HAFIF_WHISPER_LANG` (default "auto").

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::Duration;

use crate::voice::{self, VOICE_RATE};

/// "latest" has no Windows build attached (version tags like v1.9.6 ship
/// sources only; the binaries are on the b-tags), so one build is pinned.
const CLI_ZIP_URL: &str = "https://github.com/ggml-org/whisper.cpp/releases/download/b5907/whisper-bin-x64.zip";
const CLI_ZIP_SHA256: &str = "ecca07b277d943e9b9f4712856a144b857271a6b333104e511e1988e80db582b";
const MODEL_NAME: &str = "ggml-small-q5_1.bin";
const MODEL_URL: &str = "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-small-q5_1.bin";
const MODEL_SHA256: &str = "ae85e4a935d7a567bd102fe55afc16bb595bdb618e11b2fc7591bc08120411bb";
/// A truncated download is far smaller than this.
const MODEL_MIN_BYTES: u64 = 100_000_000;

static SETUP: Mutex<()> = Mutex::new(());

fn cli_name() -> &'static str {
    if cfg!(windows) { "whisper-cli.exe" } else { "whisper-cli" }
}

pub fn dir(data_dir: &Path) -> PathBuf {
    data_dir.join("whisper")
}

fn cli_path(data_dir: &Path) -> PathBuf {
    if let Some(p) = std::env::var_os("HAFIF_WHISPER") {
        return PathBuf::from(p);
    }
    let own = dir(data_dir).join(cli_name());
    if cfg!(windows) || own.is_file() {
        return own;
    }
    installed_cli(std::env::var_os("PATH").as_deref()).unwrap_or(own)
}

/// Where Homebrew and Linux packages put whisper.cpp. Older Homebrew
/// formulas named the program `whisper-cpp`.
const SYSTEM_DIRS: [&str; 4] = ["/opt/homebrew/bin", "/usr/local/bin", "/home/linuxbrew/.linuxbrew/bin", "/usr/bin"];

/// Finds an installed whisper-cli on PATH or in the usual install folders.
/// Apps started from the macOS Dock don't get the shell's PATH, hence the
/// fixed folders.
pub fn installed_cli(path_var: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    let mut dirs: Vec<PathBuf> = path_var.map(|p| std::env::split_paths(p).collect()).unwrap_or_default();
    dirs.extend(SYSTEM_DIRS.iter().map(PathBuf::from));
    ["whisper-cli", "whisper-cpp"]
        .iter()
        .flat_map(|name| dirs.iter().map(move |d| d.join(name)))
        .find(|p| p.is_file())
}

fn missing_cli_hint() -> &'static str {
    if cfg!(target_os = "macos") {
        "Yazıya dökme için whisper.cpp gerekli. Terminalde: brew install whisper-cpp"
    } else {
        "Yazıya dökme için whisper.cpp gerekli: paket yöneticinle whisper-cpp kur ya da HAFIF_WHISPER ile whisper-cli yolunu ver"
    }
}

fn model_path(data_dir: &Path) -> PathBuf {
    std::env::var_os("HAFIF_WHISPER_MODEL")
        .map(PathBuf::from)
        .unwrap_or_else(|| dir(data_dir).join(MODEL_NAME))
}

/// Whether the first-use download already happened.
pub fn ready(data_dir: &Path) -> bool {
    cli_path(data_dir).is_file() && model_path(data_dir).is_file()
}

/// Downloads whisper.cpp and the model when missing. `progress` gets short
/// status lines for the UI.
pub fn ensure(data_dir: &Path, progress: &dyn Fn(String)) -> Result<(PathBuf, PathBuf), String> {
    let _guard = SETUP.lock().unwrap_or_else(|e| e.into_inner());
    let (cli, model) = (cli_path(data_dir), model_path(data_dir));
    std::fs::create_dir_all(dir(data_dir)).map_err(|e| e.to_string())?;
    if !cli.is_file() {
        if !cfg!(windows) || std::env::var_os("HAFIF_WHISPER").is_some() {
            return Err(missing_cli_hint().into());
        }
        progress("Yazıya dökme aracı indiriliyor…".into());
        let zip = download(CLI_ZIP_URL, 0, &|pct| progress(format!("Yazıya dökme aracı indiriliyor… %{pct}")))?;
        verify(&zip, CLI_ZIP_SHA256)?;
        unpack_cli(&zip, &dir(data_dir))?;
        if !cli.is_file() {
            return Err("whisper-cli.exe paketin içinde yok".into());
        }
    }
    if !model.is_file() {
        let part = model.with_extension("part");
        let bytes = download(MODEL_URL, MODEL_MIN_BYTES, &|pct| {
            progress(format!("Konuşma modeli indiriliyor… %{pct}"))
        })?;
        progress("Konuşma modeli doğrulanıyor…".into());
        verify(&bytes, MODEL_SHA256)?;
        std::fs::write(&part, bytes).map_err(|e| e.to_string())?;
        std::fs::rename(&part, &model).map_err(|e| e.to_string())?;
    }
    Ok((cli, model))
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

/// Refuses a download whose SHA-256 isn't the pinned one.
pub fn verify(bytes: &[u8], want: &str) -> Result<(), String> {
    if sha256_hex(bytes) == want {
        Ok(())
    } else {
        Err("İndirilen dosya doğrulanamadı (SHA-256 tutmuyor); bozuk ya da değiştirilmiş olabilir, tekrar dene".into())
    }
}

fn download_error(e: ureq::Error) -> String {
    match e {
        ureq::Error::StatusCode(404) => "İndirilemedi: dosya sunucuda bulunamadı (404)".into(),
        ureq::Error::StatusCode(code) => format!("İndirilemedi: sunucu {code} hatası verdi"),
        ureq::Error::Timeout(_) => "İndirilemedi: bağlantı zaman aşımına uğradı".into(),
        ureq::Error::HostNotFound | ureq::Error::ConnectionFailed | ureq::Error::Io(_) => {
            "İndirilemedi: internet bağlantısını kontrol et".into()
        }
        e => format!("İndirilemedi: {e}"),
    }
}

fn download(url: &str, min: u64, progress: &dyn Fn(u32)) -> Result<Vec<u8>, String> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(20)))
        .build()
        .into();
    let mut resp = agent.get(url).call().map_err(download_error)?;
    let total = resp
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0);
    let mut reader = resp.body_mut().with_config().limit(2_000_000_000).reader();
    let mut out = Vec::with_capacity(total as usize);
    let mut chunk = vec![0u8; 256 * 1024];
    let mut last = u32::MAX;
    loop {
        let n = reader.read(&mut chunk).map_err(|e| format!("İndirme kesildi: {e}"))?;
        if n == 0 {
            break;
        }
        out.extend_from_slice(&chunk[..n]);
        if total > 0 {
            let pct = (out.len() as u64 * 100 / total) as u32;
            if pct != last && pct % 5 == 0 {
                last = pct;
                progress(pct);
            }
        }
    }
    if (out.len() as u64) < min || (total > 0 && out.len() as u64 != total) {
        return Err("İndirme eksik kaldı".into());
    }
    Ok(out)
}

/// Extracts whisper-cli and the libraries next to it, flat into `to`. The
/// package's other tools (server, bench, tests…) are left out.
pub fn unpack_cli(zip: &[u8], to: &Path) -> Result<(), String> {
    let mut a = zip::ZipArchive::new(std::io::Cursor::new(zip)).map_err(|e| e.to_string())?;
    let name = cli_name();
    let cli_dir = (0..a.len())
        .filter_map(|i| a.by_index(i).ok().and_then(|f| f.name().ok().map(|n| n.replace('\\', "/"))))
        .find(|n| n.rsplit('/').next() == Some(name))
        .map(|n| n.rsplit_once('/').map(|(d, _)| format!("{d}/")).unwrap_or_default())
        .ok_or("whisper-cli paketin içinde yok")?;
    for i in 0..a.len() {
        let mut f = a.by_index(i).map_err(|e| e.to_string())?;
        let Ok(full) = f.name().map(|n| n.replace('\\', "/")) else { continue };
        let Some(rest) = full.strip_prefix(&cli_dir) else { continue };
        // Only files directly in that folder; nothing with a path.
        if rest.is_empty() || rest.contains('/') || rest.contains("..") || f.is_dir() {
            continue;
        }
        let lower = rest.to_ascii_lowercase();
        if rest != name && !lower.ends_with(".dll") && !lower.ends_with(".so") && !lower.ends_with(".dylib") {
            continue;
        }
        let mut bytes = Vec::new();
        f.read_to_end(&mut bytes).map_err(|e| e.to_string())?;
        std::fs::write(to.join(rest), bytes).map_err(|e| e.to_string())?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(to.join(name), std::fs::Permissions::from_mode(0o755));
    }
    Ok(())
}

/// Transcribes decoded audio. Blocking and slow (seconds); run it on a
/// worker thread.
pub fn transcribe(pcm: &voice::Pcm, data_dir: &Path, progress: &dyn Fn(String)) -> Result<String, String> {
    let (cli, model) = ensure(data_dir, progress)?;
    progress("Yazıya dökülüyor…".into());
    let wav = voice::wav(&voice::resample(&pcm.samples, pcm.rate, VOICE_RATE), VOICE_RATE);
    let tmp = std::env::temp_dir().join(format!("hafif-{}-{}.wav", std::process::id(), rand_suffix()));
    std::fs::write(&tmp, wav).map_err(|e| e.to_string())?;
    let out = run(&cli, &model, &tmp);
    let _ = std::fs::remove_file(&tmp);
    out
}

fn rand_suffix() -> u128 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0)
}

pub fn args(model: &Path, wav: &Path, lang: &str, threads: usize) -> Vec<std::ffi::OsString> {
    let mut a: Vec<std::ffi::OsString> = vec!["-m".into(), model.as_os_str().into()];
    a.push("-f".into());
    a.push(wav.as_os_str().into());
    for s in ["-l", lang, "-nt", "-np", "-t", &threads.to_string()] {
        a.push(s.into());
    }
    a
}

fn run(cli: &Path, model: &Path, wav: &Path) -> Result<String, String> {
    let lang = std::env::var("HAFIF_WHISPER_LANG").unwrap_or_else(|_| "auto".into());
    let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).clamp(1, 8);
    let mut cmd = Command::new(cli);
    cmd.args(args(model, wav, &lang, threads));
    if let Some(d) = cli.parent() {
        cmd.current_dir(d);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let out = cmd.output().map_err(|e| format!("whisper çalıştırılamadı: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let last = err.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("bilinmeyen hata");
        return Err(format!("Yazıya dökülemedi: {last}"));
    }
    Ok(clean(&String::from_utf8_lossy(&out.stdout)))
}

/// whisper prints one segment per line, sometimes with markers like
/// "[BLANK_AUDIO]" or "(müzik)".
pub fn clean(stdout: &str) -> String {
    stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .filter(|l| !(l.starts_with('[') && l.ends_with(']')))
        .collect::<Vec<_>>()
        .join(" ")
        .trim()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn cleans_whisper_output() {
        assert_eq!(clean("\n Merhaba nasılsın\n bugün geliyor musun?\n"), "Merhaba nasılsın bugün geliyor musun?");
        assert_eq!(clean("[BLANK_AUDIO]\n"), "");
    }

    #[test]
    fn pinned_downloads_are_checked() {
        assert!(CLI_ZIP_URL.contains("/download/b") && !CLI_ZIP_URL.contains("latest"));
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert!(verify(b"abc", "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad").is_ok());
        let err = verify(b"abd", "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad").unwrap_err();
        assert!(err.contains("SHA-256"));
        for h in [CLI_ZIP_SHA256, MODEL_SHA256] {
            assert_eq!(h.len(), 64);
            assert!(h.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
        }
    }

    #[cfg(unix)]
    #[test]
    fn finds_an_installed_whisper_cli() {
        let d = std::env::temp_dir().join(format!("hafif-path-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let empty = std::env::temp_dir().join(format!("hafif-path-empty-{}", std::process::id()));
        std::fs::create_dir_all(&empty).unwrap();
        let path = std::env::join_paths([&empty, &d]).unwrap();
        std::fs::write(d.join("whisper-cpp"), "x").unwrap();
        assert_eq!(installed_cli(Some(&path)), Some(d.join("whisper-cpp")));
        // The current name wins over the old Homebrew one.
        std::fs::write(d.join("whisper-cli"), "x").unwrap();
        assert_eq!(installed_cli(Some(&path)), Some(d.join("whisper-cli")));
        let _ = std::fs::remove_dir_all(&d);
        let _ = std::fs::remove_dir_all(&empty);
    }

    #[test]
    fn whisper_arguments() {
        let a = args(Path::new("m.bin"), Path::new("a.wav"), "auto", 4);
        let a: Vec<String> = a.iter().map(|s| s.to_string_lossy().into_owned()).collect();
        assert_eq!(a, ["-m", "m.bin", "-f", "a.wav", "-l", "auto", "-nt", "-np", "-t", "4"]);
    }

    #[test]
    fn unpacks_only_the_cli_folder() {
        let mut buf = Vec::new();
        {
            let mut z = zip::ZipWriter::new(std::io::Cursor::new(&mut buf));
            let o = zip::write::SimpleFileOptions::default();
            for (name, body) in [
                (format!("Release/{}", cli_name()), "exe"),
                ("Release/whisper.dll".to_string(), "dll"),
                ("Release/whisper-server.exe".to_string(), "no"),
                ("Release/sub/x.txt".to_string(), "no"),
                ("other/readme.txt".to_string(), "no"),
            ] {
                z.start_file(name, o).unwrap();
                z.write_all(body.as_bytes()).unwrap();
            }
            z.finish().unwrap();
        }
        let to = std::env::temp_dir().join(format!("hafif-zip-{}", std::process::id()));
        std::fs::create_dir_all(&to).unwrap();
        unpack_cli(&buf, &to).unwrap();
        let mut names: Vec<String> =
            std::fs::read_dir(&to).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        let mut want = vec![cli_name().to_string(), "whisper.dll".to_string()];
        want.sort();
        assert_eq!(names, want);
        let _ = std::fs::remove_dir_all(&to);
        assert!(unpack_cli(b"not a zip", &to).is_err());
    }

    /// The whole pipeline with a stand-in whisper-cli that checks its input
    /// is a real 16 kHz WAV and answers like whisper does.
    #[cfg(unix)]
    #[test]
    fn transcribes_with_a_fake_whisper() {
        use std::os::unix::fs::PermissionsExt;
        let data = std::env::temp_dir().join(format!("hafif-wh-{}", std::process::id()));
        let wd = dir(&data);
        std::fs::create_dir_all(&wd).unwrap();
        let cli = wd.join(cli_name());
        std::fs::write(
            &cli,
            "#!/bin/sh\n\
             while [ $# -gt 0 ]; do case $1 in -f) f=$2; shift;; -l) l=$2; shift;; esac; shift; done\n\
             head -c 4 \"$f\" | grep -q RIFF || exit 3\n\
             [ \"$l\" = auto ] || exit 4\n\
             printf '\\n Merhaba, yarın görüşürüz.\\n[BLANK_AUDIO]\\n'\n",
        )
        .unwrap();
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(wd.join(MODEL_NAME), b"model").unwrap();
        if std::env::var_os("HAFIF_WHISPER").is_none() && std::env::var_os("HAFIF_WHISPER_MODEL").is_none() {
            assert!(ready(&data));
            let pcm = voice::Pcm { samples: vec![0.1; 48_000], rate: 48_000 };
            let steps = std::cell::RefCell::new(Vec::new());
            let text = transcribe(&pcm, &data, &|s| steps.borrow_mut().push(s)).unwrap();
            assert_eq!(text, "Merhaba, yarın görüşürüz.");
            assert_eq!(steps.into_inner(), ["Yazıya dökülüyor…"]);
        }
        let _ = std::fs::remove_dir_all(&data);
    }
}
