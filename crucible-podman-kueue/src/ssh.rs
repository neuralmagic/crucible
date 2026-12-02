//! SSH connection manager using `russh` with strict host key verification, `direct-streamlocal`
//! tunneling to remote `podman.sock`, remote command execution, and held `canhazgpu` lease
//! channels.

use crate::config::{HostConfig, HostKeyVerify, SshAuth};
use russh::client::{self, Config as SshConfig, Handle, Handler, Msg};
use russh::keys::{
    HashAlg, PrivateKeyWithHashAlg, PublicKeyOrCertificate, check_known_hosts_path, load_secret_key,
};
use russh::{ChannelMsg, ChannelStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::{Mutex, oneshot};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const EXEC_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug, thiserror::Error)]
pub enum SshError {
    #[error("SSH host {host} connect failed: {reason}")]
    Connect { host: String, reason: String },
    #[error("SSH host {host} authentication failed: {reason}")]
    Auth { host: String, reason: String },
    #[error("SSH host {host} host key verification failed: {reason}")]
    HostKey { host: String, reason: String },
    #[error("SSH host {host} channel error: {reason}")]
    Channel { host: String, reason: String },
    #[error("SSH host {host} exec failed (exit {code:?}): {stderr}")]
    Exec {
        host: String,
        code: Option<u32>,
        stderr: String,
    },
}

/// Output of a remote SSH command.
#[derive(Debug, Clone)]
pub struct ExecOutput {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: Option<u32>,
}

/// Live SSH channel holding an atomic `canhazgpu` reservation. Dropping the lease closes the
/// channel so `canhazgpu` immediately releases those GPUs; [`is_expired`] becomes `true` if
/// `canhazgpu` ends the reservation first (e.g. via `--timeout` or external revocation).
pub struct SshLease {
    pub gpu_indices: Vec<u32>,
    expired: Arc<AtomicBool>,
    _release_tx: oneshot::Sender<()>,
}

impl SshLease {
    pub fn is_expired(&self) -> bool {
        self.expired.load(Ordering::Acquire)
    }
}

struct StrictHandler {
    host_name: String,
    host_addr: String,
    port: u16,
    verify: HostKeyVerify,
}

impl Handler for StrictHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let public_key = match server_public_key {
            PublicKeyOrCertificate::PublicKey { key, .. } => std::borrow::Cow::Borrowed(key),
            PublicKeyOrCertificate::Certificate(cert) => {
                std::borrow::Cow::Owned(russh::keys::PublicKey::from(cert.public_key().clone()))
            }
        };
        let public_key = public_key.as_ref();
        match &self.verify {
            HostKeyVerify::Fingerprint { sha256 } => {
                let actual = public_key.fingerprint(HashAlg::Sha256).to_string();
                let ok = actual == *sha256;
                if !ok {
                    tracing::warn!(
                        host = %self.host_name,
                        expected = %sha256,
                        actual = %actual,
                        "SSH host key fingerprint mismatch"
                    );
                }
                Ok(ok)
            }
            HostKeyVerify::KnownHosts { path } => {
                match check_known_hosts_path(&self.host_addr, self.port, public_key, path) {
                    Ok(true) => Ok(true),
                    Ok(false) => {
                        tracing::warn!(
                            host = %self.host_name,
                            "SSH host key not found in known_hosts"
                        );
                        Ok(false)
                    }
                    Err(e) => {
                        tracing::warn!(
                            host = %self.host_name,
                            error = %e,
                            "SSH known_hosts verification error"
                        );
                        Ok(false)
                    }
                }
            }
        }
    }
}

/// Multiplexed SSH client for one configured remote host.
pub struct SshHost {
    config: HostConfig,
    handle: Mutex<Option<Arc<Handle<StrictHandler>>>>,
}

impl SshHost {
    pub fn new(config: HostConfig) -> Self {
        Self {
            config,
            handle: Mutex::new(None),
        }
    }

    pub fn config(&self) -> &HostConfig {
        &self.config
    }

    fn host_and_port(&self) -> (String, u16) {
        if let Some((h, p)) = self.config.address.rsplit_once(':')
            && let Ok(port) = p.parse::<u16>()
        {
            return (h.to_string(), port);
        }
        (self.config.address.clone(), 22)
    }

    async fn connect(&self) -> Result<Arc<Handle<StrictHandler>>, SshError> {
        let mut guard = self.handle.lock().await;
        if let Some(existing) = guard.as_ref()
            && !existing.is_closed()
        {
            return Ok(existing.clone());
        }

        let (host_addr, port) = self.host_and_port();
        let ssh_cfg = Arc::new(SshConfig {
            keepalive_interval: Some(Duration::from_secs(30)),
            keepalive_max: 3,
            ..Default::default()
        });
        let verify = self
            .config
            .host_key
            .clone()
            .ok_or_else(|| SshError::HostKey {
                host: self.config.name.clone(),
                reason: "host_key is required for SSH transport".into(),
            })?;
        let handler = StrictHandler {
            host_name: self.config.name.clone(),
            host_addr: host_addr.clone(),
            port,
            verify,
        };

        let mut session = tokio::time::timeout(
            CONNECT_TIMEOUT,
            client::connect(ssh_cfg, (host_addr.as_str(), port), handler),
        )
        .await
        .map_err(|_| SshError::Connect {
            host: self.config.name.clone(),
            reason: "connection timed out".into(),
        })?
        .map_err(|e| SshError::Connect {
            host: self.config.name.clone(),
            reason: e.to_string(),
        })?;

        self.authenticate(&mut session).await?;
        let arc = Arc::new(session);
        *guard = Some(arc.clone());
        Ok(arc)
    }

    async fn authenticate(&self, session: &mut Handle<StrictHandler>) -> Result<(), SshError> {
        let user = self
            .config
            .user
            .as_deref()
            .filter(|u| !u.is_empty())
            .ok_or_else(|| SshError::Auth {
                host: self.config.name.clone(),
                reason: "SSH user is required".into(),
            })?;
        let auth = self.config.auth.as_ref().ok_or_else(|| SshError::Auth {
            host: self.config.name.clone(),
            reason: "SSH auth is required".into(),
        })?;
        match auth {
            SshAuth::KeyFile { path } => {
                let key = load_secret_key(path, None).map_err(|e| SshError::Auth {
                    host: self.config.name.clone(),
                    reason: format!("loading key {}: {e}", path.display()),
                })?;
                let hash_alg = session
                    .best_supported_rsa_hash()
                    .await
                    .ok()
                    .flatten()
                    .flatten();
                let res = session
                    .authenticate_publickey(
                        user,
                        PrivateKeyWithHashAlg::new(Arc::new(key), hash_alg),
                    )
                    .await
                    .map_err(|e| SshError::Auth {
                        host: self.config.name.clone(),
                        reason: e.to_string(),
                    })?;
                if !res.success() {
                    return Err(SshError::Auth {
                        host: self.config.name.clone(),
                        reason: "public key rejected by remote host".into(),
                    });
                }
                Ok(())
            }
            SshAuth::Agent => {
                let mut agent = russh::keys::agent::client::AgentClient::connect_env()
                    .await
                    .map_err(|e| SshError::Auth {
                        host: self.config.name.clone(),
                        reason: format!("connecting to SSH_AUTH_SOCK: {e}"),
                    })?;
                let identities = agent
                    .request_identities()
                    .await
                    .map_err(|e| SshError::Auth {
                        host: self.config.name.clone(),
                        reason: format!("listing agent identities: {e}"),
                    })?;
                let hash_alg = session
                    .best_supported_rsa_hash()
                    .await
                    .ok()
                    .flatten()
                    .flatten();
                for id in identities {
                    let res = session
                        .authenticate_publickey_with(
                            user,
                            id.public_key().into_owned(),
                            hash_alg,
                            &mut agent,
                        )
                        .await;
                    if let Ok(r) = res
                        && r.success()
                    {
                        return Ok(());
                    }
                }
                Err(SshError::Auth {
                    host: self.config.name.clone(),
                    reason: "no SSH agent identity was accepted by remote host".into(),
                })
            }
        }
    }

    pub async fn open_podman_stream(&self) -> Result<ChannelStream<Msg>, SshError> {
        let handle = self.connect().await?;
        let channel = handle
            .channel_open_direct_streamlocal(&self.config.podman_socket)
            .await
            .map_err(|e| SshError::Channel {
                host: self.config.name.clone(),
                reason: format!("opening streamlocal {}: {e}", self.config.podman_socket),
            })?;
        Ok(channel.into_stream())
    }

    pub async fn exec(&self, command: &str) -> Result<ExecOutput, SshError> {
        let handle = self.connect().await?;
        let mut channel = handle
            .channel_open_session()
            .await
            .map_err(|e| SshError::Channel {
                host: self.config.name.clone(),
                reason: e.to_string(),
            })?;
        channel
            .exec(true, command)
            .await
            .map_err(|e| SshError::Channel {
                host: self.config.name.clone(),
                reason: e.to_string(),
            })?;

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut exit_code = None;

        let read_fut = async {
            while let Some(msg) = channel.wait().await {
                match msg {
                    ChannelMsg::Data { data } => stdout.extend_from_slice(&data),
                    ChannelMsg::ExtendedData { data, ext: 1 } => stderr.extend_from_slice(&data),
                    ChannelMsg::ExitStatus { exit_status } => exit_code = Some(exit_status),
                    ChannelMsg::Close => break,
                    _ => {}
                }
            }
        };
        tokio::time::timeout(EXEC_TIMEOUT, read_fut)
            .await
            .map_err(|_| SshError::Exec {
                host: self.config.name.clone(),
                code: None,
                stderr: "command timed out".into(),
            })?;

        Ok(ExecOutput {
            stdout: String::from_utf8_lossy(&stdout).into_owned(),
            stderr: String::from_utf8_lossy(&stderr).into_owned(),
            exit_code,
        })
    }

    pub async fn open_canhazgpu_lease(&self, command: &str) -> Result<SshLease, SshError> {
        let handle = self.connect().await?;
        let mut channel = handle
            .channel_open_session()
            .await
            .map_err(|e| SshError::Channel {
                host: self.config.name.clone(),
                reason: e.to_string(),
            })?;
        channel
            .exec(true, command)
            .await
            .map_err(|e| SshError::Channel {
                host: self.config.name.clone(),
                reason: e.to_string(),
            })?;

        let mut buf = Vec::new();
        let mut stderr = Vec::new();
        let line = tokio::time::timeout(EXEC_TIMEOUT, async {
            while let Some(msg) = channel.wait().await {
                match msg {
                    ChannelMsg::Data { data } => {
                        buf.extend_from_slice(&data);
                        while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                            let line_bytes: Vec<u8> = buf.drain(..=pos).collect();
                            let text = String::from_utf8_lossy(&line_bytes);
                            if let Some(rest) = text
                                .trim_end_matches(['\r', '\n'])
                                .strip_prefix(crate::gpu_coord::LEASE_LINE_PREFIX)
                            {
                                return Ok(rest.to_string());
                            }
                        }
                    }
                    ChannelMsg::ExtendedData { data, ext: 1 } => stderr.extend_from_slice(&data),
                    ChannelMsg::ExitStatus { exit_status } => {
                        return Err(SshError::Exec {
                            host: self.config.name.clone(),
                            code: Some(exit_status),
                            stderr: String::from_utf8_lossy(&stderr).into_owned(),
                        });
                    }
                    ChannelMsg::Close | ChannelMsg::Eof => {
                        return Err(SshError::Exec {
                            host: self.config.name.clone(),
                            code: None,
                            stderr: String::from_utf8_lossy(&stderr).into_owned(),
                        });
                    }
                    _ => {}
                }
            }
            Err(SshError::Exec {
                host: self.config.name.clone(),
                code: None,
                stderr: String::from_utf8_lossy(&stderr).into_owned(),
            })
        })
        .await
        .map_err(|_| SshError::Exec {
            host: self.config.name.clone(),
            code: None,
            stderr: "timed out waiting for canhazgpu lease".into(),
        })??;

        let gpu_indices =
            crate::gpu_coord::parse_visible_devices(&line).map_err(|reason| SshError::Exec {
                host: self.config.name.clone(),
                code: None,
                stderr: reason,
            })?;

        let expired = Arc::new(AtomicBool::new(false));
        let expired_flag = expired.clone();
        let (release_tx, mut release_rx) = oneshot::channel::<()>();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut release_rx => {
                        let _ = channel.eof().await;
                        let _ = channel.close().await;
                        break;
                    }
                    msg = channel.wait() => {
                        match msg {
                            None | Some(ChannelMsg::Close | ChannelMsg::Eof | ChannelMsg::ExitStatus { .. }) => {
                                expired_flag.store(true, Ordering::Release);
                                break;
                            }
                            Some(_) => {}
                        }
                    }
                }
            }
        });

        Ok(SshLease {
            gpu_indices,
            expired,
            _release_tx: release_tx,
        })
    }
}
