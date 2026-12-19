use std::fmt;

pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Everything a request can fail with. Reported in the response envelope (see `api::run`), never as an HTTP error.
#[derive(Debug, Clone)]
pub enum Error {
    /// A message for the user.
    Api(String),
    /// The database server (or the connection to it) reported an error. `code` is the server's error number;
    /// 0 for protocol errors, 1042 when the server can't be reached, -1 for a command timeout.
    Db { code: i32, message: String },
    /// The SSH server's host key is not trusted yet; the UI asks the user to confirm the fingerprint.
    SshHostKeyUnknown { host: String, port: u16, fingerprint: String },
    /// The library was saved (by another window) since this copy of it was loaded.
    LibraryConflict,
    /// The request was cancelled (the page went away).
    Cancelled,
}

impl Error {
    pub fn api(message: impl Into<String>) -> Self {
        Error::Api(message.into())
    }

    /// The server's error number, for database errors.
    pub fn db_code(&self) -> Option<i32> {
        match self {
            Error::Db { code, .. } => Some(*code),
            _ => None,
        }
    }

    pub fn is_db(&self) -> bool {
        matches!(self, Error::Db { .. })
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Api(m) | Error::Db { message: m, .. } => f.write_str(m),
            Error::SshHostKeyUnknown { host, port, .. } => write!(f, "The authenticity of SSH host {host}:{port} can't be established."),
            Error::LibraryConflict => f.write_str("The library was changed in another window."),
            Error::Cancelled => f.write_str("The operation was cancelled."),
        }
    }
}

impl std::error::Error for Error {}

impl From<mysql_async::Error> for Error {
    fn from(e: mysql_async::Error) -> Self {
        match e {
            mysql_async::Error::Server(s) => Error::Db { code: s.code as i32, message: s.message },
            other => Error::Db { code: 0, message: plain_message(&other.to_string()) },
        }
    }
}

/// The driver wraps messages of lower layers: "Input/output error: Input/output error: Driver error: `…'".
fn plain_message(message: &str) -> String {
    let mut m = message;
    while let Some(rest) = m.strip_prefix("Input/output error: ").or_else(|| m.strip_prefix("Driver error: ")) {
        m = rest;
    }
    let m = m.trim_start_matches('`').trim_end_matches('.').trim_end_matches('\'').trim_end_matches('.');
    match m {
        "connection closed" | "Connection to the server is closed" => "The connection to the server was lost.".into(),
        m => m.into(),
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Api(e.to_string())
    }
}

impl From<serde_json::Error> for Error {
    fn from(e: serde_json::Error) -> Self {
        Error::Api(e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn driver_messages_lose_their_wrapping() {
        let lost = "The connection to the server was lost.";
        for (message, expected) in [
            ("Input/output error: Input/output error: connection closed", lost),
            ("Input/output error: Input/output error: Driver error: `Connection to the server is closed.'", lost),
            ("Input/output error: Connection reset by peer (os error 104)", "Connection reset by peer (os error 104)"),
            ("Driver error: `Packet too large.'", "Packet too large"),
        ] {
            assert_eq!(plain_message(message), expected);
        }
    }
}
