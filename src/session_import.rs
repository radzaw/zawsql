//! Imports saved sessions from HeidiSQL (registry or exported settings file), DBeaver (data-sources.json, with the
//! passwords from credentials-config.json) and MySQL Workbench (connections.xml). The parsers are pure; reading the
//! tools' usual locations is separate. Parsed sessions stay on the server (passwords included) until the user picks
//! which to save, so passwords never travel to the browser.

use crate::error::{Error, Result};
use crate::sessions::{SessionProfile, SessionStore};
use crate::util::{self, contains_ignore_case, fold_case};
use crate::xml;
use aes::Aes128;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use cbc::cipher::{BlockModeDecrypt, KeyIvInit, block_padding::Pkcs7};
use indexmap::IndexMap;
use quick_xml::events::Event;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// A session read from another tool: the profile to save, the folder it was in, and what didn't carry over.
#[derive(Debug, Clone, Default)]
pub struct ImportedSession {
    pub profile: SessionProfile,
    pub folder: Option<String>,
    pub notes: Vec<String>,
    /// Why it can't be imported.
    pub skip: Option<String>,
}

impl ImportedSession {
    /// The name to save it under, with its folder.
    pub fn import_name(&self) -> String {
        match &self.folder {
            Some(f) => format!("{f} / {}", self.profile.name),
            None => self.profile.name.clone(),
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct UploadedFile {
    #[serde(default)]
    pub name: String,
    /// Base64.
    #[serde(default)]
    pub data: String,
}

#[derive(Debug, Deserialize)]
pub struct ReadRequest {
    #[serde(default)]
    pub source: String,
    pub location: Option<String>,
    pub files: Option<Vec<UploadedFile>>,
}

#[derive(Debug, Deserialize)]
pub struct SaveItem {
    #[serde(deserialize_with = "util::lenient::number")]
    pub index: i64,
    pub name: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct SaveRequest {
    pub id: String,
    pub items: Vec<SaveItem>,
}

const HEIDI: &str = "heidisql";
const DBEAVER: &str = "dbeaver";
const WORKBENCH: &str = "workbench";

const NO_CERTIFICATES: &str = "SSL certificate files aren't imported.";

/// A port number in a setting.
fn port(s: &str) -> Option<u16> {
    s.trim().parse().ok()
}

// ---- HeidiSQL

/// HeidiSQL's password obfuscation (apphelpers.pas decrypt): two hex digits per character shifted by a salt digit
/// at the end; a trailing "0" after the salt marks the Unicode form with four hex digits per character.
/// Empty when the text isn't such a password.
pub fn heidi_decrypt(s: &str) -> String {
    let decrypt = || {
        let s = s.as_bytes();
        let (s, width, wrap) = match s.strip_suffix(b"0") {
            Some(s) => (s, 4, 65536),
            None => (s, 2, 255),
        };
        let (salt, hex) = s.split_last()?;
        let salt = char::from(*salt).to_digit(10)? as i32;
        let units: Option<Vec<u16>> = hex
            .chunks_exact(width)
            .map(|c| {
                let code = c.iter().try_fold(0, |n, b| Some(n * 16 + char::from(*b).to_digit(16)? as i32))? - salt;
                u16::try_from(if code < 0 { code + wrap } else { code }).ok()
            })
            .collect();
        Some(String::from_utf16_lossy(&units?))
    };
    decrypt().unwrap_or_default()
}

/// HeidiSQL's exported settings (File › Export settings, or portable_settings.txt):
/// `Servers\Folder\Session\Key<|||>type<|||>value` per line.
pub fn parse_heidi_settings(text: &str) -> Vec<ImportedSession> {
    let values = text.lines().filter_map(|line| {
        let mut parts = line.splitn(3, "<|||>");
        let (path, _type, value) = (parts.next()?, parts.next()?, parts.next()?);
        // Line breaks inside values are written as <{{{> (CR) and <}}}> (LF).
        let value = value.replace('\r', "").replace("<{{{>", "\r").replace("<}}}>", "\n").replace("\r\n", "\n");
        Some((path.to_string(), value))
    });
    parse_heidi_values(values)
}

/// Other kinds of servers by HeidiSQL's network type (TNetType); `None` for those that speak MySQL's protocol: TCP/IP,
/// named pipe, SSH tunnel, ProxySQL admin, MySQL on RDS.
fn heidi_other(net_type: i32) -> Option<String> {
    Some(match net_type {
        0 | 1 | 2 | 11 | 16 => return None,
        3..=7 => "Microsoft SQL Server".into(),
        8 | 9 => "PostgreSQL".into(),
        10 | 17 => "SQLite".into(),
        12 | 13 => "Interbase".into(),
        14 | 15 => "Firebird".into(),
        n => format!("network type {n}"),
    })
}

/// `Servers\…\Session\Key` → value pairs (from the settings file or the registry) as sessions.
pub fn parse_heidi_values(values: impl IntoIterator<Item = (String, String)>) -> Vec<ImportedSession> {
    const ROOT: &str = "Servers\\";
    // Session path (case ignored) → its path as written, and its values.
    let mut nodes: IndexMap<String, (String, HashMap<String, String>)> = IndexMap::new();
    for (path, value) in values {
        let Some((_, rest)) = path.split_at_checked(ROOT.len()).filter(|(root, _)| root.eq_ignore_ascii_case(ROOT)) else { continue };
        let Some((node, key)) = rest.rsplit_once('\\') else { continue };
        let (_, keys) = nodes.entry(fold_case(node)).or_insert_with(|| (node.to_string(), HashMap::new()));
        keys.insert(key.to_ascii_lowercase(), value);
    }
    let is_session = |keys: &HashMap<String, String>| keys.contains_key("host") || keys.contains_key("hostname"); // else a folder
    nodes.into_values().filter(|(_, keys)| is_session(keys)).map(|(node, keys)| heidi_session(&node, &keys)).collect()
}

/// `keys`: lower-case names.
fn heidi_session(node: &str, keys: &HashMap<String, String>) -> ImportedSession {
    let text = |key: &str| keys.get(key).filter(|v| !v.is_empty()).cloned();
    let number = |key: &str| text(key).and_then(|v| v.trim().parse::<i32>().ok());
    let (folder, name) = match node.rsplit_once('\\') {
        Some((f, n)) => (Some(f.replace('\\', " / ")), n),
        None => (None, node),
    };
    let mut notes = vec![];
    let mut p = SessionProfile {
        name: name.to_string(),
        host: text("host").or_else(|| text("hostname")).unwrap_or_else(|| "127.0.0.1".into()),
        port: text("port").and_then(|v| port(&v)).unwrap_or(3306),
        user: text("user").unwrap_or_default(),
        ..Default::default()
    };
    let net_type = number("nettype").unwrap_or(0);
    if let Some(other) = heidi_other(net_type) {
        return ImportedSession { profile: p, folder, notes, skip: Some(format!("{other} session")) };
    }
    if net_type == 1 {
        notes.push(format!("Named pipe connections aren't supported; imported as TCP/IP to {}:{}.", p.host, p.port));
        if p.host == "." {
            p.host = "127.0.0.1".into();
        }
    }
    let prompt = number("loginprompt") == Some(1);
    p.password = text("password").map(|s| heidi_decrypt(&s)).filter(|s| !s.is_empty() && !prompt);
    p.save_password = p.password.is_some();
    if prompt {
        notes.push("HeidiSQL asks for the password at login; ZawSQL will too.".into());
    }
    p.compression = number("compressed") == Some(1);
    p.databases = text("databases");
    p.comment = text("comment");
    if number("ssl_active") == Some(1) {
        p.ssl_mode = "Required".into();
        if ["ssl_key", "ssl_cert", "ssl_ca"].iter().any(|k| text(k).is_some()) {
            notes.push(NO_CERTIFICATES.into());
        }
    }
    p.color = text("treebackground").and_then(|c| heidi_color(&c));
    // SSHtunnelActive: 1 on, 0 off, -1 (or missing) = the network type's default (on for SSH tunnel and RDS).
    let tunnel = match number("sshtunnelactive") {
        Some(1) => true,
        None | Some(-1) => matches!(net_type, 2 | 16),
        _ => false,
    };
    if tunnel {
        p.ssh_enabled = true;
        p.ssh_host = text("sshtunnelhost");
        p.ssh_port = text("sshtunnelhostport").and_then(|v| port(&v)).unwrap_or(22);
        p.ssh_user = text("sshtunneluser");
        p.ssh_key_file = text("sshtunnelprivatekey");
        p.ssh_auth = if p.ssh_key_file.is_some() { "key" } else { "password" }.into();
        p.ssh_secret = text("sshtunnelpassword").map(|s| heidi_decrypt(&s)).filter(|s| !s.is_empty());
        if p.ssh_key_file.as_deref().is_some_and(|k| k.to_lowercase().ends_with(".ppk")) {
            notes.push("The SSH key is a PuTTY .ppk file; convert it to OpenSSH format (PuTTYgen › Conversions).".into());
        }
    }
    ImportedSession { profile: p, folder, notes, skip: None }
}

/// A Delphi TColor (0x00BBGGRR; clNone and system colors have high bits set) as #rrggbb.
pub fn heidi_color(value: &str) -> Option<String> {
    let c = value.trim().parse::<u32>().ok().filter(|c| *c <= 0xFFFFFF)?;
    let [r, g, b, _] = c.to_le_bytes();
    Some(format!("#{r:02x}{g:02x}{b:02x}"))
}

/// Where HeidiSQL keeps its settings, as shown to the user.
const REGISTRY: &str = r"HKEY_CURRENT_USER\Software\HeidiSQL";

/// HeidiSQL's sessions in the Windows registry (HKCU\Software\HeidiSQL\Servers).
#[cfg(windows)]
fn read_heidi_registry() -> Vec<(String, String)> {
    use winreg::RegKey;
    use winreg::enums::{HKEY_CURRENT_USER, RegType};
    use winreg::types::FromRegValue;

    fn walk(key: &RegKey, path: &str, values: &mut Vec<(String, String)>) {
        for (name, value) in key.enum_values().flatten() {
            let text = match value.vtype {
                RegType::REG_DWORD => u32::from_reg_value(&value).map(|n| n.cast_signed().to_string()), // -1 is stored as FFFFFFFF
                RegType::REG_QWORD => u64::from_reg_value(&value).map(|n| n.cast_signed().to_string()),
                _ => String::from_reg_value(&value),
            };
            values.push((format!("{path}\\{name}"), text.unwrap_or_default()));
        }
        for name in key.enum_keys().flatten() {
            if let Ok(child) = key.open_subkey(&name) {
                walk(&child, &format!("{path}\\{name}"), values);
            }
        }
    }

    let mut values = vec![];
    if let Ok(root) = RegKey::predef(HKEY_CURRENT_USER).open_subkey(r"Software\HeidiSQL\Servers") {
        walk(&root, "Servers", &mut values);
    }
    values
}

#[cfg(not(windows))]
fn read_heidi_registry() -> Vec<(String, String)> {
    vec![]
}

// ---- DBeaver

/// The fixed key DBeaver encrypts credentials-config.json with (AES-128-CBC, IV in front).
const DBEAVER_KEY: [u8; 16] = [0xba, 0xbb, 0x4a, 0x9f, 0x77, 0x4a, 0xb8, 0x53, 0xc9, 0x6c, 0x2d, 0x65, 0x3d, 0xfe, 0x54, 0x4a];

/// DBeaver's credentials-config.json; `None` when it can't be decrypted.
pub fn dbeaver_credentials(data: &[u8]) -> Option<Value> {
    let (iv, sealed) = data.split_first_chunk::<16>()?;
    let plain = cbc::Decryptor::<Aes128>::new(&DBEAVER_KEY.into(), &(*iv).into()).decrypt_padded_vec::<Pkcs7>(sealed).ok()?;
    serde_json::from_slice(&plain).ok()
}

/// A setting as text; `None` when it is missing or empty.
fn setting(v: &Value, name: &str) -> Option<String> {
    match v.get(name)? {
        Value::String(s) => Some(s.clone()).filter(|s| !s.is_empty()),
        n @ (Value::Number(_) | Value::Bool(_)) => Some(n.to_string()),
        _ => None,
    }
}

fn is_on(v: &Value, name: &str) -> bool {
    setting(v, name).as_deref() == Some("true")
}

/// The product of another DBeaver provider, for the "skipped" reason.
fn dbeaver_product(provider: &str) -> &str {
    match provider.to_lowercase().as_str() {
        "postgresql" => "PostgreSQL",
        "oracle" => "Oracle",
        "sqlserver" | "mssql" => "SQL Server",
        "sqlite" => "SQLite",
        "db2" => "Db2",
        "clickhouse" => "ClickHouse",
        "mongodb" => "MongoDB",
        "redis" => "Redis",
        "snowflake" => "Snowflake",
        "generic" => "JDBC",
        "" => "unknown",
        _ => provider,
    }
}

/// DBeaver's data-sources.json, with the decrypted credentials-config.json when available.
pub fn parse_dbeaver(data_sources: &str, credentials: Option<&Value>) -> Result<Vec<ImportedSession>> {
    let doc: Value = serde_json::from_str(data_sources).map_err(|e| Error::api(format!("The file isn't DBeaver's data-sources.json: {e}")))?;
    let connections = doc.get("connections").and_then(Value::as_object);
    Ok(connections.into_iter().flatten().map(|(id, c)| dbeaver_session(id, c, credentials)).collect())
}

fn dbeaver_session(id: &str, c: &Value, credentials: Option<&Value>) -> ImportedSession {
    // Connection settings live in "configuration"; some files (and the documentation) have them on the connection itself.
    let config = &c["configuration"];
    let get = |name: &str| setting(config, name).or_else(|| setting(c, name));
    let mut notes = vec![];
    let mut p = SessionProfile {
        name: setting(c, "name").unwrap_or_else(|| id.to_string()),
        host: get("host").unwrap_or_default(),
        port: get("port").and_then(|v| port(&v)).unwrap_or(3306),
        user: String::new(),
        ..Default::default()
    };
    let folder = setting(c, "folder").map(|f| f.replace('/', " / "));
    let provider = setting(c, "provider").unwrap_or_default();
    let driver = setting(c, "driver").unwrap_or_default();
    let is_mysql = provider.eq_ignore_ascii_case("mysql")
        || contains_ignore_case(&provider, "maria")
        || contains_ignore_case(&driver, "mysql")
        || contains_ignore_case(&driver, "maria");
    if !is_mysql {
        return ImportedSession { profile: p, folder, notes, skip: Some(format!("{} connection", dbeaver_product(&provider))) };
    }
    static URL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^jdbc:(?:mysql|mariadb)://([^:/?]+)(?::([0-9]+))?").unwrap());
    if p.host.is_empty()
        && let Some(url) = get("url")
        && let Some(m) = URL.captures(&url)
    {
        p.host = m[1].to_string();
        p.port = m.get(2).and_then(|n| port(n.as_str())).unwrap_or(p.port);
    }
    if p.host.is_empty() {
        p.host = "127.0.0.1".into();
    }
    // Credentials: in credentials-config.json since DBeaver 6.1.3, in the configuration before.
    let secret = |of: &str, name: &str| setting(credentials?.get(id)?.get(of)?, name);
    p.user = secret("#connection", "user").or_else(|| get("user")).unwrap_or_default();
    let password = secret("#connection", "password").or_else(|| get("password"));
    let save_password = is_on(c, "save-password");
    if save_password && password.is_none() {
        let missing = match credentials {
            None => "The password is in credentials-config.json, which wasn't read.",
            Some(_) => "No saved password found.",
        };
        notes.push(missing.into());
    }
    p.password = password.filter(|_| save_password);
    p.save_password = p.password.is_some();
    p.production = get("type").as_deref() == Some("prod");
    p.read_only = is_on(c, "read-only");
    p.comment = get("database").map(|db| format!("Default database in DBeaver: {db}"));

    let handlers = if config["handlers"].is_object() { &config["handlers"] } else { &c["handlers"] };
    let ssh = &handlers["ssh_tunnel"];
    if is_on(ssh, "enabled") {
        let props = &ssh["properties"];
        p.ssh_enabled = true;
        p.ssh_host = setting(props, "host");
        p.ssh_port = setting(props, "port").and_then(|v| port(&v)).unwrap_or(22);
        p.ssh_user = secret("network/ssh_tunnel", "user").or_else(|| setting(ssh, "user")).or_else(|| setting(props, "user"));
        let auth = setting(props, "authType").unwrap_or_default();
        p.ssh_auth = if auth == "PUBLIC_KEY" { "key" } else { "password" }.into();
        p.ssh_key_file = setting(props, "keyPath");
        p.ssh_secret = secret("network/ssh_tunnel", "password").or_else(|| setting(ssh, "password"));
        if auth == "AGENT" {
            notes.push("DBeaver uses an SSH agent for this tunnel; choose a key file or password.".into());
        }
    }
    let ssl = &handlers["mysql_ssl"];
    if is_on(ssl, "enabled") {
        p.ssl_mode = if is_on(&ssl["properties"], "ssl.verify.server") { "VerifyCA" } else { "Required" }.into();
        notes.push(NO_CERTIFICATES.into());
    }
    ImportedSession { profile: p, folder, notes, skip: None }
}

// ---- MySQL Workbench

/// An element of a small XML document.
#[derive(Default)]
struct Element {
    name: String,
    attributes: HashMap<String, String>,
    children: Vec<Element>,
    /// All the text inside, that of the children included.
    text: String,
}

impl Element {
    /// Parses a document; its root is the only child of the result.
    fn parse(xml: &str) -> Result<Element, String> {
        let mut reader = quick_xml::Reader::from_str(xml);
        let mut open = vec![Element::default()];
        let mut text = String::new(); // since the last tag
        loop {
            let event = reader.read_event().map_err(|e| e.to_string())?;
            match &event {
                Event::Text(t) => text.push_str(&t.xml10_content()),
                Event::CData(t) => text.push_str(&t.xml10_content()),
                Event::GeneralRef(r) => xml::push_reference(&mut text, r).map_err(|e| e.to_string())?,
                Event::Start(_) | Event::Empty(_) | Event::End(_) | Event::Eof => {
                    if !text.trim().is_empty() {
                        match open.as_mut_slice() {
                            [_, .., e] => e.text.push_str(&text),
                            _ => return Err("Text outside of the root element.".into()),
                        }
                    }
                    text.clear();
                }
                _ => {}
            }
            if let Event::Start(e) | Event::Empty(e) = &event {
                if open.len() > 100 {
                    return Err("Too many nested elements.".into());
                }
                let mut attributes = HashMap::new();
                for a in e.attributes() {
                    let a = a.map_err(|e| e.to_string())?;
                    let value = a.normalized_value(quick_xml::XmlVersion::Implicit1_0).map_err(|e| e.to_string())?;
                    attributes.insert(a.key.as_ref().to_string(), value.into_owned());
                }
                open.push(Element { name: e.name().as_ref().to_string(), attributes, ..Default::default() });
            }
            match event {
                Event::End(_) | Event::Empty(_) => {
                    if let (Some(done), Some(parent)) = (open.pop(), open.last_mut()) {
                        parent.text.push_str(&done.text);
                        parent.children.push(done);
                    }
                }
                Event::Eof => {
                    return match open.pop() {
                        Some(root) if open.is_empty() && root.children.len() == 1 => Ok(root),
                        _ => Err("Unexpected end of file.".into()),
                    };
                }
                _ => {}
            }
        }
    }

    fn attribute(&self, name: &str) -> Option<&str> {
        self.attributes.get(name).map(String::as_str)
    }

    /// The child with the given "key" attribute.
    fn by_key(&self, key: &str) -> Option<&Element> {
        self.children.iter().find(|c| c.attribute("key") == Some(key))
    }

    /// The text of the child with the given "key"; `None` when it is missing or empty.
    fn value(&self, key: &str) -> Option<String> {
        self.by_key(key).map(|c| c.text.clone()).filter(|t| !t.is_empty())
    }

    /// The elements below this one that `wanted` picks, in document order.
    fn find_all<'a>(&'a self, wanted: &impl Fn(&Element) -> bool, found: &mut Vec<&'a Element>) {
        for c in &self.children {
            if wanted(c) {
                found.push(c);
            }
            c.find_all(wanted, found);
        }
    }
}

/// MySQL Workbench's connections.xml (GRT format). Workbench keeps passwords in the system keychain.
pub fn parse_workbench(xml: &str) -> Result<Vec<ImportedSession>> {
    let doc = Element::parse(xml).map_err(|e| Error::api(format!("The file isn't MySQL Workbench's connections.xml: {e}")))?;
    let mut connections = vec![];
    doc.find_all(&|e| e.name == "value" && e.attribute("struct-name") == Some("db.mgmt.Connection"), &mut connections);
    Ok(connections.into_iter().map(workbench_session).collect())
}

fn workbench_session(c: &Element) -> ImportedSession {
    let parameters = c.by_key("parameterValues");
    let get = |key: &str| parameters?.value(key);
    let mut p = SessionProfile {
        name: c.value("name").unwrap_or_else(|| "Workbench connection".into()),
        host: get("hostName").unwrap_or_else(|| "127.0.0.1".into()),
        port: get("port").and_then(|v| port(&v)).unwrap_or(3306),
        user: get("userName").unwrap_or_default(),
        save_password: false,
        ..Default::default()
    };
    let driver = c.value("driver").unwrap_or_default();
    let Some(method) = driver.strip_prefix("com.mysql.rdbms.mysql.driver.native") else {
        let skip = Some(format!("unsupported connection method ({driver})"));
        return ImportedSession { profile: p, skip, ..Default::default() };
    };
    let mut notes = vec!["MySQL Workbench keeps passwords in the system keychain; ZawSQL asks for it when connecting.".to_string()];
    if method.ends_with("_socket") {
        match get("socket").filter(|s| s.starts_with('/')) {
            Some(socket) => p.host = socket,
            None => notes.push("Named pipe connections aren't supported; imported as TCP/IP.".into()),
        }
    }
    p.ssl_mode = match get("useSSL").as_deref().map(str::trim) {
        Some("0") => "None",
        Some("2") => "Required",
        Some("3") => "VerifyCA",
        Some("4") => "VerifyFull",
        _ => "Preferred",
    }
    .into();
    if method.ends_with("_sshtun") {
        let address = get("sshHost").unwrap_or_default();
        let with_port = address.rsplit_once(':').filter(|(h, _)| !h.is_empty()).and_then(|(h, n)| Some((h.to_string(), port(n)?)));
        let (host, ssh_port) = with_port.unwrap_or((address, 22));
        p.ssh_enabled = true;
        p.ssh_host = Some(host);
        p.ssh_port = ssh_port;
        p.ssh_user = get("sshUserName");
        p.ssh_key_file = get("sshKeyFile");
        p.ssh_auth = if p.ssh_key_file.is_some() { "key" } else { "password" }.into();
    }
    p.comment = get("schema").map(|s| format!("Default schema in Workbench: {s}"));
    ImportedSession { profile: p, folder: None, notes, skip: None }
}

// ---- locations on this computer

#[derive(Debug, Serialize)]
pub struct Location {
    pub source: &'static str,
    pub path: String,
    /// How many sessions can be imported.
    pub count: usize,
}

/// Where applications keep their settings on Windows.
fn app_data() -> PathBuf {
    std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_default()
}

/// Folders (".dbeaver") of every DBeaver project in the usual workspaces.
fn dbeaver_folders() -> Vec<PathBuf> {
    let home = util::home_dir().unwrap_or_default();
    let workspaces = if cfg!(windows) {
        vec![app_data().join("DBeaverData").join("workspace6")]
    } else if cfg!(target_os = "macos") {
        vec![home.join("Library/DBeaverData/workspace6")]
    } else {
        vec![
            home.join(".local/share/DBeaverData/workspace6"),
            home.join(".var/app/io.dbeaver.DBeaverCommunity/data/DBeaverData/workspace6"), // Flatpak
            home.join("snap/dbeaver-ce/current/.local/share/DBeaverData/workspace6"),      // Snap
        ]
    };
    let projects = workspaces.iter().filter_map(|w| fs::read_dir(w).ok()).flatten().flatten();
    projects.map(|p| p.path().join(".dbeaver")).filter(|d| d.is_dir()).collect()
}

fn workbench_file() -> PathBuf {
    let home = util::home_dir().unwrap_or_default();
    if cfg!(windows) {
        app_data().join("MySQL").join("Workbench").join("connections.xml")
    } else if cfg!(target_os = "macos") {
        home.join("Library/Application Support/MySQL/Workbench/connections.xml")
    } else {
        home.join(".mysql/workbench/connections.xml")
    }
}

/// Reads a location found on this computer.
fn read_location(source: &str, path: &str) -> Result<Vec<ImportedSession>> {
    let read = |p: &Path| Ok::<_, Error>(text_of(&fs::read(p)?));
    match source {
        HEIDI if path == REGISTRY => Ok(parse_heidi_values(read_heidi_registry())),
        DBEAVER => {
            let dir = Path::new(path);
            let credentials = fs::read(dir.join("credentials-config.json")).ok().and_then(|b| dbeaver_credentials(&b));
            let mut files: Vec<PathBuf> = fs::read_dir(dir)?.flatten().map(|e| e.path()).collect();
            files.retain(|f| {
                let name = f.file_name().unwrap_or_default().to_string_lossy();
                name.starts_with("data-sources") && name.ends_with(".json")
            });
            files.sort();
            let mut sessions = vec![];
            for f in files {
                sessions.extend(parse_dbeaver(&read(&f)?, credentials.as_ref())?);
            }
            Ok(sessions)
        }
        WORKBENCH => parse_workbench(&read(Path::new(path))?),
        _ => Err(Error::api("Unknown import location.")),
    }
}

/// Where HeidiSQL, DBeaver and MySQL Workbench keep their sessions on this computer, with how many there are.
pub fn detect() -> Vec<Location> {
    let mut candidates = vec![];
    if !read_heidi_registry().is_empty() {
        candidates.push((HEIDI, REGISTRY.to_string()));
    }
    candidates.extend(dbeaver_folders().into_iter().map(|d| (DBEAVER, d.to_string_lossy().into_owned())));
    let workbench = workbench_file();
    if workbench.is_file() {
        candidates.push((WORKBENCH, workbench.to_string_lossy().into_owned()));
    }
    // Unreadable ones aren't offered.
    let count = |source: &str, path: &str| Some(read_location(source, path).ok()?.iter().filter(|s| s.skip.is_none()).count());
    candidates.into_iter().filter_map(|(source, path)| Some(Location { source, count: count(source, &path)?, path })).collect()
}

/// A text file's contents without the byte order mark.
fn text_of(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).trim_start_matches('\u{feff}').to_string()
}

/// Uploaded files: HeidiSQL's settings export, DBeaver's data-sources.json (+ credentials-config.json), or connections.xml.
fn read_files(source: &str, files: &[UploadedFile]) -> Result<Vec<ImportedSession>> {
    let bytes = |f: &UploadedFile| {
        let data: String = f.data.split_ascii_whitespace().collect();
        BASE64.decode(data).map_err(|_| Error::api(format!("{} could not be read.", f.name)))
    };
    let text = |f: &UploadedFile| Ok::<_, Error>(text_of(&bytes(f)?));
    let mut sessions = vec![];
    match source {
        HEIDI => {
            for f in files {
                sessions.extend(parse_heidi_settings(&text(f)?));
            }
        }
        DBEAVER => {
            let secrets = files.iter().position(|f| contains_ignore_case(&f.name, "credentials"));
            let credentials = match secrets.and_then(|i| files.get(i)) {
                Some(f) => Some(dbeaver_credentials(&bytes(f)?).ok_or_else(|| Error::api(format!("{} could not be decrypted.", f.name)))?),
                None => None,
            };
            for (_, f) in files.iter().enumerate().filter(|(i, _)| Some(*i) != secrets) {
                sessions.extend(parse_dbeaver(&text(f)?, credentials.as_ref())?);
            }
        }
        WORKBENCH => {
            for f in files {
                sessions.extend(parse_workbench(&text(f)?)?);
            }
        }
        other => return Err(Error::api(format!("Unknown source: {other}"))),
    }
    Ok(sessions)
}

// ---- read → pick → save

/// Sessions that were read and wait for the user's pick.
struct Pending {
    read_at: Instant,
    sessions: Vec<ImportedSession>,
}

fn pending() -> MutexGuard<'static, HashMap<String, Pending>> {
    static PENDING: LazyLock<Mutex<HashMap<String, Pending>>> = LazyLock::new(Mutex::default);
    PENDING.lock().unwrap_or_else(|e| e.into_inner())
}

/// Reads sessions (from a detected location or uploaded files) and keeps them for [`save`]; returns them without secrets.
pub fn read(r: &ReadRequest, store: &SessionStore) -> Result<Value> {
    let sessions = match (&r.location, &r.files) {
        (Some(path), _) => {
            // Only the locations this computer actually has; no arbitrary paths.
            if !detect().iter().any(|l| l.source == r.source && l.path == *path) {
                return Err(Error::api("That location is no longer available."));
            }
            read_location(&r.source, path)?
        }
        (None, Some(files)) if !files.is_empty() => read_files(&r.source, files)?,
        _ => return Err(Error::api("Nothing to read.")),
    };
    let existing = store.list();
    let shown: Vec<Value> = sessions.iter().enumerate().map(|(i, s)| summary(i, s, &existing)).collect();
    let id = util::new_id();
    let mut pending = pending();
    pending.retain(|_, p| p.read_at.elapsed() < Duration::from_secs(30 * 60));
    pending.insert(id.clone(), Pending { read_at: Instant::now(), sessions });
    Ok(json!({ "id": id, "sessions": shown }))
}

/// What the page shows of a session: whether there are passwords, not the passwords.
fn summary(index: usize, s: &ImportedSession, existing: &[SessionProfile]) -> Value {
    let p = &s.profile;
    let ssh_port = if p.ssh_port == 22 { String::new() } else { format!(":{}", p.ssh_port) };
    let ssh = format!("{}@{}{ssh_port}", p.ssh_user.as_deref().unwrap_or_default(), p.ssh_host.as_deref().unwrap_or_default());
    json!({
        "index": index,
        "name": s.import_name(),
        "host": p.host,
        "port": p.port,
        "user": p.user,
        "ssh": p.ssh_enabled.then_some(ssh),
        "hasPassword": p.password.is_some(),
        "hasSshSecret": p.ssh_secret.is_some(),
        "production": p.production,
        "readOnly": p.read_only,
        "color": p.color,
        "sslMode": p.ssl_mode,
        "notes": s.notes,
        "skip": s.skip,
        "exists": existing.iter().find(|e| same_server(e, p)).map(|e| &e.name),
    })
}

fn same_server(a: &SessionProfile, b: &SessionProfile) -> bool {
    let key = |p: &SessionProfile| {
        let ssh_host = p.ssh_host.as_deref().filter(|_| p.ssh_enabled).map(fold_case);
        (fold_case(&p.host), p.port, p.user.clone(), p.ssh_enabled, ssh_host)
    };
    key(a) == key(b)
}

/// Saves the picked sessions (with their passwords, encrypted like any saved session). Names are made unique.
pub fn save(r: &SaveRequest, store: &SessionStore) -> Result<Value> {
    let read = pending().remove(&r.id).ok_or_else(|| Error::api("The import expired; read the sessions again."))?;
    let mut names: HashSet<String> = store.list().iter().map(|s| fold_case(&s.name)).collect();
    let mut saved = vec![];
    for item in &r.items {
        let session = usize::try_from(item.index).ok().and_then(|i| read.sessions.get(i)).filter(|s| s.skip.is_none());
        let Some(session) = session else { continue };
        let name = match item.name.as_deref().unwrap_or_default().trim() {
            "" => session.import_name(),
            n => n.to_string(),
        };
        let mut unique = name.clone();
        let mut n = 2;
        while !names.insert(fold_case(&unique)) {
            unique = format!("{name} ({n})");
            n += 1;
        }
        let mut p = SessionProfile { id: None, name: unique, ..session.profile.clone() };
        // Like ticking "Production server" in the session manager: red unless the tool had a color.
        if p.production && p.color.is_none() {
            p.color = Some("#d13438".into());
        }
        saved.push(store.save(p)?);
    }
    Ok(json!({ "saved": saved }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use cbc::cipher::BlockModeEncrypt;

    const HEIDI_EXPORT: &str = include_str!("testdata/heidisql-settings.txt");
    const DBEAVER_SOURCES: &str = include_str!("testdata/dbeaver-data-sources.json");
    const WORKBENCH_XML: &str = include_str!("testdata/workbench-connections.xml");

    fn names(s: &[ImportedSession]) -> Vec<&str> {
        s.iter().map(|s| s.profile.name.as_str()).collect()
    }

    fn has_note(s: &ImportedSession, text: &str) -> bool {
        s.notes.iter().any(|n| n.contains(text))
    }

    #[test]
    fn heidisql_passwords_are_decoded() {
        for (encrypted, plain) in [
            // ANSI form: two hex digits per character, each shifted by the salt digit at the end ("secret", salt 3).
            ("7668667568773", "secret"),
            // Values above 255 wrap around (þ = 0xFE + 9 → 0x08).
            ("089", "þ"),
            // Unicode form: four hex digits per character, then the salt and a "0" flag ("żx", salt 5).
            ("0181007D50", "żx"),
            ("", ""),
            ("zz", ""),
            ("0", ""),
            ("żż3", ""),
        ] {
            assert_eq!(heidi_decrypt(encrypted), plain, "{encrypted}");
        }
    }

    #[test]
    fn heidisql_colors_are_delphi_tcolor_values() {
        assert_eq!(heidi_color(&0x0080FF.to_string()).as_deref(), Some("#ff8000")); // 0x00BBGGRR
        assert_eq!(heidi_color("536870911"), None); // clNone
        assert_eq!(heidi_color("-16777211"), None); // a system color
    }

    #[test]
    fn heidisql_settings_export() {
        let s = parse_heidi_settings(&HEIDI_EXPORT.replace('\n', "\r\n"));
        assert_eq!(names(&s), ["Local", "Acme prod", "Reporting PG", "Pipe", "Tunnel off"]);

        let local = &s[0].profile;
        assert_eq!(s[0].folder, None);
        assert_eq!((local.host.as_str(), local.port, local.user.as_str()), ("127.0.0.1", 3307, "root"));
        assert_eq!(local.password.as_deref(), Some("secret"));
        assert!(local.save_password && local.compression && !local.ssh_enabled);
        assert_eq!(local.databases.as_deref(), Some("shop;crm"));
        assert_eq!(local.comment.as_deref(), Some("line one\nline two"));
        assert_eq!(local.color.as_deref(), Some("#ff8000"));

        let acme = &s[1].profile;
        assert_eq!((s[1].folder.as_deref(), s[1].import_name().as_str()), (Some("Customers"), "Customers / Acme prod"));
        assert!(!acme.save_password && acme.password.is_none()); // HeidiSQL asks at login
        assert!(acme.ssh_enabled);
        assert_eq!((acme.ssh_host.as_deref(), acme.ssh_port), (Some("bastion.acme.com"), 2222));
        assert_eq!((acme.ssh_user.as_deref(), acme.ssh_auth.as_str()), (Some("deploy"), "key"));
        assert_eq!(acme.ssh_key_file.as_deref(), Some(r"C:\keys\acme.ppk"));
        assert_eq!(acme.ssl_mode, "Required");
        assert!(has_note(&s[1], "PuTTY") && has_note(&s[1], "certificate files"));

        assert_eq!(s[2].skip.as_deref(), Some("PostgreSQL session"));
        assert!(has_note(&s[3], "Named pipe"));
        assert_eq!(s[3].profile.host, "127.0.0.1");
        assert!(!s[4].profile.ssh_enabled); // SSH tunnel network type, tunnel switched off
    }

    /// credentials-config.json as DBeaver writes it: AES-128-CBC with its fixed key, the IV in front.
    fn dbeaver_encrypt(json: &str) -> Vec<u8> {
        let iv = [7u8; 16];
        let sealed = cbc::Encryptor::<Aes128>::new(&DBEAVER_KEY.into(), &iv.into()).encrypt_padded_vec::<Pkcs7>(json.as_bytes());
        [iv.to_vec(), sealed].concat()
    }

    #[test]
    fn dbeaver_data_sources_with_encrypted_credentials() {
        let credentials = dbeaver_credentials(&dbeaver_encrypt(include_str!("testdata/dbeaver-credentials.json"))).unwrap();
        let s = parse_dbeaver(DBEAVER_SOURCES, Some(&credentials)).unwrap();
        assert_eq!(names(&s), ["Shop", "Maria local", "URL only", "PG"]);

        let shop = &s[0].profile;
        assert_eq!(s[0].import_name(), "Prod / Shop");
        assert_eq!((shop.host.as_str(), shop.port, shop.user.as_str()), ("db.shop.com", 3306, "shop_app"));
        assert_eq!(shop.password.as_deref(), Some("s3cret!"));
        assert!(shop.production && shop.ssh_enabled);
        assert_eq!((shop.ssh_host.as_deref(), shop.ssh_port, shop.ssh_user.as_deref()), (Some("jump.shop.com"), 22, Some("ubuntu")));
        assert_eq!((shop.ssh_auth.as_str(), shop.ssh_key_file.as_deref()), ("key", Some("/home/me/.ssh/id_ed25519")));
        assert_eq!(shop.ssh_secret.as_deref(), Some("key-passphrase"));
        assert_eq!(shop.ssl_mode, "VerifyCA");
        assert_eq!(shop.comment.as_deref(), Some("Default database in DBeaver: shop"));

        // Credentials win over the plain ones older versions kept in the configuration.
        let maria = &s[1].profile;
        assert_eq!((maria.user.as_str(), maria.password.as_deref(), maria.read_only), ("maria", Some("m4ria"), true));
        assert_eq!((s[2].profile.host.as_str(), s[2].profile.port, s[2].profile.save_password), ("url.example.com", 3310, false));
        assert_eq!(s[3].skip.as_deref(), Some("PostgreSQL connection"));

        // Without credentials-config.json: users and passwords from the configuration only, with a note.
        let bare = parse_dbeaver(DBEAVER_SOURCES, None).unwrap();
        assert_eq!((bare[0].profile.user.as_str(), bare[0].profile.password.as_deref()), ("", None));
        assert!(has_note(&bare[0], "credentials-config.json"));
        assert_eq!((bare[1].profile.user.as_str(), bare[1].profile.password.as_deref()), ("old", Some("plain-old")));
        assert!(dbeaver_credentials(b"not encrypted at all, just text").is_none());
        assert!(dbeaver_credentials(b"short").is_none());
    }

    #[test]
    fn dbeaver_settings_on_the_connection_itself() {
        // The documentation's example puts host, port and type next to the name.
        let json = r#"{ "connections": { "m": { "provider": "mysql", "driver": "mysql8", "name": "Doc", "host": "h", "port": "3311", "type": "prod", "configuration": {} } } }"#;
        let p = &parse_dbeaver(json, None).unwrap()[0].profile;
        assert_eq!((p.host.as_str(), p.port, p.production), ("h", 3311, true));
        assert!(parse_dbeaver("[1]", None).unwrap().is_empty());
        assert!(parse_dbeaver("not json", None).unwrap_err().to_string().contains("data-sources.json"));
    }

    #[test]
    fn mysql_workbench_connections() {
        let s = parse_workbench(WORKBENCH_XML).unwrap();
        assert_eq!(names(&s), ["Local instance 3306", "AWS via bastion", "Socket"]);
        let local = &s[0].profile;
        assert_eq!((local.host.as_str(), local.port, local.user.as_str(), local.ssl_mode.as_str()), ("127.0.0.1", 3306, "root", "Required"));
        assert!(!local.save_password); // passwords are in the system keychain: asked when connecting
        assert!(has_note(&s[0], "keychain"));
        assert_eq!(local.comment.as_deref(), Some("Default schema in Workbench: sakila"));

        let aws = &s[1].profile;
        assert!(aws.ssh_enabled);
        assert_eq!((aws.ssh_host.as_deref(), aws.ssh_port, aws.ssh_user.as_deref()), (Some("bastion.example.com"), 2200, Some("ec2-user")));
        assert_eq!((aws.ssh_auth.as_str(), aws.ssh_key_file.as_deref(), aws.ssl_mode.as_str()), ("key", Some("~/.ssh/aws.pem"), "Preferred"));
        assert_eq!((s[2].profile.host.as_str(), s[2].profile.ssl_mode.as_str()), ("/var/run/mysqld/mysqld.sock", "None"));
    }

    #[test]
    fn other_xml_files_are_refused_or_empty() {
        let nested = "<a>".repeat(5000);
        for bad in ["", "not xml", "<data>", "<data><value></data>", "<data>&lol;</data>", "<a/><b/>", nested.as_str()] {
            assert!(parse_workbench(bad).unwrap_err().to_string().contains("connections.xml"), "{bad:.20}");
        }
        assert!(parse_workbench("<data/>").unwrap().is_empty());
        let escaped = r#"<d><value struct-name="db.mgmt.Connection"><value key="name">A &amp; &#x17c;</value></value></d>"#;
        assert_eq!(parse_workbench(escaped).unwrap()[0].profile.name, "A & ż");
    }
}
