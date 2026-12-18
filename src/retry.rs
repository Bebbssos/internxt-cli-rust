//! Retry of transient transfer failures for the batch commands.
//!
//! Core already resends a rate-limited (429) request on its own. What's left
//! are failures that are worth one more go but can't be retried blindly at
//! the HTTP layer: a 5xx from a gateway (the request may or may not have
//! reached the origin), or a dropped connection mid-upload. Those are retried
//! here, a whole step at a time, by commands that can redo the step safely
//! (re-uploading a local file to the network just makes a new network file).

use std::future::Future;
use std::time::Duration;

use anyhow::Result;

/// Delays before each retry; one entry per extra attempt.
const RETRY_DELAYS: [Duration; 3] =
    [Duration::from_secs(2), Duration::from_secs(5), Duration::from_secs(15)];

/// Whether `err` looks like a passing server/network hiccup rather than a
/// definite refusal (auth, quota, validation, conflict, ...).
pub fn is_transient(err: &anyhow::Error) -> bool {
    for cause in err.chain() {
        if let Some(api) = cause.downcast_ref::<internxt_core::ApiError>() {
            // 429 is included even though core already waited (up to a
            // minute) before returning it: a sustained batch (many parallel
            // uploads) can outlast that, and these batch commands are the only
            // users of this retry — the serve backends never call it.
            return matches!(api.status_code(), 408 | 429 | 500 | 502 | 503 | 504);
        }
        if let Some(io) = cause.downcast_ref::<std::io::Error>() {
            use std::io::ErrorKind::*;
            if matches!(
                io.kind(),
                ConnectionReset | ConnectionAborted | BrokenPipe | TimedOut | UnexpectedEof
            ) {
                return true;
            }
        }
    }
    // reqwest isn't a direct dependency here, so its transport errors are
    // recognised by their message.
    let msg = format!("{err:#}").to_ascii_lowercase();
    ["error sending request", "connection closed", "connection reset", "timed out", "operation timed out"]
        .iter()
        .any(|m| msg.contains(m))
}

/// Run `op` until it succeeds, fails with a non-transient error, or the
/// retries run out. `on_retry` is told about each failure that is retried
/// (attempt number from 1, the error), e.g. to undo partial progress.
pub async fn retry_transient<T, F, Fut>(mut op: F, mut on_retry: impl FnMut(usize, &anyhow::Error)) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T>>,
{
    let mut attempt = 0;
    loop {
        match op().await {
            Ok(v) => return Ok(v),
            Err(e) if attempt < RETRY_DELAYS.len() && is_transient(&e) => {
                on_retry(attempt + 1, &e);
                tokio::time::sleep(RETRY_DELAYS[attempt]).await;
                attempt += 1;
            }
            Err(e) => return Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_errors() {
        let reset = anyhow::Error::from(std::io::Error::from(std::io::ErrorKind::ConnectionReset));
        assert!(is_transient(&reset.context("uploading")));
        assert!(is_transient(&anyhow::anyhow!("error sending request for url (https://x)")));
        assert!(!is_transient(&anyhow::anyhow!("File not found")));
        let denied = anyhow::Error::from(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
        assert!(!is_transient(&denied));
    }

    #[cfg(feature = "webdav")]
    #[test]
    fn classifies_api_statuses() {
        let api = |code: u16| {
            anyhow::Error::from(internxt_core::ApiError::new(
                "x",
                axum::http::StatusCode::from_u16(code).unwrap(),
                "",
            ))
        };
        for code in [408, 429, 500, 502, 503, 504] {
            assert!(is_transient(&api(code)), "{code} should be retried");
        }
        for code in [400, 401, 402, 403, 404, 409] {
            assert!(!is_transient(&api(code)), "{code} should not be retried");
        }
    }

    #[tokio::test]
    async fn retries_only_transient_failures() {
        let mut calls = 0;
        let r: Result<u32> = retry_transient(
            || {
                calls += 1;
                let n = calls;
                async move {
                    if n == 1 {
                        Err(anyhow::Error::from(std::io::Error::from(std::io::ErrorKind::TimedOut)))
                    } else {
                        Ok(7)
                    }
                }
            },
            |_, _| {},
        )
        .await;
        assert_eq!(r.unwrap(), 7);
        assert_eq!(calls, 2);
    }
}
