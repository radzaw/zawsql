use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

// Browsers throttle timers of hidden/minimized windows to about once a minute, hence the generous timeout.
const PAGE_TIMEOUT: Duration = Duration::from_secs(150);
const GRACE_PERIOD: Duration = Duration::from_secs(4);
const STARTUP_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// Tracks open UI windows. Each page pings every few seconds and says goodbye when it closes;
/// once no window is left the process exits, so closing the app window closes the app.
pub struct Heartbeat {
    pages: Mutex<HashMap<String, Instant>>,
    /// Receives the id of a window that closed or stopped pinging (its manual-commit tabs must not keep
    /// transactions open).
    gone: mpsc::UnboundedSender<String>,
    ever_connected: AtomicBool,
    exit_when_closed: AtomicBool,
}

impl Heartbeat {
    pub fn new(gone: mpsc::UnboundedSender<String>) -> Self {
        Heartbeat { pages: Mutex::default(), gone, ever_connected: false.into(), exit_when_closed: false.into() }
    }

    pub fn ping(&self, page: &str) {
        if !page.is_empty() {
            self.pages.lock().unwrap().insert(page.to_string(), Instant::now());
            self.ever_connected.store(true, Ordering::Relaxed);
        }
    }

    pub fn bye(&self, page: &str) {
        if self.pages.lock().unwrap().remove(page).is_some() {
            let _ = self.gone.send(page.to_string());
        }
    }

    /// Ends the process once no window is left (a browser window without --keep-alive). Without it, windows that
    /// stop pinging are still dropped, so their transactions don't hold locks until the process ends.
    pub fn exit_when_closed(&self, on: bool) {
        self.exit_when_closed.store(on, Ordering::Relaxed);
    }

    /// Runs until the app stops; triggers `stopping` when the last window is gone.
    pub async fn monitor(&self, stopping: CancellationToken) {
        let started = Instant::now();
        let mut empty_since: Option<Instant> = None;
        while !stopping.is_cancelled() {
            tokio::select! {
                _ = stopping.cancelled() => return,
                _ = tokio::time::sleep(Duration::from_secs(1)) => {}
            }
            let empty = {
                let mut pages = self.pages.lock().unwrap();
                for (page, _) in pages.extract_if(|_, last| last.elapsed() > PAGE_TIMEOUT) {
                    let _ = self.gone.send(page);
                }
                pages.is_empty()
            };
            if !self.exit_when_closed.load(Ordering::Relaxed) {
                continue;
            }
            if !self.ever_connected.load(Ordering::Relaxed) {
                if started.elapsed() > STARTUP_TIMEOUT {
                    stopping.cancel();
                }
            } else if !empty {
                empty_since = None;
            } else if empty_since.get_or_insert_with(Instant::now).elapsed() > GRACE_PERIOD {
                stopping.cancel();
            }
        }
    }
}
