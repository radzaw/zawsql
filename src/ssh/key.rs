//! Reading private keys: OpenSSH, PEM (also encrypted the old way), PKCS#8 and PuTTY files.

use crate::error::{Error, Result};
use crate::util;
use aes::cipher::block_padding::Pkcs7;
use aes::cipher::{BlockCipherDecrypt, BlockModeDecrypt, KeyInit, KeyIvInit};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use russh::keys::ssh_key::PrivateKey;
use russh::keys::{self, decode_secret_key};
use std::path::PathBuf;

/// Loads a private key from a file path (~ expanded) or from pasted key text.
pub fn load(key: Option<&str>, passphrase: Option<&str>) -> Result<PrivateKey> {
    let key = key.map(str::trim).filter(|k| !k.is_empty()).ok_or_else(|| Error::api("No SSH private key given."))?;
    let unreadable = |e: &dyn std::fmt::Display| Error::Api(format!("Cannot read the SSH private key: {e}"));
    let text = if key.contains("-----BEGIN") || key.starts_with(PUTTY) {
        key.to_string()
    } else {
        let path = match key.strip_prefix('~') {
            Some(rest) => {
                let mut home = util::home_dir().unwrap_or_default().into_os_string();
                home.push(rest);
                PathBuf::from(home)
            }
            None => PathBuf::from(key),
        };
        if !path.is_file() {
            return Err(Error::Api(format!("SSH private key file not found: {}", path.display())));
        }
        let bytes = std::fs::read(&path).map_err(|e| unreadable(&e))?;
        String::from_utf8(bytes).map_err(|_| unreadable(&"it isn't a private key file."))?
    };
    decode(&text, passphrase.filter(|p| !p.is_empty()))
}

const PUTTY: &str = "PuTTY-User-Key-File-";

fn decode(text: &str, passphrase: Option<&str>) -> Result<PrivateKey> {
    let text = if text.starts_with(PUTTY) {
        text.to_string() // covered by a checksum: left as it is
    } else {
        text.lines().map(str::trim).flat_map(|l| [l, "\n"]).collect()
    };
    let legacy = LegacyPem::parse(&text);
    let encrypted = if legacy.is_some() || text.contains("-----BEGIN ENCRYPTED PRIVATE KEY-----") {
        true
    } else if text.starts_with(PUTTY) {
        text.lines().any(|l| l.strip_prefix("Encryption:").is_some_and(|e| e.trim() != "none"))
    } else {
        match decode_secret_key(&text, None) {
            Err(keys::Error::KeyIsEncrypted) => true,
            other => return other.map_err(|e| Error::Api(format!("Cannot read the SSH private key: {}", reason(&e)))),
        }
    };
    let passphrase = match (encrypted, passphrase) {
        (true, None) => return Err(Error::api("The SSH private key is encrypted; enter its passphrase.")),
        (true, given) => given,
        (false, _) => None,
    };
    let key = match legacy {
        Some(pem) => pem.decrypt(passphrase.unwrap_or_default()).and_then(|pem| decode_secret_key(&pem, None).ok()),
        None => decode_secret_key(&text, passphrase).ok(),
    };
    key.ok_or_else(|| Error::api("Cannot read the SSH private key: the passphrase is wrong, or the file is damaged."))
}

fn reason(e: &keys::Error) -> String {
    match e {
        keys::Error::CouldNotReadKey => "Invalid private key file.".into(),
        e => e.to_string(),
    }
}

/// A PEM file encrypted as a whole, with "Proc-Type" and "DEK-Info" headers: what OpenSSL and ssh-keygen used to
/// write for RSA and EC keys.
struct LegacyPem<'a> {
    /// "RSA", "EC".
    kind: &'a str,
    cipher: &'a str,
    iv: Vec<u8>,
    data: Vec<u8>,
}

impl<'a> LegacyPem<'a> {
    /// `None` when the text isn't such a file.
    fn parse(text: &'a str) -> Option<Self> {
        let (_, rest) = text.split_once("-----BEGIN ")?;
        let (kind, rest) = rest.split_once(" PRIVATE KEY-----")?;
        let (body, _) = rest.split_once("-----END ")?;
        let (cipher, iv) = body.lines().find_map(|l| l.strip_prefix("DEK-Info:"))?.trim().split_once(',')?;
        let hex = |i: usize| iv.get(i..i + 2).and_then(|h| u8::from_str_radix(h, 16).ok());
        let iv = (0..iv.len()).step_by(2).map(hex).collect::<Option<_>>()?;
        let data: String = body.lines().filter(|l| !l.contains(':')).collect();
        Some(LegacyPem { kind, cipher, iv, data: BASE64.decode(data).ok()? })
    }

    /// The same key as an unencrypted PEM file.
    fn decrypt(&self, passphrase: &str) -> Option<String> {
        let plain = match self.cipher {
            "AES-128-CBC" => self.cbc::<aes::Aes128>(passphrase, 16),
            "AES-192-CBC" => self.cbc::<aes::Aes192>(passphrase, 24),
            "AES-256-CBC" => self.cbc::<aes::Aes256>(passphrase, 32),
            "DES-EDE3-CBC" => self.cbc::<des::TdesEde3>(passphrase, 24),
            _ => None,
        }?;
        Some(format!("-----BEGIN {0} PRIVATE KEY-----\n{1}\n-----END {0} PRIVATE KEY-----\n", self.kind, BASE64.encode(plain)))
    }

    fn cbc<C: BlockCipherDecrypt + KeyInit>(&self, passphrase: &str, key_len: usize) -> Option<Vec<u8>> {
        // OpenSSL's key derivation: chained MD5 over the passphrase and the first 8 bytes of the IV.
        let salt = self.iv.get(..8)?;
        let mut key: Vec<u8> = Vec::new();
        let mut last: Vec<u8> = Vec::new();
        while key.len() < key_len {
            last = md5::compute([&last, passphrase.as_bytes(), salt].concat()).to_vec();
            key.extend(&last);
        }
        key.truncate(key_len);
        cbc::Decryptor::<C>::new_from_slices(&key, &self.iv).ok()?.decrypt_padded_vec::<Pkcs7>(&self.data).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use russh::keys::HashAlg;

    const ED25519: &str = "SHA256:rwe0QCROXJI7WF9g2I6mjwWpBjIrNLHoTHWhsYhCvtQ";
    const EC: &str = "SHA256:j/Jx+8Nz1i8HUUBnGcgTdwSS325DJHGDK5GQAunKgbg";
    const RSA: &str = "SHA256:xea0kC/mZb49ima6r4sYPIhYQuv9EbIx+7NNXdanHbw";

    fn path(file: &str) -> String {
        format!("{}/src/testdata/ssh/{file}", env!("CARGO_MANIFEST_DIR"))
    }

    fn fingerprint(key: &str, passphrase: Option<&str>) -> Result<String> {
        load(Some(key), passphrase).map(|k| k.public_key().fingerprint(HashAlg::Sha256).to_string())
    }

    #[test]
    fn unencrypted_keys() {
        for (file, expected) in [("ed25519", ED25519), ("ed25519.ppk", ED25519), ("ec.pem", EC), ("ec-pkcs8.pem", EC), ("rsa.pem", RSA)] {
            assert_eq!(fingerprint(&path(file), None).unwrap(), expected, "{file}");
            assert_eq!(fingerprint(&path(file), Some("not needed")).unwrap(), expected, "{file} with a passphrase");
            let text = std::fs::read_to_string(path(file)).unwrap();
            assert_eq!(fingerprint(&format!("\n{text}\n\n"), None).unwrap(), expected, "{file} pasted");
            assert_eq!(fingerprint(&text.replace('\n', "\r\n"), None).unwrap(), expected, "{file} pasted with CRLF");
        }
    }

    #[test]
    fn encrypted_keys() {
        let files = [
            ("ed25519-encrypted.ppk", Some(ED25519)),
            ("ed25519-encrypted-v2.ppk", Some(ED25519)),
            ("openssh-encrypted.pem", None), // a key of its own
            ("ec-aes128.pem", Some(EC)),
            ("ec-aes192.pem", Some(EC)),
            ("ec-aes256.pem", Some(EC)),
            ("ec-des3.pem", Some(EC)),
            ("ec-pkcs8-encrypted.pem", Some(EC)),
            ("rsa-des3.pem", Some(RSA)),
        ];
        for (file, expected) in files {
            let found = fingerprint(&path(file), Some("pass-phrase")).unwrap_or_else(|e| panic!("{file}: {e}"));
            assert!(expected.is_none_or(|e| e == found), "{file}");
            for none in [None, Some("")] {
                let e = fingerprint(&path(file), none).unwrap_err().to_string();
                assert_eq!(e, "The SSH private key is encrypted; enter its passphrase.", "{file}");
            }
            let e = fingerprint(&path(file), Some("wrong")).unwrap_err().to_string();
            assert!(e.contains("the passphrase is wrong"), "{file}: {e}");
        }
    }

    #[test]
    fn what_is_not_a_key() {
        let error = |key: Option<&str>| load(key, None).unwrap_err().to_string();
        assert_eq!(error(None), "No SSH private key given.");
        assert_eq!(error(Some("  ")), "No SSH private key given.");
        assert_eq!(error(Some("/nope/id_ed25519")), "SSH private key file not found: /nope/id_ed25519");
        assert!(error(Some("~/nope/id")).ends_with("nope/id") && !error(Some("~/nope/id")).contains('~'));
        assert_eq!(error(Some(&path("../dotnet-password.txt"))), "Cannot read the SSH private key: Invalid private key file.");
        assert!(error(Some("-----BEGIN OPENSSH PRIVATE KEY-----\nzz\n-----END")).starts_with("Cannot read the SSH private key: "));
        assert!(error(Some("-----BEGIN RSA PRIVATE KEY-----\nDEK-Info: ążź,é\n-----END")).contains("SSH private key"));
    }
}
