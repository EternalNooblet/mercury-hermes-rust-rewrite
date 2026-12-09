use reqwest::header::HeaderMap;
use std::time::Duration;

#[derive(Debug, PartialEq)]
pub(super) enum Reply {
    Stored(Option<u64>),
    Throttled(Option<u64>),
    Rejected,
    Refused,
    Failed,
}

impl Reply {
    pub(super) fn from_headers(status: u16, headers: &HeaderMap) -> Self {
        let seconds = |name: &str| {
            let text = headers.get(name)?.to_str().ok()?.trim();
            if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            Some(text.parse().unwrap_or(u64::MAX)).filter(|&v| v > 0)
        };
        match status {
            200..=299 => Self::Stored(seconds("report-interval")),
            429 | 503 => Self::Throttled(seconds("retry-after")),
            401 | 403 => Self::Rejected,
            500..=599 => Self::Failed,
            _ => Self::Refused,
        }
    }
}

pub(super) struct Schedule {
    interval: u64,
    rejections: usize,
    pub(super) retry: bool,
    pub(super) held: bool,
}

impl Default for Schedule {
    fn default() -> Self {
        Self {
            interval: 120,
            rejections: 0,
            retry: false,
            held: false,
        }
    }
}

impl Schedule {
    // A signed offset in thousandths keeps the nominal schedule testable without a clock.
    pub(super) fn settle(&mut self, reply: Reply, jitter: i16) -> Duration {
        let retried = std::mem::take(&mut self.retry);
        self.held = false;
        match reply {
            Reply::Stored(seconds) => {
                self.rejections = 0;
                self.interval = seconds.unwrap_or(120).clamp(60, 600);
            }
            Reply::Rejected => {
                self.held = true;
                let steps = [120, 240, 480, 960, 1920, 3600];
                let wait = steps[self.rejections];
                self.rejections = (self.rejections + 1).min(steps.len() - 1);
                return Duration::from_secs(wait);
            }
            Reply::Throttled(Some(seconds)) => {
                self.held = true;
                return Duration::from_secs(seconds.min(600));
            }
            Reply::Failed if !retried => {
                self.retry = true;
                return Duration::from_secs(5);
            }
            _ => {}
        }
        Duration::from_millis(self.interval * (1000 + i64::from(jitter)) as u64)
    }
}
