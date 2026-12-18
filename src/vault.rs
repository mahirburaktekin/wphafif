//! Local encryption (#40). With a password set, `hafif.db` and `session.db`
//! are SQLCipher databases and nothing in them can be read without the
//! password.
//!
//! The databases are encrypted with a random 256-bit data key. That key is
//! kept in `vault.json`, itself encrypted (XChaCha20-Poly1305) with a key
//! derived from the password by Argon2id, with the salt and the Argon2
//! parameters next to it. Changing the password only encrypts the data key
//! again, so it is instant and cannot lose data. A forgotten password
//! cannot be recovered: there is no other copy of the data key.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, Zeroizing};

/// What the encrypted data key is bound to.
const AAD: &[u8] = b"hafif-vault-1";
/// The databases encrypted with the data key.
pub const DATABASES: [&str; 2] = ["hafif.db", "session.db"];

/// Argon2id cost: 64 MiB and 3 passes take a few hundred milliseconds on a
/// laptop, once at start.
#[cfg(not(test))]
const ARGON: (u32, u32, u32) = (64 * 1024, 3, 1);
#[cfg(test)]
const ARGON: (u32, u32, u32) = (64, 1, 1);

#[derive(Serialize, Deserialize)]
struct VaultFile {
    version: u32,
    /// Argon2id: memory in KiB, passes, lanes.
    m_kib: u32,
    t: u32,
    p: u32,
    salt: String,
    nonce: String,
    /// The data key, encrypted with the key derived from the password.
    key: String,
}

#[derive(Debug)]
pub enum Error {
    WrongPassword,
    Io(std::io::Error),
    Db(rusqlite::Error),
    Broken(&'static str),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::WrongPassword => write!(f, "Parola yanlış"),
            Error::Io(e) => write!(f, "{e}"),
            Error::Db(e) => write!(f, "{e}"),
            Error::Broken(what) => write!(f, "{what}"),
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}

impl From<rusqlite::Error> for Error {
    fn from(e: rusqlite::Error) -> Self {
        Error::Db(e)
    }
}

/// The data key. Wiped from memory when dropped.
pub struct Key([u8; 32]);

impl Drop for Key {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

impl Key {
    /// `PRAGMA key` with the raw key, so SQLCipher skips its own (slow)
    /// key derivation.
    pub fn pragma(&self) -> Zeroizing<String> {
        let mut hex = Zeroizing::new(String::with_capacity(64));
        for b in self.0 {
            hex.push_str(&format!("{b:02x}"));
        }
        Zeroizing::new(format!("PRAGMA key = \"x'{}'\";", hex.as_str()))
    }
}

static KEY: OnceLock<Key> = OnceLock::new();

/// The data key, once unlocked; None without a password.
pub fn key() -> Option<&'static Key> {
    KEY.get()
}

/// Keeps the unlocked key for the databases opened from now on.
pub fn install(key: Key) {
    let _ = KEY.set(key);
}

pub fn path(dir: &Path) -> PathBuf {
    dir.join("vault.json")
}

/// A password was set: the data is (or is about to be) encrypted.
pub fn exists(dir: &Path) -> bool {
    path(dir).is_file()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 {
        return None;
    }
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok()).collect()
}

fn random<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    getrandom::fill(&mut b).expect("no randomness from the system");
    b
}

/// The key that encrypts the data key, from the password.
fn derive(password: &str, salt: &[u8], (m, t, p): (u32, u32, u32)) -> Result<Zeroizing<[u8; 32]>, Error> {
    let params = argon2::Params::new(m, t, p, Some(32)).map_err(|_| Error::Broken("Argon2 ayarları geçersiz"))?;
    let argon = argon2::Argon2::new(argon2::Algorithm::Argon2id, argon2::Version::V0x13, params);
    let mut out = Zeroizing::new([0u8; 32]);
    argon.hash_password_into(password.as_bytes(), salt, out.as_mut()).map_err(|_| Error::Broken("Argon2 başarısız"))?;
    Ok(out)
}

/// Writes `vault.json` with `key` encrypted under `password`, atomically.
fn write(dir: &Path, key: &Key, password: &str) -> Result<(), Error> {
    let salt: [u8; 16] = random();
    let nonce: [u8; 24] = random();
    let kek = derive(password, &salt, ARGON)?;
    let cipher = XChaCha20Poly1305::new(kek.as_ref().into());
    let sealed = cipher
        .encrypt(XNonce::from_slice(&nonce), Payload { msg: &key.0, aad: AAD })
        .map_err(|_| Error::Broken("şifreleme başarısız"))?;
    let file = VaultFile {
        version: 1,
        m_kib: ARGON.0,
        t: ARGON.1,
        p: ARGON.2,
        salt: hex(&salt),
        nonce: hex(&nonce),
        key: hex(&sealed),
    };
    let tmp = dir.join("vault.json.part");
    std::fs::write(&tmp, serde_json::to_vec_pretty(&file).map_err(|_| Error::Broken("kayıt başarısız"))?)?;
    std::fs::rename(&tmp, path(dir))?;
    Ok(())
}

/// Sets the first password: makes a data key and keeps it encrypted. The
/// databases are encrypted at the next start (see [`encrypt_databases`]).
pub fn create(dir: &Path, password: &str) -> Result<(), Error> {
    if exists(dir) {
        return Err(Error::Broken("Parola zaten var"));
    }
    write(dir, &Key(random()), password)
}

/// The data key, when `password` is right.
pub fn unlock(dir: &Path, password: &str) -> Result<Key, Error> {
    let raw = std::fs::read(path(dir))?;
    let file: VaultFile = serde_json::from_slice(&raw).map_err(|_| Error::Broken("vault.json okunamadı"))?;
    let (Some(salt), Some(nonce), Some(sealed)) = (unhex(&file.salt), unhex(&file.nonce), unhex(&file.key)) else {
        return Err(Error::Broken("vault.json bozuk"));
    };
    if nonce.len() != 24 {
        return Err(Error::Broken("vault.json bozuk"));
    }
    let kek = derive(password, &salt, (file.m_kib, file.t, file.p))?;
    let cipher = XChaCha20Poly1305::new(kek.as_ref().into());
    let plain = Zeroizing::new(
        cipher.decrypt(XNonce::from_slice(&nonce), Payload { msg: &sealed, aad: AAD }).map_err(|_| Error::WrongPassword)?,
    );
    let bytes: [u8; 32] = plain.as_slice().try_into().map_err(|_| Error::Broken("vault.json bozuk"))?;
    Ok(Key(bytes))
}

/// New password for the same data key.
pub fn change(dir: &Path, old: &str, new: &str) -> Result<(), Error> {
    let key = unlock(dir, old)?;
    write(dir, &key, new)
}

/// "SQLite format 3\0": an SQLite file that is not encrypted.
fn is_plain(path: &Path) -> std::io::Result<bool> {
    use std::io::Read;
    let mut head = [0u8; 16];
    let mut f = std::fs::File::open(path)?;
    let n = f.read(&mut head)?;
    Ok(n == 16 && &head == b"SQLite format 3\0")
}

fn side_files(path: &Path) -> [PathBuf; 2] {
    let p = path.as_os_str().to_owned();
    let with = |suffix: &str| {
        let mut s = p.clone();
        s.push(suffix);
        PathBuf::from(s)
    };
    [with("-wal"), with("-shm")]
}

/// Overwrites a plain file with zeros before deleting it, so the old
/// unencrypted bytes are not left in free space for an undelete tool.
/// Best effort: SSDs and copy-on-write file systems may still keep old
/// blocks, so full-disk encryption is the only complete answer there.
fn wipe(path: &Path) -> std::io::Result<()> {
    use std::io::Write;
    let len = match std::fs::metadata(path) {
        Ok(m) => m.len(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    {
        let mut f = std::fs::OpenOptions::new().write(true).open(path)?;
        let zeros = vec![0u8; 1 << 20];
        let mut left = len;
        while left > 0 {
            let n = left.min(zeros.len() as u64) as usize;
            f.write_all(&zeros[..n])?;
            left -= n as u64;
        }
        f.sync_all()?;
    }
    std::fs::remove_file(path)
}

fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

/// Encrypts the database at `path` with `key`, when it is still plain.
/// Safe to run again after a crash at any point: a plain file is copied
/// into an encrypted one next to it, checked, and only then put in its
/// place. Returns whether it encrypted anything.
pub fn encrypt_database(path: &Path, key: &Key) -> Result<bool, Error> {
    let backup = sibling(path, ".plain");
    let tmp = sibling(path, ".enc");
    // Stopped between moving the plain file aside and putting the
    // encrypted one in its place.
    if !path.exists() && backup.exists() {
        std::fs::rename(&backup, path)?;
    }
    if !path.exists() || !is_plain(path)? {
        let _ = wipe(&backup);
        return Ok(false);
    }
    let _ = std::fs::remove_file(&tmp);
    let tables: i64;
    {
        let conn = rusqlite::Connection::open(path)?;
        // Whatever is still in the write-ahead log goes into the file.
        conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
        tables = conn.query_row("SELECT count(*) FROM sqlite_master", [], |r| r.get(0))?;
        let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        let attach = Zeroizing::new(format!(
            "ATTACH DATABASE ?1 AS enc KEY \"x'{}'\"",
            hex(&key.0)
        ));
        conn.execute(&attach, [tmp.to_string_lossy()])?;
        conn.query_row("SELECT sqlcipher_export('enc')", [], |_| Ok(()))?;
        conn.execute_batch(&format!("PRAGMA enc.user_version = {version}; DETACH DATABASE enc;"))?;
    }
    // The copy opens with the key and holds every table.
    {
        let conn = rusqlite::Connection::open(&tmp)?;
        conn.execute_batch(&key.pragma())?;
        let copied: i64 = conn.query_row("SELECT count(*) FROM sqlite_master", [], |r| r.get(0))?;
        if copied != tables {
            return Err(Error::Broken("şifreli kopya eksik"));
        }
    }
    std::fs::rename(path, &backup)?;
    for f in side_files(path) {
        let _ = wipe(&f);
    }
    std::fs::rename(&tmp, path)?;
    wipe(&backup)?;
    Ok(true)
}

/// Encrypts every database in `dir` that is still plain (the first start
/// after setting a password).
pub fn encrypt_databases(dir: &Path, key: &Key) -> Result<usize, Error> {
    let mut done = 0;
    // The plain chat cache of versions before the database.
    let _ = wipe(&dir.join("chats.json.migrated"));
    for name in DATABASES {
        if encrypt_database(&dir.join(name), key)? {
            log::info!("{name} encrypted");
            done += 1;
        }
    }
    Ok(done)
}

/// Gives a fresh connection the key, before anything else reads it.
pub fn key_connection(conn: &rusqlite::Connection) -> rusqlite::Result<()> {
    if let Some(key) = key() {
        conn.execute_batch(&key.pragma())?;
    }
    Ok(())
}

/// Start again after this process ends (see [`restart_if_asked`]).
static RESTART: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Called last in `main`, once the databases are closed: starts a new
/// copy of the app, which asks for the password and encrypts the data.
pub fn restart_if_asked() {
    if !RESTART.load(std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    match std::env::current_exe() {
        Ok(exe) => {
            if let Err(e) = std::process::Command::new(exe).spawn() {
                log::warn!("restart failed: {e}");
            }
        }
        Err(e) => log::warn!("restart failed: {e}"),
    }
}

/// The "Şifreleme" part of the settings.
pub fn install_ui(app: &crate::AppWindow, dir: &Path) {
    use slint::ComponentHandle;
    let g = app.global::<crate::LockState>();
    g.set_enabled(exists(dir));
    // Set, but some database is still plain: the next start encrypts it.
    let plain = DATABASES.iter().any(|n| is_plain(&dir.join(n)).unwrap_or(false));
    g.set_pending(exists(dir) && plain);

    let (weak, d) = (app.as_weak(), dir.to_path_buf());
    g.on_set_password(move |password, again| {
        let Some(app) = weak.upgrade() else { return };
        let g = app.global::<crate::LockState>();
        if let Some(problem) = weak_password(&password, &again) {
            g.set_status(problem.into());
            return;
        }
        match create(&d, &password) {
            Ok(()) => {
                g.set_enabled(true);
                g.set_pending(true);
                g.set_status("Parola belirlendi. Şifrelemenin bitmesi için Hafif'i yeniden başlat.".into());
            }
            Err(e) => g.set_status(format!("Parola belirlenemedi: {e}").into()),
        }
    });
    let (weak, d) = (app.as_weak(), dir.to_path_buf());
    g.on_change_password(move |old, new, again| {
        let Some(app) = weak.upgrade() else { return };
        let g = app.global::<crate::LockState>();
        if let Some(problem) = weak_password(&new, &again) {
            g.set_status(problem.into());
            return;
        }
        g.set_status(match change(&d, &old, &new) {
            Ok(()) => "Parola değiştirildi.".into(),
            Err(Error::WrongPassword) => "Şu anki parola yanlış.".into(),
            Err(e) => format!("Parola değiştirilemedi: {e}").into(),
        });
    });
    g.on_restart(|| {
        RESTART.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = slint::quit_event_loop();
    });
}

/// Why a new password is not taken, if it is not.
pub fn weak_password(password: &str, again: &str) -> Option<&'static str> {
    if password.chars().count() < 6 {
        Some("Parola en az 6 karakter olmalı.")
    } else if password != again {
        Some("Parolalar aynı değil.")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tempdir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("hafif-vault-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Sets a password on a copy of the data, for trying the lock screen:
    /// `HAFIF_VAULT_DIR=/copy/Hafif cargo test make_vault -- --ignored`
    /// (password "parola123").
    #[test]
    #[ignore]
    fn make_vault() {
        let Some(dir) = std::env::var_os("HAFIF_VAULT_DIR") else { return };
        create(Path::new(&dir), "parola123").unwrap();
    }

    /// Reads the copy back with the password: `HAFIF_VAULT_DIR=… cargo test
    /// check_vault -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn check_vault() {
        let Some(dir) = std::env::var_os("HAFIF_VAULT_DIR") else { return };
        let dir = PathBuf::from(dir);
        let key = unlock(&dir, "parola123").unwrap();
        for name in DATABASES {
            let conn = rusqlite::Connection::open(dir.join(name)).unwrap();
            conn.execute_batch(&key.pragma()).unwrap();
            let tables: i64 = conn.query_row("SELECT count(*) FROM sqlite_master", [], |r| r.get(0)).unwrap();
            eprintln!("{name}: {tables} tables");
        }
        let conn = rusqlite::Connection::open(dir.join("hafif.db")).unwrap();
        conn.execute_batch(&key.pragma()).unwrap();
        let text: String = conn.query_row("SELECT json FROM messages WHERE id = 'e2e1'", [], |r| r.get(0)).unwrap();
        eprintln!("{text}");
    }

    /// Cost of encryption: `cargo test --release encryption_cost --
    /// --ignored --nocapture`.
    #[test]
    #[ignore]
    fn encryption_cost() {
        use std::time::Instant;
        let started = Instant::now();
        derive("bir parola", &[7; 16], (64 * 1024, 3, 1)).unwrap();
        eprintln!("unlock (Argon2id 64 MiB, 3 passes): {:?}", started.elapsed());
        let dir = tempdir("cost");
        let key = Key(random());
        for keyed in [false, true] {
            let path = dir.join(if keyed { "enc.db" } else { "plain.db" });
            let conn = rusqlite::Connection::open(&path).unwrap();
            if keyed {
                conn.execute_batch(&key.pragma()).unwrap();
            }
            conn.execute_batch(
                "PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;
                 CREATE TABLE messages (chat TEXT, id TEXT, ts INTEGER, json TEXT, PRIMARY KEY (chat, id));
                 CREATE INDEX by_time ON messages (chat, ts);",
            )
            .unwrap();
            let t = Instant::now();
            let tx = conn.unchecked_transaction().unwrap();
            for i in 0..100_000i64 {
                let json = format!("{{\"id\":\"{i}\",\"text\":\"mesaj metni {i} biraz daha uzun olsun diye\"}}");
                tx.execute("INSERT INTO messages VALUES (?1, ?2, ?3, ?4)", rusqlite::params![format!("c{}", i % 200), i.to_string(), i, json]).unwrap();
            }
            tx.commit().unwrap();
            let write = t.elapsed();
            drop(conn);
            let t = Instant::now();
            let conn = rusqlite::Connection::open(&path).unwrap();
            if keyed {
                conn.execute_batch(&key.pragma()).unwrap();
            }
            let mut n = 0;
            for c in 0..200 {
                let mut stmt = conn.prepare_cached("SELECT json FROM messages WHERE chat = ?1 ORDER BY ts DESC LIMIT 40").unwrap();
                n += stmt.query_map([format!("c{c}")], |r| r.get::<_, String>(0)).unwrap().count();
            }
            let read = t.elapsed();
            eprintln!("{}: 100k rows written in {write:?}; startup read of 200 chats x 40 ({n}) in {read:?}", if keyed { "SQLCipher" } else { "plain" });
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn sqlcipher_is_linked() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        let v: String = conn.query_row("PRAGMA cipher_version", [], |r| r.get(0)).unwrap();
        assert!(!v.is_empty());
    }

    #[test]
    fn password_unlocks_and_changes_without_new_data_key() {
        let dir = tempdir("pw");
        create(&dir, "eski parola").unwrap();
        assert!(create(&dir, "x").is_err(), "only once");
        let first = unlock(&dir, "eski parola").unwrap();
        assert!(matches!(unlock(&dir, "yanlış"), Err(Error::WrongPassword)));
        change(&dir, "eski parola", "yeni").unwrap();
        assert!(matches!(unlock(&dir, "eski parola"), Err(Error::WrongPassword)));
        assert_eq!(unlock(&dir, "yeni").unwrap().0, first.0);
        assert!(matches!(change(&dir, "yanlış", "x"), Err(Error::WrongPassword)));
        let text = std::fs::read_to_string(path(&dir)).unwrap();
        assert!(!text.contains(&hex(&first.0)), "the data key is not in the file");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn database_is_encrypted_once_and_unreadable_without_the_key() {
        let dir = tempdir("db");
        let db = dir.join("hafif.db");
        {
            let conn = rusqlite::Connection::open(&db).unwrap();
            conn.pragma_update(None, "journal_mode", "WAL").unwrap();
            conn.execute_batch("CREATE TABLE t (x TEXT); INSERT INTO t VALUES ('gizli mesaj'); PRAGMA user_version = 7;").unwrap();
            // Leave the writes in the WAL, but release Windows file handles.
            conn.set_db_config(rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true).unwrap();
        }
        assert!(dir.join("hafif.db-wal").exists());
        let key = Key(random());
        assert!(encrypt_database(&db, &key).unwrap());
        assert!(!encrypt_database(&db, &key).unwrap(), "already encrypted");
        let raw = std::fs::read(&db).unwrap();
        assert!(!raw.windows(11).any(|w| w == b"gizli mesaj"));
        assert!(!is_plain(&db).unwrap());

        let plain = rusqlite::Connection::open(&db).unwrap();
        assert!(plain.query_row("SELECT count(*) FROM t", [], |r| r.get::<_, i64>(0)).is_err());
        drop(plain);
        let wrong = rusqlite::Connection::open(&db).unwrap();
        wrong.execute_batch(&Key(random()).pragma()).unwrap();
        assert!(wrong.query_row("SELECT count(*) FROM t", [], |r| r.get::<_, i64>(0)).is_err());
        drop(wrong);

        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(&key.pragma()).unwrap();
        let x: String = conn.query_row("SELECT x FROM t", [], |r| r.get(0)).unwrap();
        assert_eq!(x, "gizli mesaj");
        let v: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(v, 7);
        drop(conn);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_crash_between_the_moves_is_picked_up() {
        let dir = tempdir("crash");
        let db = dir.join("session.db");
        rusqlite::Connection::open(&db).unwrap().execute_batch("CREATE TABLE t (x); INSERT INTO t VALUES (1);").unwrap();
        // The plain file was moved aside, the encrypted one not yet in place.
        std::fs::rename(&db, sibling(&db, ".plain")).unwrap();
        std::fs::write(sibling(&db, ".enc"), b"half written").unwrap();
        let key = Key(random());
        assert_eq!(encrypt_databases(&dir, &key).unwrap(), 1);
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(&key.pragma()).unwrap();
        assert_eq!(conn.query_row("SELECT x FROM t", [], |r| r.get::<_, i64>(0)).unwrap(), 1);
        assert!(!sibling(&db, ".plain").exists() && !sibling(&db, ".enc").exists());
        drop(conn);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn search_index_survives_encryption() {
        let dir = tempdir("fts");
        let db = dir.join("hafif.db");
        {
            let conn = rusqlite::Connection::open(&db).unwrap();
            conn.execute_batch(
                "CREATE TABLE messages (x TEXT);
                 CREATE VIRTUAL TABLE messages_fts USING fts5(body, kind, tokenize = 'unicode61 remove_diacritics 2');
                 INSERT INTO messages_fts (rowid, body, kind) VALUES (1, 'pizza soyleriz', '');",
            )
            .unwrap();
        }
        let key = Key(random());
        assert!(encrypt_database(&db, &key).unwrap());
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(&key.pragma()).unwrap();
        let hits: i64 = conn
            .query_row("SELECT count(*) FROM messages_fts WHERE messages_fts MATCH 'pizza'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(hits, 1);
        conn.execute("INSERT INTO messages_fts (rowid, body, kind) VALUES (2, 'yeni mesaj', '')", []).unwrap();
        drop(conn);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn wipe_zeroes_then_deletes() {
        let dir = tempdir("wipe");
        let f = dir.join("x.plain");
        std::fs::write(&f, vec![7u8; 3 << 20]).unwrap();
        wipe(&f).unwrap();
        assert!(!f.exists());
        wipe(&f).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
