use std::collections::HashMap;
use std::error::Error;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// How long an identical error message is suppressed before being reported to
/// Sentry again. This prevents a tight failure loop from exhausting the quota.
const REPEAT_COOLDOWN: Duration = Duration::from_secs(300);

/// Maximum number of distinct error messages tracked before stale entries are
/// pruned.
const MAX_TRACKED_ERRORS: usize = 256;

fn last_seen() -> &'static Mutex<HashMap<String, Instant>> {
    static LAST_SEEN: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();

    LAST_SEEN.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Reports an error to Sentry at most once per [`REPEAT_COOLDOWN`] for each
/// distinct error message.
pub fn capture_error<E: Error + ?Sized>(error: &E) {
    let key = error.to_string();

    if should_capture(&key) {
        sentry::capture_error(error);
    } else {
        log::debug!("Suppressing repeated Sentry error: {key}");
    }
}

fn should_capture(key: &str) -> bool {
    let now = Instant::now();
    let mut seen = last_seen()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    if let Some(last) = seen.get(key)
        && now.duration_since(*last) < REPEAT_COOLDOWN
    {
        return false;
    }

    if seen.len() >= MAX_TRACKED_ERRORS {
        seen.retain(|_, last| now.duration_since(*last) < REPEAT_COOLDOWN);
    }

    seen.insert(key.to_string(), now);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_should_capture_suppresses_immediate_duplicate() {
        assert!(should_capture("test-duplicate-error"));
        assert!(!should_capture("test-duplicate-error"));
    }

    #[test]
    fn test_should_capture_allows_distinct_errors() {
        assert!(should_capture("test-distinct-error-a"));
        assert!(should_capture("test-distinct-error-b"));
    }
}
