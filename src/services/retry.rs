use std::error::Error;
use std::time::Duration;

use rand::RngExt;
use tokio::time::sleep;

/// Retry budget for calls made inline in a user-facing HTTP handler:
/// 1 retry (2 total attempts) so a struggling upstream doesn't stall the request for long.
pub const INTERACTIVE_MAX_RETRIES: u32 = 2;
/// Retry budget for background jobs (cache warmup): preserves the previous default
/// of up to 2 retries (3 total attempts).
pub const BACKGROUND_MAX_RETRIES: u32 = 3;

pub fn is_transient_error(error: &reqwest::Error) -> bool {
    // Connect errors (DNS failures, connection refused)
    if error.is_connect() {
        return true;
    }

    // Timeouts
    if error.is_timeout() {
        return true;
    }

    // Request-phase errors include DNS resolution failures
    if error.is_request() {
        return true;
    }

    // HTTP 5xx server errors are transient
    if error.is_status() {
        if let Some(status) = error.status() {
            if status.is_server_error() {
                return true;
            }
        }
    }

    // Walk the source chain for hyper-level errors (incomplete message, etc.)
    let mut source = error.source();
    while let Some(err) = source {
        let desc = err.to_string();
        if desc.contains("IncompleteMessage")
            || desc.contains("Connection refused")
            || desc.contains("dns error")
            || desc.contains("failed to lookup address")
        {
            return true;
        }
        source = err.source();
    }

    false
}

/// Only true for errors that occur before any request bytes could have reached the
/// server (DNS/connect failures). Safe to retry even for non-idempotent requests
/// (e.g. file uploads), since the server could not have received/processed anything.
pub fn is_connect_phase_error(error: &reqwest::Error) -> bool {
    error.is_connect()
}

async fn retry_with<F, Fut, T, P>(
    max_retries: u32,
    is_retryable: P,
    f: F,
) -> Result<T, Box<dyn Error + Send + Sync>>
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = Result<T, Box<dyn Error + Send + Sync>>>,
    P: Fn(&(dyn Error + Send + Sync + 'static)) -> bool,
{
    let mut attempt = 0;
    loop {
        match f().await {
            Ok(result) => return Ok(result),
            Err(err) => {
                if attempt + 1 < max_retries && is_retryable(&*err) {
                    attempt += 1;
                    let base = Duration::from_secs(2u64.pow(attempt.min(6)));
                    let jitter_ms = rand::rng().random_range(0..500u64);
                    let delay = base + Duration::from_millis(jitter_ms);
                    tracing::warn!(
                        "Transient error (attempt {}/{}): {}. Retrying in {:?}",
                        attempt,
                        max_retries,
                        err,
                        delay
                    );
                    sleep(delay).await;
                    continue;
                }
                return Err(err);
            }
        }
    }
}

/// Retries on connect/timeout/request-phase errors and 5xx responses.
/// Use for idempotent (read-only) upstream calls.
pub async fn retry_transient<F, Fut, T>(
    max_retries: u32,
    f: F,
) -> Result<T, Box<dyn Error + Send + Sync>>
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = Result<T, Box<dyn Error + Send + Sync>>>,
{
    retry_with(
        max_retries,
        |err| {
            err.is::<tokio::time::error::Elapsed>()
                || err
                    .downcast_ref::<reqwest::Error>()
                    .is_some_and(is_transient_error)
        },
        f,
    )
    .await
}

/// Retries only on connect-phase errors. Use for non-idempotent calls (e.g. file
/// upload) where retrying after the request may have already reached the server
/// (timeout while waiting for response, dropped connection mid-response, 5xx) could
/// silently duplicate a side effect.
pub async fn retry_connect_only<F, Fut, T>(
    max_retries: u32,
    f: F,
) -> Result<T, Box<dyn Error + Send + Sync>>
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = Result<T, Box<dyn Error + Send + Sync>>>,
{
    retry_with(
        max_retries,
        |err| {
            err.downcast_ref::<reqwest::Error>()
                .is_some_and(is_connect_phase_error)
        },
        f,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn connect_error_is_transient() {
        let client = reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_millis(200))
            .build()
            .unwrap();
        // Port 1 on localhost should reliably refuse/fail to connect without
        // touching the network.
        let err = client.get("http://127.0.0.1:1/").send().await.unwrap_err();
        assert!(is_transient_error(&err));
    }

    #[tokio::test]
    async fn retry_with_zero_max_retries_does_not_underflow() {
        let calls = std::sync::atomic::AtomicU32::new(0);
        let result: Result<(), _> = retry_with(
            0,
            |_| true,
            || async {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Err::<(), Box<dyn Error + Send + Sync>>(Box::new(std::io::Error::other("x")))
            },
        )
        .await;
        assert!(result.is_err());
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn retry_transient_does_not_retry_arbitrary_io_errors() {
        let calls = std::sync::atomic::AtomicU32::new(0);
        let result: Result<(), _> = retry_transient(3, || async {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err::<(), Box<dyn Error + Send + Sync>>(Box::new(std::io::Error::other("x")))
        })
        .await;
        assert!(result.is_err());
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn retry_transient_retries_header_timeout() {
        let calls = std::sync::atomic::AtomicU32::new(0);
        retry_transient(2, || async {
            if calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                tokio::time::timeout(Duration::from_millis(1), std::future::pending::<()>())
                    .await?;
            }
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn retry_with_returns_ok_immediately() {
        let result = retry_with(
            3,
            |_| true,
            || async { Ok::<_, Box<dyn Error + Send + Sync>>(5) },
        )
        .await
        .unwrap();
        assert_eq!(result, 5);
    }
}
