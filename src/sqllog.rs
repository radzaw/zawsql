use crate::util;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

/// Collects the SQL executed while serving one request, shown in the UI's log panel. Cloning shares the log.
#[derive(Clone, Default, Debug)]
pub struct SqlLog(Arc<Mutex<Vec<Line>>>);

#[derive(Clone, Debug)]
pub struct Line {
    pub sql: String,
    /// When it was logged (Unix time in milliseconds), for the timestamps in the UI's SQL log.
    pub time: i64,
    /// How long the statement took, from sending it until its results were read (ms); `None` for comments and for
    /// statements whose end isn't measured. Drives the slow statement markers in the UI's SQL log.
    pub ms: Option<f64>,
    started: Option<Instant>,
}

impl SqlLog {
    pub fn new() -> Self {
        Self::default()
    }

    fn lines(&self) -> MutexGuard<'_, Vec<Line>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Adds a line and returns its index, to pass to [`SqlLog::finish`] once the statement is done.
    pub fn add(&self, sql: impl Into<String>) -> usize {
        let mut lines = self.lines();
        lines.push(Line { sql: sql.into(), time: util::now_ms(), ms: None, started: Some(Instant::now()) });
        lines.len() - 1
    }

    /// Adds a line logged elsewhere, keeping the time it was logged there and its duration.
    pub fn add_copy(&self, line: Line) {
        self.lines().push(Line { started: None, ..line });
    }

    /// Records how long the statement logged at `line` took (only the first call counts).
    pub fn finish(&self, line: usize) {
        if let Some(l) = self.lines().get_mut(line)
            && l.ms.is_none()
            && let Some(started) = l.started
        {
            l.ms = Some((started.elapsed().as_secs_f64() * 10_000.0).round() / 10.0);
        }
    }

    /// A copy of everything logged so far.
    pub fn snapshot(&self) -> Vec<Line> {
        self.lines().clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn finish_records_how_long_a_statement_took_once() {
        let log = SqlLog::new();
        let line = log.add("SELECT 1");
        log.add("/* comment */");
        std::thread::sleep(Duration::from_millis(30));
        log.finish(line);
        let first = log.snapshot()[0].ms;
        assert!((25.0..5000.0).contains(&first.unwrap()));
        assert_eq!(log.snapshot()[1].ms, None);
        std::thread::sleep(Duration::from_millis(5));
        log.finish(line);
        log.finish(99);
        assert_eq!(log.snapshot()[0].ms, first);
    }

    #[test]
    fn lines_copied_from_another_log_keep_their_time_and_duration() {
        let log = SqlLog::new();
        log.add_copy(Line { sql: "a".into(), time: 1_700_000_000_000, ms: Some(12.5), started: Some(Instant::now()) });
        log.add_copy(Line { sql: "b".into(), time: 1_700_000_000_100, ms: None, started: Some(Instant::now()) });
        log.finish(1);
        let l = log.snapshot();
        assert_eq!((l[0].time, l[0].ms, l[1].time, l[1].ms), (1_700_000_000_000, Some(12.5), 1_700_000_000_100, None));
    }
}
