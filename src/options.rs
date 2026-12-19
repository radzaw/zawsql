use crate::util;
use std::path::PathBuf;

pub const HELP_TEXT: &str = "\
ZawSQL - MySQL / MariaDB client

Usage: ZawSQL [options]
  --port <n>        Listen on this local port (default: a random free port)
  --no-browser      Don't open a window; print the URL instead (implies --keep-alive)
  --use-browser     Use a browser app window instead of the native window
  --keep-alive      Keep running after the last browser window is closed
  --browser <path>  Chromium-based browser for the app window (implies --use-browser)
  --config <dir>    Configuration directory (saved sessions, UI state)
  --token <value>   Use a fixed API token instead of a random one (for automation and tests;
                    letters, digits, '-' and '_', at least 16 characters)
  -h, --help        Show this help";

/// Carries the token to the process an update starts. The environment, unlike the command line, isn't readable
/// by other users of the machine.
pub const TOKEN_VARIABLE: &str = "ZAWSQL_TOKEN";

#[derive(Debug, Clone)]
pub struct AppOptions {
    pub port: u16,
    pub no_browser: bool,
    pub keep_alive: bool,
    /// Open the UI in a browser app window instead of the native window.
    pub use_browser: bool,
    pub show_help: bool,
    /// Restarted after an update: wait for the port, and don't open a browser window (the existing one reloads).
    /// A native window closed with the previous process, so that one is opened again.
    pub attach: bool,
    pub browser: Option<String>,
    pub config_dir: PathBuf,
    pub token: String,
}

impl AppOptions {
    /// Parses the process's command line. Must run before any thread is started (it clears an environment variable).
    pub fn from_env() -> Result<Self, String> {
        let inherited = std::env::var(TOKEN_VARIABLE).ok();
        if inherited.is_some() {
            // Not passed on to the processes this one starts (the browser).
            // SAFETY: called first thing in main, while the process is single-threaded.
            unsafe { std::env::remove_var(TOKEN_VARIABLE) };
        }
        let args: Vec<String> = std::env::args().skip(1).collect();
        Self::parse(&args, inherited.as_deref())
    }

    /// Parses a command line; `inherited_token` is the token from the previous version.
    pub fn parse<S: AsRef<str>>(args: &[S], inherited_token: Option<&str>) -> Result<Self, String> {
        let mut o = AppOptions {
            port: 0,
            no_browser: false,
            keep_alive: false,
            use_browser: false,
            show_help: false,
            attach: false,
            browser: None,
            config_dir: default_config_dir(),
            token: util::hex_lower(&util::random_bytes(20)),
        };
        if let Some(t) = inherited_token.filter(|t| !t.is_empty()) {
            o.token = valid_token(t, TOKEN_VARIABLE)?;
        }
        let mut it = args.iter().map(AsRef::as_ref);
        while let Some(arg) = it.next() {
            let mut next = || it.next().ok_or_else(|| format!("Missing value for {arg}"));
            match arg {
                "--port" => {
                    let v = next()?;
                    o.port = v.parse().map_err(|_| format!("Invalid port: {v}"))?;
                }
                "--no-browser" => (o.no_browser, o.keep_alive) = (true, true),
                "--keep-alive" => o.keep_alive = true,
                "--attach" => o.attach = true,
                "--browser" => (o.browser, o.use_browser) = (Some(next()?.to_string()), true),
                "--use-browser" => o.use_browser = true,
                "--config" => {
                    let v = next()?;
                    o.config_dir = std::path::absolute(v).map_err(|e| format!("Invalid configuration directory {v}: {e}"))?;
                }
                "--token" => o.token = valid_token(next()?, "--token")?,
                "-h" | "--help" | "/?" => o.show_help = true,
                _ => {}
            }
        }
        Ok(o)
    }
}

fn valid_token(token: &str, source: &str) -> Result<String, String> {
    if token.len() >= 16 && token.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
        Ok(token.to_string())
    } else {
        Err(format!("{source} must be at least 16 characters of letters, digits, '-' or '_'."))
    }
}

fn default_config_dir() -> PathBuf {
    let home = util::home_dir().unwrap_or_default();
    let env = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    let base = if cfg!(target_os = "macos") {
        let base = home.join("Library").join("Application Support");
        // Where early versions kept it.
        let old = home.join(".config");
        if !base.join("ZawSQL").exists() && old.join("ZawSQL").exists() { old } else { base }
    } else if cfg!(windows) {
        env("APPDATA").unwrap_or_else(|| home.join("AppData").join("Roaming"))
    } else {
        env("XDG_CONFIG_HOME").filter(|p| p.is_absolute()).unwrap_or_else(|| home.join(".config"))
    };
    base.join("ZawSQL")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options() {
        let o = AppOptions::parse(&["--no-browser", "--port", "5123", "--token", "abcdefghijklmnop-_1"], None).unwrap();
        assert!(o.no_browser && o.keep_alive && !o.use_browser);
        assert_eq!((o.port, o.token.as_str()), (5123, "abcdefghijklmnop-_1"));
        let o = AppOptions::parse(&["--browser", "/x"], Some("inherited-token-123")).unwrap();
        assert!(o.use_browser);
        assert_eq!(o.token, "inherited-token-123");
        assert_eq!(AppOptions::parse::<&str>(&[], None).unwrap().token.len(), 40);
    }

    #[test]
    fn bad_options() {
        for args in [&["--token", "short"][..], &["--token", "has a space in the token"], &["--port"], &["--port", "x"]] {
            assert!(AppOptions::parse(args, None).is_err(), "{args:?}");
        }
        assert!(AppOptions::parse::<&str>(&[], Some("bad token value here")).is_err());
    }
}
