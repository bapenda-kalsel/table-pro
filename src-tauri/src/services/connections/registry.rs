//! Live-connection registry: sessions keyed by profile id, with explicit
//! lifecycle state and per-session operation leases.
//!
//! Invariants:
//! - The registry lock is only held to look up / insert / remove the
//!   `Arc<LiveConnection>` — never across database I/O.
//! - An operation holds an `OpGuard`; `disconnect` marks the session
//!   closing, stops new leases, waits for in-flight ops to drain, then
//!   closes the pool. Dropping a future does NOT cancel server-side work,
//!   so draining is the honest behavior.
//! - `generation` distinguishes "same profile id, different session" so
//!   async results from a previous session can be discarded safely.

use crate::drivers::DatabaseDriver;
use crate::errors::{AppError, AppResult};
use crate::models::{DatabaseDriverType, EnvironmentTag};
use crate::services::connections::tunnel::SshTunnel;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::sync::{Notify, RwLock};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LifecycleState {
    Open,
    Closing,
}

pub struct LiveConnection {
    pub id: String,
    pub driver: Arc<dyn DatabaseDriver>,
    pub driver_type: DatabaseDriverType,
    pub connection_name: String,
    pub environment: EnvironmentTag,
    /// Unique per session of this profile id; stale-callback guard.
    pub generation: u64,
    /// Keeps the SSH tunnel alive for the session's lifetime. The mutex lets
    /// shutdown take and drop it after the database pool closes, even while a
    /// timed-out operation still holds an `Arc` to this connection.
    tunnel: std::sync::Mutex<Option<SshTunnel>>,
    state: std::sync::RwLock<LifecycleState>,
    active_ops: AtomicUsize,
    drained: Notify,
}

impl LiveConnection {
    pub fn new(
        id: String,
        driver: Box<dyn DatabaseDriver>,
        driver_type: DatabaseDriverType,
        connection_name: String,
        environment: EnvironmentTag,
        generation: u64,
        tunnel: Option<SshTunnel>,
    ) -> Self {
        Self {
            id,
            driver: Arc::from(driver),
            driver_type,
            connection_name,
            environment,
            generation,
            tunnel: std::sync::Mutex::new(tunnel),
            state: std::sync::RwLock::new(LifecycleState::Open),
            active_ops: AtomicUsize::new(0),
            drained: Notify::new(),
        }
    }

    fn is_closing(&self) -> bool {
        *self.state.read().unwrap() == LifecycleState::Closing
    }

    /// Wait until no operation leases remain. Callers that must return in
    /// bounded time run this in a background task.
    pub async fn wait_drained(&self) {
        loop {
            // Register before re-checking the counter: `notify_waiters` has no
            // memory, so checking first could miss the final operation's drop.
            let notified = self.drained.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.active_ops.load(Ordering::SeqCst) == 0 {
                return;
            }
            notified.await;
        }
    }

    /// Drop the SSH tunnel after the database pool has closed. Dropping it
    /// aborts the accept loop and all bridge tasks.
    pub fn shutdown_tunnel(&self) {
        if let Some(tunnel) = self.tunnel.lock().unwrap().take() {
            drop(tunnel);
        }
    }
}

/// Lease on a session for one in-flight operation. Dropping it decrements
/// the counter and wakes a draining disconnect when it reaches zero.
pub struct OpGuard {
    pub conn: Arc<LiveConnection>,
}

impl std::fmt::Debug for OpGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpGuard")
            .field("connection_id", &self.conn.id)
            .field("generation", &self.conn.generation)
            .finish()
    }
}

impl Drop for OpGuard {
    fn drop(&mut self) {
        if self.conn.active_ops.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.conn.drained.notify_waiters();
        }
    }
}

#[derive(Default)]
struct Sessions {
    live: HashMap<String, Arc<LiveConnection>>,
    /// Sessions already out of `live` whose pool is not closed yet.
    closing: HashMap<String, usize>,
    /// Bumped by every disconnect, so a connect that was still in progress
    /// does not bring the session back afterwards.
    disconnects: HashMap<String, u64>,
}

#[derive(Clone)]
pub struct SessionRegistry {
    inner: Arc<RwLock<Sessions>>,
    next_generation: Arc<AtomicU64>,
}

impl Default for SessionRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl SessionRegistry {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(RwLock::new(Sessions::default())),
            next_generation: Arc::new(AtomicU64::new(1)),
        }
    }

    pub fn bump_generation(&self) -> u64 {
        self.next_generation.fetch_add(1, Ordering::SeqCst)
    }

    /// Snapshot of a live session (no lease). For read-only metadata.
    pub async fn get(&self, id: &str) -> Option<Arc<LiveConnection>> {
        self.inner.read().await.live.get(id).cloned()
    }

    /// Acquire an operation lease. Fails when the session is missing or
    /// already closing; the returned guard guarantees the session cannot
    /// be closed until the guard is dropped.
    pub async fn acquire(&self, id: &str) -> AppResult<OpGuard> {
        let conn = {
            let map = self.inner.read().await;
            map.live.get(id).cloned()
        }
        .ok_or_else(|| AppError::NotConnected {
            connection_id: id.to_string(),
        })?;

        conn.active_ops.fetch_add(1, Ordering::SeqCst);
        // Post-increment re-check closes the TOCTOU with `begin_close`:
        // either we saw Open and our increment keeps the drain waiting,
        // or Closing won and we must back out.
        if conn.is_closing() {
            drop(OpGuard { conn });
            return Err(AppError::stale(format!("Connection '{}' is closing", id)));
        }
        Ok(OpGuard { conn })
    }

    pub async fn disconnect_count(&self, id: &str) -> u64 {
        let map = self.inner.read().await;
        map.disconnects.get(id).copied().unwrap_or(0)
    }

    /// Whether a session for `id` is live or still closing.
    pub async fn in_use(&self, id: &str) -> bool {
        let map = self.inner.read().await;
        map.live.contains_key(id) || map.closing.contains_key(id)
    }

    /// Atomically install a fresh session and mark any replaced session
    /// closing. Doing both under one lock leaves neither a disconnected gap
    /// nor a window for new leases on the old session. The caller must close
    /// the returned session and then call `closed`.
    ///
    /// Hands `conn` back when `id` was disconnected since `disconnect_count`.
    pub async fn insert_replacing(
        &self,
        id: &str,
        conn: Arc<LiveConnection>,
        disconnect_count: u64,
    ) -> Result<Option<Arc<LiveConnection>>, Arc<LiveConnection>> {
        let mut map = self.inner.write().await;
        if map.disconnects.get(id).copied().unwrap_or(0) != disconnect_count {
            return Err(conn);
        }
        let old = map.live.insert(id.to_string(), conn);
        if let Some(old) = &old {
            *old.state.write().unwrap() = LifecycleState::Closing;
            *map.closing.entry(id.to_string()).or_insert(0) += 1;
        }
        Ok(old)
    }

    /// Mark the session closing and remove it from the live map. The caller
    /// must close the returned session and then call `closed`.
    pub async fn begin_close(&self, id: &str) -> Option<Arc<LiveConnection>> {
        let mut map = self.inner.write().await;
        *map.disconnects.entry(id.to_string()).or_insert(0) += 1;
        let conn = map.live.remove(id)?;
        *conn.state.write().unwrap() = LifecycleState::Closing;
        *map.closing.entry(id.to_string()).or_insert(0) += 1;
        Some(conn)
    }

    /// A session returned by `begin_close` or `insert_replacing` is closed.
    pub async fn closed(&self, id: &str) {
        let mut map = self.inner.write().await;
        if let Some(count) = map.closing.get_mut(id) {
            *count -= 1;
            if *count == 0 {
                map.closing.remove(id);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn session(registry: &SessionRegistry) -> Arc<LiveConnection> {
        let driver = crate::drivers::sqlite::SqliteDriver::new(":memory:")
            .await
            .unwrap();
        Arc::new(LiveConnection::new(
            "c1".into(),
            Box::new(driver),
            DatabaseDriverType::SQLite,
            "Conn".into(),
            EnvironmentTag::Local,
            registry.bump_generation(),
            None,
        ))
    }

    #[tokio::test]
    async fn a_connect_overtaken_by_disconnect_is_not_installed() {
        let registry = SessionRegistry::new();
        let count = registry.disconnect_count("c1").await;
        let conn = session(&registry).await;
        assert!(registry.begin_close("c1").await.is_none());
        assert!(registry.insert_replacing("c1", conn, count).await.is_err());
        assert!(!registry.in_use("c1").await);

        let count = registry.disconnect_count("c1").await;
        let conn = session(&registry).await;
        assert!(registry.insert_replacing("c1", conn, count).await.is_ok());
        assert!(registry.in_use("c1").await);
    }
}
