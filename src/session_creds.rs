//! Shared, refreshable credentials holder for long-running foreground
//! commands (`serve`/`mount`, `vpn proxy`).
//!
//! Any of these can outlive its session token, so they keep credentials
//! behind a lock that a background task swaps in-place after a periodic
//! `get_auth_details` refresh. Each request/op takes a cheap `Arc` snapshot
//! (`get()`) at its start, so a mid-op refresh stays consistent.

use std::sync::{Arc, RwLock};
use std::time::Duration;

use internxt_core::models::Credentials;

/// How often the background task re-checks / refreshes the session token. The
/// underlying `get_auth_details` only hits the network when the token is within
/// two days of expiry, so a frequent tick is cheap.
const REFRESH_INTERVAL: Duration = Duration::from_secs(3600);

/// Credentials behind an `RwLock<Arc<…>>`: readers snapshot cheaply, the
/// refresh task swaps a new `Arc` in without disturbing in-flight snapshots.
pub struct SharedCreds(RwLock<Arc<Credentials>>);

impl SharedCreds {
    pub fn new(creds: Credentials) -> Self {
        SharedCreds(RwLock::new(Arc::new(creds)))
    }

    /// Current credentials snapshot (a cheap `Arc` clone). Hold it for the
    /// duration of one op so a mid-op refresh never changes the token underneath.
    pub fn get(&self) -> Arc<Credentials> {
        self.0.read().unwrap().clone()
    }

    /// Swap in refreshed credentials.
    pub fn set(&self, creds: Credentials) {
        *self.0.write().unwrap() = Arc::new(creds);
    }
}

/// Periodically refresh the session (and workspace) token so a long-lived
/// backend doesn't outlive its credentials. The account and workspace are
/// pinned to what `shared` holds now (see [`crate::auth::PinnedIdentity`]), so
/// switching/logging out/changing workspace in another shell never changes
/// who a running server acts as. Best-effort: on failure (including the pinned
/// account having been logged out) the last good snapshot is kept, and keeps
/// serving until its token expires, and an error is logged every tick.
pub fn spawn_refresh(shared: Arc<SharedCreds>) {
    let pin = crate::auth::PinnedIdentity::of(&shared.get());
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(REFRESH_INTERVAL).await;
            match crate::auth::refresh_pinned(&pin, &shared.get()).await {
                Ok(creds) => shared.set(creds),
                Err(e) => eprintln!(
                    "[REFRESH] credential refresh for {} failed, keeping the current session: {e:#}",
                    pin.email
                ),
            }
        }
    });
}
