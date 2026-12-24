//! Connection lifecycle service: profile validation, credential resolution,
//! driver construction, and session registry management.
//!
//! Commands stay transport-thin; all decisions (which password, which TLS
//! mode, what happens on partial failure) live here.

pub mod registry;
pub mod tunnel;

pub use registry::{LiveConnection, OpGuard, SessionRegistry};
use tunnel::SshTunnel;

use crate::drivers::factory;
use crate::errors::{AppError, AppResult};
use crate::models::{ConnectionProfile, DatabaseDriverType};
use crate::vault;
use crate::vault::credentials::{CredentialStore, KeychainStore, SecretIntent};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

#[cfg(not(test))]
const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);
#[cfg(test)]
const CLOSE_TIMEOUT: Duration = Duration::from_millis(500);

/// Close a replaced/disconnected session in the background: wait for running
/// operations, close the pool, then drop the SSH tunnel. That order matters:
/// closing earlier would cut a transaction, restore or backup short.
fn close_in_background(
    registry: SessionRegistry,
    conn: Arc<LiveConnection>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        conn.wait_drained().await;
        conn.driver.close().await;
        conn.shutdown_tunnel();
        registry.closed(&conn.id).await;
    })
}

/// Close a candidate pool, then its tunnel. As with a live session, a slow
/// close continues in the background rather than dropping the tunnel first.
async fn close_candidate_and_tunnel(
    driver: Box<dyn crate::drivers::DatabaseDriver>,
    tunnel: Option<SshTunnel>,
) {
    let close = async move { driver.close().await };
    let mut close = Box::pin(close);
    match tokio::time::timeout(CLOSE_TIMEOUT, close.as_mut()).await {
        Ok(()) => drop(tunnel),
        Err(_) => {
            tokio::spawn(async move {
                close.await;
                drop(tunnel);
            });
        }
    }
}

pub struct ConnectionService {
    registry: SessionRegistry,
    credentials: Arc<dyn CredentialStore>,
    profiles_file: PathBuf,
    /// One lock per profile id: serializes connects to the same profile and
    /// keeps it from being deleted meanwhile, without holding up others.
    connect_locks: std::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl ConnectionService {
    pub fn new() -> Self {
        Self {
            registry: SessionRegistry::new(),
            credentials: Arc::new(KeychainStore::new()),
            profiles_file: Self::profiles_file(),
            connect_locks: Default::default(),
        }
    }

    /// Test seam: isolated profiles file + fake credential store.
    #[cfg(test)]
    pub fn for_test(profiles_file: PathBuf, credentials: Arc<dyn CredentialStore>) -> Self {
        Self {
            registry: SessionRegistry::new(),
            credentials,
            profiles_file,
            connect_locks: Default::default(),
        }
    }

    fn connect_lock(&self, id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.connect_locks.lock().unwrap();
        locks.entry(id.to_string()).or_default().clone()
    }

    fn profiles_file() -> PathBuf {
        vault::file_in_config_dir("connections.json")
    }

    // ---- Profile CRUD (file + credentials, honestly partial) ----

    pub fn profiles(&self) -> AppResult<Vec<ConnectionProfile>> {
        vault::profiles::load_profiles_from(&self.profiles_file)
    }

    /// Validate, then persist the profile, then apply the credential intent.
    /// If the credential step fails the profile stays saved and the error
    /// message says so — no fake success, no silent credential loss.
    pub async fn save_profile(
        &self,
        profile: ConnectionProfile,
        secret: SecretIntent,
    ) -> AppResult<()> {
        factory::validate(&profile)?;
        let profile_id = profile.id.clone();
        let profiles_file = self.profiles_file.clone();
        let credentials = self.credentials.clone();

        tokio::task::spawn_blocking(move || {
            vault::profiles::save_profile_to(&profiles_file, profile)
        })
        .await
        .map_err(|e| AppError::internal(format!("storage task failed: {}", e)))??;

        match secret {
            SecretIntent::Keep => Ok(()),
            SecretIntent::Set(pw) => {
                let id = profile_id.clone();
                tokio::task::spawn_blocking(move || credentials.set(&id, &pw))
                    .await
                    .map_err(|e| AppError::internal(format!("credential task failed: {}", e)))?
                    .map_err(|e| {
                        AppError::credential_unavailable(format!(
                            "Profile saved, but the password could not be stored: {}. \
                             Open the connection again and retry entering the password.",
                            e.message()
                        ))
                    })
            }
        }
    }

    /// SSH secrets live under dedicated keychain accounts so the
    /// connection password and SSH credentials rotate independently.
    /// Some("") clears, Some(v) replaces, None leaves the stored value.
    pub async fn save_ssh_secrets(
        &self,
        profile_id: &str,
        ssh_password: Option<String>,
        ssh_passphrase: Option<String>,
    ) -> AppResult<()> {
        for (account, value) in [
            (format!("ssh:{}", profile_id), ssh_password),
            (format!("sshpass:{}", profile_id), ssh_passphrase),
        ] {
            let credentials = self.credentials.clone();
            let result = tokio::task::spawn_blocking(move || match value {
                None => Ok(()),
                Some(v) if v.is_empty() => credentials.delete(&account),
                Some(v) => credentials.set(&account, &v),
            })
            .await
            .map_err(|e| AppError::internal(format!("credential task failed: {}", e)))?;
            result.map_err(|e| {
                AppError::credential_unavailable(format!(
                    "SSH secret could not be stored: {}",
                    e.message()
                ))
            })?;
        }
        Ok(())
    }

    /// Delete a profile. Refuses while the connection is live, connecting or
    /// still finishing work, so a running session is never orphaned. Credential delete failures are reported
    /// (the profile file entry is already gone — said so in the message).
    pub async fn delete_profile(&self, id: &str) -> AppResult<()> {
        let lock = self.connect_lock(id);
        let Ok(_connect_guard) = lock.try_lock() else {
            return Err(AppError::busy(
                "This connection is being opened. Wait for it to finish before deleting it.",
            ));
        };
        if self.registry.get(id).await.is_some() {
            return Err(AppError::busy(
                "This connection is active. Disconnect before deleting it.",
            ));
        }
        if self.registry.in_use(id).await {
            return Err(AppError::busy(
                "An operation on this connection is still running. Wait for it to finish before deleting it.",
            ));
        }
        let profiles_file = self.profiles_file.clone();
        let id_for_file = id.to_string();
        tokio::task::spawn_blocking(move || {
            vault::profiles::delete_profile_from(&profiles_file, &id_for_file)
        })
        .await
        .map_err(|e| AppError::internal(format!("storage task failed: {}", e)))??;

        let credentials = self.credentials.clone();
        let accounts = [
            id.to_string(),
            format!("ssh:{}", id),
            format!("sshpass:{}", id),
        ];
        for account in accounts {
            let credentials = credentials.clone();
            let account_for_msg = account.clone();
            tokio::task::spawn_blocking(move || credentials.delete(&account))
                .await
                .map_err(|e| AppError::internal(format!("credential task failed: {}", e)))?
                .map_err(|e| {
                    AppError::credential_unavailable(format!(
                        "Profile was removed, but stored secret '{}' could not be deleted: {}",
                        account_for_msg,
                        e.message()
                    ))
                })?;
        }
        Ok(())
    }

    /// Resolve the effective password: an inline value wins (form field),
    /// otherwise the stored credential. `Ok(None)` means "passwordless".
    async fn resolve_password(
        &self,
        profile_id: &str,
        inline: Option<String>,
    ) -> AppResult<Option<String>> {
        if let Some(pw) = inline {
            return Ok(Some(pw));
        }
        let credentials = self.credentials.clone();
        let id = profile_id.to_string();
        tokio::task::spawn_blocking(move || credentials.get(&id))
            .await
            .map_err(|e| AppError::internal(format!("credential task failed: {}", e)))?
    }

    // ---- Session lifecycle ----

    /// Connect a stored profile. Replaces an existing session for the same
    /// id, which closes once its running operations finish. Returns server ping latency in ms.
    pub async fn connect(&self, profile_id: &str, password: Option<String>) -> AppResult<f64> {
        let lock = self.connect_lock(profile_id);
        let _connect_guard = lock.lock().await;
        let disconnect_count = self.registry.disconnect_count(profile_id).await;
        let profile = self
            .profiles()?
            .into_iter()
            .find(|p| p.id == profile_id)
            .ok_or_else(|| {
                AppError::not_found(format!("Connection profile '{}' not found", profile_id))
            })?;

        // Build and prove the replacement before touching the working old
        // session: a wrong password, unreachable server, or bad tunnel must
        // leave the current connection usable.
        let pw = self.resolve_password(profile_id, password).await?;
        let (effective, tunnel) = self.prepare_target(&profile, None, None).await?;
        let driver = factory::build(&effective, pw).await?;
        let ms = match driver.ping().await {
            Ok(ms) => ms,
            Err(err) => {
                close_candidate_and_tunnel(driver, tunnel).await;
                return Err(err);
            }
        };

        let conn = Arc::new(LiveConnection::new(
            profile_id.to_string(),
            driver,
            profile.driver.clone(),
            profile.name.clone(),
            profile.environment.clone(),
            self.registry.bump_generation(),
            tunnel,
        ));
        match self
            .registry
            .insert_replacing(profile_id, conn, disconnect_count)
            .await
        {
            Ok(Some(old)) => {
                close_in_background(self.registry.clone(), old);
            }
            Ok(None) => {}
            Err(unused) => {
                unused.driver.close().await;
                unused.shutdown_tunnel();
                return Err(AppError::stale(
                    "The connection was closed while it was being opened.",
                ));
            }
        }
        Ok(ms)
    }

    /// Disconnect a session: stop new operations, let running ones finish,
    /// then close the pool. Waits a bounded time; a longer operation keeps its
    /// connection, finishes in the background and still reports its own
    /// result. Idempotent — disconnecting twice is a no-op.
    pub async fn disconnect(&self, id: &str) -> AppResult<()> {
        if let Some(conn) = self.registry.begin_close(id).await {
            let closing = close_in_background(self.registry.clone(), conn);
            let _ = tokio::time::timeout(CLOSE_TIMEOUT, closing).await;
        }
        Ok(())
    }

    /// Connectivity check for the connection form. Uses the same
    /// validation, credential and TLS rules as `connect`, then always
    /// closes the candidate pool.
    pub async fn test_connection(
        &self,
        profile: &ConnectionProfile,
        password: Option<String>,
        ssh_password: Option<String>,
        ssh_passphrase: Option<String>,
    ) -> AppResult<f64> {
        let pw = self.resolve_password(&profile.id, password).await?;
        let (effective, tunnel) = self
            .prepare_target(profile, ssh_password, ssh_passphrase)
            .await?;
        let driver = factory::build(&effective, pw).await?;
        let result = driver.ping().await;
        close_candidate_and_tunnel(driver, tunnel).await;
        result
    }

    /// Resolve SSH secrets and open a tunnel when the profile asks for
    /// one, returning the effective profile (host rewritten to the local
    /// forward endpoint) plus the tunnel handle to keep alive.
    async fn prepare_target(
        &self,
        profile: &ConnectionProfile,
        ssh_password: Option<String>,
        ssh_passphrase: Option<String>,
    ) -> AppResult<(ConnectionProfile, Option<SshTunnel>)> {
        let ssh = match profile.ssh.as_ref().filter(|s| s.enabled) {
            Some(s) => s,
            None => return Ok((profile.clone(), None)),
        };
        factory::validate(profile)?;
        let default_port = match profile.driver {
            DatabaseDriverType::MySQL => 3306,
            DatabaseDriverType::PostgreSQL => 5432,
            DatabaseDriverType::SQLite => {
                return Err(AppError::validation(
                    "SSH tunnels only apply to TCP drivers (MySQL/PostgreSQL)",
                ))
            }
        };
        let ssh_pw = self
            .resolve_password(&format!("ssh:{}", profile.id), ssh_password)
            .await?;
        let ssh_pp = self
            .resolve_password(&format!("sshpass:{}", profile.id), ssh_passphrase)
            .await?;
        let db_host = profile.host.clone().unwrap_or_else(|| "localhost".into());
        let db_port = profile.port.unwrap_or(default_port);

        let tunnel = SshTunnel::open(ssh, ssh_pw, ssh_pp, &db_host, db_port).await?;
        let mut effective = profile.clone();
        effective.host = Some("127.0.0.1".into());
        effective.port = Some(tunnel.local_port());
        Ok((effective, Some(tunnel)))
    }

    /// Lease for one database operation.
    pub async fn acquire(&self, connection_id: &str) -> AppResult<OpGuard> {
        self.registry.acquire(connection_id).await
    }

    /// (name, environment) for audit enrichment; `None` when disconnected.
    pub async fn session_meta(&self, connection_id: &str) -> Option<(String, String)> {
        self.registry.get(connection_id).await.map(|c| {
            (
                c.connection_name.clone(),
                c.environment.as_str().to_string(),
            )
        })
    }
}

impl Default for ConnectionService {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests;
