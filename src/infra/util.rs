use tokio::sync::watch;
use tokio::time::{Duration, sleep as tokio_sleep};

/// Shared "shutdown requested" flag, updated by the single signal watcher in
/// `main` and observed by the running services.
pub type ShutdownRx = watch::Receiver<bool>;

/// Starting delay of an exponential backoff.
const BACKOFF_START: Duration = Duration::from_secs(1);
/// Maximum delay between retries.
const BACKOFF_MAX: Duration = Duration::from_secs(60);

/// Exponential backoff helper for retrying after repeated failures.
pub struct Backoff {
    current: Duration,
}

impl Backoff {
    pub fn new() -> Self {
        Self {
            current: BACKOFF_START,
        }
    }

    pub fn reset(&mut self) {
        self.current = BACKOFF_START;
    }

    pub fn next(&mut self) -> Duration {
        let delay = self.current;
        self.current = (self.current * 2).min(BACKOFF_MAX);
        delay
    }
}

impl Default for Backoff {
    fn default() -> Self {
        Self::new()
    }
}

pub async fn sleep(seconds: u64) {
    log::debug!("Waiting {seconds} seconds...");
    tokio_sleep(Duration::from_secs(seconds)).await;
}

/// Resolves immediately if shutdown was already requested, otherwise waits
/// until it is.
pub async fn wait_shutdown(rx: &mut ShutdownRx) {
    if *rx.borrow_and_update() {
        return;
    }

    let _ = rx.changed().await;
}

pub async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut signal) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            signal.recv().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
}
