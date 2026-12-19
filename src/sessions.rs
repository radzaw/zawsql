//! Saved connection profiles, UI state and the query library, kept in the configuration directory.

use crate::error::{Error, Result};
use crate::util;
use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Key, Nonce};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

/// A saved connection profile, as shown in the session manager.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SessionProfile {
    pub id: Option<String>,
    pub name: String,
    pub host: String,
    #[serde(deserialize_with = "util::lenient::number")]
    pub port: u16,
    pub user: String,
    /// Plain password, only ever sent from the UI to the backend; never written to disk.
    pub password: Option<String>,
    pub save_password: bool,
    /// Optional semicolon separated list of databases to show.
    pub databases: Option<String>,
    pub ssl_mode: String,
    #[serde(deserialize_with = "util::lenient::number")]
    pub connect_timeout: i32,
    pub compression: bool,
    /// Read-only mode: the backend refuses anything that could change data or schema.
    pub read_only: bool,
    /// Session color as #rrggbb, shown in the tree, tab bar and status bar.
    pub color: Option<String>,
    /// Production server: highlighted everywhere and every change must be confirmed.
    pub production: bool,

    // ---- SSH tunnel: when enabled, host/port are the database as seen from the SSH server ----
    pub ssh_enabled: bool,
    pub ssh_host: Option<String>,
    #[serde(deserialize_with = "util::lenient::number")]
    pub ssh_port: u16,
    pub ssh_user: Option<String>,
    /// "password" or "key".
    pub ssh_auth: String,
    /// Private key file path (~ allowed) or pasted key text.
    pub ssh_key_file: Option<String>,
    /// SSH password or key passphrase, only in transit from the UI; stored encrypted in `ssh_secret_enc`.
    pub ssh_secret: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ssh_secret_enc: Option<String>,
    pub has_ssh_secret: bool,
    /// Trusted host key fingerprint ("SHA256:…"), set after the user confirmed it.
    pub ssh_host_key: Option<String>,
    pub comment: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub password_enc: Option<String>,
    pub has_password: bool,
}

impl Default for SessionProfile {
    fn default() -> Self {
        SessionProfile {
            id: None,
            name: "Unnamed".into(),
            host: "127.0.0.1".into(),
            port: 3306,
            user: "root".into(),
            password: None,
            save_password: true,
            databases: None,
            ssl_mode: "Preferred".into(),
            connect_timeout: 15,
            compression: false,
            read_only: false,
            color: None,
            production: false,
            ssh_enabled: false,
            ssh_host: None,
            ssh_port: 22,
            ssh_user: None,
            ssh_auth: "password".into(),
            ssh_key_file: None,
            ssh_secret: None,
            ssh_secret_enc: None,
            has_ssh_secret: false,
            ssh_host_key: None,
            comment: None,
            password_enc: None,
            has_password: false,
        }
    }
}

impl SessionProfile {
    /// A copy for the UI: no secrets, only whether there are some.
    fn sanitized(&self) -> SessionProfile {
        SessionProfile {
            has_password: self.password_enc.is_some(),
            password_enc: None,
            password: None,
            has_ssh_secret: self.ssh_secret_enc.is_some(),
            ssh_secret_enc: None,
            ssh_secret: None,
            ..self.clone()
        }
    }
}

/// Persists session profiles and UI state in the configuration directory.
pub struct SessionStore {
    sessions_file: PathBuf,
    state_file: PathBuf,
    library_file: PathBuf,
    key: Key<Aes256Gcm>,
    sessions: Mutex<Vec<SessionProfile>>,
}

impl SessionStore {
    pub fn open(dir: &Path) -> Result<Self> {
        let key = load_or_create_key(&dir.join("secret.key"))?;
        let sessions_file = dir.join("sessions.json");
        // An unreadable file: start with an empty list.
        let sessions = fs::read(&sessions_file).ok().and_then(|b| serde_json::from_slice(strip_bom(&b)).ok()).unwrap_or_default();
        Ok(SessionStore {
            sessions_file,
            state_file: dir.join("state.json"),
            library_file: dir.join("library.json"),
            key: Key::<Aes256Gcm>::try_from(key.as_slice()).expect("the key has 32 bytes"),
            sessions: Mutex::new(sessions),
        })
    }

    /// Also serializes access to the state and library files.
    fn lock(&self) -> MutexGuard<'_, Vec<SessionProfile>> {
        self.sessions.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn list(&self) -> Vec<SessionProfile> {
        self.lock().iter().map(SessionProfile::sanitized).collect()
    }

    pub fn get(&self, id: &str) -> Option<SessionProfile> {
        self.lock().iter().find(|s| s.id.as_deref() == Some(id)).cloned()
    }

    pub fn get_password(&self, id: &str) -> Option<String> {
        self.unprotect(&self.get(id)?.password_enc?)
    }

    pub fn get_ssh_secret(&self, id: &str) -> Option<String> {
        self.unprotect(&self.get(id)?.ssh_secret_enc?)
    }

    pub fn save(&self, p: SessionProfile) -> Result<SessionProfile> {
        let mut sessions = self.lock();
        let id = p.id.clone().filter(|id| !id.is_empty()).unwrap_or_else(util::new_id);
        let index = sessions.iter().position(|s| s.id.as_deref() == Some(&id));
        let existing = index.map(|i| &sessions[i]);
        let mut stored = p.clone();
        stored.id = Some(id);
        // Only plain #rrggbb colors are stored; the UI puts them into inline styles.
        stored.color = p.color.filter(|c| c.len() == 7 && c.starts_with('#') && c[1..].bytes().all(|b| b.is_ascii_hexdigit()));
        stored.password_enc = match &p.password {
            _ if !p.save_password => None,
            Some(plain) => Some(self.protect(plain)),
            None => existing.and_then(|e| e.password_enc.clone()),
        };
        stored.password = None;
        stored.has_password = false;
        stored.ssh_secret_enc = match p.ssh_secret.as_deref() {
            _ if !p.save_password => None,
            Some("") => None,
            Some(plain) => Some(self.protect(plain)),
            None => existing.and_then(|e| e.ssh_secret_enc.clone()),
        };
        stored.ssh_secret = None;
        stored.has_ssh_secret = false;
        // The trusted host key only changes through set_ssh_host_key (trust / forget), never by omission.
        stored.ssh_host_key = p.ssh_host_key.or_else(|| existing.and_then(|e| e.ssh_host_key.clone()));
        let result = stored.sanitized();
        match index {
            Some(i) => sessions[i] = stored,
            None => sessions.push(stored),
        }
        sessions.sort_by_key(|s| s.name.to_uppercase());
        self.persist(&sessions)?;
        Ok(result)
    }

    /// Stores the SSH host key fingerprint the user confirmed (`None` forgets it).
    pub fn set_ssh_host_key(&self, id: &str, fingerprint: Option<String>) -> Result<()> {
        let mut sessions = self.lock();
        let s = sessions.iter_mut().find(|s| s.id.as_deref() == Some(id)).ok_or_else(|| Error::api("Session not found."))?;
        s.ssh_host_key = fingerprint;
        self.persist(&sessions)
    }

    pub fn delete(&self, id: &str) -> Result<()> {
        let mut sessions = self.lock();
        sessions.retain(|s| s.id.as_deref() != Some(id));
        self.persist(&sessions)
    }

    /// The UI's state document; an empty object when there is none (or it can't be read).
    pub fn load_state(&self) -> Value {
        let _lock = self.lock();
        read_json(&self.state_file).unwrap_or_else(|| json!({}))
    }

    pub fn save_state(&self, state: &Value) -> Result<()> {
        let _lock = self.lock();
        Ok(write_atomic(&self.state_file, &serde_json::to_vec(state)?)?)
    }

    /// The saved queries and snippets library, or `None` when none was saved yet (the UI then seeds default snippets).
    pub fn load_library(&self) -> Option<Value> {
        let _lock = self.lock();
        self.read_library()
    }

    fn read_library(&self) -> Option<Value> {
        // A corrupt file: fall back to the backup.
        [self.library_file.clone(), self.library_backup()].iter().filter_map(|f| read_json(f)).find(is_library)
    }

    fn library_backup(&self) -> PathBuf {
        self.library_file.with_extension("json.bak")
    }

    /// Replaces the library; the previous version is kept as library.json.bak. Each save numbers the library
    /// ("revision"). A document that names the revision it was based on is only saved over that revision: another
    /// window may have saved since, and its changes would be lost ([`Error::LibraryConflict`]).
    /// Returns the new revision.
    pub fn save_library(&self, mut library: Value) -> Result<i64> {
        if !is_library(&library) {
            return Err(Error::api("A library needs \"queries\" and \"snippets\" arrays."));
        }
        let _lock = self.lock();
        let current = self.read_library().and_then(|l| l["revision"].as_i64()).unwrap_or(0);
        let based_on = &library["revision"];
        if !based_on.is_null() && based_on.as_i64() != Some(current) {
            return Err(Error::LibraryConflict);
        }
        library["revision"] = json!(current + 1);
        if self.library_file.exists() {
            fs::copy(&self.library_file, self.library_backup())?;
        }
        write_atomic(&self.library_file, &serde_json::to_vec_pretty(&library)?)?;
        Ok(current + 1)
    }

    fn persist(&self, sessions: &[SessionProfile]) -> Result<()> {
        Ok(write_atomic(&self.sessions_file, &serde_json::to_vec_pretty(sessions)?)?)
    }

    // Saved passwords are encrypted with a random per-user key kept next to the sessions file.
    // This keeps them out of plain sight; it is not a substitute for OS-level account security.
    // Format: base64(nonce (12) | tag (16) | ciphertext), AES-256-GCM.
    fn protect(&self, plain: &str) -> String {
        let nonce = util::random_bytes(12);
        let sealed = Aes256Gcm::new(&self.key)
            .encrypt(&Nonce::try_from(nonce.as_slice()).expect("12 bytes"), plain.as_bytes())
            .expect("AES-GCM takes any text of this size");
        let (ct, tag) = sealed.split_at(sealed.len() - 16);
        BASE64.encode([&nonce, tag, ct].concat())
    }

    fn unprotect(&self, enc: &str) -> Option<String> {
        let all = BASE64.decode(enc).ok().filter(|a| a.len() >= 28)?;
        let sealed = [&all[28..], &all[12..28]].concat();
        let plain = Aes256Gcm::new(&self.key).decrypt(&Nonce::try_from(&all[..12]).ok()?, sealed.as_slice()).ok()?;
        String::from_utf8(plain).ok()
    }
}

fn is_library(v: &Value) -> bool {
    v["queries"].is_array() && v["snippets"].is_array()
}

fn read_json(path: &Path) -> Option<Value> {
    serde_json::from_slice(strip_bom(&fs::read(path).ok()?)).ok()
}

fn strip_bom(b: &[u8]) -> &[u8] {
    b.strip_prefix(b"\xef\xbb\xbf").unwrap_or(b)
}

fn load_or_create_key(path: &Path) -> io::Result<Vec<u8>> {
    match fs::read(path) {
        Ok(k) if k.len() == 32 => return Ok(k),
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let key = util::random_bytes(32);
    write_restricted(path, &key)?;
    Ok(key)
}

fn write_atomic(path: &Path, content: &[u8]) -> io::Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    write_restricted(Path::new(&tmp), content)?;
    fs::rename(&tmp, path)
}

/// Writes a file that is readable by this user only from the start, not just after a chmod.
fn write_restricted(path: &Path, content: &[u8]) -> io::Result<()> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut f = options.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        f.set_permissions(fs::Permissions::from_mode(0o600))?; // an existing file kept its mode
    }
    f.write_all(content)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Dir(PathBuf);
    impl Dir {
        fn new() -> Self {
            let d = std::env::temp_dir().join(format!("zawsql-test-{}", util::new_id()));
            fs::create_dir_all(&d).unwrap();
            Dir(d)
        }
        fn store(&self) -> SessionStore {
            SessionStore::open(&self.0).unwrap()
        }
        fn read(&self, name: &str) -> String {
            fs::read_to_string(self.0.join(name)).unwrap()
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn profile(v: Value) -> SessionProfile {
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn saved_password_is_encrypted_and_never_listed() {
        let d = Dir::new();
        let store = d.store();
        let saved = store.save(profile(json!({"name": "A", "password": "s3cr3t!", "port": "3307"}))).unwrap();
        let id = saved.id.clone().unwrap();
        assert!(saved.password.is_none() && saved.has_password && saved.port == 3307);
        assert_eq!(store.get_password(&id).as_deref(), Some("s3cr3t!"));
        assert!(!d.read("sessions.json").contains("s3cr3t!") && d.read("sessions.json").contains("passwordEnc"));
        assert!(store.list().iter().all(|s| s.password_enc.is_none()));
        assert_eq!(d.store().get_password(&id).as_deref(), Some("s3cr3t!"));
    }

    #[test]
    fn reads_what_the_dotnet_version_saved() {
        // Written by ZawSQL 1.x on .NET with the key 00 01 … 1F: base64(nonce | tag | ciphertext).
        let d = Dir::new();
        let key: Vec<u8> = (0..32).collect();
        fs::write(d.0.join("secret.key"), &key).unwrap();
        let enc = include_str!("testdata/dotnet-password.txt").trim();
        fs::write(
            d.0.join("sessions.json"),
            json!([{"id": "x", "name": "Old", "host": "h", "port": 3306, "passwordEnc": enc, "unknownField": 1}]).to_string(),
        )
        .unwrap();
        assert_eq!(d.store().get_password("x").as_deref(), Some("zażółć pass"));
    }

    #[test]
    fn password_is_kept_when_not_retyped_and_dropped_when_not_saved() {
        let d = Dir::new();
        let store = d.store();
        let mut s = store.save(profile(json!({"password": "pw"}))).unwrap();
        s.name = "renamed".into();
        let id = s.id.clone().unwrap();
        store.save(s.clone()).unwrap();
        assert_eq!(store.get_password(&id).as_deref(), Some("pw"));
        s.save_password = false;
        store.save(s).unwrap();
        assert_eq!(store.get_password(&id), None);
    }

    #[test]
    fn ssh_secret_is_encrypted_and_host_key_only_changes_explicitly() {
        let d = Dir::new();
        let store = d.store();
        let s = store.save(profile(json!({"sshEnabled": true, "sshSecret": "ssh-pw!"}))).unwrap();
        let id = s.id.clone().unwrap();
        assert!(s.has_ssh_secret && s.ssh_secret.is_none());
        assert_eq!(store.get_ssh_secret(&id).as_deref(), Some("ssh-pw!"));
        assert!(!d.read("sessions.json").contains("ssh-pw!"));
        store.set_ssh_host_key(&id, Some("SHA256:abc".into())).unwrap();
        store.save(s.clone()).unwrap();
        assert_eq!(store.get_ssh_secret(&id).as_deref(), Some("ssh-pw!"));
        assert_eq!(store.get(&id).unwrap().ssh_host_key.as_deref(), Some("SHA256:abc"));
        store.set_ssh_host_key(&id, None).unwrap();
        assert_eq!(store.get(&id).unwrap().ssh_host_key, None);
        store.save(SessionProfile { ssh_secret: Some(String::new()), ..s }).unwrap();
        assert_eq!(store.get_ssh_secret(&id), None);
    }

    #[test]
    fn only_plain_hex_colors_are_stored() {
        let d = Dir::new();
        let store = d.store();
        for (color, stored) in [("#d13438", true), ("red", false), ("#fff", false), ("#123456;background:url(x)", false), ("#é2345", false)] {
            let s = store.save(profile(json!({"color": color}))).unwrap();
            assert_eq!(s.color.is_some(), stored, "{color}");
        }
    }

    #[test]
    fn delete_removes_session_and_state_roundtrips() {
        let d = Dir::new();
        let store = d.store();
        let s = store.save(SessionProfile::default()).unwrap();
        store.delete(&s.id.unwrap()).unwrap();
        assert!(store.list().is_empty());
        assert_eq!(store.load_state(), json!({}));
        store.save_state(&json!({"prefs": {"theme": "dark"}})).unwrap();
        assert_eq!(store.load_state()["prefs"]["theme"], "dark");
    }

    #[test]
    fn library_keeps_a_backup_and_falls_back_to_it_when_the_file_is_corrupt() {
        let d = Dir::new();
        let store = d.store();
        assert!(store.load_library().is_none());
        let lib = |name: &str| json!({"queries": [{"name": name}], "snippets": []});
        assert_eq!(store.save_library(lib("v1")).unwrap(), 1);
        assert_eq!(store.save_library(lib("v2")).unwrap(), 2);
        assert_eq!(store.load_library().unwrap()["queries"][0]["name"], "v2");
        fs::write(d.0.join("library.json"), "{broken").unwrap();
        assert_eq!(d.store().load_library().unwrap()["queries"][0]["name"], "v1");
        assert!(store.save_library(json!({"queries": []})).unwrap_err().to_string().contains("queries"));
        assert!(store.save_library(json!([1])).is_err());
    }

    #[test]
    fn library_saves_based_on_an_older_revision_are_refused() {
        let d = Dir::new();
        let store = d.store();
        let lib = |rev: i64| json!({"revision": rev, "queries": [], "snippets": []});
        assert_eq!(store.save_library(lib(0)).unwrap(), 1);
        assert_eq!(store.save_library(lib(1)).unwrap(), 2);
        assert!(matches!(store.save_library(lib(1)), Err(Error::LibraryConflict)));
        assert_eq!(store.load_library().unwrap()["revision"], 2);
    }
}
