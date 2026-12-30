//! Pure-Rust `sftp://` endpoint backed by `russh` and `russh-sftp`.

use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use libimg_core::ImgResult;
use libimg_io::{ByteSink, ByteSource};
use mudroom_core::{
    AssetId, CollisionPolicy, EndpointUri, EntryMeta, MAX_CONCURRENCY, RelPath, Result, SftpConfig,
    SftpLocation, TransferError,
};
use russh::client::{self, AuthResult, Handle};
use russh::keys::{
    PrivateKey, PrivateKeyWithHashAlg, PublicKeyOrCertificate, check_known_hosts,
    check_known_hosts_path, load_secret_key,
};
use russh_sftp::client::RawSftpSession;
use russh_sftp::client::error::Error as SftpError;
use russh_sftp::extensions::{self, HardlinkExtension};
use russh_sftp::protocol::{FileAttributes, OpenFlags, Packet, StatusCode};

use crate::nas::{
    PositionalReader, StageCommitOps, block_on, check_written, clamp_io_len, cleanup_timeout,
    commit_staged, join_rel, listing_result, read_secret_env, read_want, resolve_user, staging_key,
    timed, transfer_to_img,
};
use crate::{
    CommitOutcome, DestEndpoint, ListingResult, OpenedStream, SourceEndpoint, StagedSink,
    hash_reader, io_err, lock,
};

const POSIX_RENAME_EXT: &str = "posix-rename@openssh.com";
const DEFAULT_SFTP_IO_LEN: usize = 32 * 1024;
const MAX_SFTP_PACKET_LEN: usize = 256 * 1024;
// SSH_FXP_DATA framing: packet_len(4) + type(1) + id(4) + data_len(4).
const SFTP_READ_OVERHEAD: usize = 13;
// SSH_FXP_WRITE framing excluding handle: packet_len(4) + type(1) + id(4) +
// handle_len(4) + offset(8) + data_len(4).
const SFTP_WRITE_OVERHEAD: usize = 25;
const S_IFMT: u32 = 0o170_000;
const NS_PER_SEC: i64 = 1_000_000_000;

struct SshHandler {
    host: String,
    port: u16,
    known_hosts_path: Option<PathBuf>,
    insecure_skip_host_key: bool,
    reject_reason: Arc<Mutex<Option<String>>>,
}

impl SshHandler {
    fn reject(&self, msg: String) -> bool {
        *lock(&self.reject_reason) = Some(msg);
        false
    }
}

impl client::Handler for SshHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &PublicKeyOrCertificate,
    ) -> std::result::Result<bool, Self::Error> {
        if self.insecure_skip_host_key {
            return Ok(true);
        }
        let host_lc = self.host.to_ascii_lowercase();
        let (host, port) = (host_lc.as_str(), self.port);
        let PublicKeyOrCertificate::PublicKey { key, .. } = server_public_key else {
            return Ok(self.reject(format!(
                "SSH host certificate for {host}:{port} is not supported by known_hosts verification"
            )));
        };
        let res = match &self.known_hosts_path {
            Some(path) => {
                if !path.is_file() {
                    return Ok(self.reject(format!(
                        "SSH known_hosts file not found: {}",
                        path.display()
                    )));
                }
                check_known_hosts_path(host, port, key, path)
            }
            None => check_known_hosts(host, port, key),
        };
        match res {
            Ok(true) => Ok(true),
            Ok(false) => Ok(self.reject(format!(
                "untrusted SSH host key for {host}:{port} (not in known_hosts)"
            ))),
            Err(e) => Ok(self.reject(format!(
                "SSH host key verification failed for {host}:{port}: {e}"
            ))),
        }
    }
}

struct SftpInner {
    uri: EndpointUri,
    root: String,
    single: Option<String>,
    timeout: Duration,
    concurrency: usize,
    max_packet_len: usize,
    max_read_len: usize,
    max_write_len: usize,
    has_fsync: bool,
    has_posix_rename: bool,
    raw: RawSftpSession,
    ssh: Option<Handle<SshHandler>>,
}

impl Drop for SftpInner {
    fn drop(&mut self) {
        let _ = self.raw.close_session();
        if let Some(ssh) = self.ssh.take()
            && let Ok(rt) = crate::nas::runtime()
        {
            let t = cleanup_timeout(self.timeout);
            rt.spawn(async move {
                let _ = tokio::time::timeout(
                    t,
                    ssh.disconnect(russh::Disconnect::ByApplication, "", "en"),
                )
                .await;
            });
        }
    }
}

/// Connected `sftp://` [`SourceEndpoint`] and [`DestEndpoint`].
#[derive(Clone)]
pub struct SftpEndpoint(Arc<SftpInner>);

impl fmt::Debug for SftpEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SftpEndpoint")
            .field("uri", &self.0.uri)
            .field("concurrency", &self.0.concurrency)
            .field("timeout", &self.0.timeout)
            .finish()
    }
}

struct SftpAuth {
    user: String,
    key: Option<PrivateKey>,
    password: Option<String>,
    agent_sock: Option<PathBuf>,
}

impl SftpEndpoint {
    /// Connect using process environment variables for configured `*_env` secrets, `USER`,
    /// and `SSH_AUTH_SOCK`.
    pub fn new(uri: EndpointUri, cfg: SftpConfig) -> Result<Self> {
        Self::with_env(uri, cfg, |k| std::env::var(k).ok())
    }

    /// Connect using an injected environment lookup (avoids mutating process env in callers/tests).
    pub fn with_env(
        uri: EndpointUri,
        mut cfg: SftpConfig,
        env: impl Fn(&str) -> Option<String>,
    ) -> Result<Self> {
        cfg.validate()?;
        if cfg.known_hosts_path.is_none()
            && let Some(home) = env("HOME").filter(|s| !s.is_empty())
        {
            cfg.known_hosts_path = Some(PathBuf::from(home).join(".ssh").join("known_hosts"));
        }
        let loc = uri.sftp_location()?;
        let user = resolve_user("sftp", loc.user.as_deref(), cfg.user.as_deref(), &env)?;
        let passphrase = cfg
            .key_passphrase_env
            .as_deref()
            .map(|v| read_secret_env("SFTP key passphrase", v, &env))
            .transpose()?;
        let key = cfg
            .key_path
            .as_deref()
            .map(|p| {
                load_secret_key(p, passphrase.as_deref()).map_err(|e| {
                    TransferError::InvalidConfig(format!("load SSH key {}: {e}", p.display()))
                })
            })
            .transpose()?;
        let password = cfg
            .password_env
            .as_deref()
            .map(|v| read_secret_env("SFTP password", v, &env))
            .transpose()?;
        let agent_sock = if key.is_none() && password.is_none() && cfg.use_agent {
            env("SSH_AUTH_SOCK")
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
        } else {
            None
        };
        if key.is_none() && password.is_none() && agent_sock.is_none() {
            return Err(TransferError::InvalidConfig(
                "sftp:// requires --sftp-key, --sftp-password-env, or SSH_AUTH_SOCK".into(),
            ));
        }
        let auth = SftpAuth {
            user,
            key,
            password,
            agent_sock,
        };
        let timeout = Duration::from_secs(cfg.timeout_secs);
        let inner = block_on(connect_sftp(uri, loc, cfg, auth, timeout))??;
        Ok(Self(Arc::new(inner)))
    }

    fn open_source_handle(&self, key: &RelPath) -> Result<(Arc<SftpByteSource>, EntryMeta)> {
        let inner = Arc::clone(&self.0);
        let (handle, attrs) = block_on(async {
            let path = inner.resolve_jailed(key).await?;
            let h = inner
                .op(
                    "sftp open",
                    inner
                        .raw
                        .open(&path, OpenFlags::READ, FileAttributes::empty()),
                )
                .await?;
            let st = inner.op("sftp fstat", inner.raw.fstat(&h.handle)).await;
            match st {
                Ok(a) if a.attrs.file_type().is_file() => Ok((h.handle, a.attrs)),
                Ok(_) => {
                    let _ = inner.op("sftp close", inner.raw.close(&h.handle)).await;
                    Err(TransferError::NotFound(format!("not a file: {key}")))
                }
                Err(e) => {
                    let _ = inner.op("sftp close", inner.raw.close(&h.handle)).await;
                    Err(e)
                }
            }
        })??;
        let meta = meta_from_attrs(key.to_string(), &attrs);
        let src = Arc::new(SftpByteSource {
            inner,
            handle,
            len: attrs.size,
        });
        Ok((src, meta))
    }

    fn stat_key(&self, key: &RelPath) -> Result<Option<EntryMeta>> {
        let inner = &self.0;
        block_on(async {
            let path = inner.resolve_jailed(key).await?;
            let attrs = if inner.single.is_some() {
                inner.stat_opt(&path).await?
            } else {
                inner.lstat_opt(&path).await?
            };
            match attrs {
                Some(a) if a.file_type().is_symlink() => {
                    Err(TransferError::PathTraversal(format!("symlink in '{key}'")))
                }
                Some(a) if a.file_type().is_file() => {
                    Ok(Some(meta_from_attrs(key.to_string(), &a)))
                }
                _ => Ok(None),
            }
        })?
    }
}

async fn connect_sftp(
    uri: EndpointUri,
    loc: SftpLocation,
    cfg: SftpConfig,
    auth: SftpAuth,
    timeout: Duration,
) -> Result<SftpInner> {
    let reject_reason = Arc::new(Mutex::new(None));
    let handler = SshHandler {
        host: loc.host.clone(),
        port: loc.port,
        known_hosts_path: cfg.known_hosts_path.clone(),
        insecure_skip_host_key: cfg.insecure_skip_host_key,
        reject_reason: Arc::clone(&reject_reason),
    };
    let ssh_cfg = Arc::new(client::Config {
        inactivity_timeout: Some(timeout.saturating_mul(4)),
        keepalive_interval: Some(timeout.min(Duration::from_secs(15))),
        keepalive_max: 3,
        ..Default::default()
    });
    let addr = (loc.host.as_str(), loc.port);
    let mut ssh = timed(timeout, "ssh connect", async {
        client::connect(ssh_cfg, addr, handler).await.map_err(|e| {
            if let Some(reason) = lock(&reject_reason).take() {
                TransferError::Io(reason, false)
            } else {
                TransferError::Io(format!("ssh connect {}:{}: {e}", loc.host, loc.port), true)
            }
        })
    })
    .await?;

    timed(timeout, "ssh auth", authenticate(&mut ssh, &loc, auth)).await?;

    let channel = timed(timeout, "ssh open channel", async {
        ssh.channel_open_session()
            .await
            .map_err(|e| TransferError::Io(format!("ssh channel: {e}"), true))
    })
    .await?;
    timed(timeout, "sftp subsystem", async {
        channel
            .request_subsystem(true, "sftp")
            .await
            .map_err(|e| TransferError::Io(format!("sftp subsystem: {e}"), false))
    })
    .await?;

    let sftp_cfg = russh_sftp::client::Config {
        max_packet_len: MAX_SFTP_PACKET_LEN as u32,
        request_timeout_secs: cfg.timeout_secs,
        ..Default::default()
    };
    let raw = RawSftpSession::new_with_config(channel.into_stream(), sftp_cfg);
    let ver = timed(timeout, "sftp init", async {
        raw.init().await.map_err(|e| sftp_err("sftp init", e))
    })
    .await?;
    let has_ext = |name: &str| ver.extensions.get(name).is_some_and(|v| v == "1");
    let has_fsync = has_ext(extensions::FSYNC);
    let has_posix_rename = has_ext(POSIX_RENAME_EXT);
    let mut max_packet_len = MAX_SFTP_PACKET_LEN;
    let (mut max_read_len, mut max_write_len) = (DEFAULT_SFTP_IO_LEN, DEFAULT_SFTP_IO_LEN);
    if has_ext(extensions::LIMITS)
        && let Ok(Ok(lim)) = tokio::time::timeout(timeout, raw.limits()).await
    {
        max_packet_len = clamp_io_len(lim.max_packet_len, MAX_SFTP_PACKET_LEN, MAX_SFTP_PACKET_LEN);
        if max_packet_len <= SFTP_WRITE_OVERHEAD {
            return Err(TransferError::Io(
                format!("sftp limits: max_packet_len {max_packet_len} too small"),
                false,
            ));
        }
        let read_cap = max_packet_len - SFTP_READ_OVERHEAD;
        let write_cap = max_packet_len - SFTP_WRITE_OVERHEAD;
        max_read_len = clamp_io_len(lim.max_read_len, DEFAULT_SFTP_IO_LEN, read_cap);
        max_write_len = clamp_io_len(lim.max_write_len, DEFAULT_SFTP_IO_LEN, write_cap);
    }

    let mut inner = SftpInner {
        uri,
        root: loc.path,
        single: None,
        timeout,
        concurrency: cfg.concurrency.clamp(1, MAX_CONCURRENCY),
        max_packet_len,
        max_read_len,
        max_write_len,
        has_fsync,
        has_posix_rename,
        raw,
        ssh: Some(ssh),
    };
    if inner.root != "/"
        && let Some(a) = inner.stat_opt(&inner.root).await?
        && a.file_type().is_file()
        && let Some((_, leaf)) = inner.root.rsplit_once('/')
    {
        inner.single = Some(RelPath::parse(leaf)?.to_string());
    }
    Ok(inner)
}

async fn authenticate(
    ssh: &mut Handle<SshHandler>,
    loc: &SftpLocation,
    auth: SftpAuth,
) -> Result<()> {
    let auth_err = |e: String| TransferError::Io(e, false);
    if let Some(pk) = auth.key {
        let hash_alg = if pk.algorithm().is_rsa() {
            ssh.best_supported_rsa_hash()
                .await
                .map_err(|e| auth_err(format!("ssh rsa hash negotiation: {e}")))?
                .flatten()
        } else {
            None
        };
        let key = PrivateKeyWithHashAlg::new(Arc::new(pk), hash_alg);
        let res = ssh
            .authenticate_publickey(&auth.user, key)
            .await
            .map_err(|e| auth_err(format!("ssh publickey auth: {e}")))?;
        if res.success() {
            return Ok(());
        }
    }
    if let Some(pw) = auth.password {
        let res = ssh
            .authenticate_password(&auth.user, pw)
            .await
            .map_err(|e| auth_err(format!("ssh password auth: {e}")))?;
        if res.success() {
            return Ok(());
        }
    }
    if let Some(sock) = auth.agent_sock
        && auth_via_agent(ssh, &auth.user, &sock).await?
    {
        return Ok(());
    }
    Err(auth_err(format!(
        "SFTP authentication failed for {}@{}:{}",
        auth.user, loc.host, loc.port
    )))
}

#[cfg(unix)]
async fn auth_via_agent(
    ssh: &mut Handle<SshHandler>,
    user: &str,
    sock: &std::path::Path,
) -> Result<bool> {
    use russh::keys::agent::AgentIdentity;
    use russh::keys::agent::client::AgentClient;

    let map = |e: russh::keys::Error| TransferError::Io(format!("ssh agent: {e}"), false);
    let mut agent = AgentClient::connect_uds(sock).await.map_err(map)?;
    let ids = agent.request_identities().await.map_err(map)?;
    for id in ids {
        let AgentIdentity::PublicKey { key, .. } = id else {
            continue;
        };
        let hash_alg = if key.algorithm().is_rsa() {
            ssh.best_supported_rsa_hash()
                .await
                .map_err(|e| TransferError::Io(format!("ssh rsa hash negotiation: {e}"), false))?
                .flatten()
        } else {
            None
        };
        let res: std::result::Result<AuthResult, _> = ssh
            .authenticate_publickey_with(user, key, hash_alg, &mut agent)
            .await;
        if let Ok(r) = res
            && r.success()
        {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(not(unix))]
async fn auth_via_agent(
    _ssh: &mut Handle<SshHandler>,
    _user: &str,
    _sock: &std::path::Path,
) -> Result<bool> {
    let _ = AuthResult::Success;
    Err(TransferError::Unsupported(
        "SSH_AUTH_SOCK agent auth is only supported on Unix".into(),
    ))
}

impl SftpInner {
    async fn op<T>(
        &self,
        ctx: &str,
        fut: impl std::future::Future<Output = std::result::Result<T, SftpError>>,
    ) -> Result<T> {
        timed(self.timeout, ctx, async {
            fut.await.map_err(|e| sftp_err(ctx, e))
        })
        .await
    }

    async fn lstat_opt(&self, path: &str) -> Result<Option<FileAttributes>> {
        match self.op("sftp lstat", self.raw.lstat(path)).await {
            Ok(a) => Ok(Some(a.attrs)),
            Err(TransferError::NotFound(_)) => Ok(None),
            Err(e) => Err(e),
        }
    }

    async fn stat_opt(&self, path: &str) -> Result<Option<FileAttributes>> {
        match self.op("sftp stat", self.raw.stat(path)).await {
            Ok(a) => Ok(Some(a.attrs)),
            Err(TransferError::NotFound(_)) => Ok(None),
            Err(e) => Err(e),
        }
    }

    async fn resolve_jailed(&self, key: &RelPath) -> Result<String> {
        if let Some(s) = &self.single {
            return if key.as_str() == s {
                Ok(self.root.clone())
            } else {
                Err(TransferError::NotFound(format!(
                    "{} lacks {key}",
                    self.root
                )))
            };
        }
        self.resolve_under(key).await
    }

    async fn resolve_under(&self, key: &RelPath) -> Result<String> {
        let mut cur = self.root.clone();
        for comp in key.components() {
            cur = join_posix(&cur, comp);
            if let Some(a) = self.lstat_opt(&cur).await?
                && a.file_type().is_symlink()
            {
                return Err(TransferError::PathTraversal(format!(
                    "symlink '{comp}' in '{key}'"
                )));
            }
        }
        Ok(cur)
    }

    async fn mkdir_all(&self, dir: &str) -> Result<()> {
        if dir == "/" {
            return Ok(());
        }
        // Walk upward to the deepest existing ancestor so we skip redundant RTTs
        // and never stat restricted parent directories above an existing root.
        let mut missing = Vec::new();
        let mut cur = dir;
        while cur != "/" {
            if let Some(a) = self.stat_opt(cur).await? {
                if a.file_type().is_dir() {
                    break;
                }
                return Err(TransferError::Io(
                    format!("sftp mkdir: '{cur}' is not a directory"),
                    false,
                ));
            }
            missing.push(cur);
            cur = match cur.rsplit_once('/') {
                Some(("", _)) | None => "/",
                Some((parent, _)) => parent,
            };
        }
        for path in missing.into_iter().rev() {
            if let Err(e) = self
                .op("sftp mkdir", self.raw.mkdir(path, FileAttributes::empty()))
                .await
            {
                if self
                    .stat_opt(path)
                    .await?
                    .is_some_and(|a| a.file_type().is_dir())
                {
                    continue;
                }
                return Err(e);
            }
        }
        Ok(())
    }

    async fn ensure_parent_of(&self, key: &RelPath) -> Result<()> {
        let parent = key.parent_dir();
        if parent.is_empty() {
            return self.mkdir_all(&self.root).await;
        }
        let p = self.resolve_under(&RelPath::parse(parent)?).await?;
        self.mkdir_all(&p).await
    }

    async fn posix_rename(&self, oldpath: &str, newpath: &str) -> Result<()> {
        // OpenSSH `posix-rename@openssh.com` shares the exact `(string oldpath, string newpath)`
        // wire encoding of `hardlink@openssh.com`.
        let payload: Vec<u8> = HardlinkExtension {
            oldpath: oldpath.to_owned(),
            newpath: newpath.to_owned(),
        }
        .try_into()
        .map_err(|e| TransferError::Io(format!("encode posix-rename: {e}"), false))?;
        let pkt = self
            .op(
                "sftp posix-rename",
                self.raw.extended(POSIX_RENAME_EXT, payload),
            )
            .await?;
        match pkt {
            Packet::Status(s) if s.status_code == StatusCode::Ok => Ok(()),
            Packet::Status(s) => Err(sftp_err("sftp posix-rename", SftpError::Status(s))),
            _ => Err(TransferError::Io(
                "sftp posix-rename: unexpected reply packet".into(),
                true,
            )),
        }
    }

    async fn rename_staged(&self, part: &str, target: &RelPath, replace: bool) -> Result<bool> {
        let dst = self.resolve_under(target).await?;
        if replace {
            if self.has_posix_rename {
                self.posix_rename(part, &dst).await?;
                return Ok(true);
            }
            return match self.op("sftp rename", self.raw.rename(part, &dst)).await {
                Ok(_) => Ok(true),
                Err(e) => {
                    if self.lstat_opt(&dst).await?.is_some() {
                        Err(TransferError::Unsupported(format!(
                            "SFTP server lacks {POSIX_RENAME_EXT} for atomic overwrite of {target}"
                        )))
                    } else {
                        Err(e)
                    }
                }
            };
        }
        // Pre-check guards against non-compliant SFTP servers whose SSH_FXP_RENAME overwrites.
        if self.lstat_opt(&dst).await?.is_some() {
            return Ok(false);
        }
        match self.op("sftp rename", self.raw.rename(part, &dst)).await {
            Ok(_) => Ok(true),
            Err(e) => {
                if self.lstat_opt(&dst).await?.is_some() {
                    Ok(false)
                } else {
                    Err(e)
                }
            }
        }
    }
}

impl SourceEndpoint for SftpEndpoint {
    fn uri(&self) -> &EndpointUri {
        &self.0.uri
    }
    fn concurrency(&self) -> usize {
        self.0.concurrency
    }
    fn list(&self, if_none_match: Option<&str>) -> Result<ListingResult> {
        let inner = &self.0;
        let entries = block_on(async {
            if let Some(s) = &inner.single {
                let a = inner
                    .stat_opt(&inner.root)
                    .await?
                    .ok_or_else(|| TransferError::NotFound(inner.root.clone()))?;
                return Ok(vec![meta_from_attrs(s.clone(), &a)]);
            }
            let mut out = Vec::new();
            let mut stack = vec![(inner.root.clone(), String::new())];
            while let Some((dir_path, rel_prefix)) = stack.pop() {
                let dh = inner
                    .op("sftp opendir", inner.raw.opendir(&dir_path))
                    .await?;
                let read_res: Result<()> = async {
                    loop {
                        let batch = timed(inner.timeout, "sftp readdir", async {
                            match inner.raw.readdir(&dh.handle).await {
                                Ok(name) => Ok(Some(name.files)),
                                Err(SftpError::Status(s)) if s.status_code == StatusCode::Eof => {
                                    Ok(None)
                                }
                                Err(e) => Err(sftp_err("sftp readdir", e)),
                            }
                        })
                        .await?;
                        let Some(files) = batch else { break };
                        for f in files {
                            let Some(rel) = join_rel(&rel_prefix, &f.filename) else {
                                continue;
                            };
                            let child = join_posix(&dir_path, &f.filename);
                            let attrs = if f.attrs.permissions.is_some_and(|p| p & S_IFMT != 0) {
                                f.attrs
                            } else {
                                match inner.lstat_opt(&child).await? {
                                    Some(a) => a,
                                    None => continue,
                                }
                            };
                            let ft = attrs.file_type();
                            if ft.is_dir() {
                                stack.push((child, rel.to_string()));
                            } else if ft.is_file() {
                                out.push(meta_from_attrs(rel.to_string(), &attrs));
                            }
                        }
                    }
                    Ok(())
                }
                .await;
                let _ = inner.op("sftp close", inner.raw.close(&dh.handle)).await;
                read_res?;
            }
            Ok(out)
        })??;
        Ok(listing_result(entries, if_none_match))
    }
    fn probe(&self) -> Result<()> {
        let inner = &self.0;
        block_on(async {
            if inner.single.is_some() {
                let h = inner
                    .op(
                        "sftp open",
                        inner
                            .raw
                            .open(&inner.root, OpenFlags::READ, FileAttributes::empty()),
                    )
                    .await?;
                let _ = inner.op("sftp close", inner.raw.close(&h.handle)).await;
                return Ok(());
            }
            let dh = inner
                .op("sftp opendir", inner.raw.opendir(&inner.root))
                .await?;
            let _ = inner.op("sftp close", inner.raw.close(&dh.handle)).await;
            Ok(())
        })?
    }
    fn stat(&self, key: &RelPath) -> Result<Option<EntryMeta>> {
        self.stat_key(key)
    }
    fn open_stream(&self, key: &RelPath) -> Result<OpenedStream> {
        let (src, meta) = self.open_source_handle(key)?;
        Ok(OpenedStream {
            reader: Box::new(PositionalReader::new(src)),
            meta,
        })
    }
    fn open_random(&self, key: &RelPath) -> Result<Arc<dyn ByteSource>> {
        let (src, _) = self.open_source_handle(key)?;
        Ok(src)
    }
    fn remove(&self, key: &RelPath) -> Result<()> {
        let inner = &self.0;
        block_on(async {
            let path = inner.resolve_jailed(key).await?;
            inner.op("sftp remove", inner.raw.remove(&path)).await?;
            Ok(())
        })?
    }
}

impl DestEndpoint for SftpEndpoint {
    fn uri(&self) -> &EndpointUri {
        &self.0.uri
    }
    fn concurrency(&self) -> usize {
        self.0.concurrency
    }
    fn stat(&self, key: &RelPath) -> Result<Option<EntryMeta>> {
        self.stat_key(key)
    }
    fn open_staged(&self, hint: &RelPath) -> Result<Box<dyn StagedSink>> {
        if self.0.single.is_some() {
            return Err(TransferError::InvalidConfig(format!(
                "dest is a file: {}",
                self.0.uri
            )));
        }
        let part_key = staging_key(hint)?;
        let inner = &self.0;
        let (part_path, handle) = block_on(async {
            inner.ensure_parent_of(hint).await?;
            let path = inner.resolve_under(&part_key).await?;
            let flags = OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::EXCLUDE;
            let h = inner
                .op(
                    "sftp stage open",
                    inner.raw.open(&path, flags, FileAttributes::empty()),
                )
                .await?;
            Ok::<_, TransferError>((path, h.handle))
        })??;
        Ok(Box::new(SftpSink {
            ep: self.clone(),
            part_path,
            handle: Some(handle),
            written: 0,
            synced: false,
            committed: false,
        }))
    }
}

struct SftpByteSource {
    inner: Arc<SftpInner>,
    handle: String,
    len: Option<u64>,
}

impl ByteSource for SftpByteSource {
    fn len(&self) -> Option<u64> {
        self.len
    }
    fn is_seekable(&self) -> bool {
        true
    }
    fn read_at(&self, off: u64, buf: &mut [u8]) -> ImgResult<usize> {
        let want = read_want(self.len, off, buf.len());
        if want == 0 {
            return Ok(0);
        }
        let out = &mut buf[..want];
        let res = block_on(async {
            let mut done = 0usize;
            while done < want {
                let step = (want - done).min(self.inner.max_read_len);
                let Some(pos) = off.checked_add(done as u64) else {
                    break;
                };
                let chunk = timed(self.inner.timeout, "sftp read", async {
                    match self.inner.raw.read(&self.handle, pos, step as u32).await {
                        Ok(d) => Ok(Some(d.data)),
                        Err(SftpError::Status(s)) if s.status_code == StatusCode::Eof => Ok(None),
                        Err(e) => Err(sftp_err("sftp read", e)),
                    }
                })
                .await?;
                let Some(data) = chunk else { break };
                if data.is_empty() {
                    break;
                }
                if data.len() > step {
                    return Err(TransferError::Io(
                        "sftp read: server returned more bytes than requested".into(),
                        false,
                    ));
                }
                out[done..done + data.len()].copy_from_slice(&data);
                done += data.len();
            }
            Ok(done)
        });
        res.and_then(|r| r).map_err(|e| transfer_to_img(e, off))
    }
}

impl Drop for SftpByteSource {
    fn drop(&mut self) {
        let t = cleanup_timeout(self.inner.timeout);
        let _ = block_on(async {
            let _ = tokio::time::timeout(t, self.inner.raw.close(&self.handle)).await;
        });
    }
}

struct SftpSink {
    ep: SftpEndpoint,
    part_path: String,
    handle: Option<String>,
    written: u64,
    synced: bool,
    committed: bool,
}

impl SftpSink {
    fn sync_handle(&mut self) -> Result<()> {
        if self.synced {
            return Ok(());
        }
        if self.ep.0.has_fsync
            && let Some(h) = &self.handle
        {
            let inner = &self.ep.0;
            block_on(async {
                inner.op("sftp fsync", inner.raw.fsync(h)).await?;
                Ok::<_, TransferError>(())
            })??;
        }
        self.synced = true;
        Ok(())
    }
}

impl ByteSink for SftpSink {
    fn write_chunk(&mut self, chunk: &[u8]) -> ImgResult<()> {
        if chunk.is_empty() {
            return Ok(());
        }
        let off = self.written;
        let Some(h) = self.handle.as_deref() else {
            return Err(transfer_to_img(
                TransferError::Io("sftp write on closed staging handle".into(), false),
                off,
            ));
        };
        let inner = &self.ep.0;
        let write_step = inner
            .max_packet_len
            .saturating_sub(SFTP_WRITE_OVERHEAD.saturating_add(h.len()))
            .min(inner.max_write_len);
        if write_step == 0 {
            return Err(transfer_to_img(
                TransferError::Io("sftp write: handle exceeds max_packet_len".into(), false),
                off,
            ));
        }
        self.synced = false;
        let res = block_on(async {
            let mut pos = off;
            for piece in chunk.chunks(write_step) {
                inner
                    .op("sftp write", inner.raw.write(h, pos, piece.to_vec()))
                    .await?;
                pos = pos.saturating_add(piece.len() as u64);
            }
            Ok::<_, TransferError>(pos)
        });
        self.written = res.and_then(|r| r).map_err(|e| transfer_to_img(e, off))?;
        Ok(())
    }
    fn finish(&mut self) -> ImgResult<()> {
        self.sync_handle()
            .map_err(|e| transfer_to_img(e, self.written))
    }
}

impl StageCommitOps for SftpSink {
    fn ensure_parent(&mut self, target: &RelPath) -> Result<()> {
        block_on(self.ep.0.ensure_parent_of(target))?
    }
    fn rename_to(&mut self, target: &RelPath, replace: bool) -> Result<bool> {
        let ok = block_on(self.ep.0.rename_staged(&self.part_path, target, replace))??;
        if ok {
            self.committed = true;
        }
        Ok(ok)
    }
    fn stat_file(&mut self, target: &RelPath) -> Result<Option<EntryMeta>> {
        self.ep.stat_key(target)
    }
    fn hash_file(&mut self, target: &RelPath) -> Result<(AssetId, u64)> {
        let mut opened = self.ep.open_stream(target)?;
        hash_reader(&mut opened.reader).map_err(|e| io_err("sftp hash", e))
    }
}

impl StagedSink for SftpSink {
    fn bytes_written(&self) -> u64 {
        self.written
    }
    fn commit(
        mut self: Box<Self>,
        key: &RelPath,
        expected: u64,
        hash: AssetId,
        col: CollisionPolicy,
    ) -> Result<CommitOutcome> {
        check_written(key, self.written, expected)?;
        self.sync_handle()?;
        if let Some(h) = self.handle.take() {
            let inner = &self.ep.0;
            block_on(async {
                inner.op("sftp close", inner.raw.close(&h)).await?;
                Ok::<_, TransferError>(())
            })??;
        }
        commit_staged(&mut *self, key, expected, hash, col)
    }
}

impl Drop for SftpSink {
    fn drop(&mut self) {
        let inner = &self.ep.0;
        let t = cleanup_timeout(inner.timeout);
        let handle = self.handle.take();
        let remove = !self.committed;
        if handle.is_none() && !remove {
            return;
        }
        let part = &self.part_path;
        let _ = block_on(async {
            if let Some(h) = handle {
                let _ = tokio::time::timeout(t, inner.raw.close(&h)).await;
            }
            if remove {
                let _ = tokio::time::timeout(t, inner.raw.remove(part)).await;
            }
        });
    }
}

fn join_posix(base: &str, seg: &str) -> String {
    if base == "/" {
        format!("/{seg}")
    } else {
        format!("{base}/{seg}")
    }
}

fn meta_from_attrs(key: String, a: &FileAttributes) -> EntryMeta {
    EntryMeta {
        key,
        size_bytes: a.size,
        mtime_ns: a.mtime.map(|s| i64::from(s) * NS_PER_SEC),
        ..Default::default()
    }
}

fn sftp_err(ctx: &str, e: SftpError) -> TransferError {
    let msg = format!("{ctx}: {e}");
    match e {
        SftpError::Status(s) => match s.status_code {
            StatusCode::NoSuchFile => TransferError::NotFound(msg),
            StatusCode::PermissionDenied | StatusCode::BadMessage | StatusCode::Failure => {
                TransferError::Io(msg, false)
            }
            StatusCode::OpUnsupported => TransferError::Unsupported(msg),
            _ => TransferError::Io(msg, true),
        },
        SftpError::Timeout | SftpError::IO(_) | SftpError::UnexpectedBehavior(_) => {
            TransferError::Io(msg, true)
        }
        SftpError::Limited(_) | SftpError::UnexpectedPacket => TransferError::Io(msg, false),
    }
}
