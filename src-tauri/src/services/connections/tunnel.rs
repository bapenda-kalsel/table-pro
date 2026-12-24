//! SSH tunnel for TCP database connections.
//!
//! A tunnel owns: one authenticated SSH session to the jump host, a local
//! `127.0.0.1` listener, and an accept loop that bridges each accepted
//! socket onto a `direct-tcpip` channel aimed at the database host:port
//! (as seen from the jump host).
//!
//! Host-key policy is strict-TOFU (`StrictHostKeyChecking=accept-new`):
//! a key present in `~/.ssh/known_hosts` must match — a changed key is a
//! hard failure (MITM signal); an unknown host is learned on first
//! connect and pinned afterwards.

use crate::errors::{AppError, AppResult};
use crate::models::SshConfig;
use russh::client::{self, AuthResult, Handle};
use russh::keys::{self, known_hosts, PrivateKeyWithHashAlg, PublicKey};
use russh::Channel;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::task::JoinHandle;

const SSH_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const ACCEPT_RETRY_DELAY: Duration = Duration::from_millis(50);
const SSH_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(30);

struct HostKeyChecker {
    host: String,
    port: u16,
}

impl client::Handler for HostKeyChecker {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &russh::keys::PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let key = match server_public_key {
            russh::keys::PublicKeyOrCertificate::PublicKey { key, .. } => key.clone(),
            // Host certificates aren't pinned by known_hosts; reject until
            // we implement cert verification rather than accepting blind.
            russh::keys::PublicKeyOrCertificate::Certificate(_) => return Ok(false),
        };
        Ok(accept_host_key(
            &self.host,
            self.port,
            &key,
            &known_hosts_path(),
        ))
    }
}

fn known_hosts_path() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_default()
        .join(".ssh")
        .join("known_hosts")
}

/// `known_hosts` lookups report "not found" when the host is recorded with a
/// key of another algorithm. That is a changed key too, so only a host with no
/// record at all is learned.
fn accept_host_key(host: &str, port: u16, key: &PublicKey, path: &Path) -> bool {
    match known_hosts::check_known_hosts_path(host, port, key, path) {
        Ok(true) => true,
        Ok(false) => {
            known_hosts::known_host_keys_path(host, port, path).is_ok_and(|keys| keys.is_empty())
                && known_hosts::learn_known_hosts_path(host, port, key, path).is_ok()
        }
        Err(_) => false,
    }
}

/// Host-key algorithms to offer, recorded ones first. A server with several
/// keys then presents the one we can verify, as OpenSSH does.
fn host_key_preference(host: &str, port: u16, path: &Path) -> Vec<keys::Algorithm> {
    let recorded = known_hosts::known_host_keys_path(host, port, path).unwrap_or_default();
    let mut order = russh::Preferred::DEFAULT.key.to_vec();
    order.sort_by_key(|offered| {
        !recorded.iter().any(|(_, key)| {
            key.algorithm() == *offered || (key.algorithm().is_rsa() && offered.clone().is_rsa())
        })
    });
    order
}

/// A live local-forward tunnel. Drop aborts the accept loop; the SSH
/// session is owned by that task and closes with it.
pub struct SshTunnel {
    local_port: u16,
    shutdown: watch::Sender<bool>,
    task: JoinHandle<()>,
}

impl SshTunnel {
    /// Open SSH session to `cfg`, authenticate, bind a local listener and
    /// start forwarding to `db_host:db_port`.
    pub async fn open(
        cfg: &SshConfig,
        password: Option<String>,
        key_passphrase: Option<String>,
        db_host: &str,
        db_port: u16,
    ) -> AppResult<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .map_err(|e| AppError::connection(format!("SSH tunnel listener failed: {}", e)))?;
        let local_port = listener
            .local_addr()
            .map_err(|e| AppError::connection(format!("SSH tunnel listener failed: {}", e)))?
            .port();

        let handler = HostKeyChecker {
            host: cfg.host.clone(),
            port: cfg.port.unwrap_or(22),
        };
        let ssh_config = client::Config {
            keepalive_interval: Some(SSH_KEEPALIVE_INTERVAL),
            keepalive_max: 3,
            preferred: russh::Preferred {
                key: host_key_preference(&cfg.host, handler.port, &known_hosts_path()).into(),
                ..russh::Preferred::DEFAULT
            },
            ..client::Config::default()
        };
        let ssh_cfg = Arc::new(ssh_config);
        let mut session: Handle<HostKeyChecker> = tokio::time::timeout(
            SSH_CONNECT_TIMEOUT,
            client::connect(ssh_cfg, (cfg.host.as_str(), handler.port), handler),
        )
        .await
        .map_err(|_| {
            AppError::timeout(format!(
                "SSH connect to {} timed out after {}s",
                cfg.host,
                SSH_CONNECT_TIMEOUT.as_secs()
            ))
        })?
        .map_err(|e| match e {
            russh::Error::UnknownKey => AppError::connection(format!(
                "The host key of {} does not match the one in ~/.ssh/known_hosts. \
                 If the server was reinstalled, remove its old entry there; \
                 otherwise someone may be intercepting the connection.",
                cfg.host
            )),
            e => AppError::connection(format!("SSH connect to {} failed: {}", cfg.host, e)),
        })?;

        let auth = match cfg.auth_method.as_str() {
            "key_file" => {
                let path = cfg
                    .key_path
                    .clone()
                    .ok_or_else(|| AppError::validation("SSH key-file auth requires a key path"))?;
                let key = keys::load_secret_key(&path, key_passphrase.as_deref()).map_err(|e| {
                    AppError::credential_unavailable(format!(
                        "Cannot load SSH key '{}': {}",
                        path, e
                    ))
                })?;
                tokio::time::timeout(SSH_CONNECT_TIMEOUT, async {
                    let hash = if key.algorithm().is_rsa() {
                        let best = session.best_supported_rsa_hash().await;
                        best.ok().flatten().flatten()
                    } else {
                        None
                    };
                    session
                        .authenticate_publickey(
                            cfg.username.clone(),
                            PrivateKeyWithHashAlg::new(Arc::new(key), hash),
                        )
                        .await
                })
                .await
            }
            _ => {
                tokio::time::timeout(
                    SSH_CONNECT_TIMEOUT,
                    session
                        .authenticate_password(cfg.username.clone(), password.unwrap_or_default()),
                )
                .await
            }
        }
        .map_err(|_| {
            AppError::timeout(format!(
                "SSH authentication to {} timed out after {}s",
                cfg.host,
                SSH_CONNECT_TIMEOUT.as_secs()
            ))
        })?
        .map_err(|e| AppError::connection(format!("SSH authentication failed: {}", e)))?;

        if !matches!(auth, AuthResult::Success) {
            return Err(AppError::credential_unavailable(
                "SSH authentication rejected — check the username and credentials",
            ));
        }

        let session = Arc::new(session);
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let db_host = db_host.to_string();
        let task = tokio::spawn(async move {
            // The JoinSet reaps finished bridges and aborts outstanding ones
            // when the accept loop is dropped during tunnel shutdown.
            let mut bridges = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    _ = shutdown_rx.changed() => break,
                    accepted = listener.accept() => {
                        match accepted {
                            Ok((socket, _)) => {
                                let session = Arc::clone(&session);
                                let host = db_host.clone();
                                let bridge_shutdown = shutdown_rx.clone();
                                bridges.spawn(bridge(session, socket, host, db_port, bridge_shutdown));
                            }
                            // Usually temporary (a reset peer, no free file
                            // descriptors). Leaving the loop would cut every
                            // open connection, so pause and carry on.
                            Err(_) => tokio::select! {
                                _ = shutdown_rx.changed() => break,
                                _ = tokio::time::sleep(ACCEPT_RETRY_DELAY) => {}
                            },
                        }
                    }
                    Some(_) = bridges.join_next(), if !bridges.is_empty() => {}
                }
            }
        });

        Ok(Self {
            local_port,
            shutdown: shutdown_tx,
            task,
        })
    }

    pub fn local_port(&self) -> u16 {
        self.local_port
    }
}

impl Drop for SshTunnel {
    fn drop(&mut self) {
        let _ = self.shutdown.send(true);
        self.task.abort();
    }
}

/// Bridge one accepted TCP socket to a direct-tcpip channel.
async fn bridge<H: client::Handler + Send + Sync + 'static>(
    session: Arc<Handle<H>>,
    tcp: TcpStream,
    db_host: String,
    db_port: u16,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    if *shutdown_rx.borrow() {
        return;
    }
    let work = async {
        let channel: Channel<_> = session
            .channel_open_direct_tcpip(db_host, db_port as u32, "127.0.0.1", 0)
            .await
            .map_err(|_| ())?;
        let mut stream = channel.into_stream();
        let mut tcp = tcp;
        tokio::io::copy_bidirectional(&mut tcp, &mut stream)
            .await
            .map_err(|_| ())?;
        Ok::<(), ()>(())
    };
    tokio::select! {
        _ = shutdown_rx.changed() => {}
        result = work => { let _ = result; }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ED25519_A: &str = "AAAAC3NzaC1lZDI1NTE5AAAAIJdD7y3aLq454yWBdwLWbieU1ebz9/cu7/QEXn9OIeZJ";
    const ED25519_B: &str = "AAAAC3NzaC1lZDI1NTE5AAAAIF9WqgSlaCTTrVkKKZ95q/4sVfCzjMCEvp1LmEwYA2Rn";
    const ECDSA: &str = "AAAAE2VjZHNhLXNoYTItbmlzdHAyNTYAAAAIbmlzdHAyNTYAAABBBE8NydavVpnVHwDZfP3xtL+321sBi6Taq6Ym+hK9JYczXJqB1TiIb1h62lJyd1dMkNBAToVscUtP2M1WwH03VUo=";

    fn key(base64: &str) -> PublicKey {
        keys::parse_public_key_base64(base64).unwrap()
    }

    #[test]
    fn host_key_is_learned_once_and_then_pinned_across_algorithms() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("known_hosts");
        let accept = |k: &str| accept_host_key("jump", 2222, &key(k), &path);

        assert!(accept(ED25519_A), "an unknown host is learned");
        assert!(accept(ED25519_A), "the same key keeps working");
        assert!(!accept(ED25519_B), "a changed key is refused");
        assert!(!accept(ECDSA), "another algorithm is a changed key too");
        let recorded = known_hosts::known_host_keys_path("jump", 2222, &path).unwrap();
        assert_eq!(recorded.len(), 1, "a refused key is never recorded");
        assert!(accept_host_key("other", 2222, &key(ECDSA), &path));

        let first = |host: &str| host_key_preference(host, 2222, &path)[0].clone();
        assert_eq!(first("other"), key(ECDSA).algorithm());
        assert_eq!(first("jump"), key(ED25519_A).algorithm());
    }

    /// Needs a disposable sshd that forwards to TABLEPRO_TEST_POSTGRES. Run
    /// with HOME set to a temporary directory: it records the host key.
    #[tokio::test]
    async fn running_query_over_ssh_survives_disconnect() {
        use crate::services::connections::ConnectionService;
        use crate::vault::credentials::{MemoryStore, SecretIntent};
        let (Ok(port), Ok(key), Ok(user)) = (
            std::env::var("TABLEPRO_TEST_SSH_PORT"),
            std::env::var("TABLEPRO_TEST_SSH_KEY"),
            std::env::var("USER"),
        ) else {
            return;
        };
        let pg: sqlx::postgres::PgConnectOptions = std::env::var("TABLEPRO_TEST_POSTGRES")
            .unwrap()
            .parse()
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let svc = ConnectionService::for_test(
            dir.path().join("connections.json"),
            Arc::new(MemoryStore::new()),
        );
        let profile = serde_json::from_value(serde_json::json!({
            "id": "c1", "name": "ssh", "driver": "postgres", "environment": "local",
            "host": pg.get_host(), "port": pg.get_port(),
            "database": pg.get_database(), "username": pg.get_username(),
            "ssl_mode": "disabled",
            "ssh": {
                "enabled": true, "host": "127.0.0.1", "port": port.parse::<u16>().unwrap(),
                "username": user, "authMethod": "key_file", "keyPath": key,
            },
        }))
        .unwrap();
        svc.save_profile(profile, SecretIntent::Keep).await.unwrap();
        svc.connect("c1", None).await.unwrap();

        // Leave idle connections in the pool: closing it then returns early.
        let guard = svc.acquire("c1").await.unwrap();
        let sleep = |s: &'static str| guard.conn.driver.execute_query(s);
        let (a, b) = tokio::join!(sleep("SELECT pg_sleep(0.1)"), sleep("SELECT pg_sleep(0.1)"));
        a.unwrap();
        b.unwrap();

        let (query, disconnected) =
            tokio::join!(sleep("SELECT pg_sleep(1.5)"), svc.disconnect("c1"));
        disconnected.unwrap();
        query.expect("disconnect must not cut a running query");
    }
}
