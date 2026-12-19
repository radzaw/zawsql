//! SSH tunnels to database servers that aren't reachable directly.

mod key;

use crate::error::{Error, Result};
use crate::sessions::SessionProfile;
use crate::sqllog::SqlLog;
use crate::util;
use base64::Engine;
use base64::engine::general_purpose::STANDARD_NO_PAD;
use russh::client::{self, AuthResult, GexParams, Handle, KeyboardInteractiveAuthResponse};
use russh::keys::PublicKeyOrCertificate;
use russh::keys::ssh_key::public::PublicKey;
use russh::keys::{Algorithm, EcdsaCurve, HashAlg, PrivateKey, PrivateKeyWithHashAlg};
use russh::{Disconnect, MethodKind, MethodSet, Preferred, cipher, kex, mac};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::{CancellationToken, DropGuard};

const KEEP_ALIVE: Duration = Duration::from_secs(30);

type Client = Handle<HostKeyCheck>;

/// An SSH connection forwarding a local loopback port to the database server (as seen from the SSH host).
/// The host key must match the fingerprint stored in the session; unknown keys are never accepted silently.
pub struct SshTunnel {
    profile: SessionProfile,
    secret: Option<String>,
    port: u16,
    /// The connection that new local connections go through.
    client: Arc<Mutex<Arc<Client>>>,
    /// Held while reconnecting, so that requests arriving together do it once.
    reconnecting: tokio::sync::Mutex<()>,
    stop: CancellationToken,
    _stop_when_dropped: DropGuard,
}

impl SshTunnel {
    pub async fn open(p: &SessionProfile, secret: Option<&str>, log: &SqlLog) -> Result<SshTunnel> {
        log.add(format!(
            "/* Opening SSH tunnel via {}@{}:{} to {}:{} ... */",
            p.ssh_user.as_deref().unwrap_or_default(),
            p.ssh_host.as_deref().unwrap_or_default(),
            p.ssh_port,
            p.host,
            p.port
        ));
        let client = Arc::new(Mutex::new(Arc::new(connect(p, secret).await?)));
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let port = listener.local_addr()?.port();
        let stop = CancellationToken::new();
        tokio::spawn(accept(listener, client.clone(), p.host.clone(), p.port, stop.clone()));
        log.add(format!("/* SSH tunnel ready on 127.0.0.1:{port} */"));
        Ok(SshTunnel {
            profile: p.clone(),
            secret: secret.map(str::to_string),
            port,
            client,
            reconnecting: tokio::sync::Mutex::default(),
            _stop_when_dropped: stop.clone().drop_guard(),
            stop,
        })
    }

    /// The local loopback port connections go to; stays the same when the tunnel is re-established.
    pub fn local_port(&self) -> u16 {
        self.port
    }

    /// Re-establishes a dropped tunnel. The local port stays open all the time, so existing connection options keep
    /// working and no other program can take the port (it would be sent the database password).
    pub async fn ensure_connected(&self, log: &SqlLog) -> Result<()> {
        if !current(&self.client).is_closed() {
            return Ok(());
        }
        let _turn = self.reconnecting.lock().await;
        if !current(&self.client).is_closed() {
            return Ok(());
        }
        if self.stop.is_cancelled() {
            return Err(Error::api("The SSH tunnel was closed."));
        }
        log.add("/* SSH tunnel lost, reconnecting ... */");
        let client = connect(&self.profile, self.secret.as_deref()).await?;
        *self.client.lock().unwrap_or_else(PoisonError::into_inner) = Arc::new(client);
        log.add(format!("/* SSH tunnel re-established on 127.0.0.1:{} */", self.port));
        Ok(())
    }

    /// Ends the tunnel and every connection through it; so does dropping it.
    pub async fn close(&self) {
        self.stop.cancel();
        disconnect(&current(&self.client)).await;
    }
}

fn current(client: &Mutex<Arc<Client>>) -> Arc<Client> {
    client.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

async fn disconnect(client: &Client) {
    let bye = client.disconnect(Disconnect::ByApplication, "", "");
    let _ = tokio::time::timeout(Duration::from_secs(1), bye).await;
}

/// Forwards the connections to the local port until the tunnel is closed.
async fn accept(listener: TcpListener, client: Arc<Mutex<Arc<Client>>>, host: String, port: u16, stop: CancellationToken) {
    while let Some(accepted) = stop.run_until_cancelled(listener.accept()).await {
        match accepted {
            Ok((socket, peer)) => {
                let (client, host, stop) = (current(&client), host.clone(), stop.clone());
                tokio::spawn(async move { stop.run_until_cancelled(forward(&client, socket, peer.port(), &host, port)).await });
            }
            // Out of file handles, for example: don't spin.
            Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }
    disconnect(&current(&client)).await;
}

/// Carries one connection to the database server, until both sides have ended their half.
async fn forward(client: &Client, mut socket: TcpStream, from_port: u16, host: &str, port: u16) {
    let _ = socket.set_nodelay(true);
    match client.channel_open_direct_tcpip(host, port.into(), "127.0.0.1", from_port.into()).await {
        Ok(channel) => {
            // An error ends the connection; whoever uses it sees that.
            let _ = tokio::io::copy_bidirectional(&mut socket, &mut channel.into_stream()).await;
        }
        Err(e) if client.is_closed() => util::warn(format_args!("SSH tunnel lost: {e}")),
        Err(e) => util::warn(format_args!("The SSH server can't connect to {host}:{port}: {e}")),
    }
}

async fn connect(p: &SessionProfile, secret: Option<&str>) -> Result<Client> {
    let given = |v: &Option<String>| v.as_deref().map(str::trim).filter(|v| !v.is_empty()).map(str::to_string);
    let host = given(&p.ssh_host).ok_or_else(|| Error::api("SSH host is missing."))?;
    let user = given(&p.ssh_user).ok_or_else(|| Error::api("SSH user is missing."))?;
    let auth = if p.ssh_auth == "key" {
        Auth::Key(Arc::new(key::load(p.ssh_key_file.as_deref(), secret)?))
    } else {
        Auth::Password(secret.unwrap_or_default())
    };
    let (shown_user, shown_host) = (p.ssh_user.as_deref().unwrap_or_default(), p.ssh_host.as_deref().unwrap_or_default());
    let failed = |reason: String| Error::Api(format!("SSH connection to {shown_host}:{} failed: {reason}", p.ssh_port));

    // Per step: connecting, the handshake, each login attempt.
    let seconds = p.connect_timeout.clamp(1, 600) as u64;
    let limit = Duration::from_secs(seconds);
    let late = || failed(format!("no answer within {seconds} second{}.", util::plural(seconds)));

    let socket = tokio::time::timeout(limit, TcpStream::connect((host.as_str(), p.ssh_port)));
    let socket = socket.await.map_err(|_| late())?.map_err(|e| failed(e.to_string()))?;
    let _ = socket.set_nodelay(true);

    let received = Arc::new(Mutex::new(None));
    let check = HostKeyCheck { trusted: p.ssh_host_key.clone(), received: received.clone() };
    let handshake = tokio::time::timeout(limit, client::connect_stream(Arc::new(config()), socket, check)).await;
    let received = received.lock().unwrap_or_else(PoisonError::into_inner).take();
    let mut client = match (handshake, received) {
        (Ok(Ok(client)), _) => client,
        (_, Some(key)) if p.ssh_host_key.as_ref() != Some(&key) => return Err(untrusted(p, key)),
        (Ok(Err(e)), _) => return Err(failed(e.to_string())),
        (Err(_), _) => return Err(late()),
    };
    let outcome = log_in(&mut client, &user, &auth, limit).await;
    if outcome.is_err() {
        disconnect(&client).await;
    }
    match outcome {
        Ok(()) => Ok(client),
        Err(LoginError::Refused(reason)) => Err(Error::Api(format!("SSH authentication failed for {shown_user}@{shown_host}: {reason}"))),
        Err(LoginError::Failed(e)) => Err(failed(e.to_string())),
        Err(LoginError::Late) => Err(late()),
    }
}

/// The error for a host key that isn't the trusted one.
fn untrusted(p: &SessionProfile, received: String) -> Error {
    let host = p.ssh_host.clone().unwrap_or_default();
    match &p.ssh_host_key {
        None => Error::SshHostKeyUnknown { host, port: p.ssh_port, fingerprint: received },
        Some(expected) => Error::Api(format!(
            "WARNING: the SSH host key of {host}:{} has CHANGED.\n\nExpected: {expected}\nReceived: {received}\n\n\
             Someone could be intercepting the connection (man-in-the-middle), or the server was reinstalled. \
             If you are sure the new key is legitimate, remove the stored host key in the session manager and connect again.",
            p.ssh_port
        )),
    }
}

/// Accepts the trusted host key only, and notes the one the server has. It is asked before anything but the key
/// exchange happens, so no user name, password or signature gets to a server that isn't trusted.
struct HostKeyCheck {
    trusted: Option<String>,
    received: Arc<Mutex<Option<String>>>,
}

impl client::Handler for HostKeyCheck {
    type Error = russh::Error;

    async fn check_server_key(&mut self, key: &PublicKeyOrCertificate) -> Result<bool, russh::Error> {
        let fingerprint = fingerprint(key)?;
        let trusted = self.trusted.as_ref() == Some(&fingerprint);
        *self.received.lock().unwrap_or_else(PoisonError::into_inner) = Some(fingerprint);
        Ok(trusted)
    }
}

/// "SHA256:…" as OpenSSH shows it. A host certificate counts as a whole.
fn fingerprint(key: &PublicKeyOrCertificate) -> Result<String, russh::Error> {
    let blob = match key {
        PublicKeyOrCertificate::PublicKey { key, .. } => PublicKey::to_bytes(key)?,
        PublicKeyOrCertificate::Certificate(c) => c.to_bytes()?,
    };
    Ok(format!("SHA256:{}", STANDARD_NO_PAD.encode(Sha256::digest(&blob))))
}

/// The order of host key types decides which of its keys a server presents. Never change it: the fingerprints in
/// saved sessions are of the key chosen in this order, and another one would look like an attack.
const HOST_KEYS: &[Algorithm] = &[
    Algorithm::Ed25519,
    Algorithm::Ecdsa { curve: EcdsaCurve::NistP256 },
    Algorithm::Ecdsa { curve: EcdsaCurve::NistP384 },
    Algorithm::Ecdsa { curve: EcdsaCurve::NistP521 },
    Algorithm::Rsa { hash: Some(HashAlg::Sha512) },
    Algorithm::Rsa { hash: Some(HashAlg::Sha256) },
    Algorithm::Rsa { hash: None },
];

/// The library's preferences, followed by what only old servers need.
fn config() -> client::Config {
    let with = |names: &[kex::Name], old: &[kex::Name]| Cow::Owned([names, old].concat());
    let preferred = Preferred {
        key: Cow::Borrowed(HOST_KEYS),
        host_key_certificates: Cow::Borrowed(HOST_KEYS), // go before the plain keys
        kex: with(
            &Preferred::DEFAULT.kex,
            &[kex::ECDH_SHA2_NISTP256, kex::ECDH_SHA2_NISTP384, kex::ECDH_SHA2_NISTP521, kex::DH_GEX_SHA1, kex::DH_G14_SHA1, kex::DH_G1_SHA1],
        ),
        cipher: Cow::Owned(
            [
                &Preferred::DEFAULT.cipher[..],
                &[cipher::AES_128_GCM, cipher::AES_256_CBC, cipher::AES_192_CBC, cipher::AES_128_CBC, cipher::TRIPLE_DES_CBC],
            ]
            .concat(),
        ),
        mac: Cow::Owned([&Preferred::DEFAULT.mac[..], &[mac::HMAC_SHA1_ETM, mac::HMAC_SHA1]].concat()),
        ..Preferred::DEFAULT
    };
    client::Config {
        preferred,
        keepalive_interval: Some(KEEP_ALIVE),
        // Servers without larger groups are still usable.
        gex: GexParams::new(2048, 3072, 8192).unwrap_or_default(),
        // All connections share the SSH connection: one that isn't read for a while should not hold up the others.
        channel_buffer_size: 1024,
        ..Default::default()
    }
}

enum Auth<'a> {
    Password(&'a str),
    Key(Arc<PrivateKey>),
}

enum LoginError {
    /// The server doesn't let the user in.
    Refused(String),
    Failed(russh::Error),
    Late,
}

impl From<russh::Error> for LoginError {
    fn from(e: russh::Error) -> Self {
        LoginError::Failed(e)
    }
}

async fn log_in(client: &mut Client, user: &str, auth: &Auth<'_>, limit: Duration) -> Result<(), LoginError> {
    // Some servers only offer keyboard-interactive for passwords, or ask for it on top.
    let mut methods = match auth {
        Auth::Password(_) => vec![MethodKind::Password, MethodKind::KeyboardInteractive],
        Auth::Key(_) => vec![MethodKind::PublicKey],
    };
    // Tells which methods the server offers.
    let mut answer = within(limit, client.authenticate_none(user)).await?;
    let mut denied = None;
    loop {
        let offered = match answer {
            AuthResult::Success => return Ok(()),
            AuthResult::Failure { remaining_methods, .. } => remaining_methods,
        };
        let Some(next) = methods.iter().position(|m| offered.contains(m)) else {
            return Err(match denied {
                Some(method) => LoginError::Refused(format!("Permission denied ({method}).")),
                None if client.is_closed() => LoginError::Failed(russh::Error::HUP),
                None => LoginError::Refused(format!("No suitable authentication method found to complete authentication ({}).", names(&offered))),
            });
        };
        let method = methods.remove(next);
        answer = match auth {
            Auth::Key(key) => with_key(client, user, key, limit).await?,
            Auth::Password(password) if method == MethodKind::Password => within(limit, client.authenticate_password(user, *password)).await?,
            Auth::Password(password) => answer_prompts(client, user, password, limit).await?,
        };
        if let AuthResult::Failure { partial_success: false, .. } = answer {
            denied = Some(<&str>::from(&method));
        }
    }
}

fn names(methods: &MethodSet) -> String {
    methods.iter().map(<&str>::from).collect::<Vec<_>>().join(",")
}

async fn within<T>(limit: Duration, step: impl Future<Output = Result<T, russh::Error>>) -> Result<T, LoginError> {
    Ok(tokio::time::timeout(limit, step).await.map_err(|_| LoginError::Late)??)
}

async fn with_key(client: &mut Client, user: &str, key: &Arc<PrivateKey>, limit: Duration) -> Result<AuthResult, LoginError> {
    // RSA keys sign with the best hash the server accepts; one that doesn't tell is tried with each.
    let hashes = if !key.algorithm().is_rsa() {
        vec![None]
    } else if let Some(best) = within(limit, client.best_supported_rsa_hash()).await? {
        vec![best]
    } else {
        vec![Some(HashAlg::Sha512), Some(HashAlg::Sha256), None]
    };
    let mut answer = AuthResult::Failure { remaining_methods: MethodSet::empty(), partial_success: false };
    for hash in hashes {
        answer = within(limit, client.authenticate_publickey(user, PrivateKeyWithHashAlg::new(key.clone(), hash))).await?;
        if !matches!(answer, AuthResult::Failure { partial_success: false, .. }) || client.is_closed() {
            break;
        }
    }
    Ok(answer)
}

/// Keyboard-interactive: every question is taken to be about the password.
async fn answer_prompts(client: &mut Client, user: &str, password: &str, limit: Duration) -> Result<AuthResult, LoginError> {
    let mut reply = within(limit, client.authenticate_keyboard_interactive_start(user, None)).await?;
    loop {
        match reply {
            KeyboardInteractiveAuthResponse::Success => return Ok(AuthResult::Success),
            KeyboardInteractiveAuthResponse::Failure { remaining_methods, partial_success } => {
                return Ok(AuthResult::Failure { remaining_methods, partial_success });
            }
            KeyboardInteractiveAuthResponse::InfoRequest { prompts, .. } => {
                let answers = vec![password.to_string(); prompts.len()];
                reply = within(limit, client.authenticate_keyboard_interactive_respond(answers)).await?;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprints_look_like_those_of_openssh() {
        let key = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8g";
        let key = PublicKey::from_openssh(key).unwrap();
        let expected = key.fingerprint(HashAlg::Sha256).to_string();
        assert_eq!(fingerprint(&PublicKeyOrCertificate::from(key)).unwrap(), expected);
        assert!(expected.starts_with("SHA256:") && !expected.ends_with('='));
    }

    #[test]
    fn host_key_order() {
        let names: Vec<_> = config().preferred.key.iter().map(|a| a.to_string()).collect();
        assert_eq!(
            names,
            ["ssh-ed25519", "ecdsa-sha2-nistp256", "ecdsa-sha2-nistp384", "ecdsa-sha2-nistp521", "rsa-sha2-512", "rsa-sha2-256", "ssh-rsa"]
        );
    }
}
